# Reachly M7：关屏、自启、固定密码与控端悬浮条 — 设计文档

- 日期：2026-12-05
- 状态：已批准（2026-12-05，用户确认；固定密码按 8 位数字实现）
- 作者：lead（与用户共同确定）
- 上游文档：`docs/superpowers/specs/2026-12-04-reachly-remote-desktop-design.md`（主 spec）、
  `docs/superpowers/specs/2026-12-05-reachly-client-design.md`（M6 客户端）
- 范围：在 M6 客户端上增加四项体验/隐私能力。**不改线协议、不改媒体路径、不引入内核驱动。**

---

## 1. 意图与理由

M6 已经交付一个可安装、可发给别人用的 Windows 客户端。用户提出四项改进：

1. **被控时关闭屏幕**：对方连上时，让本机显示器进入睡眠，避免旁边的人看到屏幕内容。
2. **开机自启**：登录 Windows 后自动打开客户端，不用每次手动启动。
3. **密码固定**：不再每次开启被控都换 8 位临时密码，减少「再问一次密码」。
4. **控端悬浮按钮 + 全屏**：像 UU 远程那样，在远端画面顶部有一个小悬浮条，点一下切换全屏。

这四项都不改变「有人值守」的定位：**锁屏、没人登录、没点开客户端时，远端仍然连不上**。那不是本设计要解决的问题；它属于主 spec 的 P1 服务态架构。

### 目标（成功标准）

1. 设置里打开「被控时关闭屏幕」后，对方连上时本机显示器睡眠；断开/停止/引擎崩溃/外壳退出后恢复；本地或远端键鼠把显示器唤醒时，程序在下一个 50 ms tick 内再次关闭（关屏调用本身最多 200 ms 超时）；本地有一个不依赖屏幕的热键可以停止被控并恢复显示。
2. 开机自启不再出现「设置里勾着、重启后没启动」的假象：卸载/重装、手动删除 `Run` 值、程序路径变化，都能在下一次启动时自愈；主界面有开关。
3. 固定密码可开可关；开启后跨客户端重启、跨「停止/开启被控」保持不变；密码不写入 `config.ini`、不出现在命令行、不写入日志；密码错误后下一次被控接受连接的冷却时间为 2 秒。
4. 控端视频窗口顶部有悬浮按钮，点击在窗口模式与无边框全屏之间切换；鼠标停在按钮上时，指针事件不转发给远端；按钮不会吞掉视频区域的正常点击。

### 非目标

- **虚拟显示器驱动 / 真正的隐私黑屏。** 用户在 2026-12-05 明确决定本轮先不用虚拟显示器。虚拟显示器是 IddCx 显示驱动，不是应用层能创建的东西；自带驱动需要 WDK + EV 证书 + 微软 attestation 签名，单独立项。
- 无人值守、锁屏/UAC 注入、Windows 服务、开机即在线。
- 密码长度/字符集扩展、账号体系、失败锁定、多设备地址簿。
- 音频、文件传输、多会话、自动更新、遥测。
- 悬浮按钮的更多功能（切换显示器、发送 Ctrl+Alt+Del、画质菜单）；本轮只做全屏。

### 反目标（技术上做到了也算失败）

- 关屏做成假开关：界面上显示「已关闭」，实际显示器还亮着，或者远端画面因此断流/黑屏。
- 固定密码写进 `config.ini`、进程命令行或日志。
- 悬浮按钮挡住远端画面、吞掉正常点击，或者全屏后无法退出。
- 为了这四项破坏 M0–M6 的验收命令与现有单测。

---

## 2. 约束与当前代码事实（已核对）

