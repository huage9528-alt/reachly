//! 按显示器创建 D3D11 设备。
//!
//! 采集路径必须让 D3D11 设备、WGC 帧池和后续的编码器共用同一个适配器，否则帧纹理无法直接
//! 交给编码器（跨适配器共享需要额外的共享句柄与拷贝）。因此这里优先在
//! [`Display::adapter_luid`] 指向的 `IDXGIAdapter1` 上创建设备；LUID 为 `0`（显示器没有
//! 匹配到 DXGI output）或按适配器创建失败时退回默认适配器并告警，保证采集仍然可用。

use tracing::{debug, warn};
use windows::Win32::Foundation::{E_POINTER, HMODULE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice,
    IDXGIFactory1,
};
use windows::core::Interface;

use crate::display::Display;
use crate::error::CaptureError;

/// Feature level 优先级：11_1 优先，退回 11_0。
///
/// 两者都满足 WGC 的要求；把 11_1 排前面是为了让后续的 GPU 色彩转换/编码拿到完整的 11_1 能力。
const FEATURE_LEVELS: [D3D_FEATURE_LEVEL; 2] = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];

/// 一个显示器的 D3D11 设备与它的立即上下文。
pub struct D3dContext {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    /// 实际创建成功的适配器 LUID；`0` 表示无法确定（默认适配器且查询失败）。
    pub adapter_luid: u64,
}

/// 为指定显示器创建 D3D11 设备，优先使用该显示器的 DXGI 适配器。
pub fn create_device_for_display(display: &Display) -> Result<D3dContext, CaptureError> {
    // `tracing` 宏的展开会 `use tracing::field::{debug, display}`，把同名的 `display` 变量
    // 遮蔽成 `field::display` 函数；这里先取出需要的字段，避免在宏里写 `display.xxx`。
    let display_name = display.name.as_str();
    let luid = display.adapter_luid;
    let luid_hex = format!("{luid:#x}");

    if luid == 0 {
        debug!(
            display = %display_name,
            "display has no adapter LUID; creating the D3D11 device on the default adapter"
        );
    } else {
        match adapter_for_luid(luid) {
            Ok(Some(adapter)) => {
                let adapter_base = <&IDXGIAdapter>::from(&adapter);
                match create_device(Some(adapter_base)) {
                    Ok(context) => {
                        debug!(
                            display = %display_name,
                            luid = %luid_hex,
                            "created the D3D11 device on the display's adapter"
                        );
                        return Ok(context);
                    }
                    Err(err) => warn!(
                        display = %display_name,
                        luid = %luid_hex,
                        hr = %format!("{:#x}", err.code().0),
                        error = %err.message(),
                        "D3D11 device creation failed on the display's adapter; falling back to the default adapter"
                    ),
                }
            }
            Ok(None) => warn!(
                display = %display_name,
                luid = %luid_hex,
                "no DXGI adapter matched the display LUID; falling back to the default adapter"
            ),
            Err(err) => warn!(
                display = %display_name,
                error = %err,
                "DXGI adapter enumeration failed; falling back to the default adapter"
            ),
        }
    }

    let fallback = create_device(None).map_err(|err| {
        warn!(
            display = %display_name,
            hr = %format!("{:#x}", err.code().0),
            error = %err.message(),
            "D3D11 device creation failed on the default adapter"
        );
        CaptureError::DeviceCreation {
            adapter: display.name.clone(),
        }
    })?;
    debug!(
        display = %display_name,
        "created the D3D11 device on the default adapter"
    );
    Ok(fallback)
}

/// 创建一张 BGRA8 纹理，尺寸取自 WGC 帧，用作 `CopyResource` 的目标。
///
/// WGC 的帧缓冲在帧被放回帧池后失效，所以必须复制到自持纹理再把纹理交出去。
/// `D3D11_BIND_SHADER_RESOURCE` 让后续的 GPU 色彩转换可以直接把它当 SRV 采样；
/// `D3D11_BIND_RENDER_TARGET` 是 VideoProcessorMFT 接受它作为 D3D11 输入纹理的前提
/// （只有 SRV 标志时 `ProcessOutput` 回 `E_INVALIDARG`，实测 0x80070057）。
pub fn create_bgra_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, CaptureError> {
    let desc = bgra_texture_desc(width, height);
    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: `desc` is a fully initialized descriptor and `texture` is a valid out-parameter;
    // the API only reads the descriptor and writes the returned texture.
    unsafe { device.CreateTexture2D(&raw const desc, None, Some(&mut texture)) }.map_err(
        |err| CaptureError::Win32 {
            context: "ID3D11Device::CreateTexture2D",
            hr: err.code().0,
        },
    )?;
    texture.ok_or(CaptureError::Win32 {
        context: "ID3D11Device::CreateTexture2D",
        hr: E_POINTER.0,
    })
}

fn bgra_texture_desc(width: u32, height: u32) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        // WGC 帧永远是非多重采样的单平面纹理，复制目标必须与源一致。
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    }
}

/// 有显式适配器时必须用 `D3D_DRIVER_TYPE_UNKNOWN`（DXGI 要求），否则退回默认硬件适配器。
fn driver_type(has_adapter: bool) -> D3D_DRIVER_TYPE {
    if has_adapter {
        D3D_DRIVER_TYPE_UNKNOWN
    } else {
        D3D_DRIVER_TYPE_HARDWARE
    }
}

