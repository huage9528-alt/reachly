//! ICE restart（T7）：断线计时、退避与重协商。
//!
//! 网络切换（WiFi ↔ 4G）不会重建会话：媒体传输报告 `Disconnected` 后保持一段时间，
//! 若在宽限期内没有自行恢复，由**受控端**（M2 起的 offerer）调用
//! [`Transport::ice_restart`](reachly_transport::Transport::ice_restart) 生成新 offer，
//! 重新签名 DTLS 指纹（T6：restart offer 也必须带 `a=x-reachly-*`），再作为一条新的
//! `SessionDescription{Offer}` 经信令发给控端。控端把它当普通重协商处理：验签、重置远端
//! 描述、回 answer；受控端收到 answer 后 `accept_answer`。会话 ID、ctrl/clip 通道与键鼠
//! 状态都保留。
//!
//! # 策略
//!
//! - `Disconnected` 持续 ≥ [`IceRestartPolicy::disconnect_grace`]（默认 5s）才重启；
//! - 两次重启至少间隔 [`IceRestartPolicy::min_interval`]（默认 30s）；
//! - 重启后收到第二次 `Disconnected` 且在 [`IceRestartPolicy::give_up`]（默认 60s）内
//!   → 关闭会话并给出明确原因；
//! - 重启 offer 发出后 [`IceRestartPolicy::answer_timeout`]（默认 10s）内没有回到
//!   `Connected` → 视为重协商失败并关闭。
//!
//! 计时全部通过参数注入 `now`（[`std::time::Instant`]）：[`RestartTracker`] 是纯状态机，
//! 测试用构造出来的时间点驱动，不 `sleep`；真实时间只由 [`spawn`] 的定时器提供。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use reachly_protocol::identity::DeviceIdentity;
use reachly_protocol::messages::{Envelope, SdpType, SessionDescription, envelope::Body};
use reachly_signaling::SignalingClient;
use reachly_transport::{Transport, TransportEvent};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// ICE restart 的节奏与上限。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IceRestartPolicy {
    /// `Disconnected` 持续多久才重启。
    pub disconnect_grace: Duration,
    /// 两次重启的最小间隔。
    pub min_interval: Duration,
    /// 重启后第二次断线的判定窗口；超过它才算新一次故障。
    pub give_up: Duration,
    /// 重启 offer 发出后等对端 answer / `Connected` 的上限。
    pub answer_timeout: Duration,
}

impl Default for IceRestartPolicy {
    fn default() -> Self {
        Self {
            disconnect_grace: Duration::from_secs(5),
            min_interval: Duration::from_secs(30),
            give_up: Duration::from_secs(60),
            answer_timeout: Duration::from_secs(10),
        }
    }
}

/// 一个观察结果要让调用方做什么。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RestartDecision {
    /// 还没到动作点。
    Wait,
    /// 宽限期已满：调用一次 `Transport::ice_restart` 并发送新 offer。
    Restart,
    /// 会话无法继续；原因用于日志（静态字符串，不含任何秘密）。
    Close(&'static str),
}

/// ICE restart 的纯状态机；一次会话一个。
#[derive(Clone, Debug)]
pub struct RestartTracker {
    policy: IceRestartPolicy,
    /// 本次 `Disconnected` 开始的时刻；`None` 表示当前不是断线状态。
    disconnected_since: Option<Instant>,
    /// 上一次重启的时刻。
    last_restart: Option<Instant>,
    /// 已发出重启 offer、正在等 answer/Connected 的时刻。
    restarting_since: Option<Instant>,
    restarts: u32,
}

impl RestartTracker {
    /// 用给定策略创建。
    pub fn new(policy: IceRestartPolicy) -> Self {
        Self {
            policy,
            disconnected_since: None,
            last_restart: None,
            restarting_since: None,
            restarts: 0,
        }
    }

    /// 已经发起过几次重启。
    pub fn restarts(&self) -> u32 {
        self.restarts
    }

    /// 是否正在等重启的结果。
    pub fn is_restarting(&self) -> bool {
        self.restarting_since.is_some()
    }

    /// 喂一条传输事件。
    pub fn observe(&mut self, event: &TransportEvent, now: Instant) -> RestartDecision {
        match event {
            TransportEvent::Connected => {
                self.disconnected_since = None;
                self.restarting_since = None;
                RestartDecision::Wait
            }
            TransportEvent::Disconnected => {
                // 重启之后又来一次断线：宽限期内视为重启没救回来，直接收盘。
                if let Some(last) = self.last_restart
                    && now.saturating_duration_since(last) <= self.policy.give_up
                {
                    return RestartDecision::Close(
                        "the transport disconnected again within 60 s of an ICE restart",
                    );
                }
                if self.restarting_since.is_some() {
                    return RestartDecision::Close(
                        "the transport disconnected before the ICE restart completed",
                    );
                }
                // 已经处于断线状态时不重置起点，避免重复事件把宽限期无限续期。
                if self.disconnected_since.is_none() {
                    self.disconnected_since = Some(now);
                }
                RestartDecision::Wait
            }
            TransportEvent::Failed(_) => {
                RestartDecision::Close("the media transport failed during the ICE restart window")
            }
            _ => RestartDecision::Wait,
        }
    }

