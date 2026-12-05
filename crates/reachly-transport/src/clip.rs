//! `clip` DataChannel：剪贴板文本的有序可靠通道。
//!
//! 线格式由上层会话定义：**一条 DataChannel 消息恰好是一段剪贴板文本**。本模块只
//! 搬运字节，不解释编码。
//!
//! 结构与 [`crate::ctrl`] 相同（角色规则、有界队列、单 writer、take-once 接收端），
//! 区别只有一个：剪贴板消息可以很大，所以发送端强制 1 MiB 的单条上限。超过上限的
//! 消息在入队**之前**就被拒绝 —— 它既不会占住队列，也不会打断通道，调用方拿到带
//! 类型的错误后可以自由重试或降级（例如截断后再发）。
//!
//! 谁建通道沿用 ruling R1：**agent（offerer）** 在 `create_offer` 之前创建它，
//! controller（answerer）在 `on_data_channel` 里按 label 收下。角色规则与 `ctrl`
//! 共用（同一个连接只有一种角色，与具体通道无关）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use bytes::{Bytes, BytesMut};
use tokio::sync::{OnceCell, broadcast, mpsc};
use webrtc::data_channel::{DataChannel, DataChannelEvent};

use crate::TransportEvent;
use crate::ctrl::Role;
use crate::error::TransportError;

/// `clip` DataChannel 的 label。
///
/// 与 `ctrl` 一样，本 crate 不依赖 `reachly-protocol`（依赖方向见 AGENTS.md §2），
/// 所以这里保留字面量而不是共享常量。
pub const CLIP_LABEL: &str = "clip";

/// 单条 `clip` 消息的字节上限（1 MiB）。
///
/// 剪贴板文本远小于它（一张截图大小的富文本也不会达到）；上限存在的意义是给对端
/// 一个明确的拒绝而不是让一条异常消息把 DataChannel 的发送缓冲撑爆。
pub(crate) const MAX_CLIP_MESSAGE_BYTES: usize = 1024 * 1024;

/// 单个方向的消息队列容量。
///
/// 剪贴板变化是低频事件（约几 Hz），8 条足够吸收一次调度抖动；每条最大 1 MiB，所以
/// 单侧积压的内存上界是 8 MiB。队列满时生产者等待，不丢消息。
const QUEUE_CAPACITY: usize = 8;

/// clip 通道两侧的句柄，通道打开时填入。
///
/// 由 [`crate::WebrtcTransport`] 的 handler 持有。后台任务只拿 [`Weak`]，
/// 这样 transport 结束时任务不会因为自己持有句柄表而活着不放。
pub(crate) struct ClipHandles {
    sender: OnceCell<ClipSender>,
    receiver: Mutex<Option<ClipReceiver>>,
    /// 第一条 `clip` 通道已经安装过句柄；之后的同名通道一律忽略。
    opened: AtomicBool,
    /// 「额外的 clip 通道」只记录一次，避免对端反复开通道时刷日志。
    duplicate_logged: AtomicBool,
}

impl ClipHandles {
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
    pub(crate) fn sender(&self) -> Option<ClipSender> {
        self.sender.get().cloned()
    }

    /// 取走接收端，只成功一次。
    pub(crate) fn take_receiver(&self) -> Option<ClipReceiver> {
        self.lock_receiver().take()
    }

    /// 认领「第一条 clip 通道」的位置；第一条返回 `true`，之后都返回 `false`。
    fn claim_open(&self) -> bool {
        !self.opened.swap(true, Ordering::AcqRel)
    }

    /// 记录一次「对端多开的 clip 通道」，只在第一次返回 `true`。
    fn log_duplicate_once(&self) -> bool {
        !self.duplicate_logged.swap(true, Ordering::AcqRel)
    }

