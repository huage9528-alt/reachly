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
