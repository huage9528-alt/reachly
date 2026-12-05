# M6 验收记录：可分发客户端

- 日期：2026-12-05
- 范围：M6 spec（`docs/superpowers/specs/2026-12-05-reachly-client-design.md`）§12.2 的 11 条手工验收 + §12.3 的三条交付命令
- 结论先说：**11 条里 4 条完全证实（1、2、5、9），7 条部分证实（3、4、6、7、8、10、11），没有一条完全没碰**。部分证实的都写清了「做到哪一步、哪一步没做」；未覆盖项集中在 §5。
- 证据都落在 `.superpowers/sdd/2026-12-05-reachly-m6-client/`（`task-NN-*.log` / `*.ps1`），本文件只摘录关键行。

---

## 1. 环境

| 项 | 值 |
|---|---|
| 日期 | 2026-12-05（打包/安装/探针：Task 13/14/15；三条交付命令于 20:23 起复跑） |
| 机器 | 单台开发机：Intel Core i5-14400F，31.8 GB RAM，显示适配器 `GameViewer Virtual Display Adapter`（**没有第二台机器**） |
| Windows | Microsoft Windows 11 专业版，10.0.26300，Build 26300；**没有 `pwsh`（7）**，`pwsh` 解析到 Windows PowerShell 5.1 |
| 构建命令 | `$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"; powershell -NoProfile -File scripts/package.ps1 -Version 0.1.0`（内部只跑 `cargo build --release -p reachly-client`） |
| 产物 | `Reachly.exe` **25,900,762 字节（24.70 MiB）**，`FileVersion`/`ProductVersion` = `0.1.0.0`，`CompanyName` = `Reachly`，PE `Subsystem=2`（Windows GUI），SHA256 `091D696DFA05899E2F8B16AA2629544383DBB302D4F6E0D63EFEFBBA17D75086` |
| 安装包 | `dist/reachly-m6.zip` 8,850,967 字节（8.44 MiB），7 个条目；解压即用，无需管理员 |
| 安装位置 | `%LOCALAPPDATA%\Programs\Reachly`（per-user）；用户数据在 `%LOCALAPPDATA%\Reachly` |

> exe 比 spec §10.1 估的 40–45 MB 小，是因为那个估算来自 debug 构建（37.8 MB）；release 无调试信息本来就小，资源只增加 364 KB（`task-14-report.md` §2.3）。

---

## 2. 逐条验收

| # | 验收项 | 结论 | 一句话证据 |
|---|---|---|---|
| 1 | 干净安装 → 开始菜单 → 双击 → 中文界面、无黑窗口 | **证实** | `INSTALL_EXIT=0 FILES=5 STARTLNK=True`；启动后只有一个外壳窗口 + 一个 `--engine agent` 子进程 |
| 2 | 重启 ID 不变、密码变化；停止再开启 ID 不变、密码变化 | **证实** | `first=546618032 second=546618032`；`PASSWORD1/2/3` 三次互不相同 |
| 3 | 两台机器连通 | **部分证实** | 只做了单机替身：外壳 + 本机信令 + CLI 控端，真实会话 `sess-1` 建成；**跨公网未复测** |
| 4 | 密码错误 → 界面「密码不对…」，被控端继续等待 | **部分证实** | 引擎侧与文案单测都有；外壳上这句会被 `internal` 覆盖（见 §3） |
| 5 | 命令行无密码；`--password-stdin` | **证实** | `AGENT_CMDLINE` 里没有密码，控端引擎只有 `--password-stdin` |
| 6 | 引擎崩溃恢复 →「出错了：…」+ 重试可用 | **部分证实** | 9 个错误码文案由单测钉住；**没有用任务管理器强杀引擎再确认界面** |
| 7 | 并发规则三条 | **部分证实** | 第 2 条端到端证实；第 1、3 条以单测为主 |
| 8 | 外壳被强杀 → 引擎 ≤3 s 自行退出；无第二实例 | **部分证实** | EOF 冒烟 + 单实例探针证实；**强杀外壳未直接复测** |
| 9 | 卸载：快捷方式/Run/安装目录消失，用户数据保留并打印 | **证实** | `task-15-final-uninstall.log` 逐行删除记录 + 删除后复查全 False |
| 10 | 隐私：断网可用、netstat 只见信令/TURN、日志无明文密码 | **部分证实** | `--events` 模式 stderr 密码匹配 0；**未抓包、未真的断网、未全量 grep 日志目录** |
| 11 | 退出安全：确认框、无残留引擎、「对方没有按住的键」 | **部分证实** | 确认框与无残留引擎证实；按住的键**未直接验证**（需要真实对端） |

