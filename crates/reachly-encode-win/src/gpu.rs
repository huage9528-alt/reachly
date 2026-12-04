//! Media Foundation 平台启动、DXGI device manager 与 GPU 纹理 → `IMFSample` 的公共封装。
//!
//! 转换器与编码器都要把「一张 D3D11 纹理」包成 Media Foundation 的 sample，并且都要求
//! 同一个 `IMFDXGIDeviceManager` 把 MFT 绑到共享设备上，所以这两件事放在一个模块里，
//! 由 [`DeviceManager`] 统一持有。MFT 收到的是 manager 指针而不是 COM 引用，因此
//! [`DeviceManager`] 可以 `Clone`：每个 MFT 持有自己那份引用，保证 manager 比 MFT 活得久。

use std::ffi::c_void;
use std::slice;
use std::sync::OnceLock;

use tracing::debug;
use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType, IMFSample,
    IMFTransform, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_VERSION, MFCreateDXGIDeviceManager,
    MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateSample, MFMediaType_Video,
    MFSTARTUP_FULL, MFStartup, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_SET_D3D_MANAGER,
    MFT_REGISTER_TYPE_INFO, MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{GUID, Interface, PWSTR};

use crate::error::EncodeError;

/// Media Foundation 是否已经启动成功的进程级缓存。
///
/// `MFStartup` 是引用计数的，但本 crate 有意**不**调用 `MFShutdown`：MF 在进程剩余生命周期内
/// 保持可用，避免某个 `Encoder` 被 drop 时把别的线程还在用的平台关掉。进程退出时由系统回收。
static STARTUP: OnceLock<Result<(), i32>> = OnceLock::new();

/// 确保 Media Foundation 平台已启动（进程内只真正调用一次 `MFStartup`）。
///
/// 调用方仍需自己初始化 COM（编码线程用 MTA），因为 MFT 的激活走 COM。
pub fn ensure_media_foundation() -> Result<(), EncodeError> {
    let outcome = STARTUP.get_or_init(|| {
        // SAFETY: MFStartup 只接受两个标量参数；MF_VERSION/MFSTARTUP_FULL 是 SDK 常量。
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.map_err(|err| err.code().0)
    });
    match *outcome {
        Ok(()) => Ok(()),
        Err(hr) => Err(EncodeError::MediaFoundation {
            context: "MFStartup",
            hr,
        }),
    }
}

/// 把一次失败的 Media Foundation 调用转成 [`EncodeError::MediaFoundation`]。
pub(crate) fn mf_error(context: &'static str, error: &windows::core::Error) -> EncodeError {
    EncodeError::MediaFoundation {
        context,
        hr: error.code().0,
    }
}

/// 共享的 DXGI device manager。
///
/// 转换与编码必须使用同一个 manager（同一块 D3D11 设备），否则纹理不能直接在两个 MFT 之间
/// 传递。`Clone` 只是复制 COM 引用，不会重新 `ResetDevice`。
#[derive(Clone)]
pub struct DeviceManager {
    manager: IMFDXGIDeviceManager,
}