| 约束 | 来源 | 对本设计的影响 |
|---|---|---|
| 没有虚拟显示器驱动；本轮明确不做 | 用户 2026-12-05 决定 | 关屏 = `SC_MONITORPOWER` 显示器睡眠，尽力而为 |
| 无 WDK / 无 MSVC，只有 MinGW | 本机构建环境核对 | 驱动项目在本环境不可编译，不进入本轮 |
| 外壳已有 50 ms tick、Win32 窗口与状态机 | `reachly-client/src/shell.rs` | 关屏由外壳做，不碰 agent |
| 受控端密码校验必须在受控端 | 主 spec 红线 8 | 固定密码只改变密码来源，不改变校验位置 |
| 密码不进配置/命令行/日志 | M6 spec §11 | 固定密码存 DPAPI 文件，agent 只收路径 |
| 屏幕采集使用 WGC | `reachly-capture-win/src/wgc.rs` | 已实测：显示器睡眠命令发出后 WGC 仍出帧（160 帧/6 秒）；显示器是否真的断电需人工验收 |
| 控端窗口是 `WS_OVERLAPPEDWINDOW` + flip-model swapchain | `reachly-controller/src/window.rs` | 悬浮条做法：独立 layered popup（GDI），不往 D3D 管线里塞文字渲染 |
| 三条交付命令必须全绿 | AGENTS.md §8 | 新增逻辑全部带单测，不新增 crate、不新增第三方依赖 |

M6 的现状要点：

- 被控密码由 agent 每次启动生成 8 位数字，经 `evt ready` 交给外壳显示；agent 已有 `--password <pw>` 固定密码入口，但外壳没有暴露它。
- 外壳 tick 每 50 ms 检查一次引擎事件与状态，`ShellState` 持有 `Startup.config`；`ui_state::AgentCard::Connected` 是唯一的「对方正在控制」状态。
- 控端输入走 Raw Input，`Window::take_input_events` 是唯一的转发入口；`Ctrl+Alt+1..9` 已经在窗口过程里被吞掉，不进入转发。
- 设置窗口 420×380，已有 5 项；开机自启的注册表读写集中在 `startup.rs`。
- `HKCU\...\Run` 只在设置保存时写；卸载会删 `Run` 值，但保留 `config.ini`，所以「config 说开、Run 值没了」是一类真实存在的不同步。

---

## 3. 方案

### 3.1 关屏：显示器睡眠 + 输入后重关 + 热键逃生

**做法**

- 配置 `[privacy] screen_off=false`。外壳 tick 观察 `AgentCard::Connected`：为真且配置打开 → 激活 `ScreenGuard`。
- 激活顺序：
  1. 注册逃生热键 `Ctrl+Alt+Shift+F12`（`RegisterHotKey`）。**注册失败就不关屏**，只显示一条本地提示；安全优先，绝不让人在看不见屏幕的情况下失去停止手段。
  2. 调 `reachly_capture_win::power::set_display(on=false)`，向 `HWND_BROADCAST` 发 `WM_SYSCOMMAND / SC_MONITORPOWER (2)`。用 `SendMessageTimeoutW` + `SMTO_ABORTIFHUNG` + 200 ms 超时，失败只记日志并放弃本次关屏。
  3. 记录激活时的 `GetLastInputInfo().dwTime`。
- 保持关闭：每个 50 ms tick 读一次 `GetLastInputInfo`。`dwTime` 变了（本地键鼠或远端注入都会变）→ 再发一次关屏；另外每 1 秒兜底再发一次，覆盖「非输入把显示器唤醒」的情况。显示器的重新点亮到再次关闭之间最多一个 tick，远小于背光点亮的感知时间。
- 退出：离开 `Connected`（`Ended`、`Stopped`、`Failed`、`Paused`）、停止被控、外壳退出 → `set_display(on=true)` 并注销热键。外壳**启动时**也先 `set_display(on=true)` 一次，修复上一次进程被强杀留下的黑屏。
- 逃生热键：与「停止被控」走同一个 `Action::StopAgent`；如果当前不是 `Connected`，只恢复显示。

**为什么放在外壳，不放在 agent**

- 外壳有窗口、tick、热键与 `AgentCard` 状态；agent 是无窗口引擎，加窗口/热键会破坏「引擎只做采集编码」的边界。
- 引擎崩溃/外壳被强杀时，外壳能在外层统一恢复；agent 里做反而多一条恢复路径。
- 外壳被强杀时 `ScreenGuard` 的 `Drop` 不会执行，所以启动时的 `set_display(on=true)` 是必要的兜底；显示器本身也会被本地键鼠唤醒。

**考虑过但不采用**

