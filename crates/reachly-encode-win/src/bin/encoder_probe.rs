//! H.264 编码器冒烟验证：GPU 合成纯色 NV12 → H.264 MFT → Annex-B → `probe.h264`。
//!
//! 用法：
//!
//! ```text
//! cargo run -p reachly-encode-win --bin encoder_probe
//! ```
//!
//! 画面来源完全在 GPU 上：先用 `ClearRenderTargetView` 在 BGRA 渲染目标上清出纯色，再由
//! `VideoProcessorMFT` 转成 NV12 纹理。没有从文件读，也没有在 CPU 上构造 NV12 平面。
//!
//! 验收输出：枚举到的编码器与最终后端、输出 sample 数、首个 sample 的 hex/nal 类型、
//! 每次 `ProcessOutput` 的平均耗时，以及写出的 `probe.h264`。

use std::error::Error;
use std::fs::File;
use std::io::Write;
use std::time::Instant;

use reachly_encode_win::annexb::split_nal_units;
use reachly_encode_win::{
    ColorConverter, DeviceManager, Encoder, EncoderConfig, create_nv12_texture,
};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Performance::QueryPerformanceCounter;
use windows::core::Interface;

const WIDTH: u32 = 1920;
const HEIGHT: u32 = 1200;
const FPS: u32 = 60;
const BITRATE_BPS: u32 = 8_000_000;
const GOP_FRAMES: u32 = 120;
const FRAMES: u64 = 120;
const OUTPUT_PATH: &str = "probe.h264";
/// 纯色（RGBA 浮点，ClearRenderTargetView 的约定）；转换后 Y 应该明显不是全黑。
const CLEAR_COLOR: [f32; 4] = [0.10, 0.55, 0.90, 1.0];

