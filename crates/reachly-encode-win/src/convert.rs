//! GPU 色彩转换：BGRA8 → NV12（同时支持缩放），由 D3D11-aware 的 `VideoProcessorMFT` 完成。
//!
//! 画面数据全程留在显存里：输入是采集纹理（Media Foundation 里叫 `MFVideoFormat_ARGB32`，
//! 在 little-endian 上就是 BGRA8 的内存布局），输出是一张 NV12 纹理；调用方拿到
//! `&ID3D11Texture2D` 直接交给编码器 MFT。这里没有任何 `Map`/`Lock` 读回，唯一的 CPU
//! 拷贝发生在编码器把码流拷成 `Vec<u8>` 时（不属于色彩转换）。
//!
//! 纹理就绪：`convert` 会先 `Flush` 调用方传入的立即上下文，把调用方在同一 context 上提交的
//! 命令（采集的 `CopyResource`、测试里的 `ClearRenderTargetView`）推到 GPU；调用方仍需保证
//! 不在别的线程并发使用同一个立即上下文（D3D11 的立即上下文不是线程安全的）。
//!
//! # 每帧分配
//!
//! 输入/输出 sample 由 [`gpu::SurfaceSamplePool`] 按纹理身份复用：采集纹理与 NV12 目标纹理
//! 都是长期对象，稳态下每张纹理只创建一次 `IMFSample` + DXGI surface buffer，热路径上不再
//! 每帧分配 COM 对象。VideoProcessorMFT 是同步 MFT，`ProcessOutput` 返回即表示它已经释放本次
//! 输入/输出 sample，因此同一个纹理可以放心复用。

use std::mem::ManuallyDrop;

use tracing::debug;
use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_VIDEO_ENCODER, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::MediaFoundation::{
    IMFDXGIBuffer, IMFMediaType, IMFSample, IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_FRAME_SIZE, MF_MT_SUBTYPE, MFT_CATEGORY_VIDEO_PROCESSOR,
    MFT_ENUM_FLAG_ALL, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoFormat_ARGB32, MFVideoFormat_NV12,
};
use windows::core::{GUID, Interface};

use crate::error::EncodeError;
use crate::gpu::{self, DeviceManager, SurfaceSamplePool};

/// 目标纹理的绑定标志。
///
/// `D3D11_BIND_RENDER_TARGET` 是 D3D11 视频处理器输出纹理的要求；
/// `D3D11_BIND_VIDEO_ENCODER` 是硬件编码器输入纹理的要求（Chromium 的 MF 编码器对输入纹理
/// 只设这个标志；Intel QSV 在缺少它时 `ProcessInput` 接受样本但随后报 `E_UNEXPECTED`）。
const NV12_BIND_FLAGS: u32 = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32;

/// 输入 sample 池容量。采集侧纹理池最多保留 4 张（含分辨率切换前后的旧尺寸），留一倍余量。
const MAX_INPUT_SAMPLES: usize = 8;
/// 输出 sample 池容量。正常只有一个固定 NV12 目标纹理，多留一个应对调用方换纹理。
const MAX_OUTPUT_SAMPLES: usize = 2;

/// GPU 色彩转换器。
pub struct ColorConverter {
    /// 共享的 VideoProcessorMFT 封装（MFT、manager 引用与几何尺寸）。
    processor: VideoProcessor,
    /// 调用方的立即上下文；`convert` 与 MFT 自行分配的输出拷贝都用它。
    context: ID3D11DeviceContext,
    /// 输入 sample 复用池：按采集纹理身份缓存 `IMFSample` + DXGI surface buffer。
    input_samples: SurfaceSamplePool,
    /// 输出 sample 复用池：按 NV12 目标纹理身份缓存；MFT 自己分配输出时不使用。
    output_samples: SurfaceSamplePool,
    /// 输入 sample 的时间戳计数。
    ///
    /// `VideoProcessorMFT` 在 GPU 模式下要求输入 sample 带时间戳（否则 `ProcessOutput` 返回
    /// `MF_E_NO_SAMPLE_TIMESTAMP`），但它不做帧率控制，输出时间戳也不被本 crate 使用——
    /// 编码器的时间戳由 [`crate::Encoder`] 按帧序号重新生成。
    frame_index: i64,
}