### 2.1 干净安装 → 开始菜单 → 双击 → 中文界面、无黑窗口（**证实**）

命令（`task-15-final-cycle.log`）：

```powershell
# 前置：DEST / DATA / 快捷方式 / 注册表项 / Reachly 进程 全部为 False/0（干净安装位）
Start-Process "dist\reachly-m6\安装.cmd" -ArgumentList "-DesktopShortcut","-Quiet" -Wait
Start-Process "$env:LOCALAPPDATA\Programs\Reachly\Reachly.exe" -WorkingDirectory "$env:LOCALAPPDATA\Programs\Reachly"
```

预期：安装成功、开始菜单出现图标、双击后是中文界面且没有控制台窗口。
实际输出摘要：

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

结论：**证实**。限定条件：所谓「干净」是**安装位**干净（安装目录/用户数据/快捷方式/注册表项全不存在），不是全新 Windows 镜像；同一台机器上做过 Task 11/13/14 的编译与探针。
另外 `INSTALL_DID_NOT_CREATE_DATA=False` 只出现在最终这一轮：该轮的「启动」步骤在安装之后跑过，程序自己创建了 `%LOCALAPPDATA%\Reachly`；单独验证安装器时该值是 `True`（`task-15-report.md` §3.3）。

### 2.2 重启 ID 不变、密码变化；停止再开启 ID 不变、密码变化（**证实**）

命令：`task-13-startup-probe.ps1`（读窗口文本取 9 位 ID，关窗再启动），`task-13-probe.ps1`（点「停止被控」再「开启被控」，从剪贴板取密码）。

预期：ID 两次相同；每次被控引擎重启都换新密码。
实际输出摘要：

```text
PASS  first launch shows a 9-digit ID  id=546618032
PASS  device ID survives a restart  first=546618032 second=546618032
PASS  copy password puts 8 digits on the clipboard
DEVICE_ID='215712570' PASSWORD1='########'        # 8 位；值不抄进文档
PASS  stop button stops the agent engine (<= 7 s)
PASSWORD2='########'                              # ≠ PASSWORD1
PASS  restart issues a new password
PASS  auto-paused agent is restarted after the failed connect
PASSWORD3='########'                              # ≠ PASSWORD1、PASSWORD2
```

三次密码两两不同，ID 全程不变。**密码值故意不写在这里**——它们随引擎退出已失效，但「临时密码不进文档/仓库」这条规矩不因失效而放宽；探针日志在临时目录里，已随清理删除。

结论：**证实**。

### 2.3 两台机器连通（**部分证实**）

只做了**单机替身**：外壳（被控）+ 本机信令服务（`reachly-signaling-server.exe`，`127.0.0.1:8080`）+ CLI 控端（保留的 `reachly-controller.exe`）。

命令：

```powershell
.\target\debug\reachly-signaling-server.exe            # 127.0.0.1:8080
.\target\debug\Reachly.exe                             # 外壳，config.ini 指向 ws://127.0.0.1:8080/ws
.\target\debug\reachly-controller.exe --url ws://127.0.0.1:8080/ws --target <外壳 ID> --password <外壳密码>
```

实际输出摘要：

```text
PASS  controller CLI reaches media_ready (video window)  hwnd=4591066 exited=False
AGENT_LOG_TAIL=... INFO agent encoder ready ... encoder="AMDh264Encoder" backend="hardware"; 
               INFO clipboard sync started session_id=sess-1; INFO input bridge started session_id=sess-1
PASS  agent log mentions the controller session  len=2742
PASS  controller CLI exits after closing its window
PASS  agent survives the controller leaving
```

即：**真实的 WebRTC 会话 `sess-1` 建立成功**，画面编码器起来（AMD 硬编）、输入桥与剪贴板同步启动，控端窗口拿到视频轨后关闭、被控端不崩。
未做到的：**真实两台机器跨公网未复测**。M5 的跨公网验收（`docs/m5-acceptance.md`）覆盖的是两个 CLI bin；M6 的外壳只在本机信令下验证过，跨公网打洞与 TURN 中继对 M6 客户端同样**未验**。