| 方案 | 不采用的理由 |
|---|---|
| 只关一次，不做重关 | 远端第一次移动鼠标/按键就把显示器点亮，隐私目的落空 |
| `PowerSettingRegisterNotification` 回调 | 需要窗口/GUID 回调，代码更多；50 ms tick + `GetLastInputInfo` 已能覆盖输入唤醒，且可单测 |
| 在 agent 里关屏 | 无窗口、无热键、无状态机；引擎边界被破坏 |
| 虚拟显示器 | 本轮明确不做；见 §1 非目标 |

**风险与已知边界（写进 UI 与 README）**

- `SC_MONITORPOWER` 是「请求」，显示器/驱动可能忽略（部分电视、虚拟机、远程桌面会话）。验收时以这台机器的实际显示器为准。
- 被控期间本地键鼠也会点亮屏幕，然后程序在 50 ms 内再次关闭；可能出现很短的闪烁。这是用户态方案的边界，不是 bug。
- 本地没有屏幕可看时，逃生热键是唯一的停止入口；热键注册失败时本功能自动不启用。

### 3.2 开机自启：启动对账 + 主界面开关

**做法**

- 保留 `RegistryAutostart` 与 `[app] autostart`，新增纯函数：
  ```rust
  pub fn sync(autostart: &mut dyn Autostart, enabled: bool) -> Result<(), String>
  ```
  `set(true/false)` 总是写/删（幂等，顺带修正 exe 路径变化）；`false` 时删值也让手动删除后的状态可恢复。
- 外壳启动时调用一次 `sync`，失败只 `warn!`，不阻塞启动。
- 主界面页脚新增「登录 Windows 时自动启动」复选框（`ID_AUTOSTART`），与设置里的同名开关共用 `config.autostart`：
  - 点击 → 更新内存 config → `Config::save` → `sync`；
  - 写盘失败弹中文提示并回退复选框；`sync` 失败弹提示但保留 config（下次启动会对账，不会悄悄失效）。
- 设置对话框保存时也改用 `sync`，不再只 `set`。
- 默认仍是 `false`；安装包不写 `Run` 值。用户明确勾选才开机自启。

**为什么**

- 用户看到的「自启没生效」很可能就是卸载/重装或手动清理后的不同步；启动对账把 `config.ini` 变成唯一事实来源。
- 主界面开关解决「藏在设置第五项里找不到」的问题；设置里保留同名开关，两个入口一致。

### 3.3 固定密码：DPAPI 文件 + 8 位数字 + 失败冷却

**做法**

- 配置 `[security] fixed_password=false`；密码本身**不**进 INI。
- 新文件 `%LOCALAPPDATA%\Reachly\password.key`：
  - 8 字节魔数 `RCHLPW1\0` + DPAPI 保护的 UTF-8 密码（当前用户范围，`CRYPTPROTECT_UI_FORBIDDEN`）；
  - 原子写（临时文件 + rename）；
  - 缺失 = `Ok(None)`；魔数/解密/格式错误 = `Corrupt`，不静默重建。
- `reachly-agent::password` 提供 `PasswordStore` trait、`DpapiPasswordStore`、`MemoryStore`（测试）与 `validate`（恰好 8 个 ASCII 数字）。DPAPI 原语从 `identity.rs` 抽到 `dpapi.rs`，`identity.rs` 行为不变。
- agent 新增 `--fixed-password <path>`：加载密码并使用；加载失败 `evt fatal code=config`；与 `--password` 互斥。固定密码仍由受控端校验，协议不变。
- 外壳 `agent_args` 在 `config.fixed_password` 为真时追加 `--fixed-password <data_dir>/password.key`；路径不是秘密，可以出现在命令行。
- 设置窗口：
  - 复选框「使用固定密码」+ 8 位数字输入框 + 「生成一个」按钮；
  - 打开时从 `password.key` 解密回填（失败则留空），关闭对话框不写；
  - 保存时校验；开启 → 先写密码文件，再写 config；关闭 → 写 config 后尽力删除密码文件（删除失败只记日志，config 为 false 时文件不会被使用）；
  - 密码文件写失败 → 弹中文提示，保持对话框打开，不写 config。
