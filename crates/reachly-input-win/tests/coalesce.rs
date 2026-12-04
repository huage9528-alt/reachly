//! [`Coalescer`] 的纯逻辑测试：Move 只保留最新，非 Move 事件绝不丢弃、绝不重排。
//!
//! 这些测试只做内存操作：不 sleep、不注册 Raw Input、不碰真实桌面。

use reachly_input_win::Coalescer;
use reachly_protocol::input::{Button, InputEvent};

fn mv(x: u16, y: u16) -> InputEvent {
    InputEvent::Move { x, y }
}

fn button(button: Button, down: bool) -> InputEvent {
    InputEvent::Button { button, down }
}

fn key(scancode: u16, extended: bool, down: bool) -> InputEvent {
    InputEvent::Key {
        scancode,
        extended,
        down,
    }
}

fn wheel(delta: i16, horizontal: bool) -> InputEvent {
    InputEvent::Wheel { delta, horizontal }
}

/// 依次喂入 `events`，收集每次 `push` 立即交出的事件，最后用 `flush` 排空尾部。
///
/// 中途**不** flush：否则挂起的 Move 会被立即交出，测不到合并。
fn feed(coalescer: &mut Coalescer, events: &[InputEvent]) -> Vec<InputEvent> {
    let mut out = Vec::new();
    for &event in events {
        out.extend(coalescer.push(event));
    }
    while let Some(event) = coalescer.flush() {
        out.push(event);
    }
    out
}

#[test]
fn a_move_is_held_until_a_non_move_arrives() {
    let mut coalescer = Coalescer::new();

    assert_eq!(
        coalescer.push(mv(10, 20)),
        None,
        "Move 必须挂起，不能立即交出"
    );
    assert_eq!(
        coalescer.push(button(Button::Left, true)),
        Some(mv(10, 20)),
        "非 Move 到达时先交出挂起的 Move"
    );
    assert_eq!(
        coalescer.flush(),
        Some(button(Button::Left, true)),
        "被冲出来的非 Move 事件不能丢"
    );
    assert_eq!(coalescer.flush(), None);
}

#[test]
fn only_the_latest_move_is_kept() {
    let mut coalescer = Coalescer::new();

    assert_eq!(coalescer.push(mv(1, 2)), None);
    assert_eq!(coalescer.push(mv(3, 4)), None);
    assert_eq!(coalescer.push(mv(5, 6)), None);

    assert_eq!(coalescer.flush(), Some(mv(5, 6)), "只保留最新一次的坐标");
    assert_eq!(coalescer.flush(), None);
    assert_eq!(coalescer.merged_moves(), 2, "被覆盖的两次 Move 计入合并数");
}

#[test]
fn non_move_events_are_never_dropped_or_reordered() {
    let events = [
        button(Button::Left, true),
        key(0x1E, false, true),
        wheel(120, false),
        button(Button::Left, false),
        InputEvent::ReleaseAll,
        key(0x1E, false, false),
    ];

    let mut coalescer = Coalescer::new();
    assert_eq!(feed(&mut coalescer, &events), events.to_vec());
    assert_eq!(coalescer.merged_moves(), 0, "没有 Move 就没有合并");
}

#[test]
fn interleaved_moves_keep_every_non_move_in_order() {
    let events = [
        mv(1, 1),
        mv(2, 2),
        key(0x1E, false, true),
        mv(3, 3),
        wheel(120, false),
        mv(4, 4),
        button(Button::Left, false),
    ];

    let mut coalescer = Coalescer::new();
    assert_eq!(
        feed(&mut coalescer, &events),
        vec![
            mv(2, 2), // mv(1, 1) 被 mv(2, 2) 覆盖
            key(0x1E, false, true),
            mv(3, 3),
            wheel(120, false),
            mv(4, 4),
            button(Button::Left, false),
        ]
    );
    assert_eq!(coalescer.merged_moves(), 1);
}

#[test]
fn flush_delivers_the_pending_move_then_nothing() {
    let mut coalescer = Coalescer::new();

    assert_eq!(coalescer.push(mv(7, 8)), None);
    assert_eq!(coalescer.push(mv(9, 10)), None);

    assert_eq!(coalescer.flush(), Some(mv(9, 10)));
    assert_eq!(coalescer.flush(), None);
    assert_eq!(coalescer.flush(), None, "排空后继续 flush 是幂等的");
}

#[test]
fn take_pending_move_returns_the_latest_and_clears_it() {
    let mut coalescer = Coalescer::new();

    assert_eq!(coalescer.push(mv(1, 1)), None);
    assert_eq!(coalescer.push(mv(2, 2)), None);

    assert_eq!(coalescer.take_pending_move(), Some(mv(2, 2)));
    assert_eq!(coalescer.take_pending_move(), None);
    assert_eq!(coalescer.flush(), None, "取走之后队列里没有残留");
    assert_eq!(coalescer.merged_moves(), 1);
}

#[test]
fn release_all_is_ordered_behind_the_pending_move() {
    let mut coalescer = Coalescer::new();

    assert_eq!(coalescer.push(mv(3, 4)), None);
    assert_eq!(
        coalescer.push(InputEvent::ReleaseAll),
        Some(mv(3, 4)),
        "ReleaseAll 不能让挂起的 Move 排到它后面"
    );
    assert_eq!(coalescer.flush(), Some(InputEvent::ReleaseAll));
    assert_eq!(coalescer.flush(), None);
}

#[test]
fn a_move_pushed_after_a_queued_event_stays_behind_it() {
    let mut coalescer = Coalescer::new();

    assert_eq!(coalescer.push(mv(1, 1)), None);
    assert_eq!(
        coalescer.push(key(0x1E, false, true)),
        Some(mv(1, 1)),
        "Key 先交出挂起的 Move"
    );
    // 此时 Key 还排在队列里，新的 Move 不能插到它前面。
    assert_eq!(
        coalescer.push(mv(2, 2)),
        Some(key(0x1E, false, true)),
        "排队中的事件先出去，新的 Move 继续挂起"
    );
    assert_eq!(coalescer.flush(), Some(mv(2, 2)));
    assert_eq!(coalescer.flush(), None);
}

#[test]
fn merged_moves_counts_only_superseded_moves() {
    let mut coalescer = Coalescer::new();
    let mut out = Vec::new();

    out.extend(coalescer.push(mv(1, 1)));
    out.extend(coalescer.push(button(Button::Right, true)));
    out.extend(coalescer.push(mv(2, 2)));
    out.extend(coalescer.push(mv(3, 3)));
    out.extend(coalescer.push(mv(4, 4)));
    while let Some(event) = coalescer.flush() {
        out.push(event);
    }

    assert_eq!(out, vec![mv(1, 1), button(Button::Right, true), mv(4, 4)]);
    assert_eq!(coalescer.merged_moves(), 2);
}

#[test]
fn flush_on_an_empty_coalescer_is_none() {
    let mut coalescer = Coalescer::new();
    assert_eq!(coalescer.flush(), None);
    assert_eq!(coalescer.merged_moves(), 0);
}

#[test]
fn default_coalescer_behaves_like_new() {
    let mut coalescer = Coalescer::default();
    assert_eq!(coalescer.push(mv(1, 1)), None);
    assert_eq!(coalescer.flush(), Some(mv(1, 1)));
    assert_eq!(coalescer.merged_moves(), 0);
}
