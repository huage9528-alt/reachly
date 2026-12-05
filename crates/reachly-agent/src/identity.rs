//! 受控端身份持久化（M6 spec §8）。
//!
//! 受控端的 Ed25519 身份默认是「每次进程启动新生成」（M2 起的短暂身份）。客户端外壳要求
//! 设备 ID 跨重启稳定，所以 `--identity <path>` 会把 32 字节 seed 落盘：
//!
//! - 文件格式：8 字节魔数 [`MAGIC`]（`RCHLK1\0\0`）+ [`CryptProtectData`] 生产的 DPAPI blob；
//! - 保护范围：当前 Windows 用户（不传 `CRYPTPROTECT_LOCAL_MACHINE`），并带
//!   `CRYPTPROTECT_UI_FORBIDDEN`，所以读盘失败时不会弹出任何系统对话框卡住无人值守进程；
//! - 同一用户下的恶意程序仍可解密，这是 spec §8 记录并接受的边界。
//!
//! # 为什么经 trait 注入
//!
//! [`IdentityStore`] 把「读/写 seed」与「用存储组装身份」分开：[`load_or_create`] 是纯逻辑，
//! 测试用 [`MemoryStore`] 就能验证「只生成一次」与「损坏不重建」；只有 [`DpapiStore`] 碰
//! windows API 与文件系统。
//!
//! # 安全约束
//!
//! 明文 seed 只在本模块的局部缓冲里出现：`CryptProtectData` 返回后、`CryptUnprotectData`
//! 拷出 32 字节后都立即 [`wipe`]，不写日志、不进错误信息。DPAPI 分配的 blob 由 [`DpapiBlob`]
//! 的 `Drop` 用 `LocalFree` 释放，任何返回路径都不会泄漏。
//!
//! # 并发
//!
//! 外壳先 `load_or_create` 拿到设备 ID 再拉起引擎，引擎随后读同一个文件（spec §5.2）。两个
//! 进程只读同一个 DPAPI blob 是安全的；写入走「临时文件 + rename」，所以读方永远看不到半截
//! 文件。

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use reachly_protocol::identity::{DeviceId, DeviceIdentity};
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::core::w;

/// 身份文件开头的魔数，用于把「Reachly 身份文件」与其他文件区分开（M6 spec §8）。
pub const MAGIC: [u8; 8] = *b"RCHLK1\0\0";

/// Ed25519 seed 的字节长度（`SigningKey::to_bytes` / `from_bytes`）。
const SEED_LEN: usize = 32;

/// 身份存储的错误。
///
/// 三种失败必须可区分：`Corrupt` 表示已有身份读不出来（调用方要提示「重置身份」，**不能**
/// 静默换 ID），`Io` 是文件系统失败，`Crypto` 是 DPAPI 本身失败（例如用户配置文件不可用）。
#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    /// 已存在的身份无法解析或解密；不得静默重建（spec §8）。
    #[error("the stored device identity is corrupt: {0}")]
    Corrupt(String),

    /// 读写身份文件失败。
    #[error("the device identity file could not be read or written: {0}")]
    Io(String),

    /// DPAPI 调用失败（保护 seed 时），或本地身份生成失败。
    #[error("protecting the device identity failed: {0}")]
    Crypto(String),
}

/// 一个存放设备身份 seed 的存储。
///
/// [`load`](Self::load) 返回 `Ok(None)` 表示「还没有身份」，由 [`load_or_create`] 生成并保存；
/// 返回 `Err` 表示「有身份但不可用」，调用方必须原样上报，不得当作 `None` 处理。
pub trait IdentityStore {
    /// 读出已保存的 seed；`Ok(None)` 仅表示文件/槽位不存在。
    fn load(&self) -> Result<Option<[u8; SEED_LEN]>, IdentityError>;

    /// 保存 seed。实现必须原子替换已存在的文件。
    fn save(&self, seed: &[u8; SEED_LEN]) -> Result<(), IdentityError>;
}

