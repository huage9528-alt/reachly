# Reachly M6：可分发客户端 — 设计文档

- 日期：2026-12-05
- 状态：待用户批准
- 作者：lead（与用户共同确定）
- 上游文档：`docs/superpowers/specs/2026-12-04-reachly-remote-desktop-design.md`（下称「主 spec」）
- 范围：把现有的两个命令行工具变成**一个可安装、可发给别人使用**的 Windows 客户端，同时支持「被控」与「控制」，带少量配置项。**有人值守（远程协助）模式**，不做无人值守。

---

## 1. 意图与理由

现状：`reachly-agent.exe` 与 `reachly-controller.exe` 是两个控制台程序，用十几个命令行参数启动，脚本 `run-*.ps1` 里拼 TURN 地址，密码打印在控制台，设备 ID 每次启动重新生成（主 spec §4.2 的已知限制）。

用户要的是把它变成能发给别人的东西：一个装好就能用的客户端，同一台电脑既能被控也能控制别人，中间有几个简单设置。

这里有一个必须先说清的界线：**「给别人安装使用」有两种含义，本设计只做第一种。**

- **有人值守（本次做）**：对方打开客户端，把界面上的 9 位设备 ID 和 8 位临时密码告诉你，你输入后连上；对方关掉客户端或点「停止被控」就断开。功效等同于远程协助。市场先例：微软快速助手。
- **无人值守（不做）**：对方电脑没人守着也能连进去。这需要主 spec §2 的二进程服务态架构（SYSTEM 服务 + 会话助手）、固定凭据、安全桌面注入。主 spec 已把这块列为 P1，本设计不碰。

### 目标（成功标准）

1. 别人拿到一个安装包，装完桌面上有一个图标，双击打开就是一个中文界面，不再出现黑窗口。
2. 同一台电脑：上面显示「我这台电脑」的 ID 与临时密码，下面能输入别人的 ID 与密码去连接。
3. 设备 ID 稳定：装完第一次启动生成，之后重启不变（除非用户主动重置身份）。
4. 配置只有 5 项，存文件，改完重启仍然生效；不需要命令行，不需要 PowerShell 脚本。
5. 被控引擎崩溃时界面不崩，能显示原因并重试；退出时不会在对方机器上留下按住的键。
6. 安装/卸载干净：不写系统目录、不需要管理员权限、卸载后不留启动项和快捷方式。
7. 现有的 M0–M5 验收能力不退化：`reachly-agent.exe` / `reachly-controller.exe` 及其 `--test-input`、`--diagnostic-cursor` 等钩子照旧可用。

### 非目标

- 无人值守、开机即在线可连（P1；本设计的 `--service` 只预留，不实现）。
- 账号、设备列表、地址簿、计费、多租户。
- 音频、文件传输、会话录像、移动端、macOS/Linux。
- 自动更新、遥测、崩溃上报（主 spec 红线 7）。
- 多语言：界面文案硬编码中文，不做 i18n 框架（用户群就是中文，省一层依赖与翻译维护）。
- 同时进行一路入站 + 一路出站（见 §10.6，第一版明确禁止）。

### 反目标（技术上做到了也算失败）

- 为了界面好看把画面搬进 UI 框架里画（违反红线 1）。
- 密码或私钥出现在命令行、日志、配置文件里。
- 引入任何未声明的外发请求（更新检查、时间同步、统计）。
- 把两个 CLI 程序的行为改坏，导致 m0–m5 的验收命令无法复现。
- 密码在「重启客户端」或「停止被控」之后仍然有效（密码的生命周期 = 一次被控引擎的生命周期，见 §8；停止被控会重建引擎，因此也是吊销手段）。

---

## 2. 约束（来自现状与仓库规则）

| 约束 | 来源 | 对本设计的影响 |
|---|---|---|
| 一个 exe 同时承载外壳与两种引擎 | 用户选定方案 1.5 | 新增 `reachly-client` crate，靠 `--engine` 参数分派 |
| 画面必须走 D3D11 独立 swapchain | 主 spec 红线 1 | 外壳与视频窗口是两个窗口；外壳不托管画面 |
| 采集/编码/解码不得阻塞 UI 线程 | AGENTS.md 红线 6 | 引擎在**独立进程**里（这就是选 1.5 而不是单进程的实质理由） |
| 受控端密码校验在受控端 | 主 spec 红线 8 | 外壳只显示密码，不参与鉴权 |
| 禁止未声明外发流量 | 主 spec 红线 7 | 外壳进程只跑本地管道，不联网；引擎沿用现有信令/TURN |
| `unsafe` 只在 `*-win`，例外已给 controller | AGENTS.md §3 | 外壳 UI 的 Win32 代码需要一条同型例外，写进 AGENTS.md |
| 依赖一律 `default-features = false`，新增要写理由 | AGENTS.md §3 | 只新增 `embed-resource`（构建期）；配置解析手写，不引 serde/toml |
| 非测试代码禁止 `unwrap/expect` | AGENTS.md §3 | 外壳所有失败路径都要走对话框，不许 panic |
| 三条命令全绿 | AGENTS.md §8 | 包含新增 crate |

### 2.1 当前代码事实（已核对）

- `reachly-agent/src/main.rs` 非测试代码约 1390 行；`reachly-controller/src/main.rs` 约 1300 行。两者都已有 `lib.rs`，但**会话装配仍全部在 bin 里**，这是 1.5 方案唯一需要动的结构性东西。
- 设备身份：`reachly_protocol::DeviceIdentity::generate()` 与 `from_seed([u8;32])` 已存在，`derive_device_id` 是公开函数；**没有导出 seed 的方法**，持久化需要补一个 `to_seed()`（纯函数，不碰线格式）。
- 密码由受控端生成并 `println!` 到 stdout（`agent one-time password = ...`）；控端密码走 `--password` 参数（会出现在命令行）。
- `tracing` 订阅者默认写 stdout，与「事件走 stdout」冲突，需要改为 stderr。
- 构建目标 `x86_64-pc-windows-gnu`，MinGW 工具链在 `C:\msys64\mingw64\bin`（含 `windres`）；机器上**没有** NSIS / Inno Setup。

---

## 3. 方案（三个候选，选了 1.5）

| 方案 | 做法 | 代价 | 结论 |
|---|---|---|---|
| 1 | 新外壳 exe + 现有两个 exe 当引擎，共 3 个可执行文件 | 零重构，最快 | 放弃：发给别人是 3 个 exe，「一个客户端」不成立 |
| **1.5（选定）** | **一个 `Reachly.exe`**：无参 = 外壳，`--engine agent` / `--engine controller` = 隐藏引擎子进程 | 把两个 main.rs 的会话装配下沉进库（约 2700 行，机械移动 + 测试跟迁） | **采用**：一个文件、进程隔离仍在、与市面产品（RustDesk 的 `--server`/`--service`）同构、将来加 `--service` 不用再拆 |
| 2 | 单 exe 单进程，两种角色在进程内跑 | 采集/解码窗口线程与 UI 线程同进程，设备与消息循环编排全变 | 放弃：回归风险最高，收益只是省掉管道 |

市场对照（写进来是为了让后来的判断有依据，不是抄）：

