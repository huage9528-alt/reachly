//! Windows.Graphics.Capture（WGC）采集会话。
//!
//! 线程模型：所有 WinRT 对象都在**一个专用采集线程**上创建、持有和关闭。该线程进入前先初始化
//! COM 多线程套间（MTA），帧到达回调由 WGC 交给我们注册的 `TypedEventHandler`。回调只做三件事：
//! 取帧、把帧对象与它的 surface 纹理放进「最新值覆盖」通道、记录尺寸/时间戳。**回调不提交任何
//! D3D11 命令**。
//!
//! 为什么复制不在回调里：`CopyResource` 与转换器的 `Flush`/`ProcessInput` 共用同一块
//! `ID3D11Device` 的**立即上下文**，而 D3D11 的立即上下文不是线程安全的（多线程同时提交属于
//! 未定义行为）。把复制移到消费线程后，同一条线程依次提交「copy → convert → encode」，立即
//! 上下文只有一个使用者，不再依赖运行时的内部串行化。
//!
//! 为什么复制前必须保住帧：`Direct3D11CaptureFrame` 的 surface 由帧池拥有，帧被 `Close`（或
//! 放回池）后缓冲区会被下一次采集复用。只对纹理 `AddRef` 并不能阻止帧池覆写同一张纹理，因此
//! 回调把**帧对象本身**放进通道；消费线程复制完成后立刻 `Close`，把缓冲还给只有 2 个槽位的
//! 帧池。通道的「最新值覆盖」语义保证被覆盖的旧帧在 sender 侧 drop 时关闭，不会泄漏帧池槽位。
//!
//! # 重建（分辨率变化 / 显示器切换）
//!
//! 显示器分辨率变化后，WGC 的采集项与帧池不再可信：不同驱动要么让它们尺寸过期，要么直接
//! 关闭采集项。因此消费者每次取帧都会重新读一次显示器矩形，并把「显示器尺寸 / 帧尺寸 /
//! item 关闭 / 空闲」喂给纯状态机 [`RebuildPolicy`]；决策为 [`Action::Rebuild`] 时通过控制通道
//! 让**采集线程**拆除会话与帧池并重开（COM 对象只能由创建它的线程销毁）。D3D11 设备与纹理
//! 回收池刻意跨重建复用：下游编码链路已经绑定了这块设备，换设备会让纹理无法直接交给编码器。
//!
//! 重建期间新旧两代会话可能短暂同时发布帧，所以每帧带一个 generation，消费者丢弃旧代帧；
//! 新会话的首帧到达（`Action::WaitForFirstFrame` 结束）之前 `next_frame` 只返回 `Ok(None)`，
//! 不把尺寸未知的帧交给下游。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

use tracing::{debug, info, warn};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
use windows::Win32::System::Performance::QueryPerformanceCounter;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{IInspectable, Interface, factory};

use crate::channel::{LatestReceiver, LatestSender, latest};
use crate::device::{D3dContext, create_bgra_texture, create_device_for_display};
use crate::display::{self, Display};
use crate::error::CaptureError;
use crate::rebuild::{Action, Event, RebuildPolicy};

/// 帧池缓冲数。2 是 brief 规定的值：容得下「当前帧 + 正在复制的一帧」，再多只会增加延迟。
const FRAME_POOL_BUFFER_COUNT: i32 = 2;
/// 回收纹理的上限。正常情况下只有 1~2 张同时在世，上限只是防御性兜底。
const MAX_RECYCLED_TEXTURES: usize = 4;

/// 消费者发给采集线程的控制指令。
#[derive(Clone, Copy, Debug)]
enum CaptureControl {
    /// 拆除当前会话与帧池，按当前显示器重建。
    Rebuild,
    /// 关闭采集线程。
    Stop,
}

/// 采集健康度计数器的快照。
///
/// 采集热路径只做原子加减，不打日志；需要诊断时读一次快照即可。计数器跨重建累计。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureStats {
    /// `FrameArrived` 回调被调用的次数。
    pub arrived: u64,
    /// 回调里 `TryGetNextFrame` 返回「没有帧」的次数。
    pub empty_gets: u64,
    /// 成功投递到「最新帧覆盖」通道的帧数（复制发生在消费线程，`published` 不含复制失败）。
    pub published: u64,
    /// 取帧 surface 或复制失败的次数（设备移除等）。
    pub copy_errors: u64,
    /// 已经完成的采集管线重建次数。
    pub rebuilds: u64,
}

/// 跨重建共享的采集计数器。
#[derive(Debug, Default)]
struct CaptureCounters {
    arrived: AtomicU64,
    empty_gets: AtomicU64,
    published: AtomicU64,
    copy_errors: AtomicU64,
    copy_error_logged: AtomicBool,
    rebuilds: AtomicU64,
}

/// A cloneable, read-only view of a [`CaptureSource`]'s health counters.
///
/// The counters live in atomics shared with the capture thread, so a handle stays valid and
/// readable after the source has been moved to another thread (for example into an encode thread).
/// It never blocks the capture path.
#[derive(Clone, Debug)]
pub struct CaptureStatsHandle {
    counters: Arc<CaptureCounters>,
}

