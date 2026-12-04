//! 真实解码验证（`#[ignore]`）：需要 D3D11 设备与 Media Foundation 的 H.264 解码 MFT。
//!
//! 手动运行：
//!
//! ```text
//! cargo test -p reachly-decode-win --test real_decode -- --ignored
//! ```
//!
//! 这里不依赖仓库里的媒体文件：IDR 码流是**内嵌**的一帧合成码流（128×90 纯灰画面，
//! 由 Windows 自带的 Microsoft H.264 编码器 MFT 生成，2026-12-04 在实现机上生成并验证
//! 可被本 crate 解码）。选 90 像素高是为了让 coded 尺寸（96，16 对齐）与可见尺寸
//! （90）不同，从而真的走一遍 `MF_MT_MINIMUM_DISPLAY_APERTURE` 的裁切逻辑。
//!
//! 没有解码 MFT 的机器（或非交互式会话）上这个测试不会跑：默认 `cargo test` 跳过它，
//! 符合 AGENTS.md「与 OS/GPU 强耦合的测试必须 `#[ignore]` 并注明前置条件」。

use reachly_decode_win::{DecoderBackend, DecoderConfig, H264Decoder};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};

/// 一帧 Annex-B IDR access unit：AUD + SPS + PPS + 两条 SEI + IDR slice。
///
/// 画面是 128×90 的纯灰（NV12 亮度 100、色度 128），SPS 里的 frame_crop 把 coded
/// 高度 96 裁成可见的 90。
const IDR_ACCESS_UNIT: &[u8] = &[
    0x00, 0x00, 0x00, 0x01, 0x09, 0x10, 0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x14, 0x95, 0xb0,
    0x83, 0x7e, 0x4c, 0x04, 0x40, 0x00, 0x00, 0x03, 0x00, 0x40, 0x00, 0x00, 0x0f, 0x03, 0x68, 0x22,
    0x11, 0xb8, 0x00, 0x00, 0x00, 0x01, 0x68, 0xca, 0x8f, 0x20, 0x00, 0x00, 0x00, 0x01, 0x06, 0x05,
    0x2f, 0x02, 0xf8, 0x61, 0x50, 0xfc, 0x70, 0x41, 0x72, 0xb7, 0x32, 0x48, 0xf3, 0xa7, 0x2a, 0x3d,
    0x34, 0x4d, 0x69, 0x63, 0x72, 0x6f, 0x73, 0x6f, 0x66, 0x74, 0x20, 0x48, 0x2e, 0x32, 0x36, 0x34,
    0x20, 0x45, 0x6e, 0x63, 0x6f, 0x64, 0x65, 0x72, 0x20, 0x56, 0x31, 0x2e, 0x35, 0x2e, 0x33, 0x00,
    0x80, 0x00, 0x00, 0x00, 0x01, 0x06, 0x05, 0xea, 0xcb, 0xb2, 0x13, 0x92, 0x98, 0x73, 0x43, 0xda,
    0xa8, 0xa6, 0xc7, 0x42, 0x98, 0x35, 0x6c, 0xf5, 0x73, 0x72, 0x63, 0x3a, 0x33, 0x20, 0x68, 0x3a,
    0x39, 0x30, 0x20, 0x77, 0x3a, 0x31, 0x32, 0x38, 0x20, 0x66, 0x70, 0x73, 0x3a, 0x33, 0x30, 0x2e,
    0x30, 0x30, 0x30, 0x20, 0x70, 0x66, 0x3a, 0x36, 0x36, 0x20, 0x6c, 0x76, 0x6c, 0x3a, 0x35, 0x20,
    0x62, 0x3a, 0x30, 0x20, 0x62, 0x71, 0x70, 0x3a, 0x33, 0x20, 0x67, 0x6f, 0x70, 0x3a, 0x39, 0x30,
    0x20, 0x69, 0x64, 0x72, 0x3a, 0x39, 0x30, 0x20, 0x73, 0x6c, 0x63, 0x3a, 0x31, 0x20, 0x63, 0x6d,
    0x70, 0x3a, 0x30, 0x20, 0x72, 0x63, 0x3a, 0x31, 0x20, 0x71, 0x70, 0x3a, 0x32, 0x36, 0x20, 0x72,
    0x61, 0x74, 0x65, 0x3a, 0x32, 0x30, 0x30, 0x30, 0x30, 0x30, 0x30, 0x20, 0x70, 0x65, 0x61, 0x6b,
    0x3a, 0x30, 0x20, 0x62, 0x75, 0x66, 0x66, 0x3a, 0x37, 0x35, 0x30, 0x30, 0x30, 0x30, 0x20, 0x72,
    0x65, 0x66, 0x3a, 0x32, 0x20, 0x73, 0x72, 0x63, 0x68, 0x3a, 0x33, 0x32, 0x20, 0x61, 0x73, 0x72,
    0x63, 0x68, 0x3a, 0x31, 0x20, 0x73, 0x75, 0x62, 0x70, 0x3a, 0x31, 0x20, 0x70, 0x61, 0x72, 0x3a,
    0x36, 0x20, 0x33, 0x20, 0x33, 0x20, 0x72, 0x6e, 0x64, 0x3a, 0x30, 0x20, 0x63, 0x61, 0x62, 0x61,
    0x63, 0x3a, 0x30, 0x20, 0x6c, 0x70, 0x3a, 0x32, 0x20, 0x63, 0x74, 0x6e, 0x74, 0x3a, 0x30, 0x20,
    0x61, 0x75, 0x64, 0x3a, 0x31, 0x20, 0x6c, 0x61, 0x74, 0x3a, 0x30, 0x20, 0x77, 0x72, 0x6b, 0x3a,
    0x31, 0x36, 0x20, 0x76, 0x75, 0x69, 0x3a, 0x31, 0x20, 0x6c, 0x79, 0x72, 0x3a, 0x31, 0x20, 0x3c,
    0x3c, 0x00, 0x80, 0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x80, 0x4b, 0xff, 0xff, 0xf0, 0xf4, 0x50,
    0x00, 0x7d, 0xe2, 0xb7, 0xdf, 0x7d, 0xf7, 0xdf, 0x58, 0xad, 0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x5d,
    0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75,
    0xd7, 0x5d, 0x75, 0xd7, 0x5d, 0x75, 0xd7, 0x80,
];

