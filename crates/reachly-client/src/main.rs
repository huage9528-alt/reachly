//! `Reachly`：M6 客户端唯一可执行文件。
//!
//! 当前只做最小分派：`--version` 与占位模式提示。后续任务把 `--engine <role>` 接到两个引擎的
//! `app::run`，把无参启动接到 Win32 外壳；本文件始终只做进程级装配，不含业务逻辑。

use std::process::ExitCode;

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
        None => {
            eprintln!("Reachly: the shell UI is not wired yet");
            ExitCode::from(EXIT_USAGE)
        }
        Some(other) => {
            eprintln!("Reachly: unrecognized argument `{other}`");
            eprintln!("{USAGE}");
            ExitCode::from(EXIT_USAGE)
        }
    }
}
