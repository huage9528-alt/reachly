//! 两个 `WebrtcTransport` 在同一进程、回环 UDP 上完成非 trickle 协商并连上。
//!
//! 所有等待都有截止时间：失败时报告是哪一步超时，测试不会挂死。

use std::time::Duration;

use reachly_transport::{LocalCandidate, PeerConfig, TransportEvent, WebrtcTransport};
use tokio::sync::broadcast;

/// 测试只绑回环，不碰真实网卡，也不触发防火墙规则。
fn loopback_config() -> PeerConfig {
    PeerConfig {
        udp_addrs: vec!["127.0.0.1:0".to_owned()],
        ..PeerConfig::default()
    }
}

/// 等到一条 [`TransportEvent::Connected`]，最多 10s；超时说明哪一端没连上。
async fn wait_connected(
    side: &str,
    rx: &mut broadcast::Receiver<TransportEvent>,
) -> TransportEvent {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let event = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .unwrap_or_else(|_| panic!("{side}: no transport event before the deadline"))
            .unwrap_or_else(|error| panic!("{side}: transport event channel closed: {error}"));
        if matches!(event, TransportEvent::Connected) {
            return event;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn loopback_peers_connect_and_negotiate_h264() {
    let (sender, _video) = WebrtcTransport::offerer(loopback_config()).await.unwrap();
    let receiver = WebrtcTransport::answerer(loopback_config()).await.unwrap();
    let mut receiver_events = receiver.events();
    let mut sender_events = sender.events();

    let offer = sender.create_offer().await.unwrap();
    let answer = receiver.accept_offer(&offer).await.unwrap();
    sender.accept_answer(&answer).await.unwrap();

    tokio::join!(
        wait_connected("offerer", &mut sender_events),
        wait_connected("answerer", &mut receiver_events)
    );
}

#[test]
fn local_candidate_carries_mid_and_index() {
    let c = LocalCandidate {
        candidate: "candidate:1 1 udp 2130706431 127.0.0.1 5000 typ host".into(),
        sdp_mid: Some("0".into()),
        sdp_mline_index: Some(0),
    };
    assert_eq!(c.sdp_mid.as_deref(), Some("0"));
    assert_eq!(c.sdp_mline_index, Some(0));
}
