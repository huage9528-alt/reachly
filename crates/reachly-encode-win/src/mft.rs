//! H.264 编码器 MFT 的枚举、配置与编码循环。
//!
//! 设计约束（见 spec §3.3 与 AGENTS.md 红线 1）：
//!
//! - 只用 D3D11-aware 的编码器 MFT，输入是 NV12 **纹理**，编码器直接消费显存，不回读 CPU。
//! - 硬件编码器不存在时如实返回 [`EncodeError::NoGpuEncoder`]：软件编码器只接受系统内存
//!   NV12，驱使它等于每帧 GPU→CPU 回读，这是明确不允许的降级。是否回退由上层决定并上报。
//! - 硬件 MFT 是 async MFT，必须先 `MF_TRANSFORM_ASYNC_UNLOCK` 解锁，再用
//!   `MFT_MESSAGE_SET_D3D_MANAGER` 绑定共享的 DXGI device manager，之后才能协商类型。
//! - 解锁后的硬件 MFT **仍然是异步的**：它通过 `IMFMediaEventGenerator` 发
//!   `METransformNeedInput` / `METransformHaveOutput` 事件，客户端必须等到对应事件再调用
//!   `ProcessInput` / `ProcessOutput`（Intel QSV 在没等到 NeedInput 时会回 `MF_E_NOTACCEPTING`）。
//!   因此编码循环是事件驱动的：`push_frame` 等 NeedInput，`drain` 等 HaveOutput。
//! - 第一次输出前 Intel QSV 会回 `MF_E_TRANSFORM_STREAM_CHANGE`（要求重新协商输出类型，正常行为；
//!   我们的处理是先 `GetOutputAvailableType` 再 `SetOutputType` 然后继续）。
//! - 开始 streaming 前必须先发 `MFT_MESSAGE_COMMAND_FLUSH`：少了它，Intel QSV 在第一次
//!   `ProcessOutput` 会回 `E_UNEXPECTED`（"asynchronous MFT was not expecting this call"）；
//!   Chromium 的 MF 编码器同样无条件发这条消息。
//! - 类型协商顺序固定为**先输出（H.264）后输入（NV12）**；反了会 `MF_E_INVALIDMEDIATYPE`。
//! - 热路径不分配 COM sample：输入 sample 按 NV12 纹理身份复用（[`InputSamplePool`]），输出
//!   sample 本来就固定复用；输入 sample 只有在对应输出返回后才回到池里。

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use tracing::debug;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonQuality, CODECAPI_AVEncCommonQualityVsSpeed,
    CODECAPI_AVEncVideoForceKeyFrame, ICodecAPI, IMFActivate, IMFAttributes,
    IMFMediaEventGenerator, IMFSample, IMFTransform, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
    MEError, METransformDrainComplete, METransformHaveOutput, METransformNeedInput,
    MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_FRAME_SIZE, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE,
    MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ALL,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFVideoFormat_H264, MFVideoFormat_NV12,
    eAVEncCommonRateControlMode_CBR,
};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_UI4};
use windows::core::{GUID, Interface};

use crate::error::EncodeError;
use crate::gpu::{self, DeviceManager};

/// Media Foundation 时间戳的单位：100ns（即每秒 10_000_000 个 tick）。
///
/// 编码器写入 input sample 的 `SetSampleTime`/`SetSampleDuration` 都用这个单位，与 QPC
/// （由调用方经 [`EncodedSample::qpc_ticks`] 透传）是两套时间基准，不能混用。
const TIMESTAMP_UNITS_PER_SECOND: i64 = 10_000_000;

/// 输出缓冲的默认大小（MFT 没报告 `cbSize` 时使用）。H.264 关键帧在 1080p/8Mbps 下远小于它。
const DEFAULT_OUTPUT_BUFFER_SIZE: u32 = 2 * 1024 * 1024;
/// 输出缓冲的下限，避免 MFT 报告一个过小的值导致频繁扩容。
const MIN_OUTPUT_BUFFER_SIZE: u32 = 512 * 1024;
/// 同步模式 `ProcessOutput` 循环的防御性上限：正常情况下一帧进一帧出，几次就返回 NEED_MORE_INPUT。
const MAX_DRAIN_ITERATIONS: usize = 4096;
/// 同步模式下处理一次 `ProcessOutput` 时允许的 `MF_E_TRANSFORM_STREAM_CHANGE` 次数。
const MAX_STREAM_CHANGES: usize = 4;
/// 异步事件循环单次调用的防御上限。120 帧 flush 最多产生约 2×120 个事件，这里留足余量。
const MAX_EVENTS_PER_CALL: usize = 100_000;
/// 编码器输入 sample 池的存活上限。低延迟硬件编码器的流水线深度 ≤ 2，4 足够覆盖抖动；
/// 超过说明编码器长时间不产出输出，宁可报错也不允许池无限增长。
const MAX_INPUT_SAMPLES: usize = 4;

/// 编码器配置。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    /// 帧率。同一份数值同时用于 `MF_MT_FRAME_RATE`（写进 H.264 SPS VUI）与 100ns 时间戳
    /// （[`timestamp_for_frame`]），两者必须同源：改了这里就同时改了码流标称帧率与采样时间戳。
    ///
    /// 注意裸 Annex-B 没有容器时间戳，`ffprobe -f h264` 的 `avg_frame_rate` 来自 raw demuxer
    /// 的 `-framerate` 选项（默认 25），不代表码流帧率；码流帧率看 SPS VUI（`r_frame_rate`
    /// = 2×帧率的 tick 约定）或给 ffprobe 显式传 `-framerate <fps>`。
    pub fps: u32,
    pub bitrate_bps: u32,
    /// 关键帧间隔（帧数）。60fps 下 120 表示 2 秒一个关键帧。
    pub gop_frames: u32,
    /// 是否要求低延迟（`MF_LOW_LATENCY` + `CODECAPI_AVEncCommonLowLatency`）。
    pub low_latency: bool,
}

impl EncoderConfig {
    /// Preferred `CODECAPI_AVEncCommonQuality` (0..=100, higher is better quality).
    ///
    /// The value is a fixed, quality-biased default: remote desktop is dominated by motion and
    /// block artefacts, so the encoder should spend its bitrate on quality rather than speed.
    pub const PREFERRED_QUALITY: u32 = 70;

    /// Preferred `CODECAPI_AVEncCommonQualityVsSpeed` (0..=100, **lower** is better quality).
    ///
    /// The direction is the opposite of [`Self::PREFERRED_QUALITY`]; 30 is deliberately on the
    /// quality side of the midpoint.
    pub const PREFERRED_QUALITY_VS_SPEED: u32 = 30;

    fn validate(&self) -> Result<(), EncodeError> {
        if self.width == 0 || self.height == 0 {
            return Err(EncodeError::InvalidConfig(
                "width and height must be non-zero",
            ));
        }
        if self.fps == 0 {
            return Err(EncodeError::InvalidConfig("fps must be non-zero"));
        }
        if self.bitrate_bps == 0 {
            return Err(EncodeError::InvalidConfig("bitrate_bps must be non-zero"));
        }
        if self.gop_frames == 0 {
            return Err(EncodeError::InvalidConfig("gop_frames must be non-zero"));
        }
        Ok(())
    }

    /// 一帧的时长（100ns）。
    fn frame_duration_100ns(&self) -> i64 {
        TIMESTAMP_UNITS_PER_SECOND / i64::from(self.fps)
    }
}

/// 最终选中的编码器后端。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncoderBackend {
    Hardware,
    Software,
}

impl EncoderBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hardware => "hardware",
            Self::Software => "software",
        }
    }
}

/// 能力探测结果，随 [`Encoder`] 一起返回，供上层决定是否需要上报「已降级」。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncoderCapabilities {
    /// 机器上是否存在 D3D11-aware 的 H.264 硬件编码器。
    pub hardware_available: bool,
    /// 实际选中的后端。
    pub chosen: EncoderBackend,
}

/// 一次编码输出（一个 access unit 的 Annex-B 字节）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedSample {
    /// Annex-B 码流（含起始码）。
    pub data: Vec<u8>,
    /// 触发这段输出的那一帧在 `push_frame` 时传入的 QPC 值（100ns 时间戳另算，别混用）。
    pub qpc_ticks: i64,
}

/// `ProcessOutput` 的累计耗时（内存计数器，供上层打点/验收测量用；热路径不写日志）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessOutputStats {
    /// `ProcessOutput` 被调用的次数（包括返回 `MF_E_TRANSFORM_NEED_MORE_INPUT` 的空转）。
    pub calls: u64,
    /// 这些调用的总耗时。
    pub total: Duration,
}

