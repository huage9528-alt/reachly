//! `ctrl` DataChannel 的输入事件线格式。
//!
//! 输入事件位于热路径，因此不走 protobuf，也不用 JSON：每条事件是
//! 定长小端记录，首字节是 kind，其后是字段。解码是严格的——未知 kind、
//! 截断、尾随字节一律报错，绝不把错位或拼接的字节解释成一个键鼠事件。
//!
//! | 事件 | kind | 总长 | payload |
//! |---|---|---|---|
//! | [`InputEvent::Move`] | `1` | 5 | `x: u16`、`y: u16`（小端） |
//! | [`InputEvent::Button`] | `2` | 3 | 按键 id `u8`（Left=0..X2=4）、按下 `u8`（0/1） |
//! | [`InputEvent::Wheel`] | `3` | 4 | `delta: i16`（小端）、水平 `u8`（0/1） |
//! | [`InputEvent::Key`] | `4` | 5 | `scancode: u16`（小端）、扩展键 `u8`（0/1）、按下 `u8`（0/1） |
//! | [`InputEvent::ReleaseAll`] | `5` | 1 | 无 |
//! | [`InputEvent::SelectDisplay`] | `6` | 2 | 显示器索引 `u8` |
//! | [`InputEvent::RequestKeyframe`] | `7` | 1 | 无 |
//! | [`InputEvent::DisplayList`] | `8` | 3 | 当前显示器 `active: u8`、总数 `count: u8` |
//!
//! 坐标是归一化的 `u16`（`0..=65535`），因为类型本身已经约束了范围，
//! 解码无需再校验。kind `1..=5` 是键鼠输入，`6..=8` 是会话控制记录，
//! 两者共用 `ctrl` 通道；[`InputEvent::is_control`] 就是给 agent 侧分发用的。
//! kind `0` 与 `9..=255` 保留，遇到即拒绝。

use bytes::BytesMut;

/// `ctrl` DataChannel 的 label。
pub const CTRL_LABEL: &str = "ctrl";

/// 单条事件编码后的最大字节数。
///
/// 当前最大的记录（[`InputEvent::Move`] 与 [`InputEvent::Key`]）是 5 字节，
/// 控制记录最大只有 3 字节（[`InputEvent::DisplayList`]）；这里仍按 6 字节预留，
/// 让调用方可以一次性预分配 `BytesMut` 并在热路径复用。控制记录的加入没有
/// 提高上限，所以这个值保持不变。
pub const MAX_EVENT_SIZE: usize = 6;

const KIND_MOVE: u8 = 1;
const KIND_BUTTON: u8 = 2;
const KIND_WHEEL: u8 = 3;
const KIND_KEY: u8 = 4;
const KIND_RELEASE_ALL: u8 = 5;
const KIND_SELECT_DISPLAY: u8 = 6;
const KIND_REQUEST_KEYFRAME: u8 = 7;
const KIND_DISPLAY_LIST: u8 = 8;

/// 鼠标按键。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

impl Button {
    const fn wire_id(self) -> u8 {
        match self {
            Self::Left => 0,
            Self::Right => 1,
            Self::Middle => 2,
            Self::X1 => 3,
            Self::X2 => 4,
        }
    }

    const fn from_wire_id(id: u8) -> Option<Self> {
        match id {
            0 => Some(Self::Left),
            1 => Some(Self::Right),
            2 => Some(Self::Middle),
            3 => Some(Self::X1),
            4 => Some(Self::X2),
            _ => None,
        }
    }
}

/// 一条输入事件或控制记录。坐标与滚动量见[模块文档](self)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputEvent {
    Move {
        x: u16,
        y: u16,
    },
    Button {
        button: Button,
        down: bool,
    },
    Wheel {
        delta: i16,
        horizontal: bool,
    },
    Key {
        scancode: u16,
        extended: bool,
        down: bool,
    },
    ReleaseAll,
    /// 控端请求切换受控端正在采集的显示器。
    ///
    /// `index` 是 0 起的显示器序号，协议本身不校验它是否落在列表内——
    /// 只有知道真实显示器列表的受控端才能在越界时钳制或丢弃。
    SelectDisplay {
        index: u8,
    },
    /// 控端请求受控端立即产生一个关键帧（例如刚切屏或刚订好视频之后）。
    RequestKeyframe,
    /// 受控端下发的显示器列表。
    ///
    /// 显示器名字不下发：控制记录是定长的，`active` 与 `count` 足够控端
    /// 显示 `active + 1 / count` 并按序号切屏。
    DisplayList {
        /// 当前正在采集的显示器序号（0 起）。
        active: u8,
        /// 显示器总数。
        count: u8,
    },
}

impl InputEvent {
    /// 这条记录是控制记录（kind `6..=8`）而不是键鼠输入（kind `1..=5`）。
    ///
    /// agent 侧的 `ctrl` 分发器按它分流：`false` 交给输入注入器，
    /// `true` 交给会话控制逻辑（切屏、强制关键帧、显示器列表）。kind
    /// `0` 与 `9..=255` 在 [`decode`] 里已被拒绝，因此这里不会遇到未知记录。
    pub fn is_control(&self) -> bool {
        matches!(
            self,
            Self::SelectDisplay { .. } | Self::RequestKeyframe | Self::DisplayList { .. }
        )
    }
}

