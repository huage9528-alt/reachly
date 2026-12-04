use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::IntoResponse;
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use reachly_protocol::messages::{Envelope, RegisterResponse, envelope::Body};
use reachly_protocol::{decode, encode};
use tokio::sync::mpsc;

use crate::hub::{Hub, Peer};

#[derive(Clone)]
pub struct AppState {
    pub hub: Arc<Hub>,
}

impl AppState {
    pub fn new(hub: Hub) -> Self {
        Self { hub: Arc::new(hub) }
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/ws", get(ws_handler))
        .route("/health", get(|| async { "ok" }))
        .with_state(state)
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<AppState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(socket: WebSocket, state: AppState) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::channel::<Envelope>(64);

    let writer = tokio::spawn(async move {
        while let Some(envelope) = rx.recv().await {
            let Ok(bytes) = encode(&envelope) else { break };
            if sink.send(Message::Binary(bytes.into())).await.is_err() {
                break;
            }
        }
    });

    let mut peer: Option<Peer> = None;

    while let Some(Ok(message)) = stream.next().await {
        let Message::Binary(bytes) = message else {
            continue;
        };
        let Ok(envelope) = decode(bytes.as_ref()) else {
            continue;
        };
        if reachly_protocol::validate(&envelope).is_err() {
            continue;
        }

        match envelope.body.clone() {
            Some(Body::RegisterRequest(request)) => {
                let device_id = request.device_id.clone();
                let _ = state
                    .hub
                    .register_agent(device_id.clone(), tx.clone())
                    .await;
                peer = Some(Peer::Agent(device_id));
                let reply = Envelope::new(
                    Body::RegisterResponse(RegisterResponse {
                        ok: true,
                        error: String::new(),
                    }),
                    0,
                );
                let _ = tx.send(reply).await;
            }
            _ => {
                let current = match peer.clone() {
                    Some(existing) => existing,
                    None => {
                        let id = state.hub.next_controller_id();
                        state.hub.bind_controller(id, tx.clone()).await;
                        let assigned = Peer::Controller(id);
                        peer = Some(assigned.clone());
                        assigned
                    }
                };
                let _ = state.hub.handle(&current, envelope).await;
            }
        }
    }

    // 断线必须连带清理该 peer 的会话，否则孤儿会话会永久留在 Hub 里。
    match peer {
        Some(Peer::Agent(device_id)) => {
            state.hub.unregister_agent(&device_id).await;
            state.hub.purge_agent_sessions(&device_id).await;
        }
        Some(Peer::Controller(conn_id)) => {
            state.hub.purge_controller_sessions(conn_id).await;
        }
        None => {}
    }
    writer.abort();
}
