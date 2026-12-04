# Reachly M2 — 画面通路 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 局域网内两台机器（本轮先同机回环）跑通「受控端采集 → GPU 转换 → H.264 编码 → WebRTC 发送 → 控端接收 → 解码 → D3D11 窗口显示实时画面」，即 spec §8 的 M2 验收标准。

**Architecture:** 新增 `reachly-transport`（webrtc 0.21 / rtc 0.21 封装：H.264 视频轨收发、trait 抽象、可 fake）、`reachly-session`（信令 ↔ 传输的鉴权与 SDP 协商状态机，纯逻辑 + 可测）、`reachly-decode-win`（Media Foundation H.264 解码，硬解优先、软解降级）。受控端与控端各自是「lib（管线）+ bin（装配）」。**媒体发送方（受控端）出 offer，控端只做 recvonly 应答**——这是本机 spike 已验证的路径（`.superpowers/spike-h264`），M0 探针里「控端出 offer」只是当时为了验证信令转发，M2 起以本节为准，并同步改 spec §4.1。

**Tech Stack:** Rust edition 2024（stable 1.100.1，`x86_64-pc-windows-gnu`）；webrtc 0.21.2 + rtc 0.21.2（`crypto-ring`、`runtime-tokio` 默认特性）；tokio 1.x；windows 0.101（WGC/MF/D3D11/DXGI）；已存在的 `reachly-capture-win`、`reachly-encode-win`、`reachly-signaling`、`reachly-protocol`。

**Spec:** `docs/superpowers/specs/2026-12-04-reachly-remote-desktop-design.md`（§3.2–3.7、§4.1–4.3、§5、§7.1–7.2、§8 里程碑 M2）

## Global Constraints

以下约束对**每个任务**都生效，不再逐条重复：

- `cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 三条全绿才算完成。
- 本机构建环境（**已就绪**，勿重装）：Rust 1.100.1 在 `C:\Users\huage\.cargo\bin`；MinGW-w64 GCC 16.2 + binutils 在 `C:\msys64\mingw64\bin`。Task 0 完成后，把这两个目录放进 PATH 即可 `cargo build`，不再需要任何环境变量覆盖：
  `$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"`
  （Task 0 之前，仓库 `.cargo/config.toml` 的 linker 指向本机不存在的 `D:/...`，需要临时用 `$env:CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER` 覆盖。）
- 非测试代码禁止 `unwrap()` / `expect()`；测试禁止 `sleep` 等待时序（用 `tokio::time::timeout`）。
- `unsafe` 只出现在 `*-win` crate，且每块配 `// SAFETY:` 说明成立理由。
- 画面路径禁止 GPU → CPU → GPU 回读；解码输出必须是 D3D11 纹理。软解降级路径必须显式标注并在 UI/日志上报。
- 帧传递「最新值生效」：容量 1 的 `watch`/`try_send`，满即丢，禁止阻塞采集或渲染线程；丢帧计数进统计。
- 采集/编码/解码线程内禁止阻塞 IO 与逐帧日志；打点用内存计数器，每 N 帧或每秒汇总一次。
- CPU 密集任务不得占 tokio worker：采集、转换、编码、解码各自独立线程；tokio 只负责网络与编排。
- 协议不新增对外流量；`protocol_version` 保持 1（M2 不新增/不修改信令消息）。
- 依赖一律 `default-features = false` 起步；新增依赖在提交信息里写理由；禁止 GPL/AGPL。
- 提交遵循 Conventional Commits，一次提交一件事；文档与代码不一致时同一提交内改文档。

## Review Focus

下面五类输入/故障没有现成测试覆盖，但最可能让用户觉得「这软件坏了」；每个都要落到所属任务的测试里：

1. **显示器/分辨率在会话中途变化**：WGC 重建后编码器尺寸变了 → 控端解码器必须能重配，且窗口不能黑屏不恢复（Task 4/6 的分辨率变化测试）。
2. **接收端落后（弱机或高码率）**：绝不能堆帧导致延迟累积或 RSS 增长；丢帧后画面要在有限时间内恢复（Task 2 的 latest-wins 测试、Task 6 的丢帧计数）。
3. **窗口被拖动/缩放/最小化**：swapchain 必须重建，恢复后画面正常、不泄漏 COM 资源（Task 5 的尺寸变化测试 + 手动冒烟）。
4. **对端突然断开或信令掉线**：不得 panic；窗口提示断开、资源释放、进程可正常退出（Task 3 的 state machine 测试、Task 7 的关闭路径）。
5. **H.264 AU 分片边界**：大于 MTU 的 NAL 必须正确分片并在接收端重组，重组结果与发送端 AU 逐字节一致（Task 2 的大 AU 往返测试）。

---

## File Structure

