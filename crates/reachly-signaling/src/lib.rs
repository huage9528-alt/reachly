//! 信令 WebSocket 客户端：单连接客户端与可重连链路。
//!
//! [`SignalingClient::connect`] 建立一条 websocket 并交出客户端与接收端；连接断开后
//! 接收端关闭，不会有第二条连接。
//!
//! [`SignalingClient::connect_resilient`] 在同样的 API 后面加一个监督任务：断线后按
//! 指数退避（1s→2s→4s…封顶 30s，带抖动）重拨，业务侧的发送队列与接收端保持不变；
//! 受控端在每次重连成功后自动重新注册。实现与语义见 [`link`] 模块文档。
//!
//! `drop` 会中止后台任务，不保证发出 WebSocket Close 帧；未写出的已入队消息会被丢弃。
//! `send` 返回 `Ok` 只代表入队，不代表对端已经收到。

pub mod backoff;
pub mod error;
pub mod link;
pub mod tls;

use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use reachly_protocol::identity::DeviceIdentity;
use reachly_protocol::messages::{Envelope, RegisterRequest, envelope::Body};
use reachly_protocol::{decode, encode, validate};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_tungstenite::Connector;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

pub use backoff::{Jitter, RandomJitter, ReconnectPolicy, Sleeper, TokioSleeper};
pub use error::ClientError;
pub use link::{DialResult, Dialer, SignalingSocket, WebSocketDialer};

/// 与服务端 `ws_handler` 对齐的帧/消息上限：合法信封远小于 64 KiB。
const MAX_MESSAGE_SIZE: usize = 64 * 1024;

/// 单条连接的后台任务。
enum Tasks {
    /// 直接连接：一条写任务 + 一条读任务。
    Direct {
        writer: JoinHandle<()>,
        reader: JoinHandle<()>,
    },
    /// 可重连连接：一个监督任务同时负责读写与重拨。
    Reconnecting { supervisor: JoinHandle<()> },
}

/// 信令 WebSocket 客户端。
///
/// `drop` 会中止后台任务，不保证发出 WebSocket Close 帧，且未写出的已入队消息会被丢弃；
/// `send` 返回 `Ok` 只代表入队。需要「消息确已送达」的调用方必须自行等待对端应答。
pub struct SignalingClient {
    tx: mpsc::Sender<Envelope>,
    tasks: Tasks,
    /// 每成功重连一次加一；直接连接从不变化。会话层用它识别「握手已经被断线打断」。
    generation: watch::Sender<u64>,
}

