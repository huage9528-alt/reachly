# M6 验收记录：可分发客户端

- 日期：2026-12-05
- 范围：M6 spec（`docs/superpowers/specs/2026-12-05-reachly-client-design.md`）§12.2 的 11 条手工验收 + §12.3 的三条交付命令
- 结论先说：**11 条里 4 条完全证实（1、2、5、9），7 条部分证实（3、4、6、7、8、10、11），没有一条完全没碰**。部分证实的都写清了「做到哪一步、哪一步没做」；未覆盖项集中在 §5。
- 证据都落在 `.superpowers/sdd/2026-12-05-reachly-m6-client/`（`task-NN-*.log` / `*.ps1`），本文件只摘录关键行。
- **密码处理**：所有**运行时生成**的临时密码（探针里的 `PASSWORD1/2/3`、冒烟里的 `--password <值>`）在本文档与 `.superpowers/` 保留的转录副本里都已替换为 `REDACTED`；临时数据目录也已整目录删除。转录里剩下的 `12345678` / `73912054` / `11111111` 之类的 8 位数字是规范 §6.1 与单测/探针里的**示例值或夹具**（例如 §2.4 那个一次性替身 agent 的固定密码），不是任何一次真实会话的密码。最终修复新增的两张探针截图（`fix2-*.png`，未提交）里能看到探针**自己那台被控引擎**的临时密码：该引擎在探针结束时被强杀、临时数据目录已删除，密码随之失效；文档正文不复述这些值。

---

## 1. 环境

| 项 | 值 |
|---|---|
| 日期 | 2026-12-05（打包/安装/探针：Task 13/14/15；三条交付命令于 20:23 起复跑） |
| 机器 | 单台开发机：Intel Core i5-14400F，31.8 GB RAM，显示适配器 `GameViewer Virtual Display Adapter`（**没有第二台机器**） |
| Windows | Microsoft Windows 11 专业版，10.0.26300，Build 26300；**没有 `pwsh`（7）**，`pwsh` 解析到 Windows PowerShell 5.1 |
| 构建命令 | `$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"; powershell -NoProfile -File scripts/package.ps1 -Version 0.1.0`（内部只跑 `cargo build --release -p reachly-client`） |
| 产物 | `Reachly.exe` **25,900,762 字节（24.70 MiB）**，`FileVersion`/`ProductVersion` = `0.1.0.0`，`CompanyName` = `Reachly`，PE `Subsystem=2`（Windows GUI），SHA256 `091D696DFA05899E2F8B16AA2629544383DBB302D4F6E0D63EFEFBBA17D75086` |
| 安装包 | `dist/reachly-m6.zip` **8,851,185 字节（8.44 MiB）**（最终产物实测，见 `task-15-fix-package.log`；更早几轮的包大小在 8,850,134–8,851,053 之间浮动，不要用那些数字），7 个条目；解压即用，无需管理员 |
| 安装位置 | `%LOCALAPPDATA%\Programs\Reachly`（per-user）；用户数据在 `%LOCALAPPDATA%\Reachly` |

> exe 比 spec §10.1 估的 40–45 MB 小，是因为那个估算来自 debug 构建（37.8 MB）；release 无调试信息本来就小，资源只增加 364 KB（`task-14-report.md` §2.3）。

---

## 2. 逐条验收

| # | 验收项 | 结论 | 一句话证据 |
|---|---|---|---|
| 1 | 干净安装 → 开始菜单 → 双击 → 中文界面、无黑窗口 | **证实** | `INSTALL_EXIT=0 FILES=5 STARTLNK=True`；启动后只有一个外壳窗口 + 一个 `--engine agent` 子进程 |
| 2 | 重启 ID 不变、密码变化；停止再开启 ID 不变、密码变化 | **证实** | `first=546618032 second=546618032`；`PASSWORD1/2/3` 三次互不相同 |
| 3 | 两台机器连通 | **部分证实** | 单机替身：外壳 + 本机信令 + CLI 控端，真实会话 `sess-1` 建成；**跨公网未复测**，且**输入注入/剪贴板内容/停止后对端回 idle 都没实际验证** |
| 4 | 密码错误 → 界面「密码不对…」，被控端继续等待 | **部分证实** | 引擎侧与文案单测都有；外壳上这句会被 `internal` 覆盖（见 §3） |
| 5 | 命令行无密码；`--password-stdin` | **证实** | `AGENT_CMDLINE` 里没有密码，控端引擎只有 `--password-stdin` |
| 6 | 引擎崩溃恢复 →「出错了：…」+ 重试可用 | **部分证实** | 9 个错误码文案由单测钉住；**没有用任务管理器强杀引擎再确认界面** |
| 7 | 并发规则三条 | **部分证实** | 第 2 条端到端证实；第 1、3 条以单测为主 |
| 8 | 外壳被强杀 → 引擎 ≤3 s 自行退出；无第二实例 | **部分证实** | EOF 冒烟 + 单实例探针证实；**强杀外壳未直接复测** |
| 9 | 卸载：快捷方式/Run/安装目录消失，用户数据保留并打印 | **证实** | `task-15-final-uninstall.log` 逐行删除记录 + 删除后复查全 False |
| 10 | 隐私：断网可用、netstat 只见信令/TURN、日志无明文密码 | **部分证实** | `--events` 模式 stderr 密码匹配 0；**未抓包、未真的断网、未全量 grep 日志目录** |
| 11 | 退出安全：确认框、无残留引擎、「对方没有按住的键」 | **部分证实** | 确认框与无残留引擎证实；按住的键**未直接验证**（需要真实对端） |

