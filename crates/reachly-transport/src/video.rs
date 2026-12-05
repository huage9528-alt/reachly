//! H.264 access unit 的发送与接收。
//!
//! - **发送**：把一帧 Annex-B 字节交给 `TrackLocalStaticSample`，由它负责打 RTP 包。
//!   payload type 必须用协商值 —— 用注册值写出去 `webrtc` 只打一条 error 日志、
//!   不返回错误，帧静默消失，所以首次发送前先读一次 sender 参数并缓存。
//! - **接收**：一个 task 持续 `track.poll()`，每个包交给 [`AuAssembler`]；组装好的
//!   AU 用 `watch` 覆盖写。消费者永远只看到最新一帧，绝不排队。收包循环同时有一个
//!   10 ms 定时器：缺口/半帧到期时由它驱动 [`AuAssembler::poll`]，不依赖下一个包到达，
//!   所以流停止时待处理 AU 仍会被结算，不会把画面永久卡在最后一帧。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use rtc::media::Sample;
use tokio::sync::{OnceCell, watch};
use tokio::task::JoinHandle;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::rtp_transceiver::RtpSender;

use crate::au::{AccessUnit, AuAssembler};
use crate::error::TransportError;

/// 单次 `write_sample` / `get_parameters` 的等待上限。
///
/// loopback 上实测是微秒级；留到秒级是为了容忍一次拥塞，而不是拿来等待。
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// 接收循环结算缺口/半帧的周期。
///
/// 10 ms 只是「检查得够勤」：真正的到期条件仍是 [`crate::au::REORDER_WINDOW`]，这个定时器
/// 只保证流没有新包时也有东西推动 [`AuAssembler::poll`]。60 fps 下每帧约 3 个 tick，
/// 一次 poll 是几次整数比较，开销可以忽略。
const ASSEMBLY_TICK: Duration = Duration::from_millis(10);

/// 受控端的 H.264 视频轨发送句柄。
///
/// 只暴露方法，不把 webrtc 的具体类型泄漏给上层。payload type 在第一次发送时从
/// 协商结果里读一次并缓存，后续发送没有额外的异步开销。
pub struct VideoSender {
    rtp_sender: Arc<dyn RtpSender>,
    track: Arc<TrackLocalStaticSample>,
    ssrc: u32,
    payload_type: OnceCell<u8>,
}

impl VideoSender {
    /// 由 [`crate::WebrtcTransport::offerer`] 构造；外部不需要自己造。
    pub(crate) fn new(
        rtp_sender: Arc<dyn RtpSender>,
        track: Arc<TrackLocalStaticSample>,
        ssrc: u32,
    ) -> Self {
        Self {
            rtp_sender,
            track,
            ssrc,
            payload_type: OnceCell::new(),
        }
    }

    /// 协商后的 H.264 payload type（缓存一次）。
    pub async fn negotiated_payload_type(&self) -> Result<u8, TransportError> {
        if let Some(payload_type) = self.payload_type.get() {
            return Ok(*payload_type);
        }

        let parameters = tokio::time::timeout(IO_TIMEOUT, self.rtp_sender.get_parameters())
            .await
            .map_err(|_| TransportError::Timeout("RTP sender parameters"))?
            .map_err(|error| TransportError::Send(format!("get_parameters: {error}")))?;
        let codec = parameters.rtp_parameters.codecs.first().ok_or_else(|| {
            TransportError::Send("the H.264 sender has no negotiated codec".to_owned())
        })?;
        let payload_type = codec.payload_type;
        // 并发调用时另一个任务可能先写进去；两边读到的一定是同一个协商结果。
        let _ = self.payload_type.set(payload_type);
        Ok(payload_type)
    }

    /// 发送一个 Annex-B access unit。
    ///
    /// `duration` 是这一帧占用的媒体时间，决定下一个 RTP 时间戳的步长（30 fps
    /// 对应 33 ms）。把采集到的时间传进来，不要传「本次调用的耗时」。
    pub async fn send_access_unit(
        &self,
        access_unit: &[u8],
        duration: Duration,
    ) -> Result<(), TransportError> {
        if access_unit.is_empty() {
            return Err(TransportError::Send(
                "refusing to send an empty access unit".to_owned(),
            ));
        }

        let payload_type = self.negotiated_payload_type().await?;
        let sample = Sample {
            data: access_unit.to_vec().into(),
            duration,
            ..Sample::new(Instant::now())
        };

        tokio::time::timeout(
            IO_TIMEOUT,
            self.track
                .write_sample(self.ssrc, payload_type, &sample, &[]),
        )
        .await
        .map_err(|_| TransportError::Timeout("writing an H.264 access unit"))?
        .map_err(|error| TransportError::Send(format!("write_sample: {error}")))
    }
}

