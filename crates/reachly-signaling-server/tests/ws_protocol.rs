use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use reachly_protocol::identity::derive_device_id;
use reachly_protocol::messages::{
    ConnectRequest, Envelope, Heartbeat, RegisterRequest, SdpType, SessionDescription,
    envelope::Body,
};
use reachly_protocol::{decode, encode};
use reachly_signaling_server::hub::{Hub, HubError, Peer};
use reachly_signaling_server::router;
use reachly_signaling_server::ws::AppState;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

async fn spawn_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let app = router(AppState::new(Hub::new()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("server runs");
    });
    format!("ws://{addr}/ws")
}

/// 启动服务端并保留 `Hub` 句柄，便于直接观察断线后的会话状态。
async fn spawn_server_with_hub() -> (String, Arc<Hub>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let state = AppState::new(Hub::new());
    let hub = state.hub.clone();
    let app = router(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("server runs");
    });
    (format!("ws://{addr}/ws"), hub)
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn next_envelope(socket: &mut Socket) -> Envelope {
    let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("must not time out")
        .expect("stream still open")
        .expect("frame is ok");
    match message {
        Message::Binary(bytes) => decode(bytes.as_ref()).expect("decodable envelope"),
        other => panic!("expected binary frame, got {other:?}"),
    }
}

/// 由种子生成互相自洽的 `(Ed25519 公钥, 9 位设备 ID)`。
fn identity(seed: u8) -> ([u8; 32], String) {
    let public_key = [seed; 32];
    let device_id = derive_device_id(&public_key).as_str().to_string();
    (public_key, device_id)
}

async fn connect(url: &str) -> Socket {
    let (socket, _) = tokio_tungstenite::connect_async(url)
        .await
        .expect("connect");
    socket
}

