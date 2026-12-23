use crate::endpoint::{Endpoint, Protocol};
use crate::error::{P2pError, P2pErrorCode, P2pResult, into_p2p_err, p2p_err};
use crate::executor::Executor;
use crate::networks::control_stream::{
    ControlDataSender, ControlDataSenderFuture, ControlStreamRuntime,
    IncomingControlStreamPrepare,
};
use crate::networks::{
    IncomingControlStreamCallback, IncomingDatagramCallback, IncomingStreamCallback,
    ListenVPortsRef, Tunnel, TunnelCommand, TunnelCommandBody, TunnelCommandResult,
    TunnelDatagramRead, TunnelDatagramWrite, TunnelForm, TunnelPurpose, TunnelState,
    TunnelStreamRead, TunnelStreamWrite, TunnelActivity, read_tunnel_command_body,
    read_tunnel_command_header, write_tunnel_command,
};
use crate::p2p_identity::P2pId;
use crate::runtime;
use crate::types::{Timestamp, TunnelCandidateId, TunnelId};
use bucky_raw_codec::{RawDecode, RawEncode};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex as AsyncMutex, Notify, oneshot};

const COMMAND_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const COMMAND_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const COMMAND_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(30);

struct QuicControlDataSender {
    command_write: Arc<AsyncMutex<quinn::SendStream>>,
    tunnel: Weak<QuicTunnel>,
    write_timeout: Duration,
}

impl ControlDataSender for QuicControlDataSender {
    fn send(&self, payload: Vec<u8>) -> ControlDataSenderFuture {
        let command_write = self.command_write.clone();
        let tunnel = self.tunnel.clone();
        let write_timeout = self.write_timeout;
        Box::pin(async move {
            let result = {
                let mut write = command_write.lock().await;
                runtime::timeout(
                    write_timeout,
                    QuicTunnel::write_command(&mut *write, TunnelControlData { payload }),
                )
                .await
            };
            match result {
                Ok(result) => {
                    if let Err(err) = &result {
                        if err.code() == P2pErrorCode::IoError {
                            if let Some(tunnel) = tunnel.upgrade() {
                                tunnel.close_with_error(
                                    err.code(),
                                    format!("quic control data send failed: {:?}", err),
                                );
                            }
                        }
                    }
                    result
                }
                Err(_) => {
                    if let Some(tunnel) = tunnel.upgrade() {
                        tunnel.close_with_error(
                            P2pErrorCode::Timeout,
                            "quic control data write timeout".to_owned(),
                        );
                    }
                    Err(p2p_err!(P2pErrorCode::Timeout, "quic control data write timeout"))
                }
            }
        })
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, RawEncode, RawDecode)]
enum TunnelChannelKind {
    Stream = 1,
    Datagram = 2,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "x509")]
    mod control_failure_tests {
        include!("../../../tests/networks/quic/control_failure_tests.rs");
    }

    #[test]
    fn quic_tunnel_heartbeat_timeout_is_thirty_seconds_without_interval_change() {
        assert_eq!(COMMAND_HEARTBEAT_INTERVAL, Duration::from_secs(5));
        assert_eq!(COMMAND_HEARTBEAT_TIMEOUT, Duration::from_secs(30));
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, RawEncode, RawDecode)]
enum QuicTunnelCommandId {
    Hello = 1,
    HelloResp = 2,
    Ping = 3,
    Pong = 4,
    OpenChannelReq = 5,
    OpenChannelResp = 6,
    Data = 7,
}

impl QuicTunnelCommandId {
    fn from_u8(value: u8) -> Option<Self> {
        match value {
            x if x == Self::Hello as u8 => Some(Self::Hello),
            x if x == Self::HelloResp as u8 => Some(Self::HelloResp),
            x if x == Self::Ping as u8 => Some(Self::Ping),
            x if x == Self::Pong as u8 => Some(Self::Pong),
            x if x == Self::OpenChannelReq as u8 => Some(Self::OpenChannelReq),
            x if x == Self::OpenChannelResp as u8 => Some(Self::OpenChannelResp),
            x if x == Self::Data as u8 => Some(Self::Data),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, RawEncode, RawDecode)]
struct TunnelHello {
    tunnel_id: TunnelId,
    candidate_id: TunnelCandidateId,
    is_reverse: bool,
}

impl TunnelCommandBody for TunnelHello {
    const COMMAND_ID: u8 = QuicTunnelCommandId::Hello as u8;
}

#[derive(Clone, Debug, RawEncode, RawDecode)]
struct TunnelHelloResp {
    tunnel_id: TunnelId,
    candidate_id: TunnelCandidateId,
}

impl TunnelCommandBody for TunnelHelloResp {
    const COMMAND_ID: u8 = QuicTunnelCommandId::HelloResp as u8;
}

#[derive(Clone, Debug, RawEncode, RawDecode)]
struct TunnelPing {
    seq: u64,
    send_time: Timestamp,
}

impl TunnelCommandBody for TunnelPing {
    const COMMAND_ID: u8 = QuicTunnelCommandId::Ping as u8;
}

#[derive(Clone, Debug, RawEncode, RawDecode)]
struct TunnelPong {
    seq: u64,
    send_time: Timestamp,
}

impl TunnelCommandBody for TunnelPong {
    const COMMAND_ID: u8 = QuicTunnelCommandId::Pong as u8;
}

#[derive(Clone, Debug, RawEncode, RawDecode)]
struct TunnelOpenChannelReq {
    request_id: u64,
    kind: TunnelChannelKind,
    purpose: TunnelPurpose,
}

impl TunnelCommandBody for TunnelOpenChannelReq {
    const COMMAND_ID: u8 = QuicTunnelCommandId::OpenChannelReq as u8;
}

#[derive(Clone, Debug, RawEncode, RawDecode)]
struct TunnelOpenChannelResp {
    request_id: u64,
    result: TunnelCommandResult,
}

impl TunnelCommandBody for TunnelOpenChannelResp {
    const COMMAND_ID: u8 = QuicTunnelCommandId::OpenChannelResp as u8;
}

#[derive(Clone, Debug, RawEncode, RawDecode)]
struct TunnelControlData {
    payload: Vec<u8>,
}

impl TunnelCommandBody for TunnelControlData {
    const COMMAND_ID: u8 = QuicTunnelCommandId::Data as u8;
}

struct QuicTunnelState {
    last_cmd_recv_at: Instant,
    last_pong_at: Instant,
    pending_open_requests: HashMap<u64, oneshot::Sender<P2pResult<()>>>,
}

pub(crate) struct QuicTunnel {
    socket: quinn::Connection,
    tunnel_id: TunnelId,
    candidate_id: TunnelCandidateId,
    form: TunnelForm,
    is_reverse: bool,
    local_id: P2pId,
    remote_id: P2pId,
    local_ep: Endpoint,
    remote_ep: Endpoint,
    command_write: Arc<AsyncMutex<quinn::SendStream>>,
    command_write_timeout: Duration,
    state: Mutex<QuicTunnelState>,
    activity: Arc<TunnelActivity>,
    self_weak: Weak<QuicTunnel>,
    closed: AtomicBool,
    close_notify: Notify,
    next_request_id: AtomicU64,
    next_ping_seq: AtomicU64,
    bi_accept_started: AtomicBool,
    uni_accept_started: AtomicBool,
    stream_vports: RwLock<Option<ListenVPortsRef>>,
    datagram_vports: RwLock<Option<ListenVPortsRef>>,
    stream_callback: RwLock<Option<IncomingStreamCallback>>,
    datagram_callback: RwLock<Option<IncomingDatagramCallback>>,
    control_streams: ControlStreamRuntime,
}

impl QuicTunnel {
    fn kind_name(kind: TunnelChannelKind) -> &'static str {
        match kind {
            TunnelChannelKind::Stream => "stream",
            TunnelChannelKind::Datagram => "datagram",
        }
    }