### 2.1 干净安装 → 开始菜单 → 双击 → 中文界面、无黑窗口（**证实**）

**命令**（`task-15-final-cycle.log`）：

```powershell
# 前置：DEST / DATA / 快捷方式 / 注册表项 / Reachly 进程 全部为 False/0（干净安装位）
Start-Process "dist\reachly-m6\安装.cmd" -ArgumentList "-DesktopShortcut","-Quiet" -Wait
Start-Process "$env:LOCALAPPDATA\Programs\Reachly\Reachly.exe" -WorkingDirectory "$env:LOCALAPPDATA\Programs\Reachly"
```

**预期**：安装成功、开始菜单出现图标、双击后是中文界面且没有控制台窗口。

**实际**：

```text
INSTALL_EXIT=0 FILES=5 EXE_MATCH=True
STARTLNK=True DESKTOPLNK=True KEY=True
KEY_VALUES DisplayName=[Reachly 远程协助] Version=[0.1.0] Publisher=[Reachly]
           UninstallString=["...\Programs\Reachly\卸载.cmd"] NoModify=1 NoRepair=1
INSTALL_DID_NOT_WRITE_RUN=True
LAUNCH_SHELL_PID=5332 TITLE=[Reachly] ENGINE_PID=21244
```

- 快捷方式属性：`TargetPath`、`WorkingDirectory`、`IconLocation`、`Description=Reachly 远程协助` 全部正确（`task-15-report.md` §3.3）。
- 无黑窗口：PE `Subsystem=2`（`task-14-report.md` §2.3），启动后只有外壳窗口 + 一个 `--engine agent` 子进程，没有控制台（`task-15-final-launch.log`）。
- 中文界面：截图 `task-11-shell-window.png`（首次绘制）与 `task-14-shell-themed.png`（嵌入清单后，原生控件已主题化）。

**结论**：**证实**。限定条件：所谓「干净」是**安装位**干净（安装目录/用户数据/快捷方式/注册表项全不存在），不是全新 Windows 镜像；同一台机器上做过 Task 11/13/14 的编译与探针。
另外 `INSTALL_DID_NOT_CREATE_DATA=False` 只出现在最终这一轮：该轮的「启动」步骤在安装之后跑过，程序自己创建了 `%LOCALAPPDATA%\Reachly`；单独验证安装器时该值是 `True`（`task-15-report.md` §3.3）。

### 2.2 重启 ID 不变、密码变化；停止再开启 ID 不变、密码变化（**证实**）

**命令**：`task-13-startup-probe.ps1`（起一次、读窗口里的 9 位 ID、关窗、再起一次、再读）与 `task-13-probe.ps1`（点「停止被控」→「开启被控」，从剪贴板取密码）。

**预期**：同一次探针里，ID 两次相同；每次被控引擎重启都换新密码。

**实际**：

```text
PASS  first launch shows a 9-digit ID  id=546618032
PASS  device ID survives a restart  first=546618032 second=546618032
PASS  copy password puts 8 digits on the clipboard
DEVICE_ID='215712570' PASSWORD1='REDACTED'        # 8 位；日志里的值已改写
PASS  stop button stops the agent engine (<= 7 s)
PASSWORD2='REDACTED'                              # ≠ PASSWORD1
PASS  restart issues a new password
```

三次密码两两不同，ID 全程不变。

- **两个探针用的是两个不同的临时身份目录**：ID 稳定是在**每个临时 `LOCALAPPDATA` 内部**验证的（startup 探针 `reachly-task13b-…` 报 `546618032`，主探针 `reachly-task13-…` 报 `215712570`）。两个目录各有一份新生成的 `identity.key`，所以两个编号不同是预期的，不是「ID 变了」。
- 主探针里还有第三次密码（`PASSWORD3`），来自**出站连接失败后自动恢复被控引擎**——那属于第 7 条的并发规则，不拿来当本条证据，只作「引擎重建 ⇒ 换密码」的旁证。
- **隐私处理**：探针生成的三次临时密码已从本文件与我方保留的探针日志里改写为 `REDACTED`；它们随引擎退出本就失效，再加上看不到值，等于彻底作废。

**结论**：**证实**。

### 2.3 两台机器连通（**部分证实**）

只做了**单机替身**：外壳（被控）+ 本机信令服务（`reachly-signaling-server.exe`，`127.0.0.1:8080`）+ CLI 控端（保留的 `reachly-controller.exe`）。

**预期**：控端能经信令与服务端协商出媒体会话，画面管线起来；这是「两台机器」的最小可替代验证。

**命令**：

```powershell
.\target\debug\reachly-signaling-server.exe            # 127.0.0.1:8080
.\target\debug\Reachly.exe                             # 外壳，config.ini 指向 ws://127.0.0.1:8080/ws
.\target\debug\reachly-controller.exe --url ws://127.0.0.1:8080/ws --target <外壳 ID> --password <外壳密码>
```

**实际**：