/// 枚举到的编码器信息（只用于诊断/能力上报）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncoderInfo {
    pub name: String,
    /// 是否来自硬件 MFT 枚举（`MFT_ENUM_FLAG_HARDWARE`）。
    pub hardware: bool,
    /// 是否在 `IMFActivate` 属性上声明 `MF_SA_D3D11_AWARE`。
    ///
    /// 部分厂商（例如 Intel QSV）只在 transform 的属性存储里声明该能力，activate 上查不到，
    /// 此时这里是 `false`，但 MFT 仍然可以接受 D3D11 纹理——真正的判断标准是
    /// [`Encoder::new`] 里能否配置成功。
    pub d3d11_aware: bool,
}

/// 本机 H.264 编码器的枚举快照。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EncoderCatalog {
    pub hardware: Vec<EncoderInfo>,
    pub software: Vec<EncoderInfo>,
}

/// `process_output` 内部用的候选编码器。
struct Candidate {
    activate: IMFActivate,
    name: String,
    hardware: bool,
    d3d11_aware: bool,
}

/// 待编码帧的 QPC 映射：输出 sample 的时间戳 → 该帧的 QPC。
#[derive(Clone, Copy, Debug)]
struct PendingFrame {
    timestamp: i64,
    qpc_ticks: i64,
}

/// 编码器输入 sample 池：`IMFSample` + 它包装的 NV12 纹理。
///
/// `IMFSample` 的 buffer 一旦 `AddBuffer` 就不能替换，所以按纹理身份复用：管线里 NV12 纹理
/// 是长期对象，稳态下只创建一次 sample，热路径上不再每帧分配 COM 对象。
///
/// # 异步 MFT 的复用约束
///
/// sample 送进 `ProcessInput` 后，编码器可能仍持有它；在**对应输出**由 `ProcessOutput` 返回
/// 之前重用会改掉编码器仍在读的 sample 时间戳/纹理内容。因此这里维护一个按时间戳递增的
/// in-flight 队列，只有编码器产出时间戳不小于它的输出之后，才把输入 sample 放回空闲列表。
/// 纹理变化时（产品在分辨率变化后重配编码器）旧空闲 sample 直接丢弃，in-flight 的在回收时丢弃。
struct InputSamplePool {
    /// 当前空闲 sample 包装的纹理身份；变化时清空 `free`。
    key: Option<usize>,
    free: Vec<IMFSample>,
    in_flight: VecDeque<InFlightInput>,
}

struct InFlightInput {
    timestamp: i64,
    key: usize,
    sample: IMFSample,
}

impl InputSamplePool {
    fn new() -> Self {
        Self {
            key: None,
            free: Vec::new(),
            in_flight: VecDeque::new(),
        }
    }

    /// 取一个可包装 `texture` 的 sample；没有空闲的就新建一个。
    fn acquire(&mut self, texture: &ID3D11Texture2D) -> Result<IMFSample, EncodeError> {
        let key = texture.as_raw() as usize;
        if self.key != Some(key) {
            self.free.clear();
            self.key = Some(key);
        }
        if let Some(sample) = self.free.pop() {
            return Ok(sample);
        }
        if self.free.len() + self.in_flight.len() >= MAX_INPUT_SAMPLES {
            return Err(EncodeError::InvalidState(
                "encoder input sample pool exhausted; the encoder produced no output for too many frames",
            ));
        }
        let sample = gpu::surface_sample(texture)?;
        debug!(
            key = %format!("{key:#x}"),
            live = self.free.len() + self.in_flight.len() + 1,
            "created a pooled encoder input sample for a new texture"
        );
        Ok(sample)
    }

    /// 记录一个已经交给 `ProcessInput` 的 sample，直到对应输出返回前不得复用。
    fn mark_in_flight(&mut self, timestamp: i64, sample: &IMFSample) {
        self.in_flight.push_back(InFlightInput {
            timestamp,
            key: self.key.unwrap_or_default(),
            sample: sample.clone(),
        });
    }

    /// 回收所有时间戳不大于 `output_timestamp` 的输入 sample（对应输出已产出）。
    fn release_through(&mut self, output_timestamp: i64) {
        let count = count_recyclable(
            self.in_flight.iter().map(|entry| entry.timestamp),
            output_timestamp,
        );
        for _ in 0..count {
            let Some(entry) = self.in_flight.pop_front() else {
                break;
            };
            if self.key == Some(entry.key) {
                self.free.push(entry.sample);
            }
        }
    }

    /// DRAIN 完成：编码器已经消化全部输入，in-flight 全部可回收。
    fn release_all(&mut self) {
        while let Some(entry) = self.in_flight.pop_front() {
            if self.key == Some(entry.key) {
                self.free.push(entry.sample);
            }
        }
    }
}

/// in-flight 队列里时间戳不大于 `output_timestamp` 的前缀长度。
///
/// 队列按 push 顺序（时间戳严格递增）排列，遇到第一个更大的时间戳就停止；抽成纯函数便于测试。
fn count_recyclable<I>(timestamps: I, output_timestamp: i64) -> usize
where
    I: IntoIterator<Item = i64>,
{
    let mut count = 0;
    for timestamp in timestamps {
        if timestamp > output_timestamp {
            break;
        }
        count += 1;
    }
    count
}

/// 帧序号 → Media Foundation 时间戳（100ns 单位）。
///
/// 整数除法向下取整：60fps 下第 1 帧是 166_666（10_000_000 / 60），时间戳严格单调递增。
///
/// # Panics
///
/// `fps == 0` 会除零 panic；[`EncoderConfig::validate`] 在创建编码器时已经拒绝 0 帧率，
/// 公开这个函数是为了让时间戳逻辑可以被单元测试钉死。
pub fn timestamp_for_frame(index: u64, fps: u32) -> i64 {
    (i128::from(index) * i128::from(TIMESTAMP_UNITS_PER_SECOND) / i128::from(fps)) as i64
}

/// 枚举本机可用的 H.264 编码器（硬件列表 + 不含硬件标志的软件列表）。
pub fn enumerate_h264_encoders() -> Result<EncoderCatalog, EncodeError> {
    gpu::ensure_media_foundation()?;
    let hardware = match collect_candidates(hardware_flags(), true) {
        Ok(candidates) => candidates,
        Err(err) => {
            debug!(error = %err, "enumerating hardware h.264 encoders failed");
            Vec::new()
        }
    };
    let software = match collect_candidates(software_flags(), false) {
        Ok(candidates) => candidates,
        Err(err) => {
            debug!(error = %err, "enumerating software h.264 encoders failed");
            Vec::new()
        }
    };
    Ok(EncoderCatalog {
        hardware: hardware.into_iter().map(Candidate::into_info).collect(),
        software: software.into_iter().map(Candidate::into_info).collect(),
    })
}

/// The subset of `ICodecAPI` used for optional encoder preferences.
///
/// Kept behind a tiny trait so the supported/unsupported branches are unit-tested with a capability
/// table instead of a real MFT and GPU.
trait EncoderPropertyApi {
    /// Whether the encoder reports support for `key`.
    fn is_supported(&self, key: &GUID) -> bool;
    /// Set a `VT_UI4` value, returning the HRESULT on rejection.
    fn set_u32(&self, key: &GUID, value: u32) -> Result<(), i32>;
}

impl EncoderPropertyApi for ICodecAPI {
    fn is_supported(&self, key: &GUID) -> bool {
        // SAFETY: self is a live COM interface; IsSupported only reads capability state.
        unsafe { self.IsSupported(key) }.is_ok()
    }

    fn set_u32(&self, key: &GUID, value: u32) -> Result<(), i32> {
        let value = u32_variant(value);
        // SAFETY: self is a live COM interface; `value` is a stack VARIANT valid for the call.
        unsafe { self.SetValue(key, &value) }.map_err(|err| err.code().0)
    }
}

/// The optional quality preferences an encoder accepted at configuration time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AppliedQuality {
    /// Accepted `CODECAPI_AVEncCommonQuality` value.
    quality: Option<u32>,
    /// Accepted `CODECAPI_AVEncCommonQualityVsSpeed` value.
    quality_vs_speed: Option<u32>,
}

