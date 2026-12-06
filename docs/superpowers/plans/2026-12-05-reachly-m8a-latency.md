# Reachly M8a：低延迟与可观测性 实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 让控端能看见真实 RTT/帧率/分段延迟，跨公网优先直连，并去掉控制链路上约 20–30 ms 的本地固定延迟。

**Architecture:** 传输层补一个 ICE candidate-pair 的 RTT 兜底；控端把「接收→呈现」「输入等待」「单次呈现」三段时间做成滚动统计并写进 1 Hz 日志与标题；客户端从 TURN 地址派生 STUN 交给两端；控端用 waitable swapchain + 消息等待替代「Present 阻塞 + 1 ms sleep」，受控端采集线程改成事件唤醒。键盘/悬浮条属于 M8b，不在本计划内。

**Tech Stack:** Rust 2024、windows 0.101、webrtc/rtc 0.21、tokio；无新依赖。

**Spec:** `docs/superpowers/specs/2026-12-05-reachly-m8-latency-hotkeys-design.md`（下称「设计」）。执行者读本计划时同时读设计 §1、§6.1–§6.4、§9。

## Global Constraints

- 构建前置（Windows / gnu 工具链）：`$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"`，工作目录 `C:\wanghuazheng\reachly`。
- 交付门禁，三条全绿：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`。
- 线协议不变：`PROTOCOL_VERSION` 保持 1；本计划不新增 ctrl 记录。
- 热路径（采集/呈现/输入）禁止阻塞、禁止每帧日志、禁止堆帧；每批事件最多一次 `Instant::now()`。
- `unsafe` 只在 `*-win` 与已记录的例外 crate；每个 `unsafe` 块必须带 `// SAFETY:`。
- 非测试代码禁止 `unwrap()/expect()`；测试里的 `expect("…")` 必须说明为什么不会失败。
- 提交遵循 Conventional Commits，一次提交一件事。

## Review Focus

- **窗口最小化/还原**时的呈现与等待：最小化后 `Present` 是 no-op，新等待不能空转，也不能在还原后丢第一帧。
- **设备丢失/交换链重建**：waitable 对象在新交换链上必须重新取句柄，旧句柄不能继续等待。
- **`stream_ended` / 关窗**：等待必须在 ≤100 ms 内被叫醒并退出，不能靠帧到达。
- **统计字段为空**：没有样本时输出 `0.0`/`unknown` 而不是编造数字，退出摘要与标题都不能 panic。
- **STUN 派生的坏输入**：`turns:`、`?transport=tcp`、缺端口、空列表都不能生成一个永远超时的 `stun:` 条目。

---

### Task 1: 传输层补 ICE candidate-pair 的 RTT 兜底

**Files:**
- Modify: `crates/reachly-transport/src/stats.rs`
- Test: `crates/reachly-transport/src/stats.rs`（文件内 `mod tests`）

**Interfaces:**
- Produces: `TransportStats.rtt_ms` 的新优先级（RTCP 测量 > 选中 candidate-pair 的 `current_round_trip_time`）；`StatsAccumulator::set_pair_rtt(&mut self, seconds: f64)`。
- Consumes: 现有 `selected_pair_candidates()` 的选中 pair 查找逻辑（`RTCStatsReportEntry::IceCandidatePair`）。

- [ ] **Step 1: 写失败测试（累积器的优先级）**

在 `stats.rs` 的 `mod tests` 追加：

```rust
#[test]
fn a_pair_rtt_is_a_fallback_below_a_real_rtcp_measurement() {
    let mut pair_only = StatsAccumulator::default();
    pair_only.set_pair_rtt(0.042);
    assert_eq!(pair_only.finish().rtt_ms, Some(42.0));

    let mut both = StatsAccumulator::default();
    both.set_rtt(0.020, 2);
    both.set_pair_rtt(0.042);
    assert_eq!(both.finish().rtt_ms, Some(20.0), "RTCP wins over ICE");

    let mut invalid = StatsAccumulator::default();
    invalid.set_pair_rtt(0.0);
    invalid.set_pair_rtt(f64::NAN);
    assert_eq!(invalid.finish().rtt_ms, None, "0 与 NaN 都不是测量");
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-transport a_pair_rtt_is_a_fallback -- --nocapture`
Expected: 编译失败（`no method named set_pair_rtt`）。