/// 一个已协商好输入/输出类型的 D3D11-aware `VideoProcessorMFT`。
///
/// 色彩转换（BGRA→NV12）与静态画面签名（BGRA→16×16 BGRA）共用这套封装：枚举、D3D11 manager
/// 绑定、类型协商、sample 池与 `ProcessOutput` 循环都只写一份。调用方负责校验纹理尺寸/格式
/// （见 [`validate_format`]）并持有输入/输出 sample 池。
pub(crate) struct VideoProcessor {
    transform: IMFTransform,
    /// MFT 只保存 manager 的裸指针，这里持有 COM 引用保证它比 MFT 活得久。
    _manager: DeviceManager,
    /// 选中的 VP MFT 友好名（诊断用）。
    name: String,
    /// 源/目标尺寸（缩放由 MFT 完成）。
    geometry: ConversionGeometry,
    /// 输出媒体类型的 subtype（NV12 或 ARGB32）。
    output_subtype: GUID,
    /// 有些 VP MFT 会自行分配输出 sample；此时把它的纹理 `CopyResource` 到调用方的目标纹理。
    output_provides_samples: bool,
}

/// 一次视频处理器转换的源/目标尺寸。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ConversionGeometry {
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
}

impl ConversionGeometry {
    fn new(
        src_width: u32,
        src_height: u32,
        dst_width: u32,
        dst_height: u32,
    ) -> Result<Self, EncodeError> {
        if src_width == 0 || src_height == 0 || dst_width == 0 || dst_height == 0 {
            return Err(EncodeError::InvalidConfig(
                "color conversion sizes must be non-zero",
            ));
        }
        Ok(Self {
            src_width,
            src_height,
            dst_width,
            dst_height,
        })
    }
}

impl ColorConverter {
    /// 在给定设备上创建转换器并自己创建 DXGI device manager。
    ///
    /// 如需与编码器共用 manager（避免两个 manager 各自持有一份设备引用），用
    /// [`ColorConverter::with_device_manager`]。
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src_width: u32,
        src_height: u32,
        dst_width: u32,
        dst_height: u32,
    ) -> Result<Self, EncodeError> {
        let manager = DeviceManager::new(device)?;
        Self::with_device_manager(
            &manager, device, context, src_width, src_height, dst_width, dst_height,
        )
    }

    /// 用已有的 [`DeviceManager`] 创建转换器（与编码器共用同一块 D3D11 设备）。
    pub fn with_device_manager(
        manager: &DeviceManager,
        _device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src_width: u32,
        src_height: u32,
        dst_width: u32,
        dst_height: u32,
    ) -> Result<Self, EncodeError> {
        let processor = VideoProcessor::new(
            manager,
            src_width,
            src_height,
            dst_width,
            dst_height,
            &MFVideoFormat_NV12,
        )?;
        debug!(mft = %processor.name(), "configured the video processor mft");
        Ok(Self {
            processor,
            context: context.clone(),
            input_samples: SurfaceSamplePool::with_capacity(MAX_INPUT_SAMPLES),
            output_samples: SurfaceSamplePool::with_capacity(MAX_OUTPUT_SAMPLES),
            frame_index: 0,
        })
    }

    /// 选中的 `VideoProcessorMFT` 友好名（诊断用）。
    pub fn name(&self) -> &str {
        self.processor.name()
    }

    /// 把 `source`（BGRA8）转换/缩放到 `destination`（NV12）。
    pub fn convert(
        &mut self,
        source: &ID3D11Texture2D,
        destination: &ID3D11Texture2D,
    ) -> Result<(), EncodeError> {
        let geometry = self.processor.geometry();
        validate_format(
            source,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            "source",
            geometry.src_width,
            geometry.src_height,
        )?;
        validate_format(
            destination,
            DXGI_FORMAT_NV12,
            "destination",
            geometry.dst_width,
            geometry.dst_height,
        )?;
        self.processor.process(
            &self.context,
            source,
            destination,
            &mut self.input_samples,
            &mut self.output_samples,
            &mut self.frame_index,
        )
    }
}