impl CaptureStatsHandle {
    /// Take one consistent-enough snapshot (each field is read independently).
    pub fn snapshot(&self) -> CaptureStats {
        self.counters.snapshot()
    }
}

impl CaptureCounters {
    fn snapshot(&self) -> CaptureStats {
        CaptureStats {
            arrived: self.arrived.load(Ordering::Relaxed),
            empty_gets: self.empty_gets.load(Ordering::Relaxed),
            published: self.published.load(Ordering::Relaxed),
            copy_errors: self.copy_errors.load(Ordering::Relaxed),
            rebuilds: self.rebuilds.load(Ordering::Relaxed),
        }
    }

    /// 累计一次采集/复制失败；只 warn 第一次，避免每帧刷日志。
    fn record_copy_error(&self, err: &CaptureError) {
        self.copy_errors.fetch_add(1, Ordering::Relaxed);
        if !self.copy_error_logged.swap(true, Ordering::Relaxed) {
            warn!(
                error = %err,
                "capturing a WGC frame failed; further failures are counted without logging"
            );
        }
    }
}

/// 一帧已复制到自持纹理的采集结果。
///
/// 复制发生在消费线程（[`CaptureSource::next_frame`]）；纹理由 `TexturePool` 复用，`Frame`
/// 被丢弃时回到池里，因此采集路径不产生每帧的 GPU 资源分配。
pub struct Frame {
    /// 自持的 GPU 纹理，内容是该帧的完整画面（BGRA8）。
    pub texture: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    /// 帧到达时本机 `QueryPerformanceCounter` 的值（QPC 计数）。
    pub qpc_ticks: i64,
    /// WGC 的 `SystemRelativeTime`，单位 100ns，供后续时钟偏移估计使用。
    pub system_relative_time_100ns: i64,
    pool: Option<Arc<TexturePool>>,
}

impl Drop for Frame {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            pool.recycle(self.width, self.height, &self.texture);
        }
    }
}

/// 复制目标纹理的回收池。跨重建复用，避免每次重建都重新分配显存。
struct TexturePool {
    free: Mutex<Vec<(u32, u32, ID3D11Texture2D)>>,
}

impl TexturePool {
    fn new() -> Self {
        Self {
            free: Mutex::new(Vec::new()),
        }
    }

