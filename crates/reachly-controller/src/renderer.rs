//! D3D11 NV12 renderer for the controller window.
//!
//! # What this module does
//!
//! It owns the D3D11 device, the flip-model swapchain and the small shader pipeline that turns an
//! NV12 texture (the decoder's output) into an RGB frame on the window, preserving the video
//! aspect ratio with black bars ([`AspectFit`]).
//!
//! # Sizes: visible vs coded
//!
//! H.264 decoders allocate NV12 textures 16-aligned (`1920x1080` video lives in a `1920x1088`
//! texture) and report the visible aperture separately ([`crate`-external `DecodedFrame`] carries
//! both). The renderer therefore:
//!
//! - normalizes the shader's UVs against the **coded** texture size read with `GetDesc`
//!   ([`nv12_uv_scale`]), so the alignment padding row is never sampled;
//! - fits the **visible** size into the client area ([`AspectFit::compute`]).
//!
//! [`RenderTarget::present_nv12`] assumes visible == coded; consumers that know the visible
//! aperture (the decoder pipeline) must call [`RenderTarget::present_nv12_visible`].
//!
//! # Thread model
//!
//! [`RenderTarget`] is **not `Send`**: the D3D11 immediate context and the swapchain are
//! thread-affine, and the controller decodes and renders on the single thread that owns the
//! window (plan ruling R2). Create it, resize it, present with it, and drop it on the same
//! thread. There is no hidden render thread; window messages are drained by
//! [`crate::window::Window::pump`] between frames.
//!
//! # Device flags
//!
//! The device is created with `D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT`
//! so that the H.264 decoder MFT can bind an `IMFDXGIDeviceManager` to this same device
//! ([`RenderTarget::device`]). `D3D11_CREATE_DEVICE_DEBUG` is added only when
//! `REACHLY_D3D11_DEBUG` is set, and creation falls back to a non-debug device if the debug
//! layer is not installed. Hardware is preferred and WARP is the fallback; the chosen adapter is
//! reported through [`RenderTarget::adapter`].

use std::ffi::c_void;
use std::marker::PhantomData;

use tracing::{debug, info, warn};
use windows::Win32::Foundation::{CloseHandle, E_POINTER, HANDLE, HMODULE, HWND, WAIT_TIMEOUT};
use windows::Win32::Graphics::Direct3D::Fxc::{
    D3DCOMPILE_DEBUG, D3DCOMPILE_ENABLE_STRICTNESS, D3DCOMPILE_SKIP_OPTIMIZATION,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
    D3D_SHADER_MACRO, D3D_SRV_DIMENSION_TEXTURE2D, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC,
    D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_DEBUG, D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SAMPLER_DESC,
    D3D11_SDK_VERSION, D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0,
    D3D11_TEX2D_SRV, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11_VIEWPORT, D3D11CreateDevice, ID3D11Buffer, ID3D11Device,
    ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView, ID3D11SamplerState,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R8_UNORM,
    DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT,
    DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter, IDXGIDevice, IDXGIFactory2, IDXGIOutput,
    IDXGISwapChain1, IDXGISwapChain2,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
use windows::core::{BOOL, HRESULT, Interface, PCSTR, w};

/// The swapchain flags for a waitable (`true`) or plain vsynced (`false`) swapchain.
///
/// The same value must be passed to `CreateSwapChainForHwnd` and to every `ResizeBuffers`: DXGI
/// rejects a resize that drops `FRAME_LATENCY_WAITABLE_OBJECT` with `E_INVALIDARG`.
const fn swapchain_flags(waitable: bool) -> DXGI_SWAP_CHAIN_FLAG {
    if waitable {
        DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT
    } else {
        DXGI_SWAP_CHAIN_FLAG(0)
    }
}

/// Swapchain buffer count. Two buffers is the minimum for `DXGI_SWAP_EFFECT_FLIP_DISCARD` and is
/// enough for vsynced presentation; a third buffer only adds latency.
const SWAPCHAIN_BUFFERS: u32 = 2;

/// Upper bound on the wait for the previous frame to be displayed before presenting the next one.
///
/// The wait normally returns immediately (decode happened while the previous frame was shown);
/// the bound exists so a driver that never signals cannot hang the session loop.
const FRAME_LATENCY_WAIT_MS: u32 = 100;

/// Feature levels the renderer asks for, best first.
const FEATURE_LEVELS: [D3D_FEATURE_LEVEL; 2] = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];

/// Environment variable that turns on the D3D11 debug layer for diagnostics.
const DEBUG_ENV: &str = "REACHLY_D3D11_DEBUG";

/// How many decoded frames the NV12 shader-resource-view cache remembers.
///
/// The decoder hands out textures from a ring of 3 (`FRAME_TEXTURE_RING`); four entries cover the
/// ring plus one stream change without ever re-creating views on a steady-state frame.
const MAX_FRAME_VIEWS: usize = 4;

/// The NV12 ->RGB shader pair, compiled at startup with `D3DCompile` (plan ruling R4).
///
/// The vertex shader draws a full-screen triangle from `SV_VertexID` (no vertex/index buffers),
/// then maps it to the fitted viewport. UVs are scaled by `uv_scale = visible / coded` so the
/// 16-aligned padding row/column of the decoder texture is never sampled; the same normalized
/// UVs work for the half-resolution chroma plane. The pixel shader converts BT.709 **limited
/// range** (`Y 16..235`, `U/V 16..240`) to RGB, which is what the Media Foundation video
/// processor writes for HD H.264.
///
/// `Texture2D<float>` (R8_UNORM, plane 0) and `Texture2D<float2>` (R8G8_UNORM, plane 1) are the
/// two SRVs created from one NV12 texture by [`create_nv12_views`].
pub const NV12_SHADER_HLSL: &str = r#"
cbuffer FrameConstants : register(b0)
{
    float2 uv_scale;
    float2 padding;
};

Texture2D<float> luma_texture : register(t0);
Texture2D<float2> chroma_texture : register(t1);
SamplerState linear_sampler : register(s0);

struct VsOutput
{
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
};

VsOutput vs_main(uint vertex_id : SV_VertexID)
{
    float2 corner = float2(float((vertex_id << 1) & 2), float(vertex_id & 2));
    VsOutput output;
    output.position = float4(corner.x * 2.0 - 1.0, 1.0 - corner.y * 2.0, 0.0, 1.0);
    output.uv = corner * uv_scale;
    return output;
}

float4 ps_main(VsOutput input) : SV_Target
{
    float luma = (luma_texture.Sample(linear_sampler, input.uv).r - 16.0 / 255.0) * (255.0 / 219.0);
    float2 chroma = (chroma_texture.Sample(linear_sampler, input.uv).rg - 128.0 / 255.0) * (255.0 / 224.0);
    float3 rgb;
    rgb.r = luma + 1.5748 * chroma.y;
    rgb.g = luma - 0.1873 * chroma.x - 0.4681 * chroma.y;
    rgb.b = luma + 1.8556 * chroma.x;
    return float4(saturate(rgb), 1.0);
}
"#;

/// The video rectangle fitted into the client area, in client pixels, with black bars outside.
///
/// `x`/`y` are the top-left corner of the drawn area; `width`/`height` its size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AspectFit {
    /// Left edge in client pixels.
    pub x: u32,
    /// Top edge in client pixels.
    pub y: u32,
    /// Drawn width in client pixels (never zero for non-zero inputs).
    pub width: u32,
    /// Drawn height in client pixels (never zero for non-zero inputs).
    pub height: u32,
}

/// The task brief names the fitted rectangle `Rect`.
pub type Rect = AspectFit;