```text
PASS  controller CLI reaches media_ready (video window)  hwnd=4591066 exited=False
AGENT_LOG_TAIL=... INFO agent encoder ready ... encoder="AMDh264Encoder" backend="hardware"; 
               INFO clipboard sync started session_id=sess-1; INFO input bridge started session_id=sess-1
PASS  agent log mentions the controller session  len=2742
PASS  controller CLI exits after closing its window
PASS  agent survives the controller leaving
```

即：**真实的 WebRTC 会话 `sess-1` 建立成功**，画面编码器起来（AMD 硬编）、输入桥与剪贴板同步启动，控端窗口拿到视频轨后关闭、被控端不崩。

**没有做到的（这条只证明「会话能建立」，不证明「远程操作能用」）**：
1. **真实两台机器跨公网未复测**——M5 的跨公网验收（`docs/m5-acceptance.md`）覆盖的是两个 CLI bin；M6 的外壳只在本机信令下验证过，跨公网打洞与 TURN 中继对 M6 客户端同样未验。
2. **输入注入没有实际生效验证**：`input bridge started` 只证明桥线程起来了；本次没有把鼠标/键盘事件注进对端并观察桌面响应（那需要 m3 的 `--test-input` 或真实对端）。
3. **剪贴板内容没有实际送达验证**：`clipboard sync started` 只是 worker 启动；没有在两端复制文本比对结果。
4. **A 点「停止被控」→ B 回到 idle 未验**：本次没有在被控端会话进行中停止会话；会话是因控端关窗结束的。

**结论**：**部分证实**。

### 2.4 密码错误 → 界面「密码不对…」，被控端继续等待（**部分证实**）

**命令**：探针先用一个**独立的替身 agent**（`reachly-agent.exe`，固定密码 `11111111`，注册成 `id=709580497`）当被控目标；然后在外壳里填这个 ID + 一个**故意错的**密码，点「连接」。

**预期**：红字行显示 `auth` 文案「密码不对。请向对方确认本次开启后显示的那 8 位数字。」，且不提「锁定」；被控端仍在等待、可继续被连。

**实际**：

```text
PASS  standalone target agent is registered  id=709580497
PASS  connect button spawns the controller engine  log evidence
PASS  controller engine hits the wrong-password error
CONTROLLER_ENGINE_LOG=... controller connected to signaling target=709580497
   | Reachly: connect/negotiate failed: the agent rejected authentication: password does not match
PASS  shell survives the failed connect
```

- 被拒的是**替身 agent `709580497`**（不是外壳自己那个自动暂停的 agent）：日志里 `target=709580497` + `the agent rejected authentication` 是引擎侧的直接证据。
- 「不提锁定」有两条支撑：`reachly-agent` 的鉴权失败只回 `AuthResult{ok:false}`，代码里没有任何错误计数/锁定（M6 spec §9.5 已写明这是本期已知缺口）；文案单测 `ui_state::tests::the_auth_copy_does_not_promise_a_lockout`（整句相等，且断言不含「锁定」）。
- 「被控端继续等待」只做到「替身 agent 在被拒之前是注册着、能应答的」；探针**没有**在拒绝之后再探一次它是否还在等待（替身进程到清理阶段才被杀）。

**没能证实的那一半**：外壳上那句红字留不住。`Model::on_controller_exit(非 0)` 会把控端卡片固定置为 `Failed(Internal)`（`crates/reachly-client/src/ui_state.rs`），而本地鉴权失败后引擎约 100 ms 就退出。探针只断言了 `shell survives the failed connect`，**没有**读红字行的内容，所以「界面显示密码不对」这句是**代码 + 单测支撑，不是本次实测**。这是本里程碑唯一一处「文案对、显示错」的缺陷，见 §3。

**结论**：**部分证实**。

### 2.5 命令行无密码；`--password-stdin`（**证实**）

**命令**（探针用同一条 `Get-CimInstance Win32_Process` 取命令行）：

```powershell
Get-CimInstance Win32_Process | Where-Object Name -eq 'Reachly.exe' | Select-Object -ExpandProperty CommandLine
```

**预期**：所有 `Reachly.exe` 进程（外壳 + 引擎）的命令行里都没有 8 位密码；控端只出现 `--password-stdin`。

**实际**：

```text
AGENT_CMDLINE="...\Reachly.exe" --engine agent --url ws://127.0.0.1:8080/ws --fps 30 --bitrate 3000000
  --max-bitrate 3000000 --display 0 --identity ...\Reachly\identity.key --events
PASS  agent argv has --events
PASS  agent argv has --identity
PASS  agent argv has no password
```

控端引擎的 argv 只有 `--password-stdin`（`crates/reachly-client/src/config.rs` 的 `controller_args`），密码经 stdin 第一行 `password <8 位>` 传入；互斥与首行解析由 `reachly-controller` 的单测 `password_and_password_stdin_are_mutually_exclusive`、`auth_line_is_exactly_prefixed_and_eight_digits` 钉住。

**关于证据里的密码**：探针的临时数据目录（`%TEMP%\reachly-task13-*`）在跑完后被整目录删除；`.superpowers/` 里保留下来的探针日志/冒烟输出是**事后改写过的副本**——里面每个 8 位临时密码都被替换成 `REDACTED`，其余转录内容保持原样。所以「日志里没有明文密码」现在是**对保留副本成立的事实**，不是「原文件里本来就没有」。

**结论**：**证实**（密码不在任何 `Reachly.exe` 的命令行里）。

