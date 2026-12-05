//! Reachly 客户端（M6）：一个 `Reachly.exe` 同时承载外壳 UI 与两种引擎模式。
//!
//! # 范围
//!
//! 外壳负责被控/控端的启动与监督（[`config`] 提供持久化设置与引擎 argv 构造，[`engine`] 是
//! 子进程监督器，[`ui_state`] 是把引擎事件折算成卡片状态与外壳动作的纯状态机），引擎模式则是
//! 同进程内对 `reachly-agent` / `reachly-controller` 的装配。本 crate 由后续任务逐步补齐
//! Win32 外壳；当前有配置层、监督器、界面状态机、静态外壳窗口（[`shell`]）、模态设置窗口
//! （[`settings`]）与 `main`。
//!
//! # `unsafe` 边界
//!
//! 按 AGENTS.md §3 的 UI crate 例外，本 crate 允许 Win32/注册表 `unsafe`，但只限四个模块：
//! [`shell`]（主窗口、GDI 绘制、消息循环、单实例）、[`settings`]（设置对话框、原生控件、
//! `MessageBoxW`/`ShellExecuteW`）、[`startup`]（`HKCU\...\Run` 的注册表读写）与 [`screen`]
//! （显示器电源与逃生热键的 Win32 适配）。其余模块（`config`/`engine`/`ui_state`/`main`）没有
//! `unsafe`；每个 `unsafe` 块都在原地用 `// SAFETY:` 说明为什么成立。
//!
//! # 与引擎的契约
//!
//! 外壳不复制引擎的参数语义：它只构造 argv 字符串，是否合法由
//! `reachly_agent::app::parse_options` / `reachly_controller::app::parse_options` 决定。
//! `tests/cli_contract.rs` 钉住这条跨 crate 契约，避免外壳与引擎的 flag 漂移。
//!
//! 引擎事件的字符串协议（`evt ...`）归 `reachly-engine-events`，本 crate 不定义第二份。

pub mod config;
pub mod engine;
pub mod screen;
pub mod settings;
pub mod shell;
pub mod startup;
pub mod ui_state;