    /// 时间推进到 `now`：宽限期 / 等待 answer 的超时在这里结算。
    pub fn tick(&mut self, now: Instant) -> RestartDecision {
        if let Some(since) = self.restarting_since
            && now.saturating_duration_since(since) >= self.policy.answer_timeout
        {
            return RestartDecision::Close("no answer to the ICE restart offer");
        }

        let Some(disconnected) = self.disconnected_since else {
            return RestartDecision::Wait;
        };
        let grace_ends = disconnected + self.policy.disconnect_grace;
        let interval_ends = self
            .last_restart
            .map(|last| last + self.policy.min_interval);
        let eligible_at = match interval_ends {
            Some(interval_ends) => grace_ends.max(interval_ends),
            None => grace_ends,
        };
        if now < eligible_at {
            return RestartDecision::Wait;
        }

        self.disconnected_since = None;
        self.restarting_since = Some(now);
        self.last_restart = Some(now);
        self.restarts += 1;
        RestartDecision::Restart
    }

    /// 下一次需要调用 [`Self::tick`] 的时刻；`None` 表示只需等事件。
    pub fn next_deadline(&self) -> Option<Instant> {
        if let Some(since) = self.restarting_since {
            return Some(since + self.policy.answer_timeout);
        }
        let disconnected = self.disconnected_since?;
        let grace_ends = disconnected + self.policy.disconnect_grace;
        Some(
            match self
                .last_restart
                .map(|last| last + self.policy.min_interval)
            {
                Some(interval_ends) => grace_ends.max(interval_ends),
                None => grace_ends,
            },
        )
    }
}

/// 重启任务对外发布的会话状态，供 bin 汇总行/退出决定使用。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IceRestartState {
    /// 链路健康，没有重启过。
    Idle,
    /// 已发出 restart offer，等对端 answer / 恢复。
    Restarting,
    /// 至少一次重启成功恢复。
    Restarted,
    /// 会话因重启失败关闭；字符串是原因。
    Closed(String),
}

