# M8a 改前/改后测量（单机 loopback）

日期：2026-12-05 · 分支 `m8-latency` · 脚本 [`loopback-probe.ps1`](loopback-probe.ps1)

## 方法

同一台机器上跑 `reachly-signaling-server` + `reachly-agent` + `reachly-controller`（`ws://127.0.0.1:8080/ws`），
连接建立后让**被采集的桌面持续变化** 20 秒：探针用 `SetWindowPos` 每 16 ms 平移控制器窗口本身
（窗口移动就是桌面变化，WGC 因此以 ~60 fps 出帧），同时尝试注入真实鼠标移动。结束后 `WM_CLOSE`
关窗，读 `controller summary` 与最后一条 1 Hz 行。

- 改前二进制：`3c0f340`（M8a Task 1–5 已合入，Task 7/8 未合入）+ 同一份 `input_age` 口径修复，
  构建产物见 `.superpowers/sdd/2026-12-05-reachly-m8a-latency/baseline2-bin/`。
- 改后二进制：分支 HEAD（含 Task 7 waitable swapchain + 消息等待、Task 8 采集事件唤醒）。

复现命令（PowerShell 执行策略禁止直接跑 .ps1，用 `Invoke-Expression`）：

```powershell
$env:PROBE_EXE_DIR = "<baseline2-bin 或 after-bin 的绝对路径>"
$env:PROBE_TAG = "baseline"   # 或 "after"
$env:PROBE_SECONDS = "20"
$code = Get-Content docs\m8-evidence\loopback-probe.ps1 -Raw
Invoke-Expression $code
```

## 结果

| 指标 | 改前（baseline2） | 改后（HEAD `ed29084`） |
|---|---|---|
| 实测 fps（末条 1 Hz） | 43.96（活动段 56.9） | 44.39（活动段 54.8） |
| `recv_to_present` p50 / p95 | 3.64 / 10.24 ms | 3.40 / 6.88 ms |
| `present` p50 / p95 | 0.32 / 0.52 ms | 0.32 / 0.50 ms |
| `input_age` p50 / p95 | 无样本 | 无样本 |
| `incomplete` / `overwritten` | 0 / 11 | 0 / 18 |
| `link rtt` / `link loss` | 0.4 ms / 0.0% | 0.7 ms / 0.0% |
| `relay` | false | false |

## 结论与限制

1. **视频路径没有回退**：`recv_to_present` 的 p50 略降（3.64 → 3.40 ms），p95 从 10.24 降到
   6.88 ms（两次运行之间本身有波动），`present` 与 fps 基本一致。这与设计一致——Task 7 的目标是
   **不再让窗口线程在 `Present` 里睡一整帧**，而不是降低呈现本身的延迟；解码+显示的真实延迟仍由
   「帧到达节奏 + 解码 + 显示」决定。
2. **`input_age` 本次拿不到样本**：探针无法把控制器窗口拿到前台（前台被 Windows 安全中心
   占着，`SetForegroundWindow`/`AttachThreadInput` 都被前台锁拒绝），所以 `WM_INPUT` 一条都
   没有，控制器摘要是 `input sent: 0`。`input_age` 的口径与统计由单测覆盖
   （`the_oldest_pending_event_sets_the_batch_age`、`timing_samples_are_kept_in_their_own_windows`），
   真实数字需要在用户的交互式会话里跑一次（标题里的 fps/RTT 与 `%LOCALAPPDATA%\Reachly\logs\controller.log`
   的 `input_age_p50_ms/p95_ms` 会给出）。
3. **不等同于公网**：本机 loopback 的 RTT 是 0.4–0.6 ms、`relay=false`，只验证了本地链路；
   跨公网的中继/直连数据见 `docs/m8-acceptance.md` 的未覆盖项。
