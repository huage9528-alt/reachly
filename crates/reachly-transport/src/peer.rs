//! [`WebrtcTransport`]：`PeerConnection` 的构建、SDP 协商、非 trickle ICE 与事件转发。

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::media_engine::MIME_TYPE_H264;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RtpCodecKind,
};
use rtc::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit, SSRC};
use tokio::sync::{Notify, broadcast};
use webrtc::data_channel::DataChannel;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_remote::TrackRemote;
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCConfiguration, RTCConfigurationBuilder, RTCIceCandidateInit, RTCIceGatheringState,
    RTCIceServer, RTCIceTransportPolicy, RTCPeerConnectionIceEvent, RTCPeerConnectionState,
    RTCSessionDescription, Registry, register_default_interceptors,
};
use webrtc::runtime::default_runtime;

use crate::clip::{self, CLIP_LABEL, ClipHandles};
use crate::config::{
    H264_CLOCK_RATE, H264_PAYLOAD_TYPE, H264_SDP_FMTP, IceServerConfig, IceTransportPolicy,
    PeerConfig,
};
use crate::ctrl::{self, CTRL_LABEL, CtrlHandles};
use crate::stats::{self, TransportStats};
use crate::video::{VideoReceiver, VideoSender};
use crate::{
    ClipReceiver, ClipSender, CtrlReceiver, CtrlSender, LocalCandidate, Transport, TransportError,
    TransportEvent,
};

/// 事件广播通道容量。
///
/// 事件本身很少（几次状态变化 + 若干候选），32 足够；订阅者跟不上时旧事件被丢弃，
/// handler 永远不会因为业务层慢而阻塞。
const EVENT_CHANNEL_CAPACITY: usize = 32;

/// 非 trickle 模式下等待 ICE gathering 完成的上限。
///
/// loopback 实测 < 1 ms；跨公网最坏情况远小于该值，超过即视为失败。
const ICE_GATHERING_TIMEOUT: Duration = Duration::from_secs(5);

/// H.264 视频编码固定使用的 SSRC，便于日志与抓包对齐。
const VIDEO_SSRC: SSRC = 0x5EED_0A01;

/// 一对 WebRTC 端点中的本端。
///
/// 用 [`WebrtcTransport::offerer`] 或 [`WebrtcTransport::answerer`] 创建；
/// 同一进程内两人端点即可完成协商（见 `tests/peer_loopback.rs`）。
pub struct WebrtcTransport {
    connection: Arc<dyn PeerConnection>,
    events: broadcast::Sender<TransportEvent>,
    handler: Arc<EventHandler>,
}

impl WebrtcTransport {
    /// 创建受控端：注册 H.264、添加一条发送用的视频轨，并建好 `ctrl` 通道。
    pub async fn offerer(config: PeerConfig) -> Result<(Arc<Self>, VideoSender), TransportError> {
        let transport = Self::build(config, ctrl::Role::Offerer).await?;

        let track = local_video_track()?;
        let rtp_sender = transport
            .connection
            .add_track(Arc::clone(&track) as Arc<dyn TrackLocal>)
            .await
            .map_err(|error| TransportError::Build(format!("add H.264 track: {error}")))?;
        tracing::debug!(ssrc = VIDEO_SSRC, "added local H.264 video track");

        // agent 是 offerer，按 ruling R1 在 `create_offer` 之前建 `ctrl`：SCTP 的
        // `m=application` 段才会进 offer，对端也才能靠 DCEP 拿到同一条通道。
        // `None` 就是默认的 ordered + reliable。
        let ctrl_channel = transport
            .connection
            .create_data_channel(CTRL_LABEL, None)
            .await
            .map_err(|error| {
                TransportError::Build(format!("create the ctrl data channel: {error}"))
            })?;
        ctrl::start(
            ctrl_channel,
            Arc::downgrade(&transport.handler.ctrl),
            transport.events.clone(),
        );

        // `clip` 与 `ctrl` 同一次 offer 里建：label 不同、互不影响，但必须在
        // `create_offer` 之前创建，理由与 ctrl 相同。
        let clip_channel = transport
            .connection
            .create_data_channel(CLIP_LABEL, None)
            .await
            .map_err(|error| {
                TransportError::Build(format!("create the clip data channel: {error}"))
            })?;
        clip::start(
            clip_channel,
            Arc::downgrade(&transport.handler.clip),
            transport.events.clone(),
        );

        Ok((transport, VideoSender::new(rtp_sender, track, VIDEO_SSRC)))
    }

