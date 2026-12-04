//! Pure-math tests for the controller renderer.
//!
//! These tests must pass on a machine **without a GPU and without a desktop**: they only cover
//! the integer aspect-fit arithmetic, the NV12 UV normalization and the HLSL source contract.
//! Anything that touches D3D11 lives behind `#[ignore]` in `src/renderer.rs` or in the
//! `render_probe` manual smoke test.

use reachly_controller::renderer::{AspectFit, NV12_SHADER_HLSL, nv12_uv_scale};
use reachly_controller::stats::RollingStats;

/// The brief's canonical case: 4:3 content in a 16:9 client gets pillarboxed.
#[test]
fn pillarboxes_4_by_3_in_16_by_9() {
    let r = AspectFit::compute((1024, 768), (1920, 1080));
    assert_eq!(r.width, 1440, "4:3 scaled to the client height");
    assert_eq!(r.x, 240, "centered horizontally");
    assert_eq!(r.height, 1080, "uses the full client height");
    assert_eq!(r.y, 0);
}

/// Ultrawide content in a 16:9 client gets letterboxed: full width, bars top and bottom.
#[test]
fn letterboxes_ultrawide() {
    let r = AspectFit::compute((2560, 1080), (1920, 1080));
    assert_eq!(r.x, 0);
    assert_eq!(r.width, 1920, "uses the full client width");
    assert_eq!(r.height, 810);
    assert_eq!(r.y, 135, "centered vertically");
    assert!(r.y > 0, "letterboxed");
}

/// Matching aspect ratios fill the client with no bars, modulo integer rounding.
#[test]
fn matching_aspect_fills_the_client() {
    let r = AspectFit::compute((1280, 720), (1920, 1080));
    assert_eq!(
        r,
        AspectFit {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080
        }
    );
}

#[test]
fn zero_video_size_produces_an_empty_rect() {
    assert_eq!(
        AspectFit::compute((0, 0), (1920, 1080)),
        AspectFit::default()
    );
    assert_eq!(
        AspectFit::compute((1920, 0), (1920, 1080)),
        AspectFit::default()
    );
    assert_eq!(
        AspectFit::compute((0, 1080), (1920, 1080)),
        AspectFit::default()
    );
}

#[test]
fn zero_client_size_produces_an_empty_rect() {
    assert_eq!(
        AspectFit::compute((1920, 1080), (0, 0)),
        AspectFit::default()
    );
    assert_eq!(
        AspectFit::compute((1920, 1080), (0, 1080)),
        AspectFit::default()
    );
    assert_eq!(
        AspectFit::compute((1920, 1080), (1920, 0)),
        AspectFit::default()
    );
}

/// The fitted rect must be centered, inside the client, and never zero-sized for non-zero inputs.
#[test]
fn fit_is_centered_and_never_exceeds_the_client() {
    let clients = [(100, 100), (1920, 1080), (1080, 1920), (1, 1), (333, 701)];
    let videos = [
        (1024, 768),
        (2560, 1080),
        (1080, 1920),
        (1, 1),
        (16, 9),
        (4, 3),
    ];
    for client in clients {
        for video in videos {
            let r = AspectFit::compute(video, client);
            let fitted = AspectFit {
                x: r.x,
                y: r.y,
                width: r.width,
                height: r.height,
            };
            assert!(
                r.width > 0 && r.height > 0,
                "{video:?} in {client:?} gave {fitted:?}"
            );
            assert!(
                r.x.saturating_add(r.width) <= client.0,
                "{video:?} in {client:?} overflows horizontally: {fitted:?}"
            );
            assert!(
                r.y.saturating_add(r.height) <= client.1,
                "{video:?} in {client:?} overflows vertically: {fitted:?}"
            );
            assert_eq!(
                r.x,
                (client.0 - r.width) / 2,
                "not centered horizontally: {fitted:?}"
            );
            assert_eq!(
                r.y,
                (client.1 - r.height) / 2,
                "not centered vertically: {fitted:?}"
            );
        }
    }
}

/// A tiny client still yields a drawable (non-zero) viewport: the driver cannot draw 0xN.
#[test]
fn tiny_clients_still_get_a_drawable_rect() {
    let r = AspectFit::compute((1920, 1080), (1, 1000));
    assert!(r.width >= 1 && r.height >= 1);
    assert!(r.x < 1000);
}