    /// 取锁并在锁中毒时恢复内部值：临界区没有会 panic 的操作，中毒也不该丢接收端。
    fn lock_receiver(&self) -> MutexGuard<'_, Option<ClipReceiver>> {
        self.receiver
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// clip 通道的发送句柄。
///
/// 内部有一条容量 8 的有界队列：消息按调用顺序入队，由一个 writer 任务串行写出，
/// 所以消息边界与顺序都不会被并发调用打乱；队列满时 `send` 等待，把「socket 慢」
/// 变成调用方的等待，而不是内存增长。
#[derive(Clone, Debug)]
pub struct ClipSender {
    queue: mpsc::Sender<Bytes>,
}

impl ClipSender {
    /// 发送一段剪贴板文本。
    ///
    /// 超过 [`MAX_CLIP_MESSAGE_BYTES`] 的消息返回
    /// [`TransportError::MessageTooLarge`]，并且完全不入队 —— 通道可以继续使用。
    /// 队列满时等待；通道关闭后返回 [`TransportError::Closed`]。
    pub async fn send(&self, bytes: Bytes) -> Result<(), TransportError> {
        if bytes.len() > MAX_CLIP_MESSAGE_BYTES {
            return Err(TransportError::MessageTooLarge {
                len: bytes.len(),
                limit: MAX_CLIP_MESSAGE_BYTES,
            });
        }
        self.queue
            .send(bytes)
            .await
            .map_err(|_| TransportError::Closed("the clip data channel is closed".to_owned()))
    }

