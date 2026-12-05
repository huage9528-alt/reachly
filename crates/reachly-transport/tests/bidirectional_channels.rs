//! 真实 `WebrtcTransport` 回环：`ctrl` 与 `clip` 两条 DataChannel 双向都可用。
//!
//! session 门面把 `WebrtcTransport::{ctrl, take_ctrl_receiver, clip, take_clip_receiver}` 包装成
//! `CtrlEndpoints` / `ClipEndpoints`，M4 让 agent 也发送 `DisplayList`/剪贴板文本、controller 也
//! 接收它们。fake 后端当然能通过，所以这里用**真实**的 PeerConnection 证明底层适配器确实在两侧
//! 都交付 sender（可反复取）与 take-once receiver（只交付一次），并让四条方向各传一条消息。
//!
//! 所有等待都有截止时间（没有 `sleep` 用来排序）：失败时报告是哪一步超时。

use std::time::Duration;

use bytes::Bytes;
use reachly_transport::{ClipReceiver, CtrlReceiver, PeerConfig, TransportEvent, WebrtcTransport};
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

/// 等到 `ctrl` 与 `clip` **两条**通道都打开，最多 [`STEP_TIMEOUT`]。
async fn wait_both_channels(side: &str, events: &mut broadcast::Receiver<TransportEvent>) {
    let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
    let (mut ctrl_opened, mut clip_opened) = (false, false);
    while !(ctrl_opened && clip_opened) {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .unwrap_or_else(|_| panic!("{side}: both channels did not open before the deadline"))
            .unwrap_or_else(|error| panic!("{side}: transport event channel closed: {error}"));
        match event {
            TransportEvent::CtrlOpened => ctrl_opened = true,
            TransportEvent::ClipOpened => clip_opened = true,
            // 候选、视频轨等与此无关。
            _ => {}
        }
    }
}

async fn receive_ctrl(receiver: &mut CtrlReceiver, direction: &str) -> Bytes {
    tokio::time::timeout(STEP_TIMEOUT, receiver.recv())
        .await
        .unwrap_or_else(|_| panic!("{direction}: ctrl record did not arrive before the deadline"))
        .unwrap_or_else(|| panic!("{direction}: the ctrl channel closed before the record"))
}

async fn receive_clip(receiver: &mut ClipReceiver, direction: &str) -> Bytes {
    tokio::time::timeout(STEP_TIMEOUT, receiver.recv())
        .await
        .unwrap_or_else(|_| panic!("{direction}: clip text did not arrive before the deadline"))
        .unwrap_or_else(|| panic!("{direction}: the clip channel closed before the text"))
}

#[tokio::test(flavor = "multi_thread")]
async fn both_real_data_channels_are_bidirectional_and_handles_are_take_once() {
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

    tokio::join!(
        wait_both_channels("agent", &mut agent_events),
        wait_both_channels("controller", &mut controller_events),
    );

    // 两侧都能拿到发送端（sender 是克隆句柄，不消耗），也都能取走接收端（take-once）。
    let agent_ctrl = agent.ctrl().expect("agent ctrl sender after CtrlOpened");
    assert!(agent.ctrl().is_some(), "ctrl senders are reusable handles");
    let agent_clip = agent.clip().expect("agent clip sender after ClipOpened");
    assert!(agent.clip().is_some(), "clip senders are reusable handles");
    let mut agent_ctrl_rx = agent
        .take_ctrl_receiver()
        .expect("agent takes the ctrl receiver");
    assert!(
        agent.take_ctrl_receiver().is_none(),
        "ctrl receiver is take-once"
    );
    let mut agent_clip_rx = agent
        .take_clip_receiver()
        .expect("agent takes the clip receiver");
    assert!(
        agent.take_clip_receiver().is_none(),
        "clip receiver is take-once"
    );

    let controller_ctrl = controller
        .ctrl()
        .expect("controller ctrl sender after CtrlOpened");
    assert!(controller.ctrl().is_some());
    let controller_clip = controller
        .clip()
        .expect("controller clip sender after ClipOpened");
    assert!(controller.clip().is_some());
    let mut controller_ctrl_rx = controller
        .take_ctrl_receiver()
        .expect("controller takes the ctrl receiver");
    assert!(controller.take_ctrl_receiver().is_none());
    let mut controller_clip_rx = controller
        .take_clip_receiver()
        .expect("controller takes the clip receiver");
    assert!(controller.take_clip_receiver().is_none());

    // 四条方向各传一条消息：两条通道在两个方向上都真的可用。
    agent_ctrl
        .send(Bytes::from_static(b"agent -> controller ctrl"))
        .await
        .expect("agent sends a ctrl record");
    assert_eq!(
        &receive_ctrl(&mut controller_ctrl_rx, "agent -> controller ctrl").await[..],
        b"agent -> controller ctrl"
    );

    controller_ctrl
        .send(Bytes::from_static(b"controller -> agent ctrl"))
        .await
        .expect("controller sends a ctrl record");
    assert_eq!(
        &receive_ctrl(&mut agent_ctrl_rx, "controller -> agent ctrl").await[..],
        b"controller -> agent ctrl"
    );

    agent_clip
        .send(Bytes::from_static("agent -> controller 剪贴板".as_bytes()))
        .await
        .expect("agent sends clipboard text");
    assert_eq!(
        &receive_clip(&mut controller_clip_rx, "agent -> controller clip").await[..],
        "agent -> controller 剪贴板".as_bytes()
    );

    controller_clip
        .send(Bytes::from_static("controller -> agent 剪贴板".as_bytes()))
        .await
        .expect("controller sends clipboard text");
    assert_eq!(
        &receive_clip(&mut agent_clip_rx, "controller -> agent clip").await[..],
        "controller -> agent 剪贴板".as_bytes()
    );

    agent.close().await.expect("close the agent");
}
