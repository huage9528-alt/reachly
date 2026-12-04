//! `RebuildPolicy` 的纯状态机测试。
//!
//! 采集层必须回答一个问题：**什么时候要拆掉 WGC 会话重建**。这个问题和 COM、D3D11、
//! 真实显示器都无关，只是「显示器尺寸 / 帧尺寸 / item 关闭 / 空闲」这几个事件的组合，
//! 所以它被抽成一个纯状态机，用事件序列覆盖全部转移；与 OS 耦合的部分（真正拆除/重开
//! 会话）只负责在收到 `Action::Rebuild` 时执行，不参与决策。

use reachly_capture_win::rebuild::{Action, Event, RebuildPolicy};

/// 建立「会话已启动、首帧已到达」的基线（本机物理分辨率为 1920x1200）。
fn running() -> RebuildPolicy {
    let mut policy = RebuildPolicy::new(1920, 1200);
    assert_eq!(
        policy.on_event(Event::FrameSize {
            width: 1920,
            height: 1200
        }),
        Action::Continue,
        "the first frame of a fresh session must be adopted without a rebuild"
    );
    assert_eq!(policy.rebuilds(), 0);
    policy
}

#[test]
fn frame_size_change_triggers_a_rebuild() {
    let mut policy = running();
    assert_eq!(policy.expected_display_size(), (1920, 1200));

    assert_eq!(
        policy.on_event(Event::FrameSize {
            width: 1600,
            height: 900
        }),
        Action::Rebuild
    );
    assert_eq!(policy.rebuilds(), 1);
}

#[test]
fn display_size_change_triggers_a_rebuild() {
    let mut policy = running();
    assert_eq!(
        policy.on_event(Event::DisplaySize {
            width: 1600,
            height: 900
        }),
        Action::Rebuild,
        "a changed monitor rectangle must recreate the WGC item and frame pool"
    );
    assert_eq!(policy.rebuilds(), 1);
}

#[test]
fn unchanged_size_continues_without_a_rebuild() {
    let mut policy = running();
    assert_eq!(
        policy.on_event(Event::FrameSize {
            width: 1920,
            height: 1200
        }),
        Action::Continue
    );
    assert_eq!(
        policy.on_event(Event::DisplaySize {
            width: 1920,
            height: 1200
        }),
        Action::Continue
    );
    assert_eq!(policy.rebuilds(), 0);
}

#[test]
fn item_closed_wins_over_a_pending_size_change() {
    let mut policy = running();
    assert_eq!(
        policy.on_event(Event::DisplaySize {
            width: 1600,
            height: 900
        }),
        Action::Rebuild
    );

    // 重建还没完成、首帧还没到：此刻 item 关闭必须直接停止，而不是继续等首帧。
    assert_eq!(policy.on_event(Event::ItemClosed), Action::Stop);
    assert_eq!(
        policy.on_event(Event::FrameSize {
            width: 1600,
            height: 900
        }),
        Action::Stop,
        "a closed item stays stopped; further events must not restart capture"
    );
    assert_eq!(policy.rebuilds(), 1);
}

#[test]
fn rebuilt_session_must_wait_for_its_first_frame() {
    let mut policy = running();
    assert_eq!(
        policy.on_event(Event::FrameSize {
            width: 1600,
            height: 900
        }),
        Action::Rebuild
    );

    // 首帧到达之前：只能等，不能继续编码，也不能再触发一次重建。
    assert_eq!(policy.on_event(Event::Poll), Action::WaitForFirstFrame);
    assert_eq!(
        policy.on_event(Event::DisplaySize {
            width: 1600,
            height: 900
        }),
        Action::WaitForFirstFrame
    );
    assert_eq!(
        policy.on_event(Event::IdleTimeout),
        Action::WaitForFirstFrame
    );

    // 新会话首帧到达：采用它的真实尺寸并继续。
    assert_eq!(
        policy.on_event(Event::FrameSize {
            width: 1600,
            height: 900
        }),
        Action::Continue
    );
    assert_eq!(policy.rebuilds(), 1);
}

#[test]
fn two_consecutive_size_changes_rebuild_only_once() {
    let mut policy = running();
    assert_eq!(
        policy.on_event(Event::DisplaySize {
            width: 1600,
            height: 900
        }),
        Action::Rebuild
    );
    // 分辨率切换过程中显示器可能连续报告两个中间尺寸；重建只应发生一次。
    assert_eq!(
        policy.on_event(Event::DisplaySize {
            width: 1280,
            height: 800
        }),
        Action::WaitForFirstFrame
    );
    assert_eq!(
        policy.on_event(Event::FrameSize {
            width: 1280,
            height: 800
        }),
        Action::Continue
    );
    assert_eq!(policy.rebuilds(), 1);
}

#[test]
fn a_fresh_policy_waits_for_its_first_frame() {
    let mut policy = RebuildPolicy::new(1920, 1200);
    assert_eq!(policy.on_event(Event::Poll), Action::WaitForFirstFrame);
    assert_eq!(
        policy.on_event(Event::DisplaySize {
            width: 1920,
            height: 1200
        }),
        Action::WaitForFirstFrame
    );
    assert_eq!(policy.rebuilds(), 0);
}

#[test]
fn idle_timeout_is_not_a_rebuild_trigger() {
    // WGC 是变化驱动的：静止桌面上长时间没有新帧是正常现象，重建只会白烧性能。
    let mut policy = running();
    assert_eq!(policy.on_event(Event::Poll), Action::Continue);
    assert_eq!(policy.on_event(Event::IdleTimeout), Action::Continue);
    assert_eq!(policy.rebuilds(), 0);
}
