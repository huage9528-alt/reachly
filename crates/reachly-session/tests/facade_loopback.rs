//! 门面层 loopback：真实信令服务器（127.0.0.1:0）+ fake 媒体传输，驱动
//! [`AgentSession`] 与 [`ControllerSession`] 一对门面走完鉴权与 SDP 交换。
//!
//! 这里刻意不用真实 WebRTC：状态机的正确性已经由 `agent_flow` / `controller_flow`
//! 覆盖，本测试要证明的是「动作到信令/传输调用的映射」「超时与错误类型」「SDP 确实
//! 双向到达对端」这些门面职责。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use reachly_protocol::identity::{DeviceIdentity, auth_proof};
use reachly_protocol::messages::{
    AuthResponse, ConnectRequest, Envelope, IceCandidate, SdpType, SessionDescription,
    envelope::Body,
};
use reachly_protocol::sdp_ext::{fingerprint_of_sdp, parse_attributes};
use reachly_session::{
    AgentSession, ClipEndpoints, ClipReceiver, ClipRecv, ClipSend, ClipSender, ControllerSession,
    CtrlEndpoints, CtrlReceiver, CtrlRecv, CtrlSend, CtrlSender, IceConfig, IceRestartPolicy,
    IceRestartState, MediaBackend, MediaHandle, SessionConfig, SessionError, StatsSource,
};
use reachly_signaling::SignalingClient;
use reachly_signaling_server::config::TurnConfig;
use reachly_signaling_server::hub::Hub;
use reachly_signaling_server::router;
use reachly_signaling_server::ws::AppState;
use reachly_transport::{
    LocalCandidate, Transport, TransportError, TransportEvent, TransportStats, VideoReceiver,
};
use tokio::net::TcpListener;
use tokio::sync::{Notify, broadcast, mpsc};

const PASSWORD: &str = "pass1234";

/// Fake agent offer 里的 DTLS 证书指纹（SHA-256，32 字节）。
///
/// 受控端门面会把它签进 offer；控端门面的 fake 传输报告同一个值作为远端证书指纹，
/// 因此门面测试能走完「签名 → 验签 → 建连后指纹比对」的整条路径。
const AGENT_FINGERPRINT: &str = "AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89";

/// Fake 受控端 offer：带一条真实的 `a=fingerprint:sha-256` 行。
fn fake_offer() -> String {
    format!(
        "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=fingerprint:sha-256 {AGENT_FINGERPRINT}\r\n"
    )
}

async fn spawn_server() -> String {
    spawn_server_with(Hub::new()).await
}

async fn spawn_server_with(hub: Hub) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(listener, router(AppState::new(hub)))
            .await
            .expect("server runs");
    });
    format!("ws://{addr}/ws")
}

fn test_config() -> SessionConfig {
    SessionConfig {
        handshake_timeout: Duration::from_secs(5),
        connect_timeout: Duration::from_secs(5),
        ..SessionConfig::default()
    }
}

/// fake 统计的固定快照：每个计数都非零、两个测量都有值、中继状态已知，任何「透传时丢字段或
/// 归零」的实现错误都会被 `assert_eq!` 抓到。
const CANNED_STATS: TransportStats = TransportStats {
    rtt_ms: Some(42.5),
    fraction_lost: Some(0.125),
    packets_sent: 1_234,
    bytes_sent: 567_890,
    packets_received: 2_345,
    bytes_received: 678_901,
    relay: Some(true),
};

/// 一条已交给 fake 传输的远端候选。
#[derive(Clone, Debug)]
struct AppliedCandidate {
    side: Side,
    candidate: String,
    mid: Option<String>,
    index: Option<u16>,
    /// 应用时远端 SDP 是否已经设置；`false` 说明门面在缓冲之前就交给了传输。
    after_remote_description: bool,
}

/// fake 传输的调用计数、收到的 SDP、两端共享的字节链路与统计快照。
struct Calls {
    offers_created: AtomicUsize,
    offers_accepted: AtomicUsize,
    answers_accepted: AtomicUsize,
    /// 门面一共读过几次统计。
    stats_reads: AtomicUsize,
    /// ICE restart 调用次数。
    ice_restarts: AtomicUsize,
    /// 传输 `close` 调用次数（ICE restart 策略放弃时会关闭一次）。
    closes: AtomicUsize,
    received_offer: Mutex<Option<String>>,
    received_answer: Mutex<Option<String>>,
    /// 两侧建传输时收到的 ICE 配置；按调用顺序记录。
    offerer_ice: Mutex<Vec<IceConfig>>,
    answerer_ice: Mutex<Vec<IceConfig>>,
    /// 两端的 fake 传输交给门面的远端候选。
    remote_candidates: Mutex<Vec<AppliedCandidate>>,
    /// 有人应用了远端候选时通知测试，避免轮询。
    candidate_applied: Notify,
    /// 两侧 fake 传输的事件发送端；测试用它模拟「本端收集到候选」。
    agent_events: Mutex<Option<broadcast::Sender<TransportEvent>>>,
    controller_events: Mutex<Option<broadcast::Sender<TransportEvent>>>,
    /// controller 的发送端与 agent 的接收端共享的同一条有界 ctrl 队列。
    ctrl: FakeBytesBus,
    /// 反方向：agent 的发送端与 controller 的接收端共享的 ctrl 队列。
    ctrl_reverse: FakeBytesBus,
    /// 同上，clip 通道。
    clip: FakeBytesBus,
    /// 反方向：agent → controller 的 clip 队列。
    clip_reverse: FakeBytesBus,
    /// fake 统计每次返回的快照；门面必须原样交给调用方。
    stats: TransportStats,
    /// 媒体后端刻意保留的传输（模拟 `WebrtcMedia` 把 answerer 存在字段里）。
    ///
    /// 只要这里的 `Arc` 还在，ICE 管道订阅的事件流就不会关闭；这正是线上「会话结束后
    /// 管道不退出、信令接收端永远收不回」的复现条件。
    retained_transports: Mutex<Vec<Arc<dyn Transport>>>,
}

impl Default for Calls {
    fn default() -> Self {
        Self {
            offers_created: AtomicUsize::new(0),
            offers_accepted: AtomicUsize::new(0),
            answers_accepted: AtomicUsize::new(0),
            stats_reads: AtomicUsize::new(0),
            ice_restarts: AtomicUsize::new(0),
            closes: AtomicUsize::new(0),
            received_offer: Mutex::new(None),
            received_answer: Mutex::new(None),
            offerer_ice: Mutex::new(Vec::new()),
            answerer_ice: Mutex::new(Vec::new()),
            remote_candidates: Mutex::new(Vec::new()),
            candidate_applied: Notify::new(),
            agent_events: Mutex::new(None),
            controller_events: Mutex::new(None),
            ctrl: FakeBytesBus::new(),
            ctrl_reverse: FakeBytesBus::new(),
            clip: FakeBytesBus::new(),
            clip_reverse: FakeBytesBus::new(),
            stats: CANNED_STATS,
            retained_transports: Mutex::new(Vec::new()),
        }
    }
}

impl Calls {
    fn count(counter: &AtomicUsize) -> usize {
        counter.load(Ordering::Relaxed)
    }

    /// 记录一条已应用的远端候选并唤醒等待的测试。
    fn record_candidate(&self, applied: AppliedCandidate) {
        self.remote_candidates
            .lock()
            .expect("candidate record is not poisoned")
            .push(applied);
        self.candidate_applied.notify_one();
    }

    fn applied_candidates(&self) -> Vec<AppliedCandidate> {
        self.remote_candidates
            .lock()
            .expect("candidate record is not poisoned")
            .clone()
    }

    /// 模拟某一端从传输事件流里报出一条候选。
    fn emit(&self, side: Side, event: TransportEvent) -> bool {
        let slot = match side {
            Side::Agent => &self.agent_events,
            Side::Controller => &self.controller_events,
        };
        slot.lock()
            .expect("event sender slot is not poisoned")
            .as_ref()
            .is_some_and(|sender| sender.send(event).is_ok())
    }

