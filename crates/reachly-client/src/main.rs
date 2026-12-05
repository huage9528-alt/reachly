//! `Reachly`：M6 客户端唯一可执行文件。
//!
//! 当前分派：`--version`、无参启动 Win32 外壳（[`reachly_client::shell`]）。`--engine <role>` 的
//! 引擎装配在 Task 13 接上；本文件始终只做进程级装配，不含业务逻辑。

use std::process::ExitCode;

use reachly_capture_win::display::init_process_dpi_awareness;
use reachly_client::config::{Config, data_dir};
use reachly_client::shell::{Startup, run};

/// 退出码 2 表示「用法错误或功能尚未接通」，与引擎的 `1`（致命错误）刻意区分。
const EXIT_USAGE: u8 = 2;

const USAGE: &str = "Usage: Reachly [--version]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") => {
            println!("Reachly {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("--engine") => {
            eprintln!("Reachly: engine mode is not wired yet");
            ExitCode::from(EXIT_USAGE)
        }
        None => run_shell(),
        Some(other) => {
            eprintln!("Reachly: unrecognized argument `{other}`");
            eprintln!("{USAGE}");
            ExitCode::from(EXIT_USAGE)
        }
    }
}

/// 无参启动：按 spec §7/§8 读配置并组装 [`Startup`]，交给 Win32 外壳阻塞运行。
///
/// DPI 感知必须在创建任何窗口之前设置成进程状态（否则客户区尺寸是 DPI 虚拟化后的逻辑像素）。
/// 配置文件里已知键非法时**不静默回退**（`config.rs` 的契约）：报错并以致命错误退出，等设置
/// 窗口实现后再给出修复入口。
fn run_shell() -> ExitCode {
    if let Err(error) = init_process_dpi_awareness() {
        eprintln!("Reachly: {error}");
        return ExitCode::FAILURE;
    }
    let data_dir = data_dir();
    let config_path = data_dir.join("config.ini");
    let identity_path = data_dir.join("identity.key");
    let config = match Config::load_or_default(&config_path) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("Reachly: {error}");
            return ExitCode::FAILURE;
        }
    };
    let startup = Startup {
        config,
        config_path,
        identity_path,
    };
    match run(startup) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Reachly: {error}");
            ExitCode::FAILURE
        }
    }
}