/// 接收侧计数器。热路径只做原子加，不刷日志。
#[derive(Debug, Default)]
struct ReceiveCounters {
    /// 组装成功并写入槽位的 AU 数。
    published: AtomicU64,
    /// 写入时槽位里还有一帧没人消费，被覆盖掉的 AU 数。
    overwritten: AtomicU64,
    /// 组装失败而丢弃的 AU 数（缺包、乱序、marker 前时间戳推进）。
    incomplete: AtomicU64,
}

/// 单槽发布器：写入永远覆盖旧值，绝不排队。
struct LatestSlot {
    sender: watch::Sender<Option<Arc<AccessUnit>>>,
    counters: Arc<ReceiveCounters>,
}

impl LatestSlot {
    /// 用新的一帧覆盖槽位。
    fn publish(&self, unit: AccessUnit) {
        self.counters.published.fetch_add(1, Ordering::Relaxed);

        // 槽位里上一帧还在，而且没有任何人持有它的引用 ⇒ 它永远不会被消费了。
        // 消费者 `recv` 返回的是 `Arc` 克隆，所以「有人持有」= 强引用计数 > 1；
        // 这里只统计真正丢掉的帧，正常消费的一帧不算。
        let unconsumed = self
            .sender
            .borrow()
            .as_ref()
            .is_some_and(|previous| Arc::strong_count(previous) == 1);
        if unconsumed {
            self.counters.overwritten.fetch_add(1, Ordering::Relaxed);
        }

        self.sender.send_replace(Some(Arc::new(unit)));
    }

    /// 清空槽位：消费者会从 `recv` 得到 `None`，知道流已经结束。
    fn clear(&self) {
        self.sender.send_replace(None);
    }
}

/// 远端视频的接收端。
///
/// 由 [`crate::WebrtcTransport::start_video_receiver`] 创建；一个 `VideoReceiver`
/// 对应一条远端轨和一个后台收包 task。
pub struct VideoReceiver {
    units: watch::Receiver<Option<Arc<AccessUnit>>>,
    counters: Arc<ReceiveCounters>,
    task: JoinHandle<()>,
    /// 已经交付过流结束信号：之后再 `recv` 一律返回 `None`。
    ended: bool,
}

impl VideoReceiver {
    /// 起一个后台 task 持续读这条远端轨。
    pub(crate) fn start(track: Arc<dyn TrackRemote>) -> Self {
        let (sender, units) = watch::channel(None);
        let counters = Arc::new(ReceiveCounters::default());
        let slot = LatestSlot {
            sender,
            counters: Arc::clone(&counters),
        };
        let task = tokio::spawn(receive_loop(track, slot));
        Self {
            units,
            counters,
            task,
            ended: false,
        }
    }

    /// 等下一帧，返回**最新**的一帧。
    ///
    /// 中间被覆盖的帧不会补发（这正是 remote desktop 要的：慢一帧就该丢，而不是
    /// 排队让画面越来越滞后）。远端轨结束或传输关闭后返回 `None`，之后再调用也
    /// 一直返回 `None`。
    ///
    /// 这个 await 不设上限：它等的是「下一帧」，天然可能等到会话结束。
    pub async fn recv(&mut self) -> Option<Arc<AccessUnit>> {
        if self.ended {
            return None;
        }
        match self.units.changed().await {
            // 新值可能是 `Some`（新的一帧），也可能是 `None`（接收任务收尾）。
            Ok(()) => {
                let next = self.units.borrow_and_update().clone();
                if next.is_none() {
                    self.ended = true;
                }
                next
            }
            // 发送端先没了（例如接收任务 panic）：交出槽位里最后一帧，然后收尾。
            Err(_) => {
                self.ended = true;
                self.units.borrow_and_update().clone()
            }
        }
    }

