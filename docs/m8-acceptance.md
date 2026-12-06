# M8a 验收记录：低延迟与可观测性

日期：2026-12-05 · 分支 `m8-latency` · 设计
[`2026-12-05-reachly-m8-latency-hotkeys-design.md`](superpowers/specs/2026-12-05-reachly-m8-latency-hotkeys-design.md)
· 计划 [`2026-12-05-reachly-m8a-latency.md`](superpowers/plans/2026-12-05-reachly-m8a-latency.md)
· 测量 [`m8-evidence/baseline.md`](m8-evidence/baseline.md)

本记录覆盖 M8a（低延迟与可观测性）。M8b（远端 Windows 快捷键）不在本轮。

## 1. 门禁

| 命令 | 结果 |
|---|---|
| `cargo fmt --all --check` | 0 |
| `cargo clippy --workspace --all-targets -- -D warnings` | 0 |
| `cargo test --workspace` | 0（76 个测试套件全绿） |

## 2. 交付内容与证据

| 设计条目 | 代码 | 证据 |
|---|---|---|
| §6.1 RTT 兜底（ICE candidate pair） | `reachly-transport/src/stats.rs` | 单测 `a_pair_rtt_is_a_fallback_below_a_real_rtcp_measurement`：pair RTT 42 ms 被采用，RTCP 20 ms 优先，0/NaN 忽略 |
| §6.1 控端分段延迟 | `reachly-controller/src/pipeline.rs`、`app.rs` | 单测 `timing_samples_are_kept_in_their_own_windows`、`timing_windows_report_zero_before_any_sample`；loopback 摘要给出 `recv→present 3.40 / 6.88 ms`、`present 0.32 / 0.50 ms`（改前 3.64 / 10.24） |
| §6.1 标题（实测 fps/RTT/直连/中继） | `window.rs::window_title`、`pipeline.rs::apply_link_stats` | 单测 `the_title_appends_measured_fps_and_rtt`、`a_degenerate_title_still_reports_the_link_and_the_rate`、`the_title_shows_relay_mode_with_and_without_a_display_list` |
| §6.2 STUN 从 TURN 派生 | `reachly-client/src/config.rs` | 单测 `stun_is_derived_from_the_first_udp_turn_url`、`tcp_tls_and_portless_turn_urls_are_skipped_or_defaulted`、`both_engines_receive_the_derived_stun_url`；实测 coturn `101.37.215.153:3479` 回 STUN Binding Success（22 ms，设计 §1.2） |
| §6.3 控端 waitable swapchain + 消息等待 | `renderer.rs`、`window.rs`、`pipeline.rs` | `render_probe --seconds 4` → `verdict: PASS`，761 帧、3 次 resize 均正常；`ResizeBuffers` 保留 waitable flag（探针抓到并修复）；降级路径 `frame_latency = None` → `Present(1,0)` |
| §6.4 受控端采集唤醒 | `channel.rs`、`wgc.rs`、`reachly-agent/src/pipeline.rs` | 单测 `wait_timeout_returns_when_a_frame_arrives`、`wait_timeout_returns_immediately_after_close`；agent 全套 139 个测试绿 |
| 输入等待测量 | `window.rs::message_age`、`pipeline.rs::record_input_age` | 单测覆盖批次年龄；真实样本待用户交互式会话（见 §4） |

loopback 运行（`m8-evidence/baseline.md`）：`relay=false`、`link rtt 0.7 ms`、`loss 0%`、
`incomplete 0`、`overwritten 18`、fps 44–57。改前/改后对比见该文件。

## 3. 与故障现场（`controller.log` 15:21–15:28）的关系

| 现场现象 | M8a 的处理 | 状态 |
|---|---|---|
| 全程 `relay=true`，且从未尝试直连 | 从 TURN 派生 STUN，两端 `--stun` | 已实现；真实链路是否打洞成功取决于两端 NAT，见 §4 |
| `rtt=unknown` | candidate-pair RTT 兜底 | 已实现，loopback 已报数 |
| 目标 30 fps、实际 15–19 fps | 标题显示实测 fps；采集/呈现分别可测 | 已实现；**根因未定**——需要被控端 `agent.log` 的 `captured/encoded/sent/dropped` 对账（设计 §8.1） |
| 25–80 秒画面完全不动 | 无直接修复；新增 `incomplete` 与 `recv→present` 让「没帧 / 丢帧 / 解码慢」可区分 | 未修复，列为后续 |

