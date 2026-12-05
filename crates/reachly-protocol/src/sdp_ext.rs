//! SDP 内嵌的 Ed25519 签名与公钥属性。
//!
//! 受控端在 offer SDP 末尾追加两行属性：
//!
//! ```text
//! a=x-reachly-sig:<base64>
//! a=x-reachly-pubkey:<base64>
//! ```
//!
//! 签名覆盖 [`sign_payload`] 的返回值，即
//! `session_id 的 UTF-8 字节 || 0x00 || 指纹字符串的 UTF-8 字节`。
//! 公钥是 32 字节 Ed25519 verifying key，签名是 64 字节。
//!
//! # 指纹规整规则
//!
//! [`fingerprint_of_sdp`] 查找第一条 `a=fingerprint:<算法> <值>` 行，
//! 其中 `a=`、属性名与算法名 `sha-256` 都按 ASCII 大小写不敏感匹配，
//! 算法名后必须以空格或 Tab 分隔。返回的值会去掉行尾 CR/LF 与两端
//! 空格/Tab，但**保留十六进制大小写和 `:` 分隔符**，不做无冒号折叠；
//! 值为空则视为该行无效并继续查找下一条。
//!
//! # Base64 与属性语义
//!
//! 属性值使用标准字母表（`A-Z a-z 0-9 + /`）并带 `=` padding。
//! [`parse_attributes`] 取 SDP 中**第一条**匹配属性，要求两个属性都存在、
//! 值为非空且是规范编码的 base64，否则返回 `None`。
//! [`append_attributes`] 采用**替换**语义：先删除 SDP 内已有的
//! `a=x-reachly-sig` 与 `a=x-reachly-pubkey` 行，再在末尾追加新行，
//! 并保证新属性行前是 CRLF。

use crate::identity::{DeviceIdentity, derive_device_id};

/// 签名属性名（不含 `a=` 前缀）。
pub const ATTR_SIG: &str = "x-reachly-sig";
/// 公钥属性名（不含 `a=` 前缀）。
pub const ATTR_PUBKEY: &str = "x-reachly-pubkey";
/// SDP 指纹属性前缀。
pub const ATTR_FINGERPRINT: &str = "a=fingerprint:";

const FINGERPRINT_ALGORITHM: &str = "sha-256";

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// 取 SDP 中第一条 `a=fingerprint:sha-256 <value>` 的指纹值。
///
/// 返回的字符串保留十六进制大小写与 `:` 分隔符，并已去掉行尾 CR/LF
/// 及值两端的空格/Tab；缺失或空值时返回 `None`。
pub fn fingerprint_of_sdp(sdp: &str) -> Option<String> {
    for line in sdp.lines() {
        let line = line.trim_start_matches([' ', '\t']);
        let Some(rest) = strip_prefix_ascii_ci(line, ATTR_FINGERPRINT) else {
            continue;
        };
        let Some(rest) = strip_prefix_ascii_ci(rest, FINGERPRINT_ALGORITHM) else {
            continue;
        };
        let value = rest.trim_start_matches([' ', '\t']);
        if value.len() == rest.len() {
            // 算法名后必须有空白分隔，避免把 "sha-2560" 之类当成指纹行。
            continue;
        }
        let value = value.trim_end_matches([' ', '\t', '\r', '\n']);
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

/// 构造被签名的字节串：`session_id || 0x00 || fingerprint`。
pub fn sign_payload(session_id: &str, fingerprint: &str) -> Vec<u8> {
    let mut payload = Vec::with_capacity(session_id.len() + 1 + fingerprint.len());
    payload.extend_from_slice(session_id.as_bytes());
    payload.push(0);
    payload.extend_from_slice(fingerprint.as_bytes());
    payload
}

/// 在 SDP 末尾追加签名与公钥属性，返回新的 SDP 字符串。
///
/// 已存在的同名属性行会被先删除（替换语义，不会重复追加）；新属性
/// 使用 CRLF 行尾，若原 SDP 没有以 CRLF 结尾会先补齐。
pub fn append_attributes(sdp: &str, signature: &[u8], public_key: &[u8]) -> String {
    let mut out = String::with_capacity(sdp.len() + 128);
    for line in sdp.split_inclusive('\n') {
        let content = line.trim_end_matches(['\r', '\n']);
        if has_attribute(content, ATTR_SIG) || has_attribute(content, ATTR_PUBKEY) {
            continue;
        }
        out.push_str(line);
    }
    ensure_trailing_crlf(&mut out);
    push_attribute(&mut out, ATTR_SIG, &base64_encode(signature));
    push_attribute(&mut out, ATTR_PUBKEY, &base64_encode(public_key));
    out
}

/// 解析 SDP 中的签名与公钥属性，返回 `(signature, public_key)`。
///
/// 任一属性缺失、值为空或 base64 编码不规范时返回 `None`。解析阶段
/// 不限制签名/公钥长度，长度要求由 [`verify_signature`] 检查。
pub fn parse_attributes(sdp: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    let signature = base64_decode(find_attribute(sdp, ATTR_SIG)?)?;
    let public_key = base64_decode(find_attribute(sdp, ATTR_PUBKEY)?)?;
    Some((signature, public_key))
}

/// 校验公钥对 `session_id || 0x00 || fingerprint` 的 Ed25519 签名。
///
/// 公钥不是 32 字节、签名不是 64 字节或公钥不是合法 Ed25519 点时
/// 返回 `false`，不会 panic。
pub fn verify_signature(
    public_key: &[u8],
    session_id: &str,
    fingerprint: &str,
    signature: &[u8],
) -> bool {
    let Ok(key) = <&[u8; 32]>::try_from(public_key) else {
        return false;
    };
    let Ok(signature) = <&[u8; 64]>::try_from(signature) else {
        return false;
    };
    let payload = sign_payload(session_id, fingerprint);
    DeviceIdentity::verify(key, &payload, signature)
}

/// 由公钥派生 9 位设备 ID；公钥不是 32 字节时返回 `None`。
pub fn derive_device_id_of(public_key: &[u8]) -> Option<String> {
    let key = <&[u8; 32]>::try_from(public_key).ok()?;
    Some(derive_device_id(key).as_str().to_string())
}

fn find_attribute<'a>(sdp: &'a str, name: &str) -> Option<&'a str> {
    sdp.lines().find_map(|line| attribute_value(line, name))
}

