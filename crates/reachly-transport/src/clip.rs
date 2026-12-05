//! `clip` DataChannel：剪贴板文本的有序可靠通道。
//!
//! 线格式由上层会话定义：**一条完整消息恰好是一段剪贴板文本**。消息在传输层被切成
//! 若干分片，每个 DataChannel 消息是一个分片；接收端只在整条消息收齐后才交付。
//!
//! ## 为什么要分片
//!
//! `webrtc` 0.21 的 SCTP 默认 `max-message-size` 是 64 KiB，`DataChannel::send`
//! 对更大的消息返回 `ErrOutboundPacketTooLarge` —— 消息写不出去，而单条 DataChannel
//! 消息的发送失败又会被误当成「通道关闭」。剪贴板文本允许到 1 MiB（[`MAX_CLIP_MESSAGE_BYTES`]），
//! 所以本模块自己分片，把每条 DataChannel 消息都控制在 32 KiB 载荷 + 7 字节帧头，
//! 远低于 64 KiB 的协商上限。
//!
//! ## 帧头（固定 7 字节，小端）
//!
//! ```text
//! 偏移  长度  字段
//! 0     1     version         固定 1
//! 1     1     fragment_index  0..fragment_count
//! 2     1     fragment_count  1..=32
//! 3     4     total_len       完整消息的字节数（u32 LE，≤ 1 MiB）
//! 7     ..    fragment        本分片的载荷（非末片恰好 32 KiB）
//! ```
//!
//! `fragment_count` 必须等于 `ceil(total_len / 32 KiB)`（空消息是 1 片、0 载荷）。
//! 接收端对任何不一致的帧都不猜测、不拼接，直接计入 `dropped_fragments`。
//!
//! ## 重组规则（接收端）
//!
//! - `fragment_index == 0` 总是开始一条新消息；此时若上一条还没收齐，旧消息被丢弃并
//!   计入 `dropped_messages`（有序可靠通道上正常不会出现，但崩溃恢复/未来多路复用时
//!   需要确定的规则）。
//! - 没有活动消息时的非零分片（迟到的旧分片）忽略；与当前消息总长/片数不符的分片忽略；
//!   重复（index 小于期待值）忽略；index 跳号说明消息已不可能完整，丢弃当前消息。
//!   以上都计入 `dropped_fragments`。
//! - 一条消息在收到最后一片之后 [`REASSEMBLY_TIMEOUT`] 内没有新分片时丢弃并计入
//!   `dropped_messages`；计时随每一片的进度重置，所以慢链路上正常推进的大消息不会
//!   被误杀。这个检查由接收循环的定时唤醒驱动，不依赖下一条消息到达。缓冲最多一条
//!   消息（≤ 1 MiB）。
//!
//! ## 发送端
//!
//! 两个方向都用有界队列：队列里是**整条消息**（容量 8），writer 一次只处理一条，
//! 所以分片不会与另一条消息交错。内存上界是 8 条排队 + 1 条在途 = 9 MiB；剪贴板
//! 变化是低频事件，这个上界只在消费者/网络长期不推进时才会触及。队列满时
//! [`ClipSender::send`] 等待，不丢消息。
//!
//! [`ClipSender::send`] 在入队前拒绝超过 1 MiB 的消息（[`TransportError::MessageTooLarge`]），
//! 被拒绝的消息不占队列、不影响通道。writer 遇到单个分片的发送失败时，只把当前消息
//! 计入 `dropped_messages` 并继续处理后面的消息（只记录一次 warn）；只有真正的关闭
//! 才结束 writer。
//!
//! ## 谁建通道
//!
//! 沿用 ruling R1：**agent（offerer）** 在 `create_offer` 之前创建它，controller
//! （answerer）在 `on_data_channel` 里按 label 收下。角色规则与 `ctrl` 共用（同一个
//! 连接只有一种角色，与具体通道无关）。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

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
/// 超过它的消息由 [`ClipSender::send`] 直接拒绝（[`TransportError::MessageTooLarge`]），
/// 不会进入队列，也不会打断通道。上限远大于 SCTP 单条消息的 64 KiB 协商值，所以
/// 发送端会分片（见模块文档）。
pub const MAX_CLIP_MESSAGE_BYTES: usize = 1024 * 1024;

/// 每个分片的载荷上限。
///
/// 32 KiB + 7 字节帧头远低于 SCTP 默认的 64 KiB `max-message-size`，给 SCTP 自身的
/// 分块留足余量；1 MiB 上限 ÷ 32 KiB = 最多 32 片，正好放进 `u8` 的帧头字段。
const FRAGMENT_PAYLOAD_BYTES: usize = 32 * 1024;

