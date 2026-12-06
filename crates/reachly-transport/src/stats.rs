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
//! - **中继**：`transport` 的 `selectedCandidatePairId`（缺失时退回唯一 nominated 的
//!   `candidate-pair`）→ 该 pair 的 `localCandidateId`/`remoteCandidateId`（原始 ICE candidate id）
//!   → 去掉 `RTCLocalIceCandidate_` / `RTCRemoteIceCandidate_` 前缀后匹配
//!   `local-candidate`/`remote-candidate` 条目的 `candidateType`。任一端是 `relay` 即
//!   [`TransportStats::relay`] = `Some(true)`；两端都是已知的非 relay 类型才是 `Some(false)`；
//!   报告没有选中 pair、候选条目缺失或类型为 `unspecified` 时是 `None`（未知，不猜测）。
//!   注意 `webrtc` 0.21 的 `RTCIceCandidatePairStats` 没有 W3C 的 `selected` 字段，只有
//!   `nominated`；`transport` 的 selected id 是同一语义的更直接来源，故优先读它。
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
    /// 最近一次真实测量给出的往返时延（毫秒）。
    ///
    /// 优先本端 outbound 流对应的 remote-inbound 测量，其次 remote-outbound；两者都没有时
    /// （接收侧收不到 RR）退回选中 candidate-pair 的 `currentRoundTripTime`（ICE keepalive，
    /// 链路层口径）。全都没有测量时为 `None`。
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

    /// 媒体是否经过 TURN 中继：选中 candidate pair 的任一端是 `relay` 时为 `Some(true)`。
    ///
    /// 报告没有选中 pair、候选条目缺失或候选类型未知时为 `None`；只有两端都是已知的非 relay
    /// 类型（`host`/`srflx`/`prflx`）才是 `Some(false)`。`None` 与 `Some(false)` 对「是否中继」
    /// 的结论不同，调用方不能把未知当成直连。
    pub relay: Option<bool>,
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

/// 读对端 DTLS 证书的 SHA-256 指纹；握手完成前、或报告里还没有证书时是 `None`。
///
/// `webrtc` 0.21 没有 `get_remote_certificate()`：报告用 `transport` 条目的
/// `remote_certificate_id` 间接指向 `certificate` 条目，指纹在后者上。这里沿用
/// crate 自带 `tests/remote_certificate_fingerprint.rs` 的两步查找。
pub(crate) async fn remote_fingerprint(
    connection: &dyn PeerConnection,
) -> Result<Option<String>, TransportError> {
    let report = tokio::time::timeout(
        STATS_TIMEOUT,
        connection.get_stats(Instant::now(), StatsSelector::None),
    )
    .await
    .map_err(|_| TransportError::Timeout("WebRTC remote DTLS certificate"))?;
    Ok(remote_certificate_fingerprint(&report))
}

/// 从报告里取对端证书指纹：先找 `transport.remote_certificate_id`，再找同 id 的
/// `certificate` 条目。
fn remote_certificate_fingerprint(report: &RTCStatsReport) -> Option<String> {
    let id = report.iter().find_map(|entry| match entry {
        RTCStatsReportEntry::Transport(transport)
            if !transport.remote_certificate_id.is_empty() =>
        {
            Some(transport.remote_certificate_id.as_str())
        }
        _ => None,
    })?;

    report.iter().find_map(|entry| match entry {
        RTCStatsReportEntry::Certificate(certificate)
            if certificate.stats.id == id && !certificate.fingerprint.is_empty() =>
        {
            Some(certificate.fingerprint.clone())
        }
        _ => None,
    })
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

    if let Some((_, _, seconds)) = selected_pair(report) {
        accumulator.set_pair_rtt(seconds);
    }

    let mut stats = accumulator.finish();
    stats.relay = pair_candidate_types(report).relay();
    stats
}

/// The selected candidate pair's candidate types, as far as the report could resolve them.
///
/// `None` means the entry was not present (or carried the `unspecified` placeholder); a missing
/// entry is genuinely unknown, not "not a relay". Fed by [`pair_candidate_types`] and evaluated
/// by [`PairCandidateTypes::relay`], which keeps the relay decision unit-testable without
/// constructing a full webrtc report.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PairCandidateTypes {
    /// `candidateType` of the pair's local candidate, when the report includes it.
    local: Option<String>,
    /// `candidateType` of the pair's remote candidate, when the report includes it.
    remote: Option<String>,
}

impl PairCandidateTypes {
    /// Whether the selected pair is relayed.
    ///
    /// A relay on either side is enough (`Some(true)`). Both sides must be known non-relay types
    /// for `Some(false)`; a missing/unspecified candidate leaves the answer `None` instead of
    /// guessing, because `None` and `Some(false)` mean different things to the caller.
    fn relay(&self) -> Option<bool> {
        let local = candidate_relay(self.local.as_deref());
        let remote = candidate_relay(self.remote.as_deref());
        if local == Some(true) || remote == Some(true) {
            Some(true)
        } else if local == Some(false) && remote == Some(false) {
            Some(false)
        } else {
            None
        }
    }
}

