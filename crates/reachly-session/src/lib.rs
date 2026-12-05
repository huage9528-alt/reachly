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
//!
//! # Trickle ICE 与 TURN 凭据
//!
//! M5 起 SDP 交换与候选交换是分开的：门面用 `create_offer_trickle` /
//! `accept_offer_trickle` 尽快拿到 SDP，之后把 [`TransportEvent::LocalCandidate`] 逐条
//! 转成 `IceCandidate` 信令消息；收到对端候选就交给
//! [`reachly_transport::Transport::add_remote_candidate_str`]。远端 SDP 应用之前收到的
//! 候选先缓冲，应用后按到达顺序补发。会话建立之后由 crate 内的会话期 ICE 转发任务
//! 继续转发，直到媒体传输析构。
//!
//! TURN URL 属于运维配置（[`SessionConfig::turn_urls`]），不在协议里；信令服务只在
//! `AuthResult{ok:true}` 之后下发短期凭据 [`reachly_protocol::messages::TurnCredentials`]。
//! 两个门面都在创建媒体传输之前等凭据，预算为
//! `min(handshake_timeout, 500 ms)`（见 [`SessionConfig::turn_credentials_timeout`]）：
//! 拿到就用 [`SessionConfig::ice_config`] 组出带凭据的 ICE server 列表，超时则按
//! host/STUN-only 继续并计 [`IceStats::turn_credentials_timeout`]；传输建好之后才到的
//! 凭据被忽略并计 [`IceStats::turn_credentials_late`]（本端 PeerConnection 的配置在
//! 创建时固定，不会重配，下一次会话才可能生效）。
//!
//! 会话 ID 不匹配的候选被丢弃并计 [`IceStats::candidates_unknown_session`]；计数通过
//! [`ControllerSession::ice_stats`] / [`AcceptedSession::ice_stats`] 读出。
//!
//! # 签名 DTLS 指纹（M5）
//!
//! 信令服务能看到并改写 SDP，所以媒体身份不能只靠 SDP 里的 `a=fingerprint`。受控端
//! 在发出 offer 前用自己的 [`reachly_protocol::identity::DeviceIdentity`] 对
//! `session_id || 0x00 || 指纹` 签名，并把签名与公钥追加为 `a=x-reachly-sig` /
//! `a=x-reachly-pubkey`；控端收到 offer 后验签并确认公钥派生的设备 ID 等于用户输入的
//! 目标，失败返回 [`SessionError::FingerprintRejected`]、绝不退回未签名。DTLS 建连后
//! 控端再用 [`fingerprint_matches`] 比对传输层报告的对端证书指纹与签名覆盖的指纹，
//! 不一致时关闭传输并返回 [`SessionError::FingerprintMismatch`]。
//!
//! # 通道与统计
//!
//! 媒体连接上除视频轨外还有两条 DataChannel：`ctrl`（键鼠事件与会话控制记录）与
//! `clip`（剪贴板文本，≤1 MiB/条）。两条通道都在 `Connected` 之后由 SCTP 异步打开，
//! 所以门面把「取句柄」与「等打开」分开：
//!
//! - 控端：[`ControllerSession::ctrl_sender`] / [`ControllerSession::wait_ctrl`] 拿
//!   `ctrl` 发送端；[`ControllerSession::clip_sender`] / [`ControllerSession::wait_clip`]
//!   拿 `clip` 发送端。
//! - 受控端：[`AcceptedSession::ctrl_receiver`] / [`AcceptedSession::clip_receiver`]
//!   各取一次接收端，打开前返回 `None`。
//!
//! 就绪通知不另设事件枚举：门面已经持有传输事件流，`wait_ctrl` / `wait_clip` 直接等
//! [`TransportEvent::CtrlOpened`] / [`TransportEvent::ClipOpened`]，受控端用
//! [`AcceptedSession::events`] 等同样的事件。
//!
//! 会话统计（RTT、丢包、收发字节）只在具体传输类型上（`WebrtcTransport::stats`），
//! 不在 `Transport` trait 上；门面通过 [`StatsSource`] 接缝读取，见
//! [`ControllerSession::transport_stats`] / [`AcceptedSession::transport_stats`]。

pub mod agent;
pub mod config;
pub mod controller;
pub mod error;
mod fingerprint;
mod ice;
mod media;
pub mod restart;

