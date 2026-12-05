//! 会话统计：把 `webrtc` 的 stats 报告翻译成上层的发送量、接收量、RTT 与丢包。
//!
//! 数据来源与口径（`webrtc` 0.21 的 `RTCStatsReport`）：
//!
//! - **发送量**：`outbound-rtp` 的 `packetsSent` / `bytesSent`。`bytesSent` 是 RTP
//!   **载荷**字节（不含头部与 padding），见 `rtc::statistics::stats::rtp_stream::sent`。
//! - **接收量**：`inbound-rtp` 的 `packetsReceived` / `bytesReceived`（同样只算载荷）。
//! - **RTT**：优先 `remote-inbound-rtp` 的 `roundTripTime`（秒），来自对端周期性的
//!   RTCP Receiver Report；它没有真实测量时，退回 `remote-outbound-rtp` 的
//!   `roundTripTime`。两边都带 `roundTripTimeMeasurements`，只有 > 0 才是测量值。
//! - **丢包**：优先 `remote-inbound-rtp` 的 `fractionLost`（对端 RR 给我们算的）；
//!   没有 RR 测量时，用本地 `inbound-rtp` 的计数器推导：
//!   `packets_lost / (packets_received + packets_lost)`。
//!
//! 发送方与接收方各只有一半的视角：controller 是 recvonly，报告里没有 outbound 流；
//! agent 没有 inbound 流。所以两个方向的计数都读，缺的一侧是 0 —— 这是「没有」而不是
//! 错误。测量值缺失时给 `None`，绝不用 0.0 占位。
//!
//! 读取本身只是一次快照，正常在微秒级；仍然套一层 1s 超时（T6 以 1 Hz 调用它，不能
//! 让偶发的 driver 停顿把统计行一起拖住）。

use std::time::{Duration, Instant};

use webrtc::peer_connection::{PeerConnection, RTCStatsReport, RTCStatsReportEntry, StatsSelector};

use crate::error::TransportError;

/// 读取一份 stats 快照的等待上限。
///
/// loopback 上实测是微秒级；1s 足够容忍一次调度抖动，又不会让 1 Hz 的统计采样
/// 堆积。超时是 [`TransportError::Timeout`]，调用方可以跳过这一次采样。
const STATS_TIMEOUT: Duration = Duration::from_secs(1);

/// 一次会话统计快照。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TransportStats {
    /// 最近一次真实 RTCP 测量给出的往返时延（毫秒）。
    ///
    /// 优先本端 outbound 流对应的 remote-inbound 测量，其次 remote-outbound。
    /// 还没有任何测量时为 `None`。
    pub rtt_ms: Option<f64>,

    /// 最近一次真实测量给出的丢包比例（0.0..=1.0）。
    ///
    /// 优先对端 RR 给的 `fractionLost`；否则由本地 inbound 计数器推导。没有可用测量
    /// 时为 `None`。
    pub fraction_lost: Option<f64>,

    /// 本端发出的 RTP 包总数（所有 outbound 流之和）。
    pub packets_sent: u64,

    /// 本端发出的 RTP 载荷字节总数（所有 outbound 流之和，不含头部）。
    pub bytes_sent: u64,

    /// 本端收到的 RTP 包总数（所有 inbound 流之和）。
    pub packets_received: u64,

    /// 本端收到的 RTP 载荷字节总数（所有 inbound 流之和，不含头部）。
    pub bytes_received: u64,
}

/// 读一份 stats 快照；报告为空或字段缺失都不算错误。
pub(crate) async fn read(
    connection: &dyn PeerConnection,
) -> Result<TransportStats, TransportError> {
    let report = tokio::time::timeout(
        STATS_TIMEOUT,
        connection.get_stats(Instant::now(), StatsSelector::None),
    )
    .await
    .map_err(|_| TransportError::Timeout("WebRTC statistics"))?;
    Ok(from_report(&report))
}

