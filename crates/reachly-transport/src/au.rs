//! H.264 RTP 包 → access unit（AU）组装。
//!
//! 纯逻辑：输入一个 `rtp::Packet`，当一帧的所有包都到齐时输出 Annex-B 字节。
//!
//! 这里刻意不用 `rtc` 的 `SampleBuilder`：它总是把最新样本压到下一个包到达才吐出来
//! （spike 实测 40 进 39 出），等于给每帧平白加一次包间隔的延迟。RTP 的 marker 位
//! 本身已经标出「本帧最后一个包」，收到即可交付。

use std::time::{Duration, Instant};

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

/// 序列号缺口最多等多久。
///
/// NACK 重传通常在 10–40 ms 内到达；60 ms 足够覆盖一次重传往返，又不会让画面为丢包多等一帧
/// 以上的时间。窗口从第一个「后到的包」开始计时，到期时仍缺的包按丢包处理。
pub const REORDER_WINDOW: Duration = Duration::from_millis(60);

/// 乱序窗口里最多暂存多少个包。
///
/// 8 Mbit/s、1200 字节的 RTP 包在 60 ms 内约 50 个；256 留足余量。恶意对端持续制造缺口时，
/// 超过上限的包从最旧的开始丢弃，内存不会因缺口无限增长；缺口本身仍会在窗口到期时计数。
const MAX_REORDER_PACKETS: usize = 256;

