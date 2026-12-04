//! `to_absolute` 的纯函数测试：归一化坐标 → `SendInput` 绝对坐标。
//!
//! 这些测试不需要桌面：函数只做整数映射与钳制。

use reachly_input_win::to_absolute;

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
