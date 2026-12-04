//! H.264 access unit 在两个 `WebrtcTransport` 之间的往返。
//!
//! 覆盖两件必须成立的事：
//! 1. 帧内容逐字节往返，包括超过 RTP MTU、必须走 FU-A 分片的大 AU；
//! 2. 消费端永远拿到**最新**一帧：来不及消费的旧帧被覆盖，而不是排队。
//!
//! 所有等待都有截止时间；失败时报告是哪一步超时，测试不会挂死。

use std::sync::Arc;
use std::time::Duration;

use reachly_transport::{
    AccessUnit, H264_PAYLOAD_TYPE, PeerConfig, TransportEvent, VideoReceiver, VideoSender,
    WebrtcTransport,
};
use tokio::sync::{broadcast, mpsc};

/// 帧间隔；同时也是 RTP 时间戳的步长（30 fps ⇒ 2970 个 90 kHz tick）。
const FRAME_INTERVAL: Duration = Duration::from_millis(33);

/// 往返测试发送的 AU 数。
const AU_COUNT: usize = 30;

/// 每隔这么多个 AU 就发一个超过 RTP MTU 的大 AU（30 个里有 3 个）。
const BIG_AU_STRIDE: usize = 10;

/// 大 AU 的 IDR 载荷字节数：远超 `TrackLocalStaticSample` 的 1200 字节 MTU。
const BIG_AU_BYTES: usize = 3_000;

/// 每一步的等待上限：loopback 上正常是毫秒级，超过说明有东西卡住了。
const STEP_TIMEOUT: Duration = Duration::from_secs(10);

/// 测试只绑回环，不碰真实网卡。
fn loopback_config() -> PeerConfig {
    PeerConfig {
        udp_addrs: vec!["127.0.0.1:0".to_owned()],
        ..PeerConfig::default()
    }
}

/// 构造一个合成 AU：Annex-B 的 SPS + PPS + IDR（与 spike 的 `annex_b_access_unit` 同构）。
///
/// NAL 头是真的，`H264Payloader` 会把 SPS/PPS 打成 STAP-A、把大 IDR 拆成 FU-A，
/// 载荷字节是合成的 —— 没有任何解码器参与。
fn access_unit(index: usize, big: bool) -> Vec<u8> {
    const SPS: &[u8] = &[
        0x67, 0x42, 0xC0, 0x1F, 0x8C, 0x8D, 0x40, 0x50, 0x1E, 0xD0, 0x0F, 0x08, 0x84, 0x6A,
    ];
    const PPS: &[u8] = &[0x68, 0xCE, 0x3C, 0x80];
    let body_bytes = if big { BIG_AU_BYTES } else { 24 };

    let mut au = Vec::with_capacity(4 + SPS.len() + 4 + PPS.len() + 5 + body_bytes);
    for nal in [SPS, PPS] {
        au.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        au.extend_from_slice(nal);
    }
    au.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
    au.push(0x65); // IDR slice NAL header
    for offset in 0..body_bytes {
        au.push((index as u8).wrapping_mul(31) ^ (offset as u8));
    }
    au
}

/// 一端等 `TransportEvent::Connected`，最多 [`STEP_TIMEOUT`]。
async fn wait_connected(
    side: &str,
    events: &mut broadcast::Receiver<TransportEvent>,
) -> TransportEvent {
    let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .unwrap_or_else(|_| panic!("{side}: no transport event before the deadline"))
            .unwrap_or_else(|error| panic!("{side}: transport event channel closed: {error}"));
        if matches!(event, TransportEvent::Connected) {
            return event;
        }
    }
}

/// 等 `TransportEvent::RemoteTrackOpened`；它由第一个 RTP 包触发。
async fn wait_remote_track_opened(events: &mut broadcast::Receiver<TransportEvent>) {
    let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .unwrap_or_else(|_| panic!("answerer: RemoteTrackOpened never arrived"))
            .unwrap_or_else(|error| panic!("answerer: transport event channel closed: {error}"));
        if matches!(event, TransportEvent::RemoteTrackOpened) {
            return;
        }
    }
}

/// 起一对已连接、已完成 H.264 协商的端点。
async fn connected_pair() -> (
    Arc<WebrtcTransport>,
    VideoSender,
    Arc<WebrtcTransport>,
    broadcast::Receiver<TransportEvent>,
) {
    let (offerer, video) = WebrtcTransport::offerer(loopback_config())
        .await
        .expect("build the offerer");
    let answerer = WebrtcTransport::answerer(loopback_config())
        .await
        .expect("build the answerer");
    let mut offerer_events = offerer.events();
    let mut answerer_events = answerer.events();

    let offer = offerer.create_offer().await.expect("create the offer");
    let answer = answerer
        .accept_offer(&offer)
        .await
        .expect("accept the offer");
    offerer
        .accept_answer(&answer)
        .await
        .expect("accept the answer");
    tokio::join!(
        wait_connected("offerer", &mut offerer_events),
        wait_connected("answerer", &mut answerer_events),
    );

    (offerer, video, answerer, answerer_events)
}