impl AspectFit {
    /// Fit `video` (visible pixels) into `client` (client pixels), preserving the aspect ratio
    /// and centering the result.
    ///
    /// The comparison is done in 64-bit integers so a 4K-width product cannot overflow. A zero
    /// on either side yields an empty rect (`width == height == 0`): there is nothing to draw,
    /// and callers treat it as "skip this frame". Non-zero inputs always yield at least one pixel
    /// in each axis, because D3D11 cannot draw a zero-sized viewport.
    pub fn compute(video: (u32, u32), client: (u32, u32)) -> Rect {
        if video.0 == 0 || video.1 == 0 || client.0 == 0 || client.1 == 0 {
            return Rect::default();
        }
        // `video.0 * client.1` vs `client.0 * video.1` compares the two aspect ratios without
        // touching floating point.
        let video_ratio = u64::from(video.0) * u64::from(client.1);
        let client_ratio = u64::from(client.0) * u64::from(video.1);
        let (width, height) = if video_ratio > client_ratio {
            (
                client.0,
                fitted_dimension(
                    u64::from(client.0) * u64::from(video.1),
                    u64::from(video.0),
                    client.1,
                ),
            )
        } else {
            (
                fitted_dimension(
                    u64::from(client.1) * u64::from(video.0),
                    u64::from(video.1),
                    client.0,
                ),
                client.1,
            )
        };
        Rect {
            x: (client.0 - width) / 2,
            y: (client.1 - height) / 2,
            width,
            height,
        }
    }

    /// Whether the rect is empty (nothing to draw).
    pub fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// Round `numerator / denominator` to the nearest integer and clamp it to `[1, limit]`.
fn fitted_dimension(numerator: u64, denominator: u64, limit: u32) -> u32 {
    let rounded = (numerator + denominator / 2) / denominator;
    u32::try_from(rounded.clamp(1, u64::from(limit))).unwrap_or(limit)
}

/// Fraction of the coded NV12 texture that carries visible pixels: `(visible / coded)` per axis.
///
/// The shader multiplies the full-texture UV by this value, so a `1920x1080` frame in a
/// `1920x1088` texture samples `v = 0..1080/1088` and never touches the bottom padding row. The
/// chroma plane is half resolution in both axes, so the same normalized fraction selects the
/// matching chroma region. Values are clamped to `1.0`; a zero coded size yields `[0.0, 0.0]`.
pub fn nv12_uv_scale(visible: (u32, u32), coded: (u32, u32)) -> [f32; 2] {
    if coded.0 == 0 || coded.1 == 0 {
        return [0.0, 0.0];
    }
    [
        visible.0.min(coded.0) as f32 / coded.0 as f32,
        visible.1.min(coded.1) as f32 / coded.1 as f32,
    ]
}

/// The D3D11 adapter the renderer ended up on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterInfo {
    /// DXGI adapter description (`<unknown>` if the query failed).
    pub name: String,
    /// `true` when the renderer fell back to the WARP software rasterizer.
    pub software: bool,
}

/// One diagnostic readback of a decoded NV12 frame's luma plane.
///
/// This is a **one-shot diagnostic**, not part of the frame path: it copies one texture to a
/// CPU-readable staging texture and scans it. It exists to prove the picture is not a uniform
/// black/blank image; AGENTS.md red line 1 still forbids per-frame readback.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LumaStats {
    /// Darkest luma sample.
    pub min: u8,
    /// Brightest luma sample.
    pub max: u8,
    /// Mean luma (0–255).
    pub mean: f64,
    /// Population variance of the luma samples.
    pub variance: f64,
    /// Number of samples scanned.
    pub pixels: u64,
}

impl LumaStats {
    /// Whether the plane is effectively uniform (a flat colour, likely a blank/black frame).
    ///
    /// A real desktop has a variance of hundreds or more; a uniform frame is ~0. The threshold is
    /// deliberately generous because solid-colour application windows are legitimate.
    pub fn is_uniform(&self) -> bool {
        self.variance < 1.0
    }
}

/// Everything a caller can fail to do with the renderer.
#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    /// `D3D11CreateDevice` failed for every driver type tried.
    #[error("d3d11 device creation failed on the {driver} driver (hr={hr:#x})")]
    DeviceCreation {
        /// `"hardware"` or `"warp"`.
        driver: &'static str,
        /// Failing `HRESULT`.
        hr: i32,
    },

    /// A D3D11 call failed.
    #[error("d3d11 call failed: {context} (hr={hr:#x})")]
    D3d11 {
        /// What was being done.
        context: &'static str,
        /// Failing `HRESULT`.
        hr: i32,
    },

    /// A DXGI call failed.
    #[error("dxgi call failed: {context} (hr={hr:#x})")]
    Dxgi {
        /// What was being done.
        context: &'static str,
        /// Failing `HRESULT`.
        hr: i32,
    },

    /// The graphics device was removed or reset; the render target is unusable.
    #[error("the graphics device was lost (hr={hr:#x}); recreate the render target")]
    DeviceLost {
        /// `DXGI_ERROR_DEVICE_REMOVED` or `DXGI_ERROR_DEVICE_RESET`.
        hr: i32,
    },

    /// `d3dcompiler_47.dll` is missing or does not export `D3DCompile`.
    ///
    /// This is a readable startup error instead of a loader failure (plan ruling R4): the
    /// compiler is resolved with `LoadLibraryW`/`GetProcAddress` rather than linked statically.
    #[error("d3dcompiler_47.dll is unavailable: {detail}")]
    ShaderCompilerUnavailable {
        /// What went wrong and how to fix it.
        detail: String,
    },

    /// The HLSL failed to compile.
    #[error("shader compilation failed for {entry}: {detail}")]
    ShaderCompile {
        /// Shader entry point (`vs_main` / `ps_main`).
        entry: &'static str,
        /// Compiler message.
        detail: String,
    },

    /// The window handle is not usable (destroyed, or `GetClientRect` failed).
    #[error("the window is not usable: {context} (hr={hr:#x})")]
    Window {
        /// What was being done.
        context: &'static str,
        /// Failing `HRESULT`.
        hr: i32,
    },

    /// The texture handed to `present_nv12*` is not NV12.
    #[error("the frame texture format is not nv12 (dxgi format {format})")]
    UnsupportedFormat {
        /// `DXGI_FORMAT` value.
        format: i32,
    },

    /// The visible frame size does not fit the coded texture.
    #[error(
        "visible frame {visible_width}x{visible_height} does not fit the {coded_width}x{coded_height} nv12 texture"
    )]
    InvalidFrameSize {
        /// Visible width.
        visible_width: u32,
        /// Visible height.
        visible_height: u32,
        /// Coded texture width.
        coded_width: u32,
        /// Coded texture height.
        coded_height: u32,
    },

    /// The renderer is in a state that cannot draw (normally: minimized window).
    #[error("the render target is not drawable: {0}")]
    NotDrawable(&'static str),

    /// The frame texture cannot be sampled by the NV12 shader.
    ///
    /// The two plane views created for the NV12 shader require
    /// `D3D11_BIND_SHADER_RESOURCE` and `ArraySize == 1`. Without this check D3D11 would reject
    /// `CreateShaderResourceView` with an opaque `HRESULT`; the pipeline reports this as a fatal
    /// decoder surface error instead (Task 5 review finding).
    #[error(
        "the frame texture is not sampleable: bind_flags={bind_flags:#x}, array_size={array_size} \
         (needs D3D11_BIND_SHADER_RESOURCE and ArraySize 1)"
    )]
    NotSampleable {
        /// `D3D11_TEXTURE2D_DESC::BindFlags` of the offending texture.
        bind_flags: u32,
        /// `D3D11_TEXTURE2D_DESC::ArraySize` of the offending texture.
        array_size: u32,
    },
}

/// A D3D11 device, its immediate context, and the adapter it runs on.
struct Device {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    adapter: AdapterInfo,
    feature_level: u32,
}

