//! `clip` DataChannel 与 [`WebrtcTransport::stats`] 的回环测试。
//!
//! agent（offerer）在建 offer 之前同时创建 `ctrl` 与 `clip`；controller（answerer）
//! 按 label 收下。连上之后 controller 通过 `clip` 发两条**不同**的短消息、一条
//! 100 KiB 消息（必须被分片成多条 DataChannel 消息）以及一条超过 1 MiB 的消息
//! （发送端直接拒绝）。agent 必须按序、逐字节收到前三条；通道在拒绝之后仍然可用。
//!
//! 统计只在连接建立后调用一次：这里不断言 RR 已经到达（那取决于 RTCP 周期），只断言
//! 报告本身可读，且两个方向的计数之间不矛盾 —— 不为了「有数字」而编造测量值。
//!
//! 所有等待都有截止时间（没有 `sleep` 用来排序）：失败时报告是哪一步超时。

use std::time::Duration;

use bytes::Bytes;
use reachly_transport::{
    MAX_CLIP_MESSAGE_BYTES, PeerConfig, TransportError, TransportEvent, WebrtcTransport,
};
use tokio::sync::broadcast;

/// 每一步的等待上限：loopback 上正常是毫秒级，超过说明有东西卡住了。
const STEP_TIMEOUT: Duration = Duration::from_secs(10);

/// 分片测试发的大消息：100 KiB > SCTP 的 64 KiB 单条上限，必须分片才能通过。
const LARGE_MESSAGE_BYTES: usize = 100 * 1024;

/// 测试只绑回环，不碰真实网卡。
fn loopback_config() -> PeerConfig {
    PeerConfig {
        udp_addrs: vec!["127.0.0.1:0".to_owned()],
        ..PeerConfig::default()
    }
}

/// 等一条满足条件的传输事件，最多 [`STEP_TIMEOUT`]。
async fn wait_event(
    side: &str,
    events: &mut broadcast::Receiver<TransportEvent>,
    wanted: fn(&TransportEvent) -> bool,
) -> TransportEvent {
    let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .unwrap_or_else(|_| panic!("{side}: no transport event before the deadline"))
            .unwrap_or_else(|error| panic!("{side}: transport event channel closed: {error}"));
        if wanted(&event) {
            return event;
        }
    }
}

/// 消息超时、通道提前结束都直接 panic，并带上序号。
async fn receive(receiver: &mut reachly_transport::ClipReceiver, index: usize) -> Bytes {
    tokio::time::timeout(STEP_TIMEOUT, receiver.recv())
        .await
        .unwrap_or_else(|_| panic!("clip message #{index} did not arrive before the deadline"))
        .unwrap_or_else(|| panic!("the clip channel ended before message #{index}"))
}