use std::sync::Arc;
use std::time::Duration;

use reachly_protocol::messages::{Envelope, IceCandidate, envelope::Body};
use reachly_signaling::{Dialer, Jitter, Sleeper};
use reachly_transport::{TransportEvent, TransportStats};
use tokio::sync::{broadcast, mpsc, watch};

pub use agent::{AcceptedSession, AgentHandshake, AgentSession};
pub use config::{IceConfig, IcePolicy, SessionConfig};
pub use controller::{ControllerHandshake, ControllerSession};
pub use error::SessionError;
pub use fingerprint::fingerprint_matches;
pub use ice::IceStats;
pub use media::{
    ClipEndpoints, ClipReceiver, ClipRecv, ClipSend, ClipSender, CtrlEndpoints, CtrlReceiver,
    CtrlRecv, CtrlSend, CtrlSender, MediaBackend, MediaHandle, StatsSource, WebrtcMedia,
};
pub use restart::{IceRestartPolicy, IceRestartState, RestartDecision, RestartTracker};

/// 可注入的信令建连组件。
///
/// 生产路径用 [`SignalingRuntime::default`]（真实 websocket + tokio 定时器 + 随机抖动）；
/// 门面测试用 fake 拨号器/记录型时钟，从而在不碰网络、不 `sleep` 的情况下验证重连节奏。
#[derive(Clone)]
pub struct SignalingRuntime {
    /// 拨号器。
    pub dialer: Arc<dyn Dialer>,
    /// 退避等待的时钟。
    pub sleeper: Arc<dyn Sleeper>,
    /// 抖动采样来源。
    pub jitter: Arc<dyn Jitter>,
}

impl Default for SignalingRuntime {
    fn default() -> Self {
        Self {
            dialer: Arc::new(reachly_signaling::WebSocketDialer),
            sleeper: Arc::new(reachly_signaling::TokioSleeper),
            jitter: Arc::new(reachly_signaling::RandomJitter),
        }
    }
}

impl std::fmt::Debug for SignalingRuntime {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SignalingRuntime")
            .finish_non_exhaustive()
    }
}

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

    /// 本端收集到一条 ICE 候选，门面应经信令转发给对端。
    ///
    /// 与 [`Action::Send`] 分开是为了让候选的 `message_id` 也由状态机分配（保证与
    /// SDP 消息共用同一条严格递增的序列），同时让纯状态机测试能直接断言「在哪个
    /// 阶段才允许发候选」。`mid` / `index` 缺省时分别编码成空串与 0。
    SendCandidate {
        /// 本会话 ID。
        session_id: String,
        /// RFC 8839 的 candidate-attribute 字符串。
        candidate: String,
        /// 候选所属 `m=` 段的 mid。
        mid: Option<String>,
        /// 候选所属 `m=` 段的下标。
        index: Option<u16>,
        /// 信令消息 ID。
        message_id: u64,
    },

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

/// 把本端候选编码成 `IceCandidate` 信令消息。
///
/// 协议里的 `sdp_mid` / `sdp_mline_index` 没有 optional 语义：缺省 mid 编码成空串、
/// 缺省下标编码成 0，接收端再把空串解释回 `None`（见 `ice::RemoteCandidate`）。
pub(crate) fn ice_candidate_envelope(
    session_id: &str,
    candidate: &str,
    mid: Option<&str>,
    index: Option<u16>,
    message_id: u64,
) -> Envelope {
    Envelope::new(
        Body::IceCandidate(IceCandidate {
            session_id: session_id.to_owned(),
            candidate: candidate.to_owned(),
            sdp_mid: mid.unwrap_or_default().to_owned(),
            sdp_mline_index: index.map(u32::from).unwrap_or(0),
        }),
        message_id,
    )
}

/// 把本端候选转成要发出的信令消息；非候选动作返回 `None`。
pub(crate) fn local_candidate_envelope(
    action: Option<Action>,
) -> Result<Option<Envelope>, SessionError> {
    match action {
        Some(Action::SendCandidate {
            session_id,
            candidate,
            mid,
            index,
            message_id,
        }) => Ok(Some(ice_candidate_envelope(
            &session_id,
            &candidate,
            mid.as_deref(),
            index,
            message_id,
        ))),
        Some(other) => Err(SessionError::Protocol(format!(
            "the state machine produced {other:?} instead of a candidate send action"
        ))),
        None => Ok(None),
    }
}

