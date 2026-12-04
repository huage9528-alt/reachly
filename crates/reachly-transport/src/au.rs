//! H.264 RTP 包 → access unit（AU）组装。
//!
//! 纯逻辑：输入一个 `rtp::Packet`，当一帧的所有包都到齐时输出 Annex-B 字节。
//!
//! 这里刻意不用 `rtc` 的 `SampleBuilder`：它总是把最新样本压到下一个包到达才吐出来
//! （spike 实测 40 进 39 出），等于给每帧平白加一次包间隔的延迟。RTP 的 marker 位
//! 本身已经标出「本帧最后一个包」，收到即可交付。

use std::time::Instant;

use rtc::rtp::Packet;
use rtc::rtp::codec::h264::H264Packet;
use rtc::rtp::packetizer::Depacketizer;

/// 组装好的一个 H.264 access unit。
#[derive(Debug)]
pub struct AccessUnit {
    /// Annex-B 字节流（`00 00 00 01` 起始码，可能包含多个 NAL）。
    pub data: Vec<u8>,
    /// 结束该 AU 的 RTP 包被处理的时刻。
    pub received_at: Instant,
}

/// Upper bound on one assembled access unit (8 MiB).
///
/// An H.264 IDR at 4K is well under this; a larger AU means the packet stream is corrupt or an
/// attacker is feeding the receiver. Keeping the cap bounded prevents unbounded memory growth on
/// the network path; oversized AUs are dropped and counted like any other incomplete AU.
pub const MAX_ACCESS_UNIT_BYTES: usize = 8 * 1024 * 1024;

/// 按 RTP timestamp 把 H.264 包重组成 AU。
///
/// 规则：
/// - 同一个 timestamp 的包属于同一个 AU；marker 位置 1 的包结束该 AU。
/// - 序号必须连续：同一 AU 内缺包，或新 AU 的第一个包接不上上一个已见的包，
///   都说明这一帧缺了内容（典型是缺了承载 SPS/PPS 的开头包），整帧丢弃并计数。
/// - timestamp 在 marker 之前推进 ⇒ 上一帧缺包，丢弃并计数。
/// - 载荷非法 ⇒ 整帧丢弃并计数，它剩下的包不会再拼出一帧。
/// - 超过 [`MAX_ACCESS_UNIT_BYTES`] 的 AU ⇒ 丢弃并计数，不继续增长内存。
/// - 重复包、迟到的旧包，以及已交付/已丢弃的 timestamp 上的包，一律忽略。
pub struct AuAssembler {
    depacketizer: H264Packet,
    current: Option<InProgress>,
    completed_timestamp: Option<u32>,
    /// 已见过的最大 RTP 序号（跨 AU 保留）：新 AU 的第一个包靠它判断边界处丢没丢包。
    last_sequence: Option<u16>,
    dropped: u64,
    /// Maximum assembled AU size; oversized units are dropped and counted.
    max_bytes: usize,
}

/// 正在拼的一帧。
struct InProgress {
    timestamp: u32,
    last_sequence: u16,
    data: Vec<u8>,
}

impl AuAssembler {
    /// 新建一个空的组装器。
    pub fn new() -> Self {
        Self::with_max_access_unit_bytes(MAX_ACCESS_UNIT_BYTES)
    }

    /// 用显式 AU 上限构造（测试与受限接收端使用）。
    pub fn with_max_access_unit_bytes(max_bytes: usize) -> Self {
        Self {
            depacketizer: H264Packet::default(),
            current: None,
            completed_timestamp: None,
            last_sequence: None,
            dropped: 0,
            max_bytes: max_bytes.max(1),
        }
    }