```
crates/
├─ reachly-transport/            # 新：WebRTC 封装（不依赖 signaling，只依赖 protocol）
│  ├─ Cargo.toml
│  └─ src/
│     ├─ lib.rs                  # Transport trait、事件、错误重导出、配置
│     ├─ error.rs                # TransportError
│     ├─ config.rs               # PeerConfig、编解码常量（H264 PT=102、90kHz）
│     ├─ peer.rs                 # WebrtcTransport：PeerConnectionBuilder、offer/answer、ICE
│     ├─ video.rs                # VideoSender / VideoReceiver、latest-wins 槽
│     ├─ au.rs                   # H264 RTP → Annex-B AU 组装（纯逻辑，可测）
│     └─ fake.rs                 # cfg(test) 用 fake（session 测试复用；用 feature "fake"）
├─ reachly-session/              # 新：信令 ↔ 传输 的协商状态机（纯逻辑，不碰 IO）
│  ├─ Cargo.toml
│  └─ src/
│     ├─ lib.rs
│     ├─ error.rs                # SessionError
│     ├─ controller.rs           # 控端：ConnectRequest → AuthResponse → 应答 SDP
│     ├─ agent.rs                # 受控端：校验挑战 → AuthResult → 出 offer
│     └─ config.rs               # SessionConfig、超时预算
├─ reachly-decode-win/           # 新：MF H.264 解码 → D3D11 纹理
│  ├─ Cargo.toml
│  └─ src/
│     ├─ lib.rs
│     ├─ error.rs                # DecodeError
│     ├─ mft.rs                  # 解码器枚举/配置/ProcessInput/ProcessOutput
│     ├─ texture.rs              # DXGI surface buffer ↔ ID3D11Texture2D
│     └─ annexb.rs               # Annex-B → MF sample（纯逻辑）
├─ reachly-controller/           # 新：控端（lib + bin）
│  ├─ Cargo.toml
│  └─ src/
│     ├─ lib.rs
│     ├─ window.rs               # Win32 窗口与消息循环
│     ├─ renderer.rs             # D3D11 设备、swapchain、NV12→RGB 着色器、比例保持
│     ├─ pipeline.rs             # RTP→解码→最新帧槽→渲染 的线程编排
│     ├─ stats.rs                # 计数器 + 每秒汇总
│     └─ main.rs                 # 装配：参数、日志、启动
├─ reachly-agent/                # 新：受控端（lib + bin）
│  ├─ Cargo.toml
│  └─ src/
│     ├─ lib.rs
│     ├─ pipeline.rs             # 采集→转换→编码→发送 的线程编排与丢帧语义
│     ├─ stats.rs
│     └─ main.rs                 # 装配
└─ （现有 crates 保持不变；M2 不修改 capture/encode 的行为，只消费其公开 API）
docs/
├─ m2-acceptance.md              # 验收记录（Task 8）
└─ superpowers/specs/…           # §4.1 补「发送方出 offer」、§3.1/§3.5 补 transport/session 边界
```

依赖方向（更新后的 AGENTS.md §2 需同步）：

```
reachly-controller ──► decode-win, transport, session, signaling, protocol
reachly-agent      ──► capture-win, encode-win, transport, session, signaling, protocol
reachly-session    ──► transport, signaling, protocol
reachly-transport  ──► protocol（不得依赖 capture/encode/decode/input/signaling）
reachly-*-win      ──► windows crates, protocol（不得依赖 transport/session）
```

---

### Task 0: 构建配置可移植化 + 基线三连绿

**Files:**
- Modify: `Cargo.toml`（workspace dependencies 增加 `webrtc`、`rtc`、`async-trait`）
- Modify: `.cargo/config.toml`、`.cargo/linker-mingw.cmd`
- Modify: `AGENTS.md`（§2 目录边界增加 transport/session；补充构建前置说明）

**Interfaces:**
- Consumes: 无
- Produces: `webrtc = "0.21"`、`rtc = "0.21"`、`async-trait = "0.1"` 三个 workspace 依赖；可在任意机器用 `cargo build` 直接构建的 linker 配置

- [ ] **Step 1: 让 linker 配置可移植（已实测验证）**

实测结论（本机 rustc 1.100.1）：
1. cargo 的 `linker` **支持相对路径**，且按工作区根解析（从子目录跑 `cargo build --manifest-path` 也成立）；
2. 但 rustc 会**按可执行文件名推断 linker flavor**——脚本名叫 `link.cmd` 会被当成 MSVC 的 `link.exe`，从而收到 `--high-entropy-va`/`--nxcompat` 这类 MSVC 参数并报错。名字必须像 gcc（例如 `mingw-gcc.cmd`），实测通过；
3. `x86_64-pc-windows-gnu` 下 rustc 自带的 `rust-lld` 能处理绝大多数链接，但 `windows` crate 仍需要 PATH 上有 `dlltool`（binutils）。

