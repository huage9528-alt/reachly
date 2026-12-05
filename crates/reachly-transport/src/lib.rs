//! Reachly 媒体传输：在 `webrtc` 之上承载 H.264 视频轨、`ctrl`/`clip` DataChannel、
//! 会话统计与 PeerConnection 连接。
//!
//! 依赖方向（AGENTS.md §2）：本 crate 只依赖第三方 crate（以及将来的
//! `reachly-protocol`），不得依赖 capture/encode/decode/input，也不得依赖 signaling。
//! 媒体流本身永远走 P2P/TURN，不经过信令服务器。

use tokio::sync::broadcast;

mod au;
mod clip;
pub mod config;
mod ctrl;
pub mod error;
mod peer;
mod stats;
mod video;

pub use au::{AccessUnit, AuAssembler};
pub use clip::{CLIP_LABEL, ClipReceiver, ClipSender, MAX_CLIP_MESSAGE_BYTES};
pub use config::{
    H264_CLOCK_RATE, H264_PAYLOAD_TYPE, H264_SDP_FMTP, IceServerConfig, IceTransportPolicy,
    PeerConfig,
};
pub use ctrl::{CTRL_LABEL, CtrlReceiver, CtrlSender};
pub use error::TransportError;
pub use peer::WebrtcTransport;
pub use stats::TransportStats;
pub use video::{VideoReceiver, VideoSender};

/// 一条本地 ICE 候选。
///
/// 字段与信令协议的 `IceCandidate` 消息对齐，可直接转成信令载荷。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalCandidate {
    /// RFC 8839 §5.1 的 candidate-attribute 字符串，带 `candidate:` 前缀。
    pub candidate: String,
    /// 候选所属 `m=` 段的 mid。
    pub sdp_mid: Option<String>,
    /// 候选所属 `m=` 段的下标。
    pub sdp_mline_index: Option<u16>,
}

/// [`WebrtcTransport`] 向业务层报告的事件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportEvent {
    /// ICE/DTLS 完成，连接可用。
    Connected,
    /// 连接中断；网络恢复时可能自行回到 [`TransportEvent::Connected`]。
    Disconnected,
    /// 连接失败，附带原因。
    Failed(String),
    /// 收集到一条本地 ICE 候选。
    ///
    /// 非 trickle 模式下它已经包含在 SDP 里；trickle 模式下调用方应把它经信令转发
    /// 给对端，对端再用 [`WebrtcTransport::add_remote_candidate_str`] 添加。
    LocalCandidate(LocalCandidate),
    /// 第一个 RTP 包到达，远端视频轨可读（用
    /// [`WebrtcTransport::take_remote_track`] 取走）。
    RemoteTrackOpened,
    /// `ctrl` DataChannel 已打开，可以用 [`WebrtcTransport::ctrl`] 发送、
    /// [`WebrtcTransport::take_ctrl_receiver`] 接收。
    ///
    /// 句柄在这个事件广播之前就已就位，所以收到事件的订阅者一定能拿到它们。
    CtrlOpened,
    /// `clip` DataChannel 已打开，可以用 [`WebrtcTransport::clip`] 发送、
    /// [`WebrtcTransport::take_clip_receiver`] 接收。
    ///
    /// 与 [`TransportEvent::CtrlOpened`] 一样，句柄在事件广播之前就已就位。
    ClipOpened,
}

/// 与具体实现解耦的传输接口，供上层以 `Arc<dyn Transport>` 持有。
///
/// 使用 `async-trait` 是为了让 trait 保持 object-safe；实现见 [`WebrtcTransport`]。
#[async_trait::async_trait]
pub trait Transport: Send + Sync {
    /// 生成本端 offer，并在 ICE gathering 完成后返回完整 SDP（非 trickle）。
    async fn create_offer(&self) -> Result<String, TransportError>;

    /// 生成本端 offer，设置 local description 后立刻返回 SDP（trickle）。
    ///
    /// 返回时 ICE gathering 通常还没完成：候选随后从
    /// [`TransportEvent::LocalCandidate`] 事件流出来，由调用方经信令转发。
    async fn create_offer_trickle(&self) -> Result<String, TransportError>;

    /// 应用远端 offer，返回本端 answer 的完整 SDP（非 trickle）。
    async fn accept_offer(&self, sdp: &str) -> Result<String, TransportError>;

    /// 应用远端 offer，设置 local answer 后立刻返回 SDP（trickle）。
    ///
    /// 与 [`Self::accept_offer`] 一样先设置远端描述再生成 answer；区别是不等
    /// gathering，answer 先发出去，候选随后沿事件流补发。
    async fn accept_offer_trickle(&self, sdp: &str) -> Result<String, TransportError>;

    /// 应用远端 answer。
    async fn accept_answer(&self, sdp: &str) -> Result<(), TransportError>;

    /// 添加一条远端 ICE 候选（`LocalCandidate` 形式）。
    ///
    /// 非 trickle 流程不需要它（候选已经在 SDP 里）；trickle 流程收到对端候选时调用。
    async fn add_remote_candidate(&self, candidate: &LocalCandidate) -> Result<(), TransportError>;

    /// 按 RFC 8839 的 candidate 字符串添加一条远端 ICE 候选。
    ///
    /// 信令载荷是字符串 + `sdp_mid` + `sdp_mline_index`，没有 `LocalCandidate` 之外的
    /// 信息；`mid` / `mline_index` 缺省时由 ICE agent 自行匹配。远端 SDP 还没应用时
    /// 多数实现会返回错误，调用方负责先缓冲。
    async fn add_remote_candidate_str(
        &self,
        candidate: &str,
        mid: Option<&str>,
        mline_index: Option<u16>,
    ) -> Result<(), TransportError>;

    /// 发起一次 ICE restart，返回新的 offer SDP（不等 gathering）。
    ///
    /// 返回的 SDP 带新的 `a=ice-ufrag` / `a=ice-pwd`；调用方把它当普通 offer 经信令
    /// 发给对端，之后新候选继续沿 [`TransportEvent::LocalCandidate`] 事件流补发。
    async fn ice_restart(&self) -> Result<String, TransportError>;

    /// 对端 DTLS 证书的 SHA-256 指纹（冒号分隔的十六进制，与 SDP `a=fingerprint` 同形）。
    ///
    /// DTLS 握手完成前（或实现拿不到证书时）返回 `None`；读取报告失败返回具体错误。
    /// 会话层用它与受控端在 SDP 里签名过的指纹核对，因此 `None` 必须当作「无法核对」，
    /// 不能当作「一致」。
    async fn remote_fingerprint(&self) -> Result<Option<String>, TransportError>;

    /// 订阅传输事件；返回的 receiver 只收到订阅之后产生的事件。
    fn events(&self) -> broadcast::Receiver<TransportEvent>;

    /// 关闭连接；重复关闭是幂等的。
    async fn close(&self) -> Result<(), TransportError>;
}