impl Device {
    /// Create the device: hardware first, WARP as the fallback, optional debug layer.
    fn create() -> Result<Self, RenderError> {
        let debug_requested = std::env::var_os(DEBUG_ENV).is_some();
        let base = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        let mut last_error = None;
        for (driver, label, software) in [
            (D3D_DRIVER_TYPE_HARDWARE, "hardware", false),
            (D3D_DRIVER_TYPE_WARP, "warp", true),
        ] {
            if debug_requested {
                match create_device_on(driver, base | D3D11_CREATE_DEVICE_DEBUG) {
                    Ok((device, context, feature_level)) => {
                        return Ok(Self::with_adapter(
                            device,
                            context,
                            feature_level,
                            label,
                            software,
                        ));
                    }
                    Err(RenderError::DeviceCreation { hr, .. }) => {
                        // The debug layer is an optional Windows feature; a machine without it
                        // must still render. Retry the same driver without the flag.
                        warn!(
                            driver = label,
                            hr = %format!("{hr:#x}"),
                            "d3d11 device creation with the debug layer failed; retrying without it"
                        );
                    }
                    Err(err) => return Err(err),
                }
            }
            match create_device_on(driver, base) {
                Ok((device, context, feature_level)) => {
                    return Ok(Self::with_adapter(
                        device,
                        context,
                        feature_level,
                        label,
                        software,
                    ));
                }
                Err(err) => {
                    debug!(driver = label, error = %err, "d3d11 device creation failed");
                    last_error = Some(err);
                }
            }
        }
        Err(last_error.unwrap_or(RenderError::DeviceCreation {
            driver: "warp",
            hr: E_POINTER.0,
        }))
    }

    fn with_adapter(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        feature_level: D3D_FEATURE_LEVEL,
        driver: &'static str,
        software: bool,
    ) -> Self {
        let adapter = query_adapter(&device, software);
        debug!(
            driver,
            adapter = %adapter.name,
            software = adapter.software,
            feature_level = feature_level.0,
            "created the d3d11 device"
        );
        Self {
            device,
            context,
            adapter,
            feature_level: u32::try_from(feature_level.0).unwrap_or(0),
        }
    }
}

/// Create a device on one driver type. `adapter = None` means the driver's default adapter.
fn create_device_on(
    driver: D3D_DRIVER_TYPE,
    flags: D3D11_CREATE_DEVICE_FLAG,
) -> Result<(ID3D11Device, ID3D11DeviceContext, D3D_FEATURE_LEVEL), RenderError> {
    let driver_label = if driver == D3D_DRIVER_TYPE_WARP {
        "warp"
    } else {
        "hardware"
    };
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    let mut feature_level = D3D_FEATURE_LEVEL_11_0;
    // SAFETY: every out-parameter points at a live stack local; FEATURE_LEVELS outlives the
    // call; passing no adapter with HARDWARE/WARP selects the driver's default adapter.
    unsafe {
        D3D11CreateDevice(
            None::<&IDXGIAdapter>,
            driver,
            HMODULE::default(),
            flags,
            Some(&FEATURE_LEVELS),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut feature_level),
            Some(&mut context),
        )
    }
    .map_err(|err| RenderError::DeviceCreation {
        driver: driver_label,
        hr: err.code().0,
    })?;
    let device = device.ok_or(RenderError::DeviceCreation {
        driver: driver_label,
        hr: E_POINTER.0,
    })?;
    let context = context.ok_or(RenderError::DeviceCreation {
        driver: driver_label,
        hr: E_POINTER.0,
    })?;
    Ok((device, context, feature_level))
}

/// Query the DXGI adapter description. Best effort: diagnostics must not fail rendering.
fn query_adapter(device: &ID3D11Device, software: bool) -> AdapterInfo {
    let name = (|| -> Option<String> {
        let dxgi_device: IDXGIDevice = device.cast().ok()?;
        // SAFETY: both calls only write into out-parameters they own and return new references.
        let adapter = unsafe { dxgi_device.GetAdapter() }.ok()?;
        // SAFETY: GetDesc writes the descriptor into the provided out-parameter.
        let desc = unsafe { adapter.GetDesc() }.ok()?;
        let name = String::from_utf16_lossy(&desc.Description)
            .trim_end_matches('\0')
            .to_string();
        (!name.is_empty()).then_some(name)
    })()
    .unwrap_or_else(|| "<unknown adapter>".to_string());
    AdapterInfo { name, software }
}

/// One cached NV12 frame texture and its two plane views.
struct FrameView {
    /// D3D11 interface pointer; stable while the SRVs keep the texture alive.
    key: usize,
    /// Coded size the views were created for.
    coded: (u32, u32),
    /// R8_UNORM view of plane 0 (luma).
    luma: ID3D11ShaderResourceView,
    /// R8G8_UNORM view of plane 1 (chroma).
    chroma: ID3D11ShaderResourceView,
}

/// The window's D3D11 renderer: device, swapchain and NV12 shader pipeline.
///
/// Not `Send`/`Sync`; see the module docs. The caller owns the window and must keep it alive for
/// at least as long as this value (the swapchain holds the `HWND`).
pub struct RenderTarget {
    hwnd: HWND,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swapchain: IDXGISwapChain1,
    backbuffer: Option<ID3D11Texture2D>,
    render_target: Option<ID3D11RenderTargetView>,
    vertex_shader: ID3D11VertexShader,
    pixel_shader: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    constants: ID3D11Buffer,
    client: (u32, u32),
    views: Vec<FrameView>,
    frames_presented: u64,
    last_fit: AspectFit,
    /// Frame-latency waitable object; `None` when the driver lacks the waitable path.
    ///
    /// When present, `present_nv12_visible` waits on it (bounded) and calls `Present(0, 0)`
    /// instead of blocking in `Present(1, 0)` for a whole vblank.
    frame_latency: Option<HANDLE>,
    /// Flags the swapchain was created with; `ResizeBuffers` must receive the same value.
    swapchain_flags: DXGI_SWAP_CHAIN_FLAG,
    /// Bounded frame-latency waits that timed out (a driver that did not signal in time).
    present_timeouts: u64,
    adapter: AdapterInfo,
    feature_level: u32,
    // `*mut ()` is neither `Send` nor `Sync`, which documents and enforces the one-thread rule.
    _not_send: PhantomData<*mut ()>,
}

impl RenderTarget {
    /// Create the device, the flip-model swapchain and the NV12 shader pipeline for `hwnd`.
    ///
    /// Compiles the HLSL through `D3DCompile` at startup (R4); a missing `d3dcompiler_47.dll`
    /// or a shader compile error comes back as a typed [`RenderError`], never a panic.
    pub fn new(hwnd: HWND) -> Result<Self, RenderError> {
        let Device {
            device,
            context,
            adapter,
            feature_level,
        } = Device::create()?;
        let client = client_size(hwnd)?;
        // Try the low-latency waitable swapchain first; a driver that rejects the flag (or the
        // frame-latency cast) degrades to the vsynced path instead of failing the session.
        let (swapchain, swapchain_flags) = match create_swapchain(&device, hwnd, client, true) {
            Ok(swapchain) => (swapchain, swapchain_flags(true)),
            Err(error) => {
                info!(
                    %error,
                    "waitable swapchain unavailable; falling back to vsynced present"
                );
                (
                    create_swapchain(&device, hwnd, client, false)?,
                    swapchain_flags(false),
                )
            }
        };
        let frame_latency = if swapchain_flags.0 == 0 {
            None
        } else {
            frame_latency_handle(&swapchain)
        };
        if frame_latency.is_none() && swapchain_flags.0 != 0 {
            info!(
                "the swapchain was created waitable but the frame-latency object is unavailable; \
                 presenting with vsync"
            );
        }
        let (vertex_shader, pixel_shader) = create_shaders(&device)?;
        let sampler = create_sampler(&device)?;
        let constants = create_constant_buffer(&device)?;

        let mut target = Self {
            hwnd,
            device,
            context,
            swapchain,
            backbuffer: None,
            render_target: None,
            vertex_shader,
            pixel_shader,
            sampler,
            constants,
            client,
            views: Vec::new(),
            frames_presented: 0,
            last_fit: AspectFit::default(),
            frame_latency,
            swapchain_flags,
            present_timeouts: 0,
            adapter,
            feature_level,
            _not_send: PhantomData,
        };
        target.recreate_backbuffer()?;
        debug!(
            width = client.0,
            height = client.1,
            "created the d3d11 render target"
        );
        Ok(target)
    }