/// 报告里的双向数据汇总成 [`TransportStats`]。
///
/// 分三遍走报告，让「优先」关系与报告里条目的插入顺序无关：
/// 1. `remote-inbound-rtp`：对端 RR 的 RTT / 丢包（最可信）；
/// 2. `inbound-rtp`：本地接收计数，以及没有 RR 丢包时的推导值；
/// 3. `outbound-rtp` 的发送计数，以及 `remote-outbound-rtp` 的 RTT 兜底。
fn from_report(report: &RTCStatsReport) -> TransportStats {
    let mut accumulator = StatsAccumulator::default();

    for entry in report.iter() {
        if let RTCStatsReportEntry::RemoteInboundRtp(remote) = entry {
            accumulator.set_rtt(remote.round_trip_time, remote.round_trip_time_measurements);
            if remote.round_trip_time_measurements > 0 {
                accumulator.set_loss(remote.fraction_lost);
            }
        }
    }

    for entry in report.iter() {
        if let RTCStatsReportEntry::InboundRtp(inbound) = entry {
            let received = &inbound.received_rtp_stream_stats;
            accumulator.observe_inbound(received.packets_received, inbound.bytes_received);
            if let Some(fraction) =
                inbound_fraction_lost(received.packets_received, received.packets_lost)
            {
                accumulator.set_loss(fraction);
            }
        }
    }

    for entry in report.iter() {
        match entry {
            RTCStatsReportEntry::OutboundRtp(outbound) => accumulator.observe_outbound(
                outbound.sent_rtp_stream_stats.packets_sent,
                outbound.sent_rtp_stream_stats.bytes_sent,
            ),
            RTCStatsReportEntry::RemoteOutboundRtp(remote) => {
                accumulator.set_rtt(remote.round_trip_time, remote.round_trip_time_measurements)
            }
            _ => {}
        }
    }

    accumulator.finish()
}

/// 本地接收侧推导的丢包比例。
///
/// `inbound-rtp` 没有 `fractionLost` 字段，但有 RR 生成时写入的累计 `packets_lost`
/// 与 `packets_received`。没有收到过包时没有可信的分母，返回 `None`；`packets_lost`
/// 为负（重复包多于丢包）时按 0 处理。
fn inbound_fraction_lost(packets_received: u64, packets_lost: i64) -> Option<f64> {
    if packets_received == 0 {
        return None;
    }
    let lost = packets_lost.max(0) as u64;
    let total = packets_received.saturating_add(lost);
    if total == 0 {
        return None;
    }
    Some(lost as f64 / total as f64)
}

/// 纯聚合步骤：与报告类型解耦，便于单测。
///
/// `set_rtt` / `set_loss` 都是「先到先得」：调用方按优先级顺序喂数据，后到的低优先级
/// 值不会覆盖已记录的真实测量。
#[derive(Debug, Default)]
struct StatsAccumulator {
    packets_sent: u64,
    bytes_sent: u64,
    packets_received: u64,
    bytes_received: u64,
    rtt_seconds: Option<f64>,
    fraction_lost: Option<f64>,
}

impl StatsAccumulator {
    /// 累加一条 outbound 流；溢出时饱和而不是回绕。
    fn observe_outbound(&mut self, packets: u64, bytes: u64) {
        self.packets_sent = self.packets_sent.saturating_add(packets);
        self.bytes_sent = self.bytes_sent.saturating_add(bytes);
    }

    /// 累加一条 inbound 流；溢出时饱和而不是回绕。
    fn observe_inbound(&mut self, packets: u64, bytes: u64) {
        self.packets_received = self.packets_received.saturating_add(packets);
        self.bytes_received = self.bytes_received.saturating_add(bytes);
    }

    /// 记录一次 RTT 测量；`measurements == 0` 是占位值，不是测量。
    ///
    /// 调用方先喂最高优先级的来源（remote-inbound），再喂兜底来源
    /// （remote-outbound），因此「先到先得」实现的就是优先级。
    fn set_rtt(&mut self, seconds: f64, measurements: u64) {
        if measurements == 0 || self.rtt_seconds.is_some() {
            return;
        }
        if seconds.is_finite() && seconds >= 0.0 {
            self.rtt_seconds = Some(seconds);
        }
    }

    /// 记录一次丢包比例；只接受有限且落在 0..=1 的值。
    fn set_loss(&mut self, fraction: f64) {
        if self.fraction_lost.is_some() {
            return;
        }
        if fraction.is_finite() && (0.0..=1.0).contains(&fraction) {
            self.fraction_lost = Some(fraction);
        }
    }

