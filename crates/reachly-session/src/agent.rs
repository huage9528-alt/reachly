//! 受控端：鉴权与 SDP 协商。
//!
//! 纯状态机 [`AgentHandshake`] 负责校验控端的 HMAC 证明并决定消息顺序；异步门面
//! [`AgentSession`] 把它接到信令与媒体传输上。受控端注册后**待机等控端**，这段等待
//! 不设超时；一旦收到挑战，之后的每一步都受 [`SessionConfig`] 约束。
//!
//! M2 的约定：**受控端（媒体发送方）在鉴权通过后出 offer**，控端回 answer。

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use reachly_protocol::identity::{DeviceIdentity, verify_auth_proof};
use reachly_protocol::messages::{
    AuthResult, Envelope, SdpType, SessionDescription, envelope::Body,
};
use reachly_signaling::SignalingClient;
use reachly_transport::{LocalCandidate, Transport, TransportEvent, TransportStats, VideoSender};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::ice::{
    CredentialGate, IceCounters, IcePump, IceStats, RemoteCandidateState, Renegotiation,
    RenegotiationRole, apply_remote_candidate, wait_for_turn_credentials,
};
use crate::restart::{self, IceRestartState};
use crate::{
    Action, ClipEndpoints, ClipReceiver, ClipSender, CtrlEndpoints, CtrlReceiver, CtrlSender,
    HandshakeStep, MediaBackend, SessionConfig, SessionError, StatsSource, body_kind,
    local_candidate_envelope, read_transport_stats, recv_envelope, wait_handshake_step,
};

/// 密码不符时回给控端的固定原因，也用于 `Reject` 动作。
const AUTH_FAILED: &str = "password does not match";

/// 受控端握手的纯状态机（一次会话一个实例）。
///
/// 用法：收到 `AuthChallenge` 后 [`Self::new`] 一个实例并喂入挑战；之后每收到一条
/// 消息调用 [`Self::handle`]。当它产出 [`Action::CreateOffer`] 时，把 transport 生成的
/// offer 交给 [`Self::created_offer`]；收到 answer 后由 [`Self::handle`] 产出
/// [`Action::AcceptAnswer`]；传输层 `Connected` 后调用 [`Self::connected`]。
#[derive(Debug)]
pub struct AgentHandshake {
    password: Vec<u8>,
    session: Option<Session>,
    message_id: u64,
    phase: Phase,
}

#[derive(Debug)]
struct Session {
    id: String,
    nonce: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    AwaitingChallenge,
    AwaitingAuthResponse,
    AwaitingOfferCreation,
    AwaitingAnswer,
    AwaitingConnected,
    Rejected,
    Done,
}

impl Phase {
    fn stage(self) -> &'static str {
        match self {
            Self::AwaitingChallenge => "AuthChallenge",
            Self::AwaitingAuthResponse => "AuthResponse",
            Self::AwaitingOfferCreation => "local SDP offer",
            Self::AwaitingAnswer => "SessionDescription(Answer)",
            Self::AwaitingConnected => "transport connected",
            Self::Rejected => "rejection",
            Self::Done => "done",
        }
    }
}

impl AgentHandshake {
    /// 用受控端持有的密码构造；密码只留在本进程内，绝不上行。
    pub fn new(password: Vec<u8>) -> Self {
        Self {
            password,
            session: None,
            message_id: 0,
            phase: Phase::AwaitingChallenge,
        }
    }

    /// 处理一条来自信令的消息。
    pub fn handle(&mut self, envelope: Envelope) -> Result<Vec<Action>, SessionError> {
        // 候选由门面在交给状态机之前处理（缓冲或应用）：状态机只关心顺序与阶段，
        // 不认识 ICE。TurnCredentials 同样由门面的凭据门消费。
        if matches!(&envelope.body, Some(Body::IceCandidate(_))) {
            return Ok(Vec::new());
        }

        match self.phase {
            Phase::AwaitingChallenge => self.on_challenge(envelope),
            Phase::AwaitingAuthResponse => self.on_auth_response(envelope),
            Phase::AwaitingAnswer => self.on_answer(envelope),
            other => Err(SessionError::UnexpectedMessage {
                stage: other.stage(),
                kind: body_kind(envelope.body.as_ref()),
            }),
        }
    }

    /// 把媒体传输生成的 offer SDP 交回来，产出 `SessionDescription{Offer}`。
    pub fn created_offer(&mut self, sdp: &str) -> Result<Action, SessionError> {
        self.require(Phase::AwaitingOfferCreation, "send the local offer")?;
        let session_id = self
            .session_id()
            .ok_or_else(|| SessionError::Protocol("offer without a session id".to_owned()))?
            .to_owned();
        self.phase = Phase::AwaitingAnswer;
        self.message_id += 1;
        Ok(Action::Send(Envelope::new(
            Body::SessionDescription(SessionDescription {
                session_id,
                sdp_type: SdpType::Offer as i32,
                sdp: sdp.to_owned(),
            }),
            self.message_id,
        )))
    }