impl VideoProcessor {
    /// 在 `manager` 绑定的设备上创建并协商一个 `VideoProcessorMFT`。
    ///
    /// 输入永远是 BGRA8（Media Foundation 里的 `MFVideoFormat_ARGB32`），输出由
    /// `output_subtype` 决定：色彩转换用 NV12，[`crate::signature`] 用 16×16 的 ARGB32。
    pub(crate) fn new(
        manager: &DeviceManager,
        src_width: u32,
        src_height: u32,
        dst_width: u32,
        dst_height: u32,
        output_subtype: &GUID,
    ) -> Result<Self, EncodeError> {
        let geometry = ConversionGeometry::new(src_width, src_height, dst_width, dst_height)?;
        gpu::ensure_media_foundation()?;

        let hardware_flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
        let mut candidates =
            match gpu::enumerate_mfts(MFT_CATEGORY_VIDEO_PROCESSOR, hardware_flags, None, None) {
                Ok(candidates) => candidates,
                Err(err) => {
                    debug!(error = %err, "enumerating hardware video processors failed");
                    Vec::new()
                }
            };
        if candidates.is_empty() {
            debug!("no hardware video processor mft; retrying without the hardware flag");
            candidates = gpu::enumerate_mfts(
                MFT_CATEGORY_VIDEO_PROCESSOR,
                MFT_ENUM_FLAG_ALL | MFT_ENUM_FLAG_SORTANDFILTER,
                None,
                None,
            )
            .map_err(|err| {
                debug!(error = %err, "enumerating video processors failed");
                EncodeError::NoGpuConverter
            })?;
        }
        debug!(candidates = candidates.len(), "video processor candidates");

        let mut last_error: Option<EncodeError> = None;
        for activate in candidates {
            let name = gpu::friendly_name(&activate).unwrap_or_else(|| "<unnamed>".to_string());
            match Self::from_activate(manager, &activate, &name, geometry, output_subtype) {
                Ok(processor) => {
                    debug!(mft = %name, "configured the video processor mft");
                    return Ok(processor);
                }
                Err(err) => {
                    debug!(mft = %name, error = %err, "video processor candidate was rejected");
                    last_error = Some(err);
                }
            }
        }
        let _ = last_error;
        Err(EncodeError::NoGpuConverter)
    }

    fn from_activate(
        manager: &DeviceManager,
        activate: &windows::Win32::Media::MediaFoundation::IMFActivate,
        name: &str,
        geometry: ConversionGeometry,
        output_subtype: &GUID,
    ) -> Result<Self, EncodeError> {
        // SAFETY: activate 是活对象，ActivateObject 返回一个新的 COM 引用。
        let transform: IMFTransform = unsafe { activate.ActivateObject() }
            .map_err(|err| gpu::mf_error("IMFActivate::ActivateObject(VideoProcessorMFT)", &err))?;

        if let Ok(attributes) = unsafe { transform.GetAttributes() } {
            // 这是 brief 要求的 D3D11 能力标记；部分 MFT 把它作为只读属性，拒绝时只记 debug。
            let _ = gpu::set_optional_u32(
                &attributes,
                &windows::Win32::Media::MediaFoundation::MF_SA_D3D11_AWARE,
                1,
                "video processor MF_SA_D3D11_AWARE",
            );
        }
        manager.bind(&transform)?;

        let output_type = gpu::new_video_type(
            output_subtype,
            geometry.dst_width,
            geometry.dst_height,
            None,
        )?;
        let input_type = gpu::new_video_type(
            &MFVideoFormat_ARGB32,
            geometry.src_width,
            geometry.src_height,
            None,
        )?;
        negotiate_types(&transform, &input_type, &output_type)?;

        // SAFETY: 类型已协商完成，GetOutputStreamInfo 只写一个描述结构。
        let stream_info = unsafe { transform.GetOutputStreamInfo(0) }
            .map_err(|err| gpu::mf_error("IMFTransform::GetOutputStreamInfo", &err))?;
        let output_provides_samples =
            (stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        debug!(
            output_provides_samples,
            "video processor output sample ownership"
        );

        // SAFETY: 两个消息都只带标量/空参数；同步 MFT 允许在开始喂帧前收到它们。
        unsafe {
            if let Err(err) = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0) {
                debug!(hr = %format!("{:#x}", err.code().0), "video processor rejected MFT_MESSAGE_NOTIFY_BEGIN_STREAMING");
            }
            if let Err(err) = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0) {
                debug!(hr = %format!("{:#x}", err.code().0), "video processor rejected MFT_MESSAGE_NOTIFY_START_OF_STREAM");
            }
        }

