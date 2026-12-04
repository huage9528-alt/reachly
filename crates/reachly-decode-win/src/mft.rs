//! H.264 解码 MFT 的枚举、配置与解码循环。
//!
//! 设计约束（见 spec §3.6 与 AGENTS.md 红线 1）：
//!
//! - 优先用 `MFT_ENUM_FLAG_HARDWARE` 枚举到、且接受 D3D11 device manager 的 H.264 解码
//!   MFT：输出直接是显存里的 NV12 surface，解码结果不经过 CPU。
//! - 没有硬解时退到软件解码 MFT（Windows 自带的 Microsoft H.264 Decoder MFT）：它的输出
//!   在系统内存，由 `crate::texture` 上传成纹理。这条路径必须随帧上报
//!   [`DecoderBackend::Software`]，属于显式降级。软件解码器**不绑** D3D11 device manager：
//!   软解固定走系统内存 NV12，路径可测；manager 只属于硬件解码 MFT。
//! - 输入是**一整个 Annex-B access unit**（含起始码，含带内 SPS/PPS），一个 `IMFSample`。
//!   输入 sample 复用：同一个 `IMFMediaBuffer` 每次只改长度与内容，热路径不新建 COM 对象。
//! - 必须给解码 MFT 设 `CODECAPI_AVLowLatencyMode = 1`：不开低延迟模式时，Microsoft
//!   H.264 解码器会把输出压在重排缓冲里（实现机实测第一帧 `ProcessOutput` 返回
//!   `MF_E_TRANSFORM_NEED_MORE_INPUT`，连续喂多个 AU 也不出帧）。远程桌面要的就是
//!   「立刻出帧」，所以这是功能前提，不是优化。
//! - 类型协商顺序固定为**先输入（H.264）后输出（NV12）**；反了会 `MF_E_INVALIDMEDIATYPE`。
//!   只设了 major/subtype 的输入类型会让解码器给出一个 placeholder 输出类型（实测是
//!   1920×1080），真实尺寸在第一批输入之后通过 `MF_E_TRANSFORM_STREAM_CHANGE` 给出。
//! - 解码器可以在第一帧输出前回 `MF_E_TRANSFORM_STREAM_CHANGE`（典型原因：真实 coded
//!   尺寸是 16 对齐的，例如 1920×1080 会被改成 1920×1088，并用
//!   `MF_MT_MINIMUM_DISPLAY_APERTURE` 标出可见区域）。收到后重新选 NV12 输出类型并继续。
//! - `MF_E_TRANSFORM_NEED_MORE_INPUT` 只是「当前没有输出」，不是错误：返回 `Ok(None)`。
//! - 分辨率变化（coded 尺寸变化）时按 MF 约定 `MFT_MESSAGE_COMMAND_FLUSH` 丢弃重排中的
//!   旧帧，再 `MFT_MESSAGE_NOTIFY_START_OF_STREAM` 重新进入 streaming；纹理池按新尺寸重建。
//! - 硬件解码 MFT 往往是异步 MFT：解锁 `MF_TRANSFORM_ASYNC_UNLOCK` 之后仍然通过
//!   `IMFMediaEventGenerator` 发 `METransformNeedInput` / `METransformHaveOutput`，客户端
//!   必须等到对应事件再 `ProcessInput` / `ProcessOutput`（与编码器 crate 同一套模式）。
//!
//! # 线程与 COM
//!
//! [`H264Decoder`] **不是 `Send`**，必须在创建它的线程上使用（Media Foundation MFT 与
//! D3D11 立即上下文都有线程亲和性）。调用方负责在该线程上初始化 COM（MTA）。

use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::slice;
use std::sync::OnceLock;

use tracing::debug;
use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVLowLatencyMode, IMFActivate, IMFAttributes, IMFDXGIBuffer, IMFDXGIDeviceManager,
    IMFMediaBuffer, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, MEError, METransformDrainComplete,
    METransformHaveOutput, METransformNeedInput, MF_E_BUFFERTOOSMALL, MF_E_NO_MORE_TYPES,
    MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE,
    MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MF_SA_D3D11_BINDFLAGS, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFCreateDXGIDeviceManager, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFSTARTUP_FULL, MFStartup,
    MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ALL, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFVideoFormat_H264, MFVideoFormat_NV12,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{GUID, Interface, PWSTR};

use crate::annexb;
use crate::error::DecodeError;
use crate::texture::{FRAME_TEXTURE_RING, FrameTextures};
use crate::{DecoderBackend, DecoderCapabilities, DecoderConfig, reported_backend, select_backend};

/// Media Foundation 时间戳的单位：100ns。
///
/// 解码器不依赖绝对时间戳，只需要单调递增（输出 sample 的时间戳会跟着输入走，本 crate
/// 不用它做呈现节奏判断——呈现是「最新帧生效」语义）。这里用 30fps 的步长，纯粹为了让
/// 时间戳看起来合理、并在日志里可读。
const TIMESTAMP_STEP: i64 = 333_333;

/// 输入 sample 的初始缓冲大小。典型 1080p 关键帧远小于它，只有遇到更大的 AU 才扩容。
const INITIAL_INPUT_BUFFER_SIZE: u32 = 512 * 1024;

/// 调用方提供输出 sample 时的初始缓冲下限（`MFT_OUTPUT_STREAM_INFO::cbSize` 为 0 时使用）。
const MIN_OUTPUT_BUFFER_SIZE: u32 = 1024 * 1024;
/// 输出缓冲的防御性上限。超过它说明解码器报告的尺寸异常，宁可报错也不无限扩容。
const MAX_OUTPUT_BUFFER_SIZE: u32 = 64 * 1024 * 1024;

/// 同步 MFT 一次 `decode` 里允许的 `ProcessOutput` 次数（每次最多一帧）。
const MAX_OUTPUTS_PER_CALL: usize = 256;
/// 异步 MFT 一次 `decode` 里允许处理的事件数（防止事件风暴把线程锁死）。
const MAX_EVENTS_PER_CALL: usize = 100_000;
/// 处理一次 `ProcessOutput` 时允许的 `MF_E_TRANSFORM_STREAM_CHANGE` 次数。
const MAX_STREAM_CHANGES: usize = 4;
/// 已解出、尚未交给调用方的帧数上限。
///
/// 必须**严格小于**纹理环形池的大小：待交付帧持有环形池里的纹理，队列深度一旦达到环
/// 大小，下一次解码就会覆盖仍被持有的纹理。下面用 const 断言把这条不变式锁死，而不是
/// 只在注释里约定。
///
/// 正常 H.264（无 B 帧、低延迟）一进一出；B 帧重排会短暂多出一两帧。超过上限说明码流或
/// 解码器异常，报错而不是让内存无界增长。
const MAX_READY_FRAMES: usize = FRAME_TEXTURE_RING - 1;
const _: () = assert!(MAX_READY_FRAMES < FRAME_TEXTURE_RING);

/// Media Foundation 是否已经启动成功的进程级缓存。
///
/// `MFStartup` 是引用计数的，但本 crate 有意**不**调用 `MFShutdown`：进程内可能还有别的
/// 解码器/编码器线程在用 MF，某个 [`H264Decoder`] drop 时把平台关掉会是灾难。进程退出时
/// 由系统回收。
static MF_STARTUP: OnceLock<Result<(), i32>> = OnceLock::new();

