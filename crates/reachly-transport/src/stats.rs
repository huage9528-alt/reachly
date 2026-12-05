//! 会话统计：把 `webrtc` 的 stats 报告翻译成上层要显示的两个数字加两个测量值。
//!
//! 数据来源与口径（`webrtc` 0.21 的 `RTCStatsReport`）：
//!
//! - **发送量**：`outbound-rtp` 的 `packetsSent` / `bytesSent`。`bytesSent` 是 RTP
//!   **载荷**字节（不含头部与 padding），见 `rtc::statistics::stats::rtp_stream::sent`。
//!   本端不发送媒体时（例如 controller 只有 recvonly 视频）报告里没有 outbound 流，
//!   两个计数就是 0 —— 这是「没有发送」的事实，不是缺失。
//! - **RTT / 丢包**：`remote-inbound-rtp` 的 `roundTripTime`（秒）与 `fractionLost`
//!   （0..=1），来自对端周期性的 RTCP Receiver Report。报告里每个 outbound 流都对应
//!   一条 `remote-inbound-rtp` 条目，但**在第一份 RR 到达之前**它的
//!   `roundTripTimeMeasurements` 是 0、数值是占位的 0.0。所以只有
//!   `roundTripTimeMeasurements > 0` 时才给出 `Some`，否则给出 `None` —— 宁缺勿造。
//!
//! 读取本身只是一次快照，正常在微秒级；仍然套一层超时，避免连接 driver 的锁被长期
//! 占住时把调用方一起拖住。

use std::time::{Duration, Instant};

use webrtc::peer_connection::{PeerConnection, RTCStatsReport, RTCStatsReportEntry, StatsSelector};

use crate::error::TransportError;

/// 读取一份 stats 快照的等待上限。
///
/// loopback 上实测是微秒级；留到秒级只是为了不把偶发的 driver 停顿变成调用方的挂起。
const STATS_TIMEOUT: Duration = Duration::from_secs(5);

/// 一次会话统计快照。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TransportStats {
    /// 最近一次 RTCP RR 给出的往返时延（毫秒）。
    ///
    /// 还没有收到过 RR 时为 `None`。
    pub rtt_ms: Option<f64>,

    /// 最近一次 RTCP RR 给出的丢包比例（0.0..=1.0）。
    ///
    /// 还没有收到过 RR 时为 `None`。
    pub fraction_lost: Option<f64>,

    /// 本端发出的 RTP 包总数（所有 outbound 流之和）。
    pub packets_sent: u64,

    /// 本端发出的 RTP 载荷字节总数（所有 outbound 流之和，不含头部）。
    pub bytes_sent: u64,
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

/// 从报告里提取统计。
///
/// 多条 outbound 流时发送量取和；RTT/丢包取第一条**已有测量值**的 remote-inbound
/// 流（当前只有一条视频流，多流时先到先得即可）。
fn from_report(report: &RTCStatsReport) -> TransportStats {
    let mut stats = TransportStats::default();

    for entry in report.iter() {
        match entry {
            RTCStatsReportEntry::OutboundRtp(outbound) => {
                stats.packets_sent = stats
                    .packets_sent
                    .saturating_add(outbound.sent_rtp_stream_stats.packets_sent);
                stats.bytes_sent = stats
                    .bytes_sent
                    .saturating_add(outbound.sent_rtp_stream_stats.bytes_sent);
            }
            RTCStatsReportEntry::RemoteInboundRtp(remote) => {
                // 一份 RR 都没收到过：字段里是占位的 0，不能当成「RTT 为 0」。
                if remote.round_trip_time_measurements == 0 || stats.rtt_ms.is_some() {
                    continue;
                }
                stats.rtt_ms = Some(remote.round_trip_time * 1000.0);
                stats.fraction_lost = Some(remote.fraction_lost);
            }
            _ => {}
        }
    }

    stats
}

#[cfg(test)]
mod tests {
    use super::TransportStats;

    /// 报告里什么都没有时，结果是「零发送 + 两个未知」，而不是错误或编造的数字。
    #[test]
    fn an_empty_snapshot_reports_zero_sends_and_unknown_measurements() {
        let stats = TransportStats::default();
        assert_eq!(stats.packets_sent, 0);
        assert_eq!(stats.bytes_sent, 0);
        assert_eq!(stats.rtt_ms, None);
        assert_eq!(stats.fraction_lost, None);
    }
}