- 主界面密码提示按**当前被控引擎启动时**的配置显示（不是按 `config.ini` 的实时值）：固定 → 「固定密码，重启后不变」；临时 → 保持「本次开启有效，停止即失效」。设置保存后提示仍然是「下次连接生效」，避免引擎还在用旧密码时文案先变。
- 「停止被控」不再吊销固定密码；下一次开启被控继续使用。设置/README 明确这一点。
- 失败冷却：`SessionConfig` 新增 `rejection_delay: Duration`（默认 0）；agent 在 `--fixed-password` 时设为 2 秒；`AgentSession::accept_one` 在密码被拒后先 `tokio::time::sleep` 再等下一个连接。控端仍然立刻收到 `auth` 错误（错误是在 sleep 之前发出的）。

**安全边界**

- DPAPI 只保护「同一个 Windows 用户」；同一用户下的恶意程序仍可解密。与 `identity.key` 同一边界，README 继续写明。
- 固定 8 位 + 公网信令 + 2 秒失败冷却；不做全局锁定（会变成攻击者的自伤开关），不做按来源计数（协议不带来源标识）。2 秒冷却把在线猜解速度压到 0.5 次/秒，8 位空间仍不是「强密码」；设置窗口用一句中文提示「固定密码更省事，但安全性低于每次随机的临时密码」。
- 密码只出现在：内存、`password.key` 的 DPAPI 密文、`evt ready` 管道行；不写日志、不进 `config.ini`、不进 argv。

**考虑过但不采用**

| 方案 | 不采用的理由 |
|---|---|
| 固定密码写 `config.ini` | 明文落盘，违反 M6 反目标 |
| Windows Credential Manager | 同一 DPAPI 边界，多一层 API 与 UI，收益不大 |
| 更长/字母数字密码 | 要同时改外壳输入校验、分组显示、控端输入框与文案；本轮先保持 8 位，留作后续 |
| 全局锁定 | M6 spec §9.5/§11 已论证会变成自伤开关 |

### 3.4 控端悬浮按钮 + 全屏

**外观与位置**

- 控端视频窗口客户区顶部居中，距顶 10 DIP。窗口模式常显；全屏模式 2 秒无鼠标移动后自动隐藏，鼠标进入顶部 80 DIP 再出现。
- 尺寸 112×30 DIP（文字「退出全屏」时 136×30），圆角 10；深色 `#16202A` 不透明，1 px 浅色描边；文字 13 DIP 白色；左侧 14×14 四角展开/收拢图标。hover 时背景加深、描边用 accent `#0F6B5F`。圆角之外的窗口区域用颜色键透明（不做逐像素 alpha：GDI 画不出带 alpha 的抗锯齿圆角，颜色键方案少一层 DIB/alpha 处理，观感差别在 30 px 高度上可忽略）。
- 不用大圆角气泡、不用渐变、不用阴影：它是一块工具，不是装饰。

**实现**

- 新模块 `reachly-controller::overlay`：一个 owned layered popup（`WS_POPUP | WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`），用 `SetLayeredWindowAttributes(LWA_COLORKEY)` 把圆角外的区域变透明，GDI 直接在窗口上画圆角矩形/文字/图标。owned 窗口随主窗口最小化/销毁。
- 悬浮条自己处理 `WM_MOUSEMOVE` / `WM_MOUSELEAVE` / `WM_LBUTTONUP`；点击只设置 `fullscreen_requested`，由 `Window::pump` 消费，不在窗口过程里重入改窗口样式。
- 全屏：`window::Fullscreen` 保存 `WINDOWPLACEMENT` + style；进入时 `WS_POPUP` + 当前显示器 `GetMonitorInfo` 矩形 + `SetWindowPos`，退出恢复；`WM_SIZE` 继续走现有 renderer.resize。
- 输入抑制：`pump` 用 `GetCursorPos` + 悬浮条屏幕矩形判断；指针在按钮上时 `take_input_events` 丢弃 `Move/Button/Wheel`，键盘照常转发。点击由悬浮条窗口自己消费，不会同时进 Raw Input 的转发路径。
- 不拦截 `Esc`/`F11`：远端应用需要这两个键；全屏只由按钮切换。
- 失败降级：悬浮窗创建或 `UpdateLayeredWindow` 失败 → 记日志、不显示按钮，视频窗口照常；全屏失败 → 保持窗口模式。

