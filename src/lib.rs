//! turntf Rust SDK
//!
//! turntf 是一个实时消息推送平台的 Rust 客户端 SDK，提供基于 WebSocket 的实时通信
//! 和基于 HTTP REST 的 API 操作能力。
//!
//! # 功能特性
//!
//! - **WebSocket 实时通信** - 通过长连接接收消息推送和事件通知
//! - **HTTP REST API** - 用户管理、元数据管理、消息收发等操作
//! - **自动重连** - 支持指数退避的自动重连机制
//! - **消息去重** - 通过游标存储机制确保消息不重复接收
//! - **频道订阅** - 支持频道订阅/取消订阅
//! - **用户黑名单** - 支持用户屏蔽管理
//! - **集群查询** - 支持集群节点和在线用户查询
//!
//! # 快速开始
//!
//! ```ignore
//! use turntf::{Client, Config, Credentials, plain_password};
//! use futures_util::StreamExt;
//!
//! let config = Config::new(
//!     "http://localhost:8080",
//!     Credentials {
//!         node_id: 1,
//!         user_id: 42,
//!         password: plain_password("my_password")?,
//!     },
//! );
//!
//! let client = Client::new(config)?;
//! // 订阅消息事件
//! let mut subscription = client.subscribe().await;
//! client.connect().await?;
//! while let Some(event) = subscription.next().await {
//!     // 处理事件...
//! }
//! ```
//!
//! # 模块结构
//!
//! - [`Client`] 和 [`ClientEvent`]：WebSocket 实时通信和事件订阅
//! - [`HttpClient`]：HTTP REST API 客户端
//! - [`StreamMux`] 和 [`StreamConn`]：可恢复双向字节流
//! - [`Relay`] 和 [`RelayConnection`]：基于定向瞬时包的点对点连接
//! - [`CursorStore`]：游标存储抽象
//! - [`PasswordInput`]：密码输入与编码
//! - [`Error`]：SDK 错误类型

mod client;
mod errors;
mod http;
mod mapping;
mod password;
mod relay;
mod store;
mod stream;
mod stream_transport;
mod types;
mod validation;

/// Protobuf 生成的代码模块，包含客户端与服务器通信的协议定义和 relay 协议。
pub(crate) mod proto {
    include!(concat!(env!("OUT_DIR"), "/notifier.client.v1.rs"));
    include!(concat!(env!("OUT_DIR"), "/notifier.relay.v1.rs"));
}

// === 公开 API 重导出 ===

pub use client::{Client, ClientEvent, ClientSubscription, Config};
pub use errors::{
    ClosedError, ConnectionError, DisconnectedError, Error, NotConnectedError, ProtocolError,
    Result, ServerError, StoreError, ValidationError,
};
pub use http::HttpClient;
pub use password::{hash_password, hashed_password, plain_password, PasswordInput, PasswordSource};
pub use relay::{Relay, RelayConnection, RelayRecvStream};
pub use store::{BoxError, CursorStore, MemoryCursorStore};
pub use stream::*;
pub use stream_transport::{
    StreamSendMetadata, StreamSendResult, DEFAULT_STREAM_SEND_PENDING_LIMIT,
};
pub use types::{
    Attachment, AttachmentType, BlacklistEntry, ClusterNode, CreateUserRequest, Credentials,
    DeleteUserResult, DeliveryMode, Event, EventLogTrimStatus, ListUsersRequest, LoggedInUser,
    LoginInfo, Message, MessageCursor, MessageTrimStatus, OnlineNodePresence, OperationsStatus,
    Packet, PeerOriginStatus, PeerStatus, ProjectionStatus, RelayAccepted, RelayConfig,
    RelayConfigBuilder, RelayEnvelope, RelayError, RelayKind, RelayOrphan, RelayState, Reliability,
    ResolvedSession, ResolvedUserSessions, ScanUserMetadataRequest, SessionRef, Subscription,
    UpdateUserRequest, UpsertUserMetadataRequest, User, UserMetadata, UserMetadataScanResult,
    UserMetadataTypedValue, UserRef, RELAY_ERROR_ACK_TIMEOUT, RELAY_ERROR_CLIENT_CLOSED,
    RELAY_ERROR_CLOSE_TIMEOUT, RELAY_ERROR_DUPLICATE_OPEN, RELAY_ERROR_IDLE_TIMEOUT,
    RELAY_ERROR_MAX_RETRANSMIT, RELAY_ERROR_NOT_CONNECTED, RELAY_ERROR_OPEN_TIMEOUT,
    RELAY_ERROR_PROTOCOL, RELAY_ERROR_RECEIVE_OVERFLOW, RELAY_ERROR_RECEIVE_TIMEOUT,
    RELAY_ERROR_REMOTE_CLOSE, RELAY_ERROR_SEND_TIMEOUT, USER_METADATA_SYSTEM_PREFIX,
    USER_METADATA_VISIBLE_TO_OTHERS_KEY,
};
