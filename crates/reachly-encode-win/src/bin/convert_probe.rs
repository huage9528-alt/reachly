//! GPU 色彩转换冒烟验证：GPU 清屏 → `VideoProcessorMFT`（BGRA → NV12）→ 读回像素。
//!
//! 用法：
//!
//! ```text
//! cargo run -p reachly-encode-win --bin convert_probe
//! ```
//!
//! 这里的读回是**唯一允许**的例外：仅用于证明转换结果确实落到了 NV12 纹理上（不是全黑/全绿），
//! 属于测试代码。生产路径（`encoder_probe`、后续 `capture_bench`）绝不回读 CPU。

use std::error::Error;

use reachly_encode_win::{ColorConverter, create_nv12_texture};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC,
};

const WIDTH: u32 = 1920;
const HEIGHT: u32 = 1200;
/// 亮橙色：BGRA 清屏后 BT.601/BT.709 的 Y 都应该在 ~120，明显不是全黑。
const CLEAR_COLOR: [f32; 4] = [0.90, 0.40, 0.10, 1.0];

fn main() -> Result<(), Box<dyn Error>> {
    // COM 初始化（MTA）；MFStartup 由库在首次使用时完成。
    windows::core::init_mta()?;

    let (device, context) = create_device()?;
    let source = create_solid_bgra_texture(&device, &context, CLEAR_COLOR)?;
    let destination = create_nv12_texture(&device, WIDTH, HEIGHT)?;

    // converter 自己创建 DXGI device manager（`Encoder::new` 也是同样的路径）。
    let mut converter = ColorConverter::new(&device, &context, WIDTH, HEIGHT, WIDTH, HEIGHT)?;
    println!("video processor: {}", converter.name());
    converter.convert(&source, &destination)?;

    // 只读一个 staging 副本：这是验证用的例外，不在帧路径上。
    let staging = create_staging_nv12(&device, WIDTH, HEIGHT)?;
    // SAFETY: 两张纹理都是 NV12、同尺寸；staging 纹理唯一的用途就是被 CPU 读。
    unsafe { context.CopyResource(&staging, &destination) };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: staging 纹理可 Map；Map 返回的指针在 Unmap 之前保持有效。
    unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))? };

    let row_pitch = mapped.RowPitch as usize;
    let y_plane = mapped.pData as *const u8;
    let uv_plane = y_plane.wrapping_add(row_pitch * HEIGHT as usize);
    // SAFETY: NV12 staging 缓冲的布局是 Y 平面（Height 行 × RowPitch）后接半个高度的 UV 平面；
    // 下面所有索引都在这个布局内。
    let (y00, y_center, y_corner) = unsafe {
        (
            *y_plane,
            *y_plane.add(row_pitch * (HEIGHT / 2) as usize + (WIDTH / 2) as usize),
            *y_plane.add(row_pitch * (HEIGHT - 1) as usize + (WIDTH - 1) as usize),
        )
    };
    let uv_row = row_pitch * (HEIGHT / 4) as usize + 2 * (WIDTH / 4) as usize;
    // SAFETY: UV 平面 U/V 交错，取 (W/4, H/4) 处的 U 与 V。
    let (u, v) = unsafe { (*uv_plane.add(uv_row), *uv_plane.add(uv_row + 1)) };
    // SAFETY: 与上面的 Map 配对。
    unsafe { context.Unmap(&staging, 0) };

    println!(
        "nv12 pixels (row_pitch={row_pitch}): y(0,0)={y00}, y(w/2,h/2)={y_center}, y(w-1,h-1)={y_corner}, u={u}, v={v}"
    );

    let all_black = y00 == 0 && y_center == 0 && y_corner == 0;
    let uniform = y00 == y_center && y_center == y_corner;
    let plausible_luma = (16..=235).contains(&y00);
    println!();
    println!(
        "verdict: {} (not all black: {}, uniform luma: {}, luma in 16..=235: {})",
        if !all_black && uniform && plausible_luma {
            "PASS"
        } else {
            "FAIL"
        },
        !all_black,
        uniform,
        plausible_luma
    );
    if all_black || !uniform || !plausible_luma {
        return Err("color conversion smoke check failed".into());
    }
    Ok(())
}

fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext), Box<dyn Error>> {
    const FEATURE_LEVELS: [D3D_FEATURE_LEVEL; 2] = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    let mut feature_level = D3D_FEATURE_LEVEL_11_0;
    // SAFETY: 所有 out-parameter 都是已初始化的栈变量；FEATURE_LEVELS 在调用期间存活。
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
        )?
    };
    let device = device.ok_or("D3D11CreateDevice returned no device")?;
    let context = context.ok_or("D3D11CreateDevice returned no immediate context")?;
    println!("d3d11 device: feature_level={:#x}", feature_level.0);
    Ok((device, context))
}

fn create_solid_bgra_texture(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    color: [f32; 4],
) -> Result<ID3D11Texture2D, Box<dyn Error>> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: WIDTH,
        Height: HEIGHT,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: desc 是完整初始化的描述符，texture 是合法 out-parameter。
    unsafe { device.CreateTexture2D(&raw const desc, None, Some(&mut texture))? };
    let texture = texture.ok_or("CreateTexture2D returned no texture")?;
    let mut view = None;
    // SAFETY: texture 是渲染目标纹理，view 是合法 out-parameter。
    unsafe { device.CreateRenderTargetView(&texture, None, Some(&mut view))? };
    let view = view.ok_or("CreateRenderTargetView returned no view")?;
    // SAFETY: view 是活渲染目标视图；颜色数组是 4 个 f32。
    unsafe { context.ClearRenderTargetView(&view, &color) };
    Ok(texture)
}

/// NV12 staging 纹理（CPU 只读），仅用于这次验证读回。
fn create_staging_nv12(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, Box<dyn Error>> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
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
    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: desc 是完整初始化的描述符，texture 是合法 out-parameter。
    unsafe { device.CreateTexture2D(&raw const desc, None, Some(&mut texture))? };
    texture.ok_or_else(|| "CreateTexture2D(staging) returned no texture".into())
}