    /// 创建控端：添加一条 recvonly 视频 transceiver。
    ///
    /// 必须在 `set_remote_description` 之前完成，这样 answer 里才是明确的
    /// `a=recvonly`（与 spike 的 `save-to-disk-h26x` 模式一致）。
    pub async fn answerer(config: PeerConfig) -> Result<Arc<Self>, TransportError> {
        let transport = Self::build(config, ctrl::Role::Answerer).await?;

        transport
            .connection
            .add_transceiver_from_kind(
                RtpCodecKind::Video,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Recvonly,
                    ..Default::default()
                }),
            )
            .await
            .map_err(|error| {
                TransportError::Build(format!("add recvonly video transceiver: {error}"))
            })?;
        tracing::debug!("added recvonly H.264 video transceiver");

        Ok(transport)
    }

    /// 生成本端 offer，并在 ICE gathering 完成后返回完整 SDP（非 trickle）。
    pub async fn create_offer(&self) -> Result<String, TransportError> {
        self.create_offer_trickle().await?;
        self.wait_for_ice_gathering().await?;

        let description = self.connection.local_description().await.ok_or_else(|| {
            TransportError::Offer("no local description after ICE gathering".to_owned())
        })?;
        tracing::debug!(bytes = description.sdp.len(), "offer ready");
        Ok(description.sdp)
    }

    /// 生成本端 offer，设置 local description 后立刻返回 SDP（trickle）。
    ///
    /// 返回时 ICE gathering 通常还没完成：候选会随后从
    /// [`TransportEvent::LocalCandidate`] 事件流里出来，由调用方经信令逐条转发。
    pub async fn create_offer_trickle(&self) -> Result<String, TransportError> {
        let offer = self
            .connection
            .create_offer(None)
            .await
            .map_err(|error| TransportError::Offer(format!("create_offer: {error}")))?;
        self.connection
            .set_local_description(offer)
            .await
            .map_err(|error| TransportError::Offer(format!("set_local_description: {error}")))?;

        let description = self.connection.local_description().await.ok_or_else(|| {
            TransportError::Offer("no local description after create_offer".to_owned())
        })?;
        tracing::debug!(bytes = description.sdp.len(), "trickle offer ready");
        Ok(description.sdp)
    }

    /// 应用远端 offer，返回本端 answer 的完整 SDP（非 trickle）。
    pub async fn accept_offer(&self, sdp: &str) -> Result<String, TransportError> {
        self.accept_offer_trickle(sdp).await?;
        self.wait_for_ice_gathering().await?;

        let description = self.connection.local_description().await.ok_or_else(|| {
            TransportError::Answer("no local description after ICE gathering".to_owned())
        })?;
        tracing::debug!(bytes = description.sdp.len(), "answer ready");
        Ok(description.sdp)
    }

    /// 应用远端 offer，设置 local answer 后立刻返回 SDP（trickle）。
    ///
    /// 与 [`Self::accept_offer`] 一样先建 answer 再设置 local description；区别是
    /// 不等 gathering：answer 先发出去，候选随后沿事件流补发。
    pub async fn accept_offer_trickle(&self, sdp: &str) -> Result<String, TransportError> {
        let offer = RTCSessionDescription::offer(sdp.to_owned())
            .map_err(|error| TransportError::Answer(format!("parse offer: {error}")))?;
        self.connection
            .set_remote_description(offer)
            .await
            .map_err(|error| {
                TransportError::Answer(format!("set_remote_description(offer): {error}"))
            })?;

        let answer = self
            .connection
            .create_answer(None)
            .await
            .map_err(|error| TransportError::Answer(format!("create_answer: {error}")))?;
        self.connection
            .set_local_description(answer)
            .await
            .map_err(|error| TransportError::Answer(format!("set_local_description: {error}")))?;

        let description = self.connection.local_description().await.ok_or_else(|| {
            TransportError::Answer("no local description after create_answer".to_owned())
        })?;
        tracing::debug!(bytes = description.sdp.len(), "trickle answer ready");
        Ok(description.sdp)
    }

    /// 应用远端 answer。
    pub async fn accept_answer(&self, sdp: &str) -> Result<(), TransportError> {
        let answer = RTCSessionDescription::answer(sdp.to_owned())
            .map_err(|error| TransportError::Answer(format!("parse answer: {error}")))?;
        self.connection
            .set_remote_description(answer)
            .await
            .map_err(|error| {
                TransportError::Answer(format!("set_remote_description(answer): {error}"))
            })
    }

    /// 添加一条远端 ICE 候选。
    ///
    /// 非 trickle 流程不会调用它（候选已经在 SDP 里）；trickle 时把
    /// [`TransportEvent::LocalCandidate`] 的字段原样转过来即可。
    pub async fn add_remote_candidate(
        &self,
        candidate: &LocalCandidate,
    ) -> Result<(), TransportError> {
        self.add_remote_candidate_str(
            &candidate.candidate,
            candidate.sdp_mid.as_deref(),
            candidate.sdp_mline_index,
        )
        .await
    }

    /// 按 RFC 8839 的 candidate 字符串添加一条远端 ICE 候选。
    ///
    /// 同时给出 `sdp_mid` / `sdp_mline_index` 是为了与信令载荷对齐；这两项缺省时由
    /// ICE agent 自行匹配。候选串非法时返回 [`TransportError::Ice`]，不会 panic。
    pub async fn add_remote_candidate_str(
        &self,
        candidate: &str,
        mid: Option<&str>,
        mline_index: Option<u16>,
    ) -> Result<(), TransportError> {
        self.connection
            .add_ice_candidate(RTCIceCandidateInit {
                candidate: candidate.to_owned(),
                sdp_mid: mid.map(str::to_owned),
                sdp_mline_index: mline_index,
                ..Default::default()
            })
            .await
            .map_err(|error| TransportError::Ice(format!("add_ice_candidate: {error}")))
    }

    /// 发起一次 ICE restart，返回新的 offer SDP（不等 gathering）。
    ///
    /// 返回的 SDP 带新的 `a=ice-ufrag` / `a=ice-pwd`；调用方把它当普通 offer 经信令
    /// 发给对端，之后新候选继续沿 [`TransportEvent::LocalCandidate`] 事件流补发。
    pub async fn ice_restart(&self) -> Result<String, TransportError> {
        self.connection
            .restart_ice()
            .await
            .map_err(|error| TransportError::Ice(format!("restart_ice: {error}")))?;

        let offer = self.connection.create_offer(None).await.map_err(|error| {
            TransportError::Offer(format!("create_offer after ICE restart: {error}"))
        })?;
        self.connection
            .set_local_description(offer)
            .await
            .map_err(|error| {
                TransportError::Offer(format!("set_local_description after ICE restart: {error}"))
            })?;

        let description = self.connection.local_description().await.ok_or_else(|| {
            TransportError::Offer("no local description after ICE restart".to_owned())
        })?;
        tracing::debug!(bytes = description.sdp.len(), "ICE restart offer ready");
        Ok(description.sdp)
    }

    /// 订阅传输事件。返回的 receiver 只收到订阅之后产生的事件。
    pub fn events(&self) -> broadcast::Receiver<TransportEvent> {
        self.events.subscribe()
    }

    /// 取走远端视频轨；`on_track` 触发后返回 `Some`，且只返回一次。
    ///
    /// `on_track` 在第一个 RTP 包到达时才触发，所以调用方不能阻塞等它。
    pub fn take_remote_track(&self) -> Option<Arc<dyn TrackRemote>> {
        self.handler.lock_remote_track().take()
    }

    /// 取走远端视频轨并启动接收任务。
    ///
    /// `on_track` 在第一个 RTP 包到达时才触发，所以先等
    /// [`TransportEvent::RemoteTrackOpened`]，或者轮询本方法直到返回 `Some`。
    pub fn start_video_receiver(&self) -> Option<VideoReceiver> {
        let track = self.take_remote_track()?;
        Some(VideoReceiver::start(track))
    }

    /// `ctrl` 通道打开后的发送句柄；M3 里由 controller 用它下发输入事件。
    ///
    /// 通道还没打开（[`TransportEvent::CtrlOpened`] 之前）时返回 `None`。同一条
    /// 通道本来就是双向的，所以 agent 侧打开后也能拿到发送句柄，只是 M3 不用。
    pub fn ctrl(&self) -> Option<CtrlSender> {
        self.handler.ctrl.sender()
    }

    /// 取走 `ctrl` 通道的接收端；只成功一次，之后都返回 `None`。
    ///
    /// 与 [`Self::ctrl`] 一样，要在 [`TransportEvent::CtrlOpened`] 之后调用。
    pub fn take_ctrl_receiver(&self) -> Option<CtrlReceiver> {
        self.handler.ctrl.take_receiver()
    }

    /// `clip` 通道打开后的发送句柄。
    ///
    /// 剪贴板是双向同步：controller 用它下发本机剪贴板，agent 侧拿到句柄后同样可以
    /// 回发。通道还没打开（[`TransportEvent::ClipOpened`] 之前）时返回 `None`。
    pub fn clip(&self) -> Option<ClipSender> {
        self.handler.clip.sender()
    }

    /// 取走 `clip` 通道的接收端；只成功一次，之后都返回 `None`。
    ///
    /// 与 [`Self::clip`] 一样，要在 [`TransportEvent::ClipOpened`] 之后调用。
    pub fn take_clip_receiver(&self) -> Option<ClipReceiver> {
        self.handler.clip.take_receiver()
    }

    /// 读一次会话统计。
    ///
    /// 同时读发送侧（outbound-rtp / remote-inbound-rtp）与接收侧（inbound-rtp /
    /// remote-outbound-rtp）：controller 只有接收侧、agent 只有发送侧，缺的一侧是 0。
    /// 只是一次快照，不会等 RTCP 周期；内部有 1s 超时兜底（T6 以 1 Hz 采样）。
    /// 缺少的测量值以 `None` 表示，见 [`TransportStats`]。
    pub async fn stats(&self) -> Result<TransportStats, TransportError> {
        stats::read(self.connection.as_ref()).await
    }

    /// 对端 DTLS 证书的 SHA-256 指纹；DTLS 握手完成前是 `None`。
    ///
    /// 指纹来自 stats 报告（`transport.remote_certificate_id` → `certificate`），
    /// 与 SDP 里的 `a=fingerprint` 是同一个证书。会话层用它在建连后核对受控端签名过的
    /// 指纹。
    pub async fn remote_fingerprint(&self) -> Result<Option<String>, TransportError> {
        stats::remote_fingerprint(self.connection.as_ref()).await
    }

    /// 关闭连接；`webrtc` 的 `close` 幂等，重复调用返回 `Ok`。
    pub async fn close(&self) -> Result<(), TransportError> {
        self.connection.close().await.map_err(|error| {
            tracing::warn!(%error, "closing peer connection failed");
            TransportError::Closed(format!("close: {error}"))
        })
    }

    /// 构建一条已注册 handler、但还没有轨道/transceiver 的连接。
    async fn build(config: PeerConfig, role: ctrl::Role) -> Result<Arc<Self>, TransportError> {
        let PeerConfig {
            udp_addrs,
            ice_servers,
            ice_transport_policy,
        } = config;

        let runtime = default_runtime().ok_or_else(|| {
            TransportError::Build(
                "webrtc was built without an async runtime feature (need runtime-tokio)".to_owned(),
            )
        })?;
        let (media_engine, interceptor_registry) = media_stack()?;

        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let handler = Arc::new(EventHandler {
            events: events.clone(),
            ice_gathering_complete: Notify::new(),
            remote_track: Mutex::new(None),
            ctrl: Arc::new(CtrlHandles::new()),
            clip: Arc::new(ClipHandles::new()),
            role,
        });

        let connection: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_configuration(rtc_configuration(&ice_servers, ice_transport_policy))
                .with_media_engine(media_engine)
                .with_interceptor_registry(interceptor_registry)
                .with_handler(handler.clone())
                .with_runtime(runtime)
                // 让 DataChannel 的 `send` 在积压超过上限时阻塞，慢 socket 才会
                // 反向压住 ctrl 的发送队列（见 `ctrl::SEND_BUFFER_LIMIT`）。
                .with_data_channel_send_buffer_limit(ctrl::SEND_BUFFER_LIMIT)
                .with_udp_addrs(udp_addrs)
                .build()
                .await
                .map_err(|error| {
                    TransportError::Build(format!("build peer connection: {error}"))
                })?,
        );
        tracing::debug!("peer connection built");

        Ok(Arc::new(Self {
            connection,
            events,
            handler,
        }))
    }

    /// 等 `RTCIceGatheringState::Complete`，超时返回 [`TransportError::Timeout`]。
    ///
    /// `Notify::notify_one` 在没有 waiter 时会存一个 permit，所以先完成、后等待也不会丢。
    async fn wait_for_ice_gathering(&self) -> Result<(), TransportError> {
        let complete = self.handler.ice_gathering_complete.notified();
        match tokio::time::timeout(ICE_GATHERING_TIMEOUT, complete).await {
            Ok(()) => Ok(()),
            Err(_) => Err(TransportError::Timeout("ICE gathering")),
        }
    }
}

