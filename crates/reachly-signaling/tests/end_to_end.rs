//! 端到端链路测试：受控端注册 → 控端发起连接 → 挑战 → 证明 → 结果 → SDP 双向转发。
//!
//! 控端刻意**不注册**：服务端把第一条非注册消息当作 controller 绑定，角色首次确定后
//! 不可切换；先注册会让连接以 agent 身份定死，随后的 `ConnectRequest` 会被拒绝。

use std::time::Duration;

use reachly_protocol::identity::{DeviceIdentity, auth_proof, verify_auth_proof};
use reachly_protocol::messages::{
    Abort, AuthResponse, AuthResult, ConnectRequest, Envelope, SdpType, SessionDescription,
    envelope::Body,
};
use reachly_signaling::SignalingClient;
use reachly_signaling_server::hub::Hub;
use reachly_signaling_server::router;
use reachly_signaling_server::ws::AppState;
use tokio::net::TcpListener;
use tokio::sync::mpsc::Receiver;

/// 受控端持有的真实密码；服务端不接触它，只转发挑战、证明与结果。
const PASSWORD: &[u8] = b"pass1234";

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

async fn recv(rx: &mut Receiver<Envelope>, what: &str) -> Envelope {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
        .unwrap_or_else(|| panic!("channel closed while waiting for {what}"))
}

/// 打开一条已注册的受控端连接，返回客户端、入站通道与它申报的设备 ID。
async fn online_agent(url: &str, seed: [u8; 32]) -> (SignalingClient, Receiver<Envelope>, String) {
    let identity = DeviceIdentity::from_seed(seed);
    let (agent, mut incoming) = SignalingClient::connect(url).await.expect("agent connect");
    agent.register(&identity).expect("agent register");
    let reply = recv(&mut incoming, "agent register response").await;
    let Some(Body::RegisterResponse(response)) = reply.body else {
        panic!("expected RegisterResponse");
    };
    assert!(response.ok, "registration failed: {}", response.error);
    let device_id = identity.device_id().as_str().to_string();
    (agent, incoming, device_id)
}

/// 打开一条控端连接（不注册）并向目标设备发起会话，返回客户端、入站通道与会话 ID。
async fn open_session(
    url: &str,
    target: &str,
    nonce: &[u8],
) -> (SignalingClient, Receiver<Envelope>, String) {
    let (controller, mut incoming) = SignalingClient::connect(url).await.expect("ctrl connect");
    controller
        .send(Envelope::new(
            Body::ConnectRequest(ConnectRequest {
                target_device_id: target.to_string(),
                nonce: nonce.to_vec(),
            }),
            1,
        ))
        .expect("send connect request");

    let reply = recv(&mut incoming, "connect response").await;
    let Some(Body::ConnectResponse(response)) = reply.body else {
        panic!("expected ConnectResponse");
    };
    assert!(response.ok, "connect failed: {}", response.error);
    (controller, incoming, response.session_id)
}

#[tokio::test]
async fn full_handshake_from_connect_to_sdp_relay() {
    let url = spawn_server().await;

    let (agent, mut agent_in, device_id) = online_agent(&url, [11u8; 32]).await;
    let nonce = b"nonce-x".to_vec();
    let (controller, mut ctrl_in, session_id) = open_session(&url, &device_id, &nonce).await;

    // 受控端先拿到挑战；控端发起连接时用的 nonce 必须原样出现在挑战里——
    // 控端要靠它自己算证明，服务端不下发任何密码材料。
    let challenge = recv(&mut agent_in, "auth challenge").await;
    let Some(Body::AuthChallenge(challenge)) = challenge.body else {
        panic!("expected AuthChallenge");
    };
    assert_eq!(challenge.nonce, nonce);
    assert_eq!(challenge.session_id, session_id);

    let proof = auth_proof(PASSWORD, &session_id, &challenge.nonce)
        .expect("proof")
        .to_vec();
    controller
        .send(Envelope::new(
            Body::AuthResponse(AuthResponse {
                session_id: session_id.clone(),
                proof: proof.clone(),
            }),
            2,
        ))
        .expect("send proof");

    // 证明由服务端原样转发给受控端，受控端用一个真实密码校验。
    let forwarded = recv(&mut agent_in, "forwarded proof").await;
    let Some(Body::AuthResponse(forwarded_proof)) = forwarded.body else {
        panic!("expected AuthResponse");
    };
    assert_eq!(forwarded_proof.session_id, session_id);
    assert_eq!(forwarded_proof.proof, proof);
    let verified = verify_auth_proof(
        PASSWORD,
        &session_id,
        &challenge.nonce,
        &forwarded_proof.proof,
    );
    assert!(verified, "correct password must verify");

    agent
        .send(Envelope::new(
            Body::AuthResult(AuthResult {
                session_id: session_id.clone(),
                ok: verified,
                error: String::new(),
            }),
            3,
        ))
        .expect("send auth result");

    let result = recv(&mut ctrl_in, "auth result").await;
    let Some(Body::AuthResult(result)) = result.body else {
        panic!("expected AuthResult");
    };
    assert!(result.ok, "controller must learn auth succeeded");
    assert_eq!(result.session_id, session_id);

    // 鉴权通过后会话才允许转发 SDP：offer 下行、answer 上行。
    controller
        .send(Envelope::new(
            Body::SessionDescription(SessionDescription {
                session_id: session_id.clone(),
                sdp_type: SdpType::Offer as i32,
                sdp: "v=0\r\n".to_string(),
            }),
            4,
        ))
        .expect("send offer");

    let offer = recv(&mut agent_in, "relayed offer").await;
    let Some(Body::SessionDescription(offer)) = offer.body else {
        panic!("expected SessionDescription");
    };
    assert_eq!(offer.session_id, session_id);
    assert_eq!(offer.sdp_type, SdpType::Offer as i32);
    assert_eq!(offer.sdp, "v=0\r\n");

    agent
        .send(Envelope::new(
            Body::SessionDescription(SessionDescription {
                session_id: session_id.clone(),
                sdp_type: SdpType::Answer as i32,
                sdp: "v=0\r\nanswer".to_string(),
            }),
            5,
        ))
        .expect("send answer");

    let answer = recv(&mut ctrl_in, "relayed answer").await;
    let Some(Body::SessionDescription(answer)) = answer.body else {
        panic!("expected SessionDescription");
    };
    assert_eq!(answer.session_id, session_id);
    assert_eq!(answer.sdp_type, SdpType::Answer as i32);
    assert_eq!(answer.sdp, "v=0\r\nanswer");
}