impl SignalingClient {
    /// 建立一条单连接客户端。
    ///
    /// `wss://` 的 TLS 配置由本 crate 显式构建（见 `tls` 模块）：先安装一次 `ring`
    /// provider，再用 `builder_with_provider` 构建 `ClientConfig`，不依赖 rustls 的
    /// 进程级自动检测。TLS 配置无法建立时返回 [`ClientError::TlsConfig`]，不会 panic。
    pub async fn connect(url: &str) -> Result<(Self, mpsc::Receiver<Envelope>), ClientError> {
        // 共享初始化：probe 与两个 bin 都经由 `SignalingClient::connect` 拨号。
        tls::install_default_provider();
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_SIZE))
            .max_frame_size(Some(MAX_MESSAGE_SIZE));
        let is_wss = url
            .get(..6)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("wss://"));
        let connector = if is_wss {
            Some(tls::connector()?)
        } else {
            // `ws://` 不碰 TLS；显式 Plain 避免落到 tungstenite 的自动 TLS 分支。
            Some(Connector::Plain)
        };
        let (socket, _) =
            tokio_tungstenite::connect_async_tls_with_config(url, Some(config), false, connector)
                .await
                .map_err(|e| {
                    // The Display text of tungstenite's error hides the TLS/IO cause; keep the
                    // structured form at debug level so a failed wss handshake stays diagnosable.
                    tracing::debug!(error = ?e, "websocket connect failed");
                    ClientError::WebSocket(e.to_string())
                })?;
        let (mut sink, mut stream) = socket.split();

        let (out_tx, mut out_rx) = mpsc::channel::<Envelope>(64);
        let (in_tx, in_rx) = mpsc::channel::<Envelope>(64);

        let writer = tokio::spawn(async move {
            while let Some(envelope) = out_rx.recv().await {
                let bytes = match encode(&envelope) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        tracing::debug!(error = %error, "dropping unencodable signaling envelope");
                        continue;
                    }
                };
                if sink.send(Message::Binary(bytes.into())).await.is_err() {
                    break;
                }
            }
            // 写任务自然观察到 out 通道关闭或底层写失败后，尽力发一个 Close 帧；
            // 但 `Drop` 会先 abort 本任务，所以正常析构路径不保证走到这里、也不保证发出
            // Close 帧，已入队未写出的消息同样会丢（见类型与 `send` 的文档）。
            let _ = sink.close().await;
        });

        let reader = tokio::spawn(async move {
            loop {
                tokio::select! {
                    // 业务侧只丢弃 receiver 时也要退出，不能永远等对端发帧。
                    _ = in_tx.closed() => break,
                    message = stream.next() => {
                        let message = match message {
                            Some(Ok(message)) => message,
                            // 传输层错误不再静默跳过：继续读只会空转。
                            Some(Err(error)) => {
                                tracing::debug!(error = %error, "websocket read failed");
                                break;
                            }
                            None => break,
                        };
                        let Message::Binary(bytes) = message else {
                            // Ping/Pong 由 tungstenite 自动处理；收到 Close 后下一次 next() 返回 None。
                            continue;
                        };
                        let envelope = match decode(bytes.as_ref()) {
                            Ok(envelope) => envelope,
                            Err(error) => {
                                tracing::debug!(error = %error, "dropping undecodable signaling frame");
                                continue;
                            }
                        };
                        if let Err(error) = validate(&envelope) {
                            tracing::debug!(error = %error, "dropping invalid signaling envelope");
                            continue;
                        }
                        if in_tx.send(envelope).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });

        let (generation, _) = watch::channel(0u64);
        Ok((
            Self {
                tx: out_tx,
                tasks: Tasks::Direct { writer, reader },
                generation,
            },
            in_rx,
        ))
    }

    /// 建立一条可重连链路：初次建连失败也在预算内重试，之后断线自动重拨。
    ///
    /// `identity` 为 `Some` 时，每次连接成功（含第一次与每次重连）都会先发送
    /// `RegisterRequest`；受控端用这个参数，控端传 `None`。
    ///
    /// 返回的接收端在整个生命周期内有效：重连不会替换它，也不会因为单次断线而关闭；
    /// 只有预算耗尽（或客户端被丢弃）才关闭。`generation()` 观察重连代数。
    pub async fn connect_resilient(
        url: &str,
        policy: ReconnectPolicy,
        dialer: Arc<dyn Dialer>,
        sleeper: Arc<dyn Sleeper>,
        jitter: Arc<dyn Jitter>,
        identity: Option<DeviceIdentity>,
    ) -> Result<(Self, mpsc::Receiver<Envelope>), ClientError> {
        let (tx, incoming, supervisor, generation) = link::connect(link::LinkConfig {
            url: url.to_owned(),
            policy,
            dialer,
            sleeper,
            jitter,
            identity,
        })
        .await?;
        Ok((
            Self {
                tx,
                tasks: Tasks::Reconnecting { supervisor },
                generation,
            },
            incoming,
        ))
    }

    /// 用生产 websocket 拨号器与 tokio 定时器建立可重连链路。
    ///
    /// 这是两个 bin 走的构造：`identity` 语义同 [`Self::connect_resilient`]。
    pub async fn connect_with_reconnect(
        url: &str,
        policy: ReconnectPolicy,
        identity: Option<DeviceIdentity>,
    ) -> Result<(Self, mpsc::Receiver<Envelope>), ClientError> {
        Self::connect_resilient(
            url,
            policy,
            Arc::new(WebSocketDialer),
            Arc::new(TokioSleeper),
            Arc::new(RandomJitter),
            identity,
        )
        .await
    }

    /// 重连代数：第一次连接为 0，每成功重连一次加一。单连接客户端恒为 0。
    pub fn generation(&self) -> watch::Receiver<u64> {
        self.generation.subscribe()
    }

    /// 将消息排入发送队列。
    ///
    /// 返回 `Ok(())` 只表示消息已入队，不代表已经写到 socket；队列满或后台任务已结束
    /// 时返回 [`ClientError::Closed`]，不会阻塞调用方。
    pub fn send(&self, envelope: Envelope) -> Result<(), ClientError> {
        self.tx.try_send(envelope).map_err(|_| ClientError::Closed)
    }

    /// 发送 `RegisterRequest`（含公钥与设备 ID）。
    pub fn register(&self, identity: &DeviceIdentity) -> Result<(), ClientError> {
        self.send(Envelope::new(
            Body::RegisterRequest(RegisterRequest {
                public_key: identity.public_key().to_vec(),
                device_id: identity.device_id().as_str().to_string(),
            }),
            0,
        ))
    }
}

impl SignalingSocket for SignalingClient {
    fn send(&self, envelope: Envelope) -> Result<(), ClientError> {
        Self::send(self, envelope)
    }

    fn register(&self, identity: &DeviceIdentity) -> Result<(), ClientError> {
        Self::register(self, identity)
    }
}

impl Drop for SignalingClient {
    fn drop(&mut self) {
        // `split()` 后的两半共享同一连接，只丢发送端不会关闭 socket；不取消任务的话
        // reader 会永远停在 `stream.next()` 上，服务端的连接与注册也不会释放。
        // 代价是写任务来不及发 Close 帧，未写出的已入队消息随之丢弃（见类型文档）。
        match &self.tasks {
            Tasks::Direct { writer, reader } => {
                writer.abort();
                reader.abort();
            }
            Tasks::Reconnecting { supervisor } => supervisor.abort(),
        }
    }
}
