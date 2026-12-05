//! Reachly 会话层：鉴权与 SDP 协商。
//!
//! # 两层结构（R3）
//!
//! 1. **纯状态机** [`ControllerHandshake`] / [`AgentHandshake`]：输入 [`Envelope`]，
//!    输出 [`Action`]；不引用 webrtc 类型、不做 IO、不 async，因此可以用脚本化的消息
//!    序列完整测试。
//! 2. **异步门面** [`ControllerSession`] / [`AgentSession`]：持有 [`reachly_signaling`]
//!    的客户端与 [`MediaBackend`] 建出的 [`Transport`]，把 [`Action`] 映射成传输调用。
//!
//! # M2 的连接约定（与 M0 探针相反，见 spec §4.1）
//!
//! **媒体发送方（受控端）在鉴权通过后出 offer**，控端回 answer（recvonly
//! transceiver）。M0 探针里控端出 offer 只是为了验证信令转发。
//!
//! # 消息序列
//!
//! 控端 → `ConnectRequest{target, nonce}`；受控端收 `AuthChallenge{session_id, nonce}`；
//! 控端用自己生成并记住的 nonce 算 `proof = HMAC-SHA256(password, session_id || 0x00 || nonce)`
//! 并回 `AuthResponse{session_id, proof}`；受控端用
//! [`reachly_protocol::identity::verify_auth_proof`] 校验后回 `AuthResult{ok, error}`；
//! 通过后受控端 `SessionDescription{Offer}`、控端 `SessionDescription{Answer}`。
//! `IceCandidate` 在 M2 是非 trickle（候选已包含在 SDP 里），收到即忽略。

pub mod agent;
pub mod config;
pub mod controller;
pub mod error;
mod media;

use std::time::Duration;

use reachly_protocol::messages::{Envelope, envelope::Body};
use reachly_transport::TransportEvent;
use tokio::sync::{broadcast, mpsc};

pub use agent::{AcceptedSession, AgentHandshake, AgentSession};
pub use config::SessionConfig;
pub use controller::{ControllerHandshake, ControllerSession};
pub use error::SessionError;
pub use media::{
    CtrlEndpoints, CtrlReceiver, CtrlRecv, CtrlSend, CtrlSender, MediaBackend, MediaHandle,
    WebrtcMedia,
};

/// 纯状态机在一步输入后要求门面执行的动作。
///
/// 状态机只决定「做什么」，不碰 webrtc：门面把 [`Action::CreateOffer`] /
/// [`Action::AcceptOffer`] / [`Action::AcceptAnswer`] 映射成
/// [`reachly_transport::Transport`] 的调用，再把拿到的 SDP 交回状态机
/// （[`AgentHandshake::created_offer`]、[`ControllerHandshake::answered`]），
/// 由状态机生成带 `session_id` 与 `message_id` 的信令消息。
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// 通过信令发一条消息。
    Send(Envelope),

    /// 受控端：媒体发送方生成本端 SDP offer。
    CreateOffer {
        /// 本会话 ID。
        session_id: String,
    },

    /// 控端：接受远端 offer 并生成本端 answer。
    AcceptOffer {
        /// 本会话 ID。
        session_id: String,
        /// 远端 offer 的完整 SDP。
        sdp: String,
    },

    /// 受控端：接受远端 answer。
    AcceptAnswer {
        /// 远端 answer 的完整 SDP。
        sdp: String,
    },

    /// 传输层已报告 `Connected`，握手完成。
    Connected {
        /// 本会话 ID。
        session_id: String,
    },

    /// 本会话不可继续（例如密码不符），门面应记录原因并回到待机。
    Reject {
        /// 拒绝原因。
        reason: String,
    },
}

/// 消息类型名，仅用于错误与日志，避免把 SDP 正文打进错误信息。
pub(crate) fn body_kind(body: Option<&Body>) -> &'static str {
    match body {
        None => "missing body",
        Some(Body::RegisterRequest(_)) => "RegisterRequest",
        Some(Body::RegisterResponse(_)) => "RegisterResponse",
        Some(Body::ConnectRequest(_)) => "ConnectRequest",
        Some(Body::ConnectResponse(_)) => "ConnectResponse",
        Some(Body::AuthChallenge(_)) => "AuthChallenge",
        Some(Body::AuthResponse(_)) => "AuthResponse",
        Some(Body::AuthResult(_)) => "AuthResult",
        Some(Body::SessionDescription(_)) => "SessionDescription",
        Some(Body::IceCandidate(_)) => "IceCandidate",
        Some(Body::TurnCredentials(_)) => "TurnCredentials",
        Some(Body::Heartbeat(_)) => "Heartbeat",
        Some(Body::Abort(_)) => "Abort",
    }
}

/// 生成 32 字节 CSPRNG nonce（控端一次性挑战材料）。
pub(crate) fn random_nonce() -> Result<Vec<u8>, SessionError> {
    let mut nonce = [0u8; 32];
    getrandom::fill(&mut nonce).map_err(|error| SessionError::Rng(error.to_string()))?;
    Ok(nonce.to_vec())
}

/// 在 `timeout` 内等一条信令消息；超时与连接关闭都变成具体错误。
pub(crate) async fn recv_envelope(
    incoming: &mut mpsc::Receiver<Envelope>,
    timeout: Duration,
    stage: &'static str,
) -> Result<Envelope, SessionError> {
    match tokio::time::timeout(timeout, incoming.recv()).await {
        Ok(Some(envelope)) => Ok(envelope),
        Ok(None) => Err(SessionError::Closed { stage }),
        Err(_) => Err(SessionError::Timeout { stage, timeout }),
    }
}

