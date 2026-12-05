//! Reachly 编码 crate：GPU 色彩转换（BGRA → NV12）与 Media Foundation H.264 编码。
//!
//! 画面路径全程在 GPU 上：调用方传入的 D3D11 纹理经 [`ColorConverter`]
//! （`VideoProcessorMFT`，负责缩放与色彩转换）变成 NV12 纹理；NV12 纹理随后交给 H.264
//! 编码器 MFT，只有最终的 Annex-B 码流会被拷回 CPU（落盘/传输需要）。
//!
//! # 线程与 COM
//!
//! `Encoder` / `ColorConverter` 不是线程安全的包装，也不应该跨线程并发使用：
//! MFT 与 D3D11 立即上下文都有线程亲和性。调用方（编码线程）必须先初始化 COM（MTA），
//! 并保证同一块 D3D11 设备上的纹理在流水线里串行使用。
//!
//! Media Foundation 平台由本 crate 在首次使用时通过 `MFStartup` 启动，进程内只启动一次。
//!
//! [`signature`] 是 spec §5 的静态画面检测：把帧缩到 16×16 后只读回 1 KiB 做哈希。它是**控制
//! 路径**回读（每帧最多一次、由调用方限频），不参与上面的画面路径。

pub mod annexb;
pub mod convert;
pub mod error;
pub mod gpu;
pub mod mft;
pub mod signature;

pub use convert::{ColorConverter, create_nv12_texture};
pub use error::EncodeError;
pub use gpu::{DeviceManager, ensure_media_foundation};
pub use mft::{
    EncodedSample, Encoder, EncoderBackend, EncoderCapabilities, EncoderCatalog, EncoderConfig,
    EncoderInfo, ProcessOutputStats, enumerate_h264_encoders, timestamp_for_frame,
};
pub use signature::{
    FrameSignatureReader, SIGNATURE_BYTES, SIGNATURE_HEIGHT, SIGNATURE_WIDTH, frame_signature,
};
