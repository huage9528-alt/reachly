# Reachly M4 — 体验完善 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax.

**Goal:** 完成 spec §8 的 M4 验收标准「多屏切换、剪贴板、静态降档、码率自适应」，让 M3 的可用链路变成日用体验。

**Architecture:** 复用 `ctrl` DataChannel 承载控制记录（新增 kind 6–8：选屏、请求关键帧、显示器列表），新增 `clip` DataChannel 承载剪贴板文本（≤1MB/条，UTF-8），`reachly-input-win` 增加剪贴板读写模块，`reachly-transport` 增加 `TransportStats` 快照，`reachly-agent` 增加「采集源切换」和「码率/帧率策略」，两边 bin 接线。协议版本仍为 1；不新增信令消息。

**Tech Stack:** 现有栈 + `windows` 0.101 剪贴板 API（`Win32_System_DataExchange`、`Win32_System_Memory`）、已有 VideoProcessorMFT（16×16 降采样）与 `GetClipboardSequenceNumber`。

**Spec:** `docs/superpowers/specs/2026-12-04-reachly-remote-desktop-design.md` §3.4（光标，不做）、§3.5（ctrl/clip 通道）、§5（自适应与降级）、§8（M4）

## Global Constraints

- 三条命令全绿；构建前置：`$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"`，无 `CARGO_*`。
- 线格式仍用 `reachly-protocol::input` 的定长记录；新增 kind 必须向后兼容——老版本收到未知 kind 会丢弃并计数，不得 panic。
- 剪贴板文本上限 1MB/条（spec §3.5）；超限拒绝并计数。禁止把剪贴板写回给自己（用 `GetClipboardSequenceNumber` 或自写标记防回环）。
- 静态降档：任意输入事件或画面变化必须**立即**恢复 60fps（spec §5）；降档/回升都要有滞回，不得抖动。
- 码率自适应：只在同一次会话内调整；中继模式（M5 才有）不在 M4 范围。
- 降分辨率（1080p→720p）在 M4 **不实现**，只做码率与帧率两档；spec §5 的这项标注「M5 再评估」，同提交更新 spec。
- `unsafe` 只在 `*-win` 与已豁免的 `reachly-controller`，每块 `// SAFETY:`；hot path 无逐帧日志、无新增每帧分配。
- 新增依赖/公开接口 → 同提交更新 AGENTS §2 或 spec。

## Review Focus

1. **切屏后编码器/解码器失配**：切换显示器或分辨率变化后，新流必须以关键帧开头，控端不得黑屏卡死（Task 5/6 测试 + 手动验收）。
2. **剪贴板回环**：两边互相镜像时不能无限来回写（Task 4/6 的序列号与自写标记测试）。
3. **静态降档误判**：视频/动画区域轻微变化不得被判成静态；判静态后收到按键必须立刻恢复（Task 7 的纯策略测试）。
4. **码率自适应震荡**：滞回与最短停留时间必须真实生效，弱网抖动时不得每帧改档（Task 8 的假时钟测试）。
5. **剪贴板大文本/非文本**：1MB 上限、非 CF_UNICODETEXT 内容、空文本都必须安全处理（Task 4 测试）。

---

## File Structure

```
crates/
├─ reachly-protocol/src/input.rs        # 改：新增控制记录 kind 6–8
├─ reachly-transport/src/               # 改：stats.rs（TransportStats）、clip.rs（clip 通道）
├─ reachly-input-win/src/clipboard.rs   # 新：本机剪贴板读写与序列号监听
├─ reachly-session/src/                 # 改：暴露 clip 端点、控制记录通道
├─ reachly-agent/src/                   # 改：采集源切换、控制记录分发、剪贴板同步、码率/帧率策略
├─ reachly-controller/src/              # 改：显示器列表与热键切屏、剪贴板同步、统计浮层（最小）
└─ docs/m4-acceptance.md                # 验收记录
```

依赖方向新增：无新 crate；`input-win` 增加 `Win32_System_DataExchange` 等 features。

---

### Task 1: 控制记录（kind 6–8）

**Files:**
- Modify: `crates/reachly-protocol/src/input.rs`
- Modify: `crates/reachly-protocol/tests/input_codec.rs`

**Interfaces:**
- Produces:
  - `InputEvent::SelectDisplay { index: u8 }`（kind 6，2 字节）
  - `InputEvent::RequestKeyframe`（kind 7，1 字节）
  - `InputEvent::DisplayList { active: u8, count: u8 }`（kind 8，3 字节；名字不下发，控端显示 `active+1/count`）
  - `pub fn is_control(&self) -> bool`（kind ≥ 6），供 agent 侧分发
- 未知 kind 仍返回 `InputError::UnknownKind`。

- [ ] **Step 1: 写失败的往返/字节布局测试**（新增三种、旧 kind 不变、kind 6 越界 index 接受但由上层钳制）
- [ ] **Step 2: 确认失败 → Step 3: 实现 → Step 4: 通过**
- [ ] **Step 5: 提交** `feat(protocol): add display and keyframe control records`

---

### Task 2: `TransportStats` 与 `clip` 通道