/// Prefer quality over speed on encoders that expose either quality property.
///
/// Each property is independent and optional: an unsupported property (or a rejected `SetValue`)
/// is silently skipped, never fatal, and never changes the other encoder settings. A successful
/// `CODECAPI_AVEncCommonQuality` is `0..=100` with **higher** meaning better quality;
/// `CODECAPI_AVEncCommonQualityVsSpeed` is `0..=100` with **lower** meaning better quality.
fn apply_quality_preferences(api: &dyn EncoderPropertyApi) -> AppliedQuality {
    let mut applied = AppliedQuality::default();
    if api.is_supported(&CODECAPI_AVEncCommonQuality)
        && api
            .set_u32(
                &CODECAPI_AVEncCommonQuality,
                EncoderConfig::PREFERRED_QUALITY,
            )
            .is_ok()
    {
        applied.quality = Some(EncoderConfig::PREFERRED_QUALITY);
    }
    if api.is_supported(&CODECAPI_AVEncCommonQualityVsSpeed)
        && api
            .set_u32(
                &CODECAPI_AVEncCommonQualityVsSpeed,
                EncoderConfig::PREFERRED_QUALITY_VS_SPEED,
            )
            .is_ok()
    {
        applied.quality_vs_speed = Some(EncoderConfig::PREFERRED_QUALITY_VS_SPEED);
    }
    applied
}

/// H.264 编码器。
///
/// 使用约定：`push_frame` 之后调用 `drain` 取走这一帧的输出；编码结束后调用 [`Encoder::flush`]
/// 取走尾部残留的 sample。事件驱动的硬件 MFT 会在内部阻塞等待编码器事件（编码线程是专用线程，
/// 不轮询、不 sleep）。
pub struct Encoder {
    transform: IMFTransform,
    /// 激活器必须留住：硬件 MFT 的资源在 `ShutdownObject` 时才彻底释放。
    activate: IMFActivate,
    /// MFT 只保存 manager 裸指针，这里持有 COM 引用保证它比 MFT 活得久。
    _manager: DeviceManager,
    /// 异步 MFT 的事件源；`None` 表示这个 MFT 走同步 ProcessInput/ProcessOutput 路径。
    events: Option<IMFMediaEventGenerator>,
    /// 按需关键帧接口；`None` 表示 MFT 没有暴露 `ICodecAPI`（`force_keyframe` 会返回
    /// [`EncodeError::ForceKeyframeUnsupported`]）。
    codec_api: Option<ICodecAPI>,
    config: EncoderConfig,
    name: String,
    /// MFT 不接受的可选参数（属性名 + HRESULT），供诊断与「已降级」上报。
    unsupported_settings: Vec<(&'static str, i32)>,
    /// 输出是否由 MFT 自己分配 sample。
    output_provides_samples: bool,
    /// 调用方提供输出 sample 时复用的 sample（避免每帧分配显存/内存）。
    output_sample: Option<IMFSample>,
    output_buffer_size: u32,
    /// 编码器输入 sample 的复用池（按 NV12 纹理身份复用，带 in-flight 保护）。
    input_samples: InputSamplePool,
    /// 已 push 的帧数（决定 MF 时间戳）。
    frame_index: u64,
    /// 最近一帧的 QPC，作为时间戳映射失败时的兜底。
    last_qpc_ticks: i64,
    /// 已 push、还未被对应输出消费掉的时间戳 → QPC。
    pending: VecDeque<PendingFrame>,
    /// `push_frame` 为了解除 `MF_E_NOTACCEPTING` 而提前排空的输出，下一次 `drain` 先返回。
    stashed: Vec<EncodedSample>,
    /// 是否已经收到 `METransformDrainComplete`（flush 之后不应再 push）。
    drained: bool,
    /// 是否已经收到 `METransformNeedInput` 但还没用掉。
    ///
    /// 事件一旦被 `drain` 消费就不能再等第二次（MFT 不会重复发），所以必须记住「可以喂下一帧」
    /// 这件事，否则下一次 `push_frame` 会永远阻塞。
    needs_input: bool,
    /// `ProcessOutput` 的累计耗时计数器。
    process_output_stats: ProcessOutputStats,
}

impl Encoder {
    /// 创建编码器并返回能力探测结果。
    pub fn new(
        config: EncoderConfig,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<(Self, EncoderCapabilities), EncodeError> {
        let manager = DeviceManager::new(device)?;
        Self::with_device_manager(config, &manager, device, context)
    }

    /// 用已有的 [`DeviceManager`] 创建编码器（与 [`crate::ColorConverter`] 共用同一块设备）。
    pub fn with_device_manager(
        config: EncoderConfig,
        manager: &DeviceManager,
        _device: &ID3D11Device,
        _context: &ID3D11DeviceContext,
    ) -> Result<(Self, EncoderCapabilities), EncodeError> {
        config.validate()?;
        gpu::ensure_media_foundation()?;

        let mut last_failure: Option<EncodeError> = None;
        let hardware = match collect_candidates(hardware_flags(), true) {
            Ok(candidates) => candidates,
            Err(err) => {
                debug!(error = %err, "enumerating hardware h.264 encoders failed");
                Vec::new()
            }
        };
        debug!(
            candidates = hardware.len(),
            "hardware h.264 encoder candidates"
        );
        for candidate in &hardware {
            match Self::from_candidate(config, candidate, manager) {
                Ok(encoder) => {
                    debug!(mft = %candidate.name, "configured the hardware h.264 encoder");
                    let capabilities = EncoderCapabilities {
                        hardware_available: true,
                        chosen: EncoderBackend::Hardware,
                    };
                    return Ok((encoder, capabilities));
                }
                Err(err) => {
                    debug!(mft = %candidate.name, error = %err, "hardware encoder candidate was rejected");
                    last_failure = Some(err);
                }
            }
        }

        // 软件编码器需要系统内存 NV12；本 crate 不做 GPU→CPU 回读，所以只统计、不使用。
        let software = match collect_candidates(software_flags(), false) {
            Ok(candidates) => candidates,
            Err(err) => {
                debug!(error = %err, "enumerating software h.264 encoders failed");
                Vec::new()
            }
        };
        let software_found = !software.is_empty();
        if software_found {
            debug!(
                candidates = software.len(),
                "software h.264 encoders exist but require system-memory input; refusing the gpu->cpu readback path"
            );
        }
        if let Some(err) = last_failure {
            debug!(error = %err, "last hardware encoder failure");
        }
        Err(EncodeError::NoGpuEncoder { software_found })
    }

    fn from_candidate(
        config: EncoderConfig,
        candidate: &Candidate,
        manager: &DeviceManager,
    ) -> Result<Self, EncodeError> {
        // SAFETY: activate 是活对象；ActivateObject 返回一个新的 COM 引用。
        let transform: IMFTransform = unsafe { candidate.activate.ActivateObject() }
            .map_err(|err| gpu::mf_error("IMFActivate::ActivateObject(H264 encoder)", &err))?;

        let mut unsupported_settings: Vec<(&'static str, i32)> = Vec::new();
        // SAFETY: GetAttributes 返回 MFT 的属性存储的新引用。
        let attributes: IMFAttributes = unsafe { transform.GetAttributes() }
            .map_err(|err| gpu::mf_error("IMFTransform::GetAttributes", &err))?;
        // SAFETY: 只读可选属性。
        if let Ok(is_async) = unsafe { attributes.GetUINT32(&MF_TRANSFORM_ASYNC) } {
            debug!(is_async_mft = is_async, mft = %candidate.name, "encoder mft async flag");
        }
        // 能力诊断：D3D11-aware 与动态格式变化是异步硬件编码器的两个硬性前提。
        debug!(
            d3d11_aware = ?unsafe { attributes.GetUINT32(&MF_SA_D3D11_AWARE) },
            dynamic_format_change = ?unsafe {
                attributes.GetUINT32(
                    &windows::Win32::Media::MediaFoundation::MFT_SUPPORT_DYNAMIC_FORMAT_CHANGE
                )
            },
            mft = %candidate.name,
            "encoder mft capabilities"
        );

        // 1) async MFT 必须先解锁，否则 SetOutputType/SetInputType 会返回 MF_E_TRANSFORM_ASYNC_LOCKED。
        note_attribute(
            &mut unsupported_settings,
            &attributes,
            &MF_TRANSFORM_ASYNC_UNLOCK,
            1,
            "MF_TRANSFORM_ASYNC_UNLOCK",
        );

        // 解锁后的硬件 MFT 仍然通过事件通知「可收输入 / 有输出」。拿不到事件接口就退回
        // 同步 ProcessInput/ProcessOutput（部分厂商 MFT 支持这种用法）。
        let events: Option<IMFMediaEventGenerator> = transform.cast().ok();
        debug!(
            event_driven = events.is_some(),
            mft = %candidate.name,
            "encoder mft event interface"
        );
        // 按需关键帧走 ICodecAPI；QSV/多数硬件 MFT 暴露它，但这不是所有 MFT 的硬性要求。
        // 这里只探测接口，真正的 CODECAPI_AVEncVideoForceKeyFrame 支持在 `force_keyframe`
        // 里用 IsSupported 判定（部分 MFT 的 IsSupported 会因参数状态返回失败）。
        let codec_api: Option<ICodecAPI> = transform.cast().ok();
        debug!(
            forced_keyframe_api = codec_api.is_some(),
            mft = %candidate.name,
            "encoder mft codec api"
        );

        // 2) D3D11 能力标记（部分 MFT 把它作为只读属性）。
        note_attribute(
            &mut unsupported_settings,
            &attributes,
            &MF_SA_D3D11_AWARE,
            1,
            "MF_SA_D3D11_AWARE",
        );
        // 3) 低延迟 + CBR 码控 + GOP + 无 B 帧。
        if config.low_latency {
            note_attribute(
                &mut unsupported_settings,
                &attributes,
                &MF_LOW_LATENCY,
                1,
                "MF_LOW_LATENCY",
            );
            note_attribute(
                &mut unsupported_settings,
                &attributes,
                &windows::Win32::Media::MediaFoundation::CODECAPI_AVEncCommonLowLatency,
                1,
                "CODECAPI_AVEncCommonLowLatency",
            );
        }
        note_attribute(
            &mut unsupported_settings,
            &attributes,
            &windows::Win32::Media::MediaFoundation::CODECAPI_AVEncCommonRateControlMode,
            eAVEncCommonRateControlMode_CBR.0 as u32,
            "CODECAPI_AVEncCommonRateControlMode",
        );
        note_attribute(
            &mut unsupported_settings,
            &attributes,
            &windows::Win32::Media::MediaFoundation::CODECAPI_AVEncCommonMeanBitRate,
            config.bitrate_bps,
            "CODECAPI_AVEncCommonMeanBitRate",
        );
        note_attribute(
            &mut unsupported_settings,
            &attributes,
            &windows::Win32::Media::MediaFoundation::CODECAPI_AVEncMPVGOPSize,
            config.gop_frames,
            "CODECAPI_AVEncMPVGOPSize",
        );
        note_attribute(
            &mut unsupported_settings,
            &attributes,
            &windows::Win32::Media::MediaFoundation::CODECAPI_AVEncMPVDefaultBPictureCount,
            0,
            "CODECAPI_AVEncMPVDefaultBPictureCount",
        );

        // 3b) Quality over speed, only where the MFT exposes it. Both properties are optional;
        // an unsupported one is skipped without touching the rate control or any other setting.
        if let Some(api) = codec_api.as_ref() {
            let quality = apply_quality_preferences(api);
            if quality != AppliedQuality::default() {
                debug!(
                    quality = ?quality.quality,
                    quality_vs_speed = ?quality.quality_vs_speed,
                    mft = %candidate.name,
                    "encoder quality preference applied"
                );
            }
        }

        // 4) 绑定 DXGI device manager，之后才可以协商类型。
        manager.bind(&transform)?;

        // 5) 先输出类型（H.264）再输入类型（NV12）。
        let output_type = gpu::new_video_type(
            &MFVideoFormat_H264,
            config.width,
            config.height,
            Some(config.fps),
        )?;
        if let Err(hr) = gpu::set_optional_u32(
            &output_type,
            &MF_MT_AVG_BITRATE,
            config.bitrate_bps,
            "encoder output MF_MT_AVG_BITRATE",
        ) {
            unsupported_settings.push(("MF_MT_AVG_BITRATE", hr));
        }
        // Chromium/FFmpeg 都会给 H.264 输出类型显式设 profile；让驱动不要自己猜。
        if let Err(hr) = gpu::set_optional_u32(
            &output_type,
            &windows::Win32::Media::MediaFoundation::MF_MT_MPEG2_PROFILE,
            windows::Win32::Media::MediaFoundation::eAVEncH264VProfile_High.0 as u32,
            "encoder output MF_MT_MPEG2_PROFILE",
        ) {
            unsupported_settings.push(("MF_MT_MPEG2_PROFILE", hr));
        }
        // SAFETY: output_type 是活引用；流 ID 0 是单流 MFT 的唯一输出流。
        unsafe { transform.SetOutputType(0, &output_type, 0) }.map_err(|err| {
            EncodeError::MediaTypeRejected {
                stage: "encoder output (h264)",
                hr: err.code().0,
            }
        })?;
        let input_type = gpu::new_video_type(
            &MFVideoFormat_NV12,
            config.width,
            config.height,
            Some(config.fps),
        )?;
        // SAFETY: 同上，输入流 ID 0。
        unsafe { transform.SetInputType(0, &input_type, 0) }.map_err(|err| {
            EncodeError::MediaTypeRejected {
                stage: "encoder input (nv12)",
                hr: err.code().0,
            }
        })?;

        // 6) 输出缓冲策略：MFT 提供 sample 就由它分配，否则我们复用一个固定缓冲。
        // SAFETY: 类型已协商完成，GetOutputStreamInfo 只写一个描述结构。
        let stream_info = unsafe { transform.GetOutputStreamInfo(0) }
            .map_err(|err| gpu::mf_error("IMFTransform::GetOutputStreamInfo", &err))?;
        let output_provides_samples =
            (stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        // 复用同一个输出 sample；`cbSize` 为 0 表示长度可变，用默认上限。
        let output_buffer_size = if stream_info.cbSize == 0 {
            DEFAULT_OUTPUT_BUFFER_SIZE
        } else {
            stream_info.cbSize.max(MIN_OUTPUT_BUFFER_SIZE)
        };
        debug!(
            output_stream_flags = %format!("{:#x}", stream_info.dwFlags),
            reported_buffer_size = stream_info.cbSize,
            output_buffer_size,
            "encoder output stream info"
        );

        // 7) 开始喂帧前通知 MFT 进入 streaming 状态。
        // Intel 的编码器在进程/会话状态不干净时会要求先 FLUSH；Chromium 的 MF 编码器无条件
        // 在 BEGIN_STREAMING 之前发这条消息，这里照做（失败只记 debug）。
        // SAFETY: 三条消息都只带标量参数。
        let flush = unsafe { transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
        debug!(ok = flush.is_ok(), "MFT_MESSAGE_COMMAND_FLUSH");
        let begin = unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0) };
        debug!(ok = begin.is_ok(), hr = ?begin.as_ref().err().map(|err| err.code().0), "MFT_MESSAGE_NOTIFY_BEGIN_STREAMING");
        let start = unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0) };
        debug!(ok = start.is_ok(), hr = ?start.as_ref().err().map(|err| err.code().0), "MFT_MESSAGE_NOTIFY_START_OF_STREAM");

        debug!(
            mft = %candidate.name,
            d3d11_aware = candidate.d3d11_aware,
            hardware = candidate.hardware,
            provides_samples = output_provides_samples,
            output_buffer_size,
            event_driven = events.is_some(),
            "h.264 encoder configured"
        );

        Ok(Self {
            transform,
            activate: candidate.activate.clone(),
            _manager: manager.clone(),
            events,
            codec_api,
            config,
            name: candidate.name.clone(),
            unsupported_settings,
            output_provides_samples,
            output_sample: None,
            output_buffer_size,
            input_samples: InputSamplePool::new(),
            frame_index: 0,
            last_qpc_ticks: 0,
            pending: VecDeque::new(),
            stashed: Vec::new(),
            drained: false,
            needs_input: false,
            process_output_stats: ProcessOutputStats::default(),
        })
    }

