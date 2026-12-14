use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::future::{pending, Future};
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::{stream, Stream, StreamExt};
use prost::Message as _;
use tokio::sync::{broadcast, mpsc, Notify};
use tokio::time::{sleep, sleep_until, timeout, Instant};

use crate::client::{Client, ClientEvent};
use crate::errors::Error;
use crate::mapping::{session_ref_from_proto, session_ref_to_proto};
use crate::proto;
use crate::types::{
    Packet, RelayConfig, RelayEnvelope, RelayError, RelayKind, RelayOrphan, RelayState,
    Reliability, SessionRef, UserRef, RELAY_ERROR_CLIENT_CLOSED, RELAY_ERROR_CLOSE_TIMEOUT,
    RELAY_ERROR_IDLE_TIMEOUT, RELAY_ERROR_MAX_RETRANSMIT, RELAY_ERROR_NOT_CONNECTED,
    RELAY_ERROR_OPEN_TIMEOUT, RELAY_ERROR_PROTOCOL, RELAY_ERROR_RECEIVE_OVERFLOW,
    RELAY_ERROR_RECEIVE_TIMEOUT, RELAY_ERROR_REMOTE_CLOSE, RELAY_ERROR_SEND_TIMEOUT,
};
use crate::validation::{validate_session_ref, validate_user_ref};

const RECEIVE_CAPACITY: usize = 64;
const ACCEPTANCE_LIMIT: usize = 64;
type Result<T> = std::result::Result<T, RelayError>;
type CloseCallback = Box<dyn Fn(Option<RelayError>) + Send>;

fn relay_error(error: Error) -> RelayError {
    let code = match &error {
        Error::Server(e) => &e.code,
        Error::Closed(_) => RELAY_ERROR_CLIENT_CLOSED,
        Error::Disconnected(_) | Error::NotConnected(_) => RELAY_ERROR_NOT_CONNECTED,
        _ => RELAY_ERROR_PROTOCOL,
    };
    RelayError::new(code, error.to_string())
}

fn not_connected() -> RelayError {
    RelayError::new(RELAY_ERROR_NOT_CONNECTED, "connection not open")
}

fn client_closed() -> RelayError {
    RelayError::new(RELAY_ERROR_CLIENT_CLOSED, "connection closed")
}

fn decode(data: &[u8]) -> Option<RelayEnvelope> {
    let pb = proto::RelayEnvelope::decode(data).ok()?;
    if pb.relay_id.is_empty() {
        return None;
    }
    let kind = match pb.kind() {
        proto::RelayKind::Open => RelayKind::Open,
        proto::RelayKind::OpenAck => RelayKind::OpenAck,
        proto::RelayKind::Data => RelayKind::Data,
        proto::RelayKind::Ack => RelayKind::Ack,
        proto::RelayKind::Close => RelayKind::Close,
        proto::RelayKind::Ping => RelayKind::Ping,
        proto::RelayKind::Error => RelayKind::Error,
        proto::RelayKind::Unspecified => return None,
    };
    Some(RelayEnvelope {
        relay_id: pb.relay_id,
        kind,
        sender_session: session_ref_from_proto(pb.sender_session.as_ref()).unwrap_or_default(),
        target_session: session_ref_from_proto(pb.target_session.as_ref()).unwrap_or_default(),
        seq: pb.seq,
        ack_seq: pb.ack_seq,
        payload: pb.payload.to_vec(),
        sent_at_ms: pb.sent_at_ms,
    })
}

// DATA 的受理与端到端 ACK 可按任意顺序到达。两者都完成才移除该帧，
// 因此最小未完成序号也能精确界定每个 flush 的等待范围。
struct Frame {
    data: Vec<u8>,
    retries: u32,
    retry_at: Option<Instant>, // None 表示 RPC 仍在途
}

#[derive(Default)]
struct Outbound {
    queue: VecDeque<Vec<u8>>,
    sent: u64,
    acked: u64,
    frames: BTreeMap<u64, Frame>,
    active: usize,
}

impl Outbound {
    fn acknowledge(&mut self, seq: u64) {
        if seq > self.acked && seq <= self.sent {
            self.acked = seq;
            self.frames
                .retain(|&n, frame| n > seq || frame.retry_at.is_none());
        }
    }

    fn accepted(&mut self, seq: u64, cfg: &RelayConfig) {
        self.active -= 1;
        if seq <= self.acked || cfg.reliability == Reliability::BestEffort {
            self.frames.remove(&seq);
        } else if let Some(frame) = self.frames.get_mut(&seq) {
            frame.retry_at = Some(Instant::now() + Duration::from_millis(cfg.ack_timeout_ms));
        }
    }

    fn flushed(&self, target: u64) -> bool {
        self.sent >= target && self.frames.range(..=target).next().is_none()
    }

    // 首发和重传共享 RPC 并发额度。窗口只约束未 ACK 的序号，不能替代该额度。
    fn next(&mut self, cfg: &RelayConfig, wake: &mut Option<Instant>) -> Result<Option<Write>> {
        let reliable = cfg.reliability != Reliability::BestEffort;
        let limit = if reliable {
            (cfg.window_size as usize).min(ACCEPTANCE_LIMIT)
        } else {
            1
        };
        if self.active >= limit {
            return Ok(None);
        }
        let now = Instant::now();
        for (&seq, frame) in &mut self.frames {
            let Some(at) = frame.retry_at else { continue };
            if at > now {
                *wake = Some(wake.map_or(at, |t| t.min(at)));
                continue;
            }
            if frame.retries >= cfg.max_retransmits {
                return Err(RelayError::new(
                    RELAY_ERROR_MAX_RETRANSMIT,
                    "max retransmits exceeded",
                ));
            }
            frame.retries += 1;
            frame.retry_at = None;
            self.active += 1;
            return Ok(Some(Write::data(seq, frame.data.clone())));
        }
        if reliable && self.sent - self.acked >= cfg.window_size {
            return Ok(None);
        }
        let Some(data) = self.queue.pop_front() else {
            return Ok(None);
        };
        self.sent += 1;
        self.active += 1;
        self.frames.insert(
            self.sent,
            Frame {
                data: data.clone(),
                retries: 0,
                retry_at: None,
            },
        );
        Ok(Some(Write::data(self.sent, data)))
    }
}