### 2.6 引擎崩溃恢复 →「出错了：…」+ 重试可用（**部分证实**）

**命令**（这一条**没有**真跑强杀；下面列出本该跑的命令与替代证据）：

```powershell
# 本该跑：对话期间用任务管理器结束 agent 引擎，然后读被控卡片状态行
Get-CimInstance Win32_Process | Where-Object { $_.CommandLine -like '*--engine agent*' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force }
```

**预期**：结束 agent 引擎进程后，被控卡片显示「出错了：<文案>」，`重试`（`开启被控`）可点。

**实际**：
- 卡片对「引擎非 0 退出」的处理由单测覆盖：`ui_state::tests::stopping_returns_to_idle_but_a_crash_reports_failure`、`failure_status_carries_each_code_sentence`（9 个错误码都得到「出错了：<文案>」）、`an_auto_paused_agent_is_restarted_even_after_a_failed_controller_exit`。
- 端到端只验证了「停掉 agent 引擎后外壳存活、卡片落到 `Idle`/`Failed`、`开启被控` 出现在界面上」：`task-13-fix-probe.log` 的 `PASS the card ends in Idle/Failed with the start button`、`PASS start brings the agent back`、`PASS the restarted agent reaches Waiting`；`task-13-probe.log` 的 `PASS shell survives the stop`、`PASS start button appears and is enabled after stop`。

**没有做到的**（如实写）：探针里没有用任务管理器（`Stop-Process -Force`）强杀引擎、再断言界面出现「出错了：…」这一句；探针脚本里的 `Kill()` 只出现在清理段。因此「崩溃」这条是**单测 + 相邻的端到端路径**，不是崩溃现场实测。

**结论**：**部分证实**。

### 2.7 并发规则三条（**部分证实**）

**命令**：`task-13-probe.ps1` 的「外壳自己发起连接」段（等待中点「连接」）与 `task-13-fix-probe.ps1`；另外三条规则的完整状态迁移由 `cargo test -p reachly-client` 里 `ui_state`/`shell` 的单测覆盖。

**预期**：①已连接时点「连接」被拒并显示红字；②仅等待时点「连接」→ 被控先停、出站结束自动恢复且密码更新；③先手动停被控再出站 → 结束后停在「未开启」，不擅自重开。

**实际**（逐条）：

1. **被控已连接时点「连接」→ 红字拒绝**：单测 `ui_state::tests::connecting_while_connected_is_refused_with_a_sentence`（返回 `UiError::AgentBusy`，文案「对方正在控制这台电脑，结束后才能发起连接」）、`a_refused_connect_leaves_the_model_untouched`、`shell::tests::control_plan_follows_the_agent_card_states`（`Connected` 时「连接」保持可点，所以这条文案可达）。探针**没有**在「对方正在控制」状态下点过「连接」（探针只在 `Waiting` 时检查了按钮可用）。
2. **仅等待时点「连接」→ 先停被控、结束后恢复且密码更新**：端到端证实。`task-13-probe.log` 的 `PASS connect button spawns the controller engine`、`PASS auto-paused agent is restarted after the failed connect`，以及恢复后的引擎报了新密码（`PASSWORD3` ≠ `PASSWORD2`，两个值在日志里都已 `REDACTED`）。这里的出站是**失败**的（密码错），但 `auto_paused` 的恢复路径照样走完了——这正是要验的「结束后恢复」。
3. **先手动「停止被控」再出站 → 结束后停在「未开启」**：单测 `ui_state::tests::outbound_end_restores_the_agent_only_if_it_was_paused`、`a_direct_session_after_a_crash_returns_to_idle_and_clears_the_failure`（`auto_paused=false` → `Paused→Idle`，不发 `SpawnAgent`）。探针的两次出站都是「等待中发起」，**没有**覆盖「先手动停被控再出站」这条。

**结论**：**部分证实**（第 2 条实测，第 1、3 条为单测，其中第 1 条缺「已连接时点连接」的界面实测）。

### 2.8 外壳被强杀 → 引擎自行退出；重新打开无双实例（**部分证实**）

**命令**（这条同样**没有**真跑强杀外壳）：

```powershell
# 本该跑：结束外壳进程后计时引擎退出
Stop-Process -Id <shell pid> -Force
# 实际用的替代：stdin 立即 EOF 的冒烟（等于外壳消失时引擎看到的 stdin 状态）
$null | & .\target\debug\reachly-agent.exe --events --url ws://127.0.0.1:18081/ws --password <pw>
```

**预期**：结束外壳进程后 ≤3 s 内 agent 引擎因 stdin EOF 自行退出；重开不出现两个实例在等待。

**实际**：
- **EOF 冒烟**（Task 5，真实 exe、真实信令服务）：`--events` 模式、stdin 为空文件（立即 EOF）→ 在期限内退出、退出码 0，stdout 有 `evt ready` + `evt waiting`，stderr 密码匹配 0（`smoke-events2-out.txt`、`smoke-events3-out.txt`）；对照：**不带** `--events` 的 CLI 同样 stdin 立即 EOF 却继续运行 4 s（`smoke-cli-out.txt`），证明看门狗只在被监督模式启用。
- **单测** `reachly-agent::app::tests::the_stop_watcher_reacts_to_stop_and_to_eof`：`stop` 与 EOF 都置同一个 shutdown 标志，走既有 `release_all` 收尾路径。
- **单实例**：Task 14 探针 `PASS second instance exits exit=0`、`SHELL_WINDOWS=1 REACHLY_PROCESSES=2`、`PASS still one shell window`（`task-14-probe.log`）。
- **正常退出无残留引擎**：`task-13-probe.log` 的 `PASS closing the shell leaves no engine child after <= 6 s`；`task-15-final-cycle.log` 卸载后 `AFTER PROCS=0`。

