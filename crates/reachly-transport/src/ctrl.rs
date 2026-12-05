//! `ctrl` DataChannel：键鼠等输入事件的有序可靠通道。
//!
//! 线格式由 `reachly-protocol` 的输入模块定义：**一条 DataChannel 消息恰好是一条
//! 编码记录**。本模块只搬运字节，不拆包、不拼包、也不解释内容。
//!
//! 两个方向都用有界队列：发送队列满时 [`CtrlSender::send`] 等待，接收队列满时
//! poll 循环不再收新消息，让 SCTP 的接收窗口把压力传回对端。控制事件不能丢，
//! 也不能在慢 socket 或慢消费者后面无界增长。
//!
//! 谁建通道由 ruling R1 定：**agent（offerer）** 在 `create_offer` 之前创建它，
//! controller（answerer）在 `on_data_channel` 里按 label 收下。角色决定这个方向：
//! agent 侧任何 `on_data_channel` 里的 `ctrl` 都是对端额外开的，必须拒绝；controller
//! 侧只接受**第一条**，之后的同名通道一律忽略（句柄只安装一次）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use bytes::{Bytes, BytesMut};
use tokio::sync::{OnceCell, broadcast, mpsc};
use webrtc::data_channel::{DataChannel, DataChannelEvent};

use crate::TransportEvent;
use crate::error::TransportError;

/// `ctrl` DataChannel 的 label。
///
/// 与 `reachly-protocol` 的 `CTRL_LABEL` 相同；本 crate 不依赖 `reachly-protocol`
/// （依赖方向见 AGENTS.md §2），所以这里保留同一个字面量。两处字面量由
/// `reachly-session` 的测试 `both_crates_use_the_same_ctrl_label` 钉住。
pub const CTRL_LABEL: &str = "ctrl";

/// 本端在这条连接里的角色。
///
/// `ctrl` 是 offerer（agent）自己创建的；answerer（controller）只从远端收下它。
/// 这个区别决定 `on_data_channel` 里的同名通道是「合法的那一条」还是「对端多开的」。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    /// 媒体发送方：`ctrl` 由本端创建，不接受远端再开一条同名通道。
    Offerer,
    /// 媒体接收方：收下远端创建的第一条 `ctrl`，之后的不再替换。
    Answerer,
}

/// 单个方向的消息队列容量。
///
/// 输入事件是低频控制流量（约 30 Hz），8 条足够吸收一次调度抖动；队列满时
/// 生产者等待，绝不丢事件。
const QUEUE_CAPACITY: usize = 8;

/// 每条 DataChannel 允许积压的发送字节数（`usize::MAX` 是 webrtc 的默认无上限）。
///
/// 只有队列还不够：`DataChannel::send` 在不设上限时从不阻塞，writer 会把消息
/// 一股脑塞进 SCTP，慢 socket 后面照样无界增长。设了这个上限，send 会在缓冲
/// 超限时阻塞，于是 writer 停手、[`QUEUE_CAPACITY`] 条队列填满、
/// [`CtrlSender::send`] 开始等待 —— 压力一路传回调用方。16 KiB 对几字节一条的
/// 输入记录是两千多条的突发余量。
pub(crate) const SEND_BUFFER_LIMIT: usize = 16 * 1024;

/// ctrl 通道两侧的句柄，通道打开时填入。
///
/// 由 [`crate::WebrtcTransport`] 的 handler 持有。后台任务只拿 [`Weak`]，
/// 这样 transport 结束时任务不会因为自己持有句柄表而活着不放。
pub(crate) struct CtrlHandles {
    sender: OnceCell<CtrlSender>,
    receiver: Mutex<Option<CtrlReceiver>>,
    /// 第一条 `ctrl` 通道已经安装过句柄；之后的同名通道一律忽略。
    opened: AtomicBool,
    /// 「额外的 ctrl 通道」只记录一次，避免对端反复开通道时刷日志。
    duplicate_logged: AtomicBool,
}

impl CtrlHandles {
    /// 建一份空句柄表；通道打开前两个句柄都拿不到。
    pub(crate) fn new() -> Self {
        Self {
            sender: OnceCell::new(),
            receiver: Mutex::new(None),
            opened: AtomicBool::new(false),
            duplicate_logged: AtomicBool::new(false),
        }
    }

    /// 通道打开后可用的发送句柄；还没打开时返回 `None`。
    pub(crate) fn sender(&self) -> Option<CtrlSender> {
        self.sender.get().cloned()
    }

