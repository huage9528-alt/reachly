//! 静态画面签名：GPU 把帧缩到 16×16，读回 1 KiB 做 FNV-1a。
//!
//! 这是 spec §5「静态画面降档」的检测端：编码线程每隔若干帧调用一次
//! [`FrameSignatureReader::signature`]，把得到的 64 位哈希交给 `reachly-agent` 的
//! `StaticScenePolicy`；连续十次相同即认为桌面静止。
//!
//! # 这是控制路径回读，不是画面路径
//!
//! 画面路径（采集 → 色彩转换 → 编码）全程留在显存里，本模块**不**参与它：
//! [`FrameSignatureReader`] 用独立的 `VideoProcessorMFT` 把帧缩到 16×16 BGRA，拷进一张
//! `D3D11_USAGE_STAGING` 纹理后 `Map` 读回 **1 KiB**（16 行 × 16 像素 × 4 字节）。这次
//! `Map` 是 spec §5 明确要求的控制路径采样，用于「画面是否变化」的判定：
//!
//! - 每帧最多一次，调用方按节流后的频率调用（agent 管线是每 4 帧一次，60 fps 下约 15 Hz）；
//! - 只读 1 KiB，且读的是 GPU 已经缩到 16×16 的结果，不随分辨率增长；
//! - 不在编码线程的逐帧热路径上，也不影响编码器输入纹理；
//! - 失败只影响降档优化：agent 会关闭本会话的静态检测并继续以正常帧率编码。
//!
//! 纹理、MFT 与 sample 池都在 [`FrameSignatureReader`] 里复用，稳态下不产生每帧分配。
//!
//! # FNV-1a
//!
//! 64 位 FNV-1a（offset basis `0xcbf29ce484222325`，prime `0x100000001b3`）。哈希按行累加，
//! 每行只取 16 像素（64 字节），**跳过驱动行间距里的填充字节**——padding 的内容未定义，
//! 参与哈希会让同一帧产生不同签名。

use std::slice;

use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::MFVideoFormat_ARGB32;

use crate::convert::{VideoProcessor, validate_format};
use crate::error::EncodeError;
use crate::gpu::{self, DeviceManager, SurfaceSamplePool};

/// 签名宽度（像素）。
pub const SIGNATURE_WIDTH: u32 = 16;
/// 签名高度（像素）。
pub const SIGNATURE_HEIGHT: u32 = 16;

/// 每行被哈希的字节数：16 个 BGRA8 像素。
const SIGNATURE_ROW_BYTES: usize = (SIGNATURE_WIDTH * 4) as usize;
/// 每次 `Map` 读回的字节数（16 行 × 64 字节 = 1 KiB）。
///
/// 这是控制路径回读的固定开销：不随采集分辨率增长，也不参与画面路径。
pub const SIGNATURE_BYTES: usize = SIGNATURE_ROW_BYTES * SIGNATURE_HEIGHT as usize;

/// 输入 sample 池容量：采集纹理池最多 4 张，留一倍余量。
const MAX_INPUT_SAMPLES: usize = 8;
/// 输出 sample 池容量：签名输出纹理是固定的一张。
const MAX_OUTPUT_SAMPLES: usize = 2;

/// FNV-1a 64 位 offset basis。
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
/// FNV-1a 64 位 prime。
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// 可复用的 16×16 签名读取器。
///
/// 构造一次（每个设备/分辨率），之后每次 [`Self::signature`] 复用同一套 MFT、纹理与 sample
/// 池；只有分辨率或捕获设备变化时才需要重建（agent 的 `EncodePipeline` 按需重建）。
pub struct FrameSignatureReader {
    /// 独立的 16×16 BGRA 缩放 MFT（不复用色彩转换器：两者的输出格式/尺寸不同）。
    processor: VideoProcessor,
    /// 调用方的立即上下文；MFT 命令与 staging 拷贝都在它上面串行执行。
    context: ID3D11DeviceContext,
    /// 输入 sample 复用池，按采集纹理身份缓存。
    input_samples: SurfaceSamplePool,
    /// 输出 sample 复用池，固定包装 [`Self::output`]。
    output_samples: SurfaceSamplePool,
    /// 16×16 BGRA8 渲染目标：MFT 的缩放输出。
    output: ID3D11Texture2D,
    /// 16×16 BGRA8 staging 纹理：`CopyResource` 的目标，也是唯一被 `Map` 的资源。
    staging: ID3D11Texture2D,
    /// 源尺寸，用于校验调用方传入的采集纹理。
    src_width: u32,
    src_height: u32,
    /// 输入 sample 的时间戳计数（VP MFT 在 GPU 模式下要求时间戳）。
    frame_index: i64,
}

