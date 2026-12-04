//! 「何时重建采集管线」的纯状态机。
//!
//! 采集会话不是一个建好就能永久使用的对象：显示器分辨率变化、显示器切换、从休眠唤醒都会让
//! WGC 的采集项/帧池失效。重建本身是 OS 粘合代码（拆除会话、重开帧池），但**什么时候重建**
//! 只取决于几个事件，与 COM 无关，因此抽成这里的纯状态机，用事件序列完整覆盖。
//!
//! 状态：
//!
//! ```text
//!                FrameSize/DisplaySize 变化
//!   Running ─────────────────────────────► AwaitingFirstFrame
//!      ▲                                        │
//!      └──────────── 新会话首帧 FrameSize ───────┘
//!
//!   任意状态 + ItemClosed ──► Stopped（终态）
//! ```
//!
//! 关键约束：
//!
//! - **重建后必须等新会话首帧**（`Action::WaitForFirstFrame`）才恢复编码，否则会把旧尺寸的
//!   帧喂给按新尺寸配置的转换器。
//! - **重建进行中不再叠加重建**：分辨率切换时显示器可能连续报告中间尺寸，连续事件只能触发
//!   一次重建，否则会陷入「重建 → 尺寸又变 → 再重建」的抖动。
//! - **item 关闭优先于尺寸变化**：关闭是终态，不能因为同时观察到尺寸变化就继续等首帧。
//! - **空闲不是重建理由**：WGC 是变化驱动的，静止桌面长时间无帧属于正常现象。

/// 一次事件之后采集层应该执行的动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// 当前会话仍然有效，继续使用。
    Continue,
    /// 拆除会话与帧池，并按当前显示器重建；调用方应丢弃触发本次决策的帧。
    Rebuild,
    /// 重建已发起，在新会话首帧到达之前不能继续编码。
    WaitForFirstFrame,
    /// 采集项已关闭，采集无法继续。
    Stop,
}

/// 喂给 [`RebuildPolicy`] 的事件。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// 本轮检查到的显示器矩形（`GetMonitorInfoW` 的物理像素尺寸）。
    DisplaySize { width: u32, height: u32 },
    /// 真实到达的一帧的尺寸（取自帧纹理，WGC 的实际输出）。
    FrameSize { width: u32, height: u32 },
    /// 本轮没有新帧。
    Poll,
    /// `GraphicsCaptureItem::Closed` 事件。
    ItemClosed,
    /// 长时间没有新帧（休眠唤醒、显示器切换后的静默期）。
    IdleTimeout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// 采集会话刚建立或刚重建，还没收到这一代会话的首帧。
    AwaitingFirstFrame,
    /// 会话可用，正在正常取帧。
    Running,
    /// 采集项已关闭；终态。
    Stopped,
}

/// 采集管线的重建决策状态机。
///
/// 构造时就把**当前显示器尺寸**作为基线；`AwaitingFirstFrame` 的初始状态表示「会话已启动但
/// 首帧还没到」，因此启动后的第一帧永远只会被采用，不会误触发重建。
#[derive(Clone, Copy, Debug)]
pub struct RebuildPolicy {
    state: State,
    /// 最近一次已知的显示器尺寸（来自 `GetMonitorInfoW`）。
    display: (u32, u32),
    /// 最近一帧的真实尺寸；首帧到达前为 `None`。
    frame: Option<(u32, u32)>,
    rebuilds: u64,
}

impl RebuildPolicy {
    /// 以当前显示器尺寸为基线创建状态机。
    pub fn new(display_width: u32, display_height: u32) -> Self {
        Self {
            state: State::AwaitingFirstFrame,
            display: (display_width, display_height),
            frame: None,
            rebuilds: 0,
        }
    }

    /// 处理一个事件并返回采集层应执行的动作。
    pub fn on_event(&mut self, event: Event) -> Action {
        if self.state == State::Stopped {
            return Action::Stop;
        }
        if event == Event::ItemClosed {
            self.state = State::Stopped;
            return Action::Stop;
        }
        match event {
            Event::FrameSize { width, height } => self.on_frame_size(width, height),
            Event::DisplaySize { width, height } => self.on_display_size(width, height),
            Event::Poll | Event::IdleTimeout => self.on_idle(),
            Event::ItemClosed => Action::Stop,
        }
    }

    /// 最近一次已知的显示器尺寸（物理像素）。
    pub fn expected_display_size(&self) -> (u32, u32) {
        self.display
    }

    /// 已经触发过的重建次数（诊断/验收用）。
    pub fn rebuilds(&self) -> u64 {
        self.rebuilds
    }

    fn on_frame_size(&mut self, width: u32, height: u32) -> Action {
        match self.state {
            // 重建后的首帧：采用它的真实尺寸。WGC 的 item 尺寸不一定等于显示器矩形，
            // 以帧为准，避免用错尺寸去配置转换器。
            State::AwaitingFirstFrame => {
                self.frame = Some((width, height));
                self.state = State::Running;
                Action::Continue
            }
            State::Running => {
                if self.frame == Some((width, height)) {
                    Action::Continue
                } else {
                    self.frame = Some((width, height));
                    self.begin_rebuild()
                }
            }
            State::Stopped => Action::Stop,
        }
    }

    fn on_display_size(&mut self, width: u32, height: u32) -> Action {
        let changed = self.display != (width, height);
        self.display = (width, height);
        match self.state {
            // 重建进行中：显示器尺寸的中间值只更新基线，不叠加重建。
            State::AwaitingFirstFrame => Action::WaitForFirstFrame,
            State::Running => {
                if changed {
                    self.begin_rebuild()
                } else {
                    Action::Continue
                }
            }
            State::Stopped => Action::Stop,
        }
    }

    fn on_idle(&mut self) -> Action {
        match self.state {
            State::AwaitingFirstFrame => Action::WaitForFirstFrame,
            State::Running => Action::Continue,
            State::Stopped => Action::Stop,
        }
    }

    fn begin_rebuild(&mut self) -> Action {
        self.state = State::AwaitingFirstFrame;
        self.rebuilds = self.rebuilds.saturating_add(1);
        Action::Rebuild
    }
}

#[cfg(test)]
mod tests {
    use super::{Action, Event, RebuildPolicy};

    #[test]
    fn stopped_state_is_terminal() {
        let mut policy = RebuildPolicy::new(1920, 1200);
        assert_eq!(policy.on_event(Event::ItemClosed), Action::Stop);
        assert_eq!(policy.on_event(Event::Poll), Action::Stop);
        assert_eq!(policy.on_event(Event::ItemClosed), Action::Stop);
        assert_eq!(policy.rebuilds(), 0);
    }

    #[test]
    fn display_size_change_while_waiting_updates_the_baseline_without_rebuilding() {
        let mut policy = RebuildPolicy::new(1920, 1200);
        assert_eq!(
            policy.on_event(Event::DisplaySize {
                width: 1600,
                height: 900
            }),
            Action::WaitForFirstFrame
        );
        assert_eq!(policy.expected_display_size(), (1600, 900));
        assert_eq!(policy.rebuilds(), 0);
    }
}
