//! 门面层 loopback：真实信令服务器（127.0.0.1:0）+ fake 媒体传输，驱动
//! [`AgentSession`] 与 [`ControllerSession`] 一对门面走完鉴权与 SDP 交换。
//!
//! 这里刻意不用真实 WebRTC：状态机的正确性已经由 `agent_flow` / `controller_flow`
//! 覆盖，本测试要证明的是「动作到信令/传输调用的映射」「超时与错误类型」「SDP 确实
//! 双向到达对端」这些门面职责。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reachly_protocol::identity::DeviceIdentity;
use reachly_session::{AgentSession, ControllerSession, MediaBackend, SessionConfig, SessionError};
use reachly_signaling_server::hub::Hub;
use reachly_signaling_server::router;
use reachly_signaling_server::ws::AppState;
use reachly_transport::{
    LocalCandidate, Transport, TransportError, TransportEvent, VideoReceiver, VideoSender,
};
use tokio::net::TcpListener;
use tokio::sync::broadcast;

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

/// fake 传输的调用计数与收到的 SDP，用来证明门面真的走了 offer/answer。
#[derive(Default)]
struct Calls {
    offers_created: AtomicUsize,
    offers_accepted: AtomicUsize,
    answers_accepted: AtomicUsize,
    received_offer: Mutex<Option<String>>,
    received_answer: Mutex<Option<String>>,
}

impl Calls {
    fn count(counter: &AtomicUsize) -> usize {
        counter.load(Ordering::Relaxed)
    }
}

/// 只记录调用、立即报告 Connected 的传输，不需要 PeerConnection。
struct FakeTransport {
    calls: Arc<Calls>,
    offer: String,
    answer: String,
    events: broadcast::Sender<TransportEvent>,
}

impl FakeTransport {
    fn new(calls: Arc<Calls>, offer: &str, answer: &str) -> Arc<Self> {
        let (events, _) = broadcast::channel(8);
        Arc::new(Self {
            calls,
            offer: offer.to_string(),
            answer: answer.to_string(),
            events,
        })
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
}

impl FakeMedia {
    fn new(calls: Arc<Calls>) -> Self {
        Self { calls }
    }
}

#[async_trait::async_trait]
impl MediaBackend for FakeMedia {
    async fn create_offerer(
        &self,
    ) -> Result<(Arc<dyn Transport>, Option<VideoSender>), SessionError> {
        let transport: Arc<dyn Transport> = FakeTransport::new(
            Arc::clone(&self.calls),
            "v=0 fake-agent-offer",
            "v=0 fake-controller-answer",
        );
        Ok((transport, None))
    }

    async fn create_answerer(&self) -> Result<Arc<dyn Transport>, SessionError> {
        let transport: Arc<dyn Transport> = FakeTransport::new(
            Arc::clone(&self.calls),
            "v=0 unused-controller-offer",
            "v=0 fake-controller-answer",
        );
        Ok(transport)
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
