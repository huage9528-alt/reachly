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

/// 一台 STUN/TURN 服务器及其（可选的）TURN 凭据。
///
/// `urls` 里的 URL 形如 `stun:stun.example.com:3478` 或
/// `turn:turn.example.com:3478?transport=udp`。TURN 的短期凭据由信令服务签发，
/// 以 `username` / `credential` 带下来；STUN 不需要凭据，两个字段留 `None`。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IceServerConfig {
    /// 同一台服务器可对应的多个 URL（例如 UDP 与 TCP 各一条）。
    pub urls: Vec<String>,
    /// TURN 认证用的用户名；STUN 或匿名服务器为 `None`。
    pub username: Option<String>,
    /// TURN 认证用的密码或 token；STUN 或匿名服务器为 `None`。
    pub credential: Option<String>,
}

impl From<&str> for IceServerConfig {
    fn from(url: &str) -> Self {
        Self {
            urls: vec![url.to_owned()],
            ..Self::default()
        }
    }
}

impl From<String> for IceServerConfig {
    fn from(url: String) -> Self {
        Self {
            urls: vec![url],
            ..Self::default()
        }
    }
}

/// ICE 候选收集策略（对应 W3C `RTCIceTransportPolicy`）。
///
/// 这是**本端**的调试/运维开关，不是协议字段：它只决定本端向 ICE agent 请求哪些候选，
/// 对端看不到。`Relay` 用于在两台机器同处一个网络时强制走 TURN，验证中继路径；
/// 它要求同时配置 TURN 服务器并发下可用凭据，否则连接必然失败（这是有意的：
/// 「强制中继但没有中继」不能悄悄退回直连）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IceTransportPolicy {
    /// 收集 host / server-reflexive / relay 全部候选（默认，打洞优先）。
    #[default]
    All,
    /// 只收集 TURN relay 候选，媒体必然经过中继服务器。
    Relay,
}

/// 建连参数。
///
/// `udp_addrs` 是本地 UDP 绑定地址列表；默认 `0.0.0.0:0` 让 webrtc 选一个随机端口。
/// `ice_servers` 是 STUN/TURN 服务器列表；默认空，只用局域网 host candidate。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerConfig {
    /// 本地 UDP 绑定地址，形如 `0.0.0.0:0`。
    pub udp_addrs: Vec<String>,
    /// STUN/TURN 服务器；TURN 项可带短期凭据。
    pub ice_servers: Vec<IceServerConfig>,
    /// 候选收集策略；见 [`IceTransportPolicy`]。
    pub ice_transport_policy: IceTransportPolicy,
}

impl Default for PeerConfig {
    fn default() -> Self {
        Self {
            udp_addrs: vec!["0.0.0.0:0".to_owned()],
            ice_servers: Vec::new(),
            ice_transport_policy: IceTransportPolicy::All,
        }
    }
}