- RustDesk：`rustdesk.exe` 一个文件，主进程 + `--server` 服务进程 + 连接管理进程，进程间走 IPC。
- AnyDesk：UI + Windows 服务，安装时写服务与 Run 键。
- 微软快速助手：无服务，纯会话，9 位代码 —— 与我们的「有人值守」同类。

我们与它们的差别：**不做服务、不做无人值守**，所以第一版只有「外壳 + 会话引擎」两层，没有 SYSTEM 服务。

---

## 4. 产品形态

### 4.1 一个 exe，三种角色

```
Reachly.exe                         → 外壳（有窗口，用户看到的全部）
Reachly.exe --engine agent ...      → 受控引擎（子进程，无窗口）
Reachly.exe --engine controller ... → 控端引擎（子进程，自己开视频窗口）
Reachly.exe --version / --help
```

- 外壳通过 `std::process::Command` 启动引擎，`CREATE_NO_WINDOW`（安全 API `CommandExt::creation_flags`，不需要 unsafe），stdin/stdout/stderr 全部接管。
- 引擎是**同一个 exe**，所以单文件分发成立；进程隔离也在（一个崩了不影响另一个）。
- 保留 `reachly-agent.exe` / `reachly-controller.exe` 两个独立 bin（薄壳，只做参数解析 + 调库），M0–M5 的验收命令继续可用；发行包里只放 `Reachly.exe`。

### 4.2 进程与数据流

```
┌─ Reachly.exe（外壳进程）─────────────────────────────┐
│ Win32 窗口 + 配置 + 身份 + 引擎监督（无网络访问）      │
└──────┬───────────────────────────────┬───────────────┘
       │ stdin: stop                    │ stdin: stop
       │ stdout: evt ...                │ stdout: evt ...
┌──────▼──────────────┐          ┌──────▼────────────────────┐
│ Reachly.exe --engine│          │ Reachly.exe --engine      │
│ agent               │          │ controller（自带视频窗口）│
│ 采集→编码→WebRTC    │          │ 收流→解码→swapchain        │
└─────────────────────┘          └───────────────────────────┘
```

外壳**不**碰画面、**不**联网。引擎继承现有网络行为（信令 + STUN/TURN），不新增任何请求。

---

## 5. 组件与改动清单

### 5.1 新增 `crates/reachly-client`

一个 crate，8 个模块（`lib.rs`、`main.rs`、`config`、`engine`、`ui_state`、`shell`、`settings`、`startup`），沿用 agent/controller 的既有形态：可测试逻辑放 lib（`config`/`engine`/`ui_state`），Win32 代码集中在 `shell.rs`、`settings.rs`、`startup.rs` 三个模块，`main.rs` 里只做装配（见下表）。

| 文件 | 内容 | unsafe |
|---|---|---|
| `src/main.rs` | 分派：`--engine` / `--version` / 默认外壳 | 否 |
| `src/lib.rs` | 对外导出 | 否 |
| `src/config.rs` | `Config`、INI 解析/序列化、校验、原子写入、引擎 argv 构造 | 否 |
| `src/engine.rs` | `Supervisor`：启动、事件分发、停止升级、崩溃上报、往引擎 stdin 写行；`EngineHost` trait 便于测试 | 否 |
| `src/ui_state.rs` | 界面状态机：两个卡片的状态、互斥规则、错误码→中文文案 | 否 |
| `src/startup.rs` | 开机自启：`Autostart` trait + 注册表实现 + 假实现（测试用） | **是**（`HKCU\...\Run` 读写） |
| `src/settings.rs` | 模态设置窗口：原生控件、`SettingsForm` 校验模型、显示器下拉 | **是**（设置对话框的 Win32） |
| `src/shell.rs` | Win32 窗口、绘制、控件、单实例、退出流程 | **是**（主窗口与 GDI） |

`unsafe` 集中在 `shell.rs`、`settings.rs`、`startup.rs` **三处**（详见 AGENTS.md §3 的 M6 例外），其余模块没有 `unsafe`。原本设计稿只给 `shell.rs` 一条，实施时按「同一 crate 的 UI 代码」一并放开——理由与 controller 相同：crate 本身就是外壳 UI，拆出去不会形成可复用边界。

`evt` 行协议**不在本 crate 定义**：`crates/reachly-engine-events` 是新的零依赖 crate，独占 `evt ready/waiting/connected/ended/connecting/media_ready/fatal` 的解析与生成，以及 `ErrorCode`。agent、controller、client 三方都只消费它——早期草稿里的 `src/events.rs` 因此取消，避免出现第二份字符串协议。

`Cargo.toml` 依赖：`reachly-agent`（引擎 + 身份存储）、`reachly-controller`（引擎）、`reachly-engine-events`（`evt` 协议，唯一一份）、`reachly-protocol`（设备 ID 类型）、`reachly-capture-win`（复用 `init_process_dpi_awareness` 与设置里的显示器枚举，不自己再写一份）、`windows`（`Win32_UI_WindowsAndMessaging`、`Win32_UI_Controls`、`Win32_UI_Input_KeyboardAndMouse`、`Win32_Graphics_Gdi`、`Win32_System_Registry`、`Win32_Foundation`、`Win32_System_LibraryLoader`、`Win32_UI_HiDpi`、`Win32_UI_Shell`、`Win32_System_Threading`、`Win32_System_DataExchange`、`Win32_System_Memory`、`Win32_System_Ole`）、`tracing`、`tracing-subscriber`、`tokio`（引擎模式自建运行时）、`thiserror`。不新增运行时第三方依赖。

**身份文件归 agent 所有**（见 §5.2、§8）：DPAPI 读写放在 `reachly-agent/src/identity.rs`，外壳通过 `reachly_agent::identity::load_or_create()` 读同一个文件来显示稳定 ID。这样不需要把私钥经管道传、不需要在外壳里再写一份 DPAPI，也不形成依赖环（`reachly-client → reachly-agent` 本来就存在）。私钥永远留在产生它的进程族里，外壳只拿到「设备 ID」这个公开派生值用于显示。

子系统：`#![windows_subsystem = "windows"]`（双击不弹黑窗口）。副作用是**引擎模式在终端里没有输出**——排查时用保留下来的 `reachly-agent.exe` / `reachly-controller.exe`（它们仍是 console 子系统）。这条写进 README 的「排查」一节。

二进制名：`[[bin]] name = "Reachly"`。

### 5.2 改动 `reachly-agent`

- 新增 `src/app.rs`：把 `Options`、`parse_options`、`print_usage`、`effective_bitrate_limits`、`run_agent` 及其实例测试从 `main.rs` 整体迁移进来，函数改为 `pub`：
  - `pub struct AgentOptions`
  - `pub fn parse_options(args: Vec<String>) -> Result<AgentOptions, String>`
  - `pub fn print_usage()`
  - `pub async fn run(options: AgentOptions, out: &dyn AgentOutput) -> Result<(), AppError>`
- 输出抽象：`pub trait AgentOutput { fn human(&self, line: &str); fn event(&self, event: AgentEvent); }`。
  - `StdoutOutput`（CLI 默认）：`human` → stdout，`event` 忽略。
  - `EventOutput`（客户端模式）：`human` → **stderr**（或直接丢弃），`event` → stdout 一行 `evt ...`。
  - 这样「密码只出现在事件里、事件只走管道」是类型层面的约定，而不是靠记得删 println。