    /// 选中的编码器 MFT 友好名。
    pub fn name(&self) -> &str {
        &self.name
    }

    /// MFT 拒绝的可选参数（属性名 + HRESULT）。空表示全部接受。
    pub fn unsupported_settings(&self) -> &[(&'static str, i32)] {
        &self.unsupported_settings
    }

    /// `ProcessOutput` 的累计耗时计数（诊断用，不写日志、不分配）。
    pub fn process_output_stats(&self) -> ProcessOutputStats {
        self.process_output_stats
    }

    /// 要求编码器把**下一帧**编码成 IDR（`CODECAPI_AVEncVideoForceKeyFrame = 1`）。
    ///
    /// 只设置编码器参数，不重建 MFT：真正的 IDR 出现在下一次 [`Encoder::push_frame`] 的输出里。
    /// QSV/多数硬件 MFT 支持它；不支持时返回
    /// [`EncodeError::ForceKeyframeUnsupported`]（没有 `ICodecAPI`、`IsSupported` 拒绝或
    /// `SetValue` 失败），由调用方决定是否重建编码器。调用本身不 push 帧、不改变时间戳，
    /// 因此可以在编码线程的任意帧间隙调用。
    ///
    /// 已经 [`Encoder::flush`] 的编码器不再接受输入，返回 [`EncodeError::InvalidState`]。
    pub fn force_keyframe(&mut self) -> Result<(), EncodeError> {
        if self.drained {
            return Err(EncodeError::InvalidState(
                "encoder was already drained; it cannot force a keyframe",
            ));
        }
        let codec_api = self
            .codec_api
            .as_ref()
            .ok_or(EncodeError::ForceKeyframeUnsupported {
                context: "the mft does not expose ICodecAPI",
                hr: 0,
            })?;
        // SAFETY: codec_api 是活的 COM 引用；GUID 常量在调用期间有效，IsSupported 只读。
        if let Err(err) = unsafe { codec_api.IsSupported(&CODECAPI_AVEncVideoForceKeyFrame) } {
            return Err(EncodeError::ForceKeyframeUnsupported {
                context: "CODECAPI_AVEncVideoForceKeyFrame is not supported",
                hr: err.code().0,
            });
        }
        let value = forced_keyframe_variant();
        // SAFETY: codec_api 是活的 COM 引用；`value` 是栈上有效的 VARIANT（VT_UI4），
        // SetValue 只在本调用期间读取它。
        unsafe { codec_api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &value) }.map_err(|err| {
            EncodeError::ForceKeyframeUnsupported {
                context: "ICodecAPI::SetValue(CODECAPI_AVEncVideoForceKeyFrame)",
                hr: err.code().0,
            }
        })
    }