#[test]
#[ignore = "needs a D3D11 device and the Media Foundation H.264 decoder MFT (interactive desktop Windows)"]
fn decodes_a_synthetic_idr_into_an_nv12_texture_with_aperture() {
    windows::core::init_mta().expect("initialize COM (MTA)");
    let (device, context) = create_device();
    let mut decoder =
        H264Decoder::new(&device, DecoderConfig::default()).expect("create the h.264 decoder");

    // 低延迟模式开启后第一帧就该产出；个别解码器仍可能先要更多输入，重试几次。
    let mut decoded = None;
    for _ in 0..4 {
        if let Some(frame) = decoder
            .decode(IDR_ACCESS_UNIT)
            .expect("decode the idr access unit")
        {
            decoded = Some(frame);
            break;
        }
    }
    let frame = decoded.expect("the decoder produced a frame");

    assert_eq!(
        (frame.width, frame.height),
        (128, 90),
        "the visible size comes from MF_MT_MINIMUM_DISPLAY_APERTURE"
    );
    if decoder.backend() == DecoderBackend::Software {
        assert_eq!(
            frame.backend,
            DecoderBackend::Software,
            "a software decoder must flag every frame as degraded"
        );
    }

    let desc = texture_desc(&frame.texture);
    assert_eq!(desc.Format, DXGI_FORMAT_NV12, "the renderer expects nv12");
    assert_eq!(
        (desc.Width, desc.Height),
        (128, 96),
        "coded textures are aligned to 16"
    );
    assert_ne!(
        desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32,
        0,
        "the frame texture must be usable as a shader resource"
    );

    let (luma, chroma) =
        read_back_visible_planes(&device, &context, &frame.texture, frame.width, frame.height);
    assert!(
        luma.1 > 40,
        "the decoded luma plane must contain the grey frame (min={}, max={})",
        luma.0,
        luma.1
    );
    // 源画面是中性灰（NV12 亮度 100、色度 128）。色度容差必须比「亮度 100」窄得多，
    // 否则平面偏移写错、读到亮度行时也会通过（100 落在 100..=160 里）。这里用
    // 120..=136：正确解码的 UV 在 128 附近，而任何采到亮度（100 或填充 0）的结果都会失败。
    assert!(
        (120..=136).contains(&chroma.0) && (120..=136).contains(&chroma.1),
        "the decoded chroma plane must stay near neutral 128 (min={}, max={})",
        chroma.0,
        chroma.1
    );
}

