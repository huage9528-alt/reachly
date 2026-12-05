//! 剪贴板纯逻辑测试：`should_send` 真值表、UTF-16 解码与 1 MiB 上限。
//!
//! 这些测试只操作内存：不打开、不读取、不写入真实剪贴板，也不依赖桌面会话。

use reachly_input_win::{
    Clipboard, ClipboardStage, InputError, MAX_CLIP_BYTES, decode_text, should_send,
};

/// 把 UTF-16 码元按小端序摊平成 `CF_UNICODETEXT` 的字节缓冲。
fn utf16_bytes(units: &[u16]) -> Vec<u8> {
    units.iter().flat_map(|unit| unit.to_le_bytes()).collect()
}

/// 一段文本加结尾 NUL 的 `CF_UNICODETEXT` 字节缓冲。
fn text_bytes(text: &str) -> Vec<u8> {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0);
    utf16_bytes(&units)
}

#[test]
fn should_send_follows_the_full_truth_table() {
    // own_sequence / current / last_applied 各取 0（未设置）与两个普通值，
    // 逐一比对公式：current 非 0 且不等于「自己刚写的」和「刚应用过的」。
    for own_sequence in 0..=2u32 {
        for current in 0..=2u32 {
            for last_applied in 0..=2u32 {
                let expected = current != 0 && current != own_sequence && current != last_applied;
                assert_eq!(
                    should_send(own_sequence, current, last_applied),
                    expected,
                    "own={own_sequence} current={current} applied={last_applied}"
                );
            }
        }
    }
}

#[test]
fn should_send_skips_our_own_write() {
    // 本机刚写出去的序列号不该被当成别人的变化再发一遍。
    assert!(!should_send(42, 42, 0));
    assert!(!should_send(42, 42, 7));
}

#[test]
fn should_send_skips_text_we_already_applied_from_the_remote() {
    // last_applied == 0 表示还没应用过任何远端文本；非 0 时必须跳过它。
    assert!(should_send(0, 21, 0));
    assert!(!should_send(0, 21, 21));
    assert!(!should_send(20, 21, 21));
}

#[test]
fn should_send_skips_the_zero_sequence() {
    // GetClipboardSequenceNumber 返回 0 表示系统不提供序列号（例如无交互桌面），
    // 不能据此判断变化。
    assert!(!should_send(0, 0, 0));
    assert!(!should_send(5, 0, 0));
}

#[test]
fn should_send_accepts_a_fresh_sequence() {
    assert!(should_send(10, 11, 0));
    assert!(should_send(10, 12, 11));
    assert!(should_send(0, u32::MAX, 0));
}

#[test]
fn decode_text_reads_utf16_little_endian() {
    assert_eq!(
        decode_text(&text_bytes("hello"), MAX_CLIP_BYTES),
        Ok(Some("hello".to_string()))
    );
    assert_eq!(
        decode_text(&text_bytes("你好，Reachly"), MAX_CLIP_BYTES),
        Ok(Some("你好，Reachly".to_string()))
    );
}

#[test]
fn decode_text_stops_at_an_embedded_nul() {
    // "ab\0cd\0"：CF_UNICODETEXT 的结尾 NUL 生效，后面的脏数据必须忽略。
    let units = [
        u16::from(b'a'),
        u16::from(b'b'),
        0,
        u16::from(b'c'),
        u16::from(b'd'),
        0,
    ];
    assert_eq!(
        decode_text(&utf16_bytes(&units), MAX_CLIP_BYTES),
        Ok(Some("ab".to_string()))
    );
}

#[test]
fn decode_text_handles_a_surrogate_pair() {
    // U+1F600 在 UTF-16 里是两个代理项，必须还原成一个字符而不是两个替换符。
    let bytes = text_bytes("a😀b");
    assert_eq!(
        decode_text(&bytes, MAX_CLIP_BYTES),
        Ok(Some("a😀b".to_string()))
    );
}

#[test]
fn decode_text_replaces_a_lone_surrogate_instead_of_failing() {
    // 第三方程序可以往剪贴板塞非法 UTF-16；读取必须降级为 U+FFFD，而不是报错或 panic。
    let units = [0xD800, u16::from(b'x'), 0];
    assert_eq!(
        decode_text(&utf16_bytes(&units), MAX_CLIP_BYTES),
        Ok(Some("\u{FFFD}x".to_string()))
    );

    let units_only_surrogate = [0xDC00, 0];
    assert_eq!(
        decode_text(&utf16_bytes(&units_only_surrogate), MAX_CLIP_BYTES),
        Ok(Some("\u{FFFD}".to_string()))
    );
}

#[test]
fn decode_text_ignores_an_odd_trailing_byte() {
    // 截断的 UTF-16 缓冲（理论上是脏数据）不能让解码 panic，尾部半个码元直接丢弃。
    let mut bytes = text_bytes("hi");
    bytes.push(0);
    assert_eq!(
        decode_text(&bytes, MAX_CLIP_BYTES),
        Ok(Some("hi".to_string()))
    );
}

