//! 传输层错误。

/// `reachly-transport` 对外统一的错误类型。
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    /// 构建 `PeerConnection` 失败：media engine、interceptor 注册或 UDP 绑定。
    #[error("failed to build peer connection: {0}")]
    Build(String),

    /// 生成本端 offer 失败。
    #[error("offer negotiation failed: {0}")]
    Offer(String),

    /// 处理远端 offer 或 answer 失败。
    #[error("answer negotiation failed: {0}")]
    Answer(String),

    /// ICE 候选或 ICE 传输错误。
    #[error("ICE error: {0}")]
    Ice(String),

    /// 发送媒体数据失败：协商参数读取不到，或写入本地轨被拒。
    #[error("failed to send media: {0}")]
    Send(String),

    /// 一条 DataChannel 消息超过单条上限（`clip` 为 1 MiB）。
    #[error("data channel message of {len} bytes exceeds the {limit} byte limit")]
    MessageTooLarge {
        /// 调用方给出的消息字节数。
        len: usize,
        /// 该通道允许的单条字节上限。
        limit: usize,
    },

    /// 连接已关闭，或关闭动作失败。
    #[error("peer connection closed: {0}")]
    Closed(String),

    /// 等待某个步骤超时；字符串标明是哪一步。
    #[error("timed out waiting for {0}")]
    Timeout(&'static str),
}
