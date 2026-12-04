/// 协议层错误。刻意不携带 `prost::DecodeError`，避免第三方错误类型泄漏进公共 API。
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("failed to decode envelope: {0}")]
    Decode(String),

    #[error("failed to encode envelope: {0}")]
    Encode(String),

    #[error("protocol version mismatch: expected {expected}, got {got}")]
    VersionMismatch { expected: u32, got: u32 },

    #[error("envelope has no body")]
    MissingBody,
}
