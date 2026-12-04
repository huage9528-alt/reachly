//! 会话层配置：每一步握手的超时预算。
//!
//! 每个等待对端消息的步骤用 [`SessionConfig::handshake_timeout`]，等媒体连接真正
//! Connected 用更宽的 [`SessionConfig::connect_timeout`]。受控端「等一台上线的控端」
//! 属于待机，不设上限，不受这里的约束。

use std::time::Duration;

/// 握手超时预算。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionConfig {
    /// 握手中每一步等对端消息的上限。
    pub handshake_timeout: Duration,
    /// 媒体连接从 SDP 交换完成到 `Connected` 的上限。
    pub connect_timeout: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            handshake_timeout: Duration::from_secs(5),
            connect_timeout: Duration::from_secs(15),
        }
    }
}