    /// 取走接收端，只成功一次。
    pub(crate) fn take_receiver(&self) -> Option<CtrlReceiver> {
        self.lock_receiver().take()
    }

    /// 认领「第一条 ctrl 通道」的位置；第一条返回 `true`，之后都返回 `false`。
    ///
    /// 单独抽出来是为了让「只安装一次」的规则可以脱离 DataChannel 测试。句柄本身
    /// 只在认领成功后才安装，所以第二条通道既看不到接收端，也不会再发一次
    /// [`TransportEvent::CtrlOpened`]。
    fn claim_open(&self) -> bool {
        !self.opened.swap(true, Ordering::AcqRel)
    }

    /// 记录一次「对端多开的 ctrl 通道」，只在第一次返回 `true`。
    fn log_duplicate_once(&self) -> bool {
        !self.duplicate_logged.swap(true, Ordering::AcqRel)
    }

    /// 取锁并在锁中毒时恢复内部值：临界区没有会 panic 的操作，中毒也不该丢接收端。
    fn lock_receiver(&self) -> MutexGuard<'_, Option<CtrlReceiver>> {
        self.receiver
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// ctrl 通道的发送句柄。
///
/// 内部有一条容量 8 的有界队列：消息按调用顺序入队，由一个 writer 任务串行写出，
/// 所以消息边界与顺序都不会被并发调用打乱；队列满时 `send` 等待，把「socket 慢」
/// 变成调用方的等待，而不是内存增长。
#[derive(Clone, Debug)]
pub struct CtrlSender {
    queue: mpsc::Sender<Bytes>,
}

impl CtrlSender {
    /// 发送一条记录。
    ///
    /// 队列满时等待（不丢控制事件）；通道关闭后返回 [`TransportError::Closed`]。
    pub async fn send(&self, bytes: Bytes) -> Result<(), TransportError> {
        self.queue
            .send(bytes)
            .await
            .map_err(|_| TransportError::Closed("the ctrl data channel is closed".to_owned()))
    }

