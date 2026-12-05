//! 信令服务端 TURN 短期凭据签发（coturn `use-auth-secret` REST 方案）的集成测试。
//!
//! 凭据由 Hub 在 `AuthResult { ok: true }` 之后主动下推，不经过 WebSocket 层，
//! 因此这里直接驱动 `Hub` 与 mpsc 通道，聚焦「签发时机、对象、内容」。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use reachly_protocol::messages::{
    AuthResult, ConnectRequest, Envelope, TurnCredentials, envelope::Body,
};
use reachly_signaling_server::config::TurnConfig;
use reachly_signaling_server::hub::{Hub, Peer};
use sha1::Sha1;
use tokio::sync::mpsc;

const SECRET: &str = "m5-turn-test-secret-9f2c";

fn turn_config(ttl: Duration) -> TurnConfig {
    TurnConfig::new(
        SECRET.to_string(),
        vec!["turn:turn.example.test:3478".to_string()],
        ttl,
    )
}

async fn online_agent(hub: &Hub, device_id: &str, conn: u64) -> mpsc::Receiver<Envelope> {
    let (tx, rx) = mpsc::channel(8);
    hub.register_agent(device_id.to_string(), conn, tx)
        .await
        .expect("register agent");
    rx
}

async fn online_controller(hub: &Hub, conn: u64) -> mpsc::Receiver<Envelope> {
    let (tx, rx) = mpsc::channel(8);
    hub.bind_controller(conn, tx).await;
    rx
}

/// 由 controller 连接 `conn` 向 `target` 发起会话，返回会话 ID。
async fn open_session(
    hub: &Hub,
    conn: u64,
    ctrl_rx: &mut mpsc::Receiver<Envelope>,
    target: &str,
) -> String {
    hub.handle(
        &Peer::Controller(conn),
        Envelope::new(
            Body::ConnectRequest(ConnectRequest {
                target_device_id: target.to_string(),
                nonce: b"turn-nonce".to_vec(),
            }),
            1,
        ),
    )
    .await
    .expect("connect request");
    let response = ctrl_rx.recv().await.expect("connect response");
    let Some(Body::ConnectResponse(response)) = response.body else {
        panic!("expected ConnectResponse");
    };
    assert!(response.ok, "connect failed: {}", response.error);
    response.session_id
}

async fn authorize(hub: &Hub, device_id: &str, session_id: &str, ok: bool) {
    hub.handle(
        &Peer::Agent(device_id.to_string()),
        Envelope::new(
            Body::AuthResult(AuthResult {
                session_id: session_id.to_string(),
                ok,
                error: if ok {
                    String::new()
                } else {
                    "bad password".to_string()
                },
            }),
            2,
        ),
    )
    .await
    .expect("auth result");
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock is after epoch")
        .as_secs()
}

fn expect_credentials(envelope: Envelope, peer: &str) -> TurnCredentials {
    let Some(Body::TurnCredentials(credentials)) = envelope.body else {
        panic!("expected TurnCredentials for {peer}");
    };
    credentials
}

/// 独立于实现重算 coturn REST 密码，避免测试只是重复实现里的算法。
fn expected_password(secret: &str, username: &str) -> String {
    let mut mac = Hmac::<Sha1>::new_from_slice(secret.as_bytes()).expect("hmac accepts any key");
    mac.update(username.as_bytes());
    base64_encode(&mac.finalize().into_bytes())
}

fn base64_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(ALPHABET[((triple >> 18) & 0x3f) as usize]));
        out.push(char::from(ALPHABET[((triple >> 12) & 0x3f) as usize]));
        out.push(if chunk.len() > 1 {
            char::from(ALPHABET[((triple >> 6) & 0x3f) as usize])
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            char::from(ALPHABET[(triple & 0x3f) as usize])
        } else {
            '='
        });
    }
    out
}

fn expiry_and_label(username: &str) -> (u64, &str) {
    let (expiry, label) = username
        .split_once(':')
        .expect("username must be expiry:label");
    (expiry.parse().expect("expiry is unix seconds"), label)
}

#[tokio::test]
async fn authorized_session_sends_exactly_one_credential_to_each_peer() {
    let ttl = Duration::from_secs(600);
    let hub = Hub::with_turn(turn_config(ttl));
    let mut agent_rx = online_agent(&hub, "111111111", 1).await;
    let mut ctrl_rx = online_controller(&hub, 1).await;

    let session_id = open_session(&hub, 1, &mut ctrl_rx, "111111111").await;
    let challenge = agent_rx.recv().await.expect("agent challenge");
    let Some(Body::AuthChallenge(challenge)) = challenge.body else {
        panic!("expected AuthChallenge");
    };
    assert_eq!(challenge.session_id, session_id);

    assert!(
        agent_rx.try_recv().is_err(),
        "credentials must not be sent before auth"
    );
    assert!(
        ctrl_rx.try_recv().is_err(),
        "credentials must not be sent before auth"
    );

    let before = unix_now();
    authorize(&hub, "111111111", &session_id, true).await;
    let after = unix_now();

    let result = ctrl_rx.recv().await.expect("controller auth result");
    let Some(Body::AuthResult(result)) = result.body else {
        panic!("expected AuthResult");
    };
    assert!(result.ok);

    let controller_credentials = expect_credentials(
        ctrl_rx.recv().await.expect("controller credentials"),
        "controller",
    );
    assert!(
        ctrl_rx.try_recv().is_err(),
        "controller must receive exactly one TurnCredentials"
    );

    let agent_credentials =
        expect_credentials(agent_rx.recv().await.expect("agent credentials"), "agent");
    assert!(
        agent_rx.try_recv().is_err(),
        "agent must receive exactly one TurnCredentials"
    );

    assert_ne!(
        controller_credentials.username, agent_credentials.username,
        "role labels must distinguish the two peers"
    );

    for (credentials, role) in [
        (&controller_credentials, "controller"),
        (&agent_credentials, "agent"),
    ] {
        let (expiry, label) = expiry_and_label(&credentials.username);
        assert_eq!(label, format!("{session_id}:{role}"));
        assert_eq!(credentials.ttl_seconds, 600);
        assert!(
            expiry >= before + 600 && expiry <= after + 600,
            "expiry {expiry} must be approximately now + ttl (window {before}..{after})"
        );
        assert_eq!(
            credentials.password,
            expected_password(SECRET, &credentials.username),
            "password must be base64(HMAC-SHA1(secret, username))"
        );
    }
}

