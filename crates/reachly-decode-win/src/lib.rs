//! Reachly 解码 crate：Media Foundation H.264 解码到 D3D11 NV12 纹理。
//!
//! # 画面路径
//!
//! 输入是传输层（`reachly-transport` 的 `VideoReceiver`）交出的一整个 H.264 Annex-B
//! access unit；输出是 NV12 的 D3D11 纹理，供 D3D11 shader 直接采样、绘制到 swapchain。
//! 硬解路径全程不离开显存；唯一允许的 CPU 参与是**软解**本身（解码器只能在 CPU 上跑）
//! 以及把它的 NV12 输出上传成纹理。这条降级路径必须由 [`DecodedFrame::backend`] 标成
//! [`DecoderBackend::Software`]，让 UI 能提示「已降级」（AGENTS.md 红线 1）。
//!
//! # 线程与 COM
//!
//! [`H264Decoder`] 不是线程安全的封装，也**不是 `Send`**：Media Foundation 的 MFT 与
//! D3D11 纹理/立即上下文都有线程亲和性。调用方必须在同一个线程上创建、解码、释放它，
//! 并在该线程上先初始化 COM（MTA，例如 `windows::core::init_mta()`）。这与 spec
//! 的控端线程模型一致：解码与渲染在同一个拥有窗口和 D3D11 立即上下文的线程上执行。
//!
//! Media Foundation 平台在第一次使用本 crate 时通过 `MFStartup` 启动，进程内只启动一次。

pub mod annexb;
pub mod error;
pub mod mft;
mod texture;

pub use error::DecodeError;
pub use mft::{DecodedFrame, H264Decoder};

/// 解码后端。
///
/// 选择结果由 [`select_backend`] 根据能力表决定，并随每一帧 [`DecodedFrame::backend`]
/// 上报：上层（控端 UI/统计）据此显示「硬件解码」或「已降级到软件解码」。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecoderBackend {
    /// D3D11-aware 的硬件解码 MFT，输出直接是显存里的 NV12 surface。
    Hardware,
    /// 软件解码 MFT，输出在系统内存，由本 crate 上传成纹理（降级路径）。
    Software,
}

impl DecoderBackend {
    /// 稳定的字符串形式，供日志与 UI 使用。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hardware => "hardware",
            Self::Software => "software",
        }
    }
}

/// 解码器能力表。
///
/// 由 [`H264Decoder::capabilities`] 在生产环境填好（见 `mft.rs` 的枚举），测试里可以
/// 直接构造：选择逻辑与 COM 调用分离，才能在没有 GPU 的机器上钉死「优先硬解、必要时
/// 降级」的决策。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DecoderCapabilities {
    /// 机器上是否存在硬件（`MFT_ENUM_FLAG_HARDWARE`）H.264 解码 MFT。
    pub hardware_available: bool,
    /// 机器上是否存在非硬件的 H.264 解码 MFT（典型是 Windows 自带的
    /// Microsoft H.264 Decoder MFT）。
    pub software_available: bool,
}

/// 解码器配置。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecoderConfig {
    /// 是否优先使用硬件解码。`false` 表示优先软解（例如硬解在本机有花屏 bug 时）。
    ///
    /// 「优先」不是「只允许」：首选后端不存在时仍会退到另一个，并通过
    /// [`DecodedFrame::backend`] 如实上报，绝不会静默改变路径。
    pub prefer_hardware: bool,
}

impl Default for DecoderConfig {
    fn default() -> Self {
        Self {
            prefer_hardware: true,
        }
    }
}

/// 根据能力表与配置选择解码后端（纯逻辑，不触碰 COM）。
///
/// 规则：先按 `prefer_hardware` 排序候选，取第一个存在的；两个都不存在才返回
/// [`DecodeError::NoDecoder`]。
pub fn select_backend(
    capabilities: DecoderCapabilities,
    config: DecoderConfig,
) -> Result<DecoderBackend, DecodeError> {
    let preference = if config.prefer_hardware {
        [DecoderBackend::Hardware, DecoderBackend::Software]
    } else {
        [DecoderBackend::Software, DecoderBackend::Hardware]
    };
    for backend in preference {
        let available = match backend {
            DecoderBackend::Hardware => capabilities.hardware_available,
            DecoderBackend::Software => capabilities.software_available,
        };
        if available {
            return Ok(backend);
        }
    }
    Err(DecodeError::NoDecoder {
        hardware_available: capabilities.hardware_available,
        software_available: capabilities.software_available,
    })
}

/// 这一帧实际上报的后端。
///
/// `output_on_gpu == false` 表示解码输出在系统内存里、由本 crate 上传成纹理：即使解码
/// MFT 是硬件枚举来的，这一帧也一定经历了 GPU→CPU→GPU，必须标成降级路径。
pub fn reported_backend(configured: DecoderBackend, output_on_gpu: bool) -> DecoderBackend {
    if output_on_gpu {
        configured
    } else {
        DecoderBackend::Software
    }
}