/// 生产实现：DPAPI 保护的文件存储。
///
/// 生产路径是 `%LOCALAPPDATA%\Reachly\identity.key`（由外壳/引擎装配层决定），本类型只认
/// 传入的路径，方便测试与 `--identity` 覆盖。
pub struct DpapiStore {
    path: PathBuf,
}

impl DpapiStore {
    /// Create a store backed by `path` (created on the first [`IdentityStore::save`]).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl IdentityStore for DpapiStore {
    fn load(&self) -> Result<Option<[u8; SEED_LEN]>, IdentityError> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            // Only a missing file means "no identity yet"; every other read error (permissions,
            // a directory, a locked file) must not silently mint a new device ID.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(IdentityError::Io(format!(
                    "reading {} failed: {error}",
                    self.path.display()
                )));
            }
        };
        if bytes.len() <= MAGIC.len() || bytes[..MAGIC.len()] != MAGIC {
            return Err(IdentityError::Corrupt(format!(
                "{} does not start with the RCHLK1 magic or has no DPAPI blob",
                self.path.display()
            )));
        }
        // A decryption failure is corrupt *for this user* (a different Windows user, a corrupted
        // blob): spec §8 requires reporting it and never regenerating the identity behind the
        // operator's back. That is why the DPAPI error is folded into `Corrupt` here.
        let mut plaintext = match unprotect(&bytes[MAGIC.len()..]) {
            Ok(plaintext) => plaintext,
            Err(error) => {
                return Err(IdentityError::Corrupt(format!(
                    "{} could not be decrypted: {error}",
                    self.path.display()
                )));
            }
        };
        if plaintext.len() != SEED_LEN {
            let length = plaintext.len();
            wipe(&mut plaintext);
            return Err(IdentityError::Corrupt(format!(
                "{} decrypted to {length} bytes, expected {SEED_LEN}",
                self.path.display()
            )));
        }
        let mut seed = [0u8; SEED_LEN];
        seed.copy_from_slice(&plaintext);
        wipe(&mut plaintext);
        Ok(Some(seed))
    }

    fn save(&self, seed: &[u8; SEED_LEN]) -> Result<(), IdentityError> {
        // Copy the seed so the plaintext buffer that DPAPI reads can be wiped right after the
        // call, including on the error path; the caller's `seed` stays borrowed read-only.
        let mut plaintext = *seed;
        let protected = protect(&plaintext);
        wipe(&mut plaintext);
        let protected = protected?;

        let mut bytes = Vec::with_capacity(MAGIC.len() + protected.len());
        bytes.extend_from_slice(&MAGIC);
        bytes.extend_from_slice(&protected);

        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent).map_err(|error| {
                IdentityError::Io(format!("creating {} failed: {error}", parent.display()))
            })?;
        }
        // Write then rename, so a crash mid-write cannot leave a half identity behind: a reader
        // either sees the old complete file or the new complete file.
        let temporary = temporary_path(&self.path);
        std::fs::write(&temporary, &bytes).map_err(|error| {
            IdentityError::Io(format!("writing {} failed: {error}", temporary.display()))
        })?;
        std::fs::rename(&temporary, &self.path).map_err(|error| {
            // The temp file is useless once the rename failed; do not leave it in the directory.
            let _ = std::fs::remove_file(&temporary);
            IdentityError::Io(format!(
                "renaming {} to {} failed: {error}",
                temporary.display(),
                self.path.display()
            ))
        })
    }
}

/// 零 IO 的存储，测试与无盘场景用。
#[derive(Default)]
pub struct MemoryStore {
    seed: Mutex<Option<[u8; SEED_LEN]>>,
    corrupt: bool,
}

impl std::fmt::Debug for MemoryStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never render the seed: a store holding key material must not leak it through `{:?}`
        // (a log line, a panic message, a test failure). `corrupt` is safe to show.
        formatter
            .debug_struct("MemoryStore")
            .field("seed", &"<redacted>")
            .field("corrupt", &self.corrupt)
            .finish()
    }
}