**为什么不用 D3D 自绘 / 原生子控件**

- D3D 自绘要引入文字渲染（DirectWrite/D2D）或把 GDI 文字转纹理；与 M6 外壳的 GDI 方案重复。
- 原生 `BUTTON` 子控件压在 flip-model swapchain 上，闪烁与遮挡不可控。
- 独立 layered popup 与主窗口同线程、owner 关系明确，输入与层级都可控。

---

## 4. 组件与改动清单

| 文件 | 改动 | unsafe |
|---|---|---|
| `crates/reachly-capture-win/src/power.rs`（新） | `set_display(on)`；`SC_MONITORPOWER`；`SendMessageTimeoutW` | 是（`*-win`） |
| `crates/reachly-client/src/screen.rs`（新） | `DisplayPower`/`Hotkey` trait、`ScreenPolicy`（纯 tick 决策）、`ScreenGuard`；fake 测试 | 是（Win32 实现） |
| `crates/reachly-client/src/shell.rs` | tick 调 `ScreenGuard`；逃生热键；启动恢复显示；主界面自启复选框；密码提示 | 是（现有例外） |
| `crates/reachly-client/src/config.rs` | `screen_off`、`fixed_password`；INI；`agent_args` 增加密码路径 | 否 |
| `crates/reachly-client/src/settings.rs` | 两个新复选框 + 密码输入/生成；表单校验；写密码文件；`sync` | 是（现有例外） |
| `crates/reachly-client/src/startup.rs` | `sync` 纯函数 + 测试 | 是（现有例外） |
| `crates/reachly-agent/src/password.rs`（新） | `PasswordStore`、`DpapiPasswordStore`、`MemoryStore`、`validate` | 否（复用 dpapi） |
| `crates/reachly-agent/src/dpapi.rs`（新） | 从 `identity.rs` 抽出的 DPAPI 原语 | 是（现有例外） |
| `crates/reachly-agent/src/identity.rs` | 改用 `dpapi`；行为与测试不变 | 是（现有例外） |
| `crates/reachly-agent/src/app.rs` / `main.rs` | `--fixed-password` 解析、加载、fatal code；usage | 否 |
| `crates/reachly-session/src/config.rs` / `agent.rs` | `rejection_delay`；拒绝后 sleep | 否 |
| `crates/reachly-controller/src/overlay.rs`（新） | layered popup、GDI 绘制、hover、点击 | 是（现有例外） |
| `crates/reachly-controller/src/window.rs` / `lib.rs` | 悬浮窗生命周期、全屏、输入抑制、`pump` | 是（现有例外） |
| `docs/.../specs/2026-12-04-...md` | §2/§3.1/§8/§10 增加 M7 与决策 | — |
| `AGENTS.md` | §2/§3 增加模块与 unsafe 说明 | — |
| `README.txt` / `install.ps1` / `m7-acceptance.md` | 设置项从 5 项变 7 项，隐私说明，验收记录 | — |

**依赖方向**：不新增 crate，不新增第三方依赖。`reachly-client` 已经依赖 `reachly-capture-win` 与
`reachly-agent`；`reachly-controller` 已依赖 `windows`（GDI / WindowsAndMessaging / KeyboardAndMouse
feature 都已开启）。`reachly-agent` 的 DPAPI 使用现有 `windows` feature。

---

## 5. 配置与界面

`config.ini` 新增：

```ini
[privacy]
screen_off=false

[security]
fixed_password=false

[app]
autostart=false
```

- 未知键继续忽略；已知键非法继续报错并指出键名。
- `screen_off` / `fixed_password` 是布尔；`password.key` 是否存在不参与解析（由设置与 agent 处理）。

设置窗口从 420×380 变为 420×500（DIP），字段顺序：

1. 服务器地址
2. 中继服务器
3. 画质
4. 被控屏幕
5. 登录时自动启动
6. 被控时关闭屏幕
7. 使用固定密码（复选框）+ 密码输入框 + 「生成一个」

按钮行在 `y=456`。密码输入框只在复选框选中时启用。保存顺序见 §3.3。

主界面页脚：`[设置]   [x] 登录 Windows 时自动启动    v0.1.0`。

文案（中文，主动语态，说结果）：