结论：**部分证实**。

### 2.4 密码错误 → 界面「密码不对…」，被控端继续等待（**部分证实**）

命令：外壳里填「另一台起好的独立 agent」的 ID + **错误**密码 → 点「连接」。

预期：红字行显示 `auth` 文案「密码不对。请向对方确认本次开启后显示的那 8 位数字。」，且不提「锁定」；被控端仍在等待、可继续被连。

实际输出摘要：

```text
PASS  standalone target agent is registered  id=709580497
PASS  controller engine hits the wrong-password error
CONTROLLER_ENGINE_LOG=... controller connected to signaling target=709580497
   | Reachly: connect/negotiate failed: the agent rejected authentication: password does not match
PASS  shell survives the failed connect
PASS  auto-paused agent is restarted after the failed connect
```

被控端确实继续服务（外壳出站失败后自动恢复的被控引擎随即产生了新密码，见 §2.2 的 `PASSWORD3`），说明**没有锁定**。
文案本身由单测钉死：`ui_state::tests::every_error_code_has_chinese_copy`（9 个错误码全覆盖）、`ui_state::tests::the_auth_copy_does_not_promise_a_lockout`（整句相等，且断言不含「锁定」）。

**没能证实的那一半**：这句红字在界面上留不住。`Model::on_controller_exit(非 0)` 会把控端卡片固定置为 `Failed(Internal)`（`crates/reachly-client/src/ui_state.rs`），而本地鉴权失败后引擎约 100 ms 就退出，所以外壳上多半只看到「程序出了点问题，日志在 …」。文案可达、但被覆盖——这是本里程碑唯一一处「文案对、显示错」的缺陷，见 §3。

结论：**部分证实**。

### 2.5 命令行无密码；`--password-stdin`（**证实**）

命令（探针用同一条 `Get-CimInstance Win32_Process` 取命令行）：

```powershell
Get-CimInstance Win32_Process | Where-Object Name -eq 'Reachly.exe' | Select-Object -ExpandProperty CommandLine
```

实际输出摘要：

```text
AGENT_CMDLINE="...\Reachly.exe" --engine agent --url ws://127.0.0.1:8080/ws --fps 30 --bitrate 3000000
  --max-bitrate 3000000 --display 0 --identity ...\Reachly\identity.key --events
PASS  agent argv has --events
PASS  agent argv has --identity
PASS  agent argv has no password
```

控端引擎的 argv 只有 `--password-stdin`（`crates/reachly-client/src/config.rs` 的 `controller_args`），密码经 stdin 第一行 `password <8 位>` 传入；互斥与首行解析由 `reachly-controller` 的单测 `password_and_password_stdin_are_mutually_exclusive`、`auth_line_is_exactly_prefixed_and_eight_digits` 钉住。

结论：**证实**（密码不在任何 `Reachly.exe` 的命令行里）。

### 2.6 引擎崩溃恢复 →「出错了：…」+ 重试可用（**部分证实**）

预期：结束 agent 引擎进程后，被控卡片显示「出错了：<文案>」，`重试`（`开启被控`）可点。

实际做到的：
- 卡片对「引擎非 0 退出」的处理由单测覆盖：`ui_state::tests::stopping_returns_to_idle_but_a_crash_reports_failure`、`failure_status_carries_each_code_sentence`（9 个错误码都得到「出错了：<文案>」）、`an_auto_paused_agent_is_restarted_even_after_a_failed_controller_exit`。
- 端到端只验证了「停掉 agent 引擎后外壳存活、卡片落到 `Idle`/`Failed`、`开启被控` 出现在界面上」：`task-13-fix-probe.log` 的 `PASS the card ends in Idle/Failed with the start button`、`PASS start brings the agent back`、`PASS the restarted agent reaches Waiting`；`task-13-probe.log` 的 `PASS shell survives the stop`、`PASS start button appears and is enabled after stop`。

**没有做到的**：探针里没有用任务管理器（`Stop-Process -Force`）强杀引擎、再断言界面出现「出错了：…」这一句；探针脚本里的 `Kill()` 只出现在清理段。因此「崩溃」这条是**单测 + 相邻的端到端路径**，不是崩溃现场实测。