## 4. 未覆盖 / 需要真机

1. **跨公网直连是否成功**：本机 loopback 的 `relay=false` 只证明 host candidate 能用，不证明
   NAT 打洞。需要在两台真实机器上确认标题出现「直连」、`relay=false`；打不通则确认回退中继
   与 `中继模式·画质已降低` 正常。
2. **`input_age` 真值**：本环境的探针拿不到前台焦点（被 Windows 安全中心占着），控制器摘要为
   `input sent: 0`。需要在用户交互式会话跑一次，记录标题 fps/RTT 与日志里的
   `input_age_p50_ms/p95_ms`。
3. **waitable swapchain 在其它驱动/远程会话**：只在本机 AMD RX 6750 GRE 上验证；降级路径已写，
   但未在真实「waitable 不可用」的机器上验证。
4. **`Ctrl+Alt+Del`**：设计 §3/§6.7 已判定 M8 不做（需要 P1 的服务/uIAccess 签名模型），已记入
   `docs/ideas/`。
5. **被控端 `agent.log`**：仍未拿到；它决定是否需要在 M8 之后追加发送端改动（设计 §8.1）。

## 5. 已知取舍（见计划 ledger 的 Ruling 行）

- 标题每秒刷新一次，直连时显式写「直连」；未知状态不写。
- `input_age` 用 `GetMessageTime` 反向推算入队时刻（同一毫秒时钟），拿不到时间戳时为 0。
- 空闲等待 50 ms（消息驱动），`stream_ended` 最多 50 ms 内被发现。
- 受控端 stop 的最坏响应从「立即 unpark」变为 ≤50 ms（condvar 不能被 unpark 打断）。

## 6. 复核后的修订（2026-12-06，提交 `53c199d`）

代码复核提出 6 条 Important，已按其中 5 条修改（第 5 条是计划偏差，记入 ledger）：

1. **waitable 回退补齐**：`RenderTarget::new` 先用 waitable 标志创建交换链，失败再用
   `Flags = 0` 重试并 `info!` 一次；创建标志存进 `swapchain_flags`，`resize` 原样复用
   （之前回退路径上 `ResizeBuffers` 会收到 0 而 `E_INVALIDARG`，拖动窗口就结束会话）；
   帧延迟等待超时计入 `present_timeouts`，1 Hz 行与退出摘要新增 `swapchain=waitable|vsync`
   与超时数。
2. **`GetMessageTime` 32 位回绕**：改成纯函数 `message_age_from_ticks(now, message)` 用
   `wrapping_sub` 算低 32 位，并加 5 s 上限；机器开机超过 24.8 天不再把所有样本压成 0 或
   49.7 天。新增单测 `message_age_survives_the_32_bit_tick_wrap`（覆盖正常、负 i32、回绕、
   缺时间戳、超上限）。
3. **文档与实测对齐**：设计 §9 改成实测值，并写明 `recv_to_present` 只降约 3.4 ms、`input_age`
   只有结构性收益；本文件 §2/§4 的数字与 `m8-evidence/baseline.md` 对齐。两项 `perf` 提交
   的正文没有数据，改前/改后数据以 `m8-evidence/baseline.md` 为准（分支合并请求的描述里也应
   引用它）。
4. **可观测性**：见第 1 条的 `swapchain`/`present_timeouts`；`uses_waitable_swapchain()` 不再是
   死代码。
5. **`unsafe` 边界**：`PostMessageW` 从 `pipeline.rs` 移到 `window.rs::post_frame_ready`，
   controller 的 `unsafe` 回到 M2 例外允许的 `window`/`renderer`/`overlay` 三个模块。
6. **`with_default_port` 的坏端口**：`turn:host:` / `turn:host:abc` 按缺端口处理，不再拼出
   `stun:host:abc:3478`；测试补了该用例。

## 7. 复核后仍未处理（ledger 的 `minor (deferred)`）

- 计划里的 `WaitPlan` 决策函数被删（改用 `idle_delay` + 渲染器内部等待），行为有测试但接口
  不再存在。
- `close_and_notify` 目前只有测试在用；`AgentPipeline::stop` 仍保留一次无用的 `unpark`。
- 呈现路径没有「解码后、Present 前抽一次消息」的优化，`input_age` 的真实下限受解码忙碌窗口
  影响（几毫秒）。
- `from_report` 里 candidate-pair RTT 的接线只有累加器单测；唤醒消息路径只有 loopback 间接
  证据。