    /// 本端收集到一条 ICE 候选。
    ///
    /// 只有本地 offer 已经发出（候选才会被收集）且会话还没完成时才产出
    /// [`Action::SendCandidate`]；其他阶段返回 `None`，门面无需为此报错。`message_id`
    /// 与 SDP 消息共用同一序列，服务端与对端看到的是严格递增的消息号。
    pub fn local_candidate(
        &mut self,
        candidate: &str,
        mid: Option<&str>,
        index: Option<u16>,
    ) -> Option<Action> {
        if !matches!(self.phase, Phase::AwaitingAnswer | Phase::AwaitingConnected) {
            return None;
        }
        let session_id = self.session_id()?.to_owned();
        self.message_id += 1;
        Some(Action::SendCandidate {
            session_id,
            candidate: candidate.to_owned(),
            mid: mid.map(str::to_owned),
            index,
            message_id: self.message_id,
        })
    }

    /// 下一条信令消息应使用的 `message_id`；会话期 ICE 转发任务用它接续序列。
    pub fn next_message_id(&self) -> u64 {
        self.message_id + 1
    }

    /// 传输层报告 `Connected` 之后确认握手完成。
    pub fn connected(&mut self) -> Result<Action, SessionError> {
        self.require(Phase::AwaitingConnected, "mark the session connected")?;
        let session_id = self
            .session_id()
            .ok_or_else(|| SessionError::Protocol("connected without a session id".to_owned()))?
            .to_owned();
        self.phase = Phase::Done;
        Ok(Action::Connected { session_id })
    }

    /// 服务端分配的会话 ID；收到 `AuthChallenge` 之后可用。
    pub fn session_id(&self) -> Option<&str> {
        self.session.as_ref().map(|session| session.id.as_str())
    }

    /// 当前在等什么，用于超时错误与日志。
    pub fn stage(&self) -> &'static str {
        self.phase.stage()
    }

    /// 是否已经走到「等传输层 Connected」。
    pub fn is_awaiting_connected(&self) -> bool {
        self.phase == Phase::AwaitingConnected
    }

    /// 是否已完成握手。
    pub fn is_connected(&self) -> bool {
        self.phase == Phase::Done
    }

    /// 本会话是否已被拒绝（密码不符）。
    pub fn is_rejected(&self) -> bool {
        self.phase == Phase::Rejected
    }

    fn on_challenge(&mut self, envelope: Envelope) -> Result<Vec<Action>, SessionError> {
        let challenge = match envelope.body {
            Some(Body::AuthChallenge(challenge)) => challenge,
            other => {
                return Err(SessionError::UnexpectedMessage {
                    stage: "AuthChallenge",
                    kind: body_kind(other.as_ref()),
                });
            }
        };
        self.session = Some(Session {
            id: challenge.session_id,
            nonce: challenge.nonce,
        });
        self.phase = Phase::AwaitingAuthResponse;
        Ok(Vec::new())
    }

    fn on_auth_response(&mut self, envelope: Envelope) -> Result<Vec<Action>, SessionError> {
        let response = match envelope.body {
            Some(Body::AuthResponse(response)) => response,
            other => {
                return Err(SessionError::UnexpectedMessage {
                    stage: "AuthResponse",
                    kind: body_kind(other.as_ref()),
                });
            }
        };
        let session = self.session.as_ref().ok_or_else(|| {
            SessionError::Protocol("AuthResponse without an AuthChallenge".to_owned())
        })?;
        if response.session_id != session.id {
            return Err(SessionError::Protocol(format!(
                "AuthResponse for session {:?} while the challenged session is {:?}",
                response.session_id, session.id
            )));
        }

        // 常量时间比较、真实校验；服务端全程不知道密码。
        let ok = verify_auth_proof(&self.password, &session.id, &session.nonce, &response.proof);
        let session_id = session.id.clone();
        self.message_id += 1;

        if ok {
            self.phase = Phase::AwaitingOfferCreation;
            Ok(vec![
                Action::Send(Envelope::new(
                    Body::AuthResult(AuthResult {
                        session_id: session_id.clone(),
                        ok: true,
                        error: String::new(),
                    }),
                    self.message_id,
                )),
                // 只有鉴权通过才建媒体连接、才出 offer。
                Action::CreateOffer { session_id },
            ])
        } else {
            self.phase = Phase::Rejected;
            Ok(vec![
                Action::Send(Envelope::new(
                    Body::AuthResult(AuthResult {
                        session_id,
                        ok: false,
                        error: AUTH_FAILED.to_owned(),
                    }),
                    self.message_id,
                )),
                Action::Reject {
                    reason: AUTH_FAILED.to_owned(),
                },
            ])
        }
    }

    fn on_answer(&mut self, envelope: Envelope) -> Result<Vec<Action>, SessionError> {
        let description = match envelope.body {
            Some(Body::SessionDescription(description)) => description,
            other => {
                return Err(SessionError::UnexpectedMessage {
                    stage: "SessionDescription(Answer)",
                    kind: body_kind(other.as_ref()),
                });
            }
        };
        let session_id = self
            .session_id()
            .ok_or_else(|| SessionError::Protocol("answer without a session id".to_owned()))?;
        if description.session_id != session_id {
            return Err(SessionError::Protocol(format!(
                "answer for session {:?} while the open session is {session_id:?}",
                description.session_id
            )));
        }
        if description.sdp_type == SdpType::Offer as i32 {
            return Err(SessionError::Protocol(
                "controller sent an offer, but in M2 the agent (media sender) is the offerer"
                    .to_owned(),
            ));
        }
        if description.sdp_type != SdpType::Answer as i32 {
            return Err(SessionError::Protocol(format!(
                "expected an SDP answer, got sdp_type {}",
                description.sdp_type
            )));
        }

        self.phase = Phase::AwaitingConnected;
        Ok(vec![Action::AcceptAnswer {
            sdp: description.sdp,
        }])
    }

    fn require(&self, expected: Phase, action: &str) -> Result<(), SessionError> {
        if self.phase == expected {
            Ok(())
        } else {
            Err(SessionError::Protocol(format!(
                "cannot {action} while in phase {:?}",
                self.phase
            )))
        }
    }
}

