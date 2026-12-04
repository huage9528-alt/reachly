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
use reachly_protocol::identity::DeviceIdentity;
use reachly_protocol::messages::{ConnectRequest, Envelope, envelope::Body};
use reachly_session::{
    AgentSession, ControllerSession, CtrlEndpoints, CtrlReceiver, CtrlRecv, CtrlSend, CtrlSender,
    MediaBackend, MediaHandle, SessionConfig, SessionError,
};
use reachly_signaling::SignalingClient;
use reachly_signaling_server::hub::Hub;
use reachly_signaling_server::router;
use reachly_signaling_server::ws::AppState;
use reachly_transport::{LocalCandidate, Transport, TransportError, TransportEvent, VideoReceiver};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};

const PASSWORD: &str = "pass1234";

async fn spawn_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(listener, router(AppState::new(Hub::new())))
            .await
            .expect("server runs");
    });
    format!("ws://{addr}/ws")
}

fn test_config() -> SessionConfig {
    SessionConfig {
        handshake_timeout: Duration::from_secs(5),
        connect_timeout: Duration::from_secs(5),
    }
}

/// fake 传输的调用计数、收到的 SDP 与两端共享的 ctrl 链路。
struct Calls {
    offers_created: AtomicUsize,
    offers_accepted: AtomicUsize,
    answers_accepted: AtomicUsize,
    received_offer: Mutex<Option<String>>,
    received_answer: Mutex<Option<String>>,
    /// controller 的发送端与 agent 的接收端共享的同一条有界队列。
    ctrl: FakeCtrlBus,
}

impl Default for Calls {
    fn default() -> Self {
        Self {
            offers_created: AtomicUsize::new(0),
            offers_accepted: AtomicUsize::new(0),
            answers_accepted: AtomicUsize::new(0),
            received_offer: Mutex::new(None),
            received_answer: Mutex::new(None),
            ctrl: FakeCtrlBus::new(),
        }
    }
}

impl Calls {
    fn count(counter: &AtomicUsize) -> usize {
        counter.load(Ordering::Relaxed)
    }
}

/// fake ctrl 链路：有界队列，controller 发送的记录按序交给 agent。
struct FakeCtrlBus {
    tx: mpsc::Sender<Bytes>,
    /// agent 侧的接收端；只交付一次。
    rx: Mutex<Option<mpsc::Receiver<Bytes>>>,
}

impl FakeCtrlBus {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel(8);
        Self {
            tx,
            rx: Mutex::new(Some(rx)),
        }
    }
}

/// 一条 fake 传输的 ctrl 端点属于哪一侧：发送端只给 controller，接收端只给 agent。
#[derive(Clone, Copy, PartialEq, Eq)]
enum CtrlRole {
    Agent,
    Controller,
}

/// 一条 fake 传输的 ctrl 端点；`open` 之前两个句柄都拿不到。
struct FakeCtrlEndpoints {
    calls: Arc<Calls>,
    role: CtrlRole,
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
        if self.role != CtrlRole::Controller || !self.is_open() {
            return None;
        }
        let tx = self.calls.ctrl.tx.clone();
        Some(CtrlSender::new(Arc::new(FakeCtrlSend { tx })))
    }

    fn take_ctrl_receiver(&self) -> Option<CtrlReceiver> {
        if self.role != CtrlRole::Agent || !self.is_open() {
            return None;
        }
        let receiver = self
            .calls
            .ctrl
            .rx
            .lock()
            .expect("the ctrl receiver slot is not poisoned")
            .take()?;
        Some(CtrlReceiver::new(Box::new(FakeCtrlRecv { receiver })))
    }
}

/// fake 发送端：把记录放进共享队列。
struct FakeCtrlSend {
    tx: mpsc::Sender<Bytes>,
}

#[async_trait::async_trait]
impl CtrlSend for FakeCtrlSend {
    async fn send(&self, bytes: Bytes) -> Result<(), TransportError> {
        self.tx
            .send(bytes)
            .await
            .map_err(|_| TransportError::Closed("the fake ctrl channel is closed".to_owned()))
    }
}

/// fake 接收端：按入队顺序逐条交出记录。
struct FakeCtrlRecv {
    receiver: mpsc::Receiver<Bytes>,
}

#[async_trait::async_trait]
impl CtrlRecv for FakeCtrlRecv {
    async fn recv(&mut self) -> Option<Bytes> {
        self.receiver.recv().await
    }
}

/// 只记录调用、立即报告 Connected 的传输，不需要 PeerConnection。
struct FakeTransport {
    calls: Arc<Calls>,
    offer: String,
    answer: String,
    events: broadcast::Sender<TransportEvent>,
    /// When set, the agent-side transport emits this event immediately after `Connected`,
    /// before the session facade returns (the handshake/subscription race under test).
    event_after_connected: Option<TransportEvent>,
    ctrl: Arc<FakeCtrlEndpoints>,
    /// `false` 模拟 ctrl 通道永远不打开。
    ctrl_opens: bool,
}

impl FakeTransport {
    fn new(calls: Arc<Calls>, role: CtrlRole, ctrl_opens: bool) -> Arc<Self> {
        Self::build(calls, role, ctrl_opens, None)
    }

    fn disconnecting_after_connected(
        calls: Arc<Calls>,
        role: CtrlRole,
        ctrl_opens: bool,
    ) -> Arc<Self> {
        Self::build(calls, role, ctrl_opens, Some(TransportEvent::Disconnected))
    }

