//! 控端：鉴权与 SDP 协商。
//!
//! 纯状态机 [`ControllerHandshake`] 决定「发什么、等什么、把 SDP 交给谁」，异步门面
//! [`ControllerSession`] 把它接到信令与媒体传输上。
//!
//! 控端**不注册**：服务端把第一条非注册消息当作 controller 绑定。

use std::sync::Arc;
use std::time::Duration;

use reachly_protocol::identity::auth_proof;
use reachly_protocol::messages::{
    AuthResponse, ConnectRequest, Envelope, SdpType, SessionDescription, envelope::Body,
};
use reachly_signaling::SignalingClient;
use reachly_transport::{Transport, TransportEvent, TransportStats, VideoReceiver};
use tokio::sync::{broadcast, mpsc};

use crate::{
    Action, ClipEndpoints, ClipReceiver, ClipSender, CtrlEndpoints, CtrlReceiver, CtrlSender,
    MediaBackend, SessionConfig, SessionError, StatsSource, body_kind, random_nonce,
    read_transport_stats, recv_envelope, wait_transport_clip_opened, wait_transport_connected,
    wait_transport_ctrl_opened,
};

/// 控端握手的纯状态机。
///
/// 用法：`start()` 发出 `ConnectRequest`；每收到一条消息调用一次 [`Self::handle`]；
/// 当 [`Self::is_awaiting_connected`] 为真时，把 offer 对应的 answer 交给
/// [`Self::answered`]，等传输层 `Connected` 后调用 [`Self::connected`]。
#[derive(Debug)]
pub struct ControllerHandshake {
    target: String,
    password: Vec<u8>,
    nonce: Vec<u8>,
    session_id: Option<String>,
    message_id: u64,
    phase: Phase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    AwaitingConnectResponse,
    AwaitingAuthResult,
    AwaitingOffer,
    AwaitingAnswer,
    AwaitingConnected,
    Done,
    Failed,
}

impl Phase {
    fn stage(self) -> &'static str {
        match self {
            Self::Idle => "start",
            Self::AwaitingConnectResponse => "ConnectResponse",
            Self::AwaitingAuthResult => "AuthResult",
            Self::AwaitingOffer => "SessionDescription(Offer)",
            Self::AwaitingAnswer => "local SDP answer",
            Self::AwaitingConnected => "transport connected",
            Self::Done => "done",
            Self::Failed => "failure",
        }
    }
}

impl ControllerHandshake {
    /// 用目标设备、密码与**控端自己生成的** nonce 构造。
    pub fn new(target: impl Into<String>, password: Vec<u8>, nonce: Vec<u8>) -> Self {
        Self {
            target: target.into(),
            password,
            nonce,
            session_id: None,
            message_id: 0,
            phase: Phase::Idle,
        }
    }

    /// 发出 `ConnectRequest{target, nonce}`。
    pub fn start(&mut self) -> Result<Action, SessionError> {
        self.require(Phase::Idle, "start")?;
        self.phase = Phase::AwaitingConnectResponse;
        self.message_id += 1;
        Ok(Action::Send(Envelope::new(
            Body::ConnectRequest(ConnectRequest {
                target_device_id: self.target.clone(),
                nonce: self.nonce.clone(),
            }),
            self.message_id,
        )))
    }

    /// 处理一条来自信令的消息。
    pub fn handle(&mut self, envelope: Envelope) -> Result<Vec<Action>, SessionError> {
        // M2 是非 trickle：候选已经包含在 SDP 里，收到即忽略（M5 打洞时再接）。
        if matches!(&envelope.body, Some(Body::IceCandidate(_))) {
            return Ok(Vec::new());
        }

        match self.phase {
            Phase::AwaitingConnectResponse => self.on_connect_response(envelope),
            Phase::AwaitingAuthResult => self.on_auth_result(envelope),
            Phase::AwaitingOffer => self.on_offer(envelope),
            other => Err(SessionError::UnexpectedMessage {
                stage: other.stage(),
                kind: body_kind(envelope.body.as_ref()),
            }),
        }
    }