/// 受控端接下一台控端后得到的会话句柄。
///
/// 持有媒体传输，保证本条会话的连接不会因为门面返回而析构。
pub struct AcceptedSession {
    /// 服务端分配的会话 ID。
    pub session_id: String,
    /// 视频发送句柄。
    ///
    /// 生产后端（[`crate::WebrtcMedia`]）一定是 `Some`；注入 fake 后端的门面测试
    /// 没有真实 webrtc 媒体句柄，这里是 `None`。
    pub video_sender: Option<VideoSender>,
    transport: Arc<dyn Transport>,
    /// 本次连接自己的 ctrl 端点；通道打开后才交出接收端。
    ctrl: Arc<dyn CtrlEndpoints>,
    /// 本次连接自己的 clip（剪贴板文本）端点；通道打开后才交出接收端。
    clip: Arc<dyn ClipEndpoints>,
    /// 本次连接的统计来源。
    stats: Arc<dyn StatsSource>,
    /// 本会话的 ICE 计数（凭据超时/晚到、未知会话候选）。
    counters: Arc<IceCounters>,
    /// 握手期间就已订阅的传输事件（Connected 之后的事件仍排在队列里）。
    ///
    /// 门面在创建 offer **之前**订阅，因此 `Connected` 紧跟着的
    /// `Disconnected`/`Failed` 不会落在「握手完成到调用方订阅」的空档里。
    events: broadcast::Receiver<TransportEvent>,
    /// 会话期 ICE restart 的状态；调用方据此区分「短暂断线正在恢复」与「已放弃」。
    restart_state: watch::Receiver<IceRestartState>,
    /// ICE restart 监督任务；析构时中止，避免它继续持有传输事件订阅。
    restart_task: Option<tokio::task::JoinHandle<()>>,
    /// 告诉 ICE 管道本会话已结束。传输可能被媒体后端继续保留，管道不能靠传输析构退出。
    session_over: watch::Sender<bool>,
}

impl AcceptedSession {
    /// 该会话的媒体传输，用于关闭连接。
    pub fn transport(&self) -> Arc<dyn Transport> {
        Arc::clone(&self.transport)
    }

    /// 取走 ctrl 通道的接收端；只成功一次，之后都返回 `None`。
    ///
    /// ctrl DataChannel 在 `Connected` 之后由 SCTP 异步打开：打开前调用返回 `None`
    /// （`None` 不消耗接收端，之后仍可再取）。要等它打开，用 [`Self::events`] 等
    /// [`TransportEvent::CtrlOpened`]，不要轮询。
    pub fn ctrl_receiver(&self) -> Option<CtrlReceiver> {
        self.ctrl.take_ctrl_receiver()
    }

    /// 取走 `clip`（剪贴板文本）通道的接收端；只成功一次。
    ///
    /// 与 [`Self::ctrl_receiver`] 一样，`clip` DataChannel 在 `Connected` 之后才异步
    /// 打开：打开前调用返回 `None`（`None` 不消耗接收端，之后仍可再取）。要等它打开，
    /// 用 [`Self::events`] 等 [`TransportEvent::ClipOpened`]，不要轮询。
    pub fn clip_receiver(&self) -> Option<ClipReceiver> {
        self.clip.take_clip_receiver()
    }

    /// ctrl 通道的发送端；通道还没打开时返回 `None`。
    ///
    /// 与 [`Self::ctrl_receiver`] 一样，句柄在 `Connected` 之后才异步就位。打开后同一个
    /// 句柄可以反复取用（可克隆），受控端用它下发 `DisplayList` 等会话控制记录。
    pub fn ctrl_sender(&self) -> Option<CtrlSender> {
        self.ctrl.ctrl_sender()
    }

    /// `clip`（剪贴板文本）通道的发送端；通道还没打开时返回 `None`。
    ///
    /// 与 [`Self::ctrl_sender`] 相同：打开前返回 `None` 不消耗任何东西，调用方应等
    /// [`TransportEvent::ClipOpened`] 再取。受控端用它发送本机剪贴板文本。
    pub fn clip_sender(&self) -> Option<ClipSender> {
        self.clip.clip_sender()
    }

    /// 读一次会话统计，语义与 [`crate::ControllerSession::transport_stats`] 相同：
    /// `None` 表示这一次没有可用快照，不是「测量为 0」。
    pub async fn transport_stats(&self) -> Option<TransportStats> {
        read_transport_stats(self.stats.as_ref()).await
    }

