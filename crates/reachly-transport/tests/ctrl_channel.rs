//! `ctrl` DataChannel 的回环测试。
//!
//! agent（offerer）在建 offer 之前创建 `ctrl` 通道，controller（answerer）在
//! `on_data_channel` 里收下它；连上之后 controller 发三条输入记录，agent 必须
//! 逐条、按序收到**完全相同**的字节 —— 一条 DataChannel 消息恰好是一条编码记录，
//! 传输层不拆包、不拼包。
//!
//! 所有等待都有截止时间（没有 `sleep` 用来排序）：失败时报告是哪一步超时。

use std::time::Duration;

use bytes::Bytes;
use reachly_transport::{PeerConfig, TransportEvent, WebrtcTransport};
use tokio::sync::broadcast;

/// 每一步的等待上限：loopback 上正常是毫秒级，超过说明有东西卡住了。
const STEP_TIMEOUT: Duration = Duration::from_secs(10);

/// 测试只绑回环，不碰真实网卡。
fn loopback_config() -> PeerConfig {
    PeerConfig {
        udp_addrs: vec!["127.0.0.1:0".to_owned()],
        ..PeerConfig::default()
    }
}

/// 等到 [`TransportEvent::CtrlOpened`]，最多 [`STEP_TIMEOUT`]。
async fn wait_ctrl_opened(side: &str, events: &mut broadcast::Receiver<TransportEvent>) {
    let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .unwrap_or_else(|_| panic!("{side}: no transport event before the deadline"))
            .unwrap_or_else(|error| panic!("{side}: transport event channel closed: {error}"));
        if matches!(event, TransportEvent::CtrlOpened) {
            return;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_channel_delivers_records_in_order() {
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

    // `CtrlOpened` 是「通道可以用了」的唯一信号，两端都等到它，不靠 sleep 排序。
    tokio::join!(
        wait_ctrl_opened("agent", &mut agent_events),
        wait_ctrl_opened("controller", &mut controller_events),
    );

    let sender = controller
        .ctrl()
        .expect("the controller has a sender once ctrl opened");
    let mut receiver = agent
        .take_ctrl_receiver()
        .expect("the agent takes the receiver once ctrl opened");
    assert!(
        agent.take_ctrl_receiver().is_none(),
        "the receiver is handed out exactly once"
    );

    // 三条记录覆盖不同的记录长度（Move / Button / ReleaseAll），字节逐条比对。
    let records: [&[u8]; 3] = [&[1, 0x34, 0x12, 0x78, 0x56], &[2, 0x00, 0x01], &[5]];
    for record in records {
        sender
            .send(Bytes::copy_from_slice(record))
            .await
            .expect("enqueue a ctrl record");
    }

    for (index, expected) in records.iter().enumerate() {
        let received = tokio::time::timeout(STEP_TIMEOUT, receiver.recv())
            .await
            .unwrap_or_else(|_| panic!("ctrl record #{index} did not arrive before the deadline"))
            .unwrap_or_else(|| panic!("the ctrl channel closed before record #{index}"));
        assert_eq!(
            &received[..],
            *expected,
            "ctrl record #{index} arrived changed, split or out of order"
        );
    }

    // 通道关闭也是可观察的：接收端不能永远挂着。
    controller.close().await.expect("close the controller");
    assert!(
        tokio::time::timeout(STEP_TIMEOUT, receiver.recv())
            .await
            .expect("the ctrl channel did not end before the deadline")
            .is_none(),
        "recv must report the channel end after it was closed"
    );
}