/// 帧头长度，布局见模块文档。
const HEADER_BYTES: usize = 7;

/// 帧格式版本；接收端拒绝其它版本。
const FRAME_VERSION: u8 = 1;

/// 一条消息最多允许的分片数（`u8` 帧头字段的上界也是它）。
const MAX_FRAGMENT_COUNT: usize = MAX_CLIP_MESSAGE_BYTES.div_ceil(FRAGMENT_PAYLOAD_BYTES);

/// 半条消息在「最后一次进展」之后最多保留这么久。
///
/// 剪贴板文本在 loopback/局域网上是毫秒级；2 秒没有任何新分片说明对端已经不打算
/// 继续这条消息（或通道出了问题），继续占着缓冲没有意义。计时随每片重置，所以
/// 慢链路上正常推进的大消息不会被误杀。
const REASSEMBLY_TIMEOUT: Duration = Duration::from_secs(2);

/// 单个方向的消息队列容量（整条消息，非分片）。
///
/// 见模块文档：8 条排队 + 1 条在途 = 最多 9 MiB 的在途数据。
const QUEUE_CAPACITY: usize = 8;

/// 通道两侧的句柄，通道打开时填入。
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

/// clip 通道的收发计数器。热路径只做原子加，不刷日志。
#[derive(Debug, Default)]
struct ClipCounters {
    /// 完整重组并交给接收端的消息数。
    received_messages: AtomicU64,
    /// 成功解析并接纳的分片数（含最终组成消息的那些）。
    received_fragments: AtomicU64,
    /// 因没收齐（超时、新消息开始、跳号）而丢弃的消息数。
    dropped_messages: AtomicU64,
    /// 被忽略的畸形/迟到/重复分片数。
    dropped_fragments: AtomicU64,
}

/// clip 通道的发送句柄。
///
/// 内部有一条容量 8 的整消息队列：消息按调用顺序入队，由一个 writer 任务串行切成
/// 分片写出，所以分片不会跨消息交错。队列满时 `send` 等待，把「socket 慢」变成
/// 调用方的等待，而不是内存增长。
#[derive(Clone, Debug)]
pub struct ClipSender {
    queue: mpsc::Sender<Bytes>,
    counters: Arc<ClipCounters>,
}

impl ClipSender {
    /// 发送一段剪贴板文本。
    ///
    /// 超过 [`MAX_CLIP_MESSAGE_BYTES`] 的消息返回
    /// [`TransportError::MessageTooLarge`]，并且完全不入队 —— 通道可以继续使用。
    /// 未超限的消息按分片写出；队列满时等待；通道关闭后返回
    /// [`TransportError::Closed`]。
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

    /// writer 已经放弃的消息数（分片发送失败，通道本身仍可用）。
    ///
    /// 正常情况下永远是 0：分片远小于 SCTP 上限。它是「出现过但没让通道停摆」的
    /// 失败计数，便于验收时确认没有静默丢文本。
    pub fn dropped_messages(&self) -> u64 {
        self.counters.dropped_messages.load(Ordering::Relaxed)
    }

    /// 建一条有界队列并起 writer 任务；通道打开时调用一次。
    fn install(channel: Arc<dyn DataChannel>, counters: Arc<ClipCounters>) -> Self {
        let (queue, messages) = mpsc::channel(QUEUE_CAPACITY);
        let sink: Arc<dyn FrameSink> = Arc::new(DataChannelSink { channel });
        tokio::spawn(write_loop(sink, messages, Arc::clone(&counters)));
        Self { queue, counters }
    }
}

/// clip 通道的接收端。
///
/// 消息按到达顺序整条交付；通道关闭（或 transport 结束）后 [`Self::recv`] 返回
/// `None`，之后再调用也一直是 `None`。
#[derive(Debug)]
pub struct ClipReceiver {
    messages: mpsc::Receiver<Bytes>,
    counters: Arc<ClipCounters>,
}

impl ClipReceiver {
    /// 等下一段剪贴板文本（已完整重组）；通道关闭后返回 `None`。
    ///
    /// 这个 await 不设上限：它等的是「下一次剪贴板变化」，天然可能等到会话结束。
    pub async fn recv(&mut self) -> Option<Bytes> {
        self.messages.recv().await
    }

    /// 已完整交付的消息数。
    pub fn received_messages(&self) -> u64 {
        self.counters.received_messages.load(Ordering::Relaxed)
    }