#[test]
fn decode_text_returns_none_for_empty_content() {
    assert_eq!(decode_text(&[], MAX_CLIP_BYTES), Ok(None));
    assert_eq!(decode_text(&text_bytes(""), MAX_CLIP_BYTES), Ok(None));
    assert_eq!(decode_text(&utf16_bytes(&[0, 0]), MAX_CLIP_BYTES), Ok(None));
}

#[test]
fn decode_text_enforces_the_utf8_byte_cap() {
    let bytes = text_bytes("abc");

    assert_eq!(
        decode_text(&bytes, 3),
        Ok(Some("abc".to_string())),
        "恰好等于上限允许"
    );
    assert!(
        matches!(
            decode_text(&bytes, 2),
            Err(InputError::ClipboardTooLarge { len: 3, max: 2 })
        ),
        "超出上限必须返回带长度的类型化错误"
    );
}

#[test]
fn the_cap_counts_utf8_bytes_not_utf16_units() {
    // '中' 在 UTF-16 里占 1 个码元、在 UTF-8 里占 3 字节：上限按 UTF-8 算。
    let bytes = text_bytes("中中");

    assert_eq!(decode_text(&bytes, 6), Ok(Some("中中".to_string())));
    assert!(matches!(
        decode_text(&bytes, 5),
        Err(InputError::ClipboardTooLarge { len: 6, max: 5 })
    ));
}

#[test]
fn the_cap_is_one_mib_of_utf8() {
    assert_eq!(MAX_CLIP_BYTES, 1024 * 1024);

    let exact = text_bytes(&"a".repeat(MAX_CLIP_BYTES));
    assert_eq!(
        decode_text(&exact, MAX_CLIP_BYTES),
        Ok(Some("a".repeat(MAX_CLIP_BYTES)))
    );

    let over = text_bytes(&"a".repeat(MAX_CLIP_BYTES + 1));
    assert!(matches!(
        decode_text(&over, MAX_CLIP_BYTES),
        Err(InputError::ClipboardTooLarge {
            max: MAX_CLIP_BYTES,
            ..
        })
    ));
}

#[test]
fn oversized_text_is_rejected_with_a_typed_error() {
    // 只能在内存里断言错误种类；「拒绝发生在打开剪贴板之前」由实现顺序保证，
    // 测试无法观察（打开真实剪贴板也不是本测试集允许做的事）。
    let mut clipboard = Clipboard::new();
    let oversized = "a".repeat(MAX_CLIP_BYTES + 1);

    let error = clipboard
        .write_text(&oversized)
        .expect_err("over the cap must fail");

    assert!(
        matches!(
            error,
            InputError::ClipboardTooLarge {
                len,
                max: MAX_CLIP_BYTES
            } if len == MAX_CLIP_BYTES + 1
        ),
        "unexpected error: {error:?}"
    );
}

#[test]
fn text_with_an_interior_nul_is_rejected_with_a_typed_error() {
    // 接收方读到第一个 NUL 就停；写出内嵌 NUL 会让往返静默截断，必须在写之前拒绝。
    let mut clipboard = Clipboard::new();

    let error = clipboard
        .write_text("ab\0cd")
        .expect_err("interior NUL must fail");

    assert!(
        matches!(error, InputError::ClipboardInteriorNul { offset: 2 }),
        "unexpected error: {error:?}"
    );
}

#[test]
fn clipboard_stage_names_match_the_win32_calls() {
    let stages = [
        (ClipboardStage::GetData, "GetClipboardData"),
        (ClipboardStage::Empty, "EmptyClipboard"),
        (ClipboardStage::Allocate, "GlobalAlloc"),
        (ClipboardStage::Lock, "GlobalLock"),
        (ClipboardStage::SetData, "SetClipboardData"),
    ];

    for (stage, name) in stages {
        assert_eq!(stage.to_string(), name);
    }
}

#[test]
fn clipboard_errors_name_the_failure_and_keep_the_code() {
    // 错误映射不需要真实剪贴板：直接构造 Win32 错误码，断言日志里会出现的文字。
    assert_eq!(
        InputError::ClipboardTooLarge {
            len: MAX_CLIP_BYTES + 1,
            max: MAX_CLIP_BYTES,
        }
        .to_string(),
        format!(
            "clipboard text is {} bytes, over the {}-byte limit",
            MAX_CLIP_BYTES + 1,
            MAX_CLIP_BYTES
        )
    );
    assert_eq!(
        InputError::ClipboardInteriorNul { offset: 2 }.to_string(),
        "clipboard text contains an interior NUL at byte 2"
    );
    assert_eq!(
        InputError::ClipboardOpen { code: 5 }.to_string(),
        "OpenClipboard failed (win32 error 5)"
    );
    assert_eq!(
        InputError::ClipboardRead {
            stage: ClipboardStage::Lock,
            code: 1418,
        }
        .to_string(),
        "clipboard read failed at GlobalLock (win32 error 1418)"
    );
    assert_eq!(
        InputError::ClipboardWrite {
            stage: ClipboardStage::SetData,
            code: 0,
        }
        .to_string(),
        "clipboard write failed at SetClipboardData (win32 error 0)"
    );
}