    /// Whether `Present` runs on the low-latency waitable path (`Present(0, 0)`).
    pub fn uses_waitable_swapchain(&self) -> bool {
        self.frame_latency.is_some()
    }

    /// The frame-latency waitable object, when the driver supports it.
    ///
    /// Kept exposed for diagnostics; the present path already waits on it internally.
    pub fn frame_latency_handle(&self) -> Option<HANDLE> {
        self.frame_latency
    }

    /// Bounded frame-latency waits that timed out (the driver did not signal within 100 ms).
    pub fn present_timeouts(&self) -> u64 {
        self.present_timeouts
    }

    /// The D3D11 device shared with the decoder (Task 6 binds an `IMFDXGIDeviceManager` to it).
    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    /// The immediate context. All use must stay on this thread.
    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    /// The adapter the device was created on (hardware, or WARP after a fallback).
    pub fn adapter(&self) -> &AdapterInfo {
        &self.adapter
    }

    /// The D3D feature level the device was created with.
    pub fn feature_level(&self) -> u32 {
        self.feature_level
    }

    /// The `HWND` this renderer draws into.
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Current client size the swapchain was sized for (0 in either axis when minimized).
    pub fn client_size(&self) -> (u32, u32) {
        self.client
    }

    /// Number of successfully presented frames.
    pub fn frames_presented(&self) -> u64 {
        self.frames_presented
    }

    /// The fitted video rect of the last presented frame.
    pub fn last_fit(&self) -> AspectFit {
        self.last_fit
    }

