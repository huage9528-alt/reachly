use crate::hub::{Hub, HubError, Peer};
use reachly_protocol::messages::{
    Abort, AuthResponse, AuthResult, ConnectRequest, Envelope, Heartbeat, IceCandidate, SdpType,
    SessionDescription, envelope::Body,
};
use tokio::sync::mpsc;

fn env(body: Body) -> Envelope {
    Envelope::new(body, 1)
}

async fn online_agent(hub: &Hub, device_id: &str) -> mpsc::Receiver<Envelope> {
    let (tx, rx) = mpsc::channel(8);
    hub.register_agent(device_id.to_string(), tx)
        .await
        .expect("register agent");
    rx
}

async fn online_controller(hub: &Hub, conn: u64) -> mpsc::Receiver<Envelope> {
    let (tx, rx) = mpsc::channel(8);
    hub.bind_controller(conn, tx).await;
    rx
}

#[tokio::test]
async fn controller_can_reach_online_agent() {
    let hub = Hub::new();
    let mut agent_rx = online_agent(&hub, "111111111").await;
    let mut ctrl_rx = online_controller(&hub, 1).await;

    hub.handle(
        &Peer::Controller(1),
        env(Body::ConnectRequest(ConnectRequest {
            target_device_id: "111111111".to_string(),
            nonce: b"n-1".to_vec(),
        })),
    )
    .await
    .expect("connect request");

    let on_agent = agent_rx.recv().await.expect("agent receives challenge");
    let Some(Body::AuthChallenge(challenge)) = on_agent.body else {
        panic!("expected AuthChallenge");
    };
    assert_eq!(challenge.nonce, b"n-1");

    let on_ctrl = ctrl_rx.recv().await.expect("controller receives response");
    let Some(Body::ConnectResponse(response)) = on_ctrl.body else {
        panic!("expected ConnectResponse");
    };
    assert!(response.ok);
    assert_eq!(response.session_id, challenge.session_id);
}

#[tokio::test]
async fn offline_agent_yields_device_offline() {
    let hub = Hub::new();
    let _ctrl_rx = online_controller(&hub, 1).await;

    let result = hub
        .handle(
            &Peer::Controller(1),
            env(Body::ConnectRequest(ConnectRequest {
                target_device_id: "222222222".to_string(),
                nonce: b"n-1".to_vec(),
            })),
        )
        .await;
    assert!(matches!(result, Err(HubError::DeviceOffline(_))));
}

#[tokio::test]
async fn auth_flow_forwards_proof_then_result_and_then_sdp() {
    let hub = Hub::new();
    let mut agent_rx = online_agent(&hub, "333333333").await;
    let mut ctrl_rx = online_controller(&hub, 1).await;

    hub.handle(
        &Peer::Controller(1),
        env(Body::ConnectRequest(ConnectRequest {
            target_device_id: "333333333".to_string(),
            nonce: b"n-2".to_vec(),
        })),
    )
    .await
    .expect("connect");
    let _ = ctrl_rx.recv().await.expect("connect response");
    let challenge = agent_rx.recv().await.expect("challenge");
    let Some(Body::AuthChallenge(challenge)) = challenge.body else {
        panic!("expected challenge");
    };
    let session_id = challenge.session_id;

    hub.handle(
        &Peer::Controller(1),
        env(Body::AuthResponse(AuthResponse {
            session_id: session_id.clone(),
            proof: vec![1, 2, 3],
        })),
    )
    .await
    .expect("forward proof");

    let forwarded = agent_rx.recv().await.expect("agent gets proof");
    assert!(matches!(forwarded.body, Some(Body::AuthResponse(_))));

    hub.handle(
        &Peer::Agent("333333333".to_string()),
        env(Body::AuthResult(AuthResult {
            session_id: session_id.clone(),
            ok: true,
            error: String::new(),
        })),
    )
    .await
    .expect("auth result");

    let result = ctrl_rx.recv().await.expect("controller gets result");
    let Some(Body::AuthResult(r)) = result.body else {
        panic!("expected AuthResult");
    };
    assert!(r.ok);

    hub.handle(
        &Peer::Controller(1),
        env(Body::SessionDescription(SessionDescription {
            session_id: session_id.clone(),
            sdp_type: SdpType::Offer as i32,
            sdp: "v=0".to_string(),
        })),
    )
    .await
    .expect("forward offer");
    assert!(matches!(
        agent_rx.recv().await.expect("offer").body,
        Some(Body::SessionDescription(_))
    ));

    hub.handle(
        &Peer::Agent("333333333".to_string()),
        env(Body::IceCandidate(IceCandidate {
            session_id,
            candidate: "candidate:1".to_string(),
            sdp_mid: "0".to_string(),
            sdp_mline_index: 0,
        })),
    )
    .await
    .expect("forward candidate");
    assert!(matches!(
        ctrl_rx.recv().await.expect("candidate").body,
        Some(Body::IceCandidate(_))
    ));
}