    /// 本条会话累计的 ICE 计数（凭据超时/晚到、未知会话候选）。
    pub fn ice_stats(&self) -> IceStats {
        self.counters.snapshot()
    }

    /// 握手期间订阅的传输事件流。
    ///
    /// 调用方应使用这个 receiver，而不是 `transport().events()`：后者会漏掉在门面返回
    /// 之前已经广播的事件。receiver 已经消费过 `Connected`（握手用掉了它），之后的
    /// 事件都还在队列里。
    pub fn events(&mut self) -> &mut broadcast::Receiver<TransportEvent> {
        &mut self.events
    }

    /// 会话期 ICE restart 的状态变化端（clone 后可跨任务持有）。
    ///
    /// 断线后重启成功会回到 [`IceRestartState::Restarted`]；策略放弃时是
    /// [`IceRestartState::Closed`]，调用方应结束本会话并关闭传输。
    pub fn restart_state(&self) -> watch::Receiver<IceRestartState> {
        self.restart_state.clone()
    }

    /// 关闭媒体连接。
    pub async fn close(&self) -> Result<(), SessionError> {
        // 显式关闭同样是会话结束：先让 ICE 管道交还信令接收端，再关传输。
        self.signal_session_over();
        self.transport.close().await?;
        Ok(())
    }

    /// 通知 ICE 管道本会话已结束；管道已退出时返回错误是正常状态，忽略即可。
    fn signal_session_over(&self) {
        let _ = self.session_over.send(true);
    }
}

impl Drop for AcceptedSession {
    fn drop(&mut self) {
        // 传输可能比会话句柄活得久（媒体后端会保留它），必须显式告诉 ICE 管道会话结束，
        // 否则管道一直握着信令接收端，下一次 `accept_one` 永远等不到控端。
        self.signal_session_over();
        // 监督任务只持有传输的 `Weak` 与事件订阅；会话结束时主动中止，让订阅立刻释放。
        if let Some(task) = self.restart_task.take() {
            task.abort();
        }
    }
}

/// 受控端异步门面：注册、待机、逐个接纳控端。
pub struct AgentSession {
    client: Arc<SignalingClient>,
    /// 本机设备身份；会话期用它给 offer 里的 DTLS 指纹签名。
    identity: DeviceIdentity,
    /// 信令接收端；一条会话建立后交给会话期 ICE 转发任务，会话结束再收回。
    incoming: Option<mpsc::Receiver<Envelope>>,
    /// 等转发任务交还 `incoming` 与会话结束后读到的、属于下一次会话的信封。
    /// `incoming` 为 `None` 时才有值。
    reclaim: Option<oneshot::Receiver<(mpsc::Receiver<Envelope>, Vec<Envelope>)>>,
    /// 已由 ICE 管道交回、尚未交给 `wait_for_challenge` 的信封（会话结束后到达的
    /// `AuthChallenge`）。`wait_for_challenge` 必须先消费这里，否则新控端等不到结果。
    pending: VecDeque<Envelope>,
    password: Vec<u8>,
    media: Arc<dyn MediaBackend>,
    config: SessionConfig,
    /// 跨会话累计的 ICE 计数。
    counters: Arc<IceCounters>,
}

impl AgentSession {
    /// 用默认的 WebRTC 媒体后端与默认超时注册。
    pub async fn register(
        url: &str,
        identity: DeviceIdentity,
        password: &str,
    ) -> Result<Self, SessionError> {
        Self::register_with(
            url,
            identity,
            password,
            Arc::new(crate::WebrtcMedia::default()),
            SessionConfig::default(),
        )
        .await
    }

    /// 用注入的媒体后端与显式超时注册（测试与将来的自定义 ICE 配置走这里）。
    ///
    /// 返回前会等注册确认，因此之后的 [`Self::accept_one`] 不会把注册失败误当成
    /// 「还没有控端来」。
    pub async fn register_with(
        url: &str,
        identity: DeviceIdentity,
        password: &str,
        media: Arc<dyn MediaBackend>,
        config: SessionConfig,
    ) -> Result<Self, SessionError> {
        Self::register_with_runtime(url, identity, password, media, config, Default::default())
            .await
    }

    /// 与 [`Self::register_with`] 相同，但注入信令建连组件（测试与诊断）。
    ///
    /// 生产路径用 [`Self::register_with`]；这里暴露出来是为了让门面测试用 fake 拨号器
    /// 覆盖「初次建连失败后按退避重试」而不碰真实网络。
    pub async fn register_with_runtime(
        url: &str,
        identity: DeviceIdentity,
        password: &str,
        media: Arc<dyn MediaBackend>,
        config: SessionConfig,
        runtime: crate::SignalingRuntime,
    ) -> Result<Self, SessionError> {
        // 可重连链路：监督任务在第一次连接成功后已经发出 RegisterRequest，之后每次
        // 重连都会重新注册（设备重新上线），这里只等第一条 RegisterResponse。
        let (client, mut incoming) = SignalingClient::connect_resilient(
            url,
            config.reconnect,
            runtime.dialer,
            runtime.sleeper,
            runtime.jitter,
            Some(identity.clone()),
        )
        .await?;

        let envelope =
            recv_envelope(&mut incoming, config.handshake_timeout, "RegisterResponse").await?;
        match envelope.body {
            Some(Body::RegisterResponse(response)) if response.ok => {}
            Some(Body::RegisterResponse(response)) => {
                return Err(SessionError::RegisterRejected {
                    message: response.error,
                });
            }
            other => {
                return Err(SessionError::UnexpectedMessage {
                    stage: "RegisterResponse",
                    kind: body_kind(other.as_ref()),
                });
            }
        }

        tracing::info!(device_id = %identity.device_id(), "agent registered");
        Ok(Self {
            client: Arc::new(client),
            identity,
            incoming: Some(incoming),
            reclaim: None,
            pending: VecDeque::new(),
            password: password.as_bytes().to_vec(),
            media,
            config,
            counters: IceCounters::shared(),
        })
    }

