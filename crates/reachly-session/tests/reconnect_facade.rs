//! 会话门面 + fake 拨号器的重连测试。
//!
//! 覆盖门面实际调用的构造路径：受控端注册与控端连接都走可重连链路，初次拨号失败按
//! [`SessionConfig::reconnect`] 的节奏重试。真实 websocket 的行为由
//! `reachly-signaling/tests/reconnect.rs` 覆盖；这里不碰网络，也不 sleep。

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use reachly_protocol::identity::DeviceIdentity;
use reachly_protocol::messages::{Envelope, RegisterResponse, envelope::Body};
use reachly_session::{
    AgentSession, ControllerSession, IceConfig, MediaBackend, MediaHandle, SessionConfig,
    SessionError, SignalingRuntime,
};
use reachly_signaling::{ClientError, Dialer, Jitter, ReconnectPolicy, SignalingSocket, Sleeper};
use tokio::sync::mpsc;

const URL: &str = "ws://fake.invalid/ws";
const PASSWORD: &str = "pass1234";

/// 只统计拨号次数的 fake 拨号器；前 `failures` 次拨号失败。
struct FakeDialer {
    failures: Arc<Mutex<VecDeque<bool>>>,
    dials: Arc<AtomicUsize>,
}

/// 与 `reachly_signaling::Dialer` 的 `BoxFuture` 相同的类型（避免为测试新增依赖）。
type DialFuture<'a> = Pin<
    Box<
        dyn Future<
                Output = Result<(Arc<dyn SignalingSocket>, mpsc::Receiver<Envelope>), ClientError>,
            > + Send
            + 'a,
    >,
>;

impl Dialer for FakeDialer {
    fn dial<'a>(&'a self, _url: &'a str) -> DialFuture<'a> {
        Box::pin(async move {
            self.dials.fetch_add(1, Ordering::Relaxed);
            let succeeds = self
                .failures
                .lock()
                .expect("the failure script is not poisoned")
                .pop_front()
                .unwrap_or(true);
            if !succeeds {
                return Err(ClientError::WebSocket("scripted failure".to_owned()));
            }
            let (tx, rx) = mpsc::channel(8);
            let socket: Arc<dyn SignalingSocket> = Arc::new(FakeSocket { tx });
            Ok((socket, rx))
        })
    }
}

/// fake socket：注册时立刻回一条 `RegisterResponse{ok:true}`（服务端行为的替身）。
struct FakeSocket {
    tx: mpsc::Sender<Envelope>,
}

impl SignalingSocket for FakeSocket {
    fn send(&self, envelope: Envelope) -> Result<(), ClientError> {
        let tx = self.tx.clone();
        tokio::spawn(async move {
            if matches!(&envelope.body, Some(Body::RegisterRequest(_))) {
                let _ = tx
                    .send(Envelope::new(
                        Body::RegisterResponse(RegisterResponse {
                            ok: true,
                            error: String::new(),
                        }),
                        0,
                    ))
                    .await;
            }
        });
        Ok(())
    }

    fn register(&self, _identity: &DeviceIdentity) -> Result<(), ClientError> {
        self.send(Envelope::new(
            Body::RegisterRequest(reachly_protocol::messages::RegisterRequest {
                public_key: vec![0u8; 32],
                device_id: "123456789".to_owned(),
            }),
            0,
        ))
    }
}

#[derive(Default)]
struct RecordingSleeper {
    sleeps: Mutex<Vec<Duration>>,
}

impl Sleeper for RecordingSleeper {
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        self.sleeps
            .lock()
            .expect("the sleep record is not poisoned")
            .push(duration);
        Box::pin(std::future::ready(()))
    }
}

struct NoJitter;

impl Jitter for NoJitter {
    fn next(&self) -> f64 {
        0.0
    }
}

/// 注册测试不需要媒体；任何建连尝试都明确失败，而不是悄悄返回一个假句柄。
struct NoMedia;

#[async_trait::async_trait]
impl MediaBackend for NoMedia {
    async fn create_offerer(&self, _ice: IceConfig) -> Result<MediaHandle, SessionError> {
        Err(SessionError::Protocol(
            "the reconnect facade test does not create media".to_owned(),
        ))
    }

    async fn create_answerer(&self, _ice: IceConfig) -> Result<MediaHandle, SessionError> {
        Err(SessionError::Protocol(
            "the reconnect facade test does not create media".to_owned(),
        ))
    }
}

fn config(max_attempts: u32) -> SessionConfig {
    SessionConfig {
        handshake_timeout: Duration::from_secs(1),
        reconnect: ReconnectPolicy {
            initial: Duration::from_secs(1),
            max: Duration::from_secs(30),
            max_attempts,
        },
        ..SessionConfig::default()
    }
}

fn runtime(failures: usize) -> (SignalingRuntime, Arc<AtomicUsize>, Arc<RecordingSleeper>) {
    let (dialer, dials) = dialer(failures);
    let sleeper = Arc::new(RecordingSleeper::default());
    let runtime = SignalingRuntime {
        dialer,
        sleeper: Arc::clone(&sleeper) as Arc<dyn Sleeper>,
        jitter: Arc::new(NoJitter),
    };
    (runtime, dials, sleeper)
}

fn dialer(failures: usize) -> (Arc<dyn Dialer>, Arc<AtomicUsize>) {
    let dials = Arc::new(AtomicUsize::new(0));
    let mut script = VecDeque::new();
    for _ in 0..failures {
        script.push_back(false);
    }
    let dialer: Arc<dyn Dialer> = Arc::new(FakeDialer {
        failures: Arc::new(Mutex::new(script)),
        dials: Arc::clone(&dials),
    });
    (dialer, dials)
}

#[tokio::test]
async fn the_agent_facade_retries_registration_through_the_reconnect_link() {
    let (runtime, dials, sleeper) = runtime(2);
    let identity = DeviceIdentity::from_seed([31u8; 32]);

    let agent = AgentSession::register_with_runtime(
        URL,
        identity,
        PASSWORD,
        Arc::new(NoMedia),
        config(3),
        runtime,
    )
    .await
    .expect("the third dial plus the scripted RegisterResponse registers the agent");

    assert_eq!(
        dials.load(Ordering::Relaxed),
        3,
        "two failures then the successful dial"
    );
    assert_eq!(
        *sleeper.sleeps.lock().expect("sleep record"),
        vec![Duration::from_secs(1), Duration::from_secs(2)],
        "the facade uses the configured backoff schedule, not an immediate retry"
    );
    drop(agent);
}

#[tokio::test]
async fn the_controller_facade_reports_an_exhausted_reconnect_budget() {
    let (runtime, dials, sleeper) = runtime(10);

    let error = match ControllerSession::connect_with_runtime(
        URL,
        "123456789",
        PASSWORD,
        Arc::new(NoMedia),
        config(2),
        runtime,
    )
    .await
    {
        Ok(_) => panic!("an always-failing dialer must not produce a session"),
        Err(error) => error,
    };

    match error {
        SessionError::Signaling(ClientError::Connect { attempts, last }) => {
            assert_eq!(attempts, 3, "one initial dial plus two retries");
            assert!(last.contains("scripted failure"));
        }
        other => panic!("expected a Connect error, got {other:?}"),
    }
    assert_eq!(
        *sleeper.sleeps.lock().expect("sleep record"),
        vec![Duration::from_secs(1), Duration::from_secs(2)]
    );
    assert_eq!(dials.load(Ordering::Relaxed), 3);
}