结论：**部分证实**。

### 2.7 并发规则三条（**部分证实**）

规则与证据逐条：

1. **被控已连接时点「连接」→ 红字拒绝**：单测 `ui_state::tests::connecting_while_connected_is_refused_with_a_sentence`（返回 `UiError::AgentBusy`，文案「对方正在控制这台电脑，结束后才能发起连接」）、`a_refused_connect_leaves_the_model_untouched`、`shell::tests::control_plan_follows_the_agent_card_states`（`Connected` 时「连接」保持可点，所以这条文案可达）。探针**没有**在「对方正在控制」状态下点过「连接」（探针只在 `Waiting` 时检查了按钮可用）。
2. **仅等待时点「连接」→ 先停被控、结束后恢复且密码更新**：端到端证实。`task-13-probe.log` 的 `PASS connect button spawns the controller engine`、`PASS auto-paused agent is restarted after the failed connect`、`PASSWORD3` 与 `PASSWORD2` 不同（值同样不抄）。
3. **先手动「停止被控」再出站 → 结束后停在「未开启」**：单测 `ui_state::tests::outbound_end_restores_the_agent_only_if_it_was_paused`、`a_direct_session_after_a_crash_returns_to_idle_and_clears_the_failure`（`auto_paused=false` → `Paused→Idle`，不发 `SpawnAgent`）。探针的两次出站都是「等待中发起」，**没有**覆盖「先手动停被控再出站」这条。

结论：**部分证实**（第 2 条实测，第 1、3 条为单测，其中第 1 条缺「已连接时点连接」的界面实测）。

### 2.8 外壳被强杀 → 引擎自行退出；重新打开无双实例（**部分证实**）

预期：结束外壳进程后 ≤3 s 内 agent 引擎因 stdin EOF 自行退出；重开不出现两个实例在等待。

实际做到的：
- **EOF 冒烟**（Task 5，真实 exe、真实信令服务）：`--events` 模式、stdin 为空文件（立即 EOF）→ 在期限内退出、退出码 0，stdout 有 `evt ready` + `evt waiting`，stderr 密码匹配 0（`smoke-events2-out.txt`、`smoke-events3-out.txt`）；对照：**不带** `--events` 的 CLI 同样 stdin 立即 EOF 却继续运行 4 s（`smoke-cli-out.txt`），证明看门狗只在被监督模式启用。
- **单测** `reachly-agent::app::tests::the_stop_watcher_reacts_to_stop_and_to_eof`：`stop` 与 EOF 都置同一个 shutdown 标志，走既有 `release_all` 收尾路径。
- **单实例**：Task 14 探针 `PASS second instance exits exit=0`、`SHELL_WINDOWS=1 REACHLY_PROCESSES=2`、`PASS still one shell window`（`task-14-probe.log`）。
- **正常退出无残留引擎**：`task-13-probe.log` 的 `PASS closing the shell leaves no engine child after <= 6 s`；`task-15-final-cycle.log` 卸载后 `AFTER PROCS=0`。

**没有做到的**：**外壳被强杀（TerminateProcess / 任务管理器结束进程）未直接复测**。探针里的 `$shell.Kill()` 只在清理段，没有在同一时刻观测引擎是否自行退出。依据是 Task 5 的 EOF 冒烟（真实 exe、独立进程、stdin 关闭即退出）与看门狗单测。

结论：**部分证实**。

### 2.9 卸载：快捷方式、Run 值、安装目录消失，用户数据保留并打印（**证实**）

命令：`dist\reachly-m6\卸载.cmd -Quiet`（运行中安装、且预置了 `HKCU\...\Run` 值与桌面快捷方式，用以证明这两项会被清掉）。

实际输出摘要（`task-15-final-uninstall.log`）：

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

删除后复查（同一日志）：`AFTER PROCS=0 DEST=False DATA=True STARTLNK=False DESKTOPLNK=False KEY=False RUN=False`，保留的文件是 `identity.key`、`logs\agent.log`、`logs\client.log`。未安装时重复卸载同样 `exit 0`、无错误输出（`task-15-uninstall-idempotent.log`）。

结论：**证实**。

### 2.10 隐私：断网可用、只见信令与 TURN、日志无明文密码（**部分证实**）