    /// 建一条有界队列并起 writer 任务；通道打开时调用一次。
    fn install(channel: Arc<dyn DataChannel>) -> Self {
        let (queue, messages) = mpsc::channel(QUEUE_CAPACITY);
        tokio::spawn(write_loop(channel, messages));
        Self { queue }
    }
}

/// ctrl 通道的接收端。
///
/// 消息按到达顺序逐条交付；通道关闭（或 transport 结束）后 [`Self::recv`] 返回
/// `None`，之后再调用也一直是 `None`。
#[derive(Debug)]
pub struct CtrlReceiver {
    messages: mpsc::Receiver<Bytes>,
}

impl CtrlReceiver {
    /// 等下一消息；通道关闭后返回 `None`。
    ///
    /// 这个 await 不设上限：它等的是「下一条事件」，天然可能等到会话结束。
    pub async fn recv(&mut self) -> Option<Bytes> {
        self.messages.recv().await
    }
}

/// 接管一条本端创建的 ctrl DataChannel（agent 侧）。
pub(crate) fn start(
    channel: Arc<dyn DataChannel>,
    handles: Weak<CtrlHandles>,
    events: broadcast::Sender<TransportEvent>,
) {
    tokio::spawn(run(channel, handles, events));
}

/// 接管一条远端打开的 DataChannel（`on_data_channel` 回调）。
///
/// label 不是 `ctrl` 的直接忽略。是 `ctrl` 时按角色处理：
///
/// - [`Role::Offerer`]（agent）已经自己创建了 `ctrl`，所以远端再开一条同名通道是多余的：
///   记录一次并关闭它，绝不安装句柄。
/// - [`Role::Answerer`]（controller）把第一条交给 [`run`]；若句柄已被第一条占用，
///   [`run`] 自己会拒绝后来的通道。
pub(crate) fn accept(
    channel: Arc<dyn DataChannel>,
    role: Role,
    handles: Weak<CtrlHandles>,
    events: broadcast::Sender<TransportEvent>,
) {
    tokio::spawn(async move {
        match channel.label().await {
            Ok(label) if label == CTRL_LABEL => match role {
                Role::Answerer => run(channel, handles, events).await,
                Role::Offerer => reject_duplicate(channel, handles, "the peer opened").await,
            },
            Ok(label) => {
                tracing::debug!(%label, "ignoring a remote data channel that is not ctrl");
            }
            Err(error) => {
                tracing::debug!(%error, "could not read a remote data channel label");
            }
        }
    });
}

/// 关闭一条对端多开的 `ctrl` 通道，并且只记录一次。
///
/// `why` 让日志能区分「offerer 拒绝远端多开的」与「answerer 拒绝第二条」。
async fn reject_duplicate(channel: Arc<dyn DataChannel>, handles: Weak<CtrlHandles>, why: &str) {
    if let Some(handles) = handles.upgrade()
        && handles.log_duplicate_once()
    {
        tracing::warn!(
            label = CTRL_LABEL,
            reason = why,
            "ignoring an extra ctrl data channel; the local handle is already bound"
        );
    }
    if let Err(error) = channel.close().await {
        tracing::debug!(%error, "closing an extra ctrl data channel failed");
    }
}

/// poll 循环：把 DataChannel 事件翻译成 [`CtrlHandles`] 里的句柄与广播事件。
async fn run(
    channel: Arc<dyn DataChannel>,
    handles: Weak<CtrlHandles>,
    events: broadcast::Sender<TransportEvent>,
) {
    // 本端收消息用的队列；通道打开后才存在。
    let mut incoming: Option<mpsc::Sender<Bytes>> = None;

    // 这里刻意不给 `poll` 加超时：它等的是下一个事件，可能一直等到会话结束。
    while let Some(event) = channel.poll().await {
        match event {
            // 只在第一次打开时装句柄：句柄必须在 `CtrlOpened` 之前就位，
            // 订阅者收到事件后一定能拿到 `ctrl()` 或 `take_ctrl_receiver()`。
            DataChannelEvent::OnOpen if incoming.is_none() => {
                let Some(handles) = handles.upgrade() else {
                    // transport 已经消失，没有人在等这条通道。
                    return;
                };
                if !handles.claim_open() {
                    // 第一条 ctrl 已经安装；这条是同名的后来者。它既不能替换接收端，
                    // 也不能再发一次 `CtrlOpened`。
                    if handles.log_duplicate_once() {
                        tracing::warn!(
                            label = CTRL_LABEL,
                            "ignoring a second ctrl data channel; the first one already owns the \
                             local handle"
                        );
                    }
                    drop(handles);
                    if let Err(error) = channel.close().await {
                        tracing::debug!(%error, "closing a second ctrl data channel failed");
                    }
                    return;
                }
                let (messages, receiver) = mpsc::channel(QUEUE_CAPACITY);
                // `set` 失败说明已经装过：交回的 sender 随即被 drop，
                // 它对应的 writer 任务看到队列结束就退出。
                let _ = handles
                    .sender
                    .set(CtrlSender::install(Arc::clone(&channel)));
                *handles.lock_receiver() = Some(CtrlReceiver { messages: receiver });
                drop(handles);

                incoming = Some(messages);
                let _ = events.send(TransportEvent::CtrlOpened);
            }
            DataChannelEvent::OnMessage(message) => {
                let Some(queue) = incoming.as_ref() else {
                    // webrtc 保证 `OnOpen` 先于任何消息入队，所以这条分支只是兜底：
                    // 真走到了说明顺序假设被破坏，宁可见一条日志也不要吞掉输入事件。
                    tracing::debug!("dropping a ctrl message that arrived before OnOpen");
                    continue;
                };
                if queue.send(Bytes::from(message.data)).await.is_err() {
                    // 接收端已经被 drop：没有人会再消费，停止 poll。
                    return;
                }
            }
            DataChannelEvent::OnClose => break,
            _ => {}
        }
    }

    // `incoming` 随函数结束而 drop，等着的 `CtrlReceiver::recv` 看到 `None`。
}

/// writer 任务：串行地把队列里的消息逐条写到 DataChannel 上。
async fn write_loop(channel: Arc<dyn DataChannel>, mut queue: mpsc::Receiver<Bytes>) {
    while let Some(message) = queue.recv().await {
        if let Err(error) = channel.send(BytesMut::from(message)).await {
            // 通道已关闭：队列随本任务结束而 drop，之后的 `send` 得到 `Closed`。
            tracing::debug!(%error, "ctrl data channel send failed");
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::CtrlHandles;

    /// The first `ctrl` channel owns the handles; every later open is ignored.
    #[test]
    fn only_the_first_ctrl_channel_can_claim_the_open_slot() {
        let handles = CtrlHandles::new();
        assert!(handles.claim_open(), "the first ctrl channel must win");
        assert!(
            !handles.claim_open(),
            "a second ctrl channel must not replace the first one"
        );
        assert!(
            handles.log_duplicate_once(),
            "the first duplicate is logged"
        );
        assert!(
            !handles.log_duplicate_once(),
            "later duplicates must not flood the log"
        );
    }
}
