use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use tokio::sync::{Mutex as AsyncMutex, Notify};

use super::{
    credit_error, epoch_error, initial_window, new_stream_id, StreamFrame, StreamFrameKind as Kind,
    StreamId, StreamReceiverState, StreamSenderState, DEFAULT_STREAM_MAX_FRAME,
    DEFAULT_STREAM_WINDOW,
};
use crate::{Error, Result};

/// 每个 mux 的流量与排队限制。字段为零时取默认值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamMuxConfig {
    /// 本端拨号时使用的初始窗口，默认 2 MiB。
    pub window: u64,
    /// 单帧收发负载上限，默认 128 KiB。
    pub max_frame_size: usize,
    /// 已握手、尚未 accept 的流数上限，默认 16。
    pub accept_backlog: usize,
}

impl Default for StreamMuxConfig {
    fn default() -> Self {
        Self {
            window: DEFAULT_STREAM_WINDOW,
            max_frame_size: DEFAULT_STREAM_MAX_FRAME,
            accept_backlog: 16,
        }
    }
}

impl StreamMuxConfig {
    fn normalized(mut self) -> Result<Self> {
        self.window = initial_window(self.window);
        if self.window > isize::MAX as u64 {
            return Err(Error::validation("stream window is too large"));
        }
        if self.max_frame_size == 0 {
            self.max_frame_size = DEFAULT_STREAM_MAX_FRAME;
        }
        if self.max_frame_size > DEFAULT_STREAM_MAX_FRAME {
            return Err(Error::validation("stream max frame size is out of range"));
        }
        if self.accept_backlog == 0 {
            self.accept_backlog = Self::default().accept_backlog;
        }
        Ok(self)
    }
}

fn closed() -> Error {
    Error::protocol("stream is closed")
}

fn unknown() -> Error {
    Error::protocol("stream is not registered")
}

fn ignore_gone(result: Result<()>) -> Result<()> {
    match result {
        Err(e) if e == closed() || e == unknown() => Ok(()),
        other => other,
    }
}

type SendFrame = dyn Fn(StreamFrame) -> BoxFuture<'static, Result<()>> + Send + Sync;

#[derive(Default)]
struct Registry {
    closed: bool,
    streams: HashMap<StreamId, Arc<Connection>>,
    ready: VecDeque<Arc<Connection>>,
}

struct Mux {
    config: StreamMuxConfig,
    send: Box<SendFrame>,
    registry: Mutex<Registry>,
    incoming: Notify,
}

/// 一个已认证对端对应一个 mux。克隆共享注册表、接收队列和关闭状态。
#[derive(Clone)]
pub struct StreamMux(Arc<Mux>);

