use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use reachly_protocol::messages::{Envelope, Heartbeat, RegisterRequest, envelope::Body};
use reachly_protocol::{decode, encode};
use reachly_signaling_server::hub::Hub;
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