    /// 已组装并发布的 AU 总数。
    pub fn published_units(&self) -> u64 {
        self.counters.published.load(Ordering::Relaxed)
    }

    /// 写入时上一帧还没被消费、被直接覆盖掉的 AU 数。
    pub fn overwritten_units(&self) -> u64 {
        self.counters.overwritten.load(Ordering::Relaxed)
    }

    /// 组装失败而丢弃的 AU 数。
    pub fn incomplete_units(&self) -> u64 {
        self.counters.incomplete.load(Ordering::Relaxed)
    }
}

impl Drop for VideoReceiver {
    fn drop(&mut self) {
        // 消费者走了就没必要继续收：后台 task 一直占着 track 的事件队列。
        self.task.abort();
    }
}

/// 接收循环只需要「读下一个轨事件」这一个操作。
///
/// 抽出这个 trait 是为了让定时结算逻辑能用假事件源测试，不必构造真实的 PeerConnection；
/// 生产路径由 `Arc<dyn TrackRemote>` 实现。
#[async_trait]
trait EventSource: Send + Sync {
    async fn next_event(&self) -> Option<TrackRemoteEvent>;
}

#[async_trait]
impl EventSource for Arc<dyn TrackRemote> {
    async fn next_event(&self) -> Option<TrackRemoteEvent> {
        self.poll().await
    }
}

