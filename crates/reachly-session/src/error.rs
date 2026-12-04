//! 会话层错误。
//!
//! 所有等待都由 [`crate::SessionConfig`] 的上限约束：超时是 [`SessionError::Timeout`]，
//! 不会静默挂起。

use std::time::Duration;

/// 会话层统一错误。
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// 信令连接建立失败，或发送队列已关闭。
    #[error("signaling error: {0}")]
    Signaling(#[from] reachly_signaling::ClientError),

    /// 媒体传输层失败。
    #[error("transport error: {0}")]
    Transport(#[from] reachly_transport::TransportError),

    /// 设备身份或密码学原语失败。
    #[error("identity error: {0}")]
    Identity(#[from] reachly_protocol::identity::IdentityError),

    /// 生成 nonce 失败（CSPRNG 不可用）。
    #[error("failed to generate a nonce: {0}")]
    Rng(String),

    /// 某一步等待超时。
    #[error("timed out after {timeout:?} waiting for {stage}")]
    Timeout {
        /// 卡在哪一步（消息名或动作名）。
        stage: &'static str,
        /// 该步的预算。
        timeout: Duration,
    },

    /// 等对端消息时信令连接先关闭了。
    #[error("signaling connection closed while waiting for {stage}")]
    Closed {
        /// 关闭时正在等的那一步。
        stage: &'static str,
    },

    /// 受控端拒绝了密码。
    #[error("the agent rejected authentication: {message}")]
    AuthRejected {
        /// 受控端给出的原因，原样转述。
        message: String,
    },

    /// 服务端拒绝了连接请求（例如目标离线）。
    #[error("connect request failed: {message}")]
    ConnectFailed {
        /// 服务端给出的原因。
        message: String,
    },

    /// 受控端注册失败。
    #[error("agent registration failed: {message}")]
    RegisterRejected {
        /// 服务端给出的原因。
        message: String,
    },

    /// 媒体传输层报告连接失败。
    #[error("the transport failed: {reason}")]
    TransportFailed {
        /// 传输层给出的原因。
        reason: String,
    },

    /// 握手期间收到了不属于当前步骤的消息。
    #[error("unexpected {kind} while waiting for {stage}")]
    UnexpectedMessage {
        /// 期望的消息或动作。
        stage: &'static str,
        /// 实际收到的消息类型名。
        kind: &'static str,
    },

    /// 消息顺序或内容违反协议。
    #[error("protocol violation: {0}")]
    Protocol(String),
}
