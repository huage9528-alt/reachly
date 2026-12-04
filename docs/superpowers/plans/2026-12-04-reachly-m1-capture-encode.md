# Reachly M1 — 采集与编码 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 打通「屏幕采集 → GPU 色彩转换 → H.264 硬编码 → 落盘」这条链路，产出一个能被播放器正常播放的 `.h264` 文件，全程不涉及网络。

**Architecture:** 两个新 crate。`reachly-capture-win` 负责显示器枚举、D3D11 设备选择、Windows Graphics Capture（WGC）帧池，以「最新帧覆盖」语义输出 GPU 纹理 + QPC 时间戳；`reachly-encode-win` 负责 Media Foundation H.264 编码器的能力探测与配置，输入 NV12 纹理、输出 Annex-B 码流。中间的色彩转换与缩放由 `VideoProcessorMFT` 在 GPU 上完成，**不允许回读 CPU**。最后用一个 `capture_bench` bin 串起来并把码流写文件。

**Tech Stack:** Rust 2024、`windows` crate（Win32 + WinRT + Media Foundation + D3D11）、`tokio` 仅用于 channel 之外无关（采集线程是普通 OS 线程）、`tracing`。

**Spec:** `docs/superpowers/specs/2026-12-04-reachly-remote-desktop-design.md`（§3.2 采集、§3.3 编码、§7 性能目标、§8 M1 验收）

## Global Constraints

- edition 2024；`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 三条必须全绿。
- 非测试代码禁止 `unwrap()` / `expect()`；OS 调用一律 `Result` + `thiserror`。
- **画面路径禁止 GPU→CPU→GPU 回读**。色彩转换必须在 GPU；只有文件落盘那一步允许 CPU 拷贝。
- 采集只能在交互式会话内进行（本机 session 1，满足）。
- **进程必须在启动期声明 per-monitor-v2 DPI 感知**（`SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)`）。本机物理屏为 1920×1200 @150%，未声明时 `GetMonitorInfoW` 只返回 1280×800（逻辑像素），会与 WGC 的真实帧尺寸不一致，导致编码分辨率错误。`Display.width/height` 的语义是**物理像素**。
- 冒烟验证必须在本机真实桌面执行，不能 mock。
- 依赖新增需在提交信息里写理由；`windows` crate 要按需 `features`，不要 `all`。
- 每个任务结束必须提交（Conventional Commits），一次提交一件事。

### 本机环境（已核实，M1 的方案必须适配）

| 项 | 事实 | 影响 |
|---|---|---|
| OS | Windows 11 build 26200 | WGC 全功能；`IsBorderRequired` 可用 |
| CPU | i5-13420H | 软编回退可用但慢 |
| GPU | Intel UHD（+ 两个虚拟显示适配器） | 硬编走 QSV/MF；**无 NVENC** |
| 显示器 | 含 `GameViewer` 与 `OrayIddDriver` 两个虚拟屏 | 枚举必须区分物理/虚拟；D3D11 adapter 要按 HMONITOR 选 |
| 媒体工具 | `D:\software\ffmpeg-7.1.1\bin\ffmpeg.exe` / `ffplay.exe` | 验收播放用 ffplay |

### 与 M0 计划的差异说明（重要）

M0 的计划把完整代码写进了计划；M1 不同：采集与编码是 OS 粘合代码，正确写法取决于真实驱动与会话状态（本机就存在两个虚拟显示适配器）。因此本计划的 OS 粘合任务给出**API 契约、调用顺序、已知坑与冒烟验证**，由实现者写出实际代码并在本机跑通；纯逻辑部分（显示器选择、码流切分、时间戳计算）仍然按 TDD 给出完整测试。

---

## File Structure

```
reachly/
├─ crates/
│  ├─ reachly-capture-win/
│  │  ├─ Cargo.toml
│  │  └─ src/
│  │     ├─ lib.rs            # 导出 Display, CaptureSource, Frame, CaptureError
│  │     ├─ error.rs          # CaptureError
│  │     ├─ display.rs        # 显示器枚举 + 物理/虚拟判定（纯逻辑可测部分在这里）
│  │     ├─ device.rs         # 按显示器选 D3D11 adapter 并建设备
│  │     ├─ wgc.rs            # WGC 会话、帧池、FrameArrived、CopyResource
│  │     └─ channel.rs        # 最新帧覆盖通道（深度 1，丢旧帧）
│  ├─ reachly-encode-win/
│  │  ├─ Cargo.toml
│  │  └─ src/
│  │     ├─ lib.rs            # 导出 Encoder, EncoderConfig, EncodedFrame
│  │     ├─ error.rs
│  │     ├─ convert.rs        # VideoProcessorMFT：BGRA→NV12 + 缩放
│  │     ├─ mft.rs            # 编码器枚举、能力探测、参数配置
│  │     ├─ annexb.rs         # Annex-B 起始码切分（纯逻辑，可测）
│  │     └─ lib.rs 内含 Encoder::new / push_frame / drain
│  └─ reachly-capture-bench/  # 或作为 capture 的 examples；见 Task 6
│     └─ src/main.rs          # 串起采集→转换→编码→写 .h264
└─ docs/superpowers/plans/    # 本文件
```

---

### Task 1: 显示器枚举与物理/虚拟判定

**Files:**
- Create: `crates/reachly-capture-win/Cargo.toml`
- Create: `crates/reachly-capture-win/src/lib.rs`
- Create: `crates/reachly-capture-win/src/error.rs`
- Create: `crates/reachly-capture-win/src/display.rs`
- Create: `crates/reachly-capture-win/tests/display_logic.rs`

**Interfaces:**
- Consumes: `windows` crate
- Produces:
  - `DisplayId(pub u32)`（`HMonitor` 句柄值，仅进程内有效）
  - `Display { id: DisplayId, name: String, width: u32, height: u32, is_primary: bool, is_virtual: bool, adapter_luid: u64 }`
  - `enumerate_displays() -> Result<Vec<Display>, CaptureError>`
  - `pick_default_display(&[Display]) -> Option<&Display>`（纯函数，可测）
  - `is_virtual_monitor_name(&str) -> bool`（纯函数，可测）

- [ ] **Step 1: 写纯逻辑测试（先失败）**

创建 `crates/reachly-capture-win/Cargo.toml`：

```toml
[package]
name = "reachly-capture-win"
version.workspace = true
edition.workspace = true
license.workspace = true

