//! 可重连的信令链路：稳定收发通道 + 指数退避重拨。
//!
//! [`SignalingClient::connect`](crate::SignalingClient::connect) 把一条 websocket 的
//! 读写任务直接暴露给调用方；连接一断，接收端就关闭。本模块提供另一种后端：
//! [`SignalingClient::connect_resilient`](crate::SignalingClient::connect_resilient)
//! 在前后两层之间加一个监督任务——
//!
//! - **对业务**始终是同一条有界发送队列与同一个接收端，重连不会换 channel；
//! - **对网络**每次重拨得到新 socket；旧 socket 的读取断开或写入失败只是「该重拨了」；
//! - 重拨按 [`ReconnectPolicy`] 退避（1s→2s→4s…封顶 30s，带抖动），次数可配；
//! - 受控端身份在每次重连成功后自动重新注册（`register`），因此重连后设备重新在线；
//! - 重连成功时把「代数」（generation）加一，握手门面据此判断「这次握手已经不属于
//!   新连接」——服务端在旧 socket 断开时已经销毁会话，不能拿旧 `session_id` 继续。
//!
//! # 断线期间的发送语义
//!
//! `send` 仍是 `try_send`：入队成功不代表已上线。重连成功后先**丢弃**旧连接留下的
//! 待发消息（它们属于已经失效的信令会话，例如旧 `session_id` 的候选），再开始转发
//! 新消息。这与 `SignalingClient` 原有文档一致，且避免重连后首包是过期会话的数据。
//!
//! # 媒体
//!
//! 本模块只碰信令 socket，不持有、也不关闭任何媒体传输。会话建立后信令重连不会让
//! 媒体流断开；这一点由调用方（会话门面）的结构保证，见 `reachly-session`。

use std::sync::Arc;

use futures_util::future::BoxFuture;
use reachly_protocol::identity::DeviceIdentity;
use reachly_protocol::messages::{Envelope, RegisterRequest, envelope::Body};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::SignalingClient;
use crate::backoff::{Jitter, ReconnectPolicy, Sleeper};
use crate::error::ClientError;

/// 发送队列容量；与单连接客户端一致（见 [`crate::SignalingClient`] 的文档）。
pub(crate) const OUTBOUND_CAPACITY: usize = 64;
/// 业务侧接收队列容量；监督任务在队列满时反压 socket 读取，不丢会话消息。
pub(crate) const INBOUND_CAPACITY: usize = 64;

/// 一条活的信令 socket；重连时换掉，业务看不到。
pub trait SignalingSocket: Send + Sync {
    /// 把消息排入该 socket 的发送队列。
    fn send(&self, envelope: Envelope) -> Result<(), ClientError>;

    /// 发送 `RegisterRequest`；受控端在每次重连成功后调用。
    fn register(&self, identity: &DeviceIdentity) -> Result<(), ClientError> {
        self.send(Envelope::new(
            Body::RegisterRequest(RegisterRequest {
                public_key: identity.public_key().to_vec(),
                device_id: identity.device_id().as_str().to_string(),
            }),
            0,
        ))
    }
}

/// 一次拨号的结果：活的 socket 与它的事件接收端。
pub type DialResult = Result<(Arc<dyn SignalingSocket>, mpsc::Receiver<Envelope>), ClientError>;

/// 建一条新信令连接；生产实现是 websocket，测试注入 fake。
pub trait Dialer: Send + Sync {
    /// 拨号并返回 socket 与它的事件接收端；失败表示该次尝试不成功。
    fn dial<'a>(&'a self, url: &'a str) -> BoxFuture<'a, DialResult>;
}

/// 生产拨号器：`SignalingClient::connect`（含 wss 支持）。
#[derive(Clone, Copy, Debug, Default)]
pub struct WebSocketDialer;

impl Dialer for WebSocketDialer {
    fn dial<'a>(&'a self, url: &'a str) -> BoxFuture<'a, DialResult> {
        Box::pin(async move {
            let (client, incoming) = SignalingClient::connect(url).await?;
            let socket: Arc<dyn SignalingSocket> = Arc::new(client);
            Ok((socket, incoming))
        })
    }
}

/// 一次建连的参数；合在一起是为了让 `connect_resilient` 的签名可读。
pub(crate) struct LinkConfig {
    pub(crate) url: String,
    pub(crate) policy: ReconnectPolicy,
    pub(crate) dialer: Arc<dyn Dialer>,
    pub(crate) sleeper: Arc<dyn Sleeper>,
    pub(crate) jitter: Arc<dyn Jitter>,
    pub(crate) identity: Option<DeviceIdentity>,
}

/// 初次建连（含预算内的重试）并启动监督任务。
///
/// 返回业务侧的发送队列、接收端、监督任务句柄与代数观察端。初次建连成功时注册
/// 身份（若提供）；之后每次重连成功都会再注册一次。
pub(crate) async fn connect(
    config: LinkConfig,
) -> Result<
    (
        mpsc::Sender<Envelope>,
        mpsc::Receiver<Envelope>,
        JoinHandle<()>,
        watch::Sender<u64>,
    ),
    ClientError,
