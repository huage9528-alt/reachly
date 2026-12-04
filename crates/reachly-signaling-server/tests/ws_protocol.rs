use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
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

#[tokio::test]
async fn register_over_websocket_succeeds() {
    let url = spawn_server().await;
    let (mut socket, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("connect");

    let request = Envelope::new(
        Body::RegisterRequest(RegisterRequest {
            public_key: vec![9u8; 32],
            device_id: "123456789".to_string(),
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

    let register = Envelope::new(
        Body::RegisterRequest(RegisterRequest {
            public_key: vec![1u8; 32],
            device_id: "987654321".to_string(),
        }),
        3,
    );
    socket
        .send(Message::Binary(encode(&register).expect("encode").into()))
        .await
        .expect("send register");

    let reply = next_envelope(&mut socket).await;
    assert!(matches!(reply.body, Some(Body::RegisterResponse(_))));
}

/// 打开一条连接并完成注册，返回已注册的 agent socket。
async fn register_agent_socket(url: &str, device_id: &str) -> Socket {
    let (mut socket, _) = tokio_tungstenite::connect_async(url)
        .await
        .expect("connect");
    let request = Envelope::new(
        Body::RegisterRequest(RegisterRequest {
            public_key: vec![5u8; 32],
            device_id: device_id.to_string(),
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
    socket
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
    let agent = register_agent_socket(&url, "222222222").await;
    let (mut controller, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("connect");
    let session_id = open_session(&mut controller, "222222222").await;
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
    let _agent = register_agent_socket(&url, "333333333").await;
    let (mut controller, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("connect");
    let session_id = open_session(&mut controller, "333333333").await;
    assert!(
        !session_is_gone(&hub, &session_id).await,
        "session must exist while the controller is online"
    );

    drop(controller);
    wait_until_purged(&hub, &session_id).await;
}
