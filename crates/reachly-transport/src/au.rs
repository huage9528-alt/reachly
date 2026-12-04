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

/// 按 RTP timestamp 把 H.264 包重组成 AU。
///
/// 规则：
/// - 同一个 timestamp 的包属于同一个 AU；marker 位置 1 的包结束该 AU。
/// - timestamp 在 marker 之前推进 ⇒ 上一帧缺包，丢弃并计数。
/// - 同一 AU 内序号不连续 ⇒ 缺分片，重组的 NAL 不可信，丢弃并计数。
/// - 重复包、迟到的旧包，以及已交付/已丢弃的 timestamp 上的包，一律忽略。
pub struct AuAssembler {
    depacketizer: H264Packet,
    current: Option<InProgress>,
    completed_timestamp: Option<u32>,
    dropped: u64,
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
        Self {
            depacketizer: H264Packet::default(),
            current: None,
            completed_timestamp: None,
            dropped: 0,
        }
    }

    /// 已经丢弃的 AU 数（缺包、乱序、marker 前时间戳推进）。
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// 喂一个 RTP 包；本包结束一帧时返回该帧的 Annex-B 字节。
    pub fn push(&mut self, packet: Packet) -> Option<Vec<u8>> {
        let timestamp = packet.header.timestamp;
        let sequence = packet.header.sequence_number;
        let marker = packet.header.marker;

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
                self.discard(Some(abandoned));
            }
        }

        if let Some(current) = &self.current {
            let delta = sequence.wrapping_sub(current.last_sequence);
            if delta == 0 || delta >= 0x8000 {
                // 重复包，或比已收到的还旧的分片：忽略，不影响当前帧。
                return None;
            }
            if delta > 1 {
                // 中间缺包：FU-A 拼出来的 NAL 是垃圾，整帧丢弃。
                self.discard(Some(timestamp));
                return None;
            }
        }

        match self.depacketizer.depacketize(&packet.payload) {
            Ok(fragment) => {
                let current = self.current.get_or_insert_with(|| InProgress {
                    timestamp,
                    last_sequence: sequence,
                    data: Vec::new(),
                });
                current.last_sequence = sequence;
                current.data.extend_from_slice(&fragment);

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
                // 载荷本身不合法：这一帧救不回来了。
                self.discard(Some(timestamp));
                None
            }
        }
    }

    /// 丢弃正在拼的帧；`timestamp` 记进已完成集合，后续残片会被忽略。
    fn discard(&mut self, timestamp: Option<u32>) {
        if let Some(current) = self.current.take() {
            // 这个 timestamp 上已经收过至少一个分片，却没能拼成一帧：算丢了一帧。
            self.dropped = self.dropped.saturating_add(1);
            self.completed_timestamp = timestamp.or(Some(current.timestamp));
        }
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
    fn sequence_gap_drops_the_access_unit_and_counts_once() {
        let nal = [IDR_HEADER, 0x55, 0x66, 0x77, 0x88];
        let payloads = fu_a_payloads(&nal, 2);
        assert!(payloads.len() >= 2, "need at least two fragments");

        let mut assembler = AuAssembler::new();
        assert!(
            assembler
                .push(packet(5_000, 30, false, payloads[0].clone()))
                .is_none(),
            "the first fragment does not end the access unit"
        );
        // 序号跳变：中间至少丢了一个分片。
        assert!(
            assembler
                .push(packet(5_000, 32, false, payloads[1].clone()))
                .is_none()
        );
        assert_eq!(assembler.dropped(), 1);

        // 迟到的中间分片不能把半帧补成帧。
        assert!(
            assembler
                .push(packet(5_000, 31, true, payloads[1].clone()))
                .is_none(),
            "a late fragment must not complete a dropped access unit"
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
}