因此把脚本改名并让配置用相对路径，两台机器都不再依赖绝对路径：

```powershell
git mv .cargo/linker-mingw.cmd .cargo/mingw-gcc.cmd
```

```ini
# .cargo/config.toml
[target.x86_64-pc-windows-gnu]
# 相对工作区根解析；脚本自行探测 MinGW 目录并补齐 PATH。
# 名字必须形如 *-gcc.cmd：rustc 按文件名推断 linker flavor，含 "link" 会被当成 MSVC link.exe。
linker = ".cargo/mingw-gcc.cmd"
```

```bat
@echo off
rem Rust x86_64-pc-windows-gnu linker wrapper（探测本机 MinGW-w64，补齐 PATH 后转发）。
rem 名字必须像 gcc：rustc 按文件名推断 linker flavor。
setlocal
for %%D in (
  "C:\msys64\mingw64\bin"
  "%USERPROFILE%\winlibs\mingw64\bin"
  "C:\Program Files\WinLibs\mingw64\bin"
  "D:\software\miniconda3\envs\led-demand-forecast\Library\bin"
) do (
  if exist "%%~D\x86_64-w64-mingw32-gcc.exe" (
    set "MINGW=%%~D"
    goto :found
  )
)
echo [mingw-gcc] 找不到 x86_64-w64-mingw32-gcc.exe。请安装 MinGW-w64（含 binutils 的 dlltool）， 1>&2
echo [mingw-gcc] 或把它的 bin 目录加进本脚本的候选列表。 1>&2
exit /b 1
:found
set "PATH=%MINGW%;%PATH%"
"%MINGW%\x86_64-w64-mingw32-gcc.exe" %*
exit /b %ERRORLEVEL%
```

验证：
```powershell
$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"
cargo clean; cargo build --workspace --all-targets   # 必须成功，且不依赖任何 CARGO_* 环境变量
```

- [ ] **Step 2: 加入 workspace 依赖**

```toml
# Cargo.toml [workspace.dependencies] 追加
# 依赖理由：spec §3.5 选定 webrtc-rs 作为 WebRTC 实现；0.21 是当前稳定版，
# 异步层 webrtc + sans-IO 核心 rtc 必须同版本，media/rtp 类型从 rtc 取。
webrtc = { version = "0.21", default-features = false, features = ["runtime-tokio", "crypto-ring"] }
rtc = { version = "0.21", default-features = false, features = ["crypto-ring"] }
# 依赖理由：Transport trait 需要 async fn，trait object 化要求 async-trait。
async-trait = "0.1"
```

- [ ] **Step 3: 跑基线三连**

```powershell
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```
Expected: 全绿；测试数 111（M1 结束时基线）。

- [ ] **Step 4: 提交**

```bash
git add Cargo.toml .cargo AGENTS.md
git commit -m "chore(build): make the gnu linker config portable and add webrtc deps"
```

---

### Task 1: `reachly-transport` 骨架——H.264 视频轨与连接

**Files:**
- Create: `crates/reachly-transport/Cargo.toml`
- Create: `crates/reachly-transport/src/lib.rs`、`config.rs`、`error.rs`、`peer.rs`
- Create: `crates/reachly-transport/tests/peer_loopback.rs`

**Interfaces:**
- Consumes: `webrtc`、`rtc`、`tokio`、`tracing`、`thiserror`
- Produces:
  - `PeerConfig { pub udp_addrs: Vec<String>, pub ice_servers: Vec<String> }`，`Default` = `{"0.0.0.0:0"}`, 空 ICE 服务器（局域网 host candidate）
  - `TransportEvent { Connected, Disconnected, Failed(String), LocalCandidate(LocalCandidate), RemoteTrackOpened }`
  - `LocalCandidate { pub candidate: String, pub sdp_mid: Option<String>, pub sdp_mline_index: Option<u16> }`
  - `WebrtcTransport::offerer(config) -> Result<(Arc<WebrtcTransport>, VideoSender), TransportError>`（受控端：加 H.264 发送轨）
  - `WebrtcTransport::answerer(config) -> Result<Arc<WebrtcTransport>, TransportError>`（控端：加 recvonly 视频 transceiver）
  - `WebrtcTransport::create_offer() -> Result<String, TransportError>`、`accept_offer(&str) -> Result<String, TransportError>`、`accept_answer(&str) -> Result<(), TransportError>`
  - `WebrtcTransport::add_remote_candidate(&LocalCandidate) -> Result<(), TransportError>`
  - `WebrtcTransport::events() -> broadcast::Receiver<TransportEvent>`
  - `WebrtcTransport::close() -> Result<(), TransportError>`