- 「被控时关闭屏幕」/「对方连上后本机屏幕会休眠；本地键鼠唤醒后会再次关闭。」
- 「使用固定密码」/「8 位数字，重启后不变；忘记后可在设置里重设。」
- 主界面提示：固定 → 「固定密码，重启后不变」；临时 → 「本次开启有效，停止即失效」。
- README：被控时按 `Ctrl+Alt+Shift+F12` 停止被控并恢复屏幕；关屏是尽力的显示器睡眠，不是虚拟显示器级别的黑屏。

---

## 6. 安全审查（对照主 spec 红线）

| 红线 | 本设计如何满足 | 怎么验证 |
|---|---|---|
| 1 无 GPU→CPU→GPU 回读 | 不碰画面路径 | 评审：M7 无 D3D 改动 |
| 2 媒体不过信令 | 不改传输 | 沿用 M5 验收 |
| 3 采集只在交互式会话 | 关屏在外壳，引擎不变 | 无服务、无驱动 |
| 4 最新值语义 | 不改管线 | — |
| 5 热路径无阻塞 IO | 关屏在 50 ms UI tick，不在采集/编码线程 | 评审 + 代码位置 |
| 6 CPU 密集不占 worker | 不改 | — |
| 7 无未声明外发流量 | 悬浮条/关屏/自启全本地 | 断网可用；`netstat -b` 只出现信令/TURN |
| 8 密码在受控端校验 | 固定密码仍由 agent 校验 | 单测：外壳不调用 `verify_auth_proof` |
| 新面：固定密码落盘 | DPAPI 用户范围；不进 INI/argv/日志；关闭时删除 | 单测 + grep 日志 + 检查文件 |
| 新面：认证速率 | 2 秒拒绝冷却，不做锁定 | 单测 + 手工错误密码验收 |
| 新面：关屏后本地无法操作 | 热键注册失败就不关屏；热键与 `StopAgent` 同一路径 | 手工验收：断显后热键停止 |
| 新面：悬浮条输入 | 指针在按钮上时丢弃指针事件；键盘照常 | 单测 + 手工：按钮上点击不落到远端 |

---

## 7. 测试与验收

### 7.1 单元测试（先写测试）

| 对象 | 用例 |
|---|---|
| `capture-win::power` | 参数映射（on/off）；`PowerError` 文案（真实 Win32 调用标记 `#[ignore]` 并说明前置） |
| `client::screen` | `ScreenPolicy`：激活时关；输入 tick 变化→再关；1 秒兜底→再关；未激活不动作；离开→开；热键失败→不关屏；重复激活幂等 |
| `client::startup` | `sync`：true 写、false 删、重复调用幂等；fake 调用序列 |
| `client::config` | 新键默认/往返/非法值报错；`agent_args` 带/不带 `--fixed-password` |
| `client::settings` | 新字段校验；固定密码 8 位校验；开关密码的保存序列（fake store）；自启 sync |
| `agent::password` | `MemoryStore` 往返；`validate` 接受 8 位数字、拒绝 7/9 位与字母；损坏魔数→`Corrupt`；缺失→`None`；真实 DPAPI 往返标 `#[ignore]` |
| `agent::app` | `--fixed-password` 解析；与 `--password` 互斥；加载失败是 `Config` fatal；`session_config` 在固定密码时 `rejection_delay=2s` |
| `session` | `SessionConfig` 默认 0；拒绝路径的 sleep（paused tokio time，或纯 helper 测试） |
| `controller::overlay` | 悬浮条布局（DIP/DPI）；全屏矩形=显示器矩形；指针命中判定；`Fullscreen` 状态迁移；label 切换 |
| 回归 | M6 全部单测；`evt` 协议测试；`Ctrl+Alt+1..9` 不被悬浮条影响 |

### 7.2 手工验收（写进 `docs/m7-acceptance.md`）

