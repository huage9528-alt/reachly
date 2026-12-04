//! 坐标映射的纯函数测试：
//!
//! - `client_to_normalized`：控端客户区像素 → 协议归一化坐标；
//! - `to_absolute`：归一化坐标 → `SendInput` 绝对坐标。
//!
//! 这些测试不需要桌面：函数只做整数映射与钳制。

use reachly_input_win::{client_to_normalized, to_absolute};

/// 归一化坐标的两端必须原样落到 `0..=65535` 的两端。
#[test]
fn absolute_maps_full_range() {
    assert_eq!(to_absolute(0, 0), (0, 0));
    assert_eq!(to_absolute(65535, 65535), (65535, 65535));
}

/// 四个角都映射到对应的角，xy 不互换、不翻转。
#[test]
fn absolute_preserves_every_corner() {
    assert_eq!(to_absolute(0, 65535), (0, 65535));
    assert_eq!(to_absolute(65535, 0), (65535, 0));
}

/// 中间值不缩放：协议坐标与 `MOUSEEVENTF_ABSOLUTE` 用的是同一个 0..=65535 标度。
#[test]
fn absolute_maps_intermediate_positions_without_scaling() {
    assert_eq!(to_absolute(32768, 16384), (32768, 16384));
    assert_eq!(to_absolute(1, 65534), (1, 65534));
}

/// 输出始终落在 Win32 要求的 `0..=65535` 内（含钳制端点的调用）。
#[test]
fn absolute_output_stays_in_the_wire_range() {
    for x in [0u16, 1, 1000, 32767, 32768, 65534, u16::MAX] {
        for y in [0u16, 1, 16384, 65534, u16::MAX] {
            let (ax, ay) = to_absolute(x, y);
            assert!((0..=65535).contains(&ax), "x={x} mapped to {ax}");
            assert!((0..=65535).contains(&ay), "y={y} mapped to {ay}");
        }
    }
}

// ---------------------------------------------------------------------------
// client_to_normalized：客户区像素 → 协议归一化坐标
//
// 规则（与 `geometry::client_to_normalized` 的文档一致）：
// - `w == 0 || h == 0` → `None`；
// - 像素必须落在 `[0, w-1] × [0, h-1]` 内，任何一侧越界（负值或 >= w/h）→ `None`；
// - 端点精确：`0 → 0`、`w-1 → 65535`（单像素轴恒为 0）。
// ---------------------------------------------------------------------------

/// 客户区左上角像素映射到 `(0, 0)`。
#[test]
fn client_origin_maps_to_zero() {
    assert_eq!(client_to_normalized(0, 0, 1920, 1080), Some((0, 0)));
}

/// 右下角最后一个**像素**映射到两个轴的最大值（不是 `w`/`h` 本身）。
#[test]
fn client_bottom_right_pixel_maps_to_max() {
    assert_eq!(
        client_to_normalized(1919, 1079, 1920, 1080),
        Some((65535, 65535))
    );
}

/// 负坐标在客户区外：不能钳成 0，必须返回 `None`。
#[test]
fn negative_coordinates_are_outside_the_client_rect() {
    for (px, py) in [(-1, 0), (0, -1), (-1, -1), (i32::MIN, 0), (0, i32::MIN)] {
        assert_eq!(
            client_to_normalized(px, py, 1920, 1080),
            None,
            "({px}, {py}) 不应被当成客户区内坐标"
        );
    }
}

/// 客户区没有面积时不存在归一化坐标。
#[test]
fn zero_sized_client_has_no_normalized_coordinates() {
    assert_eq!(client_to_normalized(0, 0, 0, 1080), None);
    assert_eq!(client_to_normalized(0, 0, 1920, 0), None);
    assert_eq!(client_to_normalized(0, 0, 0, 0), None);
}