#[derive(Default)]
struct Inbound {
    // ready 是应用可读队列。backlog 和 reorder 只占用接收预算，不能提前 ACK。
    ready: VecDeque<Vec<u8>>,
    backlog: VecDeque<(u64, Vec<u8>)>,
    reorder: BTreeMap<u64, Vec<u8>>,
    contiguous: u64,
    delivered: u64,
    unordered: BTreeSet<u64>,
    pending_ack: Option<u64>,
    sending_ack: bool,
    broadcast: Option<broadcast::Sender<Vec<u8>>>,
    pull: bool,
    terminal: Option<RelayError>,
}

impl Inbound {
    fn admit(&mut self, env: RelayEnvelope, cfg: &RelayConfig) -> Result<()> {
        let ordered = cfg.reliability == Reliability::ReliableOrdered;
        let seq = env.seq;
        if ordered {
            if seq <= self.delivered {
                if self.delivered != 0 {
                    self.pending_ack = Some(self.delivered);
                }
                return Ok(());
            }
            if seq <= self.contiguous
                || seq - self.contiguous > cfg.window_size
                || self.reorder.contains_key(&seq)
            {
                return Ok(());
            }
        }
        let used = self.ready.len() + self.backlog.len() + self.reorder.len();
        if used >= RECEIVE_CAPACITY + 2 * cfg.window_size as usize {
            // 有序模式可等待重传；其他模式不能悄悄丢弃已接收的 DATA。
            if ordered {
                return Ok(());
            }
            return Err(RelayError::new(
                RELAY_ERROR_RECEIVE_OVERFLOW,
                "relay receive budget exceeded",
            ));
        }
        if ordered {
            self.reorder.insert(seq, env.payload);
            while let Some(next) = self.contiguous.checked_add(1) {
                let Some(data) = self.reorder.remove(&next) else {
                    break;
                };
                self.contiguous = next;
                self.backlog.push_back((next, data));
            }
        } else {
            self.backlog.push_back((seq, env.payload));
        }
        self.promote(cfg);
        Ok(())
    }

    fn promote(&mut self, cfg: &RelayConfig) {
        while self.ready.len() < RECEIVE_CAPACITY {
            let Some((seq, data)) = self.backlog.pop_front() else {
                break;
            };
            let published = self
                .broadcast
                .as_ref()
                .is_some_and(|tx| tx.send(data.clone()).is_ok());
            if self.pull || !published {
                self.ready.push_back(data);
            }
            match cfg.reliability {
                Reliability::BestEffort => continue,
                Reliability::ReliableOrdered => self.delivered = seq,
                Reliability::AtLeastOnce => {
                    // 允许乱序和重复交付，但累计 ACK 不得跳过尚未收到的前缀。
                    if seq > self.delivered && seq - self.delivered <= cfg.window_size {
                        self.unordered.insert(seq);
                        while let Some(next) = self.delivered.checked_add(1) {
                            if !self.unordered.remove(&next) {
                                break;
                            }
                            self.delivered = next;
                        }
                    }
                }
            }
            if self.delivered > 0 {
                self.pending_ack = Some(self.delivered);
            }
        }
    }

    fn idle(&self) -> bool {
        self.backlog.is_empty() && self.pending_ack.is_none() && !self.sending_ack
    }
}

struct State {
    phase: RelayState,
    error: Option<RelayError>,
    callbacks: Vec<CloseCallback>,
    send: Outbound,
    recv: Inbound,
    open_ack: bool,
    ping: bool,
    control_active: bool,
    close_at: Option<Instant>,
    close_sent: bool,
    last_data: Instant,
}

struct Write {
    kind: RelayKind,
    seq: u64,
    payload: Vec<u8>,
}

impl Write {
    fn control(kind: RelayKind, seq: u64) -> Self {
        Self {
            kind,
            seq,
            payload: Vec::new(),
        }
    }

    fn data(seq: u64, payload: Vec<u8>) -> Self {
        Self {
            kind: RelayKind::Data,
            seq,
            payload,
        }
    }
}

struct Connection {
    id: String,
    config: RelayConfig,
    peer: UserRef,
    remote: SessionRef,
    local: SessionRef,
    client: Client,
    owner: Weak<RelayInner>,
    // 锁内只做同步状态转换；RPC、用户回调和等待均在锁外执行。
    state: Mutex<State>,
    changed: Notify,
}

