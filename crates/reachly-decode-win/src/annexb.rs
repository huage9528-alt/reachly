//! Annex-B 字节流扫描与 NAL 头解析。
//!
//! H.264 码流以起始码分隔 NAL 单元，起始码有两种写法：三字节 `00 00 01` 与四字节
//! `00 00 00 01`。编码器可以混用两种写法，所以扫描只认 `00 00 01`，并把它前面紧邻的
//! 那个 `00`（如果存在）也算作起始码的一部分——等价于把四字节起始码整体识别出来。
//! 这样切出的 NAL 载荷里不会混入起始码的零字节。
//!
//! 本模块只做纯字节运算：不碰 Media Foundation、不碰 GPU，因此可以脱离设备单测。

use crate::error::DecodeError;

/// 三字节起始码。四字节起始码由「前一个零字节 + 本起始码」识别。
const START_CODE: [u8; 3] = [0x00, 0x00, 0x01];

/// `nal_unit_type`：序列参数集（SPS）。
pub const NAL_TYPE_SPS: u8 = 7;
/// `nal_unit_type`：图像参数集（PPS）。
pub const NAL_TYPE_PPS: u8 = 8;
/// `nal_unit_type`：IDR 切片（关键帧）。
pub const NAL_TYPE_IDR: u8 = 5;

/// 按起始码切分 Annex-B 字节流，返回每个 NAL 单元的载荷（**不含**起始码）。
///
/// - 空输入返回 [`DecodeError::EmptyAccessUnit`]：一个 access unit 至少得有一个字节。
/// - 找不到任何起始码（或只有起始码、没有载荷）返回 [`DecodeError::NoNalUnits`]：
///   解码器不能把来路不明的字节喂给 MFT。
/// - 首个起始码之前的字节会被忽略（它们不是 NAL 数据）。
/// - NAL 载荷内部出现 `00 00 0x`（`x != 1`）不会被误判为起始码。
///
/// 调用方（解码热路径）应改用不分配内存的 [`validate_access_unit`]；本函数用于需要
/// 逐个 NAL 检查类型（例如诊断或测试）的场景。
pub fn split_annex_b(data: &[u8]) -> Result<Vec<&[u8]>, DecodeError> {
    if data.is_empty() {
        return Err(DecodeError::EmptyAccessUnit);
    }
    let mut nals = Vec::new();
    walk_nal_ranges(data, |start, end| nals.push(&data[start..end]));
    if nals.is_empty() {
        return Err(DecodeError::NoNalUnits);
    }
    Ok(nals)
}

/// 校验一个 access unit 是「非空、且至少含一个非空 NAL 单元」的 Annex-B 字节流。
///
/// 与 [`split_annex_b`] 判定相同，但不分配 `Vec`：解码热路径每帧都会调用。
pub fn validate_access_unit(data: &[u8]) -> Result<(), DecodeError> {
    if data.is_empty() {
        return Err(DecodeError::EmptyAccessUnit);
    }
    let mut nals = 0usize;
    walk_nal_ranges(data, |_, _| nals += 1);
    if nals == 0 {
        return Err(DecodeError::NoNalUnits);
    }
    Ok(())
}

/// 从 NAL 单元头取出 `nal_unit_type`（H.264 7.4.1：首字节低 5 位）。
///
/// 空载荷返回 `None`（不存在这样的 NAL）。
pub fn nal_unit_type(nal: &[u8]) -> Option<u8> {
    nal.first().map(|header| header & 0x1f)
}

/// 依次访问每个 NAL 载荷的 `[start, end)` 区间。
///
/// 切分规则见模块文档；`split_annex_b` 与 `validate_access_unit` 共用这一份扫描逻辑，
/// 避免两处规则漂移。
fn walk_nal_ranges(data: &[u8], mut visit: impl FnMut(usize, usize)) {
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
            visit(start, prefix_start);
        }
        nal_start = Some(code_at + START_CODE.len());
        search_from = code_at + START_CODE.len();
    }

    if let Some(start) = nal_start
        && start < data.len()
    {
        visit(start, data.len());
    }
}

#[cfg(test)]
mod tests {
    use super::{NAL_TYPE_IDR, NAL_TYPE_PPS, NAL_TYPE_SPS, nal_unit_type, split_annex_b};

    #[test]
    fn leading_bytes_before_the_first_start_code_are_ignored() {
        let data = [0xDE, 0xAD, 0x00, 0x00, 0x01, 0x41, 0x9A];
        let nals = split_annex_b(&data).expect("one nal unit");
        assert_eq!(nals, vec![[0x41, 0x9A]]);
    }

    #[test]
    fn start_code_only_stream_has_no_nal_units() {
        // 传输层绝不会交出这种东西，但解码器不能假定输入可信。
        assert!(split_annex_b(&[0x00, 0x00, 0x01]).is_err());
        assert!(split_annex_b(&[0x00, 0x00, 0x00, 0x01]).is_err());
        assert!(split_annex_b(&[0x00, 0x00, 0x01, 0x00, 0x00, 0x01]).is_err());
    }

    #[test]
    fn nal_types_match_the_h264_header() {
        assert_eq!(nal_unit_type(&[0x67]), Some(NAL_TYPE_SPS));
        assert_eq!(nal_unit_type(&[0x68]), Some(NAL_TYPE_PPS));
        assert_eq!(nal_unit_type(&[0x65]), Some(NAL_TYPE_IDR));
    }
}
