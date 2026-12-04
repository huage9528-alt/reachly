//! Manual smoke test for the controller window and the D3D11 NV12 renderer.
//!
//! It draws an animated NV12 checkerboard through the real [`RenderTarget`] pipeline (device,
//! flip-model swapchain, `D3DCompile`-compiled NV12 shader, aspect fitting, vsynced present), so a
//! human can confirm window creation, resizing, aspect bars, VSync pacing and cleanup without any
//! network, decoder or other crate.
//!
//! ```text
//! cargo run -p reachly-controller --bin render_probe -- --seconds 5
//! cargo run -p reachly-controller --bin render_probe -- --seconds 10 --video 640x480 --window 1280x720
//! ```
//!
//! The probe always exits by itself after `--seconds` (default 10) or as soon as the window is
//! closed, so it can never leave a process behind. It prints the chosen adapter, the first frame's
//! fitted rect, every resize, and a final frame count / fps verdict.

use std::error::Error;
use std::time::{Duration, Instant};

use reachly_controller::renderer::RenderTarget;
use reachly_controller::window::Window;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_WRITE, D3D11_MAP_WRITE, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::UI::WindowsAndMessaging::{
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SetWindowPos,
};

/// Width of one checkerboard square, in luma pixels.
const SQUARE: u32 = 32;
/// BT.709 limited-range black (`Y = 16`).
const BLACK: u8 = 16;
/// BT.709 limited-range white (`Y = 235`).
const WHITE: u8 = 235;
/// Neutral chroma (`U = V = 128`): the checkerboard is grayscale, so only luma moves.
const NEUTRAL_CHROMA: u8 = 128;
/// Default probe duration.
const DEFAULT_SECONDS: u64 = 10;
/// Default synthetic frame size. 4:3 so the default 16:9 window shows pillarboxing.
const DEFAULT_VIDEO: (u32, u32) = (640, 480);
/// Default window client size.
const DEFAULT_WINDOW: (u32, u32) = (1280, 720);

fn main() -> Result<(), Box<dyn Error>> {
    let options = Options::parse(std::env::args().skip(1))?;
    println!(
        "reachly render_probe: {}s, video {}x{}, window {}x{}",
        options.seconds, options.video.0, options.video.1, options.window.0, options.window.1
    );

    let mut window = Window::new(
        "Reachly render probe (closes itself)",
        options.window.0,
        options.window.1,
    )?;
    let mut renderer = RenderTarget::new(window.hwnd())?;
    println!(
        "adapter: {} (software={}, feature_level={:#x})",
        renderer.adapter().name,
        renderer.adapter().software,
        renderer.feature_level()
    );
    println!(
        "client: {}x{}, hwnd={:?}",
        renderer.client_size().0,
        renderer.client_size().1,
        window.hwnd()
    );

    let mut frame = CheckerboardFrame::new(renderer.device(), options.video)?;
    let started = Instant::now();
    let deadline = Duration::from_secs(options.seconds);
    let mut presented = 0u64;
    let mut resize_events = 0u64;
    let mut last_client = renderer.client_size();
    let mut exit = "timeout";

    // Programmatic resizes exercise WM_SIZE -> ResizeBuffers and the aspect re-fit even when
    // nobody drags the window. They are cheap and make the manual smoke deterministic.
    let resize_steps: [(Duration, (i32, i32)); 2] = [
        (Duration::from_secs(1), (960, 720)),
        (Duration::from_secs(2), (1200, 500)),
    ];
    let mut resize_steps_applied = 0usize;

    while started.elapsed() < deadline {
        while let Some((after, size)) = resize_steps.get(resize_steps_applied).copied() {
            if started.elapsed() < after {
                break;
            }
            println!(
                "requesting window resize: {}x{} (outer size)",
                size.0, size.1
            );
            // SAFETY: the window handle is live and owned by this thread; the SWP_* flags keep
            // the position, z-order and activation unchanged.
            unsafe {
                SetWindowPos(
                    window.hwnd(),
                    None,
                    0,
                    0,
                    size.0,
                    size.1,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                )?
            };
            resize_steps_applied += 1;
        }

        let pump = window.pump();
        if pump.quit {
            exit = "window closed";
            break;
        }
        if pump.resized {
            resize_events += 1;
            let size = window.client_size();
            renderer.resize(size.0, size.1)?;
            if size != last_client {
                println!(
                    "resize: client {}x{} -> fit {:?}",
                    size.0,
                    size.1,
                    reachly_controller::renderer::AspectFit::compute(options.video, size)
                );
                last_client = size;
            }
        }

        let client = renderer.client_size();
        if client.0 == 0 || client.1 == 0 {
            // Minimized: there is nothing to draw; sleep so we do not spin.
            std::thread::sleep(Duration::from_millis(16));
            continue;
        }

        // The phase shift animates the checkerboard; NV12 upload is the probe's only CPU work.
        frame.upload(renderer.context(), (presented as u32).wrapping_mul(2))?;
        renderer.present_nv12(&frame.texture)?;
        presented += 1;
        if presented == 1 {
            println!(
                "first frame: fit {:?} in client {}x{}",
                renderer.last_fit(),
                client.0,
                client.1
            );
        }
    }

    let elapsed = started.elapsed();
    println!();
    println!(
        "presented {presented} frames in {:.2} s ({:.1} fps)",
        elapsed.as_secs_f64(),
        presented as f64 / elapsed.as_secs_f64().max(f64::EPSILON)
    );
    println!(
        "exit: {exit}; resizes: {resize_events}; final client {}x{}",
        renderer.client_size().0,
        renderer.client_size().1
    );
    println!(
        "render target frames_presented: {}",
        renderer.frames_presented()
    );
    let passed = presented > 0;
    println!(
        "verdict: {}",
        if passed {
            "PASS (window opened, shader compiled, frames presented)"
        } else {
            "FAIL (no frame was presented)"
        }
    );

    // Release the swapchain before the window so DXGI never holds a destroyed HWND.
    drop(renderer);
    drop(window);
    if !passed {
        return Err("render probe presented no frames".into());
    }
    Ok(())
}

