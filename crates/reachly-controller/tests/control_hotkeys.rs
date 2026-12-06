//! GPU-free tests for the controller's display hotkeys, window title and summary formatting.
//!
//! Everything here is pure logic: no window, no clipboard, no GPU and no sleeping. The Win32
//! window procedure only feeds captured key scancodes and modifier state into these decisions.

use std::time::{Duration, Instant};

use reachly_controller::{
    HotkeyFilter, KeyRoute, LinkSampler, TitleStats, bitrate_tier, digit_vk, display_title,
    format_bitrate_tier, format_loss, format_mbps, format_relay, format_rtt, hotkey_for,
    window_title,
};
use reachly_transport::TransportStats;

/// Virtual-key codes of the top-row digits, as the window sees them after `digit_vk`.
const VK_1: u16 = 0x31;
const VK_9: u16 = 0x39;

#[test]
fn ctrl_alt_digit_selects_the_matching_zero_based_display() {
    for (offset, vk) in (VK_1..=VK_9).enumerate() {
        assert_eq!(
            hotkey_for(true, vk, true, true),
            Some(offset as u8),
            "Ctrl+Alt+{} must select display {offset}",
            offset + 1
        );
    }
}

#[test]
fn both_modifiers_are_required() {
    assert_eq!(hotkey_for(true, VK_1, false, false), None);
    assert_eq!(hotkey_for(true, VK_1, true, false), None);
    assert_eq!(hotkey_for(true, VK_1, false, true), None);
}

#[test]
fn only_a_focused_window_triggers_hotkeys() {
    assert_eq!(hotkey_for(true, VK_1, true, true), Some(0));
    assert_eq!(
        hotkey_for(false, VK_1, true, true),
        None,
        "an unfocused window must not switch the agent's display"
    );
}

#[test]
fn non_digit_and_out_of_range_keys_are_not_hotkeys() {
    for vk in [0x30, 0x41, 0x60, 0x70, 0x0D, 0x00, 0xFF] {
        // 0x30 = '0', 0x41 = 'A', 0x60 = numpad 0, 0x70 = F1, 0x0D = Enter.
        assert_eq!(
            hotkey_for(true, vk, true, true),
            None,
            "vk {vk:#x} is not a display hotkey"
        );
    }
    assert_eq!(hotkey_for(true, VK_9 + 1, true, true), None);
}

#[test]
fn scancodes_map_to_the_top_row_digits_only() {
    assert_eq!(digit_vk(0x02, false), Some(VK_1));
    assert_eq!(digit_vk(0x0A, false), Some(VK_9));
    // 0 is the next physical key but is not a display selector, and the top row never has the
    // extended prefix; the numeric keypad uses a different scancode range.
    assert_eq!(digit_vk(0x0B, false), None);
    assert_eq!(digit_vk(0x02, true), None);
    assert_eq!(digit_vk(0x4F, false), None, "numpad 1 is not a hotkey");
    assert_eq!(digit_vk(0x47, false), None, "numpad 7 is not a hotkey");
    assert_eq!(digit_vk(0x00, false), None);
}

#[test]
fn the_filter_swallows_the_press_and_release_of_a_hotkey() {
    let mut filter = HotkeyFilter::new();
    assert_eq!(filter.armed(), None);
    assert_eq!(
        filter.route(true, Some(VK_1), true, true, true),
        KeyRoute::Select(0)
    );
    assert_eq!(filter.armed(), Some(VK_1));
    assert_eq!(
        filter.route(true, Some(VK_1), false, true, true),
        KeyRoute::Swallow,
        "the release of a used hotkey must not reach the agent as a lone key-up"
    );
    assert_eq!(filter.armed(), None);
}

#[test]
fn the_filter_swallows_the_release_even_after_a_modifier_is_released() {
    let mut filter = HotkeyFilter::new();
    assert_eq!(
        filter.route(true, Some(VK_9), true, true, true),
        KeyRoute::Select(8)
    );
    assert_eq!(
        filter.route(true, Some(VK_9), false, false, false),
        KeyRoute::Swallow,
        "the armed digit is swallowed regardless of the current modifier state"
    );
}