impl Connection {
    fn new(
        owner: &Arc<RelayInner>,
        id: String,
        config: RelayConfig,
        peer: UserRef,
        remote: SessionRef,
        local: SessionRef,
        incoming: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            id,
            config: config.normalized(),
            peer,
            remote,
            local,
            client: owner.client.clone(),
            owner: Arc::downgrade(owner),
            changed: Notify::new(),
            state: Mutex::new(State {
                phase: if incoming {
                    RelayState::Open
                } else {
                    RelayState::Opening
                },
                error: None,
                callbacks: Vec::new(),
                send: Outbound::default(),
                recv: Inbound::default(),
                open_ack: incoming,
                ping: false,
                control_active: false,
                close_at: None,
                close_sent: false,
                last_data: Instant::now(),
            }),
        })
    }

    fn finish(&self, reason: Option<RelayError>, remote_close: bool) {
        let callbacks = {
            let mut s = self.state.lock().unwrap();
            if s.phase == RelayState::Closed {
                return;
            }
            s.phase = RelayState::Closed;
            s.error = reason.clone();
            s.send = Outbound::default();
            let ready = std::mem::take(&mut s.recv.ready);
            s.recv = Inbound::default(); // 同时释放广播发送端，唤醒旧 API 的订阅者
            if remote_close {
                s.recv.ready = ready;
            }
            std::mem::take(&mut s.callbacks)
        };
        if let Some(owner) = self.owner.upgrade() {
            let mut registry = owner.registry.lock().unwrap();
            if registry
                .conns
                .get(&self.id)
                .is_some_and(|c| std::ptr::eq(c.as_ref(), self))
            {
                registry.conns.remove(&self.id);
            }
        }
        self.changed.notify_waiters();
        if !callbacks.is_empty() {
            tokio::task::spawn_blocking(move || {
                for callback in callbacks {
                    callback(reason.clone());
                }
            });
        }
    }

    fn dispatch(&self, env: RelayEnvelope) {
        let mut s = self.state.lock().unwrap();
        // 终止帧前的 ACK 可绕过接收背压；终止帧之后不能再推动反向窗口。
        if s.phase == RelayState::Closed || s.recv.terminal.is_some() || s.close_sent {
            return;
        }
        match env.kind {
            RelayKind::Open => s.open_ack = true,
            RelayKind::OpenAck if s.phase == RelayState::Opening => {
                s.phase = RelayState::Open;
                s.last_data = Instant::now();
            }
            RelayKind::Data => {
                s.last_data = Instant::now();
                if let Err(err) = s.recv.admit(env, &self.config) {
                    drop(s);
                    self.finish(Some(err), false);
                    return;
                }
            }
            RelayKind::Ack if self.config.reliability != Reliability::BestEffort => {
                s.send.acknowledge(env.ack_seq)
            }
            RelayKind::Close => {
                s.recv.terminal = Some(RelayError::new(
                    RELAY_ERROR_REMOTE_CLOSE,
                    "remote peer closed connection",
                ))
            }
            RelayKind::Error => {
                s.recv.terminal = Some(RelayError::new(
                    RELAY_ERROR_PROTOCOL,
                    String::from_utf8_lossy(&env.payload),
                ))
            }
            RelayKind::Ping => s.ping = true,
            _ => return,
        }
        drop(s);
        self.changed.notify_waiters();
    }

    async fn transmit(&self, write: &Write) -> Result<()> {
        if self.client.session_ref().await.as_ref() != Some(&self.local) {
            return Err(not_connected());
        }
        let frame = proto::RelayEnvelope {
            relay_id: self.id.clone(),
            kind: write.kind as i32,
            sender_session: Some(session_ref_to_proto(&self.local)),
            target_session: Some(session_ref_to_proto(&self.remote)),
            seq: if write.kind == RelayKind::Data
                && self.config.reliability != Reliability::BestEffort
            {
                write.seq
            } else {
                0
            },
            ack_seq: if write.kind == RelayKind::Ack {
                write.seq
            } else {
                0
            },
            payload: write.payload.clone().into(),
            sent_at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64,
        };
        self.client
            .send_packet_to_session(
                self.peer.clone(),
                frame.encode_to_vec(),
                self.config.delivery_mode,
                self.remote.clone(),
            )
            .await
            .map_err(relay_error)?;
        Ok(())
    }

    async fn perform(&self, write: Write) -> Result<(RelayKind, u64)> {
        let mut retries = 0;
        while let Err(err) = self.transmit(&write).await {
            if err.code != "service_unavailable"
                || self.config.reliability == Reliability::BestEffort
            {
                return Err(err);
            }
            // DATA 保留在发送窗口，由同一个重传计时器处理；ACK 重试期间仍占用唯一的 ACK 槽。
            if write.kind == RelayKind::Data {
                break;
            }
            if write.kind != RelayKind::Ack || retries >= self.config.max_retransmits {
                return Err(err);
            }
            retries += 1;
            sleep(Duration::from_millis(self.config.ack_timeout_ms)).await;
        }
        Ok((write.kind, write.seq))
    }

    fn schedule(&self, s: &mut State, wake: &mut Option<Instant>) -> Result<Option<Write>> {
        let now = Instant::now();
        if let Some(at) = s.close_at {
            if at <= now {
                return Err(RelayError::new(RELAY_ERROR_CLOSE_TIMEOUT, "close timeout"));
            }
            *wake = Some(at);
        } else if self.config.idle_timeout_ms != 0 && s.phase == RelayState::Open {
            let at = s.last_data + Duration::from_millis(self.config.idle_timeout_ms);
            if at <= now {
                return Err(RelayError::new(RELAY_ERROR_IDLE_TIMEOUT, "idle timeout"));
            }
            *wake = Some(at);
        }
        if s.close_sent {
            return Ok(None);
        }
        if !s.control_active && (s.open_ack || s.ping) {
            s.control_active = true;
            let kind = if std::mem::take(&mut s.open_ack) {
                RelayKind::OpenAck
            } else {
                s.ping = false;
                RelayKind::Error
            };
            return Ok(Some(Write::control(kind, 0)));
        }
        if !s.recv.sending_ack {
            if let Some(seq) = s.recv.pending_ack.take() {
                s.recv.sending_ack = true;
                return Ok(Some(Write::control(RelayKind::Ack, seq)));
            }
        }
        if s.recv.terminal.is_some() {
            return Ok(None);
        }
        if s.phase == RelayState::Closing
            && s.send.queue.is_empty()
            && s.send.frames.is_empty()
            && s.recv.idle()
            && !s.control_active
        {
            s.close_sent = true;
            return Ok(Some(Write::control(RelayKind::Close, 0)));
        }
        s.send.next(&self.config, wake)
    }

    // 每条连接只有一个调度器。所有 RPC 都在锁外并发推进，慢读或慢受理不占用共享读循环。
    async fn run(self: Arc<Self>) {
        let mut writes = stream::FuturesUnordered::new();
        loop {
            let changed = self.changed.notified();
            let mut wake = None;
            let next = {
                let mut s = self.state.lock().unwrap();
                if s.phase == RelayState::Closed {
                    return;
                }
                if s.recv.idle() {
                    if let Some(err) = s.recv.terminal.clone() {
                        drop(s);
                        let remote = err.code == RELAY_ERROR_REMOTE_CLOSE;
                        self.finish(Some(err), remote);
                        return;
                    }
                }
                self.schedule(&mut s, &mut wake)
            };
            match next {
                Err(err) => {
                    self.finish(Some(err), false);
                    return;
                }
                Ok(Some(write)) => {
                    writes.push(self.perform(write));
                    self.changed.notify_waiters();
                    continue;
                }
                Ok(None) => {}
            }
            let timer = async {
                match wake {
                    Some(at) => sleep_until(at).await,
                    None => pending().await,
                }
            };
            tokio::select! {
                _ = changed => continue,
                _ = timer => continue,
                Some(result) = writes.next(), if !writes.is_empty() => {
                    match result {
                        Err(err) => { self.finish(Some(err), false); return }
                        Ok((RelayKind::Close, _)) => { self.finish(None, false); return }
                        Ok((kind, seq)) => {
                            let mut s = self.state.lock().unwrap();
                            if s.phase == RelayState::Closed { return }
                            match kind {
                                RelayKind::Data => s.send.accepted(seq, &self.config),
                                RelayKind::Ack => s.recv.sending_ack = false,
                                _ => s.control_active = false,
                            }
                        }
                    }
                    self.changed.notify_waiters();
                }
            }
        }
    }

    // 先注册通知再检查状态，覆盖 OPEN_ACK 早于 OPEN 受理以及关闭与等待并发的情况。
    async fn wait<T>(&self, mut check: impl FnMut(&mut State) -> Option<T>) -> T {
        loop {
            let changed = self.changed.notified();
            if let Some(value) = check(&mut self.state.lock().unwrap()) {
                return value;
            }
            changed.await;
        }
    }

    async fn closed(&self) -> Result<()> {
        self.wait(|s| (s.phase == RelayState::Closed).then(|| s.error.clone().map_or(Ok(()), Err)))
            .await
    }
}

