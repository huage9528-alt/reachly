//! 开机自启：`HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 下的 `Reachly` 值。
//!
//! 设置窗口保存时立即写这里（不是退出时补写），所以 `set` 必须幂等：`true` 写 `REG_SZ`，
//! `false` 删值；值不存在时删除也算成功。`is_enabled` 只回答「值在不在」，值不存在不是错误。
//!
//! 注册表键句柄用 [`Key`] 的 `Drop` 关闭（[`RegCloseKey`]），这是本模块唯一的资源所有权。

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SAM_FLAGS, REG_SZ, RegCloseKey,
    RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::core::PCWSTR;

/// 自启值所在的注册表键（当前用户，不需要管理员权限）。
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// 自启值的名字；界面上显示的名字与它无关。
pub const VALUE_NAME: &str = "Reachly";

/// 命令行值：路径永远用双引号包起来，即使没有空格。
///
/// Windows 启动 `Run` 里的命令时不走 shell，路径含空格时只有加引号才能被拆成一段；
/// 统一加引号比「有空格才加」少一个分支，也更难被后续改动破坏。
pub fn run_value(exe: &Path) -> String {
    format!("\"{}\"", exe.display())
}

/// 自启开关的抽象；真实实现写注册表，测试与外壳用 [`FakeAutostart`]。
pub trait Autostart {
    /// 当前是否已登记自启。值不存在返回 `false`，不是错误。
    fn is_enabled(&self) -> Result<bool, String>;

    /// 登记（`true`）或撤销（`false`）自启。可重复调用。
    fn set(&mut self, enabled: bool) -> Result<(), String>;
}

/// 把配置里的自启状态同步到注册表：`true` 写值（顺带修正 exe 路径），`false` 删值。
///
/// 启动时对账是幂等的：`config.ini` 说开就必须有 `Run` 值；卸载/重装、手动删除或程序移动
/// 都能在下一次启动时自愈。
pub fn sync(autostart: &mut dyn Autostart, enabled: bool) -> Result<(), String> {
    autostart.set(enabled)
}

/// 用当前可执行文件路径把自启状态写进/删出 `HKCU\...\Run`。
pub fn apply(enabled: bool) -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|error| format!("cannot locate the current executable: {error}"))?;
    sync(&mut RegistryAutostart::new(exe), enabled)
}

/// `HKCU` 注册表实现；`exe` 是写入命令行的可执行文件路径。
#[derive(Debug, Clone)]
pub struct RegistryAutostart {
    /// 要写入 `Run` 值的可执行文件。
    pub exe: PathBuf,
}

impl RegistryAutostart {
    /// 用当前可执行文件路径构造。
    pub fn new(exe: PathBuf) -> Self {
        Self { exe }
    }

    /// 写 `REG_SZ`，字节长度含结尾的 UTF-16 NUL。
    fn write(&self) -> Result<(), String> {
        let key = Key::open(KEY_SET_VALUE)?;
        let name = wide(VALUE_NAME);
        let value = wide(&run_value(&self.exe));
        let mut bytes = Vec::with_capacity(value.len() * 2);
        for unit in &value {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        // SAFETY: `key.0` 是刚打开且未关闭的 Run 键句柄；`name` 与 `bytes` 在本调用期间
        // 一直存活，`name` 以 NUL 结尾，`bytes` 是 UTF-16LE 且结尾带 NUL；`REG_SZ` 是
        // 注册表认识的值类型，长度由切片本身给出，不会越界读。
        let result =
            unsafe { RegSetValueExW(key.0, PCWSTR(name.as_ptr()), None, REG_SZ, Some(&bytes)) };
        if result.is_ok() {
            Ok(())
        } else {
            Err(registry_error("write the autostart value", result))
        }
    }

    /// 删值；值本来就不存在也算成功（幂等）。
    fn delete(&self) -> Result<(), String> {
        let key = Key::open(KEY_SET_VALUE)?;
        let name = wide(VALUE_NAME);
        // SAFETY: `key.0` 是刚打开且未关闭的 Run 键句柄；`name` 以 NUL 结尾且在本调用期间
        // 存活，符合 `RegDeleteValueW` 对 `PCWSTR` 的要求。
        let result = unsafe { RegDeleteValueW(key.0, PCWSTR(name.as_ptr())) };
        if result.is_ok() || result == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(registry_error("delete the autostart value", result))
        }
    }
}