#[tokio::test]
async fn sdp_before_auth_is_rejected() {
    let hub = Hub::new();
    let _agent_rx = online_agent(&hub, "444444444").await;
    let _ctrl_rx = online_controller(&hub, 1).await;

    hub.handle(
        &Peer::Controller(1),
        env(Body::ConnectRequest(ConnectRequest {
            target_device_id: "444444444".to_string(),
            nonce: b"n-3".to_vec(),
        })),
    )
    .await
    .expect("connect");

    let result = hub
        .handle(
            &Peer::Controller(1),
            env(Body::SessionDescription(SessionDescription {
                session_id: "sess-1".to_string(),
                sdp_type: SdpType::Offer as i32,
                sdp: "v=0".to_string(),
            })),
        )
        .await;
    assert!(matches!(result, Err(HubError::NotAuthorized(_))));
}

#[tokio::test]
async fn heartbeat_is_swallowed() {
    let hub = Hub::new();
    let mut agent_rx = online_agent(&hub, "555555555").await;

    hub.handle(
        &Peer::Agent("555555555".to_string()),
        env(Body::Heartbeat(Heartbeat { seq: 1 })),
    )
    .await
    .expect("heartbeat ok");

    assert!(agent_rx.try_recv().is_err(), "heartbeat must not echo");
}

#[tokio::test]
async fn duplicate_registration_replaces_old_sender() {
    let hub = Hub::new();
    let (old_tx, mut old_rx) = mpsc::channel(8);
    hub.register_agent("666666666".to_string(), old_tx)
        .await
        .expect("first register");
    let mut new_rx = online_agent(&hub, "666666666").await;
    let _ctrl_rx = online_controller(&hub, 1).await;

    hub.handle(
        &Peer::Controller(1),
        env(Body::ConnectRequest(ConnectRequest {
            target_device_id: "666666666".to_string(),
            nonce: b"n-4".to_vec(),
        })),
    )
    .await
    .expect("connect");

    assert!(new_rx.recv().await.is_some(), "new sender must receive");
    assert!(old_rx.try_recv().is_err(), "old sender must be replaced");
}

#[tokio::test]
async fn controller_cannot_abort_foreign_session() {
    let hub = Hub::new();
    let mut agent_rx = online_agent(&hub, "777777777").await;
    let mut owner_rx = online_controller(&hub, 1).await;
    let _intruder_rx = online_controller(&hub, 2).await;

    hub.handle(
        &Peer::Controller(1),
        env(Body::ConnectRequest(ConnectRequest {
            target_device_id: "777777777".to_string(),
            nonce: b"n-5".to_vec(),
        })),
    )
    .await
    .expect("connect");
    let _ = owner_rx.recv().await.expect("connect response");
    let challenge = agent_rx.recv().await.expect("challenge");
    let Some(Body::AuthChallenge(challenge)) = challenge.body else {
        panic!("expected challenge");
    };
    let session_id = challenge.session_id;

    hub.handle(
        &Peer::Agent("777777777".to_string()),
        env(Body::AuthResult(AuthResult {
            session_id: session_id.clone(),
            ok: true,
            error: String::new(),
        })),
    )
    .await
    .expect("auth result");
    let _ = owner_rx.recv().await.expect("auth result forwarded");

    let result = hub
        .handle(
            &Peer::Controller(2),
            env(Body::Abort(Abort {
                session_id: session_id.clone(),
                reason: "intruder".to_string(),
            })),
        )
        .await;
    assert!(matches!(result, Err(HubError::NotAuthorized(_))));

    hub.handle(
        &Peer::Controller(1),
        env(Body::SessionDescription(SessionDescription {
            session_id,
            sdp_type: SdpType::Offer as i32,
            sdp: "v=0".to_string(),
        })),
    )
    .await
    .expect("owner can still signal");
    assert!(matches!(
        agent_rx.recv().await.expect("owner offer forwarded").body,
        Some(Body::SessionDescription(_))
    ));
}

#[tokio::test]
async fn controller_cannot_send_auth_response_for_foreign_session() {
    let hub = Hub::new();
    let mut agent_rx = online_agent(&hub, "777777778").await;
    let mut owner_rx = online_controller(&hub, 1).await;
    let _intruder_rx = online_controller(&hub, 2).await;

    hub.handle(
        &Peer::Controller(1),
        env(Body::ConnectRequest(ConnectRequest {
            target_device_id: "777777778".to_string(),
            nonce: b"n-6".to_vec(),
        })),
    )
    .await
    .expect("connect");
    let _ = owner_rx.recv().await.expect("connect response");
    let challenge = agent_rx.recv().await.expect("challenge");
    let Some(Body::AuthChallenge(challenge)) = challenge.body else {
        panic!("expected challenge");
    };
    let session_id = challenge.session_id;

    let result = hub
        .handle(
            &Peer::Controller(2),
            env(Body::AuthResponse(AuthResponse {
                session_id,
                proof: vec![9],
            })),
        )
        .await;
    assert!(matches!(result, Err(HubError::NotAuthorized(_))));
    assert!(
        agent_rx.try_recv().is_err(),
        "foreign proof must not reach the agent"
    );
}