**没有做到的**：**外壳被强杀（TerminateProcess / 任务管理器结束进程）未直接复测**。探针里的 `$shell.Kill()` 只在清理段，没有在同一时刻观测引擎是否自行退出。依据是 Task 5 的 EOF 冒烟（真实 exe、独立进程、stdin 关闭即退出）与看门狗单测。题面里的「≤3 s」也没有秒表级证据——冒烟只证明「在期限内退出」，没有量具体秒数。

**结论**：**部分证实**。

### 2.9 卸载：快捷方式、Run 值、安装目录消失，用户数据保留并打印（**证实**）

**命令**：`dist\reachly-m6\卸载.cmd -Quiet`（安装并运行着程序，且预置了 `HKCU\...\Run` 值与桌面快捷方式，用以证明这两项会被清掉）。

**预期**：开始菜单/桌面快捷方式、`Uninstall` 注册表项、`Run` 值、安装目录全部消失；`%LOCALAPPDATA%\Reachly` 保留并打印路径。

**实际**（删除逐行输出，`task-15-final-uninstall.log`）：

```text
正在停止 Reachly...
已结束 2 个 Reachly 进程。
已删除：...\Start Menu\Programs\Reachly 远程协助.lnk
已删除：C:\Users\huage\Desktop\Reachly 远程协助.lnk
已删除卸载登记：HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\Reachly
已删除开机自启：HKCU:\Software\Microsoft\Windows\CurrentVersion\Run\Reachly
已删除：C:\Users\huage\AppData\Local\Programs\Reachly

Reachly 远程协助已卸载。
配置与身份数据保留在：C:\Users\huage\AppData\Local\Reachly
如确认不再使用，可删除该目录：rmdir /s /q "%LOCALAPPDATA%\Reachly"
```

删除后的复查行在**另一份日志** `task-15-final-cycle.log`（同一轮卸载之后立刻检查）：`AFTER PROCS=0 DEST=False DATA=True STARTLNK=False DESKTOPLNK=False KEY=False RUN=False` 与 `DATA_FILES=identity.key, logs\agent.log, logs\client.log`。未安装时重复卸载同样 `exit 0`、无错误输出（`task-15-uninstall-idempotent.log`）。

**结论**：**证实**。

### 2.10 隐私：断网可用、只见信令与 TURN、日志无明文密码（**部分证实**）

**命令**（Task 5 的 `--events` 冒烟 + 对 stderr 抓密码）：

```powershell
$null | & .\target\debug\reachly-agent.exe --events --url ws://127.0.0.1:18081/ws --password 12345678 2> fix-events-err.txt 1> fix-events-out.txt
Select-String -Path fix-events-err.txt -Pattern '12345678|one-time password'   # 期望 0 行
Select-String -Path fix-events-err.txt -Pattern 'password'                     # 看还剩什么
```

**预期**：引擎自己的 stderr 里没有任何密码值；stdout 只有 `evt` 行；CLI 模式（不带 `--events`）才保留人读的密码行。

**实际**：

```text
fix-events-err.txt : pattern(12345678|one-time password)=0  pattern(password)=1
fix-cli-err.txt    : pattern(12345678|one-time password)=0  pattern(password)=0   (0 字节)
task-13-agent.log  : pattern(12345678|one-time password)=0  pattern(password)=0
```

- **值匹配 0**：`--events` 模式下 stderr 里既没有密码值、也没有 `one-time password` 那行（`fix-events-err.txt`，对照 stdout `fix-events-out.txt` 只有 `evt ...`）。
- 那 **1 行 `password`** 是**harness 回显**，不是引擎输出：PowerShell 在 `NativeCommandError` 记录里把调用行原样抄进 stderr（`+ $null | & $exe --events --url ... --password 1234 ...`），值被 PowerShell 自己的格式化截断。判据是同一行的 `CategoryInfo`/`FullyQualifiedErrorId` 前缀——凡带这两样的都是 shell 回显。所以精确说法是「引擎输出里没有密码」，不是「文件里搜不到 password 这个词」。
- 外壳侧：只把 `evt` 行交给状态机、其余 stdout 行丢弃（`engine.rs`），引擎 stderr 转写进 `agent.log`/`controller.log`；`task-13-agent.log` 的值匹配同样为 0。
- 命令行无密码：见 §2.5。

**没有做到的**：
1. **联网位置**：正确说法是「外壳进程**不创建任何网络连接**」——它的 `Cargo.toml` 里没有 `reachly-signaling` / `reachly-transport`，联网只发生在两个引擎子进程里（引擎模式共用 `tokio`）。但 `reachly-client` 确实链接了 `tokio`，所以**不能**写成「外壳不持有任何网络依赖」。
2. **没有在 M6 客户端上做 `netstat -b` 抓包**（只对 M5 的 CLI 验收做过）。
3. **没有真的断网/禁网卡启动外壳**；「断网仍可用」是从「外壳不发任何请求」推出来的，不是实测。
4. **没有对 `%LOCALAPPDATA%\Reachly\logs\*` 做全量 `grep password`**；探针的日志目录已随临时目录删除。