impl StreamMux {
    /// 绑定异步发送回调。允许回调直接调用对端的 `handle_frame` 并同步收到响应。
    pub fn new<F, Fut>(send: F, config: StreamMuxConfig) -> Result<Self>
    where
        F: Fn(StreamFrame) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        Ok(Self(Arc::new(Mux {
            config: config.normalized()?,
            send: Box::new(move |frame| Box::pin(send(frame))),
            registry: Mutex::default(),
            incoming: Notify::new(),
        })))
    }

    /// 随机生成标识并等待 OpenAck。
    pub async fn dial(&self) -> Result<StreamConn> {
        self.dial_id(new_stream_id()?).await
    }

    /// 使用尚未注册的 ID 拨号。取消 Future 或超时会撤销本次注册。
    pub async fn dial_id(&self, id: StreamId) -> Result<StreamConn> {
        let window = self.0.config.window;
        let (conn, created) = self.register(id, 1, window, false)?;
        if !created {
            return Err(Error::validation("stream ID is already registered"));
        }
        let mut guard = Handshake(Some(&conn));
        conn.send(StreamFrame {
            window,
            ..StreamFrame::new(id, Kind::Open, 1)
        })
        .await?;
        conn.wait_until(|state| state.opened).await?;
        guard.0 = None;
        drop(guard);
        Ok(conn)
    }

    fn register(
        &self,
        id: StreamId,
        epoch: u64,
        window: u64,
        opened: bool,
    ) -> Result<(StreamConn, bool)> {
        let mut registry = self.0.registry.lock().unwrap();
        if registry.closed {
            return Err(closed());
        }
        let mut created = false;
        let inner = registry.streams.entry(id).or_insert_with(|| {
            created = true;
            Arc::new(Connection::new(id, epoch, window, opened))
        });
        Ok((
            StreamConn {
                mux: self.clone(),
                inner: inner.clone(),
            },
            created,
        ))
    }

    /// 等待下一个对端建立的流。多个并发 accept 不会返回同一连接。
    pub async fn accept(&self) -> Result<StreamConn> {
        loop {
            let incoming = self.0.incoming.notified();
            {
                let mut registry = self.0.registry.lock().unwrap();
                if registry.closed {
                    return Err(closed());
                }
                if let Some(inner) = registry.ready.pop_front() {
                    return Ok(StreamConn {
                        mux: self.clone(),
                        inner,
                    });
                }
            }
            incoming.await;
        }
    }

    /// 分派已通过对端身份校验的帧。不同流可并发，同一发送方向应按线序提交。
    pub async fn handle_frame(&self, frame: StreamFrame) -> Result<()> {
        if frame.payload.len() > self.0.config.max_frame_size {
            return Err(Error::protocol("stream frame payload is too large"));
        }
        if frame.kind == Kind::Data && frame.payload.is_empty() {
            return Err(Error::protocol("stream data frame is empty"));
        }
        if frame.kind != Kind::Data && !frame.payload.is_empty() {
            return Err(Error::protocol("stream control frame contains payload"));
        }
        if frame.kind == Kind::Open {
            return self.handle_open(frame).await;
        }
        let inner = {
            let registry = self.0.registry.lock().unwrap();
            if registry.closed {
                return Err(closed());
            }
            match registry.streams.get(&frame.id) {
                Some(inner) => inner.clone(),
                None if frame.kind == Kind::Close => return Ok(()),
                None => return Err(unknown()),
            }
        };
        StreamConn {
            mux: self.clone(),
            inner,
        }
        .handle(frame)
        .await
    }

    async fn handle_open(&self, frame: StreamFrame) -> Result<()> {
        let window = initial_window(frame.window);
        if frame.epoch == 0 {
            return Err(Error::protocol("invalid stream open frame"));
        }
        if window > isize::MAX as u64 {
            return Err(credit_error());
        }
        let (conn, created) = self.register(frame.id, frame.epoch, window, true)?;
        let mut guard = Handshake(created.then_some(&conn));
        conn.send(StreamFrame {
            window,
            ..StreamFrame::new(frame.id, Kind::OpenAck, frame.epoch)
        })
        .await?;
        if !created {
            return Ok(());
        }
        {
            let mut registry = self.0.registry.lock().unwrap();
            if !registry
                .streams
                .get(&frame.id)
                .is_some_and(|c| Arc::ptr_eq(c, &conn.inner))
            {
                return Err(closed());
            }
            if registry.ready.len() < self.0.config.accept_backlog {
                registry.ready.push_back(conn.inner.clone());
                guard.0 = None;
                self.0.incoming.notify_waiters();
                return Ok(());
            }
        }
        let _ = conn.close().await;
        Err(Error::protocol("stream accept backlog is full"))
    }

    /// 终止所有本地流并唤醒等待任务，不逐流发送 Close。可重复调用。
    pub async fn close(&self) -> Result<()> {
        let mut registry = self.0.registry.lock().unwrap();
        registry.closed = true;
        registry.ready.clear();
        for (_, conn) in registry.streams.drain() {
            conn.state.lock().unwrap().end = Some(End::Local);
            conn.wake_closed();
        }
        self.0.incoming.notify_waiters();
        Ok(())
    }
}

// Drop 必须同步撤销注册，包括在发送 Open/OpenAck 的 await 中被取消的情况。
struct Handshake<'a>(Option<&'a StreamConn>);

impl Drop for Handshake<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.0 {
            let _ = conn.terminate(None);
        }
    }
}

#[derive(Clone, Copy)]
enum End {
    Local,
    Remote,
}

struct State {
    sender: StreamSenderState,
    receiver: StreamReceiverState,
    read_buf: VecDeque<u8>,
    send_window: u64,
    opened: bool,
    end: Option<End>,
    resume_acked: bool,
    needs_resume: bool,
}

impl State {
    fn check_live(&self) -> Result<()> {
        if self.end.is_some() {
            Err(closed())
        } else {
            Ok(())
        }
    }

    fn free(&self) -> u64 {
        self.receiver.window - self.read_buf.len() as u64
    }
}

struct Connection {
    id: StreamId,
    state: Mutex<State>,
    changed: Notify,
    done: Notify,
    // 一次 write 内各分片不可与其他 write 交错；等窗口时允许 resume 抢救丢失的 ACK。
    writer: AsyncMutex<()>,
    path: AsyncMutex<()>,
    // Data、Resume 和读取释放窗口共用一条 ACK 发送序列，避免旧快照覆盖新窗口。
    response: AsyncMutex<()>,
}