1. 设置里打开「被控时关闭屏幕」→ 另一台连上 → 本机显示器睡眠；远端画面正常（不黑、不卡）。
2. 被控期间本地动鼠标 → 显示器短暂亮起后再次关闭；断开 → 显示器恢复。
3. 被控期间按 `Ctrl+Alt+Shift+F12` → 被控停止、显示器恢复、客户端仍在。
4. 强杀外壳进程 → 显示器最终可被本地键鼠唤醒；重新打开客户端不会留下黑屏。
5. 开启固定密码并设一个 8 位数字 → 重启客户端 → 密码不变；停止/开启被控 → 密码不变；关闭固定密码 → 恢复临时密码。
6. 密码错误 → 控端看到「密码不对」，2 秒后受控端才接受下一次连接；日志/`config.ini`/命令行 grep 无明文。
7. 自启：勾选 → `Run` 值存在；删除 `Run` 值后重启客户端 → 自动补写；取消勾选 → 值删除；卸载重装后 config 仍为 true → 启动时补写。
8. 悬浮条：窗口模式点「全屏」→ 无边框铺满当前显示器；点「退出全屏」→ 恢复原窗口；全屏时鼠标离开顶部 2 秒按钮隐藏，靠近顶部再出现。
9. 鼠标停在悬浮条上点击 → 远端不产生点击；键盘仍可输入；`Ctrl+Alt+1..9` 仍能切屏。
10. 没有虚拟显示器时，设置里没有「虚拟显示器」选项；关屏不依赖任何驱动。

### 7.3 三条命令

`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 全绿。

---

## 8. 风险

| 风险 | 影响 | 缓解 |
|---|---|---|
| 显示器忽略 `SC_MONITORPOWER` | 关屏功能在部分机器上无效 | 验收在目标机器实测；失败只记日志不假装成功；README 写明边界 |
| 远端/本地输入点亮显示器 | 短暂闪烁 | 50 ms tick 重关 + 1 秒兜底；文档写明这是用户态边界 |
| 热键被别的程序占用 | 无法安全关屏 | 注册失败不启用关屏，界面提示 |
| 关屏调用阻塞 UI | 界面卡顿 | 200 ms 超时；实测若仍卡，移到工作线程（构建者自由） |
| 外壳被强杀留下黑屏 | 本地看不见 | 下次启动 `set_display(on)`；本地键鼠可唤醒 |
| 固定密码被猜 | 账号被接管 | 2 秒冷却；设置提示；不承诺无人值守；DPAPI 保护静态密码 |
| 密码文件损坏 | 被控引擎 fatal | `evt fatal code=config`；设置里可重设；不静默重建 |
| 自启对账写注册表失败 | 勾选状态与实际不一致 | 只记日志；设置/主界面提示；下次启动重试 |
| 悬浮条在部分驱动上不显示 | 无全屏按钮 | 失败降级为普通窗口；全屏仍可用快捷键？本轮没有快捷键，文档写明降级 |
| 全屏多显示器/DPI | 位置错 | `MonitorFromWindow` + per-monitor DPI；手工验收 |
| 悬浮条区域输入泄漏 | 远端多点一下 | `GetCursorPos` 命中判定 + 单测；验收第 9 条 |

---

## 9. 已决事项

1. 关屏使用显示器睡眠（`SC_MONITORPOWER`），**不使用虚拟显示器**（用户 2026-12-05 决定）。
2. 关屏逻辑放在外壳，不放 agent；热键注册失败时不关屏。
3. 开机自启默认关；启动时对账 `config.ini` 与 `Run` 值；主界面与设置两个入口。
4. 固定密码为 8 位数字，DPAPI 独立文件；失败后 2 秒冷却；不做锁定；不扩展字符集。
5. 悬浮按钮只在控端；全屏只由按钮切换；不拦截 `Esc`/`F11`。
6. 不新增 crate、不新增第三方依赖、不改线协议、不改 `protocol_version`。
7. 仍有人值守；锁屏/无人登录不支持。

---

## 10. 留给构建者的自由

- 悬浮条的颜色、圆角、图标笔触与 112/136 的精确宽度（保持 token 与「工具而非装饰」的定位）。
- 关屏 tick 的具体周期（50 ms 基准、1 秒兜底）与 `SendMessageTimeoutW` 的超时。
- 逃生热键的具体组合（验收前可换，避免与用户机器冲突）。
- 设置窗口各行的精确 y 坐标与密码输入框宽度。
- 错误提示的具体措辞（保持「说发生了什么、怎么修」）。