async fn with_timeout<T>(
    ms: u64,
    code: &str,
    future: impl Future<Output = Result<T>>,
) -> Result<T> {
    if ms == 0 {
        return future.await;
    }
    timeout(Duration::from_millis(ms), future)
        .await
        .map_err(|_| RelayError::new(code, "operation timed out"))?
}

/// 一条绑定双方会话的 Relay 连接，克隆不会创建新的收发队列。
#[derive(Clone)]
pub struct RelayConnection {
    inner: Arc<Connection>,
}

impl RelayConnection {
    /// 返回连接标识。
    pub fn relay_id(&self) -> &str {
        &self.inner.id
    }

    /// 返回连接状态。
    pub async fn state(&self) -> RelayState {
        self.inner.state.lock().unwrap().phase
    }

    /// 返回对端用户。
    pub fn remote_peer(&self) -> UserRef {
        self.inner.peer.clone()
    }

    /// 返回对端会话。
    pub async fn remote_session(&self) -> SessionRef {
        self.inner.remote.clone()
    }

    /// 返回本端会话。重连后旧连接不会自动迁移。
    pub fn local_session(&self) -> SessionRef {
        self.inner.local.clone()
    }

    /// 返回本连接使用的配置快照。
    pub fn config(&self) -> &RelayConfig {
        &self.inner.config
    }

    /// 数据入队即返回。需要确认此前发送的结果时调用 [`Self::flush`]。
    pub async fn send(&self, data: Vec<u8>) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let mut data = Some(data);
        let capacity = (self.config().send_buffer_size / 1024).max(1);
        let enqueue = self.inner.wait(|s| {
            if s.phase != RelayState::Open || s.recv.terminal.is_some() {
                return Some(Err(s
                    .error
                    .clone()
                    .or_else(|| s.recv.terminal.clone())
                    .unwrap_or_else(not_connected)));
            }
            if s.send.queue.len() >= capacity {
                return None;
            }
            s.send.queue.push_back(data.take().unwrap());
            s.last_data = Instant::now();
            self.inner.changed.notify_waiters();
            Some(Ok(()))
        });
        with_timeout(
            self.config().send_timeout_ms,
            RELAY_ERROR_SEND_TIMEOUT,
            enqueue,
        )
        .await
    }

    /// 等待此前入队的 DATA 受理以及可靠模式的累计 ACK。取消等待不撤销数据。
    pub async fn flush(&self) -> Result<()> {
        let target = {
            let s = self.inner.state.lock().unwrap();
            if s.phase != RelayState::Open {
                return Err(s.error.clone().unwrap_or_else(not_connected));
            }
            s.send.sent + s.send.queue.len() as u64
        };
        self.inner
            .wait(|s| {
                if s.phase == RelayState::Closed {
                    return Some(s.error.clone().map_or(Ok(()), Err));
                }
                s.send.flushed(target).then_some(Ok(()))
            })
            .await
    }

    /// 兼容广播订阅。慢订阅者可能收到 Lagged；需要可靠背压请用 receive_timeout 或 into_stream。
    pub fn receive(&self) -> broadcast::Receiver<Vec<u8>> {
        let mut s = self.inner.state.lock().unwrap();
        let closed = s.phase == RelayState::Closed;
        let recv = &mut s.recv;
        // 首个订阅者可能同时接手 ready 和 backlog，不能在返回前就 Lagged。
        let capacity = RECEIVE_CAPACITY + 2 * self.config().window_size as usize;
        let tx = recv
            .broadcast
            .get_or_insert_with(|| broadcast::channel(capacity).0);
        let rx = tx.subscribe();
        if !recv.pull {
            for data in recv.ready.drain(..) {
                let _ = tx.send(data);
            }
            recv.promote(self.config());
        }
        if closed {
            recv.broadcast.take();
        }
        self.inner.changed.notify_waiters();
        rx
    }

    /// 从持久接收队列取出一帧。None 使用配置，Some(0) 无限等待。
    /// 正常远端 CLOSE 后先读完已交付数据；其他终止原因立即返回。
    pub async fn receive_timeout(&self, timeout_ms: Option<u64>) -> Result<Vec<u8>> {
        let receive = self.inner.wait(|s| {
            s.recv.pull = true;
            if let Some(data) = s.recv.ready.pop_front() {
                s.recv.promote(self.config());
                self.inner.changed.notify_waiters();
                return Some(Ok(data));
            }
            (s.phase == RelayState::Closed)
                .then(|| Err(s.error.clone().unwrap_or_else(client_closed)))
        });
        with_timeout(
            timeout_ms.unwrap_or(self.config().receive_timeout_ms),
            RELAY_ERROR_RECEIVE_TIMEOUT,
            receive,
        )
        .await
    }

    /// 与 receive_timeout 共用接收队列；关闭时流结束。
    pub fn into_stream(self) -> RelayRecvStream {
        RelayRecvStream {
            inner: Box::pin(stream::unfold(self, |conn| async move {
                let data = conn.receive_timeout(Some(0)).await.ok()?;
                Some((data, conn))
            })),
        }
    }

    /// 注册一次关闭回调；已关闭时立即回放最初的关闭原因。
    pub async fn on_close<F>(&self, callback: F)
    where
        F: Fn(Option<RelayError>) + Send + 'static,
    {
        let reason = {
            let mut s = self.inner.state.lock().unwrap();
            if s.phase != RelayState::Closed {
                s.callbacks.push(Box::new(callback));
                return;
            }
            s.error.clone()
        };
        callback(reason);
    }

    /// 等待连接终止，返回首个关闭原因。
    pub async fn wait_closed(&self) -> Result<()> {
        self.inner.closed().await
    }

    /// 排空已入队的 DATA、双向 ACK 并等待 CLOSE 受理。取消等待不会取消已启动的关闭。
    pub async fn close_with_result(&self) -> Result<()> {
        {
            let mut s = self.inner.state.lock().unwrap();
            if s.phase == RelayState::Open {
                s.phase = RelayState::Closing;
                s.close_at =
                    Some(Instant::now() + Duration::from_millis(self.config().close_timeout_ms));
            }
        }
        self.inner.changed.notify_waiters();
        self.wait_closed().await
    }

    /// 保留原有无返回值 API；需要检查错误时用 [`Self::close_with_result`]。
    pub async fn close(&self) {
        let _ = self.close_with_result().await;
    }

    /// 立即终止，不发送 CLOSE，不排空接收队列。
    pub async fn abort(&self, reason: RelayError) {
        self.inner.finish(Some(reason), false);
    }
}