- `main.rs` 收缩为约 60 行：DPI 感知、日志、`--help`、解析、`run`、退出码映射。**CLI 行为与输出逐字保持**，现有单测一起迁移。
- 新增参数：
  - `--identity <path>`：从文件加载身份（不存在则生成并写回），未提供时维持「每次启动新身份」。文件读写经 `IdentityStore` trait 注入，便于测试。
  - `--events`：在 stdout 输出 §6 的事件行；同时**关闭所有人类可读的 `println!`**。这条还隐含**「被监督模式」**：`--events` 打开时启用 stdin 看门狗（见 §6.4），外壳总是带它，独立 CLI 调用不带它、行为不变。
- 新增 `src/identity.rs`：
  - `pub trait IdentityStore { fn load(&self) -> Result<Option<[u8;32]>, IdentityError>; fn save(&self, seed: &[u8;32]) -> Result<(), IdentityError>; }`
  - `DpapiStore`（真实实现：`%LOCALAPPDATA%\Reachly\identity.key`，`CryptProtectData` 用户范围 + `CRYPTPROTECT_UI_FORBIDDEN`）
  - `MemoryStore`（测试用，零 IO）
  - `pub fn load_or_create(store: &dyn IdentityStore) -> Result<LoadedIdentity, IdentityError>`，返回 `DeviceIdentity` 与 `DeviceId`；解密失败返回可区分的 `Corrupt`，**不静默重建**。
  - 新增 windows 依赖 feature：`Win32_Security_Cryptography`、`Win32_Foundation`（AGENTS.md §2 表要一起更新）。
- 同时启动的竞态：外壳先 `load_or_create` 再拉起引擎，引擎随后读同一个已存在的文件；两个进程读同一 DPAPI  blob 是安全的，这条写进代码注释。
- 事件注入点（与现有日志点重合）：注册成功、等待、会话建立、会话结束、致命错误。
- `stop` 子命令（stdin 一行）等价于 Ctrl-C：走现有 `shutdown` 通道，保证 `release_all` 执行。

### 5.3 改动 `reachly-controller`

- 同样新增 `src/app.rs`，迁移 `Options` / `parse_options` / `print_usage` / `run` 及实例测试；`main.rs` 收缩为装配。同样引入 `ControllerOutput` trait（`human` / `event`），语义与 agent 一致。
- 新增参数：
  - `--password-stdin`：密码从 stdin 第一行读取（`password <8位>`），避免密码出现在命令行；与 `--password` 互斥，两者都给时报错。
  - `--events`：同 agent，事件走 stdout、人类输出走 stderr。
- 事件注入点：连接中、媒体就绪、致命错误（鉴权失败/目标不在线/传输失败）携带错误码。

### 5.4 改动 `reachly-protocol`

- `DeviceIdentity::to_seed(&self) -> [u8; 32]`（`SigningKey::to_bytes` 的薄封装）。
- **不是线格式变更**，`protocol_version` 保持 1；在 spec §4.3 记一行「本地身份导出，不影响消息」。

### 5.5 文档同步（同一提交）

- 主 spec：§2 增「M6 客户端进程模型」、§3.1 项目结构加 `reachly-client` / `reachly-engine-events`（并把依赖块与 AGENTS.md §2 对齐）、§4.3 增「本地身份导出（M6）」（`to_seed()` 不是线格式变更）、§8 加 M6 行、§10 加「单 exe 多角色 / 只做有人值守 / 单活动会话 / 无速率限制」四条决策。
- `AGENTS.md`：§2 依赖表加 `reachly-client → agent, controller, engine-events, protocol, capture-win`（capture-win 只为复用 DPI 初始化与显示器枚举）与 `reachly-engine-events → （无依赖）`，并注明 `evt` 行协议由后者唯一定义；§3 unsafe 例外加上 `reachly-client`（理由：它本身就是外壳 UI，与 controller 同型）；§8 交付命令不变。
- 新增 `docs/m6-acceptance.md`。

---

## 6. 外壳 ↔ 引擎协议

刻意做到最小：**一行一条、无 JSON、无长度前缀**，因为它是本机父子进程之间的私有约定，不是网络协议。

### 6.1 外壳 → 引擎（stdin）

```
password 73912054      # 仅控端引擎，--password-stdin 时读取第一行
stop                   # 请求优雅退出（等价 Ctrl-C）
EOF                    # 外壳进程没了 → 同样按 stop 处理（见 §6.4）
```

### 6.2 引擎 → 外壳（stdout）

```
evt ready id=482193776 password=73912054
evt waiting
evt connected session=<session_id>
evt ended reason=local_stop|peer_closed|transport|shutdown
evt connecting
evt media_ready
evt fatal code=signaling|auth|offline|display|capture|encoder|transport|config|internal
```

- `evt` 之外的行一律**丢弃**，不写日志（防止把密码写进文件）。
- `code=encoder` 是**保留值，当前没有任何引擎会产生它**：编码器不可用是每会话的 `evt ended reason=local_stop`（M2 策略），见 §16 第 3 条。`ErrorCode` 枚举保留它，好让将来真要报致命编码器错误时不必改词汇表。
- 值必须是单 token；中文文案由外壳按 code 映射，引擎不产生界面文字。
- 引擎 stderr 是日志，外壳逐行转写进 `agent.log` / `controller.log`。Builder check 已核对：跨 crate 没有任何 `tracing` 调用打印密码值；唯一会打印密码的是 `reachly-agent` 的 `println!("agent one-time password = ...")` 与控端的 `"password does not match"` 认证失败日志（后者只有布尔结论）。前者在 `--events` 模式下按 §5.2 的 `EventOutput` 不再走 stdout；验收里 grep 日志确认。

### 6.3 生命周期

| 场景 | 行为 |
|---|---|
| 外壳启动被控 | 拉起 agent 引擎，收到 `ready` 后显示 ID/密码，状态「等待对方连接」 |
| 对方连上 | `connected` → 状态「对方正在控制」，显示 `停止被控` |
| 用户点停止 | stdin 写 `stop`；等 5 s；未退出则 `TerminateProcess` 并记日志（此时可能残留按键，界面明确提示） |
| 引擎崩溃（非 0 退出） | 状态「出错了：<映射文案>」+ `重试`；不自动无限重试（最多一次） |
| 外壳退出 | 对所有存活引擎执行上面的停止流程；有活动会话时先弹确认框 |
| 外壳被强杀 / 崩溃 | 引擎 stdin 读到 EOF → 走与 `stop` 相同的优雅退出（`release_all` 会执行）；这条是 §6.4 的监督模式保证 |
| 控端会话 | 外壳隐藏自己，视频窗口由引擎创建；引擎退出后外壳重新出现并显示 `会话已结束` / 错误 |
| 被控引擎跟随出站会话 | 见 §9.6：出站开始前停、结束后**仅当出站前是运行态**才自动恢复 |

### 6.4 监督模式（`--events` 隐含）

`--events` 打开时引擎进入被监督模式：