/// 握手等待期间从两条流里先到的一个输入。
#[derive(Debug)]
pub(crate) enum HandshakeStep {
    /// 信令消息；`None` 表示信令连接关闭。
    Envelope(Option<Envelope>),
    /// 传输事件；错误是 broadcast 的滞后/关闭。
    Event(Result<TransportEvent, broadcast::error::RecvError>),
    /// 信令连接被重连替换：当前握手已失效。
    Reconnected,
}

/// 在同一个截止时间下等「下一条信令消息」或「下一个传输事件」。
///
/// 整个等待共用一个 `deadline`：候选事件再多也不会把「等对端消息」的预算无限续期。
/// 超时返回 [`SessionError::Timeout`]，与 [`recv_envelope`] 的语义一致。
pub(crate) async fn wait_handshake_step(
    incoming: &mut mpsc::Receiver<Envelope>,
    events: &mut broadcast::Receiver<TransportEvent>,
    generation: &mut watch::Receiver<u64>,
    deadline: tokio::time::Instant,
    timeout: Duration,
    stage: &'static str,
) -> Result<HandshakeStep, SessionError> {
    match tokio::time::timeout_at(deadline, async {
        tokio::select! {
            biased;
            envelope = incoming.recv() => HandshakeStep::Envelope(envelope),
            event = events.recv() => HandshakeStep::Event(event),
            // A reconnect means the server dropped the in-flight session; continuing to wait
            // would only time out (or send into a dead session id).
            _ = generation.changed() => HandshakeStep::Reconnected,
        }
    })
    .await
    {
        Ok(HandshakeStep::Reconnected) => Err(SessionError::SignalingReconnected),
        Ok(step) => Ok(step),
        Err(_) => Err(SessionError::Timeout { stage, timeout }),
    }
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

/// 门面等待的 DataChannel 种类。
///
/// 两种通道的打开流程完全一样（句柄先就位，再广播 `*Opened`），差异只在事件、超时的
/// `stage` 文案与错误信息里的通道名，所以共用一个等待实现。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DataChannel {
    Ctrl,
    Clip,
}

impl DataChannel {
    /// 通道打开的传输事件。
    fn opened(self) -> TransportEvent {
        match self {
            Self::Ctrl => TransportEvent::CtrlOpened,
            Self::Clip => TransportEvent::ClipOpened,
        }
    }

    /// 超时错误的 `stage`；沿用 M3 已对外暴露的文案。
    fn stage(self) -> &'static str {
        match self {
            Self::Ctrl => "ctrl channel open",
            Self::Clip => "clip channel open",
        }
    }

    /// 错误信息里的通道名。
    fn name(self) -> &'static str {
        match self {
            Self::Ctrl => "ctrl",
            Self::Clip => "clip",
        }
    }
}

/// 在 `timeout` 内等某条 DataChannel 打开。
///
/// 通道在 `Connected` 之后异步打开，[`ControllerSession::wait_ctrl`] /
/// [`ControllerSession::wait_clip`] 用它把「还没好」变成有上限的等待，调用方不需要
/// 轮询。整个等待共用一个截止时间，无关事件不会续期。
pub(crate) async fn wait_transport_channel_opened(
    events: &mut broadcast::Receiver<TransportEvent>,
    timeout: Duration,
    channel: DataChannel,
) -> Result<(), SessionError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match tokio::time::timeout_at(deadline, events.recv()).await {
            Ok(Ok(event)) if event == channel.opened() => return Ok(()),
            Ok(Ok(TransportEvent::Failed(reason))) => {
                return Err(SessionError::TransportFailed { reason });
            }
            // A disconnected/closed transport will never open the channel: fail now instead of
            // spending the whole deadline waiting for an event that cannot arrive.
            Ok(Ok(TransportEvent::Disconnected)) => {
                return Err(SessionError::TransportFailed {
                    reason: format!(
                        "the media transport disconnected before the {} channel opened",
                        channel.name()
                    ),
                });
            }
            // 候选、视频轨、另一条通道等不影响本次等待；`recv` 下一次会给出更新的事件。
            Ok(Ok(_)) => {}
            Ok(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                tracing::debug!(skipped, "transport event receiver lagged");
            }
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return Err(SessionError::TransportFailed {
                    reason: format!(
                        "the transport event channel closed before the {} channel opened",
                        channel.name()
                    ),
                });
            }
            Err(_) => {
                return Err(SessionError::Timeout {
                    stage: channel.stage(),
                    timeout,
                });
            }
        }
    }
}