fn create_device() -> (ID3D11Device, ID3D11DeviceContext) {
    const FEATURE_LEVELS: [D3D_FEATURE_LEVEL; 2] = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    let mut feature_level = D3D_FEATURE_LEVEL_11_0;
    // SAFETY: out-parameter 都是已初始化的栈变量；FEATURE_LEVELS 在调用期间存活。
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
        )
    }
    .expect("create a d3d11 device");
    (
        device.expect("d3d11 device"),
        context.expect("d3d11 immediate context"),
    )
}

fn texture_desc(texture: &ID3D11Texture2D) -> D3D11_TEXTURE2D_DESC {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: GetDesc 只写描述结构。
    unsafe { texture.GetDesc(&raw mut desc) };
    desc
}

/// 把帧纹理拷到 staging 纹理，读出可见区域亮度与色度平面的 (min, max)。
fn read_back_visible_planes(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
    visible_width: u32,
    visible_height: u32,
) -> ((u8, u8), (u8, u8)) {
    let source = texture_desc(texture);
    let desc = D3D11_TEXTURE2D_DESC {
        Width: source.Width,
        Height: source.Height,
        MipLevels: 1,
        ArraySize: 1,
        Format: source.Format,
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
    // SAFETY: desc 是完整描述符，staging 是合法 out-parameter。
    unsafe { device.CreateTexture2D(&raw const desc, None, Some(&mut staging)) }
        .expect("create a staging texture");
    let staging = staging.expect("staging texture");
    // SAFETY: 两张纹理同尺寸同格式；context 由测试串行使用。
    unsafe { context.CopyResource(&staging, texture) };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: staging 是 CPU 可读纹理，mapped 是合法 out-parameter。
    unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .expect("map the staging texture");
    let pitch = mapped.RowPitch as usize;
    let data = mapped.pData as *const u8;
    // SAFETY: 映射区覆盖 coded 高度与色度平面；row/column 都在可见区域内。
    let luma = unsafe {
        plane_stats(
            data,
            pitch,
            visible_width as usize,
            visible_height as usize,
            0,
        )
    };
    // NV12 的色度平面从第 coded 高度行开始（D3D11 的映射布局）。
    let chroma = unsafe {
        plane_stats(
            data,
            pitch,
            visible_width as usize,
            visible_height.div_ceil(2) as usize,
            source.Height as usize,
        )
    };
    // SAFETY: 与 Map 配对。
    unsafe { context.Unmap(&staging, 0) };
    (luma, chroma)
}

/// 读一块平面区域的 (min, max)。`offset_rows` 是平面起始行。
///
/// # Safety
///
/// `data` 必须指向一块至少 `(offset_rows + rows) * pitch` 字节、且在调用期间有效的映射区。
unsafe fn plane_stats(
    data: *const u8,
    pitch: usize,
    width: usize,
    rows: usize,
    offset_rows: usize,
) -> (u8, u8) {
    let mut min = u8::MAX;
    let mut max = u8::MIN;
    for row in 0..rows {
        for column in 0..width {
            let offset = (offset_rows + row) * pitch + column;
            // SAFETY: 见函数文档。
            let value = unsafe { *data.add(offset) };
            min = min.min(value);
            max = max.max(value);
        }
    }
    (min, max)
}
