/// 信令客户端错误。
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// 建连失败或 websocket 传输层错误。
    #[error("websocket error: {0}")]
    WebSocket(String),

    /// TLS 客户端配置无法建立（例如没有可用的系统根证书，或协议版本选择失败）。
    ///
    /// 这是配置错误，不是网络错误：它会在拨号前返回，而不是让 rustls 在
    /// 自动选择 provider 时 panic。
    #[error("tls configuration error: {0}")]
    TlsConfig(String),

    /// 发送队列已满或后台写任务已结束。
    #[error("send queue is full or closed")]
    Closed,

    /// 退避重拨的预算用完，仍没有建立信令连接。
    #[error("could not establish a signaling connection after {attempts} attempt(s): {last}")]
    Connect {
        /// 一共拨号几次（含第一次）。
        attempts: u32,
        /// 最后一次失败的原因。
        last: String,
    },
}