/// 收下一帧；超时或流提前结束都直接 panic，并带上帧序号。
async fn receive(receiver: &mut VideoReceiver, index: usize) -> Arc<AccessUnit> {
    tokio::time::timeout(STEP_TIMEOUT, receiver.recv())
        .await
        .unwrap_or_else(|_| panic!("AU #{index} did not arrive before the deadline"))
        .unwrap_or_else(|| panic!("the video stream ended before AU #{index}"))
}

/// 每帧发出去、收到之后才发下一帧：把「帧 #n 一定对应第 n 个已发送帧」钉死，
/// 这样字节比较才有意义。
async fn send_in_lockstep(video: VideoSender, units: Vec<Vec<u8>>, mut ack: mpsc::Receiver<()>) {
    for unit in &units {
        video
            .send_access_unit(unit, FRAME_INTERVAL)
            .await
            .expect("write an access unit");
        ack.recv().await.expect("the consumer acknowledged");
    }
}

/// 忙等一个由接收任务推进的条件；有截止时间，条件不成立就失败。
async fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
    while !condition() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the receiver task made no progress before the deadline"
        );
        tokio::task::yield_now().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn h264_access_units_round_trip_including_fu_a() {
    let (_offerer, video, answerer, mut answerer_events) = connected_pair().await;

    // payload type 必须取协商值：用注册值写出去只会打一条 error 日志，帧静默丢失。
    let payload_type = video
        .negotiated_payload_type()
        .await
        .expect("read the negotiated payload type");
    assert_eq!(
        payload_type, H264_PAYLOAD_TYPE,
        "both ends register H.264 as PT {H264_PAYLOAD_TYPE}"
    );

    let sent: Vec<Vec<u8>> = (0..AU_COUNT)
        .map(|index| access_unit(index, index % BIG_AU_STRIDE == 0))
        .collect();
    assert_eq!(
        sent.iter().filter(|au| au.len() > 1200).count(),
        3,
        "the round trip must exercise FU-A fragmentation at least three times"
    );

    let (ack_tx, ack_rx) = mpsc::channel::<()>(1);
    let sender_task = tokio::spawn(send_in_lockstep(video, sent.clone(), ack_rx));

    wait_remote_track_opened(&mut answerer_events).await;
    let mut receiver = answerer
        .start_video_receiver()
        .expect("the remote track is available once RemoteTrackOpened fired");

    for (index, expected) in sent.iter().enumerate() {
        let received = receive(&mut receiver, index).await;
        assert_eq!(
            received.data,
            *expected,
            "AU #{index} ({} bytes) came back different",
            expected.len()
        );
        ack_tx.send(()).await.expect("the sender is still alive");
    }

    tokio::time::timeout(STEP_TIMEOUT, sender_task)
        .await
        .expect("the sender task finished")
        .expect("the sender task did not panic");
    assert_eq!(
        receiver.incomplete_units(),
        0,
        "a lossless loopback run has no reason to drop an access unit"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn newest_access_unit_wins_when_the_consumer_is_behind() {
    let (_offerer, video, answerer, mut answerer_events) = connected_pair().await;

    let first = access_unit(0, false);
    video
        .send_access_unit(&first, FRAME_INTERVAL)
        .await
        .expect("write the first access unit");
    wait_remote_track_opened(&mut answerer_events).await;
    let mut receiver = answerer
        .start_video_receiver()
        .expect("the remote track is available");

    let received = receive(&mut receiver, 0).await;
    assert_eq!(received.data, first);
    drop(received); // 放开引用，下一步的覆盖计数才从「没人持有旧帧」开始

    // 连发三帧且一帧都不消费：槽位永远只留最后一帧，前两帧必须被记为覆盖。
    let burst: Vec<Vec<u8>> = (1..=3).map(|index| access_unit(index, false)).collect();
    for unit in &burst {
        video
            .send_access_unit(unit, FRAME_INTERVAL)
            .await
            .expect("write a burst access unit");
    }
    wait_until(|| receiver.published_units() >= 4 && receiver.overwritten_units() >= 2).await;

    let newest = receive(&mut receiver, 3).await;
    assert_eq!(
        newest.data, burst[2],
        "recv must return the newest unit, not a queued older one"
    );
}
