//! 会话层与具体 WebRTC 实现之间的接缝。
//!
//! 门面只依赖 [`MediaBackend`]：生产实现 [`WebrtcMedia`] 用
//! [`reachly_transport::WebrtcTransport`] 建连，并交出视频句柄、`ctrl`/`clip` 端点与
//! 统计来源；测试注入 fake 后端，因此门面的 loopback 测试不需要真实 PeerConnection。
//!
//! # ctrl 与 clip 端点的类型
//!
//! `reachly-transport` 的 `CtrlSender` / `CtrlReceiver` / `ClipSender` / `ClipReceiver`
//! 只能由一条真实的 webrtc 连接产生（没有公开构造器），而本 crate 的 fake 后端必须能
//! 自己造出同样的字节通路。因此门面对外交付的是本模块的 [`CtrlSender`] /
//! [`CtrlReceiver`] / [`ClipSender`] / [`ClipReceiver`]：它们把 [`CtrlSend`] /
//! [`CtrlRecv`] / [`ClipSend`] / [`ClipRecv`] 实现接缝包成具体类型，语义与 transport 的
//! 句柄一致（有序、可靠、关闭后可观察）。生产路径由 `WebrtcCtrlEndpoints` /
//! `WebrtcClipEndpoints` 直接转发到 transport 的句柄，没有额外队列或拷贝。
//!
//! # 统计
//!
//! [`reachly_transport::WebrtcTransport::stats`] 是具体类型上的 inherent 方法，不在
//! [`reachly_transport::Transport`] trait 上：把它加进 trait 会逼每个 fake 实现一份它
//! 没有的测量，只能返回零，那等于把「未知」伪装成数据。因此门面只依赖 [`StatsSource`]
//! 接缝，测试注入固定快照。

use std::sync::{Arc, Mutex, MutexGuard};

use bytes::Bytes;
use reachly_transport::{
    ClipReceiver as TransportClipReceiver, ClipSender as TransportClipSender,
    CtrlReceiver as TransportCtrlReceiver, CtrlSender as TransportCtrlSender, PeerConfig,
    Transport, TransportError, TransportEvent, TransportStats, VideoReceiver, VideoSender,
    WebrtcTransport,
};
use tokio::sync::broadcast;

use crate::{IceConfig, SessionError};

/// ctrl 发送端的实现接缝。
///
/// 生产实现转发到 webrtc 的 `ctrl` DataChannel；fake 实现用自己的有界队列。会话层只
/// 依赖三条语义：记录按调用顺序到达、不丢记录、通道关闭后 `send` 报错。
#[async_trait::async_trait]
pub trait CtrlSend: Send + Sync {
    /// 发送一条已编码记录；ctrl 通道关闭后返回 [`TransportError::Closed`]。
    async fn send(&self, bytes: Bytes) -> Result<(), TransportError>;
}

/// ctrl 接收端的实现接缝；通道关闭后 [`Self::recv`] 返回 `None`。
#[async_trait::async_trait]
pub trait CtrlRecv: Send {
    /// 等下一段字节；通道关闭后返回 `None`。
    async fn recv(&mut self) -> Option<Bytes>;
}

/// 门面交付的 ctrl 发送句柄；可克隆，供转发任务长期持有。
pub struct CtrlSender(Arc<dyn CtrlSend>);

impl CtrlSender {
    /// 用任意实现构造：生产路径传 webrtc 适配器，测试传 fake。
    pub fn new(inner: Arc<dyn CtrlSend>) -> Self {
        Self(inner)
    }

    /// 发送一条已编码记录；通道关闭后返回 [`TransportError::Closed`]。
    pub async fn send(&self, bytes: Bytes) -> Result<(), TransportError> {
        self.0.send(bytes).await
    }
}

impl Clone for CtrlSender {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl std::fmt::Debug for CtrlSender {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 句柄本身没有可读状态；给调用方的日志一个稳定的名字即可。
        formatter.debug_struct("CtrlSender").finish_non_exhaustive()
    }
}

/// 门面交付的 ctrl 接收句柄；只能取到一次，通道关闭后 `recv` 返回 `None`。
pub struct CtrlReceiver(Box<dyn CtrlRecv>);

impl CtrlReceiver {
    /// 用任意实现构造：生产路径传 webrtc 适配器，测试传 fake。
    pub fn new(inner: Box<dyn CtrlRecv>) -> Self {
        Self(inner)
    }

    /// 等下一段字节；通道关闭后返回 `None`。
    pub async fn recv(&mut self) -> Option<Bytes> {
        self.0.recv().await
    }
}