**结论**：**部分证实**（「密码不进命令行」「`--events` 的引擎输出里没有密码值」实测；抓包、断网、全量日志 grep 未做）。

### 2.11 退出安全：确认框、无残留引擎、对方没有按住的键（**部分证实**）

**命令**（探针对有活动会话的外壳依次 `WM_CLOSE` → 点「否」→ 再 `WM_CLOSE` → 点「是」）：

```powershell
[Probe13]::PostMessage($hwnd, 0x0010, 0, 0)   # WM_CLOSE，弹出确认框
# 读 #32770 的文本，然后分别点「否」/「是」
Get-Process Reachly -ErrorAction SilentlyContinue   # 退出后确认无引擎残留
```

**预期**：弹中文确认框；「否」什么都不关；「是」走 `stop(5s)` 后退出且没有引擎子进程残留；对方机器上不留下被按住的键。

**实际**（`task-13-probe.log`）：

```text
PASS  closing with an active agent asks for confirmation
PASS  exit dialog uses the Chinese confirmation
PASS  No closes the confirmation
PASS  shell stays open after No
PASS  engine stays alive after No
PASS  second close asks again
PASS  Yes exits the shell within the 5 s stop + margin
PASS  closing the shell leaves no engine child after <= 6 s
```

确认框文案实测为「正在被控 / 正在控制另一台电脑，确定退出？」；`No` 不关任何东西，`Yes` 走 `stop(5s)` 后退出、5–6 s 内引擎进程消失（`task-14-probe.log` 的 `PASS engine children stop with the shell left=0` 亦然）。

**没有做到的**：「对方机器没有按住的键」**未直接验证**——它需要真实对端在自己的桌面上观察键盘/鼠标状态，本机没有第二台机器。依据是 M3 的收尾路径：agent 会话结束（含 shutdown）必走 `release_all`（`docs/m3-acceptance.md` 里「agent 收尾的 `release_all()`」那条，以及 `crates/reachly-controller/tests/input_wiring.rs::losing_focus_emits_exactly_one_release_all`），M6 没有改这条路径。强杀（而不是正常 stop）的那条路径现在至少会**明确提示**可能残留按键，见 §2.13。

**结论**：**部分证实**（确认框与「无残留引擎」成立；「对方机器没有按住的键」这半句未覆盖）。

### 2.12 外壳自己发起连接的成功会话（本机替身，**证实**，最终修复补充）

前一版验收漏了这一条：只在「密码输错」的场景里让外壳拉起过控端引擎（§2.4），从没让外壳自己**成功**连到一台目标、走完「隐藏 → 视频窗口 → 关闭 → 回来」。最终修复用 task-13 的替身模式补跑：

**命令**：`.superpowers/sdd/2026-12-05-reachly-m6-client/fix2-probe.ps1`，步骤与 task-13 一致：

```powershell
.\target\debug\reachly-signaling-server.exe                 # 127.0.0.1:8080
.\target\debug\Reachly.exe                                  # 外壳（临时 LOCALAPPDATA，config.ini 指向本机信令）
.\target\debug\reachly-agent.exe --url ws://127.0.0.1:8080/ws --identity <tmp>\target.key --password 11111111
# 在外壳里填替身 agent 的 ID + 固定密码 11111111，点「连接」
```

**实际**（`fix2-probe-outbound.log`，14 个断言全 PASS，`FAILURES=0`）：

```text
PASS  signaling server listens on 8080
PASS  main window appears
PASS  password copy enabled before the outbound session
PASS  the shell shows an 8 digit password
PASS  standalone target agent is registered  id=360104371
PASS  connect starts the controller engine  pid=23900
      CONTROLLER_CMDLINE="...\Reachly.exe" --engine controller --url ws://127.0.0.1:8080/ws
                        --target 360104371 --password-stdin --events
PASS  controller reaches media_ready (video window titled Reachly)  hwnd=3083352
PASS  the shell hides while the video window is up
PASS  closing the video window ends the controller engine
PASS  the shell returns after the session
PASS  the auto-paused agent restarts after the outbound session
PASS  password copy is enabled again
PASS  the restarted agent has a new password
```

- 视频窗口标题是 **Reachly**（控端引擎的默认标题已从 `Reachly Controller` 改成 `Reachly`）：截图 `fix2-outbound-video.png`。`PrintWindow` 抓不到 D3D11 swapchain 的像素（画面是白的），所以这条只证明窗口存在、媒体已就绪，与 task-13 的口径一致（当时也是拿 `hwnd` + `exited=False` 当证据）。
- 外壳回来后 2 秒内截图 `fix2-outbound-return.png`：页脚是 **「密码已更新」**（spec §9.6），被控卡片回到「等待对方连接」并显示**新密码**。
- 观察到的提示顺序：控端引擎先发 `evt ended` 时外壳写「会话已结束」，但同一批的 `Exited` 紧接着触发 `auto_paused` 重开并写「密码已更新」，**后一条覆盖前一条**——所以自动恢复的场景下页脚只留「密码已更新」；非自动恢复的独立会话才看到「会话已结束」。这是单行提示的既有取舍，记在这里以免复验时以为「会话已结束」丢了。