/// Classify one `candidateType` string: `Some(true)` relay, `Some(false)` known direct type.
///
/// The strings are the serialized `RTCIceCandidateType` values; `unspecified` and any unknown
/// value are `None`.
fn candidate_relay(candidate_type: Option<&str>) -> Option<bool> {
    match candidate_type {
        Some("relay") => Some(true),
        Some("host" | "srflx" | "prflx") => Some(false),
        _ => None,
    }
}

/// Prefix the `webrtc` report puts on local candidate entry ids.
///
/// A candidate-pair entry stores the **raw** ICE candidate id (`local.id()`), while the
/// `local-candidate` entry is keyed as `RTCLocalIceCandidate_<id>`. Matching the two requires
/// stripping this prefix; the same applies to [`REMOTE_CANDIDATE_ID_PREFIX`].
const LOCAL_CANDIDATE_ID_PREFIX: &str = "RTCLocalIceCandidate_";
/// Prefix the `webrtc` report puts on remote candidate entry ids.
const REMOTE_CANDIDATE_ID_PREFIX: &str = "RTCRemoteIceCandidate_";

/// Strip a report entry's candidate-type prefix, yielding the raw ICE candidate id.
fn raw_candidate_id<'a>(stats_id: &'a str, prefix: &str) -> Option<&'a str> {
    stats_id.strip_prefix(prefix)
}

/// Resolve the selected candidate pair's local/remote candidate types from a stats report.
///
/// `webrtc` 0.21's candidate-pair stats has `nominated` rather than W3C's `selected` flag, and the
/// transport entry names the selected pair directly. Prefer the transport's
/// `selectedCandidatePairId`; if it is empty, fall back to a nominated pair. No selected pair means
/// the session has not connected yet, which is `unknown` (`None`), not "direct".
fn pair_candidate_types(report: &RTCStatsReport) -> PairCandidateTypes {
    let Some((local_id, remote_id, _)) = selected_pair(report) else {
        return PairCandidateTypes::default();
    };
    let mut types = PairCandidateTypes::default();
    for entry in report.iter() {
        match entry {
            RTCStatsReportEntry::LocalCandidate(candidate)
                if raw_candidate_id(&candidate.stats.id, LOCAL_CANDIDATE_ID_PREFIX)
                    == Some(local_id) =>
            {
                types.local = Some(candidate.candidate_type.to_string());
            }
            RTCStatsReportEntry::RemoteCandidate(candidate)
                if raw_candidate_id(&candidate.stats.id, REMOTE_CANDIDATE_ID_PREFIX)
                    == Some(remote_id) =>
            {
                types.remote = Some(candidate.candidate_type.to_string());
            }
            _ => {}
        }
    }
    types
}