[dependencies]
thiserror = { workspace = true }
tracing = { workspace = true }
windows = { version = "0.101", features = [
    "Win32_Foundation",
    "Win32_Graphics_Dxgi",
    "Win32_Graphics_Dxgi_Common",
    "Win32_Graphics_Direct3D11",
    "Win32_Graphics_Gdi",
    "Win32_UI_WindowsAndMessaging",
    "Win32_System_WinRT",
    "Win32_Media_MediaFoundation",
    "Graphics_Capture",
    "Graphics_DirectX_Direct3D11",
    "Graphics_Imaging",
    "Foundation",
] }

[dev-dependencies]
```

创建 `crates/reachly-capture-win/tests/display_logic.rs`：

```rust
use reachly_capture_win::display::{Display, is_virtual_monitor_name, pick_default_display};

fn display(name: &str, primary: bool, is_virtual: bool) -> Display {
    Display {
        id: reachly_capture_win::display::DisplayId(1),
        name: name.to_string(),
        width: 1920,
        height: 1080,
        is_primary: primary,
        is_virtual,
        adapter_luid: 0,
    }
}

#[test]
fn picks_primary_when_available() {
    let list = vec![
        display("VIRTUAL-1", false, true),
        display("PHYSICAL-1", true, false),
    ];
    let picked = pick_default_display(&list).expect("must pick something");
    assert_eq!(picked.name, "PHYSICAL-1");
}

#[test]
fn skips_virtual_when_no_primary_flag() {
    let list = vec![
        display("OrayIddDriver Device", false, true),
        display("PHYSICAL-2", false, false),
    ];
    let picked = pick_default_display(&list).expect("must pick something");
    assert_eq!(picked.name, "PHYSICAL-2");
}

#[test]
fn falls_back_to_first_when_only_virtual_exists() {
    let list = vec![display("GameViewer Virtual Display Adapter", false, true)];
    let picked = pick_default_display(&list).expect("must still pick");
    assert!(picked.is_virtual);
}

#[test]
fn empty_list_yields_none() {
    assert!(pick_default_display(&[]).is_none());
}