**没有做到的**：仍是**单机替身**——目标 agent 与外壳在同一台机器、信令在 `127.0.0.1`；跨公网/打洞/中继、真实输入注入、剪贴板内容都没有验（见 §5 第 1 条）。

**结论**：**证实**（限定为单机替身；跨公网版本仍未覆盖）。

### 2.13 配置文件读不了：不静默退出（**证实**，最终修复补充）

**命令**：同一份 `fix2-probe.ps1 -ConfigReset`：临时 `LOCALAPPDATA` 里放一份坏 `config.ini`（`signaling=http://nope`，已知键非法），然后启动外壳。

**预期**：弹中文对话框（标题 Reachly、正文说明已恢复默认设置、不出现 INI 键名）；点「确定」后外壳照常打开、用默认配置拉起被控引擎，页脚显示「配置文件已重置」。

**实际**（`fix2-probe-config.log`，10 个断言全 PASS，`FAILURES=0`）：

```text
PASS  config reset dialog appears  hwnd=3017912
PASS  dialog caption is Reachly  Reachly
PASS  dialog explains the reset
PASS  dialog shows no INI key name
PASS  the dialog closes on OK
PASS  the shell still opens after a broken config
PASS  the shell continues with default config and starts the agent
```

截图：`fix2-config-reset-dialog.png`（对话框原文「配置文件无法读取，已恢复默认设置。请在设置里重新填写服务器地址。」）与 `fix2-config-reset-notice.png`（页脚「配置文件已重置」、卡片「等待对方连接」）。

**结论**：**证实**（对话框与页脚两处都有，且外壳没有退出）。

---

## 3. 已修复的缺陷（验收时发现，最终修复提交处理）

`Model::on_controller_exit(code != 0)` 曾无条件把控端卡片置为 `Failed(Internal)`，覆盖先到的 `Failed(Auth/Offline/Signaling/...)`；被控卡片同样会把 `evt fatal` 的具体错误码换成 `internal`。后果：控端引擎因**鉴权失败**退出后，界面上看到的是「程序出了点问题…」而不是「密码不对…」。

- 修复（`fix(client): keep failure codes, warn on forced stops, redact secrets`）：两张卡片都**保留已经显示的 `Failed(code)`**；退出码 0 跟在 fatal 后面也保留具体失败（spec §6.3 的正常顺序是 fatal → 退出 1）。同一批 drain 里 `Exited` 先于 `Fatal` 到达时，解释这次退出的 `Fatal` 仍会被状态机接受（stdout 线程与等待线程竞争通道）。
- 单测：`ui_state::tests::controller_failure_uses_the_error_code_and_exit_status`（已改为钉住新行为）、`an_agent_fatal_survives_the_following_exit`、`a_controller_fatal_survives_a_zero_exit_code`、`shell::tests::a_late_fatal_still_explains_the_exit`。
- **仍缺**：端到端断言**红字内容**。§2.4 的探针没读红字；最终修复的探针跑的是成功会话（§2.12），没有重跑密码错误场景。文案与状态机由单测钉住，界面像素未实测。

---

## 4. 三条交付命令

运行环境：Windows PowerShell 5.1，`$env:PATH` 前置 `.cargo\bin` 与 `C:\msys64\mingw64\bin`，worktree `C:\wanghuazheng\reachly\.agents\worktrees\m6-client`，磁盘剩余约 32 GB。

```powershell
$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

### 4.1 `cargo fmt --all --check` → 通过

```text
$ cargo fmt --all --check
（无输出）
FMT_EXIT=0
```

### 4.2 `cargo clippy --workspace --all-targets -- -D warnings` → 通过

```text
$ cargo clippy --workspace --all-targets -- -D warnings
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 21.17s
CLIPPY_EXIT=0
```

（`-D warnings` 生效，没有任何 warning 行；`Finished` 之后没有告警汇总。）

### 4.3 `cargo test --workspace` → 通过

```text
$ cargo test --workspace
    Finished `test` profile [unoptimized + debuginfo] target(s) in 1m 01s