**关键实现要点（spike 已验证，照抄 API）：**
- `MediaEngine::default()` 是空的，必须显式 `register_codec(h264, RtpCodecKind::Video)`，PT=102、clock_rate=90000、`packetization-mode=1`。
- `register_default_interceptors(Registry::new(), &mut media_engine)` 要加（NACK/TWCC）。
- `PeerConnectionBuilder::new().with_configuration(RTCConfigurationBuilder::new().build()).with_media_engine(..).with_interceptor_registry(..).with_handler(..).with_runtime(default_runtime()).with_udp_addrs(..).build().await`。
- 事件通过实现 `PeerConnectionEventHandler`（async trait，全默认实现）收集到 `tokio::sync::broadcast`。
- **非 trickle**：`create_offer` + `set_local_description` 后等 `RTCIceGatheringState::Complete`，再取 `local_description().sdp` 返回；`add_remote_candidate` 保留但 M2 不会被调用（M5 打洞时启用）。等待用 `tokio::time::timeout(5s)`。
- 控端 `answerer` 必须先 `add_transceiver_from_kind(Video, Recvonly)` 再 `set_remote_description`。
- `on_track` 只在**第一个 RTP 包到达**时触发；控端不能阻塞等 track 才开始跑（Task 6 处理）。

- [ ] **Step 1: 写失败的连接测试**

`tests/peer_loopback.rs`：

```rust
use std::time::Duration;
use reachly_transport::{LocalCandidate, TransportEvent, WebrtcTransport};

#[tokio::test(flavor = "multi_thread")]
async fn loopback_peers_connect_and_negotiate_h264() {
    let (sender, _video) = WebrtcTransport::offerer(Default::default()).await.unwrap();
    let receiver = WebrtcTransport::answerer(Default::default()).await.unwrap();
    let mut receiver_events = receiver.events();
    let mut sender_events = sender.events();

    let offer = sender.create_offer().await.unwrap();
    let answer = receiver.accept_offer(&offer).await.unwrap();
    sender.accept_answer(&answer).await.unwrap();

    async fn wait_connected(
        rx: &mut tokio::sync::broadcast::Receiver<TransportEvent>,
    ) -> TransportEvent {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let event = tokio::time::timeout_at(deadline, rx.recv())
                .await
                .expect("no transport event before the deadline")
                .expect("transport event channel closed");
            if matches!(event, TransportEvent::Connected) {
                return event;
            }
        }
    }

    tokio::join!(wait_connected(&mut sender_events), wait_connected(&mut receiver_events));
}

#[test]
fn local_candidate_carries_mid_and_index() {
    let c = LocalCandidate { candidate: "candidate:1 1 udp 2130706431 127.0.0.1 5000 typ host".into(), sdp_mid: Some("0".into()), sdp_mline_index: Some(0) };
    assert_eq!(c.sdp_mid.as_deref(), Some("0"));
    assert_eq!(c.sdp_mline_index, Some(0));
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p reachly-transport --test peer_loopback`
Expected: 编译失败，crate 不存在

- [ ] **Step 3: 实现 config/error/lib（先只放类型与常量）**

`config.rs` 里固定 `pub const H264_PAYLOAD_TYPE: u8 = 102;`、`pub const H264_CLOCK_RATE: u32 = 90_000;`、`pub const H264_SDP_FMTP: &str = "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f";`。`error.rs` 用 `thiserror` 定义 `TransportError`（`Build`、`Offer`、`Answer`、`Ice`、`Closed`、`Timeout`）。`lib.rs` 导出类型并声明 trait：

```rust
#[async_trait::async_trait]
pub trait Transport: Send + Sync {
    async fn create_offer(&self) -> Result<String, TransportError>;
    async fn accept_offer(&self, sdp: &str) -> Result<String, TransportError>;
    async fn accept_answer(&self, sdp: &str) -> Result<(), TransportError>;
    async fn add_remote_candidate(&self, candidate: &LocalCandidate) -> Result<(), TransportError>;
    fn events(&self) -> tokio::sync::broadcast::Receiver<TransportEvent>;
    async fn close(&self) -> Result<(), TransportError>;
}
```

- [ ] **Step 4: 实现 `peer.rs`（PeerConnectionBuilder + 事件转发 + gather 等待）**

要点：handler 持有 `broadcast::Sender<TransportEvent>`；`on_ice_candidate` 把 `event.candidate.to_string()` + mid/index 转成 `LocalCandidate`；`on_connection_state_change` 映射 `Connected/Disconnected/Failed`；`on_track` 发 `RemoteTrackOpened` 并把 `Arc<dyn TrackRemote>` 存进 `Mutex<Option<...>>` 供 Task 2 取用。

- [ ] **Step 5: 运行测试确认通过**