/// 确保 Media Foundation 平台已启动（进程内只真正调用一次 `MFStartup`）。
///
/// 调用方仍需自己初始化 COM（`windows::core::init_mta()`），因为 MFT 的激活走 COM。
fn ensure_media_foundation() -> Result<(), DecodeError> {
    let outcome = MF_STARTUP.get_or_init(|| {
        // SAFETY: MFStartup 只接受两个标量参数；MF_VERSION / MFSTARTUP_FULL 是 SDK 常量。
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.map_err(|err| err.code().0)
    });
    match *outcome {
        Ok(()) => Ok(()),
        Err(hr) => Err(DecodeError::MediaFoundation {
            context: "MFStartup",
            hr,
        }),
    }
}

/// 把一次失败的 Media Foundation 调用转成 [`DecodeError::MediaFoundation`]。
fn mf_error(context: &'static str, error: &windows::core::Error) -> DecodeError {
    DecodeError::MediaFoundation {
        context,
        hr: error.code().0,
    }
}

/// 共享的 DXGI device manager：把解码 MFT 绑到调用方提供的 D3D11 设备上。
///
/// MFT 只保存 manager 裸指针，因此 [`H264Decoder`] 必须持有这个 COM 引用，保证 manager
/// 比 MFT 活得久。
struct DeviceManager {
    manager: IMFDXGIDeviceManager,
}

impl DeviceManager {
    fn new(device: &ID3D11Device) -> Result<Self, DecodeError> {
        let mut reset_token = 0u32;
        let mut manager: Option<IMFDXGIDeviceManager> = None;
        // SAFETY: 两个 out-parameter 都是已初始化的栈变量；成功时返回一个新的 manager
        // 引用并写入 reset token。
        unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut manager) }
            .map_err(|err| mf_error("MFCreateDXGIDeviceManager", &err))?;
        let manager = manager.ok_or(DecodeError::MediaFoundation {
            context: "MFCreateDXGIDeviceManager returned a null manager",
            hr: E_POINTER.0,
        })?;
        // SAFETY: `device` 是调用方持有的活设备，`reset_token` 来自刚刚创建它的
        // MFCreateDXGIDeviceManager，token 与 manager 必须配对。
        unsafe { manager.ResetDevice(device, reset_token) }
            .map_err(|err| mf_error("IMFDXGIDeviceManager::ResetDevice", &err))?;
        Ok(Self { manager })
    }

    /// 把 manager 绑到 MFT 上。必须在协商输入/输出类型**之前**调用。
    fn bind(&self, transform: &IMFTransform) -> Result<(), DecodeError> {
        // SAFETY: MFT_MESSAGE_SET_D3D_MANAGER 要求 ulParam 是 IMFDXGIDeviceManager 指针；
        // self 由 H264Decoder 持有，保证比 MFT 活得久。
        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, self.manager.as_raw() as usize)
        }
        .map_err(|err| {
            mf_error(
                "IMFTransform::ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER)",
                &err,
            )
        })
    }
}

/// 枚举到的解码器候选。
struct Candidate {
    activate: IMFActivate,
    name: String,
    /// 是否来自硬件枚举（`MFT_ENUM_FLAG_HARDWARE`）。
    hardware: bool,
    /// 是否在 `IMFActivate` 属性上声明 `MF_SA_D3D11_AWARE`。
    d3d11_aware: bool,
}

/// 已协商好的解码输出格式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OutputFormat {
    /// 解码器 surface 的 coded 尺寸（16 对齐后的真实分配尺寸）。
    coded: (u32, u32),
    /// 可见尺寸（来自 `MF_MT_MINIMUM_DISPLAY_APERTURE`，缺省等于 coded）。
    visible: (u32, u32),
    /// 系统内存输出时每行的字节数。
    stride: u32,
}

/// 一帧解码结果：一张自有 NV12 纹理 + 可见尺寸 + 实际后端。
///
/// 纹理来自解码器内部 [`FRAME_TEXTURE_RING`] 张纹理的环形池：一张纹理要等**再解出 3 帧**
/// 才会被复用，所以消费方至少可以安全持有 2 帧；解码器内部待交付队列最多 2 帧，尚未交付
/// 的帧不会被覆盖（这两个数由 `mft::MAX_READY_FRAMES` 的 const 断言绑定在一起）。更久地
/// 持有某一帧会看到更新的画面，这与「最新帧生效」的管线语义一致。
/// 纹理带 `D3D11_BIND_SHADER_RESOURCE`，渲染线程可以直接 `CreateShaderResourceView`。
///
/// `width`/`height` 是**可见尺寸**，可能小于纹理的 coded 尺寸（例如 1920×1080 的纹理
/// 实际是 1920×1088）：渲染方按可见尺寸算比例，并按 `width / texture_width` 之类归一化
/// 采样范围，避免把底部对齐填充画出来。
pub struct DecodedFrame {
    /// NV12 纹理（`D3D11_BIND_SHADER_RESOURCE`）。
    pub texture: ID3D11Texture2D,
    /// 可见宽度（像素，偶数）。
    pub width: u32,
    /// 可见高度（像素，偶数）。
    pub height: u32,
    /// 这一帧的实际解码后端；软解或 CPU 上传都是 [`DecoderBackend::Software`]（降级）。
    pub backend: DecoderBackend,
}

/// 复用的输入 sample：一个 `IMFSample` + 它的 `IMFMediaBuffer`。
///
/// `IMFSample` 的 buffer 一旦 `AddBuffer` 就不能替换，所以扩容时整个重建；稳态下每帧只
/// `Lock`/写/`Unlock` 一次，不分配 COM 对象。
struct InputSample {
    sample: IMFSample,
    buffer: IMFMediaBuffer,
    capacity: u32,
}

impl InputSample {
    fn new(capacity: u32) -> Result<Self, DecodeError> {
        // SAFETY: MFCreateMemoryBuffer 只接受一个容量标量，返回新的 buffer 引用。
        let buffer = unsafe { MFCreateMemoryBuffer(capacity) }
            .map_err(|err| mf_error("MFCreateMemoryBuffer", &err))?;
        // SAFETY: MFCreateSample 无指针参数，返回一个新的空 sample。
        let sample = unsafe { MFCreateSample() }.map_err(|err| mf_error("MFCreateSample", &err))?;
        // SAFETY: sample 是空的活 sample，buffer 是活的；AddBuffer 各持一份引用。
        unsafe { sample.AddBuffer(&buffer) }
            .map_err(|err| mf_error("IMFSample::AddBuffer", &err))?;
        Ok(Self {
            sample,
            buffer,
            capacity,
        })
    }