/// 选中 pair 的 `(localCandidateId, remoteCandidateId, currentRoundTripTime)`。
///
/// 第三个值是 ICE keepalive 测出的链路 RTT（秒）；接收侧收不到 RTCP RR 时，它就是
/// [`TransportStats::rtt_ms`] 的唯一来源。
fn selected_pair(report: &RTCStatsReport) -> Option<(&str, &str, f64)> {
    let selected_id = report.iter().find_map(|entry| match entry {
        RTCStatsReportEntry::Transport(transport)
            if !transport.selected_candidate_pair_id.is_empty() =>
        {
            Some(transport.selected_candidate_pair_id.as_str())
        }
        _ => None,
    });

    let mut nominated = None;
    for entry in report.iter() {
        let RTCStatsReportEntry::IceCandidatePair(pair) = entry else {
            continue;
        };
        let fields = (
            pair.local_candidate_id.as_str(),
            pair.remote_candidate_id.as_str(),
            pair.current_round_trip_time,
        );
        if let Some(selected_id) = selected_id {
            if pair.stats.id == selected_id {
                return Some(fields);
            }
        } else if pair.nominated {
            nominated = Some(fields);
        }
    }
    nominated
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
    /// 选中 candidate-pair 的 ICE keepalive RTT（秒）；`set_rtt` 的第二来源。
    pair_rtt_seconds: Option<f64>,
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

    /// 记录选中 candidate-pair 的 RTT（秒）。
    ///
    /// 它是 [`Self::set_rtt`] 之后的第二来源：ICE keepalive 走的是同一条链路，但它测的是
    /// 链路层，而 RTCP 测的是端到端，所以只在没有 RTCP 测量时兜底。只接受正的有限值。
    fn set_pair_rtt(&mut self, seconds: f64) {
        if self.pair_rtt_seconds.is_some() {
            return;
        }
        if seconds.is_finite() && seconds > 0.0 {
            self.pair_rtt_seconds = Some(seconds);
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
            rtt_ms: self
                .rtt_seconds
                .or(self.pair_rtt_seconds)
                .map(|seconds| seconds * 1000.0),
            fraction_lost: self.fraction_lost,
            packets_sent: self.packets_sent,
            bytes_sent: self.bytes_sent,
            packets_received: self.packets_received,
            bytes_received: self.bytes_received,
            // The candidate-pair walk owns the relay verdict; `from_report` fills it in after the
            // counter aggregation so the accumulator stays a pure counter/measurement collector.
            relay: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        LOCAL_CANDIDATE_ID_PREFIX, PairCandidateTypes, REMOTE_CANDIDATE_ID_PREFIX,
        StatsAccumulator, TransportStats, inbound_fraction_lost, raw_candidate_id,
    };

    /// Candidate types as the report walker would fill them.
    fn types(local: Option<&str>, remote: Option<&str>) -> PairCandidateTypes {
        PairCandidateTypes {
            local: local.map(str::to_owned),
            remote: remote.map(str::to_owned),
        }
    }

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
        assert_eq!(stats.relay, None, "no selected pair means relay is unknown");
    }

    #[test]
    fn a_relay_local_candidate_marks_the_selected_pair_as_relayed() {
        assert_eq!(
            types(Some("relay"), Some("host")).relay(),
            Some(true),
            "one relayed side is enough: the media still crosses a TURN server"
        );
        assert_eq!(types(Some("relay"), None).relay(), Some(true));
    }

    #[test]
    fn a_relay_remote_candidate_marks_the_selected_pair_as_relayed() {
        assert_eq!(types(Some("srflx"), Some("relay")).relay(), Some(true));
        assert_eq!(types(None, Some("relay")).relay(), Some(true));
    }

    #[test]
    fn two_known_direct_candidates_report_direct() {
        assert_eq!(types(Some("host"), Some("host")).relay(), Some(false));
        assert_eq!(types(Some("srflx"), Some("prflx")).relay(), Some(false));
    }

    #[test]
    fn missing_candidate_entries_are_unknown_not_direct() {
        assert_eq!(
            types(None, None).relay(),
            None,
            "no candidate entries must not be reported as a direct link"
        );
        assert_eq!(types(Some("host"), None).relay(), None);
        assert_eq!(types(None, Some("host")).relay(), None);
        assert_eq!(
            types(Some("host"), Some("unspecified")).relay(),
            None,
            "the unspecified placeholder is an unknown type"
        );
    }

    #[test]
    fn candidate_entry_ids_are_matched_by_their_raw_ice_id() {
        // The report keys candidate entries with a type prefix, while a pair stores the raw id.
        assert_eq!(
            raw_candidate_id(
                "RTCLocalIceCandidate_host_udp_10_0_0_1_5000",
                LOCAL_CANDIDATE_ID_PREFIX
            ),
            Some("host_udp_10_0_0_1_5000")
        );
        assert_eq!(
            raw_candidate_id(
                "RTCRemoteIceCandidate_relay_udp_203_0_113_5_6000",
                REMOTE_CANDIDATE_ID_PREFIX
            ),
            Some("relay_udp_203_0_113_5_6000")
        );
        assert_eq!(
            raw_candidate_id("RTCRemoteIceCandidate_x", LOCAL_CANDIDATE_ID_PREFIX),
            None,
            "a remote entry must not be mistaken for a local one"
        );
        assert_eq!(
            raw_candidate_id("host_udp_x", LOCAL_CANDIDATE_ID_PREFIX),
            None
        );
    }

    #[test]
    fn no_selected_pair_is_unknown_not_direct() {
        assert_eq!(PairCandidateTypes::default().relay(), None);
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

    /// ICE candidate-pair 的 RTT 是 RTCP 测量之后的第二来源：接收侧收不到 RR，
    /// 但也应该能报出一个可用的链路往返时延。
    #[test]
    fn a_pair_rtt_is_a_fallback_below_a_real_rtcp_measurement() {
        let mut pair_only = StatsAccumulator::default();
        pair_only.set_pair_rtt(0.042);
        assert_eq!(pair_only.finish().rtt_ms, Some(42.0));

        let mut both = StatsAccumulator::default();
        both.set_rtt(0.020, 2);
        both.set_pair_rtt(0.042);
        assert_eq!(both.finish().rtt_ms, Some(20.0), "RTCP wins over ICE");

        let mut invalid = StatsAccumulator::default();
        invalid.set_pair_rtt(0.0);
        invalid.set_pair_rtt(f64::NAN);
        assert_eq!(invalid.finish().rtt_ms, None, "0 与 NaN 都不是测量");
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