/// [`RelayConnection::into_stream`] 返回的接收流。
pub struct RelayRecvStream {
    inner: Pin<Box<dyn Stream<Item = Vec<u8>> + Send>>,
}

impl Stream for RelayRecvStream {
    type Item = Vec<u8>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

#[derive(Default)]
struct Registry {
    conns: HashMap<String, Arc<Connection>>,
    incoming: RelayConfig,
    on_conn: Option<Arc<dyn Fn(RelayConnection) + Send + Sync>>,
    on_orphan: Option<Arc<dyn Fn(RelayOrphan) + Send + Sync>>,
}

struct RelayInner {
    client: Client,
    registry: Mutex<Registry>,
    started: tokio::sync::OnceCell<()>,
}

impl RelayInner {
    fn close_except(&self, current: Option<&SessionRef>, reason: RelayError) {
        let stale: Vec<_> = self
            .registry
            .lock()
            .unwrap()
            .conns
            .values()
            .filter(|c| Some(&c.local) != current)
            .cloned()
            .collect();
        for c in stale {
            c.finish(Some(reason.clone()), false);
        }
    }
}

impl Drop for RelayInner {
    fn drop(&mut self) {
        self.close_except(None, client_closed());
    }
}

// connect 的 future 在 OPEN 受理或握手期间被丢弃时，也必须释放映射和后台任务。
struct Opening(Option<Arc<Connection>>);

impl Drop for Opening {
    fn drop(&mut self) {
        if let Some(c) = self.0.take() {
            c.finish(Some(client_closed()), false);
        }
    }
}

/// 基于 Client 的 Relay 管理器。每个 Client 启动一个管理器并在使用期间保留它。
#[derive(Clone)]
pub struct Relay {
    inner: Arc<RelayInner>,
}

impl Relay {
    /// 创建管理器；接收入站 OPEN 前请调用 [`Self::start`]。
    pub fn new(client: Client) -> Self {
        Self {
            inner: Arc::new(RelayInner {
                client,
                registry: Mutex::new(Registry::default()),
                started: tokio::sync::OnceCell::new(),
            }),
        }
    }