    /// 把一个 Annex-B access unit 写进复用的输入 sample（必要时扩容）。
    fn write(&mut self, data: &[u8]) -> Result<(), DecodeError> {
        let length = u32::try_from(data.len()).map_err(|_| DecodeError::BufferTooSmall {
            needed: u32::MAX,
            capacity: self.capacity,
        })?;
        if length > self.capacity {
            let capacity = length
                .checked_next_power_of_two()
                .unwrap_or(length)
                .max(INITIAL_INPUT_BUFFER_SIZE);
            *self = Self::new(capacity)?;
        }

        let mut destination: *mut u8 = std::ptr::null_mut();
        // SAFETY: Lock 写 buffer 指针；第二个 out-parameter 可省略，第三个拿到当前长度。
        unsafe { self.buffer.Lock(&mut destination, None, None) }
            .map_err(|err| mf_error("IMFMediaBuffer::Lock(decoder input)", &err))?;
        if destination.is_null() {
            // SAFETY: 与上面的 Lock 配对；失败路径必须 Unlock。
            unsafe {
                let _ = self.buffer.Unlock();
            }
            return Err(DecodeError::InvalidState(
                "decoder input buffer lock returned a null pointer",
            ));
        }
        // SAFETY: Lock 保证 [destination, destination + capacity) 在 Unlock 前可写，
        // 且 data.len() <= capacity（上面已扩容）。
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), destination, data.len());
        }
        // SAFETY: buffer 处于锁定状态，长度字段可在解锁前更新。
        let length_result = unsafe { self.buffer.SetCurrentLength(length) };
        // SAFETY: 与上面的 Lock 配对。
        let unlock_result = unsafe { self.buffer.Unlock() };
        length_result.map_err(|err| mf_error("IMFMediaBuffer::SetCurrentLength", &err))?;
        unlock_result.map_err(|err| mf_error("IMFMediaBuffer::Unlock", &err))?;
        Ok(())
    }
}

/// H.264 解码器。
///
/// # 线程与 COM
///
/// 不是 `Send`：MFT 与 D3D11 立即上下文都有线程亲和性。必须在创建它的线程上调用
/// [`H264Decoder::decode`]，并在该线程上初始化 COM（MTA）。
///
/// # 生命周期
///
/// 持有 `IMFActivate`：部分硬件 MFT 的显存资源要到 `ShutdownObject` 才彻底释放。
/// `Drop` 会发送 `MFT_MESSAGE_NOTIFY_END_OF_STREAM` / `END_STREAMING` 并 `ShutdownObject`。
pub struct H264Decoder {
    transform: IMFTransform,
    activate: IMFActivate,
    /// MFT 只保存 manager 裸指针，这里持有 COM 引用保证它比 MFT 活得久。
    _manager: Option<DeviceManager>,
    /// 异步 MFT 的事件源；`None` 表示这个 MFT 走同步 ProcessInput/ProcessOutput。
    events: Option<IMFMediaEventGenerator>,
    textures: FrameTextures,
    capabilities: DecoderCapabilities,
    backend: DecoderBackend,
    name: String,
    /// 已协商的输出格式。`H264Decoder::new` 成功返回即保证它已经协商好（拿不到 NV12 输出
    /// 类型的候选会被拒绝并换下一个），因此解码路径上没有「还没有输出类型」的分支。
    format: OutputFormat,
    /// MFT 是否自己分配输出 sample（D3D11 解码器通常是）。
    output_provides_samples: bool,
    /// 调用方提供输出 sample 时复用的 sample。
    output_sample: Option<IMFSample>,
    /// 输出缓冲容量（扩容时增长）。
    output_buffer_size: u32,
    /// 复用的输入 sample。
    input: InputSample,
    /// 下一个输入 sample 的 MF 时间戳（单调递增即可）。
    timestamp: i64,
    /// 已解出、尚未交给调用方的帧。
    ready: VecDeque<DecodedFrame>,
    /// 是否已经消费过 `METransformNeedInput` 但还没用它喂输入。
    needs_input: bool,
    /// 已成功解出的帧数：用来区分「首帧前的 STREAM_CHANGE」与真正的分辨率变化。
    decoded_frames: u64,
}

impl H264Decoder {
    /// 在调用方的 D3D11 设备上创建解码器。
    ///
    /// 枚举硬件与软件解码 MFT，按 [`select_backend`] 的顺序逐个尝试；首选后端不可用时
    /// 如实退到另一个（此时 [`H264Decoder::backend`] 返回实际后端）。
    ///
    /// 返回 `Ok` 保证输出类型（NV12）已经在配置期协商完成：拿不到 NV12 输出类型的候选
    /// 会被拒绝并换下一个。这样解码路径不需要「等第一帧 STREAM_CHANGE 再协商」的死分支
    /// （那条路不可达：喂输入之前没有别的办法建立输出类型）。
    ///
    /// 内部通过 `ID3D11Device::GetImmediateContext` 取得立即上下文（软件上传与 GPU 拷贝
    /// 用）。调用方必须保证同一线程上串行使用该设备——这正是 spec 的控端线程模型。
    pub fn new(device: &ID3D11Device, config: DecoderConfig) -> Result<Self, DecodeError> {
        ensure_media_foundation()?;
        let hardware = enumerate_decoders(hardware_flags(), true);
        let software = enumerate_decoders(software_flags(), false);
        let capabilities = DecoderCapabilities {
            hardware_available: !hardware.is_empty(),
            software_available: !software.is_empty(),
        };
        let preferred = select_backend(capabilities, config)?;
        let order: [(DecoderBackend, &[Candidate]); 2] = if preferred == DecoderBackend::Hardware {
            [
                (DecoderBackend::Hardware, &hardware),
                (DecoderBackend::Software, &software),
            ]
        } else {
            [
                (DecoderBackend::Software, &software),
                (DecoderBackend::Hardware, &hardware),
            ]
        };

        let mut last_failure: Option<DecodeError> = None;
        for (backend, candidates) in order {
            for candidate in candidates {
                match Self::from_candidate(candidate, backend, capabilities, device) {
                    Ok(decoder) => {
                        debug!(
                            mft = %candidate.name,
                            backend = backend.as_str(),
                            "h.264 decoder configured"
                        );
                        return Ok(decoder);
                    }
                    Err(err) => {
                        debug!(
                            mft = %candidate.name,
                            backend = backend.as_str(),
                            error = %err,
                            "decoder candidate was rejected"
                        );
                        last_failure = Some(err);
                    }
                }
            }
        }
        Err(last_failure.unwrap_or(DecodeError::NoDecoder {
            hardware_available: capabilities.hardware_available,
            software_available: capabilities.software_available,
        }))
    }

    fn from_candidate(
        candidate: &Candidate,
        backend: DecoderBackend,
        capabilities: DecoderCapabilities,
        device: &ID3D11Device,
    ) -> Result<Self, DecodeError> {
        // SAFETY: activate 是活对象；ActivateObject 返回一个新的 COM 引用。
        let transform: IMFTransform = unsafe { candidate.activate.ActivateObject() }
            .map_err(|err| mf_error("IMFActivate::ActivateObject(H264 decoder)", &err))?;
        // SAFETY: GetAttributes 返回 MFT 属性存储的新引用。
        let attributes: IMFAttributes = unsafe { transform.GetAttributes() }
            .map_err(|err| mf_error("IMFTransform::GetAttributes", &err))?;
        // SAFETY: 只读可选属性；读不到就用候选表里的信息。
        let is_async = unsafe { attributes.GetUINT32(&MF_TRANSFORM_ASYNC) }
            .map(|value| value != 0)
            .unwrap_or(false);
        // SAFETY: 同上，只读一个可选属性。
        let d3d11_aware = unsafe { attributes.GetUINT32(&MF_SA_D3D11_AWARE) }
            .map(|value| value != 0)
            .unwrap_or(candidate.d3d11_aware);

        // 异步 MFT 必须先解锁，否则 SetInputType 会返回 MF_E_TRANSFORM_ASYNC_LOCKED。
        if is_async {
            // SAFETY: MF_TRANSFORM_ASYNC_UNLOCK 是布尔属性，值 1 表示解锁。
            if let Err(err) = unsafe { attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) } {
                debug!(
                    mft = %candidate.name,
                    hr = %format!("{:#x}", err.code().0),
                    "unlocking the async decoder mft failed"
                );
            }
        }