    /// 本次进程累计的 ICE 计数（含已结束的会话）。
    pub fn ice_stats(&self) -> IceStats {
        self.counters.snapshot()
    }

    /// 等下一台控端并走完一次握手。
    ///
    /// 待机阶段不设超时；收到挑战之后的每一步都受 [`SessionConfig`] 约束。密码不符的
    /// 控端会被拒绝并记录，然后继续等下一台——它不会让受控端退出。
    ///
    /// 返回 `Ok(None)` 表示信令连接在待机时关闭了。
    ///
    /// 上一条会话还在进行时调用会一直等到那条会话结束（传输析构）才继续；受控端本来
    /// 一次也只服务一台控端，所以这是调用方应遵守的用法，不是有界等待。
    pub async fn accept_one(&mut self) -> Result<Option<AcceptedSession>, SessionError> {
        loop {
            tracing::debug!("accept_one: waiting for the next controller");
            self.reclaim_incoming().await?;
            let incoming = self.incoming.as_mut().ok_or_else(|| {
                SessionError::Protocol("the signaling receiver is not available".to_owned())
            })?;
            let Some(challenge) = wait_for_challenge(incoming, &mut self.pending).await? else {
                return Ok(None);
            };
            // Keep the partially-built transport outside the session body so a failed handshake
            // can close it instead of leaking an orphan peer connection until the process exits.
            let mut transport: Option<Arc<dyn Transport>> = None;
            let result = self.run_session(challenge, &mut transport).await;
            if result.is_err()
                && let Some(transport) = transport
                && let Err(error) = transport.close().await
            {
                tracing::debug!(%error, "closing the failed session's transport failed");
            }
            if let Some(accepted) = result? {
                return Ok(Some(accepted));
            }
            // The controller already has its AuthResult; hold the next accept back so a fixed
            // password cannot be guessed at full connection rate.
            wait_rejection(self.config.rejection_delay).await;
            tracing::info!("controller was rejected; waiting for the next one");
        }
    }

    /// 上一条会话的 ICE 转发任务结束时会把信令接收端还回来；这里等它。
    async fn reclaim_incoming(&mut self) -> Result<(), SessionError> {
        if self.incoming.is_some() {
            return Ok(());
        }
        let Some(reclaim) = self.reclaim.take() else {
            return Err(SessionError::Protocol(
                "the signaling receiver is neither held by the session nor by an ice relay"
                    .to_owned(),
            ));
        };
        tracing::debug!("reclaim_incoming: waiting for the ice pump to return the receiver");
        match reclaim.await {
            Ok((incoming, pending)) => {
                tracing::debug!(
                    pending = pending.len(),
                    "reclaim_incoming: the ice pump returned the receiver"
                );
                self.incoming = Some(incoming);
                // 管道可能已经把下一条会话的挑战读走；先存起来，`wait_for_challenge` 会
                // 在碰接收端之前消费它。
                self.pending.extend(pending);
                Ok(())
            }
            Err(_) => Err(SessionError::Protocol(
                "the ice relay ended without returning the signaling receiver".to_owned(),
            )),
        }
    }