impl std::fmt::Debug for CtrlReceiver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CtrlReceiver")
            .finish_non_exhaustive()
    }
}

/// clip 发送端的实现接缝。
///
/// 生产实现转发到 webrtc 的 `clip` DataChannel；fake 实现用自己的有界队列。语义与
/// [`CtrlSend`] 相同：消息按调用顺序整条到达、不丢消息、通道关闭后 `send` 报错。
#[async_trait::async_trait]
pub trait ClipSend: Send + Sync {
    /// 发送一段剪贴板文本；clip 通道关闭后返回 [`TransportError::Closed`]。
    async fn send(&self, bytes: Bytes) -> Result<(), TransportError>;
}

/// clip 接收端的实现接缝；通道关闭后 [`Self::recv`] 返回 `None`。
#[async_trait::async_trait]
pub trait ClipRecv: Send {
    /// 等下一段剪贴板文本；通道关闭后返回 `None`。
    async fn recv(&mut self) -> Option<Bytes>;
}

/// 门面交付的 clip 发送句柄；可克隆，供同步任务长期持有。
pub struct ClipSender(Arc<dyn ClipSend>);

impl ClipSender {
    /// 用任意实现构造：生产路径传 webrtc 适配器，测试传 fake。
    pub fn new(inner: Arc<dyn ClipSend>) -> Self {
        Self(inner)
    }

    /// 发送一段剪贴板文本；通道关闭后返回 [`TransportError::Closed`]。
    pub async fn send(&self, bytes: Bytes) -> Result<(), TransportError> {
        self.0.send(bytes).await
    }
}

impl Clone for ClipSender {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl std::fmt::Debug for ClipSender {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 句柄本身没有可读状态；给调用方的日志一个稳定的名字即可。
        formatter.debug_struct("ClipSender").finish_non_exhaustive()
    }
}

/// 门面交付的 clip 接收句柄；只能取到一次，通道关闭后 `recv` 返回 `None`。
pub struct ClipReceiver(Box<dyn ClipRecv>);

impl ClipReceiver {
    /// 用任意实现构造：生产路径传 webrtc 适配器，测试传 fake。
    pub fn new(inner: Box<dyn ClipRecv>) -> Self {
        Self(inner)
    }

    /// 等下一段剪贴板文本；通道关闭后返回 `None`。
    pub async fn recv(&mut self) -> Option<Bytes> {
        self.0.recv().await
    }
}

impl std::fmt::Debug for ClipReceiver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClipReceiver")
            .finish_non_exhaustive()
    }
}

/// 一条媒体连接的 ctrl 端点。
///
/// 通道在传输层 `Connected` 之后才异步打开：打开前 [`Self::ctrl_sender`] 与
/// [`Self::take_ctrl_receiver`] 都返回 `None`，打开后 sender 可反复取用（可克隆），
/// receiver 只交付一次。门面把它包装成
/// [`crate::ControllerSession::ctrl_sender`] / [`crate::AcceptedSession::ctrl_receiver`]。
pub trait CtrlEndpoints: Send + Sync {
    /// ctrl 通道的发送端；通道还没打开时返回 `None`。
    fn ctrl_sender(&self) -> Option<CtrlSender>;

    /// 取走 ctrl 通道的接收端；只成功一次。
    fn take_ctrl_receiver(&self) -> Option<CtrlReceiver>;
}

/// 一条媒体连接的 `clip`（剪贴板文本）端点。
///
/// 与 [`CtrlEndpoints`] 同构、同样在 `Connected` 之后才异步打开；门面把它包装成
/// [`crate::ControllerSession::clip_sender`] / [`crate::ControllerSession::wait_clip`] /
/// [`crate::AcceptedSession::clip_receiver`]。
pub trait ClipEndpoints: Send + Sync {
    /// clip 通道的发送端；通道还没打开时返回 `None`。
    fn clip_sender(&self) -> Option<ClipSender>;

    /// 取走 clip 通道的接收端；只成功一次。
    fn take_clip_receiver(&self) -> Option<ClipReceiver>;
}

/// 会话统计的读取接缝。
///
/// 见模块文档：统计是具体传输类型的能力，不进 [`reachly_transport::Transport`] trait。
/// 实现只做一次快照，缺少的测量值用 `None` 表示，绝不返回 0 占位；门面另有 2s 兜底
/// 超时（生产实现内部本来就有 1s 上限），所以读取不会无限等。
#[async_trait::async_trait]
pub trait StatsSource: Send + Sync {
    /// 读一次统计快照；失败返回具体的传输错误。
    async fn stats(&self) -> Result<TransportStats, TransportError>;
}