    /// 把媒体传输生成的 answer SDP 交回来，产出 `SessionDescription{Answer}`。
    pub fn answered(&mut self, sdp: &str) -> Result<Action, SessionError> {
        self.require(Phase::AwaitingAnswer, "answer the offer")?;
        let session_id = self
            .session_id()
            .ok_or_else(|| {
                SessionError::Protocol("no session id before answering an offer".to_owned())
            })?
            .to_owned();
        self.phase = Phase::AwaitingConnected;
        self.message_id += 1;
        Ok(Action::Send(Envelope::new(
            Body::SessionDescription(SessionDescription {
                session_id,
                sdp_type: SdpType::Answer as i32,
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

    /// 服务端分配的会话 ID；拿到 `ConnectResponse` 之后可用。
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// 当前在等什么，用于超时错误与日志。
    pub fn stage(&self) -> &'static str {
        self.phase.stage()
    }

    /// 是否已经走到「等传输层 Connected」。
    pub fn is_awaiting_connected(&self) -> bool {
        self.phase == Phase::AwaitingConnected
    }

    /// 握手是否已完成。
    pub fn is_connected(&self) -> bool {
        self.phase == Phase::Done
    }

    fn on_connect_response(&mut self, envelope: Envelope) -> Result<Vec<Action>, SessionError> {
        let response = match envelope.body {
            Some(Body::ConnectResponse(response)) => response,
            other => {
                return Err(SessionError::UnexpectedMessage {
                    stage: "ConnectResponse",
                    kind: body_kind(other.as_ref()),
                });
            }
        };
        if !response.ok {
            self.phase = Phase::Failed;
            return Err(SessionError::ConnectFailed {
                message: response.error,
            });
        }
        if response.session_id.is_empty() {
            self.phase = Phase::Failed;
            return Err(SessionError::Protocol(
                "ConnectResponse with ok = true carried an empty session_id".to_owned(),
            ));
        }

        // proof = HMAC-SHA256(password, session_id || 0x00 || nonce)，nonce 是控端自己
        // 随 ConnectRequest 发出去的那个，不需要服务端下发任何密码材料。
        let proof = auth_proof(&self.password, &response.session_id, &self.nonce)?;
        self.session_id = Some(response.session_id.clone());
        self.phase = Phase::AwaitingAuthResult;
        self.message_id += 1;
        Ok(vec![Action::Send(Envelope::new(
            Body::AuthResponse(AuthResponse {
                session_id: response.session_id,
                proof: proof.to_vec(),
            }),
            self.message_id,
        ))])
    }

    fn on_auth_result(&mut self, envelope: Envelope) -> Result<Vec<Action>, SessionError> {
        let result = match envelope.body {
            Some(Body::AuthResult(result)) => result,
            other => {
                return Err(SessionError::UnexpectedMessage {
                    stage: "AuthResult",
                    kind: body_kind(other.as_ref()),
                });
            }
        };
        let session_id = self
            .session_id()
            .ok_or_else(|| SessionError::Protocol("AuthResult without an open session".to_owned()))?
            .to_owned();
        if result.session_id != session_id {
            self.phase = Phase::Failed;
            return Err(SessionError::Protocol(format!(
                "AuthResult for session {:?} while the open session is {session_id:?}",
                result.session_id
            )));
        }
        if !result.ok {
            self.phase = Phase::Failed;
            return Err(SessionError::AuthRejected {
                message: result.error,
            });
        }
        self.phase = Phase::AwaitingOffer;
        Ok(Vec::new())
    }

    fn on_offer(&mut self, envelope: Envelope) -> Result<Vec<Action>, SessionError> {
        let description = match envelope.body {
            Some(Body::SessionDescription(description)) => description,
            other => {
                return Err(SessionError::UnexpectedMessage {
                    stage: "SessionDescription(Offer)",
                    kind: body_kind(other.as_ref()),
                });
            }
        };
        let session_id = self
            .session_id()
            .ok_or_else(|| SessionError::Protocol("offer without an open session".to_owned()))?;
        if description.session_id != session_id {
            return Err(SessionError::Protocol(format!(
                "offer for session {:?} while the open session is {session_id:?}",
                description.session_id
            )));
        }
        if description.sdp_type != SdpType::Offer as i32 {
            return Err(SessionError::Protocol(format!(
                "expected an SDP offer, got sdp_type {}",
                description.sdp_type
            )));
        }

        let session_id = session_id.to_owned();
        self.phase = Phase::AwaitingAnswer;
        Ok(vec![Action::AcceptOffer {
            session_id,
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

/// 控端异步门面：连接信令、驱动状态机、并把它映射到媒体传输。
pub struct ControllerSession {
    client: SignalingClient,
    incoming: mpsc::Receiver<Envelope>,
    machine: ControllerHandshake,
    media: Arc<dyn MediaBackend>,
    transport: Arc<dyn Transport>,
    events: broadcast::Receiver<TransportEvent>,
    ctrl: Arc<dyn CtrlEndpoints>,
    clip: Arc<dyn ClipEndpoints>,
    stats: Arc<dyn StatsSource>,
    config: SessionConfig,
}

impl ControllerSession {
    /// 用默认的 WebRTC 媒体后端与默认超时连接。
    pub async fn connect(url: &str, target: &str, password: &str) -> Result<Self, SessionError> {
        Self::connect_with(
            url,
            target,
            password,
            Arc::new(crate::WebrtcMedia::default()),
            SessionConfig::default(),
        )
        .await
    }

    /// 用注入的媒体后端与显式超时连接（测试与将来的自定义 ICE 配置走这里）。
    ///
    /// 只建立信令连接并创建控端传输，此时还没有向服务端发任何消息；真正的握手在
    /// [`Self::negotiate`] 里完成。
    pub async fn connect_with(
        url: &str,
        target: &str,
        password: &str,
        media: Arc<dyn MediaBackend>,
        config: SessionConfig,
    ) -> Result<Self, SessionError> {
        let nonce = random_nonce()?;
        let (client, incoming) = SignalingClient::connect(url).await?;
        let media_handle = media.create_answerer().await?;
        let events = media_handle.transport.events();
        Ok(Self {
            client,
            incoming,
            machine: ControllerHandshake::new(target, password.as_bytes().to_vec(), nonce),
            media,
            transport: media_handle.transport,
            events,
            ctrl: media_handle.ctrl,
            clip: media_handle.clip,
            stats: media_handle.stats,
            config,
        })
    }

    /// 走完「连接 → 挑战 → 证明 → 等 offer → 回 answer → 等 Connected」。
    pub async fn negotiate(&mut self) -> Result<(), SessionError> {
        let action = self.machine.start()?;
        self.dispatch(vec![action]).await?;

        while !self.machine.is_awaiting_connected() {
            let stage = self.machine.stage();
            let envelope =
                recv_envelope(&mut self.incoming, self.config.handshake_timeout, stage).await?;
            let actions = self.machine.handle(envelope)?;
            self.dispatch(actions).await?;
        }

        wait_transport_connected(&mut self.events, self.config.connect_timeout).await?;
        let action = self.machine.connected()?;
        self.dispatch(vec![action]).await?;
        if let Some(session_id) = self.machine.session_id() {
            tracing::info!(%session_id, "controller negotiated a media session");
        }
        Ok(())
    }

    /// 底层的媒体传输，用于订阅候选与连接状态事件。
    pub fn transport(&self) -> Arc<dyn Transport> {
        Arc::clone(&self.transport)
    }

    /// 远端视频接收句柄；第一个 RTP 包到达之前是 `None`。
    ///
    /// 建议先等 [`Self::transport`] 的
    /// [`TransportEvent::RemoteTrackOpened`]，再调用本方法；每次调用最多交付一次。
    pub fn video(&self) -> Option<VideoReceiver> {
        self.media.take_video_receiver()
    }

    /// ctrl 通道的发送端；通道还没打开时返回 `None`。
    ///
    /// 通道在 [`Self::negotiate`] 成功之后才异步打开，所以这里拿到 `None` 是正常
    /// 状态。要等它就绪用 [`Self::wait_ctrl`]，不要轮询。
    pub fn ctrl_sender(&self) -> Option<CtrlSender> {
        self.ctrl.ctrl_sender()
    }

    /// 取走 ctrl 通道的接收端；只成功一次。
    ///
    /// 与 [`Self::ctrl_sender`] 一样，句柄在 `Connected` 之后才异步就位：打开前返回
    /// `None` 且不消耗接收端。控端用它接收受控端下发的 `DisplayList` 等控制记录。
    pub fn ctrl_receiver(&self) -> Option<CtrlReceiver> {
        self.ctrl.take_ctrl_receiver()
    }

    /// 在 `timeout` 内等 ctrl 通道打开，并交付发送端。
    ///
    /// ctrl DataChannel 在 `Connected` 之后由 SCTP 异步打开，`negotiate` 返回时它可能
    /// 还没就绪。这个方法等 [`TransportEvent::CtrlOpened`]：超时返回
    /// [`SessionError::Timeout`]（`stage = "ctrl channel open"`），传输失败返回
    /// [`SessionError::TransportFailed`]；调用方不会忙轮询。
    pub async fn wait_ctrl(&mut self, timeout: Duration) -> Result<CtrlSender, SessionError> {
        // 通道可能在 negotiate 期间就已打开，而 `CtrlOpened` 被握手的连接等待循环
        // 吃掉（它只停在 `Connected`）。先直接取句柄，别把「已经好了」误判成超时。
        if let Some(sender) = self.ctrl_sender() {
            return Ok(sender);
        }
        wait_transport_ctrl_opened(&mut self.events, timeout).await?;
        self.ctrl_sender().ok_or_else(|| {
            SessionError::Protocol(
                "CtrlOpened was reported without a usable ctrl sender".to_owned(),
            )
        })
    }

    /// `clip`（剪贴板文本）通道的发送端；通道还没打开时返回 `None`。
    ///
    /// 与 [`Self::ctrl_sender`] 一样，`negotiate` 返回时它可能还没就绪；要等它就绪用
    /// [`Self::wait_clip`]，不要轮询。
    pub fn clip_sender(&self) -> Option<ClipSender> {
        self.clip.clip_sender()
    }

    /// 取走 `clip`（剪贴板文本）通道的接收端；只成功一次。
    ///
    /// 与 [`Self::clip_sender`] 一样，打开前返回 `None` 且不消耗接收端。控端用它接收
    /// 受控端发来的剪贴板文本。
    pub fn clip_receiver(&self) -> Option<ClipReceiver> {
        self.clip.take_clip_receiver()
    }

    /// 在 `timeout` 内等 `clip` 通道打开，并交付发送端。
    ///
    /// 形状与 [`Self::wait_ctrl`] 相同：整段等待共用一个截止时间；超时返回
    /// [`SessionError::Timeout`]（`stage = "clip channel open"`），传输失败或断开返回
    /// [`SessionError::TransportFailed`]（断开立刻失败，不耗完预算）。
    pub async fn wait_clip(&mut self, timeout: Duration) -> Result<ClipSender, SessionError> {
        // 与 `wait_ctrl` 同理：通道可能在握手期间就已打开，事件被握手的等待循环吃掉。
        if let Some(sender) = self.clip_sender() {
            return Ok(sender);
        }
        wait_transport_clip_opened(&mut self.events, timeout).await?;
        self.clip_sender().ok_or_else(|| {
            SessionError::Protocol(
                "ClipOpened was reported without a usable clip sender".to_owned(),
            )
        })
    }

    /// 读一次会话统计（RTT、丢包、收发字节）。
    ///
    /// `None` 表示「这一次没有可用快照」（读取失败，原因只记 `debug`），不是「测量为
    /// 0」：缺测量时 [`TransportStats`] 的字段自己就是 `None`。统计行以 1 Hz 采样，
    /// 偶发失败下一次会重试。
    pub async fn transport_stats(&self) -> Option<TransportStats> {
        read_transport_stats(self.stats.as_ref()).await
    }

    /// 服务端分配的会话 ID。
    pub fn session_id(&self) -> Option<&str> {
        self.machine.session_id()
    }

    async fn dispatch(&mut self, actions: Vec<Action>) -> Result<(), SessionError> {
        for action in actions {
            match action {
                Action::Send(envelope) => self.client.send(envelope)?,
                Action::AcceptOffer { sdp, .. } => {
                    let answer = self.transport.accept_offer(&sdp).await?;
                    let answered = self.machine.answered(&answer)?;
                    if let Action::Send(envelope) = answered {
                        self.client.send(envelope)?;
                    }
                }
                Action::CreateOffer { .. } => {
                    return Err(SessionError::Protocol(
                        "the controller never creates an offer in M2".to_owned(),
                    ));
                }
                Action::AcceptAnswer { .. } => {
                    return Err(SessionError::Protocol(
                        "the controller never accepts an answer in M2".to_owned(),
                    ));
                }
                // 握手完成的标记与拒绝原因都由门面自己记录，不需要额外动作。
                Action::Connected { .. } | Action::Reject { .. } => {}
            }
        }
        Ok(())
    }
}