impl DeviceManager {
    /// 在给定 D3D11 设备上创建 manager 并设置 reset token。
    pub fn new(device: &ID3D11Device) -> Result<Self, EncodeError> {
        ensure_media_foundation()?;
        let mut reset_token = 0u32;
        let mut manager: Option<IMFDXGIDeviceManager> = None;
        // SAFETY: 两个 out-parameter 都是已初始化的栈变量；成功时返回一个新的 manager 引用
        // 并写入 reset token。
        unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut manager) }
            .map_err(|err| mf_error("MFCreateDXGIDeviceManager", &err))?;
        let manager = manager.ok_or(EncodeError::MediaFoundation {
            context: "MFCreateDXGIDeviceManager returned a null manager",
            hr: E_POINTER.0,
        })?;
        // SAFETY: `device` 是调用方持有的活设备，`reset_token` 来自刚刚创建它的
        // MFCreateDXGIDeviceManager，token 与 manager 必须配对。
        unsafe { manager.ResetDevice(device, reset_token) }
            .map_err(|err| mf_error("IMFDXGIDeviceManager::ResetDevice", &err))?;
        debug!("created the DXGI device manager");
        Ok(Self { manager })
    }

    /// 把 manager 绑到 MFT 上。必须在协商输入/输出类型**之前**调用。
    pub fn bind(&self, transform: &IMFTransform) -> Result<(), EncodeError> {
        // SAFETY: MFT_MESSAGE_SET_D3D_MANAGER 要求 ulParam 是 IMFDXGIDeviceManager 指针；
        // self 由调用方（转换器/编码器）持有，保证比 MFT 活得久。
        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, self.manager.as_raw() as usize)
        }
        .map_err(|err| {
            mf_error(
                "IMFTransform::ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER)",
                &err,
            )
        })
    }

    /// 底层的 `IMFDXGIDeviceManager`。
    pub fn raw(&self) -> &IMFDXGIDeviceManager {
        &self.manager
    }
}

/// 把一张 D3D11 纹理包成 `IMFSample`，供 D3D11-aware 的 MFT 直接当输入/输出缓冲。
///
/// 这是 GPU 路径的关键：sample 里是 `IMFMediaBuffer`（DXGI surface buffer），纹理数据从不
/// 离开显存。`subresource_index` 固定为 0——NV12/BGRA 都是单 subresource 纹理。
///
/// 这是热路径上**唯一**会创建 COM sample 的地方；稳态下由 [`SurfaceSamplePool`] 复用，只有
/// 第一次看到某张纹理时才会走到这里。
pub(crate) fn surface_sample(texture: &ID3D11Texture2D) -> Result<IMFSample, EncodeError> {
    // SAFETY: IID 固定为 ID3D11Texture2D（MF 只接受这个 IID），texture 是活引用，
    // subresource 0 对单平面纹理总是有效；成功时返回一个新的 buffer 引用。
    let buffer: IMFMediaBuffer =
        unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false) }
            .map_err(|err| mf_error("MFCreateDXGISurfaceBuffer", &err))?;
    // SAFETY: MFCreateSample 无指针参数，返回一个新的空 sample。
    let sample = unsafe { MFCreateSample() }.map_err(|err| mf_error("MFCreateSample", &err))?;
    // DXGI surface buffer 的 current length 默认可能为 0；MFT（例如 Intel QSV 编码器）需要它
    // 等于整张纹理的最大长度，否则会把输入当成空缓冲。FFmpeg 的 mfenc 也做同样两步。
    // SAFETY: buffer 是活的 DXGI surface buffer，两个调用只读写它自己的长度字段。
    unsafe {
        let max_length = buffer
            .GetMaxLength()
            .map_err(|err| mf_error("IMFMediaBuffer::GetMaxLength", &err))?;
        buffer
            .SetCurrentLength(max_length)
            .map_err(|err| mf_error("IMFMediaBuffer::SetCurrentLength", &err))?;
        sample
            .AddBuffer(&buffer)
            .map_err(|err| mf_error("IMFSample::AddBuffer", &err))?;
    }
    Ok(sample)
}

/// 「DXGI surface buffer + IMFSample」组合的复用池。
///
/// `IMFSample` 的 buffer 一旦 `AddBuffer` 就不能替换，所以池的单位是「sample + 它包装的那张
/// 纹理」，用纹理接口指针作为身份。管线里的纹理都是长期对象（采集侧纹理池、固定的 NV12
/// 纹理），因此稳态下每张纹理只创建一次 sample，热路径上不再每帧分配 COM 对象。
///
/// 除了省掉分配，复用同一个 `IMFMediaBuffer` 还让 MFT/驱动可以缓存与 buffer 绑定的状态
/// （D3D11 视图、纹理校验结果），这是池化的主要收益来源。
///
/// # 复用前提
///
/// `acquire` 只保证「同一个纹理返回同一个 sample」，**不**判断 MFT 是否仍在引用它；调用方必须
/// 保证上一次使用已经结束（同步 MFT：`ProcessOutput` 返回后；异步编码器：对应输出 sample
/// 返回后，见 `mft::Encoder` 的输入 sample 池）。
pub(crate) struct SurfaceSamplePool {
    entries: Vec<SurfaceSampleEntry>,
    capacity: usize,
}

