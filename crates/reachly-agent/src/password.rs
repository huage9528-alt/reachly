//! 固定密码的存储（M7 spec §3.3）。
//!
//! 密码本身**不**进 `config.ini`：它存成 `%LOCALAPPDATA%\Reachly\password.key`，格式是
//! 8 字节魔数 `RCHLPW1\0` + DPAPI（当前用户范围）保护后的 UTF-8 密码。写入用「临时文件 +
//! rename」，读取时魔数/解密/格式任何一步失败都报 `Corrupt`，**绝不**静默重建——控端拿着
//! 固定密码，静默换密码会让它永远连不上。
//!
//! [`MemoryPasswordStore`] 是零 IO 实现，给状态机与设置窗口的测试用。

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use windows::core::w;

use crate::dpapi;

/// 密码文件开头的魔数（`RCHLPW1` + NUL）。
pub const MAGIC: [u8; 8] = *b"RCHLPW1\0";

/// 固定密码的读写错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PasswordError {
    /// 密码不是恰好 8 个 ASCII 数字。
    #[error("the fixed password must be exactly eight ASCII digits")]
    Invalid,
    /// 已存在的密码文件无法解析或解密；不得静默重建。
    #[error("the fixed password file is corrupt: {0}")]
    Corrupt(String),
    /// 读写密码文件失败。
    #[error("the fixed password file could not be read or written: {0}")]
    Io(String),
    /// DPAPI 调用失败。
    #[error("protecting the fixed password failed: {0}")]
    Crypto(String),
}

/// 一个存放固定密码的存储。
///
/// [`load`](Self::load) 返回 `Ok(None)` 仅表示文件/槽位不存在；其它失败必须原样上报。
pub trait PasswordStore {
    /// 读出密码；`Ok(None)` 只表示还没有固定密码。
    fn load(&self) -> Result<Option<String>, PasswordError>;

    /// 保存密码；实现必须校验形状并原子替换已存在的文件。
    fn save(&self, password: &str) -> Result<(), PasswordError>;

    /// 删除密码；文件本来就不存在也算成功（幂等）。
    fn delete(&self) -> Result<(), PasswordError>;
}

/// 恰好 8 个 ASCII 数字；全角数字、字母、7/9 位都不接受。
pub fn validate(password: &str) -> bool {
    password.len() == 8 && password.bytes().all(|byte| byte.is_ascii_digit())
}

/// 生产实现：DPAPI 保护的文件。
#[derive(Debug, Clone)]
pub struct DpapiPasswordStore {
    path: PathBuf,
}

impl DpapiPasswordStore {
    /// 用 `path` 构造；首次 [`PasswordStore::save`] 时创建父目录。
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// 文件路径；设置窗口与测试用。
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl PasswordStore for DpapiPasswordStore {
    fn load(&self) -> Result<Option<String>, PasswordError> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(PasswordError::Io(format!(
                    "reading {} failed: {error}",
                    self.path.display()
                )));
            }
        };
        if bytes.len() <= MAGIC.len() || bytes[..MAGIC.len()] != MAGIC {
            return Err(PasswordError::Corrupt(format!(
                "{} does not start with the RCHLPW1 magic or has no DPAPI blob",
                self.path.display()
            )));
        }
        // A decryption failure is corrupt for this user (a different Windows user, a corrupted
        // blob); never mint a new password behind the operator's back.
        let plaintext = dpapi::unprotect(&bytes[MAGIC.len()..]).map_err(|error| {
            PasswordError::Corrupt(format!(
                "{} could not be decrypted: {error}",
                self.path.display()
            ))
        })?;
        let password = String::from_utf8(plaintext).map_err(|_| {
            PasswordError::Corrupt(format!("{} does not hold UTF-8", self.path.display()))
        })?;
        if !validate(&password) {
            return Err(PasswordError::Corrupt(format!(
                "{} does not hold eight ASCII digits",
                self.path.display()
            )));
        }
        Ok(Some(password))
    }

    fn save(&self, password: &str) -> Result<(), PasswordError> {
        if !validate(password) {
            return Err(PasswordError::Invalid);
        }
        let protected = dpapi::protect(password.as_bytes(), w!("Reachly fixed password"))
            .map_err(PasswordError::Crypto)?;
        let mut bytes = Vec::with_capacity(MAGIC.len() + protected.len());
        bytes.extend_from_slice(&MAGIC);
        bytes.extend_from_slice(&protected);

        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent).map_err(|error| {
                PasswordError::Io(format!("creating {} failed: {error}", parent.display()))
            })?;
        }
        let temporary = dpapi::temporary_path(&self.path);
        std::fs::write(&temporary, &bytes).map_err(|error| {
            PasswordError::Io(format!("writing {} failed: {error}", temporary.display()))
        })?;
        std::fs::rename(&temporary, &self.path).map_err(|error| {
            let _ = std::fs::remove_file(&temporary);
            PasswordError::Io(format!(
                "renaming {} to {} failed: {error}",
                temporary.display(),
                self.path.display()
            ))
        })
    }

    fn delete(&self) -> Result<(), PasswordError> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(PasswordError::Io(format!(
                "deleting {} failed: {error}",
                self.path.display()
            ))),
        }
    }
}

