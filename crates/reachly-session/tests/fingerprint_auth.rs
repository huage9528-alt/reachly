//! 签名 DTLS 指纹的门面级测试：真实进程内信令服务器 + fake 媒体传输。
//!
//! 受控端在 offer 里签名，控端验签并把公钥派生出的设备 ID 与用户输入的目标比对；
//! 建连后再用传输层报告的对端证书指纹核对。这里用一个「脚本化受控端」直接往信令
//! 里塞各种构造过的 offer，覆盖真受控端门面不会产出的恶意输入；另用一个 fake 媒体
//! 后端覆盖受控端自己拿不到 SDP 指纹、以及建连后证书指纹不一致的路径。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use reachly_protocol::identity::{DeviceIdentity, derive_device_id};
use reachly_protocol::messages::{
    AuthChallenge, AuthResponse, AuthResult, Envelope, SdpType, SessionDescription, envelope::Body,
};
use reachly_protocol::sdp_ext::{append_attributes, fingerprint_of_sdp, sign_payload};
use reachly_session::{
    AgentSession, ClipEndpoints, ClipReceiver, ClipSender, ControllerSession, CtrlEndpoints,
    CtrlReceiver, CtrlSender, IceConfig, MediaBackend, MediaHandle, SessionConfig, SessionError,
    StatsSource,
};
use reachly_signaling::SignalingClient;
use reachly_signaling_server::hub::Hub;
use reachly_signaling_server::router;
use reachly_signaling_server::ws::AppState;
use reachly_transport::{
    LocalCandidate, Transport, TransportError, TransportEvent, TransportStats, VideoReceiver,
};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};

const PASSWORD: &str = "pass1234";
const AGENT_SEED: u8 = 61;
const OTHER_SEED: u8 = 62;

/// 受控端 offer 里声明的 DTLS 指纹（SHA-256，32 字节）。
const FINGERPRINT: &str = "AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89";
/// 另一张证书的指纹，用于伪造/篡改。
const OTHER_FINGERPRINT: &str = "12:34:56:78:90:12:34:56:78:90:12:34:56:78:90:12:34:56:78:90:12:34:56:78:90:12:34:56:78:90:12:34";

fn test_config() -> SessionConfig {
    SessionConfig {
        handshake_timeout: Duration::from_secs(2),
        connect_timeout: Duration::from_secs(2),
        ..SessionConfig::default()
    }
}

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

/// 带一条真实 `a=fingerprint:sha-256` 行的 SDP。
fn sdp_with(fingerprint: &str) -> String {
    format!(
        "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=fingerprint:sha-256 {fingerprint}\r\n"
    )
}

/// 模拟真受控端：用自己的身份签 `session_id || 0x00 || fingerprint` 并追加属性。
fn signed_offer(identity: &DeviceIdentity, session_id: &str, fingerprint: &str) -> String {
    let signature = identity.sign(&sign_payload(session_id, fingerprint));
    append_attributes(&sdp_with(fingerprint), &signature, &identity.public_key())
}

/// 发出一次 `AuthResult{ok:true}` 之后直接送 offer 的脚本化受控端。
///
/// 它注册成 `identity` 对应设备，但不跑媒体：测试用它控制「控端会收到的 SDP」。
struct ScriptedAgent {
    client: SignalingClient,
    incoming: mpsc::Receiver<Envelope>,
}

impl ScriptedAgent {
    async fn register(url: &str, identity: &DeviceIdentity) -> Self {
        let (client, mut incoming) = SignalingClient::connect(url)
            .await
            .expect("the scripted agent connects");
        client
            .register(identity)
            .expect("the scripted agent registers");
        match recv(&mut incoming).await.body {
            Some(Body::RegisterResponse(response)) => assert!(response.ok, "registration fails"),
            other => panic!("expected RegisterResponse, got {other:?}"),
        }
        Self { client, incoming }
    }