#[test]
fn a_new_press_of_an_armed_digit_clears_the_stale_release() {
    let mut filter = HotkeyFilter::new();
    assert_eq!(
        filter.route(true, Some(VK_1), true, true, true),
        KeyRoute::Select(0)
    );
    // The release never arrives (focus was lost while the key was held). A fresh ordinary press
    // and release of the same digit must both be forwarded, not swallowed by the stale state.
    assert_eq!(
        filter.route(true, Some(VK_1), true, false, false),
        KeyRoute::Forward
    );
    assert_eq!(
        filter.route(true, Some(VK_1), false, false, false),
        KeyRoute::Forward
    );
}

#[test]
fn the_filter_forwards_ordinary_keys_and_releases() {
    let mut filter = HotkeyFilter::new();
    // A normal 'A' press is not a digit and is forwarded unchanged.
    assert_eq!(
        filter.route(true, Some(0x41), true, true, true),
        KeyRoute::Forward,
        "Ctrl+Alt+A is not a display hotkey"
    );
    // A digit pressed without both modifiers is ordinary text.
    assert_eq!(
        filter.route(true, Some(VK_1), true, true, false),
        KeyRoute::Forward
    );
    assert_eq!(
        filter.route(true, Some(VK_1), false, false, false),
        KeyRoute::Forward
    );
}

#[test]
fn an_unfocused_filter_never_swallows_input() {
    let mut filter = HotkeyFilter::new();
    assert_eq!(
        filter.route(false, Some(VK_1), true, true, true),
        KeyRoute::Forward
    );
    assert_eq!(filter.armed(), None);
    // A release that arrives while unfocused is forwarded too: there is no armed hotkey.
    assert_eq!(
        filter.route(false, Some(VK_1), false, true, true),
        KeyRoute::Forward
    );
}

#[test]
fn the_display_title_shows_the_one_based_position() {
    assert_eq!(display_title(0, 1).as_deref(), Some("Reachly — 显示器 1/1"));
    assert_eq!(
        display_title(1, 3).as_deref(),
        Some("Reachly — 显示器 2/3"),
        "active is zero-based in the record and one-based in the title"
    );
    assert_eq!(display_title(2, 3).as_deref(), Some("Reachly — 显示器 3/3"));
}

#[test]
fn malformed_display_lists_leave_the_title_unchanged() {
    assert_eq!(display_title(0, 0), None, "count 0 means no title change");
    assert_eq!(display_title(3, 3), None, "active >= count is out of range");
    assert_eq!(display_title(9, 2), None);
    assert_eq!(display_title(u8::MAX, 0), None);
}

#[test]
fn the_title_shows_relay_mode_with_and_without_a_display_list() {
    // Relay known true: the degraded-mode suffix is appended to the display title.
    assert_eq!(
        window_title(Some((1, 3)), Some(true), None).as_deref(),
        Some("Reachly — 显示器 2/3 — 中继模式·画质已降低")
    );
    // Without a display list, relay mode still gets a title instead of hiding the degraded mode.
    assert_eq!(
        window_title(None, Some(true), None).as_deref(),
        Some("Reachly — 中继模式·画质已降低")
    );

    // Relay known false: the title says so explicitly, so "direct" is never confused with
    // "unknown". Unknown relay appends nothing.
    assert_eq!(
        window_title(Some((1, 3)), Some(false), None).as_deref(),
        Some("Reachly — 显示器 2/3 — 直连"),
        "leaving relay must say the link is direct"
    );
    assert_eq!(
        window_title(Some((1, 3)), None, None).as_deref(),
        Some("Reachly — 显示器 2/3")
    );

    // No display list and no confirmed relay: the caller keeps/restores its base title.
    assert_eq!(
        window_title(None, Some(false), None).as_deref(),
        Some("Reachly — 直连")
    );
    assert_eq!(window_title(None, None, None), None);

    // A malformed display list is rejected even while relayed.
    assert_eq!(window_title(Some((9, 2)), Some(true), None), None);
    assert_eq!(window_title(Some((0, 0)), Some(true), None), None);
}

#[test]
fn the_title_appends_measured_fps_and_rtt() {
    let stats = Some(TitleStats {
        fps: 18.4,
        rtt_ms: Some(48.2),
        keyboard_local: false,
    });
    assert_eq!(
        window_title(Some((1, 3)), Some(false), stats).as_deref(),
        Some("Reachly — 显示器 2/3 — 直连 — 18fps · 48ms")
    );
    assert_eq!(
        window_title(Some((1, 3)), Some(true), stats).as_deref(),
        Some("Reachly — 显示器 2/3 — 中继模式·画质已降低 — 18fps · 48ms")
    );
    assert_eq!(
        window_title(
            Some((1, 3)),
            Some(false),
            Some(TitleStats {
                fps: 0.0,
                rtt_ms: None,
                keyboard_local: false,
            })
        )
        .as_deref(),
        Some("Reachly — 显示器 2/3 — 直连 — 0fps"),
        "an unknown RTT is omitted, not rendered as 0"
    );
}