        // 低延迟模式：不开它，MS H.264 解码器会把输出压在重排缓冲里（实测第一帧
        // ProcessOutput 返回 MF_E_TRANSFORM_NEED_MORE_INPUT，喂多个 AU 也不出帧）。
        // 远程桌面要的就是「立刻出帧」，所以这是必须项而不是优化项；属性不被接受时
        // 只记 debug，不阻断候选（部分 MFT 默认就是低延迟的）。
        // SAFETY: 布尔属性，值 1 表示开启。
        if let Err(err) = unsafe { attributes.SetUINT32(&CODECAPI_AVLowLatencyMode, 1) } {
            debug!(
                mft = %candidate.name,
                hr = %format!("{:#x}", err.code().0),
                "decoder rejected CODECAPI_AVLowLatencyMode"
            );
        }

        // 硬解必须绑 D3D11 manager（否则输出会回落到系统内存，那就是降级路径，不该继续
        // 算作 Hardware）。软件解码器**不绑** manager：软解按系统内存 NV12 输出，由本
        // crate 上传成纹理，路径固定、可测试。
        let manager = if backend == DecoderBackend::Hardware {
            let manager = DeviceManager::new(device)?;
            manager.bind(&transform)?;
            Some(manager)
        } else {
            None
        };

        // 输入类型：只要求 major=video、subtype=H264（Annex-B，SPS/PPS 在带内）。
        // 先输入后输出是 MF 的固定顺序。
        let input = new_h264_input_type()?;
        if backend == DecoderBackend::Hardware {
            // 让硬解创建的 surface 带 SRV 绑定标志：有的驱动默认不给。软解不需要，也就
            // 不给软件 MFT 塞无关属性。
            // SAFETY: input 是活媒体类型；属性值是标量。
            let _ = unsafe {
                input.SetUINT32(&MF_SA_D3D11_BINDFLAGS, D3D11_BIND_SHADER_RESOURCE.0 as u32)
            };
        }
        // SAFETY: input 是活的媒体类型，流 ID 0 是单流 MFT 的唯一输入流。
        unsafe { transform.SetInputType(0, &input, 0) }.map_err(|err| {
            DecodeError::MediaTypeRejected {
                stage: "decoder input (h264 annex-b)",
                hr: err.code().0,
            }
        })?;

        // 输出类型必须在配置期就协商成功。不能指望「等第一帧的 STREAM_CHANGE 再协商」当兜底：
        // STREAM_CHANGE 只会在 ProcessInput 之后由 ProcessOutput 返回，而在拿到输出类型之前
        // 既没法给调用方提供输出 sample，也没有别的路径能建立它——结果就是 new() 看似成功、
        // 但每次 decode() 都在喂输入前失败，兜底永远不可达。
        // 拿不到 NV12 输出类型的候选直接拒绝，让 new() 继续试下一个候选；因此
        // `H264Decoder::new` 返回 Ok 就保证 `self.format` 已就绪。
        let format = Self::negotiate_output_type(&transform)?;

