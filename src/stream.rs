//! 与 Go SDK 互通的 TTS 二进制帧、单向收发状态和双向字节流。

use std::collections::VecDeque;

use rand::{rngs::OsRng, TryRngCore};

use crate::{Error, Result};

mod conn;
pub use conn::{StreamConn, StreamMux, StreamMuxConfig};

const MAGIC: &[u8; 4] = b"TTS\x01";
const HEADER_SIZE: usize = 49;

/// 默认单向窗口（2 MiB）。
pub const DEFAULT_STREAM_WINDOW: u64 = 2 << 20;
/// 单帧负载上限（128 KiB），不计二进制帧头。
pub const DEFAULT_STREAM_MAX_FRAME: usize = 128 << 10;

/// 同一对端范围内的逻辑流标识。
pub type StreamId = [u8; 16];

/// 从操作系统随机源生成流标识。
pub fn new_stream_id() -> Result<StreamId> {
    let mut id = [0; 16];
    OsRng
        .try_fill_bytes(&mut id)
        .map_err(|e| Error::connection("new_stream_id", e.to_string()))?;
    Ok(id)
}

/// 帧类型的数值同时用于二进制帧和 WebSocket 协议。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum StreamFrameKind {
    /// 建立流。
    Open = 1,
    /// 确认建立。
    OpenAck,
    /// 切换发送路径。
    Resume,
    /// 传输字节。
    Data,
    /// 累计确认并通告可用窗口。
    Ack,
    /// 关闭流。
    Close,
}

impl TryFrom<u32> for StreamFrameKind {
    type Error = Error;

    fn try_from(value: u32) -> Result<Self> {
        match value {
            1 => Ok(Self::Open),
            2 => Ok(Self::OpenAck),
            3 => Ok(Self::Resume),
            4 => Ok(Self::Data),
            5 => Ok(Self::Ack),
            6 => Ok(Self::Close),
            _ => Err(Error::protocol(format!(
                "invalid stream frame kind {value}"
            ))),
        }
    }
}

/// 一帧逻辑流数据或控制信息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamFrame {
    /// 流标识。
    pub id: StreamId,
    /// 帧类型。
    pub kind: StreamFrameKind,
    /// 当前方向的路径代次。
    pub epoch: u64,
    /// 字节起点或累计确认位置。
    pub offset: u64,
    /// 通告的可用字节数。
    pub window: u64,
    /// Data 负载；控制帧应为空。
    pub payload: Vec<u8>,
}

impl StreamFrame {
    /// 构造偏移、窗口均为零的空帧。
    pub fn new(id: StreamId, kind: StreamFrameKind, epoch: u64) -> Self {
        Self {
            id,
            kind,
            epoch,
            offset: 0,
            window: 0,
            payload: Vec::new(),
        }
    }

    /// 编码为带 49 字节大端帧头的独立二进制帧。
    pub fn marshal_binary(&self) -> Result<Vec<u8>> {
        if self.payload.len() > DEFAULT_STREAM_MAX_FRAME {
            return Err(Error::validation("stream frame payload is too large"));
        }
        let mut out = Vec::with_capacity(HEADER_SIZE + self.payload.len());
        out.extend_from_slice(MAGIC);
        out.push(self.kind as u8);
        out.extend_from_slice(&self.id);
        out.extend_from_slice(&self.epoch.to_be_bytes());
        out.extend_from_slice(&self.offset.to_be_bytes());
        out.extend_from_slice(&self.window.to_be_bytes());
        out.extend_from_slice(&(self.payload.len() as u32).to_be_bytes());
        out.extend_from_slice(&self.payload);
        Ok(out)
    }
}

/// 只探测魔数和版本，不保证其余字段有效。
pub fn is_stream_frame(data: &[u8]) -> bool {
    data.starts_with(MAGIC)
}

/// 解码恰好一个二进制帧，拒绝截断、尾随数据和超限负载。
pub fn unmarshal_stream_frame(data: &[u8]) -> Result<StreamFrame> {
    if data.len() < HEADER_SIZE || !is_stream_frame(data) {
        return Err(Error::protocol("invalid stream frame header"));
    }
    let kind = StreamFrameKind::try_from(u32::from(data[4]))?;
    let len = u32::from_be_bytes(data[45..49].try_into().unwrap()) as usize;
    if len > DEFAULT_STREAM_MAX_FRAME || data.len() - HEADER_SIZE != len {
        return Err(Error::protocol("invalid stream payload length"));
    }
    Ok(StreamFrame {
        id: data[5..21].try_into().unwrap(),
        kind,
        epoch: u64::from_be_bytes(data[21..29].try_into().unwrap()),
        offset: u64::from_be_bytes(data[29..37].try_into().unwrap()),
        window: u64::from_be_bytes(data[37..45].try_into().unwrap()),
        payload: data[HEADER_SIZE..].to_vec(),
    })
}

fn initial_window(window: u64) -> u64 {
    if window == 0 {
        DEFAULT_STREAM_WINDOW
    } else {
        window
    }
}

fn epoch_error() -> Error {
    Error::protocol("stream path epoch is stale or not resumed")
}

fn credit_error() -> Error {
    Error::protocol("stream receive window exceeded")
}

/// 单向发送状态。独占修改；多任务共享时可使用 [`StreamConn`]。
#[derive(Debug)]
pub struct StreamSenderState {
    id: StreamId,
    epoch: u64,
    next: u64,
    acked: u64,
    window: u64,
    pending: VecDeque<StreamFrame>,
}

