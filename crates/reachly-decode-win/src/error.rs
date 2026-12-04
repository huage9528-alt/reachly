//! 解码 crate 的错误类型。
//!
//! 与 `reachly-encode-win` / `reachly-capture-win` 的分类保持一致：Win32/D3D11 调用与
//! Media Foundation 调用分开报错，日志里一眼能看出是哪一层失败。所有变体都保留
//! `HRESULT`，因为 MF 的失败原因（例如 `MF_E_INVALIDMEDIATYPE`、
//! `MF_E_TRANSFORM_ASYNC_LOCKED`）只能从码值区分。

/// `reachly-decode-win` 的错误。
#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    /// Win32 / D3D11 调用失败（纹理创建、拷贝等）。
    #[error("win32 call failed: {context} (hr={hr:#x})")]
    Win32 { context: &'static str, hr: i32 },

    /// Media Foundation 调用失败（MFT 枚举、消息、ProcessOutput 等）。
    #[error("media foundation call failed: {context} (hr={hr:#x})")]
    MediaFoundation { context: &'static str, hr: i32 },

    /// 解码 MFT 拒绝了媒体类型；`stage` 指明是输入、输出还是重协商。
    #[error("mft rejected the {stage} media type (hr={hr:#x})")]
    MediaTypeRejected { stage: &'static str, hr: i32 },

    /// 机器上既没有硬件解码 MFT，也没有可用的软件解码 MFT。
    ///
    /// 这是如实上报：上层据此决定是否提示「本机无法解码」。
    #[error(
        "no h.264 decoder mft is available (hardware={hardware_available}, software={software_available})"
    )]
    NoDecoder {
        hardware_available: bool,
        software_available: bool,
    },

    /// access unit 是空的，没有可解码的内容。
    #[error("the access unit is empty")]
    EmptyAccessUnit,

    /// access unit 里没有 Annex-B 起始码：不是本解码器接受的码流格式。
    #[error("the access unit contains no annex-b start code")]
    NoNalUnits,

    /// MFT 的输入/输出缓冲不够大（内部会扩容重试，只有异常时才冒泡到这里）。
    #[error("decoder buffer is too small (needed={needed}, capacity={capacity})")]
    BufferTooSmall { needed: u32, capacity: u32 },

    /// 解码器在收到一个 access unit 后产出的帧数超过了管线能缓存的深度。
    ///
    /// 正常 H.264（无 B 帧、低延迟）是一进一出；超过上限说明码流或解码器异常。
    #[error("the decoder produced more reordered frames than the pipeline can hold")]
    TooManyPendingFrames,

    /// MFT 进入了意料之外的状态（例如 ProcessOutput 循环不收敛）。
    #[error("unexpected decoder state: {0}")]
    InvalidState(&'static str),
}
