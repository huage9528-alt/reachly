//! The `ctrl` DataChannel label is pinned in two crates by necessity.
//!
//! `reachly-transport` deliberately does not depend on `reachly-protocol` (AGENTS.md §2), so
//! each crate owns a `"ctrl"` literal. This session-level test is the one place that ties them
//! together; changing the label must keep both sides equal.

#[test]
fn both_crates_use_the_same_ctrl_label() {
    assert_eq!(
        reachly_transport::CTRL_LABEL,
        reachly_protocol::input::CTRL_LABEL,
        "transport and protocol must agree on the ctrl DataChannel label"
    );
}
