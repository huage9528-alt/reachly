use std::time::Duration;

use axum::Router;
use axum::extract::ws::{Message as WsMessage, WebSocketUpgrade};
use axum::response::IntoResponse;
use axum::routing::get;
use reachly_protocol::encode;
use reachly_protocol::identity::DeviceIdentity;
use reachly_protocol::messages::{Envelope, Heartbeat, RegisterResponse, envelope::Body};
use reachly_signaling::SignalingClient;
use reachly_signaling_server::hub::Hub;
use reachly_signaling_server::router;
use reachly_signaling_server::ws::AppState;
use tokio::net::TcpListener;

async fn spawn_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let app = router(AppState::new(Hub::new()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("server runs");
    });
    format!("ws://{addr}/ws")
}

/// 先发一段无法解码的二进制帧、再发一条合法 `RegisterResponse` 的最小 WS 服务端。
async fn spawn_garbage_then_valid_server() -> String {
    async fn handler(ws: WebSocketUpgrade) -> impl IntoResponse {
        ws.on_upgrade(|mut socket| async move {
            let _ = socket.send(WsMessage::Binary(vec![0xFF; 8].into())).await;
            let reply = Envelope::new(
                Body::RegisterResponse(RegisterResponse {
                    ok: true,
                    error: String::new(),
                }),
                0,
            );
            let bytes = encode(&reply).expect("encode register response");
            let _ = socket.send(WsMessage::Binary(bytes.into())).await;
            // 保持连接，等客户端主动关闭，避免服务端先断造成测试竞态。
            while socket.recv().await.is_some() {}
        })
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let app = Router::new().route("/ws", get(handler));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("server runs");
    });
    format!("ws://{addr}/ws")
}

#[tokio::test]
async fn client_registers_and_receives_register_response() {
    let url = spawn_server().await;
    let (client, mut incoming) = SignalingClient::connect(&url).await.expect("connect");
    let identity = DeviceIdentity::from_seed([5u8; 32]);

    client.register(&identity).expect("register send");

    let reply = tokio::time::timeout(Duration::from_secs(5), incoming.recv())
        .await
        .expect("must not time out")
        .expect("channel still open");
    let Some(Body::RegisterResponse(response)) = reply.body else {
        panic!("expected RegisterResponse");
    };
    assert!(response.ok);
}

#[tokio::test]
async fn client_can_send_arbitrary_envelope() {
    let url = spawn_server().await;
    let (client, _incoming) = SignalingClient::connect(&url).await.expect("connect");
    client
        .send(Envelope::new(Body::Heartbeat(Heartbeat { seq: 1 }), 1))
        .expect("send heartbeat");
}

#[tokio::test]
async fn dropping_client_closes_incoming_stream() {
    let url = spawn_server().await;
    let (client, mut incoming) = SignalingClient::connect(&url).await.expect("connect");

    drop(client);

    let closed = tokio::time::timeout(Duration::from_secs(2), incoming.recv())
        .await
        .expect("dropping the client must close the incoming stream");
    assert!(
        closed.is_none(),
        "incoming channel must be closed after drop"
    );
}

#[tokio::test]
async fn invalid_frame_is_skipped_without_disconnect() {
    let url = spawn_garbage_then_valid_server().await;
    let (_client, mut incoming) = SignalingClient::connect(&url).await.expect("connect");

    let reply = tokio::time::timeout(Duration::from_secs(5), incoming.recv())
        .await
        .expect("malformed frame must not break the connection")
        .expect("channel still open");
    let Some(Body::RegisterResponse(response)) = reply.body else {
        panic!("expected RegisterResponse");
    };
    assert!(response.ok);
}

#[tokio::test]
async fn connect_to_closed_port_fails() {
    // 先占一个空闲端口再释放，避免固定 9 端口：环境里恰好有服务监听或 SYN 被丢弃都会让测试失去意义。
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    drop(listener);

    let result = tokio::time::timeout(
        // 本机连一个刚释放的端口约 2.1s 才拿到 RST，留足余量；timeout 只兜底 SYN 被丢弃的挂死场景。
        Duration::from_secs(10),
        SignalingClient::connect(&format!("ws://{addr}/ws")),
    )
    .await
    .expect("connect to a closed port must not hang");
    assert!(result.is_err(), "connection to a closed port must fail");
}