    /// 已接纳的分片数；一条消息通常对应多个分片。
    pub fn received_fragments(&self) -> u64 {
        self.counters.received_fragments.load(Ordering::Relaxed)
    }

    /// 因超时、被新消息顶掉或跳号而丢弃的未完成消息数。
    pub fn dropped_messages(&self) -> u64 {
        self.counters.dropped_messages.load(Ordering::Relaxed)
    }

    /// 被忽略的畸形/迟到/重复分片数。
    pub fn dropped_fragments(&self) -> u64 {
        self.counters.dropped_fragments.load(Ordering::Relaxed)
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
    // 分片重组器；通道打开后才存在。
    let mut reassembler: Option<Reassembler> = None;

    loop {
        // 有未收齐的消息时，把「超时丢弃」也排进 poll 的等待里；空闲时不额外唤醒。
        let event = match reassembler.as_ref().and_then(Reassembler::deadline) {
            Some(deadline) => match tokio::time::timeout_at(deadline, channel.poll()).await {
                Ok(event) => event,
                Err(_) => {
                    if let Some(reassembler) = reassembler.as_mut() {
                        reassembler.expire(tokio::time::Instant::now());
                    }
                    continue;
                }
            },
            // 这里刻意不给 `poll` 加超时：没有半条消息时，等的是下一个事件，
            // 可能一直等到会话结束。
            None => channel.poll().await,
        };
        let Some(event) = event else {
            break;
        };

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
                let counters = Arc::new(ClipCounters::default());
                // `set` 失败说明已经装过：交回的 sender 随即被 drop，
                // 它对应的 writer 任务看到队列结束就退出。
                let _ = handles.sender.set(ClipSender::install(
                    Arc::clone(&channel),
                    Arc::clone(&counters),
                ));
                *handles.lock_receiver() = Some(ClipReceiver {
                    messages: receiver,
                    counters: Arc::clone(&counters),
                });
                drop(handles);

                incoming = Some(messages);
                reassembler = Some(Reassembler::new(counters));
                let _ = events.send(TransportEvent::ClipOpened);
            }
            DataChannelEvent::OnMessage(message) => {
                let Some(queue) = incoming.as_ref() else {
                    // webrtc 保证 `OnOpen` 先于任何消息入队，所以这条分支只是兜底：
                    // 真走到了说明顺序假设被破坏，宁可见一条日志也不要吞掉剪贴板。
                    tracing::debug!("dropping a clip message that arrived before OnOpen");
                    continue;
                };
                let Some(reassembler) = reassembler.as_mut() else {
                    continue;
                };
                if let Some(bytes) = reassembler.push(&message.data, tokio::time::Instant::now())
                    && queue.send(bytes).await.is_err()
                {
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

/// 把完整消息切成帧的发送端抽象。
///
/// 抽这一层是为了能单测「单个分片发送失败不会让 writer 停摆」——`webrtc` 的
/// `DataChannel` trait 是 sealed 的，测试里造不出假通道。
#[async_trait::async_trait]
trait FrameSink: Send + Sync {
    /// 写一帧；错误只区分「这一帧太大」与「通道没了」。
    async fn send_frame(&self, frame: BytesMut) -> Result<(), FrameSendError>;
}

/// 生产实现的 `FrameSink`：直接写到底层 DataChannel。
struct DataChannelSink {
    channel: Arc<dyn DataChannel>,
}

#[async_trait::async_trait]
impl FrameSink for DataChannelSink {
    async fn send_frame(&self, frame: BytesMut) -> Result<(), FrameSendError> {
        match self.channel.send(frame).await {
            Ok(()) => Ok(()),
            // 单帧超过 SCTP max-message-size：大概率是本模块分片参数写错了。
            // 只丢这一条消息，通道还能继续用。
            Err(webrtc::error::Error::ErrOutboundPacketTooLarge) => Err(FrameSendError::TooLarge),
            Err(error) => {
                tracing::debug!(%error, "clip data channel send failed");
                Err(FrameSendError::Closed)
            }
        }
    }
}

/// 一帧的发送失败，只分两类处理。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameSendError {
    /// 这一帧超过 SCTP 的单条消息上限（丢当前消息，通道继续用）。
    TooLarge,
    /// 通道已关闭（writer 退出，阻塞的 `send` 随即得到 `Closed`）。
    Closed,
}

/// writer 任务：串行地把队列里的整条消息切成帧写出去。
async fn write_loop(
    sink: Arc<dyn FrameSink>,
    mut queue: mpsc::Receiver<Bytes>,
    counters: Arc<ClipCounters>,
) {
    // 数据面只记一次 warn：分片失败是异常事件，不能每帧刷日志。
    let mut warned = false;
    while let Some(message) = queue.recv().await {
        if !write_message(sink.as_ref(), &message, &counters, &mut warned).await {
            // 通道已关闭：队列随本任务结束而 drop，之后的 `send` 得到 `Closed`。
            return;
        }
    }
}

/// 写出一条消息的全部分片。
///
/// 返回 `false` 表示通道已关闭（writer 应退出）；单帧过大只丢弃当前消息并返回
/// `true`，后续消息照常发送。
async fn write_message(
    sink: &dyn FrameSink,
    message: &[u8],
    counters: &ClipCounters,
    warned: &mut bool,
) -> bool {
    let total_len = message.len();
    let count = fragment_count(total_len);

    for index in 0..count {
        let start = index * FRAGMENT_PAYLOAD_BYTES;
        let end = (start + FRAGMENT_PAYLOAD_BYTES).min(total_len);
        let frame = encode_frame(index, count, total_len, &message[start..end]);
        match sink.send_frame(frame).await {
            Ok(()) => {}
            Err(FrameSendError::TooLarge) => {
                counters.dropped_messages.fetch_add(1, Ordering::Relaxed);
                if !*warned {
                    *warned = true;
                    tracing::warn!(
                        total_len,
                        fragment_index = index,
                        "dropping a clip message whose fragment exceeded the SCTP message limit"
                    );
                }
                return true;
            }
            Err(FrameSendError::Closed) => return false,
        }
    }

    true
}

/// 一条消息需要多少分片；空消息也算一片（只有帧头）。
fn fragment_count(total_len: usize) -> usize {
    total_len.div_ceil(FRAGMENT_PAYLOAD_BYTES).max(1)
}

/// 组装一帧：7 字节帧头 + 本片载荷。
fn encode_frame(index: usize, count: usize, total_len: usize, payload: &[u8]) -> BytesMut {
    let mut frame = BytesMut::with_capacity(HEADER_BYTES + payload.len());
    frame.extend_from_slice(&[FRAME_VERSION, index as u8, count as u8]);
    frame.extend_from_slice(&(total_len as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

/// 解析后的一帧（载荷借自 DataChannel 消息）。
struct Frame<'a> {
    index: usize,
    count: usize,
    total_len: usize,
    payload: &'a [u8],
}

/// 解析并校验一帧；任何不一致都返回 `None`（调用方计入 `dropped_fragments`）。
fn parse_frame(frame: &[u8]) -> Option<Frame<'_>> {
    if frame.len() < HEADER_BYTES || frame[0] != FRAME_VERSION {
        return None;
    }
    let index = frame[1] as usize;
    let count = frame[2] as usize;
    let total_len = u32::from_le_bytes(frame[3..HEADER_BYTES].try_into().ok()?) as usize;

    if total_len > MAX_CLIP_MESSAGE_BYTES
        || count == 0
        || count > MAX_FRAGMENT_COUNT
        || index >= count
        || fragment_count(total_len) != count
    {
        return None;
    }

    let payload = &frame[HEADER_BYTES..];
    if payload.len() != expected_payload_len(index, count, total_len)? {
        return None;
    }

    Some(Frame {
        index,
        count,
        total_len,
        payload,
    })
}

/// 第 `index` 片应有的载荷长度。
fn expected_payload_len(index: usize, count: usize, total_len: usize) -> Option<usize> {
    if index + 1 < count {
        return Some(FRAGMENT_PAYLOAD_BYTES);
    }
    // 末片：总长减去前面 count-1 个完整分片。
    (count - 1)
        .checked_mul(FRAGMENT_PAYLOAD_BYTES)
        .and_then(|full| total_len.checked_sub(full))
}

/// 接收侧重组器：只保留一条未完成的消息，最多 1 MiB。
struct Reassembler {
    active: Option<PartialMessage>,
    counters: Arc<ClipCounters>,
}

/// 正在收的一条消息。
struct PartialMessage {
    total_len: usize,
    count: usize,
    /// 期待的下一个分片下标。
    next_index: usize,
    buffer: Vec<u8>,
    /// 最后一片被接纳的时刻；超时按它计算，进度会重置计时。
    last_fragment_at: tokio::time::Instant,
}

impl Reassembler {
    fn new(counters: Arc<ClipCounters>) -> Self {
        Self {
            active: None,
            counters,
        }
    }

    /// 未完成消息的超时时刻；没有半条消息时返回 `None`（poll 不需要被定时唤醒）。
    fn deadline(&self) -> Option<tokio::time::Instant> {
        self.active
            .as_ref()
            .map(|active| active.last_fragment_at + REASSEMBLY_TIMEOUT)
    }

    /// 丢掉超时未收齐的消息；返回是否真的丢了。
    fn expire(&mut self, now: tokio::time::Instant) -> bool {
        let expired = self.active.as_ref().is_some_and(|active| {
            now.duration_since(active.last_fragment_at) >= REASSEMBLY_TIMEOUT
        });
        if expired {
            self.active = None;
            self.counters
                .dropped_messages
                .fetch_add(1, Ordering::Relaxed);
        }
        expired
    }

    /// 吃进一条 DataChannel 消息；收齐一条完整消息时返回它。
    fn push(&mut self, frame: &[u8], now: tokio::time::Instant) -> Option<Bytes> {
        // 先处理超时：半条消息不能因为对端不再发消息而永远占着缓冲。
        self.expire(now);

        let Some(frame) = parse_frame(frame) else {
            self.counters
                .dropped_fragments
                .fetch_add(1, Ordering::Relaxed);
            return None;
        };

        if frame.index == 0 {
            // 新消息开始：未收齐的旧消息直接丢弃并计数。
            if self.active.take().is_some() {
                self.counters
                    .dropped_messages
                    .fetch_add(1, Ordering::Relaxed);
            }
            self.counters
                .received_fragments
                .fetch_add(1, Ordering::Relaxed);
            if frame.count == 1 {
                self.counters
                    .received_messages
                    .fetch_add(1, Ordering::Relaxed);
                return Some(Bytes::copy_from_slice(frame.payload));
            }
            self.active = Some(PartialMessage {
                total_len: frame.total_len,
                count: frame.count,
                next_index: 1,
                buffer: frame.payload.to_vec(),
                last_fragment_at: now,
            });
            return None;
        }

        let Some(active) = self.active.as_ref() else {
            // 没有起始分片：迟到的旧分片，忽略。
            self.counters
                .dropped_fragments
                .fetch_add(1, Ordering::Relaxed);
            return None;
        };
        if active.total_len != frame.total_len || active.count != frame.count {
            // 不属于当前消息（旧消息的尾巴，或新消息的头已经丢了）。
            self.counters
                .dropped_fragments
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if frame.index < active.next_index {
            // 重复分片。
            self.counters
                .dropped_fragments
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if frame.index > active.next_index {
            // 有序可靠通道上不该出现空洞；这条消息已经不可能完整，丢弃。
            self.active = None;
            self.counters
                .dropped_messages
                .fetch_add(1, Ordering::Relaxed);
            self.counters
                .dropped_fragments
                .fetch_add(1, Ordering::Relaxed);
            return None;
        }

        self.counters
            .received_fragments
            .fetch_add(1, Ordering::Relaxed);
        {
            let active = self.active.as_mut()?;
            active.buffer.extend_from_slice(frame.payload);
            active.next_index += 1;
            // 进度重置超时：慢链路上正常推进的消息不应被当作卡死。
            active.last_fragment_at = now;
        }

        if self
            .active
            .as_ref()
            .is_some_and(|active| active.next_index == active.count)
        {
            let complete = self.active.take()?;
            self.counters
                .received_messages
                .fetch_add(1, Ordering::Relaxed);
            return Some(Bytes::from(complete.buffer));
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use bytes::Bytes;
    use tokio::sync::mpsc;

    use super::{
        CLIP_LABEL, ClipCounters, ClipHandles, ClipSender, FRAGMENT_PAYLOAD_BYTES, FRAME_VERSION,
        FrameSendError, FrameSink, HEADER_BYTES, MAX_CLIP_MESSAGE_BYTES, REASSEMBLY_TIMEOUT,
        Reassembler, encode_frame, expected_payload_len, fragment_count, parse_frame, write_loop,
    };
    use crate::TransportError;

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
        let counters = std::sync::Arc::new(ClipCounters::default());
        let sender = ClipSender { queue, counters };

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

    /// The wire header is pinned: version, index, count and the LE total length.
    #[test]
    fn the_fragment_header_layout_is_pinned() {
        let total_len = 100 * 1024;
        let count = fragment_count(total_len);
        assert_eq!(count, 4, "100 KiB must split into 4 fragments of 32 KiB");
        assert_eq!(
            fragment_count(0),
            1,
            "an empty message is one empty fragment"
        );
        assert_eq!(
            fragment_count(MAX_CLIP_MESSAGE_BYTES),
            32,
            "1 MiB must fit in the u8 fragment count"
        );

        let payload = vec![0x5A_u8; FRAGMENT_PAYLOAD_BYTES];
        let frame = encode_frame(1, count, total_len, &payload);
        assert_eq!(frame.len(), HEADER_BYTES + FRAGMENT_PAYLOAD_BYTES);
        assert_eq!(&frame[..3], &[FRAME_VERSION, 1, 4]);
        assert_eq!(
            &frame[3..HEADER_BYTES],
            &(total_len as u32).to_le_bytes(),
            "total_len is little endian at offset 3"
        );

        let parsed = parse_frame(&frame).expect("a well formed fragment parses");
        assert_eq!(parsed.index, 1);
        assert_eq!(parsed.count, 4);
        assert_eq!(parsed.total_len, total_len);
        assert_eq!(parsed.payload, &payload[..]);

        // The last fragment carries the remainder, not a full payload.
        let last = encode_frame(3, count, total_len, &vec![0x11_u8; 4 * 1024]);
        assert_eq!(
            parse_frame(&last).map(|frame| frame.payload.len()),
            Some(4096)
        );
    }

    #[test]
    fn an_empty_message_round_trips_as_one_header_only_fragment() {
        let counters = std::sync::Arc::new(ClipCounters::default());
        let mut reassembler = Reassembler::new(std::sync::Arc::clone(&counters));
        let frame = encode_frame(0, 1, 0, &[]);
        assert_eq!(frame.len(), HEADER_BYTES);
        assert_eq!(
            reassembler
                .push(&frame, tokio::time::Instant::now())
                .map(|bytes| bytes.len()),
            Some(0),
            "an empty clipboard message is still a message"
        );
        assert_eq!(counters.received_messages.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn malformed_fragments_are_rejected() {
        let count = 4;
        let total_len = 100 * 1024;
        let full = vec![0_u8; FRAGMENT_PAYLOAD_BYTES];
        let good = encode_frame(1, count, total_len, &full);

        let mut wrong_version = good.clone();
        wrong_version[0] = FRAME_VERSION + 1;
        assert!(parse_frame(&wrong_version).is_none(), "unknown version");

        let mut zero_count = good.clone();
        zero_count[2] = 0;
        assert!(parse_frame(&zero_count).is_none(), "a zero count");

        let mut index_out_of_range = good.clone();
        index_out_of_range[1] = count as u8;
        assert!(parse_frame(&index_out_of_range).is_none(), "index == count");

        let mut too_long = good.clone();
        too_long[3..HEADER_BYTES]
            .copy_from_slice(&(MAX_CLIP_MESSAGE_BYTES as u32 + 1).to_le_bytes());
        assert!(parse_frame(&too_long).is_none(), "total_len above the cap");

        assert!(
            parse_frame(&good[..HEADER_BYTES - 1]).is_none(),
            "a truncated header"
        );

        let short_payload = encode_frame(1, count, total_len, &full[..full.len() - 1]);
        assert!(
            parse_frame(&short_payload).is_none(),
            "a non-final fragment must carry a full payload"
        );

        let mut wrong_count = good.clone();
        wrong_count[2] = 3;
        assert!(
            parse_frame(&wrong_count).is_none(),
            "count must match ceil(total_len / 32 KiB)"
        );

        assert_eq!(expected_payload_len(0, 1, 0), Some(0));
        assert_eq!(expected_payload_len(0, 1, 10), Some(10));
    }

    #[test]
    fn the_reassembler_delivers_only_complete_ordered_messages() {
        let counters = std::sync::Arc::new(ClipCounters::default());
        let mut reassembler = Reassembler::new(std::sync::Arc::clone(&counters));

        let message: Vec<u8> = (0..100 * 1024).map(|index| index as u8).collect();
        let count = fragment_count(message.len());
        let now = tokio::time::Instant::now();

        // A late non-zero fragment with no message started is ignored.
        let frames: Vec<Vec<u8>> = (0..count)
            .map(|index| {
                let start = index * FRAGMENT_PAYLOAD_BYTES;
                let end = (start + FRAGMENT_PAYLOAD_BYTES).min(message.len());
                encode_frame(index, count, message.len(), &message[start..end]).to_vec()
            })
            .collect();
        assert!(reassembler.push(&frames[1], now).is_none());
        assert_eq!(counters.dropped_fragments.load(Ordering::Relaxed), 1);

        // Out of order fragments reassemble into exactly the original bytes.
        assert!(reassembler.push(&frames[0], now).is_none());
        for (index, frame) in frames.iter().enumerate().skip(1) {
            let delivered = reassembler.push(frame, now);
            if index + 1 < count {
                assert!(delivered.is_none(), "fragment #{index} must not deliver");
            } else {
                assert_eq!(
                    delivered.as_deref(),
                    Some(&message[..]),
                    "the last fragment delivers the whole message"
                );
            }
        }
        assert_eq!(counters.received_messages.load(Ordering::Relaxed), 1);
        assert_eq!(
            counters.received_fragments.load(Ordering::Relaxed),
            count as u64,
            "only the fragments that contributed to a message are accepted"
        );

        // A duplicate fragment is ignored.
        assert!(reassembler.push(&frames[0], now).is_none());
        assert!(reassembler.push(&frames[1], now).is_none());
        assert!(reassembler.push(&frames[1], now).is_none());
        assert!(
            counters.dropped_fragments.load(Ordering::Relaxed) >= 2,
            "the duplicate is counted"
        );
    }

    #[test]
    fn an_unfinished_message_is_dropped_after_the_timeout() {
        let counters = std::sync::Arc::new(ClipCounters::default());
        let mut reassembler = Reassembler::new(std::sync::Arc::clone(&counters));

        let message = vec![7_u8; FRAGMENT_PAYLOAD_BYTES + 10];
        let count = fragment_count(message.len());
        let start = tokio::time::Instant::now();
        let first = encode_frame(0, count, message.len(), &message[..FRAGMENT_PAYLOAD_BYTES]);
        assert!(reassembler.push(&first, start).is_none());
        assert_eq!(
            counters.dropped_messages.load(Ordering::Relaxed),
            0,
            "a fresh partial message is not dropped"
        );

        let last = encode_frame(1, count, message.len(), &message[FRAGMENT_PAYLOAD_BYTES..]);
        let late = start + REASSEMBLY_TIMEOUT + std::time::Duration::from_millis(1);
        assert!(
            reassembler.push(&last, late).is_none(),
            "the timed out message must not be completed by a late fragment"
        );
        assert_eq!(
            counters.dropped_messages.load(Ordering::Relaxed),
            1,
            "the incomplete message is counted once"
        );
        assert_eq!(
            counters.dropped_fragments.load(Ordering::Relaxed),
            1,
            "the late fragment is ignored"
        );
    }

    #[test]
    fn a_newer_message_drops_the_previous_partial_one() {
        let counters = std::sync::Arc::new(ClipCounters::default());
        let mut reassembler = Reassembler::new(std::sync::Arc::clone(&counters));
        let now = tokio::time::Instant::now();

        let first = vec![1_u8; FRAGMENT_PAYLOAD_BYTES + 1];
        let first_count = fragment_count(first.len());
        assert!(
            reassembler
                .push(
                    &encode_frame(
                        0,
                        first_count,
                        first.len(),
                        &first[..FRAGMENT_PAYLOAD_BYTES]
                    ),
                    now
                )
                .is_none()
        );

        let second = b"second message".to_vec();
        let delivered = reassembler.push(&encode_frame(0, 1, second.len(), &second), now);
        assert_eq!(delivered.as_deref(), Some(&second[..]));
        assert_eq!(
            counters.dropped_messages.load(Ordering::Relaxed),
            1,
            "the abandoned partial message is counted"
        );
    }

    #[test]
    fn fragment_progress_extends_the_reassembly_deadline() {
        let counters = std::sync::Arc::new(ClipCounters::default());
        let mut reassembler = Reassembler::new(std::sync::Arc::clone(&counters));

        let message: Vec<u8> = (0..2 * FRAGMENT_PAYLOAD_BYTES + 5)
            .map(|index| (index % 241) as u8)
            .collect();
        let count = fragment_count(message.len());
        assert_eq!(count, 3);
        let start = tokio::time::Instant::now();
        let frames: Vec<Vec<u8>> = (0..count)
            .map(|index| {
                let offset = index * FRAGMENT_PAYLOAD_BYTES;
                let end = (offset + FRAGMENT_PAYLOAD_BYTES).min(message.len());
                encode_frame(index, count, message.len(), &message[offset..end]).to_vec()
            })
            .collect();

        assert!(reassembler.push(&frames[0], start).is_none());
        // 1.5s later, still within the timeout measured from the last progress.
        let mid = start + Duration::from_millis(1_500);
        assert!(reassembler.push(&frames[1], mid).is_none());
        // 3s after the start but only 1.5s after the last accepted fragment: not expired.
        let late = start + Duration::from_millis(3_000);
        assert_eq!(
            reassembler.push(&frames[2], late).as_deref(),
            Some(&message[..]),
            "progress resets the reassembly deadline"
        );
        assert_eq!(
            counters.dropped_messages.load(Ordering::Relaxed),
            0,
            "a slow but progressing message is not dropped"
        );
    }

    // -- writer tests: a failed frame must not wedge later messages -------------------------

    /// A fake `FrameSink`: records successful frames and can fail one chosen call.
    struct FakeSink {
        sent: std::sync::Mutex<Vec<Vec<u8>>>,
        calls: AtomicUsize,
        fail_at_call: usize,
        failure: FrameSendError,
    }

    impl FakeSink {
        fn failing_at(call: usize, failure: FrameSendError) -> Self {
            Self {
                sent: std::sync::Mutex::new(Vec::new()),
                calls: AtomicUsize::new(0),
                fail_at_call: call,
                failure,
            }
        }

        fn sent_frames(&self) -> Vec<Vec<u8>> {
            self.sent
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    #[async_trait::async_trait]
    impl FrameSink for FakeSink {
        async fn send_frame(&self, frame: bytes::BytesMut) -> Result<(), FrameSendError> {
            let call = self.calls.fetch_add(1, Ordering::Relaxed) + 1;
            if call == self.fail_at_call {
                return Err(self.failure);
            }
            self.sent
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(frame.to_vec());
            Ok(())
        }
    }

    /// Collect everything the fake sink actually wrote and reassemble it.
    fn delivered(frames: &[Vec<u8>]) -> (Vec<Vec<u8>>, std::sync::Arc<ClipCounters>) {
        let counters = std::sync::Arc::new(ClipCounters::default());
        let mut reassembler = Reassembler::new(std::sync::Arc::clone(&counters));
        let now = tokio::time::Instant::now();
        let delivered = frames
            .iter()
            .filter_map(|frame| reassembler.push(frame, now))
            .map(|bytes| bytes.to_vec())
            .collect();
        (delivered, counters)
    }

    #[tokio::test]
    async fn a_failed_fragment_drops_only_that_message_and_keeps_the_writer_alive() {
        let counters = std::sync::Arc::new(ClipCounters::default());
        let (queue, messages) = mpsc::channel(4);

        let first = vec![0xAA_u8; 100 * 1024];
        let second = b"still delivered".to_vec();
        queue
            .send(Bytes::from(first.clone()))
            .await
            .expect("enqueue the first message");
        queue
            .send(Bytes::from(second.clone()))
            .await
            .expect("enqueue the second message");
        drop(queue);

        // Fail the second fragment of the first message with the "too large" error.
        let sink = std::sync::Arc::new(FakeSink::failing_at(2, FrameSendError::TooLarge));
        let frame_sink: std::sync::Arc<dyn FrameSink> = sink.clone();
        write_loop(frame_sink, messages, std::sync::Arc::clone(&counters)).await;

        assert_eq!(
            counters.dropped_messages.load(Ordering::Relaxed),
            1,
            "the interrupted message is counted as dropped"
        );
        let (delivered, receive_counters) = delivered(&sink.sent_frames());
        assert_eq!(
            delivered,
            vec![second],
            "the message after the failure is still delivered intact"
        );
        assert_eq!(
            receive_counters.dropped_messages.load(Ordering::Relaxed),
            1,
            "the receiver abandons the half written message when the next one starts"
        );
    }

    #[tokio::test]
    async fn a_closed_channel_stops_the_writer_and_reports_closed() {
        let counters = std::sync::Arc::new(ClipCounters::default());
        let (queue, messages) = mpsc::channel(4);
        queue
            .send(Bytes::from_static(b"first"))
            .await
            .expect("enqueue the first message");
        queue
            .send(Bytes::from_static(b"second"))
            .await
            .expect("enqueue the second message");
        drop(queue);

        let sink = std::sync::Arc::new(FakeSink::failing_at(1, FrameSendError::Closed));
        let frame_sink: std::sync::Arc<dyn FrameSink> = sink.clone();
        write_loop(frame_sink, messages, std::sync::Arc::clone(&counters)).await;

        assert!(
            sink.sent_frames().is_empty(),
            "a closed channel writes nothing"
        );
        assert_eq!(
            counters.dropped_messages.load(Ordering::Relaxed),
            0,
            "closure is not counted as a dropped message"
        );
    }
}
