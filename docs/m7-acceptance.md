# M7 验收记录：关屏、自启、固定密码与控端悬浮条

- 日期：2026-12-05
- 设计文档：`docs/superpowers/specs/2026-12-05-reachly-m7-comfort-design.md`
- 计划：`docs/superpowers/plans/2026-12-05-reachly-m7-comfort.md`
- 范围：M7 的四项能力；不改线协议、不新增 crate、不引入虚拟显示器驱动。

---

## 1. 环境

| 项 | 值 |
|---|---|
| 机器 | Gigabyte B760M GAMING X（桌面机），AMD Radeon RX 6750 GRE 10GB |
| Windows | Microsoft Windows 11 专业版，10.0.26300（Build 26300） |
| 显示器 | 单显示器 `\\.\DISPLAY1`，1920×1080，无虚拟显示器 |
| 工具链 | `x86_64-pc-windows-gnu`，MinGW 在 `C:\msys64\mingw64\bin`，**无** MSVC/WDK |
| 构建 | `cargo build -p reachly-client -p reachly-controller`（debug，用于 UI 探针） |
| 安装包 | `dist/reachly-m7.zip`，8,881,873 字节（8.47 MiB）；包内 `Reachly.exe` 25,989,851 字节（24.79 MiB）；`docs/m7-evidence/m7-package.log` |
| 证据目录 | `docs/m7-evidence/` |

> 本机没有第二台机器，也没有虚拟显示器；所有「两台机器」类验收都未覆盖，见 §4。

---

## 2. 三条交付命令（全绿）

| 命令 | 退出码 | 日志 |
|---|---|---|
| `cargo fmt --all --check` | 0 | `docs/m7-evidence/m7-fmt.log` |
| `cargo clippy --workspace --all-targets -- -D warnings` | 0 | `docs/m7-evidence/m7-clippy.log` |
| `cargo test --workspace` | 0 | `docs/m7-evidence/m7-test.log` |

`cargo test --workspace` 汇总：**76 个测试二进制、829 passed、0 failed、8 ignored**。8 个
ignored 全是需要真实桌面/GPU/DPAPI 用户配置的用例；其中固定密码的 DPAPI 往返单独跑过并通过：

```text
cargo test -p reachly-agent dpapi_password_round_trip -- --ignored
→ 1 passed; 0 failed
```

`cargo fmt` / `cargo clippy` / `cargo test` 的最后一次运行是在 `IsWindowVisible` 修复之后。

### 2.1 新增单测覆盖

| 对象 | 用例（`docs/m7-test.log`） |
|---|---|
| `reachly-capture-win::power` | `off_maps_to_two_and_on_maps_to_minus_one`、错误文案 |
| `reachly-client::screen` | 激活/输入后重关/1 秒兜底/去激活/热键失败不关屏/电源失败降级/blocked 重置/Drop 恢复（9 个） |
| `reachly-client::startup` | `sync_enables_and_disables_idempotently` |
| `reachly-client::config` | 新键默认/往返/非法值带键名/`--fixed-password` argv 顺序 |
| `reachly-client::settings` | 关屏/固定密码表单校验、8 位校验、当前密码回填 |
| `reachly-client::ui_state` | `the_password_labels_follow_the_engine_setting` |
| `reachly-agent::password` | 8 位校验、MemoryStore 往返/删除、非法保存、损坏魔数、Debug 脱敏、缺失文件 |
| `reachly-agent` CLI | `--fixed-password` 解析、与 `--password` 互斥、固定密码时 `rejection_delay=2s` |
| `reachly-session` | `the_default_rejection_delay_is_zero`、`the_rejection_delay_really_waits`（paused tokio time） |
| `reachly-controller::window` | `fullscreen_rect`、`suppresses_pointer`、`suppress_pointer_events`（指针事件丢弃、键盘保留） |
| `reachly-controller::overlay` | 居中/全屏文案更宽/DPI 缩放/窄客户区不溢出 |

