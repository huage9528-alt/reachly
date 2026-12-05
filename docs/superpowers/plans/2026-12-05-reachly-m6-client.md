# Reachly M6 可分发客户端 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 把两个命令行程序变成能发给别人安装的 Windows 客户端 `Reachly.exe`：一个文件、一个窗口，同一台电脑既能被控也能控制，带 5 项配置、稳定设备 ID、安装/卸载脚本。

**Architecture:** 一个 `Reachly.exe` 按参数分三种角色：无参 = Win32 外壳窗口（配置、身份显示、引擎监督，不联网）；`--engine agent` / `--engine controller` = 隐藏引擎子进程，沿用现有采集/编码/传输/解码管线。外壳与引擎用 stdin/stdout 行协议通信（`stop` / `evt ...`），引擎以 `--events` 进入被监督模式。两个旧 CLI bin 保留为薄壳，M0–M5 验收照旧。

**Tech Stack:** Rust 2024、`windows` 0.101（Win32 控件 + GDI 绘制）、现有 reachly-* crate、`embed-resource`（仅构建期）、PowerShell 安装脚本。

**Spec:** `docs/superpowers/specs/2026-12-05-reachly-client-design.md`（下称「M6 spec」，实施前先读它；与主 spec 冲突时以 M6 spec 为准）

## Global Constraints

- 构建前必须执行：`$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"`。宿主是 `x86_64-pc-windows-gnu`，不需要 `--target`。
- 交付前三命令全绿：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`。
- `edition = "2024"`，`windows = "0.101"`；依赖一律 `default-features = false` 起步，新增依赖在提交信息写理由。
- `unsafe` 只允许出现在 `crates/reachly-client/src/shell.rs`，每块必须有 `// SAFETY:` 说明为什么成立。非测试代码禁止 `unwrap()` / `expect()`（bin 启动期允许，须注释）。
- `protocol_version` 保持 1：本次不新增/修改任何 protobuf 消息。身份 seed 导出是本机 API，不是线格式。
- 禁止未声明外发流量：不引入更新检查、遥测、公共 STUN。
- 界面文案硬编码中文，不做 i18n。
- 鼠标键盘与画面热路径不改逻辑，只做「搬进库」的机械移动。
- 温度：不要顺手实现 M6 spec 非目标里的东西（无人值守、托盘、自动更新、双活会话）。

## Review Focus

- **引擎 stdout 混入非事件行或半行**：日志、人类可读输出、被截断的最后一行都可能出现；`reachly-engine-events` 的解析必须拒绝而不 panic（Task 2），`RealHost` 用 `BufReader::read_line` 按行缓冲、无法解析的行直接丢弃（Task 8），端到端在 Task 13 的手工清单里核一次。
- **配置被手改成非法值 / 带 BOM / 有未知键**：不能崩溃或静默清空；该报错的报错并指出键名，未知键忽略，BOM 容忍（Task 7）。
- **外壳被强杀或引擎卡死**：引擎读到 stdin EOF 必须优雅退出（agent 执行按键释放，controller 关窗）；超时未退才强杀并记日志（Task 5/6/8）。
- **输入框粘贴带空格、全角数字、超长内容**：提交前剥离非 ASCII 数字并按 9/8 位校验，错误给中文文案（Task 9）。
- **会话进行中引擎崩溃（非 0 退出）**：界面回到「出错了」并可重试，不能停在「正在停止…」（Task 8/9）。

---

### Task 1: 协议层导出身份 seed

**Files:**
- Modify: `crates/reachly-protocol/src/identity.rs`
- Test: `crates/reachly-protocol/src/identity.rs`（`#[cfg(test)] mod tests`）

**Interfaces:**
- Consumes: 现有 `DeviceIdentity::{from_seed, device_id}`
- Produces: `impl DeviceIdentity { pub fn to_seed(&self) -> [u8; 32] }`

- [ ] **Step 1: 写失败测试**

在 `identity.rs` 的测试模块里加：

```rust
#[test]
fn the_seed_round_trips_and_keeps_the_device_id() {
    let seed = [7u8; 32];
    let identity = DeviceIdentity::from_seed(seed);
    assert_eq!(identity.to_seed(), seed);
    assert_eq!(
        DeviceIdentity::from_seed(identity.to_seed()).device_id(),
        identity.device_id()
    );
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-protocol the_seed_round_trips -- --nocapture`
Expected: 编译失败，`no method named to_seed`

- [ ] **Step 3: 实现**

`to_seed` 返回 `self.key.to_bytes()`（`SigningKey::to_bytes() -> [u8; 32]`）；函数上加一行注释说明「私钥导出只用于本机持久化，不过线」。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p reachly-protocol`
Expected: PASS（含既有测试）

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-protocol/src/identity.rs
git commit -m "feat(protocol): export the identity seed for local persistence"
```

---

### Task 2: 父子进程事件词汇 crate

**Files:**
- Create: `crates/reachly-engine-events/Cargo.toml`
- Create: `crates/reachly-engine-events/src/lib.rs`
- Test: `crates/reachly-engine-events/src/lib.rs`（同文件 `mod tests`）

**Interfaces:**
- Produces:
  - `pub enum EndReason { LocalStop, PeerClosed, Transport, Shutdown }`
  - `pub enum ErrorCode { Signaling, Auth, Offline, Display, Capture, Encoder, Transport, Config, Internal }`
  - `pub enum EngineEvent { Ready { id: String, password: String }, Waiting, Connected { session: String }, Ended { reason: EndReason }, Connecting, MediaReady, Fatal { code: ErrorCode } }`
  - `impl EngineEvent { pub fn line(&self) -> String; pub fn parse(line: &str) -> Option<EngineEvent> }`

**格式（M6 spec §6.2，逐字实现）：** `evt <name>[ key=value]*`，单空格分隔，值不得含空格；`Ready` 行形如 `evt ready id=482193776 password=73912054`。未知事件名、缺字段、值含空格、多余字段一律返回 `None`。

- [ ] **Step 1: 建 crate 与失败测试**

`crates/reachly-engine-events/Cargo.toml`：

```toml
[package]
name = "reachly-engine-events"
version.workspace = true
edition.workspace = true
license.workspace = true

[dependencies]
# 本 crate 只做纯字符串编解码，零依赖。
```

workspace 的 `members = ["crates/*"]` 会自动带上。测试（`src/lib.rs` 内）：

```rust
#[test]
fn every_variant_round_trips() {
    let events = [
        EngineEvent::Ready { id: "482193776".into(), password: "73912054".into() },
        EngineEvent::Waiting,
        EngineEvent::Connected { session: "17".into() },
        EngineEvent::Ended { reason: EndReason::PeerClosed },
        EngineEvent::Connecting,
        EngineEvent::MediaReady,
        EngineEvent::Fatal { code: ErrorCode::Auth },
    ];
    for event in events {
        assert_eq!(EngineEvent::parse(&event.line()), Some(event), "{}", event.line());
    }
}

#[test]
fn malformed_lines_are_rejected() {
    for line in [
        "ready id=1 password=2",            // 没有 evt 前缀
        "evt ready id=482193776",           // 缺 password
        "evt ready id=48 219 password=x",   // 值里有空格
        "evt nope",                         // 未知事件
        "evt fatal code=turbo",             // 未知错误码
        "evt ended reason=turbo",           // 未知结束原因
        "evt ready id=1 password=2 extra=3",// 多余字段
        "evt ready id=1 id=2 password=3",   // 重复字段
    ] {
        assert_eq!(EngineEvent::parse(line), None, "{line}");
    }
}

#[test]
fn fatal_codes_are_complete() {
    // 每个错误码都必须能编码再解析，防止新增变体时漏掉映射。
    let codes = [
        ErrorCode::Signaling, ErrorCode::Auth, ErrorCode::Offline,
        ErrorCode::Display, ErrorCode::Capture, ErrorCode::Encoder,
        ErrorCode::Transport, ErrorCode::Config, ErrorCode::Internal,
    ];
    for code in codes {
        assert_eq!(
            EngineEvent::parse(&EngineEvent::Fatal { code }.line()),
            Some(EngineEvent::Fatal { code })
        );
    }
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-engine-events`
Expected: 编译失败（类型与函数都不存在）

