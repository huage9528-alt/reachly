//! `reachly-agent` 可执行文件的占位实现。
//!
//! Task 7 只负责采集 → 转换/编码 → 发送管线本身（[`reachly_agent`]）。真正的 bin 装配
//! （参数解析、tracing 初始化、信令/会话接线、Ctrl-C 优雅退出）是 M2 Task 8 的范围；
//! 在那之前运行这个可执行文件会明确失败，而不是假装已经能工作。
fn main() -> std::process::ExitCode {
    eprintln!(
        "reachly-agent: the executable is assembled in M2 Task 8; the capture/encode/send pipeline \
         library is ready"
    );
    std::process::ExitCode::from(2)
}
