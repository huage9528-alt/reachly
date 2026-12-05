//! 受控端：鉴权与 SDP 协商。
//!
//! 纯状态机 [`AgentHandshake`] 负责校验控端的 HMAC 证明并决定消息顺序；异步门面
//! [`AgentSession`] 把它接到信令与媒体传输上。受控端注册后**待机等控端**，这段等待
//! 不设超时；一旦收到挑战，之后的每一步都受 [`SessionConfig`] 约束。
//!
//! M2 的约定：**受控端（媒体发送方）在鉴权通过后出 offer**，控端回 answer。

use std::sync::Arc;

use reachly_protocol::identity::{DeviceIdentity, verify_auth_proof};
use reachly_protocol::messages::{
    AuthResult, Envelope, SdpType, SessionDescription, envelope::Body,
};
use reachly_signaling::SignalingClient;
use reachly_transport::{Transport, TransportEvent, TransportStats, VideoSender};
use tokio::sync::{broadcast, mpsc};

use crate::{
    Action, ClipEndpoints, ClipReceiver, ClipSender, CtrlEndpoints, CtrlReceiver, CtrlSender,
    MediaBackend, SessionConfig, SessionError, StatsSource, body_kind, read_transport_stats,
    recv_envelope, wait_transport_connected,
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
        // M2 是非 trickle：候选已经包含在 SDP 里，收到即忽略（M5 打洞时再接）。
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
    /// 握手期间就已订阅的传输事件（Connected 之后的事件仍排在队列里）。
    ///
    /// 门面在创建 offer **之前**订阅，因此 `Connected` 紧跟着的
    /// `Disconnected`/`Failed` 不会落在「握手完成到调用方订阅」的空档里。
    events: broadcast::Receiver<TransportEvent>,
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

    /// 握手期间订阅的传输事件流。
    ///
    /// 调用方应使用这个 receiver，而不是 `transport().events()`：后者会漏掉在门面返回
    /// 之前已经广播的事件。receiver 已经消费过 `Connected`（握手用掉了它），之后的
    /// 事件都还在队列里。
    pub fn events(&mut self) -> &mut broadcast::Receiver<TransportEvent> {
        &mut self.events
    }

    /// 关闭媒体连接。
    pub async fn close(&self) -> Result<(), SessionError> {
        self.transport.close().await?;
        Ok(())
    }
}

/// 受控端异步门面：注册、待机、逐个接纳控端。
pub struct AgentSession {
    client: SignalingClient,
    incoming: mpsc::Receiver<Envelope>,
    password: Vec<u8>,
    media: Arc<dyn MediaBackend>,
    config: SessionConfig,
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
        let (client, mut incoming) = SignalingClient::connect(url).await?;
        client.register(&identity)?;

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
            client,
            incoming,
            password: password.as_bytes().to_vec(),
            media,
            config,
        })
    }

    /// 等下一台控端并走完一次握手。
    ///
    /// 待机阶段不设超时；收到挑战之后的每一步都受 [`SessionConfig`] 约束。密码不符的
    /// 控端会被拒绝并记录，然后继续等下一台——它不会让受控端退出。
    ///
    /// 返回 `Ok(None)` 表示信令连接在待机时关闭了。
    pub async fn accept_one(&mut self) -> Result<Option<AcceptedSession>, SessionError> {
        loop {
            let Some(challenge) = self.wait_for_challenge().await? else {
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
            tracing::info!("controller was rejected; waiting for the next one");
        }
    }

    async fn wait_for_challenge(&mut self) -> Result<Option<Envelope>, SessionError> {
        loop {
            match self.incoming.recv().await {
                None => return Ok(None),
                Some(envelope) => {
                    if matches!(&envelope.body, Some(Body::AuthChallenge(_))) {
                        return Ok(Some(envelope));
                    }
                    tracing::debug!(
                        kind = body_kind(envelope.body.as_ref()),
                        "ignoring a message while waiting for a controller"
                    );
                }
            }
        }
    }

    async fn run_session(
        &mut self,
        challenge: Envelope,
        transport: &mut Option<Arc<dyn Transport>>,
    ) -> Result<Option<AcceptedSession>, SessionError> {
        let mut machine = AgentHandshake::new(self.password.clone());
        let mut actions = machine.handle(challenge)?;
        let mut video_sender: Option<VideoSender> = None;
        let mut ctrl: Option<Arc<dyn CtrlEndpoints>> = None;
        let mut clip: Option<Arc<dyn ClipEndpoints>> = None;
        let mut stats: Option<Arc<dyn StatsSource>> = None;
        let mut events: Option<broadcast::Receiver<TransportEvent>> = None;

        loop {
            for action in std::mem::take(&mut actions) {
                match action {
                    Action::Send(envelope) => self.client.send(envelope)?,
                    Action::CreateOffer { .. } => {
                        let media_handle = self.media.create_offerer().await?;
                        // 先订阅再协商：真实 webrtc 的 Connected 可能很快就到，
                        // broadcast 只交付订阅之后的事件。
                        events = Some(media_handle.transport.events());
                        let sdp = media_handle.transport.create_offer().await?;
                        let offer = machine.created_offer(&sdp)?;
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
            let envelope =
                recv_envelope(&mut self.incoming, self.config.handshake_timeout, stage).await?;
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
        wait_transport_connected(&mut events, self.config.connect_timeout).await?;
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
        Ok(Some(AcceptedSession {
            session_id,
            video_sender,
            transport: media_transport,
            ctrl,
            clip,
            stats,
            events,
        }))
    }
}