- **agent 引擎**：加一个 stdin 读线程，读到 `stop` 或 **EOF** → 置共享 `shutdown` 标志（与 Ctrl-C 同一条通道），现有退出路径与 `release_all` 全部照常。这是防孤儿的关键：外壳被强杀后，看不见的被控引擎必须自己退出。
- **controller 引擎**：它在 `--password-stdin` 时先读第一行密码，之后继续读 stdin；读到 `stop` 或 EOF → 向自己的视频窗口 `PostMessage(WM_CLOSE)`，走现有「关窗 → 发送 ReleaseAll → 拆卸会话」的路径。这样外壳正常退出时不靠强杀，外壳被强杀时视频窗口也会自己关掉。
- 没有 `--events` 的独立 CLI 调用**不启用**这些看门狗：m0–m5 验收命令里的 stdin 可能是 NUL 或重定向，若默认启用会立即退出，属于行为回归。
- 不做 Job Object：`KILL_ON_JOB_CLOSE` 是硬杀，会跳过 `release_all`，正好是 §13 里「残留按键」那个风险；EOF 方案能优雅收尾。代价是引擎若卡死（bug）会残留进程，由外壳的 5 s 超时 + `TerminateProcess` 兜底，并记日志。

退出码：`0` 正常退出；`1` 致命错误（原因已在 `evt fatal` 里给过）；其余非零视为崩溃，外壳显示「出错了」+ 重试。引擎**不**自己重试致命错误（信令层的退避重连仍由 `reachly-signaling` 在进程内完成）。

---

## 7. 配置

位置：`%LOCALAPPDATA%\Reachly\config.ini`（手写 INI 解析，约 120 行 + 单测；不引 serde/toml）。写入用「临时文件 + rename」原子替换。

```ini
[connection]
signaling=wss://ws.wehuag.top/ws
turn=turn:101.37.215.153:3479?transport=udp

[stream]
quality=balanced
display=0

[app]
autostart=false
```

| 键 | 默认 | 校验 | 说明 |
|---|---|---|---|
| `signaling` | `wss://ws.wehuag.top/ws` | 必须 `ws://`/`wss://` 开头 | 信令地址 |
| `turn` | `turn:101.37.215.153:3479?transport=udp` | 逗号分隔，每项 `turn:` 开头；空值合法 | 可留空（纯直连） |
| `quality` | `balanced` | `smooth` / `balanced` / `sharp` | 映射见下 |
| `display` | `0` | ≥ 0 的整数 | 被控采集哪块屏；`0` 为第一块 |
| `autostart` | `false` | `true` / `false` | 写 `HKCU\...\Run`，登录后启动外壳 |

画质档 → 引擎参数（受控端）：

| 档位 | 文案 | `--fps` | `--bitrate` | `--max-bitrate` |
|---|---|---|---|---|
| `smooth` | 流畅 | 30 | 3 Mbps | 3 Mbps |
| `balanced` | 均衡 | 60 | 8 Mbps | 8 Mbps |
| `sharp` | 清晰 | 60 | 12 Mbps | 12 Mbps |

中继上限仍由引擎默认（8 Mbps）约束，不在界面上暴露。

未知键忽略（向前兼容）；已知键取值非法 → 设置对话框内报错并用中文句子指出**是哪一项**（不显示 INI 键名），不静默回退。

---

## 8. 身份持久化

**归谁管**：`reachly-agent/src/identity.rs`（§5.2）。理由是签名发生在引擎进程里（`reachly-session` 的 `sign_offer` 要活的 `DeviceIdentity`），外壳只显示公开的设备 ID。外壳启动时先调 `load_or_create` 拿到 ID 显示出来，再拉起引擎；引擎读同一个文件。私钥不经过管道、不经过命令行。

- 文件：`%LOCALAPPDATA%\Reachly\identity.key`，内容是 **DPAPI 保护的 32 字节 seed**（`CryptProtectData`，用户范围、`CRYPTPROTECT_UI_FORBIDDEN`），外层加 8 字节魔数 `RCHLK1\0\0` 便于识别文件类型。
- 首次启动：`DeviceIdentity::generate()` → `to_seed()` → 保护 → 落盘；之后每次读盘解密 → `from_seed` → 派生 ID。**ID 从此稳定。**
- 解密失败（换用户、文件损坏）：外壳弹对话框「设备身份无法读取」+ 两个按钮「重置身份」（重新生成，ID 会变，提示需要把新 ID 告诉对方）与「退出」。不静默换 ID，避免对方那侧记着旧 ID 连不上却查不出原因。
- 临时密码：**生命周期 = 一次被控引擎的生命周期**。引擎每次启动生成 8 位数字，经 `evt ready` 交给外壳显示；不落盘、不写日志。重启客户端或点「停止被控」（会重建引擎）都会换新密码，这也是吊销手段。一次引擎生命周期内可连续服务多个会话（与市场产品一致，也避免每次断开都重付 WGC/MFT 初始化）。
- 已知边界（写进 README）：DPAPI 保护的是「同一 Windows 用户」，同一用户下的恶意程序仍可解密；这是本设计的接受边界，密钥保护升级属于 P1 的无人值守议题。

---

## 9. 界面设计

### 9.1 定位

受众是拿到安装包的普通同事/朋友，任务只有一个：**把一串数字念给对方，或输入对方念来的一串数字**。所以界面不是「控制台面板」，而是「两张要念出来的号码牌 + 一个输入框」。没有仪表盘、没有统计图、没有设置树。

### 9.2 设计 token

| 角色 | 值 | 用途 |
|---|---|---|
| ink | `#16202A` | 正文与标题 |
| muted | `#5E6A75` | 说明、标签、次级信息 |
| canvas | `#F3F5F7` | 窗口底 |
| paper | `#FFFFFF` | 卡片 |
| line | `#E3E7EA` | 卡片描边、分隔线 |
| accent | `#0F6B5F` | 主按钮、等待中状态点 |
| danger | `#B23A2E` | 「对方正在控制」状态点、错误、停止被控 |

字体：界面文字用系统字体（`Segoe UI Variable Text`，中文回退 `Microsoft YaHei UI`）；**数字用 `Consolas`**——它在所有 Windows 上都在，字形等宽，念数字最不容易看错。

字阶（DIP）：

| 用途 | 字号/字重 | 备注 |
|---|---|---|
| 号码（ID/密码） | Consolas 28 / Regular | 分组显示：`482 193 776`、`7391 2054`；不额外加字距（Consolas 本身够宽） |
| 区块标题 | 20 / Semibold | 「这台电脑」「连到另一台电脑」 |
| 正文/输入 | 14 / Regular | 行高 22 |
| 标签/说明 | 12 / Regular | 行高 16 |

### 9.3 布局（DIP，窗口 560 × 620，固定大小，屏幕居中）

```
┌ ● Reachly ─────────────────────────────────────────────┐
│                                                        │
│  这台电脑                                              │
│ ┌────────────────────────────────────────────────────┐ │
│ │  设备 ID                              [ 复制 ]      │ │
│ │  482 193 776                                       │ │
│ │                                                    │ │
│ │  临时密码  本次开启有效，停止即失效      [ 复制 ]   │ │
│ │  7391 2054                                         │ │
│ │  ────────────────────────────────────────────────  │ │
│ │  ● 等待对方连接                      [ 停止被控 ]   │ │
│ └────────────────────────────────────────────────────┘ │
│                                                        │
│  连到另一台电脑                                         │
│ ┌────────────────────────────────────────────────────┐ │
│ │  设备 ID   [ 9 位数字            ]                  │ │
│ │  密码      [ 8 位数字            ]                  │ │
│ │                              [ 连接 ]              │ │
│ │  （错误提示出现在这里，红色 12px）                  │ │
│ └────────────────────────────────────────────────────┘ │
│                                                        │
│  [ 设置 ]                                     v0.1.0   │
└────────────────────────────────────────────────────────┘
```

