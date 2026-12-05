//! Windows 剪贴板：文本读写、序列号与回环防护的纯逻辑。
//!
//! 两端（agent / controller）用同一份实现同步本机剪贴板里的文字。推荐的轮询顺序：
//!
//! 1. `let before = clipboard.sequence();` —— 先取快照；
//! 2. [`should_send`] 通过时再 [`Clipboard::read_text`]；
//! 3. 读到文本后先发送，再把 `own_sequence` 更新为 `before`。
//!
//! `own_sequence` 必须是**读取之前**的快照：如果用户恰好在快照与读取之间又复制了
//! 一次，下一次轮询会发现更新的序列号并再发一次——重复发送无害；反过来先读后取
//! 序列号，会把这次复制永久记成「自己写的」而漏发。
//!
//! 只支持 `CF_UNICODETEXT`（spec §3.5 的 MVP 范围）：图片、HTML 等格式读出来是
//! `None`，不会当作文本同步。回环防护靠 `GetClipboardSequenceNumber`：Windows 没有
//! 「这次变化是谁写的」的可靠标记，而每次 `EmptyClipboard` + `SetClipboardData` 都会
//! 让序列号前进，所以调用方记住「自己刚发送的序列号」和「刚应用过的远端序列号」，
//! 交给 [`should_send`] 判断即可。
//!
//! 剪贴板是全局独占资源：被别的进程占着时 `OpenClipboard` 会失败。本模块**不在**
//! 内部等待重试，而是立刻返回 [`InputError::ClipboardOpen`]；调用方按自己的轮询
//! 节奏稍后重试，别让同步线程在这里阻塞。

use std::mem::size_of;

use tracing::debug;
use windows::Win32::Foundation::{GetLastError, GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};

use crate::error::{ClipboardStage, InputError};

/// 单条同步文本的上限（UTF-8 字节）。spec §3.5：剪贴板文本 ≤ 1MB/条。
pub const MAX_CLIP_BYTES: usize = 1024 * 1024;

/// `CF_UNICODETEXT` 的格式号。
///
/// windows crate 把这个常量放在 `Win32_System_Ole` 下（与 OLE 剪贴板 API 同
/// 模块），这里只用这一个常量，不值得为它打开整个 OLE 模块；13 是 Win32
/// 头文件里固定的 ABI 值。
const CF_UNICODETEXT: u32 = 13;

/// 本机剪贴板的文本访问入口。
///
/// 没有内部状态：`&mut self` 只是表达「同一时刻只应有一个使用者」，序列号的
/// 记账由调用方持有（[`Self::write_text`] 返回写入后的序列号）。
#[derive(Debug, Default)]
pub struct Clipboard;

impl Clipboard {
    /// 创建一个剪贴板访问器。不打开剪贴板。
    pub fn new() -> Self {
        Self
    }

    /// 当前剪贴板的序列号，**不打开剪贴板**。
    ///
    /// 内容每变化一次系统就把它加一；`0` 表示系统不提供序列号（例如没有交互
    /// 桌面），此时无法判断变化。
    pub fn sequence(&self) -> u32 {
        // SAFETY: GetClipboardSequenceNumber 不带参数、不访问调用方内存，可以在
        // 不打开剪贴板的情况下查询。
        unsafe { GetClipboardSequenceNumber() }
    }

