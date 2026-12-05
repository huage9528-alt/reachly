//! DPAPI（当前用户范围）原语：设备身份 seed 与固定密码共用。
//!
//! 保护范围是当前 Windows 用户（不传 `CRYPTPROTECT_LOCAL_MACHINE`），读盘失败不会弹 UI
//! （`CRYPTPROTECT_UI_FORBIDDEN`）。DPAPI 分配的缓冲区由 [`DpapiBlob`] 用 `LocalFree` 释放；
//! 明文在调用方用完立即 [`wipe`]。

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::core::PCWSTR;

/// 用当前用户范围的 DPAPI 加密 `plaintext`，返回不透明 blob。
pub(crate) fn protect(plaintext: &[u8], description: PCWSTR) -> Result<Vec<u8>, String> {
    let length = u32::try_from(plaintext.len())
        .map_err(|_| "the DPAPI payload does not fit a blob".to_owned())?;
    let input = CRYPT_INTEGER_BLOB {
        cbData: length,
        pbData: plaintext.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` points at `plaintext` for `length` bytes and outlives the call; `output` is
    // a valid, zeroed out-parameter. `CRYPTPROTECT_UI_FORBIDDEN` keeps DPAPI from showing a UI in
    // this process, and no `CRYPTPROTECT_LOCAL_MACHINE` keeps the key user-scoped. DPAPI only
    // reads `input` and writes `output`; `DpapiBlob` owns what it allocates.
    let result = unsafe {
        CryptProtectData(
            &raw const input,
            description,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &raw mut output,
        )
    };
    let output = DpapiBlob(output);
    result.map_err(|error| format!("CryptProtectData failed: {error}"))?;
    let length = output.0.cbData as usize;
    if length == 0 || output.0.pbData.is_null() {
        return Ok(Vec::new());
    }
    // SAFETY: on success DPAPI set `pbData` to a readable buffer of `cbData` bytes (the length is
    // non-zero and the pointer checked non-null above) that stays valid until the owning
    // `DpapiBlob` is dropped, which happens after this copy.
    let protected = unsafe { std::slice::from_raw_parts(output.0.pbData, length) }.to_vec();
    Ok(protected)
}

/// 解密一个由 [`protect`] 在同一个用户范围里生成的 DPAPI blob。
pub(crate) fn unprotect(blob: &[u8]) -> Result<Vec<u8>, String> {
    let length = u32::try_from(blob.len()).map_err(|_| "the DPAPI blob is too large".to_owned())?;
    let input = CRYPT_INTEGER_BLOB {
        cbData: length,
        pbData: blob.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` points at `blob` for `length` bytes and outlives the call; `output` is a
    // valid, zeroed out-parameter. The description out-parameter is `None`, so DPAPI allocates no
    // second buffer. Decryption stays in the current-user scope, matching [`protect`].
    let result = unsafe {
        CryptUnprotectData(
            &raw const input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &raw mut output,
        )
    };
    let output = DpapiBlob(output);
    result.map_err(|error| format!("CryptUnprotectData failed: {error}"))?;
    // A successful call with no payload is possible in principle (and `pbData` may then be null);
    // `from_raw_parts(null, 0)` is UB, and there is nothing to copy or wipe.
    let length = output.0.cbData as usize;
    if length == 0 || output.0.pbData.is_null() {
        return Ok(Vec::new());
    }
    // SAFETY: on success DPAPI set `pbData` to a readable buffer of `cbData` bytes (the length is
    // non-zero and the pointer is checked non-null above) that stays valid until the owning
    // `DpapiBlob` is dropped, which happens after this copy.
    let plaintext = unsafe { std::slice::from_raw_parts(output.0.pbData, length) }.to_vec();
    // The DPAPI buffer held the plaintext; `LocalFree` alone would leave it in freed heap memory,
    // so zero it while `DpapiBlob` still owns it. The `Vec` copy is wiped by the caller.
    // SAFETY: same buffer and length as the slice above; `DpapiBlob` is the only owner and does
    // not read the bytes again before its `Drop` only frees the memory.
    unsafe { std::ptr::write_bytes(output.0.pbData, 0, length) };
    Ok(plaintext)
}

/// Overwrite a buffer that held a plaintext secret.
///
/// `black_box` keeps the write observable so the optimizer cannot drop it as a dead store right
/// before the buffer's last use.
pub(crate) fn wipe(bytes: &mut [u8]) {
    bytes.fill(0);
    std::hint::black_box(bytes);
}

/// The sibling temp path used for the atomic replace; the process id keeps two concurrent
/// writers in the same directory from sharing it.
pub(crate) fn temporary_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map_or_else(std::ffi::OsString::new, |name| name.to_os_string());
    name.push(format!(".{}.tmp", std::process::id()));
    path.with_file_name(name)
}

/// Owns a buffer allocated by DPAPI and frees it with `LocalFree` on every exit path.
struct DpapiBlob(CRYPT_INTEGER_BLOB);

impl Drop for DpapiBlob {
    fn drop(&mut self) {
        if !self.0.pbData.is_null() {
            // SAFETY: `pbData`/`cbData` describe the buffer DPAPI allocated with LocalAlloc on a
            // successful CryptProtectData/CryptUnprotectData call; `LocalFree` is its documented
            // deallocator. This `DpapiBlob` is the only owner (the buffer is never aliased after
            // construction), and `Drop` runs exactly once, so there is no double free.
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.0.pbData.cast())));
            }
        }
    }
}