impl FrameSignatureReader {
    /// 为 `src_width` × `src_height` 的 BGRA8 采集纹理创建读取器。
    ///
    /// `manager` 必须是采集设备上的 [`DeviceManager`]：MFT 与纹理必须属于同一块 D3D11 设备。
    /// 这里会枚举并激活一个 `VideoProcessorMFT`；之后每帧只走缩放 + 1 KiB 回读。
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        manager: &DeviceManager,
        src_width: u32,
        src_height: u32,
    ) -> Result<Self, EncodeError> {
        let processor = VideoProcessor::new(
            manager,
            src_width,
            src_height,
            SIGNATURE_WIDTH,
            SIGNATURE_HEIGHT,
            &MFVideoFormat_ARGB32,
        )?;
        let output = create_texture(device, &signature_texture_desc(), "signature output")?;
        let staging = create_texture(device, &staging_texture_desc(), "signature staging")?;
        Ok(Self {
            processor,
            context: context.clone(),
            input_samples: SurfaceSamplePool::with_capacity(MAX_INPUT_SAMPLES),
            output_samples: SurfaceSamplePool::with_capacity(MAX_OUTPUT_SAMPLES),
            output,
            staging,
            src_width,
            src_height,
            frame_index: 0,
        })
    }

    /// 这个读取器期望的源尺寸。
    pub fn source_size(&self) -> (u32, u32) {
        (self.src_width, self.src_height)
    }

    /// 选中 MFT 的友好名（诊断用）。
    pub fn processor_name(&self) -> &str {
        self.processor.name()
    }

    /// 计算 `texture`（BGRA8）的 16×16 内容签名。
    ///
    /// 每帧只从 GPU 读回 [`SIGNATURE_BYTES`]（1 KiB）：`CopyResource` 到 staging 后
    /// `D3D11_MAP_READ` 一次，哈希完立即 `Unmap`。`Map` 在 GPU 拷贝完成前会阻塞，所以调用方
    /// 必须自己限频（agent 管线是每 4 帧一次），不要逐帧调用。
    pub fn signature(&mut self, texture: &ID3D11Texture2D) -> Result<u64, EncodeError> {
        validate_format(
            texture,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            "signature source",
            self.src_width,
            self.src_height,
        )?;
        self.processor.process(
            &self.context,
            texture,
            &self.output,
            &mut self.input_samples,
            &mut self.output_samples,
            &mut self.frame_index,
        )?;

        // 16×16 默认纹理 → staging。CopyResource 之后 Map 会等待这次 GPU 拷贝完成。
        // SAFETY: 两张纹理都是同尺寸同格式；context 是活接口并由调用方串行使用。
        unsafe { self.context.CopyResource(&self.staging, &self.output) };

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: staging 是 D3D11_USAGE_STAGING + CPU_ACCESS_READ 的活纹理；subresource 0 对
        // 单平面纹理有效；mapped 是正确类型的 out-parameter。
        unsafe {
            self.context
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .map_err(|err| EncodeError::Win32 {
            context: "ID3D11DeviceContext::Map(signature staging)",
            hr: err.code().0,
        })?;

        let row_pitch = mapped.RowPitch as usize;
        let hash = if row_pitch < SIGNATURE_ROW_BYTES || mapped.pData.is_null() {
            Err(EncodeError::InvalidState(
                "signature staging texture has no readable 16-pixel rows",
            ))
        } else {
            // SAFETY: Map 成功时 pData 指向至少 RowPitch × Height 字节的可读区域，
            // row_pitch 已确认不小于一行 64 字节；16 行都在这个范围内。
            Ok(unsafe { hash_mapped_rows(mapped.pData.cast::<u8>(), row_pitch) })
        };
        // SAFETY: 这是与上面 Map 配对的唯一一次 Unmap，资源仍然是活的。
        unsafe { self.context.Unmap(&self.staging, 0) };
        hash
    }
}

/// 一次性计算 `texture` 的签名（每帧新建读取器的便捷入口）。
///
/// 管线内应持有 [`FrameSignatureReader`] 复用纹理/sample；这个函数只给工具与诊断用，它每次
/// 调用都会枚举 MFT 并分配 scratch 纹理，不适合放在每帧路径上。
pub fn frame_signature(
    texture: &ID3D11Texture2D,
    context: &ID3D11DeviceContext,
    device_manager: &DeviceManager,
) -> Result<u64, EncodeError> {
    let desc = gpu::texture_desc(texture);
    // SAFETY: context 是活接口；GetDevice 返回一个新的设备引用。
    let device = unsafe { context.GetDevice() }.map_err(|err| EncodeError::Win32 {
        context: "ID3D11DeviceContext::GetDevice(signature)",
        hr: err.code().0,
    })?;
    let mut reader =
        FrameSignatureReader::new(&device, context, device_manager, desc.Width, desc.Height)?;
    reader.signature(texture)
}

