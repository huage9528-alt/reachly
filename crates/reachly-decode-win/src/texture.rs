//! 解码输出的纹理管理。
//!
//! 解码器永远不把显存里的像素读回 CPU（AGENTS.md 红线 1），这里做两件事：
//!
//! 1. **硬解**：解码 MFT 给出的是显存里的 NV12 surface（通常还是一整个 texture array 的
//!    某个 subresource）。本模块把它在 GPU 内 `CopySubresourceRegion` 到一张自有纹理：
//!    - 消费方拿到的纹理带 `D3D11_BIND_SHADER_RESOURCE`，渲染线程可以直接建 SRV，
//!      不必依赖解码器 surface 的绑定标志；
//!    - 消费方可以安全持有几帧：纹理来自一个有 [`FRAME_TEXTURE_RING`] 张纹理的环形池，
//!      一张纹理要等再解出 3 帧才会被复用；解码器内部待交付队列深度被锁死在
//!      `FRAME_TEXTURE_RING - 1`，所以**尚未交付**的帧永远不会被覆盖。
//! 2. **软解**：解码器只能把 NV12 写进系统内存。这条路径绕不开 CPU，属于显式标注的
//!    降级路径（`DecoderBackend::Software`）：系统内存 → staging 纹理 → `CopyResource`
//!    到自有纹理。热路径上不分配新的 COM 对象（staging 与环形池按尺寸复用）。
//!
//! # 尺寸语义
//!
//! H.264 解码器输出的 NV12 纹理按 16 对齐（例如 1920×1080 会分配成 1920×1088），
//! 可见尺寸由输出媒体类型的 `MF_MT_MINIMUM_DISPLAY_APERTURE` 给出。本模块持有的是
//! **coded 尺寸**（与解码器 surface 一致，`CopySubresourceRegion` 才合法），
//! [`crate::DecodedFrame`] 上报的是**可见尺寸**，渲染方按可见尺寸计算比例与 UV。

use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_WRITE, D3D11_MAP_WRITE, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};

use crate::DecodeError;

/// 环形纹理数量。
///
/// 解码器内部「已解出、待交付」队列的上限必须**严格小于**这个数（见
/// `mft::MAX_READY_FRAMES` 的 const 断言）：待交付帧持有环形池里的纹理，队列一旦达到环
/// 大小，下一次解码就会覆盖仍被持有的纹理。3 张让队列最多 2 帧，同时把显存占用限制在
/// 3 帧 NV12（4K 下约 37 MB）。
pub(crate) const FRAME_TEXTURE_RING: usize = 3;

/// 解码输出纹理的环形池 + 软件上传用的 staging 纹理。
///
/// 尺寸变化（分辨率切换）时整体重建；同一尺寸下热路径只做 GPU 拷贝，不分配对象。
pub(crate) struct FrameTextures {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// 当前纹理按 coded 尺寸创建；`None` 表示还没建过。
    coded: Option<(u32, u32)>,
    ring: Vec<ID3D11Texture2D>,
    next: usize,
    staging: Option<ID3D11Texture2D>,
}

impl FrameTextures {
    /// 基于调用方的 D3D11 设备与立即上下文创建空的纹理池（第一帧时按尺寸延迟分配）。
    pub(crate) fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> Self {
        Self {
            device,
            context,
            coded: None,
            ring: Vec::new(),
            next: 0,
            staging: None,
        }
    }

    /// 把解码器 surface 的一个 subresource 拷进自有纹理，返回本轮可用的纹理。
    ///
    /// `coded` 是解码器输出媒体类型给出的 coded 尺寸；surface 必须与它一致，否则
    /// `CopySubresourceRegion` 会越界（D3D11 运行时不保证报错）。
    pub(crate) fn copy_surface(
        &mut self,
        coded: (u32, u32),
        source: &ID3D11Texture2D,
        subresource: u32,
    ) -> Result<ID3D11Texture2D, DecodeError> {
        self.ensure(coded)?;
        let desc = texture_desc(source);
        if desc.Width != coded.0 || desc.Height != coded.1 || desc.Format != DXGI_FORMAT_NV12 {
            return Err(DecodeError::InvalidState(
                "decoder surface does not match the negotiated nv12 output type",
            ));
        }
        let destination = self.next_texture()?;
        // SAFETY: 两张纹理都是活的 NV12、同尺寸；subresource 0 对单平面纹理总是有效，
        // source 的 subresource 来自解码器 sample 的 IMFDXGIBuffer。立即上下文由调用方
        // 保证不在别的线程并发使用。
        unsafe {
            self.context
                .CopySubresourceRegion(&destination, 0, 0, 0, 0, source, subresource, None);
        }
        Ok(destination)
    }