impl Connection {
    fn new(id: StreamId, epoch: u64, window: u64, opened: bool) -> Self {
        Self {
            id,
            state: Mutex::new(State {
                sender: StreamSenderState::new(id, epoch, window),
                receiver: StreamReceiverState::new(id, epoch, window),
                read_buf: VecDeque::new(),
                send_window: window,
                opened,
                end: None,
                resume_acked: false,
                needs_resume: false,
            }),
            changed: Notify::new(),
            done: Notify::new(),
            writer: AsyncMutex::default(),
            path: AsyncMutex::default(),
            response: AsyncMutex::default(),
        }
    }

    fn wake_closed(&self) {
        self.done.notify_waiters();
        self.changed.notify_waiters();
    }
}

/// 可克隆、可并发读写的双向流。两个方向的 epoch、窗口和累计位置互不影响。
#[derive(Clone)]
pub struct StreamConn {
    mux: StreamMux,
    inner: Arc<Connection>,
}

impl std::fmt::Debug for StreamConn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamConn")
            .field("id", &self.id())
            .finish_non_exhaustive()
    }
}

impl StreamConn {
    /// 返回流标识。
    pub fn id(&self) -> StreamId {
        self.inner.id
    }

    /// 本地或远端关闭后均返回 true；已接收的字节仍可读。
    pub fn is_closed(&self) -> bool {
        self.inner.state.lock().unwrap().end.is_some()
    }

    async fn send(&self, frame: StreamFrame) -> Result<()> {
        let done = self.inner.done.notified();
        self.inner.state.lock().unwrap().check_live()?;
        tokio::select! {
            biased;
            _ = done => Err(closed()),
            result = (self.mux.0.send)(frame) => result,
        }
    }

    async fn wait_until(&self, ready: impl Fn(&State) -> bool) -> Result<()> {
        loop {
            // 先创建 Notified，再检查条件；notify_waiters 在首次 poll 前也不会丢失。
            let changed = self.inner.changed.notified();
            {
                let state = self.inner.state.lock().unwrap();
                state.check_live()?;
                if ready(&state) {
                    return Ok(());
                }
            }
            changed.await;
        }
    }

    async fn handle(&self, frame: StreamFrame) -> Result<()> {
        match frame.kind {
            Kind::OpenAck | Kind::Ack => {
                let mut state = self.inner.state.lock().unwrap();
                state.check_live()?;
                let opening = frame.kind == Kind::OpenAck;
                let offset = if opening { 0 } else { frame.offset };
                state
                    .sender
                    .acknowledge(frame.epoch, offset, frame.window)?;
                state.send_window = frame.window;
                if opening {
                    state.opened = true;
                } else {
                    state.resume_acked = true;
                }
                self.inner.changed.notify_waiters();
                Ok(())
            }
            Kind::Data | Kind::Resume => {
                let _response = self.inner.response.lock().await;
                let ack = {
                    let mut state = self.inner.state.lock().unwrap();
                    state.check_live()?;
                    if frame.kind == Kind::Data {
                        let free = state.free();
                        let suffix = state.receiver.accept_with_credit(&frame, free)?;
                        state.read_buf.extend(suffix);
                        self.inner.changed.notify_waiters();
                    } else {
                        state.receiver.resume(frame.epoch, frame.offset)?;
                    }
                    state.receiver.ack(state.free())
                };
                self.send(ack).await
            }
            Kind::Close => self.terminate(Some(frame.epoch)).map(|_| ()),
            Kind::Open => unreachable!("Open handled by mux"),
        }
    }

    /// 读取可用字节；远端关闭且缓存耗尽后返回 0。需要获知失败时的进度请用 `read_with_progress`。
    pub async fn read(&self, buf: &mut [u8]) -> Result<usize> {
        self.read_with_progress(buf, &mut 0).await
    }

