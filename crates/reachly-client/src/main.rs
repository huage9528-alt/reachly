//! `Reachly`：M6 客户端唯一可执行文件。
//!
//! 分派三种模式（spec §3 的进程模型）：
//!
//! - 无参：Win32 外壳（[`reachly_client::shell`]），由它拉起并监督引擎子进程；
//! - `--engine agent`：把本进程变成受控端引擎（`reachly_agent::app::run`）；
//! - `--engine controller`：把本进程变成控端引擎（`reachly_controller::app::run`）。
//!
//! `--version` 与未知参数的形状保持不变。引擎模式由外壳用 `--events` 拉起，stdout 是事件流、
//! stderr 是日志，两者都不能混入其它输出；它们不创建外壳窗口、不碰注册表。本文件只做进程级
//! 装配，不含业务逻辑。

use std::process::ExitCode;

use reachly_agent::app::{
    EventOutput as AgentEventOutput, init_logging as init_agent_logging,
    parse_options as parse_agent_options, run as run_agent,
};
use reachly_capture_win::display::init_process_dpi_awareness;
use reachly_client::config::{Config, data_dir};
use reachly_client::shell::{Startup, run};
use reachly_controller::app::{
    EventOutput as ControllerEventOutput, init_logging as init_controller_logging,
    parse_options as parse_controller_options, run as run_controller,
};

/// 退出码 2 表示「用法错误」，与引擎的 `1`（致命错误）刻意区分。
const EXIT_USAGE: u8 = 2;

const USAGE: &str =
    "Usage: Reachly [--version]\n       Reachly --engine <agent|controller> [engine options]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") => {
            println!("Reachly {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("--engine") => match args.get(1).map(String::as_str) {
            Some("agent") => run_agent_engine(args.get(2..).unwrap_or(&[])),
            Some("controller") => run_controller_engine(args.get(2..).unwrap_or(&[])),
            _ => {
                eprintln!("Reachly: `--engine` needs `agent` or `controller`");
                eprintln!("{USAGE}");
                ExitCode::from(EXIT_USAGE)
            }
        },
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

/// `--engine agent`：DPI → 日志（stderr）→ 参数 → tokio 运行时 → 引擎主循环。
///
/// 顺序与 `reachly-agent` 的 bin 一致，只是日志固定为 `--events` 的 stderr 形态：外壳把 stderr
/// 逐行转写进 `agent.log`，stdout 只留 `evt ...`。参数解析失败按引擎的约定返回 1。
fn run_agent_engine(args: &[String]) -> ExitCode {
    if let Err(error) = init_process_dpi_awareness() {
        eprintln!("Reachly: {error}");
        return ExitCode::FAILURE;
    }
    init_agent_logging(true);
    let options = match parse_agent_options(args.iter().cloned()) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("Reachly: {error}");
            return ExitCode::FAILURE;
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("Reachly: {error}");
            return ExitCode::FAILURE;
        }
    };
    let out = AgentEventOutput::new(std::io::stdout());
    match runtime.block_on(run_agent(options, &out)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Reachly: {error}");
            ExitCode::FAILURE
        }
    }
}

/// `--engine controller`：DPI → 日志（stderr）→ 参数 → 引擎主循环。
///
/// [`run_controller`] 是同步函数，自己建 tokio 运行时并拥有视频窗口与 stdin 看门狗；这里**不能**
/// 再包一层 `Runtime::block_on`（tokio 禁止在运行时内启动运行时，会 panic）。所以控端引擎的
/// 装配形状与 agent 相同，只是不额外建运行时。
fn run_controller_engine(args: &[String]) -> ExitCode {
    if let Err(error) = init_process_dpi_awareness() {
        eprintln!("Reachly: {error}");
        return ExitCode::FAILURE;
    }
    init_controller_logging(true);
    let options = match parse_controller_options(args.iter().cloned()) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("Reachly: {error}");
            return ExitCode::FAILURE;
        }
    };
    let out = ControllerEventOutput::new(std::io::stdout());
    match run_controller(options, &out) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Reachly: {error}");
            ExitCode::FAILURE
        }
    }
}