impl StreamSenderState {
    /// 创建发送端；初始窗口为零时使用默认值。
    pub fn new(id: StreamId, epoch: u64, window: u64) -> Self {
        Self {
            id,
            epoch,
            next: 0,
            acked: 0,
            window: initial_window(window),
            pending: VecDeque::new(),
        }
    }

    /// 返回 `(epoch, 下一发送位置, 累计确认位置, 最近非零窗口)`。
    pub fn snapshot(&self) -> (u64, u64, u64, u64) {
        (self.epoch, self.next, self.acked, self.window)
    }

    /// 预留窗口并保留待确认帧。传输失败后应恢复，不能再次提交相同字节。
    pub fn data(&mut self, payload: &[u8]) -> Result<StreamFrame> {
        if payload.is_empty() || payload.len() > DEFAULT_STREAM_MAX_FRAME {
            return Err(Error::validation("invalid stream data payload"));
        }
        let next = self
            .next
            .checked_add(payload.len() as u64)
            .ok_or_else(|| Error::protocol("stream offset overflow"))?;
        if next - self.acked > self.window {
            return Err(Error::protocol("stream send window is full"));
        }
        let frame = StreamFrame {
            offset: self.next,
            payload: payload.to_vec(),
            ..StreamFrame::new(self.id, StreamFrameKind::Data, self.epoch)
        };
        self.next = next;
        self.pending.push_back(frame.clone());
        Ok(frame)
    }

    /// 累计确认不能回退或越过已发送位置。零窗口由连接层单独执行背压。
    pub fn acknowledge(&mut self, epoch: u64, offset: u64, window: u64) -> Result<()> {
        if epoch != self.epoch {
            return Err(epoch_error());
        }
        if !(self.acked..=self.next).contains(&offset) {
            return Err(Error::protocol("invalid cumulative stream acknowledgement"));
        }
        self.acked = offset;
        if window != 0 {
            self.window = window;
        }
        while self
            .pending
            .front()
            .is_some_and(|f| f.offset + f.payload.len() as u64 <= offset)
        {
            self.pending.pop_front();
        }
        Ok(())
    }

    /// 切换到严格更新的代次，按原帧边界返回待重发后缀。
    pub fn resume(&mut self, epoch: u64, acknowledged_offset: u64) -> Result<Vec<StreamFrame>> {
        if epoch <= self.epoch {
            return Err(epoch_error());
        }
        self.acknowledge(self.epoch, acknowledged_offset, 0)?;
        self.epoch = epoch;
        Ok(self.replay())
    }

    fn replay(&self) -> Vec<StreamFrame> {
        self.pending
            .iter()
            .map(|f| {
                let offset = f.offset.max(self.acked);
                StreamFrame {
                    offset,
                    payload: f.payload[(offset - f.offset) as usize..].to_vec(),
                    ..StreamFrame::new(self.id, StreamFrameKind::Data, self.epoch)
                }
            })
            .collect()
    }
}

/// 单向接收状态，只交付连续且尚未接收的字节。
#[derive(Debug)]
pub struct StreamReceiverState {
    id: StreamId,
    epoch: u64,
    offset: u64,
    window: u64,
}

impl StreamReceiverState {
    /// 创建接收端；初始窗口为零时使用默认值。
    pub fn new(id: StreamId, epoch: u64, window: u64) -> Self {
        Self {
            id,
            epoch,
            offset: 0,
            window: initial_window(window),
        }
    }

    /// 返回 `(epoch, 累计接收位置, 窗口)`。
    pub fn snapshot(&self) -> (u64, u64, u64) {
        (self.epoch, self.offset, self.window)
    }

    fn ack(&self, window: u64) -> StreamFrame {
        StreamFrame {
            offset: self.offset,
            window,
            ..StreamFrame::new(self.id, StreamFrameKind::Ack, self.epoch)
        }
    }

    /// 对端可能丢过 ACK；保留本地累计位置并在新路径上重新确认。
    pub fn resume(&mut self, epoch: u64, offset: u64) -> Result<StreamFrame> {
        if epoch <= self.epoch {
            return Err(epoch_error());
        }
        if offset > self.offset {
            return Err(Error::protocol("invalid stream receiver resume state"));
        }
        self.epoch = epoch;
        Ok(self.ack(self.window))
    }

    /// 返回去重后的新增字节和 ACK。完全重复的帧仍需确认。
    pub fn accept(&mut self, frame: &StreamFrame) -> Result<(Vec<u8>, StreamFrame)> {
        let payload = self.accept_with_credit(frame, self.window)?;
        Ok((payload.to_vec(), self.ack(self.window)))
    }

    fn accept_with_credit<'a>(&mut self, frame: &'a StreamFrame, free: u64) -> Result<&'a [u8]> {
        if frame.id != self.id || frame.kind != StreamFrameKind::Data {
            return Err(Error::protocol("stream frame does not belong to receiver"));
        }
        if frame.epoch != self.epoch {
            return Err(epoch_error());
        }
        if frame.offset > self.offset {
            return Err(Error::protocol("stream data offset has a gap"));
        }
        let skip = (self.offset - frame.offset).min(frame.payload.len() as u64) as usize;
        let suffix = &frame.payload[skip..];
        if suffix.len() as u64 > free {
            return Err(credit_error());
        }
        self.offset = self
            .offset
            .checked_add(suffix.len() as u64)
            .ok_or_else(credit_error)?;
        Ok(suffix)
    }
}