/// 16×16 BGRA8 签名输出纹理：默认用途 + 渲染目标（VP MFT 的输出要求）。
fn signature_texture_desc() -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: SIGNATURE_WIDTH,
        Height: SIGNATURE_HEIGHT,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    }
}

/// 16×16 BGRA8 staging 纹理：唯一允许 CPU `Map` 的资源。
fn staging_texture_desc() -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: SIGNATURE_WIDTH,
        Height: SIGNATURE_HEIGHT,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    }
}

fn create_texture(
    device: &ID3D11Device,
    desc: &D3D11_TEXTURE2D_DESC,
    what: &'static str,
) -> Result<ID3D11Texture2D, EncodeError> {
    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: desc 是完整初始化的描述符，texture 是合法 out-parameter；API 只读描述符。
    unsafe { device.CreateTexture2D(&raw const *desc, None, Some(&mut texture)) }.map_err(
        |err| EncodeError::Win32 {
            context: what,
            hr: err.code().0,
        },
    )?;
    texture.ok_or(EncodeError::Win32 {
        context: "ID3D11Device::CreateTexture2D(signature) returned null",
        hr: E_POINTER.0,
    })
}

/// 按行累加 FNV-1a，跳过 `row_pitch` 里的行尾填充。
///
/// # Safety
///
/// `data` 必须指向一块至少 `row_pitch * SIGNATURE_HEIGHT` 字节的可读映射区域，且
/// `row_pitch >= SIGNATURE_ROW_BYTES`。
unsafe fn hash_mapped_rows(data: *const u8, row_pitch: usize) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for row in 0..SIGNATURE_HEIGHT as usize {
        // SAFETY: 由调用方保证的映射范围覆盖到这里：row < 16，每行偏移小于 row_pitch * 16，
        // 且 row_pitch >= 64，所以 64 字节落在映射内。
        let bytes =
            unsafe { slice::from_raw_parts(data.add(row * row_pitch), SIGNATURE_ROW_BYTES) };
        hash = fnv1a_64_from(hash, bytes);
    }
    hash
}

/// 从 `FNV_OFFSET_BASIS` 开始的 FNV-1a 64 位哈希（测试用的独立入口）。
#[cfg(test)]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    fnv1a_64_from(FNV_OFFSET_BASIS, bytes)
}