/// 一条可校验的合成消息：字节按下标变化，截断/错位都会被发现。
fn synthetic_message(len: usize) -> Vec<u8> {
    (0..len).map(|index| (index % 251) as u8).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn clip_channel_fragments_large_messages_rejects_oversized_ones_and_stats_are_readable() {
    let (agent, _video) = WebrtcTransport::offerer(loopback_config())
        .await
        .expect("build the agent");
    let controller = WebrtcTransport::answerer(loopback_config())
        .await
        .expect("build the controller");
    let mut agent_events = agent.events();
    let mut controller_events = controller.events();

    let offer = agent.create_offer().await.expect("create the offer");
    let answer = controller
        .accept_offer(&offer)
        .await
        .expect("accept the offer");
    agent
        .accept_answer(&answer)
        .await
        .expect("accept the answer");

    // 两端都等到 `ClipOpened`：这是「通道可以用了」的唯一信号。
    tokio::join!(
        wait_event("agent", &mut agent_events, |event| matches!(
            event,
            TransportEvent::ClipOpened
        )),
        wait_event("controller", &mut controller_events, |event| matches!(
            event,
            TransportEvent::ClipOpened
        )),
    );

    // 同一条 DataChannel 是双向的，所以两端都拿得到发送句柄；控制器负责发。
    assert!(
        agent.clip().is_some(),
        "the agent has a clip sender once the channel opened"
    );
    let sender = controller
        .clip()
        .expect("the controller has a clip sender once clip opened");
    let mut receiver = agent
        .take_clip_receiver()
        .expect("the agent takes the clip receiver once clip opened");
    assert!(
        agent.take_clip_receiver().is_none(),
        "the clip receiver is handed out exactly once"
    );

    // 两条内容不同的短消息（ASCII + UTF-8 中文），字节逐条比对。
    let short_messages: [&[u8]; 2] = [b"first clipboard text", "第二段剪贴板文本".as_bytes()];
    for message in short_messages {
        sender
            .send(Bytes::copy_from_slice(message))
            .await
            .expect("enqueue a clip message");
    }
    for (index, expected) in short_messages.iter().enumerate() {
        let received = receive(&mut receiver, index).await;
        assert_eq!(
            &received[..],
            *expected,
            "clip message #{index} arrived changed, split or out of order"
        );
    }

    // 100 KiB：超过 SCTP 单条消息的 64 KiB 上限，只有分片才能通过。
    let large = Bytes::from(synthetic_message(LARGE_MESSAGE_BYTES));
    let fragments_before = receiver.received_fragments();
    sender
        .send(large.clone())
        .await
        .expect("enqueue the large clip message");
    let received = receive(&mut receiver, short_messages.len()).await;
    assert_eq!(
        received, large,
        "the 100 KiB message must arrive intact after reassembly"
    );
    let fragments = receiver.received_fragments() - fragments_before;
    assert!(
        fragments > 1,
        "a {LARGE_MESSAGE_BYTES}-byte message must be fragmented (got {fragments} fragment(s))"
    );

    // 超过 1 MiB 的消息在发送端就被拒绝，返回带类型的错误，且不占队列。
    assert_eq!(
        MAX_CLIP_MESSAGE_BYTES,
        1024 * 1024,
        "the product contract is a 1 MiB per-message limit"
    );
    let oversized = Bytes::from(vec![0xAB_u8; MAX_CLIP_MESSAGE_BYTES + 1]);
    match sender.send(oversized).await {
        Err(TransportError::MessageTooLarge { len, limit }) => {
            assert_eq!(len, MAX_CLIP_MESSAGE_BYTES + 1);
            assert_eq!(limit, MAX_CLIP_MESSAGE_BYTES);
        }
        Err(other) => panic!("an oversized clip message must be a typed error, got: {other}"),
        Ok(()) => panic!("an oversized clip message must be rejected"),
    }

    // 通道在拒绝之后仍然可用：这条必须原样到达。
    let after_rejection = Bytes::from_static(b"still usable after the rejection");
    sender
        .send(after_rejection.clone())
        .await
        .expect("send on the clip channel after a rejected message");
    let received = receive(&mut receiver, short_messages.len() + 1).await;
    assert_eq!(
        received, after_rejection,
        "the clip channel must stay usable after a rejected oversized message"
    );
    assert_eq!(
        receiver.received_messages(),
        (short_messages.len() + 2) as u64,
        "every message but the rejected one was delivered exactly once"
    );
    assert_eq!(
        receiver.dropped_messages(),
        0,
        "a lossless loopback run drops no message"
    );

    // 统计：两端都必须能读到报告；没有媒体流时计数可以是 0，但不允许自相矛盾。
    let agent_stats = agent.stats().await.expect("agent stats");
    let controller_stats = controller.stats().await.expect("controller stats");
    for (side, stats) in [("agent", agent_stats), ("controller", controller_stats)] {
        assert!(
            stats.bytes_sent >= stats.packets_sent,
            "{side}: every sent RTP packet carries at least one payload byte ({stats:?})"
        );
        assert!(
            stats.packets_sent == 0 || stats.bytes_sent > 0,
            "{side}: bytes sent cannot stay zero once packets were sent ({stats:?})"
        );
        assert!(
            stats.bytes_received >= stats.packets_received,
            "{side}: every received RTP packet carries at least one payload byte ({stats:?})"
        );
        assert!(
            stats.packets_received == 0 || stats.bytes_received > 0,
            "{side}: bytes received cannot stay zero once packets were received ({stats:?})"
        );
        if let Some(rtt_ms) = stats.rtt_ms {
            assert!(
                rtt_ms.is_finite() && rtt_ms >= 0.0,
                "{side}: an RTT that exists must be a finite non-negative number ({rtt_ms})"
            );
        }
        if let Some(fraction_lost) = stats.fraction_lost {
            assert!(
                (0.0..=1.0).contains(&fraction_lost),
                "{side}: a loss fraction that exists must be within 0..=1 ({fraction_lost})"
            );
        }
    }

    // 通道关闭也是可观察的：接收端不能永远挂着。
    controller.close().await.expect("close the controller");
    assert!(
        tokio::time::timeout(STEP_TIMEOUT, receiver.recv())
            .await
            .expect("the clip channel did not end before the deadline")
            .is_none(),
        "recv must report the channel end after the connection was closed"
    );
}