/// 一次建连交付给门面的句柄集合。
pub struct MediaHandle {
    /// 用于 SDP 协商、事件订阅与关闭的传输。
    pub transport: Arc<dyn Transport>,
    /// 视频发送句柄：只有受控端的生产后端给 `Some`。
    pub video_sender: Option<VideoSender>,
    /// 这次连接自己的 ctrl 端点（通道打开后才交出句柄）。
    pub ctrl: Arc<dyn CtrlEndpoints>,
    /// 这次连接自己的 clip 端点（通道打开后才交出句柄）。
    pub clip: Arc<dyn ClipEndpoints>,
    /// 这次连接的统计来源。
    pub stats: Arc<dyn StatsSource>,
}

/// 建传输并交出媒体句柄的工厂。
///
/// 之所以是工厂而不是直接传 `Arc<dyn Transport>`：受控端要为**每一台**接进来的控端
/// 新建一条发送端连接；控端则要在建连后、远端轨到达时再取视频接收句柄。
#[async_trait::async_trait]
pub trait MediaBackend: Send + Sync {
    /// 受控端：建一条发送端连接，并交出视频发送句柄、ctrl/clip 端点与统计来源。
    ///
    /// `ice` 是本次会话的 ICE server 列表与策略，由
    /// [`crate::SessionConfig::ice_config`] 根据
    /// 运维 URL、策略以及刚刚收到的 TURN 凭据算好；后端不再自己读配置。
    ///
    /// fake 后端没有真实的 webrtc 媒体句柄，`video_sender` 返回 `None`；生产实现返回
    /// `Some`。
    async fn create_offerer(&self, ice: IceConfig) -> Result<MediaHandle, SessionError>;

    /// 控端：建一条接收端连接（`Recvonly` transceiver）；`ice` 语义同
    /// [`Self::create_offerer`]。
    async fn create_answerer(&self, ice: IceConfig) -> Result<MediaHandle, SessionError>;

    /// 控端：远端轨到达后取出视频接收句柄。
    ///
    /// 第一个 RTP 包到达前返回 `None`（`on_track` 尚未触发）；调用方应先等
    /// `transport().events()` 里的 [`reachly_transport::TransportEvent::RemoteTrackOpened`]。
    fn take_video_receiver(&self) -> Option<VideoReceiver> {
        None
    }
}

/// 生产实现：基于 [`WebrtcTransport`] 的 [`MediaBackend`]。
#[derive(Default)]
pub struct WebrtcMedia {
    config: PeerConfig,
    /// 控端的接收端连接：`take_video_receiver` 需要从同一条连接上取远端轨。
    answerer: Mutex<Option<Arc<WebrtcTransport>>>,
}

impl WebrtcMedia {
    /// 用给定的建连参数构造。
    pub fn new(config: PeerConfig) -> Self {
        Self {
            config,
            answerer: Mutex::new(None),
        }
    }

    fn lock_answerer(&self) -> MutexGuard<'_, Option<Arc<WebrtcTransport>>> {
        // 这里没有会 panic 的临界区，锁中毒也不该丢掉已建好的连接。
        self.answerer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 把 [`WebrtcTransport`] 的 ctrl 句柄适配成会话层的端点。
struct WebrtcCtrlEndpoints {
    transport: Arc<WebrtcTransport>,
}

impl WebrtcCtrlEndpoints {
    fn shared(transport: Arc<WebrtcTransport>) -> Arc<dyn CtrlEndpoints> {
        Arc::new(Self { transport })
    }
}

impl CtrlEndpoints for WebrtcCtrlEndpoints {
    fn ctrl_sender(&self) -> Option<CtrlSender> {
        let sender = self.transport.ctrl()?;
        Some(CtrlSender::new(Arc::new(TransportCtrlSend(sender))))
    }

