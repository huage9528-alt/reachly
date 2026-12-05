//! 会话层错误。
//!
//! 握手阶段每一步等待都由 [`crate::SessionConfig`] 的上限约束：超时是
//! [`SessionError::Timeout`]，不会静默挂起。受控端「等一台上线的控端」属于待机，不设上限
//! （见 [`crate::AgentSession::accept_one`]）。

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

    /// 握手期间信令连接被重连替换了。
    ///
    /// 服务端在旧 socket 断开时已经销毁该 `session_id` 的会话，继续用旧会话发消息只会
    /// 被拒绝；门面因此中止这次握手，让调用方重新发起一次完整会话。已经建立的媒体
    /// 传输不受重连影响（重连路径本身不碰媒体）。
    #[error(
        "the signaling connection was re-established during the handshake; \
         the in-flight session is gone and must be restarted"
    )]
    SignalingReconnected,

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

    /// offer 里的 DTLS 指纹没能建立可信绑定。
    ///
    /// 受控端侧表示「SDP 里没有指纹、签不出 offer」；控端侧覆盖验证的全部失败：
    /// 属性缺失/编码错误、SDP 没有指纹、签名不匹配、公钥派生的设备 ID 不是控端输入
    /// 的那个。**不**降级为「不校验继续」。
    #[error("the signed DTLS fingerprint was rejected: {reason}")]
    FingerprintRejected {
        /// 具体哪一步没通过，便于日志与区分。
        reason: String,
    },

    /// 建连后从传输层读到的远端 DTLS 指纹与 offer 里签名过的不一致（或读不到）。
    ///
    /// 与 [`Self::FingerprintRejected`] 分开：签名本身可信，但实际协商的证书不是
    /// 签名覆盖的那一张——可能有人只改 SDP 之外的东西，或传输层被替换。
    #[error("the remote DTLS fingerprint did not match the signed offer: {reason}")]
    FingerprintMismatch {
        /// 签名指纹与实际远端指纹（或读取失败原因）。
        reason: String,
    },

    /// 消息顺序或内容违反协议。
    #[error("protocol violation: {0}")]
    Protocol(String),
}

impl SessionError {
    /// Whether a failure means the agent can no longer use this signaling connection.
    ///
    /// The agent's outer loop retries per-session failures (auth timeout, unexpected message,
    /// transport/SDP error) and keeps serving `accept_one`. A closed signaling connection or a
    /// failed enqueue is different: there is no client left to wait on, so the agent must exit.
    pub fn is_fatal_for_agent(&self) -> bool {
        matches!(self, Self::Signaling(_) | Self::Closed { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::SessionError;
    use reachly_signaling::ClientError;
    use std::time::Duration;

    #[test]
    fn only_signaling_loss_is_fatal_for_the_agent() {
        assert!(
            !SessionError::Timeout {
                stage: "AuthResponse",
                timeout: Duration::from_secs(5),
            }
            .is_fatal_for_agent(),
            "a per-session handshake timeout must be retryable"
        );
        assert!(
            !SessionError::UnexpectedMessage {
                stage: "AuthResponse",
                kind: "Abort",
            }
            .is_fatal_for_agent()
        );
        assert!(
            SessionError::Closed {
                stage: "AuthResponse"
            }
            .is_fatal_for_agent(),
            "losing signaling means there is no client left to accept on"
        );
        assert!(SessionError::Signaling(ClientError::Closed).is_fatal_for_agent());
        assert!(
            !SessionError::SignalingReconnected.is_fatal_for_agent(),
            "a re-established signaling link can serve the next controller"
        );
    }
}