    /// 把系统内存里的 NV12 帧上传到 staging 纹理，再 GPU 内拷进自有纹理。
    ///
    /// `stride` 是系统内存里每行的字节数（来自输出媒体类型的 `MF_MT_DEFAULT_STRIDE`，
    /// 缺省为 coded 宽度）；色度平面紧跟在亮度平面之后，偏移 `stride * height`。
    pub(crate) fn upload_nv12(
        &mut self,
        coded: (u32, u32),
        stride: u32,
        data: &[u8],
    ) -> Result<ID3D11Texture2D, DecodeError> {
        self.ensure(coded)?;
        let (width, height) = coded;
        let chroma_rows = height.div_ceil(2);
        let needed = stride
            .saturating_mul(height.saturating_add(chroma_rows))
            .max(1);
        if data.len() < needed as usize {
            return Err(DecodeError::BufferTooSmall {
                needed,
                capacity: u32::try_from(data.len()).unwrap_or(u32::MAX),
            });
        }
        let staging = self
            .staging
            .as_ref()
            .ok_or(DecodeError::InvalidState("decoder staging texture missing"))?
            .clone();

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: staging 是活的、CPU 可写的 NV12 纹理；mapped 是正确类型的 out-parameter。
        unsafe {
            self.context
                .Map(&staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
        }
        .map_err(|err| mf_error("ID3D11DeviceContext::Map(decoder staging)", &err))?;
        let row_pitch = mapped.RowPitch as usize;
        if mapped.pData.is_null() || row_pitch < width as usize {
            // SAFETY: 与上面的 Map 配对；失败路径也必须 Unmap，否则纹理一直处于映射状态。
            unsafe { self.context.Unmap(&staging, 0) };
            return Err(DecodeError::InvalidState(
                "decoder staging texture returned an unusable mapping",
            ));
        }
        // SAFETY: Map 保证 [pData, pData + RowPitch * (height + height/2)) 在 Unmap 前可写；
        // 源切片长度已按 stride * (height + height/2) 校验过。NV12 的色度平面从
        // 第 `height` 行开始（D3D11 对平面格式的映射布局）。
        unsafe {
            let destination = mapped.pData.cast::<u8>();
            copy_plane(data, destination, row_pitch, stride, width, height, 0, 0);
            copy_plane(
                data,
                destination,
                row_pitch,
                stride,
                width,
                chroma_rows,
                stride as usize * height as usize,
                row_pitch * height as usize,
            );
        }
        // SAFETY: 与上面的 Map 配对，数据已经写入 staging。
        unsafe { self.context.Unmap(&staging, 0) };

        let destination = self.next_texture()?;
        // SAFETY: 两张纹理都是活的、同尺寸的 NV12；staging 与目标纹理的拷贝是 D3D11 允许的。
        unsafe { self.context.CopyResource(&destination, &staging) };
        Ok(destination)
    }

    /// 尺寸变化时重建纹理池，否则什么都不做（热路径）。
    fn ensure(&mut self, coded: (u32, u32)) -> Result<(), DecodeError> {
        if coded.0 < 2 || coded.1 < 2 || !coded.0.is_multiple_of(2) || !coded.1.is_multiple_of(2) {
            return Err(DecodeError::InvalidState(
                "nv12 textures require even, non-zero dimensions",
            ));
        }
        if self.coded == Some(coded) {
            return Ok(());
        }
        let mut ring = Vec::with_capacity(FRAME_TEXTURE_RING);
        for _ in 0..FRAME_TEXTURE_RING {
            ring.push(create_texture(&self.device, coded, false)?);
        }
        self.staging = Some(create_texture(&self.device, coded, true)?);
        self.ring = ring;
        self.next = 0;
        self.coded = Some(coded);
        Ok(())
    }

    /// 取环形池里的下一张纹理（`ensure` 之后才可调用）。
    fn next_texture(&mut self) -> Result<ID3D11Texture2D, DecodeError> {
        if self.ring.is_empty() {
            return Err(DecodeError::InvalidState(
                "decoder frame texture ring is empty",
            ));
        }
        let texture = self.ring[self.next].clone();
        self.next = (self.next + 1) % self.ring.len();
        Ok(texture)
    }
}

/// 把 `rows` 行、每行 `width` 字节的数据从系统内存拷进映射区。
///
/// `source_offset` / `destination_offset` 分别是源、目标平面的起始偏移（NV12 的色度平面
/// 不在 0 偏移）。抽成独立函数便于对行距/平面偏移做单元测试。
#[allow(clippy::too_many_arguments)]
unsafe fn copy_plane(
    source: &[u8],
    destination: *mut u8,
    destination_pitch: usize,
    source_pitch: u32,
    width: u32,
    rows: u32,
    source_offset: usize,
    destination_offset: usize,
) {
    let row_length = width as usize;
    for row in 0..rows as usize {
        let source_row = source_offset + row * source_pitch as usize;
        let destination_row = destination_offset + row * destination_pitch;
        // SAFETY: 调用方已保证源切片覆盖 source_offset + rows*stride、
        // 目标映射区覆盖 destination_offset + rows*destination_pitch，且两边都至少
        // row_length 字节；两个区间不重叠（一个在系统内存、一个在映射显存）。
        unsafe {
            std::ptr::copy_nonoverlapping(
                source.as_ptr().add(source_row),
                destination.add(destination_row),
                row_length,
            );
        }
    }
}

/// 创建一张 NV12 纹理。
///
/// `staging == true` 用于软件解码上传（CPU 可写、不能被 shader 采样）；
/// `staging == false` 是交给渲染的帧纹理（`D3D11_USAGE_DEFAULT` +
/// `D3D11_BIND_SHADER_RESOURCE`，渲染线程可以直接建 SRV）。
fn create_texture(
    device: &ID3D11Device,
    coded: (u32, u32),
    staging: bool,
) -> Result<ID3D11Texture2D, DecodeError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: coded.0,
        Height: coded.1,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: if staging {
            D3D11_USAGE_STAGING
        } else {
            D3D11_USAGE_DEFAULT
        },
        BindFlags: if staging {
            0
        } else {
            D3D11_BIND_SHADER_RESOURCE.0 as u32
        },
        CPUAccessFlags: if staging {
            D3D11_CPU_ACCESS_WRITE.0 as u32
        } else {
            0
        },
        MiscFlags: 0,
    };
    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: desc 是完整初始化的描述符，texture 是合法 out-parameter。
    unsafe { device.CreateTexture2D(&raw const desc, None, Some(&mut texture)) }.map_err(
        |err| DecodeError::Win32 {
            context: "ID3D11Device::CreateTexture2D(decoder frame)",
            hr: err.code().0,
        },
    )?;
    texture.ok_or(DecodeError::Win32 {
        context: "ID3D11Device::CreateTexture2D returned no texture",
        hr: windows::Win32::Foundation::E_POINTER.0,
    })
}