        // SAFETY: 类型已协商，GetOutputStreamInfo 只写一个描述结构。
        let stream_info = unsafe { transform.GetOutputStreamInfo(0) }
            .map_err(|err| mf_error("IMFTransform::GetOutputStreamInfo", &err))?;
        let output_provides_samples =
            (stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        let output_buffer_size = stream_info.cbSize.max(MIN_OUTPUT_BUFFER_SIZE);

        // 开始接收数据前通知 MFT 进入 streaming 状态。失败就换下一个候选：异步 MFT 没
        // 进入 streaming 就永远不发 NeedInput，等待会挂死，不如早点失败。
        // SAFETY: 两条消息都只带标量参数。
        unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0) }
            .map_err(|err| mf_error("IMFTransform::ProcessMessage(BEGIN_STREAMING)", &err))?;
        // SAFETY: 同上。
        if let Err(err) = unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0) }
        {
            debug!(
                mft = %candidate.name,
                hr = %format!("{:#x}", err.code().0),
                "MFT_MESSAGE_NOTIFY_START_OF_STREAM was rejected"
            );
        }

        let events: Option<IMFMediaEventGenerator> = transform.cast().ok();
        // SAFETY: device 是活的 D3D11 设备；GetImmediateContext 返回设备立即上下文的新引用。
        let context: ID3D11DeviceContext =
            unsafe { device.GetImmediateContext() }.map_err(|err| DecodeError::Win32 {
                context: "ID3D11Device::GetImmediateContext",
                hr: err.code().0,
            })?;
        let textures = FrameTextures::new(device.clone(), context);

        debug!(
            mft = %candidate.name,
            hardware = candidate.hardware,
            backend = backend.as_str(),
            d3d11_aware,
            async_mft = is_async,
            event_driven = events.is_some(),
            provides_samples = output_provides_samples,
            decoder_output_buffer = stream_info.cbSize,
            "h.264 decoder mft capabilities"
        );

        Ok(Self {
            transform,
            activate: candidate.activate.clone(),
            _manager: manager,
            events,
            textures,
            capabilities,
            backend,
            name: candidate.name.clone(),
            format,
            output_provides_samples,
            output_sample: None,
            output_buffer_size,
            input: InputSample::new(INITIAL_INPUT_BUFFER_SIZE)?,
            timestamp: 0,
            ready: VecDeque::new(),
            needs_input: false,
            decoded_frames: 0,
        })
    }

    /// 选中的解码 MFT 友好名（诊断用）。
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 实际使用的解码后端：软解或 CPU 上传路径会返回 [`DecoderBackend::Software`]。
    pub fn backend(&self) -> DecoderBackend {
        self.backend
    }

    /// 创建时探测到的能力（硬件/软件解码 MFT 是否存在）。
    pub fn capabilities(&self) -> DecoderCapabilities {
        self.capabilities
    }

    /// 解码一整个 Annex-B access unit，返回这一轮解出的帧（可能没有）。
    ///
    /// - 输入非法（空、没有起始码）返回 [`DecodeError::EmptyAccessUnit`] /
    ///   [`DecodeError::NoNalUnits`]，不碰 MFT。
    /// - 解码器需要更多输入（`MF_E_TRANSFORM_NEED_MORE_INPUT`）时返回 `Ok(None)`。
    /// - 一帧输入最多产出有限帧（B 帧重排的余量）；多出来的帧留到后续调用按序返回。
    pub fn decode(&mut self, au: &[u8]) -> Result<Option<DecodedFrame>, DecodeError> {
        annexb::validate_access_unit(au)?;

        self.input.write(au)?;
        let sample = self.input.sample.clone();
        // SAFETY: sample 是活引用；时间戳是标量且严格递增。
        unsafe { sample.SetSampleTime(self.timestamp) }
            .map_err(|err| mf_error("IMFSample::SetSampleTime", &err))?;
        self.timestamp = self.timestamp.saturating_add(TIMESTAMP_STEP);

        self.push_input(&sample)?;
        self.collect_outputs()?;
        Ok(self.ready.pop_front())
    }

    /// 把输入 sample 交给 MFT，必要时先等它要输入。
    fn push_input(&mut self, sample: &IMFSample) -> Result<(), DecodeError> {
        if self.events.is_some() {
            self.ensure_ready_for_input()?;
        }
        // SAFETY: sample 在本调用期间保持存活，ProcessInput 会自己持引用。
        match unsafe { self.transform.ProcessInput(0, sample, 0) } {
            Ok(()) => Ok(()),
            Err(err) if err.code() == MF_E_NOTACCEPTING => {
                // MF 的约定：先取走待取输出，再重试一次 ProcessInput。
                debug!(
                    "decoder returned MF_E_NOTACCEPTING; collecting pending output and retrying"
                );
                if self.events.is_some() {
                    self.ensure_ready_for_input()?;
                } else {
                    self.drain_sync_outputs()?;
                }
                // SAFETY: 同一个活 sample，重试一次 ProcessInput。
                unsafe { self.transform.ProcessInput(0, sample, 0) }
                    .map_err(|err| mf_error("IMFTransform::ProcessInput(h264 decoder)", &err))
            }
            Err(err) => Err(mf_error("IMFTransform::ProcessInput(h264 decoder)", &err)),
        }
    }

    /// 取走当前可用的解码输出。
    fn collect_outputs(&mut self) -> Result<(), DecodeError> {
        if self.events.is_some() {
            for _ in 0..MAX_EVENTS_PER_CALL {
                match self.wait_for_event()? {
                    event if event == METransformHaveOutput.0 as u32 => {
                        if let Some(frame) = self.output_once()? {
                            self.store_frame(frame)?;
                        }
                    }
                    event if event == METransformNeedInput.0 as u32 => {
                        self.needs_input = true;
                        return Ok(());
                    }
                    event if event == METransformDrainComplete.0 as u32 => return Ok(()),
                    other => debug!(event = other, "ignoring decoder event"),
                }
            }
            Err(DecodeError::InvalidState(
                "decoder event loop did not converge",
            ))
        } else {
            self.drain_sync_outputs()
        }
    }

    /// 同步 MFT：一直 `ProcessOutput` 到 `MF_E_TRANSFORM_NEED_MORE_INPUT`。
    fn drain_sync_outputs(&mut self) -> Result<(), DecodeError> {
        for _ in 0..MAX_OUTPUTS_PER_CALL {
            match self.output_once()? {
                Some(frame) => self.store_frame(frame)?,
                None => return Ok(()),
            }
        }
        Err(DecodeError::InvalidState(
            "decoder ProcessOutput loop did not converge",
        ))
    }

    /// 把一帧放进待交付队列（有上限，防止异常码流把内存吃光）。
    fn store_frame(&mut self, frame: DecodedFrame) -> Result<(), DecodeError> {
        if self.ready.len() >= MAX_READY_FRAMES {
            return Err(DecodeError::TooManyPendingFrames);
        }
        self.ready.push_back(frame);
        Ok(())
    }

    /// 等到解码器可以接收输入（异步 MFT）；期间有输出就取走。
    fn ensure_ready_for_input(&mut self) -> Result<(), DecodeError> {
        if self.needs_input {
            self.needs_input = false;
            return Ok(());
        }
        for _ in 0..MAX_EVENTS_PER_CALL {
            match self.wait_for_event()? {
                event if event == METransformNeedInput.0 as u32 => return Ok(()),
                event if event == METransformHaveOutput.0 as u32 => {
                    if let Some(frame) = self.output_once()? {
                        self.store_frame(frame)?;
                    }
                }
                event if event == METransformDrainComplete.0 as u32 => {
                    return Err(DecodeError::InvalidState(
                        "decoder reported drain completion while waiting for input",
                    ));
                }
                other => debug!(
                    event = other,
                    "ignoring decoder event while waiting for input"
                ),
            }
        }
        Err(DecodeError::InvalidState(
            "decoder never requested more input",
        ))
    }

    /// 等一个解码器事件（阻塞在 OS 事件上，不轮询、不 sleep）。
    fn wait_for_event(&mut self) -> Result<u32, DecodeError> {
        let events = self
            .events
            .as_ref()
            .ok_or(DecodeError::InvalidState("decoder is not event driven"))?;
        // SAFETY: events 是活的媒体事件发生器；flags=0 表示阻塞等待。
        let event = unsafe { events.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
            .map_err(|err| mf_error("IMFMediaEventGenerator::GetEvent", &err))?;
        // SAFETY: event 是活引用，GetType/GetStatus 只读事件字段。
        let event_type =
            unsafe { event.GetType() }.map_err(|err| mf_error("IMFMediaEvent::GetType", &err))?;
        if event_type == MEError.0 as u32 {
            let status = unsafe { event.GetStatus() }
                .map(|status| status.0)
                .unwrap_or_default();
            return Err(DecodeError::MediaFoundation {
                context: "decoder posted MEError",
                hr: status,
            });
        }
        Ok(event_type)
    }

    /// 执行一次 `ProcessOutput`，返回最多一帧。
    ///
    /// `MF_E_TRANSFORM_NEED_MORE_INPUT` 是「当前没有输出」，不是错误；
    /// `MF_E_TRANSFORM_STREAM_CHANGE` 重新协商输出类型后重试；
    /// `MF_E_BUFFERTOOSMALL` 扩容后重试。
    fn output_once(&mut self) -> Result<Option<DecodedFrame>, DecodeError> {
        for _ in 0..MAX_STREAM_CHANGES {
            let provided = if self.output_provides_samples {
                None
            } else {
                Some(self.ensure_output_sample()?)
            };
            let mut output = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(provided),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            // SAFETY: output 是单元素、元素类型正确的数组；status 是 u32 out-parameter。
            let result = unsafe {
                self.transform
                    .ProcessOutput(0, slice::from_mut(&mut output), &mut status)
            };
            // SAFETY: pSample/pEvents 是本函数刚写进 ManuallyDrop 的字段；take 之后原字段
            // 不再被使用，不会二次释放。这样做是为了无论调用成功失败都取回 MFT 可能写入
            // 的 COM 引用，避免泄漏。
            let events = unsafe { ManuallyDrop::take(&mut output.pEvents) };
            drop(events);
            // SAFETY: 同上一块，pSample 只被 take 一次。
            let returned = unsafe { ManuallyDrop::take(&mut output.pSample) };
            let output_status = output.dwStatus;

            match result {
                Ok(()) => {
                    let Some(sample) = returned else {
                        // 异步解码器可能先返回空 sample（输出还没就绪），不是错误。
                        debug!(output_status, "decoder returned no output sample");
                        return Ok(None);
                    };
                    let frame = self.frame_from_sample(&sample)?;
                    self.decoded_frames = self.decoded_frames.saturating_add(1);
                    if !self.output_provides_samples {
                        self.recycle_output_sample(sample);
                    }
                    return Ok(Some(frame));
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    if let Some(sample) = returned
                        && !self.output_provides_samples
                    {
                        self.recycle_output_sample(sample);
                    }
                    return Ok(None);
                }
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    if let Some(sample) = returned
                        && !self.output_provides_samples
                    {
                        self.recycle_output_sample(sample);
                    }
                    debug!("decoder requested an output type change");
                    self.on_stream_change()?;
                }
                Err(err) if err.code() == MF_E_BUFFERTOOSMALL => {
                    if let Some(sample) = returned
                        && !self.output_provides_samples
                    {
                        self.recycle_output_sample(sample);
                    }
                    self.grow_output_buffer()?;
                }
                Err(err) => {
                    return Err(mf_error("IMFTransform::ProcessOutput(h264 decoder)", &err));
                }
            }
        }
        Err(DecodeError::InvalidState(
            "decoder kept requesting output type changes",
        ))
    }

    /// 把输出 sample 变成 [`DecodedFrame`]：优先走 GPU surface，退不到才上传系统内存。
    fn frame_from_sample(&mut self, sample: &IMFSample) -> Result<DecodedFrame, DecodeError> {
        let format = self.format;
        // SAFETY: sample 是活引用；GetBufferByIndex 返回 buffer 0 的新引用。
        let buffer: IMFMediaBuffer = unsafe { sample.GetBufferByIndex(0) }
            .map_err(|err| mf_error("IMFSample::GetBufferByIndex", &err))?;

        if let Some((surface, subresource)) = dxgi_surface(&buffer) {
            let texture = self
                .textures
                .copy_surface(format.coded, &surface, subresource)?;
            return Ok(DecodedFrame {
                texture,
                width: format.visible.0,
                height: format.visible.1,
                backend: reported_backend(self.backend, true),
            });
        }

        let texture = self.upload_system_memory_frame(&buffer, format)?;
        Ok(DecodedFrame {
            texture,
            width: format.visible.0,
            height: format.visible.1,
            backend: reported_backend(self.backend, false),
        })
    }

    /// 软件解码路径：把系统内存里的 NV12 帧上传成纹理。
    fn upload_system_memory_frame(
        &mut self,
        buffer: &IMFMediaBuffer,
        format: OutputFormat,
    ) -> Result<ID3D11Texture2D, DecodeError> {
        let mut data: *mut u8 = std::ptr::null_mut();
        let mut length = 0u32;
        // SAFETY: Lock 写 buffer 指针与当前长度；系统内存 buffer 可以直接读。
        unsafe { buffer.Lock(&mut data, None, Some(&mut length)) }
            .map_err(|err| mf_error("IMFMediaBuffer::Lock(decoder output)", &err))?;
        if data.is_null() {
            // SAFETY: 与上面的 Lock 配对。
            unsafe {
                let _ = buffer.Unlock();
            }
            return Err(DecodeError::InvalidState(
                "decoder output buffer lock returned a null pointer",
            ));
        }
        // SAFETY: Lock 保证 [data, data + length) 在 Unlock 之前可读。
        let frame = unsafe { slice::from_raw_parts(data, length as usize) };
        let texture = self
            .textures
            .upload_nv12(format.coded, format.stride, frame);
        // SAFETY: 与上面的 Lock 配对；数据已经拷进 staging 纹理。
        if let Err(err) = unsafe { buffer.Unlock() } {
            debug!(
                hr = %format!("{:#x}", err.code().0),
                "IMFMediaBuffer::Unlock failed after uploading a decoded frame"
            );
        }
        texture
    }

    /// `MF_E_TRANSFORM_STREAM_CHANGE`：重新协商输出类型。
    fn on_stream_change(&mut self) -> Result<(), DecodeError> {
        let format = Self::negotiate_output_type(&self.transform)?;
        let coded_changed = self.format.coded != format.coded;
        self.format = format;
        // 输出尺寸/类型变了，调用方提供的输出 sample 作废，下一帧按新格式重建。
        self.output_sample = None;
        if coded_changed && self.decoded_frames > 0 {
            // 分辨率变化：丢弃重排中的旧帧，重新进入 streaming。首帧前的 STREAM_CHANGE
            // 只是「真实 coded 尺寸比默认值大」，没有旧状态可丢，不做 flush。
            // SAFETY: 两条消息都只带标量参数。
            if let Err(err) = unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) }
            {
                debug!(
                    hr = %format!("{:#x}", err.code().0),
                    "MFT_MESSAGE_COMMAND_FLUSH after a resolution change failed"
                );
            }
            // SAFETY: 同上。
            if let Err(err) = unsafe {
                self.transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            } {
                debug!(
                    hr = %format!("{:#x}", err.code().0),
                    "MFT_MESSAGE_NOTIFY_START_OF_STREAM after a flush failed"
                );
            }
            self.needs_input = false;
        }
        Ok(())
    }

    /// 枚举解码器当前提供的输出类型，选一个 NV12 并 `SetOutputType`。
    fn negotiate_output_type(transform: &IMFTransform) -> Result<OutputFormat, DecodeError> {
        let mut index = 0u32;
        let mut last_error: Option<i32> = None;
        loop {
            // SAFETY: index 从 0 递增，直到 MF_E_NO_MORE_TYPES；返回新引用。
            let available = match unsafe { transform.GetOutputAvailableType(0, index) } {
                Ok(available) => available,
                Err(err) => {
                    if err.code() != MF_E_NO_MORE_TYPES {
                        last_error = Some(err.code().0);
                    }
                    break;
                }
            };
            // SAFETY: 只读已存在于媒体类型上的属性。
            let subtype = unsafe { available.GetGUID(&MF_MT_SUBTYPE) }.unwrap_or_default();
            if subtype == MFVideoFormat_NV12
                && let Some(format) = output_format(&available)
            {
                // SAFETY: available 是 MFT 自己给出的输出类型，SetOutputType 应当接受它。
                match unsafe { transform.SetOutputType(0, &available, 0) } {
                    Ok(()) => {
                        debug!(
                            coded_width = format.coded.0,
                            coded_height = format.coded.1,
                            visible_width = format.visible.0,
                            visible_height = format.visible.1,
                            stride = format.stride,
                            "decoder output type negotiated"
                        );
                        return Ok(format);
                    }
                    Err(err) => {
                        debug!(
                            hr = %format!("{:#x}", err.code().0),
                            index, "decoder rejected an available nv12 output type"
                        );
                        last_error = Some(err.code().0);
                    }
                }
            }
            index += 1;
        }
        Err(DecodeError::MediaTypeRejected {
            stage: "decoder output (nv12)",
            hr: last_error.unwrap_or(MF_E_NO_MORE_TYPES.0),
        })
    }

    /// 调用方提供输出 sample 时，取一个可复用的 sample（必要时创建）。
    fn ensure_output_sample(&mut self) -> Result<IMFSample, DecodeError> {
        if let Some(sample) = &self.output_sample {
            return Ok(sample.clone());
        }
        let format = self.format;
        let frame_bytes = format
            .stride
            .saturating_mul(format.coded.1.saturating_add(format.coded.1.div_ceil(2)));
        let capacity = self
            .output_buffer_size
            .max(frame_bytes)
            .max(MIN_OUTPUT_BUFFER_SIZE);
        // SAFETY: MFCreateMemoryBuffer 只接受一个容量标量，返回新的 buffer 引用。
        let buffer = unsafe { MFCreateMemoryBuffer(capacity) }
            .map_err(|err| mf_error("MFCreateMemoryBuffer", &err))?;
        // SAFETY: MFCreateSample 无指针参数，返回一个新的空 sample。
        let sample = unsafe { MFCreateSample() }.map_err(|err| mf_error("MFCreateSample", &err))?;
        // SAFETY: sample 是空的活 sample，buffer 是活的；AddBuffer 各持一份引用。
        unsafe { sample.AddBuffer(&buffer) }
            .map_err(|err| mf_error("IMFSample::AddBuffer", &err))?;
        self.output_sample = Some(sample.clone());
        Ok(sample)
    }

    /// 把调用方提供的输出 sample 放回池里（清掉长度，下一帧由 MFT 重写）。
    fn recycle_output_sample(&mut self, sample: IMFSample) {
        // SAFETY: sample 是 MFT 返回给我们的活引用，buffer 0 是我们创建的那个。
        if let Ok(buffer) = unsafe { sample.GetBufferByIndex(0) } {
            let _ = unsafe { buffer.SetCurrentLength(0) };
        }
        self.output_sample = Some(sample);
    }

    /// `MF_E_BUFFERTOOSMALL`：把输出缓冲翻倍后重试。
    fn grow_output_buffer(&mut self) -> Result<(), DecodeError> {
        let capacity = self.output_buffer_size;
        let next = capacity.saturating_mul(2).min(MAX_OUTPUT_BUFFER_SIZE);
        if next <= capacity {
            return Err(DecodeError::InvalidState(
                "decoder output buffer exceeded the maximum size",
            ));
        }
        debug!(capacity = next, "growing the decoder output buffer");
        self.output_buffer_size = next;
        self.output_sample = None;
        Ok(())
    }
}