    /// Resize the swapchain to a new client size (call after `WM_SIZE`).
    ///
    /// A zero width or height means the window is minimized: the backbuffer is released and
    /// presentation becomes a no-op until the next non-zero resize.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), RenderError> {
        if (width, height) == self.client && self.render_target.is_some() {
            // WM_SIZE fires on focus/restore changes with an unchanged size; ResizeBuffers would
            // only add latency there.
            return Ok(());
        }
        self.client = (width, height);
        if width == 0 || height == 0 {
            self.release_backbuffer();
            debug!("render target paused while the window is minimized");
            return Ok(());
        }
        self.release_backbuffer();
        // SAFETY: `ResizeBuffers(0, ..)` keeps the existing buffer count; the backbuffer and its
        // view were released above, and the immediate context no longer has them bound. The
        // creation flags are reused verbatim: DXGI rejects a resize that drops the waitable flag
        // with E_INVALIDARG, and a swapchain created without it must not be resized with it.
        let flags = self.swapchain_flags;
        unsafe {
            self.swapchain
                .ResizeBuffers(0, width, height, DXGI_FORMAT_UNKNOWN, flags)
        }
        .map_err(|err| dxgi("IDXGISwapChain::ResizeBuffers", &err))?;
        self.recreate_backbuffer()?;
        debug!(width, height, "resized the swapchain");
        Ok(())
    }

    /// Present an NV12 texture whose visible area equals its coded size.
    ///
    /// Convenience wrapper around [`RenderTarget::present_nv12_visible`] for callers that do not
    /// know about 16-aligned decoder padding (probes, tests).
    pub fn present_nv12(&mut self, texture: &ID3D11Texture2D) -> Result<(), RenderError> {
        let desc = texture_desc(texture);
        self.present_nv12_visible(texture, (desc.Width, desc.Height))
    }

    /// Present an NV12 texture, showing only `visible` pixels of its `visible`/coded area.
    ///
    /// The decoder reports the visible aperture separately from the coded texture size
    /// (`1920x1080` in `1920x1088`); the UV scale is derived from both, and aspect fitting uses
    /// `visible`. On the waitable path it waits (bounded) for the previous frame to be shown and calls/// `Present(0, 0)`; on the fallback it uses `Present(1, 0)` and paces the caller's loop.
    ///
    /// A minimized window (zero client size) is a no-op, not an error.
    pub fn present_nv12_visible(
        &mut self,
        texture: &ID3D11Texture2D,
        visible: (u32, u32),
    ) -> Result<(), RenderError> {
        if self.client.0 == 0 || self.client.1 == 0 {
            return Ok(());
        }
        let render_target = self
            .render_target
            .as_ref()
            .ok_or(RenderError::NotDrawable("the swapchain has no backbuffer"))?
            .clone();
        let desc = texture_desc(texture);
        if desc.Format != DXGI_FORMAT_NV12 {
            return Err(RenderError::UnsupportedFormat {
                format: desc.Format.0,
            });
        }
        if desc.Width < 2 || desc.Height < 2 {
            return Err(RenderError::InvalidFrameSize {
                visible_width: visible.0,
                visible_height: visible.1,
                coded_width: desc.Width,
                coded_height: desc.Height,
            });
        }
        if visible.0 == 0 || visible.1 == 0 || visible.0 > desc.Width || visible.1 > desc.Height {
            return Err(RenderError::InvalidFrameSize {
                visible_width: visible.0,
                visible_height: visible.1,
                coded_width: desc.Width,
                coded_height: desc.Height,
            });
        }
        if let Some(error) = sampleability_error(&desc) {
            return Err(error);
        }
        let (luma, chroma) = self.frame_views(texture, (desc.Width, desc.Height))?;
        let fit = AspectFit::compute(visible, self.client);
        if fit.is_empty() {
            return Ok(());
        }
        let uv = nv12_uv_scale(visible, (desc.Width, desc.Height));
        let constants = [uv[0], uv[1], 0.0, 0.0];
        let viewport = D3D11_VIEWPORT {
            TopLeftX: fit.x as f32,
            TopLeftY: fit.y as f32,
            Width: fit.width as f32,
            Height: fit.height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        // SAFETY: every object is alive and was created on this thread; the viewport and the
        // constant buffer data are stack values copied synchronously by D3D11; the shaders use
        // SV_VertexID only, so no vertex/index buffers need binding.
        unsafe {
            self.context
                .OMSetRenderTargets(Some(&[Some(render_target.clone())]), None);
            self.context.RSSetViewports(Some(&[viewport]));
            self.context
                .ClearRenderTargetView(&render_target, &[0.0, 0.0, 0.0, 1.0]);
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.VSSetShader(&self.vertex_shader, None);
            self.context.PSSetShader(&self.pixel_shader, None);
            self.context
                .VSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            self.context
                .PSSetShaderResources(0, Some(&[Some(luma.clone())]));
            self.context
                .PSSetShaderResources(1, Some(&[Some(chroma.clone())]));
            self.context
                .PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            self.context.UpdateSubresource(
                &self.constants,
                0,
                None,
                constants.as_ptr().cast(),
                0,
                0,
            );
            self.context.Draw(3, 0);
        }

        // SAFETY: the swapchain is alive and this thread owns it. With a frame-latency waitable
        // object the wait moves out of `Present`, so the window thread stays free to pump input
        // while a frame is being displayed; the wait is bounded so a wedged driver cannot hang
        // the session. Without it, sync interval 1 keeps the old vsynced pacing (spec §3.6).
        let hr = match self.frame_latency {
            Some(handle) => {
                // SAFETY: the handle is owned by this swapchain and stays valid until Drop.
                let waited = unsafe { WaitForSingleObject(handle, FRAME_LATENCY_WAIT_MS) };
                if waited == WAIT_TIMEOUT {
                    self.present_timeouts = self.present_timeouts.saturating_add(1);
                }
                // SAFETY: same live swapchain and thread as the vsynced path.
                unsafe { self.swapchain.Present(0, DXGI_PRESENT(0)) }
            }
            // SAFETY: same as above; sync interval 1 waits for the vertical blank.
            None => unsafe { self.swapchain.Present(1, DXGI_PRESENT(0)) },
        };
        if hr.is_err() {
            return Err(self.present_failure(hr));
        }
        self.frames_presented = self.frames_presented.saturating_add(1);
        self.last_fit = fit;
        Ok(())
    }

    /// Read the luma plane of a decoded NV12 texture once and compute simple statistics.
    ///
    /// This is the honest pixel check for acceptance: `Present` returning `Ok` only proves the
    /// call succeeded. A staging copy + CPU scan can distinguish a real desktop (variance high,
    /// min/max spread) from a uniform black/garbage frame. It is intentionally called **once**
    /// by the pipeline, never per frame.
    pub fn read_luma_stats(&self, texture: &ID3D11Texture2D) -> Result<LumaStats, RenderError> {
        let desc = texture_desc(texture);
        if desc.Format != DXGI_FORMAT_NV12 {
            return Err(RenderError::UnsupportedFormat {
                format: desc.Format.0,
            });
        }
        if desc.Width < 2 || desc.Height < 2 {
            return Err(RenderError::InvalidFrameSize {
                visible_width: desc.Width,
                visible_height: desc.Height,
                coded_width: desc.Width,
                coded_height: desc.Height,
            });
        }

        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: desc.Width,
            Height: desc.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        // SAFETY: `staging_desc` is fully initialized and `staging` is a valid out-parameter;
        // CreateTexture2D only reads the descriptor and returns a new texture reference.
        unsafe {
            self.device
                .CreateTexture2D(&raw const staging_desc, None, Some(&mut staging))
        }
        .map_err(|error| d3d11("ID3D11Device::CreateTexture2D(luma staging)", &error))?;
        let staging = staging.ok_or(RenderError::D3d11 {
            context: "ID3D11Device::CreateTexture2D(luma staging) returned no texture",
            hr: 0,
        })?;

        // SAFETY: both textures are live NV12 textures with the same dimensions and single mip;
        // CopySubresourceRegion only reads the source and writes subresource 0 of the staging
        // texture. This is a one-shot diagnostic copy, not part of the frame path.
        unsafe {
            self.context
                .CopySubresourceRegion(&staging, 0, 0, 0, 0, texture, 0, None);
        }

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `staging` is a CPU-readable staging texture created above; Map fills `mapped`
        // and is paired with the Unmap below.
        unsafe {
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .map_err(|error| d3d11("ID3D11DeviceContext::Map(luma staging)", &error))?;

        let stats = (|| -> Result<LumaStats, RenderError> {
            if mapped.pData.is_null() || mapped.RowPitch == 0 {
                return Err(RenderError::D3d11 {
                    context: "ID3D11DeviceContext::Map(luma staging) returned an empty mapping",
                    hr: 0,
                });
            }
            let width = desc.Width as usize;
            let height = desc.Height as usize;
            let pitch = mapped.RowPitch as usize;
            let base = mapped.pData.cast::<u8>();
            let mut min = u8::MAX;
            let mut max = 0u8;
            let mut sum = 0.0f64;
            let mut sum_squares = 0.0f64;
            for row in 0..height {
                // SAFETY: the mapped staging texture exposes at least `height` rows of
                // `RowPitch` bytes; the luma row is the first `width` bytes of each row.
                let samples = unsafe { std::slice::from_raw_parts(base.add(row * pitch), width) };
                for &sample in samples {
                    min = min.min(sample);
                    max = max.max(sample);
                    let value = f64::from(sample);
                    sum += value;
                    sum_squares += value * value;
                }
            }
            let pixels = (width * height) as u64;
            let count = pixels.max(1) as f64;
            let mean = sum / count;
            let variance = (sum_squares / count - mean * mean).max(0.0);
            Ok(LumaStats {
                min,
                max,
                mean,
                variance,
                pixels,
            })
        })();

        // SAFETY: paired with the successful Map above; the mapping is no longer used.
        unsafe { self.context.Unmap(&staging, 0) };
        stats
    }

    /// Turn a failed `Present` into a typed error, detecting device loss.
    fn present_failure(&self, hr: HRESULT) -> RenderError {
        // SAFETY: called after a failed Present on a live device; the reason is only meaningful
        // after a failure.
        let reason = unsafe { self.device.GetDeviceRemovedReason() }
            .err()
            .map(|err| err.code());
        match reason {
            Some(code) if code == DXGI_ERROR_DEVICE_REMOVED || code == DXGI_ERROR_DEVICE_RESET => {
                RenderError::DeviceLost { hr: code.0 }
            }
            _ => RenderError::Dxgi {
                context: "IDXGISwapChain::Present",
                hr: hr.0,
            },
        }
    }

    /// Get (or create and cache) the luma/chroma SRVs for a decoded texture.
    fn frame_views(
        &mut self,
        texture: &ID3D11Texture2D,
        coded: (u32, u32),
    ) -> Result<(ID3D11ShaderResourceView, ID3D11ShaderResourceView), RenderError> {
        let key = texture.as_raw() as usize;
        if let Some(entry) = self
            .views
            .iter()
            .find(|entry| entry.key == key && entry.coded == coded)
        {
            return Ok((entry.luma.clone(), entry.chroma.clone()));
        }
        let (luma, chroma) = create_nv12_views(&self.device, texture)?;
        if self.views.len() >= MAX_FRAME_VIEWS {
            self.views.remove(0);
        }
        debug!(
            key = %format!("{key:#x}"),
            coded_width = coded.0,
            coded_height = coded.1,
            cached = self.views.len() + 1,
            "created nv12 plane views for a new frame texture"
        );
        self.views.push(FrameView {
            key,
            coded,
            luma: luma.clone(),
            chroma: chroma.clone(),
        });
        Ok((luma, chroma))
    }

    /// Unbind and release the backbuffer and its render-target view.
    fn release_backbuffer(&mut self) {
        // SAFETY: the objects are alive; unbinding before dropping them is required so
        // ResizeBuffers does not fail with DXGI_ERROR_INVALID_CALL on outstanding references.
        unsafe {
            self.context.OMSetRenderTargets(None, None);
            self.context.Flush();
        }
        self.render_target = None;
        self.backbuffer = None;
    }

    /// Fetch the swapchain's buffer 0 and create a render-target view for it.
    fn recreate_backbuffer(&mut self) -> Result<(), RenderError> {
        // SAFETY: buffer 0 always exists after a successful ResizeBuffers; GetBuffer returns a
        // new reference, and CreateRenderTargetView takes a live resource.
        let backbuffer: ID3D11Texture2D = unsafe { self.swapchain.GetBuffer(0) }
            .map_err(|err| dxgi("IDXGISwapChain::GetBuffer", &err))?;
        let mut view: Option<ID3D11RenderTargetView> = None;
        // SAFETY: `backbuffer` is alive; the default view desc (None) matches the buffer format.
        unsafe {
            self.device
                .CreateRenderTargetView(&backbuffer, None, Some(&mut view))
        }
        .map_err(|err| d3d11("ID3D11Device::CreateRenderTargetView", &err))?;
        let view = view.ok_or(RenderError::D3d11 {
            context: "ID3D11Device::CreateRenderTargetView returned no view",
            hr: E_POINTER.0,
        })?;
        self.backbuffer = Some(backbuffer);
        self.render_target = Some(view);
        Ok(())
    }
}

/// Read the client size of `hwnd` in physical pixels (`GetClientRect`).
///
/// The window is created per-monitor DPI aware, so these are the pixels the swapchain must match.
fn client_size(hwnd: HWND) -> Result<(u32, u32), RenderError> {
    let mut rect = windows::Win32::Foundation::RECT::default();
    // SAFETY: GetClientRect writes the client rect into the provided out-parameter.
    unsafe { GetClientRect(hwnd, &mut rect) }.map_err(|err| RenderError::Window {
        context: "GetClientRect",
        hr: err.code().0,
    })?;
    Ok((
        u32::try_from(rect.right - rect.left).unwrap_or(0),
        u32::try_from(rect.bottom - rect.top).unwrap_or(0),
    ))
}

impl Drop for RenderTarget {
    fn drop(&mut self) {
        if let Some(handle) = self.frame_latency.take() {
            // SAFETY: the handle came from `IDXGISwapChain2::GetFrameLatencyWaitableObject` and is
            // closed exactly once here; DXGI keeps its own reference to the underlying object.
            let _ = unsafe { CloseHandle(handle) };
        }
    }
}

/// Create the flip-model swapchain on the device's own adapter and factory.
fn create_swapchain(
    device: &ID3D11Device,
    hwnd: HWND,
    client: (u32, u32),
    waitable: bool,
) -> Result<IDXGISwapChain1, RenderError> {
    let dxgi_device: IDXGIDevice = device.cast().map_err(|err| RenderError::Dxgi {
        context: "ID3D11Device cast to IDXGIDevice",
        hr: err.code().0,
    })?;
    // SAFETY: the DXGI device is alive; GetAdapter/GetParent return new references and both write
    // only into out-parameters they own.
    let adapter =
        unsafe { dxgi_device.GetAdapter() }.map_err(|err| dxgi("IDXGIDevice::GetAdapter", &err))?;
    let factory: IDXGIFactory2 = unsafe { adapter.GetParent() }
        .map_err(|err| dxgi("IDXGIAdapter::GetParent(IDXGIFactory2)", &err))?;

    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: client.0.max(1),
        Height: client.1.max(1),
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        Stereo: BOOL(0),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: SWAPCHAIN_BUFFERS,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        // M8: a waitable swapchain lets the pipeline present without blocking a whole vblank.
        // `RenderTarget::new` retries with 0 when the driver rejects it, and `resize` reuses
        // exactly the flags the swapchain was created with.
        Flags: swapchain_flags(waitable).0 as u32,
    };
    // SAFETY: `desc` is fully initialized, `device` is a live D3D11 device (DXGI accepts it as
    // the swapchain device), `hwnd` outlives the swapchain, and no fullscreen/output restriction
    // is requested.
    let swapchain =
        unsafe { factory.CreateSwapChainForHwnd(device, hwnd, &desc, None, None::<&IDXGIOutput>) }
            .map_err(|err| dxgi("IDXGIFactory2::CreateSwapChainForHwnd", &err))?;
    // Alt+Enter is a DXGI fullscreen trap in a remote-desktop window; keep the window windowed.
    // Failure is harmless (the association is best effort), so it is only logged.
    // SAFETY: same live factory and window.
    if let Err(err) = unsafe { factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER) } {
        debug!(
            hr = %format!("{:#x}", err.code().0),
            "IDXGIFactory2::MakeWindowAssociation failed"
        );
    }
    Ok(swapchain)
}