impl Autostart for RegistryAutostart {
    fn is_enabled(&self) -> Result<bool, String> {
        let key = Key::open(KEY_QUERY_VALUE)?;
        let name = wide(VALUE_NAME);
        let mut size = 0u32;
        // SAFETY: `key.0` 是刚打开且未关闭的 Run 键句柄；`name` 以 NUL 结尾且在本调用期间
        // 存活。这里只取值的字节数（`lpData` 为 null 是文档允许的用法），不读数据，
        // 所以不需要额外缓冲区；`size` 只由本函数借用。
        let result = unsafe {
            RegQueryValueExW(
                key.0,
                PCWSTR(name.as_ptr()),
                None,
                None,
                None,
                Some(&mut size),
            )
        };
        if result.is_ok() {
            Ok(true)
        } else if result == ERROR_FILE_NOT_FOUND {
            Ok(false)
        } else {
            Err(registry_error("query the autostart value", result))
        }
    }

    fn set(&mut self, enabled: bool) -> Result<(), String> {
        if enabled { self.write() } else { self.delete() }
    }
}

/// 纯内存的自启替身：测试与外壳预览用，不碰注册表。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FakeAutostart {
    /// 当前状态。
    pub enabled: bool,
    /// 每次 `set` 的入参，按调用顺序记录。
    pub calls: Vec<bool>,
}

impl Autostart for FakeAutostart {
    fn is_enabled(&self) -> Result<bool, String> {
        Ok(self.enabled)
    }

    fn set(&mut self, enabled: bool) -> Result<(), String> {
        self.enabled = enabled;
        self.calls.push(enabled);
        Ok(())
    }
}

/// 打开的注册表键；`Drop` 保证 `RegCloseKey` 一定执行（含早退的错误路径）。
struct Key(HKEY);

impl Key {
    fn open(access: REG_SAM_FLAGS) -> Result<Self, String> {
        let path = wide(RUN_KEY);
        let mut key = HKEY::default();
        // SAFETY: `path` 是 `RUN_KEY` 的 UTF-16 编码并以 NUL 结尾，在本调用期间存活；
        // `key` 是本地变量，`RegOpenKeyExW` 只在成功时写入有效句柄，成功与失败的结果
        // 都在下面被检查。`HKEY_CURRENT_USER` 是进程已打开的预定义键。
        let result = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(path.as_ptr()),
                None,
                access,
                &mut key,
            )
        };
        if result.is_ok() {
            Ok(Self(key))
        } else {
            Err(registry_error("open the autostart Run key", result))
        }
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: `self.0` 只可能来自 `Key::open` 里成功的 `RegOpenKeyExW`，到 `Drop` 为
        // 止没有别处关闭它，所以这是一次有效的 `RegCloseKey`；关闭失败也没有可做的补救，
        // 返回值按文档忽略。
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

/// UTF-16 编码并以 NUL 结尾；`Reg*W` 系列都要求这样一段连续内存。
fn wide(text: &str) -> Vec<u16> {
    OsStr::new(text).encode_wide().chain(Some(0)).collect()
}

/// 错误文案只点名操作与 Win32 代码，不把可执行文件路径拼进去。
fn registry_error(operation: &str, error: WIN32_ERROR) -> String {
    let code = error.0;
    let detail = std::io::Error::from_raw_os_error(code as i32);
    format!("cannot {operation} (Win32 error {code}: {detail})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn the_run_value_quotes_paths_with_spaces() {
        assert_eq!(
            run_value(Path::new(r"C:\Users\a b\Programs\Reachly\Reachly.exe")),
            "\"C:\\Users\\a b\\Programs\\Reachly\\Reachly.exe\""
        );
    }

    #[test]
    fn the_run_value_quotes_paths_without_spaces_too() {
        assert_eq!(
            run_value(Path::new(r"C:\Reachly\Reachly.exe")),
            "\"C:\\Reachly\\Reachly.exe\""
        );
    }

    #[test]
    fn enabling_then_disabling_goes_through_the_trait() {
        let mut autostart = FakeAutostart::default();
        autostart.set(true).expect("enable");
        assert!(autostart.is_enabled().expect("state"));
        autostart.set(false).expect("disable");
        assert!(!autostart.is_enabled().expect("state"));
        assert_eq!(autostart.calls, vec![true, false]);
    }

    #[test]
    fn sync_enables_and_disables_idempotently() {
        let mut autostart = FakeAutostart::default();
        sync(&mut autostart, true).expect("enable");
        assert!(autostart.enabled);
        sync(&mut autostart, true).expect("enable again");
        sync(&mut autostart, false).expect("disable");
        assert!(!autostart.enabled);
        assert_eq!(autostart.calls, vec![true, true, false]);
    }
}