    fn build(
        calls: Arc<Calls>,
        role: CtrlRole,
        ctrl_opens: bool,
        event_after_connected: Option<TransportEvent>,
    ) -> Arc<Self> {
        let ctrl = Arc::new(FakeCtrlEndpoints {
            calls: Arc::clone(&calls),
            role,
            opened: AtomicBool::new(false),
        });
        Arc::new(Self {
            calls,
            offer: "v=0 fake-agent-offer".to_string(),
            answer: "v=0 fake-controller-answer".to_string(),
            events: broadcast::channel(8).0,
            event_after_connected,
            ctrl,
            ctrl_opens,
        })
    }

    /// 模拟通道在握手完成时打开：句柄先就位，再广播 `CtrlOpened`。
    fn open_ctrl(&self) {
        if !self.ctrl_opens {
            return;
        }
        self.ctrl.open();
        let _ = self.events.send(TransportEvent::CtrlOpened);
    }

    fn ctrl_endpoints(&self) -> Arc<dyn CtrlEndpoints> {
        Arc::clone(&self.ctrl) as Arc<dyn CtrlEndpoints>
    }
}

#[async_trait::async_trait]
impl Transport for FakeTransport {
    async fn create_offer(&self) -> Result<String, TransportError> {
        self.calls.offers_created.fetch_add(1, Ordering::Relaxed);
        Ok(self.offer.clone())
    }

    async fn accept_offer(&self, sdp: &str) -> Result<String, TransportError> {
        self.calls.offers_accepted.fetch_add(1, Ordering::Relaxed);
        *self
            .calls
            .received_offer
            .lock()
            .expect("offer record is not poisoned") = Some(sdp.to_string());
        // 真实 webrtc 在 ICE/DTLS 完成后才报 Connected；fake 在这里直接给门面结果。
        let _ = self.events.send(TransportEvent::Connected);
        self.open_ctrl();
        if let Some(event) = &self.event_after_connected {
            let _ = self.events.send(event.clone());
        }
        Ok(self.answer.clone())
    }

    async fn accept_answer(&self, sdp: &str) -> Result<(), TransportError> {
        self.calls.answers_accepted.fetch_add(1, Ordering::Relaxed);
        *self
            .calls
            .received_answer
            .lock()
            .expect("answer record is not poisoned") = Some(sdp.to_string());
        let _ = self.events.send(TransportEvent::Connected);
        self.open_ctrl();
        if let Some(event) = &self.event_after_connected {
            let _ = self.events.send(event.clone());
        }
        Ok(())
    }

    async fn add_remote_candidate(
        &self,
        _candidate: &LocalCandidate,
    ) -> Result<(), TransportError> {
        Ok(())
    }

    fn events(&self) -> broadcast::Receiver<TransportEvent> {
        self.events.subscribe()
    }

    async fn close(&self) -> Result<(), TransportError> {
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
}

impl FakeMedia {
    fn new(calls: Arc<Calls>) -> Self {
        Self {
            calls,
            disconnect_agent: false,
            ctrl_opens: true,
        }
    }

    fn disconnecting_agent(calls: Arc<Calls>) -> Self {
        Self {
            calls,
            disconnect_agent: true,
            ctrl_opens: true,
        }
    }

    fn with_ctrl_never_opening(calls: Arc<Calls>) -> Self {
        Self {
            calls,
            disconnect_agent: false,
            ctrl_opens: false,
        }
    }
}

#[async_trait::async_trait]
impl MediaBackend for FakeMedia {
    async fn create_offerer(&self) -> Result<MediaHandle, SessionError> {
        let transport = if self.disconnect_agent {
            FakeTransport::disconnecting_after_connected(
                Arc::clone(&self.calls),
                CtrlRole::Agent,
                self.ctrl_opens,
            )
        } else {
            FakeTransport::new(Arc::clone(&self.calls), CtrlRole::Agent, self.ctrl_opens)
        };
        let ctrl = transport.ctrl_endpoints();
        let transport: Arc<dyn Transport> = transport;
        Ok(MediaHandle {
            transport,
            video_sender: None,
            ctrl,
        })
    }

    async fn create_answerer(&self) -> Result<MediaHandle, SessionError> {
        let transport = FakeTransport::new(
            Arc::clone(&self.calls),
            CtrlRole::Controller,
            self.ctrl_opens,
        );
        let ctrl = transport.ctrl_endpoints();
        let transport: Arc<dyn Transport> = transport;
        Ok(MediaHandle {
            transport,
            video_sender: None,
            ctrl,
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
    assert_eq!(
        calls
            .received_offer
            .lock()
            .expect("offer record is not poisoned")
            .as_deref(),
        Some("v=0 fake-agent-offer"),
        "the agent's offer must reach the controller"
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

    // The fake emitted Disconnected immediately after Connected (and `CtrlOpened` in
    // between), while the facade was still inside accept_one. The handshake receiver must
    // be the one the bin sees afterwards.
    let events = accepted.events();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    let event = loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("a queued event is delivered without waiting for a new one")
            .expect("the events channel stays open");
        if matches!(event, TransportEvent::CtrlOpened) {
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
async fn a_vanished_controller_times_out_without_killing_the_agent() {
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([24u8; 32]);
    let device_id = identity.device_id().as_str().to_string();
    let calls = Arc::new(Calls::default());
    let fast_handshake = SessionConfig {
        handshake_timeout: Duration::from_millis(300),
        connect_timeout: Duration::from_secs(2),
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