    fn last_offerer_ice(&self) -> IceConfig {
        self.offerer_ice
            .lock()
            .expect("offerer ice record is not poisoned")
            .last()
            .cloned()
            .expect("the agent created an offerer transport")
    }

    /// 媒体后端保留一条传输，让它在会话句柄析构后仍然活着。
    fn retain_transport(&self, transport: Arc<dyn Transport>) {
        self.retained_transports
            .lock()
            .expect("the retained transport list is not poisoned")
            .push(transport);
    }

    /// 被保留的传输数量；测试用它确认「retention 已生效」而不是误测了旧行为。
    fn retained_len(&self) -> usize {
        self.retained_transports
            .lock()
            .expect("the retained transport list is not poisoned")
            .len()
    }

    fn last_answerer_ice(&self) -> IceConfig {
        self.answerer_ice
            .lock()
            .expect("answerer ice record is not poisoned")
            .last()
            .cloned()
            .expect("the controller created an answerer transport")
    }
}

/// fake 字节链路：有界队列，controller 发送的消息按序交给 agent。
struct FakeBytesBus {
    tx: mpsc::Sender<Bytes>,
    /// agent 侧的接收端；只交付一次。
    rx: Mutex<Option<mpsc::Receiver<Bytes>>>,
}

impl FakeBytesBus {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel(8);
        Self {
            tx,
            rx: Mutex::new(Some(rx)),
        }
    }
}

/// 一条 fake 传输属于哪一侧：发送端只给 controller，接收端只给 agent。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Agent,
    Controller,
}

/// 一条 fake 传输的 ctrl 端点；`open` 之前两个句柄都拿不到。
struct FakeCtrlEndpoints {
    calls: Arc<Calls>,
    side: Side,
    opened: AtomicBool,
}

impl FakeCtrlEndpoints {
    fn open(&self) {
        self.opened.store(true, Ordering::Release);
    }

    fn is_open(&self) -> bool {
        self.opened.load(Ordering::Acquire)
    }
}

impl CtrlEndpoints for FakeCtrlEndpoints {
    fn ctrl_sender(&self) -> Option<CtrlSender> {
        if !self.is_open() {
            return None;
        }
        let tx = match self.side {
            Side::Controller => self.calls.ctrl.tx.clone(),
            Side::Agent => self.calls.ctrl_reverse.tx.clone(),
        };
        Some(CtrlSender::new(Arc::new(FakeBytesSend { tx })))
    }

    fn take_ctrl_receiver(&self) -> Option<CtrlReceiver> {
        if !self.is_open() {
            return None;
        }
        let bus = match self.side {
            Side::Agent => &self.calls.ctrl,
            Side::Controller => &self.calls.ctrl_reverse,
        };
        let receiver = bus
            .rx
            .lock()
            .expect("the ctrl receiver slot is not poisoned")
            .take()?;
        Some(CtrlReceiver::new(Box::new(FakeBytesRecv { receiver })))
    }
}

/// 一条 fake 传输的 clip 端点；与 ctrl 同构，但走自己的队列与打开状态。
struct FakeClipEndpoints {
    calls: Arc<Calls>,
    side: Side,
    opened: AtomicBool,
}

impl FakeClipEndpoints {
    fn open(&self) {
        self.opened.store(true, Ordering::Release);
    }

    fn is_open(&self) -> bool {
        self.opened.load(Ordering::Acquire)
    }
}

impl ClipEndpoints for FakeClipEndpoints {
    fn clip_sender(&self) -> Option<ClipSender> {
        if !self.is_open() {
            return None;
        }
        let tx = match self.side {
            Side::Controller => self.calls.clip.tx.clone(),
            Side::Agent => self.calls.clip_reverse.tx.clone(),
        };
        Some(ClipSender::new(Arc::new(FakeBytesSend { tx })))
    }

    fn take_clip_receiver(&self) -> Option<ClipReceiver> {
        if !self.is_open() {
            return None;
        }
        let bus = match self.side {
            Side::Agent => &self.calls.clip,
            Side::Controller => &self.calls.clip_reverse,
        };
        let receiver = bus
            .rx
            .lock()
            .expect("the clip receiver slot is not poisoned")
            .take()?;
        Some(ClipReceiver::new(Box::new(FakeBytesRecv { receiver })))
    }
}

/// fake 发送端：把消息放进共享队列；ctrl 与 clip 共用同一实现。
struct FakeBytesSend {
    tx: mpsc::Sender<Bytes>,
}

#[async_trait::async_trait]
impl CtrlSend for FakeBytesSend {
    async fn send(&self, bytes: Bytes) -> Result<(), TransportError> {
        self.tx
            .send(bytes)
            .await
            .map_err(|_| TransportError::Closed("the fake ctrl channel is closed".to_owned()))
    }
}

#[async_trait::async_trait]
impl ClipSend for FakeBytesSend {
    async fn send(&self, bytes: Bytes) -> Result<(), TransportError> {
        self.tx
            .send(bytes)
            .await
            .map_err(|_| TransportError::Closed("the fake clip channel is closed".to_owned()))
    }
}

/// fake 接收端：按入队顺序逐条交出消息；ctrl 与 clip 共用同一实现。
struct FakeBytesRecv {
    receiver: mpsc::Receiver<Bytes>,
}

#[async_trait::async_trait]
impl CtrlRecv for FakeBytesRecv {
    async fn recv(&mut self) -> Option<Bytes> {
        self.receiver.recv().await
    }
}

#[async_trait::async_trait]
impl ClipRecv for FakeBytesRecv {
    async fn recv(&mut self) -> Option<Bytes> {
        self.receiver.recv().await
    }
}

/// fake 统计来源：返回 [`CANNED_STATS`]，并记录读取次数。
struct FakeStatsSource {
    calls: Arc<Calls>,
}

#[async_trait::async_trait]
impl StatsSource for FakeStatsSource {
    async fn stats(&self) -> Result<TransportStats, TransportError> {
        self.calls.stats_reads.fetch_add(1, Ordering::Relaxed);
        Ok(self.calls.stats)
    }
}

/// 只记录调用、立即报告 Connected 的传输，不需要 PeerConnection。
struct FakeTransport {
    calls: Arc<Calls>,
    side: Side,
    offer: String,
    answer: String,
    events: broadcast::Sender<TransportEvent>,
    /// When set, the agent-side transport emits this event immediately after `Connected`,
    /// before the session facade returns (the handshake/subscription race under test).
    event_after_connected: Option<TransportEvent>,
    ctrl: Arc<FakeCtrlEndpoints>,
    /// `false` 模拟 ctrl 通道永远不打开。
    ctrl_opens: bool,
    clip: Arc<FakeClipEndpoints>,
    /// `false` 模拟 clip 通道永远不打开。
    clip_opens: bool,
    /// 远端 SDP 是否已经应用；`add_remote_candidate_str` 用它记录调用时机。
    remote_description: AtomicBool,
    /// 建连后 `remote_fingerprint` 报告的值；`None` 模拟读不到证书。
    remote_fingerprint: Option<String>,
}

impl FakeTransport {
    fn new(calls: Arc<Calls>, side: Side, ctrl_opens: bool, clip_opens: bool) -> Arc<Self> {
        Self::build(calls, side, ctrl_opens, clip_opens, None)
    }

    fn disconnecting_after_connected(
        calls: Arc<Calls>,
        side: Side,
        ctrl_opens: bool,
        clip_opens: bool,
    ) -> Arc<Self> {
        Self::build(
            calls,
            side,
            ctrl_opens,
            clip_opens,
            Some(TransportEvent::Disconnected),
        )
    }

