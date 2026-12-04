/// 信令客户端错误。
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// 建连失败或 websocket 传输层错误。
    #[error("websocket error: {0}")]
    WebSocket(String),

    /// 发送队列已满或后台写任务已结束。
    #[error("send queue is full or closed")]
    Closed,
}