/// Command-line options.
#[derive(Debug, PartialEq, Eq)]
struct Options {
    /// How long to keep the window open (the probe always terminates by itself).
    seconds: u64,
    /// Synthetic NV12 frame size (must be even).
    video: (u32, u32),
    /// Window client size.
    window: (u32, u32),
}

impl Options {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Self, Box<dyn Error>> {
        let mut options = Self {
            seconds: DEFAULT_SECONDS,
            video: DEFAULT_VIDEO,
            window: DEFAULT_WINDOW,
        };
        while let Some(argument) = args.next() {
            match argument.as_str() {
                "--seconds" => {
                    let value = args.next().ok_or("--seconds requires a number")?;
                    let seconds: u64 = value
                        .parse()
                        .map_err(|_| format!("invalid --seconds: {value}"))?;
                    if seconds == 0 {
                        return Err("--seconds must be at least 1".into());
                    }
                    options.seconds = seconds;
                }
                "--video" => {
                    let value = args.next().ok_or("--video requires WxH")?;
                    options.video = parse_size(&value, "video")?;
                }
                "--window" => {
                    let value = args.next().ok_or("--window requires WxH")?;
                    options.window = parse_size(&value, "window")?;
                }
                other => {
                    return Err(format!(
                        "unknown argument: {other} (usage: --seconds <n> --video <WxH> --window <WxH>)"
                    )
                    .into());
                }
            }
        }
        Ok(options)
    }
}

/// Parse `WxH`, rejecting zero and odd video dimensions (NV12 requires even sizes).
fn parse_size(value: &str, what: &str) -> Result<(u32, u32), Box<dyn Error>> {
    let (width, height) = value
        .split_once('x')
        .ok_or_else(|| format!("invalid --{what} size: {value} (expected WxH)"))?;
    let width: u32 = width
        .parse()
        .map_err(|_| format!("invalid --{what} width: {value}"))?;
    let height: u32 = height
        .parse()
        .map_err(|_| format!("invalid --{what} height: {value}"))?;
    if width == 0 || height == 0 {
        return Err(format!("--{what} size must be non-zero: {value}").into());
    }
    if what == "video" && (!width.is_multiple_of(2) || !height.is_multiple_of(2)) {
        return Err(format!("--video size must be even for NV12: {value}").into());
    }
    Ok((width, height))
}

/// A reusable NV12 texture pair (staging + shader-resource texture) plus its CPU pixel buffer.
struct CheckerboardFrame {
    width: u32,
    height: u32,
    /// `D3D11_USAGE_DEFAULT` + `D3D11_BIND_SHADER_RESOURCE`: what the renderer samples.
    texture: ID3D11Texture2D,
    /// `D3D11_USAGE_STAGING` + `D3D11_CPU_ACCESS_WRITE`: the probe's upload surface.
    staging: ID3D11Texture2D,
    /// Packed NV12 pixels (Y plane followed by interleaved UV plane).
    pixels: Vec<u8>,
}

impl CheckerboardFrame {
    fn new(device: &ID3D11Device, (width, height): (u32, u32)) -> Result<Self, Box<dyn Error>> {
        if width < 2 || height < 2 {
            return Err("the synthetic video must be at least 2x2".into());
        }
        let staging = create_nv12_texture(device, width, height, true)?;
        let texture = create_nv12_texture(device, width, height, false)?;
        let pixels = vec![0u8; nv12_len(width, height)];
        Ok(Self {
            width,
            height,
            texture,
            staging,
            pixels,
        })
    }