/// 接收循环：poll 远端轨 → 组 AU → 覆盖写槽位，另用 10 ms 定时器结算到期缺口。
async fn receive_loop(source: impl EventSource, slot: LatestSlot) {
    let mut assembler = AuAssembler::new();
    let mut counted_incomplete = 0;
    let mut ticker = tokio::time::interval(ASSEMBLY_TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // `interval` 的第一次 tick 立即完成；先吃掉它，避免循环一开始空转一次。
    ticker.tick().await;

    loop {
        let ended = tokio::select! {
            event = source.next_event() => match event {
                Some(TrackRemoteEvent::OnRtpPacket(packet)) => {
                    assembler.push(packet, &mut |data| {
                        slot.publish(AccessUnit {
                            data,
                            received_at: Instant::now(),
                        });
                    });
                    false
                }
                // 轨结束：收尾，让等着的消费者立刻看到 `None`。
                Some(TrackRemoteEvent::OnEnded) | None => true,
                Some(_) => false,
            },
            _ = ticker.tick() => {
                assembler.poll(tokio::time::Instant::now(), &mut |data| {
                    slot.publish(AccessUnit {
                        data,
                        received_at: Instant::now(),
                    });
                });
                false
            }
        };

        // 到期丢弃与载荷非法都可能让计数增长；每轮唤醒后同步一次（热路径只做原子加）。
        let dropped = assembler.dropped();
        if dropped > counted_incomplete {
            slot.counters
                .incomplete
                .fetch_add(dropped - counted_incomplete, Ordering::Relaxed);
            counted_incomplete = dropped;
        }
        if ended {
            break;
        }
    }

    slot.clear();
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use rtc::rtp::{Header, Packet};

    use super::*;
    use crate::au::REORDER_WINDOW;

    fn unit(data: &[u8]) -> AccessUnit {
        AccessUnit {
            data: data.to_vec(),
            received_at: Instant::now(),
        }
    }

    /// 事件源假实现：按队列吐包，队列空了就永远挂起（模拟一条静默的远端轨）。
    ///
    /// 接收循环只依赖 [`EventSource`]，所以定时结算能用虚拟时间测试，不需要真的网络。
    #[derive(Default)]
    struct FakeEvents {
        queue: Mutex<VecDeque<TrackRemoteEvent>>,
        wake: tokio::sync::Notify,
    }

    impl FakeEvents {
        fn with(events: Vec<TrackRemoteEvent>) -> Self {
            Self {
                queue: Mutex::new(events.into()),
                wake: tokio::sync::Notify::new(),
            }
        }
    }

    #[async_trait]
    impl EventSource for FakeEvents {
        async fn next_event(&self) -> Option<TrackRemoteEvent> {
            loop {
                {
                    let mut queue = self
                        .queue
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(event) = queue.pop_front() {
                        return Some(event);
                    }
                }
                self.wake.notified().await;
            }
        }
    }

    const PAYLOAD_TYPE: u8 = 102;

    fn packet(timestamp: u32, sequence: u16, marker: bool, payload: Vec<u8>) -> Packet {
        Packet {
            header: Header {
                version: 2,
                marker,
                payload_type: PAYLOAD_TYPE,
                sequence_number: sequence,
                timestamp,
                ssrc: 0x5EED_0A01,
                ..Header::default()
            },
            payload: payload.into(),
        }
    }

    fn slot() -> (
        LatestSlot,
        watch::Receiver<Option<Arc<AccessUnit>>>,
        Arc<ReceiveCounters>,
    ) {
        let (sender, units) = watch::channel(None);
        let counters = Arc::new(ReceiveCounters::default());
        let slot = LatestSlot {
            sender,
            counters: Arc::clone(&counters),
        };
        (slot, units, counters)
    }

    #[test]
    fn latest_slot_overwrites_and_counts_unconsumed_units() {
        let (sender, mut units) = watch::channel(None);
        let counters = Arc::new(ReceiveCounters::default());
        let slot = LatestSlot {
            sender,
            counters: Arc::clone(&counters),
        };

        slot.publish(unit(b"first"));
        // 没人消费：第二帧直接覆盖第一帧。
        slot.publish(unit(b"second"));
        assert_eq!(counters.overwritten.load(Ordering::Relaxed), 1);

        let newest = units
            .borrow_and_update()
            .clone()
            .expect("a unit is pending");
        assert_eq!(
            newest.data, b"second",
            "the slot must only ever hold the newest unit"
        );

        // 消费者正持有上一帧时覆盖不算丢：那一帧确实被消费了。
        slot.publish(unit(b"third"));
        assert_eq!(counters.overwritten.load(Ordering::Relaxed), 1);
        drop(newest);

        // 引用一放掉，下一帧再来就是真丢了。
        slot.publish(unit(b"fourth"));
        assert_eq!(counters.overwritten.load(Ordering::Relaxed), 2);
        assert_eq!(counters.published.load(Ordering::Relaxed), 4);

        slot.clear();
        assert!(
            units.borrow_and_update().is_none(),
            "clearing the slot is how the consumer learns the stream ended"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_timer_expires_a_gap_when_no_further_packet_arrives() {
        let (slot, mut units, counters) = slot();
        // 分片 30 到了、31 丢失、32（含 marker）乱序到达；此后流彻底静默。
        let source = FakeEvents::with(vec![
            TrackRemoteEvent::OnRtpPacket(packet(1_000, 30, false, vec![0x65, 0x01, 0x02])),
            TrackRemoteEvent::OnRtpPacket(packet(1_000, 32, true, vec![0x65, 0x03])),
        ]);
        let task = tokio::spawn(receive_loop(source, slot));

        // 没有任何新包，只有 10 ms 定时器在跑；窗口到期必须自行结算。
        tokio::time::sleep(ASSEMBLY_TICK + REORDER_WINDOW + Duration::from_millis(20)).await;
        tokio::task::yield_now().await;

        assert_eq!(
            counters.incomplete.load(Ordering::Relaxed),
            1,
            "the gap must be counted without waiting for another packet"
        );
        assert!(
            units.borrow_and_update().is_none(),
            "a half access unit must never be published"
        );
        assert!(
            !task.is_finished(),
            "an idle stream must not stop the receive loop"
        );
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_static_stream_stays_idle_after_the_last_frame() {
        let (slot, mut units, counters) = slot();
        // 一个完整的单包 AU，之后永远没有包：静态画面。
        let source = FakeEvents::with(vec![TrackRemoteEvent::OnRtpPacket(packet(
            1_000,
            1,
            true,
            vec![0x65, 0x11, 0x22],
        ))]);
        let task = tokio::spawn(receive_loop(source, slot));

        tokio::time::sleep(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;

        assert_eq!(counters.published.load(Ordering::Relaxed), 1);
        assert_eq!(
            counters.incomplete.load(Ordering::Relaxed),
            0,
            "no new packets is not a loss"
        );
        assert!(
            units.borrow_and_update().is_some(),
            "the delivered access unit stays in the latest-wins slot"
        );
        assert!(
            !task.is_finished(),
            "a static picture must not stop the receive loop"
        );
        task.abort();
    }
}