/// 启动会话期 ICE restart 监督任务，返回状态观察端与写入端。
///
/// 任务只持有传输的 `Arc` 与信令客户端；媒体传输的生命周期仍由调用方（`AcceptedSession`）
/// 决定。它自行订阅传输事件，不抢走调用方的事件流。
///
/// 返回的 [`watch::Sender`] 让别的会话期任务（例如收到 `Abort` 的 ICE 管道）也能把状态
/// 直接置为 [`IceRestartState::Closed`]，从而让 bin 的会话循环按「ICE restart 放弃」结束
/// 会话。传输关闭本身不产生可用的事件，所以这条通道是 Abort 结束会话的路径。
pub(crate) fn spawn(
    transport: &Arc<dyn Transport>,
    client: Arc<SignalingClient>,
    identity: DeviceIdentity,
    session_id: String,
    policy: IceRestartPolicy,
    message_ids: Arc<AtomicU64>,
) -> (
    JoinHandle<()>,
    watch::Receiver<IceRestartState>,
    watch::Sender<IceRestartState>,
) {
    let (state_tx, state_rx) = watch::channel(IceRestartState::Idle);
    // 先订阅再降级：任务只保留 `Weak`，传输析构后事件流关闭、任务自行退出。
    let mut events = transport.events();
    let transport: std::sync::Weak<dyn Transport> = Arc::downgrade(transport);
    // 任务自己的发送端；返回给调用方的那一份用于 Abort 等外部结束路径。
    let task_state = state_tx.clone();
    let task = tokio::spawn(async move {
        let mut tracker = RestartTracker::new(policy);
        loop {
            let now = Instant::now();
            let decision = match tracker.next_deadline() {
                Some(deadline) => {
                    let sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
                    tokio::pin!(sleep);
                    tokio::select! {
                        event = events.recv() => match event {
                            Ok(event) => tracker.observe(&event, now),
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                                tracing::debug!(skipped, "ice restart event receiver lagged");
                                RestartDecision::Wait
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                        },
                        _ = &mut sleep => tracker.tick(Instant::now()),
                    }
                }
                None => match events.recv().await {
                    Ok(event) => tracker.observe(&event, now),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::debug!(skipped, "ice restart event receiver lagged");
                        RestartDecision::Wait
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
            };

            match decision {
                RestartDecision::Wait => {
                    if tracker.restarts() > 0
                        && !tracker.is_restarting()
                        && *task_state.borrow() != IceRestartState::Restarted
                    {
                        task_state.send_replace(IceRestartState::Restarted);
                    }
                }
                RestartDecision::Restart => {
                    task_state.send_replace(IceRestartState::Restarting);
                    tracing::info!(
                        %session_id,
                        "media transport stayed disconnected; starting an ICE restart"
                    );
                    match restart_once(&transport, &client, &identity, &session_id, &message_ids)
                        .await
                    {
                        Ok(()) => {
                            tracing::info!(%session_id, "sent a re-signed ICE restart offer");
                        }
                        Err(reason) => {
                            tracing::warn!(
                                %session_id,
                                reason,
                                "ICE restart failed; closing the session"
                            );
                            task_state.send_replace(IceRestartState::Closed(reason.to_owned()));
                            if let Some(transport) = transport.upgrade()
                                && let Err(error) = transport.close().await
                            {
                                tracing::debug!(%error, "closing after a failed ICE restart failed");
                            }
                            return;
                        }
                    }
                }
                RestartDecision::Close(reason) => {
                    tracing::warn!(%session_id, reason, "closing the session after the ICE restart policy gave up");
                    task_state.send_replace(IceRestartState::Closed(reason.to_owned()));
                    if let Some(transport) = transport.upgrade()
                        && let Err(error) = transport.close().await
                    {
                        tracing::debug!(%error, "closing after an ICE restart give-up failed");
                    }
                    return;
                }
            }
        }
    });
    (task, state_rx, state_tx)
}

/// 一次重启：生成新 offer、重新签名、经信令发出。
async fn restart_once(
    transport: &std::sync::Weak<dyn Transport>,
    client: &Arc<SignalingClient>,
    identity: &DeviceIdentity,
    session_id: &str,
    message_ids: &Arc<AtomicU64>,
) -> Result<(), &'static str> {
    let transport = transport
        .upgrade()
        .ok_or("the media transport was dropped before the ICE restart")?;
    let sdp = transport
        .ice_restart()
        .await
        .map_err(|_| "the transport could not create an ICE restart offer")?;
    // T6 的约束同样适用：restart offer 也必须带签名属性，控端只接受可校验的 offer。
    let signed = crate::fingerprint::sign_offer(identity, session_id, &sdp)
        .map_err(|_| "the ICE restart offer could not be signed")?;
    let envelope = Envelope::new(
        Body::SessionDescription(SessionDescription {
            session_id: session_id.to_owned(),
            sdp_type: SdpType::Offer as i32,
            sdp: signed,
        }),
        message_ids.fetch_add(1, Ordering::Relaxed),
    );
    client
        .send(envelope)
        .map_err(|_| "the ICE restart offer could not be queued")
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use reachly_transport::TransportEvent;

    use super::{IceRestartPolicy, RestartDecision, RestartTracker};

    fn policy() -> IceRestartPolicy {
        IceRestartPolicy {
            disconnect_grace: Duration::from_secs(5),
            min_interval: Duration::from_secs(30),
            give_up: Duration::from_secs(60),
            answer_timeout: Duration::from_secs(10),
        }
    }

    /// 构造出来的时间点：`Instant::now() + offset` 是可比较的合法时刻，测试不真的等待。
    fn at(base: Instant, seconds: u64) -> Instant {
        base + Duration::from_secs(seconds)
    }

    #[test]
    fn a_short_disconnect_is_tolerated_and_a_long_one_restarts() {
        let base = Instant::now();
        let mut tracker = RestartTracker::new(policy());
        assert_eq!(
            tracker.observe(&TransportEvent::Disconnected, at(base, 0)),
            RestartDecision::Wait
        );
        assert_eq!(
            tracker.tick(at(base, 4)),
            RestartDecision::Wait,
            "below the 5 s grace the link may still recover on its own"
        );
        assert_eq!(
            tracker.next_deadline(),
            Some(at(base, 5)),
            "the deadline is the grace boundary"
        );
        assert_eq!(tracker.tick(at(base, 5)), RestartDecision::Restart);
        assert_eq!(tracker.restarts(), 1);
        assert!(tracker.is_restarting());

        // A recovered link is healthy again and leaves the restart counter alone.
        assert_eq!(
            tracker.observe(&TransportEvent::Connected, at(base, 6)),
            RestartDecision::Wait
        );
        assert!(!tracker.is_restarting());
        assert_eq!(tracker.restarts(), 1);
    }

    #[test]
    fn a_transport_that_recovers_before_the_grace_never_restarts() {
        let base = Instant::now();
        let mut tracker = RestartTracker::new(policy());
        tracker.observe(&TransportEvent::Disconnected, at(base, 0));
        tracker.observe(&TransportEvent::Connected, at(base, 2));
        assert_eq!(tracker.next_deadline(), None);
        assert_eq!(tracker.tick(at(base, 100)), RestartDecision::Wait);
        assert_eq!(tracker.restarts(), 0);
    }

    #[test]
    fn a_second_disconnect_within_sixty_seconds_closes_the_session() {
        let base = Instant::now();
        let mut tracker = RestartTracker::new(policy());
        tracker.observe(&TransportEvent::Disconnected, at(base, 0));
        assert_eq!(tracker.tick(at(base, 5)), RestartDecision::Restart);
        tracker.observe(&TransportEvent::Connected, at(base, 6));

        match tracker.observe(&TransportEvent::Disconnected, at(base, 40)) {
            RestartDecision::Close(reason) => {
                assert!(
                    reason.contains("60 s"),
                    "the reason names the window: {reason}"
                );
            }
            other => panic!("expected Close within the 60 s window, got {other:?}"),
        }
    }

    #[test]
    fn a_disconnect_after_the_window_is_a_new_fault_and_may_restart_again() {
        let base = Instant::now();
        let mut tracker = RestartTracker::new(policy());
        tracker.observe(&TransportEvent::Disconnected, at(base, 0));
        tracker.tick(at(base, 5));
        tracker.observe(&TransportEvent::Connected, at(base, 6));

        // The first restart happened at t=5 s; t=66 s is 61 s later, outside give_up, so a
        // fresh fault rather than the second-disconnect close.
        assert_eq!(
            tracker.observe(&TransportEvent::Disconnected, at(base, 66)),
            RestartDecision::Wait
        );
        assert_eq!(
            tracker.tick(at(base, 71)),
            RestartDecision::Restart,
            "a new fault gets its own grace and is allowed to restart"
        );
        assert_eq!(tracker.restarts(), 2);
    }

    #[test]
    fn the_minimum_interval_between_restarts_is_enforced() {
        // give_up < min_interval isolates the rate limit from the second-disconnect rule.
        let policy = IceRestartPolicy {
            give_up: Duration::from_secs(5),
            min_interval: Duration::from_secs(30),
            ..policy()
        };
        let base = Instant::now();
        let mut tracker = RestartTracker::new(policy);
        tracker.observe(&TransportEvent::Disconnected, at(base, 0));
        tracker.tick(at(base, 5));
        tracker.observe(&TransportEvent::Connected, at(base, 6));

        tracker.observe(&TransportEvent::Disconnected, at(base, 15));
        assert_eq!(
            tracker.tick(at(base, 20)),
            RestartDecision::Wait,
            "the 30 s interval from the first restart has not elapsed"
        );
        assert_eq!(
            tracker.next_deadline(),
            Some(at(base, 35)),
            "the deadline is the interval boundary (5 s grace ends earlier)"
        );
        assert_eq!(tracker.tick(at(base, 35)), RestartDecision::Restart);
    }

    #[test]
    fn an_unanswered_restart_times_out_instead_of_hanging() {
        let base = Instant::now();
        let mut tracker = RestartTracker::new(policy());
        tracker.observe(&TransportEvent::Disconnected, at(base, 0));
        tracker.tick(at(base, 5));
        assert_eq!(
            tracker.next_deadline(),
            Some(at(base, 15)),
            "the restart offer waits 10 s for an answer"
        );
        assert_eq!(tracker.tick(at(base, 14)), RestartDecision::Wait);
        assert_eq!(
            tracker.tick(at(base, 15)),
            RestartDecision::Close("no answer to the ICE restart offer")
        );
    }

    #[test]
    fn a_failed_transport_closes_immediately() {
        let base = Instant::now();
        let mut tracker = RestartTracker::new(policy());
        assert!(matches!(
            tracker.observe(&TransportEvent::Failed("ice failed".to_owned()), base),
            RestartDecision::Close(_)
        ));
    }

    #[test]
    fn repeated_disconnect_events_do_not_extend_the_grace() {
        let base = Instant::now();
        let mut tracker = RestartTracker::new(policy());
        tracker.observe(&TransportEvent::Disconnected, at(base, 0));
        tracker.observe(&TransportEvent::Disconnected, at(base, 4));
        assert_eq!(
            tracker.tick(at(base, 5)),
            RestartDecision::Restart,
            "the grace is measured from the first Disconnected, not refreshed"
        );
    }
}
