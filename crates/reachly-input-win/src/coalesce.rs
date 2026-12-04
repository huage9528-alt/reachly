//! 输入事件合并：Move 只保留最新，其余事件绝不丢弃、绝不重排。
//!
//! 鼠标移动是高频且幂等的事件，按键、滚轮与 [`InputEvent::ReleaseAll`] 不是：
//! 一次点击被延后或吞掉，用户就会看到「点不动」；一次 key-up 被吞掉，受控端
//! 的键就会卡住。因此合并只作用于 Move：
//!
//! - `Move` 永远挂起，新的覆盖旧的；被覆盖的次数记在 [`Coalescer::merged_moves`]。
//! - 非 Move 事件到达时，若挂着 Move，就先交出 Move、把该事件留在内部，保证
//!   受控端先看到最新坐标再看点击（spec R4）。
//! - `push` 一次只返回一个事件，因为调用方按事件逐条序列化到 ctrl 通道；
//!   `None` 表示「本次没有事件要发」。被留到下一次的事件由下一次 `push` 或
//!   [`Coalescer::flush`] 交出。
//!
//! 内部只有两个槽位：挂起的 Move 与一个「已排队、等下一次交出」的事件。可以
//! 证明任一时刻两者不会同时非空（`push` 后的不变量），因此合并器不分配堆内存。
//!
//! ```
//! # use reachly_input_win::Coalescer;
//! # use reachly_protocol::input::{Button, InputEvent};
//! let mut coalescer = Coalescer::new();
//!
//! // 两次移动只留最新的一次。
//! assert_eq!(coalescer.push(InputEvent::Move { x: 10, y: 10 }), None);
//! assert_eq!(coalescer.push(InputEvent::Move { x: 20, y: 20 }), None);
//!
//! // 按键到达：先交出最新坐标，再（下一次）交出按键。
//! let click = InputEvent::Button { button: Button::Left, down: true };
//! assert_eq!(coalescer.push(click), Some(InputEvent::Move { x: 20, y: 20 }));
//! assert_eq!(coalescer.flush(), Some(click));
//! ```

use reachly_protocol::input::InputEvent;

/// 把 Move 合并到最新、其余事件保序的合并器。
#[derive(Debug, Default)]
pub struct Coalescer {
    /// 最新一次尚未交出的 Move。
    pending_move: Option<InputEvent>,
    /// 已经该交出、但因为 `push` 一次只返回一个事件而暂时留下的事件。
    ///
    /// 只可能是非 Move 事件（Move 一律留在 `pending_move` 里被更新的覆盖）。
    deferred: Option<InputEvent>,
    /// 因为更新的 Move 到达而被丢弃的 Move 条数。
    merged_moves: u64,
}

impl Coalescer {
    /// 创建一个没有挂起事件的合并器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入一条事件，返回此刻应当交给网络的那一条（如果有）。
    ///
    /// `None` 不代表事件丢了：Move 被合并或挂起、非 Move 事件排到下一次
    /// `push`/`flush`，都会让本次没有东西可交。
    pub fn push(&mut self, event: InputEvent) -> Option<InputEvent> {
        match event {
            InputEvent::Move { .. } => {
                if self.pending_move.replace(event).is_some() {
                    self.merged_moves += 1;
                }
                // 排队的非 Move 事件早于这次移动，先交出它；新坐标继续挂起。
                self.deferred.take()
            }
            _ => {
                if let Some(pending) = self.pending_move.take() {
                    // 不变量：有挂起 Move 时 `deferred` 必为空（见模块文档）。
                    debug_assert!(self.deferred.is_none());
                    // 先交出坐标，再把非 Move 事件排到队尾。
                    self.deferred = Some(event);
                    return Some(pending);
                }
                match self.deferred.take() {
                    Some(queued) => {
                        self.deferred = Some(event);
                        Some(queued)
                    }
                    None => Some(event),
                }
            }
        }
    }

    /// 交出下一个挂起或排队的事件；排空后返回 `None`。
    ///
    /// 反复调用直到 `None`，就能把一个输入批次里剩下的所有事件取完（顺序与
    /// 事件到达顺序一致）。空闲时调用是幂等的。
    pub fn flush(&mut self) -> Option<InputEvent> {
        if let Some(event) = self.deferred.take() {
            return Some(event);
        }
        self.pending_move.take()
    }

    /// 取走挂起的最新 Move，而不把它交给网络。
    ///
    /// 供只想采样当前光标位置、或决定丢弃过期坐标的调用方使用；没有挂起 Move
    /// 时返回 `None`。已经该交出的非 Move 事件不在挂起槽里，位置不受影响。
    pub fn take_pending_move(&mut self) -> Option<InputEvent> {
        self.pending_move.take()
    }

    /// 因为更新坐标到达而被合并（丢弃）的 Move 条数。
    pub fn merged_moves(&self) -> u64 {
        self.merged_moves
    }
}