/// Take the swapchain's frame-latency waitable object, or `None` when the driver does not support
/// the waitable path (the caller then keeps `Present(1, 0)`).
///
/// The handle is owned by this app: DXGI's contract is to `CloseHandle` it once, which [`Drop`]
/// for [`RenderTarget`] does.
fn frame_latency_handle(swapchain: &IDXGISwapChain1) -> Option<HANDLE> {
    let swapchain2: IDXGISwapChain2 = match swapchain.cast() {
        Ok(swapchain2) => swapchain2,
        Err(error) => {
            debug!(
                hr = %format!("{:#x}", error.code().0),
                "swapchain is not IDXGISwapChain2; keeping the vsynced present path"
            );
            return None;
        }
    };
    // SAFETY: `swapchain2` is a live interface on the same swapchain; the call only stores a
    // maximum frame latency value.
    if let Err(error) = unsafe { swapchain2.SetMaximumFrameLatency(1) } {
        debug!(
            hr = %format!("{:#x}", error.code().0),
            "SetMaximumFrameLatency failed; keeping the vsynced present path"
        );
        return None;
    }
    // SAFETY: same live object; the returned handle is owned by the caller and closed in Drop.
    let handle = unsafe { swapchain2.GetFrameLatencyWaitableObject() };
    if handle.0.is_null() {
        return None;
    }
    Some(handle)
}

/// Compile `NV12_SHADER_HLSL` and create the vertex/pixel shader objects.
///
/// The compiler DLL is loaded with `LoadLibraryW` and resolved with `GetProcAddress` instead of
/// statically importing `d3dcompiler_47.dll`: windows 0.101's `Fxc` binding is a raw-dylib import,
/// so a machine without the DLL would fail in the loader before any Rust code runs. Resolving it
/// dynamically turns that case into [`RenderError::ShaderCompilerUnavailable`] (R4).
fn create_shaders(
    device: &ID3D11Device,
) -> Result<(ID3D11VertexShader, ID3D11PixelShader), RenderError> {
    let compiler = ShaderCompiler::load()?;
    let compile = compiler.resolve()?;
    let flags = shader_compile_flags();
    let vertex_blob = compile_shader(
        compile,
        NV12_SHADER_HLSL,
        windows::core::s!("vs_main"),
        windows::core::s!("vs_5_0"),
        "vs_main",
        flags,
    )?;
    let pixel_blob = compile_shader(
        compile,
        NV12_SHADER_HLSL,
        windows::core::s!("ps_main"),
        windows::core::s!("ps_5_0"),
        "ps_main",
        flags,
    )?;

    let mut vertex_shader: Option<ID3D11VertexShader> = None;
    let mut pixel_shader: Option<ID3D11PixelShader> = None;
    // SAFETY: both blobs are alive and own the bytecode; D3D11 copies the bytecode into the
    // shader object, so dropping the blobs afterwards is safe. The blobs themselves live inside
    // d3dcompiler_47.dll, which `compiler` keeps loaded until after this block.
    unsafe {
        device
            .CreateVertexShader(blob_bytes(&vertex_blob), None, Some(&mut vertex_shader))
            .map_err(|err| d3d11("ID3D11Device::CreateVertexShader", &err))?;
        device
            .CreatePixelShader(blob_bytes(&pixel_blob), None, Some(&mut pixel_shader))
            .map_err(|err| d3d11("ID3D11Device::CreatePixelShader", &err))?;
    }
    let vertex_shader = vertex_shader.ok_or(RenderError::D3d11 {
        context: "ID3D11Device::CreateVertexShader returned no shader",
        hr: E_POINTER.0,
    })?;
    let pixel_shader = pixel_shader.ok_or(RenderError::D3d11 {
        context: "ID3D11Device::CreatePixelShader returned no shader",
        hr: E_POINTER.0,
    })?;
    drop(vertex_blob);
    drop(pixel_blob);
    Ok((vertex_shader, pixel_shader))
}