    fn take_ctrl_receiver(&self) -> Option<CtrlReceiver> {
        let receiver = self.transport.take_ctrl_receiver()?;
        Some(CtrlReceiver::new(Box::new(TransportCtrlRecv(receiver))))
    }
}

/// 直接转发到 transport 发送句柄，不经过额外队列。
struct TransportCtrlSend(TransportCtrlSender);

#[async_trait::async_trait]
impl CtrlSend for TransportCtrlSend {
    async fn send(&self, bytes: Bytes) -> Result<(), TransportError> {
        self.0.send(bytes).await
    }
}

/// 直接转发到 transport 接收句柄，不经过额外队列。
struct TransportCtrlRecv(TransportCtrlReceiver);

#[async_trait::async_trait]
impl CtrlRecv for TransportCtrlRecv {
    async fn recv(&mut self) -> Option<Bytes> {
        self.0.recv().await
    }
}

/// 把 [`WebrtcTransport`] 的 clip 句柄适配成会话层的端点。
struct WebrtcClipEndpoints {
    transport: Arc<WebrtcTransport>,
}

impl WebrtcClipEndpoints {
    fn shared(transport: Arc<WebrtcTransport>) -> Arc<dyn ClipEndpoints> {
        Arc::new(Self { transport })
    }
}

impl ClipEndpoints for WebrtcClipEndpoints {
    fn clip_sender(&self) -> Option<ClipSender> {
        let sender = self.transport.clip()?;
        Some(ClipSender::new(Arc::new(TransportClipSend(sender))))
    }

    fn take_clip_receiver(&self) -> Option<ClipReceiver> {
        let receiver = self.transport.take_clip_receiver()?;
        Some(ClipReceiver::new(Box::new(TransportClipRecv(receiver))))
    }
}

/// 直接转发到 transport 的 clip 发送句柄，不经过额外队列。
struct TransportClipSend(TransportClipSender);

#[async_trait::async_trait]
impl ClipSend for TransportClipSend {
    async fn send(&self, bytes: Bytes) -> Result<(), TransportError> {
        self.0.send(bytes).await
    }
}

/// 直接转发到 transport 的 clip 接收句柄，不经过额外队列。
struct TransportClipRecv(TransportClipReceiver);

#[async_trait::async_trait]
impl ClipRecv for TransportClipRecv {
    async fn recv(&mut self) -> Option<Bytes> {
        self.0.recv().await
    }
}

/// 把 [`WebrtcTransport::stats`] 适配成会话层的统计来源。
struct WebrtcStatsSource {
    transport: Arc<WebrtcTransport>,
}

impl WebrtcStatsSource {
    fn shared(transport: Arc<WebrtcTransport>) -> Arc<dyn StatsSource> {
        Arc::new(Self { transport })
    }
}

#[async_trait::async_trait]
impl StatsSource for WebrtcStatsSource {
    async fn stats(&self) -> Result<TransportStats, TransportError> {
        self.transport.stats().await
    }
}

#[async_trait::async_trait]
impl MediaBackend for WebrtcMedia {
    async fn create_offerer(&self, ice: IceConfig) -> Result<MediaHandle, SessionError> {
        tracing::debug!(
            servers = ice.servers.len(),
            policy = ?ice.policy,
            "creating the offerer media transport"
        );
        let (transport, video_sender) = WebrtcTransport::offerer(self.peer_config(ice)).await?;
        let ctrl = WebrtcCtrlEndpoints::shared(Arc::clone(&transport));
        let clip = WebrtcClipEndpoints::shared(Arc::clone(&transport));
        let stats = WebrtcStatsSource::shared(Arc::clone(&transport));
        let transport: Arc<dyn Transport> = transport;
        Ok(MediaHandle {
            transport,
            video_sender: Some(video_sender),
            ctrl,
            clip,
            stats,
        })
    }

    async fn create_answerer(&self, ice: IceConfig) -> Result<MediaHandle, SessionError> {
        tracing::debug!(
            servers = ice.servers.len(),
            policy = ?ice.policy,
            "creating the answerer media transport"
        );
        let transport = WebrtcTransport::answerer(self.peer_config(ice)).await?;
        {
            let mut slot = self.lock_answerer();
            *slot = Some(Arc::clone(&transport));
        }
        let ctrl = WebrtcCtrlEndpoints::shared(Arc::clone(&transport));
        let clip = WebrtcClipEndpoints::shared(Arc::clone(&transport));
        let stats = WebrtcStatsSource::shared(Arc::clone(&transport));
        let transport: Arc<dyn Transport> = transport;
        Ok(MediaHandle {
            transport,
            video_sender: None,
            ctrl,
            clip,
            stats,
        })
    }