    /// 读取剪贴板文本。
    ///
    /// 没有 `CF_UNICODETEXT` 内容或文本为空时返回 `Ok(None)`（这是真正的「没有文本」）。
    /// `GetClipboardData` 在格式已存在却拿不到句柄时返回 [`InputError::ClipboardRead`]
    /// （`stage = GetData`），调用方应把它当瞬时失败、保留内容并在下一轮重试；超过
    /// [`MAX_CLIP_BYTES`] 返回 [`InputError::ClipboardTooLarge`]。
    pub fn read_text(&mut self) -> Result<Option<String>, InputError> {
        let _guard = ClipboardGuard::open()?;

        // SAFETY: 剪贴板已由 guard 打开；IsClipboardFormatAvailable 只接收格式号，
        // 不访问内存。返回 Err 表示当前剪贴板里没有该格式，不是系统故障。
        if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) }.is_err() {
            return Ok(None);
        }

        // SAFETY: guard 保证本线程持有剪贴板，且上面刚确认 CF_UNICODETEXT 存在。
        // 返回的 HANDLE 归剪贴板系统所有，我们只在 guard 存活期间读取它。
        let handle = match unsafe { GetClipboardData(CF_UNICODETEXT) } {
            Ok(handle) => handle,
            Err(_) => {
                // SAFETY: GetLastError 只读取当前线程的错误码，不访问内存。
                let code = unsafe { GetLastError() }.0;
                // 格式刚查到时仍可能拿不到句柄：所有者卡住、延迟渲染（delayed
                // rendering）等。这是**瞬时失败**，不是「剪贴板里没有文本」：必须返回
                // 错误，让调用方保留内容并在下一轮重试，否则这次文本会被 ack 后永久
                // 丢掉（M4 终审 finding 2）。
                debug!(
                    code,
                    "GetClipboardData returned no handle for CF_UNICODETEXT"
                );
                return Err(InputError::ClipboardRead {
                    stage: ClipboardStage::GetData,
                    code,
                });
            }
        };

        // SAFETY: handle 是刚取到的有效全局内存句柄；GlobalSize 只查询大小。
        let size = unsafe { GlobalSize(HGLOBAL(handle.0)) };
        // GlobalSize 对空文本返回 0，查询失败也返回 0：两种情况下都没有可读文本。
        if size == 0 {
            return Ok(None);
        }

        // 每个 UTF-16 码元至少产生 1 个 UTF-8 字节，所以下界已经超限时无需锁定并
        // 扫描一个可能上百 MB 的缓冲区；`+ 1` 把边界留给下面的精确解码判断。
        if exceeds_cap_from_utf16_bytes(size, MAX_CLIP_BYTES) {
            return Err(InputError::ClipboardTooLarge {
                // 可证明的下界（码元数），不是精确的 UTF-8 字节数。
                len: size / size_of::<u16>(),
                max: MAX_CLIP_BYTES,
            });
        }

        // SAFETY: 同一个有效句柄，GlobalLock 返回可读指针或 NULL。
        let locked = unsafe { GlobalLock(HGLOBAL(handle.0)) };
        if locked.is_null() {
            // SAFETY: GetLastError 只读取当前线程的错误码，不访问内存。
            let code = unsafe { GetLastError() }.0;
            return Err(InputError::ClipboardRead {
                stage: ClipboardStage::Lock,
                code,
            });
        }

        // SAFETY: GlobalLock 返回非空指针，`size` 是同一句柄的 GlobalSize 字节数，
        // 内存在 GlobalUnlock 之前保持有效；只读访问。
        let bytes = unsafe { std::slice::from_raw_parts(locked.cast::<u8>(), size) };
        let decoded = decode_text(bytes, MAX_CLIP_BYTES);

        // SAFETY: 与上面的 GlobalLock 成对；`bytes` 在解锁后不再使用，解码结果是
        // 拥有所有权的 String。GlobalUnlock 在锁计数归零时返回 FALSE + NO_ERROR，
        // 这是正常路径，所以故意忽略返回值。
        let _ = unsafe { GlobalUnlock(HGLOBAL(handle.0)) };

        decoded
    }

    /// 把文本写入剪贴板（`CF_UNICODETEXT`），返回写入后的序列号。
    ///
    /// 超过 [`MAX_CLIP_BYTES`] 或含内嵌 NUL 的文本会在打开剪贴板之前被拒绝。
    /// 分配与填充都发生在 `EmptyClipboard` 之前，所以分配/锁定/清空失败时用户
    /// 原有内容不变。唯一会丢内容的情况是 `SetClipboardData` 失败——此时剪贴板
    /// 已被清空，函数返回错误，调用方应把它当作「内容已丢失」而非「未改动」。
    pub fn write_text(&mut self, text: &str) -> Result<u32, InputError> {
        if text.len() > MAX_CLIP_BYTES {
            return Err(InputError::ClipboardTooLarge {
                len: text.len(),
                max: MAX_CLIP_BYTES,
            });
        }
        // 接收方读到第一个 NUL 就停；若允许写出内嵌 NUL，往返会静默截断。
        if let Some(offset) = text.find('\0') {
            return Err(InputError::ClipboardInteriorNul { offset });
        }

        let _guard = ClipboardGuard::open()?;

        // 先分配并填好内存、最后才清空剪贴板：这样分配/锁定失败都不会丢掉用户
        // 现有的剪贴板内容。CF_UNICODETEXT 要 UTF-16 码元加结尾 NUL；`text` 已被
        // 上限约束，缓冲区最多 2 MiB + 2 字节（1 MiB 文本加结尾 NUL），不会溢出。
        let units = text.encode_utf16().count() + 1;
        let bytes = units * size_of::<u16>();

        // SAFETY: 只分配内存、不访问调用方数据；SetClipboardData 要求可移动
        // 全局内存（GMEM_MOVEABLE）。
        let handle = match unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) } {
            Ok(handle) => handle,
            Err(_) => {
                // SAFETY: GetLastError 只读取当前线程的错误码，不访问内存。
                let code = unsafe { GetLastError() }.0;
                return Err(InputError::ClipboardWrite {
                    stage: ClipboardStage::Allocate,
                    code,
                });
            }
        };

        // SAFETY: handle 是刚分配的有效全局内存，GlobalLock 返回可写指针或 NULL。
        let locked = unsafe { GlobalLock(handle) };
        if locked.is_null() {
            // SAFETY: GetLastError 只读取当前线程的错误码，不访问内存。
            let code = unsafe { GetLastError() }.0;
            // SAFETY: 分配后句柄仍归我们，用 GlobalFree 归还；先读错误码再释放，
            // 避免 GlobalFree 覆盖 GlobalLock 的错误码。
            let _ = unsafe { GlobalFree(Some(handle)) };
            return Err(InputError::ClipboardWrite {
                stage: ClipboardStage::Lock,
                code,
            });
        }

        // SAFETY: 分配了 `bytes` 字节，正好容纳 `units` 个码元；`write_unaligned`
        // 不要求 u16 对齐，每个下标都在分配范围内。
        for (index, unit) in text.encode_utf16().chain(std::iter::once(0)).enumerate() {
            unsafe { locked.cast::<u16>().add(index).write_unaligned(unit) };
        }

        // SAFETY: 与上面的 GlobalLock 成对。FALSE + NO_ERROR 表示锁计数归零（正常
        // 路径），真正的失败也不影响把所有权交给系统，所以故意忽略返回值。
        let _ = unsafe { GlobalUnlock(handle) };

        // 数据已就绪，现在才允许清空旧内容。EmptyClipboard 失败时剪贴板保持原样，
        // 只归还我们自己的缓冲。
        // SAFETY: guard 保证本线程持有剪贴板；EmptyClipboard 不带参数，只清空内容。
        if unsafe { EmptyClipboard() }.is_err() {
            // SAFETY: GetLastError 只读取当前线程的错误码，不访问内存。
            let code = unsafe { GetLastError() }.0;
            // SAFETY: 句柄尚未交给系统，仍由本函数负责释放。
            let _ = unsafe { GlobalFree(Some(handle)) };
            return Err(InputError::ClipboardWrite {
                stage: ClipboardStage::Empty,
                code,
            });
        }

        // SAFETY: handle 是已填好的可移动全局内存。SetClipboardData 成功后所有权
        // 归系统，不得再 GlobalFree；失败时仍归我们，必须释放（此时剪贴板已空）。
        match unsafe { SetClipboardData(CF_UNICODETEXT, Some(HANDLE(handle.0))) } {
            Ok(_) => {
                // SAFETY: 剪贴板已由本线程持有并写入，其他进程无法在此期间改动，
                // 这里读到的就是本次写入后的序列号。
                Ok(unsafe { GetClipboardSequenceNumber() })
            }
            Err(_) => {
                // SAFETY: GetLastError 只读取当前线程的错误码，不访问内存。
                let code = unsafe { GetLastError() }.0;
                // SAFETY: 上面释放的是本函数分配、尚未交给系统的句柄。
                let _ = unsafe { GlobalFree(Some(handle)) };
                Err(InputError::ClipboardWrite {
                    stage: ClipboardStage::SetData,
                    code,
                })
            }
        }
    }
}