struct SurfaceSampleEntry {
    key: usize,
    /// 持有纹理引用：保证 `key`（接口指针）在条目存活期间不会被别的对象复用。
    _texture: ID3D11Texture2D,
    sample: IMFSample,
}

impl SurfaceSamplePool {
    /// 创建一个最多缓存 `capacity` 张纹理的池。
    ///
    /// 超过容量时不缓存新纹理（该次调用退化为现场创建、用完即弃），避免调用方不断传入一次性
    /// 纹理时池无界增长。
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Vec::new(),
            capacity,
        }
    }

    /// 取得包装 `texture` 的 sample；同一个纹理始终返回同一个 sample。
    pub(crate) fn acquire(&mut self, texture: &ID3D11Texture2D) -> Result<IMFSample, EncodeError> {
        let key = texture_key(texture);
        if let Some(entry) = self.entries.iter().find(|entry| entry.key == key) {
            return Ok(entry.sample.clone());
        }
        let sample = surface_sample(texture)?;
        if self.entries.len() < self.capacity {
            debug!(
                key = %format!("{key:#x}"),
                cached = self.entries.len() + 1,
                "created a pooled DXGI surface sample for a new texture"
            );
            self.entries.push(SurfaceSampleEntry {
                key,
                _texture: texture.clone(),
                sample: sample.clone(),
            });
        }
        Ok(sample)
    }
}

/// 纹理的稳定身份：D3D11 接口指针。COM 对象存活期间指针不变。
fn texture_key(texture: &ID3D11Texture2D) -> usize {
    texture.as_raw() as usize
}

/// 读纹理描述。调用方已保证纹理是活的。
pub(crate) fn texture_desc(texture: &ID3D11Texture2D) -> D3D11_TEXTURE2D_DESC {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: GetDesc 只把描述写进这个正确类型的 out-parameter。
    unsafe { texture.GetDesc(&raw mut desc) };
    desc
}