- [ ] **Step 3: 实现**

在 `StatsAccumulator` 增加 `pair_rtt_ms: Option<f64>`，并实现：

```rust
/// 记录选中 candidate-pair 的 RTT（秒）。仅当 `seconds` 是正的有限数才接受。
/// 它比 RTCP 弱：RTCP 是端到端测量，pair 是链路层。
fn set_pair_rtt(&mut self, seconds: f64) {
    if !seconds.is_finite() || seconds <= 0.0 {
        return;
    }
    if self.pair_rtt_ms.is_none() {
        self.pair_rtt_ms = Some(seconds * 1_000.0);
    }
}

fn rtt(&self) -> Option<f64> {
    self.rtt_ms.or(self.pair_rtt_ms)
}
```

`finish()` 的 `rtt_ms` 改用 `self.rtt()`。在 `from_report` 里、填完 relay 之后调用一次：

```rust
if let Some(seconds) = selected_pair_rtt_seconds(report) {
    accumulator.set_pair_rtt(seconds);
}
```

新增私有函数 `selected_pair_rtt_seconds(report: &RTCStatsReport) -> Option<f64>`：按 `selected_pair_candidates` 完全相同的选中规则（优先 `transport.selected_candidate_pair_id`，缺失时退回唯一 nominated 的 pair），返回该 `RTCIceCandidatePairStats.current_round_trip_time`。两处选择逻辑要共用同一段查找，不要复制粘贴。

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p reachly-transport stats:: -- --nocapture`
Expected: 全部 PASS。

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-transport/src/stats.rs
git commit -m "feat(transport): fall back to the ICE pair RTT when RTCP has no measurement"
```

---

### Task 2: 控端采集「接收→呈现」「单次呈现」「不完整帧」

**Files:**
- Modify: `crates/reachly-controller/src/pipeline.rs`
- Modify: `crates/reachly-controller/src/app.rs`（退出摘要）
- Test: `crates/reachly-controller/src/pipeline.rs`（文件内 `mod tests`）

**Interfaces:**
- Produces:
  - `ControllerStats` 新字段：`incomplete: u64`、`recv_to_present_p50_ms: f32`、`recv_to_present_p95_ms: f32`、`present_p50_ms: f32`、`present_p95_ms: f32`。
  - `Metrics::record_timing(&mut self, recv_to_present_ms: f32, present_ms: f32)`。
  - `Metrics::snapshot(&self, overwritten: u64, incomplete: u64) -> ControllerStats`（签名变更）。
  - `ControllerPipeline::recv_to_present_samples(&self) -> usize`（给测试与诊断）。
- Consumes: `AccessUnit.received_at: Instant`（`reachly-transport::AccessUnit`，已经是公开字段）；`VideoReceiver::incomplete_units()`。

- [ ] **Step 1: 写失败测试**

在 `pipeline.rs` 的 `mod tests` 追加：

```rust
#[test]
fn timing_samples_are_kept_in_their_own_windows() {
    let mut metrics = Metrics::new();
    metrics.record_frame(2.0, DecoderBackend::Software, true);
    metrics.record_timing(30.0, 4.0);
    metrics.record_timing(50.0, 6.0);
    let stats = metrics.snapshot(0, 7);
    assert_eq!(stats.recv_to_present_p50_ms, 40.0);
    assert_eq!(stats.recv_to_present_p95_ms, 50.0);
    assert_eq!(stats.present_p95_ms, 6.0);
    assert_eq!(stats.incomplete, 7);
    assert_eq!(stats.decode_p50_ms, 2.0, "timing samples must not pollute decode");
}

#[test]
fn timing_windows_report_zero_before_any_sample() {
    let stats = Metrics::new().snapshot(0, 0);
    assert_eq!(stats.recv_to_present_p50_ms, 0.0);
    assert_eq!(stats.present_p95_ms, 0.0);
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-controller timing_samples_are_kept -- --nocapture`
Expected: 编译失败（字段/方法不存在）。