    fn build(
        calls: Arc<Calls>,
        side: Side,
        ctrl_opens: bool,
        clip_opens: bool,
        event_after_connected: Option<TransportEvent>,
    ) -> Arc<Self> {
        let ctrl = Arc::new(FakeCtrlEndpoints {
            calls: Arc::clone(&calls),
            side,
            opened: AtomicBool::new(false),
        });
        let clip = Arc::new(FakeClipEndpoints {
            calls: Arc::clone(&calls),
            side,
            opened: AtomicBool::new(false),
        });
        let events = broadcast::channel(8).0;
        let slot = match side {
            Side::Agent => &calls.agent_events,
            Side::Controller => &calls.controller_events,
        };
        *slot.lock().expect("event sender slot is not poisoned") = Some(events.clone());
        Arc::new(Self {
            calls,
            side,
            offer: fake_offer(),
            answer: "v=0 fake-controller-answer".to_string(),
            events,
            event_after_connected,
            ctrl,
            ctrl_opens,
            clip,
            clip_opens,
            remote_description: AtomicBool::new(false),
            remote_fingerprint: Some(AGENT_FINGERPRINT.to_owned()),
        })
    }

    /// 模拟两条通道在握手完成时打开：句柄先就位，再广播各自的 `*Opened`。
    fn open_channels(&self) {
        if self.ctrl_opens {
            self.ctrl.open();
            let _ = self.events.send(TransportEvent::CtrlOpened);
        }
        if self.clip_opens {
            self.clip.open();
            let _ = self.events.send(TransportEvent::ClipOpened);
        }
    }

    fn ctrl_endpoints(&self) -> Arc<dyn CtrlEndpoints> {
        Arc::clone(&self.ctrl) as Arc<dyn CtrlEndpoints>
    }

    fn clip_endpoints(&self) -> Arc<dyn ClipEndpoints> {
        Arc::clone(&self.clip) as Arc<dyn ClipEndpoints>
    }

    fn stats_source(&self) -> Arc<dyn StatsSource> {
        Arc::new(FakeStatsSource {
            calls: Arc::clone(&self.calls),
        })
    }
}

impl FakeTransport {
    /// 模拟真实 webrtc 在 ICE/DTLS 完成后报 Connected，并接着打开两条通道。
    fn report_connected(&self) {
        let _ = self.events.send(TransportEvent::Connected);
        self.open_channels();
        if let Some(event) = &self.event_after_connected {
            let _ = self.events.send(event.clone());
        }
    }
}

#[async_trait::async_trait]
impl Transport for FakeTransport {
    async fn create_offer(&self) -> Result<String, TransportError> {
        self.calls.offers_created.fetch_add(1, Ordering::Relaxed);
        Ok(self.offer.clone())
    }

    async fn create_offer_trickle(&self) -> Result<String, TransportError> {
        self.calls.offers_created.fetch_add(1, Ordering::Relaxed);
        Ok(self.offer.clone())
    }

    async fn accept_offer(&self, sdp: &str) -> Result<String, TransportError> {
        self.accept_offer_trickle(sdp).await
    }

    async fn accept_offer_trickle(&self, sdp: &str) -> Result<String, TransportError> {
        self.calls.offers_accepted.fetch_add(1, Ordering::Relaxed);
        *self
            .calls
            .received_offer
            .lock()
            .expect("offer record is not poisoned") = Some(sdp.to_string());
        self.remote_description.store(true, Ordering::Release);
        self.report_connected();
        Ok(self.answer.clone())
    }

    async fn accept_answer(&self, sdp: &str) -> Result<(), TransportError> {
        self.calls.answers_accepted.fetch_add(1, Ordering::Relaxed);
        *self
            .calls
            .received_answer
            .lock()
            .expect("answer record is not poisoned") = Some(sdp.to_string());
        self.remote_description.store(true, Ordering::Release);
        self.report_connected();
        Ok(())
    }

    async fn add_remote_candidate(&self, candidate: &LocalCandidate) -> Result<(), TransportError> {
        self.add_remote_candidate_str(
            &candidate.candidate,
            candidate.sdp_mid.as_deref(),
            candidate.sdp_mline_index,
        )
        .await
    }

    async fn add_remote_candidate_str(
        &self,
        candidate: &str,
        mid: Option<&str>,
        mline_index: Option<u16>,
    ) -> Result<(), TransportError> {
        self.calls.record_candidate(AppliedCandidate {
            side: self.side,
            candidate: candidate.to_owned(),
            mid: mid.map(str::to_owned),
            index: mline_index,
            after_remote_description: self.remote_description.load(Ordering::Acquire),
        });
        Ok(())
    }

    async fn ice_restart(&self) -> Result<String, TransportError> {
        self.calls.ice_restarts.fetch_add(1, Ordering::Relaxed);
        // 与初始 offer 一样带 DTLS 指纹：会话层会在发送前重新签名（T6 对 restart 同样成立）。
        Ok(fake_offer())
    }

    async fn remote_fingerprint(&self) -> Result<Option<String>, TransportError> {
        Ok(self.remote_fingerprint.clone())
    }

    fn events(&self) -> broadcast::Receiver<TransportEvent> {
        self.events.subscribe()
    }