    /// 收尾成对外快照。
    fn finish(self) -> TransportStats {
        TransportStats {
            rtt_ms: self.rtt_seconds.map(|seconds| seconds * 1000.0),
            fraction_lost: self.fraction_lost,
            packets_sent: self.packets_sent,
            bytes_sent: self.bytes_sent,
            packets_received: self.packets_received,
            bytes_received: self.bytes_received,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{StatsAccumulator, TransportStats, inbound_fraction_lost};

    /// 报告里什么都没有时，结果是「零发送/零接收 + 两个未知」，而不是编造的数字。
    #[test]
    fn an_empty_snapshot_reports_zero_counters_and_unknown_measurements() {
        let stats = TransportStats::default();
        assert_eq!(stats.packets_sent, 0);
        assert_eq!(stats.bytes_sent, 0);
        assert_eq!(stats.packets_received, 0);
        assert_eq!(stats.bytes_received, 0);
        assert_eq!(stats.rtt_ms, None);
        assert_eq!(stats.fraction_lost, None);
    }

    #[test]
    fn placeholder_rtt_is_not_a_measurement() {
        let mut accumulator = StatsAccumulator::default();
        accumulator.set_rtt(0.0, 0);
        assert_eq!(
            accumulator.finish().rtt_ms,
            None,
            "measurements == 0 means rtc filled in a placeholder"
        );
    }

    #[test]
    fn a_real_rtt_is_reported_in_milliseconds() {
        let mut accumulator = StatsAccumulator::default();
        accumulator.set_rtt(0.035, 3);
        let rtt_ms = accumulator
            .finish()
            .rtt_ms
            .expect("a measured RTT is reported");
        assert!(
            (rtt_ms - 35.0).abs() < 1e-9,
            "seconds are converted to milliseconds ({rtt_ms})"
        );
    }

    #[test]
    fn the_first_real_rtt_wins_over_a_later_fallback() {
        let mut accumulator = StatsAccumulator::default();
        accumulator.set_rtt(0.0, 0); // placeholder from the preferred source
        accumulator.set_rtt(0.050, 7); // fallback source with a real measurement
        assert_eq!(accumulator.finish().rtt_ms, Some(50.0));

        let mut preferred = StatsAccumulator::default();
        preferred.set_rtt(0.020, 2); // preferred source
        preferred.set_rtt(0.080, 9); // fallback must not replace it
        assert_eq!(preferred.finish().rtt_ms, Some(20.0));
    }

    #[test]
    fn invalid_measurements_are_ignored() {
        let mut accumulator = StatsAccumulator::default();
        accumulator.set_rtt(f64::NAN, 1);
        accumulator.set_rtt(-0.5, 1);
        accumulator.set_loss(f64::INFINITY);
        accumulator.set_loss(1.5);
        let stats = accumulator.finish();
        assert_eq!(stats.rtt_ms, None);
        assert_eq!(stats.fraction_lost, None);
    }

    #[test]
    fn both_directions_are_summed_across_streams() {
        let mut accumulator = StatsAccumulator::default();
        accumulator.observe_outbound(10, 1_000);
        accumulator.observe_outbound(5, 500);
        accumulator.observe_inbound(7, 700);
        accumulator.observe_inbound(3, 300);
        let stats = accumulator.finish();
        assert_eq!(stats.packets_sent, 15);
        assert_eq!(stats.bytes_sent, 1_500);
        assert_eq!(stats.packets_received, 10);
        assert_eq!(stats.bytes_received, 1_000);
    }

    #[test]
    fn counters_saturate_instead_of_wrapping() {
        let mut accumulator = StatsAccumulator::default();
        accumulator.observe_outbound(u64::MAX, u64::MAX);
        accumulator.observe_outbound(1, 1);
        accumulator.observe_inbound(u64::MAX, u64::MAX);
        accumulator.observe_inbound(1, 1);
        let stats = accumulator.finish();
        assert_eq!(stats.packets_sent, u64::MAX);
        assert_eq!(stats.bytes_sent, u64::MAX);
        assert_eq!(stats.packets_received, u64::MAX);
        assert_eq!(stats.bytes_received, u64::MAX);
    }

    #[test]
    fn the_remote_reports_loss_fraction_wins_over_the_local_derivation() {
        let mut accumulator = StatsAccumulator::default();
        accumulator.set_loss(0.25); // remote-inbound RR
        accumulator.set_loss(0.0); // inbound derived, lower priority
        assert_eq!(accumulator.finish().fraction_lost, Some(0.25));
    }

    #[test]
    fn the_inbound_side_derives_its_loss_fraction() {
        assert_eq!(inbound_fraction_lost(0, 0), None);
        assert_eq!(inbound_fraction_lost(100, 0), Some(0.0));
        assert_eq!(inbound_fraction_lost(75, 25), Some(0.25));
        assert_eq!(
            inbound_fraction_lost(100, -5),
            Some(0.0),
            "duplicates must not produce negative loss"
        );
        assert_eq!(
            inbound_fraction_lost(u64::MAX, 1),
            Some(1.0 / u64::MAX as f64),
            "the denominator saturates instead of overflowing"
        );
    }
}