Run: `cargo test -p reachly-transport`
Expected: 两个测试 PASS；控制台可见 `Connected` 在 1s 内发生（loopback 实测 ~220ms）

- [ ] **Step 6: 提交**

```bash
git add crates/reachly-transport
git commit -m "feat(transport): add webrtc peer wrapper with h264 video track"
```

---

### Task 2: H.264 RTP 发送与接收（AU 组装 + 最新帧语义）

**Files:**
- Create: `crates/reachly-transport/src/video.rs`、`src/au.rs`
- Modify: `crates/reachly-transport/src/lib.rs`、`peer.rs`
- Create: `crates/reachly-transport/tests/video_roundtrip.rs`

**Interfaces:**
- Consumes: Task 1 的 `WebrtcTransport`、`TrackLocalStaticSample`、`Arc<dyn TrackRemote>`
- Produces:
  - `VideoSender::send_access_unit(&self, au: &[u8], duration: Duration) -> Result<(), TransportError>`
  - `VideoSender::negotiated_payload_type(&self) -> Result<u8, TransportError>`（内部缓存：协商后从 `sender.get_parameters()` 取一次）
  - `VideoReceiver::recv(&mut self) -> Option<Arc<AccessUnit>>`（最新值语义，永不阻塞采集/网络任务超过一次 waker 唤醒）
  - `AccessUnit { pub data: Vec<u8>, pub received_at: Instant }`
  - `AuAssembler::push(&mut self, packet: rtp::Packet) -> Option<Vec<u8>>`（纯逻辑：按 timestamp 分组、marker 位结束、缺包则丢弃当前 AU 并计数）

**关键实现要点：**
- 发送：`write_sample(ssrc, payload_type, &Sample{ data, duration, ..Sample::new(Instant::now()) }, &[])`。**PT 必须用协商后的值**；spike 证明 PT 不匹配时只打 error 日志、不返回错误，所以必须先 `get_parameters()` 再发。
- 接收：spawn 一个 task 跑 `track.poll()`，每包交给 `AuAssembler`；组装好的 AU 用 `watch::Sender<Option<Arc<AccessUnit>>>` 覆盖写（容量 1，天然 latest-wins），跳过 `SampleBuilder`（它固定滞后一帧 ~16ms，spike 实测 40 进 39 出）。
- 丢帧计数：`AtomicU64` 记录「组装失败/覆盖未消费」。

- [ ] **Step 1: 写失败的往返测试**

`tests/video_roundtrip.rs`：起 offerer + answerer，交换 SDP，等 Connected；发送 30 个合成 AU（含 3 个 >1200 字节的大 AU，用来覆盖 FU-A 分片）；断言接收端拿到的 AU 数与内容一致（大 AU 逐字节相等，普通 AU 至少 NAL 头正确）。

```rust
async fn send_and_receive(aus: Vec<Vec<u8>>) { /* 起两端、连接、发送、收 30 个 */ }
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p reachly-transport --test video_roundtrip`
Expected: 编译失败（`VideoSender` 不存在）

- [ ] **Step 3: 实现 `au.rs`（纯逻辑，先写单测）**

单测覆盖：单包 AU、多包 AU、marker 结束、timestamp 变化时丢弃未完成 AU、乱序包导致丢弃并计数。用 `rtp::Packet` 手工构造。

- [ ] **Step 4: 实现 `video.rs`**

- [ ] **Step 5: 运行全部 transport 测试**

Run: `cargo test -p reachly-transport`
Expected: 全 PASS；往返测试在 10s 内完成

- [ ] **Step 6: 提交**

```bash
git add crates/reachly-transport
git commit -m "feat(transport): send and receive h264 access units with latest-wins delivery"
```

---

### Task 3: `reachly-session`——鉴权与 SDP 协商

**Files:**
- Create: `crates/reachly-session/Cargo.toml`、`src/{lib,error,config,controller,agent}.rs`
- Create: `crates/reachly-session/tests/{controller_flow,agent_flow}.rs`

**Interfaces:**
- Consumes: `reachly-protocol`（Envelope/identity）、`reachly-signaling`（SignalingClient）、`reachly-transport`（`Transport` trait）
- Produces:
  - `ControllerSession::connect(url, target, password) -> Result<Self, SessionError>`
  - `ControllerSession::negotiate(&mut self) -> Result<(), SessionError>`（ConnectRequest → ConnectResponse → 用自己的 nonce 算 HMAC → AuthResponse → 等 Answer → 等 Connected）
  - `ControllerSession::transport(&self) -> Arc<dyn Transport>`、`video(&self) -> VideoReceiver`
  - `AgentSession::register(url, identity, password) -> Result<Self, SessionError>`
  - `AgentSession::accept_one(&mut self) -> Result<Option<AcceptedSession>, SessionError>`（等 AuthChallenge → 校验 → AuthResult → 等 Offer → answer → 等 Connected）
  - `AcceptedSession { pub session_id: String, pub video_sender: VideoSender }`
  - `SessionConfig { pub handshake_timeout: Duration, pub connect_timeout: Duration }`，默认 5s / 15s