    fn acquire(
        &self,
        device: &ID3D11Device,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D, CaptureError> {
        {
            let mut free = self.free.lock().unwrap_or_else(PoisonError::into_inner);
            while let Some((candidate_width, candidate_height, texture)) = free.pop() {
                if candidate_width == width && candidate_height == height {
                    return Ok(texture);
                }
            }
        }
        create_bgra_texture(device, width, height)
    }

    fn recycle(&self, width: u32, height: u32, texture: &ID3D11Texture2D) {
        let mut free = self.free.lock().unwrap_or_else(PoisonError::into_inner);
        if free.len() < MAX_RECYCLED_TEXTURES {
            free.push((width, height, texture.clone()));
        }
    }
}

/// `FrameArrived` 回调捕获、尚未复制到自持纹理的一帧。
///
/// 生命周期是这里的核心：WGC 帧的 surface 只在帧对象打开期间有效，`Close()` 之后帧池可以
/// 立刻把同一张池纹理渲染给下一帧。只对 surface 纹理 `AddRef` **不能**阻止帧池覆写它，所以
/// 这里持有帧对象本身，并在消费线程复制完成后关闭；被「最新值覆盖」丢弃的旧帧在 drop 时关闭。
///
/// `CreateFreeThreaded` 帧池产出的帧是自由线程对象（windows crate 也把它标记为 `Send +
/// Sync`），因此可以安全地跨线程传递和关闭。
struct CapturedFrame {
    frame: Direct3D11CaptureFrame,
    /// 帧 surface 的底层纹理，复制时作为 `CopyResource` 的源。
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
    qpc_ticks: i64,
    system_relative_time_100ns: i64,
    generation: u64,
}

impl Drop for CapturedFrame {
    fn drop(&mut self) {
        if let Err(err) = self.frame.Close() {
            debug!(
                hr = %format!("{:#x}", err.code().0),
                "Direct3D11CaptureFrame::Close failed"
            );
        }
    }
}

/// 帧到达回调与采集线程共享的状态（一代会话一个实例）。
///
/// 这里**不**持有帧池：帧池持有 `FrameArrived` 委托，委托持有本状态的 `Arc`，如果状态再持有帧池
/// 就形成 `COM → Arc → COM` 的引用环，会话关闭后也无法释放。帧池由回调的 sender 参数传入。
///
/// 本状态也不持有 D3D11 设备/上下文：回调只读帧的元数据并把帧放进通道，所有 GPU 命令都在
/// 消费线程上提交（见 [`CaptureSource::next_frame`]）。
struct CaptureState {
    frames: LatestSender<CapturedFrame>,
    /// 最近一次观察到的帧尺寸，随帧更新（WGC 尺寸不必等于 `Display.width/height`）。
    size: Mutex<(u32, u32)>,
    counters: Arc<CaptureCounters>,
    /// 本代会话的代号；发布的帧与 item 关闭事件都带上它。
    generation: u64,
}

impl CaptureState {
    /// `FrameArrived` 回调：取帧 → 记录元数据 → 投递到最新帧通道。
    ///
    /// 不在这里 `CopyResource`：立即上下文只允许单线程提交，复制由消费线程在
    /// [`CaptureSource::next_frame`] 里完成，和转换/编码串行。
    fn on_frame_arrived(&self, pool: &Direct3D11CaptureFramePool) {
        self.counters.arrived.fetch_add(1, Ordering::Relaxed);
        let frame = match pool.TryGetNextFrame() {
            Ok(frame) => frame,
            Err(err) => {
                self.counters.empty_gets.fetch_add(1, Ordering::Relaxed);
                debug!(
                    hr = %format!("{:#x}", err.code().0),
                    "TryGetNextFrame returned no frame"
                );
                return;
            }
        };
        let captured = match self.capture_frame(frame) {
            Ok(captured) => captured,
            Err(err) => {
                self.counters.record_copy_error(&err);
                return;
            }
        };
        if self.frames.send(captured).is_err() {
            debug!("latest-frame channel is closed; dropping the frame");
        } else {
            self.counters.published.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 读取一帧的 surface 纹理/尺寸/时间戳，封装成待复制的 [`CapturedFrame`]。
    fn capture_frame(&self, frame: Direct3D11CaptureFrame) -> Result<CapturedFrame, CaptureError> {
        let (texture, width, height) = match surface_texture(&frame) {
            Ok(parts) => parts,
            Err(err) => {
                // 显式关闭：帧对象被 drop 不保证等价于 Close（缓冲区归还时机由 WGC 决定）。
                if let Err(close_err) = frame.Close() {
                    debug!(
                        hr = %format!("{:#x}", close_err.code().0),
                        "closing a rejected WGC frame failed"
                    );
                }
                return Err(err);
            }
        };
        // 读时间戳：越接近「这一帧真正可用」越好；读失败不影响采集本身。
        let system_relative_time_100ns = match frame.SystemRelativeTime() {
            Ok(time) => time.duration,
            Err(err) => {
                debug!(
                    hr = %format!("{:#x}", err.code().0),
                    "Direct3D11CaptureFrame::SystemRelativeTime failed"
                );
                0
            }
        };
        self.observe_frame_size(width, height);
        Ok(CapturedFrame {
            frame,
            texture,
            width,
            height,
            qpc_ticks: query_performance_counter(),
            system_relative_time_100ns,
            generation: self.generation,
        })
    }

    /// 帧尺寸变化时更新内部状态并记录一次；逐帧打点会刷日志，所以只在变化时打。
    fn observe_frame_size(&self, width: u32, height: u32) {
        let mut size = self.size.lock().unwrap_or_else(PoisonError::into_inner);
        if *size != (width, height) {
            debug!(
                previous_width = size.0,
                previous_height = size.1,
                width,
                height,
                "WGC frame size differs from the previous frame; following the frame's actual size"
            );
            *size = (width, height);
        }
    }
}

/// 取 WGC 帧 surface 的底层 D3D11 纹理与尺寸。
fn surface_texture(
    frame: &Direct3D11CaptureFrame,
) -> Result<(ID3D11Texture2D, u32, u32), CaptureError> {
    let surface = frame
        .Surface()
        .map_err(|err| winrt_error("IDirect3D11CaptureFrame::Surface", &err))?;
    // WinRT 的 IDirect3DSurface 不直接实现 ID3D11Texture2D，必须经 DXGI interop 接口拿底层纹理。
    let access: IDirect3DDxgiInterfaceAccess = surface
        .cast()
        .map_err(|err| winrt_error("IDirect3DSurface -> IDirect3DDxgiInterfaceAccess", &err))?;
    // SAFETY: `access` is a live DXGI interface accessor; GetInterface returns a new reference
    // to the underlying resource as the requested interface type.
    let texture: ID3D11Texture2D = unsafe { access.GetInterface() }
        .map_err(|err| winrt_error("IDirect3DDxgiInterfaceAccess::GetInterface", &err))?;

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `desc` is a writable out-parameter of the correct type; GetDesc only writes it.
    unsafe { texture.GetDesc(&raw mut desc) };
    if desc.Width == 0 || desc.Height == 0 {
        return Err(CaptureError::Winrt {
            context: "WGC frame surface has a zero-sized texture",
            hr: 0,
        });
    }
    Ok((texture, desc.Width, desc.Height))
}

/// 采集线程上持有的活动会话；`close` 必须在采集线程上调用（对象由该线程的 COM 套间创建）。
struct ActiveSession {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    /// 采集项本身也要留住：`Closed` 事件注册在它上面，重建时要先解注册。
    item: GraphicsCaptureItem,
    /// `FrameArrived` 的注册 token。必须保存，否则无法解注册，且容易误以为事件没注册上。
    frame_arrived_token: i64,
    /// `Closed` 的注册 token。
    closed_token: i64,
    state: Arc<CaptureState>,
}

impl ActiveSession {
    fn close(self) {
        if let Err(err) = self.session.Close() {
            debug!(
                hr = %format!("{:#x}", err.code().0),
                "GraphicsCaptureSession::Close failed"
            );
        }
        if let Err(err) = self.pool.RemoveFrameArrived(self.frame_arrived_token) {
            debug!(
                hr = %format!("{:#x}", err.code().0),
                "Direct3D11CaptureFramePool::RemoveFrameArrived failed"
            );
        }
        if let Err(err) = self.item.RemoveClosed(self.closed_token) {
            debug!(
                hr = %format!("{:#x}", err.code().0),
                "GraphicsCaptureItem::RemoveClosed failed"
            );
        }
        if let Err(err) = self.pool.Close() {
            debug!(
                hr = %format!("{:#x}", err.code().0),
                "Direct3D11CaptureFramePool::Close failed"
            );
        }
        debug!(
            generation = self.state.generation,
            copy_errors = self.state.counters.copy_errors.load(Ordering::Relaxed),
            "WGC capture session closed"
        );
    }
}

/// 采集线程启动成功后交还给消费线程的 D3D11 对象。
///
/// 设备与立即上下文在采集线程上创建（WGC 帧池要求设备由采集线程创建并持有），但**只在消费
/// 线程上使用**：复制、转换、编码都串行提交到这条线程。两个字段都是 COM 引用克隆，创建线程
/// 继续持有自己那份，对象生命周期不受影响。
struct CaptureReady {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}

/// 一个显示器的 WGC 采集源。
///
/// 创建时会在专用线程上完成 D3D11 设备、采集项、帧池与会话的建立；`next_frame` 只从
/// 「最新帧覆盖」通道取值，没有新帧时立即返回 `Ok(None)`，不忙等、不 sleep。
///
/// # 线程约束
///
/// `next_frame` 会在**调用线程**上执行采集纹理的 `CopyResource`。调用方必须保证随后在同一
/// 线程上做色彩转换/编码（也就是立即上下文的唯一使用者）；不能两个线程交替调用 `next_frame`
/// 并在别处并发使用同一块设备。
pub struct CaptureSource {
    /// 已捕获、等待复制到自持纹理的帧（回调线程 → 消费线程）。
    frames: LatestReceiver<CapturedFrame>,
    /// 跨重建共享的计数器与代号；`rebuilds` 也在这里累计。
    counters: Arc<CaptureCounters>,
    /// 当前会话的代号；消费者据此丢弃重建前的旧帧。
    generation: Arc<AtomicU64>,
    /// 当前活动 item 被关闭时写入的会话代号（`u64::MAX` 表示还没有任何 item 关闭）。
    closed_generation: Arc<AtomicU64>,
    /// 采集线程在重建失败时上报的错误。
    errors: Receiver<CaptureError>,
    control: Option<Sender<CaptureControl>>,
    display: Display,
    policy: RebuildPolicy,
    /// 采集纹理的复制目标池（只在消费线程上使用）。
    textures: Arc<TexturePool>,
    /// 采集设备；跨重建复用，复制目标的纹理由它创建。
    device: ID3D11Device,
    /// 设备唯一的立即上下文；`next_frame` 里的 `CopyResource` 在调用线程上提交到它。
    context: ID3D11DeviceContext,
    thread: Option<JoinHandle<()>>,
}

impl CaptureSource {
    /// 在专用采集线程上启动采集。
    pub fn start(display: &Display) -> Result<Self, CaptureError> {
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<CaptureReady, CaptureError>>(0);
        let (frame_tx, frame_rx) = latest();
        let (control_tx, control_rx) = mpsc::channel::<CaptureControl>();
        let (error_tx, error_rx) = mpsc::channel::<CaptureError>();
        let counters = Arc::new(CaptureCounters::default());
        let generation = Arc::new(AtomicU64::new(0));
        let closed_generation = Arc::new(AtomicU64::new(u64::MAX));

        let thread_display = display.clone();
        let thread_counters = Arc::clone(&counters);
        let thread_generation = Arc::clone(&generation);
        let thread_closed_generation = Arc::clone(&closed_generation);
        let thread = thread::Builder::new()
            .name("reachly-wgc-capture".to_string())
            .spawn(move || {
                capture_thread(
                    thread_display,
                    frame_tx,
                    thread_counters,
                    thread_generation,
                    thread_closed_generation,
                    ready_tx,
                    control_rx,
                    error_tx,
                );
            })?;

        let ready = match ready_rx.recv() {
            Ok(ready) => ready,
            Err(_) => {
                let _ = thread.join();
                return Err(CaptureError::ThreadStart(std::io::Error::other(
                    "capture thread exited before reporting readiness",
                )));
            }
        };
        match ready {
            Ok(ready) => Ok(Self {
                frames: frame_rx,
                counters,
                generation,
                closed_generation,
                errors: error_rx,
                control: Some(control_tx),
                display: display.clone(),
                policy: RebuildPolicy::new(display.width, display.height),
                textures: Arc::new(TexturePool::new()),
                device: ready.device,
                context: ready.context,
                thread: Some(thread),
            }),
            Err(err) => {
                let _ = thread.join();
                Err(err)
            }
        }
    }

    /// 取最新一帧；没有新帧时立即返回 `Ok(None)`。
    ///
    /// 每次调用都会检查两件事：当前 item 是否已关闭、显示器矩形是否变化。变化时发出重建请求
    /// 并返回 `Ok(None)`；重建后的首帧到达之前同样返回 `Ok(None)`（不会把旧帧或尺寸未知的
    /// 帧交给下游）。
    ///
    /// 返回 `Some(frame)` 之前会在**调用线程**上把 WGC 帧 `CopyResource` 到自持纹理（见
    /// [`CaptureSource`] 的线程约束）。复制失败会被计数并返回 `Ok(None)`，不会中断采集。
    /// Block until a frame may be available or `timeout` elapses.
    ///
    /// The WGC callback notifies this immediately on every frame, so the encode thread wakes on
    /// arrival instead of polling a timer — a `park_timeout(1 ms)` really sleeps one system timer
    /// tick (~15.6 ms), which used to be added to every frame's latency.
    pub fn wait_for_frame(&self, timeout: std::time::Duration) -> bool {
        self.frames.wait_timeout(timeout)
    }

    /// Take the latest captured frame, or `Ok(None)` when no new frame is ready.
    ///
    /// 每次调用都会检查两件事：当前 item 是否已关闭、显示器矩形是否变化。变化时发出重建请求
    /// 并返回 `Ok(None)`；重建后的首帧到达之前同样返回 `Ok(None)`（不会把旧帧或尺寸未知的
    /// 帧交给下游）。返回 `Some(frame)` 之前会在**调用线程**上把 WGC 帧 `CopyResource` 到
    /// 自持纹理（见 [`CaptureSource`] 的线程约束）。复制失败会被计数并返回 `Ok(None)`。
    pub fn next_frame(&mut self) -> Result<Option<Frame>, CaptureError> {
        // 1) item 关闭：终态，优先于任何尺寸变化。
        if self.closed_generation.load(Ordering::Acquire) == self.generation.load(Ordering::Acquire)
        {
            self.policy.on_event(Event::ItemClosed);
            return Err(CaptureError::ItemClosed);
        }
        // 2) 重建失败（例如显示器已经不在）：把采集线程的错误原样上报。
        if let Ok(error) = self.errors.try_recv() {
            return Err(error);
        }
        // 3) 取出当前代号的有效帧；旧代帧直接丢弃（drop 时关闭帧对象，把缓冲还给帧池）。
        while let Some(captured) = self.frames.try_recv() {
            if captured.generation != self.generation.load(Ordering::Acquire) {
                continue;
            }
            let action = self.policy.on_event(Event::FrameSize {
                width: captured.width,
                height: captured.height,
            });
            match action {
                Action::Continue => return self.copy_captured_frame(captured),
                Action::Rebuild => {
                    let width = captured.width;
                    let height = captured.height;
                    info!(
                        display = %self.display.name,
                        width,
                        height,
                        rebuild = self.policy.rebuilds(),
                        "rebuilding pipeline after the captured frame size changed"
                    );
                    return self.request_rebuild();
                }
                // 帧事件只会得到 Continue / Rebuild / Stop；防御性处理。
                Action::WaitForFirstFrame => return Ok(None),
                Action::Stop => return Err(CaptureError::ItemClosed),
            }
        }
        // 4) 重新读显示器矩形。WGC 是变化驱动的，分辨率切换后可能长时间没有新帧，
        //    只靠帧尺寸会永远发现不了变化。
        if let Ok((width, height)) = display::current_monitor_size(&self.display) {
            let previous = self.policy.expected_display_size();
            match self.policy.on_event(Event::DisplaySize { width, height }) {
                Action::Continue => {}
                Action::Rebuild => {
                    info!(
                        display = %self.display.name,
                        previous_width = previous.0,
                        previous_height = previous.1,
                        width,
                        height,
                        rebuild = self.policy.rebuilds(),
                        "rebuilding pipeline after the display size changed"
                    );
                    return self.request_rebuild();
                }
                Action::WaitForFirstFrame => return Ok(None),
                Action::Stop => return Err(CaptureError::ItemClosed),
            }
        }
        // 5) 本轮没有新帧。
        match self.policy.on_event(Event::Poll) {
            Action::Continue | Action::WaitForFirstFrame => Ok(None),
            Action::Rebuild => self.request_rebuild(),
            Action::Stop => Err(CaptureError::ItemClosed),
        }
    }

    /// 采集健康度计数器快照（原子读，不会阻塞采集）。
    pub fn stats(&self) -> CaptureStats {
        self.counters.snapshot()
    }

    /// 采集计数器的可克隆句柄，可在把 [`CaptureSource`] 移交给编码线程之后继续读取。
    ///
    /// 句柄只引用同一组原子计数器；采集热路径不会因此多任何锁或分配。
    pub fn stats_handle(&self) -> CaptureStatsHandle {
        CaptureStatsHandle {
            counters: Arc::clone(&self.counters),
        }
    }

    /// 采集所用的 D3D11 设备（句柄仍由本采集源拥有）。
    ///
    /// 下游（色彩转换、编码器）必须使用**同一块**设备：采集纹理不跨设备共享。返回的是借用，
    /// 需要跨线程交给编码线程时先 `clone()`（COM 引用计数克隆，设备因此不会在采集源析构后
    /// 提前消失，但对象仍归采集源创建、由其采集线程持有）。
    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    /// 采集设备唯一的立即上下文（句柄仍由本采集源拥有）。
    ///
    /// 只有采集源的消费线程可以提交命令到它；下游的转换/编码调用必须发生在同一线程上
    /// （见 [`CaptureSource`] 的线程约束）。
    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    /// 在调用线程上把 WGC 帧复制到自持纹理。
    ///
    /// 这是**唯一**在采集回调之外提交立即上下文命令的地方；调用线程就是随后做转换/编码的
    /// 线程，因此立即上下文始终只有一个使用者。
    fn copy_captured_frame(
        &mut self,
        captured: CapturedFrame,
    ) -> Result<Option<Frame>, CaptureError> {
        let target = match self
            .textures
            .acquire(&self.device, captured.width, captured.height)
        {
            Ok(target) => target,
            Err(err) => {
                self.counters.record_copy_error(&err);
                return Ok(None);
            }
        };
        // SAFETY: target 与 captured.texture 都是同尺寸、单 mip、单数组、非 MSAA 的 BGRA8
        // 纹理（target 刚按 captured 的尺寸取得），满足 CopyResource 的前置条件。立即上下文
        // 只在本调用线程上使用：采集回调不提交任何命令。
        //
        // 生命周期：CopyResource 先把复制命令排进立即上下文，随后 captured 被 drop，其 Drop
        // 调用 Direct3D11CaptureFrame::Close 把缓冲还给帧池。关闭发生在命令提交之后，帧池对
        // 同一缓冲区的下一次渲染不会排到这次复制之前。
        unsafe { self.context.CopyResource(&target, &captured.texture) };
        Ok(Some(Frame {
            texture: target,
            width: captured.width,
            height: captured.height,
            qpc_ticks: captured.qpc_ticks,
            system_relative_time_100ns: captured.system_relative_time_100ns,
            pool: Some(Arc::clone(&self.textures)),
        }))
    }

    fn request_rebuild(&mut self) -> Result<Option<Frame>, CaptureError> {
        let control = self
            .control
            .as_ref()
            .ok_or(CaptureError::CaptureThreadGone)?;
        control
            .send(CaptureControl::Rebuild)
            .map_err(|_| CaptureError::CaptureThreadGone)?;
        Ok(None)
    }
}

impl Drop for CaptureSource {
    fn drop(&mut self) {
        // 先关通道，回调即使还在跑也不会再往槽位里放帧。
        self.frames.close();
        if let Some(control) = self.control.take() {
            let _ = control.send(CaptureControl::Stop);
        }
        if let Some(thread) = self.thread.take() {
            // 会话与帧池必须由创建它们的采集线程关闭，否则进程退出时可能卡在 COM 清理上。
            if thread.join().is_err() {
                warn!("capture thread panicked during shutdown");
            }
        }
    }
}

/// 专用采集线程：初始化 COM MTA → 建立会话 → 处理重建/关闭指令。
///
/// 参数多是因为这条线程的每个输入都来自不同的所有者（帧槽、共享计数器、代号、控制/错误
/// 通道、就绪回执），拆成 struct 只会多一层转发，不会更清楚。
#[allow(clippy::too_many_arguments)]
fn capture_thread(
    display: Display,
    frames: LatestSender<CapturedFrame>,
    counters: Arc<CaptureCounters>,
    generation: Arc<AtomicU64>,
    closed_generation: Arc<AtomicU64>,
    ready: SyncSender<Result<CaptureReady, CaptureError>>,
    control: Receiver<CaptureControl>,
    errors: Sender<CaptureError>,
) {
    // WinRT 对象必须在已初始化 COM 的线程上创建。windows 0.101 的 `init_mta` 是
    // `CoIncrementMTAUsage`：MTA 在进程剩余生命周期内保持存活，没有需要持有的 guard。
    if let Err(err) = windows::core::init_mta() {
        let _ = ready.send(Err(winrt_error(
            "CoIncrementMTAUsage (windows::core::init_mta)",
            &err,
        )));
        return;
    }

    // 设备跨重建复用：下游（色彩转换/编码）已经绑定了这块设备，换设备会让新帧纹理无法直接
    // 交给编码器。重建只换采集项、帧池与会话。
    let device = match create_device_for_display(&display) {
        Ok(device) => device,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };

    let mut session = match open_capture(
        &display,
        &device,
        frames.clone(),
        Arc::clone(&counters),
        generation.load(Ordering::Acquire),
        Arc::clone(&closed_generation),
    ) {
        Ok(session) => session,
        Err(err) => {
            let _ = ready.send(Err(err));
            return;
        }
    };
    // 设备与立即上下文只交出 COM 引用克隆：采集线程继续持有自己的那份用于 WGC 帧池，
    // 消费线程只在 next_frame 的调用线程上使用上下文。
    if ready
        .send(Ok(CaptureReady {
            device: device.device.clone(),
            context: device.context.clone(),
        }))
        .is_err()
    {
        // 调用方在就绪前放弃；直接清理，避免泄漏一个仍在回调的会话。
        session.close();
        return;
    }

    let display_name = display.name.as_str();
    while let Ok(command) = control.recv() {
        match command {
            CaptureControl::Rebuild => {
                debug!(display = %display_name, "tearing down the capture session for a rebuild");
                session.close();
                // 先递增代号再建新会话：旧代回调如果还在发布帧，消费者会按代号丢弃。
                let next_generation = generation.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
                match open_capture(
                    &display,
                    &device,
                    frames.clone(),
                    Arc::clone(&counters),
                    next_generation,
                    Arc::clone(&closed_generation),
                ) {
                    Ok(rebuilt) => {
                        counters.rebuilds.fetch_add(1, Ordering::Relaxed);
                        session = rebuilt;
                        debug!(
                            generation = next_generation,
                            "capture session rebuilt; waiting for the first frame of the new generation"
                        );
                    }
                    Err(err) => {
                        // 重建失败必须让消费者看到错误，不能静默停在旧会话上。
                        let _ = errors.send(err);
                        return;
                    }
                }
            }
            CaptureControl::Stop => break,
        }
    }
    session.close();
}

/// 在调用线程上建立采集项、帧池、会话和事件注册（D3D11 设备由调用方持有）。
#[allow(clippy::too_many_arguments)]
fn open_capture(
    display: &Display,
    device: &D3dContext,
    frames: LatestSender<CapturedFrame>,
    counters: Arc<CaptureCounters>,
    generation: u64,
    closed_generation: Arc<AtomicU64>,
) -> Result<ActiveSession, CaptureError> {
    let display_name = display.name.as_str();
    let expected_width = display.width;
    let expected_height = display.height;

    let winrt_device = winrt_device(&device.device)?;
    let item = capture_item(display)?;
    let item_size = item
        .Size()
        .map_err(|err| winrt_error("GraphicsCaptureItem::Size", &err))?;
    if item_size.Width != expected_width as i32 || item_size.Height != expected_height as i32 {
        debug!(
            display = %display_name,
            item_width = item_size.Width,
            item_height = item_size.Height,
            display_width = expected_width,
            display_height = expected_height,
            "WGC item size differs from the display's physical size; frames follow the item size"
        );
    }

    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &winrt_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        FRAME_POOL_BUFFER_COUNT,
        item_size,
    )
    .map_err(|err| winrt_error("Direct3D11CaptureFramePool::CreateFreeThreaded", &err))?;
    let session = pool
        .CreateCaptureSession(&item)
        .map_err(|err| winrt_error("Direct3D11CaptureFramePool::CreateCaptureSession", &err))?;
    session
        .SetIsCursorCaptureEnabled(false)
        .map_err(|err| winrt_error("GraphicsCaptureSession::SetIsCursorCaptureEnabled", &err))?;
    // 去掉捕获边框的要求不是所有 Windows 版本/策略都允许，失败只记 debug，不能因此失败。
    if let Err(err) = session.SetIsBorderRequired(false) {
        debug!(
            hr = %format!("{:#x}", err.code().0),
            "SetIsBorderRequired(false) is unavailable; the capture border may stay visible"
        );
    }

    // item 关闭事件只对**当前这一代**生效：handler 里带上本代代号，消费者按代号比较，
    // 旧会话迟到的 Closed 事件不会误杀刚重建好的新会话。
    let closed_flag = Arc::clone(&closed_generation);
    let closed_handler: TypedEventHandler<GraphicsCaptureItem, IInspectable> =
        TypedEventHandler::new(
            move |_sender: windows::core::Ref<'_, GraphicsCaptureItem>, _args| {
                closed_flag.store(generation, Ordering::Release);
                Ok(())
            },
        );
    let closed_token = item
        .Closed(&closed_handler)
        .map_err(|err| winrt_error("GraphicsCaptureItem::Closed", &err))?;

