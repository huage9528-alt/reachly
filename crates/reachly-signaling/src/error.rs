#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("websocket error: {0}")]
    WebSocket(String),

    #[error("send queue is closed")]
    Closed,
}