    /// 走完挑战与鉴权，把 `offer(session_id)` 构造的 offer 发给控端。
    async fn send_offer(&mut self, offer: impl FnOnce(&str) -> String) {
        let session_id = match recv(&mut self.incoming).await.body {
            Some(Body::AuthChallenge(AuthChallenge { session_id, .. })) => session_id,
            other => panic!("expected AuthChallenge, got {other:?}"),
        };
        match recv(&mut self.incoming).await.body {
            Some(Body::AuthResponse(AuthResponse {
                session_id: answered,
                ..
            })) => assert_eq!(answered, session_id, "the controller answers this session"),
            other => panic!("expected AuthResponse, got {other:?}"),
        }

        self.client
            .send(Envelope::new(
                Body::AuthResult(AuthResult {
                    session_id: session_id.clone(),
                    ok: true,
                    error: String::new(),
                }),
                1,
            ))
            .expect("the auth result is queued");
        self.client
            .send(Envelope::new(
                Body::SessionDescription(SessionDescription {
                    session_id: session_id.clone(),
                    sdp_type: SdpType::Offer as i32,
                    sdp: offer(&session_id),
                }),
                2,
            ))
            .expect("the offer is queued");
    }
}

async fn recv(incoming: &mut mpsc::Receiver<Envelope>) -> Envelope {
    tokio::time::timeout(Duration::from_secs(2), incoming.recv())
        .await
        .expect("a signaling message arrives within the test budget")
        .expect("the signaling connection stays open")
}

/// Read signaling messages until the controller's `Abort`; answers/candidates on the way are
/// normal traffic and are skipped.
async fn recv_abort(incoming: &mut mpsc::Receiver<Envelope>) -> reachly_protocol::messages::Abort {
    loop {
        match recv(incoming).await.body {
            Some(Body::Abort(abort)) => return abort,
            Some(Body::SessionDescription(_))
            | Some(Body::IceCandidate(_))
            | Some(Body::TurnCredentials(_)) => continue,
            other => panic!("expected an Abort eventually, got {other:?}"),
        }
    }
}

/// 门面测试用的最小 fake 媒体后端：不需要 ctrl/clip 通道，只要能把协商走完。
struct FakeMedia {
    /// `create_offerer` 交回的 offer；受控端门面会尝试给它签名。
    agent_offer: String,
    /// `create_answerer` 建出的传输在建连后报告的远端指纹。
    remote_fingerprint: Option<String>,
    /// 控端 fake 传输接受 offer 的次数。
    offers_accepted: Arc<AtomicUsize>,
    /// 任何一条 fake 传输被 `close` 的次数。
    closes: Arc<AtomicUsize>,
}