    // 重建后显示器尺寸可能已经变了；基线取「当前」显示器尺寸，避免首帧被误判为尺寸变化。
    let baseline =
        display::current_monitor_size(display).unwrap_or((expected_width, expected_height));
    let state = Arc::new(CaptureState {
        frames,
        size: Mutex::new(baseline),
        counters,
        generation,
    });

    let handler_state = Arc::clone(&state);
    let handler: TypedEventHandler<Direct3D11CaptureFramePool, IInspectable> =
        TypedEventHandler::new(
            move |sender: windows::core::Ref<'_, Direct3D11CaptureFramePool>, _args| {
                // sender 就是触发事件的帧池；用它而不是自己保存一份，避免 COM 与 Arc 互相引用成环。
                if let Some(pool) = sender.as_ref() {
                    handler_state.on_frame_arrived(pool);
                }
                Ok(())
            },
        );
    // token 与 handler 都必须留住：token 用来解注册，handler 由帧池持有，提前丢弃它会收不到帧。
    let frame_arrived_token = pool
        .FrameArrived(&handler)
        .map_err(|err| winrt_error("Direct3D11CaptureFramePool::FrameArrived", &err))?;
    session
        .StartCapture()
        .map_err(|err| winrt_error("GraphicsCaptureSession::StartCapture", &err))?;
    debug!(
        display = %display_name,
        frame_arrived_token,
        generation,
        "WGC capture started"
    );