impl MemoryStore {
    /// An empty store: the first [`load_or_create`] generates and saves an identity.
    pub fn new() -> Self {
        Self::default()
    }

    /// A store whose [`IdentityStore::load`] always reports corruption (the "never silently
    /// regenerate" case).
    pub fn with_corrupt() -> Self {
        Self {
            corrupt: true,
            ..Self::default()
        }
    }
}

impl IdentityStore for MemoryStore {
    fn load(&self) -> Result<Option<[u8; SEED_LEN]>, IdentityError> {
        if self.corrupt {
            return Err(IdentityError::Corrupt(
                "the in-memory identity store is corrupt".to_owned(),
            ));
        }
        // A poisoned lock only means some test panicked while holding it; the stored seed is
        // still the value under the lock, so recover it instead of adding an `unwrap`.
        let seed = self
            .seed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(*seed)
    }

    fn save(&self, seed: &[u8; SEED_LEN]) -> Result<(), IdentityError> {
        let mut slot = self
            .seed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = Some(*seed);
        Ok(())
    }
}

/// 一个已加载（或刚创建）的设备身份，附带其公开派生的设备 ID。
pub struct LoadedIdentity {
    /// 用于签名（`reachly-session` 的 `sign_offer`）与鉴权证明的身份。
    pub identity: DeviceIdentity,
    /// 公钥派生的 9 位设备 ID；外壳只显示这个值，不接触 seed。
    pub device_id: DeviceId,
}

/// Load the stored identity, or generate and save a new one when the store is empty.
///
/// A store error is returned as-is: a corrupt identity is never replaced silently, because the
/// peer may still be holding the old device ID (spec §8).
pub fn load_or_create(store: &dyn IdentityStore) -> Result<LoadedIdentity, IdentityError> {
    if let Some(mut seed) = store.load()? {
        let identity = DeviceIdentity::from_seed(seed);
        wipe(&mut seed);
        let device_id = identity.device_id();
        return Ok(LoadedIdentity {
            identity,
            device_id,
        });
    }

    let identity = DeviceIdentity::generate().map_err(|error| {
        IdentityError::Crypto(format!("generating a device identity failed: {error}"))
    })?;
    // Persist the seed before returning the identity: a process that only signs in memory would
    // hand out a device ID that changes again on the next start.
    let mut seed = identity.to_seed();
    let saved = store.save(&seed);
    wipe(&mut seed);
    saved?;
    let device_id = identity.device_id();
    Ok(LoadedIdentity {
        identity,
        device_id,
    })
}

/// Overwrite a buffer that held the plaintext seed.
///
/// `black_box` keeps the write observable so the optimizer cannot drop it as a dead store right
/// before the buffer's last use.
fn wipe(bytes: &mut [u8]) {
    bytes.fill(0);
    std::hint::black_box(bytes);
}