- 卡片 `paper` 底、圆角 10、1px `line` 描边；卡片内边距 20；两卡片间距 28；页面左右边距 28。
- 两个区块标题上方**没有**小标签、没有图标装饰（避免模板感）；区块之间的关系由「这台电脑 / 连到另一台电脑」的措辞本身表达。
- 主按钮「连接」用 `accent`；「复制」「停止被控」是次要操作，用原生按钮外观，不做填充色。
- 号码独占一行，右侧留 `复制`；密码行右侧的「本次开启有效，停止即失效」是这页唯一必要的解释文字。
- 「设置」「关于（版本号）」在底部一左一右；设置是独立的小窗口（模态），不挤进主窗口。

### 9.4 Win32 实现方式（含取舍）

- 自绘：窗口背景、卡片圆角矩形与描边用 GDI；文字也用 GDI（`CreateFontW` 按 `MulDiv(size, dpi, 96)` 建字体 + `DrawTextW`，数字分组用 `SetTextCharacterExtra`）。**不用 DirectWrite**：它要和 D2D/bitmap render target 配合才画得出来，多一层 COM 对象与 unsafe 块，而 GDI 的 ClearType 观感与旁边的原生控件一致，代码量少一半。
- 原生控件：`EDIT`（两个输入框与设置里的文本框）、`BUTTON`、`COMBOBOX`（画质与被控屏幕）。理由：键盘焦点、输入法、粘贴、高对比度主题、屏幕阅读器都由系统处理，自绘这些东西的收益不值这个风险。
- 进程 DPI 感知：`SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2)`；布局只写一份 DIP 坐标，绘制时乘 `dpi/96`；`WM_DPICHANGED` 重建字体并重排。
- 键盘：`IsDialogMessageW` 处理 `Tab` 与回车；主窗口加 `WS_EX_CONTROLPARENT`；「连接」按钮设 `BS_DEFPUSHBUTTON`，`IDOK` 映射为连接；`Esc` 关闭设置窗口。
- 动效：无（状态点用颜色，不做呼吸/脉冲）。尊重系统「减少动画」设置这一步因此不需要特判。
- 复制：点「复制」复制**纯数字**（不含空格），卡片内出现 2 秒「已复制」提示文字。

### 9.5 状态与文案

被控卡片状态机（卡片的 ID 行任何时候都有值——它来自 §8 的身份文件，不依赖引擎；密码行只有 `waiting`/`connected` 有值）：

| 状态 | 进入方式 | 状态点 | 文案 | 密码行 | 按钮 |
|---|---|---|---|---|---|
| `starting` | 启动或重试 | 灰 | 正在启动… | `—` | 无（禁用） |
| `waiting` | `evt ready` | accent | 等待对方连接 | 8 位数字 | 停止被控 |
| `connected` | `evt connected` | danger | 对方正在控制 | 8 位数字 | 停止被控 |
| `stopping` | 点停止 / 启动出站 | 灰 | 正在停止… | `—` | 无 |
| `idle` | `stopping` 完成或引擎正常退出 | 灰 | 未开启 | `—` + 说明「开启被控后生成」 | 开启被控 |
| `failed(code)` | 引擎崩溃或 `evt fatal` | danger | 出错了：<文案> | `—` | 重试 |
| `paused` | 出站会话开始 | 灰 | 已暂停：正在控制另一台电脑 | `—` | 无 |

- 关闭客户端后重新打开：从 `starting` 开始，即**默认自动开启被控**（这就是「打开就能被连」的 A 场景），不回到 `idle`。
- `idle` 只在用户主动点过「停止被控」之后出现；ID 行照常显示、`复制` 仍可用，密码行的 `复制` 禁用。
- 控端卡片：`idle`（可输入）→ `connecting`（按钮禁用、显示「连接中…」）→ `active`（外壳隐藏，视频窗口前台）→ 结束后回到 `idle`，状态行显示「会话已结束」。失败时在按钮下方显示红色错误行，文案由错误码映射：

| 错误码 | 界面文案 |
|---|---|
| `auth` | 密码不对。请向对方确认本次开启后显示的那 8 位数字。 |
| `offline` | 对方没在线。确认对方客户端开着、ID 没输错。 |
| `signaling` | 连不上服务器。检查网络，或在设置里换一个服务器地址。 |
| `transport` | 连接建立失败（网络限制）。稍后重试。 |
| `display` | 这台电脑找不到可采集的屏幕。 |
| `capture` | 屏幕采集失败（可能是显卡驱动或受保护内容）。 |
| `encoder` | 这台电脑没有可用的硬件编码器。 |
| `config` | 配置有误：请检查设置。（具体是哪一项，由设置对话框的错误行用中文句子指出，不显示 INI 键名） |
| `internal` | 程序出了点问题，日志在 %LOCALAPPDATA%\Reachly\logs。 |

`auth` 的文案刻意**不承诺**错误次数锁定：主 spec §6 写了「3 次错误后锁 60 秒」，但代码里没有任何计数与锁定（`AuthResult{ok:false}` 之后直接回到 accept 循环）。M6 不实现它——全局锁定等于给攻击者一个自伤开关，按来源锁定又需要协议层携带来源标识（要升 `protocol_version`）。已与用户确认本期不补，作为已知缺口记录，见 §11、§13。（Builder check 第 3 条。）

文案规则：说发生了什么、怎么修；不道歉、不出现「错误代码 0x…」这种系统语言（技术细节进日志）。

### 9.6 并发规则（第一版禁止双活会话）

原因（写进代码注释与验收文档）：

1. 桌面只有一个光标。被控引擎的绝对坐标注入会把本地光标抢走。
2. Windows 的 Raw Input 会收到 `SendInput` 注入的事件；控端窗口在有注入的桌面上会把远端按键当成自己的输入转发出去，等于让远端的人间接操作第三台机器。
3. 两个剪贴板 worker 会互相写，A→B→C→A 回环；现有序列号防回环只在单进程内有效。

规则：

- 同一时刻只允许**一个活动会话**。
- 入站已连接（`connected`）时点「连接」→ 拒绝，在控端卡片显示「对方正在控制这台电脑，结束后才能发起连接」。
- 入站仅等待（`waiting`）时点「连接」→ 外壳先停掉被控引擎，再启动控端引擎；**标记 `auto_paused = true`**。出站结束后：`auto_paused` 为真 → 自动重启被控引擎（回到 `starting` → `waiting`），**临时密码会变**，界面提示「密码已更新」；`auto_paused` 为假（出站前是 `idle`）→ 保持 `idle`，不擅自开启用户刚关掉的东西。
- 出站会话进行中 → 被控卡片进入 `paused`，不能开启。

这三个场景都要有单测（状态机 + 伪引擎），不靠手点。`auto_paused` 是外壳内存里的布尔量，不落盘——重启客户端就回到默认行为（自动开启被控）。

### 9.7 单实例与退出