    /// 已经丢弃的 AU 数（缺包、乱序、边界丢包、载荷非法、marker 前时间戳推进、超限）。
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// 喂一个 RTP 包；本包结束一帧时返回该帧的 Annex-B 字节。
    pub fn push(&mut self, packet: Packet) -> Option<Vec<u8>> {
        let timestamp = packet.header.timestamp;
        let sequence = packet.header.sequence_number;
        let marker = packet.header.marker;

        // 记住"已见的最大序号"，新 AU 的第一个包靠它判断边界处有没有丢包。
        // 重复包和迟到的旧包不推进它；被丢弃 AU 的残余包会推进 —— 它们确实到达了，
        // 不记下来的话下一帧会被误判成又少了一个包。
        let previous_sequence = self.last_sequence;
        let newer = match previous_sequence {
            None => true,
            Some(last) => {
                let delta = sequence.wrapping_sub(last);
                delta != 0 && delta < 0x8000
            }
        };
        if newer {
            self.last_sequence = Some(sequence);
        }

        // 已经交付或已经丢弃的 timestamp 上不会再有新帧：重复包、重传、迟到残片
        // 都在这里被吃掉，避免拼出半帧。RTP 时间戳按 32 位回绕比较。
        if let Some(completed) = self.completed_timestamp
            && timestamp.wrapping_sub(completed) as i32 <= 0
        {
            return None;
        }

        if let Some(current) = &self.current {
            let delta = timestamp.wrapping_sub(current.timestamp) as i32;
            if delta < 0 {
                // 旧 AU 的迟到包：当前帧还在拼，别让它污染。
                return None;
            }
            if delta > 0 {
                // marker 一直没来，上一帧永远拼不齐了。
                let abandoned = current.timestamp;
                self.discard(abandoned);
            }
        }

        match self.current.as_ref().map(|current| current.last_sequence) {
            Some(last_sequence) => {
                let delta = sequence.wrapping_sub(last_sequence);
                if delta == 0 || delta >= 0x8000 {
                    // 重复包，或比已收到的还旧的分片：忽略，不影响当前帧。
                    return None;
                }
                if delta > 1 {
                    // 中间缺包：FU-A 拼出来的 NAL 是垃圾，整帧丢弃。
                    self.discard(timestamp);
                    return None;
                }
            }
            None => {
                // 新 AU 的第一个包：必须紧接上一个已见包。接不上就说明边界处丢了
                // 包，而这一帧很可能缺了开头的 NAL（典型是承载 SPS/PPS 的 STAP-A），
                // 拼出来是不可解码的半帧 —— 宁可丢掉并计数，也不要把残帧交给解码器。
                if let Some(previous) = previous_sequence
                    && sequence != previous.wrapping_add(1)
                {
                    self.discard(timestamp);
                    return None;
                }
            }
        }

        match self.depacketizer.depacketize(&packet.payload) {
            Ok(fragment) => {
                let (oversized, current_timestamp) = {
                    let current = self.current.get_or_insert_with(|| InProgress {
                        timestamp,
                        last_sequence: sequence,
                        data: Vec::new(),
                    });
                    current.last_sequence = sequence;
                    current.data.extend_from_slice(&fragment);
                    (current.data.len() > self.max_bytes, current.timestamp)
                };
                if oversized {
                    // A corrupt/attacker-fed stream must not grow memory without bound. Drop the
                    // whole AU (and its remaining fragments) and count it like any other loss.
                    self.discard(current_timestamp);
                    return None;
                }

                if !marker {
                    return None;
                }
                let finished = self.current.take()?;
                self.completed_timestamp = Some(timestamp);
                self.depacketizer = H264Packet::default();
                if finished.data.is_empty() {
                    // marker 到了却没有任何可用数据（例如缺了第一个分片）。
                    self.dropped = self.dropped.saturating_add(1);
                    return None;
                }
                Some(finished.data)
            }
            Err(_) => {
                // 载荷本身不合法：这一帧救不回来了，它剩下的包也不能再拼。
                self.discard(timestamp);
                None
            }
        }
    }

    /// 丢弃正在拼的帧（可能还没开始拼），计数一次，并把 `timestamp` 记为已结束：
    /// 它剩下的包都会被忽略，不会把半帧混进下一帧。
    fn discard(&mut self, timestamp: u32) {
        self.current = None;
        self.dropped = self.dropped.saturating_add(1);
        self.completed_timestamp = Some(timestamp);
        self.depacketizer = H264Packet::default();
    }
}

