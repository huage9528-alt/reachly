//! 可重连信令链路的门面测试：fake 拨号器 + 记录型时钟，不碰真实网络。
//!
//! 覆盖：初次建连的退避重试、预算耗尽、断线后的自动重拨、每次重连重新注册、
//! 收发通道跨重连保持同一份、以及重连代数通知。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use reachly_protocol::identity::DeviceIdentity;
use reachly_protocol::messages::{Envelope, Heartbeat, envelope::Body};
use reachly_signaling::{
    ClientError, Dialer, Jitter, ReconnectPolicy, SignalingClient, SignalingSocket, Sleeper,
};
use tokio::sync::{Notify, mpsc};

const URL: &str = "ws://fake.invalid/ws";
const STEP_TIMEOUT: Duration = Duration::from_secs(2);

/// fake 拨号器与它产生的 socket 共享的状态。
#[derive(Default)]
struct Control {
    /// 剩余拨号结果：`true` 成功，`false` 失败；耗尽后一律成功。
    script: Mutex<VecDeque<bool>>,
    dials: AtomicUsize,
    registers: AtomicUsize,
    sent: Mutex<Vec<Envelope>>,
    /// 当前 socket 的「服务端 → 客户端」通道；`kill` 时丢弃它来模拟断线。
    incoming: Mutex<Option<mpsc::Sender<Envelope>>>,
    /// 每次成功的拨号或发送都唤醒等待方，避免测试轮询。
    dialed: Notify,
    sent_event: Notify,
}

impl Control {
    fn fail_next(&self, failures: usize) {
        let mut script = self.script.lock().expect("script is not poisoned");
        for _ in 0..failures {
            script.push_back(false);
        }
    }

    /// 模拟当前信令连接断开：服务端到客户端的通道被丢弃。
    fn kill(&self) {
        self.incoming
            .lock()
            .expect("incoming slot is not poisoned")
            .take();
    }

    /// 模拟服务端下发一条消息。
    fn deliver(&self, envelope: Envelope) {
        let sender = self
            .incoming
            .lock()
            .expect("incoming slot is not poisoned")
            .clone();
        if let Some(sender) = sender {
            sender
                .try_send(envelope)
                .expect("the test receiver has capacity");
        }
    }

    fn sent(&self) -> Vec<Envelope> {
        self.sent
            .lock()
            .expect("sent record is not poisoned")
            .clone()
    }
}

struct FakeSocket {
    control: Arc<Control>,
}

impl SignalingSocket for FakeSocket {
    fn send(&self, envelope: Envelope) -> Result<(), ClientError> {
        self.control
            .sent
            .lock()
            .expect("sent record is not poisoned")
            .push(envelope);
        self.control.sent_event.notify_one();
        Ok(())
    }

    fn register(&self, _identity: &DeviceIdentity) -> Result<(), ClientError> {
        self.control.registers.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

struct FakeDialer {
    control: Arc<Control>,
}

impl Dialer for FakeDialer {
    fn dial<'a>(
        &'a self,
        _url: &'a str,
    ) -> BoxFuture<'a, Result<(Arc<dyn SignalingSocket>, mpsc::Receiver<Envelope>), ClientError>>
    {
        Box::pin(async move {
            self.control.dials.fetch_add(1, Ordering::Relaxed);
            let succeeds = self
                .control
                .script
                .lock()
                .expect("script is not poisoned")
                .pop_front()
                .unwrap_or(true);
            if !succeeds {
                return Err(ClientError::WebSocket("scripted failure".to_owned()));
            }
            let (tx, rx) = mpsc::channel(8);
            *self
                .control
                .incoming
                .lock()
                .expect("incoming slot is not poisoned") = Some(tx);
            self.control.dialed.notify_one();
            let socket: Arc<dyn SignalingSocket> = Arc::new(FakeSocket {
                control: Arc::clone(&self.control),
            });
            Ok((socket, rx))
        })
    }
}

/// 记录等待时长、立即返回的时钟；重连调度因此完全确定，不用真实 sleep。
#[derive(Default)]
struct RecordingSleeper {
    sleeps: Mutex<Vec<Duration>>,
}

impl Sleeper for RecordingSleeper {
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        self.sleeps
            .lock()
            .expect("sleep record is not poisoned")
            .push(duration);
        Box::pin(std::future::ready(()))
    }
}

/// 固定零抖动，便于断言 1s/2s/4s。
struct NoJitter;

impl Jitter for NoJitter {
    fn next(&self) -> f64 {
        0.0
    }
}

fn policy(max_attempts: u32) -> ReconnectPolicy {
    ReconnectPolicy {
        initial: Duration::from_secs(1),
        max: Duration::from_secs(30),
        max_attempts,
    }
}

async fn connect(
    control: Arc<Control>,
    sleeper: Arc<RecordingSleeper>,
    policy: ReconnectPolicy,
    identity: Option<DeviceIdentity>,
) -> Result<(SignalingClient, mpsc::Receiver<Envelope>), ClientError> {
    SignalingClient::connect_resilient(
        URL,
        policy,
        Arc::new(FakeDialer { control }),
        sleeper,
        Arc::new(NoJitter),
        identity,
    )
    .await
}

