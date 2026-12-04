#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("{0} is not implemented yet")]
    NotImplemented(&'static str),

    #[error("win32 call failed: {context} (hr={hr:#x})")]
    Win32 { context: &'static str, hr: i32 },

    /// A WinRT API returned a failing `HRESULT`.
    ///
    /// Kept separate from [`CaptureError::Win32`] so logs and tests can tell Win32 calls
    /// (`D3D11CreateDevice`, `GetMonitorInfoW`) from WinRT ones (`CreateForMonitor`,
    /// `CreateFreeThreaded`, `StartCapture`).
    #[error("winrt call failed: {context} (hr={hr:#x})")]
    Winrt { context: &'static str, hr: i32 },

    #[error("no displays found")]
    NoDisplays,

    #[error("capture item closed")]
    ItemClosed,

    #[error("capture thread is no longer running; the capture pipeline cannot be rebuilt")]
    CaptureThreadGone,

    #[error("d3d11 device creation failed on adapter {adapter}")]
    DeviceCreation { adapter: String },

    #[error("capture thread failed to start: {0}")]
    ThreadStart(#[from] std::io::Error),
}
