//! 控端：鉴权与 SDP 协商。
//!
//! 纯状态机 [`ControllerHandshake`] 决定「发什么、等什么、把 SDP 交给谁」，异步门面
//! [`ControllerSession`] 把它接到信令与媒体传输上。
//!
//! 控端**不注册**：服务端把第一条非注册消息当作 controller 绑定。

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use reachly_protocol::identity::auth_proof;
use reachly_protocol::messages::{
    Abort, AuthResponse, ConnectRequest, Envelope, SdpType, SessionDescription, envelope::Body,
};
use reachly_signaling::SignalingClient;
use reachly_transport::{LocalCandidate, Transport, TransportEvent, TransportStats, VideoReceiver};
use tokio::sync::{broadcast, mpsc};

use crate::ice::{
    CredentialGate, IceCounters, IcePump, IceStats, RemoteCandidateState, Renegotiation,
    RenegotiationRole, apply_remote_candidate, wait_for_turn_credentials,
};
use crate::media::DeferredTransport;
use crate::{
    Action, ClipEndpoints, ClipReceiver, ClipSender, CtrlEndpoints, CtrlReceiver, CtrlSender,
    HandshakeStep, MediaBackend, SessionConfig, SessionError, StatsSource, body_kind,
    fingerprint_matches, local_candidate_envelope, random_nonce, read_transport_stats,
    wait_handshake_step, wait_transport_clip_opened, wait_transport_ctrl_opened,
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
        // 候选由门面在交给状态机之前处理（缓冲或应用）；状态机不认识 ICE。
        // TurnCredentials 由门面的凭据门消费。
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

    /// 本端收集到一条 ICE 候选。
    ///
    /// 控端的本地 description 在 `accept_offer_trickle` 里设置，`answered` 把阶段推进到
    /// `AwaitingConnected`，因此只有这个阶段产出 [`Action::SendCandidate`]；其他阶段
    /// 返回 `None`。`message_id` 与 SDP 消息共用同一序列。
    pub fn local_candidate(
        &mut self,
        candidate: &str,
        mid: Option<&str>,
        index: Option<u16>,
    ) -> Option<Action> {
        if self.phase != Phase::AwaitingConnected {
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

    /// 是否已经发出 `AuthResponse`、在等鉴权结果。
    ///
    /// 门面用它确定「ConnectResponse 成功之后」这个建连时点（TURN 凭据的等待与控端
    /// answerer 的创建都发生在那里）。
    pub fn is_awaiting_auth_result(&self) -> bool {
        self.phase == Phase::AwaitingAuthResult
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
    client: Arc<SignalingClient>,
    incoming: Option<mpsc::Receiver<Envelope>>,
    machine: ControllerHandshake,
    /// 用户输入的目标设备 ID；受控端 offer 的公钥必须派生出这个 ID。
    target: String,
    /// 已验签的 offer 覆盖的 DTLS 指纹；建连后与传输层报告的远端指纹比对。
    signed_fingerprint: Option<String>,
    media: Arc<dyn MediaBackend>,
    /// 建连前就能交给调用方、建连后接上真实传输的句柄（见 [`DeferredTransport`]）。
    transport: Arc<DeferredTransport>,
    events: broadcast::Receiver<TransportEvent>,
    ctrl: Option<Arc<dyn CtrlEndpoints>>,
    clip: Option<Arc<dyn ClipEndpoints>>,
    stats: Option<Arc<dyn StatsSource>>,
    config: SessionConfig,
    /// 本会话的 ICE 计数（凭据超时/晚到、未知会话候选）。
    counters: Arc<IceCounters>,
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

    /// 用注入的媒体后端与显式超时连接（测试与自定义 ICE 配置走这里）。
    ///
    /// 只建立信令连接并交出一个「建连前可用」的传输句柄（[`Self::transport`] 的事件
    /// 订阅在 [`Self::negotiate`] 前后都有效）；真正的握手在 [`Self::negotiate`] 里完成。
    /// 媒体传输本身要到 `ConnectResponse` 成功、TURN 凭据到位后才创建。
    pub async fn connect_with(
        url: &str,
        target: &str,
        password: &str,
        media: Arc<dyn MediaBackend>,
        config: SessionConfig,
    ) -> Result<Self, SessionError> {
        Self::connect_with_runtime(url, target, password, media, config, Default::default()).await
    }

    /// 与 [`Self::connect_with`] 相同，但注入信令建连组件（测试与诊断）。
    ///
    /// 控端不注册，身份参数传 `None`；初次建连失败按 [`SessionConfig::reconnect`]
    /// 退避重试，之后信令断线由链路自动重拨（媒体传输不受影响）。
    pub async fn connect_with_runtime(
        url: &str,
        target: &str,
        password: &str,
        media: Arc<dyn MediaBackend>,
        config: SessionConfig,
        runtime: crate::SignalingRuntime,
    ) -> Result<Self, SessionError> {
        let nonce = random_nonce()?;
        let (client, incoming) = SignalingClient::connect_resilient(
            url,
            config.reconnect,
            runtime.dialer,
            runtime.sleeper,
            runtime.jitter,
            None,
        )
        .await?;
        let transport = DeferredTransport::new();
        let events = transport.events();
        Ok(Self {
            client: Arc::new(client),
            incoming: Some(incoming),
            machine: ControllerHandshake::new(target, password.as_bytes().to_vec(), nonce),
            target: target.to_owned(),
            signed_fingerprint: None,
            media,
            transport,
            events,
            ctrl: None,
            clip: None,
            stats: None,
            config,
            counters: IceCounters::shared(),
        })
    }

    /// 走完「连接 → 挑战 → 证明 → 等 offer → 回 answer → 等 Connected」。
    ///
    /// 控端的媒体传输在 `ConnectResponse` 成功之后创建：先等（有上限的）TURN 凭据，
    /// 再按得到的 ICE server 列表建 answerer。之后 SDP 与候选都用 trickle 版本，
    /// 会话建立后由 ICE 转发任务继续双向搬运候选。
    pub async fn negotiate(&mut self) -> Result<(), SessionError> {
        let action = self.machine.start()?;
        self.dispatch(vec![action]).await?;

        let mut generation = self.client.generation();
        let mut pending: VecDeque<Envelope> = VecDeque::new();
        let mut gate = CredentialGate::new(Arc::clone(&self.counters));
        let mut remote = RemoteCandidateState::new(Arc::clone(&self.counters));
        let mut buffered_local: Vec<LocalCandidate> = Vec::new();
        let mut answerer_created = false;

        while !self.machine.is_awaiting_connected() {
            let stage = self.machine.stage();
            let timeout = self.config.handshake_timeout;
            let deadline = tokio::time::Instant::now() + timeout;
            let envelope = if let Some(envelope) = pending.pop_front() {
                envelope
            } else {
                let incoming = self.incoming.as_mut().ok_or_else(|| {
                    SessionError::Protocol("the signaling receiver is not available".to_owned())
                })?;
                loop {
                    match wait_handshake_step(
                        incoming,
                        &mut self.events,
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
                        HandshakeStep::Reconnected => {
                            return Err(SessionError::SignalingReconnected);
                        }
                        HandshakeStep::Event(Ok(TransportEvent::LocalCandidate(candidate))) => {
                            if remote.is_applied() {
                                let action = self.machine.local_candidate(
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
            };

            let Some(envelope) = gate.observe(envelope) else {
                continue;
            };
            if matches!(&envelope.body, Some(Body::IceCandidate(_)))
                && let Some(Body::IceCandidate(message)) = &envelope.body
            {
                if let Some(candidate) = remote.accept(message, self.machine.session_id()) {
                    apply_remote_candidate(self.transport.as_ref(), &candidate).await;
                }
                continue;
            }

            let actions = self.machine.handle(envelope)?;
            self.dispatch(actions).await?;

            // ConnectResponse 成功之后、answerer 尚未创建：等凭据并建传输。
            if self.machine.is_awaiting_auth_result() && !answerer_created {
                self.create_answerer(&mut pending, &mut gate).await?;
                answerer_created = true;
            }

            // `answered` 把阶段推进到 AwaitingConnected：远端 offer 已应用，补发本端候选
            // 并应用此前缓冲的远端候选。
            if self.machine.is_awaiting_connected() && !remote.is_applied() {
                for candidate in remote.mark_applied() {
                    apply_remote_candidate(self.transport.as_ref(), &candidate).await;
                }
                for candidate in buffered_local.drain(..) {
                    let action = self.machine.local_candidate(
                        &candidate.candidate,
                        candidate.sdp_mid.as_deref(),
                        candidate.sdp_mline_index,
                    );
                    if let Some(envelope) = local_candidate_envelope(action)? {
                        self.client.send(envelope)?;
                    }
                }
            }
        }

        let timeout = self.config.connect_timeout;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let incoming = self.incoming.as_mut().ok_or_else(|| {
                SessionError::Protocol("the signaling receiver is not available".to_owned())
            })?;
            match wait_handshake_step(
                incoming,
                &mut self.events,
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
                    let action = self.machine.local_candidate(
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
                        if let Some(candidate) = remote.accept(message, self.machine.session_id()) {
                            apply_remote_candidate(self.transport.as_ref(), &candidate).await;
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

        // 建连成功只说明 DTLS 握手完成；还要确认对端实际出示的证书就是 offer 里
        // 签名覆盖的那一张。不一致就关闭传输，绝不让调用方拿到「已连接」。
        self.verify_remote_fingerprint().await?;

        let action = self.machine.connected()?;
        self.dispatch(vec![action]).await?;
        let session_id = self
            .machine
            .session_id()
            .ok_or_else(|| SessionError::Protocol("connected without a session id".to_owned()))?
            .to_owned();
        tracing::info!(%session_id, "controller negotiated a media session");

        // 会话建立后把信令接收端交给 ICE 转发任务；控端没有下一条会话，不需要收回。
        let incoming = self.incoming.take().ok_or_else(|| {
            SessionError::Protocol("the signaling receiver is not available".to_owned())
        })?;
        let transport: Arc<dyn Transport> = self.transport.clone();
        IcePump::new(
            Arc::clone(&self.client),
            session_id,
            Arc::clone(&self.counters),
            // 控端在本端不发起重启，消息号只需接续握手序列；单独一个原子量足够。
            Arc::new(std::sync::atomic::AtomicU64::new(
                self.machine.next_message_id(),
            )),
            Some(Renegotiation {
                role: RenegotiationRole::Controller,
                target: self.target.clone(),
            }),
        )
        .spawn(&transport, incoming, None, None, None);
        Ok(())
    }

    /// 核对建连后传输层报告的对端 DTLS 证书指纹与 offer 中被签名的指纹。
    ///
    /// 读不到指纹、读取失败都按不一致处理（fail closed），并在返回错误前关闭传输：
    /// 调用方不会拿到一条「证书身份未经核对」的已连接会话。
    async fn verify_remote_fingerprint(&self) -> Result<(), SessionError> {
        let Some(signed) = self.signed_fingerprint.clone() else {
            return Err(SessionError::FingerprintMismatch {
                reason: "the transport connected without a verified signed offer".to_owned(),
            });
        };

        let mismatch = match self.transport.remote_fingerprint().await {
            Ok(Some(remote)) if fingerprint_matches(&signed, &remote) => return Ok(()),
            Ok(Some(remote)) => format!(
                "the signed fingerprint is {signed}, but the remote DTLS certificate is {remote}"
            ),
            Ok(None) => format!(
                "the signed fingerprint is {signed}, but the transport exposed no remote DTLS \
                 certificate fingerprint"
            ),
            Err(error) => format!(
                "the signed fingerprint is {signed}, but reading the remote certificate failed: \
                 {error}"
            ),
        };

        if let Err(error) = self.transport.close().await {
            tracing::debug!(%error, "closing the transport after a fingerprint mismatch failed");
        }
        Err(SessionError::FingerprintMismatch { reason: mismatch })
    }

    /// 等 TURN 凭据并创建 answerer；只在 `ConnectResponse` 成功后调用一次。
    async fn create_answerer(
        &mut self,
        pending: &mut VecDeque<Envelope>,
        gate: &mut CredentialGate,
    ) -> Result<(), SessionError> {
        // 没配置 TURN URL 时凭据没有用处，直接跳过等待，不让无 TURN 部署多花时间。
        let credentials = if self.config.turn_urls.is_empty() {
            gate.take()
        } else {
            let timeout = self.config.turn_credentials_timeout();
            let incoming = self.incoming.as_mut().ok_or_else(|| {
                SessionError::Protocol("the signaling receiver is not available".to_owned())
            })?;
            let credentials = wait_for_turn_credentials(incoming, pending, gate, timeout).await;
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
        let media_handle = self.media.create_answerer(ice).await?;
        self.transport.attach(Arc::clone(&media_handle.transport));
        self.ctrl = Some(media_handle.ctrl);
        self.clip = Some(media_handle.clip);
        self.stats = Some(media_handle.stats);
        Ok(())
    }

    /// 本次会话累计的 ICE 计数（凭据超时/晚到、未知会话候选）。
    pub fn ice_stats(&self) -> IceStats {
        self.counters.snapshot()
    }

    /// 底层的媒体传输，用于订阅候选与连接状态事件。
    ///
    /// 建连前返回的是会话层的延迟传输句柄：`events()` 现在就能订阅，
    /// `negotiate` 建好真实传输后事件会被转发过来，因此调用方不会漏掉 `Connected` 或
    /// `RemoteTrackOpened`。
    pub fn transport(&self) -> Arc<dyn Transport> {
        let transport: Arc<dyn Transport> = self.transport.clone();
        transport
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
        self.ctrl.as_ref()?.ctrl_sender()
    }

    /// 取走 ctrl 通道的接收端；只成功一次。
    ///
    /// 与 [`Self::ctrl_sender`] 一样，句柄在 `Connected` 之后才异步就位：打开前返回
    /// `None` 且不消耗接收端。控端用它接收受控端下发的 `DisplayList` 等控制记录。
    pub fn ctrl_receiver(&self) -> Option<CtrlReceiver> {
        self.ctrl.as_ref()?.take_ctrl_receiver()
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
        self.clip.as_ref()?.clip_sender()
    }

    /// 取走 `clip`（剪贴板文本）通道的接收端；只成功一次。
    ///
    /// 与 [`Self::clip_sender`] 一样，打开前返回 `None` 且不消耗接收端。控端用它接收
    /// 受控端发来的剪贴板文本。
    pub fn clip_receiver(&self) -> Option<ClipReceiver> {
        self.clip.as_ref()?.take_clip_receiver()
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
        let stats = self.stats.as_ref()?;
        read_transport_stats(stats.as_ref()).await
    }

    /// 服务端分配的会话 ID。
    pub fn session_id(&self) -> Option<&str> {
        self.machine.session_id()
    }

    /// 告诉受控端本控端要走了：只在正常结束路径（关窗 / 用户停止 / 外壳 `stop`）调用。
    ///
    /// 只把 `Abort{session_id}` 排入信令发送队列，不等待应答；会话 ID 还未知（连接失败或
    /// 握手尚未开始）时是幂等 no-op 并返回 `Ok`，调用方不会因为「没连上」而报错。
    pub async fn abort(&self) -> Result<(), SessionError> {
        let Some(session_id) = self.machine.session_id() else {
            return Ok(());
        };
        self.client.send(Envelope::new(
            Body::Abort(Abort {
                session_id: session_id.to_owned(),
                reason: String::new(),
            }),
            0,
        ))?;
        Ok(())
    }

    async fn dispatch(&mut self, actions: Vec<Action>) -> Result<(), SessionError> {
        for action in actions {
            match action {
                Action::Send(envelope) => self.client.send(envelope)?,
                Action::AcceptOffer { session_id, sdp } => {
                    // 在把 SDP 交给 webrtc、更在回 answer 之前校验：签名必须覆盖
                    // session_id 与 SDP 指纹，公钥必须派生用户输入的目标设备 ID。
                    let fingerprint =
                        crate::fingerprint::verify_signed_offer(&sdp, &session_id, &self.target)?;
                    let answer = self.transport.accept_offer_trickle(&sdp).await?;
                    let answered = self.machine.answered(&answer)?;
                    if let Action::Send(envelope) = answered {
                        self.client.send(envelope)?;
                    }
                    self.signed_fingerprint = Some(fingerprint);
                }
                Action::SendCandidate { .. } => {
                    return Err(SessionError::Protocol(
                        "the controller machine produced a candidate send action directly"
                            .to_owned(),
                    ));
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