/// 枚举某类 MFT，返回它的 `IMFActivate` 列表。
///
/// `MFTEnumEx` 用 `CoTaskMemAlloc` 分配一个指针数组，本函数把每个 activate 克隆成 COM 引用后
/// 立即释放数组，调用方不需要再管内存。
pub(crate) fn enumerate_mfts(
    category: GUID,
    flags: windows::Win32::Media::MediaFoundation::MFT_ENUM_FLAG,
    input_type: Option<&MFT_REGISTER_TYPE_INFO>,
    output_type: Option<&MFT_REGISTER_TYPE_INFO>,
) -> Result<Vec<IMFActivate>, EncodeError> {
    let mut raw: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    let input_ptr = input_type.map(|value| value as *const MFT_REGISTER_TYPE_INFO);
    let output_ptr = output_type.map(|value| value as *const MFT_REGISTER_TYPE_INFO);
    // SAFETY: 两个 out-parameter 是已初始化的栈变量；类型过滤器指向调用方提供的活结构；
    // 成功时 raw 指向一个由 CoTaskMemAlloc 分配的 count 元素数组。
    let result = unsafe {
        windows::Win32::Media::MediaFoundation::MFTEnumEx(
            category, flags, input_ptr, output_ptr, &mut raw, &mut count,
        )
    };
    // SAFETY: 只有 MFTEnumEx 成功且 count > 0 时 raw 才指向有效数组；数组里的每项要么是
    // 活的 activate 指针，要么是 null。
    let activates = if result.is_ok() && !raw.is_null() {
        unsafe { slice::from_raw_parts(raw, count as usize) }
            .iter()
            .filter_map(Option::as_ref)
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    if !raw.is_null() {
        // SAFETY: 数组由 MFTEnumEx 用 CoTaskMemAlloc 分配，所有权在这里转交给我们后立即释放。
        unsafe { CoTaskMemFree(Some(raw as *const c_void)) };
    }
    result.map_err(|err| mf_error("MFTEnumEx", &err))?;
    Ok(activates)
}

/// 设置一个「可拒绝」的 MFT 属性：失败只记 debug，不影响整体配置。
pub(crate) fn set_optional_u32(
    attributes: &IMFAttributes,
    key: &GUID,
    value: u32,
    what: &'static str,
) -> Result<(), i32> {
    // SAFETY: attributes 是活接口，key 是 SDK 常量，value 是标量。
    match unsafe { attributes.SetUINT32(key, value) } {
        Ok(()) => Ok(()),
        Err(err) => {
            debug!(
                attribute = what,
                hr = %format!("{:#x}", err.code().0),
                "mft rejected an optional attribute; continuing"
            );
            Err(err.code().0)
        }
    }
}

/// 创建视频媒体类型（major/subtype/帧尺寸/帧率/像素宽高比/逐行）。
///
/// 这是 MFT 协商类型的必需字段；任何一项设置失败都意味着类型不可能被接受，所以直接返回错误。
pub(crate) fn new_video_type(
    subtype: &GUID,
    width: u32,
    height: u32,
    fps: Option<u32>,
) -> Result<IMFMediaType, EncodeError> {
    // SAFETY: MFCreateMediaType 无指针参数，返回一个新的空媒体类型。
    let media_type =
        unsafe { MFCreateMediaType() }.map_err(|err| mf_error("MFCreateMediaType", &err))?;
    let frame_size = (u64::from(width) << 32) | u64::from(height);
    let pixel_aspect_ratio = (1u64 << 32) | 1u64;
    // SAFETY: 下面每次调用只在新媒体类型上写一个属性，key 是 SDK 常量。
    unsafe {
        media_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|err| mf_error("IMFMediaType::SetGUID(MF_MT_MAJOR_TYPE)", &err))?;
        media_type
            .SetGUID(&MF_MT_SUBTYPE, subtype)
            .map_err(|err| mf_error("IMFMediaType::SetGUID(MF_MT_SUBTYPE)", &err))?;
        media_type
            .SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
            .map_err(|err| mf_error("IMFMediaType::SetUINT64(MF_MT_FRAME_SIZE)", &err))?;
        media_type
            .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pixel_aspect_ratio)
            .map_err(|err| mf_error("IMFMediaType::SetUINT64(MF_MT_PIXEL_ASPECT_RATIO)", &err))?;
        media_type
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|err| mf_error("IMFMediaType::SetUINT32(MF_MT_INTERLACE_MODE)", &err))?;
        if let Some(fps) = fps {
            let frame_rate = (u64::from(fps) << 32) | 1u64;
            media_type
                .SetUINT64(&MF_MT_FRAME_RATE, frame_rate)
                .map_err(|err| mf_error("IMFMediaType::SetUINT64(MF_MT_FRAME_RATE)", &err))?;
        }
    }
    Ok(media_type)
}

/// 读 `IMFActivate` 上的 MFT 友好名（仅用于诊断/能力上报）。
pub(crate) fn friendly_name(activate: &IMFActivate) -> Option<String> {
    let mut value = PWSTR::null();
    let mut length = 0u32;
    // SAFETY: GetAllocatedString 用 CoTaskMemAlloc 分配字符串并写两个 out-parameter。
    if unsafe { activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut value, &mut length) }
        .is_err()
        || value.is_null()
    {
        return None;
    }
    // SAFETY: GetAllocatedString 保证 value 指向以 \0 结尾的 UTF-16 字符串，
    // 且在下面的 CoTaskMemFree 之前一直有效。
    let name = String::from_utf16_lossy(unsafe { value.as_wide() });
    // SAFETY: 字符串由 GetAllocatedString 用 CoTaskMemAlloc 分配，必须用 CoTaskMemFree 释放。
    unsafe { CoTaskMemFree(Some(value.0 as *const c_void)) };
    Some(name)
}