---

## 3. 手工验收

### 3.1 主界面与设置窗口（**证实**，截图）

命令：启动 `target/debug/Reachly.exe`，用 `WM_COMMAND(1006)` 打开设置，`PrintWindow` 截图。

- `docs/m7-evidence/m7-main-window.png`（846×970）：页脚多出「登录 Windows 时自动启动」复选框；
  卡片 1 仍是「临时密码 本次开启有效，停止即失效」。
- `docs/m7-evidence/m7-settings-window.png`（636×790）：设置从 5 项变 7 项，新增
  「被控时关闭屏幕」「使用固定密码」+ 8 位输入框 + 「生成一个」+ 说明行；固定密码关闭时
  输入框与生成按钮为禁用状态；保存/取消/打开日志目录仍在底部。

本轮测试机器的 `config.ini` 是 M6 写的旧格式（只有 `[connection]` / `[stream]` / `[app]`，
且 `autostart=true`）；新外壳按「未知/缺失键取默认」解析，`screen_off` 与 `fixed_password`
都是 `false`。这同时验证了旧配置可读。

### 3.2 悬浮条与全屏（**证实**，脚本 + 截图）

命令：`docs/m7-evidence/overlay-probe.ps1`（本机回环：信令服务 + agent + controller）。

```text
agent id = 175382265
overlay capture = True
windowed rect  = 190,190,1492,966
fullscreen     = 0,0,1920,1080
restored       = 190,190,1492,966
PASS: overlay toggles fullscreen and restores the exact window rect
```

- 截图：`docs/m7-evidence/m7-overlay.png`（文案「全屏」，深色圆角按钮 + 四角图标）、
  `docs/m7-evidence/m7-overlay-fullscreen.png`（文案「退出全屏」）。
- 全屏矩形等于主显示器矩形；退出后恢复**精确**的原窗口矩形，不是「大致位置」。
- 测试过程发现并修复了一个真实缺陷：controller 以隐藏方式启动时，owned 悬浮条仍会显示在桌面上。
  `Window::update_overlay` 现在先看 `IsWindowVisible(owner)`；隐藏/最小化的视频窗口不会留下
  悬空的按钮。修复后重跑上述探针通过。
- 指针在按钮上时不转发指针事件由 `suppress_pointer_events` / `suppresses_pointer` 单测覆盖；
  **未用真实远端**验证「按钮上点击不落到远端」，因为本机没有第二台机器。

### 3.3 关屏（**部分证实**）

- 原始探针：`docs/m7-evidence/screen-off-probe.ps1`。显示器进入睡眠的 6 秒内，WGC 仍输出
  **160 帧**、帧尺寸不变（1920×1080），说明「显示器睡眠」不会截断采集。
- 外壳的关屏状态机由 `client::screen` 的 9 个单测覆盖（输入后重关、1 秒兜底、热键失败不关屏、
  电源失败降级、Drop 恢复）。
- **未覆盖**：完整「外壳 + 控端会话」链路（屏幕实际熄灭 → 远端输入点亮 → 50 ms tick 再关 →
  `Ctrl+Alt+Shift+F12` 停止并恢复）。这些需要一台真实控端，且会让人在屏幕前无法观察；
  本轮只验证了底层 `SC_MONITORPOWER` 不截断 WGC 与上层状态机。显示器是否真的熄灭也依赖
  显示器/驱动对 `SC_MONITORPOWER` 的响应，本机没有在屏幕前做双盲确认。

### 3.4 固定密码（**部分证实**）

- DPAPI 文件往返：`cargo test -p reachly-agent dpapi_password_round_trip -- --ignored` 通过
  （保存 → 读取 → 删除，魔数 `RCHLPW1\0`）。
- 表单与 CLI：8 位校验、缺失/损坏文件报错、`--fixed-password` 与 `--password` 互斥、
  固定密码时 2 秒拒绝冷却，均有单测。
