use std::sync::Arc;

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::IntoResponse;
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use reachly_protocol::identity::{DeviceId, derive_device_id};
use reachly_protocol::messages::{
    ConnectResponse, Envelope, RegisterRequest, RegisterResponse, envelope::Body,
};
use reachly_protocol::{decode, encode};
use tokio::sync::mpsc;

use crate::hub::{Hub, HubError, Peer};

/// 合法信令（SDP / ICE / 凭据）远小于 64 KiB，超出即视为异常流量。
const MAX_MESSAGE_SIZE: usize = 64 * 1024;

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
    ws.max_message_size(MAX_MESSAGE_SIZE)
        .max_frame_size(MAX_MESSAGE_SIZE)
        .on_upgrade(move |socket| handle_socket(socket, state))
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

    let conn = state.hub.next_conn_id();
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

        let Some(body) = envelope.body.clone() else {
            continue;
        };

        match body {
            // 心跳由服务端本地消费：不回显，也不因此把连接当成 controller。
            Body::Heartbeat(_) => {}
            Body::RegisterRequest(request) => {
                let response = register(&state, &mut peer, conn, &tx, request).await;
                let reply = Envelope::new(Body::RegisterResponse(response), 0);
                let _ = tx.send(reply).await;
            }
            Body::ConnectRequest(_) => {
                let current = controller_peer(&state, &mut peer, conn, &tx).await;
                if let Err(error) = state.hub.handle(&current, envelope).await {
                    let reply = Envelope::new(
                        Body::ConnectResponse(ConnectResponse {
                            ok: false,
                            error: error.to_string(),
                            session_id: String::new(),
                        }),
                        0,
                    );
                    let _ = tx.send(reply).await;
                }
            }
            other => {
                let current = controller_peer(&state, &mut peer, conn, &tx).await;
                if let Err(error) = state.hub.handle(&current, envelope).await {
                    tracing::debug!(
                        peer = ?current,
                        error = hub_error_name(&error),
                        message = body_name(&other),
                        "signaling message rejected"
                    );
                }
            }
        }
    }

    // 断线必须连带清理该连接自己的会话与注册，否则孤儿会话会永久留在 Hub 里。
    if let Some(Peer::Agent(device_id)) = &peer {
        state.hub.unregister_agent(device_id, conn).await;
    }
    state.hub.purge_agent_sessions(conn).await;
    state.hub.purge_controller_sessions(conn).await;
    writer.abort();
}

/// 处理注册请求：角色不可切换；公钥、设备 ID 与二者的绑定都要校验。
async fn register(
    state: &AppState,
    peer: &mut Option<Peer>,
    conn: u64,
    tx: &mpsc::Sender<Envelope>,
    request: RegisterRequest,
) -> RegisterResponse {
    if peer.is_some() {
        return RegisterResponse {
            ok: false,
            error: "role already assigned".to_string(),
        };
    }
    if let Err(error) = validate_registration(&request.public_key, &request.device_id) {
        return RegisterResponse { ok: false, error };
    }
    match state
        .hub
        .register_agent(request.device_id.clone(), conn, tx.clone())
        .await
    {
        Ok(()) => {
            *peer = Some(Peer::Agent(request.device_id));
            RegisterResponse {
                ok: true,
                error: String::new(),
            }
        }
        Err(error) => RegisterResponse {
            ok: false,
            error: error.to_string(),
        },
    }
}

/// 校验 `device_id == derive_device_id(public_key)`。只证明「申报一致」，
/// 不证明公钥归属——冒名风险由 DTLS 指纹互校与 agent 签名在后续里程碑关闭。
fn validate_registration(public_key: &[u8], device_id: &str) -> Result<(), String> {
    let Ok(key) = <[u8; 32]>::try_from(public_key) else {
        return Err("public_key must be 32 bytes".to_string());
    };
    let parsed = DeviceId::parse(device_id).map_err(|error| error.to_string())?;
    if derive_device_id(&key) != parsed {
        return Err("device_id does not match public_key".to_string());
    }
    Ok(())
}

/// 第一条非注册、非心跳消息把连接确定为 controller；之后保持不变。
async fn controller_peer(
    state: &AppState,
    peer: &mut Option<Peer>,
    conn: u64,
    tx: &mpsc::Sender<Envelope>,
) -> Peer {
    if let Some(existing) = peer.as_ref() {
        return existing.clone();
    }
    state.hub.bind_controller(conn, tx.clone()).await;
    let assigned = Peer::Controller(conn);
    *peer = Some(assigned.clone());
    assigned
}

fn hub_error_name(error: &HubError) -> &'static str {
    match error {
        HubError::DeviceOffline(_) => "DeviceOffline",
        HubError::UnknownSession(_) => "UnknownSession",
        HubError::NotAuthorized(_) => "NotAuthorized",
        HubError::NotRegistered => "NotRegistered",
        HubError::Unexpected(_) => "Unexpected",
    }
}

fn body_name(body: &Body) -> &'static str {
    match body {
        Body::RegisterRequest(_) => "RegisterRequest",
        Body::RegisterResponse(_) => "RegisterResponse",
        Body::ConnectRequest(_) => "ConnectRequest",
        Body::ConnectResponse(_) => "ConnectResponse",
        Body::AuthChallenge(_) => "AuthChallenge",
        Body::AuthResponse(_) => "AuthResponse",
        Body::AuthResult(_) => "AuthResult",
        Body::SessionDescription(_) => "SessionDescription",
        Body::IceCandidate(_) => "IceCandidate",
        Body::TurnCredentials(_) => "TurnCredentials",
        Body::Heartbeat(_) => "Heartbeat",
        Body::Abort(_) => "Abort",
    }
}