- [ ] **Step 3: 实现统计窗口**

在 `Metrics` 增加 `recv_to_present_ms: RollingStats` 与 `present_ms: RollingStats`（容量复用 `DECODE_SAMPLE_WINDOW`），`record_timing` 只做两次 `push`，`snapshot` 填新字段。`ControllerStats` 的文档注释保持「0.0 表示没有样本，不是零延迟」。

- [ ] **Step 4: 接进呈现循环**

`run_with_hooks` 中，取到 `unit` 后记下 `let received_at = unit.received_at;`；`present_nv12_visible` 前后各取一次 `Instant::now()` 得到 `present_ms`；呈现返回后 `let recv_to_present_ms = received_at.elapsed()...;`，调用 `self.metrics.record_timing(...)`。只有真正 `presented == true` 时才记录（最小化不记）。`self.metrics.snapshot(self.video.overwritten(), self.video_receiver.incomplete_units())` 的两处调用点（1 Hz tick 与三个退出点）同步改签名。

`ControllerPipeline` 需要拿到 `VideoReceiver::incomplete_units()`：在 `ControllerPipeline::new` 增加参数 `incomplete: Arc<dyn Fn() -> u64 + Send + Sync>` 太绕——直接传 `Arc<AtomicU64>` 的 `incomplete_units` 计数句柄：`VideoReceiver::incomplete_flag(&self) -> Arc<AtomicU64>`（在 `reachly-transport/src/video.rs` 增加，返回把 `ReceiveCounters.incomplete` 复制进一个新原子？不行，要同步）。

改用更简单的方案：`pump_video` 每轮把 `video.incomplete_units()` 写进一个 `Arc<AtomicU64>`，`ControllerPipeline` 持有它并读快照。在 `app.rs` 的 `pump_video` 已有 `slot` 参数，新增 `incomplete: Arc<AtomicU64>`，每轮 `incomplete.store(video.incomplete_units(), Relaxed)`。

- [ ] **Step 5: 退出摘要加字段**

`app.rs::print_summary` 增加：

```text
frames incomplete: {}
recv→present     : {:.2} / {:.2} ms
present          : {:.2} / {:.2} ms
```

- [ ] **Step 6: 跑测试与整个 crate**

Run: `cargo test -p reachly-controller`
Expected: PASS。

- [ ] **Step 7: 提交**

```bash
git add crates/reachly-controller/src/pipeline.rs crates/reachly-controller/src/app.rs
git commit -m "feat(controller): measure receive-to-present and present latency"
```

---

### Task 3: 控端测量输入等待（input age）

**Files:**
- Modify: `crates/reachly-controller/src/window.rs`（`InputBuffer`、`Window::take_input_events_with_age`）
- Modify: `crates/reachly-controller/src/pipeline.rs`（`input_age` 统计 + 1 Hz 日志）
- Modify: `crates/reachly-controller/src/app.rs`（退出摘要）
- Test: `crates/reachly-controller/src/window.rs`（文件内 `mod tests`）、`pipeline.rs` 的 `mod tests`

**Interfaces:**
- Produces:
  - `InputBuffer::take(&mut self, now: Instant) -> (Vec<InputEvent>, Option<Duration>)`：返回「最老一条待处理事件从入队到现在的时长」。
  - `Window::take_input_events_with_age(&mut self) -> (Vec<InputEvent>, Option<Duration>)`；现有 `take_input_events()` 委托给它并丢掉 age（保持旧调用方与测试不动）。
  - `ControllerStats.input_age_p50_ms/p95_ms: f32`。
- Consumes: Task 2 的 `RollingStats` 用法。

- [ ] **Step 1: 写失败测试（窗口侧，纯逻辑、不 sleep）**

在 `window.rs` 的 `mod tests` 追加：

