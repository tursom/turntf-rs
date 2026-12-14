use crate::validation::{validate_session_ref, validate_user_ref};
use crate::{
    Error, Result, SessionRef, StreamFrame, StreamFrameKind, StreamId, UserRef,
    DEFAULT_STREAM_MAX_FRAME,
};

/// 每个连接最多同时等待的 Stream 发送结果数。
pub const DEFAULT_STREAM_SEND_PENDING_LIMIT: usize = 1024;

/// 跟踪发送时保留的路由和路径版本，不保留帧内容。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamSendMetadata {
    /// 目标用户。
    pub target: UserRef,
    /// 定向发送的目标会话。
    pub target_session: Option<SessionRef>,
    /// 逻辑流 ID。
    pub stream_id: StreamId,
    /// 帧类型。
    pub kind: StreamFrameKind,
    /// 发送时的路径版本，切换路径后可据此忽略旧结果。
    pub epoch: u64,
}

impl StreamSendMetadata {
    pub(crate) fn new(
        target: UserRef,
        target_session: Option<SessionRef>,
        frame: &StreamFrame,
    ) -> Result<Self> {
        validate_user_ref(&target, "target")?;
        if let Some(session) = &target_session {
            validate_session_ref(session, "target_session")?;
        }
        if frame.payload.len() > DEFAULT_STREAM_MAX_FRAME {
            return Err(Error::validation("stream payload exceeds 128 KiB"));
        }
        Ok(Self {
            target,
            target_session,
            stream_id: frame.id,
            kind: frame.kind,
            epoch: frame.epoch,
        })
    }
}

/// 逐帧发送的异步结果。成功表示服务端接受转发，不是对端的累计 ACK。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamSendResult {
    /// `Client::send_stream_frame_tracked` 返回的请求 ID。
    pub request_id: u64,
    /// 原帧的路由和路径版本。
    pub metadata: StreamSendMetadata,
    /// 服务端结果，或本地断开、关闭错误。
    pub result: Result<()>,
}