/// 在 `timeout` 内等传输层报告 `ctrl` 通道打开（[`TransportEvent::CtrlOpened`]）。
pub(crate) async fn wait_transport_ctrl_opened(
    events: &mut broadcast::Receiver<TransportEvent>,
    timeout: Duration,
) -> Result<(), SessionError> {
    wait_transport_channel_opened(events, timeout, DataChannel::Ctrl).await
}

/// 在 `timeout` 内等传输层报告 `clip` 通道打开（[`TransportEvent::ClipOpened`]）。
pub(crate) async fn wait_transport_clip_opened(
    events: &mut broadcast::Receiver<TransportEvent>,
    timeout: Duration,
) -> Result<(), SessionError> {
    wait_transport_channel_opened(events, timeout, DataChannel::Clip).await
}

/// 门面读一次统计的兜底上限。
///
/// 生产实现（`reachly-transport`）自己已经用 1s 超时包住 `get_stats`；这里再套一层，
/// 让「统计读取不会无限等」不依赖具体实现的自觉，同时给 1 Hz 的统计行留出余量。
const STATS_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// 读一次统计快照；失败或超时只记 `debug`，返回 `None`。
///
/// 统计行以 1 Hz 采样，偶发失败下一次会重试，所以错误不向上抛。绝不把失败变成 0：
/// `None` 表示「这次没有快照」，与「测量为 0」不同。
pub(crate) async fn read_transport_stats(source: &dyn StatsSource) -> Option<TransportStats> {
    read_transport_stats_within(source, STATS_READ_TIMEOUT).await
}

