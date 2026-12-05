//! 会话层的 ICE 管道：候选缓冲与转发、TURN 凭据门、会话期转发任务。
//!
//! 这一层只和信令消息、[`Transport`] 接缝打交道，不引用 webrtc 类型；候选与凭据
//! 都是在握手门面与媒体层之间搬运数据。
//!
//! # 方向
//!
//! - **本端 → 对端**：`TransportEvent::LocalCandidate` 由门面（握手期间）或
//!   [`IcePump`]（会话期间）转成 `IceCandidate` 信令消息。远端 SDP 应用之前收集到的
//!   本端候选先缓冲，应用后一次补发，避免对端在还没有 SDP 时收到候选。
//! - **对端 → 本端**：收到的 `IceCandidate` 先过 [`RemoteCandidateState`]：会话 ID 不
//!   匹配的丢弃并计数；远端 SDP 还没应用的缓冲，[`RemoteCandidateState::mark_applied`]
//!   之后统一交给 [`Transport::add_remote_candidate_str`]。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use reachly_protocol::messages::{
    Envelope, IceCandidate, SdpType, SessionDescription, TurnCredentials, envelope::Body,
};
use reachly_signaling::SignalingClient;
use reachly_transport::{LocalCandidate, Transport, TransportEvent};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::ice_candidate_envelope;
use crate::restart::IceRestartState;

/// ICE 相关的会话计数快照。
///
/// 计数只增不减，用于日志与测试断言；`None` 与 `0` 的区别在这里不适用，因为这些
/// 事件本身就是「发生过 / 没发生过」。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IceStats {
    /// TURN 已配置但凭据在预算内没到，握手按 host/STUN-only 继续的次数。
    pub turn_credentials_timeout: u64,
    /// 传输已经建好之后才到的 TURN 凭据数量；这些凭据被忽略（不会重配连接）。
    pub turn_credentials_late: u64,
    /// 会话 ID 与当前会话不匹配、被丢弃的候选数量。
    pub candidates_unknown_session: u64,
}

/// 原子计数器；每个门面持有自己的实例，跨会话累计。
#[derive(Debug, Default)]
pub(crate) struct IceCounters {
    turn_credentials_timeout: AtomicU64,
    turn_credentials_late: AtomicU64,
    candidates_unknown_session: AtomicU64,
}