#[tokio::test]
async fn register_over_websocket_succeeds() {
    let url = spawn_server().await;
    let (mut socket, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("connect");

    let (public_key, device_id) = identity(9);
    let request = Envelope::new(
        Body::RegisterRequest(RegisterRequest {
            public_key: public_key.to_vec(),
            device_id,
        }),
        1,
    );
    socket
        .send(Message::Binary(encode(&request).expect("encode").into()))
        .await
        .expect("send");

    let reply = next_envelope(&mut socket).await;
    let Some(Body::RegisterResponse(response)) = reply.body else {
        panic!("expected RegisterResponse");
    };
    assert!(
        response.ok,
        "registration should succeed: {}",
        response.error
    );
}

#[tokio::test]
async fn connection_survives_a_heartbeat() {
    let url = spawn_server().await;
    let (mut socket, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("connect");

    let beat = Envelope::new(Body::Heartbeat(Heartbeat { seq: 1 }), 2);
    socket
        .send(Message::Binary(encode(&beat).expect("encode").into()))
        .await
        .expect("send heartbeat");

    let (public_key, device_id) = identity(1);
    let register = Envelope::new(
        Body::RegisterRequest(RegisterRequest {
            public_key: public_key.to_vec(),
            device_id,
        }),
        3,
    );
    socket
        .send(Message::Binary(encode(&register).expect("encode").into()))
        .await
        .expect("send register");

    let reply = next_envelope(&mut socket).await;
    let Some(Body::RegisterResponse(response)) = reply.body else {
        panic!("expected RegisterResponse");
    };
    assert!(
        response.ok,
        "heartbeat must not consume the agent role: {}",
        response.error
    );
}

#[tokio::test]
async fn register_rejects_device_id_not_matching_public_key() {
    let url = spawn_server().await;
    let mut socket = connect(&url).await;

    let (public_key, _) = identity(7);
    let (_, other_device_id) = identity(8);
    let request = Envelope::new(
        Body::RegisterRequest(RegisterRequest {
            public_key: public_key.to_vec(),
            device_id: other_device_id,
        }),
        1,
    );
    socket
        .send(Message::Binary(encode(&request).expect("encode").into()))
        .await
        .expect("send");

    let reply = next_envelope(&mut socket).await;
    let Some(Body::RegisterResponse(response)) = reply.body else {
        panic!("expected RegisterResponse");
    };
    assert!(
        !response.ok,
        "device id must match the public key, got error: {}",
        response.error
    );
    assert!(
        !response.error.is_empty(),
        "rejection must explain the reason"
    );
}

#[tokio::test]
async fn invalid_frame_keeps_connection_alive() {
    let url = spawn_server().await;
    let mut socket = connect(&url).await;

    socket
        .send(Message::Binary(vec![0xff, 0xff, 0xff].into()))
        .await
        .expect("send garbage");

    let (public_key, device_id) = identity(11);
    let request = Envelope::new(
        Body::RegisterRequest(RegisterRequest {
            public_key: public_key.to_vec(),
            device_id,
        }),
        2,
    );
    socket
        .send(Message::Binary(encode(&request).expect("encode").into()))
        .await
        .expect("send register");

    let reply = next_envelope(&mut socket).await;
    let Some(Body::RegisterResponse(response)) = reply.body else {
        panic!("expected RegisterResponse");
    };
    assert!(
        response.ok,
        "invalid frame must be dropped without closing the connection: {}",
        response.error
    );
}

#[tokio::test]
async fn register_after_role_assigned_is_rejected() {
    let url = spawn_server().await;

    // controller 连接再发注册：不许改成 agent。
    let mut controller = connect(&url).await;
    let connect_request = Envelope::new(
        Body::ConnectRequest(ConnectRequest {
            target_device_id: "123123123".to_string(),
            nonce: b"n-role".to_vec(),
        }),
        1,
    );
    controller
        .send(Message::Binary(
            encode(&connect_request).expect("encode").into(),
        ))
        .await
        .expect("send connect");
    let reply = next_envelope(&mut controller).await;
    assert!(matches!(reply.body, Some(Body::ConnectResponse(_))));

    let (public_key, device_id) = identity(6);
    let register = Envelope::new(
        Body::RegisterRequest(RegisterRequest {
            public_key: public_key.to_vec(),
            device_id: device_id.clone(),
        }),
        2,
    );
    controller
        .send(Message::Binary(encode(&register).expect("encode").into()))
        .await
        .expect("send register");
    let reply = next_envelope(&mut controller).await;
    let Some(Body::RegisterResponse(response)) = reply.body else {
        panic!("expected RegisterResponse");
    };
    assert!(!response.ok, "controller role must be final: {response:?}");

    // 已注册的 agent 连接再发注册：同样被拒绝。
    let (mut agent, _) = register_agent_socket(&url, 6).await;
    let second = Envelope::new(
        Body::RegisterRequest(RegisterRequest {
            public_key: public_key.to_vec(),
            device_id,
        }),
        3,
    );
    agent
        .send(Message::Binary(encode(&second).expect("encode").into()))
        .await
        .expect("send second register");
    let reply = next_envelope(&mut agent).await;
    let Some(Body::RegisterResponse(response)) = reply.body else {
        panic!("expected RegisterResponse");
    };
    assert!(!response.ok, "agent role must be final: {response:?}");
}

#[tokio::test]
async fn connect_to_offline_device_returns_error_response() {
    let url = spawn_server().await;
    let mut socket = connect(&url).await;

    let request = Envelope::new(
        Body::ConnectRequest(ConnectRequest {
            target_device_id: "123123123".to_string(),
            nonce: b"n-offline".to_vec(),
        }),
        1,
    );
    socket
        .send(Message::Binary(encode(&request).expect("encode").into()))
        .await
        .expect("send connect");

    let reply = next_envelope(&mut socket).await;
    let Some(Body::ConnectResponse(response)) = reply.body else {
        panic!("expected ConnectResponse");
    };
    assert!(
        !response.ok,
        "connecting to an offline device must fail, got error: {}",
        response.error
    );
    assert!(
        !response.error.is_empty(),
        "failed connect must explain the reason"
    );
}

/// 打开一条连接并完成注册，返回已注册的 agent socket 与其设备 ID。
async fn register_agent_socket(url: &str, seed: u8) -> (Socket, String) {
    let (public_key, device_id) = identity(seed);
    let mut socket = connect(url).await;
    let request = Envelope::new(
        Body::RegisterRequest(RegisterRequest {
            public_key: public_key.to_vec(),
            device_id: device_id.clone(),
        }),
        4,
    );
    socket
        .send(Message::Binary(encode(&request).expect("encode").into()))
        .await
        .expect("send register");
    let reply = next_envelope(&mut socket).await;
    let Some(Body::RegisterResponse(response)) = reply.body else {
        panic!("expected RegisterResponse");
    };
    assert!(
        response.ok,
        "registration should succeed: {}",
        response.error
    );
    (socket, device_id)
}

/// 由刚接入的 controller 连接向在线设备发起会话，返回服务端分配的会话 ID。
async fn open_session(socket: &mut Socket, target: &str) -> String {
    let request = Envelope::new(
        Body::ConnectRequest(ConnectRequest {
            target_device_id: target.to_string(),
            nonce: b"n-ws".to_vec(),
        }),
        5,
    );
    socket
        .send(Message::Binary(encode(&request).expect("encode").into()))
        .await
        .expect("send connect");
    let reply = next_envelope(socket).await;
    let Some(Body::ConnectResponse(response)) = reply.body else {
        panic!("expected ConnectResponse");
    };
    assert!(response.ok, "connect should succeed: {}", response.error);
    response.session_id
}

/// 用任意 peer 向会话发 SDP：会话不存在返回 `UnknownSession`，存在但未鉴权返回
/// `NotAuthorized`，因此可用错误变体判断会话是否还在 `Hub` 里。
async fn session_is_gone(hub: &Hub, session_id: &str) -> bool {
    let probe = Envelope::new(
        Body::SessionDescription(SessionDescription {
            session_id: session_id.to_string(),
            sdp_type: SdpType::Offer as i32,
            sdp: "v=0".to_string(),
        }),
        6,
    );
    matches!(
        hub.handle(&Peer::Controller(0), probe).await,
        Err(HubError::UnknownSession(_))
    )
}

/// 断线由服务端 task 异步观察，这里轮询到会话消失为止；5s 只作失败兜底。
async fn wait_until_purged(hub: &Hub, session_id: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !session_is_gone(hub, session_id).await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("session must be purged after disconnect");
}

#[tokio::test]
async fn disconnecting_agent_purges_its_sessions() {
    let (url, hub) = spawn_server_with_hub().await;
    let (agent, device_id) = register_agent_socket(&url, 2).await;
    let mut controller = connect(&url).await;
    let session_id = open_session(&mut controller, &device_id).await;
    assert!(
        !session_is_gone(&hub, &session_id).await,
        "session must exist while the agent is online"
    );

    drop(agent);
    wait_until_purged(&hub, &session_id).await;
}

#[tokio::test]
async fn disconnecting_controller_purges_its_sessions() {
    let (url, hub) = spawn_server_with_hub().await;
    let (_agent, device_id) = register_agent_socket(&url, 3).await;
    let mut controller = connect(&url).await;
    let session_id = open_session(&mut controller, &device_id).await;
    assert!(
        !session_is_gone(&hub, &session_id).await,
        "session must exist while the controller is online"
    );

    drop(controller);
    wait_until_purged(&hub, &session_id).await;
}