#[async_trait::async_trait]
impl Transport for WebrtcTransport {
    async fn create_offer(&self) -> Result<String, TransportError> {
        // 方法调用语法优先命中 inherent 方法，不会递归回 trait 实现。
        self.create_offer().await
    }

    async fn create_offer_trickle(&self) -> Result<String, TransportError> {
        self.create_offer_trickle().await
    }

    async fn accept_offer(&self, sdp: &str) -> Result<String, TransportError> {
        self.accept_offer(sdp).await
    }

    async fn accept_offer_trickle(&self, sdp: &str) -> Result<String, TransportError> {
        self.accept_offer_trickle(sdp).await
    }

    async fn accept_answer(&self, sdp: &str) -> Result<(), TransportError> {
        self.accept_answer(sdp).await
    }

    async fn add_remote_candidate(&self, candidate: &LocalCandidate) -> Result<(), TransportError> {
        self.add_remote_candidate(candidate).await
    }

    async fn add_remote_candidate_str(
        &self,
        candidate: &str,
        mid: Option<&str>,
        mline_index: Option<u16>,
    ) -> Result<(), TransportError> {
        self.add_remote_candidate_str(candidate, mid, mline_index)
            .await
    }

    async fn ice_restart(&self) -> Result<String, TransportError> {
        self.ice_restart().await
    }