```rust
#[test]
fn the_oldest_pending_event_sets_the_batch_age() {
    let start = Instant::now();
    let mut buffer = InputBuffer::new();
    buffer.push(InputEvent::Key { scancode: 0x1e, extended: false, down: true }, start);
    buffer.push(InputEvent::Key { scancode: 0x1e, extended: false, down: false }, start);
    let (events, age) = buffer.take(start + Duration::from_millis(7));
    assert_eq!(events.len(), 2);
    assert_eq!(age, Some(Duration::from_millis(7)));
    let (_, empty) = buffer.take(start + Duration::from_millis(9));
    assert_eq!(empty, None, "an empty batch has no age");
}
```

（`InputBuffer::push` 现在没有时间参数；给 `push` 增加 `now: Instant`，调用点只有窗口过程两处与测试。）

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-controller the_oldest_pending_event -- --nocapture`
Expected: 编译失败（`take` 参数/返回值不匹配）。

- [ ] **Step 3: 实现**

`InputBuffer` 增加 `oldest_at: Option<Instant>`；`push(event, now)` 在 `oldest_at.is_none()` 时记下 `now`；`take(now)` 取出事件、算 `now - oldest_at` 并清空。`on_focus_lost` 里的 `ReleaseAll` 也用 `Instant::now()` 入队。

`Window::take_input_events_with_age` 里，指针抑制过滤后如果事件全被丢掉，age 仍然返回（那也是一段等待）；但空批次返回 `None`。

- [ ] **Step 4: pipeline 侧统计**

`Metrics` 增加 `input_age_ms: RollingStats` 与 `record_input_age(&mut self, age: Duration)`；`ControllerStats` 增加两个字段。`run_with_hooks` 改为：

```rust
let (events, age) = self.window.take_input_events_with_age();
if let Some(age) = age {
    self.metrics.record_input_age(age);
}
hooks.on_input(events);
```

1 Hz 日志加 `input_age_p50_ms` / `input_age_p95_ms`；退出摘要加 `input age : {:.2} / {:.2} ms`。

- [ ] **Step 5: 跑测试**

Run: `cargo test -p reachly-controller`
Expected: PASS。

- [ ] **Step 6: 提交**

```bash
git add crates/reachly-controller/src/window.rs crates/reachly-controller/src/pipeline.rs crates/reachly-controller/src/app.rs
git commit -m "feat(controller): measure how long input waits for the next loop"
```

---

### Task 4: 标题显示实测帧率、RTT 与直连/中继

**Files:**
- Modify: `crates/reachly-controller/src/window.rs`（`window_title` 新签名 + `TitleStats`）
- Modify: `crates/reachly-controller/src/pipeline.rs`（合并 `apply_display_title` / `apply_relay_mode` 为 `apply_title`，1 Hz 更新）
- Modify: `crates/reachly-controller/tests/control_hotkeys.rs`（现有标题断言）
- Test: `crates/reachly-controller/src/window.rs` 内与上述测试文件

**Interfaces:**
- Produces:
  - `pub struct TitleStats { pub fps: f32, pub rtt_ms: Option<f32> }`
  - `pub fn window_title(display: Option<(u8, u8)>, relay: Option<bool>, stats: Option<TitleStats>) -> Option<String>`
- Consumes: `SessionSummary.fps`（pipeline 自己算的每秒呈现数）、`SessionSummary.rtt_ms`。

- [ ] **Step 1: 写失败测试**

在 `tests/control_hotkeys.rs` 追加：

```rust
#[test]
fn the_title_appends_measured_fps_and_rtt() {
    let stats = Some(TitleStats { fps: 18.4, rtt_ms: Some(48.2) });
    assert_eq!(
        window_title(Some((1, 3)), Some(false), stats).as_deref(),
        Some("Reachly — 显示器 2/3 — 直连 — 18fps · 48ms")
    );
    assert_eq!(
        window_title(Some((1, 3)), Some(true), stats).as_deref(),
        Some("Reachly — 显示器 2/3 — 中继模式·画质已降低 — 18fps · 48ms")
    );
    assert_eq!(
        window_title(Some((1, 3)), Some(false), Some(TitleStats { fps: 0.0, rtt_ms: None })).as_deref(),
        Some("Reachly — 显示器 2/3 — 0fps"),
        "unknown RTT is omitted, not rendered as 0"
    );
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-controller the_title_appends_measured -- --nocapture`
Expected: 编译失败（签名不匹配）。

- [ ] **Step 3: 实现纯函数**

`window_title(display, relay, stats)` 先拼现有显示段与 relay 后缀，再拼 ` — {stats}`：`fps.round()` 取整（`f32::round`，非负），有 RTT 时 ` · {rtt.round()}ms`。直连（`relay == Some(false)`）且无显示器列表时也输出 `Reachly — 直连 — …`；`relay == None` 且无显示器列表时保持 `None`（回退 base title）。更新 `display_title` 的文档与旧测试。

- [ ] **Step 4: pipeline 合并标题更新**

删掉 `apply_display_title` / `apply_relay_mode`，改成 `ControllerPipeline` 持有 `title_display: Option<(u8,u8)>` 与 `title_relay: Option<bool>`，1 Hz tick 里：

```rust
let fps = presented_now.saturating_sub(presented_at_summary) as f32 / since_summary.as_secs_f32().max(f32::EPSILON);
self.apply_title(TitleStats { fps, rtt_ms: session.rtt_ms.map(|v| v as f32) });
```

`apply_title` 用新函数生成标题并 `SetWindowTextW`；`None` 时恢复 `window.base_title()`。

- [ ] **Step 5: 跑测试**

Run: `cargo test -p reachly-controller`
Expected: PASS（旧标题断言按新格式更新）。

- [ ] **Step 6: 提交**

```bash
git add crates/reachly-controller/src/window.rs crates/reachly-controller/src/pipeline.rs crates/reachly-controller/tests/control_hotkeys.rs
git commit -m "feat(controller): show measured fps, RTT and direct/relay in the title"
```

---

### Task 5: 从 TURN 派生 STUN 并传给两端

**Files:**
- Modify: `crates/reachly-client/src/config.rs`
- Modify: `deploy/reachly/README.md`（说明 coturn 兼做 STUN）
- Modify: `docs/superpowers/specs/2026-12-04-reachly-remote-desktop-design.md` §3.5（补一句派生规则）
- Test: `crates/reachly-client/src/config.rs` 内 `mod tests`

**Interfaces:**
- Produces: `Config::stun_urls(&self) -> Vec<String>`、`Config::push_stun(&self, args: &mut Vec<String>)`。
- Consumes: 现有 `turn` 字段与 `push_turn` 的位置。

- [ ] **Step 1: 写失败测试**

```rust
#[test]
fn stun_is_derived_from_the_first_udp_turn_url() {
    let mut config = Config::default();
    config.turn = "turn:1.2.3.4:3479?transport=udp,turn:5.6.7.8:3479".to_owned();
    assert_eq!(config.stun_urls(), vec!["stun:1.2.3.4:3479".to_owned()]);
}

#[test]
fn tcp_tls_and_portless_turn_urls_are_skipped_or_defaulted() {
    let mut config = Config::default();
    config.turn = "turns:1.2.3.4:5349?transport=tcp,turn:5.6.7.8?transport=udp".to_owned();
    assert_eq!(config.stun_urls(), vec!["stun:5.6.7.8:3478".to_owned()], "缺端口用 3478");
    config.turn = String::new();
    assert!(config.stun_urls().is_empty());
}

#[test]
fn both_engines_receive_the_derived_stun_url() {
    let mut config = Config::default();
    config.turn = "turn:1.2.3.4:3479".to_owned();
    let agent = config.agent_args(Path::new("id.key"), Path::new("pw.key"));
    let controller = config.controller_args("123456789");
    for argv in [agent, controller] {
        let at = argv.iter().position(|a| a == "--stun").expect("--stun is passed");
        assert_eq!(argv[at + 1], "stun:1.2.3.4:3479");
    }
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-client stun_is_derived -- --nocapture`
Expected: 编译失败（`stun_urls` 不存在）。

- [ ] **Step 3: 实现**

```rust
/// 从第一个「能回答 STUN」的 TURN 地址派生一个 STUN 地址。
/// 跳过 `turns:` 与 `?transport=tcp`：那两种端口上不保证有 UDP 监听。
pub fn stun_urls(&self) -> Vec<String> { … }
```

解析只需处理本项目允许的形态：`turn:<host>[:port][?transport=udp|tcp]`，逗号分隔多条目。host 原样保留（IPv4/域名）；缺端口补 `3478`。`push_stun` 在非空时追加 `--stun <url>`。`agent_args`/`controller_args` 里紧跟 `push_turn` 之后调用。

- [ ] **Step 4: 跑测试**

Run: `cargo test -p reachly-client`
Expected: PASS（现有 argv 精确断言同步更新）。

- [ ] **Step 5: 文档**

`deploy/reachly/README.md` 加一段：coturn 同一端口回答 STUN，客户端从 `turn=` 自动派生，不需要新配置；spec §3.5 补一句。

- [ ] **Step 6: 提交**

```bash
git add crates/reachly-client/src/config.rs deploy/reachly/README.md docs/superpowers/specs/2026-12-04-reachly-remote-desktop-design.md
git commit -m "feat(client): derive STUN from the configured TURN url"
```

---

### Task 6: 采改前基线（单机 loopback）

**Files:**
- Create: `docs/m8-evidence/baseline.md`（数据与命令）
- Create: `docs/m8-evidence/loopback-probe.ps1`（驱动脚本，参考 `docs/m6-evidence/task-13-probe.ps1`）

**Interfaces:**
- Consumes: Task 2/3/4 的新日志字段；本地 `reachly-signaling-server` 与两台引擎。
- Produces: 一份可复现的基线数字，后面 Task 9 与它对比。

- [ ] **Step 1: 构建**

Run:
```powershell
$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"
cargo build -p reachly-agent -p reachly-controller -p reachly-signaling-server
```
Expected: 成功。

- [ ] **Step 2: 起本地信令 + 两端**

```powershell
# 三个独立后台任务
target\debug\reachly-signaling-server.exe
target\debug\reachly-agent.exe --url ws://127.0.0.1:8080/ws --password 12345678 --events
target\debug\reachly-controller.exe --url ws://127.0.0.1:8080/ws --target <agent 的 9 位 ID> --password 12345678
```

- [ ] **Step 3: 用脚本制造 60 秒真实输入**

`loopback-probe.ps1`：找到 controller 窗口，`SetForegroundWindow`，然后每 16 ms 用 `SendInput` 在窗口内画一个 200×200 的方波轨迹，持续 60 秒；结束时关闭窗口。脚本只调用 Win32，不引入依赖。

- [ ] **Step 4: 收集**

把 controller 的最后一条 1 Hz 行与退出摘要里的 `input_age` / `recv→present` / `present` / 实测 fps 抄进 `docs/m8-evidence/baseline.md`，并附完整日志路径。

- [ ] **Step 5: 提交**

```bash
git add docs/m8-evidence/
git commit -m "docs(m8): record the pre-change loopback baseline"
```

---

### Task 7: 控端 waitable swapchain + 消息等待

**Files:**
- Modify: `crates/reachly-controller/src/renderer.rs`
- Modify: `crates/reachly-controller/src/window.rs`
- Modify: `crates/reachly-controller/src/pipeline.rs`
- Test: `crates/reachly-controller/src/pipeline.rs`、`window.rs` 的纯逻辑测试

**Interfaces:**
- Produces:
  - `RenderTarget::frame_latency_handle(&self) -> Option<HANDLE>`
  - `RenderTarget::uses_waitable_swapchain(&self) -> bool`
  - `Window::wait_for_messages(&self, timeout: Duration)`
  - `pub const WM_APP_FRAME_READY: u32`
  - `LatestSlot::set_wake_hwnd(&self, hwnd: HWND)`（存 `AtomicIsize`，`store` 后 `PostMessageW`）
- Consumes: Task 2/3 的指标；现有 `idle_delay` 的调用点。

- [ ] **Step 1: 写失败测试（纯决策函数）**

把「这一轮该等什么」抽成纯函数并在 `pipeline.rs` 测试：

```rust
#[derive(Debug, PartialEq, Eq)]
enum WaitPlan { FrameLatency, Messages, None }

fn wait_plan(minimized: bool, frame_pending: bool, waitable: bool) -> WaitPlan { … }

#[test]
fn the_wait_plan_prefers_the_frame_latency_handle_only_before_a_present() {
    assert_eq!(wait_plan(false, true, true), WaitPlan::FrameLatency);
    assert_eq!(wait_plan(false, false, true), WaitPlan::Messages);
    assert_eq!(wait_plan(true, true, true), WaitPlan::Messages, "最小化时没有 Present");
    assert_eq!(wait_plan(false, true, false), WaitPlan::None, "降级路径不等待");
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-controller the_wait_plan -- --nocapture`
Expected: 编译失败。

- [ ] **Step 3: renderer**

- `create_swapchain` 的 `Flags` 改为 `DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32`；创建成功后 `swapchain.cast::<IDXGISwapChain2>()?.SetMaximumFrameLatency(1)`；句柄用 `GetFrameLatencyWaitableObject()` 取一次并缓存。任何一步失败都退回 `Flags = 0` + `Present(1, 0)`，并 `info!` 一条降级日志。
- `present_nv12_visible`：waitable 时先 `WaitForSingleObject(handle, 100)`（结果超时照常 Present 并计数），再 `Present(0, 0)`；否则保持 `Present(1, 0)`。
- `resize` 后句柄仍然有效（同一交换链对象），若实现成重建交换链则必须重新取句柄——写成注释钉住。

- [ ] **Step 4: window / pipeline**

- `Window::wait_for_messages(timeout)`：`MsgWaitForMultipleObjectsEx(None, timeout_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE)`。
- pipeline 循环：去掉 `idle_delay` 的 `sleep`，改为按 `wait_plan` 等待；`LatestSlot` 的 `set_wake_hwnd(hwnd)` 在 `ControllerPipeline::new` 里设置，`store` 后 `PostMessageW(hwnd, WM_APP_FRAME_READY, 0, 0)`（`wake_hwnd == 0` 时跳过，测试用）。
- 等待超时 100 ms；`stream_ended`/关窗最长 100 ms 内被检查到。
- `WM_APP_FRAME_READY` 在窗口过程里落到 `DefWindowProcW`（什么都不做）。

- [ ] **Step 5: 跑测试 + 手工 smoke**

Run: `cargo test -p reachly-controller`
Expected: PASS。
手工：`cargo run -p reachly-controller --bin render_probe`，窗口可缩放、可关闭，日志无 `waitable unavailable`（或明确看到降级原因）。

- [ ] **Step 6: 提交**

```bash
git add crates/reachly-controller/src/renderer.rs crates/reachly-controller/src/window.rs crates/reachly-controller/src/pipeline.rs
git commit -m "perf(controller): present without blocking on vsync and wait on messages"
```

---

### Task 8: 受控端采集线程按事件唤醒

**Files:**
- Modify: `crates/reachly-capture-win/src/channel.rs`
- Modify: `crates/reachly-capture-win/src/wgc.rs`（`CaptureSource::next_frame` 所在的 `FrameSource` 实现）
- Modify: `crates/reachly-agent/src/pipeline.rs`（编码循环与 `FrameSource` trait）
- Test: `crates/reachly-capture-win/src/channel.rs` 内；`crates/reachly-agent/tests/pipeline_drop.rs` 现有用例保持绿

**Interfaces:**
- Produces:
  - `LatestReceiver::wait_timeout(&self, timeout: Duration) -> bool`（`true` 表示可能已有值；超时/关闭返回 `false`；关闭后立即返回）。
  - `LatestSender::close_and_notify(&self)`（或 `close()` 内部 `notify_all`）。
  - `FrameSource::wait_frame(&mut self, timeout: Duration)`（默认空实现）。
- Consumes: `AgentPipeline::stop` 的现有 `stop` 标志与 `unpark`。

- [ ] **Step 1: 写失败测试（channel）**

```rust
#[test]
fn wait_timeout_returns_when_a_frame_arrives() {
    use std::sync::Arc;
    use std::time::Duration;
    let (tx, rx) = latest::<u32>();
    let rx = Arc::new(rx);
    let waiter = {
        let rx = Arc::clone(&rx);
        std::thread::spawn(move || rx.wait_timeout(Duration::from_secs(5)))
    };
    std::thread::sleep(Duration::from_millis(20)); // 让等待方先进入 condvar
    tx.send(7).expect("send must not fail while the receiver is alive");
    assert!(waiter.join().expect("waiter thread must not panic"));
    assert_eq!(rx.try_recv(), Some(7));
}

#[test]
fn wait_timeout_returns_immediately_after_close() {
    let (tx, rx) = latest::<u32>();
    tx.close_and_notify();
    assert!(!rx.wait_timeout(Duration::from_secs(5)), "closed is not a value");
}
```

（这两个测试依赖真实线程同步，`sleep(20ms)` 只用于让等待方进入 condvar；断言不依赖精确时序。）

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p reachly-capture-win wait_timeout -- --nocapture`
Expected: 编译失败。

- [ ] **Step 3: 实现 channel**

`Slot<T>` 增加 `Condvar`；`send` 在锁内赋值后 `notify_one`（注意：先释放锁再 notify 也可，但要在同一个状态上）；`wait_timeout` 用 `condvar.wait_timeout_while` 等「有值或 closed」。`close` 里 `notify_all`。`Drop for LatestReceiver` 保持关闭并通知。

- [ ] **Step 4: 接进采集与编码循环**

- `CaptureSource::next_frame` 不变（仍 `try_recv`）。
- 新增 `CaptureSource::wait_frame(&mut self, timeout)`：`self.receiver.wait_timeout(timeout)`；`SwitchableSource` 转发给当前源。
- `run_pipeline_with_overrides` 的 `Ok(None)` 分支改成 `source.wait_frame(IDLE_PACING)`，`IDLE_PACING` 从 1 ms 改成 50 ms（名字与文档同步改：它现在是上限不是周期）。
- `AgentPipeline::stop` 之后调用 `source.close_and_notify()`（或通过 `FrameSource::stop_waiting()` 默认空实现），避免等满 50 ms。

- [ ] **Step 5: 跑测试**

Run: `cargo test -p reachly-capture-win -p reachly-agent`
Expected: PASS（含现有 `pipeline_drop` / `static_scene` 用例）。

- [ ] **Step 6: 提交**

```bash
git add crates/reachly-capture-win/src/channel.rs crates/reachly-capture-win/src/wgc.rs crates/reachly-agent/src/pipeline.rs
git commit -m "perf(capture): wake the encode thread on frame arrival instead of a 1 ms poll"
```

---

### Task 9: 采改后数据并写验收

**Files:**
- Modify: `docs/m8-evidence/baseline.md`（追加 after 段）
- Create: `docs/m8-acceptance.md`

**Interfaces:**
- Consumes: Task 6 的脚本与步骤，Task 7/8 的改动。

- [ ] **Step 1: 重建并重跑 Task 6 的同一脚本**

Run: 同 Task 6 Step 1–3。
Expected: 新日志里 `input_age` p95 ≤ 1 ms（若未达到，记录原因而不是改口径）。

- [ ] **Step 2: 两条网络实测**

- 中继：用户两台机器（或本机 + 远端）用正式服务器跑 60 秒，记录 `relay=true`、RTT、fps。
- 直连：同一次连接等 ICE 完成，确认标题出现「直连」、日志 `relay=false`；打不通就记录候选类型并确认回退正常。

- [ ] **Step 3: 写 `docs/m8-acceptance.md`**

结构照 `docs/m7-acceptance.md`：改前/改后表（`input_age`、`recv→present`、`present`、fps、RTT、relay）；命令与日志路径；未覆盖项（真机直连、第二台机器）。

- [ ] **Step 4: 跑三条门禁**

Run:
```powershell
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
Expected: 全绿。

- [ ] **Step 5: 提交**

```bash
git add docs/m8-evidence/ docs/m8-acceptance.md
git commit -m "docs(m8): record the latency acceptance and before/after numbers"
```