/// The sibling temp path used for the atomic replace; the process id keeps two concurrent
/// writers in the same directory from sharing it.
fn temporary_path(path: &Path) -> PathBuf {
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

/// Encrypt `plaintext` with DPAPI in the current-user scope, returning the opaque blob.
fn protect(plaintext: &[u8]) -> Result<Vec<u8>, IdentityError> {
    let length = u32::try_from(plaintext.len()).map_err(|_| {
        IdentityError::Crypto("the identity seed does not fit a DPAPI blob".to_owned())
    })?;
    let input = CRYPT_INTEGER_BLOB {
        cbData: length,
        pbData: plaintext.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` points at `plaintext` for `length` bytes and outlives the call; `output` is
    // a valid, zeroed out-parameter. `CRYPTPROTECT_UI_FORBIDDEN` keeps DPAPI from showing a UI in
    // this console process, and no `CRYPTPROTECT_LOCAL_MACHINE` keeps the key user-scoped (spec
    // §8). DPAPI only reads `input` and writes `output`; `DpapiBlob` owns what it allocates.
    let result = unsafe {
        CryptProtectData(
            &raw const input,
            w!("Reachly device identity"),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &raw mut output,
        )
    };
    let output = DpapiBlob(output);
    result.map_err(|error| IdentityError::Crypto(format!("CryptProtectData failed: {error}")))?;
    // SAFETY: on success DPAPI set `pbData` to a readable buffer of `cbData` bytes that stays
    // valid until the owning `DpapiBlob` is dropped, which happens after this copy.
    let protected =
        unsafe { std::slice::from_raw_parts(output.0.pbData, output.0.cbData as usize) }.to_vec();
    Ok(protected)
}

/// Decrypt a DPAPI blob produced by [`protect`] in the same user scope.
fn unprotect(blob: &[u8]) -> Result<Vec<u8>, IdentityError> {
    let length = u32::try_from(blob.len())
        .map_err(|_| IdentityError::Crypto("the DPAPI blob is too large".to_owned()))?;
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
    result.map_err(|error| IdentityError::Crypto(format!("CryptUnprotectData failed: {error}")))?;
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
    // The DPAPI buffer held the plaintext seed; `LocalFree` alone would leave it in freed heap
    // memory, so zero it while `DpapiBlob` still owns it. The `Vec` copy is wiped by the caller.
    // SAFETY: same buffer and length as the slice above; `DpapiBlob` is the only owner and does
    // not read the bytes again before its `Drop` only frees the memory.
    unsafe { std::ptr::write_bytes(output.0.pbData, 0, length) };
    Ok(plaintext)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unique scratch directory, removed when the test ends (even on an assertion failure).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "reachly-agent-identity-{}-{name}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create the test directory");
            Self(path)
        }

        fn join(&self, file: &str) -> PathBuf {
            self.0.join(file)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn memory_store_generates_once_then_reloads() {
        let store = MemoryStore::new();
        let first = load_or_create(&store).expect("first load");
        let second = load_or_create(&store).expect("second load");
        assert_eq!(first.device_id, second.device_id);
        assert_eq!(first.identity.to_seed(), second.identity.to_seed());
    }

    #[test]
    fn a_corrupt_store_is_reported_not_replaced() {
        let store = MemoryStore::with_corrupt();
        assert!(matches!(
            load_or_create(&store),
            Err(IdentityError::Corrupt(_))
        ));
    }

    #[test]
    fn a_file_with_a_foreign_magic_is_reported_as_corrupt() {
        let dir = TempDir::new("foreign-magic");
        let path = dir.join("identity.key");
        std::fs::write(&path, b"NOTRCHLK-and-then-some-bytes").expect("write the fixture");
        let store = DpapiStore::new(&path);
        assert!(matches!(store.load(), Err(IdentityError::Corrupt(_))));
    }

    #[test]
    fn an_undecryptable_identity_file_is_reported_as_corrupt() {
        let dir = TempDir::new("undecryptable");
        let path = dir.join("identity.key");
        let mut bytes = Vec::from(MAGIC);
        bytes.extend_from_slice(b"this is not a DPAPI blob");
        std::fs::write(&path, &bytes).expect("write the fixture");
        let store = DpapiStore::new(&path);
        assert!(matches!(store.load(), Err(IdentityError::Corrupt(_))));
    }

    #[test]
    #[ignore = "needs a Windows user profile with DPAPI; run with `cargo test -p reachly-agent dpapi_round_trip -- --ignored`"]
    fn dpapi_round_trip() {
        let dir = TempDir::new("dpapi");
        let path = dir.join("identity.key");
        let store = DpapiStore::new(&path);

        let first = load_or_create(&store).expect("first load creates and saves the identity");
        let second = load_or_create(&store).expect("second load decrypts the identity");
        assert_eq!(first.device_id, second.device_id);
        assert_eq!(first.identity.to_seed(), second.identity.to_seed());

        let bytes = std::fs::read(&path).expect("the identity file is on disk");
        assert_eq!(
            &bytes[..8],
            b"RCHLK1\0\0",
            "the file keeps the documented magic"
        );
        assert!(bytes.len() > 8, "the magic is followed by a DPAPI blob");
    }
}