async fn wait_for(condition: impl Fn() -> bool, notify: &Notify, what: &str) {
    tokio::time::timeout(STEP_TIMEOUT, async {
        loop {
            if condition() {
                return;
            }
            notify.notified().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

#[tokio::test]
async fn initial_connection_retries_with_exponential_backoff() {
    let control = Arc::new(Control::default());
    control.fail_next(2);
    let sleeper = Arc::new(RecordingSleeper::default());

    let identity = DeviceIdentity::from_seed([7u8; 32]);
    let (client, _incoming) = connect(
        Arc::clone(&control),
        Arc::clone(&sleeper),
        policy(3),
        Some(identity),
    )
    .await
    .expect("the third attempt succeeds");

    assert_eq!(
        control.dials.load(Ordering::Relaxed),
        3,
        "two scripted failures plus the successful attempt"
    );
    assert_eq!(
        *sleeper.sleeps.lock().expect("sleep record"),
        vec![Duration::from_secs(1), Duration::from_secs(2)],
        "the waits follow 1s, 2s and no wait after the successful dial"
    );
    assert_eq!(
        control.registers.load(Ordering::Relaxed),
        1,
        "the first successful connection registers the device"
    );

    client
        .send(Envelope::new(Body::Heartbeat(Heartbeat { seq: 1 }), 1))
        .expect("a send after connect is queued");
    wait_for(
        || !control.sent().is_empty(),
        &control.sent_event,
        "the first message to reach the socket",
    )
    .await;
}

#[tokio::test]
async fn the_connection_budget_is_reported_and_no_retry_happens_after_it() {
    let control = Arc::new(Control::default());
    control.fail_next(10);
    let sleeper = Arc::new(RecordingSleeper::default());

    let error = match connect(Arc::clone(&control), Arc::clone(&sleeper), policy(3), None).await {
        Ok(_) => panic!("three retries are not enough for a dead endpoint"),
        Err(error) => error,
    };

    match error {
        ClientError::Connect { attempts, last } => {
            assert_eq!(attempts, 4, "one initial dial plus three retries");
            assert!(last.contains("scripted failure"), "the last cause is kept");
        }
        other => panic!("expected ClientError::Connect, got {other:?}"),
    }
    assert_eq!(
        *sleeper.sleeps.lock().expect("sleep record"),
        vec![
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_secs(4),
        ],
        "the retry schedule is the documented exponential one"
    );
    assert_eq!(control.dials.load(Ordering::Relaxed), 4);
}

#[tokio::test]
async fn a_dead_socket_is_redialed_re_registered_and_the_generation_advances() {
    let control = Arc::new(Control::default());
    let sleeper = Arc::new(RecordingSleeper::default());
    let identity = DeviceIdentity::from_seed([8u8; 32]);
    let (client, _incoming) = connect(
        Arc::clone(&control),
        Arc::clone(&sleeper),
        policy(4),
        Some(identity),
    )
    .await
    .expect("the first dial succeeds");
    let mut generation = client.generation();

    wait_for(
        || control.dials.load(Ordering::Relaxed) == 1,
        &control.dialed,
        "the first socket",
    )
    .await;

    // The socket dies; the supervisor must dial again and re-register without the client
    // being told. A message sent around the reconnect still reaches the new socket.
    control.kill();
    client
        .send(Envelope::new(Body::Heartbeat(Heartbeat { seq: 2 }), 2))
        .expect("the stable queue accepts a message during the outage");
    wait_for(
        || control.registers.load(Ordering::Relaxed) == 2,
        &control.dialed,
        "the re-registration after reconnecting",
    )
    .await;

    tokio::time::timeout(STEP_TIMEOUT, generation.changed())
        .await
        .expect("the generation watch fires on a reconnect")
        .expect("the generation watch stays open");
    assert_eq!(
        *generation.borrow(),
        1,
        "the first reconnect is generation 1"
    );
    assert_eq!(
        control.dials.load(Ordering::Relaxed),
        2,
        "exactly one redial for one dead socket"
    );
}

#[tokio::test]
async fn the_incoming_receiver_survives_a_reconnect() {
    let control = Arc::new(Control::default());
    let sleeper = Arc::new(RecordingSleeper::default());
    let (client, mut incoming) = connect(Arc::clone(&control), sleeper, policy(3), None)
        .await
        .expect("connect");

    control.deliver(Envelope::new(Body::Heartbeat(Heartbeat { seq: 11 }), 11));
    let first = tokio::time::timeout(STEP_TIMEOUT, incoming.recv())
        .await
        .expect("a message before the reconnect")
        .expect("the stable receiver stays open");
    assert!(matches!(
        first.body,
        Some(Body::Heartbeat(Heartbeat { seq: 11 }))
    ));

    control.kill();
    wait_for(
        || control.dials.load(Ordering::Relaxed) == 2,
        &control.dialed,
        "the redial",
    )
    .await;

    control.deliver(Envelope::new(Body::Heartbeat(Heartbeat { seq: 12 }), 12));
    let second = tokio::time::timeout(STEP_TIMEOUT, incoming.recv())
        .await
        .expect("a message after the reconnect")
        .expect("the same receiver delivers messages from the new socket");
    assert!(matches!(
        second.body,
        Some(Body::Heartbeat(Heartbeat { seq: 12 }))
    ));
    drop(client);
}