- 设置窗口截图显示三个新控件；固定密码关闭时输入框/生成按钮禁用。
- **未覆盖**：用固定密码文件启动真实 agent → 控端连接 → 重启后密码不变 → 关闭固定密码后
  回到临时密码的端到端链路。本机没有第二台机器；该链路依赖的每个环节都有单测或
  DPAPI 测试，但没有一次完整会话。

### 3.5 开机自启（**部分证实**）

- `startup::sync` 单测覆盖「true 写、true 再写、false 删」的幂等序列。
- 启动对账在真实进程里被触发过：旧 `config.ini` 的 `autostart=true` + 无 `Run` 值，
  新外壳启动时按 `current_exe()` 写入了 `Run` 值。由于探针用的是
  `target\debug\Reachly.exe`，`Run` 一度指向 debug 路径；验收后已改回安装路径
  `%LOCALAPPDATA%\Programs\Reachly\Reachly.exe`。这证明「配置为真 → 启动补写」生效，
  也说明外壳启动时确实会以当前 exe 为准修正路径。
- 主界面/设置截图里的复选框与实际 `Run` 值一致。
- **未覆盖**：安装 M7 包后重启 Windows 的实际自启（当前安装的是 M6 包，见 §4）。

---

## 4. 未覆盖与已知边界

1. **安装包已生成，但当前系统里装的仍是 M6**：`dist/reachly-m7.zip` 是本轮 release 构建的
   可分发包（`scripts/package.ps1` 的输出改成了 `reachly-m7`）。要让最终用户用上 M7，需要
   运行包里的 `安装.cmd`（覆盖 `%LOCALAPPDATA%\Programs\Reachly`，保留配置/身份/Run 值）。
   本轮**没有**执行安装，避免在没有确认的情况下替换用户正在用的程序。
2. **虚拟显示器**：本轮明确不做；关屏是显示器睡眠，不是真正的隐私黑屏。没有驱动，
   也没有「显示器完全断电同时继续采集」的保证。
3. **真实第二台机器**：固定密码端到端、远端输入点亮显示器后重关、逃生热键、按钮上点击
   不落到远端，都需要第二台机器才能完整验收。
4. **显示器响应差异**：少数显示器/驱动会忽略 `SC_MONITORPOWER`，或对反复关闭有延迟；
   本机是 AMD RX 6750 GRE + 一台 1080p 显示器，结论不外推到所有硬件。
5. **固定密码强度**：8 位数字 + 2 秒拒绝冷却；不做锁定、不做按来源计数。设置里已写
   「固定密码更省事，但安全性低于临时密码」。
6. **悬浮条的输入抑制**：单测覆盖几何判定与事件过滤；没有真实远端回环验证「点击按钮
   不会同时点到远端」。若后续有第二台机器，应补这一条。

---

## 5. 复现

```powershell
$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# UI 截图（主界面 + 设置）：
#   启动 target\debug\Reachly.exe，再按 docs/m7-evidence 里记录的方式用 WM_COMMAND(1006)
#   打开设置，PrintWindow 截图。

# 悬浮条/全屏（本机回环，约 20 秒）：
pwsh -NoProfile -File docs\m7-evidence\overlay-probe.ps1

# 关屏 + WGC（会让显示器睡眠约 7 秒）：
pwsh -NoProfile -File docs\m7-evidence\screen-off-probe.ps1
```

---

## 6. 结论

**M7 的四项代码已落地，三条交付命令全绿。** 主界面/设置、悬浮条/全屏有真实窗口证据；
关屏的底层采集连续性与状态机、固定密码的存储与 CLI、自启的对账各有单测/DPAPI 实测。
完整「两台机器 + 固定密码 + 关屏 + 热键」的端到端验收与 M7 安装包**未在本轮覆盖**，
见 §4。