impl IceCounters {
    pub(crate) fn shared() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn snapshot(&self) -> IceStats {
        IceStats {
            turn_credentials_timeout: self.turn_credentials_timeout.load(Ordering::Relaxed),
            turn_credentials_late: self.turn_credentials_late.load(Ordering::Relaxed),
            candidates_unknown_session: self.candidates_unknown_session.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn turn_credentials_timeout(&self) {
        self.turn_credentials_timeout
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn turn_credentials_late(&self) {
        self.turn_credentials_late.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn candidate_for_unknown_session(&self) {
        self.candidates_unknown_session
            .fetch_add(1, Ordering::Relaxed);
    }
}

/// 一条待应用（或已缓冲）的远端候选。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemoteCandidate {
    pub(crate) candidate: String,
    pub(crate) mid: Option<String>,
    pub(crate) index: Option<u16>,
}

impl RemoteCandidate {
    /// 从信令消息取出候选；空 `sdp_mid` / 超界下标按「未提供」处理。
    pub(crate) fn from_message(message: &IceCandidate) -> Option<Self> {
        if message.candidate.is_empty() {
            return None;
        }
        Some(Self {
            candidate: message.candidate.clone(),
            mid: (!message.sdp_mid.is_empty()).then(|| message.sdp_mid.clone()),
            index: u16::try_from(message.sdp_mline_index).ok(),
        })
    }
}

/// 收到候选时的归属判定与远端 SDP 之前的缓冲。
pub(crate) struct RemoteCandidateState {
    counters: Arc<IceCounters>,
    applied: bool,
    pending: Vec<RemoteCandidate>,
}

impl RemoteCandidateState {
    pub(crate) fn new(counters: Arc<IceCounters>) -> Self {
        Self {
            counters,
            applied: false,
            pending: Vec::new(),
        }
    }

    pub(crate) fn is_applied(&self) -> bool {
        self.applied
    }

    /// 处理一条收到的候选。
    ///
    /// 返回 `Some` 表示远端 SDP 已就绪、调用方应立即应用；`None` 表示会话不匹配
    /// （已计数丢弃）或已进入缓冲区。
    pub(crate) fn accept(
        &mut self,
        message: &IceCandidate,
        expected_session: Option<&str>,
    ) -> Option<RemoteCandidate> {
        if expected_session != Some(message.session_id.as_str()) {
            self.counters.candidate_for_unknown_session();
            tracing::debug!(
                session_id = %message.session_id,
                "dropping an ICE candidate for an unknown session"
            );
            return None;
        }
        let candidate = RemoteCandidate::from_message(message)?;
        if self.applied {
            Some(candidate)
        } else {
            self.pending.push(candidate);
            None
        }
    }

    /// 远端 SDP 已应用：禁止再缓冲，并交出此前攒下的候选（按到达顺序）。
    pub(crate) fn mark_applied(&mut self) -> Vec<RemoteCandidate> {
        self.applied = true;
        std::mem::take(&mut self.pending)
    }

    #[cfg(test)]
    pub(crate) fn buffered(&self) -> usize {
        self.pending.len()
    }
}

/// 把一条远端候选交给传输层；失败只记日志，不中断会话。
///
/// 候选可能属于对端刚加的 `m=` 段，或与当前 ICE ufrag 不匹配；这些情况下 webrtc 会
/// 返回错误，但会话本身仍然可能通过别的候选连通，所以这里不升级成致命错误。
pub(crate) async fn apply_remote_candidate(transport: &dyn Transport, candidate: &RemoteCandidate) {
    if let Err(error) = transport
        .add_remote_candidate_str(
            &candidate.candidate,
            candidate.mid.as_deref(),
            candidate.index,
        )
        .await
    {
        tracing::debug!(%error, "adding a remote ICE candidate failed");
    }
}

/// TURN 凭据门：区分「建传输前可用」与「传输已建好，来晚了」。
pub(crate) struct CredentialGate {
    counters: Arc<IceCounters>,
    credentials: Option<TurnCredentials>,
    transport_ready: bool,
}

impl CredentialGate {
    pub(crate) fn new(counters: Arc<IceCounters>) -> Self {
        Self {
            counters,
            credentials: None,
            transport_ready: false,
        }
    }

    /// 处理一条可能是凭据的消息；凭据被消费时返回 `None`。
    ///
    /// 传输已建好之后到达的凭据被忽略并计数：本端 PeerConnection 的 ICE server 列表
    /// 在创建时已经固定，晚到的凭据不会重配连接（下一次会话才可能生效）。
    pub(crate) fn observe(&mut self, envelope: Envelope) -> Option<Envelope> {
        let Some(Body::TurnCredentials(credentials)) = envelope.body else {
            return Some(envelope);
        };
        if self.transport_ready {
            self.counters.turn_credentials_late();
            tracing::debug!(
                ttl_seconds = credentials.ttl_seconds,
                "ignoring TURN credentials that arrived after the media transport was created"
            );
        } else {
            self.credentials = Some(credentials);
        }
        None
    }

    pub(crate) fn take(&mut self) -> Option<TurnCredentials> {
        self.credentials.take()
    }

    pub(crate) fn mark_transport_ready(&mut self) {
        self.transport_ready = true;
    }
}

/// 在预算内等一条 `TurnCredentials`；等待期间收到的其他消息存入 `pending`。
///
/// 返回 `None` 表示预算用完（或信令关闭），调用方按 host/STUN-only 继续。整个等待
/// 共用一个截止时间，不会因为其他消息而续期。
pub(crate) async fn wait_for_turn_credentials(
    incoming: &mut mpsc::Receiver<Envelope>,
    pending: &mut std::collections::VecDeque<Envelope>,
    gate: &mut CredentialGate,
    timeout: Duration,
) -> Option<TurnCredentials> {
    if let Some(credentials) = gate.take() {
        return Some(credentials);
    }

    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match tokio::time::timeout_at(deadline, incoming.recv()).await {
            Ok(Some(envelope)) => match gate.observe(envelope) {
                None => return gate.take(),
                Some(envelope) => pending.push_back(envelope),
            },
            // 信令关闭：让后续握手读取给出 `Closed`，这里先按无凭据继续。
            Ok(None) => return None,
            Err(_) => return None,
        }
    }
}

/// 会话期重协商时哪一端扮演什么角色。
///
/// M2 起受控端是 offerer，所以 ICE restart 的 offer 由受控端发出、控端回 answer。
/// 重协商消息不进握手状态机（它已经 Done），由会话期管道直接处理；两边都必须重新走
/// T6 的签名校验（控端验 offer，受控端只接受自己发起的那次重启的 answer）。
#[derive(Clone, Debug)]
pub(crate) struct Renegotiation {
    /// 本端在重协商里的角色。
    pub(crate) role: RenegotiationRole,
    /// 控端：用户输入的目标设备 ID，验签时要求 offer 公钥派生出的 ID 与它一致。
    pub(crate) target: String,
}

/// 重协商角色；只有控端需要额外校验 offer 的设备身份。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RenegotiationRole {
    /// 受控端：处理重启后的 answer。
    Agent,
    /// 控端：验签、重置远端描述并回 answer。
    Controller,
}

/// 会话结束后交还给门面的残留：信令接收端，以及属于**下一次**会话的信封。
///
/// 管道退出时可能已经把新会话的 `AuthChallenge` 从接收端里读走（消息按到达顺序消费，
/// 无法放回 `mpsc`）；这些信封必须原样带回，否则新控端会永远等不到 `AuthResult`。
pub(crate) type ReclaimedIncoming = (mpsc::Receiver<Envelope>, Vec<Envelope>);

/// 一条信令消息处理完之后管道要做什么。
enum PumpStep {
    /// 继续转发下一条消息。
    Continue,
    /// 结束本会话的管道；不再消费信令。
    Stop,
    /// 这条消息属于下一次会话，原样带回给 `AgentSession`。
    HandOff(Envelope),
}

/// 等会话结束信号；`None` 表示这一端没有下一条会话要接（控端），永不返回。
async fn wait_for_session_over(session_over: &mut Option<watch::Receiver<bool>>) {
    match session_over {
        // `changed()` 在发送端已置 `true` 时立即返回；发送端被丢弃也视为会话结束。
        Some(session_over) => {
            let _ = session_over.changed().await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// 会话期 ICE 转发任务。
///
/// 握手完成后门面把信令接收端交给它：本端候选继续经信令发给对端，对端候选继续
/// 交给传输层；ICE restart 的重协商 SDP 也由它处理。任务只持有传输的 `Weak`，
/// 传输一析构、事件流关闭它就退出，因此不会反过来延长 PeerConnection 的生命周期。
pub(crate) struct IcePump {
    client: Arc<SignalingClient>,
    session_id: String,
    counters: Arc<IceCounters>,
    /// 与 ICE restart 任务共用的消息号序列；`fetch_add` 保证两条任务不会发出相同 ID。
    next_message_id: Arc<AtomicU64>,
    /// 重协商处理；`None` 表示本会话没有配置（fake 或旧测试路径）。
    renegotiation: Option<Renegotiation>,
}

impl IcePump {
    pub(crate) fn new(
        client: Arc<SignalingClient>,
        session_id: String,
        counters: Arc<IceCounters>,
        next_message_id: Arc<AtomicU64>,
        renegotiation: Option<Renegotiation>,
    ) -> Self {
        Self {
            client,
            session_id,
            counters,
            next_message_id,
            renegotiation,
        }
    }

    /// 启动转发任务。
    ///
    /// `return_incoming` 是给受控端准备的：一条会话结束时把信令接收端还回去，下一次
    /// `accept_one` 才能继续等控端。控端没有下一条会话，传 `None` 即可。
    ///
    /// `session_over` 是会话结束的显式信号：传输可能被媒体后端（例如 `WebrtcMedia`
    /// 为了 `take_video_receiver` 保留 answerer）继续持有，事件流不会因为
    /// `AcceptedSession` 析构而关闭，所以不能只靠「传输析构」判断会话结束。控端没有
    /// 下一条会话要接，传 `None`。
    ///
    /// `restart_state` 是受控端结束会话的另一个出口：收到本会话的 `Abort` 时，关闭传输
    /// 并不会产生 bin 能看到的事件，因此必须先把 [`IceRestartState::Closed`] 发布出去，
    /// 让 `SessionStep::RestartState` 结束会话。控端没有这条状态通道，传 `None`。
    pub(crate) fn spawn(
        mut self,
        transport: &Arc<dyn Transport>,
        mut incoming: mpsc::Receiver<Envelope>,
        return_incoming: Option<oneshot::Sender<ReclaimedIncoming>>,
        mut session_over: Option<watch::Receiver<bool>>,
        restart_state: Option<watch::Sender<IceRestartState>>,
    ) {
        // 先订阅再降级：任务只保留 Weak，避免「任务持有传输 → 传输永不析构」的环。
        let mut events = transport.events();
        let transport = Arc::downgrade(transport);

        tokio::spawn(async move {
            // 会话结束后到达、但属于下一次会话的信封（目前只有 `AuthChallenge`）。
            let mut pending: Vec<Envelope> = Vec::new();
            loop {
                tokio::select! {
                    // 显式结束信号：`AcceptedSession` 析构或显式 close 时发出。
                    _ = wait_for_session_over(&mut session_over) => break,
                    envelope = incoming.recv() => match envelope {
                        Some(envelope) => match self
                            .on_envelope(envelope, &transport, restart_state.as_ref())
                            .await
                        {
                            PumpStep::Continue => {}
                            PumpStep::Stop => break,
                            PumpStep::HandOff(envelope) => {
                                pending.push(envelope);
                                break;
                            }
                        },
                        None => break,
                    },
                    event = events.recv() => match event {
                        Ok(TransportEvent::LocalCandidate(candidate)) => {
                            self.send_local_candidate(&candidate);
                        }
                        // 连接状态、视频轨与通道事件由会话调用方自己消费；这里只负责 ICE。
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::debug!(skipped, "ice relay event receiver lagged");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                }
            }

            tracing::debug!(
                session_id = %self.session_id,
                pending = pending.len(),
                "ice pump stopped; returning the signaling receiver"
            );
            if let Some(return_incoming) = return_incoming {
                let _ = return_incoming.send((incoming, pending));
            }
        });
    }

    /// 处理一条信令消息。
    async fn on_envelope(
        &mut self,
        envelope: Envelope,
        transport: &std::sync::Weak<dyn Transport>,
        restart_state: Option<&watch::Sender<IceRestartState>>,
    ) -> PumpStep {
        // 新会话的挑战属于 `AgentSession`，不属于这条已经结束的会话：把整条信封交回去，
        // 由下一次 `accept_one` 消费。按值匹配 `body` 之后再使用 `envelope` 会触发部分移动，
        // 所以这里先用引用判定。
        if matches!(&envelope.body, Some(Body::AuthChallenge(_))) {
            return PumpStep::HandOff(envelope);
        }
        if let Some(Body::Abort(abort)) = &envelope.body {
            if abort.session_id != self.session_id {
                tracing::debug!(
                    session_id = %abort.session_id,
                    "ignoring an Abort for an unknown session"
                );
                return PumpStep::Continue;
            }
            // 控端正常离开：关闭传输本身不会产生 bin 能观察到的终止事件，必须先把
            // `Closed` 发布到 ICE restart 状态通道，bin 才会结束会话并回到 `accept_one`。
            if let Some(restart_state) = restart_state {
                restart_state
                    .send_replace(IceRestartState::Closed("the controller left".to_owned()));
                tracing::debug!(
                    session_id = %self.session_id,
                    "controller aborted; closing the session"
                );
            }
            if let Some(transport) = transport.upgrade()
                && let Err(error) = transport.close().await
            {
                tracing::debug!(%error, "closing the transport after Abort failed");
            }
            return PumpStep::Stop;
        }

        match envelope.body {
            Some(Body::IceCandidate(message)) => {
                if message.session_id != self.session_id {
                    self.counters.candidate_for_unknown_session();
                    tracing::debug!(
                        session_id = %message.session_id,
                        "dropping an ICE candidate for an unknown session"
                    );
                    return PumpStep::Continue;
                }
                let Some(transport) = transport.upgrade() else {
                    return PumpStep::Stop;
                };
                if let Some(candidate) = RemoteCandidate::from_message(&message) {
                    apply_remote_candidate(transport.as_ref(), &candidate).await;
                }
                PumpStep::Continue
            }
            Some(Body::TurnCredentials(credentials)) => {
                self.counters.turn_credentials_late();
                tracing::debug!(
                    ttl_seconds = credentials.ttl_seconds,
                    "ignoring TURN credentials that arrived after the media transport was created"
                );
                PumpStep::Continue
            }
            Some(Body::SessionDescription(description)) => {
                self.on_session_description(description, transport).await;
                PumpStep::Continue
            }
            // 其他消息不归 ICE 管道处理；会话调用方自己消费自己的通道。
            _ => PumpStep::Continue,
        }
    }

    /// 会话期重协商：受控端发起的 ICE restart offer、控端回的 answer。
    async fn on_session_description(
        &mut self,
        description: SessionDescription,
        transport: &std::sync::Weak<dyn Transport>,
    ) {
        if description.session_id != self.session_id {
            tracing::debug!(
                session_id = %description.session_id,
                "ignoring a renegotiation message for an unknown session"
            );
            return;
        }
        let Some(renegotiation) = self.renegotiation.as_ref() else {
            tracing::debug!("ignoring a renegotiation message: this session has no handler");
            return;
        };

        match (renegotiation.role, description.sdp_type) {
            (RenegotiationRole::Controller, sdp_type) if sdp_type == SdpType::Offer as i32 => {
                // T6 的校验在重协商上同样成立：签名必须覆盖新 SDP 的指纹、当前会话，
                // 且公钥必须派生出用户输入的目标设备 ID。
                if let Err(error) = crate::fingerprint::verify_signed_offer(
                    &description.sdp,
                    &self.session_id,
                    &renegotiation.target,
                ) {
                    tracing::warn!(%error, "rejecting an ICE restart offer that failed verification");
                    return;
                }
                let Some(transport) = transport.upgrade() else {
                    return;
                };
                let answer = match transport.accept_offer_trickle(&description.sdp).await {
                    Ok(answer) => answer,
                    Err(error) => {
                        tracing::warn!(%error, "applying an ICE restart offer failed");
                        return;
                    }
                };
                let message_id = self.next_message_id.fetch_add(1, Ordering::Relaxed);
                let answer = Envelope::new(
                    Body::SessionDescription(SessionDescription {
                        session_id: self.session_id.clone(),
                        sdp_type: SdpType::Answer as i32,
                        sdp: answer,
                    }),
                    message_id,
                );
                if let Err(error) = self.client.send(answer) {
                    tracing::debug!(%error, "sending the ICE restart answer failed");
                }
            }
            (RenegotiationRole::Agent, sdp_type) if sdp_type == SdpType::Answer as i32 => {
                let Some(transport) = transport.upgrade() else {
                    return;
                };
                if let Err(error) = transport.accept_answer(&description.sdp).await {
                    tracing::warn!(%error, "applying the ICE restart answer failed");
                }
            }
            _ => {
                tracing::debug!(
                    sdp_type = description.sdp_type,
                    "ignoring an unexpected renegotiation SDP type"
                );
            }
        }
    }

    fn send_local_candidate(&mut self, candidate: &LocalCandidate) {
        let envelope = ice_candidate_envelope(
            &self.session_id,
            &candidate.candidate,
            candidate.sdp_mid.as_deref(),
            candidate.sdp_mline_index,
            self.next_message_id.fetch_add(1, Ordering::Relaxed),
        );
        if let Err(error) = self.client.send(envelope) {
            tracing::debug!(%error, "forwarding a local ICE candidate failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::Duration;

    use reachly_protocol::messages::{
        Abort, AuthChallenge, Envelope, IceCandidate, TurnCredentials, envelope::Body,
    };
    use reachly_signaling::{
        ClientError, Dialer, RandomJitter, ReconnectPolicy, SignalingClient, SignalingSocket,
        TokioSleeper,
    };
    use reachly_transport::{LocalCandidate, Transport, TransportError, TransportEvent};
    use tokio::sync::{broadcast, mpsc, oneshot, watch};

    use crate::restart::IceRestartState;

    use super::{CredentialGate, IceCounters, IcePump, RemoteCandidateState};

    fn candidate(session_id: &str, value: &str) -> IceCandidate {
        IceCandidate {
            session_id: session_id.to_owned(),
            candidate: value.to_owned(),
            sdp_mid: "0".to_owned(),
            sdp_mline_index: 0,
        }
    }

    fn credentials() -> Envelope {
        Envelope::new(
            Body::TurnCredentials(TurnCredentials {
                username: "600:sess-1:agent".to_owned(),
                password: "secret-token".to_owned(),
                ttl_seconds: 600,
            }),
            0,
        )
    }

    #[test]
    fn candidates_for_another_session_are_dropped_and_counted() {
        let counters = IceCounters::shared();
        let mut state = RemoteCandidateState::new(Arc::clone(&counters));
        state.mark_applied();

        assert_eq!(
            state.accept(&candidate("sess-2", "candidate:1"), Some("sess-1")),
            None,
            "a candidate for another session must never reach the transport"
        );
        assert_eq!(
            state.accept(&candidate("sess-1", "candidate:2"), Some("sess-1")),
            Some(super::RemoteCandidate {
                candidate: "candidate:2".to_owned(),
                mid: Some("0".to_owned()),
                index: Some(0),
            }),
            "the known session's candidate is applied once the remote SDP is ready"
        );
        assert_eq!(
            counters.snapshot().candidates_unknown_session,
            1,
            "the unknown-session candidate must be counted"
        );
    }

    #[test]
    fn candidates_before_the_remote_sdp_are_buffered_then_flushed_in_order() {
        let counters = IceCounters::shared();
        let mut state = RemoteCandidateState::new(counters);

        assert_eq!(
            state.accept(&candidate("sess-1", "candidate:first"), Some("sess-1")),
            None
        );
        assert_eq!(
            state.accept(&candidate("sess-1", "candidate:second"), Some("sess-1")),
            None
        );
        assert_eq!(
            state.buffered(),
            2,
            "both candidates wait for the remote SDP"
        );
        assert!(!state.is_applied());

        let flushed = state.mark_applied();
        assert_eq!(
            flushed
                .iter()
                .map(|candidate| candidate.candidate.as_str())
                .collect::<Vec<_>>(),
            vec!["candidate:first", "candidate:second"],
            "buffered candidates are flushed in arrival order"
        );
        assert_eq!(state.buffered(), 0);
        assert!(state.is_applied());
    }

    #[test]
    fn credentials_before_the_transport_are_kept_and_late_ones_are_counted() {
        let counters = IceCounters::shared();
        let mut gate = CredentialGate::new(Arc::clone(&counters));

        assert!(
            gate.observe(credentials()).is_none(),
            "a credential message is consumed by the gate, not the handshake machine"
        );
        assert!(
            gate.take().is_some(),
            "credentials received before the transport is created are kept"
        );

        gate.mark_transport_ready();
        gate.observe(credentials());
        assert_eq!(
            counters.snapshot().turn_credentials_late,
            1,
            "a credential after the transport exists is ignored and counted"
        );
        assert!(gate.take().is_none());
    }

    #[test]
    fn non_credential_messages_pass_the_gate_untouched() {
        let counters = IceCounters::shared();
        let mut gate = CredentialGate::new(counters);

        let envelope = Envelope::new(Body::IceCandidate(candidate("sess-1", "candidate:1")), 7);
        assert_eq!(
            gate.observe(envelope.clone()),
            Some(envelope),
            "the gate must only consume TurnCredentials"
        );
    }

    /// 管道测试用的最小传输：只提供事件流与 close 计数，不碰 webrtc。
    struct FakeTransport {
        events: broadcast::Sender<TransportEvent>,
        closes: AtomicUsize,
    }

    impl FakeTransport {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                events: broadcast::channel(8).0,
                closes: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait::async_trait]
    impl Transport for FakeTransport {
        async fn create_offer(&self) -> Result<String, TransportError> {
            Ok(String::new())
        }

        async fn create_offer_trickle(&self) -> Result<String, TransportError> {
            Ok(String::new())
        }

        async fn accept_offer(&self, _sdp: &str) -> Result<String, TransportError> {
            Ok(String::new())
        }

        async fn accept_offer_trickle(&self, _sdp: &str) -> Result<String, TransportError> {
            Ok(String::new())
        }

        async fn accept_answer(&self, _sdp: &str) -> Result<(), TransportError> {
            Ok(())
        }

        async fn add_remote_candidate(
            &self,
            _candidate: &LocalCandidate,
        ) -> Result<(), TransportError> {
            Ok(())
        }

        async fn add_remote_candidate_str(
            &self,
            _candidate: &str,
            _mid: Option<&str>,
            _mline_index: Option<u16>,
        ) -> Result<(), TransportError> {
            Ok(())
        }

        async fn ice_restart(&self) -> Result<String, TransportError> {
            Ok(String::new())
        }

        async fn remote_fingerprint(&self) -> Result<Option<String>, TransportError> {
            Ok(None)
        }

        fn events(&self) -> broadcast::Receiver<TransportEvent> {
            self.events.subscribe()
        }

        async fn close(&self) -> Result<(), TransportError> {
            self.closes.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    /// fake 信令 socket：记录管道发出的信封，不需要真实 websocket。
    struct RecordingSocket {
        sent: Arc<Mutex<Vec<Envelope>>>,
        /// 保活监督任务的入站通道，避免 fake 链路被当成已断开而反复重拨。
        _inbound: mpsc::Sender<Envelope>,
    }

    impl SignalingSocket for RecordingSocket {
        fn send(&self, envelope: Envelope) -> Result<(), ClientError> {
            self.sent
                .lock()
                .expect("the sent-envelope record is not poisoned")
                .push(envelope);
            Ok(())
        }
    }

    /// 第一次拨号就成功的 fake 拨号器；不重试、不 sleep。
    struct RecordingDialer {
        sent: Arc<Mutex<Vec<Envelope>>>,
    }

    type DialFuture<'a> = std::pin::Pin<
        Box<dyn std::future::Future<Output = reachly_signaling::DialResult> + Send + 'a>,
    >;

    impl Dialer for RecordingDialer {
        fn dial<'a>(&'a self, _url: &'a str) -> DialFuture<'a> {
            let sent = Arc::clone(&self.sent);
            Box::pin(async move {
                let (tx, rx) = mpsc::channel(8);
                let socket: Arc<dyn SignalingSocket> =
                    Arc::new(RecordingSocket { sent, _inbound: tx });
                Ok((socket, rx))
            })
        }
    }

    /// 返回 `(client, sent)`；测试只关心管道会不会把错误的消息发出去。
    async fn test_client() -> (Arc<SignalingClient>, Arc<Mutex<Vec<Envelope>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let (client, _incoming) = SignalingClient::connect_resilient(
            "ws://fake.invalid/ws",
            ReconnectPolicy {
                initial: Duration::from_millis(1),
                max: Duration::from_millis(1),
                max_attempts: 0,
            },
            Arc::new(RecordingDialer {
                sent: Arc::clone(&sent),
            }),
            Arc::new(TokioSleeper),
            Arc::new(RandomJitter),
            None,
        )
        .await
        .expect("the recording dialer connects");
        (Arc::new(client), sent)
    }

    fn challenge(session_id: &str) -> Envelope {
        Envelope::new(
            Body::AuthChallenge(AuthChallenge {
                session_id: session_id.to_owned(),
                nonce: vec![7u8; 32],
            }),
            0,
        )
    }

    /// 起一条管道并交出「管道交还接收端」的等待端。
    async fn spawn_pump(
        transport: &Arc<dyn Transport>,
        incoming: mpsc::Receiver<Envelope>,
        session_over: Option<watch::Receiver<bool>>,
        restart_state: Option<watch::Sender<IceRestartState>>,
    ) -> oneshot::Receiver<super::ReclaimedIncoming> {
        let (client, _sent) = test_client().await;
        let (return_tx, return_rx) = oneshot::channel();
        IcePump::new(
            client,
            "sess-1".to_owned(),
            IceCounters::shared(),
            Arc::new(AtomicU64::new(1)),
            None,
        )
        .spawn(
            transport,
            incoming,
            Some(return_tx),
            session_over,
            restart_state,
        );
        return_rx
    }

    #[tokio::test]
    async fn an_auth_challenge_for_the_next_session_is_handed_back_with_the_receiver() {
        let transport: Arc<dyn Transport> = FakeTransport::new();
        let (incoming_tx, incoming_rx) = mpsc::channel(4);
        let (_over_tx, over_rx) = watch::channel(false);
        let return_rx = spawn_pump(&transport, incoming_rx, Some(over_rx), None).await;

        // The challenge belongs to the next session; the pump reads it from the same receiver
        // and must not drop it. A second message stays in the returned receiver's queue.
        let first = challenge("sess-2");
        let trailing = challenge("sess-3");
        incoming_tx
            .send(first.clone())
            .await
            .expect("the fake signaling receiver is open");
        incoming_tx
            .send(trailing.clone())
            .await
            .expect("the fake signaling receiver is open");

        let (mut returned, pending) = tokio::time::timeout(Duration::from_secs(2), return_rx)
            .await
            .expect("the pump must return within the budget instead of holding the receiver")
            .expect("the pump sends back the reclaimed receiver");
        assert_eq!(
            pending,
            vec![first],
            "the challenge belonging to the next session must not be lost"
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), returned.recv())
                .await
                .expect("the returned receiver is still usable")
                .expect("the signaling channel is still open"),
            trailing,
            "the pump must hand back the receiver without draining messages after the challenge"
        );
    }

    #[tokio::test]
    async fn the_session_over_signal_stops_the_pump_and_returns_the_receiver() {
        let transport: Arc<dyn Transport> = FakeTransport::new();
        let (_incoming_tx, incoming_rx) = mpsc::channel(4);
        // The transport is retained by `transport`, so only the explicit signal can end the pump.
        let (over_tx, over_rx) = watch::channel(false);
        let return_rx = spawn_pump(&transport, incoming_rx, Some(over_rx), None).await;

        over_tx.send(true).expect("the pump is still subscribed");
        let (_returned, pending) = tokio::time::timeout(Duration::from_secs(2), return_rx)
            .await
            .expect("the session-over signal must end the pump")
            .expect("the pump sends back the reclaimed receiver");
        assert!(
            pending.is_empty(),
            "no message was read, so nothing is pending: {pending:?}"
        );
    }

    #[tokio::test]
    async fn an_abort_for_this_session_closes_the_transport_and_stops_the_pump() {
        let transport = FakeTransport::new();
        let transport_dyn: Arc<dyn Transport> = Arc::clone(&transport) as Arc<dyn Transport>;
        let (incoming_tx, incoming_rx) = mpsc::channel(4);
        let (_over_tx, over_rx) = watch::channel(false);
        // The agent bin ends the session on this state, not on the transport close.
        let (restart_tx, mut restart_rx) = watch::channel(IceRestartState::Idle);
        let return_rx =
            spawn_pump(&transport_dyn, incoming_rx, Some(over_rx), Some(restart_tx)).await;

        incoming_tx
            .send(Envelope::new(
                Body::Abort(Abort {
                    session_id: "sess-1".to_owned(),
                    reason: String::new(),
                }),
                0,
            ))
            .await
            .expect("the fake signaling receiver is open");

        let (_returned, pending) = tokio::time::timeout(Duration::from_secs(2), return_rx)
            .await
            .expect("Abort must end the pump")
            .expect("the pump sends back the reclaimed receiver");
        assert!(pending.is_empty());
        assert_eq!(
            *restart_rx.borrow_and_update(),
            IceRestartState::Closed("the controller left".to_owned()),
            "Abort must publish Closed so the agent bin ends the session"
        );
        assert_eq!(
            transport.closes.load(Ordering::Relaxed),
            1,
            "Abort must close the media transport exactly once"
        );
    }
}