impl FakeMedia {
    fn controller(remote_fingerprint: Option<&str>) -> Self {
        Self {
            agent_offer: sdp_with(FINGERPRINT),
            remote_fingerprint: remote_fingerprint.map(str::to_owned),
            offers_accepted: Arc::new(AtomicUsize::new(0)),
            closes: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn agent(agent_offer: String) -> Self {
        Self {
            agent_offer,
            remote_fingerprint: Some(FINGERPRINT.to_owned()),
            offers_accepted: Arc::new(AtomicUsize::new(0)),
            closes: Arc::new(AtomicUsize::new(0)),
        }
    }
}

struct FakeTransport {
    agent_offer: String,
    remote_fingerprint: Option<String>,
    events: broadcast::Sender<TransportEvent>,
    offers_accepted: Arc<AtomicUsize>,
    closes: Arc<AtomicUsize>,
}

impl FakeTransport {
    fn report_connected(&self) {
        let _ = self.events.send(TransportEvent::Connected);
    }
}

#[async_trait::async_trait]
impl Transport for FakeTransport {
    async fn create_offer(&self) -> Result<String, TransportError> {
        self.create_offer_trickle().await
    }

    async fn create_offer_trickle(&self) -> Result<String, TransportError> {
        Ok(self.agent_offer.clone())
    }

    async fn accept_offer(&self, sdp: &str) -> Result<String, TransportError> {
        self.accept_offer_trickle(sdp).await
    }

    async fn accept_offer_trickle(&self, _sdp: &str) -> Result<String, TransportError> {
        self.offers_accepted.fetch_add(1, Ordering::Relaxed);
        self.report_connected();
        Ok("v=0 fake-controller-answer".to_owned())
    }

    async fn accept_answer(&self, _sdp: &str) -> Result<(), TransportError> {
        self.report_connected();
        Ok(())
    }

    async fn add_remote_candidate(
        &self,
        _candidate: &LocalCandidate,
    ) -> Result<(), TransportError> {
        Ok(())
    }

    async fn add_remote_candidate_str(
        &self,
        _candidate: &str,
        _mid: Option<&str>,
        _mline_index: Option<u16>,
    ) -> Result<(), TransportError> {
        Ok(())
    }

    async fn ice_restart(&self) -> Result<String, TransportError> {
        Ok(self.agent_offer.clone())
    }

    async fn remote_fingerprint(&self) -> Result<Option<String>, TransportError> {
        Ok(self.remote_fingerprint.clone())
    }

    fn events(&self) -> broadcast::Receiver<TransportEvent> {
        self.events.subscribe()
    }

    async fn close(&self) -> Result<(), TransportError> {
        self.closes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

struct NoCtrl;

impl CtrlEndpoints for NoCtrl {
    fn ctrl_sender(&self) -> Option<CtrlSender> {
        None
    }

    fn take_ctrl_receiver(&self) -> Option<CtrlReceiver> {
        None
    }
}

struct NoClip;

impl ClipEndpoints for NoClip {
    fn clip_sender(&self) -> Option<ClipSender> {
        None
    }

    fn take_clip_receiver(&self) -> Option<ClipReceiver> {
        None
    }
}

struct NoStats;

#[async_trait::async_trait]
impl StatsSource for NoStats {
    async fn stats(&self) -> Result<TransportStats, TransportError> {
        Ok(TransportStats::default())
    }
}

#[async_trait::async_trait]
impl MediaBackend for FakeMedia {
    async fn create_offerer(&self, _ice: IceConfig) -> Result<MediaHandle, SessionError> {
        let transport = Arc::new(FakeTransport {
            agent_offer: self.agent_offer.clone(),
            remote_fingerprint: self.remote_fingerprint.clone(),
            events: broadcast::channel(8).0,
            offers_accepted: Arc::clone(&self.offers_accepted),
            closes: Arc::clone(&self.closes),
        });
        let transport: Arc<dyn Transport> = transport;
        Ok(MediaHandle {
            transport,
            video_sender: None,
            ctrl: Arc::new(NoCtrl),
            clip: Arc::new(NoClip),
            stats: Arc::new(NoStats),
        })
    }

    async fn create_answerer(&self, _ice: IceConfig) -> Result<MediaHandle, SessionError> {
        let transport = Arc::new(FakeTransport {
            agent_offer: self.agent_offer.clone(),
            remote_fingerprint: self.remote_fingerprint.clone(),
            events: broadcast::channel(8).0,
            offers_accepted: Arc::clone(&self.offers_accepted),
            closes: Arc::clone(&self.closes),
        });
        let transport: Arc<dyn Transport> = transport;
        Ok(MediaHandle {
            transport,
            video_sender: None,
            ctrl: Arc::new(NoCtrl),
            clip: Arc::new(NoClip),
            stats: Arc::new(NoStats),
        })
    }

    fn take_video_receiver(&self) -> Option<VideoReceiver> {
        None
    }
}

/// 起一个注册好的脚本化受控端，并交出目标设备 ID 与控端。
async fn scripted_pair(
    remote_fingerprint: Option<&str>,
) -> (
    String,
    ScriptedAgent,
    ControllerSession,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
) {
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([AGENT_SEED; 32]);
    let target = identity.device_id().as_str().to_owned();
    let agent = ScriptedAgent::register(&url, &identity).await;

    let media = FakeMedia::controller(remote_fingerprint);
    let offers_accepted = Arc::clone(&media.offers_accepted);
    let closes = Arc::clone(&media.closes);
    let controller =
        ControllerSession::connect_with(&url, &target, PASSWORD, Arc::new(media), test_config())
            .await
            .expect("the controller connects");
    (target, agent, controller, offers_accepted, closes)
}

#[tokio::test]
async fn a_correctly_signed_offer_is_accepted() {
    let (target, mut agent, mut controller, offers_accepted, closes) =
        scripted_pair(Some(FINGERPRINT)).await;
    let identity = DeviceIdentity::from_seed([AGENT_SEED; 32]);
    assert_eq!(identity.device_id().as_str(), target);

    let ((), negotiated) = tokio::join!(
        agent.send_offer(|session_id| signed_offer(&identity, session_id, FINGERPRINT)),
        controller.negotiate(),
    );
    negotiated.expect("a correctly signed, matching offer must be accepted");
    assert_eq!(
        offers_accepted.load(Ordering::Relaxed),
        1,
        "the controller applies the verified offer exactly once"
    );
    assert_eq!(
        closes.load(Ordering::Relaxed),
        0,
        "a matching remote fingerprint must not close the transport"
    );
    assert!(
        controller.session_id().is_some(),
        "a negotiated session knows its session id"
    );
}

#[tokio::test]
async fn a_tampered_sdp_fingerprint_is_rejected() {
    let (target, mut agent, mut controller, offers_accepted, _closes) =
        scripted_pair(Some(FINGERPRINT)).await;
    let identity = DeviceIdentity::from_seed([AGENT_SEED; 32]);
    assert_eq!(identity.device_id().as_str(), target);

    let ((), negotiated) = tokio::join!(
        agent.send_offer(|session_id| {
            let signed = signed_offer(&identity, session_id, FINGERPRINT);
            signed.replacen(FINGERPRINT, OTHER_FINGERPRINT, 1)
        }),
        controller.negotiate(),
    );
    let error = negotiated.expect_err("swapping the signed fingerprint must abort the session");
    assert!(
        matches!(error, SessionError::FingerprintRejected { .. }),
        "a tampered fingerprint must be FingerprintRejected, got {error:?}"
    );
    assert_eq!(
        offers_accepted.load(Ordering::Relaxed),
        0,
        "the tampered offer must never reach the transport"
    );
}

#[tokio::test]
async fn a_signature_made_with_another_key_is_rejected() {
    let (target, mut agent, mut controller, offers_accepted, _closes) =
        scripted_pair(Some(FINGERPRINT)).await;
    let target_identity = DeviceIdentity::from_seed([AGENT_SEED; 32]);
    assert_eq!(target_identity.device_id().as_str(), target);
    let other = DeviceIdentity::from_seed([OTHER_SEED; 32]);

    let ((), negotiated) = tokio::join!(
        agent.send_offer(|session_id| {
            // The offer claims the target's key, but the signature was made by another key.
            let signature = other.sign(&sign_payload(session_id, FINGERPRINT));
            append_attributes(
                &sdp_with(FINGERPRINT),
                &signature,
                &target_identity.public_key(),
            )
        }),
        controller.negotiate(),
    );
    let error = negotiated.expect_err("a signature from another key must abort the session");
    assert!(
        matches!(error, SessionError::FingerprintRejected { .. }),
        "got {error:?}"
    );
    assert_eq!(offers_accepted.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_public_key_for_another_device_id_is_rejected() {
    let (target, mut agent, mut controller, offers_accepted, _closes) =
        scripted_pair(Some(FINGERPRINT)).await;
    let other = DeviceIdentity::from_seed([OTHER_SEED; 32]);
    assert_ne!(
        other.device_id().as_str(),
        target,
        "the fixture keys must derive different device ids"
    );
    assert_eq!(
        derive_device_id(&other.public_key()).as_str(),
        other.device_id().as_str(),
        "the helper used by the verifier derives the same id"
    );

    let ((), negotiated) = tokio::join!(
        agent.send_offer(|session_id| {
            // A perfectly valid signature, but by a device other than the configured target.
            signed_offer(&other, session_id, FINGERPRINT)
        }),
        controller.negotiate(),
    );
    let error = negotiated.expect_err("a key for another device id must abort the session");
    assert!(
        matches!(error, SessionError::FingerprintRejected { .. }),
        "got {error:?}"
    );
    assert_eq!(offers_accepted.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn an_offer_without_signature_attributes_is_rejected() {
    let (_target, mut agent, mut controller, offers_accepted, _closes) =
        scripted_pair(Some(FINGERPRINT)).await;

    let ((), negotiated) = tokio::join!(
        agent.send_offer(|_session_id| sdp_with(FINGERPRINT)),
        controller.negotiate(),
    );
    let error = negotiated.expect_err("an unsigned offer must abort the session");
    assert!(
        matches!(error, SessionError::FingerprintRejected { .. }),
        "a missing signature must never fall back to accepting the offer, got {error:?}"
    );
    assert_eq!(offers_accepted.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_post_connect_fingerprint_mismatch_closes_the_transport() {
    // The signed SDP says FINGERPRINT, but DTLS actually presents OTHER_FINGERPRINT.
    let (_target, mut agent, mut controller, offers_accepted, closes) =
        scripted_pair(Some(OTHER_FINGERPRINT)).await;
    let identity = DeviceIdentity::from_seed([AGENT_SEED; 32]);

    let ((), negotiated) = tokio::join!(
        agent.send_offer(|session_id| signed_offer(&identity, session_id, FINGERPRINT)),
        controller.negotiate(),
    );
    let error = negotiated.expect_err("a mismatching DTLS certificate must abort the session");
    assert!(
        matches!(error, SessionError::FingerprintMismatch { .. }),
        "a verified signature over a different certificate is FingerprintMismatch, got {error:?}"
    );
    assert_eq!(
        offers_accepted.load(Ordering::Relaxed),
        1,
        "the signed offer itself is valid and applied before the DTLS check"
    );
    assert_eq!(
        closes.load(Ordering::Relaxed),
        1,
        "the controller must close the transport whose certificate does not match"
    );
}

#[tokio::test]
async fn a_missing_remote_fingerprint_after_connect_is_a_mismatch() {
    // The transport cannot report the peer certificate: identity cannot be confirmed, so
    // the session must fail closed instead of treating "unknown" as "matches".
    let (_target, mut agent, mut controller, _offers_accepted, closes) = scripted_pair(None).await;
    let identity = DeviceIdentity::from_seed([AGENT_SEED; 32]);

    let ((), negotiated) = tokio::join!(
        agent.send_offer(|session_id| signed_offer(&identity, session_id, FINGERPRINT)),
        controller.negotiate(),
    );
    let error = negotiated.expect_err("an unverifiable DTLS certificate must abort the session");
    assert!(
        matches!(error, SessionError::FingerprintMismatch { .. }),
        "a missing remote fingerprint is FingerprintMismatch, got {error:?}"
    );
    assert_eq!(
        closes.load(Ordering::Relaxed),
        1,
        "the controller closes the transport when it cannot confirm the certificate"
    );
}

#[tokio::test]
async fn an_agent_that_cannot_find_a_fingerprint_never_sends_an_offer() {
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([AGENT_SEED; 32]);
    let target = identity.device_id().as_str().to_owned();
    let agent_media = FakeMedia::agent("v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\n".to_owned());
    let controller_media = FakeMedia::controller(Some(FINGERPRINT));
    let offers_accepted = Arc::clone(&controller_media.offers_accepted);
    // The agent fails as soon as it creates the SDP; a short handshake budget keeps the
    // controller's wait for an offer that will never come cheap.
    let config = SessionConfig {
        handshake_timeout: Duration::from_millis(300),
        connect_timeout: Duration::from_secs(1),
        ..SessionConfig::default()
    };

    let mut agent = AgentSession::register_with(
        &url,
        identity,
        PASSWORD,
        Arc::new(agent_media),
        config.clone(),
    )
    .await
    .expect("the agent registers");
    let mut controller = ControllerSession::connect_with(
        &url,
        &target,
        PASSWORD,
        Arc::new(controller_media),
        config,
    )
    .await
    .expect("the controller connects");

    let (accepted, negotiated) = tokio::join!(agent.accept_one(), controller.negotiate());
    let error = match accepted {
        Err(error) => error,
        Ok(_) => panic!("an offer without a fingerprint must fail the session"),
    };
    assert!(
        matches!(error, SessionError::FingerprintRejected { .. }),
        "the agent must fail with a typed error, got {error:?}"
    );
    assert!(
        negotiated.is_err(),
        "the controller can never accept a session whose offer was never sent"
    );
    assert_eq!(
        offers_accepted.load(Ordering::Relaxed),
        0,
        "no offer may reach the controller's transport"
    );
}

/// `fingerprint_of_sdp` 的本地用法，确保测试构造的 SDP 形状与协议 helper 一致。
#[test]
fn the_fixture_sdp_carries_the_expected_fingerprint() {
    assert_eq!(
        fingerprint_of_sdp(&sdp_with(FINGERPRINT)).as_deref(),
        Some(FINGERPRINT)
    );
}

#[tokio::test]
async fn a_normal_end_aborts_the_negotiated_session_exactly_once() {
    // The controller tells the agent it is leaving on a graceful end (window closed / user stop /
    // shell `stop`); the agent's ICE pump uses that to close the media transport instead of
    // waiting out the ICE-restart teardown.
    let (_target, mut agent, mut controller, _offers_accepted, _closes) =
        scripted_pair(Some(FINGERPRINT)).await;
    let identity = DeviceIdentity::from_seed([AGENT_SEED; 32]);

    let ((), negotiated) = tokio::join!(
        agent.send_offer(|session_id| signed_offer(&identity, session_id, FINGERPRINT)),
        controller.negotiate(),
    );
    negotiated.expect("the session negotiates");
    let session_id = controller
        .session_id()
        .expect("the negotiated session has an id")
        .to_owned();

    controller
        .abort()
        .await
        .expect("queueing the Abort succeeds");

    let abort = recv_abort(&mut agent.incoming).await;
    assert_eq!(
        abort.session_id, session_id,
        "the Abort names the session the controller is leaving"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(150), agent.incoming.recv())
            .await
            .is_err(),
        "one normal close sends exactly one Abort, not a stream of them"
    );
}

#[tokio::test]
async fn abort_without_a_session_sends_nothing() {
    // A failed connect (or a handshake that never started) must not put an Abort on the wire:
    // `run` only calls `abort` on its normal end paths.
    let url = spawn_server().await;
    let identity = DeviceIdentity::from_seed([AGENT_SEED; 32]);
    let target = identity.device_id().as_str().to_owned();
    let mut agent = ScriptedAgent::register(&url, &identity).await;
    let controller = ControllerSession::connect_with(
        &url,
        &target,
        "wrong-password",
        Arc::new(FakeMedia::controller(Some(FINGERPRINT))),
        test_config(),
    )
    .await
    .expect("the controller opens a signaling connection");
    assert!(
        controller.session_id().is_none(),
        "no ConnectRequest has been sent yet, so no session exists"
    );

    controller
        .abort()
        .await
        .expect("an unknown session id is an idempotent no-op");
    assert!(
        tokio::time::timeout(Duration::from_millis(150), agent.incoming.recv())
            .await
            .is_err(),
        "a failed connect must not send an Abort"
    );
}