        Ok(Self {
            transform,
            _manager: manager.clone(),
            name: name.to_string(),
            geometry,
            output_subtype: *output_subtype,
            output_provides_samples,
        })
    }

    /// 选中的 `VideoProcessorMFT` 友好名（诊断用）。
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// 源/目标尺寸。
    pub(crate) fn geometry(&self) -> ConversionGeometry {
        self.geometry
    }

    /// 把 `source`（BGRA8）交给 MFT，输出写进 `destination`。
    ///
    /// 调用方负责先校验 `source`/`destination` 的尺寸与格式（[`validate_format`]）；这里只做
    /// 「提交命令 → 喂输入 → 收输出」的 MFT 循环。`context` 必须是调用方的立即上下文：MFT 的
    /// 命令提交在它上面串行执行。
    pub(crate) fn process(
        &mut self,
        context: &ID3D11DeviceContext,
        source: &ID3D11Texture2D,
        destination: &ID3D11Texture2D,
        input_samples: &mut SurfaceSamplePool,
        output_samples: &mut SurfaceSamplePool,
        frame_index: &mut i64,
    ) -> Result<(), EncodeError> {
        // 把调用方在同一 context 上已提交的命令（采集 CopyResource / 测试填充）推到 GPU，
        // 保证它们先于 MFT 的内部命令。Flush 不等待 GPU，不会把采集线程卡住。
        // SAFETY: context 是活接口；调用方保证不与其它线程并发使用它。
        unsafe { context.Flush() };

        // 复用包装这张采集纹理的 sample（首次见到该纹理时才创建）。
        let input_sample = input_samples.acquire(source)?;
        // VideoProcessorMFT 的 GPU 路径要求输入 sample 带时间戳（否则 ProcessOutput 报
        // MF_E_NO_SAMPLE_TIMESTAMP）。这里只是让 MFT 有东西可透传，时间戳值不参与编码。
        // SAFETY: sample 是活的；时间戳与时长是标量。
        unsafe {
            input_sample
                .SetSampleTime(*frame_index)
                .map_err(|err| gpu::mf_error("IMFSample::SetSampleTime(video processor)", &err))?;
            input_sample.SetSampleDuration(1).map_err(|err| {
                gpu::mf_error("IMFSample::SetSampleDuration(video processor)", &err)
            })?;
        }
        *frame_index = frame_index.saturating_add(1);
        let provided_output = if self.output_provides_samples {
            None
        } else {
            // 同步 MFT：上一轮 ProcessOutput 返回后它已释放输出 sample，可以复用。
            Some(output_samples.acquire(destination)?)
        };
        let mut output = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(provided_output),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        };

        // SAFETY: sample 里是活的 DXGI surface buffer；流 ID 0 是单流 MFT 的唯一输入流。
        if let Err(err) = unsafe { self.transform.ProcessInput(0, &input_sample, 0) } {
            take_output_references(&mut output);
            return Err(gpu::mf_error(
                "IMFTransform::ProcessInput(video processor)",
                &err,
            ));
        }

        let mut status = 0u32;
        let result = loop {
            // SAFETY: output 是一个元素的正确长度数组；status 是 u32 out-parameter。
            match unsafe {
                self.transform
                    .ProcessOutput(0, std::slice::from_mut(&mut output), &mut status)
            } {
                Ok(()) => break Ok(()),
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // 编码器/处理器换输出类型是正常行为，不是错误：重新协商后继续。
                    debug!("video processor requested an output type change");
                    if let Err(err) = self.renegotiate_output_type() {
                        break Err(err);
                    }
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    break Err(EncodeError::MediaFoundation {
                        context: "VideoProcessorMFT::ProcessOutput (no output for the submitted frame)",
                        hr: err.code().0,
                    });
                }
                Err(err) => {
                    break Err(gpu::mf_error(
                        "IMFTransform::ProcessOutput(video processor)",
                        &err,
                    ));
                }
            }
        };

        let produced = take_output_references(&mut output);
        result?;

        if self.output_provides_samples {
            let sample = produced.ok_or(EncodeError::MediaFoundation {
                context: "VideoProcessorMFT::ProcessOutput returned no sample",
                hr: E_POINTER.0,
            })?;
            self.copy_provided_surface(context, &sample, destination)?;
        }
        Ok(())
    }

    /// 把 MFT 自行分配的输出纹理拷到调用方提供的目标纹理。
    fn copy_provided_surface(
        &self,
        context: &ID3D11DeviceContext,
        sample: &IMFSample,
        destination: &ID3D11Texture2D,
    ) -> Result<(), EncodeError> {
        // SAFETY: sample 有至少一个 buffer；单流 MFT 的输出是连续缓冲区。
        let buffer = unsafe { sample.GetBufferByIndex(0) }
            .map_err(|err| gpu::mf_error("IMFSample::GetBufferByIndex", &err))?;
        let dxgi: IMFDXGIBuffer = buffer
            .cast()
            .map_err(|err| gpu::mf_error("IMFMediaBuffer -> IMFDXGIBuffer", &err))?;
        let mut raw = std::ptr::null_mut();
        // SAFETY: GetResource 返回一个新的、由我们持有的 ID3D11Texture2D 引用。
        unsafe { dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw) }
            .map_err(|err| gpu::mf_error("IMFDXGIBuffer::GetResource", &err))?;
        if raw.is_null() {
            return Err(EncodeError::MediaFoundation {
                context: "IMFDXGIBuffer::GetResource returned null",
                hr: E_POINTER.0,
            });
        }
        // SAFETY: raw 来自 GetResource，引用所有权已转移给我们。
        let provided = unsafe { ID3D11Texture2D::from_raw(raw) };
        let desc = gpu::texture_desc(&provided);
        if desc.Width != self.geometry.dst_width || desc.Height != self.geometry.dst_height {
            return Err(EncodeError::UnexpectedTextureSize {
                what: "mft-provided output",
                width: self.geometry.dst_width,
                height: self.geometry.dst_height,
                actual_width: desc.Width,
                actual_height: desc.Height,
            });
        }
        // SAFETY: 两张纹理都是同尺寸、同格式（由调用方校验），context 是活接口并串行使用。
        unsafe { context.CopyResource(destination, &provided) };
        Ok(())
    }

    /// `MF_E_TRANSFORM_STREAM_CHANGE` 之后重新选一个同格式、同尺寸的输出类型。
    fn renegotiate_output_type(&mut self) -> Result<(), EncodeError> {
        let expected_size =
            (u64::from(self.geometry.dst_width) << 32) | u64::from(self.geometry.dst_height);
        let mut index = 0u32;
        loop {
            // SAFETY: index 从 0 递增，GetOutputAvailableType 返回新引用直到 MF_E_NO_MORE_TYPES。
            let available = match unsafe { self.transform.GetOutputAvailableType(0, index) } {
                Ok(available) => available,
                Err(err) => {
                    return Err(EncodeError::MediaTypeRejected {
                        stage: "video processor output renegotiation (no matching type left)",
                        hr: err.code().0,
                    });
                }
            };
            // SAFETY: 两个 getter 都只读已存在于媒体类型上的属性。
            let subtype = unsafe { available.GetGUID(&MF_MT_SUBTYPE) }.unwrap_or_default();
            let frame_size = unsafe { available.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or_default();
            if subtype == self.output_subtype && frame_size == expected_size {
                // SAFETY: available 是 MFT 自己给出的输出类型，SetOutputType 应当接受它。
                match unsafe { self.transform.SetOutputType(0, &available, 0) } {
                    Ok(()) => {
                        debug!("video processor output type renegotiated");
                        return Ok(());
                    }
                    Err(err) => debug!(
                        hr = %format!("{:#x}", err.code().0),
                        index, "renegotiated candidate was rejected"
                    ),
                }
            }
            index += 1;
        }
    }
}