    fn take_video_receiver(&self) -> Option<VideoReceiver> {
        let transport = Arc::clone(self.lock_answerer().as_ref()?);
        transport.start_video_receiver()
    }
}

impl WebrtcMedia {
    /// 本次建连的 [`PeerConfig`]：本机绑定地址沿用构造时的配置，ICE server 列表来自
    /// 本次会话算出的 [`IceConfig`]。
    fn peer_config(&self, ice: IceConfig) -> PeerConfig {
        let mut config = self.config.clone();
        config.ice_servers = ice.servers;
        // `IcePolicy::Relay` 是强制中继的运维/验收开关；其余策略都让 ICE 按正常优先级
        // 收集候选（AllowRelay 只是把 TURN 服务器加进列表，不改变收集策略）。
        config.ice_transport_policy = match ice.policy {
            crate::IcePolicy::Relay => reachly_transport::IceTransportPolicy::Relay,
            crate::IcePolicy::Direct | crate::IcePolicy::AllowRelay => {
                reachly_transport::IceTransportPolicy::All
            }
        };
        config
    }
}

/// 建连之前就能交给调用方、建连之后再接上真实传输的传输句柄。
///
/// 控端要在 `negotiate` 之后才拿得到 TURN 凭据，而调用方（bin）在 `negotiate` 之前
/// 就要订阅传输事件；本类型把「句柄」与「真实传输」解耦：`connect_with` 时先建好事件
/// 广播，凭据到位、真实传输建好时再 [`Self::attach`]。真实传输的事件被转发到本类型的
/// 广播，调用方提前订阅的 receiver 不会漏掉 `Connected` / `RemoteTrackOpened`。
///
/// 转发任务只持有真实传输的事件 receiver（不持有传输本身），所以本类型析构后真实
/// 传输不会被任务吊住。
pub(crate) struct DeferredTransport {
    inner: Mutex<Option<Arc<dyn Transport>>>,
    events: broadcast::Sender<TransportEvent>,
}

impl DeferredTransport {
    /// 事件广播容量：握手到建连之间的事件很少，32 足够且不会无限增长。
    const EVENT_CAPACITY: usize = 32;

    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(None),
            events: broadcast::channel(Self::EVENT_CAPACITY).0,
        })
    }

    fn lock_inner(&self) -> MutexGuard<'_, Option<Arc<dyn Transport>>> {
        // 这里没有会 panic 的临界区，锁中毒也不该丢掉已经建好的连接。
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn transport(&self) -> Result<Arc<dyn Transport>, TransportError> {
        self.lock_inner().clone().ok_or_else(|| {
            TransportError::Build("the media transport has not been created yet".to_owned())
        })
    }

    /// 接上真实传输并开始转发它的事件。
    pub(crate) fn attach(&self, transport: Arc<dyn Transport>) {
        let mut events = transport.events();
        *self.lock_inner() = Some(transport);

        let forward = self.events.clone();
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(event) => {
                        let _ = forward.send(event);
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::debug!(skipped, "deferred transport event receiver lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }
}

#[async_trait::async_trait]
impl Transport for DeferredTransport {
    async fn create_offer(&self) -> Result<String, TransportError> {
        self.transport()?.create_offer().await
    }

    async fn create_offer_trickle(&self) -> Result<String, TransportError> {
        self.transport()?.create_offer_trickle().await
    }

    async fn accept_offer(&self, sdp: &str) -> Result<String, TransportError> {
        self.transport()?.accept_offer(sdp).await
    }

    async fn accept_offer_trickle(&self, sdp: &str) -> Result<String, TransportError> {
        self.transport()?.accept_offer_trickle(sdp).await
    }

    async fn accept_answer(&self, sdp: &str) -> Result<(), TransportError> {
        self.transport()?.accept_answer(sdp).await
    }

    async fn add_remote_candidate(
        &self,
        candidate: &reachly_transport::LocalCandidate,
    ) -> Result<(), TransportError> {
        self.transport()?.add_remote_candidate(candidate).await
    }

    async fn add_remote_candidate_str(
        &self,
        candidate: &str,
        mid: Option<&str>,
        mline_index: Option<u16>,
    ) -> Result<(), TransportError> {
        self.transport()?
            .add_remote_candidate_str(candidate, mid, mline_index)
            .await
    }

    async fn ice_restart(&self) -> Result<String, TransportError> {
        self.transport()?.ice_restart().await
    }

    async fn remote_fingerprint(&self) -> Result<Option<String>, TransportError> {
        self.transport()?.remote_fingerprint().await
    }

    fn events(&self) -> broadcast::Receiver<TransportEvent> {
        self.events.subscribe()
    }

    async fn close(&self) -> Result<(), TransportError> {
        // 还没建连就关闭没有资源要释放，按幂等成功处理。
        let transport = self.lock_inner().clone();
        match transport {
            Some(transport) => transport.close().await,
            None => Ok(()),
        }
    }
}