    /// 幂等注册专用 Packet 通道。生命周期事件只用于回收失效会话，不能代替可靠的 Packet 分发。
    pub async fn start(&self) {
        self.inner.started.get_or_init(|| async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let mut events = self.inner.client.subscribe().await;
            self.inner.client.set_relay_packet_tx(Some(tx)).await;
            let weak = Arc::downgrade(&self.inner);
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        packet = rx.recv() => {
                            let Some(inner) = weak.upgrade() else { return };
                            let Some(pkt) = packet else {
                                inner.close_except(None, client_closed());
                                return;
                            };
                            let Some(login) = inner.client.current_login().await else { continue };
                            if pkt.recipient.node_id != login.user.node_id || pkt.recipient.user_id != login.user.user_id { continue }
                            Self { inner }.route(&pkt, Some(&login.session_ref));
                        }
                        event = events.next() => {
                            let Some(inner) = weak.upgrade() else { return };
                            match event {
                                None => { inner.close_except(None, client_closed()); return }
                                Some(Ok(ClientEvent::Disconnect(Error::Closed(_)))) => {
                                    inner.close_except(None, client_closed());
                                    return;
                                }
                                Some(Ok(ClientEvent::Disconnect(_) | ClientEvent::Login(_)) | Err(_)) => {
                                    let current = inner.client.session_ref().await;
                                    inner.close_except(current.as_ref(), not_connected());
                                }
                                _ => {}
                            }
                        }
                    }
                }
            });
        }).await;
    }

    /// 设置后续入站连接的配置，不影响现有连接。
    pub async fn set_incoming_config(&self, config: RelayConfig) {
        self.inner.registry.lock().unwrap().incoming = config.normalized();
    }

    /// 每个新入站连接通知一次。重复 OPEN 只重发 OPEN_ACK。
    pub async fn on_connection<F>(&self, handler: F)
    where
        F: Fn(RelayConnection) + Send + Sync + 'static,
    {
        self.inner.registry.lock().unwrap().on_conn = Some(Arc::new(handler));
    }

    /// 注册孤包诊断回调。事件只含 relay_id 和帧类型。
    pub async fn on_orphan<F>(&self, handler: F)
    where
        F: Fn(RelayOrphan) + Send + Sync + 'static,
    {
        self.inner.registry.lock().unwrap().on_orphan = Some(Arc::new(handler));
    }

    /// 自动选择目标用户的首个可接收瞬时包的会话。
    pub async fn connect(
        &self,
        target: UserRef,
        config: Option<RelayConfig>,
    ) -> Result<RelayConnection> {
        let sessions = self
            .inner
            .client
            .resolve_user_sessions(target.clone())
            .await
            .map_err(relay_error)?;
        let remote = sessions
            .sessions
            .into_iter()
            .find(|s| s.transient_capable && validate_session_ref(&s.session, "session").is_ok())
            .ok_or_else(|| {
                RelayError::new(RELAY_ERROR_NOT_CONNECTED, "no transient-capable session")
            })?;
        self.connect_to_session(target, remote.session, config)
            .await
    }

    /// 显式指定目标会话，不再解析或切换到同一用户的其他设备。
    pub async fn connect_to_session(
        &self,
        target: UserRef,
        remote: SessionRef,
        config: Option<RelayConfig>,
    ) -> Result<RelayConnection> {
        validate_user_ref(&target, "target").map_err(relay_error)?;
        validate_session_ref(&remote, "remote").map_err(relay_error)?;
        self.start().await;
        let local = self
            .inner
            .client
            .session_ref()
            .await
            .ok_or_else(not_connected)?;
        let id = format!("{:032x}", rand::random::<u128>());
        let c = Connection::new(
            &self.inner,
            id.clone(),
            config.unwrap_or_default(),
            target,
            remote,
            local,
            false,
        );
        let mut guard = Opening(Some(c.clone()));
        self.inner
            .registry
            .lock()
            .unwrap()
            .conns
            .insert(id, c.clone());
        tokio::spawn(c.clone().run());
        let handshake = async {
            let open = Write::control(RelayKind::Open, 0);
            tokio::select! {
                result = c.transmit(&open) => result?,
                result = c.closed() => return result,
            }
            c.wait(|s| match s.phase {
                RelayState::Open => Some(Ok(())),
                RelayState::Opening => None,
                _ => Some(Err(s.error.clone().unwrap_or_else(not_connected))),
            })
            .await
        };
        let status = timeout(Duration::from_millis(c.config.open_timeout_ms), handshake)
            .await
            .unwrap_or_else(|_| {
                Err(RelayError::new(
                    RELAY_ERROR_OPEN_TIMEOUT,
                    "OPEN timeout waiting for OPEN_ACK",
                ))
            });
        guard.0 = None;
        if let Err(err) = status {
            c.finish(Some(err.clone()), false);
            return Err(c.state.lock().unwrap().error.clone().unwrap_or(err));
        }
        Ok(RelayConnection { inner: c })
    }

    /// 同步识别并按调用顺序分发 Relay 包。自动分发已启动时无需再次调用。
    pub fn handle_packet(&self, packet: &Packet) -> bool {
        self.route(packet, None)
    }

    fn route(&self, packet: &Packet, local: Option<&SessionRef>) -> bool {
        let Some(env) = decode(&packet.body) else {
            return false;
        };
        if local.is_some_and(|l| l != &env.target_session)
            || packet
                .target_session
                .as_ref()
                .is_some_and(|s| s != &env.target_session)
        {
            return true;
        }
        let mut reg = self.inner.registry.lock().unwrap();
        if let Some(c) = reg.conns.get(&env.relay_id).cloned() {
            drop(reg);
            if c.peer == packet.sender
                && c.remote == env.sender_session
                && c.local == env.target_session
            {
                c.dispatch(env);
            }
        } else if env.kind == RelayKind::Open {
            if validate_user_ref(&packet.sender, "sender").is_err()
                || validate_session_ref(&env.sender_session, "sender_session").is_err()
                || validate_session_ref(&env.target_session, "target_session").is_err()
            {
                return true;
            }
            let c = Connection::new(
                &self.inner,
                env.relay_id.clone(),
                reg.incoming.clone(),
                packet.sender.clone(),
                env.sender_session,
                env.target_session,
                true,
            );
            reg.conns.insert(env.relay_id, c.clone());
            let handler = reg.on_conn.clone();
            drop(reg);
            tokio::spawn(c.clone().run());
            if let Some(handler) = handler {
                tokio::task::spawn_blocking(move || handler(RelayConnection { inner: c }));
            }
        } else if let Some(handler) = reg.on_orphan.clone() {
            drop(reg);
            let event = RelayOrphan {
                relay_id: env.relay_id,
                kind: env.kind,
            };
            tokio::task::spawn_blocking(move || handler(event));
        }
        true
    }

    /// 当前由本管理器持有的连接数（包括握手和排空中的连接）。
    pub async fn connection_count(&self) -> usize {
        self.inner.registry.lock().unwrap().conns.len()
    }

    /// 终止所有现有连接，不影响后续连接。
    pub async fn close_all(&self, reason: RelayError) {
        self.inner.close_except(None, reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{plain_password, Config, Credentials};
    use futures_util::SinkExt;
    use proto::{client_envelope::Body as Request, server_envelope::Body as Response};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::{accept_async, tungstenite::Message, WebSocketStream};

    fn session(id: &str) -> SessionRef {
        SessionRef {
            serving_node_id: 1,
            session_id: id.into(),
        }
    }

    fn peer() -> UserRef {
        UserRef {
            node_id: 2,
            user_id: 7,
        }
    }

    fn client(url: &str) -> Client {
        let mut cfg = Config::new(
            url,
            Credentials {
                node_id: 1,
                user_id: 1,
                password: plain_password("relay-test").unwrap(),
            },
        );
        cfg.reconnect = false;
        Client::new(cfg).unwrap()
    }

    fn packet(id: &str, remote: &str, kind: RelayKind, seq: u64) -> Packet {
        let frame = proto::RelayEnvelope {
            relay_id: id.into(),
            kind: kind as i32,
            sender_session: Some(session_ref_to_proto(&session(remote))),
            target_session: Some(session_ref_to_proto(&session("local"))),
            seq,
            ack_seq: seq,
            payload: vec![seq as u8].into(),
            ..Default::default()
        };
        Packet {
            sender: peer(),
            body: frame.encode_to_vec(),
            ..Default::default()
        }
    }

    fn data(seq: u64) -> RelayEnvelope {
        decode(&packet("id", "remote", RelayKind::Data, seq).body).unwrap()
    }

    #[test]
    fn ordered_ack_stops_at_gaps_and_backpressure() {
        let cfg = RelayConfig::builder().window_size(2).build();
        let mut recv = Inbound::default();
        for seq in [3, 2, 2] {
            recv.admit(data(seq), &cfg).unwrap();
        }
        assert_eq!(recv.pending_ack, None);
        recv.admit(data(1), &cfg).unwrap();
        assert_eq!(recv.pending_ack.take(), Some(2));
        assert_eq!(recv.ready.len(), 2);
        for seq in 3..=80 {
            recv.admit(data(seq), &cfg).unwrap();
        }
        assert_eq!(recv.backlog.len(), 4);
        assert_eq!(recv.pending_ack.take(), Some(64));
        recv.admit(data(65), &cfg).unwrap();
        assert_eq!(recv.pending_ack, None);
        recv.admit(data(3), &cfg).unwrap();
        assert_eq!(recv.pending_ack, Some(64));
        assert_eq!(recv.ready.pop_front(), Some(vec![1]));
        recv.promote(&cfg);
        assert_eq!(recv.pending_ack, Some(65));
    }

    #[test]
    fn unordered_allows_duplicates_without_acking_gaps_and_reports_overflow() {
        let cfg = RelayConfig::builder()
            .reliability(Reliability::AtLeastOnce)
            .window_size(2)
            .build();
        let mut recv = Inbound::default();
        recv.admit(data(2), &cfg).unwrap();
        assert_eq!(recv.pending_ack, None);
        recv.admit(data(1), &cfg).unwrap();
        recv.admit(data(1), &cfg).unwrap();
        assert_eq!(recv.pending_ack, Some(2));
        assert_eq!(recv.ready, [vec![2], vec![1], vec![1]]);
        for seq in 3..=67 {
            recv.admit(data(seq), &cfg).unwrap();
        }
        assert_eq!(
            recv.admit(data(68), &cfg).unwrap_err().code,
            RELAY_ERROR_RECEIVE_OVERFLOW
        );
    }

    #[test]
    fn rpc_limit_is_independent_of_ack_window_and_flush_target() {
        let cfg = RelayConfig::builder().window_size(256).build();
        let mut out = Outbound::default();
        out.queue.extend(vec![vec![0]; 65]);
        for seq in 1..=64 {
            assert_eq!(out.next(&cfg, &mut None).unwrap().unwrap().seq, seq);
            out.acknowledge(seq);
        }
        out.acknowledge(u64::MAX);
        assert_eq!(out.acked, 64);
        assert!(out.next(&cfg, &mut None).unwrap().is_none());
        assert!(!out.flushed(1));
        out.accepted(1, &cfg);
        assert!(out.flushed(1));
        assert!(!out.flushed(2));
        assert_eq!(out.next(&cfg, &mut None).unwrap().unwrap().seq, 65);
    }

    #[test]
    fn retransmit_limit_only_counts_pending_frames() {
        let cfg = RelayConfig::builder().max_retransmits(1).build();
        let mut out = Outbound::default();
        assert!(out.next(&cfg, &mut None).unwrap().is_none());
        out.queue.push_back(vec![42]);
        let first = out.next(&cfg, &mut None).unwrap().unwrap();
        out.accepted(first.seq, &cfg);
        out.frames.get_mut(&first.seq).unwrap().retry_at = Some(Instant::now());
        let retry = out.next(&cfg, &mut None).unwrap().unwrap();
        assert_eq!(retry.seq, first.seq);
        assert_eq!(retry.payload, first.payload);
        out.accepted(retry.seq, &cfg);
        out.frames.get_mut(&retry.seq).unwrap().retry_at = Some(Instant::now());
        let err = out.next(&cfg, &mut None).err().unwrap();
        assert_eq!(err.code, RELAY_ERROR_MAX_RETRANSMIT);
    }

    #[tokio::test]
    async fn session_ownership_duplicate_open_stale_close_and_orphans() {
        let relay = Relay::new(client("http://localhost"));
        let (tx, mut rx) = mpsc::unbounded_channel();
        relay.on_orphan(move |event| tx.send(event).unwrap()).await;
        assert!(!relay.handle_packet(&Packet::default()));
        assert!(!relay.handle_packet(&packet("", "x", RelayKind::Data, 1)));
        assert!(!relay.handle_packet(&packet("id", "x", RelayKind::Unspecified, 1)));
        assert!(relay.handle_packet(&packet("missing", "x", RelayKind::Data, 1)));
        assert_eq!(
            timeout(Duration::from_secs(1), rx.recv()).await.unwrap(),
            Some(RelayOrphan {
                relay_id: "missing".into(),
                kind: RelayKind::Data
            })
        );
        let mut conns = Vec::new();
        for n in 0..5 {
            let id = format!("id-{n}");
            let remote = format!("remote-{n}");
            let c = Connection::new(
                &relay.inner,
                id.clone(),
                RelayConfig::default(),
                peer(),
                session(&remote),
                session("local"),
                true,
            );
            c.state.lock().unwrap().open_ack = false;
            relay
                .inner
                .registry
                .lock()
                .unwrap()
                .conns
                .insert(id.clone(), c.clone());
            relay.handle_packet(&packet(&id, "other", RelayKind::Open, 0));
            assert!(!c.state.lock().unwrap().open_ack);
            relay.handle_packet(&packet(&id, &remote, RelayKind::Open, 0));
            assert!(c.state.lock().unwrap().open_ack);
            relay.handle_packet(&packet(&id, "other", RelayKind::Data, 1));
            assert!(c.state.lock().unwrap().recv.ready.is_empty());
            relay.handle_packet(&packet(&id, &remote, RelayKind::Data, 1));
            conns.push(RelayConnection { inner: c });
        }
        let stale = Connection::new(
            &relay.inner,
            "id-0".into(),
            RelayConfig::default(),
            peer(),
            session("old"),
            session("local"),
            true,
        );
        stale.finish(Some(client_closed()), false);
        assert_eq!(relay.connection_count().await, 5);
        for conn in &conns {
            assert_eq!(conn.receive_timeout(Some(10)).await.unwrap(), vec![1]);
        }
        relay.close_all(RelayError::new("custom", "test")).await;
        assert_eq!(relay.connection_count().await, 0);
        conns[0].abort(client_closed()).await;
        conns[0]
            .on_close(|reason| assert_eq!(reason.unwrap().code, "custom"))
            .await;
        assert_eq!(
            conns[0].receive_timeout(None).await.unwrap_err().code,
            "custom"
        );
    }

    #[tokio::test]
    async fn remote_close_drains_but_abort_does_not() {
        let relay = Relay::new(client("http://localhost"));
        for abort in [false, true] {
            let cfg = RelayConfig::builder()
                .reliability(Reliability::BestEffort)
                .build();
            let c = Connection::new(
                &relay.inner,
                "id".into(),
                cfg,
                peer(),
                session("remote"),
                session("local"),
                false,
            );
            let conn = RelayConnection { inner: c.clone() };
            c.dispatch(data(1));
            c.dispatch(data(2));
            if abort {
                conn.abort(RelayError::new(RELAY_ERROR_REMOTE_CLOSE, "local abort"))
                    .await;
            } else {
                c.dispatch(decode(&packet("id", "remote", RelayKind::Close, 0).body).unwrap());
                c.dispatch(data(3));
                c.run().await;
                assert_eq!(conn.receive_timeout(None).await.unwrap(), vec![1]);
                assert_eq!(conn.receive_timeout(None).await.unwrap(), vec![2]);
            }
            assert_eq!(
                conn.receive_timeout(None).await.unwrap_err().code,
                RELAY_ERROR_REMOTE_CLOSE
            );
            assert_eq!(conn.into_stream().next().await, None);
        }
    }

    struct Server(WebSocketStream<TcpStream>);

    impl Server {
        async fn login() -> (Relay, Self) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let c = client(&format!("http://{}", listener.local_addr().unwrap()));
            let serve = async {
                let (tcp, _) = listener.accept().await.unwrap();
                tcp.set_nodelay(true).unwrap();
                let mut server = Server(accept_async(tcp).await.unwrap());
                let Request::Login(login) = server.read().await else {
                    panic!("expected login")
                };
                server
                    .send(Response::LoginResponse(proto::LoginResponse {
                        user: Some(proto::User {
                            node_id: 1,
                            user_id: 1,
                            ..Default::default()
                        }),
                        protocol_version: login.protocol_version,
                        session_ref: Some(session_ref_to_proto(&session("local"))),
                    }))
                    .await;
                server
            };
            let (result, server) = tokio::join!(c.connect(), serve);
            result.unwrap();
            (Relay::new(c), server)
        }

        async fn read(&mut self) -> Request {
            let bytes = self.0.next().await.unwrap().unwrap().into_data();
            proto::ClientEnvelope::decode(bytes).unwrap().body.unwrap()
        }

        async fn send(&mut self, body: Response) {
            let bytes = proto::ServerEnvelope { body: Some(body) }.encode_to_vec();
            self.0.send(Message::Binary(bytes.into())).await.unwrap();
        }

        async fn frame(&mut self, kind: RelayKind) -> (proto::SendMessageRequest, RelayEnvelope) {
            let Request::SendMessage(req) = self.read().await else {
                panic!("expected packet")
            };
            let env = decode(&req.body).unwrap();
            assert_eq!(env.kind, kind);
            assert_eq!(env.target_session, session("remote"));
            assert_eq!(env.sender_session, session("local"));
            assert_eq!(req.target.as_ref().unwrap().user_id, peer().user_id);
            (req, env)
        }

        async fn push(&mut self, id: &str, kind: RelayKind, seq: u64) {
            self.send(Response::PacketPushed(proto::PacketPushed {
                packet: Some(proto::Packet {
                    recipient: Some(proto::UserRef {
                        node_id: 1,
                        user_id: 1,
                    }),
                    sender: Some(crate::mapping::user_ref_to_proto(&peer())),
                    body: packet(id, "remote", kind, seq).body.into(),
                    target_session: Some(session_ref_to_proto(&session("local"))),
                    ..Default::default()
                }),
            }))
            .await;
        }

        async fn accept(&mut self, req: proto::SendMessageRequest) {
            self.send(Response::SendMessageResponse(proto::SendMessageResponse {
                request_id: req.request_id,
                body: Some(proto::send_message_response::Body::TransientAccepted(
                    proto::TransientAccepted {
                        recipient: req.target,
                        delivery_mode: req.delivery_mode,
                        target_session: req.target_session,
                        ..Default::default()
                    },
                )),
            }))
            .await;
        }

        async fn reject(&mut self, req: proto::SendMessageRequest) {
            self.send(Response::Error(proto::Error {
                request_id: req.request_id,
                code: "service_unavailable".into(),
                message: "temporary".into(),
            }))
            .await;
        }
    }

    #[tokio::test]
    async fn websocket_early_open_ack_retry_flush_and_close_barrier() {
        timeout(Duration::from_secs(6), async {
            let (relay, mut server) = Server::login().await;
            let cfg = RelayConfig::builder()
                .ack_timeout_ms(50)
                .window_size(1)
                .build();
            let handshake = async {
                let (req, env) = server.frame(RelayKind::Open).await;
                assert_eq!(env.relay_id.len(), 32);
                server.push(&env.relay_id, RelayKind::OpenAck, 0).await;
                server.accept(req).await;
            };
            let (conn, _) = tokio::join!(
                relay.connect_to_session(peer(), session("remote"), Some(cfg)),
                handshake
            );
            let conn = conn.unwrap();
            conn.send(vec![42]).await.unwrap();
            let (req, first) = server.frame(RelayKind::Data).await;
            assert_eq!(first.seq, 1);
            server.reject(req).await;
            let (req, retry) = server.frame(RelayKind::Data).await;
            assert_eq!((retry.seq, retry.payload), (1, vec![42]));
            server.push(conn.relay_id(), RelayKind::Ack, 1).await;
            assert!(timeout(Duration::from_millis(10), conn.flush())
                .await
                .is_err());
            server.accept(req).await;
            conn.flush().await.unwrap();
            server.push(conn.relay_id(), RelayKind::Data, 1).await;
            assert_eq!(conn.receive_timeout(None).await.unwrap(), vec![1]);
            let (req, ack) = server.frame(RelayKind::Ack).await;
            assert_eq!(ack.ack_seq, 1);
            server.reject(req).await;
            let closing = async {
                let (req, _) = server.frame(RelayKind::Ack).await;
                server.accept(req).await;
                let (req, _) = server.frame(RelayKind::Close).await;
                server.accept(req).await;
            };
            let (result, _) = tokio::join!(conn.close_with_result(), closing);
            result.unwrap();
            assert_eq!(relay.connection_count().await, 0);
            relay.inner.client.close().await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn websocket_incoming_config_duplicate_open_and_close_deadline() {
        timeout(Duration::from_secs(6), async {
            let (relay, mut server) = Server::login().await;
            let cfg = RelayConfig::builder()
                .window_size(1)
                .send_buffer_size(1024)
                .close_timeout_ms(40)
                .build();
            relay.set_incoming_config(cfg).await;
            let (tx, mut rx) = mpsc::unbounded_channel();
            relay
                .on_connection(move |conn| tx.send(conn).unwrap())
                .await;
            relay.start().await;
            relay.start().await;
            for _ in 0..2 {
                server.push("incoming", RelayKind::Open, 0).await;
                let (req, _) = server.frame(RelayKind::OpenAck).await;
                server.accept(req).await;
            }
            let conn = rx.recv().await.unwrap();
            assert!(rx.try_recv().is_err());
            assert_eq!(conn.remote_peer(), peer());
            assert_eq!(conn.config().window_size, 1);
            conn.send(vec![1]).await.unwrap();
            let _unaccepted = server.frame(RelayKind::Data).await;
            conn.send(vec![2]).await.unwrap();
            let (blocked, close) = tokio::join!(conn.send(vec![3]), conn.close_with_result());
            assert!(blocked.is_err());
            assert_eq!(close.unwrap_err().code, RELAY_ERROR_CLOSE_TIMEOUT);
            assert_eq!(
                conn.flush().await.unwrap_err().code,
                RELAY_ERROR_CLOSE_TIMEOUT
            );
            relay.inner.client.close().await.unwrap();
        })
        .await
        .unwrap();
    }
}