impl Drop for H264Decoder {
    fn drop(&mut self) {
        // SAFETY: best-effort 清理；失败只影响资源释放时机，不影响正确性。
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Err(err) = self.activate.ShutdownObject() {
                debug!(
                    hr = %format!("{:#x}", err.code().0),
                    "IMFActivate::ShutdownObject failed"
                );
            }
        }
    }
}

/// 硬件解码 MFT 的枚举标志。
fn hardware_flags() -> MFT_ENUM_FLAG {
    MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER
}

/// 不带 HARDWARE 标志的软解枚举（`MFT_ENUM_FLAG_ALL` 去掉 `MFT_ENUM_FLAG_HARDWARE`）。
fn software_flags() -> MFT_ENUM_FLAG {
    MFT_ENUM_FLAG_ALL & !MFT_ENUM_FLAG_HARDWARE
}

/// 枚举 H.264 → NV12 的解码 MFT；枚举失败只记 debug（等价于「这类候选不存在」）。
fn enumerate_decoders(flags: MFT_ENUM_FLAG, hardware: bool) -> Vec<Candidate> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let activates = match enumerate_mfts(
        MFT_CATEGORY_VIDEO_DECODER,
        flags,
        Some(&input),
        Some(&output),
    ) {
        Ok(activates) => activates,
        Err(err) => {
            debug!(error = %err, "enumerating h264 decoders failed");
            return Vec::new();
        }
    };
    activates
        .into_iter()
        .map(|activate| {
            // SAFETY: activate 是活对象；GetUINT32 只读一个可选属性。
            let d3d11_aware = unsafe { activate.GetUINT32(&MF_SA_D3D11_AWARE) }
                .map(|value| value != 0)
                .unwrap_or(false);
            Candidate {
                name: friendly_name(&activate)
                    .unwrap_or_else(|| "<unnamed h264 decoder>".to_string()),
                hardware,
                d3d11_aware,
                activate,
            }
        })
        .collect()
}