impl Default for AuAssembler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtc::rtp::Header;

    /// H.264 的 RTP payload type；组装器不关心它，填个合理值即可。
    const PAYLOAD_TYPE: u8 = 102;
    /// 单包 NAL（IDR slice）头。
    const IDR_HEADER: u8 = 0x65;
    /// Annex-B 起始码。
    const START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

    /// 手工构造一个 RTP 包。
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

    /// 一个以起始码开头的完整 NAL（以便与 depacketizer 的输出直接比较）。
    fn annex_b(nal: &[u8]) -> Vec<u8> {
        let mut out = START_CODE.to_vec();
        out.extend_from_slice(nal);
        out
    }

    /// 把一个大 NAL 拆成 FU-A 分片，与 `H264Payloader` 的拆法一致。
    fn fu_a_payloads(nal: &[u8], fragment_bytes: usize) -> Vec<Vec<u8>> {
        let nri = nal[0] & 0x60;
        let nal_type = nal[0] & 0x1F;
        let body = &nal[1..];
        let mut payloads = Vec::new();
        let mut offset = 0;
        while offset < body.len() {
            let end = usize::min(offset + fragment_bytes, body.len());
            let mut payload = vec![0x1C | nri]; // FU-A indicator
            let mut fu_header = nal_type;
            if offset == 0 {
                fu_header |= 0x80; // start
            }
            if end == body.len() {
                fu_header |= 0x40; // end
            }
            payload.push(fu_header);
            payload.extend_from_slice(&body[offset..end]);
            payloads.push(payload);
            offset = end;
        }
        payloads
    }

    /// STAP-A 载荷：一个包里塞多个小 NAL；真实发送路径就是这样带 SPS/PPS 的。
    fn stap_a(nals: &[&[u8]]) -> Vec<u8> {
        let mut payload = vec![0x78]; // STAP-A NAL header
        for nal in nals {
            payload.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            payload.extend_from_slice(nal);
        }
        payload
    }

    #[test]
    fn single_packet_access_unit_is_emitted_when_marker_arrives() {
        let mut assembler = AuAssembler::new();
        let nal = [IDR_HEADER, 0x88, 0x01, 0x02];

        let au = assembler
            .push(packet(1_000, 100, true, nal.to_vec()))
            .expect("the marker bit ends the access unit");
        assert_eq!(au, annex_b(&nal));
        assert_eq!(assembler.dropped(), 0);
    }

    #[test]
    fn multi_packet_access_unit_concatenates_packets_in_order() {
        const SPS: [u8; 8] = [0x67, 0x42, 0xC0, 0x1F, 0x8C, 0x8D, 0x40, 0x50];
        const PPS: [u8; 4] = [0x68, 0xCE, 0x3C, 0x80];
        let idr = [IDR_HEADER, 0x88, 0xAA];

        let mut assembler = AuAssembler::new();
        assert!(
            assembler
                .push(packet(2_000, 7, false, SPS.to_vec()))
                .is_none()
        );
        assert!(
            assembler
                .push(packet(2_000, 8, false, PPS.to_vec()))
                .is_none()
        );
        let au = assembler
            .push(packet(2_000, 9, true, idr.to_vec()))
            .expect("the third packet carries the marker");

        let mut expected = Vec::new();
        expected.extend_from_slice(&annex_b(&SPS));
        expected.extend_from_slice(&annex_b(&PPS));
        expected.extend_from_slice(&annex_b(&idr));
        assert_eq!(au, expected);
        assert_eq!(assembler.dropped(), 0);
    }

    #[test]
    fn marker_bit_ends_the_access_unit_before_the_next_timestamp() {
        let first = [IDR_HEADER, 0x11, 0x22];
        let second = [IDR_HEADER, 0x33, 0x44];

        let mut assembler = AuAssembler::new();
        assert!(
            assembler
                .push(packet(3_000, 1, true, first.to_vec()))
                .is_some()
        );
        // 同一个 timestamp 上已经交付过的包（重传）不能再拼出一帧。
        assert!(
            assembler
                .push(packet(3_000, 1, true, first.to_vec()))
                .is_none(),
            "a retransmission of a completed AU must be ignored"
        );

        // 新 timestamp 的单包 AU 照常交付。
        let au = assembler
            .push(packet(5_970, 2, true, second.to_vec()))
            .expect("a new timestamp starts a new access unit");
        assert_eq!(au, annex_b(&second));
        assert_eq!(assembler.dropped(), 0);
    }

    #[test]
    fn timestamp_change_before_marker_drops_the_partial_access_unit() {
        let stale = [IDR_HEADER, 0x33, 0x01];
        let fresh = [IDR_HEADER, 0x44, 0x02];

        let mut assembler = AuAssembler::new();
        assert!(
            assembler
                .push(packet(4_000, 20, false, stale.to_vec()))
                .is_none()
        );

        let au = assembler
            .push(packet(6_000, 21, true, fresh.to_vec()))
            .expect("the newer timestamp still completes");
        assert_eq!(
            au,
            annex_b(&fresh),
            "the dropped AU's bytes must not leak into the next one"
        );
        assert_eq!(assembler.dropped(), 1);

        // 被丢弃那帧的迟到残片不能再冒出一帧。
        assert!(
            assembler
                .push(packet(4_000, 22, true, stale.to_vec()))
                .is_none(),
            "a late fragment of a dropped AU must be ignored"
        );
        assert_eq!(assembler.dropped(), 1);
    }

    #[test]
    fn sequence_gap_drops_the_access_unit_and_ignores_the_rest() {
        // 4 个 FU-A 分片，序号 30..33；31 与 32 之间出现跳变。
        let mut nal = Vec::with_capacity(9);
        nal.push(IDR_HEADER);
        nal.extend_from_slice(&[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);
        let payloads = fu_a_payloads(&nal, 2);
        assert_eq!(payloads.len(), 4, "need four fragments");

        let mut assembler = AuAssembler::new();
        assert!(
            assembler
                .push(packet(5_000, 30, false, payloads[0].clone()))
                .is_none(),
            "the first fragment does not end the access unit"
        );
        // 序号 31 丢了；32 一到就说明这一帧拼不齐。
        assert!(
            assembler
                .push(packet(5_000, 32, false, payloads[2].clone()))
                .is_none()
        );
        assert_eq!(assembler.dropped(), 1);

        // 缺口之后的那片（33，带 marker）不能把半帧补成帧。
        assert!(
            assembler
                .push(packet(5_000, 33, true, payloads[3].clone()))
                .is_none(),
            "the fragment after the gap must not complete the dropped access unit"
        );
        assert_eq!(assembler.dropped(), 1);
    }

    #[test]
    fn missing_leading_packet_drops_the_access_unit() {
        const SPS: [u8; 8] = [0x67, 0x42, 0xC0, 0x1F, 0x8C, 0x8D, 0x40, 0x50];
        const PPS: [u8; 4] = [0x68, 0xCE, 0x3C, 0x80];
        let idr = [IDR_HEADER, 0xAA, 0x01];

        let mut assembler = AuAssembler::new();
        // 第一帧完整：STAP-A(SPS+PPS) 一个包，IDR 一个包。
        assert!(
            assembler
                .push(packet(1_000, 100, false, stap_a(&[&SPS, &PPS])))
                .is_none()
        );
        let first = assembler
            .push(packet(1_000, 101, true, idr.to_vec()))
            .expect("the complete access unit is published");

        let mut expected = Vec::new();
        expected.extend_from_slice(&annex_b(&SPS));
        expected.extend_from_slice(&annex_b(&PPS));
        expected.extend_from_slice(&annex_b(&idr));
        assert_eq!(first, expected);
        assert_eq!(assembler.dropped(), 0);

        // 第二帧的开头（承载 SPS/PPS 的 STAP-A，序号 102）丢了，只剩 IDR（103）。
        assert!(
            assembler
                .push(packet(2_000, 103, true, idr.to_vec()))
                .is_none(),
            "an access unit whose leading packet is missing must not be published"
        );
        assert_eq!(
            assembler.dropped(),
            1,
            "the incomplete access unit must be counted"
        );
    }

    #[test]
    fn wholly_lost_single_packet_access_unit_is_counted() {
        let first = [IDR_HEADER, 0x01, 0x02];
        let second = [IDR_HEADER, 0x03, 0x04];

        let mut assembler = AuAssembler::new();
        assert!(
            assembler
                .push(packet(1_000, 200, true, first.to_vec()))
                .is_some()
        );

        // 序号 201 是一个完整的单包 AU，整包丢失；202 是新 AU 的第一个包。
        assert!(
            assembler
                .push(packet(2_000, 202, true, second.to_vec()))
                .is_none(),
            "a sequence gap at the access unit boundary must be detected"
        );
        assert_eq!(assembler.dropped(), 1);
    }

    #[test]
    fn invalid_payload_on_the_first_packet_drops_the_whole_access_unit() {
        let valid = [IDR_HEADER, 0x55, 0x66];

        let mut assembler = AuAssembler::new();
        // 2 字节的载荷会被 H264Packet 直接拒绝（过短的 RTP 载荷不可能是完整 NAL）。
        assert!(
            assembler
                .push(packet(1_000, 300, false, vec![IDR_HEADER, 0x00]))
                .is_none(),
            "an invalid payload never publishes a frame"
        );
        assert_eq!(
            assembler.dropped(),
            1,
            "a rejected first packet must be counted"
        );

        // 同一帧剩余的包不能把半帧补出来。
        assert!(
            assembler
                .push(packet(1_000, 301, true, valid.to_vec()))
                .is_none(),
            "the rest of an invalid access unit must not be published"
        );
        assert_eq!(assembler.dropped(), 1);

        // 下一帧照常工作。
        assert!(
            assembler
                .push(packet(2_000, 302, true, valid.to_vec()))
                .is_some(),
            "the assembler recovers on the next access unit"
        );
        assert_eq!(assembler.dropped(), 1);
    }

    #[test]
    fn fu_a_fragments_are_reassembled_into_one_access_unit() {
        // 3000 字节的 IDR：超过 1200 字节 MTU，真实发送路径一定会拆成 FU-A。
        let mut nal = Vec::with_capacity(3_001);
        nal.push(IDR_HEADER);
        for offset in 0..3_000 {
            nal.push((offset as u8).wrapping_mul(7));
        }
        let payloads = fu_a_payloads(&nal, 1_000);
        assert_eq!(payloads.len(), 3);

        let mut assembler = AuAssembler::new();
        let last = payloads.len() - 1;
        for (index, payload) in payloads.into_iter().enumerate() {
            let result = assembler.push(packet(8_000, 40 + index as u16, index == last, payload));
            if index == last {
                assert_eq!(
                    result.expect("the last fragment completes the access unit"),
                    annex_b(&nal)
                );
            } else {
                assert!(result.is_none(), "fragment #{index} is not the end");
            }
        }
        assert_eq!(assembler.dropped(), 0);
    }

    #[test]
    fn oversized_access_units_are_dropped_and_counted() {
        let mut assembler = AuAssembler::with_max_access_unit_bytes(8);
        let oversized = vec![IDR_HEADER; 32];
        assert!(
            assembler
                .push(packet(9_000, 400, true, oversized))
                .is_none(),
            "an AU above the cap must not be published"
        );
        assert_eq!(assembler.dropped(), 1);

        // The assembler recovers on the next frame.
        let small = [IDR_HEADER, 0x01, 0x02];
        let au = assembler
            .push(packet(10_000, 401, true, small.to_vec()))
            .expect("a small AU is still published");
        assert_eq!(au, annex_b(&small));
        assert_eq!(assembler.dropped(), 1);
    }
}