> {
    let LinkConfig {
        url,
        policy,
        dialer,
        sleeper,
        jitter,
        identity,
    } = config;

    let mut attempts = 0u32;
    let first: Result<_, ClientError> = loop {
        attempts += 1;
        match dialer.dial(&url).await {
            Ok((socket, incoming)) => break Ok((socket, incoming)),
            Err(error) => {
                tracing::warn!(attempt = attempts, %error, "signaling connection attempt failed");
                let Some(delay) = policy.delay(attempts, jitter.next()) else {
                    break Err(ClientError::Connect {
                        attempts,
                        last: error.to_string(),
                    });
                };
                sleeper.sleep(delay).await;
            }
        }
    };

    let (socket, incoming) = first?;
    if let Some(identity) = &identity
        && let Err(error) = socket.register(identity)
    {
        return Err(error);
    }

    let (out_tx, out_rx) = mpsc::channel::<Envelope>(OUTBOUND_CAPACITY);
    let (in_tx, in_rx) = mpsc::channel::<Envelope>(INBOUND_CAPACITY);
    let (generation_tx, _) = watch::channel(0u64);

    let supervisor = Supervisor {
        url,
        policy,
        dialer,
        sleeper,
        jitter,
        identity,
        out_rx,
        in_tx,
        generation: generation_tx.clone(),
    };
    let task = tokio::spawn(supervisor.run(socket, incoming));
    Ok((out_tx, in_rx, task, generation_tx))
}

/// 在「业务队列」与「当前 socket」之间搬运消息，socket 一断就退避重拨。
struct Supervisor {
    url: String,
    policy: ReconnectPolicy,
    dialer: Arc<dyn Dialer>,
    sleeper: Arc<dyn Sleeper>,
    jitter: Arc<dyn Jitter>,
    identity: Option<DeviceIdentity>,
    out_rx: mpsc::Receiver<Envelope>,
    in_tx: mpsc::Sender<Envelope>,
    generation: watch::Sender<u64>,
}

impl Supervisor {
    async fn run(
        mut self,
        mut socket: Arc<dyn SignalingSocket>,
        mut incoming: mpsc::Receiver<Envelope>,
    ) {
        loop {
            match self.pump(&socket, &mut incoming).await {
                PumpEnd::BusinessGone => return,
                PumpEnd::SocketLost => {}
            }

            // 旧连接留下的待发消息属于已经失效的信令会话；丢弃它们，避免重连后第一包
            // 是旧 session_id 的候选或 SDP。
            let mut dropped = 0usize;
            while self.out_rx.try_recv().is_ok() {
                dropped += 1;
            }
            if dropped > 0 {
                tracing::debug!(
                    dropped,
                    "dropping signaling messages queued for the dead connection"
                );
            }

            let mut attempt = 0u32;
            loop {
                attempt += 1;
                let Some(delay) = self.policy.delay(attempt, self.jitter.next()) else {
                    tracing::warn!(
                        attempts = attempt.saturating_sub(1),
                        "giving up on signaling reconnection"
                    );
                    return;
                };
                self.sleeper.sleep(delay).await;

                match self.dialer.dial(&self.url).await {
                    Ok((new_socket, new_incoming)) => {
                        if let Some(identity) = &self.identity
                            && let Err(error) = new_socket.register(identity)
                        {
                            tracing::warn!(
                                attempt,
                                %error,
                                "registering after a signaling reconnect failed"
                            );
                            continue;
                        }
                        socket = new_socket;
                        incoming = new_incoming;
                        break;
                    }
                    Err(error) => {
                        tracing::warn!(
                            attempt,
                            %error,
                            "signaling reconnect attempt failed"
                        );
                    }
                }
            }

            self.generation.send_modify(|generation| *generation += 1);
            tracing::info!(
                generation = *self.generation.borrow(),
                "signaling reconnected; media transport left untouched"
            );
        }
    }

    /// 转发两个方向，直到任一侧结束。
    async fn pump(
        &mut self,
        socket: &Arc<dyn SignalingSocket>,
        incoming: &mut mpsc::Receiver<Envelope>,
    ) -> PumpEnd {
        loop {
            tokio::select! {
                outbound = self.out_rx.recv() => match outbound {
                    Some(envelope) => {
                        if let Err(error) = socket.send(envelope) {
                            tracing::debug!(%error, "writing to the signaling socket failed");
                            return PumpEnd::SocketLost;
                        }
                    }
                    // 业务侧丢弃了客户端：没有下一条连接要服务。
                    None => return PumpEnd::BusinessGone,
                },
                envelope = incoming.recv() => match envelope {
                    Some(envelope) => {
                        if self.in_tx.send(envelope).await.is_err() {
                            return PumpEnd::BusinessGone;
                        }
                    }
                    None => return PumpEnd::SocketLost,
                },
            }
        }
    }
}

/// 转发循环的结束原因。
enum PumpEnd {
    /// 业务侧不再需要这条链路（客户端被丢弃或接收端关闭）。
    BusinessGone,
    /// 当前 socket 断了，需要退避重拨。
    SocketLost,
}
