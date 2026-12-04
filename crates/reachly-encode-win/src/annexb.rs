//! Annex-B 字节流扫描。
//!
//! H.264 码流以起始码分隔 NAL 单元，起始码有两种写法：三字节 `00 00 01` 与四字节
//! `00 00 00 01`。编码器可以混用两种写法，所以扫描只认 `00 00 01`，并把紧跟其前的那个
//! `00`（如果存在）也当作起始码的一部分——等价于把四字节起始码整体识别出来。这样切出的
//! NAL 负载里不会混入起始码的零字节。

/// 三字节起始码。
const START_CODE: [u8; 3] = [0x00, 0x00, 0x01];

/// 按起始码切分 Annex-B 字节流，返回每个 NAL 单元的负载（**不含**起始码）。
///
/// - 首个起始码之前的字节会被忽略（它们不是 NAL 数据）。
/// - 只有起始码、没有负载的片段不产生条目。
/// - NAL 负载内部出现 `00 00 0x`（`x != 1`）不会被误判为起始码。
pub fn split_nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut search_from = 0usize;
    let mut nal_start: Option<usize> = None;

    while let Some(offset) = data[search_from..]
        .windows(START_CODE.len())
        .position(|window| window == START_CODE)
    {
        let code_at = search_from + offset;
        // 四字节起始码 `00 00 00 01`：`00 00 01` 前面的那个零也属于起始码。
        let prefix_start = if code_at > 0 && data[code_at - 1] == 0 {
            code_at - 1
        } else {
            code_at
        };
        if let Some(start) = nal_start
            && prefix_start > start
        {
            nals.push(&data[start..prefix_start]);
        }
        nal_start = Some(code_at + START_CODE.len());
        search_from = code_at + START_CODE.len();
    }

    if let Some(start) = nal_start
        && start < data.len()
    {
        nals.push(&data[start..]);
    }
    nals
}

#[cfg(test)]
mod tests {
    use super::split_nal_units;

    #[test]
    fn mixed_start_codes_keep_payload_bytes_intact() {
        // 三字节起始码 + 恰好以 0x00 结尾的负载 + 四字节起始码：结尾的零属于下一个起始码，
        // 不能混进前一个 NAL。
        let data = [0x00, 0x00, 0x01, 0x41, 0x00, 0x00, 0x00, 0x01, 0x67, 0x42];
        let nals = split_nal_units(&data);
        assert_eq!(nals.len(), 2);
        assert_eq!(nals[0], [0x41]);
        assert_eq!(nals[1], [0x67, 0x42]);
    }

    #[test]
    fn bytes_before_the_first_start_code_and_empty_units_are_dropped() {
        let data = [0xDE, 0xAD, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01];
        assert!(split_nal_units(&data).is_empty());
    }
}