/// 判断轮询到的剪贴板序列号是否应该同步出去。
///
/// - `own_sequence`：本机最近一次**发送**出去的内容对应的序列号；它必须是
///   [`Clipboard::read_text`] **之前**用 [`Clipboard::sequence`] 取的快照
///   （`0` = 还没发送过）。先读后取会把读取期间的新复制误记成自己写的而漏发。
/// - `current`：[`Clipboard::sequence`] 现在读到的值。
/// - `last_applied`：最近一次把远端文本写进本机剪贴板后得到的序列号；`0` 表示
///   还没应用过远端文本。
///
/// 与任一已知序列号相等都说明这次变化没有新内容可发；`current == 0` 表示系统不
/// 提供序列号（例如无交互桌面），无法判断变化，宁可不发。
pub fn should_send(own_sequence: u32, current: u32, last_applied: u32) -> bool {
    current != 0 && current != own_sequence && current != last_applied
}

/// `CF_UNICODETEXT` 的字节数是否已可证明超过 UTF-8 上限。
///
/// 每个 UTF-16 码元至少产生 1 个 UTF-8 字节，因此 `size > (max_bytes + 1) * 2`
/// 时无需解码就能判定超限；恰好 `(max_bytes + 1) * 2` 的边界留给[`decode_text`]
/// 做精确判断（缓冲最多 2 MiB + 2 字节，扫描成本有界）。
const fn exceeds_cap_from_utf16_bytes(size: usize, max_bytes: usize) -> bool {
    size > (max_bytes + 1) * size_of::<u16>()
}