    fn log_ctx(&self) -> String {
        format!(
            "tunnel_id={} candidate_id={:?} form={:?} reverse={} local_id={} local_ep={} remote_id={} remote_ep={}",
            self.tunnel_id,
            self.candidate_id,
            self.form,
            self.is_reverse,
            self.local_id,
            self.local_ep,
            self.remote_id,
            self.remote_ep
        )
    }

    pub(crate) async fn connect(
        socket: quinn::Connection,
        tunnel_id: TunnelId,
        candidate_id: TunnelCandidateId,
        is_reverse: bool,
        local_id: P2pId,
        remote_id: P2pId,
        local_ep: Endpoint,
        remote_ep: Endpoint,
    ) -> P2pResult<Arc<Self>> {
        log::debug!(
            "quic tunnel connect start tunnel_id={} candidate_id={:?} reverse={} local_id={} local_ep={} remote_id={} remote_ep={}",
            tunnel_id,
            candidate_id,
            is_reverse,
            local_id,
            local_ep,
            remote_id,
            remote_ep
        );
        let (command_read, mut command_write) =
            Self::init_command_stream(&socket, remote_ep, true).await?;
        Self::write_command(
            &mut command_write,
            TunnelHello {
                tunnel_id,
                candidate_id,
                is_reverse,
            },
        )
        .await?;
        let mut command_read = command_read;
        let hello_resp = Self::read_command::<_, TunnelHelloResp>(
            &mut command_read,
            QuicTunnelCommandId::HelloResp,
            "quic hello resp",
        )
        .await?;
        if hello_resp.tunnel_id != tunnel_id || hello_resp.candidate_id != candidate_id {
            log::warn!(
                "quic tunnel connect hello resp mismatch tunnel_id={} candidate_id={:?} resp_tunnel_id={} resp_candidate_id={:?} local_id={} local_ep={} remote_id={} remote_ep={}",
                tunnel_id,
                candidate_id,
                hello_resp.tunnel_id,
                hello_resp.candidate_id,
                local_id,
                local_ep,
                remote_id,
                remote_ep
            );
            return Err(p2p_err!(
                P2pErrorCode::InvalidData,
                "quic hello resp tunnel key mismatch"
            ));
        }
        let tunnel = Self::new_inner(
            socket,
            tunnel_id,
            candidate_id,
            TunnelForm::Active,
            is_reverse,
            local_id,
            remote_id,
            local_ep,
            remote_ep,
            command_read,
            command_write,
            COMMAND_REQUEST_TIMEOUT,
        );
        log::debug!("quic tunnel connect established {}", tunnel.log_ctx());
        Ok(tunnel)
    }

    pub(crate) async fn accept(
        socket: quinn::Connection,
        local_id: P2pId,
        remote_id: P2pId,
        local_ep: Endpoint,
        remote_ep: Endpoint,
    ) -> P2pResult<Arc<Self>> {
        log::debug!(
            "quic tunnel accept start local_id={} local_ep={} remote_id={} remote_ep={}",
            local_id,
            local_ep,
            remote_id,
            remote_ep
        );
        let (command_read, mut command_write) =
            Self::init_command_stream(&socket, remote_ep, false).await?;
        let mut command_read = command_read;
        let hello = Self::read_command::<_, TunnelHello>(
            &mut command_read,
            QuicTunnelCommandId::Hello,
            "quic hello",
        )
        .await?;
        Self::write_command(
            &mut command_write,
            TunnelHelloResp {
                tunnel_id: hello.tunnel_id,
                candidate_id: hello.candidate_id,
            },
        )
        .await?;
        let tunnel = Self::new_inner(
            socket,
            hello.tunnel_id,
            hello.candidate_id,
            TunnelForm::Passive,
            hello.is_reverse,
            local_id,
            remote_id,
            local_ep,
            remote_ep,
            command_read,
            command_write,
            COMMAND_REQUEST_TIMEOUT,
        );
        log::debug!("quic tunnel accept established {}", tunnel.log_ctx());
        Ok(tunnel)
    }