- [ ] **Step 3: 实现**

`EngineEvent::line` 按变体拼字符串；`parse` 用 `split(' ')` 切 token，首 token 必须是 `evt`，次 token 是事件名，其余必须是 `key=value` 且值非空、不含空格、键不重复；`Fatal` 只认 `code=`，`Ended` 只认 `reason=`，`Ready` 要求 `id=` 与 `password=` 同时出现且顺序不限。错误码/结束原因的字符串用小写下划线，与 M6 spec §6.2 一致（`local_stop`、`peer_closed`、`media_ready` 等）。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p reachly-engine-events`
Expected: PASS（3 个测试）

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-engine-events Cargo.lock
git commit -m "feat(engine-events): add the parent-child event vocabulary"
```

---

### Task 3: 受控端会话装配下沉到库

**Files:**
- Create: `crates/reachly-agent/src/app.rs`
- Modify: `crates/reachly-agent/src/main.rs`（收缩为装配）
- Modify: `crates/reachly-agent/src/lib.rs`（`pub mod app;` + 导出）
- Modify: `crates/reachly-agent/Cargo.toml`（加 `reachly-engine-events`）

**Interfaces:**
- Consumes: Task 2 的 `EngineEvent`
- Produces:
  - `pub struct AgentOptions { pub url: String, pub display: usize, pub fps: u32, pub bitrate_bps: u32, pub max_bitrate_bps: u32, pub relay_bitrate_bps: u32, pub password: Option<String>, pub stun_urls: Vec<String>, pub turn_urls: Vec<String>, pub ice_policy: Option<IcePolicy>, pub diagnostic_cursor: bool, pub identity: Option<std::path::PathBuf>, pub events: bool }`
  - `pub fn parse_options(args: Vec<String>) -> Result<AgentOptions, String>`
  - `pub fn print_usage()`
  - `pub fn init_logging(events: bool)`（`events` 为真时 tracing 写 stderr、为假时保持今天的 stdout；由 bin 在解析完参数后按 `options.events` 调用）
  - `pub async fn run(options: AgentOptions, out: &dyn AgentOutput) -> Result<(), AppError>`
  - `pub trait AgentOutput { fn human(&self, line: &str); fn event(&self, event: &EngineEvent); }`
  - `pub struct StdoutOutput;`（`human` → `println!`，`event` → 忽略）
  - `pub struct AppError(Box<dyn std::error::Error + Send + Sync>);`（`impl Display` / `std::error::Error`）

**移动范围（机械移动，不改逻辑）：** `main.rs` 里除 `fn main()` 与 `#[cfg(test)] mod tests` 之外的全部条目——所有 `const`、`Options`（改名为 `AgentOptions`）、`IcePolicy`、`ActiveDisplay`、`InputTask`、`SessionStep`、`SessionEnd`、`parse_options`、`next_value`、`parse_value`、`push_urls`、`print_usage`、`run`（改名 `run` 的 async 主体为 `run`）、`run_agent`、`effective_bitrate_limits`、`run_session`、`random_one_time_password`、`session_config`、`session_end_for`、`send_display_list`、`adaptive_line`、`bitrate_summary`、`init_logging`。核对清单：`grep -n "^\(pub \)\?\(async \)\?fn \|^struct \|^enum \|^const \|^impl \|^type " crates/reachly-agent/src/main.rs`，除 `fn main` 外每条都要落到 `app.rs`。

本任务**只**做移动与签名变更：`--events` 的解析在本任务加入 `AgentOptions`（字段 `events: bool`，解析 `--events` 开关），但事件发射留到 Task 5；`--identity` 字段本任务加入解析、行为留到 Task 4。

- [ ] **Step 1: 记录基线**

Run: `cargo test -p reachly-agent`
Expected: 全部 PASS，记下测试数量（后续必须相同）

- [ ] **Step 2: 建 `app.rs` 并移动**

把 Step 1 清单里的条目原样剪到 `app.rs`；`main.rs` 变为约 60 行：

```rust
fn main() -> std::process::ExitCode {
    reachly_agent::app::init_process_dpi_awareness_or_exit();  // 或复用现有调用点
    // 见 Step 3：DPI、日志、--help、parse_options、runtime、run，退出码映射与今天一致
}
```

`run` 的签名改为接收 `&dyn AgentOutput`，内部所有 `println!` 换成 `out.human(...)`。**输出文本逐字不变**（m0–m5 验收 grep 的字符串不能变）。

- [ ] **Step 3: 保持 CLI 行为**

`main.rs` 保留：`--help`/`-h` 短路、`parse_options` 错误打印到 stderr 并返回 `FAILURE`、`run` 错误打印 `reachly-agent: {error}`。`init_logging` 的逻辑原样搬进 `app.rs` 并由 `main` 调用。

- [ ] **Step 4: 编译、测试、静态检查**

Run: `cargo test -p reachly-agent && cargo clippy -p reachly-agent --all-targets -- -D warnings && cargo fmt --all`
Expected: 测试数量与 Step 1 相同、全 PASS；clippy 零告警

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-agent
git commit -m "refactor(agent): move session assembly into the library"
```

---

### Task 4: 受控端身份持久化（DPAPI）

**Files:**
- Create: `crates/reachly-agent/src/identity.rs`
- Modify: `crates/reachly-agent/src/lib.rs`、`Cargo.toml`（`windows` 加 `Win32_Security_Cryptography`、`Win32_Foundation`）
- Modify: `crates/reachly-agent/src/app.rs`（`--identity` 生效）
- Test: `crates/reachly-agent/src/identity.rs`（`mod tests`）

**Interfaces:**
- Produces:
  - `pub trait IdentityStore { fn load(&self) -> Result<Option<[u8; 32]>, IdentityError>; fn save(&self, seed: &[u8; 32]) -> Result<(), IdentityError>; }`
  - `pub struct DpapiStore { /* path */ }` + `pub fn new(path: impl Into<PathBuf>) -> Self`
  - `pub struct MemoryStore`（测试/无盘用）+ `pub fn new() -> Self`
  - `pub struct LoadedIdentity { pub identity: DeviceIdentity, pub device_id: DeviceId }`
  - `pub fn load_or_create(store: &dyn IdentityStore) -> Result<LoadedIdentity, IdentityError>`
  - `pub enum IdentityError { Corrupt(String), Io(String), Crypto(String) }`
- `app.rs`：`AgentOptions.identity: Option<PathBuf>` 非空时用 `load_or_create(&DpapiStore::new(path))`，为空时保持 `DeviceIdentity::generate()`。

**文件格式（M6 spec §8）：** 8 字节魔数 `b"RCHLK1\0\0"` + DPAPI blob；用户范围（`CRYPTPROTECT_UI_FORBIDDEN`，不加 `CRYPTPROTECT_LOCAL_MACHINE`）。

- [ ] **Step 1: 写失败测试**

```rust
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
    assert!(matches!(load_or_create(&store), Err(IdentityError::Corrupt(_))));
}