#[tokio::test]
async fn wrong_password_keeps_session_unauthorized() {
    let url = spawn_server().await;

    let (agent, mut agent_in, device_id) = online_agent(&url, [12u8; 32]).await;
    let nonce = b"nonce-y".to_vec();
    let (controller, mut ctrl_in, session_id) = open_session(&url, &device_id, &nonce).await;

    let challenge = recv(&mut agent_in, "auth challenge").await;
    let Some(Body::AuthChallenge(challenge)) = challenge.body else {
        panic!("expected AuthChallenge");
    };
    assert_eq!(challenge.session_id, session_id);

    let bad_proof = auth_proof(b"wrongpass", &session_id, &challenge.nonce)
        .expect("proof")
        .to_vec();
    controller
        .send(Envelope::new(
            Body::AuthResponse(AuthResponse {
                session_id: session_id.clone(),
                proof: bad_proof.clone(),
            }),
            2,
        ))
        .expect("send bad proof");

    let forwarded = recv(&mut agent_in, "forwarded bad proof").await;
    let Some(Body::AuthResponse(forwarded_proof)) = forwarded.body else {
        panic!("expected AuthResponse");
    };
    assert_eq!(
        forwarded_proof.proof, bad_proof,
        "the server must relay the proof verbatim, never rewrite it"
    );
    let verified = verify_auth_proof(
        PASSWORD,
        &session_id,
        &challenge.nonce,
        &forwarded_proof.proof,
    );
    assert!(!verified, "wrong password must not verify");

    agent
        .send(Envelope::new(
            Body::AuthResult(AuthResult {
                session_id: session_id.clone(),
                ok: verified,
                error: "password does not match".to_string(),
            }),
            3,
        ))
        .expect("send failed auth result");

    let result = recv(&mut ctrl_in, "auth result").await;
    let Some(Body::AuthResult(result)) = result.body else {
        panic!("expected AuthResult");
    };
    assert!(!result.ok, "controller must learn auth failed");
    assert_eq!(result.session_id, session_id);

    // 未鉴权的会话不得转发 SDP。服务端按连接顺序处理消息，因此紧随其后的 `Abort`
    // 一定是受控端收到的下一条消息——用这个哨兵证明 offer 确实被丢弃，而不是靠
    // 「等一小会看有没有消息」的竞态判断。
    controller
        .send(Envelope::new(
            Body::SessionDescription(SessionDescription {
                session_id: session_id.clone(),
                sdp_type: SdpType::Offer as i32,
                sdp: "v=0\r\nmust-not-be-relayed".to_string(),
            }),
            4,
        ))
        .expect("send unauthorized offer");
    controller
        .send(Envelope::new(
            Body::Abort(Abort {
                session_id: session_id.clone(),
                reason: "test-over".to_string(),
            }),
            5,
        ))
        .expect("send abort sentinel");

    let sentinel = recv(&mut agent_in, "abort sentinel").await;
    match sentinel.body {
        Some(Body::Abort(abort)) => assert_eq!(abort.session_id, session_id),
        other => panic!("unauthorized SDP must not be relayed, agent received {other:?}"),
    }
}
