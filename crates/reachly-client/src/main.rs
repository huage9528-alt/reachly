#![windows_subsystem = "windows"]

//! `Reachly`：M6 客户端唯一可执行文件。
//!
//! 分派三种模式（spec §3 的进程模型）：
//!
//! - 无参：Win32 外壳（[`reachly_client::shell`]），由它拉起并监督引擎子进程；
//! - `--engine agent`：把本进程变成受控端引擎（`reachly_agent::app::run`）；
//! - `--engine controller`：把本进程变成控端引擎（`reachly_controller::app::run`）。
//!
//! `--version` 与未知参数的形状保持不变，另加 `--help`（打印用法并以 0 退出）。引擎模式由外壳用
//! `--events` 拉起，stdout 是事件流、stderr 是日志，两者都不能混入其它输出；它们不创建外壳窗口、
//! 不碰注册表。外壳自己则把 `tracing` 事件追加到 `logs/client.log`（`RUST_LOG` 选级别，默认
//! info）。本文件只做进程级装配，不含业务逻辑。

use std::fs::OpenOptions;
use std::process::ExitCode;

use reachly_agent::app::{
    EventOutput as AgentEventOutput, init_logging as init_agent_logging,
    parse_options as parse_agent_options, run as run_agent,
};
use reachly_capture_win::display::init_process_dpi_awareness;
use reachly_client::config::{Config, ConfigError, data_dir, logs_dir};
use reachly_client::shell::{Startup, run};
use reachly_controller::app::{
    EventOutput as ControllerEventOutput, init_logging as init_controller_logging,
    parse_options as parse_controller_options, run as run_controller,
};
use tracing_subscriber::EnvFilter;

/// 退出码 2 表示「用法错误」，与引擎的 `1`（致命错误）刻意区分。
const EXIT_USAGE: u8 = 2;

/// 外壳日志未设 `RUST_LOG` 时的默认级别。
const DEFAULT_LOG_FILTER: &str = "info";

const USAGE: &str = "Usage: Reachly [--version | --help]\n       Reachly --engine <agent|controller> [engine options]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") => {
            println!("Reachly {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        // 用法请求不是错误：打印用法到 stdout 并以 0 退出（Windows GUI 下 stderr 没人看得见）。
        Some("--help") => {
            println!("{USAGE}");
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
/// 配置文件读不了或已知键取值非法时**不退出**（windows 子系统下 stderr 没人看得见，用户会看到
/// 一个「什么都没发生」的进程）：弹中文对话框说明已恢复默认设置，用 [`Config::default`] 启动
/// 外壳，并在页脚再提示一次「配置文件已重置」（spec §13）。用户在设置里重填后保存即可。
fn run_shell() -> ExitCode {
    if let Err(error) = init_process_dpi_awareness() {
        eprintln!("Reachly: {error}");
        return ExitCode::FAILURE;
    }
    let data_dir = data_dir();
    let config_path = data_dir.join("config.ini");
    let identity_path = data_dir.join("identity.key");
    let password_path = data_dir.join("password.key");
    let (config, config_reset) = startup_config(Config::load_or_default(&config_path));
    if config_reset {
        // 在创建窗口之前弹：用户点掉对话框后就看到一个已经能用的界面。
        reachly_client::shell::report_config_reset();
    }
    let startup = Startup {
        config,
        config_path,
        identity_path,
        password_path,
        config_reset,
    };
    // 在第一次起引擎之前安装外壳自己的订阅者：此后的 debug!/warn!（强杀引擎可能残留按键、
    // 丢弃死引擎事件等）才有地方落盘。引擎子进程仍各自写 stderr → agent.log/controller.log。
    install_client_logging();
    match run(startup) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Reachly: {error}");
            ExitCode::FAILURE
        }
    }
}

/// 把一次配置加载折成「本次要用的配置」与「是否已回退到默认值」。
///
/// 回退只在 `config.ini` 读不了/语法坏掉时发生；调用方据此弹一次对话框并在外壳里显示
/// 「配置文件已重置」（spec §13）。返回 `bool` 而不是把错误吞掉，是为了让这条路径可以被单测钉住。
fn startup_config(loaded: Result<Config, ConfigError>) -> (Config, bool) {
    match loaded {
        Ok(config) => (config, false),
        Err(error) => {
            // windows 子系统的 stderr 通常不可见；这行只在从终端启动时有诊断价值，
            // 真正的用户提示是随后的中文对话框（shell::report_config_reset）。
            eprintln!("Reachly: {error}");
            (Config::default(), true)
        }
    }
}

/// 把外壳的 tracing 事件追加写入 `%LOCALAPPDATA%\Reachly\logs\client.log`。
///
/// `RUST_LOG` 决定级别（默认 [`DEFAULT_LOG_FILTER`]）；文件打不开时只报一句到 stderr，
/// 外壳仍然运行——日志不该成为启动的致命依赖。重复安装（理论上不会）也只报错不 panic。
fn install_client_logging() {
    let logs = logs_dir();
    if let Err(error) = std::fs::create_dir_all(&logs) {
        eprintln!("Reachly: cannot create {}: {error}", logs.display());
        return;
    }
    let path = logs.join("client.log");
    let file = match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(file) => file,
        Err(error) => {
            eprintln!("Reachly: cannot open {}: {error}", path.display());
            return;
        }
    };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER));
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(file)
        .with_ansi(false)
        .with_target(false)
        .finish();
    if let Err(error) = tracing::subscriber::set_global_default(subscriber) {
        eprintln!("Reachly: cannot install the client log subscriber: {error}");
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

#[cfg(test)]
mod tests {
    use super::{DEFAULT_LOG_FILTER, startup_config};
    use reachly_client::config::{Config, ConfigError};
    use tracing::level_filters::LevelFilter;
    use tracing_subscriber::EnvFilter;

    #[test]
    fn the_default_client_log_filter_is_info() {
        let filter = EnvFilter::new(DEFAULT_LOG_FILTER);
        assert_eq!(filter.max_level_hint(), Some(LevelFilter::INFO));
    }

    #[test]
    fn a_broken_config_falls_back_to_defaults_and_flags_the_reset() {
        // spec §13：读不了配置文件 → 用默认值启动 + 让外壳显示「配置文件已重置」。
        let (config, reset) = startup_config(Err(ConfigError::Invalid {
            key: "signaling",
            value: "http://nope".to_owned(),
        }));
        assert_eq!(config, Config::default());
        assert!(reset);
    }

    #[test]
    fn a_readable_config_is_used_and_not_flagged_as_reset() {
        let custom = Config {
            signaling: "ws://127.0.0.1:8080/ws".to_owned(),
            quality: reachly_client::config::Quality::Smooth,
            ..Config::default()
        };
        let (config, reset) = startup_config(Ok(custom.clone()));
        assert_eq!(config, custom);
        assert!(!reset);
    }
}