- 命名互斥量 `Local\ReachlyShell`，**只由外壳获取**（引擎子进程不获取，否则第二个角色永远起不来）；第二次启动时通过 `FindWindow` + `PostMessage(WM_APP+1)` 唤起已有窗口并退出自己。
- 关闭窗口：无活动会话直接退出；有活动会话弹确认框「正在被控 / 正在控制另一台电脑，确定退出？」。
- 退出时按 §6.3 逐引擎 `stop`，最多等 5 s。不等 Engine 的 `release_all` 完成就强杀是**最后一个选项**，且要记日志。

### 9.8 设置窗口

模态小窗口（约 420 × 380 DIP），字段与校验：

| 字段 | 控件 | 校验失败时 |
|---|---|---|
| 服务器地址 | 单行 EDIT，默认已填 | 「要以 wss:// 或 ws:// 开头」 |
| 中继服务器 | 单行 EDIT，默认已填，可留空 | 「每项以 turn: 开头，多个用逗号分隔」 |
| 画质 | 下拉：流畅 / 均衡 / 清晰 | — |
| 被控屏幕 | 下拉：`显示器 1（1920×1080）`…，来自 `enumerate_displays()`；枚举失败时退回数字输入 | 「这台电脑找不到这块屏幕」 |
| 登录时自动启动 | 复选框 | — |

- 底部：「打开日志目录」次要按钮 + 「取消」/「保存」。
- 保存后**不重启正在运行的引擎**：界面提示「保存成功，下次连接生效」。理由：改信令地址中途重连会把对方踢下线，不如让用户自己决定何时断开。
- 自动启动勾选状态在保存时立即写/删 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`（指向当前 exe 路径），不等下次启动。
- 高对比度模式：所有自绘颜色改为 `GetSysColor` 取系统色，卡片描边只在普通模式绘制。

---

## 10. 打包与安装

### 10.1 产物

```
dist/reachly-m6/
  Reachly.exe        约 40–45 MB，带图标与版本信息
  安装.cmd
  卸载.cmd
  install.ps1        （由 安装.cmd 调用，用户不用直接跑）
  uninstall.ps1      （由 卸载.cmd 调用）
  README.txt         安装、使用、隐私、SmartScreen 解除方法
  LICENSE
```

zip 一份同名包，便于发给别人。

### 10.2 资源

- `assets/reachly.ico`：多尺寸 16/24/32/48/64/128/256。造型：深青 `#0F6B5F` 圆角方块 + 白色「两块屏幕 + 一条连接线」的极简符号（16px 下必须仍然认得出是两个方框）。
- `assets/reachly.rc`：`ICON` + `VERSIONINFO`（`ProductName="Reachly 远程协助"`、`FileDescription="Reachly 远程协助"`、`CompanyName="Reachly"`、`FileVersion`/`ProductVersion` 取 workspace 版本、`OriginalFilename="Reachly.exe"`）。
  - `CompanyName`/`Publisher` 都填 `Reachly`（已与用户确认；仓库里没有法人主体信息，以后给正式名称时改这一处并重打包）。
- 构建期用 `embed-resource`（构建依赖，不进产物）把 `.rc` 编进 exe；理由：MinGW 的 `windres` 已在构建 PATH 里（`C:\msys64\mingw64\bin\windres.exe` 已确认存在），用它比自己拼命令行稳。

### 10.3 安装/卸载脚本

- `安装.cmd`：`powershell -NoProfile -ExecutionPolicy Bypass -File install.ps1`。
- `install.ps1`：复制到 `%LOCALAPPDATA%\Programs\Reachly`；创建开始菜单快捷方式（可选桌面）；写 `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\Reachly`（`DisplayName`/`DisplayVersion`/`Publisher`/`InstallLocation`/`UninstallString`/`NoModify`/`NoRepair`）；询问是否立即启动。**不需要管理员权限，不写 HKLM，不装服务，不加防火墙规则。**
- `uninstall.ps1`：结束 `Reachly.exe` 进程（含引擎子进程——先杀引擎再杀外壳，避免 EOF 监督来不及）、删快捷方式、删 `Uninstall` 注册表项、**删 `HKCU\...\Run` 的 `Reachly` 值**（自启复选框写进去的那个，漏了会留下指向不存在路径的启动项）、删安装目录；默认**保留** `%LOCALAPPDATA%\Reachly`（配置与身份），并打印该路径说明如何一起删。
- README 明确：首次运行出现 SmartScreen 蓝框是「没有代码签名证书」导致，写清「更多信息 → 仍要运行」的步骤；有 EV 证书后这一节删除。

---

## 11. 安全审查（对照主 spec 红线）

| 红线 | 本设计如何满足 | 怎么验证 |
|---|---|---|
| 1 无 GPU→CPU→GPU 回读 | 客户端不碰画面；视频仍在 controller 引擎的 swapchain | 代码评审：外壳无 D3D11 |
| 2 媒体不过信令 | 未改传输路径 | 沿用 m5 验收 |
| 3 采集只在交互式会话 | 引擎是前台用户进程，没有服务态 | 无服务、无计划任务 |
| 4 帧传递最新值语义 | 未改管线 | 引擎代码只搬家 |
| 5 热路径无阻塞 IO/逐帧日志 | 未改；事件只在状态切换时发 | 评审 + 现有统计口径 |
| 6 CPU 密集不占 tokio worker | 未改；外壳线程只做 UI | — |
| 7 无未声明外发流量 | 外壳不联网；引擎沿用信令/TURN；**没有更新检查** | `netstat -b` 观察只出现信令与 TURN；本机测试断网时外壳照常可用（只是连不上） |
| 8 密码在受控端校验 | 外壳仅显示；引擎校验逻辑未动 | 单测：外壳不调用 `verify_auth_proof` |
| 新面：密码不进命令行 | 控端用 `--password-stdin`；被控密码由引擎生成后经管道交给外壳 | `Get-CimInstance Win32_Process` 查命令行为证 |
| 新面：密码不进日志/文件 | 引擎 `--events` 模式不再 `println!` 密码；外壳丢弃非 `evt` 行；日志脱敏；`EngineEvent` 的 `Debug` 手写为 `password: "<redacted>"`，外壳在 `RUST_LOG=debug` 下 `debug!(?event)` 也不会写出密码 | 验收中 grep 日志；`reachly-engine-events` 单测 `debug_never_renders_the_one_time_password` |
| 新面：私钥保护 | DPAPI（用户范围）；文件仅本用户可读；私钥不经管道/命令行 | 单测 + 手工检查 ACL + 命令行检查 |
| **已知缺口：认证无速率限制** | 主 spec §6 的「3 次错误锁 60 秒」未实现，M6 也不实现；稳定 ID 让固定目标猜密码更有价值 | 界面文案不承诺锁定；记入 `docs/ideas/`；分发前评估是否作为独立任务补（需要按来源计数 → 可能要动协议） |

---

## 12. 测试与验收

### 12.1 单元测试（先写测试）