    /// 在发送窗口更新前写回本次实际读取量。即使更新失败或 Future 被取消，已读字节仍有效。
    pub async fn read_with_progress(&self, buf: &mut [u8], read: &mut usize) -> Result<usize> {
        *read = 0;
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let changed = self.inner.changed.notified();
            let _response = self.inner.response.lock().await;
            let ack = {
                let mut state = self.inner.state.lock().unwrap();
                if state.read_buf.is_empty() {
                    match state.end {
                        Some(End::Remote) => return Ok(0),
                        Some(End::Local) => return Err(closed()),
                        None => None,
                    }
                } else {
                    *read = buf.len().min(state.read_buf.len());
                    for (dst, byte) in buf.iter_mut().zip(state.read_buf.drain(..*read)) {
                        *dst = byte;
                    }
                    if state.end.is_some() {
                        return Ok(*read);
                    }
                    Some(state.receiver.ack(state.free()))
                }
            };
            if let Some(ack) = ack {
                ignore_gone(self.send(ack).await)?;
                return Ok(*read);
            }
            drop(_response);
            changed.await;
        }
    }

    /// 串行写入全部字节，窗口不足时等待。失败后应恢复，不能直接重写原数据。
    pub async fn write(&self, buf: &[u8]) -> Result<usize> {
        self.write_with_progress(buf, &mut 0).await
    }

    /// 每次发送前更新本次已纳入重传队列的字节总数，便于错误或超时后从未提交处继续。
    pub async fn write_with_progress(&self, buf: &[u8], written: &mut usize) -> Result<usize> {
        *written = 0;
        if buf.is_empty() {
            return Ok(0);
        }
        let _writer = self.inner.writer.lock().await;
        while *written < buf.len() {
            let path = self.inner.path.lock().await;
            let changed = self.inner.changed.notified();
            let frame = {
                let mut state = self.inner.state.lock().unwrap();
                state.check_live()?;
                if state.needs_resume {
                    return Err(Error::protocol("stream needs resume before writing"));
                }
                let outstanding = state.sender.next - state.sender.acked;
                let available = state.send_window.saturating_sub(outstanding);
                let chunk = (buf.len() - *written).min(self.mux.0.config.max_frame_size);
                let n = available.min(chunk as u64) as usize;
                if n == 0 {
                    None
                } else {
                    let frame = state.sender.data(&buf[*written..*written + n])?;
                    *written += n;
                    state.needs_resume = true;
                    Some(frame)
                }
            };
            if let Some(frame) = frame {
                self.send(frame).await?;
                self.inner.state.lock().unwrap().needs_resume = false;
            } else {
                drop(path);
                changed.await;
            }
        }
        Ok(*written)
    }

    /// 切换发送方向，等同代次 ACK 后只重传仍未确认的后缀。失败或取消后可再次调用。
    pub async fn resume(&self) -> Result<()> {
        let _path = self.inner.path.lock().await;
        let frame = {
            let mut state = self.inner.state.lock().unwrap();
            state.check_live()?;
            let epoch = state.sender.epoch.checked_add(1).ok_or_else(epoch_error)?;
            state.sender.epoch = epoch;
            state.resume_acked = false;
            state.needs_resume = true;
            StreamFrame {
                offset: state.sender.acked,
                ..StreamFrame::new(self.id(), Kind::Resume, epoch)
            }
        };
        self.send(frame).await?;
        self.wait_until(|state| state.resume_acked).await?;
        let frames = self.inner.state.lock().unwrap().sender.replay();
        for frame in frames {
            self.send(frame).await?;
        }
        self.inner.state.lock().unwrap().needs_resume = false;
        Ok(())
    }

    // 同时需要两把锁时始终先锁注册表。旧任务退出时不能删除复用同一 ID 的新流。
    fn terminate(&self, remote_epoch: Option<u64>) -> Result<Option<u64>> {
        let mut registry = self.mux.0.registry.lock().unwrap();
        let mut state = self.inner.state.lock().unwrap();
        if state.end.is_some() {
            return Ok(None);
        }
        if remote_epoch.is_some_and(|epoch| epoch != state.receiver.epoch) {
            return Err(epoch_error());
        }
        state.end = Some(if remote_epoch.is_some() {
            End::Remote
        } else {
            End::Local
        });
        if registry
            .streams
            .get(&self.id())
            .is_some_and(|conn| Arc::ptr_eq(conn, &self.inner))
        {
            registry.streams.remove(&self.id());
            registry
                .ready
                .retain(|conn| !Arc::ptr_eq(conn, &self.inner));
        }
        self.inner.wake_closed();
        Ok(Some(state.sender.epoch))
    }

    /// 先在本地终止，再尽力通知对端。重复关闭不再发帧。
    pub async fn close(&self) -> Result<()> {
        if let Some(epoch) = self.terminate(None)? {
            ignore_gone((self.mux.0.send)(StreamFrame::new(self.id(), Kind::Close, epoch)).await)?;
        }
        Ok(())
    }
}