impl Drop for VideoProcessor {
    fn drop(&mut self) {
        // SAFETY: 关闭流只是 best-effort 清理，失败也不影响 COM 引用的释放。
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }
}

/// 先输出后输入（brief 规定的顺序）；失败时回退到先输入后输出。
///
/// 不同厂商的 VP MFT 对协商顺序的宽容度不同。brief 记录了「先输出后输入」在本机可行；
/// 对反过来的顺序也做一次尝试并打 debug 日志，避免把顺序当成跨驱动的硬性保证。
fn negotiate_types(
    transform: &IMFTransform,
    input: &IMFMediaType,
    output: &IMFMediaType,
) -> Result<(), EncodeError> {
    let output_first: Result<(), EncodeError> = (|| {
        // SAFETY: 两个媒体类型都是活引用；流 ID 0 是单流 MFT 的唯一流。
        unsafe {
            transform.SetOutputType(0, output, 0).map_err(|err| {
                EncodeError::MediaTypeRejected {
                    stage: "video processor output",
                    hr: err.code().0,
                }
            })?;
            transform
                .SetInputType(0, input, 0)
                .map_err(|err| EncodeError::MediaTypeRejected {
                    stage: "video processor input (argb32)",
                    hr: err.code().0,
                })?;
        }
        Ok(())
    })();
    match output_first {
        Ok(()) => return Ok(()),
        Err(err) => debug!(error = %err, "output-first negotiation failed; trying input-first"),
    }
    // 清掉可能已经生效的一半类型，避免 MFT 停在半配置状态。
    // SAFETY: 传 None 是 MF 规定的「清除当前类型」用法。
    unsafe {
        let _ = transform.SetOutputType(0, None::<&IMFMediaType>, 0);
        let _ = transform.SetInputType(0, None::<&IMFMediaType>, 0);
        transform
            .SetInputType(0, input, 0)
            .map_err(|err| EncodeError::MediaTypeRejected {
                stage: "video processor input (argb32)",
                hr: err.code().0,
            })?;
        transform
            .SetOutputType(0, output, 0)
            .map_err(|err| EncodeError::MediaTypeRejected {
                stage: "video processor output",
                hr: err.code().0,
            })?;
    }
    Ok(())
}