#[test]
fn dpapi_round_trip() {
    // 前置条件：Windows 用户会话可用 DPAPI。CI 无桌面时手工运行。
    // #[ignore] 由运行者决定：cargo test -p reachly-agent dpapi_round_trip -- --ignored
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-agent identity`
Expected: 编译失败

- [ ] **Step 3: 实现**

`MemoryStore` 用 `Mutex<Option<[u8; 32]>>`；`with_corrupt()` 让 `load` 返回 `Err(Corrupt)`。`DpapiStore::load` 读文件、校验魔数、`CryptUnprotectData`、检查长度 32；`save` 写临时文件再 rename。`load_or_create`：`load()` 为 `Some` → `from_seed`；`None` → `generate()` → `save()`；`Err` 原样返回（**不重建**）。`app.rs` 里把 identity 传入 `AgentSession::register_with`。

- [ ] **Step 4: 跑测试、clippy**

Run: `cargo test -p reachly-agent && cargo clippy -p reachly-agent --all-targets -- -D warnings`
Expected: PASS

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-agent
git commit -m "feat(agent): persist the device identity behind DPAPI"
```

---

### Task 5: 受控端事件输出与被监督模式

**Files:**
- Modify: `crates/reachly-agent/src/app.rs`（事件发射点、`EventOutput`、stdin 看门狗）
- Test: `crates/reachly-agent/src/app.rs`（`mod tests`）

**Interfaces:**
- Produces:
  - `pub struct EventOutput<W: std::io::Write + Send> { /* ... */ }` + `pub fn new(out: W) -> Self`：`event` 写一行 `event.line() + "\n"`；`human` 写 `stderr` 并**丢弃**（不写 stdout）。
  - `pub fn spawn_stop_watcher<R: std::io::BufRead + Send + 'static>(input: R, shutdown: tokio::sync::watch::Sender<bool>) -> std::thread::JoinHandle<()>`：读到 `stop` 或 EOF 时 `shutdown.send(true)`；其他行忽略。
  - `AgentOptions.events` 为真时：用 `EventOutput`，并启动 `spawn_stop_watcher(stdin.lock(), shutdown_tx.clone())`；为假时：用 `StdoutOutput`，**不**启动看门狗。

**事件注入点（与现有日志点重合，必须都在）：**
| 时机 | 事件 |
|---|---|
| 注册成功后、打印 ID/密码处 | `Ready { id, password }`（人类输出同时保留在 `StdoutOutput` 下，供 CLI 使用） |
| 进入等待 | `Waiting` |
| 会话建立（`accepted` 拿到） | `Connected { session: accepted.session_id.clone() }` |
| 一次会话结束 | `Ended { reason }`（映射见下） |
| 致命 signaling 错误 | `Fatal { code: ErrorCode::Signaling }` |
| 显示器枚举/采集/编码器初始化失败 | `Fatal { code }`（`Display`/`Capture`/`Encoder`） |

`Ended.reason` 映射：用户停止/信号 → `Shutdown`；对端关闭 → `PeerClosed`；传输错误 → `Transport`；其余 → `LocalStop`。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn event_output_writes_exactly_one_line_per_event() {
    let mut buffer = Vec::new();
    {
        let out = EventOutput::new(&mut buffer);
        out.event(&EngineEvent::Waiting);
        out.human("agent waiting");
    }
    assert_eq!(String::from_utf8(buffer).expect("utf8"), "evt waiting\n");
}

#[test]
fn the_stop_watcher_reacts_to_stop_and_to_eof() {
    for input in [&b"stop\n"[..], &b""[..]] {
        let (tx, rx) = tokio::sync::watch::channel(false);
        let handle = spawn_stop_watcher(input, tx);
        handle.join().expect("watcher thread");
        assert!(*rx.borrow(), "input {input:?} must request shutdown");
    }
}

#[test]
fn the_stop_watcher_ignores_other_lines() {
    let (tx, rx) = tokio::sync::watch::channel(false);
    spawn_stop_watcher(&b"password 1\nnonsense\n"[..], tx).join().expect("watcher");
    assert!(*rx.borrow(), "EOF after ignored lines must still request shutdown");
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-agent event_output`
Expected: 编译失败

- [ ] **Step 3: 实现**

`EventOutput` 用 `Mutex<W>`；`event` 调 `line()` 后写一行；`human` 写 `std::io::stderr()`。看门狗用 `BufRead::read_line` 循环，忽略读取错误（EOF 也算停止）。`app::run` 开头按 `options.events` 选择输出并（仅事件模式）启动看门狗，把 `shutdown_rx` 与现有 Ctrl-C 通道合并（现有代码用 `watch::channel(false)`；看门狗与 Ctrl-C 都往同一个 sender 写）。

**密码卫生：** 事件模式下 `human` 不得包含密码（`agent one-time password = ...` 那行只在 `StdoutOutput` 下出现）。

- [ ] **Step 4: 跑测试、clippy**

Run: `cargo test -p reachly-agent && cargo clippy -p reachly-agent --all-targets -- -D warnings`
Expected: PASS

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-agent
git commit -m "feat(agent): emit engine events and stop on stdin EOF"
```

---

### Task 6: 控端会话装配下沉 + stdin 密码 + 事件

**Files:**
- Create: `crates/reachly-controller/src/app.rs`
- Modify: `crates/reachly-controller/src/main.rs`（收缩）、`src/lib.rs`、`Cargo.toml`（加 `reachly-engine-events`）
- Test: `crates/reachly-controller/src/app.rs`（`mod tests`）

**Interfaces:**
- Produces（与 agent 同形）：
  - `pub struct ControllerOptions { /* 现有字段 + password_stdin: bool + events: bool + ice_policy + stun_urls + turn_urls */ }`
  - `pub fn parse_options(args: Vec<String>) -> Result<ControllerOptions, String>`
  - `pub fn print_usage()`
  - `pub fn init_logging(events: bool)`（`events` 为真时 tracing 写 stderr、为假时保持今天的 stdout；由 bin 在解析完参数后按 `options.events` 调用）
  - `pub fn run(options: ControllerOptions, out: &dyn ControllerOutput) -> Result<(), AppError>`
  - `pub trait ControllerOutput { fn human(&self, line: &str); fn event(&self, event: &EngineEvent); }`
  - `pub struct EventOutput<W: Write + Send>` / `pub struct StdoutOutput`（与 agent 同语义，各自实现，不共享 trait）
  - `pub fn parse_auth_line(line: &str) -> Option<String>`：接受 `password <8 digits>`，返回密码
  - `pub fn spawn_control_watcher(hwnd: HWND)`：读 `std::io::stdin()` 的行，读到 `stop` 或 EOF → `PostMessageW(hwnd, WM_CLOSE, 0, 0)`；其他行忽略。由 `run` 在窗口创建之后、连接完成之后启动（只在 `events` 为真时）。
- 校验：`--password` 与 `--password-stdin` 必须二选一，否则 `parse_options` 报错；`--password-stdin` 时在连接前从 stdin 读一行，解析失败按致命 `ErrorCode::Config` 退出。

**事件注入点：** 连接开始 `Connecting`；媒体会话就绪 `MediaReady`；鉴权失败 `Fatal { Auth }`；目标不在线 `Fatal { Offline }`；信令/传输失败 `Fatal { Signaling | Transport }`；正常结束 `Ended { PeerClosed }`。

**移动范围：** 与 Task 3 相同规则——`main.rs` 除 `fn main` 与测试外全部搬进 `app.rs`，人类输出文本逐字不变。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn auth_line_is_exactly_prefixed_and_eight_digits() {
    assert_eq!(parse_auth_line("password 73912054").as_deref(), Some("73912054"));
    for bad in ["73912054", "password 7391", "password 7391205a", "password  73912054"] {
        assert_eq!(parse_auth_line(bad), None, "{bad}");
    }
}

#[test]
fn password_and_password_stdin_are_mutually_exclusive() {
    let error = parse_options(
        ["--target", "482193776", "--password", "73912054", "--password-stdin"].map(str::to_owned).to_vec(),
    )
    .expect_err("both sources");
    assert!(error.contains("--password-stdin"), "{error}");
    assert!(parse_options(["--target", "482193776", "--password-stdin"].map(str::to_owned).to_vec()).is_ok());
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-controller`
Expected: 编译失败

- [ ] **Step 3: 实现**

按 Interface 实现；`main.rs` 只做 `--help`、`parse_options`、`run`、退出码映射。密码行在握手前从 stdin 读；`events` 为真时，`run` 在 `Window::new` 之后启动 `spawn_control_watcher(hwnd)`（`unsafe` 只在这里做一次 `PostMessageW`，带 `// SAFETY:`）。人类输出文本不变（m3/m4/m5 验收命令 grep 的字符串保持）。

- [ ] **Step 4: 跑测试、clippy**

Run: `cargo test -p reachly-controller && cargo clippy -p reachly-controller --all-targets -- -D warnings`
Expected: PASS

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-controller
git commit -m "refactor(controller): move session assembly into the library"
```

---

### Task 7: 客户端 crate 骨架与配置

**Files:**
- Create: `crates/reachly-client/Cargo.toml`
- Create: `crates/reachly-client/src/main.rs`（先只做 `--version` 与占位分派）
- Create: `crates/reachly-client/src/lib.rs`
- Create: `crates/reachly-client/src/config.rs`
- Test: `crates/reachly-client/src/config.rs`（`mod tests`）+ `crates/reachly-client/tests/cli_contract.rs`

**Interfaces:**
- Produces:
  - `pub const DEFAULT_SIGNALING: &str = "wss://ws.wehuag.top/ws";`、`pub const DEFAULT_TURN: &str = "turn:101.37.215.153:3479?transport=udp";`
  - `pub enum Quality { Smooth, Balanced, Sharp }`（`#[derive(Debug, Clone, Copy, PartialEq, Eq)]`，`Default` 为 `Balanced`）
  - `pub struct Config { pub signaling: String, pub turn: String, pub quality: Quality, pub display: usize, pub autostart: bool }`（`#[derive(Debug, Clone, PartialEq, Eq)]`，`Default` 见 §7 表）
  - `pub enum ConfigError { Io(String), Invalid { key: &'static str, value: String } }`
  - `impl Config { pub fn load_or_default(path: &Path) -> Result<Self, ConfigError>; pub fn parse(text: &str) -> Result<Self, ConfigError>; pub fn validate(&self) -> Result<(), ConfigError>; pub fn to_ini(&self) -> String; pub fn save(&self, path: &Path) -> Result<(), ConfigError>; pub fn agent_args(&self, identity: &Path) -> Vec<String>; pub fn controller_args(&self, target: &str) -> Vec<String> }`
  - `impl Quality { pub fn key(self) -> &'static str; pub fn label(self) -> &'static str; pub fn from_key(value: &str) -> Option<Self>; pub fn stream(self) -> (u32, u32, u32) }`（fps、bitrate、max-bitrate）
  - `pub fn logs_dir() -> PathBuf`（`%LOCALAPPDATA%\Reachly\logs`）
  - `pub fn data_dir() -> PathBuf`（`%LOCALAPPDATA%\Reachly`）

**`Cargo.toml` 依赖（顺序与理由写注释）：** `reachly-agent`、`reachly-controller`、`reachly-engine-events`、`reachly-protocol`、`reachly-capture-win`、`windows`（`Win32_Foundation`, `Win32_UI_WindowsAndMessaging`, `Win32_UI_Controls`, `Win32_Graphics_Gdi`, `Win32_System_Registry`, `Win32_System_LibraryLoader`, `Win32_UI_HiDpi`, `Win32_UI_Shell`, `Win32_System_Threading`）、`thiserror`、`tracing`、`tracing-subscriber`。`[[bin]] name = "Reachly"`。

**`agent_args` 精确输出**（顺序固定）：`--url <signaling>`、`--turn <turn>`（`turn` 为空则省略）、`--fps <n>`、`--bitrate <n>`、`--max-bitrate <n>`、`--display <n>`、`--identity <path>`、`--events`。
**`controller_args` 精确输出：** `--url <signaling>`、`--turn <turn>`（空则省略）、`--target <target>`、`--password-stdin`、`--events`。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn defaults_apply_when_the_file_is_missing() {
    let config = Config::load_or_default(Path::new("definitely/not/here.ini")).expect("defaults");
    assert_eq!(config, Config::default());
}

#[test]
fn save_then_load_round_trips_every_field() {
    let dir = std::env::temp_dir().join(format!("reachly-config-{}", std::process::id()));
    let path = dir.join("config.ini");
    let config = Config { signaling: "ws://127.0.0.1:8080/ws".into(), turn: String::new(), quality: Quality::Sharp, display: 2, autostart: true };
    config.save(&path).expect("save");
    assert_eq!(Config::load_or_default(&path).expect("load"), config);
    assert!(!path.with_extension("ini.tmp").exists(), "atomic write must not leave a temp file");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn invalid_values_name_the_key() {
    let error = Config::parse("[connection]\nsignaling=http://nope\n").expect_err("scheme");
    assert!(format!("{error}").contains("signaling"), "{error}");
    let error = Config::parse("[stream]\nquality=turbo\n").expect_err("quality");
    assert!(format!("{error}").contains("quality"), "{error}");
    let error = Config::parse("[stream]\ndisplay=-1\n").expect_err("display");
    assert!(format!("{error}").contains("display"), "{error}");
}

#[test]
fn unknown_keys_and_a_bom_are_tolerated() {
    let config = Config::parse("\u{feff}[stream]\nquality=smooth\nfuture=1\n").expect("tolerant parse");
    assert_eq!(config.quality, Quality::Smooth);
}

#[test]
fn quality_maps_to_the_spec_streams() {
    assert_eq!(Quality::Smooth.stream(), (30, 3_000_000, 3_000_000));
    assert_eq!(Quality::Balanced.stream(), (60, 8_000_000, 8_000_000));
    assert_eq!(Quality::Sharp.stream(), (60, 12_000_000, 12_000_000));
    assert_eq!(Quality::Balanced.label(), "均衡");
}

#[test]
fn empty_turn_omits_the_flag() {
    let config = Config { turn: String::new(), ..Config::default() };
    assert!(!config.agent_args(Path::new("id.key")).iter().any(|a| a == "--turn"));
    assert!(!config.controller_args("482193776").iter().any(|a| a == "--turn"));
}
```

`tests/cli_contract.rs`（跨 crate 契约，防漂移）：

```rust
#[test]
fn the_agent_accepts_the_arguments_the_shell_builds() {
    let config = reachly_client::config::Config::default();
    let args = config.agent_args(std::path::Path::new("identity.key"));
    reachly_agent::app::parse_options(args).expect("agent must accept shell argv");
}

#[test]
fn the_controller_accepts_the_arguments_the_shell_builds() {
    let config = reachly_client::config::Config::default();
    let args = config.controller_args("482193776");
    reachly_controller::app::parse_options(args).expect("controller must accept shell argv");
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-client`
Expected: 编译失败（crate 不存在）

- [ ] **Step 3: 实现**

INI 解析手写：去 BOM、按行、`#`/`;` 开头忽略、`[section]` 跟踪、`key=value` 去首尾空白；已知键按 §7 表校验；未知键忽略。`save` 写 `<path>.tmp` 再 `std::fs::rename`。`main.rs` 现只处理 `--version`（打印 `Reachly <CARGO_PKG_VERSION>`）和无法识别的参数（打印简短 usage 到 stderr，退出码 2）。

- [ ] **Step 4: 跑测试、clippy、fmt**

Run: `cargo test -p reachly-client && cargo clippy -p reachly-client --all-targets -- -D warnings && cargo fmt --all`
Expected: PASS

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-client Cargo.lock
git commit -m "feat(client): add the config file and shell argument builders"
```

---

### Task 8: 引擎监督

**Files:**
- Create: `crates/reachly-client/src/engine.rs`
- Test: `crates/reachly-client/src/engine.rs`（`mod tests`）

**Interfaces:**
- Produces:
  - `pub enum Role { Agent, Controller }`
  - `pub enum EngineSignal { Event(EngineEvent), Exited(i32) }`
  - `pub enum StopOutcome { Exited(i32), Killed, NotRunning }`
  - `pub trait EngineHost { fn spawn(&mut self, role: Role, args: &[String]) -> Result<(), String>; fn write(&mut self, line: &str) -> Result<(), String>; fn drain(&mut self) -> Vec<EngineSignal>; fn stop(&mut self, timeout: std::time::Duration) -> StopOutcome; fn running(&self) -> bool; }`
  - `pub struct RealHost { /* ... */ }` + `RealHost::new(exe: PathBuf, log_dir: PathBuf)`
  - `pub struct Supervisor { host: Box<dyn EngineHost>, role: Option<Role> }` + `Supervisor::new(host)`、`pub fn start(&mut self, role: Role, args: &[String]) -> Result<(), String>`、`pub fn drain(&mut self) -> Vec<EngineSignal>`、`pub fn stop(&mut self, timeout: Duration) -> StopOutcome`、`pub fn role(&self) -> Option<Role>`、`pub fn running(&self) -> bool`

**RealHost 行为：** 用 `std::process::Command::new(current_exe)` + `--engine <role>` + args；`stdin/stdout/stderr` 全 piped；`std::os::windows::process::CommandExt::creation_flags(0x0800_0000)`（`CREATE_NO_WINDOW`，安全 API，不需要 unsafe）。启动两个线程：stdout 逐行 `EngineEvent::parse` → 发 `EngineSignal::Event`（无法解析的行**丢弃**，半行由 `BufReader::read_line` 缓冲）；stderr 逐行写 `log_dir/<role>.log`（打开时若已存在且 > 2 MiB，先改名为 `.1`）。第三个线程 `child.wait()` → 发 `Exited(code)`。`stop`：写 `stop\n`，用 `mpsc::RecvTimeoutError` 等 `Exited`；超时 `child.kill()` → `Exited` 或不等待直接返回 `Killed`。

- [ ] **Step 1: 写失败测试（用 `FakeHost`）**

```rust
struct FakeHost {
    scripted: Vec<EngineSignal>,
    stop_outcome: StopOutcome,
}

impl FakeHost { fn new(writes: Arc<Mutex<Vec<String>>>, scripted: Vec<EngineSignal>, stop_outcome: StopOutcome) -> Self { /* ... */ } }

impl EngineHost for FakeHost { /* spawn/write 记录到共享 writes；drain 交出 scripted；stop 返回 stop_outcome */ }

#[test]
fn draining_forwards_scripted_events_in_order() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let host = FakeHost::new(Arc::clone(&writes), vec![
        EngineSignal::Event(EngineEvent::Waiting),
        EngineSignal::Event(EngineEvent::Fatal { code: ErrorCode::Auth }),
        EngineSignal::Exited(1),
    ], StopOutcome::NotRunning);
    let mut supervisor = Supervisor::new(Box::new(host));
    supervisor.start(Role::Agent, &[]).expect("start");
    assert_eq!(
        supervisor.drain(),
        vec![
            EngineSignal::Event(EngineEvent::Waiting),
            EngineSignal::Event(EngineEvent::Fatal { code: ErrorCode::Auth }),
            EngineSignal::Exited(1),
        ]
    );
}

#[test]
fn stop_writes_the_control_line_and_reports_the_outcome() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let host = FakeHost::new(Arc::clone(&writes), vec![], StopOutcome::Exited(0));
    let mut supervisor = Supervisor::new(Box::new(host));
    supervisor.start(Role::Agent, &[]).expect("start");
    assert_eq!(supervisor.stop(std::time::Duration::from_secs(1)), StopOutcome::Exited(0));
    assert!(writes.lock().expect("writes").iter().any(|line| line == "stop\n"));
}

#[test]
fn a_timeout_is_reported_as_killed() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let host = FakeHost::new(Arc::clone(&writes), vec![], StopOutcome::Killed);
    let mut supervisor = Supervisor::new(Box::new(host));
    supervisor.start(Role::Agent, &[]).expect("start");
    assert_eq!(supervisor.stop(std::time::Duration::from_secs(1)), StopOutcome::Killed);
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-client engine`
Expected: 编译失败

- [ ] **Step 3: 实现**

按 Interface 实现；`FakeHost` 放测试模块，`Supervisor` 只依赖 trait。日志写入用 `std::fs::OpenOptions::append(true)`。

- [ ] **Step 4: 跑测试、clippy**

Run: `cargo test -p reachly-client && cargo clippy -p reachly-client --all-targets -- -D warnings`
Expected: PASS

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-client
git commit -m "feat(client): supervise engine child processes"
```

---

### Task 9: 界面状态机与文案

**Files:**
- Create: `crates/reachly-client/src/ui_state.rs`
- Test: `crates/reachly-client/src/ui_state.rs`（`mod tests`）

**Interfaces:**
- Produces:
  - `pub enum AgentCard { Starting, Waiting { password: String }, Connected { password: String }, Stopping, Idle, Paused, Failed(ErrorCode) }`（`Debug, Clone, PartialEq, Eq`）
  - `pub enum ControllerCard { Idle, Connecting { target: String }, Active, Finished, Failed(ErrorCode) }`（同上）
  - `pub enum Dot { Gray, Accent, Danger }`
  - `pub enum Effect { SpawnAgent, StopAgent, SpawnController { target: String, password: String }, HideSelf, ShowSelf, Copy(String), Notice(&'static str) }`（`Debug, Clone, PartialEq, Eq`）
  - `pub enum Action { StartAgent, StopAgent, Connect { id: String, password: String }, CopyId, CopyPassword }`
  - `pub enum UiError { InvalidDeviceId, InvalidPassword, AgentBusy }`（`Debug, Clone, Copy, PartialEq, Eq`）+ `pub fn message_zh(self) -> &'static str`
  - `pub struct Model { pub device_id: String, pub agent: AgentCard, pub controller: ControllerCard, pub auto_paused: bool, pub pending_controller: Option<(String, String)>, pub notice: Option<String> }`（`pending_controller` 存 `(目标 ID, 密码)`）
  - `impl Model`：`new(device_id) -> Self`、`on_agent_event(&mut self, EngineEvent) -> Vec<Effect>`、`on_agent_exit(&mut self, i32) -> Vec<Effect>`、`on_controller_event(&mut self, EngineEvent) -> Vec<Effect>`、`on_controller_exit(&mut self, i32) -> Vec<Effect>`、`request(&mut self, Action) -> Result<Vec<Effect>, UiError>`、`password_display(&self) -> Option<String>`、`id_display(&self) -> String`、`status(&self) -> (&'static str, Dot)`（`Failed` 的文案动态，故返回 `String` 更合适：`pub fn status(&self) -> (String, Dot)`）
  - `impl ErrorCode { pub fn message_zh(self) -> &'static str }`
  - `pub fn sanitize_digits(raw: &str) -> String`（只保留 ASCII 数字，兼容全角 `０-９`）

**状态迁移（M6 spec §9.5/§9.6，逐条实现）：** `Starting --Ready--> Waiting`；`Waiting --Connected--> Connected`；`Connected --Ended--> Waiting`（引擎仍在线）；`Waiting|Connected --StopAgent--> Stopping`；`Stopping --exit(0)--> Idle`；`--exit(≠0)--> Failed(Internal)`；任意运行态 `--Fatal--> Failed(code)`；`Waiting|Starting|Stopping --Connect 请求--> auto_paused=true + [StopAgent] + pending_controller=Some((id, 密码))`；`Stopping --exit--> agent=Paused + [SpawnController{target, password}]`；`Idle|Failed --Connect 请求--> agent=Paused + [SpawnController]` 且 `auto_paused=false`；`Connected --Connect 请求--> Err(AgentBusy)`；`Controller Active --MediaReady--> [HideSelf] + Active`；controller 退出 → `Finished|Failed` + `[ShowSelf]`，若 `auto_paused` 则 `SpawnAgent` 且 `agent=Starting`、`auto_paused=false`，否则保持原状态。`CopyId` 复制纯数字；`CopyPassword` 在没有密码时返回空 effects（界面侧按钮本来就是禁用的）。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn digits_are_sanitized_before_validation() {
    assert_eq!(sanitize_digits("482 193 776"), "482193776");
    assert_eq!(sanitize_digits("４８２１９３７７６"), "482193776");
    assert_eq!(sanitize_digits("abc"), "");
}

#[test]
fn connect_needs_nine_and_eight_digits() {
    let mut model = Model::new("482193776".into());
    assert_eq!(model.request(Action::Connect { id: "48219377".into(), password: "73912054".into() }), Err(UiError::InvalidDeviceId));
    assert_eq!(model.request(Action::Connect { id: "482193776".into(), password: "7391205".into() }), Err(UiError::InvalidPassword));
    assert!(model.request(Action::Connect { id: "482 193 776".into(), password: "7391 2054".into() }).is_ok());
}

#[test]
fn connecting_while_connected_is_refused_with_a_sentence() {
    let mut model = Model::new("482193776".into());
    model.on_agent_event(EngineEvent::Ready { id: "482193776".into(), password: "73912054".into() });
    model.on_agent_event(EngineEvent::Connected { session: "1".into() });
    let error = model.request(Action::Connect { id: "111111111".into(), password: "22222222".into() }).expect_err("busy");
    assert_eq!(error, UiError::AgentBusy);
    assert!(error.message_zh().contains("正在控制"));
}

#[test]
fn a_pending_controller_starts_only_after_the_agent_has_stopped() {
    let mut model = Model::new("482193776".into());
    model.on_agent_event(EngineEvent::Ready { id: "482193776".into(), password: "73912054".into() });
    let effects = model.request(Action::Connect { id: "111111111".into(), password: "22222222".into() }).expect("queued");
    assert_eq!(effects, vec![Effect::StopAgent]);
    assert!(model.auto_paused);
    let effects = model.on_agent_exit(0);
    assert_eq!(
        effects,
        vec![Effect::SpawnController { target: "111111111".into(), password: "22222222".into() }]
    );
    assert!(model.pending_controller.is_none());
    assert!(matches!(model.agent, AgentCard::Paused));
}

#[test]
fn copying_sends_plain_digits_and_needs_a_password() {
    let mut model = Model::new("482193776".into());
    assert_eq!(model.request(Action::CopyId).expect("copy"), vec![Effect::Copy("482193776".into())]);
    assert_eq!(model.request(Action::CopyPassword).expect("copy"), vec![]);
    model.on_agent_event(EngineEvent::Ready { id: "482193776".into(), password: "73912054".into() });
    assert_eq!(model.request(Action::CopyPassword).expect("copy"), vec![Effect::Copy("73912054".into())]);
}

#[test]
fn stopping_returns_to_idle_but_a_crash_reports_failure() {
    let mut model = Model::new("482193776".into());
    model.request(Action::StopAgent).expect("stop");
    assert!(matches!(model.agent, AgentCard::Stopping));
    assert!(model.on_agent_exit(0).is_empty());
    assert!(matches!(model.agent, AgentCard::Idle));
    assert!(model.password_display().is_none());

    let mut model = Model::new("482193776".into());
    model.on_agent_event(EngineEvent::Waiting);
    assert!(matches!(model.on_agent_exit(3)[0], Effect::Notice(_)));
    assert!(matches!(model.agent, AgentCard::Failed(ErrorCode::Internal)));
}

#[test]
fn outbound_end_restores_the_agent_only_if_it_was_paused() {
    let mut auto = Model::new("482193776".into());
    auto.on_agent_event(EngineEvent::Ready { id: "482193776".into(), password: "73912054".into() });
    auto.request(Action::Connect { id: "111111111".into(), password: "22222222".into() }).expect("queued");
    auto.on_agent_exit(0);
    auto.on_controller_event(EngineEvent::MediaReady);
    assert!(matches!(auto.controller, ControllerCard::Active));
    let effects = auto.on_controller_exit(0);
    assert!(effects.contains(&Effect::SpawnAgent));
    assert!(matches!(auto.agent, AgentCard::Starting));

    let mut manual = Model::new("482193776".into());
    manual.request(Action::StopAgent).expect("stop");
    manual.on_agent_exit(0);
    manual.request(Action::Connect { id: "111111111".into(), password: "22222222".into() }).expect("direct");
    manual.on_controller_exit(0);
    assert!(matches!(manual.agent, AgentCard::Idle), "a stopped agent must stay stopped");
}

#[test]
fn every_error_code_has_chinese_copy() {
    for code in [ErrorCode::Signaling, ErrorCode::Auth, ErrorCode::Offline, ErrorCode::Display, ErrorCode::Capture, ErrorCode::Encoder, ErrorCode::Transport, ErrorCode::Config, ErrorCode::Internal] {
        let text = code.message_zh();
        assert!(!text.is_empty() && text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)), "{code:?}");
    }
}

#[test]
fn display_formats_group_digits() {
    let mut model = Model::new("482193776".into());
    assert_eq!(model.id_display(), "482 193 776");
    model.on_agent_event(EngineEvent::Ready { id: "482193776".into(), password: "73912054".into() });
    assert_eq!(model.password_display().as_deref(), Some("7391 2054"));
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-client ui_state`
Expected: 编译失败

- [ ] **Step 3: 实现**

纯状态机，无 IO、无 Win32。文案逐字取 M6 spec §9.5 的表。

- [ ] **Step 4: 跑测试、clippy**

Run: `cargo test -p reachly-client && cargo clippy -p reachly-client --all-targets -- -D warnings`
Expected: PASS

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-client
git commit -m "feat(client): add the panel state machine and Chinese copy"
```

---

### Task 10: 开机自启

**Files:**
- Create: `crates/reachly-client/src/startup.rs`
- Test: `crates/reachly-client/src/startup.rs`（`mod tests`）

**Interfaces:**
- Produces:
  - `pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";`、`pub const VALUE_NAME: &str = "Reachly";`
  - `pub fn run_value(exe: &Path) -> String`（返回 `"\"C:\\...\\Reachly.exe\""`，路径永远加引号）
  - `pub trait Autostart { fn is_enabled(&self) -> Result<bool, String>; fn set(&mut self, enabled: bool) -> Result<(), String>; }`
  - `pub struct RegistryAutostart { pub exe: PathBuf }`（`HKCU` + `REG_SZ`，`windows` 的 `RegOpenKeyExW`/`RegSetValueExW`/`RegDeleteValueW`）
  - `pub struct FakeAutostart { pub enabled: bool, pub calls: Vec<bool> }`（测试）

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn the_run_value_quotes_paths_with_spaces() {
    assert_eq!(
        run_value(Path::new(r"C:\Users\a b\Programs\Reachly\Reachly.exe")),
        "\"C:\\Users\\a b\\Programs\\Reachly\\Reachly.exe\""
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
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-client startup`
Expected: 编译失败

- [ ] **Step 3: 实现**

`RegistryAutostart` 的每个 `unsafe` 块写 `// SAFETY:`；键句柄用 RAII 关闭（`RegCloseKey` 放 `Drop`）。

- [ ] **Step 4: 跑测试、clippy**

Run: `cargo test -p reachly-client && cargo clippy -p reachly-client --all-targets -- -D warnings`
Expected: PASS

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-client
git commit -m "feat(client): write the autostart Run value"
```

---

### Task 11: 外壳窗口骨架（静态界面）

**Files:**
- Create: `crates/reachly-client/src/shell.rs`（本任务只做窗口、绘制、单实例、关闭流程）
- Modify: `crates/reachly-client/src/lib.rs`（`pub mod shell;`）
- Modify: `crates/reachly-client/src/main.rs`（无参 → `shell::run(...)`）

**Interfaces:**
- Produces:
  - `pub struct Startup { pub config: Config, pub config_path: std::path::PathBuf, pub identity_path: std::path::PathBuf }`
  - `pub fn run(startup: Startup) -> Result<(), ShellError>`（阻塞到窗口关闭）
  - `pub struct ShellError(String);`（`impl Display + Error`）
- 内部（不公开）：`Shell { hwnd, dpi, fonts, colors, model, supervisor, config, config_path, id }`、`create_window`、`create_controls`、`layout`、`paint`、`on_command`、`on_timer`、`confirm_exit`。

**绘制规格（M6 spec §9.2/§9.3，逐值实现）：**
- 窗口：`WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU`，`WS_EX_CONTROLPARENT`；客户区 560×620 DIP；标题 `Reachly`；启动居中。
- 颜色：ink `#16202A`、muted `#5E6A75`、canvas `#F3F5F7`、paper `#FFFFFF`、line `#E3E7EA`、accent `#0F6B5F`、danger `#B23A2E`。
- 字体：`Segoe UI`（中文由系统回退），数字 `Consolas`；字号 DIP 12/14/20/28，`MulDiv(size, dpi, 96)`。
- 布局（DIP）：左右边距 28；卡片圆角 10、描边 1px；卡片内边距 20；标题字号 20；号码字号 28 并分组（`482 193 776`、`7391 2054`）；状态点直径 8；底部按钮行 `[设置]` 左、`v0.1.0` 右。
- 控件 ID：`ID_CONNECT=1001, ID_COPY_ID=1002, ID_COPY_PASSWORD=1003, ID_STOP=1004, ID_START=1005, ID_SETTINGS=1006, ID_EDIT_TARGET=1010, ID_EDIT_PASSWORD=1011`。
- `WM_PAINT`：双缓冲（内存 DC + `BitBlt`），先填 canvas，再画两张卡片与文字，最后画状态点。
- 单实例：`CreateMutexW(None, TRUE, w!("Local\\ReachlyShell"))`，`ERROR_ALREADY_EXISTS` 时 `FindWindowW(class, null)` + `PostMessageW(hwnd, WM_APP + 1, 0, 0)` 后退出；收到 `WM_APP+1` 时 `ShowWindow(SW_RESTORE)` + `SetForegroundWindow`。
- 关闭：`WM_CLOSE` → 本任务直接 `DestroyWindow`（引擎接入在 Task 13 加确认框）。
- 本任务界面用假数据：ID `482 193 776`、密码 `7391 2054`、状态「等待对方连接」；按钮不接逻辑。

- [ ] **Step 1: 写代码并编译**

Run: `cargo build -p reachly-client`
Expected: 编译通过，`target\debug\Reachly.exe` 生成

- [ ] **Step 2: 手工验证（记录在提交信息里）**

Run: `.\target\debug\Reachly.exe`
Expected：出现 560×620 窗口，无控制台；两张卡片、分组号码、状态点；重复双击第二个实例只唤起第一个；关闭窗口后进程退出。

- [ ] **Step 3: 静态检查**

Run: `cargo clippy -p reachly-client --all-targets -- -D warnings && cargo fmt --all`
Expected: 零告警（`shell.rs` 的每个 unsafe 块都有 `// SAFETY:`）

- [ ] **Step 4: 提交**

```bash
git add crates/reachly-client
git commit -m "feat(client): draw the shell window"
```

---

### Task 12: 设置窗口

**Files:**
- Create: `crates/reachly-client/src/settings.rs`
- Modify: `crates/reachly-client/src/shell.rs`（设置按钮打开窗口、保存后写配置与自启）
- Modify: `crates/reachly-client/src/lib.rs`

**Interfaces:**
- `pub fn show(parent: HWND, dpi: u32, current: &Config) -> Option<Config>`：模态（`EnableWindow(parent, false)` + 自己的消息循环，`IsDialogMessageW` 处理 Tab/Enter/Esc），返回 `Some(new)` 表示保存、`None` 表示取消。
- 字段（M6 spec §9.8）：信号地址 `EDIT`、中继地址 `EDIT`、画质 `COMBOBOX`（流畅/均衡/清晰）、被控屏幕 `COMBOBOX`（`reachly_capture_win::display::enumerate_displays()`，失败时只放「显示器 1」）、登录时自动启动 `CHECKBOX`；按钮「打开日志目录」（`ShellExecuteW` 打开 `logs_dir()`）、取消、保存（`BS_DEFPUSHBUTTON`）。
- 保存：组装 `Config` → `validate()` 失败用 `MessageBoxW` 显示 `ConfigError` 文案并**保持窗口打开**；成功则 `config.save(&config_path)`，再 `RegistryAutostart::new(current_exe).set(config.autostart)`，返回 `Some(config)`。
- 调用方（shell）收到 `Some(config)` 后：更新内存配置、卡片提示「保存成功，下次连接生效」、**不重启正在运行的引擎**。

- [ ] **Step 1: 编译**

Run: `cargo build -p reachly-client`
Expected: 通过；每个 `unsafe` 块有 `// SAFETY:`

- [ ] **Step 2: 手工验证**

Run: `.\target\debug\Reachly.exe` → 点「设置」
Expected（逐条勾）：
1. 窗口约 420×380 DIP，字段值来自 `config.ini`（首次为默认值）。
2. 把服务器地址改成 `http://x` → 保存被拒，提示含「要以 wss:// 或 ws:// 开头」。
3. 画质改「清晰」→ 保存成功；关闭再打开设置，仍是「清晰」；`%LOCALAPPDATA%\Reachly\config.ini` 里 `quality=sharp`。
4. 勾选「登录时自动启动」→ 保存；`HKCU:\Software\Microsoft\Windows\CurrentVersion\Run` 出现 `Reachly` 值且带引号指向 exe；取消勾选后值消失。
5. 「打开日志目录」打开资源管理器到 `%LOCALAPPDATA%\Reachly\logs`（目录不存在则先创建）。
6. `Esc` 关闭设置窗口、主窗口依然可用（未被禁用）。

- [ ] **Step 3: 静态检查**

Run: `cargo clippy -p reachly-client --all-targets -- -D warnings && cargo fmt --all`
Expected: 零告警

- [ ] **Step 4: 提交**

```bash
git add crates/reachly-client
git commit -m "feat(client): add the settings window"
```

---

### Task 13: 外壳接线（引擎、状态、复制、退出）

**Files:**
- Modify: `crates/reachly-client/src/shell.rs`
- Modify: `crates/reachly-client/src/main.rs`（分派 `--engine` 与外壳）

**Interfaces:**
- `main.rs` 分派：`--engine agent` → `reachly_agent::app::run(parse_options(rest)?, &EventOutput::new(stdout()))`；`--engine controller` → 同形；无参 → `shell::run(Startup { config, config_path, identity_path })`；`--version` 保留。引擎模式下 stdout 被父进程接管，stderr 也照旧。
- `Shell` 每 50 ms `WM_TIMER` 轮询 `supervisor.drain()`，把信号喂给 `Model`，执行 `Effect`：
  - `SpawnAgent` → `supervisor.start(Role::Agent, config.agent_args(&identity_path))`
  - `StopAgent` → `supervisor.stop(Duration::from_secs(5))`，把 `StopOutcome` 折算成一个 `Exited(code)` 再喂回 `Model`
  - `SpawnController { target, password }` → `start(Role::Controller, config.controller_args(&target))`，随后写 `password <digits>\n` 到 stdin
  - `HideSelf/ShowSelf` → `ShowWindow`
  - `Copy(text)` → 剪贴板（`OpenClipboard`/`EmptyClipboard`/`SetClipboardData(CF_UNICODETEXT)`）
  - `Notice(text)` → 卡片内提示 2 秒（`SetTimer` 或记录时间戳）
  - `supervisor.start` 返回 `Err`（exe 缺失、权限不足）→ 卡片进入 `Failed(Internal)`，提示「无法启动引擎」。
- `Supervisor` 在 Task 8 的接口之外**新增 `pub fn write(&mut self, line: &str) -> Result<(), String>`**（转调 `EngineHost::write`，引擎未运行时返回 `Err`）：Task 8 只把 `write` 留在 host trait 上，而外壳需要「写 `password <digits>` 给控端 stdin」与「写 `stop`」这两个动作，否则每次都要自己拆开 `Supervisor` 的封装。
- 按钮接线：`ID_CONNECT`/`IDOK` → 读两个 EDIT → `sanitize_digits` → `Action::Connect`；`UiError` 显示在控端卡片错误行。`ID_COPY_ID`/`ID_COPY_PASSWORD` → `Action::CopyId`/`CopyPassword`。`ID_STOP`/`ID_START` → `Action::StopAgent`/`StartAgent`。控件启用状态由 `Model` 推导（`Idle` 才启用「开启被控」，`Waiting|Connected` 才启用「停止被控」，`Running` 状态禁用「连接」）。
- 启动：`load_or_create(&DpapiStore::new(identity_path))`；`Corrupt` → `MessageBoxW`（「是」重置并重试、「否」退出）。成功后 `Model::new(device_id)` + `supervisor.start(Role::Agent, ...)`。
- 退出：有活动会话（`Connected|Active|Connecting`）弹确认框；`stop(5s)` 所有存活引擎；未退出则 `TerminateProcess` 并写 `client.log`。

- [ ] **Step 1: 编译**

Run: `cargo build -p reachly-client`
Expected: 通过

- [ ] **Step 2: 端到端手工验证**

Run: 本机两个角色 —— 外壳实例 A（默认配置）与一个「替身」对端：用保留下来的 CLI 直接跑
`.\target\debug\reachly-controller.exe --url ws://127.0.0.1:8080/ws --target <A 的 ID> --password <A 的密码>`
（需要一个本地信令服务实例：`.\target\debug\reachly-signaling-server.exe`，端口与 `config.ini` 一致）
Expected（逐条勾）：
1. 外壳显示稳定 ID；重启后 ID 不变。
2. CLI 控端连上 → A 显示「对方正在控制」；控端退出 → A 回到「等待对方连接」。
3. A 输入 8 位 ID → 提示无效；输入带空格的合法 ID → 通过校验。
4. A 被控连接中点「连接」→ 提示「对方正在控制这台电脑，结束后才能发起连接」。
5. 点「停止被控」→ 状态「未开启」、密码变 `—`；再「开启被控」→ 新密码。
6. 点「复制」→ 剪贴板是纯数字。
7. 任务管理器结束 agent 引擎 → 界面显示「出错了：…」+「重试」可用。
8. 有会话时关窗口 → 弹确认框；退出后用 `Get-Process Reachly` 确认没有残留引擎进程。

- [ ] **Step 3: 静态检查与全量测试**

Run: `cargo clippy -p reachly-client --all-targets -- -D warnings && cargo test --workspace`
Expected: 全绿

- [ ] **Step 4: 提交**

```bash
git add crates/reachly-client
git commit -m "feat(client): wire the shell to the engine supervisor"
```

---

### Task 14: 资源、图标与版本信息

**Files:**
- Create: `scripts/make-icon.py`
- Create: `crates/reachly-client/assets/reachly.ico`（脚本产物，提交）
- Create: `crates/reachly-client/assets/reachly.rc`
- Create: `crates/reachly-client/build.rs`
- Modify: `crates/reachly-client/Cargo.toml`（`[build-dependencies] embed-resource = "3"`）
- Modify: `crates/reachly-client/src/main.rs`（`#![windows_subsystem = "windows"]`）

**Interfaces:**
- `.rc` 内容：`1 ICON "reachly.ico"` + `VERSIONINFO`（`CompanyName "Reachly"`、`FileDescription "Reachly 远程协助"`、`ProductName "Reachly 远程协助"`、`FileVersion 0,1,0,0`、`ProductVersion 0,1,0,0`、`OriginalFilename "Reachly.exe"`、`LegalCopyright "Apache-2.0"`），文件头 `#pragma code_page(65001)`，UTF-8 保存。
- 图标：256×256 主图，输出 16/24/32/48/64/128/256 七档；深青 `#0F6B5F` 圆角方块，白色两块屏幕轮廓 + 一条连接线；16px 下必须仍能辨出两个方框。

- [ ] **Step 1: 生成图标**

Run: `python scripts/make-icon.py`
Expected: `crates/reachly-client/assets/reachly.ico` 存在且 > 5 KB

- [ ] **Step 2: 接入构建**

`build.rs` 调 `embed_resource::compile("assets/reachly.rc", embed_resource::NONE)`；`main.rs` 首行 `#![windows_subsystem = "windows"]`。

- [ ] **Step 3: 构建并验证元数据**

Run: `cargo build --release -p reachly-client; (Get-Item target\release\Reachly.exe).VersionInfo | Format-List ProductName,CompanyName,FileVersion; (Get-Item target\release\Reachly.exe).Length`
Expected：`ProductName` = `Reachly 远程协助`、`CompanyName` = `Reachly`、`FileVersion` = `0.1.0.0`；文件约 40–45 MB；资源管理器中 exe 有图标。

- [ ] **Step 4: 验证无控制台**

Run: `.\target\release\Reachly.exe --version`
Expected: 无黑窗口闪出；若在终端里运行，输出 `Reachly 0.1.0`（或空输出也可接受，记下实际行为）

- [ ] **Step 5: 提交**

```bash
git add scripts/make-icon.py crates/reachly-client
git commit -m "build(client): embed the icon and version info"
```

---

### Task 15: 安装包与脚本

**Files:**
- Create: `installer/安装.cmd`
- Create: `installer/卸载.cmd`
- Create: `installer/install.ps1`
- Create: `installer/uninstall.ps1`
- Create: `installer/README.txt`
- Create: `scripts/package.ps1`

**Interfaces:**
- `package.ps1 -Version 0.1.0`：`cargo build --release -p reachly-client` → 组装 `dist/reachly-m6/`（`Reachly.exe`、`安装.cmd`、`卸载.cmd`、`install.ps1`、`uninstall.ps1`、`README.txt`、`LICENSE`）→ `Compress-Archive` 成 `dist/reachly-m6.zip`。
- `install.ps1`：目标 `$env:LOCALAPPDATA\Programs\Reachly`；复制文件；开始菜单快捷方式（询问是否加桌面）；写 `HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Reachly`（`DisplayName=Reachly 远程协助`、`DisplayVersion`、`Publisher=Reachly`、`InstallLocation`、`UninstallString=<dest>\卸载.cmd`、`NoModify=1`、`NoRepair=1`）；询问是否立即启动。**不写 HKLM、不装服务、不改防火墙。**
- `uninstall.ps1`：先结束引擎子进程再结束外壳；删快捷方式、`Uninstall` 键、`HKCU\...\Run` 的 `Reachly` 值、安装目录；保留 `%LOCALAPPDATA%\Reachly` 并打印路径。
- `安装.cmd` / `卸载.cmd` 只做：`powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0install.ps1"`；`rem` 行保持纯 ASCII。

- [ ] **Step 1: 打首个包**

Run: `$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"; pwsh -File scripts/package.ps1 -Version 0.1.0`
Expected: `dist/reachly-m6.zip` 存在，解压后含 7 个文件

- [ ] **Step 2: 安装验证**

Run: 在 `dist\reachly-m6` 里执行 `.\安装.cmd`
Expected（逐条勾）：开始菜单出现「Reachly 远程协助」；`HKCU:\...\Uninstall\Reachly` 存在；「设置 → 应用」里能看到并卸载；双击快捷方式打开窗口、无黑窗口。

- [ ] **Step 3: 卸载验证**

Run: `.\卸载.cmd`（安装目录内）
Expected：快捷方式、`Uninstall` 键、`Run` 值、安装目录都消失；`%LOCALAPPDATA%\Reachly` 保留且脚本打印了该路径。

- [ ] **Step 4: 提交**

```bash
git add installer scripts/package.ps1
git commit -m "build(client): add the installer and packaging scripts"
```

---

### Task 16: 文档同步与验收记录

**Files:**
- Modify: `docs/superpowers/specs/2026-12-04-reachly-remote-desktop-design.md`（§2 进程模型、§3.1 结构、§4.3 记一行身份导出、§8 加 M6 行、§10 加决策）
- Modify: `AGENTS.md`（§2 依赖表、§3 unsafe 例外、§8 不变）
- Create: `docs/m6-acceptance.md`
- Modify: `docs/ideas/README.md`（若实施中发现新想法）

**验收记录必须包含（M6 spec §12.2 的 11 条），每条写：命令、预期、实际输出摘要、结论。** 至少覆盖：安装/卸载、ID 稳定、两台机器（或本机 + 本地信令）连通、密码错误文案、命令行无密码、引擎崩溃恢复、并发规则三条、外壳强杀后引擎退出、断网启动、退出后无卡键。

- [ ] **Step 1: 更新主 spec 与 AGENTS.md**

按 M6 spec §5.5 的清单逐条改；依赖表新增 `reachly-client`、`reachly-engine-events` 两行。

- [ ] **Step 2: 跑三条命令**

Run: `cargo fmt --all --check; cargo clippy --workspace --all-targets -- -D warnings; cargo test --workspace`
Expected: 全绿

- [ ] **Step 3: 写验收记录**

`docs/m6-acceptance.md` 按上面的清单写，包括 `Get-CimInstance Win32_Process` 的命令行检查输出与日志 grep 结果。

- [ ] **Step 4: 提交**

```bash
git add AGENTS.md docs
git commit -m "docs(m6): record the client acceptance"
```

---

## 实施顺序与并行性

- Task 1–6 必须先做（客户端依赖它们的库接口）；Task 1 与 Task 2 可并行。
- Task 7 之后，Task 8/9/10 互不依赖，可并行；Task 11 需要 Task 7 的配置类型。
- Task 12（设置）与 Task 13（接线）都依赖 Task 11；Task 12 可以先做（不碰引擎），Task 13 依赖 8/9/10/12。
- Task 14 依赖 Task 13 能编出完整 exe；Task 15 依赖 14；Task 16 最后。
- 每个 Task 结束都要提交；不要把一个 Task 的改动混进另一个的提交。