/// NV12 UVs are normalized against the **coded** texture size, so the 16-aligned padding row of
/// a 1920x1080 frame inside a 1920x1088 texture is never sampled.
#[test]
fn uv_scale_uses_the_visible_area_of_a_padded_texture() {
    let scale = nv12_uv_scale((1920, 1080), (1920, 1088));
    assert!((scale[0] - 1.0).abs() < f32::EPSILON);
    assert!((scale[1] - 1080.0 / 1088.0).abs() < 1e-6);
}

#[test]
fn uv_scale_of_an_unpadded_texture_is_one() {
    assert_eq!(nv12_uv_scale((1920, 1080), (1920, 1080)), [1.0, 1.0]);
}

#[test]
fn uv_scale_is_clamped_to_the_texture() {
    assert_eq!(nv12_uv_scale((2000, 1200), (1920, 1088)), [1.0, 1.0]);
    assert_eq!(nv12_uv_scale((1920, 1080), (0, 0)), [0.0, 0.0]);
}

/// Both visible dimensions must be scaled independently so the chroma plane (half resolution)
/// shares the same normalized UVs as luma.
#[test]
fn uv_scale_scales_each_axis_independently() {
    let scale = nv12_uv_scale((1280, 720), (1280, 736));
    assert_eq!(scale[0], 1.0);
    assert!((scale[1] - 720.0 / 736.0).abs() < 1e-6);
}

/// R4: the HLSL is compiled at startup, so the constant must contain the full NV12 pipeline.
/// The renderer samples R8 luma and R8G8 chroma and scales UVs by `uv_scale`.
#[test]
fn shader_declares_nv12_sampling() {
    assert!(
        NV12_SHADER_HLSL.contains("Texture2D<float>"),
        "luma is R8_UNORM"
    );
    assert!(
        NV12_SHADER_HLSL.contains("Texture2D<float2>"),
        "chroma is R8G8_UNORM"
    );
    assert!(
        NV12_SHADER_HLSL.contains("register(t0)"),
        "luma SRV slot is part of the API contract"
    );
    assert!(
        NV12_SHADER_HLSL.contains("register(t1)"),
        "chroma SRV slot is part of the API contract"
    );
}

#[test]
fn shader_scales_uvs_by_the_visible_fraction() {
    assert!(NV12_SHADER_HLSL.contains("uv_scale"));
    assert!(
        NV12_SHADER_HLSL.contains("register(b0)"),
        "uv_scale rides in a constant buffer"
    );
}

#[test]
fn shader_converts_bt709_limited_range_to_rgb() {
    // BT.709 limited range: Y 16..235, U/V 16..240. The exact coefficients are part of the
    // visual contract (wrong range = washed out or crushed blacks).
    assert!(NV12_SHADER_HLSL.contains("16.0 / 255.0"));
    assert!(NV12_SHADER_HLSL.contains("219.0"));
    assert!(NV12_SHADER_HLSL.contains("224.0"));
    assert!(NV12_SHADER_HLSL.contains("1.5748"));
    assert!(NV12_SHADER_HLSL.contains("1.8556"));
}

#[test]
fn empty_stats_have_no_percentiles() {
    let stats = RollingStats::new(16);
    assert!(stats.is_empty());
    assert_eq!(stats.p50(), None);
    assert_eq!(stats.p95(), None);
}

#[test]
fn stats_use_nearest_rank_percentiles() {
    let mut stats = RollingStats::new(100);
    for sample in 1..=100 {
        stats.push(sample as f32);
    }
    assert_eq!(stats.len(), 100);
    assert_eq!(stats.p50(), Some(51.0));
    assert_eq!(stats.p95(), Some(95.0));
}

#[test]
fn stats_keep_only_the_latest_samples() {
    let mut stats = RollingStats::new(3);
    for sample in [1.0, 2.0, 3.0, 4.0] {
        stats.push(sample);
    }
    assert_eq!(stats.len(), 3);
    assert_eq!(stats.p50(), Some(3.0), "1.0 was evicted");
}

#[test]
fn stats_capacity_zero_is_clamped_to_one() {
    let mut stats = RollingStats::new(0);
    stats.push(7.0);
    stats.push(9.0);
    assert_eq!(stats.len(), 1);
    assert_eq!(stats.p50(), Some(9.0));
}

#[test]
fn stats_ignore_non_finite_samples() {
    let mut stats = RollingStats::new(4);
    stats.push(10.0);
    stats.push(f32::NAN);
    stats.push(f32::INFINITY);
    assert_eq!(stats.len(), 1);
    assert_eq!(stats.p50(), Some(10.0));
}

#[test]
fn stats_can_be_cleared() {
    let mut stats = RollingStats::new(4);
    stats.push(1.0);
    stats.clear();
    assert!(stats.is_empty());
    assert_eq!(stats.p95(), None);
}
