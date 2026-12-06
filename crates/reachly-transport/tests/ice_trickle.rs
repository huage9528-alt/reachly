//! Trickle ICE、带凭据 ICE server 与 ICE restart 的回环回归。
//!
//! 所有等待都有截止时间：失败时报告是哪一步超时，测试不会挂死；候选不从 SDP 里
//! 猜，一律从 `TransportEvent::LocalCandidate` 事件流里取出再交给对端。

use std::time::Duration;

use reachly_transport::{
    IceServerConfig, PeerConfig, TransportError, TransportEvent, WebrtcTransport,
};
use tokio::sync::broadcast;

/// 单步上限：loopback 实测远小于该值，超过即视为失败而不是继续等。
const STEP_TIMEOUT: Duration = Duration::from_secs(10);

/// 测试只绑回环，不碰真实网卡，也不触发防火墙规则。
fn loopback_config() -> PeerConfig {
    PeerConfig {
        udp_addrs: vec!["127.0.0.1:0".to_owned()],
        ..PeerConfig::default()
    }
}

/// 一条必然失败的 TURN 服务器：没有任何进程监听 127.0.0.1:1。
///
/// 带凭据是必须的：webrtc 在 `turn:` URL 缺凭据时直接把它判为不可用，那就测不到
/// 「TURN 不可用也照样走 host candidate」这条路径。UDP 端口 1 不会真的回包，
/// 中继分配失败后连接只能靠 host candidate 建立。
fn config_with_bogus_turn() -> PeerConfig {
    PeerConfig {
        udp_addrs: vec!["127.0.0.1:0".to_owned()],
        ice_servers: vec![IceServerConfig {
            urls: vec!["turn:127.0.0.1:1?transport=udp".to_owned()],
            username: Some("bogus-user".to_owned()),
            credential: Some("bogus-credential".to_owned()),
        }],
        ..PeerConfig::default()
    }
}

/// 事件到底来自哪一端，只用于失败时的日志。
#[derive(Clone, Copy)]
enum Side {
    Offerer,
    Answerer,
}

impl Side {
    fn name(self) -> &'static str {
        match self {
            Side::Offerer => "offerer",
            Side::Answerer => "answerer",
        }
    }
}

/// 从事件流里取候选并转给对端，直到两端都进入 `Connected`。
///
/// 两端都先完成 SDP 交换（所以 `add_remote_candidate_str` 时远端描述已就位），
/// 再开始泵事件；候选在广播通道里按订阅顺序排队，不依赖 sleep 轮询。
async fn pump_until_connected(
    offerer: &WebrtcTransport,
    offerer_events: &mut broadcast::Receiver<TransportEvent>,
    answerer: &WebrtcTransport,
    answerer_events: &mut broadcast::Receiver<TransportEvent>,
) {
    let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
    let mut offerer_connected = false;
    let mut answerer_connected = false;

    while !(offerer_connected && answerer_connected) {
        let (side, event) = tokio::time::timeout_at(deadline, async {
            tokio::select! {
                event = offerer_events.recv() => (Side::Offerer, event),
                event = answerer_events.recv() => (Side::Answerer, event),
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "offerer connected = {offerer_connected}, answerer connected = \
                 {answerer_connected}: trickle ICE did not connect both sides before the deadline"
            )
        });

        let event = match event {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                panic!("{}: lagged {skipped} transport events", side.name())
            }
            Err(broadcast::error::RecvError::Closed) => {
                panic!("{}: transport event channel closed", side.name())
            }
        };

        match (side, event) {
            (Side::Offerer, TransportEvent::LocalCandidate(candidate)) => {
                answerer
                    .add_remote_candidate_str(
                        &candidate.candidate,
                        candidate.sdp_mid.as_deref(),
                        candidate.sdp_mline_index,
                    )
                    .await
                    .expect("the answerer should accept an offerer candidate");
            }
            (Side::Answerer, TransportEvent::LocalCandidate(candidate)) => {
                offerer
                    .add_remote_candidate_str(
                        &candidate.candidate,
                        candidate.sdp_mid.as_deref(),
                        candidate.sdp_mline_index,
                    )
                    .await
                    .expect("the offerer should accept an answerer candidate");
            }
            (Side::Offerer, TransportEvent::Connected) => offerer_connected = true,
            (Side::Answerer, TransportEvent::Connected) => answerer_connected = true,
            (side, TransportEvent::Failed(reason)) => {
                panic!("{}: the connection failed: {reason}", side.name())
            }
            _ => {}
        }
    }
}