/// 四个方向的越界都返回 `None`：钳制会把边框/标题栏上的点击钉到画面边缘。
#[test]
fn coordinates_outside_the_client_rect_are_rejected() {
    for (px, py) in [
        (1920, 0),
        (0, 1080),
        (1920, 1080),
        (1921, 1079),
        (i32::MAX, 0),
        (0, i32::MAX),
        (i32::MAX, i32::MAX),
        (1_000_000, 0),
    ] {
        assert_eq!(
            client_to_normalized(px, py, 1920, 1080),
            None,
            "({px}, {py}) 在 1920x1080 客户区外"
        );
    }
    assert_eq!(
        client_to_normalized(1_000_000, 0, 999_999, 1080),
        None,
        "i32 的坐标也可能越过 u32 宽度的右边界"
    );
    // i32::MAX 只是 u32::MAX 的一半：在超大客户区里它仍是内部像素。
    assert_eq!(
        client_to_normalized(i32::MAX, 0, u32::MAX, 1),
        Some((32768, 0))
    );
}

/// 1×1 客户区只有原点；其余像素都在客户区外。
#[test]
fn one_by_one_client_maps_to_origin() {
    assert_eq!(client_to_normalized(0, 0, 1, 1), Some((0, 0)));
    assert_eq!(client_to_normalized(5, 9, 1, 1), None);
}

/// 只有一个像素宽的轴恒为 0，另一轴仍覆盖整个范围。
#[test]
fn single_pixel_axis_maps_to_zero() {
    assert_eq!(client_to_normalized(0, 0, 1, 1080), Some((0, 0)));
    assert_eq!(client_to_normalized(0, 1079, 1, 1080), Some((0, 65535)));
    assert_eq!(client_to_normalized(0, 0, 1920, 1), Some((0, 0)));
    assert_eq!(client_to_normalized(1919, 0, 1920, 1), Some((65535, 0)));
}

/// 客户区内的像素输出永远在协议要求的 `0..=65535` 内（含极端尺寸）。
#[test]
fn normalized_output_stays_in_the_wire_range() {
    for (w, h) in [
        (1u32, 1u32),
        (2, 2),
        (3, 7),
        (1920, 1080),
        (7680, 4320),
        (u32::MAX, u32::MAX),
    ] {
        let xs = [0u32, w / 2, w - 1];
        let ys = [0u32, h / 2, h - 1];
        for &x in &xs {
            for &y in &ys {
                let Ok(px) = i32::try_from(x) else {
                    continue; // 超过 i32 的像素坐标准确性由 u32 轴测试覆盖
                };
                let Ok(py) = i32::try_from(y) else {
                    continue;
                };
                let Some((nx, ny)) = client_to_normalized(px, py, w, h) else {
                    panic!("({px}, {py}) in {w}x{h} must map");
                };
                assert!((0..=65535).contains(&nx), "{px} in {w} mapped to {nx}");
                assert!((0..=65535).contains(&ny), "{py} in {h} mapped to {ny}");
            }
        }
    }
}

/// 沿一个轴增大像素坐标，归一化坐标不会变小（只比较客户区内的像素）。
#[test]
fn mapping_is_monotonic_across_the_client_rect() {
    for w in [2u32, 3, 17, 1920, u32::MAX] {
        let mut previous: Option<u16> = None;
        for px in [0i32, 1, 2, 5, 16, 17, 100, 959, 960, 1023, 1024, 1919] {
            if u32::try_from(px).map_or(true, |p| p >= w) {
                continue;
            }
            let (x, _) = client_to_normalized(px, 0, w, 1).expect("inside the client rect");
            if let Some(previous) = previous {
                assert!(
                    x >= previous,
                    "w={w}: px={px} mapped to {x}, before {previous}"
                );
            }
            previous = Some(x);
        }
    }
}

/// 客户区中点附近的像素映射到 65535 的中点附近（容差覆盖四舍五入与宽高奇偶）。
#[test]
fn interior_midpoints_land_near_the_middle() {
    let (x, y) = client_to_normalized(960, 540, 1920, 1080).expect("size > 0");
    assert!(
        (i32::from(x) - 32768).abs() < 100,
        "x midpoint mapped to {x}"
    );
    assert!(
        (i32::from(y) - 32768).abs() < 100,
        "y midpoint mapped to {y}"
    );
}