/// `D3DCompile` flags: strictness always, debugging only when the diagnostic env var is set.
fn shader_compile_flags() -> u32 {
    let mut flags = D3DCOMPILE_ENABLE_STRICTNESS;
    if std::env::var_os(DEBUG_ENV).is_some() {
        flags |= D3DCOMPILE_DEBUG | D3DCOMPILE_SKIP_OPTIMIZATION;
    }
    flags
}

/// `d3dcompiler_47.dll`, loaded once per shader compilation and freed afterwards.
struct ShaderCompiler {
    module: HMODULE,
}

impl ShaderCompiler {
    /// Load `d3dcompiler_47.dll`, mapping a missing DLL to a readable error.
    fn load() -> Result<Self, RenderError> {
        // `LOAD_LIBRARY_SEARCH_SYSTEM32` pins the load to System32: a remote-desktop binary must
        // not pick up a rogue `d3dcompiler_47.dll` from its own directory or the working directory.
        // SAFETY: LoadLibraryExW only reads the NUL-terminated wide string literal; no file handle
        // is supplied and the flag is a plain constant.
        let module = unsafe {
            LoadLibraryExW(w!("d3dcompiler_47.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
        }
        .map_err(|err| RenderError::ShaderCompilerUnavailable {
            detail: format!(
                "LoadLibraryExW(\"d3dcompiler_47.dll\", System32) failed ({:#x}): {}. Install \
                     the DirectX shader compiler (it ships with Windows 10/11) or run on a \
                     supported Windows build.",
                err.code().0,
                err.message()
            ),
        })?;
        Ok(Self { module })
    }

    /// Resolve the `D3DCompile` entry point.
    fn resolve(&self) -> Result<D3DCompileFn, RenderError> {
        // SAFETY: GetProcAddress only reads the module handle and the NUL-terminated name.
        let proc = unsafe { GetProcAddress(self.module, windows::core::s!("D3DCompile")) }
            .ok_or_else(|| RenderError::ShaderCompilerUnavailable {
                detail: "d3dcompiler_47.dll does not export D3DCompile".to_string(),
            })?;
        // SAFETY: the symbol is D3DCompile from d3dcompiler_47.dll. `D3DCompileFn` mirrors the
        // d3dcompiler.h declaration (and windows 0.101's generated binding) exactly; function
        // pointers of the same ABI have the same layout, so the transmute is sound.
        let compile: D3DCompileFn = unsafe { std::mem::transmute(proc) };
        Ok(compile)
    }
}

impl Drop for ShaderCompiler {
    fn drop(&mut self) {
        // SAFETY: the handle came from LoadLibraryW and is freed exactly once here. All blobs
        // allocated by the DLL are dropped before this struct (see create_shaders).
        unsafe {
            let _ = windows::Win32::Foundation::FreeLibrary(self.module);
        }
    }
}

/// Raw `D3DCompile` signature (d3dcompiler.h), used through a dynamically resolved pointer.
type D3DCompileFn = unsafe extern "system" fn(
    *const c_void,
    usize,
    PCSTR,
    *const D3D_SHADER_MACRO,
    *mut c_void,
    PCSTR,
    PCSTR,
    u32,
    u32,
    *mut Option<ID3DBlob>,
    *mut Option<ID3DBlob>,
) -> HRESULT;

/// Compile one entry point of [`NV12_SHADER_HLSL`] and return its bytecode blob.
fn compile_shader(
    compile: D3DCompileFn,
    source: &str,
    entry: PCSTR,
    target: PCSTR,
    entry_label: &'static str,
    flags: u32,
) -> Result<ID3DBlob, RenderError> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: `source` is a live buffer whose length is passed explicitly; `entry`/`target` are
    // NUL-terminated literals; no #defines and no #include handler are supplied (both null are
    // accepted); `code`/`errors` are live out-parameters.
    let hr = unsafe {
        compile(
            source.as_ptr().cast(),
            source.len(),
            PCSTR::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
            entry,
            target,
            flags,
            0,
            &mut code,
            &mut errors,
        )
    };
    if hr.is_err() {
        let detail = errors
            .as_ref()
            .map(blob_text)
            .filter(|detail| !detail.is_empty())
            .unwrap_or_else(|| format!("D3DCompile failed (hr={:#x})", hr.0));
        return Err(RenderError::ShaderCompile {
            entry: entry_label,
            detail,
        });
    }
    code.ok_or_else(|| RenderError::ShaderCompile {
        entry: entry_label,
        detail: format!("D3DCompile returned no bytecode (hr={:#x})", hr.0),
    })
}

/// Validate that `texture` is a usable NV12 texture for the shader.
fn texture_desc(texture: &ID3D11Texture2D) -> D3D11_TEXTURE2D_DESC {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: GetDesc only writes the descriptor into this correctly typed out-parameter.
    unsafe { texture.GetDesc(&raw mut desc) };
    desc
}

/// Reject textures that cannot produce the two NV12 plane views.
///
/// The views are single-slice 2D SRVs of one plane each, so the texture needs
/// `D3D11_BIND_SHADER_RESOURCE` and `ArraySize == 1`. Checking here turns D3D11's opaque
/// `CreateShaderResourceView` failure into a typed error that names the offending descriptor.
fn sampleability_error(desc: &D3D11_TEXTURE2D_DESC) -> Option<RenderError> {
    let binds_shader_resource = desc.BindFlags & (D3D11_BIND_SHADER_RESOURCE.0 as u32) != 0;
    if desc.ArraySize == 1 && binds_shader_resource {
        return None;
    }
    Some(RenderError::NotSampleable {
        bind_flags: desc.BindFlags,
        array_size: desc.ArraySize,
    })
}

/// Create the two plane views of an NV12 texture: R8_UNORM luma and R8G8_UNORM chroma.
///
/// D3D11 selects the plane by the view format: `R8_UNORM` maps to plane 0 (full size) and
/// `R8G8_UNORM` to plane 1 (half width/height), which is exactly the NV12 memory layout.
fn create_nv12_views(
    device: &ID3D11Device,
    texture: &ID3D11Texture2D,
) -> Result<(ID3D11ShaderResourceView, ID3D11ShaderResourceView), RenderError> {
    let mut luma: Option<ID3D11ShaderResourceView> = None;
    let mut chroma: Option<ID3D11ShaderResourceView> = None;
    let luma_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8_UNORM,
        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    let chroma_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8_UNORM,
        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    // SAFETY: both view descs are fully initialized and describe plane slices of the live NV12
    // texture; the out-parameters are valid stack locals.
    unsafe {
        device
            .CreateShaderResourceView(texture, Some(&raw const luma_desc), Some(&mut luma))
            .map_err(|err| d3d11("ID3D11Device::CreateShaderResourceView(nv12 luma)", &err))?;
        device
            .CreateShaderResourceView(texture, Some(&raw const chroma_desc), Some(&mut chroma))
            .map_err(|err| d3d11("ID3D11Device::CreateShaderResourceView(nv12 chroma)", &err))?;
    }
    let luma = luma.ok_or(RenderError::D3d11 {
        context: "ID3D11Device::CreateShaderResourceView returned no luma view",
        hr: E_POINTER.0,
    })?;
    let chroma = chroma.ok_or(RenderError::D3d11 {
        context: "ID3D11Device::CreateShaderResourceView returned no chroma view",
        hr: E_POINTER.0,
    })?;
    Ok((luma, chroma))
}

/// Create the linear clamp sampler used for both planes.
fn create_sampler(device: &ID3D11Device) -> Result<ID3D11SamplerState, RenderError> {
    let desc = D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        MipLODBias: 0.0,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D11_COMPARISON_NEVER,
        BorderColor: [0.0; 4],
        MinLOD: 0.0,
        MaxLOD: f32::MAX,
    };
    let mut sampler: Option<ID3D11SamplerState> = None;
    // SAFETY: `desc` is fully initialized; `sampler` is a valid out-parameter.
    unsafe { device.CreateSamplerState(&raw const desc, Some(&mut sampler)) }
        .map_err(|err| d3d11("ID3D11Device::CreateSamplerState", &err))?;
    sampler.ok_or(RenderError::D3d11 {
        context: "ID3D11Device::CreateSamplerState returned no sampler",
        hr: E_POINTER.0,
    })
}