    /// 提交一帧 NV12 纹理（GPU 上），返回后应调用 [`Encoder::drain`] 取输出。
    pub fn push_frame(
        &mut self,
        nv12: &ID3D11Texture2D,
        qpc_ticks: i64,
    ) -> Result<(), EncodeError> {
        if self.drained {
            return Err(EncodeError::InvalidState(
                "encoder was already drained; it cannot accept more frames",
            ));
        }
        let desc = gpu::texture_desc(nv12);
        if desc.Width != self.config.width || desc.Height != self.config.height {
            return Err(EncodeError::UnexpectedTextureSize {
                what: "encoder input",
                width: self.config.width,
                height: self.config.height,
                actual_width: desc.Width,
                actual_height: desc.Height,
            });
        }
        if desc.Format != DXGI_FORMAT_NV12 {
            return Err(EncodeError::UnexpectedFormat {
                what: "encoder input",
                expected: DXGI_FORMAT_NV12,
                actual: desc.Format,
            });
        }

        let timestamp = timestamp_for_frame(self.frame_index, self.config.fps);
        let duration = self.config.frame_duration_100ns();
        // 复用包装这张 NV12 纹理的 sample；上一帧的 sample 只有在它的输出返回后才回到池里，
        // 所以这里拿到的 sample 保证没有被编码器持有。
        let sample = self.input_samples.acquire(nv12)?;
        // SAFETY: sample 是活的；时间戳与时长是标量。MF 时间戳必须单调递增，这里由帧序号决定。
        unsafe {
            sample
                .SetSampleTime(timestamp)
                .map_err(|err| gpu::mf_error("IMFSample::SetSampleTime", &err))?;
            sample
                .SetSampleDuration(duration)
                .map_err(|err| gpu::mf_error("IMFSample::SetSampleDuration", &err))?;
        }

        if self.events.is_some() {
            // 异步 MFT：必须等它发出 METransformNeedInput 再喂帧，否则会得到 MF_E_NOTACCEPTING。
            self.ensure_ready_for_input()?;
        }
        // SAFETY: sample 在本调用期间保持存活，ProcessInput 会自己持引用。
        let input_result = unsafe { self.transform.ProcessInput(0, &sample, 0) };
        match input_result {
            Ok(()) => {}
            Err(err) if err.code() == MF_E_NOTACCEPTING => {
                // 事件驱动的 MFT 偶尔会在输出没被取走前拒绝输入；同步 MFT 则用 ProcessOutput 排空。
                // 两种情况都按 MF 文档的约定「先取输出、再重试一次 ProcessInput」处理。
                debug!(
                    "encoder returned MF_E_NOTACCEPTING; collecting pending output and retrying"
                );
                if self.events.is_some() {
                    self.ensure_ready_for_input()?;
                } else {
                    let drained = self.drain_sync()?;
                    self.stashed.extend(drained);
                }
                // SAFETY: 同一个活 sample，重试一次 ProcessInput。
                unsafe { self.transform.ProcessInput(0, &sample, 0) }.map_err(|err| {
                    gpu::mf_error("IMFTransform::ProcessInput(h264 encoder)", &err)
                })?;
            }
            Err(err) => {
                return Err(gpu::mf_error(
                    "IMFTransform::ProcessInput(h264 encoder)",
                    &err,
                ));
            }
        }

        self.pending.push_back(PendingFrame {
            timestamp,
            qpc_ticks,
        });
        // 编码器接收成功后才标记 in-flight：此后直到对应输出返回，这个 sample 不会被复用。
        self.input_samples.mark_in_flight(timestamp, &sample);
        self.frame_index += 1;
        self.last_qpc_ticks = qpc_ticks;
        Ok(())
    }

    /// 取走当前可用的编码输出。
    ///
    /// - 事件驱动的硬件 MFT：处理 `METransformHaveOutput` 事件直到编码器要求下一帧输入
    ///   （`METransformNeedInput`）或报告排空完成（`METransformDrainComplete`）。等待 OS 事件时
    ///   阻塞，不空转；没有新输入时连续调用不会卡死。
    /// - 同步 MFT：循环 `ProcessOutput` 直到 `MF_E_TRANSFORM_NEED_MORE_INPUT`。
    pub fn drain(&mut self) -> Result<Vec<EncodedSample>, EncodeError> {
        let mut samples = std::mem::take(&mut self.stashed);
        if self.drained {
            return Ok(samples);
        }
        if self.events.is_some() {
            // 上一轮已经消费过 NeedInput 且之后没有 push：再等事件会永远等下去（MFT 既没有新输入
            // 也没有待取输出）。直接返回空，让调用方继续 push 或 flush。
            if self.needs_input {
                return Ok(samples);
            }
            for _ in 0..MAX_EVENTS_PER_CALL {
                let event = self.wait_for_event()?;
                match event {
                    event if event == METransformHaveOutput.0 as u32 => {
                        samples.extend(self.process_output_once()?);
                    }
                    event if event == METransformNeedInput.0 as u32 => {
                        // 记住「可以喂下一帧」；下一次 push_frame 直接用它，不再等事件。
                        self.needs_input = true;
                        break;
                    }
                    event if event == METransformDrainComplete.0 as u32 => {
                        self.drained = true;
                        // DRAIN 完成意味着编码器已经消化全部输入，in-flight 输入 sample 全部可回收。
                        self.input_samples.release_all();
                        break;
                    }
                    other => debug!(event = other, "ignoring encoder event in drain"),
                }
            }
        } else {
            samples.extend(self.drain_sync()?);
        }
        Ok(samples)
    }