**协议语义（M0 已实现，不得改动消息）：**
- 受控端注册；控端**不注册**，第一条非注册消息即固定为 controller。
- 控端在 `ConnectRequest` 里带 CSPRNG 一次性 nonce；服务端原样放进 `AuthChallenge`；两端用 `proof = HMAC-SHA256(password, session_id || 0x00 || nonce)`。
- 鉴权通过后：**受控端出 offer**（视频 sendonly），控端回 answer（recvonly）。SDP/ICE 都走已有 `SessionDescription` / `IceCandidate` 消息。

- [ ] **Step 1: 写两个角色失败的状态机测试（用 fake transport + 脚本化 Envelope）**

`tests/controller_flow.rs`：喂 `ConnectResponse{ok:true, session_id:"sess-1"}` → `AuthResult{ok:true}` → `SessionDescription{Offer}`，断言产出的消息序列是 `ConnectRequest` → `AuthResponse` → `SessionDescription{Answer}`，且 session_id 一致；错误密码时断言返回 `SessionError::AuthRejected` 且不发 Answer。

`tests/agent_flow.rs`：喂 `AuthChallenge` 与正确/错误密码对应的 `AuthResponse.proof`，断言 `AuthResult{ok}` 取值正确；喂 Offer 后断言产出 Answer，且 Answer 的 session_id 与挑战一致。

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p reachly-session`
Expected: 编译失败

- [ ] **Step 3: 实现状态机（纯逻辑，不引用 webrtc 类型）**

状态机输入是 `Envelope`，输出是 `Vec<Action>`：

```rust
pub enum Action {
    Send(Envelope),
    CreateOffer { session_id: String },
    AcceptOffer { session_id: String, sdp: String },
    AcceptAnswer { sdp: String },
    Connected { session_id: String },
    Reject { reason: String },
}
```

`WebrtcTransport` 的调用方（Task 4 的 session 集成层，或 bin）负责把 `Action` 映射成 transport 方法。这样状态机可以在没有网络、没有 webrtc 的情况下测。

- [ ] **Step 4: 运行测试通过 + 提交**

```bash
cargo test -p reachly-session
git add crates/reachly-session
git commit -m "feat(session): add agent and controller handshake state machines"
```

---

### Task 4: `reachly-decode-win`——H.264 解码到 D3D11 纹理

**Files:**
- Create: `crates/reachly-decode-win/Cargo.toml`、`src/{lib,error,mft,texture,annexb}.rs`
- Create: `crates/reachly-decode-win/tests/annexb_and_config.rs`

**Interfaces:**
- Consumes: `windows` 0.101（`Win32_Media_MediaFoundation`、`Win32_Graphics_Direct3D11`、`Win32_Graphics_Dxgi`）、Task 2 的 Annex-B AU
- Produces:
  - `H264Decoder::new(device: &ID3D11Device, config: DecoderConfig) -> Result<Self, DecodeError>`
  - `H264Decoder::decode(&mut self, au: &[u8]) -> Result<Option<DecodedFrame>, DecodeError>`
  - `DecodedFrame { pub texture: ID3D11Texture2D, pub width: u32, pub height: u32, pub backend: DecoderBackend }`
  - `DecoderBackend { Hardware, Software }`
  - `DecoderConfig { pub prefer_hardware: bool }`
  - `annexb::split_annex_b(&[u8]) -> Result<Vec<&[u8]>, DecodeError>`（纯逻辑，可测）

**关键实现要点：**
- 用 `MFTEnumEx` 枚举 `MFVideoFormat_H264` 且 `MF_SA_D3D11_AWARE` 的解码 MFT；优先硬解。
- 硬解：`IMFTransform::ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, device_manager)`；输入 `IMFSample`（Annex-B 全 AU 一个 sample），输出 `IMFSample` 的 buffer 是 DXGI surface，`MFCreateDXGISurfaceBuffer` / `IMFMediaBuffer::QueryInterface(ID3D11Texture2D)` 拿到纹理。
- 软解降级：输出 CPU 缓冲 → 创建 staging texture 上传；`backend=Software` 必须随帧上报，供 UI 显示「已降级」。
- 解码器重配：`width/height` 变化时 `ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH)` 并重建输出纹理。

- [ ] **Step 1: 写失败的纯逻辑测试**

```rust
#[test] fn splits_two_start_codes() { /* 4-byte + 3-byte 混用 */ }
#[test] fn rejects_empty_unit() { assert!(split_annex_b(&[]).is_err()); }
#[test] fn picks_hardware_when_available() { /* 传入 fake 能力表，断言选择 Hardware */ }
#[test] fn falls_back_to_software_and_flags_it() { /* 同上，断言 backend == Software */ }
```

- [ ] **Step 2: 运行确认失败 → Step 3: 实现 annexb + 配置决策（纯逻辑）→ Step 4: 实现 mft/texture（真实 MF 调用）**
- [ ] **Step 5: 加 `#[ignore]` 的真实解码测试**（需要桌面/GPU，注明前置条件；用一个内置的 1 帧 IDR 字节数组，断言输出宽高与纹理非空）
- [ ] **Step 6: 跑测试 + clippy + 提交**