/// 枚举某类 MFT，返回它的 `IMFActivate` 列表。
///
/// `MFTEnumEx` 用 `CoTaskMemAlloc` 分配一个指针数组，本函数把每个 activate 克隆成 COM
/// 引用后立即释放数组，调用方不需要再管内存。
fn enumerate_mfts(
    category: GUID,
    flags: MFT_ENUM_FLAG,
    input_type: Option<&MFT_REGISTER_TYPE_INFO>,
    output_type: Option<&MFT_REGISTER_TYPE_INFO>,
) -> Result<Vec<IMFActivate>, DecodeError> {
    let mut raw: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    let input_ptr = input_type.map(|value| value as *const MFT_REGISTER_TYPE_INFO);
    let output_ptr = output_type.map(|value| value as *const MFT_REGISTER_TYPE_INFO);
    // SAFETY: 两个 out-parameter 是已初始化的栈变量；类型过滤器指向调用方提供的活结构；
    // 成功时 raw 指向一个由 CoTaskMemAlloc 分配的 count 元素数组。
    let result = unsafe {
        windows::Win32::Media::MediaFoundation::MFTEnumEx(
            category, flags, input_ptr, output_ptr, &mut raw, &mut count,
        )
    };
    // SAFETY: 只有 MFTEnumEx 成功且 count > 0 时 raw 才指向有效数组；数组里的每项要么是
    // 活的 activate 指针，要么是 null。
    let activates = if result.is_ok() && !raw.is_null() {
        unsafe { slice::from_raw_parts(raw, count as usize) }
            .iter()
            .filter_map(Option::as_ref)
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    if !raw.is_null() {
        // SAFETY: 数组由 MFTEnumEx 用 CoTaskMemAlloc 分配，所有权在这里转交给我们后立即释放。
        unsafe { CoTaskMemFree(Some(raw as *const c_void)) };
    }
    result.map_err(|err| mf_error("MFTEnumEx", &err))?;
    Ok(activates)
}

/// 读 `IMFActivate` 上的 MFT 友好名（仅用于诊断）。
fn friendly_name(activate: &IMFActivate) -> Option<String> {
    let mut value = PWSTR::null();
    let mut length = 0u32;
    // SAFETY: GetAllocatedString 用 CoTaskMemAlloc 分配字符串并写两个 out-parameter。
    if unsafe { activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut value, &mut length) }
        .is_err()
        || value.is_null()
    {
        return None;
    }
    // SAFETY: GetAllocatedString 保证 value 指向以 \0 结尾的 UTF-16 字符串，
    // 且在下面的 CoTaskMemFree 之前一直有效。
    let name = String::from_utf16_lossy(unsafe { value.as_wide() });
    // SAFETY: 字符串由 GetAllocatedString 用 CoTaskMemAlloc 分配，必须用 CoTaskMemFree 释放。
    unsafe { CoTaskMemFree(Some(value.0 as *const c_void)) };
    Some(name)
}

/// 创建一个只含 major=video / subtype=H264 的输入媒体类型。
///
/// H.264 解码 MFT 的输入类型只要求这两个属性（SPS/PPS 随码流在带内）。这里刻意不设
/// `MF_MT_FRAME_SIZE`：解码器从 SPS 里读真实尺寸，硬塞一个猜测值反而可能被拒绝。
fn new_h264_input_type() -> Result<IMFMediaType, DecodeError> {
    // SAFETY: MFCreateMediaType 无指针参数，返回一个新的空媒体类型。
    let media_type =
        unsafe { MFCreateMediaType() }.map_err(|err| mf_error("MFCreateMediaType", &err))?;
    // SAFETY: 每次调用只在新媒体类型上写一个属性，key 是 SDK 常量。
    unsafe {
        media_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|err| mf_error("IMFMediaType::SetGUID(MF_MT_MAJOR_TYPE)", &err))?;
        media_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
            .map_err(|err| mf_error("IMFMediaType::SetGUID(MF_MT_SUBTYPE)", &err))?;
    }
    Ok(media_type)
}

/// 从输出媒体类型解析 coded/可见尺寸与系统内存行距。
///
/// 返回 `None` 表示这个类型不可用（缺少帧尺寸、或尺寸不是 NV12 要求的偶数）。
fn output_format(media_type: &IMFMediaType) -> Option<OutputFormat> {
    // SAFETY: 只读已存在于媒体类型上的属性；读不到就返回 None。
    let frame_size = unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE) }.ok()?;
    let coded = ((frame_size >> 32) as u32, (frame_size & 0xffff_ffff) as u32);
    if coded.0 < 2 || coded.1 < 2 || !coded.0.is_multiple_of(2) || !coded.1.is_multiple_of(2) {
        return None;
    }
    let visible = display_aperture(media_type)
        .map(|(width, height)| (width.min(coded.0), height.min(coded.1)))
        .filter(|(width, height)| {
            *width >= 2 && *height >= 2 && width.is_multiple_of(2) && height.is_multiple_of(2)
        })
        .unwrap_or(coded);
    // SAFETY: 只读可选属性；缺省用 coded 宽度（NV12 系统内存布局的常见行距）。
    let stride = unsafe { media_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .map(|value| (value as i32).unsigned_abs())
        .ok()
        .filter(|stride| *stride >= coded.0)
        .unwrap_or(coded.0);
    Some(OutputFormat {
        coded,
        visible,
        stride,
    })
}