| 对象 | 用例 |
|---|---|
| `config` | 空文件取默认；写→读往返；逗号分隔 TURN；非法 `signaling`/`quality`/`display` 报错且带键名；未知键忽略；原子写入不产生半截文件；BOM 容错 |
| `identity`（在 `reachly-agent`） | `MemoryStore` 往返；首次生成→保存→再读 ID 一致；解密失败 → `Corrupt` 而不是重建；魔数不匹配 → `Corrupt`（真实 DPAPI 用例标 `#[ignore]` 并写明前置条件） |
| `events` | 合法/非法 `evt` 行解析；`id=`/`password=` 提取；未知事件忽略；值里带空格的行被拒绝 |
| `engine` | 伪 `EngineHost`：正常 ready→waiting→connected→ended；崩溃（exit 3）→ `Crashed{code}`；`stop` 后 5 s 未退出 → 升级 kill（假时钟，不 sleep）；启动失败（exe 不存在）→ 可读错误 |
| 监督模式（引擎侧） | `--events` 下 stdin 读到 `stop`/EOF → 共享 shutdown 置位；**不带 `--events` 时 EOF 不触发退出**（守住 m0–m5 行为） |
| `ui_state` | §9.5 全部状态迁移（含 `idle`/`paused` 与其密码行内容）；§9.6 三条并发规则 + `auto_paused` 语义；错误码→文案映射全覆盖（`match` 穷尽，无 `_` 兜底） |
| `startup` | 自启值字符串拼装（路径带空格时加引号）；开着→关掉会删值；假 `Autostart` 实现 |
| 跨 crate 契约 | 外壳拼的 agent/controller 参数能被 `reachly_agent::app::parse_options` / `reachly_controller::app::parse_options` 接受（防止两侧漂移） |
| 回归 | `copied` 的原 agent/controller 实例测试全部保留；m3/m4/m5 验收命令可复现 |

### 12.2 手工验收（写进 `docs/m6-acceptance.md`）

1. 干净机器（或新用户）：跑 `安装.cmd` → 开始菜单出现图标 → 双击 → 界面显示 ID/密码，无黑窗口。
2. 重启客户端：ID 不变；密码变化。点「停止被控」再「开启被控」：密码变化、ID 不变。
3. 两台机器（或本机 + 虚拟机）：A 显示 ID/密码 → B 输入 → 连上，画面+键鼠+剪贴板正常 → A 点「停止被控」→ B 回到 idle。
4. 密码输错：B 看到 §9.5 的 `auth` 文案（不提锁定），A 端仍在等待、可继续被连（证明无锁定这一已知缺口）。
5. 命令行卫生：`Get-CimInstance Win32_Process | ? Name -eq Reachly.exe | select CommandLine` 里没有密码。
6. 崩坏恢复：任务管理器结束 agent 引擎 → 外壳显示「出错了：…」+ 重试可用。
7. 并发规则：A 被控连接中点「连接」被拒并显示文案；仅等待时点「连接」→ 被控暂停、结束后自动恢复且密码更新；先手动「停止被控」再出站，结束后应停在 `idle` 不自动开启。
8. 外壳被强杀：任务管理器结束外壳进程 → ≤3 s 内 agent 引擎自己退出（stdin EOF），重新打开客户端不出现两个实例在等待。
9. 卸载：`卸载.cmd` → 快捷方式/注册表项（含 `Run` 值）/安装目录消失；`%LOCALAPPDATA%\Reachly` 仍在并打印路径。
10. 隐私：断网启动外壳可用；`netstat -b` 只看到信令与 TURN 的连接；日志里 grep `password` 无明文（除 `evt` 管道，且不落盘）。
11. 退出安全：被控会话中直接关窗口 → 确认框 → 退出后对方机器没有按住的键（对方画面里键盘/鼠标正常）。

### 12.3 三条命令

`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 全绿才算完成。

---

## 13. 风险

| 风险 | 影响 | 缓解 |
|---|---|---|
| Win32 自绘 + 原生控件混排，DPI/主题适配工作量被低估 | 界面粗糙或反复返工 | 先做静态布局与状态机（无自绘也能跑），自绘只做卡片与文字；高对比度模式退回系统色 |
| 把 2700 行从 `main.rs` 搬进 `app.rs` 时悄悄改行为 | 破坏 m3–m5 验收 | 只做移动与可见性调整；现有单测随代码一起搬；验收命令逐条复现并记录 |
| 事件行里夹带敏感值 | 密码泄漏到日志 | 外壳只解析 `evt`、其余丢弃；日志关键字 grep 列入验收 |
| 引擎强杀导致按键残留 | 用户机器「卡键」 | 停止超时 5 s + 优先优雅停止 + 退出确认框；强杀后页脚给 15 s 红色长警告、退出流程里的强杀再弹中文警告框，明确提示「对方电脑上的按键可能没有释放，如有异常请让对方按一下 Ctrl 或 Shift」（§16 第 10 条）；验收第 11 条 |
| 外壳被强杀后引擎成孤儿（一直在线、密码没人看得到） | 机器在用户不知情下可被连 | `--events` 监督模式 + stdin EOF 优雅退出；验收第 8 条 |
| 认证无速率限制（已知缺口） | 固定 ID 目标可被慢速猜密码 | 短期：文案不承诺、记入 `docs/ideas/`；分发前评估补「按来源计数」（需要协议携带来源标识） |
| 两个进程同时读身份文件 | 首次启动的竞态 | 外壳先 `load_or_create` 再拉引擎；引擎只读已存在文件 |
| 单文件 ~45 MB、冷启动稍慢 | 观感 | 可接受；README 说明 |
| 无代码签名证书 | SmartScreen 警告吓退一部分人 | README 写解除步骤；后续购买证书再补签名，不改代码 |
| 用户改坏配置（编辑器改成 utf-16） | 启动失败 | 解析器容错 BOM/UTF-8；失败时用默认值启动并在界面提示「配置文件已重置」 |
| `VERSIONINFO` 里的中文在 `windres` 下可能乱码 | 文件属性显示问号 | `.rc` 用 UTF-8 + `#pragma code_page(65001)` 并在构建时传 `--codepage=65001`；仍不行则版本信息里用英文 `ProductName`、中文只放 `FileDescription` 以外的界面文字 |

---

## 14. 留给构建者的自由

这些不改变「做成什么」，由实施者定：

- 卡片/按钮的精确像素与间距微调（只要保持 §9.3 的结构与 token）。
- 图标的具体笔触与圆角半径。
- `evt` 事件名与错误码的最终命名（保持 §6 的格式与「值无空格」约束）。
- 日志文件的具体格式、轮转阈值（建议 2 MiB × 2）。
- 安装脚本的具体交互措辞。
- 引擎监督的线程模型（一个读线程 + 一个等待线程即可，不必上异步）。

---

## 15. 已决事项

1. 形态：一个 `Reachly.exe`，无参=外壳，`--engine agent|controller`=引擎子进程（方案 1.5）。
2. 有人值守，不做无人值守；`--service` 不实现。
3. 一个活动会话；入站等待时发起连接会先停被控、结束后按 `auto_paused` 决定是否自动恢复（密码更新）。
4. 界面：原生 Win32 + 自绘卡片/文字，中文，560×620 固定窗口，两区块布局；启动即自动开启被控。
5. 配置 5 项，`%LOCALAPPDATA%\Reachly\config.ini`，手写 INI。
6. 身份归 `reachly-agent` 所有并持久化 + DPAPI；**私钥不过管道、不过命令行**；外壳只读设备 ID 用于显示。
7. 临时密码的生命周期 = 一次被控引擎（停止被控或重启客户端即换）；一次引擎内可服务多个会话。
8. 控端密码走 stdin，不进命令行。
9. 引擎以 `--events` 进入被监督模式：agent 的 `stop`/EOF 走 shutdown 通道（执行按键释放），controller 的 `stop`/EOF 转成关窗；不带 `--events` 的 CLI 行为不变。
10. 认证失败**不**做次数锁定（用户确认本期不补；与主 spec §6 的差异记录在 §9.5/§11，并记入 `docs/ideas/`）。
11. 打包：单 exe + `安装.cmd`/`卸载.cmd` + 两个 ps1，per-user，无管理员、无服务、无 NSIS。
12. `CompanyName`/`Publisher` = `Reachly`（用户确认）。
13. 不加自动更新、遥测、崩溃上报。