/// 按 RTP timestamp 把 H.264 包重组成 AU。
///
/// 规则：
/// - 同一个 timestamp 的包属于同一个 AU；marker 位置 1 的包结束该 AU。
/// - 序号出现缺口时不立刻判丢：后到的包先暂存，最多等 [`REORDER_WINDOW`] 让缺失的包
///   （NACK 重传或 UDP 乱序）补齐；窗口到期仍缺才丢弃并计数。
/// - 同一 AU 内缺包，或新 AU 的第一个包接不上上一个已处理的包，都说明这一帧缺了内容
///   （典型是缺了承载 SPS/PPS 的开头包），整帧丢弃并计数。
/// - timestamp 在 marker 之前推进 ⇒ 上一帧缺包，丢弃并计数。
/// - 载荷非法 ⇒ 整帧丢弃并计数，它剩下的包不会再拼出一帧。
/// - 超过 [`MAX_ACCESS_UNIT_BYTES`] 的 AU ⇒ 丢弃并计数，不继续增长内存。
/// - 重复包、迟到的旧包，以及已交付/已丢弃的 timestamp 上的包，一律忽略。
///
/// 时间由调用方经 [`AuAssembler::push_at`] 注入；[`AuAssembler::push`] 用 `Instant::now()`。
/// 这样乱序窗口的测试不需要 sleep（AGENTS.md §4）。
pub struct AuAssembler {
    depacketizer: H264Packet,
    current: Option<InProgress>,
    completed_timestamp: Option<u32>,
    /// 下一个按序期望的 RTP 序号；`None` 表示还没收到任何包。
    next_sequence: Option<u16>,
    /// 尚未按序处理的包（按到达顺序保存，查找按序号）。
    reorder: Vec<Packet>,
    /// 当前缺口的截止时刻；`None` 表示没有待补齐的缺口。
    reorder_deadline: Option<Instant>,
    /// 最近一个**按序处理**的包序号：新 AU 的第一个包靠它判断边界处丢没丢包。
    last_processed_sequence: Option<u16>,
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
            next_sequence: None,
            reorder: Vec::new(),
            reorder_deadline: None,
            last_processed_sequence: None,
            dropped: 0,
            max_bytes: max_bytes.max(1),
        }
    }

    /// 已经丢弃的 AU 数（缺包、乱序窗口到期、边界丢包、载荷非法、marker 前时间戳推进、超限）。
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// 喂一个 RTP 包；本包结束一帧时返回该帧的 Annex-B 字节。
    pub fn push(&mut self, packet: Packet) -> Option<Vec<u8>> {
        self.push_inner(packet, None)
    }

    /// 用显式时刻喂一个 RTP 包（测试用可控时钟）。
    ///
    /// 语义与 [`AuAssembler::push`] 相同，只是缺口窗口按 `now` 判定。生产路径不需要直接调用；
    /// 它存在是为了让「窗口内补齐」与「窗口到期丢包」两条分支都能用假时钟钉死。
    pub fn push_at(&mut self, packet: Packet, now: Instant) -> Option<Vec<u8>> {
        self.push_inner(packet, Some(now))
    }

    /// [`AuAssembler::push`] / [`AuAssembler::push_at`] 的共同实现。
    ///
    /// `now` 是惰性的：没有缺口时不读时钟，正常路径只多两次序号比较；只有包真的后到、
    /// 需要开窗口计时时才调用 `Instant::now()`。
    fn push_inner(&mut self, packet: Packet, mut now: Option<Instant>) -> Option<Vec<u8>> {
        let sequence = packet.header.sequence_number;

        match self.next_sequence {
            None => {
                self.next_sequence = Some(sequence.wrapping_add(1));
                match self.process(packet) {
                    Some(au) => Some(au),
                    None => self.drain(&mut now),
                }
            }
            Some(expected) => {
                let delta = sequence.wrapping_sub(expected);
                if delta == 0 {
                    self.next_sequence = Some(sequence.wrapping_add(1));
                    match self.process(packet) {
                        Some(au) => Some(au),
                        None => self.drain(&mut now),
                    }
                } else if delta >= 0x8000 {
                    // 已经处理过的重复包，或比期望还旧的迟到分片：忽略，但缺口可能已经到期。
                    self.drain(&mut now)
                } else {
                    // 后到的包：先暂存，等缺失的包补齐或窗口到期。
                    self.buffer(packet, &mut now);
                    self.drain(&mut now)
                }
            }
        }
    }

    /// 暂存一个后到的包，并在缺口首次出现时开始计时。
    fn buffer(&mut self, packet: Packet, now: &mut Option<Instant>) {
        if self.reorder.len() >= MAX_REORDER_PACKETS {
            // 防御性上限：丢掉最旧的暂存包。它不是当前缺口期望的包（否则早就按序处理了），
            // 丢掉只会让那个 AU 在窗口到期时按丢包处理，不会让内存增长。
            self.reorder.remove(0);
        }
        self.reorder.push(packet);
        if self.reorder_deadline.is_none() {
            let now = Self::resolve_now(now);
            self.reorder_deadline = Some(now.checked_add(REORDER_WINDOW).unwrap_or(now));
        }
    }

    /// 按序处理暂存区里已经连续的包；缺口到期时跳过缺口并让 `process` 判丢。
    fn drain(&mut self, now: &mut Option<Instant>) -> Option<Vec<u8>> {
        loop {
            let expected = self.next_sequence?;
            if let Some(index) = self
                .reorder
                .iter()
                .position(|packet| packet.header.sequence_number == expected)
            {
                let packet = self.reorder.remove(index);
                self.next_sequence = Some(expected.wrapping_add(1));
                if let Some(au) = self.process(packet) {
                    if self.reorder.is_empty() {
                        self.reorder_deadline = None;
                    }
                    return Some(au);
                }
                continue;
            }

            if self.reorder.is_empty() {
                self.reorder_deadline = None;
                return None;
            }
            let now = Self::resolve_now(now);
            let deadline = match self.reorder_deadline {
                Some(deadline) => deadline,
                None => {
                    // 理论上不可达：有暂存包就一定有缺口和截止时刻。保险起见现在开始计时。
                    self.reorder_deadline = Some(now.checked_add(REORDER_WINDOW).unwrap_or(now));
                    return None;
                }
            };
            if now < deadline {
                return None;
            }

            // 窗口到期仍缺：跳过缺口，取离 expected 最近的暂存包先处理。`process` 看到序号
            // 不连续后会丢弃对应的 AU（或新 AU 的缺头像），因此这里不需要再计一次。
            let index = self.nearest_to(expected);
            let packet = self.reorder.remove(index);
            let sequence = packet.header.sequence_number;
            self.next_sequence = Some(sequence.wrapping_add(1));
            self.reorder_deadline = Some(now.checked_add(REORDER_WINDOW).unwrap_or(now));
            if let Some(au) = self.process(packet) {
                if self.reorder.is_empty() {
                    self.reorder_deadline = None;
                }
                return Some(au);
            }
        }
    }

    /// 惰性取时钟：显式注入的时刻优先，否则到真正需要计时时才读 `Instant::now()`。
    fn resolve_now(now: &mut Option<Instant>) -> Instant {
        *now.get_or_insert_with(Instant::now)
    }

    /// 暂存包里按 16 位向前距离离 `expected` 最近的那个（必然在 `expected` 之后）。
    fn nearest_to(&self, expected: u16) -> usize {
        let mut best = 0usize;
        let mut best_delta = u16::MAX;
        for (index, packet) in self.reorder.iter().enumerate() {
            let delta = packet.header.sequence_number.wrapping_sub(expected);
            if delta < best_delta {
                best_delta = delta;
                best = index;
            }
        }
        best
    }

    /// 处理一个**按序**到达的包：时间戳、AU 边界、载荷与 marker 都在这里判定。
    fn process(&mut self, packet: Packet) -> Option<Vec<u8>> {
        let timestamp = packet.header.timestamp;
        let sequence = packet.header.sequence_number;
        let marker = packet.header.marker;

        // 记住处理前的序号：新 AU 的第一个包拿它判断边界处有没有丢包。无论这个包最终交付、
        // 被忽略还是让整帧丢包，它都算「已按序处理」——下一帧的边界判断必须从它往后数。
        let previous_sequence = self.last_processed_sequence;
        self.last_processed_sequence = Some(sequence);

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
                // 新 AU 的第一个包：必须紧接上一个已处理的包。接不上就说明边界处丢了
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
    fn sequence_gap_is_dropped_only_after_the_reorder_window_expires() {
        // 4 个 FU-A 分片，序号 30..33；31 没有到达。
        let mut nal = Vec::with_capacity(9);
        nal.push(IDR_HEADER);
        nal.extend_from_slice(&[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);
        let payloads = fu_a_payloads(&nal, 2);
        assert_eq!(payloads.len(), 4, "need four fragments");

        let base = Instant::now();
        let mut assembler = AuAssembler::new();
        assert!(
            assembler
                .push_at(packet(5_000, 30, false, payloads[0].clone()), base,)
                .is_none(),
            "the first fragment does not end the access unit"
        );
        // 序号 31 还没到；32 与 33 先被乱序窗口暂存，不能立刻判丢。
        assert!(
            assembler
                .push_at(
                    packet(5_000, 32, false, payloads[2].clone()),
                    base + Duration::from_millis(1),
                )
                .is_none()
        );
        assert!(
            assembler
                .push_at(
                    packet(5_000, 33, true, payloads[3].clone()),
                    base + Duration::from_millis(2),
                )
                .is_none()
        );
        assert_eq!(
            assembler.dropped(),
            0,
            "an in-window gap must not be counted as loss yet"
        );

        // 窗口到期后仍缺 31：下一包到达时按丢包处理，缺口之后的分片不能拼成半帧。
        assert!(
            assembler
                .push_at(
                    packet(6_000, 40, true, payloads[3].clone()),
                    base + REORDER_WINDOW + Duration::from_millis(1),
                )
                .is_none(),
            "the fragment after the gap must not complete the dropped access unit"
        );
        assert_eq!(assembler.dropped(), 1);

        // 被丢弃那帧的迟到残片不能再冒出一帧。
        assert!(
            assembler
                .push_at(
                    packet(5_000, 33, true, payloads[3].clone()),
                    base + REORDER_WINDOW + Duration::from_millis(2),
                )
                .is_none(),
            "a late fragment of a dropped access unit must be ignored"
        );
        assert_eq!(assembler.dropped(), 1);
    }

    #[test]
    fn out_of_order_fragments_within_the_reorder_window_publish_the_access_unit() {
        // 同一帧的 4 个分片乱序到达：30, 32, 33, 31。31 在 60 ms 窗口内补上。
        let mut nal = Vec::with_capacity(9);
        nal.push(IDR_HEADER);
        nal.extend_from_slice(&[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);
        let payloads = fu_a_payloads(&nal, 2);
        assert_eq!(payloads.len(), 4, "need four fragments");

        let base = Instant::now();
        let mut assembler = AuAssembler::new();
        assert!(
            assembler
                .push_at(packet(5_000, 30, false, payloads[0].clone()), base,)
                .is_none()
        );
        assert!(
            assembler
                .push_at(
                    packet(5_000, 32, false, payloads[2].clone()),
                    base + Duration::from_millis(1),
                )
                .is_none()
        );
        assert!(
            assembler
                .push_at(
                    packet(5_000, 33, true, payloads[3].clone()),
                    base + Duration::from_millis(2),
                )
                .is_none()
        );
        let au = assembler
            .push_at(
                packet(5_000, 31, false, payloads[1].clone()),
                base + Duration::from_millis(30),
            )
            .expect("the retransmission inside the window completes the access unit");
        assert_eq!(au, annex_b(&nal));
        assert_eq!(assembler.dropped(), 0, "reordered packets are not a loss");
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
        // 103 会被乱序窗口暂存；窗口到期后仍缺 102，才丢弃并计数。
        let base = Instant::now();
        assert!(
            assembler
                .push_at(packet(2_000, 103, true, idr.to_vec()), base)
                .is_none(),
            "an access unit whose leading packet is missing must not be published"
        );
        assert_eq!(assembler.dropped(), 0, "the reorder window is still open");
        assert!(
            assembler
                .push_at(
                    packet(3_000, 104, true, idr.to_vec()),
                    base + REORDER_WINDOW + Duration::from_millis(1),
                )
                .is_some(),
            "the next access unit still starts after the missing header"
        );
        assert_eq!(
            assembler.dropped(),
            1,
            "the access unit with the missing header must be counted once the window expires"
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
        // 202 先被乱序窗口暂存，窗口到期后仍缺 201，才丢弃并计数。
        let base = Instant::now();
        assert!(
            assembler
                .push_at(packet(2_000, 202, true, second.to_vec()), base)
                .is_none(),
            "a sequence gap at the access unit boundary must hold the unit for the window"
        );
        assert_eq!(assembler.dropped(), 0);
        assert!(
            assembler
                .push_at(
                    packet(3_000, 203, true, second.to_vec()),
                    base + REORDER_WINDOW + Duration::from_millis(1),
                )
                .is_some(),
            "the following access unit is still delivered after the gap is written off"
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
    fn a_reordered_packet_across_the_access_unit_boundary_is_not_a_loss() {
        // AU1 的 marker（11）晚于 AU2 的包（12）到达；窗口内补齐后两帧都要交出来。
        let first = [IDR_HEADER, 0x11, 0x22];
        let first_tail = [0x41, 0x33, 0x44];
        let second = [IDR_HEADER, 0x55, 0x66];

        let base = Instant::now();
        let mut assembler = AuAssembler::new();
        assert!(
            assembler
                .push_at(packet(1_000, 10, false, first.to_vec()), base)
                .is_none()
        );
        assert!(
            assembler
                .push_at(
                    packet(2_000, 12, true, second.to_vec()),
                    base + Duration::from_millis(1),
                )
                .is_none(),
            "the next access unit waits while the previous marker is missing"
        );
        let au = assembler
            .push_at(
                packet(1_000, 11, true, first_tail.to_vec()),
                base + Duration::from_millis(20),
            )
            .expect("the reordered marker completes the first access unit");
        let mut expected = annex_b(&first);
        expected.extend_from_slice(&annex_b(&first_tail));
        assert_eq!(au, expected);
        assert_eq!(
            assembler.dropped(),
            0,
            "reordering across the boundary is not a loss"
        );

        // 已暂存的 AU2 在下一包到达时按序交付。
        let next = assembler
            .push_at(
                packet(3_000, 13, true, second.to_vec()),
                base + Duration::from_millis(21),
            )
            .expect("the buffered second access unit is delivered in order");
        assert_eq!(next, annex_b(&second));
        assert_eq!(assembler.dropped(), 0);
    }

    #[test]
    fn duplicate_and_late_packets_inside_the_window_do_not_duplicate_an_access_unit() {
        let mut nal = Vec::with_capacity(9);
        nal.push(IDR_HEADER);
        nal.extend_from_slice(&[0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);
        let payloads = fu_a_payloads(&nal, 2);
        assert_eq!(payloads.len(), 4, "need four fragments");

        let base = Instant::now();
        let mut assembler = AuAssembler::new();
        assert!(
            assembler
                .push_at(packet(5_000, 30, false, payloads[0].clone()), base,)
                .is_none()
        );
        assert!(
            assembler
                .push_at(
                    packet(5_000, 32, false, payloads[2].clone()),
                    base + Duration::from_millis(1),
                )
                .is_none()
        );
        // 重复的 32 到达窗口内：不能再占一份，也不能影响后续拼帧。
        assert!(
            assembler
                .push_at(
                    packet(5_000, 32, false, payloads[2].clone()),
                    base + Duration::from_millis(2),
                )
                .is_none()
        );
        assert!(
            assembler
                .push_at(
                    packet(5_000, 33, true, payloads[3].clone()),
                    base + Duration::from_millis(3),
                )
                .is_none()
        );
        let au = assembler
            .push_at(
                packet(5_000, 31, false, payloads[1].clone()),
                base + Duration::from_millis(30),
            )
            .expect("the gap is filled and the frame is delivered exactly once");
        assert_eq!(au, annex_b(&nal));

        // 交付后的重复/迟到包不能再产生一帧。
        assert!(
            assembler
                .push_at(
                    packet(5_000, 31, false, payloads[1].clone()),
                    base + Duration::from_millis(31),
                )
                .is_none(),
            "a duplicate of a delivered packet must be ignored"
        );
        assert!(
            assembler
                .push_at(
                    packet(5_000, 33, true, payloads[3].clone()),
                    base + Duration::from_millis(32),
                )
                .is_none(),
            "a late duplicate must not republish the access unit"
        );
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