/// 解析 `MF_MT_MINIMUM_DISPLAY_APERTURE`，返回可见区域的宽高。
///
/// 属性是 `MFVideoArea`（`OffsetX: i32, OffsetY: i32, Area: SIZE{cx: i32, cy: i32}`）。
/// 解码器用它在 16 对齐的 coded 尺寸里标出真正要显示的区域（例如 1920×1088 里的
/// 1920×1080）。我们只关心宽高，忽略偏移。属性不是本解码器必须的，解析失败返回 `None`。
fn display_aperture(media_type: &IMFMediaType) -> Option<(u32, u32)> {
    // SAFETY: GetBlobSize 只读属性长度。
    let size = unsafe { media_type.GetBlobSize(&MF_MT_MINIMUM_DISPLAY_APERTURE) }.ok()?;
    if !(16..=64).contains(&size) {
        return None;
    }
    let mut blob = [0u8; 64];
    let mut written = 0u32;
    // SAFETY: blob 是 64 字节的栈缓冲，size <= 64；written 是 u32 out-parameter。
    unsafe {
        media_type.GetBlob(
            &MF_MT_MINIMUM_DISPLAY_APERTURE,
            &mut blob[..size as usize],
            Some(&mut written),
        )
    }
    .ok()?;
    let bytes: [u8; 4] = blob.get(8..12)?.try_into().ok()?;
    let width = i32::from_le_bytes(bytes);
    let bytes: [u8; 4] = blob.get(12..16)?.try_into().ok()?;
    let height = i32::from_le_bytes(bytes);
    if width <= 0 || height <= 0 {
        return None;
    }
    Some((width as u32, height as u32))
}

/// 如果输出 buffer 是 DXGI surface，返回它包装的纹理与 subresource 索引。
///
/// D3D11 解码器的输出通常是 texture array 的某个 slice：必须用 `IMFDXGIBuffer` 拿到
/// **整个数组** 与 slice 索引，`CopySubresourceRegion` 才能只拷这一帧。
fn dxgi_surface(buffer: &IMFMediaBuffer) -> Option<(ID3D11Texture2D, u32)> {
    if let Ok(dxgi) = buffer.cast::<IMFDXGIBuffer>() {
        // SAFETY: dxgi 是活引用；GetSubresourceIndex 只读一个 u32。
        let subresource = unsafe { dxgi.GetSubresourceIndex() }.unwrap_or(0);
        let mut raw: *mut c_void = std::ptr::null_mut();
        // SAFETY: riid 指向 ID3D11Texture2D 的 IID，raw 是有效 out-parameter；
        // 成功时返回一个新的 ID3D11Texture2D 引用。
        if unsafe { dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw) }.is_ok() && !raw.is_null() {
            // SAFETY: GetResource 成功即转移了一个 ID3D11Texture2D 引用，这里接管它。
            let texture = unsafe { ID3D11Texture2D::from_raw(raw) };
            return Some((texture, subresource));
        }
        return None;
    }
    // 少数实现让 buffer 直接 QI 到纹理接口（单张纹理、没有数组）。
    buffer
        .cast::<ID3D11Texture2D>()
        .ok()
        .map(|texture| (texture, 0))
}

#[cfg(test)]
mod tests {
    use super::{FRAME_TEXTURE_RING, MAX_READY_FRAMES, OutputFormat, display_aperture};
    use windows::Win32::Media::MediaFoundation::{MF_MT_FRAME_SIZE, MFCreateMediaType};

    #[test]
    fn the_ready_queue_never_outgrows_the_texture_ring() {
        // 待交付帧持有环形池里的纹理；队列达到环大小就会覆盖仍被持有的纹理。这个不变式
        // 由模块顶部的 const 断言在编译期保证，这里再把它钉进测试，防止有人调大队列。
        let ring = FRAME_TEXTURE_RING;
        let queued = MAX_READY_FRAMES;
        assert!(
            queued < ring,
            "queued frames must never fill the texture ring"
        );
        assert_eq!(queued + 1, ring, "the queue may use every texture but one");
    }

    #[test]
    fn output_format_uses_the_coded_size_when_there_is_no_aperture() {
        // SAFETY: 无指针参数，返回一个新的空媒体类型。
        let media_type = unsafe { MFCreateMediaType() }.expect("a media type");
        // SAFETY: 在活媒体类型上写一个 UINT64 属性。
        unsafe {
            media_type
                .SetUINT64(&MF_MT_FRAME_SIZE, (1920u64 << 32) | 1200u64)
                .expect("frame size");
        }
        let format = super::output_format(&media_type).expect("a usable nv12 format");
        assert_eq!(
            format,
            OutputFormat {
                coded: (1920, 1200),
                visible: (1920, 1200),
                stride: 1920,
            }
        );
    }

    #[test]
    fn output_format_reads_the_display_aperture() {
        // SAFETY: 无指针参数，返回一个新的空媒体类型。
        let media_type = unsafe { MFCreateMediaType() }.expect("a media type");
        let mut area = [0u8; 16];
        // MFVideoArea：OffsetX=0、OffsetY=0、Area.cx=1920、Area.cy=1080（小端）。
        area[8..12].copy_from_slice(&1920i32.to_le_bytes());
        area[12..16].copy_from_slice(&1080i32.to_le_bytes());
        // SAFETY: 在活媒体类型上写 frame size 与 16 字节的 MFVideoArea blob。
        unsafe {
            media_type
                .SetUINT64(&MF_MT_FRAME_SIZE, (1920u64 << 32) | 1088u64)
                .expect("frame size");
            media_type
                .SetBlob(
                    &windows::Win32::Media::MediaFoundation::MF_MT_MINIMUM_DISPLAY_APERTURE,
                    &area,
                )
                .expect("display aperture");
        }
        let format = super::output_format(&media_type).expect("a usable nv12 format");
        assert_eq!(format.coded, (1920, 1088));
        assert_eq!(format.visible, (1920, 1080));
    }

    #[test]
    fn display_aperture_rejects_a_missing_or_malformed_blob() {
        // SAFETY: 无指针参数，返回一个新的空媒体类型。
        let media_type = unsafe { MFCreateMediaType() }.expect("a media type");
        assert_eq!(display_aperture(&media_type), None);
    }

    #[test]
    fn output_format_rejects_odd_dimensions() {
        // SAFETY: 无指针参数，返回一个新的空媒体类型。
        let media_type = unsafe { MFCreateMediaType() }.expect("a media type");
        // SAFETY: 在活媒体类型上写一个 UINT64 属性。
        unsafe {
            media_type
                .SetUINT64(&MF_MT_FRAME_SIZE, (1921u64 << 32) | 1080u64)
                .expect("frame size");
        }
        assert!(super::output_format(&media_type).is_none());
    }
}