#[tokio::test]
async fn agent_cannot_inject_into_foreign_session() {
    let hub = Hub::new();
    let mut agent1_rx = online_agent(&hub, "888888881").await;
    let _agent2_rx = online_agent(&hub, "888888882").await;
    let mut ctrl_rx = online_controller(&hub, 1).await;

    hub.handle(
        &Peer::Controller(1),
        env(Body::ConnectRequest(ConnectRequest {
            target_device_id: "888888881".to_string(),
            nonce: b"n-7".to_vec(),
        })),
    )
    .await
    .expect("connect");
    let _ = ctrl_rx.recv().await.expect("connect response");
    let challenge = agent1_rx.recv().await.expect("challenge");
    let Some(Body::AuthChallenge(challenge)) = challenge.body else {
        panic!("expected challenge");
    };
    let session_id = challenge.session_id;

    hub.handle(
        &Peer::Agent("888888881".to_string()),
        env(Body::AuthResult(AuthResult {
            session_id: session_id.clone(),
            ok: true,
            error: String::new(),
        })),
    )
    .await
    .expect("auth result");
    let _ = ctrl_rx.recv().await.expect("auth result forwarded");

    let result = hub
        .handle(
            &Peer::Agent("888888882".to_string()),
            env(Body::SessionDescription(SessionDescription {
                session_id,
                sdp_type: SdpType::Offer as i32,
                sdp: "v=0".to_string(),
            })),
        )
        .await;
    assert!(matches!(result, Err(HubError::NotAuthorized(_))));
    assert!(
        agent1_rx.try_recv().is_err(),
        "foreign sdp must not reach the agent"
    );
}

/// 由 controller 1 连接受控端 `target`，返回服务端分配的会话 ID。
async fn open_session(hub: &Hub, ctrl_rx: &mut mpsc::Receiver<Envelope>, target: &str) -> String {
    hub.handle(
        &Peer::Controller(1),
        env(Body::ConnectRequest(ConnectRequest {
            target_device_id: target.to_string(),
            nonce: b"n-8".to_vec(),
        })),
    )
    .await
    .expect("connect");
    let response = ctrl_rx.recv().await.expect("connect response");
    let Some(Body::ConnectResponse(response)) = response.body else {
        panic!("expected ConnectResponse");
    };
    response.session_id
}

/// controller 1 向会话发 SDP。会话不在 Hub 中返回 `UnknownSession`，
/// 存在但未鉴权返回 `NotAuthorized`，因此可用错误变体区分「是否存在」。
async fn signal_sdp(hub: &Hub, session_id: &str) -> Result<(), HubError> {
    hub.handle(
        &Peer::Controller(1),
        env(Body::SessionDescription(SessionDescription {
            session_id: session_id.to_string(),
            sdp_type: SdpType::Offer as i32,
            sdp: "v=0".to_string(),
        })),
    )
    .await
}

#[tokio::test]
async fn purge_agent_sessions_removes_its_sessions() {
    let hub = Hub::new();
    let _agent_rx = online_agent(&hub, "999999991").await;
    let mut ctrl_rx = online_controller(&hub, 1).await;
    let session_id = open_session(&hub, &mut ctrl_rx, "999999991").await;

    hub.purge_agent_sessions("999999992").await;
    let untouched = signal_sdp(&hub, &session_id).await;
    assert!(
        matches!(untouched, Err(HubError::NotAuthorized(_))),
        "purging another device must leave this session: {untouched:?}"
    );

    hub.purge_agent_sessions("999999991").await;
    let purged = signal_sdp(&hub, &session_id).await;
    assert!(
        matches!(purged, Err(HubError::UnknownSession(_))),
        "session of the disconnected agent must be gone: {purged:?}"
    );
}

#[tokio::test]
async fn purge_controller_sessions_removes_its_sessions() {
    let hub = Hub::new();
    let _agent_rx = online_agent(&hub, "999999993").await;
    let mut ctrl_rx = online_controller(&hub, 1).await;
    let session_id = open_session(&hub, &mut ctrl_rx, "999999993").await;

    hub.purge_controller_sessions(2).await;
    let untouched = signal_sdp(&hub, &session_id).await;
    assert!(
        matches!(untouched, Err(HubError::NotAuthorized(_))),
        "purging another connection must leave this session: {untouched:?}"
    );

    hub.purge_controller_sessions(1).await;
    let purged = signal_sdp(&hub, &session_id).await;
    assert!(
        matches!(purged, Err(HubError::UnknownSession(_))),
        "session of the disconnected controller must be gone: {purged:?}"
    );
}