    Ok(ActiveSession {
        session,
        pool,
        item,
        frame_arrived_token,
        closed_token,
        state,
    })
}

/// 建 `IGraphicsCaptureItemInterop` 并 `CreateForMonitor`。
///
/// 获取 interop 的最终方式：`RoGetActivationFactory("Windows.Graphics.Capture.GraphicsCaptureItem")`
/// 拿到该类的激活工厂，再 QI 到 `IGraphicsCaptureItemInterop`——这正是
/// `windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()` 做的事，
/// 也是 C++/WinRT 文档里 `RoGetActivationFactory + IID_IGraphicsCaptureItemInterop` 的等价写法。
fn capture_item(display: &Display) -> Result<GraphicsCaptureItem, CaptureError> {
    let interop: IGraphicsCaptureItemInterop =
        factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(|err| {
            winrt_error(
                "RoGetActivationFactory(Windows.Graphics.Capture.GraphicsCaptureItem)",
                &err,
            )
        })?;
    let monitor = monitor_handle(display)?;
    // SAFETY: `monitor` was validated with GetMonitorInfoW on this thread; CreateForMonitor only
    // reads the handle and returns a new capture item reference.
    unsafe { interop.CreateForMonitor(monitor) }
        .map_err(|err| winrt_error("IGraphicsCaptureItemInterop::CreateForMonitor", &err))
}