    async fn remote_fingerprint(&self) -> Result<Option<String>, TransportError> {
        self.remote_fingerprint().await
    }

    fn events(&self) -> broadcast::Receiver<TransportEvent> {
        self.events.subscribe()
    }

    async fn close(&self) -> Result<(), TransportError> {
        self.close().await
    }
}

/// 把 `PeerConnection` 回调收集成 [`TransportEvent`] 与内部信号。
struct EventHandler {
    events: broadcast::Sender<TransportEvent>,
    ice_gathering_complete: Notify,
    remote_track: Mutex<Option<Arc<dyn TrackRemote>>>,
    ctrl: Arc<CtrlHandles>,
    clip: Arc<ClipHandles>,
    /// Which side of the connection this endpoint is; decides whether a remote data channel
    /// with a local label (`ctrl`/`clip`) is an extra channel.
    role: ctrl::Role,
}

impl EventHandler {
    /// 广播一条事件；没有订阅者时直接丢弃，handler 不能阻塞或失败。
    fn emit(&self, event: TransportEvent) {
        let _ = self.events.send(event);
    }

    /// 取锁并在锁中毒时恢复内部值：这里没有会 panic 的临界区，中毒也不该丢轨道。
    fn lock_remote_track(&self) -> MutexGuard<'_, Option<Arc<dyn TrackRemote>>> {
        self.remote_track
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for EventHandler {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        // 用 `to_json()` 而不是 `Display`：后者的 "udp host 1.2.3.4:5" 不能回灌给
        // `add_ice_candidate`，前者给出 RFC 8839 的 `candidate:` 形式与 mid/index。
        match event.candidate.to_json() {
            Ok(candidate) => {
                tracing::debug!(candidate = %candidate.candidate, "local ICE candidate gathered");
                self.emit(TransportEvent::LocalCandidate(LocalCandidate {
                    candidate: candidate.candidate,
                    sdp_mid: candidate.sdp_mid,
                    sdp_mline_index: candidate.sdp_mline_index,
                }));
            }
            Err(error) => {
                tracing::warn!(%error, "could not serialize a gathered ICE candidate");
            }
        }
    }

    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        tracing::debug!(?state, "ICE gathering state changed");
        if state == RTCIceGatheringState::Complete {
            self.ice_gathering_complete.notify_one();
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        tracing::debug!(?state, "peer connection state changed");
        match state {
            RTCPeerConnectionState::Connected => self.emit(TransportEvent::Connected),
            RTCPeerConnectionState::Disconnected => self.emit(TransportEvent::Disconnected),
            RTCPeerConnectionState::Failed => {
                self.emit(TransportEvent::Failed(state.to_string()));
            }
            _ => {}
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        tracing::debug!("remote video track opened");
        *self.lock_remote_track() = Some(track);
        self.emit(TransportEvent::RemoteTrackOpened);
    }

    async fn on_data_channel(&self, data_channel: Arc<dyn DataChannel>) {
        // 这个回调跑在连接的 driver 任务里：读 label 与分发都交给后台任务，
        // 回调本身只登记一条任务，不阻塞 driver。label 决定收下的是哪条通道；
        // 同名通道是「合法的那一条」还是「对端多开的」由各自模块按角色判断。
        let role = self.role;
        let ctrl = Arc::downgrade(&self.ctrl);
        let clip = Arc::downgrade(&self.clip);
        let events = self.events.clone();
        tokio::spawn(async move {
            match data_channel.label().await {
                Ok(label) if label == CTRL_LABEL => {
                    ctrl::accept(data_channel, role, ctrl, events).await;
                }
                Ok(label) if label == CLIP_LABEL => {
                    clip::accept(data_channel, role, clip, events).await;
                }
                Ok(label) => {
                    tracing::debug!(%label, "ignoring a remote data channel with an unknown label");
                }
                Err(error) => {
                    tracing::debug!(%error, "could not read a remote data channel label");
                }
            }
        });
    }
}

/// 每个端点独立的 media stack：H.264（PT 102、90 kHz、packetization-mode=1）+ 默认拦截器。
fn media_stack() -> Result<(MediaEngine, Registry), TransportError> {
    let mut media_engine = MediaEngine::default();
    media_engine
        .register_codec(h264_codec_parameters(), RtpCodecKind::Video)
        .map_err(|error| TransportError::Build(format!("register H.264 codec: {error}")))?;
    let registry = register_default_interceptors(Registry::new(), &mut media_engine)
        .map_err(|error| TransportError::Build(format!("register interceptors: {error}")))?;
    Ok((media_engine, registry))
}

/// H.264 编解码参数，取值来自 [`crate::config`]。
fn h264_codec_parameters() -> RTCRtpCodecParameters {
    RTCRtpCodecParameters {
        rtp_codec: RTCRtpCodec {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: H264_CLOCK_RATE,
            channels: 0,
            sdp_fmtp_line: H264_SDP_FMTP.to_owned(),
            rtcp_feedback: Vec::new(),
        },
        payload_type: H264_PAYLOAD_TYPE,
    }
}

/// 受控端的本地 H.264 track，固定 SSRC。
fn local_video_track() -> Result<Arc<TrackLocalStaticSample>, TransportError> {
    let codec = h264_codec_parameters();
    let media_track = MediaStreamTrack::new(
        "reachly-stream".to_owned(),
        "reachly-video-track".to_owned(),
        "reachly-video".to_owned(),
        RtpCodecKind::Video,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(VIDEO_SSRC),
                ..Default::default()
            },
            codec: codec.rtp_codec.clone(),
            ..Default::default()
        }],
    );
    let track = TrackLocalStaticSample::new(Instant::now(), media_track)
        .map_err(|error| TransportError::Build(format!("create local video track: {error}")))?;
    Ok(Arc::new(track))
}