    /// 通知 MFT 输入结束（DRAIN），阻塞到 `METransformDrainComplete`，取走剩余输出。
    /// 调用后不应再 `push_frame`。
    pub fn flush(&mut self) -> Result<Vec<EncodedSample>, EncodeError> {
        let mut samples = std::mem::take(&mut self.stashed);
        if self.drained {
            return Ok(samples);
        }
        // SAFETY: 消息只带标量参数；这是 MF 规定的排空输入队列的方式。
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0) }.map_err(|err| {
            gpu::mf_error(
                "IMFTransform::ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN)",
                &err,
            )
        })?;
        if self.events.is_some() {
            for _ in 0..MAX_EVENTS_PER_CALL {
                match self.wait_for_event()? {
                    event if event == METransformHaveOutput.0 as u32 => {
                        samples.extend(self.process_output_once()?);
                    }
                    event if event == METransformDrainComplete.0 as u32 => {
                        self.drained = true;
                        self.input_samples.release_all();
                        return Ok(samples);
                    }
                    event if event == METransformNeedInput.0 as u32 => {
                        // DRAIN 期间不应再要求输入；忽略，等 DrainComplete。
                    }
                    other => debug!(event = other, "ignoring encoder event in flush"),
                }
            }
            return Err(EncodeError::InvalidState(
                "encoder never signalled stream drain completion",
            ));
        }
        samples.extend(self.drain_sync()?);
        self.drained = true;
        self.input_samples.release_all();
        Ok(samples)
    }

    /// 同步路径：循环 `ProcessOutput` 直到 `MF_E_TRANSFORM_NEED_MORE_INPUT`。
    fn drain_sync(&mut self) -> Result<Vec<EncodedSample>, EncodeError> {
        let mut samples = Vec::new();
        for _ in 0..MAX_DRAIN_ITERATIONS {
            let batch = self.process_output_once()?;
            if batch.is_empty() {
                return Ok(samples);
            }
            samples.extend(batch);
        }
        Err(EncodeError::InvalidState(
            "encoder ProcessOutput loop did not converge",
        ))
    }

    /// 等一个编码器事件。
    ///
    /// `GetEvent` 不带 `MF_EVENT_FLAG_NO_WAIT` 时会阻塞；编码线程是专用线程，阻塞等待比轮询更
    /// 省 CPU，也不违反「不 sleep」的约定。`MEError` 直接转成错误返回。
    fn wait_for_event(&mut self) -> Result<u32, EncodeError> {
        let events = self
            .events
            .as_ref()
            .ok_or(EncodeError::InvalidState("encoder is not event driven"))?;
        // SAFETY: events 是活的媒体事件发生器；flags=0 表示阻塞等待（不是忙等）。
        let event = unsafe { events.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
            .map_err(|err| gpu::mf_error("IMFMediaEventGenerator::GetEvent", &err))?;
        // SAFETY: event 是活引用，GetType/GetStatus 只读事件字段。
        let event_type = unsafe { event.GetType() }
            .map_err(|err| gpu::mf_error("IMFMediaEvent::GetType", &err))?;
        if event_type == MEError.0 as u32 {
            let status = unsafe { event.GetStatus() }
                .map(|status| status.0)
                .unwrap_or_default();
            return Err(EncodeError::MediaFoundation {
                context: "encoder posted MEError",
                hr: status,
            });
        }
        Ok(event_type)
    }

    /// 等到编码器发出 `METransformNeedInput`；期间如果有输出就顺手取走并 stash。
    fn wait_until_ready_for_input(&mut self) -> Result<(), EncodeError> {
        for _ in 0..MAX_EVENTS_PER_CALL {
            match self.wait_for_event()? {
                event if event == METransformNeedInput.0 as u32 => {
                    self.needs_input = false;
                    return Ok(());
                }
                event if event == METransformHaveOutput.0 as u32 => {
                    let samples = self.process_output_once()?;
                    self.stashed.extend(samples);
                }
                event if event == METransformDrainComplete.0 as u32 => {
                    self.drained = true;
                    return Err(EncodeError::InvalidState(
                        "encoder reported drain completion while waiting for input",
                    ));
                }
                other => debug!(
                    event = other,
                    "ignoring encoder event while waiting for input"
                ),
            }
        }
        Err(EncodeError::InvalidState(
            "encoder never requested more input",
        ))
    }

    /// 确认编码器当前可以接收输入；已经收到过 NeedInput 事件时直接消费掉，不再等新事件。
    fn ensure_ready_for_input(&mut self) -> Result<(), EncodeError> {
        if self.needs_input {
            self.needs_input = false;
            return Ok(());
        }
        self.wait_until_ready_for_input()
    }

    /// 执行一次 `ProcessOutput`，返回 0 或 1 个 codec sample。
    ///
    /// `MF_E_TRANSFORM_NEED_MORE_INPUT` 是「当前没有输出」，不是错误；
    /// `MF_E_TRANSFORM_STREAM_CHANGE` 重新协商输出类型后重试。
    fn process_output_once(&mut self) -> Result<Vec<EncodedSample>, EncodeError> {
        for _ in 0..MAX_STREAM_CHANGES {
            let provided = if self.output_provides_samples {
                None
            } else {
                Some(self.output_sample()?.clone())
            };
            let mut output = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(provided),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            // SAFETY: output 是单元素、元素类型正确的数组；status 是 u32 out-parameter。
            let started = Instant::now();
            let result = unsafe {
                self.transform
                    .ProcessOutput(0, std::slice::from_mut(&mut output), &mut status)
            };
            self.process_output_stats.calls += 1;
            self.process_output_stats.total += started.elapsed();
            // 无论成功失败，先取回 MFT 可能写入的引用，避免 COM 引用泄漏。
            let events = unsafe { ManuallyDrop::take(&mut output.pEvents) };
            drop(events);
            let returned = unsafe { ManuallyDrop::take(&mut output.pSample) };

            match result {
                Ok(()) => {
                    let mut samples = Vec::new();
                    if let Some(sample) = returned {
                        // 输出时间戳不小于某个输入帧的时间戳 → 该帧已被编码器消化，对应输入
                        // sample 可以回到池里复用。
                        // SAFETY: sample 是活引用，GetSampleTime 只读一个 i64。
                        if let Ok(output_time) = unsafe { sample.GetSampleTime() } {
                            self.input_samples.release_through(output_time);
                        }
                        let data = extract_sample_data(&sample)?;
                        if !data.is_empty() {
                            let qpc_ticks = self.take_qpc_for(&sample);
                            samples.push(EncodedSample { data, qpc_ticks });
                        }
                        if !self.output_provides_samples {
                            self.recycle_output_sample(sample);
                        }
                    }
                    return Ok(samples);
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(Vec::new()),
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // 编码器换分辨率/输出类型时的正常行为：重新协商后继续，不是错误。
                    debug!("encoder requested an output type change");
                    self.renegotiate_output_type()?;
                }
                Err(err) => {
                    return Err(gpu::mf_error(
                        "IMFTransform::ProcessOutput(h264 encoder)",
                        &err,
                    ));
                }
            }
        }
        Err(EncodeError::InvalidState(
            "encoder kept requesting output type changes",
        ))
    }

    fn output_sample(&mut self) -> Result<&IMFSample, EncodeError> {
        if self.output_sample.is_none() {
            let size = self.output_buffer_size.max(MIN_OUTPUT_BUFFER_SIZE);
            // SAFETY: 无指针参数；size 是已知上限。
            let buffer = unsafe { MFCreateMemoryBuffer(size) }
                .map_err(|err| gpu::mf_error("MFCreateMemoryBuffer", &err))?;
            let sample =
                unsafe { MFCreateSample() }.map_err(|err| gpu::mf_error("MFCreateSample", &err))?;
            // SAFETY: sample 是空的活 sample；AddBuffer 各持一份引用。
            unsafe { sample.AddBuffer(&buffer) }
                .map_err(|err| gpu::mf_error("IMFSample::AddBuffer", &err))?;
            self.output_sample = Some(sample);
        }
        self.output_sample
            .as_ref()
            .ok_or(EncodeError::InvalidState("encoder output sample missing"))
    }

    fn recycle_output_sample(&mut self, sample: IMFSample) {
        // SAFETY: sample 是 MFT 返回给我们、由我们持有的；buffer 0 是我们创建的那个。
        if let Ok(buffer) = unsafe { sample.GetBufferByIndex(0) } {
            // 清零长度，下一帧由 MFT 重新写入；即使失败 MFT 也会自己 SetCurrentLength。
            let _ = unsafe { buffer.SetCurrentLength(0) };
        }
        self.output_sample = Some(sample);
    }

    /// 把输出 sample 的 MF 时间戳映射回 push 时的 QPC。
    fn take_qpc_for(&mut self, sample: &IMFSample) -> i64 {
        // SAFETY: sample 是活引用，GetSampleTime 只读一个 i64。
        let sample_time = match unsafe { sample.GetSampleTime() } {
            Ok(time) => time,
            Err(err) => {
                debug!(hr = %format!("{:#x}", err.code().0), "encoder output sample has no timestamp");
                return self.last_qpc_ticks;
            }
        };
        let mut qpc_ticks = self.last_qpc_ticks;
        while let Some(front) = self.pending.front() {
            if front.timestamp <= sample_time {
                qpc_ticks = front.qpc_ticks;
                self.pending.pop_front();
            } else {
                break;
            }
        }
        qpc_ticks
    }

    /// `MF_E_TRANSFORM_STREAM_CHANGE` 之后重新选一个 H.264 输出类型。
    fn renegotiate_output_type(&mut self) -> Result<(), EncodeError> {
        let mut index = 0u32;
        loop {
            // SAFETY: index 从 0 递增，直到 MF_E_NO_MORE_TYPES。
            let available = match unsafe { self.transform.GetOutputAvailableType(0, index) } {
                Ok(available) => available,
                Err(err) => {
                    return Err(EncodeError::MediaTypeRejected {
                        stage: "encoder output renegotiation (no h264 type left)",
                        hr: err.code().0,
                    });
                }
            };
            // SAFETY: 只读已存在于媒体类型上的属性。
            let subtype = unsafe { available.GetGUID(&MF_MT_SUBTYPE) }.unwrap_or_default();
            // SAFETY: 只读帧尺寸属性，用于确认分辨率未被改变（本 crate 不做动态分辨率）。
            let frame_size = unsafe { available.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or_default();
            let expected_size =
                (u64::from(self.config.width) << 32) | u64::from(self.config.height);
            if subtype == MFVideoFormat_H264 && frame_size == expected_size {
                // SAFETY: available 是 MFT 自己给出的输出类型，SetOutputType 应当接受它。
                match unsafe { self.transform.SetOutputType(0, &available, 0) } {
                    Ok(()) => {
                        debug!(index, "encoder output type renegotiated");
                        return Ok(());
                    }
                    Err(err) => debug!(
                        hr = %format!("{:#x}", err.code().0),
                        index, "renegotiated encoder output type was rejected"
                    ),
                }
            }
            index += 1;
        }
    }
}

impl Drop for Encoder {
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
                debug!(hr = %format!("{:#x}", err.code().0), "IMFActivate::ShutdownObject failed");
            }
        }
    }
}