/// 读纹理描述。调用方已保证纹理是活的。
pub(crate) fn texture_desc(texture: &ID3D11Texture2D) -> D3D11_TEXTURE2D_DESC {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: GetDesc 只把描述写进这个正确类型的 out-parameter。
    unsafe { texture.GetDesc(&raw mut desc) };
    desc
}

/// 把一次失败的 Media Foundation 调用转成 [`DecodeError::MediaFoundation`]。
fn mf_error(context: &'static str, error: &windows::core::Error) -> DecodeError {
    DecodeError::MediaFoundation {
        context,
        hr: error.code().0,
    }
}

#[cfg(test)]
mod tests {
    use super::copy_plane;

    /// 用一块模拟的映射区验证 NV12 的行距与色度平面偏移。
    ///
    /// 这是上传路径里唯一能脱离 D3D11 单测的部分：行距对齐、Y/UV 平面偏移、行尾 padding
    /// 不被写入。`copy_plane` 是 `unsafe` 的，但测试里的两个缓冲区都是本地 `Vec`，
    /// 长度按调用约定给足。
    #[test]
    fn copies_the_luma_plane_with_row_padding() {
        // 源：2 行、stride 4，宽度 3；行尾 1 字节 padding 必须被丢弃。
        let source = [1u8, 2, 3, 0xEE, 4, 5, 6, 0xEE];
        let mut destination = [0u8; 12];
        let destination_pitch = 6usize;
        // SAFETY: 目标缓冲区 12 字节，2 行 * pitch 6 + 宽度 3 在范围内；源切片长度足够。
        unsafe {
            copy_plane(
                &source,
                destination.as_mut_ptr(),
                destination_pitch,
                4,
                3,
                2,
                0,
                0,
            );
        }
        assert_eq!(
            destination,
            [1, 2, 3, 0, 0, 0, 4, 5, 6, 0, 0, 0],
            "luma rows are copied row by row into the mapped pitch"
        );
    }

    #[test]
    fn copies_the_chroma_plane_at_its_plane_offset() {
        // 源布局：Y 平面 1 行（stride 4）+ 色度平面 1 行（stride 4）。
        let source = [0u8, 0, 0, 0, 100, 101, 102, 0xEE];
        let mut destination = [0u8; 16];
        // SAFETY: 目标缓冲区 16 字节，色度平面偏移 6、1 行 * pitch 6 在范围内。
        unsafe {
            copy_plane(&source, destination.as_mut_ptr(), 6, 4, 3, 1, 4, 6);
        }
        assert_eq!(&destination[6..9], &[100, 101, 102]);
        assert_eq!(&destination[..6], &[0u8; 6], "luma region untouched");
    }
}