/// 把 [`PeerConfig::ice_servers`] 与候选策略映射成 webrtc 的配置。
pub(crate) fn rtc_configuration(
    ice_servers: &[IceServerConfig],
    ice_transport_policy: IceTransportPolicy,
) -> RTCConfiguration {
    let policy = match ice_transport_policy {
        IceTransportPolicy::All => RTCIceTransportPolicy::All,
        IceTransportPolicy::Relay => RTCIceTransportPolicy::Relay,
    };
    RTCConfigurationBuilder::new()
        .with_ice_servers(rtc_ice_servers(ice_servers))
        .with_ice_transport_policy(policy)
        .build()
}

/// 把 [`IceServerConfig`] 逐项映射成 webrtc 的 `RTCIceServer`。
///
/// 单独拆出来是因为 `RTCConfiguration::ice_servers` 是 `rtc` 的 crate-private 字段，
/// 映射结果只能在这一层断言。
pub(crate) fn rtc_ice_servers(ice_servers: &[IceServerConfig]) -> Vec<RTCIceServer> {
    ice_servers
        .iter()
        .map(|server| RTCIceServer {
            urls: server.urls.clone(),
            // webrtc 用空串表示「没有凭据」；`Option` 只是让上层能区分 STUN 与 TURN。
            username: server.username.clone().unwrap_or_default(),
            credential: server.credential.clone().unwrap_or_default(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    //! Loopback regression for the DataChannel role rule (finding 1), for both `ctrl` and `clip`.
    //!
    //! The agent (offerer) created both channels itself, so a channel with one of those labels
    //! arriving through `on_data_channel` on that side is an extra channel from the peer. It must
    //! be rejected without replacing the legitimate receiver or emitting a second `*Opened`.

    use std::sync::Arc;
    use std::time::Duration;

    use bytes::{Bytes, BytesMut};
    use webrtc::data_channel::{DataChannel, DataChannelEvent};

    use super::{CLIP_LABEL, CTRL_LABEL, WebrtcTransport};
    use crate::{PeerConfig, TransportEvent};

    const STEP_TIMEOUT: Duration = Duration::from_secs(10);

    fn loopback_config() -> PeerConfig {
        PeerConfig {
            udp_addrs: vec!["127.0.0.1:0".to_owned()],
            ..PeerConfig::default()
        }
    }

    async fn wait_event(
        side: &str,
        events: &mut tokio::sync::broadcast::Receiver<TransportEvent>,
        wanted: fn(&TransportEvent) -> bool,
    ) -> TransportEvent {
        let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
        loop {
            let event = tokio::time::timeout_at(deadline, events.recv())
                .await
                .unwrap_or_else(|_| panic!("{side}: no transport event before the deadline"))
                .unwrap_or_else(|error| panic!("{side}: event channel closed: {error}"));
            if wanted(&event) {
                return event;
            }
        }
    }

    async fn wait_open(channel: &Arc<dyn DataChannel>) {
        let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
        loop {
            match tokio::time::timeout_at(deadline, channel.poll()).await {
                Ok(Some(DataChannelEvent::OnOpen)) => return,
                Ok(Some(_)) => {}
                Ok(None) => panic!("the extra data channel closed before it opened"),
                Err(_) => panic!("the extra data channel did not open before the deadline"),
            }
        }
    }

    #[test]
    fn ice_server_credentials_are_mapped_to_rtc_ice_servers() {
        let servers = super::rtc_ice_servers(&[crate::IceServerConfig {
            urls: vec!["turn:turn.example.test:3478".to_owned()],
            username: Some("user".to_owned()),
            credential: Some("secret".to_owned()),
        }]);

        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].urls, ["turn:turn.example.test:3478"]);
        assert_eq!(servers[0].username, "user");
        assert_eq!(servers[0].credential, "secret");
    }

    #[test]
    fn ice_server_without_credentials_maps_to_empty_rtc_credentials() {
        let servers =
            super::rtc_ice_servers(&[crate::IceServerConfig::from("stun:stun.example.test:3478")]);

        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].urls, ["stun:stun.example.test:3478"]);
        assert!(servers[0].username.is_empty());
        assert!(servers[0].credential.is_empty());
    }

    /// 取 SDP 里第一条 `a=fingerprint:sha-256` 的值。
    fn sdp_fingerprint(sdp: &str) -> String {
        sdp.lines()
            .find_map(|line| line.trim().strip_prefix("a=fingerprint:sha-256 "))
            .expect("the SDP carries an a=fingerprint:sha-256 line")
            .trim()
            .to_owned()
    }

    /// 在 SDP 末尾追加会话层会附带的签名属性（这里用占位值）。
    ///
    /// 生产路径把真实签名与公钥以同样形状追加进 offer；webrtc 必须忽略这些不认识的
    /// 属性而不是拒绝整份 SDP。
    fn with_signed_attributes(sdp: &str) -> String {
        let mut out = sdp.to_owned();
        if !out.ends_with("\r\n") {
            out.push_str("\r\n");
        }
        out.push_str("a=x-reachly-sig:AAAA\r\na=x-reachly-pubkey:AAAA\r\n");
        out
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn remote_fingerprint_is_the_peers_dtls_certificate() {
        let (offerer, _video) = WebrtcTransport::offerer(loopback_config())
            .await
            .expect("build the offerer");
        let answerer = WebrtcTransport::answerer(loopback_config())
            .await
            .expect("build the answerer");
        let mut offerer_events = offerer.events();
        let mut answerer_events = answerer.events();

        // Before the DTLS handshake neither side has seen a peer certificate.
        assert_eq!(
            offerer
                .remote_fingerprint()
                .await
                .expect("read the offerer fingerprint before connecting"),
            None,
            "there is no remote certificate before the handshake"
        );

        let offer = offerer.create_offer().await.expect("create the offer");
        // The signed offer carries extra attributes after the last m-section; webrtc must
        // still parse it (and keep the same fingerprint).
        let offer = with_signed_attributes(&offer);
        let answer = answerer
            .accept_offer(&offer)
            .await
            .expect("accept the signed offer");
        offerer
            .accept_answer(&answer)
            .await
            .expect("accept the answer");

        tokio::join!(
            wait_event("offerer", &mut offerer_events, |event| matches!(
                event,
                TransportEvent::Connected
            )),
            wait_event("answerer", &mut answerer_events, |event| matches!(
                event,
                TransportEvent::Connected
            )),
        );

        let offerer_sees = offerer
            .remote_fingerprint()
            .await
            .expect("read the offerer fingerprint")
            .expect("the answerer certificate after the handshake");
        let answerer_sees = answerer
            .remote_fingerprint()
            .await
            .expect("read the answerer fingerprint")
            .expect("the offerer certificate after the handshake");

        // The report's remote fingerprint is the peer's local certificate from its SDP,
        // lower-cased; the SDP value may be upper-cased.
        assert!(
            offerer_sees.eq_ignore_ascii_case(&sdp_fingerprint(&answer)),
            "the offerer must see the answerer's SDP fingerprint: {offerer_sees} vs {answer}"
        );
        assert!(
            answerer_sees.eq_ignore_ascii_case(&sdp_fingerprint(&offer)),
            "the answerer must see the offerer's SDP fingerprint: {answerer_sees} vs {offer}"
        );
        assert_ne!(
            offerer_sees, answerer_sees,
            "each peer has its own certificate, so the two fingerprints differ"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_created_second_ctrl_channel_is_rejected_by_the_agent() {
        let (agent, _video) = WebrtcTransport::offerer(loopback_config())
            .await
            .expect("build the agent");
        let controller = WebrtcTransport::answerer(loopback_config())
            .await
            .expect("build the controller");
        let mut agent_events = agent.events();
        let mut controller_events = controller.events();

        let offer = agent.create_offer().await.expect("create the offer");
        let answer = controller
            .accept_offer(&offer)
            .await
            .expect("accept the offer");
        agent
            .accept_answer(&answer)
            .await
            .expect("accept the answer");

        tokio::join!(
            wait_event("agent", &mut agent_events, |event| matches!(
                event,
                TransportEvent::CtrlOpened
            )),
            wait_event("controller", &mut controller_events, |event| matches!(
                event,
                TransportEvent::CtrlOpened
            )),
        );

        let sender = controller.ctrl().expect("the legitimate ctrl sender");
        let mut receiver = agent
            .take_ctrl_receiver()
            .expect("the legitimate ctrl receiver");
        assert!(
            agent.take_ctrl_receiver().is_none(),
            "the receiver is handed out exactly once"
        );

        // The peer opens a second `ctrl` channel *after* the legitimate one is in use.
        let duplicate = controller
            .connection
            .create_data_channel(CTRL_LABEL, None)
            .await
            .expect("create the duplicate ctrl channel");
        wait_open(&duplicate).await;

        // A record on the duplicate must not reach the agent's receiver: the duplicate was
        // never installed. The send may fail because the agent already closed it.
        let _ = duplicate.send(BytesMut::from(&[0xFF_u8][..])).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(300), receiver.recv())
                .await
                .is_err(),
            "the peer-created ctrl channel must not replace the receiver"
        );

        // The legitimate channel is still the one wired to the receiver.
        sender
            .send(Bytes::from_static(&[7]))
            .await
            .expect("send on the legitimate ctrl channel");
        let record = tokio::time::timeout(STEP_TIMEOUT, receiver.recv())
            .await
            .expect("the legitimate record did not arrive before the deadline")
            .expect("the ctrl channel closed before the legitimate record");
        assert_eq!(&record[..], &[7], "the legitimate receiver still works");

        // No second `CtrlOpened` may be emitted for the rejected channel.
        loop {
            match tokio::time::timeout(Duration::from_millis(300), agent_events.recv()).await {
                Ok(Ok(TransportEvent::CtrlOpened)) => {
                    panic!("the rejected ctrl channel emitted a second CtrlOpened")
                }
                Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) | Err(_) => break,
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_created_second_clip_channel_is_rejected_by_the_agent() {
        let (agent, _video) = WebrtcTransport::offerer(loopback_config())
            .await
            .expect("build the agent");
        let controller = WebrtcTransport::answerer(loopback_config())
            .await
            .expect("build the controller");
        let mut agent_events = agent.events();
        let mut controller_events = controller.events();

        let offer = agent.create_offer().await.expect("create the offer");
        let answer = controller
            .accept_offer(&offer)
            .await
            .expect("accept the offer");
        agent
            .accept_answer(&answer)
            .await
            .expect("accept the answer");

        tokio::join!(
            wait_event("agent", &mut agent_events, |event| matches!(
                event,
                TransportEvent::ClipOpened
            )),
            wait_event("controller", &mut controller_events, |event| matches!(
                event,
                TransportEvent::ClipOpened
            )),
        );

        let sender = controller.clip().expect("the legitimate clip sender");
        let mut receiver = agent
            .take_clip_receiver()
            .expect("the legitimate clip receiver");
        assert!(
            agent.take_clip_receiver().is_none(),
            "the receiver is handed out exactly once"
        );

        // The peer opens a second `clip` channel *after* the legitimate one is in use.
        let duplicate = controller
            .connection
            .create_data_channel(CLIP_LABEL, None)
            .await
            .expect("create the duplicate clip channel");
        wait_open(&duplicate).await;

        // A message on the duplicate must not reach the agent's receiver: the duplicate was
        // never installed. The send may fail because the agent already closed it.
        let _ = duplicate.send(BytesMut::from(&b"duplicate"[..])).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(300), receiver.recv())
                .await
                .is_err(),
            "the peer-created clip channel must not replace the receiver"
        );

        // The legitimate channel is still the one wired to the receiver.
        sender
            .send(Bytes::from_static(b"legitimate clip text"))
            .await
            .expect("send on the legitimate clip channel");
        let message = tokio::time::timeout(STEP_TIMEOUT, receiver.recv())
            .await
            .expect("the legitimate clip message did not arrive before the deadline")
            .expect("the clip channel closed before the legitimate message");
        assert_eq!(
            &message[..],
            b"legitimate clip text",
            "the legitimate receiver still works"
        );

        // No second `ClipOpened` may be emitted for the rejected channel.
        loop {
            match tokio::time::timeout(Duration::from_millis(300), agent_events.recv()).await {
                Ok(Ok(TransportEvent::ClipOpened)) => {
                    panic!("the rejected clip channel emitted a second ClipOpened")
                }
                Ok(Ok(_)) | Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) | Err(_) => break,
            }
        }
    }
}