/// `DisplayId` 里存的是 HMONITOR 句柄值；用它之前先确认句柄仍然描述一个真实显示器。
fn monitor_handle(display: &Display) -> Result<HMONITOR, CaptureError> {
    if display.id.0 == 0 {
        return Err(CaptureError::Win32 {
            context: "DisplayId holds a null HMONITOR",
            hr: 0,
        });
    }
    let monitor = HMONITOR(display.id.0 as _);
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is a correctly sized MONITORINFO out-parameter for `monitor`; the call only
    // reads the handle and writes the struct.
    if !unsafe { GetMonitorInfoW(monitor, &raw mut info) }.as_bool() {
        return Err(CaptureError::Win32 {
            context: "GetMonitorInfoW (validating DisplayId)",
            hr: windows::core::Error::from_thread().code().0,
        });
    }
    Ok(monitor)
}

/// 把 D3D11 设备包装成 WinRT 的 `IDirect3DDevice`，WGC 帧池需要它。
fn winrt_device(device: &ID3D11Device) -> Result<IDirect3DDevice, CaptureError> {
    let dxgi_device: IDXGIDevice = device
        .cast()
        .map_err(|err| winrt_error("ID3D11Device -> IDXGIDevice", &err))?;
    // SAFETY: CreateDirect3D11DeviceFromDXGIDevice wraps the supplied DXGI device; it only reads
    // the interface and returns a new WinRT device reference.
    let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
        .map_err(|err| winrt_error("CreateDirect3D11DeviceFromDXGIDevice", &err))?;
    inspectable
        .cast()
        .map_err(|err| winrt_error("IInspectable -> IDirect3DDevice", &err))
}

fn winrt_error(context: &'static str, error: &windows::core::Error) -> CaptureError {
    CaptureError::Winrt {
        context,
        hr: error.code().0,
    }
}

/// 帧到达时刻的 QPC 计数；查询失败返回 0（不影响采集本身）。
fn query_performance_counter() -> i64 {
    let mut ticks = 0i64;
    // SAFETY: QueryPerformanceCounter writes one i64 to the supplied pointer.
    if unsafe { QueryPerformanceCounter(&raw mut ticks) }.is_err() {
        return 0;
    }
    ticks
}