...
test result: ok. 86 passed; 0 failed; 1 ignored; ...     # reachly-agent lib
...
test result: ok. 67 passed; 0 failed; 0 ignored; ...     # reachly-client lib
test result: ok. 1 passed; 0 failed; ...                 # reachly-client main
test result: ok. 2 passed; 0 failed; ...                 # reachly-client tests/cli_contract.rs
...
TEST_EXIT=0
```

**按 crate 汇总**（本次运行的完整口径，含单元测试、集成测试与 doc-test）：

| crate | passed | failed | ignored |
|---|---:|---:|---:|
| reachly-agent | 129 | 0 | 1 |
| reachly-capture-bench | 13 | 0 | 0 |
| reachly-capture-win | 42 | 0 | 0 |
| reachly-client | 70 | 0 | 0 |
| reachly-controller | 118 | 0 | 3 |
| reachly-decode-win | 23 | 0 | 1 |
| reachly-encode-win | 26 | 0 | 2 |
| reachly-engine-events | 3 | 0 | 0 |
| reachly-input-win | 83 | 0 | 0 |
| reachly-protocol | 55 | 0 | 0 |
| reachly-session | 86 | 0 | 0 |
| reachly-signaling | 19 | 0 | 0 |
| reachly-signaling-server | 37 | 0 | 0 |
| reachly-transport | 62 | 0 | 0 |
| doc-tests（13 个 crate 合计） | 2 | 0 | 0 |
| **合计** | **768** | **0** | **7** |

- 7 个 `ignored` 分别是：真实 DPAPI 往返（`reachly-agent::identity::dpapi_round_trip`）、真实窗口/GPU 的三条（controller 的 pipeline、renderer、window）、真实 MFT 编码器两条（encode-win 的 forced-IDR 与 GPU 签名）、真实解码器一条（decode-win 的 `real_decode`）。它们都自带前置条件说明，不是被拿来掩盖失败（`cargo test --workspace` 仍然列出它们）。
- 本次**不是从零的冷构建**：`target/` 里已有前序任务的 debug 产物，所以 `test` profile 编译只用了 1m 01s；报告里不假装这是冷启动数字。真正冷启动的是 Task 14 的 release 构建（2m 29s，见 `task-14-build.log`）。
- **最终修复提交后复跑**（同一命令、同一 worktree，`fix2-workspace-test.log`）：`TEST_EXIT=0`，**76 个 suite / 778 passed / 0 failed / 7 ignored**。比上表多 10 条：`reachly-engine-events` +2（Debug 脱敏）、`reachly-client` +8（两张卡片的失败码保留、密码更新提示、手动停止后出站、迟到 Fatal、状态行宽度、配置回退，以及 `main` 的两条）。上表按 crate 的数字保持 Task 16 那次的口径，没有回填。
- 三条命令的输出原文：`task-16-fmt.log`、`task-16-clippy.log`、`task-16-test.log`（同目录）；最终修复后的三条命令输出在 `fix2-fmt.log` / `fix2-clippy.log` / `fix2-workspace-test.log`。上面代码块里的 `...` 是省略掉的其余 suite 行，没有改写任何数字。

---

## 5. 已知未覆盖项

以下都是**没有证据**的东西，不要当作业已完成：

1. **真实两台机器跨公网**：M6 客户端只有单机替身（本机信令 + CLI 控端）的会话证据；跨公网打洞、TURN 中继、双方防火墙/路由器差异全部未验。
2. **连续 8 小时**稳定性：一次会话只跑了秒级到分钟级；长时泄漏（内存、句柄、编码器重建）未测。
3. **SmartScreen**：产物是本地构建、没有 MOTW，蓝框无法在本机复现；也没有代码签名证书，README 只写了「更多信息 → 仍要运行」的解除步骤。
4. **跨公网打洞**：与第 1 条同因；M5 的中继/直连验收是两个 CLI bin 的事，不覆盖外壳。
5. **按住的键在强杀后的释放**：正常 `stop` 路径有 `release_all`；外壳被强杀时引擎靠 stdin EOF 走同一条收尾，但「按住某键 + 强杀 + 对端观察」这条从未实测。
6. **音频、无人值守**：非 M6 目标（M6 spec §1 非目标），未实现、未验。
7. **外壳被强杀**（与第 5 条相关但独立）：只做了 EOF 冒烟与单实例，没做「结束外壳进程 → 计时引擎退出」的实测。
8. **`netstat -b` 抓包 / 真断网启动**：M6 客户端上未做（见 §2.10）。
9. **运行期日志的全量 grep**：保留的转录副本已经改写过（密码值 → `REDACTED`），所以「保留副本里没有明文密码」是构造出来的事实；**没有**对真实运行时产生的 `%LOCALAPPDATA%\Reachly\logs\*` 做一次全量扫描（那些日志随临时目录删了，也没有在生产配置下复现一次）。
10. **引擎崩溃现场**：没有用任务管理器强杀引擎并截图「出错了：…」（见 §2.6）。
11. **设置对话框的故障注入**：保存失败、注册表写入失败、显示器枚举失败这些分支只有代码路径审查与纯模型单测，没有真的构造只读目录/坏权限/无显示器（`task-12-report.md` §5）。
12. **多显示器**：验收机只有一块虚拟显示器；换屏/编码器重建/IDR 在 M4 就记为未覆盖，M6 没有改变这一点。
13. **外壳自己发起连接的成功会话**：前一版验收没有覆盖（只验过「密码输错」的失败路径）；最终修复用本机替身补跑，**成功路径已覆盖**（外壳点连接 → 控端引擎连上替身 agent → 媒体就绪 → 外壳隐藏 → 视频窗口 → 关窗 → 外壳回来 → `auto_paused` 重开且密码更新），证据见 §2.12。**仍未覆盖**的是它的**跨公网**版本（与第 1 条同因）、真实输入/剪贴板内容，以及「页脚同时看到『会话已结束』与『密码已更新』」——单行提示只有后一条能停留，原因见 §2.12。

---

## 6. 复现指引

- 探针脚本（未提交，在 `.superpowers/sdd/2026-12-05-reachly-m6-client/`）：`task-13-probe.ps1`、`task-13-startup-probe.ps1`、`task-13-fix-probe.ps1`、`task-14-probe.ps1`。
- 打包/安装/卸载：`scripts/package.ps1`、`installer/安装.cmd`、`installer/卸载.cmd`。
- 本文件 §2 的每一条都能在上表日志里找到原文；如果日志与本文件冲突，以日志为准。