```bash
cargo test -p reachly-decode-win
git add crates/reachly-decode-win
git commit -m "feat(decode): add media foundation h264 decoder with d3d11 textures"
```

---

### Task 5: `reachly-controller` 窗口与渲染

**Files:**
- Create: `crates/reachly-controller/Cargo.toml`、`src/{lib,window,renderer,stats}.rs`
- Create: `crates/reachly-controller/tests/render_math.rs`
- Create: `crates/reachly-controller/src/bin/render_probe.rs`（手动冒烟：画一个棋盘格，不依赖网络）

**Interfaces:**
- Consumes: `windows` 0.101（窗口/D3D11/DXGI/D3DCompile）
- Produces:
  - `AspectFit::compute(video: (u32,u32), client: (u32,u32)) -> Rect`（纯函数，可测：比例保持 + 居中 + 黑边）
  - `RenderTarget::new(hwnd: HWND) -> Result<Self, RenderError>`；`RenderTarget::resize(&mut self, w, h)`；`RenderTarget::present_nv12(&mut self, texture: &ID3D11Texture2D) -> Result<(), RenderError>`
  - `renderer::NV12_SHADER_HLSL: &str`（`D3DCompile` 运行时编译；失败给出可读错误）
  - 窗口：`WS_OVERLAPPEDWINDOW`，`WM_SIZE` 重建 swapchain，`WM_DESTROY` 退出循环

- [ ] **Step 1: 写 AspectFit 与着色器常量的失败测试**

```rust
#[test] fn pillarboxes_4_by_3_in_16_by_9() {
    let r = AspectFit::compute((1024, 768), (1920, 1080));
    assert_eq!(r.width, 1440); assert_eq!(r.x, 240); assert_eq!(r.height, 1080);
}
#[test] fn letterboxes_ultrawide() { /* (2560,1080) in (1920,1080) → y>0, 全宽 */ }
#[test] fn shader_declares_nv12_sampling() {
    assert!(NV12_SHADER_HLSL.contains("Texture2D<float>"));  // R8 亮度 + R8G8 色度
}
```

- [ ] **Step 2: 跑测试确认失败 → 实现 window/renderer（D3D11 设备 + flip 模型 swapchain + 两个 SRV + 全屏三角/四边形）**
- [ ] **Step 3: `render_probe` 冒烟**：`cargo run -p reachly-controller --bin render_probe` 打开窗口显示棋盘格，手动确认（记录到验收文档）
- [ ] **Step 4: 跑测试 + clippy + 提交**

```bash
git add crates/reachly-controller
git commit -m "feat(controller): add win32 window and d3d11 nv12 renderer"
```

---

### Task 6: `reachly-controller` 收流管线

**Files:**
- Create: `crates/reachly-controller/src/pipeline.rs`
- Modify: `src/lib.rs`
- Create: `crates/reachly-controller/tests/pipeline_semantics.rs`

**Interfaces:**
- Consumes: `VideoReceiver`（latest-wins）、`H264Decoder`、`RenderTarget`
- Produces:
  - `ControllerPipeline::spawn(video: VideoReceiver, hwnd: HWND) -> Result<ControllerPipeline, ...>`
  - `ControllerPipeline::stats() -> ControllerStats`
  - `ControllerStats { pub frames_presented: u64, pub frames_dropped: u64, pub decode_ms_p50: f32, pub decode_ms_p95: f32, pub backend: DecoderBackend }`

**线程模型：** 解码线程（阻塞在 `VideoReceiver::recv`，拿最新 AU → 解码 → 把纹理放进 `Arc<SwapChainFrameSlot>`）；渲染线程（窗口消息循环 + 每帧取最新纹理 → `present_nv12`，VSync）。两者之间是容量 1 的槽，渲染慢就覆盖，不排队。