fn main() -> Result<(), Box<dyn Error>> {
    // MFT 通过 COM 激活；编码线程使用 MTA。
    windows::core::init_mta()?;

    let catalog = reachly_encode_win::enumerate_h264_encoders()?;
    println!(
        "h264 encoders: hardware={} software={}",
        catalog.hardware.len(),
        catalog.software.len()
    );
    for info in &catalog.hardware {
        println!("  [hw] {} (d3d11_aware={})", info.name, info.d3d11_aware);
    }
    for info in &catalog.software {
        println!("  [sw] {} (d3d11_aware={})", info.name, info.d3d11_aware);
    }

    let (device, context) = create_device()?;
    if let Some(name) = adapter_name(&device) {
        println!("d3d11 adapter: {name}");
    }

    // 转换器与编码器共用同一个 DXGI device manager（同一块设备）。
    let manager = DeviceManager::new(&device)?;
    let mut converter = ColorConverter::with_device_manager(
        &manager, &device, &context, WIDTH, HEIGHT, WIDTH, HEIGHT,
    )?;
    let config = EncoderConfig {
        width: WIDTH,
        height: HEIGHT,
        fps: FPS,
        bitrate_bps: BITRATE_BPS,
        gop_frames: GOP_FRAMES,
        low_latency: true,
    };
    let (mut encoder, capabilities) =
        Encoder::with_device_manager(config, &manager, &device, &context)?;
    println!(
        "encoder config: {}x{} @ {} fps, {} bps, gop={} frames, low_latency={}",
        config.width,
        config.height,
        config.fps,
        config.bitrate_bps,
        config.gop_frames,
        config.low_latency
    );
    println!(
        "encoder: {} (backend={}, hardware_available={})",
        encoder.name(),
        capabilities.chosen.as_str(),
        capabilities.hardware_available
    );
    if encoder.unsupported_settings().is_empty() {
        println!("encoder settings: all accepted");
    } else {
        println!(
            "encoder settings rejected (kept running, see debug logs): {:?}",
            encoder.unsupported_settings()
        );
    }

    let source = create_solid_bgra_texture(&device, &context, CLEAR_COLOR)?;
    let nv12 = create_nv12_texture(&device, WIDTH, HEIGHT)?;

    let started = Instant::now();
    let mut samples = Vec::new();
    let mut pushed_qpc = Vec::new();
    for index in 0..FRAMES {
        // GPU：BGRA 纯色 → NV12（VideoProcessorMFT，含色彩转换）。
        converter.convert(&source, &nv12)?;
        let mut qpc = 0i64;
        // SAFETY: QueryPerformanceCounter 只写一个 i64。
        unsafe { QueryPerformanceCounter(&raw mut qpc) }?;
        pushed_qpc.push(qpc);
        encoder.push_frame(&nv12, qpc)?;
        samples.extend(encoder.drain()?);
        if index % 30 == 0 {
            println!(
                "  pushed {} / {FRAMES} frames, samples so far: {}",
                index + 1,
                samples.len()
            );
        }
    }
    let flushed = encoder.flush()?;
    let flush_samples = flushed.len();
    samples.extend(flushed);
    let elapsed = started.elapsed();

    let stats = encoder.process_output_stats();
    let average_micros = if stats.calls == 0 {
        0.0
    } else {
        stats.total.as_secs_f64() * 1_000_000.0 / stats.calls as f64
    };
    println!();
    println!(
        "frames pushed: {FRAMES}, samples: {} (flush produced {flush_samples})",
        samples.len()
    );
    println!(
        "elapsed for {FRAMES} frames: {:.3} s",
        elapsed.as_secs_f64()
    );
    println!(
        "ProcessOutput: calls={}, total={:.3} ms, average={average_micros:.1} us",
        stats.calls,
        stats.total.as_secs_f64() * 1000.0
    );

    let first = samples.first().ok_or("encoder produced no samples")?;
    let preview_len = first.data.len().min(16);
    println!(
        "first sample: {} bytes, first {preview_len} bytes: {}",
        first.data.len(),
        hex(&first.data[..preview_len])
    );
    let nals = split_nal_units(&first.data);
    let nal_types: Vec<u8> = nals
        .iter()
        .filter(|nal| !nal.is_empty())
        .map(|nal| nal[0] & 0x1F)
        .collect();
    let has_sps = nal_types.contains(&7);
    let has_pps = nal_types.contains(&8);
    println!(
        "first sample nal types: {nal_types:?} (sps={has_sps}, pps={has_pps}, {} nals)",
        nals.len()
    );

    let matched_qpc = samples
        .iter()
        .filter(|sample| pushed_qpc.contains(&sample.qpc_ticks))
        .count();
    let qpc_monotonic = samples
        .windows(2)
        .all(|pair| pair[0].qpc_ticks <= pair[1].qpc_ticks);
    println!(
        "qpc passthrough: {matched_qpc} / {} samples matched a pushed qpc (monotonic={qpc_monotonic})",
        samples.len()
    );

    let total_bytes: usize = samples.iter().map(|sample| sample.data.len()).sum();
    let mut file = File::create(OUTPUT_PATH)?;
    for sample in &samples {
        file.write_all(&sample.data)?;
    }
    file.sync_all()?;
    println!("wrote {total_bytes} bytes to {OUTPUT_PATH}");

    let samples_ok = samples.len() >= FRAMES as usize;
    println!();
    println!(
        "verdict: {} (samples {} >= {FRAMES}: {}, sps+pps in first sample: {})",
        if samples_ok && has_sps && has_pps {
            "PASS"
        } else {
            "FAIL"
        },
        samples.len(),
        samples_ok,
        has_sps && has_pps
    );
    if !(samples_ok && has_sps && has_pps) {
        return Err("encoder smoke check failed".into());
    }
    Ok(())
}

/// 创建 D3D11 硬件设备；`VIDEO_SUPPORT` 让设备暴露 D3D11 视频处理/编码能力。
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

/// 在 GPU 上清出一张纯色 BGRA 纹理（渲染目标）。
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
    // SAFETY: texture 是刚创建的渲染目标纹理，view 是合法 out-parameter。
    unsafe { device.CreateRenderTargetView(&texture, None, Some(&mut view))? };
    let view = view.ok_or("CreateRenderTargetView returned no view")?;
    // SAFETY: view 是活渲染目标视图；颜色数组是 4 个 f32。
    unsafe { context.ClearRenderTargetView(&view, &color) };
    Ok(texture)
}

/// 硬件适配器名字（只用于报告）。
fn adapter_name(device: &ID3D11Device) -> Option<String> {
    let dxgi_device: IDXGIDevice = device.cast().ok()?;
    // SAFETY: 只读 GetAdapter，返回新引用。
    let adapter = unsafe { dxgi_device.GetAdapter() }.ok()?;
    // SAFETY: GetDesc 只写描述结构。
    let desc = unsafe { adapter.GetDesc() }.ok()?;
    let end = desc
        .Description
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(desc.Description.len());
    Some(String::from_utf16_lossy(&desc.Description[..end]))
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}