---

## 16. 实施记录（与设计稿的差异）

实施过程中改掉的判断，每条附一句理由。规格与验收证据见 `docs/m6-acceptance.md`。

| # | 设计稿 | 实际 | 理由 |
|---|---|---|---|
| 1 | 布局稿卡片 1 取 `y=66, h=216`（底边 282）；标题 2 在 `y=268`、卡片 2 在 `y=306` | 卡片 1 取 **h=196**（`CARD_ONE.height`，底边 262） | 216 的底边 282 越过标题 2 的 y=268 达 **14**，第二个区块标题会压在卡片 1 上；只把卡片 1 高度改成 196（底边 262，留 6 的间隙）、不动其它 y，是改动最小的一处修正。另一条路是把标题 2 / 卡片 2 一起下移到 290 / 328，但那是同时改两处坐标，实施时放弃了（`task-11-report.md` §2 记了这次取舍）。 |
| 2 | §9.6 被控已连接时点「连接」应当被拒 | 被控 `connected` 时「连接」**保持可点**，点下去由状态机返回 `UiError::AgentBusy` 并在红字行显示拒绝文案 | 若按草稿把按钮置灰，`AgentBusy` 这条文案永远不可达，验收第 7 条的「被拒并显示文案」就没有可观察证据；拒绝理由交给状态机说比交给灰按钮更清楚。 |
| 3 | §6.2 的 `fatal` 值里列了 `encoder` | 没有 `Fatal { Encoder }`；编码器不可用仍是**每会话**的 `Ended { local_stop }`，agent 继续等待 | M2 的既定策略就是「编码器不可用 → 记一条致命日志并结束本次会话」，把它升成进程级 fatal 会改变 agent 的退出语义（不再 serve-forever），超出 M6 范围。 |
| 4 | §5.2「`--events` 时人类输出走 stderr」 | 被监督模式（`--events`）下 **tracing 也改走 stderr**；不带 `--events` 的 CLI 仍把 tracing 写 stdout | 外壳只把引擎 stderr 转写进 `agent.log`、并丢弃非 `evt` 的 stdout 行；若 tracing 留在 stdout，引擎诊断会整段消失。CLI 保持 stdout 才不破坏 m0–m5 的捕获与验收命令。 |
| 5 | §6.4 已经规定「`stop`/EOF → `PostMessage(WM_CLOSE)` → 既有收尾」 | 新写的是**读 stdin 的看门狗线程本身**（`spawn_control_watcher`）：窗口创建之后、仅 `--events` 下启动，收到 `stop` 或 EOF 就 `PostMessageW(WM_CLOSE)`，复用既有「关窗 → ReleaseAll → 拆会话」 | 设计稿定的是「怎么退」，实施要定的是「谁在读 stdin、什么时候开始读」；把它包在 `--events` 里，CLI 模式才不会被 NUL/重定向的 stdin 立刻关窗（m0–m5 行为不变）。 |
| 6 | §9.8 设置窗口的字段校验 | `SettingsForm` 是**纯模型**（无 Win32、`build()` 返回 `Result<Config, SettingsError>`），对话框只负责读控件与渲染 `SettingsError` 的中文句子 | 校验逻辑放纯结构才能用单测覆盖每个字段与每个错误文案；对话框里再写一份判断迟早会与 `Config::validate()` 漂移。 |
| 7 | §10.2 只写了图标与 `VERSIONINFO` | Task 14 额外嵌入**应用程序清单**（Common-Controls 6.0、PerMonitorV2、UTF-8 代码页、长路径） | 没有清单时原生按钮/EDIT 退回 Windows 经典外观，界面观感与设计稿差一个年代；清单是让原生控件吃到系统主题的唯一途径，且它同时把 DPI 感知声明在进程级。 |
| 8 | §10.1 的产物清单 + 「由 cmd 调用 ps1」 | 发行目录交付 7 个文件：`Reachly.exe`、`安装.cmd`、`卸载.cmd`、`install.ps1`、`uninstall.ps1`、`README.txt`、`LICENSE`；构建侧另有 `scripts/package.ps1` 组装 `dist/` 并打 zip（不进发行包） | ps1 一起发出去，用户与支持人员能读、能改、能排查；两个 cmd 只留「双击 → `powershell -File`」，`卸载.cmd` 还顺带处理了 cmd 自删除（删掉安装目录后继续执行会报「系统找不到指定的路径」，见 `installer/README.txt`）。 |
| 9 | §6.3「`evt fatal` → 退出码 1」+ §9.5 的逐码文案 | `on_agent_exit` / `on_controller_exit` 遇到非 0 退出时**不再覆盖**已经显示的 `Failed(code)`；退出码 0 跟在 fatal 后面也保留具体失败；同一批 drain 里 `Exited` 先于 `Fatal` 到达时，解释这次退出的那个 `Fatal` 仍喂给状态机 | 引擎的 stdout 事件线程与进程等待线程不保证通道里的先后；旧实现把「密码不对」这类具体文案盖成 `internal`，§9.5 的错误表在界面上等于不可见。这是 M6 验收 §3 记录的已知缺陷，最终修复提交处理（`ui_state` 的保留规则 + `shell::accepts_event` 的同一批例外）。 |
| 10 | §6.3「5 s 未退出则 `TerminateProcess` 并记日志（此时可能残留按键，界面明确提示）」 | 强杀时除 `warn!` 日志外，页脚显示 **15 秒**的红色长警告（自动换行）：「引擎未响应，已强制结束。对方电脑上的按键可能没有释放；如有异常，请让对方按一下 Ctrl 或 Shift。」；退出流程（`WM_CLOSE`）里的强杀弹中文警告框（窗口随后销毁，页脚来不及被看见） | 「可能残留按键」是唯一需要用户动手补救（让对方按一下 Ctrl/Shift）的副作用，只写日志等于没说。退出时用模态框而不是页脚，是因为 `DestroyWindow` 紧跟在后面。 |
| 11 | §13「用户改坏配置 → 用默认值启动并在界面提示『配置文件已重置』」 | 外壳模式实现：`Config::load_or_default` 失败 → 中文 `MessageBoxW`（标题 `Reachly`，正文「配置文件无法读取，已恢复默认设置。请在设置里重新填写服务器地址。」）→ 用 `Config::default()` 启动 → 页脚「配置文件已重置」（2 s 提示）；`--engine` 路径仍按原来的硬失败 | windows 子系统下 `eprintln!` 用户看不见，旧实现等于「双击后什么都没发生」。对话框讲原因、页脚留近因；两处都不显示 INI 键名（§7 的文案规则）。证据见 `docs/m6-acceptance.md` §2.13。 |

已知缺陷：无。M6 验收曾记录的「具体错误码被退出码覆盖」已在本里程碑最终修复提交里处理，见上表第 9 条；强杀提示与配置回退分别见第 10、11 条。