fn attribute_value<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let line = line.trim_start_matches([' ', '\t']);
    let rest = strip_prefix_ascii_ci(line, "a=")?;
    let (attribute, value) = rest.split_once(':')?;
    if !attribute.eq_ignore_ascii_case(name) {
        return None;
    }
    let value = value.trim_matches([' ', '\t', '\r']);
    if value.is_empty() { None } else { Some(value) }
}

fn has_attribute(line: &str, name: &str) -> bool {
    let line = line.trim_start_matches([' ', '\t']);
    let Some(rest) = strip_prefix_ascii_ci(line, "a=") else {
        return false;
    };
    let Some((attribute, _)) = rest.split_once(':') else {
        return false;
    };
    attribute.eq_ignore_ascii_case(name)
}

fn strip_prefix_ascii_ci<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    let head = input.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        input.get(prefix.len()..)
    } else {
        None
    }
}

fn ensure_trailing_crlf(text: &mut String) {
    if text.ends_with("\r\n") {
        return;
    }
    if text.ends_with(['\n', '\r']) {
        text.pop();
    }
    if !text.is_empty() {
        text.push_str("\r\n");
    }
}

fn push_attribute(out: &mut String, name: &str, value: &str) {
    out.push_str("a=");
    out.push_str(name);
    out.push(':');
    out.push_str(value);
    out.push_str("\r\n");
}

fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let first = u32::from(chunk[0]);
        let second = u32::from(chunk.get(1).copied().unwrap_or(0));
        let third = u32::from(chunk.get(2).copied().unwrap_or(0));
        let combined = (first << 16) | (second << 8) | third;

        out.push(char::from(
            BASE64_ALPHABET[(combined >> 18) as usize & 0x3F],
        ));
        out.push(char::from(
            BASE64_ALPHABET[(combined >> 12) as usize & 0x3F],
        ));
        if chunk.len() > 1 {
            out.push(char::from(BASE64_ALPHABET[(combined >> 6) as usize & 0x3F]));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(BASE64_ALPHABET[combined as usize & 0x3F]));
        } else {
            out.push('=');
        }
    }
    out
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (index, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let is_last = (index + 1) * 4 == bytes.len();
        let first = base64_sextet(chunk[0])?;
        let second = base64_sextet(chunk[1])?;
        match (chunk[2], chunk[3]) {
            (b'=', b'=') => {
                // 末组只剩 1 字节：第二个 6-bit 值的低 4 位必须为 0。
                if !is_last || second & 0x0F != 0 {
                    return None;
                }
                out.push((first << 2) | (second >> 4));
            }
            (b'=', _) => return None,
            (_, b'=') => {
                // 末组只剩 2 字节：第三个 6-bit 值的低 2 位必须为 0。
                if !is_last {
                    return None;
                }
                let third = base64_sextet(chunk[2])?;
                if third & 0x03 != 0 {
                    return None;
                }
                out.push((first << 2) | (second >> 4));
                out.push((second << 4) | (third >> 2));
            }
            _ => {
                let third = base64_sextet(chunk[2])?;
                let fourth = base64_sextet(chunk[3])?;
                out.push((first << 2) | (second >> 4));
                out.push((second << 4) | (third >> 2));
                out.push((third << 6) | fourth);
            }
        }
    }
    Some(out)
}

fn base64_sextet(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}