    fn new_inner(
        socket: quinn::Connection,
        tunnel_id: TunnelId,
        candidate_id: TunnelCandidateId,
        form: TunnelForm,
        is_reverse: bool,
        local_id: P2pId,
        remote_id: P2pId,
        local_ep: Endpoint,
        remote_ep: Endpoint,
        command_read: quinn::RecvStream,
        command_write: quinn::SendStream,
        command_write_timeout: Duration,
    ) -> Arc<Self> {
        let command_write = Arc::new(AsyncMutex::new(command_write));
        let tunnel = Arc::new_cyclic(|weak| Self {
            socket,
            tunnel_id,
            candidate_id,
            form,
            is_reverse,
            local_id,
            remote_id,
            local_ep,
            remote_ep,
            command_write: command_write.clone(),
            command_write_timeout,
            state: Mutex::new(QuicTunnelState {
                last_cmd_recv_at: Instant::now(),
                last_pong_at: Instant::now(),
                pending_open_requests: HashMap::new(),
            }),
            activity: TunnelActivity::new(),
            self_weak: weak.clone(),
            closed: AtomicBool::new(false),
            close_notify: Notify::new(),
            next_request_id: AtomicU64::new(1),
            next_ping_seq: AtomicU64::new(1),
            bi_accept_started: AtomicBool::new(false),
            uni_accept_started: AtomicBool::new(false),
            stream_vports: RwLock::new(None),
            datagram_vports: RwLock::new(None),
            stream_callback: RwLock::new(None),
            datagram_callback: RwLock::new(None),
            control_streams: ControlStreamRuntime::new(
                matches!(form, TunnelForm::Active | TunnelForm::Proxy),
                Arc::new(QuicControlDataSender {
                    command_write,
                    tunnel: weak.clone(),
                    write_timeout: command_write_timeout,
                }),
            ),
        });
        Self::start_loops(tunnel.clone(), command_read);
        tunnel
    }

    async fn init_command_stream(
        socket: &quinn::Connection,
        remote_ep: Endpoint,
        active: bool,
    ) -> P2pResult<(quinn::RecvStream, quinn::SendStream)> {
        if active {
            log::debug!("quic tunnel open command stream remote_ep={}", remote_ep);
            let (send, recv) = socket.open_bi().await.map_err(into_p2p_err!(
                P2pErrorCode::ConnectFailed,
                "quic open command stream to {} failed",
                remote_ep
            ))?;
            Ok((recv, send))
        } else {
            log::debug!("quic tunnel accept command stream remote_ep={}", remote_ep);
            let (send, recv) = socket.accept_bi().await.map_err(into_p2p_err!(
                P2pErrorCode::IoError,
                "quic accept command stream from {} failed",
                remote_ep
            ))?;
            Ok((recv, send))
        }
    }

    fn start_loops(this: Arc<Self>, command_read: quinn::RecvStream) {
        let recv_tunnel = this.clone();
        Executor::spawn_ok(async move {
            recv_tunnel.command_recv_loop(command_read).await;
        });

        let heartbeat_tunnel = this.clone();
        Executor::spawn_ok(async move {
            heartbeat_tunnel.heartbeat_loop().await;
        });
    }

    fn start_bi_accept_loop_if_needed(&self) {
        if self
            .bi_accept_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }

        let Some(this) = self.self_weak.upgrade() else {
            self.bi_accept_started.store(false, Ordering::SeqCst);
            return;
        };
        Executor::spawn_ok(async move {
            this.bi_accept_loop().await;
        });
    }

    fn start_uni_accept_loop_if_needed(&self) {
        if self
            .uni_accept_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }

        let Some(this) = self.self_weak.upgrade() else {
            self.uni_accept_started.store(false, Ordering::SeqCst);
            return;
        };
        Executor::spawn_ok(async move {
            this.uni_accept_loop().await;
        });
    }

    fn close_with_error(&self, code: P2pErrorCode, message: String) {
        self.activity.retire();
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        *self.stream_callback.write().unwrap() = None;
        *self.datagram_callback.write().unwrap() = None;
        self.control_streams
            .close_all(P2pError::new(code, message.clone()));
        log::warn!(
            "quic tunnel closing {} code={:?} message={}",
            self.log_ctx(),
            code,
            message
        );
        self.socket.close(0_u32.into(), message.as_bytes());
        let pending = {
            let mut state = self.state.lock().unwrap();
            state.pending_open_requests.drain().collect::<Vec<_>>()
        };
        for (_, tx) in pending {
            let _ = tx.send(Err(P2pError::new(code, message.clone())));
        }
        self.close_notify.notify_waiters();
    }

    fn current_stream_callback(&self) -> Option<IncomingStreamCallback> {
        self.stream_callback.read().unwrap().clone()
    }

    fn current_datagram_callback(&self) -> Option<IncomingDatagramCallback> {
        self.datagram_callback.read().unwrap().clone()
    }

    async fn send_command<T>(&self, body: T) -> P2pResult<()>
    where
        T: TunnelCommandBody,
    {
        if self.is_closed() {
            return Err(p2p_err!(P2pErrorCode::Interrupted, "quic tunnel closed"));
        }
        let cmd = TunnelCommand::<T>::new(body)?;
        let result = {
            let mut write = self.command_write.lock().await;
            match runtime::timeout(
                self.command_write_timeout,
                write_tunnel_command(&mut *write, &cmd),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => Err(p2p_err!(P2pErrorCode::Timeout, "quic command write timeout")),
            }
        };
        if let Err(err) = &result {
            if matches!(err.code(), P2pErrorCode::IoError | P2pErrorCode::Timeout) {
                self.close_with_error(err.code(), format!("quic command send failed: {:?}", err));
            }
        }
        result
    }

    async fn write_command<T>(write: &mut quinn::SendStream, body: T) -> P2pResult<()>
    where
        T: TunnelCommandBody,
    {
        let cmd = TunnelCommand::<T>::new(body)?;
        write_tunnel_command(write, &cmd).await
    }

    async fn read_command<R, T>(
        read: &mut R,
        expected_id: QuicTunnelCommandId,
        label: &str,
    ) -> P2pResult<T>
    where
        R: runtime::AsyncRead + Unpin,
        T: TunnelCommandBody,
    {
        let header = read_tunnel_command_header(read)
            .await
            .map_err(into_p2p_err!(
                P2pErrorCode::InvalidData,
                "{} read header failed",
                label
            ))?;
        if header.command_id != expected_id as u8 {
            return Err(p2p_err!(
                P2pErrorCode::InvalidData,
                "{} unexpected command id {} expect {}",
                label,
                header.command_id,
                expected_id as u8
            ));
        }
        Ok(read_tunnel_command_body::<_, T>(read, header).await?.body)
    }

    async fn write_channel_command<W, T>(write: &mut W, body: T) -> P2pResult<()>
    where
        W: runtime::AsyncWrite + Unpin,
        T: TunnelCommandBody,
    {
        let cmd = TunnelCommand::<T>::new(body)?;
        write_tunnel_command(write, &cmd).await
    }

    async fn read_channel_command<R, T>(
        read: &mut R,
        expected_id: QuicTunnelCommandId,
        label: &str,
    ) -> P2pResult<T>
    where
        R: runtime::AsyncRead + Unpin,
        T: TunnelCommandBody,
    {
        let header = read_tunnel_command_header(read).await?;
        let Some(command_id) = QuicTunnelCommandId::from_u8(header.command_id) else {
            return Err(p2p_err!(
                P2pErrorCode::InvalidData,
                "unknown quic {} command id {}",
                label,
                header.command_id
            ));
        };
        if command_id != expected_id {
            return Err(p2p_err!(
                P2pErrorCode::InvalidData,
                "unexpected quic {} command id {:?}, expect {:?}",
                label,
                command_id,
                expected_id
            ));
        }
        Ok(read_tunnel_command_body::<_, T>(read, header).await?.body)
    }

    fn handle_decode_error(&self, message: &str, err: crate::error::P2pError) {
        self.close_with_error(P2pErrorCode::InvalidData, format!("{}: {:?}", message, err));
    }

    fn listen_vports(&self, kind: TunnelChannelKind) -> Option<ListenVPortsRef> {
        match kind {
            TunnelChannelKind::Stream => self.stream_vports.read().unwrap().clone(),
            TunnelChannelKind::Datagram => self.datagram_vports.read().unwrap().clone(),
        }
    }

    fn next_request_id(&self) -> u64 {
        self.next_request_id.fetch_add(1, Ordering::SeqCst)
    }

    fn record_command_recv(&self) {
        self.state.lock().unwrap().last_cmd_recv_at = Instant::now();
    }

    fn record_pong(&self) {
        self.state.lock().unwrap().last_pong_at = Instant::now();
    }

    async fn command_recv_loop(self: Arc<Self>, mut command_read: quinn::RecvStream) {
        log::debug!("quic command recv loop start {}", self.log_ctx());
        loop {
            if self.is_closed() {
                break;
            }
            let header = match read_tunnel_command_header(&mut command_read).await {
                Ok(header) => header,
                Err(err) => {
                    self.close_with_error(
                        P2pErrorCode::Interrupted,
                        format!("quic command recv failed: {:?}", err),
                    );
                    break;
                }
            };
            self.record_command_recv();
            let Some(command_id) = QuicTunnelCommandId::from_u8(header.command_id) else {
                self.close_with_error(
                    P2pErrorCode::InvalidData,
                    format!("unknown quic tunnel command id {}", header.command_id),
                );
                break;
            };
            match command_id {
                QuicTunnelCommandId::Hello | QuicTunnelCommandId::HelloResp => {
                    self.close_with_error(
                        P2pErrorCode::InvalidData,
                        "quic command stream should not carry tunnel hello after init".to_owned(),
                    );
                    break;
                }
                QuicTunnelCommandId::Ping => {
                    let ping =
                        match read_tunnel_command_body::<_, TunnelPing>(&mut command_read, header)
                            .await
                        {
                            Ok(command) => command.body,
                            Err(err) => {
                                self.handle_decode_error("quic decode ping failed", err);
                                break;
                            }
                        };
                    let _ = self
                        .send_command(TunnelPong {
                            seq: ping.seq,
                            send_time: ping.send_time,
                        })
                        .await;
                }
                QuicTunnelCommandId::Pong => {
                    if let Err(err) =
                        read_tunnel_command_body::<_, TunnelPong>(&mut command_read, header).await
                    {
                        self.handle_decode_error("quic decode pong failed", err);
                        break;
                    }
                    self.record_pong();
                }
                QuicTunnelCommandId::OpenChannelReq => {
                    self.close_with_error(
                        P2pErrorCode::InvalidData,
                        "quic command stream should not carry OpenChannelReq".to_owned(),
                    );
                    break;
                }
                QuicTunnelCommandId::OpenChannelResp => {
                    let resp = match read_tunnel_command_body::<_, TunnelOpenChannelResp>(
                        &mut command_read,
                        header,
                    )
                    .await
                    {
                        Ok(command) => command.body,
                        Err(err) => {
                            self.handle_decode_error("quic decode open channel resp failed", err);
                            break;
                        }
                    };
                    if let Some(tx) = self
                        .state
                        .lock()
                        .unwrap()
                        .pending_open_requests
                        .remove(&resp.request_id)
                    {
                        log::debug!(
                            "quic open resp {} request_id={} result={:?}",
                            self.log_ctx(),
                            resp.request_id,
                            resp.result
                        );
                        let result = if resp.result == TunnelCommandResult::Success {
                            Ok(())
                        } else {
                            Err(resp.result.into_p2p_error(format!(
                                "quic open channel rejected request {} result {:?}",
                                resp.request_id, resp.result
                            )))
                        };
                        let _ = tx.send(result);
                    } else {
                        log::warn!(
                            "quic open resp missing pending request {} request_id={} result={:?}",
                            self.log_ctx(),
                            resp.request_id,
                            resp.result
                        );
                    }
                }
                QuicTunnelCommandId::Data => {
                    let data = match read_tunnel_command_body::<_, TunnelControlData>(
                        &mut command_read,
                        header,
                    )
                    .await
                    {
                        Ok(command) => command.body,
                        Err(err) => {
                            self.handle_decode_error("quic decode control data failed", err);
                            break;
                        }
                    };
                    if let Err(err) = self.control_streams.on_data(data.payload).await {
                        self.handle_decode_error("quic handle control data failed", err);
                        break;
                    }
                }
            }
        }
        log::debug!("quic command recv loop stop {}", self.log_ctx());
    }

    async fn heartbeat_loop(self: Arc<Self>) {
        log::debug!("quic heartbeat loop start {}", self.log_ctx());
        loop {
            runtime::sleep(COMMAND_HEARTBEAT_INTERVAL).await;
            if self.is_closed() {
                break;
            }
            let (last_cmd_recv_at, last_pong_at) = {
                let state = self.state.lock().unwrap();
                (state.last_cmd_recv_at, state.last_pong_at)
            };
            let now = Instant::now();
            if now.duration_since(last_cmd_recv_at) > COMMAND_HEARTBEAT_TIMEOUT
                && now.duration_since(last_pong_at) > COMMAND_HEARTBEAT_TIMEOUT
            {
                log::warn!(
                    "quic heartbeat timeout {} last_cmd_recv_elapsed_ms={} last_pong_elapsed_ms={}",
                    self.log_ctx(),
                    now.duration_since(last_cmd_recv_at).as_millis(),
                    now.duration_since(last_pong_at).as_millis()
                );
                self.close_with_error(
                    P2pErrorCode::Interrupted,
                    "quic command heartbeat timeout".to_owned(),
                );
                break;
            }
            if now.duration_since(last_cmd_recv_at) >= COMMAND_HEARTBEAT_INTERVAL {
                let seq = self.next_ping_seq.fetch_add(1, Ordering::SeqCst);
                if let Err(err) = self.send_command(TunnelPing { seq, send_time: 0 }).await {
                    log::debug!(
                        "quic heartbeat ping send failed {} seq={} err={:?}",
                        self.log_ctx(),
                        seq,
                        err
                    );
                    break;
                }
            }
        }
        log::debug!("quic heartbeat loop stop {}", self.log_ctx());
    }

    async fn bi_accept_loop(self: Arc<Self>) {
        log::debug!("quic bi accept loop start {}", self.log_ctx());
        loop {
            if self.is_closed() {
                break;
            }
            let accepted = self.socket.accept_bi().await;
            let (send, recv) = match accepted {
                Ok(stream) => stream,
                Err(err) => {
                    self.close_with_error(
                        P2pErrorCode::Interrupted,
                        format!("quic accept bi failed: {:?}", err),
                    );
                    break;
                }
            };
            log::debug!("quic bi accepted raw stream {}", self.log_ctx());
            let tunnel = self.clone();
            Executor::spawn_ok(async move {
                if let Err(err) = tunnel.handle_incoming_stream_open(send, recv).await {
                    log::warn!("quic incoming stream open failed: {:?}", err);
                }
            });
        }
        log::debug!("quic bi accept loop stop {}", self.log_ctx());
    }

    async fn uni_accept_loop(self: Arc<Self>) {
        log::debug!("quic uni accept loop start {}", self.log_ctx());
        loop {
            if self.is_closed() {
                break;
            }
            let recv = match self.socket.accept_uni().await {
                Ok(recv) => recv,
                Err(err) => {
                    self.close_with_error(
                        P2pErrorCode::Interrupted,
                        format!("quic accept uni failed: {:?}", err),
                    );
                    break;
                }
            };
            log::debug!("quic uni accepted raw stream {}", self.log_ctx());
            let tunnel = self.clone();
            Executor::spawn_ok(async move {
                if let Err(err) = tunnel.handle_incoming_datagram_open(recv).await {
                    log::warn!("quic incoming datagram open failed: {:?}", err);
                }
            });
        }
        log::debug!("quic uni accept loop stop {}", self.log_ctx());
    }

    fn incoming_open_result(
        &self,
        kind: TunnelChannelKind,
        purpose: &TunnelPurpose,
    ) -> TunnelCommandResult {
        let Some(vports) = self.listen_vports(kind) else {
            return TunnelCommandResult::ListenerClosed;
        };

        if !vports.is_listen(purpose) {
            return TunnelCommandResult::PortNotListen;
        }

        TunnelCommandResult::Success
    }

    async fn handle_incoming_stream_open(
        self: Arc<Self>,
        mut send: quinn::SendStream,
        mut recv: quinn::RecvStream,
    ) -> P2pResult<()> {
        let req = match Self::read_channel_command::<_, TunnelOpenChannelReq>(
            &mut recv,
            QuicTunnelCommandId::OpenChannelReq,
            "stream open req",
        )
        .await
        {
            Ok(req) => req,
            Err(err) => {
                self.close_with_error(
                    P2pErrorCode::InvalidData,
                    format!("quic decode stream open req failed: {:?}", err),
                );
                return Err(err);
            }
        };
        log::debug!(
            "quic incoming stream open req {} request_id={} kind={:?} purpose={}",
            self.log_ctx(),
            req.request_id,
            req.kind,
            req.purpose
        );

        let result = if req.kind != TunnelChannelKind::Stream {
            TunnelCommandResult::InvalidParam
        } else {
            self.incoming_open_result(req.kind, &req.purpose)
        };

        if result != TunnelCommandResult::Success {
            log::warn!(
                "quic incoming stream open rejected {} request_id={} purpose={} result={:?}",
                self.log_ctx(),
                req.request_id,
                req.purpose,
                result
            );
            let _ = Self::write_channel_command(
                &mut send,
                TunnelOpenChannelResp {
                    request_id: req.request_id,
                    result,
                },
            )
            .await;
            return Err(p2p_err!(
                P2pErrorCode::InvalidParam,
                "quic incoming stream open rejected result={:?}",
                result
            ));
        }

        if self.is_closed() {
            log::warn!(
                "quic incoming stream open tunnel closed {} request_id={} purpose={}",
                self.log_ctx(),
                req.request_id,
                req.purpose
            );
            let _ = Self::write_channel_command(
                &mut send,
                TunnelOpenChannelResp {
                    request_id: req.request_id,
                    result: TunnelCommandResult::ListenerClosed,
                },
            )
            .await;
            return Err(p2p_err!(
                P2pErrorCode::Interrupted,
                "quic incoming stream open tunnel closed"
            ));
        }
        let Some(callback) = self.current_stream_callback() else {
            log::warn!(
                "quic incoming stream open callback closed {} request_id={} purpose={}",
                self.log_ctx(),
                req.request_id,
                req.purpose
            );
            let _ = Self::write_channel_command(
                &mut send,
                TunnelOpenChannelResp {
                    request_id: req.request_id,
                    result: TunnelCommandResult::ListenerClosed,
                },
            )
            .await;
            return Err(p2p_err!(
                P2pErrorCode::Interrupted,
                "quic incoming stream open callback closed"
            ));
        };

        let pending = match self.activity.begin_pending() {
            Ok(pending) => pending,
            Err(err) => {
                let _ = Self::write_channel_command(
                    &mut send,
                    TunnelOpenChannelResp {
                        request_id: req.request_id,
                        result: TunnelCommandResult::Retired,
                    },
                )
                .await;
                return Err(err);
            }
        };

        if Self::write_channel_command(
            &mut send,
            TunnelOpenChannelResp {
                request_id: req.request_id,
                result: TunnelCommandResult::Success,
            },
        )
        .await
        .is_err()
        {
            log::warn!(
                "quic incoming stream open ack write failed {} request_id={} purpose={}",
                self.log_ctx(),
                req.request_id,
                req.purpose
            );
            return Err(p2p_err!(
                P2pErrorCode::Interrupted,
                "quic incoming stream open ack write failed"
            ));
        }

        log::debug!(
            "quic incoming stream open accepted {} request_id={} purpose={}",
            self.log_ctx(),
            req.request_id,
            req.purpose
        );
        let (read, write) = pending.promote_stream(Box::pin(recv), Box::pin(send))?;
        callback(Ok((req.purpose, read, write))).await;
        Ok(())
    }

    async fn handle_incoming_datagram_open(
        self: Arc<Self>,
        mut recv: quinn::RecvStream,
    ) -> P2pResult<()> {
        let req = match Self::read_channel_command::<_, TunnelOpenChannelReq>(
            &mut recv,
            QuicTunnelCommandId::OpenChannelReq,
            "datagram open req",
        )
        .await
        {
            Ok(req) => req,
            Err(err) => {
                self.close_with_error(
                    P2pErrorCode::InvalidData,
                    format!("quic decode datagram open req failed: {:?}", err),
                );
                return Err(err);
            }
        };
        log::debug!(
            "quic incoming datagram open req {} request_id={} kind={:?} purpose={}",
            self.log_ctx(),
            req.request_id,
            req.kind,
            req.purpose
        );

        let result = if req.kind != TunnelChannelKind::Datagram {
            TunnelCommandResult::InvalidParam
        } else {
            self.incoming_open_result(req.kind, &req.purpose)
        };

        if result != TunnelCommandResult::Success {
            log::warn!(
                "quic incoming datagram open rejected {} request_id={} purpose={} result={:?}",
                self.log_ctx(),
                req.request_id,
                req.purpose,
                result
            );
        } else {
            if self.is_closed() {
                log::warn!(
                    "quic incoming datagram open tunnel closed {} request_id={} purpose={}",
                    self.log_ctx(),
                    req.request_id,
                    req.purpose
                );
                let _ = self
                    .send_command(TunnelOpenChannelResp {
                        request_id: req.request_id,
                        result: TunnelCommandResult::ListenerClosed,
                    })
                    .await;
                return Err(p2p_err!(
                    P2pErrorCode::Interrupted,
                    "quic incoming datagram open tunnel closed"
                ));
            }
            let Some(callback) = self.current_datagram_callback() else {
                log::warn!(
                    "quic incoming datagram open callback closed {} request_id={} purpose={}",
                    self.log_ctx(),
                    req.request_id,
                    req.purpose
                );
                let _ = self
                    .send_command(TunnelOpenChannelResp {
                        request_id: req.request_id,
                        result: TunnelCommandResult::ListenerClosed,
                    })
                    .await;
                return Err(p2p_err!(
                    P2pErrorCode::Interrupted,
                    "quic incoming datagram open callback closed"
                ));
            };
            let pending = match self.activity.begin_pending() {
                Ok(pending) => pending,
                Err(err) => {
                    let _ = self
                        .send_command(TunnelOpenChannelResp {
                            request_id: req.request_id,
                            result: TunnelCommandResult::Retired,
                        })
                        .await;
                    return Err(err);
                }
            };
            log::debug!(
                "quic incoming datagram open accepted {} request_id={} purpose={}",
                self.log_ctx(),
                req.request_id,
                req.purpose
            );
            let purpose = req.purpose.clone();
            self.send_command(TunnelOpenChannelResp {
                request_id: req.request_id,
                result,
            })
            .await?;
            let read = pending.promote_datagram_read(Box::pin(recv))?;
            callback(Ok((purpose, read))).await;
            return Ok(());
        }
        let _ = self
            .send_command(TunnelOpenChannelResp {
                request_id: req.request_id,
                result,
            })
            .await;
        if result == TunnelCommandResult::Success {
            Ok(())
        } else {
            Err(p2p_err!(
                P2pErrorCode::InvalidParam,
                "quic incoming datagram open rejected result={:?}",
                result
            ))
        }
    }

    fn begin_open_channel(&self) -> (u64, oneshot::Receiver<P2pResult<()>>) {
        let request_id = self.next_request_id();
        let (tx, rx) = oneshot::channel();
        self.state
            .lock()
            .unwrap()
            .pending_open_requests
            .insert(request_id, tx);
        (request_id, rx)
    }

    async fn wait_open_channel(
        &self,
        request_id: u64,
        rx: oneshot::Receiver<P2pResult<()>>,
    ) -> P2pResult<()> {
        let result = match runtime::timeout(COMMAND_REQUEST_TIMEOUT, async move { rx.await }).await
        {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                self.state
                    .lock()
                    .unwrap()
                    .pending_open_requests
                    .remove(&request_id);
                return Err(p2p_err!(
                    P2pErrorCode::Interrupted,
                    "quic open channel interrupted"
                ));
            }
            Err(_) => {
                self.state
                    .lock()
                    .unwrap()
                    .pending_open_requests
                    .remove(&request_id);
                self.close_with_error(
                    P2pErrorCode::Timeout,
                    format!("quic open datagram timeout request {}", request_id),
                );
                return Err(p2p_err!(P2pErrorCode::Timeout, "quic open channel timeout"));
            }
        }?;
        self.state
            .lock()
            .unwrap()
            .pending_open_requests
            .remove(&request_id);
        let _ = result;
        log::debug!(
            "quic open {} completed {} request_id={}",
            Self::kind_name(TunnelChannelKind::Datagram),
            self.log_ctx(),
            request_id
        );
        Ok(())
    }
}

