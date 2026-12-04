use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use reachly_protocol::messages::{
    AuthChallenge, AuthResult, ConnectResponse, Envelope, Heartbeat, envelope::Body,
};
use tokio::sync::{RwLock, mpsc};

pub type EnvelopeSender = mpsc::Sender<Envelope>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Peer {
    Agent(String),
    Controller(u64),
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum HubError {
    #[error("device {0} is offline")]
    DeviceOffline(String),

    #[error("unknown session {0}")]
    UnknownSession(String),

    #[error("session {0} is not authorized")]
    NotAuthorized(String),

    #[error("peer is not registered")]
    NotRegistered,

    #[error("unexpected message: {0}")]
    Unexpected(String),
}

struct Session {
    agent: String,
    controller: u64,
    state: SessionState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionState {
    AwaitingAuth,
    Authorized,
}

pub struct Hub {
    agents: RwLock<HashMap<String, EnvelopeSender>>,
    controllers: RwLock<HashMap<u64, EnvelopeSender>>,
    sessions: RwLock<HashMap<String, Session>>,
    next_session: AtomicU64,
    next_controller: AtomicU64,
}

impl Hub {
    pub fn new() -> Self {
        Self {
            agents: RwLock::new(HashMap::new()),
            controllers: RwLock::new(HashMap::new()),
            sessions: RwLock::new(HashMap::new()),
            next_session: AtomicU64::new(1),
            next_controller: AtomicU64::new(1),
        }
    }

    pub async fn register_agent(
        &self,
        device_id: String,
        tx: EnvelopeSender,
    ) -> Result<(), HubError> {
        self.agents.write().await.insert(device_id, tx);
        Ok(())
    }

    pub async fn unregister_agent(&self, device_id: &str) {
        self.agents.write().await.remove(device_id);
    }

    pub async fn bind_controller(&self, conn_id: u64, tx: EnvelopeSender) {
        self.controllers.write().await.insert(conn_id, tx);
    }

    /// 删除归属于 `device_id` 的所有会话。传输层在 agent 连接断开时调用。
    pub async fn purge_agent_sessions(&self, device_id: &str) {
        let mut sessions = self.sessions.write().await;
        sessions.retain(|_, session| session.agent != device_id);
    }

    /// 删除由连接号 `conn_id` 发起的所有会话。传输层在 controller 连接断开时调用。
    pub async fn purge_controller_sessions(&self, conn_id: u64) {
        let mut sessions = self.sessions.write().await;
        sessions.retain(|_, session| session.controller != conn_id);
    }

    /// 为新接入的连接分配控制器序号。仅传输层使用。
    pub fn next_controller_id(&self) -> u64 {
        self.next_controller.fetch_add(1, Ordering::Relaxed)
    }

    pub async fn handle(&self, peer: &Peer, envelope: Envelope) -> Result<(), HubError> {
        let Some(body) = envelope.body.clone() else {
            return Err(HubError::Unexpected("missing body".to_string()));
        };

        match (&body, peer) {
            (Body::Heartbeat(Heartbeat { .. }), _) => Ok(()),

            (Body::ConnectRequest(req), Peer::Controller(conn_id)) => {
                self.open_session(*conn_id, &req.target_device_id, &req.nonce)
                    .await
            }
            (Body::ConnectRequest(_), _) => Err(HubError::Unexpected(
                "ConnectRequest must come from a controller".to_string(),
            )),

            (Body::AuthResponse(resp), Peer::Controller(conn_id)) => {
                let (agent, controller) = self.session_participants(&resp.session_id).await?;
                if *conn_id != controller {
                    return Err(HubError::NotAuthorized(resp.session_id.clone()));
                }
                self.send_to_agent(&agent, envelope).await
            }
            (Body::AuthResponse(_), _) => Err(HubError::Unexpected(
                "AuthResponse must come from a controller".to_string(),
            )),

            (Body::AuthResult(result), Peer::Agent(device_id)) => {
                self.apply_auth_result(device_id, result).await
            }
            (Body::AuthResult(_), _) => Err(HubError::Unexpected(
                "AuthResult must come from the agent".to_string(),
            )),

            (Body::SessionDescription(desc), _) => {
                self.require_authorized(&desc.session_id).await?;
                self.forward_to_peer(peer, &desc.session_id, envelope).await
            }
            (Body::IceCandidate(cand), _) => {
                self.forward_to_peer(peer, &cand.session_id, envelope).await
            }
            (Body::Abort(abort), _) => {
                self.require_participant(peer, &abort.session_id).await?;
                let forwarded = self
                    .forward_to_peer(peer, &abort.session_id, envelope)
                    .await;
                self.sessions.write().await.remove(&abort.session_id);
                forwarded
            }

            (Body::RegisterRequest(_) | Body::RegisterResponse(_), _) => Err(HubError::Unexpected(
                "registration is handled by the transport layer".to_string(),
            )),
            (Body::TurnCredentials(_), _) => Err(HubError::Unexpected(
                "turn credentials are issued by the server".to_string(),
            )),
            (Body::ConnectResponse(_), _) => Err(HubError::Unexpected(
                "ConnectResponse is server-generated".to_string(),
            )),
            (Body::AuthChallenge(_), _) => Err(HubError::Unexpected(
                "AuthChallenge is server-generated".to_string(),
            )),
        }
    }

    async fn open_session(&self, conn_id: u64, target: &str, nonce: &[u8]) -> Result<(), HubError> {
        let agent_tx = {
            let agents = self.agents.read().await;
            agents
                .get(target)
                .cloned()
                .ok_or_else(|| HubError::DeviceOffline(target.to_string()))?
        };

        let controller_tx = {
            let controllers = self.controllers.read().await;
            controllers
                .get(&conn_id)
                .cloned()
                .ok_or(HubError::NotRegistered)?
        };

        let session_number = self.next_session.fetch_add(1, Ordering::Relaxed);
        let session_id = format!("sess-{session_number}");

        {
            let mut sessions = self.sessions.write().await;
            sessions.insert(
                session_id.clone(),
                Session {
                    agent: target.to_string(),
                    controller: conn_id,
                    state: SessionState::AwaitingAuth,
                },
            );
        }

        let challenge = Envelope::new(
            Body::AuthChallenge(AuthChallenge {
                session_id: session_id.clone(),
                nonce: nonce.to_vec(),
            }),
            0,
        );
        agent_tx
            .send(challenge)
            .await
            .map_err(|_| HubError::DeviceOffline(target.to_string()))?;

        let response = Envelope::new(
            Body::ConnectResponse(ConnectResponse {
                ok: true,
                error: String::new(),
                session_id,
            }),
            0,
        );
        controller_tx
            .send(response)
            .await
            .map_err(|_| HubError::NotRegistered)?;

        Ok(())
    }

    async fn apply_auth_result(
        &self,
        device_id: &str,
        result: &AuthResult,
    ) -> Result<(), HubError> {
        let controller_conn = {
            let mut sessions = self.sessions.write().await;
            let session = sessions
                .get_mut(&result.session_id)
                .ok_or_else(|| HubError::UnknownSession(result.session_id.clone()))?;
            if session.agent != device_id {
                return Err(HubError::NotAuthorized(result.session_id.clone()));
            }
            if result.ok {
                session.state = SessionState::Authorized;
            }
            session.controller
        };

        let controller_tx = {
            let controllers = self.controllers.read().await;
            controllers
                .get(&controller_conn)
                .cloned()
                .ok_or(HubError::NotRegistered)?
        };

        let envelope = Envelope::new(Body::AuthResult(result.clone()), 0);
        controller_tx
            .send(envelope)
            .await
            .map_err(|_| HubError::NotRegistered)
    }

    async fn forward_to_peer(
        &self,
        from: &Peer,
        session_id: &str,
        envelope: Envelope,
    ) -> Result<(), HubError> {
        self.require_participant(from, session_id).await?;

        let (agent_id, controller_conn) = self.session_participants(session_id).await?;

        match from {
            Peer::Controller(_) => self.send_to_agent(&agent_id, envelope).await,
            Peer::Agent(_) => {
                let tx = {
                    let controllers = self.controllers.read().await;
                    controllers
                        .get(&controller_conn)
                        .cloned()
                        .ok_or(HubError::NotRegistered)?
                };
                tx.send(envelope).await.map_err(|_| HubError::NotRegistered)
            }
        }
    }

    async fn require_authorized(&self, session_id: &str) -> Result<(), HubError> {
        let sessions = self.sessions.read().await;
        let session = sessions
            .get(session_id)
            .ok_or_else(|| HubError::UnknownSession(session_id.to_string()))?;
        if session.state == SessionState::Authorized {
            Ok(())
        } else {
            Err(HubError::NotAuthorized(session_id.to_string()))
        }
    }

    /// 返回会话的参与方 `(agent 设备 ID, controller 连接号)`。
    async fn session_participants(&self, session_id: &str) -> Result<(String, u64), HubError> {
        let sessions = self.sessions.read().await;
        let session = sessions
            .get(session_id)
            .ok_or_else(|| HubError::UnknownSession(session_id.to_string()))?;
        Ok((session.agent.clone(), session.controller))
    }

    /// 校验 `peer` 是否为该会话的参与方，不是则拒绝跨会话访问。
    async fn require_participant(&self, peer: &Peer, session_id: &str) -> Result<(), HubError> {
        let (agent, controller) = self.session_participants(session_id).await?;
        let participant = match peer {
            Peer::Controller(conn_id) => *conn_id == controller,
            Peer::Agent(device_id) => device_id.as_str() == agent.as_str(),
        };
        if participant {
            Ok(())
        } else {
            Err(HubError::NotAuthorized(session_id.to_string()))
        }
    }

    async fn send_to_agent(&self, device_id: &str, envelope: Envelope) -> Result<(), HubError> {
        let tx = {
            let agents = self.agents.read().await;
            agents
                .get(device_id)
                .cloned()
                .ok_or_else(|| HubError::DeviceOffline(device_id.to_string()))?
        };
        tx.send(envelope)
            .await
            .map_err(|_| HubError::DeviceOffline(device_id.to_string()))
    }
}

impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}