    async fn close(&self) -> Result<(), TransportError> {
        self.calls.closes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

/// 成对制造 fake 传输的媒体后端。
struct FakeMedia {
    calls: Arc<Calls>,
    /// Agent-side transport emits `Disconnected` right after `Connected`.
    disconnect_agent: bool,
    /// `false` 模拟 ctrl 通道永远不打开。
    ctrl_opens: bool,
    /// `false` 模拟 clip 通道永远不打开。
    clip_opens: bool,
    /// 建出的传输是否由后端保留（模拟 `WebrtcMedia::answerer` 的字段）。
    retain_transports: bool,
}

impl FakeMedia {
    fn new(calls: Arc<Calls>) -> Self {
        Self {
            calls,
            disconnect_agent: false,
            ctrl_opens: true,
            clip_opens: true,
            retain_transports: false,
        }
    }

    fn disconnecting_agent(calls: Arc<Calls>) -> Self {
        Self {
            calls,
            disconnect_agent: true,
            ctrl_opens: true,
            clip_opens: true,
            retain_transports: false,
        }
    }

    fn with_ctrl_never_opening(calls: Arc<Calls>) -> Self {
        Self {
            calls,
            disconnect_agent: false,
            ctrl_opens: false,
            clip_opens: true,
            retain_transports: false,
        }
    }

    fn with_clip_never_opening(calls: Arc<Calls>) -> Self {
        Self {
            calls,
            disconnect_agent: false,
            ctrl_opens: true,
            clip_opens: false,
            retain_transports: false,
        }
    }

    /// 建出的传输一直由后端保留，直到整个 `AgentSession` 析构。
    ///
    /// 模拟线上 `WebrtcMedia::answerer` 持有 answerer 的 `Arc`：会话句柄析构不会关闭
    /// 事件流，因此「靠传输析构退出 ICE 管道」的假设不成立。
    fn retaining(calls: Arc<Calls>) -> Self {
        Self {
            calls,
            disconnect_agent: false,
            ctrl_opens: true,
            clip_opens: true,
            retain_transports: true,
        }
    }
}

#[async_trait::async_trait]
impl MediaBackend for FakeMedia {
    async fn create_offerer(&self, ice: IceConfig) -> Result<MediaHandle, SessionError> {
        self.calls
            .offerer_ice
            .lock()
            .expect("offerer ice record is not poisoned")
            .push(ice);
        let transport = if self.disconnect_agent {
            FakeTransport::disconnecting_after_connected(
                Arc::clone(&self.calls),
                Side::Agent,
                self.ctrl_opens,
                self.clip_opens,
            )
        } else {
            FakeTransport::new(
                Arc::clone(&self.calls),
                Side::Agent,
                self.ctrl_opens,
                self.clip_opens,
            )
        };
        let ctrl = transport.ctrl_endpoints();
        let clip = transport.clip_endpoints();
        let stats = transport.stats_source();
        let transport: Arc<dyn Transport> = transport;
        if self.retain_transports {
            self.calls.retain_transport(Arc::clone(&transport));
        }
        Ok(MediaHandle {
            transport,
            video_sender: None,
            ctrl,
            clip,
            stats,
        })
    }

    async fn create_answerer(&self, ice: IceConfig) -> Result<MediaHandle, SessionError> {
        self.calls
            .answerer_ice
            .lock()
            .expect("answerer ice record is not poisoned")
            .push(ice);
        let transport = FakeTransport::new(
            Arc::clone(&self.calls),
            Side::Controller,
            self.ctrl_opens,
            self.clip_opens,
        );
        let ctrl = transport.ctrl_endpoints();
        let clip = transport.clip_endpoints();
        let stats = transport.stats_source();
        let transport: Arc<dyn Transport> = transport;
        if self.retain_transports {
            self.calls.retain_transport(Arc::clone(&transport));
        }
        Ok(MediaHandle {
            transport,
            video_sender: None,
            ctrl,
            clip,
            stats,
        })
    }

    fn take_video_receiver(&self) -> Option<VideoReceiver> {
        None
    }
}

#[tokio::test]
async fn facade_pair_completes_a_handshake_over_a_real_signaling_server() {
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([21u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("agent registers");

    let mut controller = ControllerSession::connect_with(
        &url,
        &device_id,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("controller connects");

    let (accepted, negotiated) = tokio::join!(agent.accept_one(), controller.negotiate());
    let accepted = accepted
        .expect("agent accept_one succeeds")
        .expect("a session is accepted");
    negotiated.expect("controller negotiates");

    assert_eq!(
        accepted.session_id,
        controller
            .session_id()
            .expect("controller knows its session id"),
        "both sides must agree on the session id"
    );

    // fake 后端没有真实 webrtc 媒体句柄，两个取句柄的接口都必须优雅地返回 None。
    assert!(accepted.video_sender.is_none());
    assert!(controller.video().is_none());

    // 门面确实把动作映射成了传输调用，且 SDP 双向到达了对端。
    assert_eq!(
        Calls::count(&calls.offers_created),
        1,
        "agent creates one offer"
    );
    assert_eq!(
        Calls::count(&calls.offers_accepted),
        1,
        "controller accepts one offer"
    );
    assert_eq!(
        Calls::count(&calls.answers_accepted),
        1,
        "agent accepts one answer"
    );
    let received_offer = calls
        .received_offer
        .lock()
        .expect("offer record is not poisoned")
        .clone()
        .expect("the agent's offer must reach the controller");
    assert!(
        received_offer.ends_with("\r\n"),
        "the signed offer keeps a CRLF-terminated SDP: {received_offer:?}"
    );
    assert_eq!(
        fingerprint_of_sdp(&received_offer).as_deref(),
        Some(AGENT_FINGERPRINT),
        "the controller must receive the agent's DTLS fingerprint"
    );
    assert!(
        parse_attributes(&received_offer).is_some(),
        "the controller must receive the signature and public key attributes: {received_offer:?}"
    );
    assert_eq!(
        calls
            .received_answer
            .lock()
            .expect("answer record is not poisoned")
            .as_deref(),
        Some("v=0 fake-controller-answer"),
        "the controller's answer must reach the agent"
    );
}

#[tokio::test]
async fn wrong_password_is_rejected_but_the_agent_keeps_waiting() {
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([22u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("agent registers");

    let agent_task = tokio::spawn(async move { agent.accept_one().await });

    // 第一台控端用错密码：必须在受控端被拒，且不产生任何媒体传输。
    let mut wrong = ControllerSession::connect_with(
        &url,
        &device_id,
        "wrong-password",
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("controller connects");
    let error = wrong
        .negotiate()
        .await
        .expect_err("the wrong password must be rejected");
    match error {
        SessionError::AuthRejected { message } => {
            assert!(
                message.contains("password"),
                "the agent's reason must be relayed: {message}"
            );
        }
        other => panic!("expected AuthRejected, got {other:?}"),
    }
    assert_eq!(
        Calls::count(&calls.offers_created),
        0,
        "the agent must not create media for an unauthenticated controller"
    );

    // 第二台控端用正确密码：受控端仍在待机，必须能继续接纳。
    let mut good = ControllerSession::connect_with(
        &url,
        &device_id,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("second controller connects");
    good.negotiate()
        .await
        .expect("the correct password negotiates");

    let accepted = agent_task
        .await
        .expect("agent task joins")
        .expect("accept_one succeeds after one rejection")
        .expect("the second controller is accepted");
    assert_eq!(
        accepted.session_id,
        good.session_id().expect("session id"),
        "the accepted session is the second controller's"
    );
    assert_eq!(
        Calls::count(&calls.offers_created),
        1,
        "only the authenticated controller gets an offer"
    );
}

#[tokio::test]
async fn an_accepted_session_keeps_events_emitted_during_the_handshake() {
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([23u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::disconnecting_agent(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("agent registers");
    let mut controller = ControllerSession::connect_with(
        &url,
        &device_id,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("controller connects");

    let (accepted, negotiated) = tokio::join!(agent.accept_one(), controller.negotiate());
    negotiated.expect("controller negotiates");
    let mut accepted = accepted
        .expect("agent accepts")
        .expect("a session is accepted");

    // The fake emitted Disconnected immediately after Connected (and `CtrlOpened` /
    // `ClipOpened` in between), while the facade was still inside accept_one. The handshake
    // receiver must be the one the bin sees afterwards.
    let events = accepted.events();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    let event = loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("a queued event is delivered without waiting for a new one")
            .expect("the events channel stays open");
        if matches!(
            event,
            TransportEvent::CtrlOpened | TransportEvent::ClipOpened
        ) {
            continue;
        }
        break event;
    };
    assert_eq!(
        event,
        TransportEvent::Disconnected,
        "a disconnect in the handshake->bin gap must not be lost"
    );
}

#[tokio::test]
async fn ctrl_records_flow_from_the_controller_to_the_agent_in_order() {
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([25u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("agent registers");
    let mut controller = ControllerSession::connect_with(
        &url,
        &device_id,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("controller connects");

    let (accepted, negotiated) = tokio::join!(agent.accept_one(), controller.negotiate());
    let accepted = accepted
        .expect("agent accept_one succeeds")
        .expect("a session is accepted");
    negotiated.expect("controller negotiates");

    // 通道在 Connected 之后异步打开；门面用有上限的等待交付发送端，调用方不轮询。
    let sender = controller
        .wait_ctrl(Duration::from_secs(1))
        .await
        .expect("the ctrl channel opens after the handshake");
    let mut receiver = accepted
        .ctrl_receiver()
        .expect("the agent takes the receiver once the channel is open");
    assert!(
        accepted.ctrl_receiver().is_none(),
        "the receiver is handed out exactly once"
    );

    // 三条记录覆盖不同的编码长度；字节与顺序都必须原样到达。
    let records: [&[u8]; 3] = [&[1, 0x34, 0x12, 0x78, 0x56], &[2, 0x00, 0x01], &[5]];
    for (index, record) in records.iter().enumerate() {
        tokio::time::timeout(
            Duration::from_secs(1),
            sender.send(Bytes::copy_from_slice(record)),
        )
        .await
        .unwrap_or_else(|_| panic!("ctrl record #{index} could not be enqueued in time"))
        .expect("the fake ctrl channel is open");
    }

    for (index, expected) in records.iter().enumerate() {
        let received = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
            .await
            .unwrap_or_else(|_| panic!("ctrl record #{index} did not arrive in time"))
            .unwrap_or_else(|| panic!("the ctrl channel closed before record #{index}"));
        assert_eq!(
            &received[..],
            *expected,
            "ctrl record #{index} arrived changed, split or out of order"
        );
    }
}

#[tokio::test]
async fn clip_bytes_flow_from_the_controller_to_the_agent_in_order() {
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([27u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("agent registers");
    let mut controller = ControllerSession::connect_with(
        &url,
        &device_id,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("controller connects");

    let (accepted, negotiated) = tokio::join!(agent.accept_one(), controller.negotiate());
    let accepted = accepted
        .expect("agent accept_one succeeds")
        .expect("a session is accepted");
    negotiated.expect("controller negotiates");

    // clip 与 ctrl 一样在 Connected 之后异步打开；门面提供同样的有上限等待。
    let sender = controller
        .wait_clip(Duration::from_secs(1))
        .await
        .expect("the clip channel opens after the handshake");
    let mut receiver = accepted
        .clip_receiver()
        .expect("the agent takes the receiver once the channel is open");
    assert!(
        accepted.clip_receiver().is_none(),
        "the clip receiver is handed out exactly once"
    );

    // 空消息、ASCII 与多字节 UTF-8 文本：整条消息的字节与顺序都必须原样到达。
    let messages: [&[u8]; 3] = [b"", b"hello clipboard", "剪贴板文本".as_bytes()];
    for (index, message) in messages.iter().enumerate() {
        tokio::time::timeout(
            Duration::from_secs(1),
            sender.send(Bytes::copy_from_slice(message)),
        )
        .await
        .unwrap_or_else(|_| panic!("clip message #{index} could not be enqueued in time"))
        .expect("the fake clip channel is open");
    }

    for (index, expected) in messages.iter().enumerate() {
        let received = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
            .await
            .unwrap_or_else(|_| panic!("clip message #{index} did not arrive in time"))
            .unwrap_or_else(|| panic!("the clip channel closed before message #{index}"));
        assert_eq!(
            &received[..],
            *expected,
            "clip message #{index} arrived changed, split or out of order"
        );
    }
}

#[tokio::test]
async fn the_agent_side_can_send_and_the_controller_side_can_receive_after_the_channels_open() {
    // M4 makes both DataChannels bidirectional: the agent sends `DisplayList` on ctrl and its
    // local clipboard text on clip, while the controller receives both. This pins the new
    // accessors and their take-once sender/receiver semantics on the fake pair.
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([31u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("agent registers");
    let mut controller = ControllerSession::connect_with(
        &url,
        &device_id,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("controller connects");

    let (accepted, negotiated) = tokio::join!(agent.accept_one(), controller.negotiate());
    let accepted = accepted
        .expect("agent accept_one succeeds")
        .expect("a session is accepted");
    negotiated.expect("controller negotiates");

    // Senders are available on the agent as soon as the channel opened, and may be taken again.
    let ctrl_sender = accepted
        .ctrl_sender()
        .expect("the agent can send on ctrl after CtrlOpened");
    assert!(
        accepted.ctrl_sender().is_some(),
        "ctrl senders are cloneable handles, not take-once"
    );
    let clip_sender = accepted
        .clip_sender()
        .expect("the agent can send on clip after ClipOpened");
    assert!(accepted.clip_sender().is_some());

    // Receivers are take-once: the first call takes, the second reports the slot is empty.
    let mut ctrl_receiver = controller
        .ctrl_receiver()
        .expect("the controller receives ctrl records");
    assert!(controller.ctrl_receiver().is_none());
    let mut clip_receiver = controller
        .clip_receiver()
        .expect("the controller receives clipboard text");
    assert!(controller.clip_receiver().is_none());

    tokio::time::timeout(
        Duration::from_secs(1),
        ctrl_sender.send(Bytes::from_static(b"display-list")),
    )
    .await
    .expect("the ctrl record is enqueued in time")
    .expect("the fake ctrl channel is open");
    let received = tokio::time::timeout(Duration::from_secs(1), ctrl_receiver.recv())
        .await
        .expect("the ctrl record arrives in time")
        .expect("the ctrl channel is open");
    assert_eq!(&received[..], b"display-list");

    tokio::time::timeout(
        Duration::from_secs(1),
        clip_sender.send(Bytes::from_static("远端剪贴板".as_bytes())),
    )
    .await
    .expect("the clip text is enqueued in time")
    .expect("the fake clip channel is open");
    let received = tokio::time::timeout(Duration::from_secs(1), clip_receiver.recv())
        .await
        .expect("the clip text arrives in time")
        .expect("the clip channel is open");
    assert_eq!(&received[..], "远端剪贴板".as_bytes());
}

#[tokio::test]
async fn transport_stats_are_passed_through_unchanged_on_both_sides() {
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([28u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("agent registers");
    let mut controller = ControllerSession::connect_with(
        &url,
        &device_id,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("controller connects");

    let (accepted, negotiated) = tokio::join!(agent.accept_one(), controller.negotiate());
    let accepted = accepted
        .expect("agent accept_one succeeds")
        .expect("a session is accepted");
    negotiated.expect("controller negotiates");

    // 快照必须是「有测量、有计数」的：全零的 fake 无法区分「透传」与「编造」。
    let canned = calls.stats;
    assert_eq!(canned, CANNED_STATS);
    assert!(canned.packets_sent > 0);
    assert!(canned.bytes_received > 0);
    assert!(canned.rtt_ms.is_some());
    assert!(canned.fraction_lost.is_some());

    let controller_stats = controller
        .transport_stats()
        .await
        .expect("the controller reads the fake snapshot");
    assert_eq!(
        controller_stats, CANNED_STATS,
        "the facade must pass the snapshot through unchanged"
    );

    let agent_stats = accepted
        .transport_stats()
        .await
        .expect("the agent reads the fake snapshot");
    assert_eq!(
        agent_stats, CANNED_STATS,
        "both sides expose the same unchanged snapshot shape"
    );
    assert_eq!(
        Calls::count(&calls.stats_reads),
        2,
        "each facade call reads exactly one snapshot"
    );
}

#[tokio::test]
async fn wait_ctrl_times_out_with_a_typed_error_when_the_channel_never_opens() {
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([26u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::with_ctrl_never_opening(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("agent registers");
    let mut controller = ControllerSession::connect_with(
        &url,
        &device_id,
        PASSWORD,
        Arc::new(FakeMedia::with_ctrl_never_opening(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("controller connects");

    let (accepted, negotiated) = tokio::join!(agent.accept_one(), controller.negotiate());
    negotiated.expect("controller negotiates");
    let accepted = accepted
        .expect("agent accept_one succeeds")
        .expect("a session is accepted");

    assert!(
        controller.ctrl_sender().is_none(),
        "the controller has no ctrl sender before the channel opens"
    );
    assert!(
        accepted.ctrl_receiver().is_none(),
        "the agent has no ctrl receiver before the channel opens"
    );

    let timeout = Duration::from_millis(150);
    let error = controller
        .wait_ctrl(timeout)
        .await
        .expect_err("wait_ctrl must fail instead of hanging when ctrl never opens");
    match error {
        SessionError::Timeout {
            stage,
            timeout: got,
        } => {
            assert_eq!(stage, "ctrl channel open");
            assert_eq!(got, timeout);
        }
        other => panic!("expected Timeout, got {other:?}"),
    }
}

#[tokio::test]
async fn wait_clip_times_out_with_a_typed_error_when_the_channel_never_opens() {
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([29u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::with_clip_never_opening(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("agent registers");
    let mut controller = ControllerSession::connect_with(
        &url,
        &device_id,
        PASSWORD,
        Arc::new(FakeMedia::with_clip_never_opening(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("controller connects");

    let (accepted, negotiated) = tokio::join!(agent.accept_one(), controller.negotiate());
    negotiated.expect("controller negotiates");
    let accepted = accepted
        .expect("agent accept_one succeeds")
        .expect("a session is accepted");

    // ctrl 通道照常打开，证明超时确实来自 clip，而不是整个握手失败。
    assert!(
        controller.wait_ctrl(Duration::from_secs(1)).await.is_ok(),
        "the ctrl channel still opens while clip never does"
    );
    assert!(
        controller.clip_sender().is_none(),
        "the controller has no clip sender before the channel opens"
    );
    assert!(
        accepted.clip_receiver().is_none(),
        "the agent has no clip receiver before the channel opens"
    );

    let timeout = Duration::from_millis(150);
    let error = controller
        .wait_clip(timeout)
        .await
        .expect_err("wait_clip must fail instead of hanging when clip never opens");
    match error {
        SessionError::Timeout {
            stage,
            timeout: got,
        } => {
            assert_eq!(stage, "clip channel open");
            assert_eq!(got, timeout);
        }
        other => panic!("expected Timeout, got {other:?}"),
    }
}

#[tokio::test]
async fn a_vanished_controller_times_out_without_killing_the_agent() {
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([24u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());
    let fast_handshake = SessionConfig {
        handshake_timeout: Duration::from_millis(300),
        connect_timeout: Duration::from_secs(2),
        ..SessionConfig::default()
    };

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        fast_handshake,
    )
    .await
    .expect("agent registers");

    // A controller that sends ConnectRequest and then disappears before AuthResponse.
    let (client, mut incoming) = SignalingClient::connect(&url)
        .await
        .expect("client connects");
    client
        .send(Envelope::new(
            Body::ConnectRequest(ConnectRequest {
                target_device_id: device_id.clone(),
                nonce: vec![7u8; 32],
            }),
            1,
        ))
        .expect("connect request is queued");
    let response = tokio::time::timeout(Duration::from_secs(1), incoming.recv())
        .await
        .expect("the server answers the connect request")
        .expect("the signaling connection is open");
    assert!(
        matches!(response.body, Some(Body::ConnectResponse(_))),
        "the request must reach the server before the controller vanishes"
    );
    drop(client);

    let error = match tokio::time::timeout(Duration::from_secs(2), agent.accept_one()).await {
        Ok(Err(error)) => error,
        Ok(Ok(_)) => panic!("a bare ConnectRequest must not produce an accepted session"),
        Err(_) => panic!("the handshake timeout must fire"),
    };
    assert!(
        !error.is_fatal_for_agent(),
        "a per-session timeout must be retryable, got {error:?}"
    );

    // The agent is still registered: a normal controller is accepted afterwards.
    let mut controller = ControllerSession::connect_with(
        &url,
        &device_id,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("the second controller connects");
    let (accepted, negotiated) = tokio::join!(agent.accept_one(), controller.negotiate());
    negotiated.expect("the second controller negotiates");
    let accepted = accepted
        .expect("the agent still serves accept_one")
        .expect("the second controller is accepted");
    assert_eq!(
        accepted.session_id,
        controller.session_id().expect("session id"),
        "the agent recovered from the vanished controller"
    );
}

/// 以裸信令客户端扮演控端，走到收到受控端 offer 为止。
///
/// 返回客户端、接收端、会话 ID 与 offer SDP；测试随后可以手工插入候选/answer，
/// 用来覆盖门面在真实 hub 下不容易制造的消息顺序（例如候选先于 answer 到达）。
async fn raw_controller_handshake(
    url: &str,
    device_id: &str,
) -> (SignalingClient, mpsc::Receiver<Envelope>, String, String) {
    let (client, mut incoming) = SignalingClient::connect(url)
        .await
        .expect("the raw controller connects");
    let nonce = vec![9u8; 32];
    client
        .send(Envelope::new(
            Body::ConnectRequest(ConnectRequest {
                target_device_id: device_id.to_owned(),
                nonce: nonce.clone(),
            }),
            1,
        ))
        .expect("the connect request is queued");

    let session_id = match recv_signal(&mut incoming).await.body {
        Some(Body::ConnectResponse(response)) => {
            assert!(response.ok, "the agent is online");
            response.session_id
        }
        other => panic!("expected ConnectResponse, got {other:?}"),
    };

    let proof = auth_proof(PASSWORD.as_bytes(), &session_id, &nonce).expect("compute the proof");
    client
        .send(Envelope::new(
            Body::AuthResponse(AuthResponse {
                session_id: session_id.clone(),
                proof: proof.to_vec(),
            }),
            2,
        ))
        .expect("the auth response is queued");

    match recv_signal(&mut incoming).await.body {
        Some(Body::AuthResult(result)) => assert!(result.ok, "the agent accepts the password"),
        other => panic!("expected AuthResult, got {other:?}"),
    }

    let Some(Body::SessionDescription(offer)) = recv_signal(&mut incoming).await.body else {
        panic!("expected the agent's offer");
    };
    assert_eq!(offer.sdp_type, SdpType::Offer as i32);
    (client, incoming, session_id, offer.sdp)
}

async fn recv_signal(incoming: &mut mpsc::Receiver<Envelope>) -> Envelope {
    tokio::time::timeout(Duration::from_secs(2), incoming.recv())
        .await
        .expect("a signaling message arrives within the test budget")
        .expect("the signaling connection stays open")
}

#[tokio::test]
async fn a_candidate_that_arrives_before_the_answer_is_buffered_and_flushed() {
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([41u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("agent registers");
    let agent_task = tokio::spawn(async move { agent.accept_one().await });

    let (client, _incoming, session_id, offer_sdp) =
        raw_controller_handshake(&url, &device_id).await;

    // 候选先于 answer 到受控端：此时远端 SDP 还没应用，必须缓冲。
    let early = "candidate:1 1 udp 2122260223 127.0.0.1 5000 typ host";
    client
        .send(Envelope::new(
            Body::IceCandidate(IceCandidate {
                session_id: session_id.clone(),
                candidate: early.to_owned(),
                sdp_mid: "0".to_owned(),
                sdp_mline_index: 0,
            }),
            3,
        ))
        .expect("the early candidate is queued");
    client
        .send(Envelope::new(
            Body::SessionDescription(SessionDescription {
                session_id,
                sdp_type: SdpType::Answer as i32,
                sdp: offer_sdp,
            }),
            4,
        ))
        .expect("the answer is queued");

    let accepted = tokio::time::timeout(Duration::from_secs(2), agent_task)
        .await
        .expect("the handshake finishes within the test budget")
        .expect("the agent task joins")
        .expect("accept_one succeeds")
        .expect("a session is accepted");

    let applied = calls.applied_candidates();
    assert_eq!(
        applied.len(),
        1,
        "the buffered candidate is applied exactly once: {applied:?}"
    );
    assert_eq!(applied[0].side, Side::Agent);
    assert_eq!(applied[0].candidate, early);
    assert!(
        applied[0].after_remote_description,
        "the candidate must not reach the transport before the answer is applied"
    );
    drop(accepted);
}

#[tokio::test]
async fn candidates_are_relayed_in_both_directions_after_the_handshake() {
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([42u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("agent registers");
    let mut controller = ControllerSession::connect_with(
        &url,
        &device_id,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("controller connects");

    let (accepted, negotiated) = tokio::join!(agent.accept_one(), controller.negotiate());
    let accepted = accepted
        .expect("agent accept_one succeeds")
        .expect("a session is accepted");
    negotiated.expect("controller negotiates");

    // agent → controller：受控端传输报出一条候选，控端必须在远端 SDP 就绪后应用它。
    let from_agent = "candidate:1 1 udp 2122260223 127.0.0.1 5000 typ host";
    assert!(
        calls.emit(
            Side::Agent,
            TransportEvent::LocalCandidate(LocalCandidate {
                candidate: from_agent.to_owned(),
                sdp_mid: Some("0".to_owned()),
                sdp_mline_index: Some(0),
            })
        ),
        "the agent transport was created during the handshake"
    );
    tokio::time::timeout(Duration::from_secs(2), calls.candidate_applied.notified())
        .await
        .expect("the controller applies the agent's candidate");
    let applied = calls.applied_candidates();
    let last = applied.last().expect("a candidate was recorded");
    assert_eq!(last.side, Side::Controller, "the controller applied it");
    assert_eq!(last.candidate, from_agent);
    assert_eq!(last.mid.as_deref(), Some("0"));
    assert_eq!(last.index, Some(0));

    // controller → agent：反方向同样要转发并应用。
    let from_controller = "candidate:2 1 udp 2122260223 127.0.0.1 6000 typ host";
    assert!(
        calls.emit(
            Side::Controller,
            TransportEvent::LocalCandidate(LocalCandidate {
                candidate: from_controller.to_owned(),
                sdp_mid: Some("0".to_owned()),
                sdp_mline_index: Some(0),
            })
        ),
        "the controller transport was created during the handshake"
    );
    tokio::time::timeout(Duration::from_secs(2), calls.candidate_applied.notified())
        .await
        .expect("the agent applies the controller's candidate");
    let applied = calls.applied_candidates();
    let last = applied.last().expect("a candidate was recorded");
    assert_eq!(last.side, Side::Agent, "the agent applied it");
    assert_eq!(last.candidate, from_controller);
    assert!(last.after_remote_description);
    drop(accepted);
}

#[tokio::test]
async fn turn_credentials_received_before_transport_creation_reach_the_ice_config() {
    let turn_urls = vec!["turn:turn.example.com:3478?transport=udp".to_owned()];
    let url = spawn_server_with(Hub::with_turn(TurnConfig::new(
        "test-turn-secret".to_owned(),
        turn_urls.clone(),
        Duration::from_secs(600),
    )))
    .await;
    let identity = DeviceIdentity::from_seed([43u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());
    let config = SessionConfig {
        handshake_timeout: Duration::from_secs(5),
        connect_timeout: Duration::from_secs(5),
        ..SessionConfig::with_ice_urls(
            vec!["stun:stun.example.com:3478".to_owned()],
            turn_urls.clone(),
        )
    };

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        config.clone(),
    )
    .await
    .expect("agent registers");
    let mut controller = ControllerSession::connect_with(
        &url,
        &device_id,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        config,
    )
    .await
    .expect("controller connects");

    let (accepted, negotiated) = tokio::join!(agent.accept_one(), controller.negotiate());
    let accepted = accepted
        .expect("agent accept_one succeeds")
        .expect("a session is accepted");
    negotiated.expect("controller negotiates");

    let assert_turn = |ice: &IceConfig, role: &str| {
        assert_eq!(
            ice.servers.len(),
            2,
            "one STUN entry plus the TURN entry for the {role}"
        );
        let turn = &ice.servers[1];
        assert_eq!(turn.urls, turn_urls);
        let username = turn
            .username
            .as_deref()
            .unwrap_or_else(|| panic!("the {role} TURN entry has a username"));
        assert!(
            username.ends_with(role),
            "the hub labels the credential with the {role} role: {username}"
        );
        assert!(
            turn.credential
                .as_deref()
                .is_some_and(|value| !value.is_empty()),
            "the {role} TURN entry carries the password"
        );
    };

    assert_turn(&calls.last_offerer_ice(), ":agent");
    assert_turn(&calls.last_answerer_ice(), ":controller");
    assert_eq!(
        accepted.ice_stats().turn_credentials_timeout,
        0,
        "the request caught the credentials before the budget ran out"
    );
    assert_eq!(controller.ice_stats().turn_credentials_timeout, 0);
    drop(accepted);
}

#[tokio::test]
async fn missing_turn_credentials_fall_back_to_host_and_stun_and_are_counted() {
    // 没有配置 TURN 的 hub 不会下发凭据；两端都必须按 host/STUN-only 建连并计数。
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([44u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());
    let config = SessionConfig {
        handshake_timeout: Duration::from_millis(150),
        connect_timeout: Duration::from_secs(2),
        ..SessionConfig::with_ice_urls(
            vec!["stun:stun.example.com:3478".to_owned()],
            vec!["turn:turn.example.com:3478".to_owned()],
        )
    };

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        config.clone(),
    )
    .await
    .expect("agent registers");
    let mut controller = ControllerSession::connect_with(
        &url,
        &device_id,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        config,
    )
    .await
    .expect("controller connects");

    let (accepted, negotiated) = tokio::join!(agent.accept_one(), controller.negotiate());
    let accepted = accepted
        .expect("agent accept_one succeeds")
        .expect("a session is accepted");
    negotiated.expect("controller negotiates");

    for (role, ice) in [
        (":agent", calls.last_offerer_ice()),
        (":controller", calls.last_answerer_ice()),
    ] {
        assert_eq!(
            ice.servers.len(),
            1,
            "the {role} side must fall back to the STUN entry only: {ice:?}"
        );
        assert_eq!(ice.servers[0].urls, vec!["stun:stun.example.com:3478"]);
        assert_eq!(ice.servers[0].username, None);
    }
    assert_eq!(
        accepted.ice_stats().turn_credentials_timeout,
        1,
        "the agent counted its credential wait timeout"
    );
    assert_eq!(
        controller.ice_stats().turn_credentials_timeout,
        1,
        "the controller counted its credential wait timeout"
    );
    drop(accepted);
}

#[tokio::test]
async fn the_transport_handle_exposes_ice_restart() {
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([46u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("agent registers");
    let mut controller = ControllerSession::connect_with(
        &url,
        &device_id,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("controller connects");

    let (accepted, negotiated) = tokio::join!(agent.accept_one(), controller.negotiate());
    let accepted = accepted
        .expect("agent accept_one succeeds")
        .expect("a session is accepted");
    negotiated.expect("controller negotiates");

    // 会话层把 ice_restart 原样转给真实传输；fake 记录调用并交回固定 SDP。
    let sdp = controller
        .transport()
        .ice_restart()
        .await
        .expect("the fake transport returns its canned restart SDP");
    assert_eq!(sdp, fake_offer());
    assert_eq!(
        Calls::count(&calls.ice_restarts),
        1,
        "the trait method must reach the transport exactly once"
    );
    drop(accepted);
}

#[tokio::test]
async fn the_transport_handle_can_be_subscribed_before_negotiate() {
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([45u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("agent registers");
    let mut controller = ControllerSession::connect_with(
        &url,
        &device_id,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("controller connects");

    // 与 bin 的用法一致：negotiate 之前就订阅传输事件。
    let transport = controller.transport();
    let mut events = transport.events();

    let (accepted, negotiated) = tokio::join!(agent.accept_one(), controller.negotiate());
    let accepted = accepted
        .expect("agent accept_one succeeds")
        .expect("a session is accepted");
    negotiated.expect("controller negotiates");

    assert!(
        calls.emit(Side::Controller, TransportEvent::RemoteTrackOpened),
        "the controller transport exists after negotiate"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("a forwarded event arrives before the deadline")
            .expect("the deferred transport event channel stays open");
        if event == TransportEvent::RemoteTrackOpened {
            break;
        }
    }
    drop(accepted);
}

/// ICE restart 的验收用短节奏：宽限期 20ms、最小间隔 50ms、60s 窗口缩小到 500ms。
fn restart_config() -> SessionConfig {
    SessionConfig {
        handshake_timeout: Duration::from_secs(5),
        connect_timeout: Duration::from_secs(5),
        ice_restart: IceRestartPolicy {
            disconnect_grace: Duration::from_millis(20),
            min_interval: Duration::from_millis(50),
            give_up: Duration::from_millis(500),
            answer_timeout: Duration::from_secs(2),
        },
        ..SessionConfig::default()
    }
}

/// 等到 ICE restart 状态满足条件；`watch` 的当前值也检查，避免错过已到达的状态。
async fn wait_restart_state(
    state: &mut tokio::sync::watch::Receiver<IceRestartState>,
    wanted: impl Fn(&IceRestartState) -> bool,
    label: &str,
) -> IceRestartState {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let current = state.borrow().clone();
            if wanted(&current) {
                return current;
            }
            state
                .changed()
                .await
                .expect("the accepted session keeps the ICE restart state watcher open");
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
}

#[tokio::test]
async fn the_agent_restarts_ice_and_the_controller_accepts_the_renegotiation() {
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([47u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        restart_config(),
    )
    .await
    .expect("agent registers");
    let mut controller = ControllerSession::connect_with(
        &url,
        &device_id,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(&calls))),
        restart_config(),
    )
    .await
    .expect("controller connects");

    let (accepted, negotiated) = tokio::join!(agent.accept_one(), controller.negotiate());
    let accepted = accepted
        .expect("agent accept_one succeeds")
        .expect("a session is accepted");
    negotiated.expect("controller negotiates");
    let mut state = accepted.restart_state();

    // A disconnect longer than the grace period triggers one restart, the new offer is signed
    // (T6), the controller accepts it as a renegotiation and answers, and the agent applies it.
    assert!(
        calls.emit(Side::Agent, TransportEvent::Disconnected),
        "the agent transport must report the disconnect"
    );
    wait_restart_state(
        &mut state,
        |state| *state == IceRestartState::Restarted,
        "the ICE restart to recover the link",
    )
    .await;

    assert_eq!(
        Calls::count(&calls.ice_restarts),
        1,
        "exactly one ICE restart is attempted"
    );
    assert_eq!(
        Calls::count(&calls.offers_accepted),
        2,
        "the controller accepts the initial offer and the renegotiation offer"
    );
    assert_eq!(
        Calls::count(&calls.answers_accepted),
        2,
        "the agent applies the initial answer and the renegotiation answer"
    );
    let restart_offer = calls
        .received_offer
        .lock()
        .expect("offer record is not poisoned")
        .clone()
        .expect("the restart offer reaches the controller");
    assert_eq!(
        fingerprint_of_sdp(&restart_offer).as_deref(),
        Some(AGENT_FINGERPRINT),
        "the restart offer carries the DTLS fingerprint"
    );
    assert!(
        parse_attributes(&restart_offer).is_some(),
        "the restart offer is re-signed before it is sent: {restart_offer:?}"
    );

    // A second disconnect inside the 60 s window means the restart did not hold: close.
    assert!(
        calls.emit(Side::Agent, TransportEvent::Disconnected),
        "the agent transport must report the second disconnect"
    );
    let closed = wait_restart_state(
        &mut state,
        |state| matches!(state, IceRestartState::Closed(_)),
        "the ICE restart policy to give up",
    )
    .await;
    let IceRestartState::Closed(reason) = closed else {
        panic!("the state must be Closed");
    };
    assert!(
        reason.contains("ICE restart"),
        "the close reason names the failed restart: {reason}"
    );
    assert_eq!(
        Calls::count(&calls.closes),
        1,
        "giving up closes the media transport exactly once"
    );
    drop(accepted);
}

/// Connect one controller and drive both facades through a handshake.
///
/// The agent-side media backend is supplied by the caller (the retention test needs a
/// retaining one); the controller side uses the ordinary fake.
async fn connect_controller(
    agent: &mut AgentSession,
    url: &str,
    device_id: &str,
    calls: &Arc<Calls>,
) -> (reachly_session::AcceptedSession, ControllerSession) {
    let mut controller = ControllerSession::connect_with(
        url,
        device_id,
        PASSWORD,
        Arc::new(FakeMedia::new(Arc::clone(calls))),
        test_config(),
    )
    .await
    .expect("the controller connects");

    let (accepted, negotiated) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(agent.accept_one(), controller.negotiate())
    })
    .await
    .expect(
        "a controller must be accepted within the test budget; the agent is stuck in accept_one",
    );
    let accepted = accepted
        .expect("agent accept_one succeeds")
        .expect("a session is accepted");
    negotiated.expect("controller negotiates");
    (accepted, controller)
}

#[tokio::test]
async fn a_second_controller_is_accepted_after_the_first_accepted_session_is_dropped() {
    // Regression for the live bug: the media backend retains the transport after the session
    // (exactly what `WebrtcMedia::answerer` does), so the ICE pump cannot rely on the transport
    // being dropped to notice the session is over. Dropping `AcceptedSession` must release the
    // signaling receiver so the next controller's `AuthChallenge` reaches `accept_one`.
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([51u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::retaining(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("agent registers");

    // Session 1: accepted, then the engine drops its session handle (end of session) and the
    // controller disconnects.
    let (accepted, controller) = connect_controller(&mut agent, &url, &device_id, &calls).await;
    assert!(
        calls.retained_len() >= 1,
        "the fake media backend must keep the transport alive, or this test would not reproduce \
         the retained-transport condition"
    );
    let first_session = accepted.session_id.clone();
    drop(accepted);
    drop(controller);

    // Session 2: the same agent must accept a brand-new controller.
    let (accepted, controller) = connect_controller(&mut agent, &url, &device_id, &calls).await;
    assert_ne!(
        accepted.session_id, first_session,
        "the second controller gets its own session id"
    );
    assert_eq!(
        accepted.session_id,
        controller.session_id().expect("session id"),
        "the agent accepts the second controller's session"
    );
    assert!(
        calls.retained_len() >= 2,
        "each session kept its transport; the second session was not accepted by accident"
    );
}

#[tokio::test]
async fn a_retained_transport_does_not_block_the_next_controller_while_the_old_one_is_still_up() {
    // Same retained-transport condition, but the first controller's signaling connection stays
    // open and only the agent-side session handle is dropped. The pump must still hand back the
    // receiver so a second controller can be challenged and accepted.
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([52u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::retaining(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("agent registers");

    let (accepted, controller_one) = connect_controller(&mut agent, &url, &device_id, &calls).await;
    let first_session = accepted.session_id.clone();
    drop(accepted);

    // The first controller is still connected: dropping only the agent-side handle must be
    // enough to release the receiver.
    let (accepted, controller_two) = connect_controller(&mut agent, &url, &device_id, &calls).await;
    assert_ne!(accepted.session_id, first_session);
    assert_eq!(
        accepted.session_id,
        controller_two.session_id().expect("session id"),
        "the agent accepted the second controller while the first connection was still open"
    );
    drop(controller_one);
    drop(controller_two);
}

#[tokio::test]
async fn a_controller_abort_ends_the_session_and_the_next_controller_is_accepted() {
    // The user-visible repair path: the controller sends `Abort` on close, the agent's session
    // loop ends on `IceRestartState::Closed`, and the freed `accept_one` serves the next
    // controller. Without the restart-state notification the session keeps running (the transport
    // close produces no terminal event) and the next controller times out.
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([53u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(FakeMedia::retaining(Arc::clone(&calls))),
        test_config(),
    )
    .await
    .expect("agent registers");

    let (accepted, controller) = connect_controller(&mut agent, &url, &device_id, &calls).await;
    let first_session = accepted.session_id.clone();
    let mut restart_state = accepted.restart_state();

    controller.abort().await.expect("the Abort is queued");

    // This is what the agent bin does in `SessionStep::RestartState`: a Closed state ends the
    // session. Here we only emulate the resulting `run_session` return by dropping the handle.
    wait_restart_state(
        &mut restart_state,
        |state| matches!(state, IceRestartState::Closed(_)),
        "the controller's Abort to close the session",
    )
    .await;
    drop(accepted);

    let (accepted, controller_two) = connect_controller(&mut agent, &url, &device_id, &calls).await;
    assert_ne!(
        accepted.session_id, first_session,
        "the second controller gets a new session"
    );
    assert_eq!(
        accepted.session_id,
        controller_two.session_id().expect("session id"),
        "the next controller is accepted after the Abort ended the previous session"
    );
    drop(controller);
    drop(controller_two);
}