    async fn run_session(
        &mut self,
        challenge: Envelope,
        transport: &mut Option<Arc<dyn Transport>>,
    ) -> Result<Option<AcceptedSession>, SessionError> {
        let mut machine = AgentHandshake::new(self.password.clone());
        let mut generation = self.client.generation();
        let mut actions = machine.handle(challenge)?;
        let mut video_sender: Option<VideoSender> = None;
        let mut ctrl: Option<Arc<dyn CtrlEndpoints>> = None;
        let mut clip: Option<Arc<dyn ClipEndpoints>> = None;
        let mut stats: Option<Arc<dyn StatsSource>> = None;
        let mut events: Option<broadcast::Receiver<TransportEvent>> = None;
        let mut pending: VecDeque<Envelope> = VecDeque::new();
        let mut gate = CredentialGate::new(Arc::clone(&self.counters));
        let mut remote = RemoteCandidateState::new(Arc::clone(&self.counters));
        // 远端 SDP 应用前收集到的本端候选：应用后一次补发，避免对端在还没有 SDP 时
        // 收到候选。
        let mut buffered_local: Vec<LocalCandidate> = Vec::new();

        loop {
            for action in std::mem::take(&mut actions) {
                match action {
                    Action::Send(envelope) => self.client.send(envelope)?,
                    // 候选只从 `AgentHandshake::local_candidate` 产出，不会出现在
                    // `handle` 的结果里；出现即状态机被误用。
                    Action::SendCandidate { .. } => {
                        return Err(SessionError::Protocol(
                            "the agent machine produced a candidate send action directly"
                                .to_owned(),
                        ));
                    }
                    Action::CreateOffer { session_id } => {
                        // 建传输之前等凭据：信令服务在 AuthResult 之后立刻下发，通常
                        // 不会真的等满预算。没配置 TURN 时直接跳过，不让无 TURN 部署多花时间。
                        let credentials = if self.config.turn_urls.is_empty() {
                            gate.take()
                        } else {
                            let timeout = self.config.turn_credentials_timeout();
                            let incoming = self.incoming.as_mut().ok_or_else(|| {
                                SessionError::Protocol(
                                    "the signaling receiver is not available".to_owned(),
                                )
                            })?;
                            let credentials = wait_for_turn_credentials(
                                incoming,
                                &mut pending,
                                &mut gate,
                                timeout,
                            )
                            .await;
                            if credentials.is_none() {
                                self.counters.turn_credentials_timeout();
                                tracing::debug!(
                                    ?timeout,
                                    "no TURN credentials within the budget; using host/STUN only"
                                );
                            }
                            credentials
                        };
                        let ice = self.config.ice_config(credentials.as_ref());
                        gate.mark_transport_ready();
                        let media_handle = self.media.create_offerer(ice).await?;
                        // 先订阅再协商：真实 webrtc 的 Connected 可能很快就到，
                        // broadcast 只交付订阅之后的事件。
                        events = Some(media_handle.transport.events());
                        let sdp = media_handle.transport.create_offer_trickle().await?;
                        // 先把 DTLS 指纹签进 SDP 再交给状态机：没有指纹就返回错误，
                        // 发不出可校验的 offer，也就绝不发未签名的 offer。
                        let signed =
                            crate::fingerprint::sign_offer(&self.identity, &session_id, &sdp)?;
                        let offer = machine.created_offer(&signed)?;
                        if let Action::Send(envelope) = offer {
                            self.client.send(envelope)?;
                        }
                        transport.replace(Arc::clone(&media_handle.transport));
                        video_sender = media_handle.video_sender;
                        ctrl = Some(media_handle.ctrl);
                        clip = Some(media_handle.clip);
                        stats = Some(media_handle.stats);
                    }
                    Action::AcceptAnswer { sdp } => {
                        let Some(media_transport) = transport.as_ref() else {
                            return Err(SessionError::Protocol(
                                "the agent accepted an answer before creating an offer".to_owned(),
                            ));
                        };
                        media_transport.accept_answer(&sdp).await?;
                        // 远端 answer 已应用：先应用此前缓冲的远端候选，再补发本端候选。
                        for candidate in remote.mark_applied() {
                            apply_remote_candidate(media_transport.as_ref(), &candidate).await;
                        }
                        for candidate in buffered_local.drain(..) {
                            let action = machine.local_candidate(
                                &candidate.candidate,
                                candidate.sdp_mid.as_deref(),
                                candidate.sdp_mline_index,
                            );
                            if let Some(envelope) = local_candidate_envelope(action)? {
                                self.client.send(envelope)?;
                            }
                        }
                    }
                    Action::Reject { reason } => {
                        tracing::warn!(%reason, "rejected a controller");
                        return Ok(None);
                    }
                    Action::AcceptOffer { .. } | Action::Connected { .. } => {
                        return Err(SessionError::Protocol(
                            "the agent never accepts offers in M2".to_owned(),
                        ));
                    }
                }
            }

            if machine.is_awaiting_connected() {
                break;
            }

            let stage = machine.stage();
            let timeout = self.config.handshake_timeout;
            let deadline = tokio::time::Instant::now() + timeout;
            let envelope = if let Some(envelope) = pending.pop_front() {
                envelope
            } else if let Some(events) = events.as_mut() {
                let incoming = self.incoming.as_mut().ok_or_else(|| {
                    SessionError::Protocol("the signaling receiver is not available".to_owned())
                })?;
                loop {
                    match wait_handshake_step(
                        incoming,
                        events,
                        &mut generation,
                        deadline,
                        timeout,
                        stage,
                    )
                    .await?
                    {
                        HandshakeStep::Envelope(Some(envelope)) => break envelope,
                        HandshakeStep::Envelope(None) => {
                            return Err(SessionError::Closed { stage });
                        }
                        // This arm is consumed by `wait_handshake_step` (it returns the
                        // typed error itself); kept for exhaustiveness without panicking.
                        HandshakeStep::Reconnected => {
                            return Err(SessionError::SignalingReconnected);
                        }
                        HandshakeStep::Event(Ok(TransportEvent::LocalCandidate(candidate))) => {
                            if remote.is_applied() {
                                let action = machine.local_candidate(
                                    &candidate.candidate,
                                    candidate.sdp_mid.as_deref(),
                                    candidate.sdp_mline_index,
                                );
                                if let Some(envelope) = local_candidate_envelope(action)? {
                                    self.client.send(envelope)?;
                                }
                            } else {
                                buffered_local.push(candidate);
                            }
                        }
                        HandshakeStep::Event(Ok(_)) => {}
                        HandshakeStep::Event(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                            tracing::debug!(skipped, "transport event receiver lagged");
                        }
                        HandshakeStep::Event(Err(broadcast::error::RecvError::Closed)) => {
                            return Err(SessionError::Protocol(
                                "transport event channel closed before Connected".to_owned(),
                            ));
                        }
                    }
                }
            } else {
                let incoming = self.incoming.as_mut().ok_or_else(|| {
                    SessionError::Protocol("the signaling receiver is not available".to_owned())
                })?;
                recv_envelope(incoming, timeout, stage).await?
            };

            let Some(envelope) = gate.observe(envelope) else {
                continue;
            };
            if matches!(&envelope.body, Some(Body::IceCandidate(_)))
                && let Some(Body::IceCandidate(message)) = &envelope.body
            {
                if let Some(candidate) = remote.accept(message, machine.session_id())
                    && let Some(media_transport) = transport.as_deref()
                {
                    apply_remote_candidate(media_transport, &candidate).await;
                }
                continue;
            }
            actions = machine.handle(envelope)?;
        }

        let Some(mut events) = events.take() else {
            return Err(SessionError::Protocol(
                "no media transport was created for the session".to_owned(),
            ));
        };
        let Some(media_transport) = transport.take() else {
            return Err(SessionError::Protocol(
                "no media transport was created for the session".to_owned(),
            ));
        };
        let Some(ctrl) = ctrl else {
            return Err(SessionError::Protocol(
                "no ctrl endpoints were created for the session".to_owned(),
            ));
        };
        let Some(clip) = clip else {
            return Err(SessionError::Protocol(
                "no clip endpoints were created for the session".to_owned(),
            ));
        };
        let Some(stats) = stats else {
            return Err(SessionError::Protocol(
                "no stats source was created for the session".to_owned(),
            ));
        };

        let timeout = self.config.connect_timeout;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let incoming = self.incoming.as_mut().ok_or_else(|| {
                SessionError::Protocol("the signaling receiver is not available".to_owned())
            })?;
            match wait_handshake_step(
                incoming,
                &mut events,
                &mut generation,
                deadline,
                timeout,
                "transport connected",
            )
            .await?
            {
                HandshakeStep::Event(Ok(TransportEvent::Connected)) => break,
                HandshakeStep::Event(Ok(TransportEvent::Failed(reason))) => {
                    return Err(SessionError::TransportFailed { reason });
                }
                HandshakeStep::Event(Ok(TransportEvent::LocalCandidate(candidate))) => {
                    let action = machine.local_candidate(
                        &candidate.candidate,
                        candidate.sdp_mid.as_deref(),
                        candidate.sdp_mline_index,
                    );
                    if let Some(envelope) = local_candidate_envelope(action)? {
                        self.client.send(envelope)?;
                    }
                }
                HandshakeStep::Event(Ok(_)) => {}
                HandshakeStep::Event(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                    tracing::debug!(skipped, "transport event receiver lagged");
                }
                HandshakeStep::Event(Err(broadcast::error::RecvError::Closed)) => {
                    return Err(SessionError::Protocol(
                        "transport event channel closed before Connected".to_owned(),
                    ));
                }
                HandshakeStep::Envelope(Some(envelope)) => {
                    let Some(envelope) = gate.observe(envelope) else {
                        continue;
                    };
                    if let Some(Body::IceCandidate(message)) = &envelope.body {
                        if let Some(candidate) = remote.accept(message, machine.session_id()) {
                            apply_remote_candidate(media_transport.as_ref(), &candidate).await;
                        }
                    } else {
                        tracing::debug!(
                            kind = body_kind(envelope.body.as_ref()),
                            "ignoring a message while waiting for the transport to connect"
                        );
                    }
                }
                HandshakeStep::Envelope(None) => {
                    return Err(SessionError::Closed {
                        stage: "transport connected",
                    });
                }
                HandshakeStep::Reconnected => {
                    return Err(SessionError::SignalingReconnected);
                }
            }
        }