/// 把 `CF_UNICODETEXT` 的字节缓冲解成文本。
///
/// `bytes` 是锁定后的全局内存原始字节（小端 UTF-16），遇第一个 NUL 码元停止；
/// 空内容返回 `Ok(None)`。`max_bytes` 是解码后 UTF-8 的字节上限，超过时返回
/// [`InputError::ClipboardTooLarge`]；生产路径传 [`MAX_CLIP_BYTES`]。
///
/// 先流式算 UTF-8 长度再决定是否分配，超限的大文本不会被整体解码进内存。奇数
/// 尾部字节被忽略（`CF_UNICODETEXT` 的大小总是偶数，这里只是不让脏数据触发
/// panic）；孤立的 UTF-16 代理项按 `U+FFFD` 处理，第三方程序写坏剪贴板也不会让
/// 读取失败。
pub fn decode_text(bytes: &[u8], max_bytes: usize) -> Result<Option<String>, InputError> {
    // 每次调用重新构造迭代器：先算长度，再在确认不超限后真正解码。
    let units = || {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .take_while(|&unit| unit != 0)
    };

    let utf8_len: usize = char::decode_utf16(units())
        .map(|decoded| decoded.unwrap_or(char::REPLACEMENT_CHARACTER).len_utf8())
        .sum();
    if utf8_len == 0 {
        return Ok(None);
    }
    if utf8_len > max_bytes {
        return Err(InputError::ClipboardTooLarge {
            len: utf8_len,
            max: max_bytes,
        });
    }

    Ok(Some(
        char::decode_utf16(units())
            .map(|decoded| decoded.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect(),
    ))
}

/// 持有 `OpenClipboard` 期间的所有权，保证任何返回路径都会 `CloseClipboard`。
struct ClipboardGuard;

impl ClipboardGuard {
    /// 打开剪贴板。失败立即返回错误，不在内部等待重试。
    fn open() -> Result<Self, InputError> {
        // SAFETY: OpenClipboard 传 nullptr 表示不关联窗口，只影响当前线程的剪贴板
        // 所有权，不访问调用方内存。
        match unsafe { OpenClipboard(None) } {
            Ok(()) => Ok(Self),
            Err(_) => {
                // SAFETY: GetLastError 只读取当前线程的错误码，不访问内存。
                let code = unsafe { GetLastError() }.0;
                Err(InputError::ClipboardOpen { code })
            }
        }
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: 只有 OpenClipboard 成功的线程能构造本类型，且同一时刻只有一个
        // 实例；CloseClipboard 释放的是本线程的剪贴板所有权，不访问调用方内存。
        let _ = unsafe { CloseClipboard() };
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_CLIP_BYTES, exceeds_cap_from_utf16_bytes};

    #[test]
    fn the_utf16_size_guard_only_rejects_what_it_can_prove() {
        let boundary = (MAX_CLIP_BYTES + 1) * 2;

        assert!(!exceeds_cap_from_utf16_bytes(0, MAX_CLIP_BYTES));
        assert!(
            !exceeds_cap_from_utf16_bytes(boundary, MAX_CLIP_BYTES),
            "边界值留给精确解码判断"
        );
        assert!(
            exceeds_cap_from_utf16_bytes(boundary + 1, MAX_CLIP_BYTES),
            "超过边界一个字节就可以不解码直接拒绝"
        );
    }
}