/// 输入事件解码错误。
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum InputError {
    /// 帧为空，连 kind 字节都没有。
    #[error("input frame is empty")]
    EmptyFrame,

    /// kind 字节不认识（含保留值）。
    #[error("unknown input event kind: {0}")]
    UnknownKind(u8),

    /// [`InputEvent::Button`] 的按键 id 不在 0..=4 内。
    #[error("unknown mouse button id: {0}")]
    UnknownButton(u8),

    /// 帧比该 kind 的定长记录短；`expected` 与 `got` 都含 kind 字节。
    #[error("truncated input frame: kind {kind} is {expected} bytes, got {got}")]
    Truncated {
        kind: u8,
        expected: usize,
        got: usize,
    },

    /// 帧比该 kind 的定长记录长；一次只接受一条事件，拼接帧必须被拒绝。
    #[error("input frame has trailing bytes: kind {kind} is {expected} bytes, got {got}")]
    TrailingBytes {
        kind: u8,
        expected: usize,
        got: usize,
    },
}

/// 把一条事件写入 `out`。
///
/// 覆写而不是追加：返回后 `out` 恰好包含这一条事件的字节，因此同一个
/// `BytesMut` 可以在热路径复用，编码结果也总能被 [`decode`] 单独解码
/// （解码拒绝尾随字节）。
pub fn encode(event: &InputEvent, out: &mut BytesMut) {
    out.clear();
    match *event {
        InputEvent::Move { x, y } => {
            out.extend_from_slice(&[KIND_MOVE]);
            out.extend_from_slice(&x.to_le_bytes());
            out.extend_from_slice(&y.to_le_bytes());
        }
        InputEvent::Button { button, down } => {
            out.extend_from_slice(&[KIND_BUTTON, button.wire_id(), u8::from(down)]);
        }
        InputEvent::Wheel { delta, horizontal } => {
            out.extend_from_slice(&[KIND_WHEEL]);
            out.extend_from_slice(&delta.to_le_bytes());
            out.extend_from_slice(&[u8::from(horizontal)]);
        }
        InputEvent::Key {
            scancode,
            extended,
            down,
        } => {
            out.extend_from_slice(&[KIND_KEY]);
            out.extend_from_slice(&scancode.to_le_bytes());
            out.extend_from_slice(&[u8::from(extended), u8::from(down)]);
        }
        InputEvent::ReleaseAll => out.extend_from_slice(&[KIND_RELEASE_ALL]),
        InputEvent::SelectDisplay { index } => {
            out.extend_from_slice(&[KIND_SELECT_DISPLAY, index]);
        }
        InputEvent::RequestKeyframe => out.extend_from_slice(&[KIND_REQUEST_KEYFRAME]),
        InputEvent::DisplayList { active, count } => {
            out.extend_from_slice(&[KIND_DISPLAY_LIST, active, count]);
        }
    }
}

/// 解码一条事件，要求 `frame` 恰好是一条完整的记录。
///
/// 布尔字段按「非零即 true」解析（编码器只写 0/1），其余字段严格校验：
/// kind、记录长度和按键 id 不合法都返回错误。
pub fn decode(frame: &[u8]) -> Result<InputEvent, InputError> {
    let Some((&kind, payload)) = frame.split_first() else {
        return Err(InputError::EmptyFrame);
    };

    match kind {
        KIND_MOVE => {
            let [x0, x1, y0, y1] = exact_payload(payload, kind)?;
            Ok(InputEvent::Move {
                x: u16::from_le_bytes([x0, x1]),
                y: u16::from_le_bytes([y0, y1]),
            })
        }
        KIND_BUTTON => {
            let [button, down] = exact_payload(payload, kind)?;
            Ok(InputEvent::Button {
                button: Button::from_wire_id(button).ok_or(InputError::UnknownButton(button))?,
                down: down != 0,
            })
        }
        KIND_WHEEL => {
            let [delta0, delta1, horizontal] = exact_payload(payload, kind)?;
            Ok(InputEvent::Wheel {
                delta: i16::from_le_bytes([delta0, delta1]),
                horizontal: horizontal != 0,
            })
        }
        KIND_KEY => {
            let [scan0, scan1, extended, down] = exact_payload(payload, kind)?;
            Ok(InputEvent::Key {
                scancode: u16::from_le_bytes([scan0, scan1]),
                extended: extended != 0,
                down: down != 0,
            })
        }
        KIND_RELEASE_ALL => {
            exact_payload::<0>(payload, kind)?;
            Ok(InputEvent::ReleaseAll)
        }
        KIND_SELECT_DISPLAY => {
            let [index] = exact_payload(payload, kind)?;
            Ok(InputEvent::SelectDisplay { index })
        }
        KIND_REQUEST_KEYFRAME => {
            exact_payload::<0>(payload, kind)?;
            Ok(InputEvent::RequestKeyframe)
        }
        KIND_DISPLAY_LIST => {
            let [active, count] = exact_payload(payload, kind)?;
            Ok(InputEvent::DisplayList { active, count })
        }
        other => Err(InputError::UnknownKind(other)),
    }
}

/// 校验 payload 长度恰好为 `N`，并把它复制成定长数组。
fn exact_payload<const N: usize>(payload: &[u8], kind: u8) -> Result<[u8; N], InputError> {
    let got = payload.len();
    if got < N {
        return Err(InputError::Truncated {
            kind,
            expected: N + 1,
            got: got + 1,
        });
    }
    if got > N {
        return Err(InputError::TrailingBytes {
            kind,
            expected: N + 1,
            got: got + 1,
        });
    }

    let mut bytes = [0u8; N];
    bytes.copy_from_slice(payload);
    Ok(bytes)
}
