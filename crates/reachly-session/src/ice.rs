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
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::ice_candidate_envelope;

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
    pub(crate) fn spawn(
        mut self,
        transport: &Arc<dyn Transport>,
        mut incoming: mpsc::Receiver<Envelope>,
        return_incoming: Option<oneshot::Sender<mpsc::Receiver<Envelope>>>,
    ) {
        // 先订阅再降级：任务只保留 Weak，避免「任务持有传输 → 传输永不析构」的环。
        let mut events = transport.events();
        let transport = Arc::downgrade(transport);

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    envelope = incoming.recv() => match envelope {
                        Some(envelope) => {
                            if !self.on_envelope(envelope, &transport).await {
                                break;
                            }
                        }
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

            if let Some(return_incoming) = return_incoming {
                let _ = return_incoming.send(incoming);
            }
        });
    }

    /// 返回 `false` 表示传输已析构，任务应退出。
    async fn on_envelope(
        &mut self,
        envelope: Envelope,
        transport: &std::sync::Weak<dyn Transport>,
    ) -> bool {
        match envelope.body {
            Some(Body::IceCandidate(message)) => {
                if message.session_id != self.session_id {
                    self.counters.candidate_for_unknown_session();
                    tracing::debug!(
                        session_id = %message.session_id,
                        "dropping an ICE candidate for an unknown session"
                    );
                    return true;
                }
                let Some(transport) = transport.upgrade() else {
                    return false;
                };
                if let Some(candidate) = RemoteCandidate::from_message(&message) {
                    apply_remote_candidate(transport.as_ref(), &candidate).await;
                }
                true
            }
            Some(Body::TurnCredentials(credentials)) => {
                self.counters.turn_credentials_late();
                tracing::debug!(
                    ttl_seconds = credentials.ttl_seconds,
                    "ignoring TURN credentials that arrived after the media transport was created"
                );
                true
            }
            Some(Body::SessionDescription(description)) => {
                self.on_session_description(description, transport).await;
                true
            }
            // 其他消息不归 ICE 管道处理；会话调用方自己消费自己的通道。
            _ => true,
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

    use reachly_protocol::messages::{Envelope, IceCandidate, TurnCredentials, envelope::Body};

    use super::{CredentialGate, IceCounters, RemoteCandidateState};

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
}
