use std::time::Duration;

use reachly_protocol::identity::DeviceIdentity;
use reachly_protocol::messages::{Envelope, Heartbeat, envelope::Body};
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
async fn connect_to_closed_port_fails() {
    let result = SignalingClient::connect("ws://127.0.0.1:9/ws").await;
    assert!(result.is_err(), "connection to a closed port must fail");
}