#[test]
fn virtual_name_detection() {
    assert!(is_virtual_monitor_name("OrayIddDriver Device"));
    assert!(is_virtual_monitor_name("GameViewer Virtual Display Adapter"));
    assert!(is_virtual_monitor_name("Parsec Virtual Display"));
    assert!(!is_virtual_monitor_name(r"\\.\DISPLAY1"));
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p reachly-capture-win --test display_logic`
Expected: 编译失败，`display` 模块不存在

- [ ] **Step 3: 实现纯逻辑部分**

创建 `crates/reachly-capture-win/src/display.rs`，先只放数据结构与两个纯函数：

```rust
use crate::error::CaptureError;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct DisplayId(pub u32);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Display {
    pub id: DisplayId,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub is_primary: bool,
    pub is_virtual: bool,
    pub adapter_luid: u64,
}

const VIRTUAL_HINTS: &[&str] = &[
    "virtual",
    "idd",
    "oray",
    "gameviewer",
    "parsec",
    "usbmmidd",
    "spacedesk",
];

/// 判断显示器设备名是否属于已知的虚拟显示适配器。
/// 通过设备友好名做启发式判断——这是唯一可移植的信号（宽高与外接状态都可能伪装有物理屏）。
pub fn is_virtual_monitor_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    VIRTUAL_HINTS.iter().any(|hint| lower.contains(hint))
}

/// 选一个默认采集目标：优先主显示器，其次第一个非虚拟，最后退回第一个。
pub fn pick_default_display(displays: &[Display]) -> Option<&Display> {
    displays
        .iter()
        .find(|d| d.is_primary)
        .or_else(|| displays.iter().find(|d| !d.is_virtual))
        .or_else(|| displays.first())
}