- `--events` 模式下引擎不打印密码：Task 5 的 live 检查 `stderr` 里 password 匹配 **0**，stdout 只有 `evt ready ... password=...`（`fix-events-err.txt` / `fix-events-out.txt`）；外壳只把 `evt` 行交给状态机、其余 stdout 行丢弃（`engine.rs`），引擎 stderr → `agent.log` / `controller.log`。
- 命令行无密码：见 §2.5。
- 外发流量：外壳进程不持有任何网络依赖（`Cargo.toml` 只有引擎/身份/渲染相关 crate），联网只发生在两个引擎里，沿用 M5 已验收的信令 + STUN/TURN 路径（`docs/m5-acceptance.md` 的 `netstat`/中继验收）。

**没有做到的**：没有在 M6 客户端上做 `netstat -b` 抓包（只对 M5 的 CLI 验收做过），**没有真的拔网线/禁网卡启动外壳**，也**没有对 `%LOCALAPPDATA%\Reachly\logs\*` 做一次全量 `grep password`**（只对 `--events` 模式的 stderr 做了；探针的日志目录已随临时目录删除）。

结论：**部分证实**（密码不进命令行、不进 `--events` 日志这两条实测；抓包/断网/全量日志 grep 未做）。

### 2.11 退出安全：确认框、无残留引擎、对方没有按住的键（**部分证实**）

实际输出摘要（`task-13-probe.log`）：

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

**没有做到的**：「对方机器没有按住的键」**未直接验证**——它需要真实对端在自己的桌面上观察键盘/鼠标状态，本机没有第二台机器。依据是 M3 的收尾路径：agent 会话结束（含 shutdown）必走 `release_all`（`docs/m3-acceptance.md` 里「agent 收尾的 `release_all()`」那条，以及 `crates/reachly-controller/tests/input_wiring.rs::losing_focus_emits_exactly_one_release_all`），M6 没有改这条路径。

结论：**部分证实**（半句未覆盖）。

---

## 3. 已知缺陷（验收中发现的，不在本文档隐瞒）

`Model::on_controller_exit(code != 0)` 无条件把控端卡片置为 `Failed(Internal)`（`crates/reachly-client/src/ui_state.rs`），会覆盖先到的 `Failed(Auth/Offline/Signaling/...)`。后果：控端引擎因**鉴权失败**退出后，界面上看到的是「程序出了点问题，日志在 %LOCALAPPDATA%\Reachly\logs」而不是「密码不对…」。

- 影响面：只影响**显示**，不影响行为（会话确实失败、被控端确实继续等待、`auto_paused` 恢复也正常）。
- 为什么没在本里程碑修：Task 16 只写文档；修它要么在 `ui_state` 里保留已有 `Failed(code)`，要么给 `Model` 加一个字段记录「已报过 fatal」，两者都要改状态机并补测试，属于代码改动。
- 建议：M6 之后的第一个修复项，配一条「auth 失败后界面文案仍是 auth」的端到端探针。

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
- 三条命令的输出原文：`task-16-fmt.log`、`task-16-clippy.log`、`task-16-test.log`（同目录）；上面代码块里的 `...` 是省略掉的其余 suite 行，没有改写任何数字。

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
9. **全量日志 grep**：只对 `--events` 模式的 stderr 做了密码匹配，没有对落盘的 `logs\*` 做一次全量扫描。
10. **引擎崩溃现场**：没有用任务管理器强杀引擎并截图「出错了：…」（见 §2.6）。
11. **设置对话框的故障注入**：保存失败、注册表写入失败、显示器枚举失败这些分支只有代码路径审查与纯模型单测，没有真的构造只读目录/坏权限/无显示器（`task-12-report.md` §5）。
12. **多显示器**：验收机只有一块虚拟显示器；换屏/编码器重建/IDR 在 M4 就记为未覆盖，M6 没有改变这一点。

---

## 6. 复现指引

- 探针脚本（未提交，在 `.superpowers/sdd/2026-12-05-reachly-m6-client/`）：`task-13-probe.ps1`、`task-13-startup-probe.ps1`、`task-13-fix-probe.ps1`、`task-14-probe.ps1`。
- 打包/安装/卸载：`scripts/package.ps1`、`installer/安装.cmd`、`installer/卸载.cmd`。
- 本文件 §2 的每一条都能在上表日志里找到原文；如果日志与本文件冲突，以日志为准。