    /// Fill the checkerboard for `phase` and upload it to the GPU texture.
    fn upload(&mut self, context: &ID3D11DeviceContext, phase: u32) -> Result<(), Box<dyn Error>> {
        fill_checkerboard(&mut self.pixels, self.width, self.height, phase);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `staging` is a live CPU-writable NV12 texture; `mapped` is a correctly typed
        // out-parameter; the row copies below stay inside the mapped allocation.
        unsafe {
            context.Map(&self.staging, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))?;
            let pitch = mapped.RowPitch as usize;
            let base = mapped.pData.cast::<u8>();
            let row_bytes = self.width as usize;
            let y_plane = &self.pixels[..row_bytes * self.height as usize];
            for row in 0..self.height as usize {
                std::ptr::copy_nonoverlapping(
                    y_plane[row * row_bytes..].as_ptr(),
                    base.add(row * pitch),
                    row_bytes,
                );
            }
            let chroma_rows = self.height as usize / 2;
            let chroma_plane = &self.pixels[row_bytes * self.height as usize..];
            let chroma_offset = pitch * self.height as usize;
            for row in 0..chroma_rows {
                std::ptr::copy_nonoverlapping(
                    chroma_plane[row * row_bytes..].as_ptr(),
                    base.add(chroma_offset + row * pitch),
                    row_bytes,
                );
            }
            context.Unmap(&self.staging, 0);
            context.CopyResource(&self.texture, &self.staging);
        }
        Ok(())
    }
}

/// Create an NV12 staging (CPU-writable) or shader-resource texture.
fn create_nv12_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    staging: bool,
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
    // SAFETY: `desc` is fully initialized and `texture` is a valid out-parameter.
    unsafe { device.CreateTexture2D(&raw const desc, None, Some(&mut texture)) }?;
    texture.ok_or_else(|| "ID3D11Device::CreateTexture2D returned no texture".into())
}

/// Length of a packed NV12 buffer: full luma plus half-height, half-width interleaved chroma.
fn nv12_len(width: u32, height: u32) -> usize {
    let luma = usize::try_from(width).unwrap_or(0) * usize::try_from(height).unwrap_or(0);
    luma + luma / 2
}

/// Fill `pixels` with a BT.709 limited-range checkerboard.
///
/// `phase` shifts the pattern horizontally, which makes the animation obvious. Chroma is neutral
/// 128 so the image is grayscale and any colour cast would be a shader bug.
fn fill_checkerboard(pixels: &mut [u8], width: u32, height: u32, phase: u32) {
    let luma_len = width as usize * height as usize;
    for y in 0..height {
        for x in 0..width {
            let square = ((x.wrapping_add(phase) / SQUARE) + (y / SQUARE)) % 2;
            pixels[y as usize * width as usize + x as usize] =
                if square == 0 { BLACK } else { WHITE };
        }
    }
    pixels[luma_len..].fill(NEUTRAL_CHROMA);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_defaults() {
        assert_eq!(
            Options::parse(std::iter::empty()).expect("defaults"),
            Options {
                seconds: DEFAULT_SECONDS,
                video: DEFAULT_VIDEO,
                window: DEFAULT_WINDOW,
            }
        );
    }

    #[test]
    fn parses_explicit_sizes_and_seconds() {
        let args = [
            "--seconds",
            "5",
            "--video",
            "320x240",
            "--window",
            "800x600",
        ]
        .into_iter()
        .map(String::from);
        assert_eq!(
            Options::parse(args).expect("explicit options"),
            Options {
                seconds: 5,
                video: (320, 240),
                window: (800, 600),
            }
        );
    }

    #[test]
    fn rejects_zero_seconds() {
        assert!(Options::parse(["--seconds", "0"].into_iter().map(String::from)).is_err());
    }

    #[test]
    fn rejects_odd_video_sizes() {
        assert!(parse_size("641x480", "video").is_err());
        assert!(parse_size("640x481", "video").is_err());
        assert!(parse_size("640x480", "video").is_ok());
        // Odd window sizes are fine: they only affect the fitted rect.
        assert!(parse_size("801x601", "window").is_ok());
    }

    #[test]
    fn nv12_length_matches_the_plane_layout() {
        assert_eq!(nv12_len(640, 480), 640 * 480 + 320 * 240 * 2);
        assert_eq!(nv12_len(2, 2), 4 + 2);
    }

    #[test]
    fn checkerboard_uses_limited_range_luma_and_neutral_chroma() {
        let (width, height) = (64, 64);
        let mut pixels = vec![0u8; nv12_len(width, height)];
        fill_checkerboard(&mut pixels, width, height, 0);
        let luma = &pixels[..width as usize * height as usize];
        assert!(luma.iter().all(|value| *value == BLACK || *value == WHITE));
        assert_eq!(luma[0], BLACK);
        assert_eq!(luma[SQUARE as usize], WHITE);
        assert_eq!(luma[width as usize * SQUARE as usize], WHITE);
        let chroma = &pixels[width as usize * height as usize..];
        assert!(chroma.iter().all(|value| *value == NEUTRAL_CHROMA));
    }

    #[test]
    fn checkerboard_animation_shifts_the_pattern() {
        let (width, height) = (64, 64);
        let mut still = vec![0u8; nv12_len(width, height)];
        let mut shifted = vec![0u8; nv12_len(width, height)];
        fill_checkerboard(&mut still, width, height, 0);
        fill_checkerboard(&mut shifted, width, height, SQUARE);
        assert_ne!(
            still[..width as usize * height as usize],
            shifted[..width as usize * height as usize],
            "a full-square phase shift must move the checkerboard"
        );
    }
}