/// 在已有哈希上继续累加 FNV-1a 64 位。
fn fnv1a_64_from(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::{
        FNV_OFFSET_BASIS, SIGNATURE_BYTES, SIGNATURE_HEIGHT, SIGNATURE_ROW_BYTES, SIGNATURE_WIDTH,
        fnv1a_64, signature_texture_desc, staging_texture_desc,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

    #[test]
    fn the_signature_is_a_16x16_bgra_frame() {
        assert_eq!(SIGNATURE_WIDTH, 16);
        assert_eq!(SIGNATURE_HEIGHT, 16);
        assert_eq!(SIGNATURE_ROW_BYTES, 64);
        assert_eq!(SIGNATURE_BYTES, 1024, "one Map reads exactly 1 KiB");
    }

    #[test]
    fn fnv1a_matches_the_reference_vectors() {
        assert_eq!(fnv1a_64(b""), FNV_OFFSET_BASIS);
        assert_eq!(fnv1a_64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a_64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn hashing_rows_is_equivalent_to_hashing_their_concatenation() {
        let first = [0x11u8; 64];
        let second = [0x22u8; 64];
        let mut concatenated = Vec::with_capacity(128);
        concatenated.extend_from_slice(&first);
        concatenated.extend_from_slice(&second);

        let by_rows = super::fnv1a_64_from(super::fnv1a_64_from(FNV_OFFSET_BASIS, &first), &second);
        assert_eq!(by_rows, fnv1a_64(&concatenated));
    }

    #[test]
    fn the_output_is_a_render_target_and_the_staging_texture_is_cpu_readable() {
        let output = signature_texture_desc();
        assert_eq!(output.Width, SIGNATURE_WIDTH);
        assert_eq!(output.Height, SIGNATURE_HEIGHT);
        assert_eq!(output.Format, DXGI_FORMAT_B8G8R8A8_UNORM);
        assert_eq!(output.Usage, D3D11_USAGE_DEFAULT);
        assert_eq!(output.BindFlags, D3D11_BIND_RENDER_TARGET.0 as u32);
        assert_eq!(
            output.CPUAccessFlags, 0,
            "the VP output must stay on the GPU"
        );

        let staging = staging_texture_desc();
        assert_eq!(staging.Width, SIGNATURE_WIDTH);
        assert_eq!(staging.Height, SIGNATURE_HEIGHT);
        assert_eq!(staging.Format, DXGI_FORMAT_B8G8R8A8_UNORM);
        assert_eq!(staging.Usage, D3D11_USAGE_STAGING);
        assert_eq!(staging.BindFlags, 0);
        assert_eq!(staging.CPUAccessFlags, D3D11_CPU_ACCESS_READ.0 as u32);
    }

    /// Real GPU check; ignored by default because CI has no D3D11 device.
    ///
    /// Prerequisites: Windows with a D3D11-capable GPU, an interactive desktop session (the
    /// `VideoProcessorMFT` is activated through Media Foundation), and a MinGW-linked build.
    /// Run with `cargo test -p reachly-encode-win --lib -- --ignored`.
    #[test]
    #[ignore = "needs a D3D11 GPU, an interactive desktop session and the Media Foundation VideoProcessorMFT"]
    fn the_gpu_signature_is_stable_for_one_texture_and_changes_with_content() {
        use windows::Win32::Foundation::HMODULE;
        use windows::Win32::Graphics::Direct3D::{
            D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
        };
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
            D3D11_SUBRESOURCE_DATA, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
        };

        use super::{FrameSignatureReader, frame_signature};
        use crate::gpu::DeviceManager;

        const WIDTH: u32 = 1_920;
        const HEIGHT: u32 = 1_200;
        const FEATURE_LEVELS: [windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL; 2] =
            [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];

        fn create_device() -> (ID3D11Device, ID3D11DeviceContext) {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            let mut feature_level = D3D_FEATURE_LEVEL_11_0;
            // SAFETY: out-parameter 都是已初始化的栈变量，FEATURE_LEVELS 在调用期间存活。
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
                .expect("create the D3D11 device");
            }
            (
                device.expect("D3D11CreateDevice returned a device"),
                context.expect("D3D11CreateDevice returned a context"),
            )
        }

        fn solid_texture(
            device: &ID3D11Device,
            pixels: &[u8],
        ) -> windows::Win32::Graphics::Direct3D11::ID3D11Texture2D {
            use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT};
            use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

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
                BindFlags: 0,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let initial = D3D11_SUBRESOURCE_DATA {
                pSysMem: pixels.as_ptr().cast(),
                SysMemPitch: WIDTH * 4,
                SysMemSlicePitch: 0,
            };
            let mut texture = None;
            // SAFETY: desc 与 initial 在调用期间存活；D3D11 在返回前复制初始数据。
            unsafe {
                device.CreateTexture2D(
                    &raw const desc,
                    Some(&raw const initial),
                    Some(&mut texture),
                )
            }
            .expect("create a test texture");
            texture.expect("CreateTexture2D returned a texture")
        }

        windows::core::init_mta().expect("initialise COM (MTA)");
        let (device, context) = create_device();
        let manager = DeviceManager::new(&device).expect("create the DXGI device manager");
        let dark: Vec<u8> = [0x20u8, 0x40, 0x80, 0xff].repeat((WIDTH * HEIGHT) as usize);
        let bright: Vec<u8> = [0xf0u8, 0x10, 0x10, 0xff].repeat((WIDTH * HEIGHT) as usize);
        let first = solid_texture(&device, &dark);
        let second = solid_texture(&device, &bright);

        let mut reader = FrameSignatureReader::new(&device, &context, &manager, WIDTH, HEIGHT)
            .expect("create the signature reader");
        let a = reader
            .signature(&first)
            .expect("signature of the first texture");
        let b = reader
            .signature(&first)
            .expect("second signature of the same texture");
        let c = reader
            .signature(&second)
            .expect("signature of the different texture");
        assert_eq!(a, b, "the same texture must hash identically");
        assert_ne!(a, c, "different content must change the signature");

        let one_shot = frame_signature(&first, &context, &manager).expect("one-shot signature");
        assert_eq!(
            one_shot, a,
            "the convenience function must agree with the reader"
        );

        // Diagnostic only (no timing assertion): the control-path cost the agent pays at ~15 Hz.
        for _ in 0..10 {
            let _ = reader.signature(&first).expect("warm-up signature");
        }
        let started = std::time::Instant::now();
        for _ in 0..100 {
            let _ = reader.signature(&first).expect("measured signature");
        }
        let per_sample = started.elapsed().as_secs_f64() * 1_000.0 / 100.0;
        eprintln!(
            "frame_signature: 1920x1200 -> 16x16, 1 KiB Map: {per_sample:.3} ms/sample (100 samples)"
        );
    }
}