#[test]
fn a_degenerate_title_still_reports_the_link_and_the_rate() {
    assert_eq!(
        window_title(
            None,
            Some(false),
            Some(TitleStats {
                fps: 30.0,
                rtt_ms: None,
                keyboard_local: false,
            })
        )
        .as_deref(),
        Some("Reachly — 直连 — 30fps")
    );
    assert_eq!(
        window_title(
            None,
            None,
            Some(TitleStats {
                fps: 30.0,
                rtt_ms: Some(9.0),
                keyboard_local: false,
            })
        )
        .as_deref(),
        Some("Reachly — 30fps · 9ms"),
        "an unknown relay state must not be shown as direct"
    );
}

#[test]
fn the_title_says_when_the_keyboard_is_local() {
    assert_eq!(
        window_title(
            Some((0, 1)),
            Some(false),
            Some(TitleStats {
                fps: 30.0,
                rtt_ms: None,
                keyboard_local: true,
            })
        )
        .as_deref(),
        Some("Reachly — 显示器 1/1 — 直连 — 键盘本机 — 30fps")
    );
}

#[test]
fn the_relay_summary_field_distinguishes_unknown_from_direct() {
    assert_eq!(format_relay(Some(true)), "true");
    assert_eq!(format_relay(Some(false)), "false");
    assert_eq!(format_relay(None), "unknown");
}

#[test]
fn missing_link_measurements_render_as_unknown() {
    assert_eq!(format_rtt(None), "unknown");
    assert_eq!(format_loss(None), "unknown");
    assert_eq!(format_mbps(None), "unknown");
    assert_eq!(format_bitrate_tier(None), "unknown");
    // Invalid measurements are not silently turned into 0 either.
    assert_eq!(format_rtt(Some(f64::NAN)), "unknown");
    assert_eq!(format_rtt(Some(-1.0)), "unknown");
    assert_eq!(format_loss(Some(2.0)), "unknown");
}

#[test]
fn measured_link_values_are_formatted() {
    assert_eq!(format_rtt(Some(31.25)), "31.2 ms");
    assert_eq!(format_loss(Some(0.0125)), "1.2%");
    assert_eq!(format_mbps(Some(7_400_000.0)), "7.4 Mbps");
    assert_eq!(format_bitrate_tier(Some(7_400_000.0)), "8 Mbps");
}

#[test]
fn the_bitrate_tier_is_the_nearest_ladder_rung() {
    assert_eq!(bitrate_tier(Some(8_000_000.0)), Some(8_000_000));
    assert_eq!(bitrate_tier(Some(3_900_000.0)), Some(4_000_000));
    assert_eq!(bitrate_tier(Some(2_100_000.0)), Some(2_000_000));
    assert_eq!(
        bitrate_tier(Some(6_000_000.0)),
        Some(8_000_000),
        "a tie goes to the higher rung"
    );
}

#[test]
fn successive_stats_snapshots_derive_the_inbound_bitrate() {
    let start = Instant::now();
    let mut sampler = LinkSampler::new();
    assert_eq!(sampler.latest().bitrate_bps, None);

    sampler.observe(
        Some(TransportStats {
            bytes_received: 1_000,
            ..TransportStats::default()
        }),
        start,
    );
    assert_eq!(
        sampler.latest().bitrate_bps,
        None,
        "a single sample cannot give a rate"
    );

    // 1 MiB more in one second is 8 Mibit/s (8_388_608 bit/s).
    let sample = sampler.observe(
        Some(TransportStats {
            rtt_ms: Some(12.0),
            fraction_lost: Some(0.01),
            bytes_received: 1_000 + 1_048_576,
            ..TransportStats::default()
        }),
        start + Duration::from_secs(1),
    );
    assert_eq!(sample.rtt_ms, Some(12.0));
    assert_eq!(sample.fraction_lost, Some(0.01));
    assert_eq!(sample.bitrate_bps, Some(8_388_608.0));
}