/// Create the 16-byte `FrameConstants` constant buffer (`float2 uv_scale`, `float2 padding`).
fn create_constant_buffer(device: &ID3D11Device) -> Result<ID3D11Buffer, RenderError> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: 16,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut buffer: Option<ID3D11Buffer> = None;
    // SAFETY: `desc` is a fully initialized constant-buffer descriptor (16 bytes is a multiple of
    // the 16-byte cbuffer alignment); `buffer` is a valid out-parameter.
    unsafe { device.CreateBuffer(&raw const desc, None, Some(&mut buffer)) }
        .map_err(|err| d3d11("ID3D11Device::CreateBuffer(FrameConstants)", &err))?;
    buffer.ok_or(RenderError::D3d11 {
        context: "ID3D11Device::CreateBuffer returned no constant buffer",
        hr: E_POINTER.0,
    })
}

/// Borrow the bytecode inside a D3D blob.
fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: the blob owns a buffer of GetBufferSize() bytes that stays valid for the blob's
    // lifetime; the returned slice borrows the blob.
    let size = unsafe { blob.GetBufferSize() };
    let pointer = unsafe { blob.GetBufferPointer() };
    if pointer.is_null() || size == 0 {
        return &[];
    }
    // SAFETY: pointer/size describe the blob's bytecode buffer; the slice is tied to `blob`.
    unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), size) }
}

/// Decode a D3D blob (compiler messages) into a trimmed string.
fn blob_text(blob: &ID3DBlob) -> String {
    String::from_utf8_lossy(blob_bytes(blob))
        .trim_end_matches('\0')
        .trim()
        .to_string()
}

/// Wrap a failed D3D11 call.
fn d3d11(context: &'static str, error: &windows::core::Error) -> RenderError {
    RenderError::D3d11 {
        context,
        hr: error.code().0,
    }
}

/// Wrap a failed DXGI call.
fn dxgi(context: &'static str, error: &windows::core::Error) -> RenderError {
    RenderError::Dxgi {
        context,
        hr: error.code().0,
    }
}

#[cfg(test)]
mod texture_validation_tests {
    //! GPU-free tests for the decoded-texture validation the pipeline relies on.

    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};

    use super::{LumaStats, RenderError, sampleability_error};

    #[test]
    fn a_uniform_luma_plane_is_flagged_as_blank() {
        let flat = LumaStats {
            min: 16,
            max: 16,
            mean: 16.0,
            variance: 0.0,
            pixels: 1_920 * 1_080,
        };
        assert!(
            flat.is_uniform(),
            "a solid black/grey frame must be flagged"
        );

        let desktop = LumaStats {
            min: 4,
            max: 250,
            mean: 96.0,
            variance: 1_234.0,
            pixels: 1_920 * 1_080,
        };
        assert!(!desktop.is_uniform(), "a real desktop is not uniform");
    }

    /// A descriptor shaped like the decoder's own frame textures.
    fn frame_desc(bind_flags: u32, array_size: u32) -> D3D11_TEXTURE2D_DESC {
        D3D11_TEXTURE2D_DESC {
            Width: 1_920,
            Height: 1_088,
            MipLevels: 1,
            ArraySize: array_size,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind_flags,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        }
    }

    #[test]
    fn a_shader_resource_texture_is_sampleable() {
        let desc = frame_desc(D3D11_BIND_SHADER_RESOURCE.0 as u32, 1);
        assert!(sampleability_error(&desc).is_none());
    }

    #[test]
    fn a_texture_without_the_shader_resource_bind_is_rejected_with_a_typed_error() {
        let desc = frame_desc(0, 1);
        assert!(
            matches!(
                sampleability_error(&desc),
                Some(RenderError::NotSampleable {
                    bind_flags: 0,
                    array_size: 1,
                })
            ),
            "an unbindable texture must not reach CreateShaderResourceView"
        );
    }

    #[test]
    fn a_texture_array_is_rejected_because_the_views_are_single_slice() {
        let desc = frame_desc(D3D11_BIND_SHADER_RESOURCE.0 as u32, 3);
        assert!(matches!(
            sampleability_error(&desc),
            Some(RenderError::NotSampleable {
                bind_flags,
                array_size: 3,
            }) if bind_flags == D3D11_BIND_SHADER_RESOURCE.0 as u32
        ));
    }
}

#[cfg(test)]
mod gpu_tests {
    //! The only tests here need a real D3D11 device and an interactive desktop, so they are
    //! `#[ignore]`d. Run them manually with
    //! `cargo test -p reachly-controller --lib -- --ignored` (or use `render_probe`).

    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_WRITE, D3D11_MAP_WRITE, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext,
        ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};

    use super::RenderTarget;
    use crate::window::Window;

    /// Create and fill a solid NV12 texture (luma 0x80, chroma 0x80).
    fn solid_nv12(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
    ) -> ID3D11Texture2D {
        let desc = |usage, bind_flags, cpu_flags| D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: usage,
            BindFlags: bind_flags,
            CPUAccessFlags: cpu_flags,
            MiscFlags: 0,
        };
        let staging_desc = desc(D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_WRITE.0 as u32);
        let frame_desc = desc(
            D3D11_USAGE_DEFAULT,
            windows::Win32::Graphics::Direct3D11::D3D11_BIND_SHADER_RESOURCE.0 as u32,
            0,
        );
        let mut staging: Option<ID3D11Texture2D> = None;
        let mut texture: Option<ID3D11Texture2D> = None;
        // SAFETY: fully initialized descriptors, live out-parameters.
        unsafe {
            device
                .CreateTexture2D(&raw const staging_desc, None, Some(&mut staging))
                .expect("staging texture");
            device
                .CreateTexture2D(&raw const frame_desc, None, Some(&mut texture))
                .expect("frame texture");
        }
        let staging = staging.expect("staging texture");
        let texture = texture.expect("frame texture");
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: staging is CPU-writable; `mapped` is a valid out-parameter; the write covers
        // the luma plane and half-height chroma plane at the returned row pitch.
        unsafe {
            context
                .Map(&staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
                .expect("map staging texture");
            let pitch = mapped.RowPitch as usize;
            let base = mapped.pData.cast::<u8>();
            for row in 0..height as usize {
                std::ptr::write_bytes(base.add(row * pitch), 0x80, width as usize);
            }
            let chroma_offset = pitch * height as usize;
            for row in 0..(height as usize) / 2 {
                std::ptr::write_bytes(base.add(chroma_offset + row * pitch), 0x80, width as usize);
            }
            context.Unmap(&staging, 0);
            context.CopyResource(&texture, &staging);
        }
        texture
    }

    #[test]
    #[ignore = "requires a D3D11 GPU and an interactive desktop window"]
    fn creates_device_compiles_shader_and_presents_frames() {
        let window = Window::new("reachly renderer gpu smoke", 320, 200).expect("create window");
        let mut target = RenderTarget::new(window.hwnd()).expect("create render target");
        assert!(
            !target.adapter().name.is_empty(),
            "the chosen adapter must be reported"
        );
        assert_eq!(target.client_size(), (320, 200));

        let texture = solid_nv12(target.device(), target.context(), 64, 48);
        for _ in 0..3 {
            target.present_nv12(&texture).expect("present a frame");
        }
        assert_eq!(target.frames_presented(), 3);
        assert_eq!(
            target.last_fit(),
            super::AspectFit::compute((64, 48), (320, 200))
        );
    }
}