#[async_trait::async_trait]
impl Tunnel for QuicTunnel {
    fn tunnel_id(&self) -> TunnelId {
        self.tunnel_id
    }

    fn candidate_id(&self) -> TunnelCandidateId {
        self.candidate_id
    }

    fn form(&self) -> TunnelForm {
        self.form
    }

    fn is_reverse(&self) -> bool {
        self.is_reverse
    }

    fn protocol(&self) -> Protocol {
        Protocol::Quic
    }

    fn local_id(&self) -> P2pId {
        self.local_id.clone()
    }

    fn remote_id(&self) -> P2pId {
        self.remote_id.clone()
    }

    fn local_ep(&self) -> Option<Endpoint> {
        Some(self.local_ep)
    }

    fn remote_ep(&self) -> Option<Endpoint> {
        Some(self.remote_ep)
    }

    fn state(&self) -> TunnelState {
        if self.is_closed() || self.socket.close_reason().is_some() {
            TunnelState::Closed
        } else {
            TunnelState::Connected
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || self.socket.close_reason().is_some()
    }

    fn close(&self) -> P2pResult<()> {
        self.close_with_error(P2pErrorCode::Interrupted, "tunnel closed".to_owned());
        Ok(())
    }

    fn try_retire_idle(&self, now: Instant, idle_timeout: Duration) -> bool {
        self.activity.try_retire_idle(now, idle_timeout)
    }

    fn latest_business_activity_at(&self) -> Option<Instant> {
        self.activity.latest_business_activity_at()
    }

    async fn listen_stream(
        &self,
        vports: ListenVPortsRef,
        callback: IncomingStreamCallback,
    ) -> P2pResult<()> {
        self.activity.ensure_live()?;
        if self.is_closed() {
            return Err(p2p_err!(P2pErrorCode::Interrupted, "quic tunnel closed"));
        }
        *self.stream_vports.write().unwrap() = Some(vports);
        *self.stream_callback.write().unwrap() = Some(callback);
        log::debug!("quic listen stream registered {}", self.log_ctx());
        self.start_bi_accept_loop_if_needed();
        Ok(())
    }

    async fn listen_datagram(
        &self,
        vports: ListenVPortsRef,
        callback: IncomingDatagramCallback,
    ) -> P2pResult<()> {
        self.activity.ensure_live()?;
        if self.is_closed() {
            return Err(p2p_err!(P2pErrorCode::Interrupted, "quic tunnel closed"));
        }
        *self.datagram_vports.write().unwrap() = Some(vports);
        *self.datagram_callback.write().unwrap() = Some(callback);
        log::debug!("quic listen datagram registered {}", self.log_ctx());
        self.start_uni_accept_loop_if_needed();
        Ok(())
    }

    async fn listen_control_stream(
        &self,
        purposes: ListenVPortsRef,
        callback: IncomingControlStreamCallback,
    ) -> P2pResult<()> {
        self.activity.ensure_live()?;
        if self.is_closed() {
            return Err(p2p_err!(P2pErrorCode::Interrupted, "quic tunnel closed"));
        }
        let activity = self.activity.clone();
        let prepare: IncomingControlStreamPrepare =
            Arc::new(move |stream| activity.track_stream_result(Ok(stream)));
        self.control_streams
            .listen_with_prepare(purposes, callback, Some(prepare))
            .await
    }

    async fn open_stream(
        &self,
        purpose: TunnelPurpose,
    ) -> P2pResult<(TunnelStreamRead, TunnelStreamWrite)> {
        let pending = self.activity.begin_pending()?;
        let purpose_for_log = purpose.clone();
        log::debug!(
            "quic open stream start {} purpose={}",
            self.log_ctx(),
            purpose_for_log
        );
        let (mut send, recv) = match self.socket.open_bi().await {
            Ok(stream) => stream,
            Err(err) => {
                log::warn!(
                    "quic open stream open_bi failed {} purpose={} err={:?}",
                    self.log_ctx(),
                    purpose_for_log,
                    err
                );
                return Err(into_p2p_err!(
                    P2pErrorCode::ConnectFailed,
                    "quic to {} open bi failed",
                    self.remote_ep
                )(err));
            }
        };
        let request_id = self.next_request_id();
        if let Err(err) = Self::write_channel_command(
            &mut send,
            TunnelOpenChannelReq {
                request_id,
                kind: TunnelChannelKind::Stream,
                purpose,
            },
        )
        .await
        {
            log::warn!(
                "quic open stream write req failed {} request_id={} purpose={} err={:?}",
                self.log_ctx(),
                request_id,
                purpose_for_log,
                err
            );
            return Err(err);
        }
        log::debug!(
            "quic open stream req sent {} request_id={} purpose={}",
            self.log_ctx(),
            request_id,
            purpose_for_log
        );
        let mut recv = recv;
        let resp = runtime::timeout(
            COMMAND_REQUEST_TIMEOUT,
            Self::read_channel_command::<_, TunnelOpenChannelResp>(
                &mut recv,
                QuicTunnelCommandId::OpenChannelResp,
                "stream open resp",
            ),
        )
        .await
        .map_err(|_| {
            log::warn!(
                "quic open stream wait resp timeout {} request_id={} purpose={}",
                self.log_ctx(),
                request_id,
                purpose_for_log
            );
            self.close_with_error(
                P2pErrorCode::Timeout,
                format!(
                    "quic open stream timeout request_id={} purpose={}",
                    request_id, purpose_for_log
                ),
            );
            p2p_err!(P2pErrorCode::Timeout, "quic open stream timeout")
        })??;
        if resp.request_id != request_id {
            log::warn!(
                "quic open stream resp mismatch {} request_id={} resp_request_id={} purpose={}",
                self.log_ctx(),
                request_id,
                resp.request_id,
                purpose_for_log
            );
            return Err(p2p_err!(
                P2pErrorCode::InvalidData,
                "quic open stream resp request_id mismatch"
            ));
        }
        if resp.result != TunnelCommandResult::Success {
            log::warn!(
                "quic open stream rejected {} request_id={} purpose={} result={:?}",
                self.log_ctx(),
                request_id,
                purpose_for_log,
                resp.result
            );
            return Err(resp.result.into_p2p_error(format!(
                "quic open stream rejected request {} result {:?}",
                request_id, resp.result
            )));
        }
        log::debug!(
            "quic open stream success {} request_id={} purpose={}",
            self.log_ctx(),
            request_id,
            purpose_for_log
        );
        pending.promote_stream(Box::pin(recv), Box::pin(send))
    }

    async fn open_datagram(&self, purpose: TunnelPurpose) -> P2pResult<TunnelDatagramWrite> {
        let pending = self.activity.begin_pending()?;
        let purpose_for_log = purpose.clone();
        log::debug!(
            "quic open datagram start {} purpose={}",
            self.log_ctx(),
            purpose_for_log
        );
        let mut send = match self.socket.open_uni().await {
            Ok(send) => send,
            Err(err) => {
                log::warn!(
                    "quic open datagram open_uni failed {} purpose={} err={:?}",
                    self.log_ctx(),
                    purpose_for_log,
                    err
                );
                return Err(into_p2p_err!(
                    P2pErrorCode::ConnectFailed,
                    "quic to {} open uni failed",
                    self.remote_ep
                )(err));
            }
        };
        let (request_id, rx) = self.begin_open_channel();
        if let Err(err) = Self::write_channel_command(
            &mut send,
            TunnelOpenChannelReq {
                request_id,
                kind: TunnelChannelKind::Datagram,
                purpose,
            },
        )
        .await
        {
            log::warn!(
                "quic open datagram write req failed {} request_id={} purpose={} err={:?}",
                self.log_ctx(),
                request_id,
                purpose_for_log,
                err
            );
            self.state
                .lock()
                .unwrap()
                .pending_open_requests
                .remove(&request_id);
            return Err(err);
        }
        log::debug!(
            "quic open datagram req sent {} request_id={} purpose={}",
            self.log_ctx(),
            request_id,
            purpose_for_log
        );
        self.wait_open_channel(request_id, rx).await?;
        pending.promote_datagram(Box::pin(send))
    }

    async fn open_control_stream(
        &self,
        purpose: TunnelPurpose,
    ) -> P2pResult<(TunnelStreamRead, TunnelStreamWrite)> {
        let pending = self.activity.begin_pending()?;
        if self.is_closed() {
            return Err(p2p_err!(P2pErrorCode::Interrupted, "quic tunnel closed"));
        }
        let (read, write) = self.control_streams.open(purpose).await?;
        pending.promote_stream(read, write)
    }
}