/// 带显式上限的读取实现；拆出来是为了让单测用毫秒级预算验证超时路径。
async fn read_transport_stats_within(
    source: &dyn StatsSource,
    timeout: Duration,
) -> Option<TransportStats> {
    match tokio::time::timeout(timeout, source.stats()).await {
        Ok(Ok(stats)) => Some(stats),
        Ok(Err(error)) => {
            tracing::debug!(%error, "reading transport stats failed");
            None
        }
        Err(_) => {
            tracing::debug!(?timeout, "reading transport stats timed out");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::{broadcast, mpsc, watch};

    use super::{
        HandshakeStep, SessionError, recv_envelope, wait_handshake_step,
        wait_transport_clip_opened, wait_transport_ctrl_opened,
    };
    use crate::Action;
    use reachly_protocol::messages::Envelope;
    use reachly_transport::{TransportError, TransportEvent};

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
    async fn the_handshake_wait_shares_one_deadline_across_unrelated_events() {
        let (_envelope_sender, mut incoming) = mpsc::channel::<Envelope>(1);
        let (event_sender, mut events) = broadcast::channel(4);
        let (_generation_tx, mut generation) = watch::channel(0u64);
        let timeout = Duration::from_millis(30);
        let deadline = tokio::time::Instant::now() + timeout;

        // A candidate event arrives first; the same deadline must still apply to the next
        // wait, so a stream of unrelated events cannot renew the handshake budget.
        event_sender
            .send(TransportEvent::LocalCandidate(
                reachly_transport::LocalCandidate {
                    candidate: "candidate:1 1 udp 1 127.0.0.1 4000 typ host".to_owned(),
                    sdp_mid: Some("0".to_owned()),
                    sdp_mline_index: Some(0),
                },
            ))
            .expect("send a candidate event");
        let step = wait_handshake_step(
            &mut incoming,
            &mut events,
            &mut generation,
            deadline,
            timeout,
            "Answer",
        )
        .await
        .expect("the candidate is delivered before the deadline");
        assert!(matches!(
            step,
            HandshakeStep::Event(Ok(TransportEvent::LocalCandidate(_)))
        ));

        let error = wait_handshake_step(
            &mut incoming,
            &mut events,
            &mut generation,
            deadline,
            timeout,
            "Answer",
        )
        .await
        .expect_err("an empty signaling stream must hit the same deadline");
        match error {
            SessionError::Timeout {
                stage,
                timeout: got,
            } => {
                assert_eq!(stage, "Answer");
                assert_eq!(got, timeout);
            }
            other => panic!("expected Timeout, got {other:?}"),
        }
    }

    #[test]
    fn candidate_envelopes_carry_the_session_identity_and_defaults() {
        let envelope = super::ice_candidate_envelope(
            "sess-1",
            "candidate:1 1 udp 1 127.0.0.1 4000 typ host",
            None,
            None,
            17,
        );
        assert_eq!(envelope.message_id, 17);
        let Some(reachly_protocol::messages::envelope::Body::IceCandidate(candidate)) =
            envelope.body
        else {
            panic!("expected an IceCandidate body");
        };
        assert_eq!(candidate.session_id, "sess-1");
        assert_eq!(candidate.sdp_mid, "");
        assert_eq!(candidate.sdp_mline_index, 0);

        let envelope =
            super::ice_candidate_envelope("sess-2", "candidate:2", Some("video"), Some(3), 18);
        let Some(reachly_protocol::messages::envelope::Body::IceCandidate(candidate)) =
            envelope.body
        else {
            panic!("expected an IceCandidate body");
        };
        assert_eq!(candidate.sdp_mid, "video");
        assert_eq!(candidate.sdp_mline_index, 3);
    }

    #[test]
    fn non_candidate_actions_are_never_mistaken_for_candidates() {
        let envelope = Envelope::new(
            reachly_protocol::messages::envelope::Body::Heartbeat(
                reachly_protocol::messages::Heartbeat { seq: 1 },
            ),
            1,
        );
        assert!(
            super::local_candidate_envelope(Some(Action::Send(envelope))).is_err(),
            "a Send action must not be encoded as a candidate"
        );
        assert!(
            super::local_candidate_envelope(None)
                .expect("no action is not an error")
                .is_none()
        );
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

    #[tokio::test]
    async fn wait_transport_clip_opened_ignores_the_ctrl_event() {
        let (sender, mut events) = broadcast::channel(4);
        sender
            .send(TransportEvent::CtrlOpened)
            .expect("send the ctrl event");

        let timeout = Duration::from_millis(10);
        let error = wait_transport_clip_opened(&mut events, timeout)
            .await
            .expect_err("CtrlOpened must not stand in for ClipOpened");
        match error {
            SessionError::Timeout {
                stage,
                timeout: got,
            } => {
                assert_eq!(stage, "clip channel open");
                assert_eq!(got, timeout);
            }
            other => panic!("expected Timeout, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn wait_transport_clip_opened_fails_fast_when_the_transport_disconnects() {
        let (sender, mut events) = broadcast::channel(4);
        sender
            .send(TransportEvent::Disconnected)
            .expect("send a disconnect event");

        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            wait_transport_clip_opened(&mut events, Duration::from_secs(60)),
        )
        .await
        .expect("Disconnected must fail the wait instead of keeping it alive");
        assert!(
            matches!(result, Err(SessionError::TransportFailed { .. })),
            "a disconnected transport must be a transport error, got {result:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the wait must not consume the clip deadline"
        );
    }

    /// 读取失败的统计来源。
    struct FailingStats;

    #[async_trait::async_trait]
    impl crate::StatsSource for FailingStats {
        async fn stats(&self) -> Result<reachly_transport::TransportStats, TransportError> {
            Err(TransportError::Timeout("WebRTC statistics"))
        }
    }

    #[tokio::test]
    async fn a_failed_stats_read_is_none_instead_of_a_zero_snapshot() {
        let stats = crate::read_transport_stats(&FailingStats).await;
        assert_eq!(
            stats, None,
            "a failed read must not be reported as zero measurement"
        );
    }

    /// 永远不返回的统计来源。
    struct HangingStats;

    #[async_trait::async_trait]
    impl crate::StatsSource for HangingStats {
        async fn stats(&self) -> Result<reachly_transport::TransportStats, TransportError> {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn a_hanging_stats_read_is_cut_off_by_the_facade_timeout() {
        // 用毫秒级预算验证超时路径，测试不真的等满生产环境的 2 秒。
        let stats =
            crate::read_transport_stats_within(&HangingStats, Duration::from_millis(10)).await;
        assert_eq!(
            stats, None,
            "an implementation that never answers must not hang the stats line"
        );
    }
}
