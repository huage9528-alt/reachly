# M8a 验收记录：低延迟与可观测性

日期：2026-12-05 · 分支 `m8-latency` · 设计
[`2026-12-05-reachly-m8-latency-hotkeys-design.md`](superpowers/specs/2026-12-05-reachly-m8-latency-hotkeys-design.md)
· 计划 [`2026-12-05-reachly-m8a-latency.md`](superpowers/plans/2026-12-05-reachly-m8a-latency.md)
· 测量 [`m8-evidence/baseline.md`](m8-evidence/baseline.md)

本记录覆盖 M8a（低延迟与可观测性）。M8b（远端 Windows 快捷键）不在本轮。

## 1. 门禁

| 命令 | 结果 |
|---|---|
| `cargo fmt --all --check` | 0（`m8-evidence/gate-fmt.log` 时任构建） |
| `cargo clippy --workspace --all-targets -- -D warnings` | 0 |
| `cargo test --workspace` | 0（76 个测试套件全绿） |

## 2. 交付内容与证据

| 设计条目 | 代码 | 证据 |
|---|---|---|
| §6.1 RTT 兜底（ICE candidate pair） | `reachly-transport/src/stats.rs` | 单测 `a_pair_rtt_is_a_fallback_below_a_real_rtcp_measurement`：pair RTT 42 ms 被采用，RTCP 20 ms 优先，0/NaN 忽略 |
| §6.1 控端分段延迟 | `reachly-controller/src/pipeline.rs`、`app.rs` | 单测 `timing_samples_are_kept_in_their_own_windows`、`timing_windows_report_zero_before_any_sample`；loopback 摘要给出 `recv→present 3.42 / 10.24 ms`、`present 0.32 / 0.52 ms` |
| §6.1 标题（实测 fps/RTT/直连/中继） | `window.rs::window_title`、`pipeline.rs::apply_link_stats` | 单测 `the_title_appends_measured_fps_and_rtt`、`a_degenerate_title_still_reports_the_link_and_the_rate`、`the_title_shows_relay_mode_with_and_without_a_display_list` |
| §6.2 STUN 从 TURN 派生 | `reachly-client/src/config.rs` | 单测 `stun_is_derived_from_the_first_udp_turn_url`、`tcp_tls_and_portless_turn_urls_are_skipped_or_defaulted`、`both_engines_receive_the_derived_stun_url`；实测 coturn `101.37.215.153:3479` 回 STUN Binding Success（22 ms，设计 §1.2） |
| §6.3 控端 waitable swapchain + 消息等待 | `renderer.rs`、`window.rs`、`pipeline.rs` | `render_probe --seconds 4` → `verdict: PASS`，761 帧、3 次 resize 均正常；`ResizeBuffers` 保留 waitable flag（探针抓到并修复）；降级路径 `frame_latency = None` → `Present(1,0)` |
| §6.4 受控端采集唤醒 | `channel.rs`、`wgc.rs`、`reachly-agent/src/pipeline.rs` | 单测 `wait_timeout_returns_when_a_frame_arrives`、`wait_timeout_returns_immediately_after_close`；agent 全套 139 个测试绿 |
| 输入等待测量 | `window.rs::message_age`、`pipeline.rs::record_input_age` | 单测覆盖批次年龄；真实样本待用户交互式会话（见 §4） |

loopback 运行（`m8-evidence/baseline.md`）：`relay=false`、`link rtt 0.4–0.6 ms`、`loss 0%`、
`incomplete 0`、`overwritten 11–13`、fps 44–57。改前/改后对比见该文件。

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