**Files:**
- Create: `crates/reachly-transport/src/stats.rs`、`src/clip.rs`
- Modify: `crates/reachly-transport/src/{lib,peer}.rs`
- Create: `crates/reachly-transport/tests/{stats_clip}.rs`

**Interfaces:**
- Produces:
  - `TransportStats { pub rtt_ms: Option<f64>, pub fraction_lost: Option<f64>, pub packets_sent: u64, pub bytes_sent: u64 }`
  - `WebrtcTransport::stats() -> Result<TransportStats, TransportError>`（读 webrtc stats 报告：outbound-rtp + remote-inbound-rtp；字段缺失返回 `None`，不报错）
  - `ClipSender::send(Bytes)` / `ClipReceiver::recv() -> Option<Bytes>`，来自 `clip` 通道（agent offerer 创建，label `"clip"`，ordered+reliable，1MB 发送上限校验）
  - `TransportEvent::ClipOpened`
- 测试：回环连接后 `stats()` 返回 Some 字段（至少 packets_sent > 0）；clip 通道收发 2 条文本；>1MB 被拒绝。

- [ ] **Step 1: 失败测试 → Step 2: 实现 → Step 3: 通过 → Step 4: 提交** `feat(transport): expose session stats and the clip channel`

---

### Task 3: session 暴露 clip 与统计

**Files:**
- Modify: `crates/reachly-session/src/{lib,agent,controller,media}.rs`
- Modify: `crates/reachly-session/tests/facade_loopback.rs`

**Interfaces:**
- Produces: `AcceptedSession::clip_receiver() -> Option<ClipReceiver>`；`ControllerSession::clip_sender() -> Option<ClipSender>`；`ControllerSession::transport_stats() -> Option<TransportStats>`；`SessionEvent::ClipReady`；`MediaBackend` fake 扩展 clip/stats。

- [ ] **Step 1: 扩展 facade 测试（fake 上 clip 文本按序到达、stats 透传）→ Step 2: 实现 → Step 3: 通过 → Step 4: 提交** `feat(session): expose clipboard and transport stats`

---

### Task 4: 剪贴板模块（`reachly-input-win`）

**Files:**
- Create: `crates/reachly-input-win/src/clipboard.rs`
- Create: `crates/reachly-input-win/tests/clipboard_logic.rs`

**Interfaces:**
- Produces:
  - `pub const MAX_CLIP_BYTES: usize = 1024 * 1024;`
  - `pub struct Clipboard { .. }`：`sequence() -> u32`、`read_text() -> Result<Option<String>, InputError>`（非文本返回 None）、`write_text(&str) -> Result<u32, InputError>`（返回写入后的序列号）
  - 纯逻辑：`pub fn should_send(own_sequence: u32, current: u32, last_applied: u32) -> bool`（自写跳过、旧序列跳过），单测覆盖
- 剪贴板必须用 `OpenClipboard`/`EmptyClipboard`/`SetClipboardData(CF_UNICODETEXT)`，读取用 `GlobalLock`/`GlobalUnlock`，全部 `// SAFETY:`；失败（被占用）返回错误，由调用方 200ms 后重试一次。

- [ ] **Step 1: 写失败的纯逻辑 + 文本编解码测试（UTF-16 ↔ String、1MB 上限、自写跳过）→ Step 2: 实现 → Step 3: 通过 → Step 4: 提交** `feat(input): add clipboard text read write and sequence tracking`

---

### Task 5: agent 侧——切屏、控制分发、剪贴板同步

**Files:**
- Modify: `crates/reachly-agent/src/{main,pipeline,stats}.rs`
- Create: `crates/reachly-agent/tests/input_control_demux.rs`

**Interfaces:**
- Produces:
  - `CtrlRouter`：把 ctrl 记录分为 `Input(InputEvent)` 与 `Control(ControlAction)`，`SelectDisplay{index}` 映射到 `enumerate_displays()` 的合法索引（越界丢弃并计数），`RequestKeyframe` 触发强制 IDR。
  - `AgentPipeline::switch_display(index)`：停旧 `CaptureSource`、起新源、按新尺寸重建 encoder；切屏计数入 stats；切换后强制关键帧。
  - 会话开始时通过 ctrl 发送 `DisplayList{active, count}`。
  - 剪贴板同步线程：`Clipboard` 序列号轮询（约 5Hz），变化且非自写 → `clip_sender.send`；收到 clip 文本 → `write_text` 并记录 `last_applied` 序列号（防回环）。

- [ ] **Step 1: 写失败的 demux 测试（输入/控制分流、越界索引丢弃）→ Step 2: 实现 demux + DisplayList → Step 3: 实现 switch_display + 剪贴板线程 → Step 4: 三条命令通过 → Step 5: 提交** `feat(agent): switch displays and sync clipboard text`

---

### Task 6: controller 侧——切屏热键、剪贴板、统计行

**Files:**
- Modify: `crates/reachly-controller/src/{window,input,main}.rs`
- Create: `crates/reachly-controller/tests/control_hotkeys.rs`