pub fn enumerate_displays() -> Result<Vec<Display>, CaptureError> {
    Err(CaptureError::NotImplemented("enumerate_displays"))
}
```

创建 `crates/reachly-capture-win/src/error.rs`：

```rust
#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("{0} is not implemented yet")]
    NotImplemented(&'static str),

    #[error("win32 call failed: {context} (hr={hr:#x})")]
    Win32 { context: &'static str, hr: i32 },

    #[error("no displays found")]
    NoDisplays,

    #[error("capture item closed")]
    ItemClosed,

    #[error("d3d11 device creation failed on adapter {adapter}")]
    DeviceCreation { adapter: String },
}
```

创建 `crates/reachly-capture-win/src/lib.rs`：

```rust
pub mod display;
pub mod error;

pub use error::CaptureError;
```

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test -p reachly-capture-win --test display_logic`
Expected: PASS，5 个测试

- [ ] **Step 5: 实现真实的显示器枚举**

把 `enumerate_displays` 换成真实实现，要点：

1. `EnumDisplayMonitors(null, null, Some(callback), LPARAM)` 回调里拿到 `HMONITOR`。
2. 每个 HMONITOR 用 `GetMonitorInfoW` 取 `MONITORINFOEXW`：`rcMonitor` 宽高、`MONITORINFOF_PRIMARY` 判断主屏、`szDevice` 是 `\\.\DISPLAY1` 这类设备名。
3. 虚拟屏判定：`szDevice` 本身常常只是 `\\.\DISPLAY3`，看不出虚拟。**改为**用 `EnumDisplayDevicesW(null, index, ...)` 遍历显示适配器，取 `DeviceString`（友好名，本机就是 `OrayIddDriver Device`、`GameViewer Virtual Display Adapter`），与 `szDevice` 对应。若对应关系拿不到，退回用 `szDevice` 判断，并记 `tracing::debug!`。
4. `adapter_luid`：用 `IDXGIFactory1::EnumAdapters1` 找到 `EnumOutputs` 里 `DXGI_OUTPUT_DESC.Monitor == hmonitor` 的 adapter，取其 `DXGI_ADAPTER_DESC1.AdapterLuid`；拼成 `u64 = (HighPart as u64) << 32 | LowPart as u64`。
5. 返回按主屏优先排序。

- [ ] **Step 6: 冒烟验证**

新增一个临时 bin（`src/bin/list_displays.rs`，本任务内验证完保留，后续 `capture_bench` 会用到它打印信息）：

```rust
fn main() -> Result<(), Box<dyn std::error::Error>> {
    for d in reachly_capture_win::display::enumerate_displays()? {
        println!(
            "{} {}x{} primary={} virtual={} luid={:#x}",
            d.name, d.width, d.height, d.is_primary, d.is_virtual, d.adapter_luid
        );
    }
    Ok(())
}
```

Run: `cargo run -p reachly-capture-win --bin list_displays`
Expected：输出应包含本机真实显示器（例如 `\\.\DISPLAY1`，1920×1080 或 2560×1600，`primary=true virtual=false`），并且至少有两个条目被标为 `virtual=true`（GameViewer / Oray）。把实际输出贴进报告。

- [ ] **Step 7: 提交**

```bash
git add crates/reachly-capture-win Cargo.toml
git commit -m "feat(capture): enumerate displays and classify virtual adapters"
```

---

### Task 2: 按显示器创建 D3D11 设备，并建立 WGC 采集

**Files:**
- Create: `crates/reachly-capture-win/src/device.rs`
- Create: `crates/reachly-capture-win/src/wgc.rs`
- Create: `crates/reachly-capture-win/src/channel.rs`
- Modify: `crates/reachly-capture-win/src/lib.rs`
- Create: `crates/reachly-capture-win/src/bin/capture_frames.rs`

**Interfaces:**
- Consumes: Task 1 的 `Display`/`DisplayId`
- Produces:
  - `device::create_device_for_display(&Display) -> Result<D3dContext, CaptureError>`，`D3dContext { device: ID3D11Device, context: ID3D11DeviceContext }`
  - `CaptureSource::start(display: &Display) -> Result<CaptureSource, CaptureError>`
  - `CaptureSource::next_frame(&mut self) -> Result<Option<Frame>, CaptureError>`
  - `Frame { texture: ID3D11Texture2D, width: u32, height: u32, qpc_ticks: i64 }`
  - `channel::latest<T>() -> (LatestSender<T>, LatestReceiver<T>)`：槽位 1，`send` 覆盖旧值，`try_recv` 取最新

- [ ] **Step 1: 先写「最新帧覆盖」通道的测试**

创建 `crates/reachly-capture-win/src/channel.rs` 的测试（放在同文件 `#[cfg(test)]`）：

```rust
#[cfg(test)]
mod tests {
    use super::latest;

    #[test]
    fn receiver_sees_only_latest_value() {
        let (tx, rx) = latest::<u32>();
        tx.send(1).expect("send 1");
        tx.send(2).expect("send 2");
        tx.send(3).expect("send 3");
        assert_eq!(rx.try_recv(), Some(3));
        assert_eq!(rx.try_recv(), None, "value must be consumed once");
    }

    #[test]
    fn send_fails_after_receiver_dropped() {
        let (tx, rx) = latest::<u32>();
        drop(rx);
        assert!(tx.send(1).is_err());
    }

    #[test]
    fn send_never_blocks_when_receiver_is_slow() {
        let (tx, rx) = latest::<u32>();
        for i in 0..10_000 {
            tx.send(i).expect("send must not block");
        }
        assert_eq!(rx.try_recv(), Some(9_999));
    }
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p reachly-capture-win channel`
Expected: 编译失败，`latest` 不存在

- [ ] **Step 3: 实现通道**

用 `Arc<(Mutex<Option<T>>, Condvar)>` 或 `std::sync::mpsc::sync_channel(1)` + 覆盖语义。推荐自己写，避免 mpsc 满时阻塞：

```rust
use std::sync::{Arc, Mutex};

struct Slot<T> {
    value: Mutex<Option<T>>,
    closed: std::sync::atomic::AtomicBool,
}

pub struct LatestSender<T>(Arc<Slot<T>>);
pub struct LatestReceiver<T>(Arc<Slot<T>>);

#[derive(Debug, PartialEq, Eq)]
pub struct Closed;

pub fn latest<T>() -> (LatestSender<T>, LatestReceiver<T>) {
    let slot = Arc::new(Slot {
        value: Mutex::new(None),
        closed: std::sync::atomic::AtomicBool::new(false),
    });
    (LatestSender(slot.clone()), LatestReceiver(slot))
}

impl<T> LatestSender<T> {
    /// 覆盖旧值。不阻塞、不排队——这正是采集路径要的语义。
    pub fn send(&self, value: T) -> Result<(), Closed> {
        if self.0.closed.load(std::sync::atomic::Ordering::Acquire) {
            return Err(Closed);
        }
        let mut guard = self.0.value.lock().map_err(|_| Closed)?;
        *guard = Some(value);
        Ok(())
    }
}

impl<T> LatestReceiver<T> {
    pub fn try_recv(&self) -> Option<T> {
        let mut guard = self.0.value.lock().ok()?;
        guard.take()
    }
}

impl<T> Drop for LatestReceiver<T> {
    fn drop(&mut self) {
        self.0.closed.store(true, std::sync::atomic::Ordering::Release);
    }
}
```

- [ ] **Step 4: 运行确认通过**

Run: `cargo test -p reachly-capture-win channel`
Expected: PASS，3 个测试

- [ ] **Step 5: 实现设备创建**

`device.rs` 要点：
1. 用显示器信息找到 `IDXGIAdapter1`（复用 Task 1 的查找逻辑，抽成函数）。
2. `D3D11CreateDevice(adapter, D3D_DRIVER_TYPE_UNKNOWN, null, D3D11_CREATE_DEVICE_BGRA_SUPPORT, &[D3D_FEATURE_LEVEL_11_1, 11_0], ...)`。
3. 失败时退回 `null` adapter（默认设备）并 `tracing::warn!` 记录——虚拟显示器场景下按 adapter 创建可能失败。

- [ ] **Step 6: 实现 WGC 采集**

`wgc.rs` 要点（顺序不能错）：

1. 采集线程必须 `RoInitialize(RO_INIT_MULTITHREADED)`（crate `windows` 的 `Win32_System_WinRT` 相关 feature；若需要 `windows::core::initialize_mta()` 也可）。
2. `IGraphicsCaptureItemInterop::CreateForMonitor(hmonitor, &IGraphicsCaptureItem::IID, &mut item)`。
3. `Direct3D11CaptureFramePool::CreateFreeThreaded(&device, DXGI_FORMAT_B8G8R8A8_UNORM, 2, item.Size())`（容量 2；用 `CreateFreeThreaded` 就不需要 DispatcherQueue）。
4. `session = frame_pool.CreateCaptureSession(&item)`；`session.SetIsCursorCaptureEnabled(false)`；Win11 上尝试 `session.SetIsBorderRequired(false)`，失败忽略（老系统没有这方法）。
5. 注册 `FrameArrived`：handler 里 `TryGetNextFrame()`，拿 `frame.Surface()` → 转 `ID3D11Texture2D` → **立刻 `CopyResource` 到自持纹理**（frame 放回池后原纹理失效，这是最常见的坑）。
6. `session.StartCapture()`。
7. 记录 `qpc_ticks = frame.SystemRelativeTime()`（QPC 单位），另在本机 `QueryPerformanceCounter` 取到达时刻，两个都存，供后续时钟估计。
8. `next_frame()`：从通道 `try_recv`；`None` 时返回 `Ok(None)`，**不要忙等**，由调用方决定节流。

- [ ] **Step 7: 冒烟验证**

`src/bin/capture_frames.rs`：启动采集，10 秒内统计到达帧数与帧间隔分布（p50/p95），打印后退出。

Run: `cargo run -p reachly-capture-win --bin capture_frames -- --display 1`
Expected：输出 ≥ 200 帧（10 秒@20fps 下限），p95 帧间隔 < 80ms；无 panic。把输出贴进报告。

- [ ] **Step 8: 提交**

```bash
git add crates/reachly-capture-win
git commit -m "feat(capture): create per-monitor d3d11 device and wgc session"
```

---

### Task 3: GPU 色彩转换 BGRA → NV12（VideoProcessorMFT）

**Files:**
- Create: `crates/reachly-encode-win/Cargo.toml`
- Create: `crates/reachly-encode-win/src/lib.rs`
- Create: `crates/reachly-encode-win/src/error.rs`
- Create: `crates/reachly-encode-win/src/convert.rs`
- Modify: `crates/reachly-capture-win/Cargo.toml`（若需共享 D3D context 类型，则把 `D3dContext` 留在 capture crate，encode crate 依赖它）

**Interfaces:**
- Produces: `ColorConverter::new(device, ctx, src_w, src_h, dst_w, dst_h) -> Result<Self, EncodeError>`；`convert(&mut self, src: &ID3D11Texture2D, dst: &ID3D11Texture2D) -> Result<(), EncodeError>`

要点：

1. `MFTEnumEx(MFT_CATEGORY_VIDEO_PROCESSOR, ...)` 找到 `VideoProcessorMFT`，设置 `MF_SA_D3D11_AWARE` 并调用 `ProcessMessage(MFT_MESSAGE_SET_D3D11_MANAGER, ...)` 绑定 `IMFDXGIDeviceManager`。
2. `SetInputType(MFVideoFormat_ARGB32)`，`SetOutputType(MFVideoFormat_NV12)`，尺寸分别设为源与目标（缩放由它做）。
3. 只做 GPU 路径；若 VP MFT 无法用 DXVA，返回明确错误 `EncodeError::NoGpuConverter`，**不要**静默回退到 CPU（会违反 AGENTS.md 红线）。

- [ ] **Step 1: 冒烟验证**：写入临时 bin `convert_probe`，把一帧 WGC 纹理转成 NV12 后**仅用于验证**读回一个像素检查非全黑（这是唯一允许的回读，仅测试代码）。

- [ ] **Step 2: 提交**

```bash
git add crates/reachly-encode-win
git commit -m "feat(encode): add gpu color conversion via video processor mft"
```

---

### Task 4: H.264 编码器枚举与配置

**Files:**
- Create: `crates/reachly-encode-win/src/mft.rs`
- Create: `crates/reachly-encode-win/src/annexb.rs`
- Create: `crates/reachly-encode-win/tests/annexb.rs`
- Modify: `crates/reachly-encode-win/src/lib.rs`

**Interfaces:**
- Produces:
  - `EncoderConfig { width, height, fps, bitrate_bps, gop_frames, low_latency }`
  - `EncoderCapabilities { hardware_available: bool, chosen: EncoderBackend }`，`EncoderBackend::{Hardware, Software}`
  - `Encoder::new(config, device, ctx) -> Result<(Self, EncoderCapabilities), EncodeError>`
  - `Encoder::push_frame(&mut self, nv12: &ID3D11Texture2D, qpc_ticks: i64) -> Result<(), EncodeError>`
  - `Encoder::drain(&mut self) -> Result<Vec<EncodedSample>, EncodeError>`，`EncodedSample { data: Vec<u8>, qpc_ticks: i64 }`
  - `annexb::split_nal_units(&[u8]) -> Vec<&[u8]>`

- [ ] **Step 1: 先写 Annex-B 切分测试**

创建 `crates/reachly-encode-win/tests/annexb.rs`：

```rust
use reachly_encode_win::annexb::split_nal_units;

#[test]
fn splits_four_byte_start_codes() {
    let data = [
        0x00, 0x00, 0x00, 0x01, 0x67, 0xAA, 0x00, 0x00, 0x00, 0x01, 0x68, 0xBB,
    ];
    let nals = split_nal_units(&data);
    assert_eq!(nals.len(), 2);
    assert_eq!(nals[0][0], 0x67);
    assert_eq!(nals[1][0], 0x68);
}

#[test]
fn splits_three_byte_start_codes() {
    let data = [0x00, 0x00, 0x01, 0x65, 0xCC, 0x00, 0x00, 0x01, 0x41, 0xDD];
    let nals = split_nal_units(&data);
    assert_eq!(nals.len(), 2);
    assert_eq!(nals[0][0], 0x65);
    assert_eq!(nals[1][0], 0x41);
}

#[test]
fn empty_input_yields_no_units() {
    assert!(split_nal_units(&[]).is_empty());
}

#[test]
fn payload_with_inner_zero_runs_is_not_split() {
    let data = [0x00, 0x00, 0x01, 0x65, 0x00, 0x00, 0x02, 0xFF];
    let nals = split_nal_units(&data);
    assert_eq!(nals.len(), 1, "0x00 0x00 0x02 is not a start code");
    assert_eq!(nals[0].len(), 4);
}
```

- [ ] **Step 2: 运行确认失败 → 实现 → 确认通过**

实现 `split_nal_units`：扫描起始码（`00 00 01` 或 `00 00 00 01`），返回每个 NAL 的负载（不含起始码）。

Run: `cargo test -p reachly-encode-win --test annexb`

- [ ] **Step 3: 实现编码器枚举**

要点：
1. `MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, ...)`，找 `MFVideoFormat_H264` 且 `MF_SA_D3D11_AWARE` 置位的 MFT。
2. 设置输出类型 `MFVideoFormat_H264`，输入类型 `MFVideoFormat_NV12`（先 `SetOutputType` 再 `SetInputType`，顺序反了会报 `MF_E_INVALIDMEDIATYPE`）。
3. 属性：
   - `MF_MT_FRAME_SIZE = (w << 32) | h`，`MF_MT_FRAME_RATE = (fps << 32) | 1`，`MF_MT_PIXEL_ASPECT_RATIO = (1 << 32) | 1`，`MF_MT_INTERLACE_MODE = Progressive`
   - `MF_LOW_LATENCY = 1`（`MF_SA_D3D11_AWARE` 同级 attribute）
   - `CODECAPI_AVEncCommonRateControlMode = CBR`、`CODECAPI_AVEncCommonMeanBitRate = bitrate`
   - `CODECAPI_AVEncMPVGOPSize = gop`、`CODECAPI_AVEncMPVDefaultBPictureCount = 0`
4. 每条属性设置失败都要记录 `tracing::debug!` 并继续（不同 GPU 支持度不同），但 `SetOutputType`/`SetInputType` 失败必须返回错误。
5. 硬件 MFT 不存在时枚举软件 MFT（不带 `MFT_ENUM_FLAG_HARDWARE`），返回 `EncoderBackend::Software`。

- [ ] **Step 4: 冒烟验证能力探测**

新增临时 bin 打印本机可用的 H.264 编码器与最终选择：

Run: `cargo run -p reachly-encode-win --bin encoder_probe`
Expected：至少枚举出一个硬件编码器（Intel QSV），并能 `SetOutputType`/`SetInputType` 成功。把输出贴进报告。

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-encode-win
git commit -m "feat(encode): enumerate and configure h264 mft encoder"
```

---

### Task 5: 编码循环（push_frame / drain）

**Files:**
- Modify: `crates/reachly-encode-win/src/lib.rs`（`Encoder` 实现）

**Interfaces:**
- `push_frame` 把 NV12 纹理包成 `IMFSample`（`MFCreateDXGISurfaceBuffer` + `MFCreateVideoSampleFromSurface`），设置时间戳与时长（100ns 单位：`frame_index * 10_000_000 / fps`），`ProcessInput`。
- `drain` 循环 `ProcessOutput` 直到 `MF_E_TRANSFORM_NEED_MORE_INPUT`，把每个输出 sample 的 buffer 拷成 `Vec<u8>` 返回。

要点：
1. 时间戳必须单调递增，**不要用 QPC 原始值**当 MF 时间戳（MF 要 100ns 单位），把 QPC 单独存在 `EncodedSample.qpc_ticks` 里供上层算延迟。
2. `MF_LOW_LATENCY` 下常见每帧进、每帧出；但仍要循环 drain。
3. `ProcessOutput` 返回 `MF_E_TRANSFORM_STREAM_CHANGE` 时：重新协商输出类型（`GetOutputAvailableType` + `SetOutputType`）后继续，这是编码器换分辨率时的正常行为。
4. 每个输出 sample 后 `Release`（用 RAII 包装）。

- [ ] **Step 1: 单元测试（纯逻辑）**：把「帧序号 → 100ns 时间戳」抽成函数 `timestamp_for_frame(index: u64, fps: u32) -> i64` 并测试：0→0、1→1666667（60fps 取整行为要固定）、单调递增。

- [ ] **Step 2: 冒烟**：临时 bin 用合成 NV12 纯色纹理喂 60 帧，断言输出 ≥ 60 个 sample 且首帧含 SPS/PPS（NAL type 7/8）。合成纹理由 GPU 填充，不读回。

- [ ] **Step 3: 提交**

```bash
git add crates/reachly-encode-win
git commit -m "feat(encode): implement mft encode loop with monotonic timestamps"
```

---

### Task 6: `capture_bench` 串联并落盘 `.h264`

**Files:**
- Create: `crates/reachly-capture-bench/Cargo.toml`
- Create: `crates/reachly-capture-bench/src/main.rs`

**Interfaces:**
- CLI：`--display <index>` `--seconds <n>` `--fps <n>` `--bitrate <bps>` `--out <path>`
- 流程：枚举 → 选显示器 → 建 D3D 设备 → 启动 WGC → 每帧：转换 NV12 → 编码 → 写 Annex-B → 统计

要点：
1. 写文件只写码流，不加封装。
2. 每 60 帧打印一次统计：已写字节、实际 fps。
3. 结束时打印总量与平均码率，并显式 `fsync`。

- [ ] **Step 1: 跑主线验收**

Run:
```powershell
cargo run --release -p reachly-capture-bench -- --display 0 --seconds 20 --fps 60 --bitrate 8000000 --out bench.h264
```
Expected：生成 `bench.h264`，大小约 15–20MB（8Mbps × 20s），无 panic，结束时打印平均 fps ≥ 50。

- [ ] **Step 2: 用 ffplay 验证可播放**

Run: `D:\software\ffmpeg-7.1.1\bin\ffplay.exe -f h264 bench.h264`
Expected：能连续播放 20 秒真实桌面画面，无花屏、无中途卡死。

- [ ] **Step 3: 用 ffprobe 记录客观参数**

Run: `D:\software\ffmpeg-7.1.1\bin\ffprobe.exe -f h264 -show_streams bench.h264`
Expected：`codec_name=h264`、分辨率与显示器一致、`has_b_frames=0`。把输出贴进报告。

- [ ] **Step 4: 提交**

```bash
git add crates/reachly-capture-bench Cargo.toml
git commit -m "feat(bench): capture-to-h264 end to end bench binary"
```

---

### Task 7: 重建路径（显示器切换 / 分辨率变化 / 休眠唤醒）

**Files:**
- Modify: `crates/reachly-capture-win/src/wgc.rs`
- Create: `crates/reachly-capture-win/tests/rebuild_logic.rs`

**要求：**
1. 每帧检查 `Display` 的宽高是否变化；变化则拆除会话与帧池并重建，重建后必须等新会话首帧才继续编码。
2. `GraphicsCaptureItem::Closed` 事件触发时置 `closed` 标志，`next_frame` 返回 `CaptureError::ItemClosed`。
3. 「重建」逻辑抽成纯状态机 `RebuildPolicy`，给它喂事件序列（帧尺寸变化 / item closed / 空闲超时）并断言动作（Rebuild / Stop / Continue）——这部分用 TDD 完整测试。

- [ ] **Step 1: 写 `RebuildPolicy` 测试（5 个用例：尺寸变化触发重建、尺寸不变不重建、closed 优先于尺寸、重建后需要新帧、连续两次变化只重建一次）**
- [ ] **Step 2: 实现状态机 + 接入 wgc**
- [ ] **Step 3: 冒烟：运行 `capture_bench` 期间手动改一次分辨率，断言日志出现 `rebuilding pipeline` 且继续写出可播放文件**
- [ ] **Step 4: 提交**

```bash
git add crates/reachly-capture-win
git commit -m "feat(capture): rebuild pipeline on display or size change"
```

---

### Task 8: 性能测量与 M1 验收文档

**Files:**
- Create: `docs/m1-acceptance.md`
- Modify: `crates/reachly-capture-bench/src/main.rs`（打印 CPU/GPU 占用统计）

**要求：**
1. `capture_bench` 增加 `--stats` 输出：每 5 秒采样本进程 CPU 占用（`GetProcessTimes`）与编码耗时 p50/p95。
2. 按 spec §7.1 验证并记录：受控端 CPU < 15%（硬编）、GPU（编码+转换）< 25%、1080p60 稳定。
3. 写 `docs/m1-acceptance.md`：环境、命令、ffprobe 输出、CPU/GPU 实测数字、ffplay 观感结论、以及「未覆盖」项（如 HDR、多显示器同时采集、全屏独占游戏）。
4. 若 CPU 或 GPU 超预算，记录原因与下一步（例如 QSV 未启用、VP MFT 走了软件路径）。

- [ ] **Step 1: 实测并记录三个数字**（CPU 占用、编码耗时 p95、GPU 占用）
- [ ] **Step 2: 写验收文档并提交**

```bash
git add docs/m1-acceptance.md crates/reachly-capture-bench
git commit -m "docs: record m1 capture and encode acceptance"
```

---

## 自检记录

**Spec 覆盖**

| Spec 条款 | 对应任务 |
|---|---|
| §3.2 采集（WGC、按显示器、光标不烘焙、重建） | Task 1 / 2 / 7 |
| §3.3 编码（MFT 优先、NV12 全 GPU、CBR/无 B 帧/GOP、能力探测、软编回退） | Task 3 / 4 / 5 |
| §7.1 性能目标（CPU<15%、1080p60） | Task 8 |
| §8 M1 验收（录出可播放 `.h264`） | Task 6 |

**刻意不在 M1 范围**：光标同步（M3）、多显示器同时采集、HDR、DXGI DD 回退（全屏独占游戏，P1）、静态降档（M4）。

**类型一致性**：`Frame.qpc_ticks: i64` 在 capture 与 encode 两侧一致；`EncodedSample.qpc_ticks` 与 `timestamp_for_frame` 分开，前者是 QPC、后者是 MF 100ns，避免混用。

**已知风险**：本机两个虚拟显示适配器可能让「按 adapter 建 D3D 设备」失败；Task 2 Step 5 已规定退回默认设备并告警。若 WGC 对虚拟屏直接抛错，Task 6 的 `--display` 参数允许手动指定物理屏索引。

### 补充：WGC 是「变化驱动」的（Task 2 实测结论）

Windows Graphics Capture 只在屏幕内容变化时投递帧。静止桌面上 10 秒可能只有个位数帧，这是 API 语义（FFmpeg gfxcapture、Chromium 同现象），不是丢帧。因此：

- **采集层行为不变**：有变化才出帧，`next_frame` 返回 `Ok(None)` 表示"本周期没有新帧"，不做补帧。
- **Task 6 的 bench 必须补帧**：为得到恒定帧率的可播放文件，bench 在无新帧时重复上一帧并按目标 fps 打时间戳；这属于验收工具的职责，不是采集层的。
- **M2 的真实策略**：只发变化的帧，接收端保留最后一帧；静态画面天然省带宽，与 M4 的静态降档互补。
- 高刷屏（>60Hz）可选设置 `MinUpdateInterval`，M1 不做。
