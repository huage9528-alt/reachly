//! 传输层配置与 H.264 编解码常量。

/// H.264 在 `MediaEngine` 中注册的 payload type。
///
/// 固定为 102：两端用同一个值注册，协商结果才可预期；代价是与既有产品固定值耦合，
/// 改这里必须同时确认对端注册表。
pub const H264_PAYLOAD_TYPE: u8 = 102;

/// H.264 的 RTP 时钟频率（90 kHz，见 RFC 6184）。
pub const H264_CLOCK_RATE: u32 = 90_000;

/// H.264 的 SDP `a=fmtp` 参数：packetization-mode=1（FU-A/STAP-A）与 baseline profile。
pub const H264_SDP_FMTP: &str =
    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f";

/// 建连参数。
///
/// `udp_addrs` 是本地 UDP 绑定地址列表；默认 `0.0.0.0:0` 让 webrtc 选一个随机端口。
/// `ice_servers` 是 STUN/TURN URL 列表；默认空，只用局域网 host candidate。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerConfig {
    /// 本地 UDP 绑定地址，形如 `0.0.0.0:0`。
    pub udp_addrs: Vec<String>,
    /// STUN/TURN 服务器 URL，形如 `stun:stun.example.com:3478`。
    pub ice_servers: Vec<String>,
}

impl Default for PeerConfig {
    fn default() -> Self {
        Self {
            udp_addrs: vec!["0.0.0.0:0".to_owned()],
            ice_servers: Vec::new(),
        }
    }
}