    /// 建一条有界队列并起 writer 任务；通道打开时调用一次。
    fn install(channel: Arc<dyn DataChannel>) -> Self {
        let (queue, messages) = mpsc::channel(QUEUE_CAPACITY);
        tokio::spawn(write_loop(channel, messages));
        Self { queue }
    }
}

/// clip 通道的接收端。
///
/// 消息按到达顺序逐条交付；通道关闭（或 transport 结束）后 [`Self::recv`] 返回
/// `None`，之后再调用也一直是 `None`。
#[derive(Debug)]
pub struct ClipReceiver {
    messages: mpsc::Receiver<Bytes>,
}

impl ClipReceiver {
    /// 等下一段剪贴板文本；通道关闭后返回 `None`。
    ///
    /// 这个 await 不设上限：它等的是「下一次剪贴板变化」，天然可能等到会话结束。
    pub async fn recv(&mut self) -> Option<Bytes> {
        self.messages.recv().await
    }
}

/// 接管一条本端创建的 clip DataChannel（agent 侧）。
pub(crate) fn start(
    channel: Arc<dyn DataChannel>,
    handles: Weak<ClipHandles>,
    events: broadcast::Sender<TransportEvent>,
) {
    tokio::spawn(run(channel, handles, events));
}

/// 接管一条 label 已确认为 `clip` 的远端 DataChannel（`on_data_channel` 回调）。
///
/// 角色规则与 `ctrl` 相同：
///
/// - [`Role::Offerer`]（agent）已经自己创建了 `clip`，所以远端再开一条同名通道是
///   多余的：记录一次并关闭它，绝不安装句柄。
/// - [`Role::Answerer`]（controller）把第一条交给 [`run`]；若句柄已被第一条占用，
///   [`run`] 自己会拒绝后来的通道。
pub(crate) async fn accept(
    channel: Arc<dyn DataChannel>,
    role: Role,
    handles: Weak<ClipHandles>,
    events: broadcast::Sender<TransportEvent>,
) {
    match role {
        Role::Answerer => run(channel, handles, events).await,
        Role::Offerer => reject_duplicate(channel, handles, "the peer opened").await,
    }
}

/// 关闭一条对端多开的 `clip` 通道，并且只记录一次。
async fn reject_duplicate(channel: Arc<dyn DataChannel>, handles: Weak<ClipHandles>, why: &str) {
    if let Some(handles) = handles.upgrade()
        && handles.log_duplicate_once()
    {
        tracing::warn!(
            label = CLIP_LABEL,
            reason = why,
            "ignoring an extra clip data channel; the local handle is already bound"
        );
    }
    if let Err(error) = channel.close().await {
        tracing::debug!(%error, "closing an extra clip data channel failed");
    }
}

/// poll 循环：把 DataChannel 事件翻译成 [`ClipHandles`] 里的句柄与广播事件。
async fn run(
    channel: Arc<dyn DataChannel>,
    handles: Weak<ClipHandles>,
    events: broadcast::Sender<TransportEvent>,
) {
    // 本端收消息用的队列；通道打开后才存在。
    let mut incoming: Option<mpsc::Sender<Bytes>> = None;

    // 这里刻意不给 `poll` 加超时：它等的是下一个事件，可能一直等到会话结束。
    while let Some(event) = channel.poll().await {
        match event {
            // 只在第一次打开时装句柄：句柄必须在 `ClipOpened` 之前就位，
            // 订阅者收到事件后一定能拿到 `clip()` 或 `take_clip_receiver()`。
            DataChannelEvent::OnOpen if incoming.is_none() => {
                let Some(handles) = handles.upgrade() else {
                    // transport 已经消失，没有人在等这条通道。
                    return;
                };
                if !handles.claim_open() {
                    // 第一条 clip 已经安装；这条是同名的后来者。它既不能替换接收端，
                    // 也不能再发一次 `ClipOpened`。
                    if handles.log_duplicate_once() {
                        tracing::warn!(
                            label = CLIP_LABEL,
                            "ignoring a second clip data channel; the first one already owns the \
                             local handle"
                        );
                    }
                    drop(handles);
                    if let Err(error) = channel.close().await {
                        tracing::debug!(%error, "closing a second clip data channel failed");
                    }
                    return;
                }
                let (messages, receiver) = mpsc::channel(QUEUE_CAPACITY);
                // `set` 失败说明已经装过：交回的 sender 随即被 drop，
                // 它对应的 writer 任务看到队列结束就退出。
                let _ = handles
                    .sender
                    .set(ClipSender::install(Arc::clone(&channel)));
                *handles.lock_receiver() = Some(ClipReceiver { messages: receiver });
                drop(handles);

                incoming = Some(messages);
                let _ = events.send(TransportEvent::ClipOpened);
            }
            DataChannelEvent::OnMessage(message) => {
                let Some(queue) = incoming.as_ref() else {
                    // webrtc 保证 `OnOpen` 先于任何消息入队，所以这条分支只是兜底：
                    // 真走到了说明顺序假设被破坏，宁可见一条日志也不要吞掉剪贴板。
                    tracing::debug!("dropping a clip message that arrived before OnOpen");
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

    // `incoming` 随函数结束而 drop，等着的 `ClipReceiver::recv` 看到 `None`。
}

/// writer 任务：串行地把队列里的消息逐条写到 DataChannel 上。
async fn write_loop(channel: Arc<dyn DataChannel>, mut queue: mpsc::Receiver<Bytes>) {
    while let Some(message) = queue.recv().await {
        if let Err(error) = channel.send(BytesMut::from(message)).await {
            // 通道已关闭：队列随本任务结束而 drop，之后的 `send` 得到 `Closed`。
            tracing::debug!(%error, "clip data channel send failed");
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{CLIP_LABEL, ClipHandles, ClipSender, MAX_CLIP_MESSAGE_BYTES};
    use crate::TransportError;
    use bytes::Bytes;
    use tokio::sync::mpsc;

    /// The first `clip` channel owns the handles; every later open is ignored.
    #[test]
    fn only_the_first_clip_channel_can_claim_the_open_slot() {
        let handles = ClipHandles::new();
        assert!(handles.claim_open(), "the first clip channel must win");
        assert!(
            !handles.claim_open(),
            "a second clip channel must not replace the first one"
        );
        assert!(
            handles.log_duplicate_once(),
            "the first duplicate is logged"
        );
        assert!(
            !handles.log_duplicate_once(),
            "later duplicates must not flood the log"
        );
        assert_eq!(CLIP_LABEL, "clip", "the label is part of the wire contract");
    }

    /// An oversized message is rejected before it touches the queue, so the channel stays usable.
    #[tokio::test]
    async fn send_rejects_oversized_messages_without_queueing_them() {
        let (queue, mut messages) = mpsc::channel(1);
        let sender = ClipSender { queue };

        let oversized = Bytes::from(vec![0_u8; MAX_CLIP_MESSAGE_BYTES + 1]);
        match sender.send(oversized).await {
            Err(TransportError::MessageTooLarge { len, limit }) => {
                assert_eq!(len, MAX_CLIP_MESSAGE_BYTES + 1);
                assert_eq!(limit, MAX_CLIP_MESSAGE_BYTES);
            }
            other => panic!("an oversized clip message must be a typed error, got: {other:?}"),
        }
        assert!(
            messages.try_recv().is_err(),
            "a rejected message must not occupy the queue"
        );

        // The queue is still usable, and exactly this message goes through.
        let accepted = Bytes::from_static(b"fits");
        sender
            .send(accepted.clone())
            .await
            .expect("a message inside the limit is enqueued");
        assert_eq!(
            messages.recv().await.as_deref(),
            Some(&accepted[..]),
            "the channel still carries messages after a rejection"
        );
    }
}