        let connected = machine.connected()?;
        if !matches!(connected, Action::Connected { .. }) {
            return Err(SessionError::Protocol(
                "the state machine did not confirm the connection".to_owned(),
            ));
        }
        let session_id = machine
            .session_id()
            .ok_or_else(|| SessionError::Protocol("connected without a session id".to_owned()))?
            .to_owned();
        tracing::info!(%session_id, "agent accepted a controller");

        // 会话建立后把信令接收端交给 ICE 转发任务；会话结束时它会还回来，
        // `reclaim_incoming` 在下一轮 `accept_one` 收回。
        let incoming = self.incoming.take().ok_or_else(|| {
            SessionError::Protocol("the signaling receiver is not available".to_owned())
        })?;
        let (return_tx, return_rx) = oneshot::channel();
        self.reclaim = Some(return_rx);
        // 会话结束信号：`AcceptedSession::drop` / `close` 置 `true`，ICE 管道据此退出并把
        // 信令接收端还回来（传输本身可能被媒体后端继续保留）。
        let (session_over_tx, session_over_rx) = watch::channel(false);
        // 候选转发与 ICE restart 共用一条消息号序列，避免两条任务发出相同的 message_id。
        let message_ids = Arc::new(AtomicU64::new(machine.next_message_id()));

        // ICE restart（T7）：本端是 offerer，断线超过宽限期就重启并重新签名 offer。
        // 监督任务只持有传输的 `Weak`，不会延长连接的生命周期。返回的状态发送端同时交给
        // ICE 管道：收到控端的 `Abort` 时由它发布 `Closed`，bin 的会话循环据此结束会话。
        let (restart_task, restart_state, restart_state_tx) = restart::spawn(
            &media_transport,
            Arc::clone(&self.client),
            self.identity.clone(),
            session_id.clone(),
            self.config.ice_restart,
            Arc::clone(&message_ids),
        );