/// 构造 `VT_UI4` 的 `VARIANT`。值没有所有权资源，复制/丢弃都是纯标量操作。
fn u32_variant(value: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: value },
            }),
        },
    }
}

/// 构造 `CODECAPI_AVEncVideoForceKeyFrame = 1` 需要的 `VARIANT`（`VT_UI4`）。
fn forced_keyframe_variant() -> VARIANT {
    u32_variant(1)
}

/// 属性设置失败时记 debug 并收集 HRESULT（brief 要求不能因此整体失败）。
fn note_attribute(
    sink: &mut Vec<(&'static str, i32)>,
    attributes: &IMFAttributes,
    key: &GUID,
    value: u32,
    what: &'static str,
) {
    if let Err(hr) = gpu::set_optional_u32(attributes, key, value, what) {
        sink.push((what, hr));
    }
}

fn hardware_flags() -> MFT_ENUM_FLAG {
    MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER
}

/// 不带 HARDWARE 标志的软编枚举（`MFT_ENUM_FLAG_ALL` 去掉 `MFT_ENUM_FLAG_HARDWARE`）。
fn software_flags() -> MFT_ENUM_FLAG {
    MFT_ENUM_FLAG_ALL & !MFT_ENUM_FLAG_HARDWARE
}

fn collect_candidates(flags: MFT_ENUM_FLAG, hardware: bool) -> Result<Vec<Candidate>, EncodeError> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let activates = gpu::enumerate_mfts(
        MFT_CATEGORY_VIDEO_ENCODER,
        flags,
        Some(&input),
        Some(&output),
    )?;
    Ok(activates
        .into_iter()
        .map(|activate| {
            // SAFETY: activate 是活对象；GetUINT32 只读一个可选属性。
            let d3d11_aware = unsafe { activate.GetUINT32(&MF_SA_D3D11_AWARE) }
                .map(|value| value != 0)
                .unwrap_or(false);
            Candidate {
                name: gpu::friendly_name(&activate)
                    .unwrap_or_else(|| "<unnamed h264 encoder>".to_string()),
                hardware,
                d3d11_aware,
                activate,
            }
        })
        .collect())
}

impl Candidate {
    fn into_info(self) -> EncoderInfo {
        EncoderInfo {
            name: self.name,
            hardware: self.hardware,
            d3d11_aware: self.d3d11_aware,
        }
    }
}