- 标题/日志里的 `frames incomplete:` 与其他摘要字段差一列对齐。
- 设计 §10 所说的主 spec §7 测量口径同步未做。

## 8. M8b：远端 Windows 快捷键（2026-12-06）

**已实现**（提交 `84d5d61`、`9b90caa`）：

- `reachly-input-win::keyhook`：专用线程装 `WH_KEYBOARD_LL`；窗口前台且「远端键盘」模式下，
  普通键与系统组合键（`Win`、`Alt+Tab`、`Ctrl+Shift+Esc`、`Win+D` …）吞掉本机处理并作为
  `Key` 记录转发；`F11`、`Ctrl+Alt+1..9`、`Ctrl+Alt+Shift+L` 进本地动作。注入事件
  （`LLKHF_INJECTED`）一律放行，回环会话不会把自己的注入再转发一次。
- 纯状态机 `KeyRouter` 覆盖整张键位表，单测 8 个；钩子失败回退 Raw Input 键盘并记一条
  `info!`；键盘源二选一，不会双发。
- 控制器：钩子事件先于 Raw Input 批次合并（`ReleaseAll` 永远最后）；失焦与每次模式切换都
  先发 `ReleaseAll`；标题在交还键盘时显示「键盘本机」。

**未做**：悬浮条上的键盘开关按钮（设计 §6.6 的可选入口）——`Ctrl+Alt+Shift+L` 已能完成同一动作，
按钮留作后续；`Ctrl+Alt+Del`/`Win+L` 是 SAS，任何用户态钩子都拦不住（设计 §3）。

**必须由用户交互式会话验证的清单**（本机无法把窗口拿到前台，见 §4.2）：

1. 普通快捷键：`Ctrl+C` / `Ctrl+V` / `Ctrl+Z` 在远端生效，本机剪贴板不变。
2. `Win`：开始菜单在远端打开，本机不弹。
3. `Alt+Tab` / `Shift+Alt+Tab`：远端切换窗口，本机窗口不切换。
4. `Win+D`、`Ctrl+Shift+Esc`、`Alt+F4`：作用在远端。
5. `F11`：本机会话窗口全屏切换（不发给远端）。
6. `Ctrl+Alt+1..9`：远端切显示器（无多屏时只验证不误发）。
7. `Ctrl+Alt+Shift+L`：切到「键盘本机」——本机能用 `Alt+Tab`，远端不再收到按键；再按一次切回。
8. 焦点丢失（点别的本机程序）：远端没有键卡住；回到会话窗口后快捷键继续生效。
9. 钩子失败路径：若日志出现 `low-level keyboard hook unavailable`，普通键仍可用、系统键只作用本机。

## 9. 0.2.0 安装包（2026-12-06）

- 版本：`Cargo.toml` / `reachly.rc` / `reachly.manifest` 统一到 **0.2.0**；新增
  `crates/reachly-client/tests/version_resource.rs` 防止 exe 版本资源与 crate 版本漂移。
- 打包脚本改成按版本命名：`pwsh -File scripts/package.ps1` 读 `Cargo.toml` 版本，产物是
  `dist/reachly-<version>/` 与 `dist/reachly-<version>.zip`（不再写死 `reachly-m7`）。
- 本机构建结果：`dist/reachly-0.2.0/`（7 个文件，`Reachly.exe` 26,125,893 字节，
  ProductVersion 0.2.0.0）与 `dist/reachly-0.2.0.zip`（8,929,509 字节）。
- `installer/README.txt` 增补「本次更新（0.2.0）」与控制段落的快捷键说明（含
  `Ctrl+Alt+Del`/`Win+L` 拦不住的说明）。
- 构建前磁盘已满（`target/debug/build` 累积到 95.7 GB），已 `cargo clean` 释放 112.5 GiB；
  本次为冷构建，release 2m12s。

- 门禁（0.2.0 HEAD）：`cargo fmt --all --check` 0、`cargo clippy --workspace --all-targets -- -D warnings` 0、
  `cargo test --workspace` 0（77 个套件）。
- 冷启动全量测试里 `ice_trickle::trickle_peers_connect_when_candidates_flow_through_events`
  失败过一次：`Connected` 之后立刻读 stats 时选中 pair 的候选类型还没登记，`relay` 仍是
  `None`。已把那次读取改成 2 秒内有界重试（断言仍是 `Some(false)`，没有放宽），之后
  单测 3/3 与全量测试都通过。