**Interfaces:**
- Produces:
  - 热键 `Ctrl+Alt+1..9` → `InputEvent::SelectDisplay{index}`（仅在窗口聚焦时），标题栏显示 `显示器 active+1/count`。
  - 剪贴板同步：轮询本机剪贴板，变化且非自写 → `clip_sender.send`；收到远端文本 → 写本机并记 `last_applied`。
  - 1Hz 统计行增加 `rtt_ms`、`loss`、当前码率档位。

- [ ] **Step 1: 写失败的热键映射测试（Ctrl+Alt+N → SelectDisplay，未聚焦不发）→ Step 2: 实现 → Step 3: 通过 → Step 4: 提交** `feat(controller): add display hotkeys clipboard sync and stats line`

---

### Task 7: 静态画面降档

**Files:**
- Modify: `crates/reachly-encode-win/src/convert.rs`（16×16 降采样入口）
- Create: `crates/reachly-agent/src/static_scene.rs`
- Create: `crates/reachly-agent/tests/static_scene.rs`

**Interfaces:**
- Produces:
  - `pub fn frame_signature(texture: &ID3D11Texture2D, context: &ID3D11DeviceContext) -> Result<u64, EncodeError>`：VideoProcessor 缩到 16×16、读回 256 字节、FNV-1a hash（GPU 侧缩放在 `convert.rs`，读回仅 1KB，文档标注为控制路径）。
  - `StaticScenePolicy { .. }`：`on_frame(hash) -> Throttle`、`on_input() -> Throttle`；规则：连续 10 帧同 hash → `Throttle { fps: 5, max_bitrate: 500_000 }`；收到任意输入或 hash 变化 → 立即 `Throttle { fps: 60, max_bitrate: 正常 }`。
  - 策略输出交给 `AgentPipeline` 重建 encoder（帧率/码率变化走重建路径，与切屏共用）。

- [ ] **Step 1: 写失败的策略测试（10 帧才降、每帧变化不降、输入立刻恢复、恢复后再次 10 帧才降）→ Step 2: 实现策略 → Step 3: 实现 frame_signature → Step 4: 接线 → Step 5: 提交** `feat(agent): throttle static scenes to 5 fps and restore on input`

---

### Task 8: 码率自适应

**Files:**
- Create: `crates/reachly-agent/src/adaptive.rs`
- Create: `crates/reachly-agent/tests/adaptive.rs`

**Interfaces:**
- Produces:
  - `AdaptivePolicy { .. }`：输入 `TransportStats` 与单调时间，输出 `Action::{Keep, StepDown{bitrate}, StepUp{bitrate}}`。规则（spec §5 简化版、只做码率档）：8→4→2 Mbps；丢包 >5% 或 RTT >150ms **持续 2s** 降一档；每 5s 评估一次，连续 10s 正常升一档；每档停留 ≥5s。
  - 纯函数 + 注入时钟；测试覆盖：持续弱网 2s 才降、抖动不降、升级需要 10s 正常、停留时间限制。

- [ ] **Step 1: 失败测试 → Step 2: 实现策略 → Step 3: 接线（每 1s 取 `stats()`，动作触发 encoder 重建）→ Step 4: 提交** `feat(agent): adapt bitrate to loss and rtt`

---

### Task 9: 验收与文档

**Files:**
- Modify: bin 参数/日志
- Create: `docs/m4-acceptance.md`
- Modify: spec §3.5/§5/§8、`AGENTS.md` §2

- [ ] **Step 1: 回环验收**：起三进程；用 `--test-input`/热键切屏（`--displays` 辅助列出显示器）、复制文本双向验证（PowerShell `Set-Clipboard` / `Get-Clipboard`）、静态画面观察 stats 是否降到 5fps/500kbps 并在按键后恢复、用 `clumsy` 或代码注入弱网验证降档（不可行则单测 + 说明）。
- [ ] **Step 2: 写 `docs/m4-acceptance.md`**（命令、原始输出、覆盖/未覆盖：分辨率降档未实现、HDR、多显示器逐屏 DPI、跨机 LAN）。
- [ ] **Step 3: 更新 spec §5（M4 只做码率/帧率两档，分辨率档延后）、§3.5（clip 通道细节）、AGENTS §2；并在 spec §3.5/§5 记录关键帧请求（RequestKeyframe）在 encoder 获得 forced-IDR API 前是 inert（Ruling R7），只会被计数忽略。**
- [ ] **Step 4: 三条命令 + 提交** `feat(m4): multi-display switching clipboard and adaptive quality`

---

## Self-Review Notes

- 覆盖 §8 M4 四项：多屏切换（T5/T6）、剪贴板（T4/T5/T6 + clip 通道 T2/T3）、静态降档（T7）、码率自适应（T8，仅码率/帧率档）。分辨率降档明确延后并在 spec 记录。
- 不做：光标叠加与形状下发（spec §3.4，仍未排期）、文件传输、IME、音频、多控制器并发、TURN/NAT（M5）。
- 风险：`convert.rs` 的 16×16 降采样要复用 VideoProcessorMFT，注意与现有转换器的线程/COM 约束；切屏会重建采集与编码，需保证旧资源先释放（避免 WGC 会话叠加）。