/// 把输出 sample 的 buffer 拷成 `Vec<u8>`。
///
/// 这是热路径上唯一允许的 CPU 拷贝：H.264 码流最终要落盘/交给传输层，不拷出来没地方放。
/// 像素数据（BGRA/NV12）不经过这里。
fn extract_sample_data(sample: &IMFSample) -> Result<Vec<u8>, EncodeError> {
    // SAFETY: sample 是活引用；ConvertToContiguousBuffer 返回一个连续 buffer 的新引用。
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }
        .map_err(|err| gpu::mf_error("IMFSample::ConvertToContiguousBuffer", &err))?;
    let mut data: *mut u8 = std::ptr::null_mut();
    let mut length = 0u32;
    // SAFETY: Lock 写两个 out-parameter；H.264 输出 buffer 是系统内存。
    unsafe { buffer.Lock(&mut data, None, Some(&mut length)) }
        .map_err(|err| gpu::mf_error("IMFMediaBuffer::Lock", &err))?;
    let bytes = if data.is_null() || length == 0 {
        Vec::new()
    } else {
        // SAFETY: Lock 保证 [data, data + length) 在 Unlock 之前可读。
        unsafe { std::slice::from_raw_parts(data, length as usize) }.to_vec()
    };
    // SAFETY: 与上面的 Lock 配对；数据已经拷走，Unlock 失败只影响 buffer 状态。
    if let Err(err) = unsafe { buffer.Unlock() } {
        debug!(hr = %format!("{:#x}", err.code().0), "IMFMediaBuffer::Unlock failed after copying the encoded sample");
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use windows::Win32::Media::MediaFoundation::CODECAPI_AVEncCommonQualityVsSpeed;
    use windows::core::GUID;

    use super::{
        AppliedQuality, CODECAPI_AVEncCommonQuality as QUALITY, EncoderConfig, EncoderPropertyApi,
        apply_quality_preferences, count_recyclable, timestamp_for_frame,
    };
    use crate::error::EncodeError;

    /// Capability-table fake: only the listed GUIDs are reported as supported and `SetValue` is
    /// recorded, so the quality branches are tested without a GPU or a real MFT.
    #[derive(Default)]
    struct FakeCodecApi {
        supported: Vec<GUID>,
        reject_set: Vec<GUID>,
        set: RefCell<Vec<(GUID, u32)>>,
    }

    impl FakeCodecApi {
        fn supporting(keys: &[GUID]) -> Self {
            Self {
                supported: keys.to_vec(),
                ..Self::default()
            }
        }

        fn rejecting(mut self, key: GUID) -> Self {
            self.reject_set.push(key);
            self
        }
    }

    impl EncoderPropertyApi for FakeCodecApi {
        fn is_supported(&self, key: &GUID) -> bool {
            self.supported.contains(key)
        }

        fn set_u32(&self, key: &GUID, value: u32) -> Result<(), i32> {
            if self.reject_set.contains(key) {
                return Err(0x8000_4005u32 as i32);
            }
            self.set.borrow_mut().push((*key, value));
            Ok(())
        }
    }

    #[test]
    fn both_quality_preferences_are_applied_when_the_encoder_supports_them() {
        let api = FakeCodecApi::supporting(&[QUALITY, CODECAPI_AVEncCommonQualityVsSpeed]);
        let applied = apply_quality_preferences(&api);
        assert_eq!(
            applied,
            AppliedQuality {
                quality: Some(EncoderConfig::PREFERRED_QUALITY),
                quality_vs_speed: Some(EncoderConfig::PREFERRED_QUALITY_VS_SPEED),
            }
        );
        assert_eq!(
            *api.set.borrow(),
            vec![
                (QUALITY, EncoderConfig::PREFERRED_QUALITY),
                (
                    CODECAPI_AVEncCommonQualityVsSpeed,
                    EncoderConfig::PREFERRED_QUALITY_VS_SPEED
                ),
            ]
        );
    }

    #[test]
    fn each_quality_property_can_be_used_alone() {
        let api = FakeCodecApi::supporting(&[QUALITY]);
        assert_eq!(
            apply_quality_preferences(&api),
            AppliedQuality {
                quality: Some(EncoderConfig::PREFERRED_QUALITY),
                quality_vs_speed: None,
            }
        );

        let api = FakeCodecApi::supporting(&[CODECAPI_AVEncCommonQualityVsSpeed]);
        assert_eq!(
            apply_quality_preferences(&api),
            AppliedQuality {
                quality: None,
                quality_vs_speed: Some(EncoderConfig::PREFERRED_QUALITY_VS_SPEED),
            }
        );
    }

    #[test]
    fn unsupported_quality_properties_are_skipped_silently() {
        let api = FakeCodecApi::supporting(&[]);
        assert_eq!(apply_quality_preferences(&api), AppliedQuality::default());
        assert!(
            api.set.borrow().is_empty(),
            "nothing is set without support"
        );
    }

    #[test]
    fn a_rejected_quality_set_does_not_affect_the_other_property() {
        let api = FakeCodecApi::supporting(&[QUALITY, CODECAPI_AVEncCommonQualityVsSpeed])
            .rejecting(QUALITY);
        let applied = apply_quality_preferences(&api);
        assert_eq!(applied.quality, None);
        assert_eq!(
            applied.quality_vs_speed,
            Some(EncoderConfig::PREFERRED_QUALITY_VS_SPEED)
        );
        assert_eq!(
            *api.set.borrow(),
            vec![(
                CODECAPI_AVEncCommonQualityVsSpeed,
                EncoderConfig::PREFERRED_QUALITY_VS_SPEED
            )]
        );
    }

    #[test]
    fn the_quality_values_are_quality_biased() {
        assert_eq!(
            EncoderConfig::PREFERRED_QUALITY,
            70,
            "CODECAPI_AVEncCommonQuality is 0..=100 with higher meaning better quality"
        );
        assert_eq!(
            EncoderConfig::PREFERRED_QUALITY_VS_SPEED,
            30,
            "CODECAPI_AVEncCommonQualityVsSpeed is 0..=100 with lower meaning better quality"
        );
    }

    #[test]
    fn frame_zero_has_zero_timestamp() {
        assert_eq!(timestamp_for_frame(0, 60), 0);
    }

    #[test]
    fn one_frame_at_60fps_is_166_666_100ns_units() {
        // 1 秒 = 10_000_000 个 100ns 单位；10_000_000 / 60 = 166_666.67，整数除法向下取整。
        // （brief 示例里的 1_666_667 是 10ns 单位下的值，与公式差 10 倍，以实现公式为准。）
        assert_eq!(timestamp_for_frame(1, 60), 166_666);
        assert_eq!(timestamp_for_frame(60, 60), 10_000_000);
    }

    #[test]
    fn timestamps_are_strictly_monotonic() {
        let mut previous = -1;
        for index in 0..1_000u64 {
            let timestamp = timestamp_for_frame(index, 60);
            assert!(
                timestamp > previous,
                "timestamp must increase at index {index}"
            );
            previous = timestamp;
        }
    }

    #[test]
    fn integer_division_is_stable_for_other_frame_rates() {
        assert_eq!(timestamp_for_frame(1, 30), 333_333);
        assert_eq!(timestamp_for_frame(3, 24), 1_250_000);
        assert_eq!(timestamp_for_frame(0, 144), 0);
    }

    #[test]
    fn zero_dimensions_are_rejected() {
        let config = EncoderConfig {
            width: 0,
            height: 1200,
            fps: 60,
            bitrate_bps: 8_000_000,
            gop_frames: 120,
            low_latency: true,
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn zero_fps_bitrate_and_gop_are_rejected() {
        let base = EncoderConfig {
            width: 1920,
            height: 1200,
            fps: 60,
            bitrate_bps: 8_000_000,
            gop_frames: 120,
            low_latency: true,
        };
        assert!(EncoderConfig { fps: 0, ..base }.validate().is_err());
        assert!(
            EncoderConfig {
                bitrate_bps: 0,
                ..base
            }
            .validate()
            .is_err()
        );
        assert!(
            EncoderConfig {
                gop_frames: 0,
                ..base
            }
            .validate()
            .is_err()
        );
        assert!(base.validate().is_ok());
    }

    #[test]
    fn no_recyclable_input_samples_when_no_output_arrived() {
        assert_eq!(count_recyclable([], 0), 0);
        assert_eq!(count_recyclable([100, 200, 300], 0), 0);
    }

    #[test]
    fn recyclable_input_samples_are_the_prefix_at_or_before_the_output_timestamp() {
        // 输出时间戳严格对应「这一帧已经被编码器消化」；等于边界的输入也要回收。
        assert_eq!(count_recyclable([0, 166_666, 333_333], 166_666), 2);
        assert_eq!(count_recyclable([0, 166_666, 333_333], 333_333), 3);
        assert_eq!(count_recyclable([0, 166_666, 333_333], 165_000), 1);
        assert_eq!(count_recyclable([0, 166_666, 333_333], -1), 0);
    }

    #[test]
    fn recyclable_prefix_stops_at_the_first_future_input() {
        // 队列按时间戳递增；即使后面有更小的时间戳（异常输入），也不越过第一个未来项。
        assert_eq!(count_recyclable([0, 200, 100], 150), 1);
    }

    /// 不支持强制关键帧时是**类型化**错误，调用方可以据此选择重建编码器而不是每帧重试。
    #[test]
    fn an_unsupported_force_keyframe_is_a_typed_error() {
        let error = EncodeError::ForceKeyframeUnsupported {
            context: "the mft does not expose ICodecAPI",
            hr: 0,
        };
        assert!(matches!(
            error,
            EncodeError::ForceKeyframeUnsupported { .. }
        ));
        assert!(
            error.to_string().contains("cannot force a keyframe"),
            "the error must name the capability, not a generic MFT failure"
        );
    }

    /// 真机验证：`force_keyframe` 之后下一帧输出必须是 IDR（NAL type 5）。
    ///
    /// 前置条件：Windows + D3D11 GPU + 交互式桌面会话 + 支持
    /// `CODECAPI_AVEncVideoForceKeyFrame` 的硬件 H.264 编码器 MFT（Intel QSV/多数硬件 MFT）。
    /// 手工运行：`cargo test -p reachly-encode-win --lib -- --ignored`。
    /// 不支持该 CODECAPI 的机器会因为 `ForceKeyframeUnsupported` 而失败——这正是能力探测要
    /// 暴露的结论；测试不会退化成「跳过」。
    #[test]
    #[ignore = "needs a D3D11 GPU, an interactive desktop session and an H.264 encoder MFT with CODECAPI_AVEncVideoForceKeyFrame"]
    fn forcing_a_keyframe_encodes_the_next_frame_as_an_idr() {
        use windows::Win32::Foundation::HMODULE;
        use windows::Win32::Graphics::Direct3D::{
            D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
        };
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
            D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
        };

        use super::Encoder;
        use crate::annexb::split_nal_units;
        use crate::convert::create_nv12_texture;

        const WIDTH: u32 = 320;
        const HEIGHT: u32 = 240;
        const FEATURE_LEVELS: [windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL; 2] =
            [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];

        fn create_device() -> (ID3D11Device, ID3D11DeviceContext) {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            let mut feature_level = D3D_FEATURE_LEVEL_11_0;
            // SAFETY: out-parameter 都是已初始化的栈变量，FEATURE_LEVELS 在调用期间存活。
            unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                    Some(&FEATURE_LEVELS),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    Some(&mut feature_level),
                    Some(&mut context),
                )
                .expect("create the D3D11 device");
            }
            (
                device.expect("D3D11CreateDevice returned a device"),
                context.expect("D3D11CreateDevice returned a context"),
            )
        }

        fn has_idr(data: &[u8]) -> bool {
            split_nal_units(data)
                .iter()
                .any(|nal| !nal.is_empty() && (nal[0] & 0x1F) == 5)
        }

        windows::core::init_mta().expect("initialize COM (MTA)");
        let (device, context) = create_device();
        let config = EncoderConfig {
            width: WIDTH,
            height: HEIGHT,
            fps: 30,
            bitrate_bps: 1_000_000,
            // 强制关键帧必须胜过自然 GOP：测试只编码几帧，期间不应出现自然 IDR。
            gop_frames: 120,
            low_latency: true,
        };
        let (mut encoder, _capabilities) =
            Encoder::new(config, &device, &context).expect("create the hardware h.264 encoder");
        let nv12 = create_nv12_texture(&device, WIDTH, HEIGHT).expect("create the NV12 input");

        // 先编码几帧，让编码器进入稳定状态（首帧天然是 IDR，不能拿它当证据）。
        let mut qpc = 0i64;
        for _ in 0..3 {
            encoder
                .push_frame(&nv12, qpc)
                .expect("push a warm-up frame");
            let _ = encoder.drain().expect("drain the warm-up output");
            qpc += 1;
        }

        encoder
            .force_keyframe()
            .expect("the encoder mft must support CODECAPI_AVEncVideoForceKeyFrame");

        let mut after_force = Vec::new();
        for _ in 0..2 {
            encoder.push_frame(&nv12, qpc).expect("push a forced frame");
            after_force.extend(encoder.drain().expect("drain the forced output"));
            qpc += 1;
        }
        assert!(
            after_force.iter().any(|sample| has_idr(&sample.data)),
            "the first output after force_keyframe must contain an IDR (NAL type 5)"
        );
        let _ = encoder.flush();
    }
}