/// 在给定适配器（`None` = 默认适配器）上创建 D3D11 设备。
fn create_device(adapter: Option<&IDXGIAdapter>) -> windows::core::Result<D3dContext> {
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    let mut feature_level = D3D_FEATURE_LEVEL_11_0;
    // SAFETY: all out-parameters point at stack locals initialized by the call; `FEATURE_LEVELS`
    // outlives the call. `D3D11_CREATE_DEVICE_BGRA_SUPPORT` is mandatory for WGC frame pools.
    unsafe {
        D3D11CreateDevice(
            adapter,
            driver_type(adapter.is_some()),
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&FEATURE_LEVELS),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut feature_level),
            Some(&mut context),
        )?;
    }
    let device = device.ok_or_else(windows::core::Error::empty)?;
    let context = context.ok_or_else(windows::core::Error::empty)?;
    debug!(feature_level = feature_level.0, "created the D3D11 device");
    let adapter_luid = device_adapter_luid(&device).unwrap_or_default();
    Ok(D3dContext {
        device,
        context,
        adapter_luid,
    })
}

/// 反查设备实际所在的适配器 LUID；查询失败返回 `None`（调用方按 ``0`` = 未知处理）。
fn device_adapter_luid(device: &ID3D11Device) -> Option<u64> {
    let dxgi_device: IDXGIDevice = match device.cast() {
        Ok(dxgi_device) => dxgi_device,
        Err(err) => {
            debug!(
                hr = %format!("{:#x}", err.code().0),
                "could not query IDXGIDevice from the D3D11 device"
            );
            return None;
        }
    };
    // SAFETY: both calls only write into out-parameters they own; the returned adapter is a new
    // reference owned by us.
    let adapter = unsafe { dxgi_device.GetAdapter() }.ok()?;
    // SAFETY: GetDesc writes the descriptor into the provided out-parameter.
    let desc = unsafe { adapter.GetDesc() }.ok()?;
    Some((u64::from(desc.AdapterLuid.HighPart as u32) << 32) | u64::from(desc.AdapterLuid.LowPart))
}

/// 枚举 DXGI 适配器，返回 LUID 匹配的那一个。
fn adapter_for_luid(luid: u64) -> Result<Option<IDXGIAdapter1>, CaptureError> {
    // SAFETY: CreateDXGIFactory1 has no preconditions and returns a new factory reference.
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.map_err(|err| CaptureError::Win32 {
            context: "CreateDXGIFactory1",
            hr: err.code().0,
        })?;

    let mut index = 0u32;
    loop {
        // SAFETY: EnumAdapters1 returns a new adapter reference or an error we classify below.
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(adapter) => adapter,
            Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => return Ok(None),
            Err(err) => {
                return Err(CaptureError::Win32 {
                    context: "IDXGIFactory1::EnumAdapters1",
                    hr: err.code().0,
                });
            }
        };
        // SAFETY: GetDesc1 writes the descriptor into the provided out-parameter.
        match unsafe { adapter.GetDesc1() } {
            Ok(desc) => {
                let adapter_luid = (u64::from(desc.AdapterLuid.HighPart as u32) << 32)
                    | u64::from(desc.AdapterLuid.LowPart);
                if adapter_luid == luid {
                    return Ok(Some(adapter));
                }
            }
            Err(err) => debug!(
                hr = %format!("{:#x}", err.code().0),
                adapter = index,
                "IDXGIAdapter1::GetDesc1 failed; skipping adapter"
            ),
        }
        index += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_adapter_requires_unknown_driver_type() {
        assert_eq!(driver_type(true), D3D_DRIVER_TYPE_UNKNOWN);
    }

    #[test]
    fn default_adapter_uses_hardware_driver_type() {
        assert_eq!(driver_type(false), D3D_DRIVER_TYPE_HARDWARE);
    }

    #[test]
    fn feature_levels_prefer_11_1_then_11_0() {
        assert_eq!(FEATURE_LEVELS[0], D3D_FEATURE_LEVEL_11_1);
        assert_eq!(FEATURE_LEVELS[1], D3D_FEATURE_LEVEL_11_0);
    }

    #[test]
    fn copy_target_desc_is_single_mip_bgra_shader_and_video_input() {
        let desc = bgra_texture_desc(1920, 1200);
        assert_eq!(desc.Width, 1920);
        assert_eq!(desc.Height, 1200);
        assert_eq!(desc.MipLevels, 1);
        assert_eq!(desc.ArraySize, 1);
        assert_eq!(desc.Format, DXGI_FORMAT_B8G8R8A8_UNORM);
        assert_eq!(desc.SampleDesc.Count, 1);
        assert_eq!(desc.SampleDesc.Quality, 0);
        assert_eq!(desc.Usage, D3D11_USAGE_DEFAULT);
        assert_eq!(
            desc.BindFlags,
            (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
            "the copy target feeds a VideoProcessorMFT, which needs RENDER_TARGET in addition to SRV"
        );
        assert_eq!(desc.CPUAccessFlags, 0);
        assert_eq!(desc.MiscFlags, 0);
    }
}
