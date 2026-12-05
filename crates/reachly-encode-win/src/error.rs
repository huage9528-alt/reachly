//! 编码 crate 的错误类型。
//!
//! 与 `reachly-capture-win` 的分类保持一致：Win32/D3D11 调用与 Media Foundation 调用分开报，
//! 日志里能一眼看出是哪一层失败。所有变体都保留 `HRESULT`，因为 MF 的失败原因（例如
//! `MF_E_INVALIDMEDIATYPE`、`MF_E_TRANSFORM_ASYNC_LOCKED`）只能从码值区分。

use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;

/// `reachly-encode-win` 的错误。
#[derive(Debug, thiserror::Error)]
pub enum EncodeError {
    /// Win32 / D3D11 调用失败。
    #[error("win32 call failed: {context} (hr={hr:#x})")]
    Win32 { context: &'static str, hr: i32 },

    /// Media Foundation 调用失败。
    #[error("media foundation call failed: {context} (hr={hr:#x})")]
    MediaFoundation { context: &'static str, hr: i32 },

    /// MFT 拒绝了媒体类型；`stage` 指明是输入、输出还是重协商。
    #[error("mft rejected the {stage} media type (hr={hr:#x})")]
    MediaTypeRejected { stage: &'static str, hr: i32 },

    /// 配置不合法（宽高、帧率、码率、GOP 等为 0）。
    #[error("invalid encoder config: {0}")]
    InvalidConfig(&'static str),

    /// 拿到的纹理尺寸与配置不一致。
    #[error(
        "unexpected {what} texture size {actual_width}x{actual_height} (expected {width}x{height})"
    )]
    UnexpectedTextureSize {
        what: &'static str,
        width: u32,
        height: u32,
        actual_width: u32,
        actual_height: u32,
    },

    /// 拿到的纹理格式与配置不一致。
    #[error("unexpected {what} texture format {actual:?} (expected {expected:?})")]
    UnexpectedFormat {
        what: &'static str,
        expected: DXGI_FORMAT,
        actual: DXGI_FORMAT,
    },

    /// 找不到能把 BGRA 转到 NV12 的 D3D11-aware `VideoProcessorMFT`。
    ///
    /// 只走 GPU 路径：硬转不可用时返回这个错误，而不是偷偷回退到 CPU（见 AGENTS.md 红线 1）。
    #[error("no direct3d11-aware video processor mft is available for bgra->nv12")]
    NoGpuConverter,

    /// 找不到 D3D11-aware 的 H.264 编码器 MFT。
    ///
    /// 软件编码器（如 Microsoft H264 Video Encoder MFT）只接受系统内存 NV12，驱使它需要每帧
    /// GPU→CPU 回读，属于架构红线；这里如实报错，由上层决定并上报降级，而不是静默回读。
    #[error(
        "no direct3d11-aware h.264 encoder mft is available (software mfts found: {software_found}); \
         a software encoder would require a per-frame gpu->cpu readback"
    )]
    NoGpuEncoder { software_found: bool },

    /// MFT 的输出缓冲不够大。内部会按 `needed` 扩容重试，只有异常时才会冒泡到这里。
    #[error("mft output buffer is too small (needed={needed}, capacity={capacity})")]
    OutputTooSmall { needed: u32, capacity: u32 },

    /// 编码器给不出与输入帧对应的时间戳（时间戳是上层做延迟统计的依据，不能瞎编）。
    #[error("encoder produced a sample without a timestamp")]
    MissingTimestamp,

    /// MFT 进入了意料之外的状态（例如 ProcessOutput 循环不收敛）。
    #[error("unexpected mft state: {0}")]
    InvalidState(&'static str),

    /// 编码器 MFT 不支持按需强制关键帧（没有 `ICodecAPI`，或拒绝
    /// [`CODECAPI_AVEncVideoForceKeyFrame`](windows::Win32::Media::MediaFoundation::CODECAPI_AVEncVideoForceKeyFrame)）。
    ///
    /// 这是一个**类型化**的能力缺失，不是瞬态失败：调用方可以据此选择重建编码器（新编码器
    /// 以 IDR 开头）或放弃本帧请求，而不是每帧重试同一个不支持的设置。
    #[error("the encoder mft cannot force a keyframe ({context}; hr={hr:#x})")]
    ForceKeyframeUnsupported { context: &'static str, hr: i32 },
}