        IcePump::new(
            Arc::clone(&self.client),
            session_id.clone(),
            Arc::clone(&self.counters),
            Arc::clone(&message_ids),
            Some(Renegotiation {
                role: RenegotiationRole::Agent,
                target: String::new(),
            }),
        )
        .spawn(
            &media_transport,
            incoming,
            Some(return_tx),
            Some(session_over_rx),
            Some(restart_state_tx),
        );

        Ok(Some(AcceptedSession {
            session_id,
            video_sender,
            transport: media_transport,
            ctrl,
            clip,
            stats,
            counters: Arc::clone(&self.counters),
            events,
            restart_state,
            restart_task: Some(restart_task),
            session_over: session_over_tx,
        }))
    }
}

/// 待机时等一条 `AuthChallenge`；其他消息（上一个会话迟到的凭据、候选）忽略。
///
/// 先消费 `pending`：ICE 管道在退出前可能已经读走了属于下一次会话的挑战，直接等
/// 接收端会把那条挑战永远留在 `pending` 里。
async fn wait_for_challenge(
    incoming: &mut mpsc::Receiver<Envelope>,
    pending: &mut VecDeque<Envelope>,
) -> Result<Option<Envelope>, SessionError> {
    loop {
        let envelope = if let Some(envelope) = pending.pop_front() {
            envelope
        } else {
            match incoming.recv().await {
                None => return Ok(None),
                Some(envelope) => envelope,
            }
        };
        if matches!(&envelope.body, Some(Body::AuthChallenge(_))) {
            return Ok(Some(envelope));
        }
        tracing::debug!(
            kind = body_kind(envelope.body.as_ref()),
            "ignoring a message while waiting for a controller"
        );
    }
}

/// Wait out the configured rejection cooldown; the controller has already received `AuthResult`.
async fn wait_rejection(delay: Duration) {
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::time::Duration;

    use reachly_protocol::messages::{AuthChallenge, Envelope, IceCandidate, envelope::Body};
    use tokio::sync::mpsc;

    use super::{wait_for_challenge, wait_rejection};

    #[tokio::test(start_paused = true)]
    async fn the_rejection_delay_really_waits() {
        let started = tokio::time::Instant::now();
        let handle = tokio::spawn(wait_rejection(Duration::from_secs(2)));
        tokio::time::advance(Duration::from_secs(2)).await;
        handle.await.expect("join");
        assert!(started.elapsed() >= Duration::from_secs(2));
    }

    fn challenge(session_id: &str) -> Envelope {
        Envelope::new(
            Body::AuthChallenge(AuthChallenge {
                session_id: session_id.to_owned(),
                nonce: vec![1u8; 32],
            }),
            0,
        )
    }

    #[tokio::test]
    async fn a_challenge_handed_back_by_the_pump_is_consumed_before_the_receiver() {
        // The ICE pump may have read the next controller's challenge into the pending queue
        // before it exited; waiting on the receiver first would strand it forever.
        let (_tx, mut incoming) = mpsc::channel(4);
        let expected = challenge("sess-6");
        let mut pending = VecDeque::from([expected.clone()]);

        let found = wait_for_challenge(&mut incoming, &mut pending)
            .await
            .expect("reading the pending queue cannot fail");
        assert_eq!(
            found,
            Some(expected),
            "the pending AuthChallenge must be returned without waiting on the receiver"
        );
        assert!(
            pending.is_empty(),
            "the queue is drained as the challenge is consumed"
        );
    }

    #[tokio::test]
    async fn a_non_challenge_pending_envelope_is_skipped_then_the_receiver_is_read() {
        let (tx, mut incoming) = mpsc::channel(4);
        let mut pending = VecDeque::from([Envelope::new(
            Body::IceCandidate(IceCandidate {
                session_id: "sess-5".to_owned(),
                candidate: "candidate:1".to_owned(),
                sdp_mid: "0".to_owned(),
                sdp_mline_index: 0,
            }),
            0,
        )]);
        let expected = challenge("sess-6");
        tx.send(expected.clone())
            .await
            .expect("the fake signaling channel is open");

        let found = wait_for_challenge(&mut incoming, &mut pending)
            .await
            .expect("reading the channel cannot fail");
        assert_eq!(
            found,
            Some(expected),
            "after skipping the stale pending envelope the next challenge comes from the receiver"
        );
    }
}