- [ ] **Step 1: 写失败的槽语义测试**（不碰 GPU：把「最新帧槽」抽成泛型 `LatestSlot<T>` 并单测：写入两次只读到第二次、读到后不重复消费、计数正确）
- [ ] **Step 2: 实现 pipeline + stats，跑测试**
- [ ] **Step 3: 与 Task 5 的窗口联动冒烟**（无网络：用 render_probe 的棋盘格纹理喂槽）
- [ ] **Step 4: 提交**

```bash
git commit -m "feat(controller): add decode-to-present pipeline with latest-frame semantics"
```

---

### Task 7: `reachly-agent` 采集管线

**Files:**
- Create: `crates/reachly-agent/Cargo.toml`、`src/{lib,pipeline,stats,main}.rs`
- Create: `crates/reachly-agent/tests/pipeline_drop.rs`

**Interfaces:**
- Consumes: `reachly-capture-win::{CaptureSource, Frame}`、`reachly-encode-win::{ColorConverter, Encoder, EncoderConfig}`、`VideoSender`
- Produces:
  - `AgentPipeline::start(source, converter, encoder, sender) -> Result<AgentPipeline, PipelineError>`
  - `AgentPipeline::stats() -> AgentStats { captured, encoded, sent, dropped_before_encode, dropped_before_send, encode_ms_p50/p95 }`
  - trait 抽出：`trait FrameSource { fn next_frame(&mut self) -> Option<Frame>; }`、`trait FrameSink { fn send(&self, au: &[u8]) -> bool; }`，供测试 fake

- [ ] **Step 1: 写失败的丢帧语义测试**（fake source 产生 100 帧、fake sink 只接受 60 帧；断言 `sent == 60`、`dropped_before_send == 40`、无阻塞、无 panic）
- [ ] **Step 2: 实现三线程：采集线程（WGC 回调投递到容量 1 通道）→ 编码线程（convert+encode）→ 发送（tokio task，`try_send` 失败即丢并计数）**
- [ ] **Step 3: 跑测试 + 提交**

```bash
git commit -m "feat(agent): add capture-encode-send pipeline with drop-on-full backpressure"
```

---

### Task 8: 端到端装配、验收与文档

**Files:**
- Modify: `crates/reachly-controller/src/main.rs`、`crates/reachly-agent/src/main.rs`
- Create: `docs/m2-acceptance.md`
- Modify: `docs/superpowers/specs/2026-12-04-reachly-remote-desktop-design.md`（§3.1/§3.5/§4.1）、`AGENTS.md`（§2）

**Interfaces:**
- Consumes: 前面所有任务
- Produces: 两个可执行文件；验收记录

**CLI（受控端）：**
```
reachly-agent --url ws://127.0.0.1:8080/ws [--display 0] [--bitrate 8000000] [--password 12345678]
```
**CLI（控端）：**
```
reachly-controller --url ws://127.0.0.1:8080/ws --target 123456789 --password 12345678
```

- [ ] **Step 1: 装配两个 bin**（参数解析、tracing 初始化（`RUST_LOG`）、Ctrl-C/SIGINT 优雅退出、错误打印）
- [ ] **Step 2: 回环验收**：起 signaling-server + agent + controller，录制 20s；断言窗口有画面、`ControllerStats` 输出 fps ≥ 55、`frames_dropped` 有统计、无 panic；截图/录屏存到 `.superpowers/m2-artifacts/`
- [ ] **Step 3: 局域网验收（需用户在两台机器上执行）**：写清命令与预期，标注「本机只能验证回环」
- [ ] **Step 4: 写 `docs/m2-acceptance.md`**（环境、命令原文、原始输出、未覆盖项）
- [ ] **Step 5: 更新 spec 与 AGENTS.md**：§4.1 补「M2 起受控端出 offer」；§3.1 增加 transport/session/decode-win/agent/controller 的边界说明；AGENTS.md §2 依赖方向表同步
- [ ] **Step 6: 三连全绿 + 提交**

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
git add -A
git commit -m "feat(m2): wire agent and controller binaries for live lan screen sharing"
```

---

## Self-Review Notes

- **Spec 覆盖**：§3.5 传输 trait 化（Task 1）、§3.6 控端解码渲染（Task 4/5/6）、§3.7 输入不在 M2（不做）、§4.1 连接流程（Task 3）、§8 M2 验收（Task 8）。§5 自适应、§7.2 时钟偏移属于 M4/M5，本计划明确不做，验收文档里写清未覆盖。
- **不做的事**：键鼠注入、光标叠加、剪贴板、多显示器、TURN、NAT 打洞、码率自适应、统计浮层 UI。有想法的写进 `docs/ideas/`。
- **已知风险**：webrtc 0.21 是 2026-11-30 才发布的新 API（spike 已验证核心路径）；`on_track` 首包触发意味着「先连后发」顺序必须是控端先就绪；解码器/渲染器的真实 GPU 行为只能手动冒烟。