/// 建一对回环端点，用 trickle 路径完成协商并连上，返回 (offerer, answerer, offer SDP)。
async fn establish_trickle(
    offerer_config: PeerConfig,
    answerer_config: PeerConfig,
) -> (
    std::sync::Arc<WebrtcTransport>,
    std::sync::Arc<WebrtcTransport>,
    String,
) {
    let (offerer, _video) = WebrtcTransport::offerer(offerer_config)
        .await
        .expect("build the offerer");
    let answerer = WebrtcTransport::answerer(answerer_config)
        .await
        .expect("build the answerer");
    let mut offerer_events = offerer.events();
    let mut answerer_events = answerer.events();

    let offer = offerer
        .create_offer_trickle()
        .await
        .expect("create a trickle offer");
    let answer = answerer
        .accept_offer_trickle(&offer)
        .await
        .expect("create a trickle answer");
    offerer
        .accept_answer(&answer)
        .await
        .expect("apply the answer");

    pump_until_connected(
        offerer.as_ref(),
        &mut offerer_events,
        answerer.as_ref(),
        &mut answerer_events,
    )
    .await;
    (offerer, answerer, offer)
}

/// 取 SDP 里第一条 `a=ice-ufrag` 的值。
fn ice_ufrag(sdp: &str) -> &str {
    sdp.lines()
        .find_map(|line| line.strip_prefix("a=ice-ufrag:"))
        .unwrap_or_else(|| panic!("the SDP carries no a=ice-ufrag line: {sdp}"))
}

/// Poll stats until the selected pair's candidate types resolve, or the deadline expires.
///
/// `Connected` can be reported one stats tick before the candidate entries for the selected
/// pair appear, so reading once right after the event is racy under a loaded test machine. The
/// assertion stays exact (`Some(false)`); only the wait is bounded.
async fn stats_with_resolved_pair(
    transport: &WebrtcTransport,
    side: &str,
) -> reachly_transport::TransportStats {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut stats = transport.stats().await.expect("stats");
    while stats.relay.is_none() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{side}: the selected pair never resolved ({stats:?})"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        stats = transport.stats().await.expect("stats");
    }
    stats
}

#[tokio::test(flavor = "multi_thread")]
async fn trickle_peers_connect_when_candidates_flow_through_events() {
    // 连上本身就是断言：候选只通过事件流手工交换，没有一条被塞进 SDP。
    let (offerer, answerer, _offer) = establish_trickle(loopback_config(), loopback_config()).await;

    // 走 trickle 时远端候选条目也会登记进 stats 报告，所以选中 pair 的 local/remote 类型都能
    // 解析出来：回环的 host/host 必须报告为直连（`Some(false)`），而不是「未知」（`None`）。
    for (side, stats) in [
        (
            "offerer",
            stats_with_resolved_pair(&offerer, "offerer").await,
        ),
        (
            "answerer",
            stats_with_resolved_pair(&answerer, "answerer").await,
        ),
    ] {
        assert_eq!(
            stats.relay,
            Some(false),
            "{side}: a selected loopback host/host pair must be reported as direct ({stats:?})"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bogus_turn_server_still_connects_over_host_candidates() {
    // offerer 带着一条不可用的 TURN 服务器；它必须放弃中继、用 host candidate 连上。
    let (_offerer, _answerer, _offer) =
        establish_trickle(config_with_bogus_turn(), loopback_config()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ice_restart_returns_an_sdp_with_a_fresh_ufrag() {
    let (offerer, _answerer, previous_offer) =
        establish_trickle(loopback_config(), loopback_config()).await;
    let previous_ufrag = ice_ufrag(&previous_offer).to_owned();

    let restart_offer = offerer
        .ice_restart()
        .await
        .expect("restart ICE on a connected peer");
    let restarted_ufrag = ice_ufrag(&restart_offer);

    assert_ne!(
        previous_ufrag, restarted_ufrag,
        "an ICE restart offer must advertise fresh ICE credentials"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn malformed_remote_candidate_is_a_typed_error() {
    let (offerer, _video) = WebrtcTransport::offerer(loopback_config())
        .await
        .expect("build the offerer");
    let answerer = WebrtcTransport::answerer(loopback_config())
        .await
        .expect("build the answerer");
    let offer = offerer
        .create_offer_trickle()
        .await
        .expect("create a trickle offer");
    answerer
        .accept_offer_trickle(&offer)
        .await
        .expect("apply the offer");

    let error = answerer
        .add_remote_candidate_str("this is not an ICE candidate", None, None)
        .await
        .expect_err("a malformed candidate must not be accepted");
    assert!(
        matches!(error, TransportError::Ice(_)),
        "a malformed candidate must map to TransportError::Ice, got {error:?}"
    );
}