/// 在 `timeout` 内等传输层报告 `Connected`。
///
/// 整个等待共用一个截止时间，不会因为无关事件（候选、断线重连）把预算无限续期。
pub(crate) async fn wait_transport_connected(
    events: &mut broadcast::Receiver<TransportEvent>,
    timeout: Duration,
) -> Result<(), SessionError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match tokio::time::timeout_at(deadline, events.recv()).await {
            Ok(Ok(TransportEvent::Connected)) => return Ok(()),
            Ok(Ok(TransportEvent::Failed(reason))) => {
                return Err(SessionError::TransportFailed { reason });
            }
            // 候选、断线等不影响握手完成；`recv` 下一次会给出更新的事件。
            Ok(Ok(_)) => {}
            Ok(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                tracing::debug!(skipped, "transport event receiver lagged");
            }
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return Err(SessionError::Protocol(
                    "transport event channel closed before Connected".to_owned(),
                ));
            }
            Err(_) => {
                return Err(SessionError::Timeout {
                    stage: "transport connected",
                    timeout,
                });
            }
        }
    }
}

/// 在 `timeout` 内等传输层报告 `ctrl` 通道打开（[`TransportEvent::CtrlOpened`]）。
///
/// 通道在 `Connected` 之后异步打开，[`ControllerSession::wait_ctrl`] 用它把「还没好」
/// 变成有上限的等待，调用方不需要轮询。整个等待共用一个截止时间，无关事件不会续期。
pub(crate) async fn wait_transport_ctrl_opened(
    events: &mut broadcast::Receiver<TransportEvent>,
    timeout: Duration,
) -> Result<(), SessionError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match tokio::time::timeout_at(deadline, events.recv()).await {
            Ok(Ok(TransportEvent::CtrlOpened)) => return Ok(()),
            Ok(Ok(TransportEvent::Failed(reason))) => {
                return Err(SessionError::TransportFailed { reason });
            }
            // A disconnected/closed transport will never open `ctrl`: fail now instead of
            // spending the whole deadline waiting for an event that cannot arrive.
            Ok(Ok(TransportEvent::Disconnected)) => {
                return Err(SessionError::TransportFailed {
                    reason: "the media transport disconnected before the ctrl channel opened"
                        .to_owned(),
                });
            }
            // 候选、视频轨等不影响 ctrl 通道；`recv` 下一次会给出更新的事件。
            Ok(Ok(_)) => {}
            Ok(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                tracing::debug!(skipped, "transport event receiver lagged");
            }
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return Err(SessionError::TransportFailed {
                    reason: "the transport event channel closed before the ctrl channel opened"
                        .to_owned(),
                });
            }
            Err(_) => {
                return Err(SessionError::Timeout {
                    stage: "ctrl channel open",
                    timeout,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::{broadcast, mpsc};

    use super::{
        SessionError, recv_envelope, wait_transport_connected, wait_transport_ctrl_opened,
    };
    use reachly_protocol::messages::Envelope;
    use reachly_transport::TransportEvent;

    #[tokio::test]
    async fn recv_envelope_times_out_with_a_typed_error() {
        let (_sender, mut incoming) = mpsc::channel::<Envelope>(1);
        let timeout = Duration::from_millis(10);

        let error = recv_envelope(&mut incoming, timeout, "AuthResponse")
            .await
            .expect_err("an empty channel must time out");
        match error {
            SessionError::Timeout {
                stage,
                timeout: got,
            } => {
                assert_eq!(stage, "AuthResponse");
                assert_eq!(got, timeout);
            }
            other => panic!("expected Timeout, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn wait_transport_connected_reports_a_transport_failure() {
        let (sender, mut events) = broadcast::channel(4);
        sender
            .send(TransportEvent::Failed("ice failed".to_owned()))
            .expect("send a failure event");

        let error = wait_transport_connected(&mut events, Duration::from_secs(1))
            .await
            .expect_err("a failure must not be mistaken for Connected");
        match error {
            SessionError::TransportFailed { reason } => assert_eq!(reason, "ice failed"),
            other => panic!("expected TransportFailed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn wait_transport_ctrl_opened_ignores_unrelated_events() {
        let (sender, mut events) = broadcast::channel(4);
        sender
            .send(TransportEvent::Connected)
            .expect("send an unrelated event");
        sender
            .send(TransportEvent::CtrlOpened)
            .expect("send the ctrl event");

        wait_transport_ctrl_opened(&mut events, Duration::from_secs(1))
            .await
            .expect("an unrelated event must not stand in for CtrlOpened");
    }

    #[tokio::test]
    async fn wait_transport_ctrl_opened_fails_fast_when_the_transport_disconnects() {
        let (sender, mut events) = broadcast::channel(4);
        sender
            .send(TransportEvent::Disconnected)
            .expect("send a disconnect event");

        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            wait_transport_ctrl_opened(&mut events, Duration::from_secs(60)),
        )
        .await
        .expect("Disconnected must fail the wait instead of keeping it alive");
        assert!(
            matches!(result, Err(SessionError::TransportFailed { .. })),
            "a disconnected transport must be a transport error, got {result:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the wait must not consume the ctrl deadline"
        );
    }

    #[tokio::test]
    async fn wait_transport_ctrl_opened_times_out_with_a_typed_error() {
        let (_sender, mut events) = broadcast::channel::<TransportEvent>(1);
        let timeout = Duration::from_millis(10);

        let error = wait_transport_ctrl_opened(&mut events, timeout)
            .await
            .expect_err("a channel that never opens must time out");
        match error {
            SessionError::Timeout {
                stage,
                timeout: got,
            } => {
                assert_eq!(stage, "ctrl channel open");
                assert_eq!(got, timeout);
            }
            other => panic!("expected Timeout, got {other:?}"),
        }
    }
}