#[tokio::test]
async fn turn_less_hub_sends_no_credentials() {
    let hub = Hub::new();
    let mut agent_rx = online_agent(&hub, "222222222", 1).await;
    let mut ctrl_rx = online_controller(&hub, 1).await;

    let session_id = open_session(&hub, 1, &mut ctrl_rx, "222222222").await;
    let _ = agent_rx.recv().await.expect("agent challenge");
    authorize(&hub, "222222222", &session_id, true).await;

    assert!(
        matches!(
            ctrl_rx.recv().await.expect("auth result").body,
            Some(Body::AuthResult(_))
        ),
        "controller still receives the auth result"
    );
    assert!(
        ctrl_rx.try_recv().is_err(),
        "TURN-less hub must not send credentials to the controller"
    );
    assert!(
        agent_rx.try_recv().is_err(),
        "TURN-less hub must not send credentials to the agent"
    );
}

#[tokio::test]
async fn rejected_auth_sends_no_credentials() {
    let hub = Hub::with_turn(turn_config(Duration::from_secs(600)));
    let mut agent_rx = online_agent(&hub, "333333333", 1).await;
    let mut ctrl_rx = online_controller(&hub, 1).await;

    let session_id = open_session(&hub, 1, &mut ctrl_rx, "333333333").await;
    let _ = agent_rx.recv().await.expect("agent challenge");
    authorize(&hub, "333333333", &session_id, false).await;

    let result = ctrl_rx.recv().await.expect("controller auth result");
    let Some(Body::AuthResult(result)) = result.body else {
        panic!("expected AuthResult");
    };
    assert!(!result.ok);
    assert!(
        ctrl_rx.try_recv().is_err(),
        "rejected auth must not issue controller credentials"
    );
    assert!(
        agent_rx.try_recv().is_err(),
        "rejected auth must not issue agent credentials"
    );
}

#[tokio::test]
async fn duplicate_auth_result_does_not_reissue_credentials() {
    let hub = Hub::with_turn(turn_config(Duration::from_secs(600)));
    let mut agent_rx = online_agent(&hub, "444444444", 1).await;
    let mut ctrl_rx = online_controller(&hub, 1).await;

    let session_id = open_session(&hub, 1, &mut ctrl_rx, "444444444").await;
    let _ = agent_rx.recv().await.expect("agent challenge");
    authorize(&hub, "444444444", &session_id, true).await;
    assert!(matches!(
        ctrl_rx.recv().await.expect("auth result").body,
        Some(Body::AuthResult(_))
    ));
    let _ = ctrl_rx.recv().await.expect("controller credentials");
    let _ = agent_rx.recv().await.expect("agent credentials");

    authorize(&hub, "444444444", &session_id, true).await;
    assert!(
        matches!(
            ctrl_rx.recv().await.expect("duplicate auth result").body,
            Some(Body::AuthResult(_))
        ),
        "duplicate result is still forwarded"
    );
    assert!(
        ctrl_rx.try_recv().is_err(),
        "duplicate ok=true must not reissue controller credentials"
    );
    assert!(
        agent_rx.try_recv().is_err(),
        "duplicate ok=true must not reissue agent credentials"
    );
}

#[test]
fn password_matches_documented_coturn_known_answer_vector() {
    // 固定 secret 与固定 now，使 username 可预测。期望密码由 HMACSHA1 一次性算出：
    // HMAC-SHA1(key="test-secret", msg="1700003600:sess-fixed:controller")，
    // 再做标准 base64；下面同时用 hmac+sha1 独立重算，防止实现与向量一起漂移。
    let config = TurnConfig::new(
        "test-secret".to_string(),
        vec!["turn:turn.example.test:3478".to_string()],
        Duration::from_secs(3600),
    );
    let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let credentials = config.credentials(now, "sess-fixed:controller");

    assert_eq!(
        credentials.username, "1700003600:sess-fixed:controller",
        "username is expiry:label"
    );
    assert_eq!(credentials.password, "vuVjhbeKArmN4L+hPNS3xFtiSoY=");
    assert_eq!(
        credentials.password,
        expected_password("test-secret", &credentials.username)
    );
    assert_eq!(credentials.ttl_seconds, 3600);
}

#[test]
fn debug_does_not_leak_the_secret() {
    let rendered = format!("{:?}", turn_config(Duration::from_secs(60)));
    assert!(
        !rendered.contains(SECRET),
        "secret leaked through Debug: {rendered}"
    );
    assert!(rendered.contains("<redacted>"));
}
