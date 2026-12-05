//! `reachly-controller`：控端可执行文件。
//!
//! 本文件只做进程级装配：`--help`、命令行解析、按模式安装日志、选择输出与退出码映射；会话
//! 装配（信令协商、收流、解码、窗口与 stdin 看门狗）在 [`reachly_controller::app`]，其模块
//! 文档是生命周期与线程模型的权威说明。

use std::process::ExitCode;

use reachly_controller::app::{
    ControllerOutput, EventOutput, StdoutOutput, init_logging, parse_options, print_usage, run,
};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args
        .iter()
        .any(|argument| argument == "--help" || argument == "-h")
    {
        print_usage();
        return ExitCode::SUCCESS;
    }
    let options = match parse_options(args) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("reachly-controller: {message}");
            print_usage();
            return ExitCode::FAILURE;
        }
    };
    // The writer depends on the mode: the supervised engine (`--events`) logs to stderr for the
    // shell's `controller.log`, while the CLI keeps its historical stdout writer so m0-m5 captures
    // are unchanged. Nothing logs before this point (parse errors already went to stderr).
    init_logging(options.events);
    // `--events` swaps the output: events on stdout, human lines on stderr. The CLI keeps the
    // original stdout output, so its evidence stays byte-identical.
    let event_output = options.events.then(|| EventOutput::new(std::io::stdout()));
    let out: &dyn ControllerOutput = match &event_output {
        Some(event_output) => event_output,
        None => &StdoutOutput,
    };
    match run(options, out) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("reachly-controller: {error}");
            ExitCode::FAILURE
        }
    }
}