/// 零 IO 的固定密码存储，测试用。
#[derive(Default)]
pub struct MemoryPasswordStore {
    password: Mutex<Option<String>>,
    corrupt: bool,
}

impl MemoryPasswordStore {
    /// 空存储。
    pub fn new() -> Self {
        Self::default()
    }

    /// 一个 `load` 永远报损坏的存储（「不得静默重建」用例）。
    pub fn with_corrupt() -> Self {
        Self {
            corrupt: true,
            ..Self::default()
        }
    }
}

impl fmt::Debug for MemoryPasswordStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never render the password through `{:?}` (a log line, a test failure message).
        formatter
            .debug_struct("MemoryPasswordStore")
            .field("password", &"<redacted>")
            .field("corrupt", &self.corrupt)
            .finish()
    }
}

impl PasswordStore for MemoryPasswordStore {
    fn load(&self) -> Result<Option<String>, PasswordError> {
        if self.corrupt {
            return Err(PasswordError::Corrupt(
                "the in-memory password store is corrupt".to_owned(),
            ));
        }
        // A poisoned lock only means some test panicked while holding it; the value is still
        // valid, so recover it instead of adding an `unwrap`.
        let password = self
            .password
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(password.clone())
    }

    fn save(&self, password: &str) -> Result<(), PasswordError> {
        if !validate(password) {
            return Err(PasswordError::Invalid);
        }
        let mut slot = self
            .password
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = Some(password.to_owned());
        Ok(())
    }

    fn delete(&self) -> Result<(), PasswordError> {
        let mut slot = self
            .password
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "reachly-agent-password-{}-{name}",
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
    fn only_eight_ascii_digits_are_a_valid_fixed_password() {
        assert!(validate("12345678"));
        assert!(!validate("1234567"));
        assert!(!validate("123456789"));
        assert!(!validate("1234567a"));
        assert!(!validate("１２３４５６７８"));
    }

    #[test]
    fn a_memory_store_round_trips_and_deletes() {
        let store = MemoryPasswordStore::new();
        assert_eq!(store.load().expect("load"), None);
        store.save("87654321").expect("save");
        assert_eq!(store.load().expect("load"), Some("87654321".to_owned()));
        store.delete().expect("delete");
        assert_eq!(store.load().expect("load"), None);
    }

    #[test]
    fn saving_rejects_a_password_of_the_wrong_shape() {
        let store = MemoryPasswordStore::new();
        assert!(matches!(store.save("1234567"), Err(PasswordError::Invalid)));
        assert_eq!(store.load().expect("load"), None);
    }

    #[test]
    fn a_corrupt_memory_store_is_reported_not_replaced() {
        let store = MemoryPasswordStore::with_corrupt();
        assert!(matches!(store.load(), Err(PasswordError::Corrupt(_))));
    }

    #[test]
    fn a_missing_password_file_is_none() {
        let dir = TempDir::new("missing");
        let store = DpapiPasswordStore::new(dir.join("password.key"));
        assert_eq!(store.load().expect("load"), None);
    }

    #[test]
    fn a_foreign_magic_is_reported_as_corrupt() {
        let dir = TempDir::new("foreign-magic");
        let path = dir.join("password.key");
        std::fs::write(&path, b"NOTRCHLP-and-then-some").expect("write the fixture");
        let store = DpapiPasswordStore::new(&path);
        assert!(matches!(store.load(), Err(PasswordError::Corrupt(_))));
    }

    #[test]
    fn deleting_a_missing_file_is_ok() {
        let dir = TempDir::new("delete-missing");
        let store = DpapiPasswordStore::new(dir.join("password.key"));
        store.delete().expect("delete is idempotent");
    }

    #[test]
    fn debug_never_renders_the_fixed_password() {
        let store = MemoryPasswordStore::new();
        store.save("12345678").expect("save");
        let rendered = format!("{store:?}");
        assert!(!rendered.contains("12345678"), "{rendered}");
        assert!(rendered.contains("<redacted>"), "{rendered}");
    }

    #[test]
    #[ignore = "needs a Windows user profile with DPAPI; run with `cargo test -p reachly-agent dpapi_password_round_trip -- --ignored`"]
    fn dpapi_password_round_trip() {
        let dir = TempDir::new("dpapi");
        let path = dir.join("password.key");
        let store = DpapiPasswordStore::new(&path);

        store.save("73912054").expect("save");
        assert_eq!(store.load().expect("load"), Some("73912054".to_owned()));
        let bytes = std::fs::read(&path).expect("the password file is on disk");
        assert_eq!(&bytes[..8], b"RCHLPW1\0", "the file keeps the magic");
        assert!(bytes.len() > 8, "the magic is followed by a DPAPI blob");

        store.delete().expect("delete");
        assert_eq!(store.load().expect("load"), None);
    }
}