/// 取走 `MFT_OUTPUT_DATA_BUFFER` 里 MFT 可能写入的引用，避免 COM 引用泄漏。
fn take_output_references(output: &mut MFT_OUTPUT_DATA_BUFFER) -> Option<IMFSample> {
    // SAFETY: 两个字段都是 ManuallyDrop，取出后所有权回到我们手里，之后不会再被使用。
    let sample = unsafe { ManuallyDrop::take(&mut output.pSample) };
    let events = unsafe { ManuallyDrop::take(&mut output.pEvents) };
    drop(events);
    sample
}

pub(crate) fn validate_format(
    texture: &ID3D11Texture2D,
    expected_format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    what: &'static str,
    expected_width: u32,
    expected_height: u32,
) -> Result<(), EncodeError> {
    let desc = gpu::texture_desc(texture);
    if desc.Width != expected_width || desc.Height != expected_height {
        return Err(EncodeError::UnexpectedTextureSize {
            what,
            width: expected_width,
            height: expected_height,
            actual_width: desc.Width,
            actual_height: desc.Height,
        });
    }
    if desc.Format != expected_format {
        return Err(EncodeError::UnexpectedFormat {
            what,
            expected: expected_format,
            actual: desc.Format,
        });
    }
    Ok(())
}

/// 创建一张 NV12 渲染目标纹理，作为转换器的输出、编码器的输入。
///
/// 绑定标志只用 `D3D11_BIND_RENDER_TARGET`：D3D11 视频处理器要求输出纹理是渲染目标；
/// `D3D11_USAGE_DEFAULT` 让数据留在显存里，任何 CPU 访问都必须显式走 staging（本 crate 不做）。
pub fn create_nv12_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, EncodeError> {
    let desc = nv12_texture_desc(width, height);
    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: desc 是完整初始化的描述符，texture 是合法 out-parameter；API 只读描述符。
    unsafe { device.CreateTexture2D(&raw const desc, None, Some(&mut texture)) }.map_err(
        |err| EncodeError::Win32 {
            context: "ID3D11Device::CreateTexture2D(NV12)",
            hr: err.code().0,
        },
    )?;
    texture.ok_or(EncodeError::Win32 {
        context: "ID3D11Device::CreateTexture2D(NV12) returned null",
        hr: E_POINTER.0,
    })
}

/// NV12 输出纹理的描述符（单独抽出来便于纯逻辑测试）。
pub(crate) fn nv12_texture_desc(width: u32, height: u32) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        // 单平面、非多重采样：D3D11 视频纹理不允许 MSAA。
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: NV12_BIND_FLAGS,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::nv12_texture_desc;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_VIDEO_ENCODER, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

    #[test]
    fn nv12_output_is_a_single_mip_non_msaa_render_target() {
        let desc = nv12_texture_desc(1920, 1200);
        assert_eq!(desc.Width, 1920);
        assert_eq!(desc.Height, 1200);
        assert_eq!(desc.Format, DXGI_FORMAT_NV12);
        assert_eq!(desc.MipLevels, 1);
        assert_eq!(desc.ArraySize, 1);
        assert_eq!(desc.SampleDesc.Count, 1);
        assert_eq!(desc.Usage, D3D11_USAGE_DEFAULT);
        assert_eq!(
            desc.BindFlags,
            (D3D11_BIND_RENDER_TARGET | D3D11_BIND_VIDEO_ENCODER).0 as u32
        );
        assert_eq!(desc.CPUAccessFlags, 0, "must never be CPU-mapped");
        assert_eq!(desc.MiscFlags, 0);
    }
}
