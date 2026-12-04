use reachly_capture_win::display::{Display, is_virtual_monitor_name, pick_default_display};

fn display(name: &str, primary: bool, is_virtual: bool) -> Display {
    Display {
        id: reachly_capture_win::display::DisplayId(1),
        name: name.to_string(),
        width: 1920,
        height: 1080,
        is_primary: primary,
        is_virtual,
        adapter_luid: 0,
    }
}

#[test]
fn picks_primary_when_available() {
    let list = vec![
        display("VIRTUAL-1", false, true),
        display("PHYSICAL-1", true, false),
    ];
    let picked = pick_default_display(&list).expect("must pick something");
    assert_eq!(picked.name, "PHYSICAL-1");
}

#[test]
fn picks_sole_primary_display() {
    // Single-display desktops must still be captured: the primary tier returns the only entry.
    let list = vec![display(r"\\.\DISPLAY5", true, false)];
    let picked = pick_default_display(&list).expect("must pick the only display");
    assert_eq!(picked.name, r"\\.\DISPLAY5");
}

#[test]
fn skips_virtual_when_no_primary_flag() {
    let list = vec![
        display("OrayIddDriver Device", false, true),
        display("PHYSICAL-2", false, false),
    ];
    let picked = pick_default_display(&list).expect("must pick something");
    assert_eq!(picked.name, "PHYSICAL-2");
}

#[test]
fn falls_back_to_first_when_only_virtual_exists() {
    let list = vec![display("GameViewer Virtual Display Adapter", false, true)];
    let picked = pick_default_display(&list).expect("must still pick");
    assert!(picked.is_virtual);
}

#[test]
fn falls_back_to_first_when_multiple_virtuals_exist() {
    let list = vec![
        display("VIRTUAL-FIRST", false, true),
        display("VIRTUAL-SECOND", false, true),
    ];
    let picked = pick_default_display(&list).expect("must still pick");
    assert_eq!(picked.name, "VIRTUAL-FIRST");
}

#[test]
fn empty_list_yields_none() {
    assert!(pick_default_display(&[]).is_none());
}

#[test]
fn virtual_name_detection() {
    assert!(is_virtual_monitor_name("OrayIddDriver Device"));
    assert!(is_virtual_monitor_name(
        "GameViewer Virtual Display Adapter"
    ));
    assert!(is_virtual_monitor_name("Parsec Virtual Display"));
    assert!(!is_virtual_monitor_name(r"\\.\DISPLAY1"));
}
