pub mod error;

use futures_util::{SinkExt, StreamExt};
use reachly_protocol::identity::DeviceIdentity;
use reachly_protocol::messages::{Envelope, RegisterRequest, envelope::Body};
use reachly_protocol::{decode, encode, validate};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

pub use error::ClientError;

/// 与服务端 `ws_handler` 对齐的帧/消息上限：合法信令远小于 64 KiB。
const MAX_MESSAGE_SIZE: usize = 64 * 1024;

/// 信令 WebSocket 客户端。
///
/// `drop` 会中止后台任务，不保证发送 WebSocket Close 帧，且未写出的已入队消息会被丢弃；
/// `send` 返回 `Ok` 只代表入队。需要「消息确实送达」的调用方必须自行等待对端应答。
pub struct SignalingClient {
    tx: mpsc::Sender<Envelope>,
    writer: JoinHandle<()>,
    reader: JoinHandle<()>,
}

impl SignalingClient {
    pub async fn connect(url: &str) -> Result<(Self, mpsc::Receiver<Envelope>), ClientError> {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_SIZE))
            .max_frame_size(Some(MAX_MESSAGE_SIZE));
        let (socket, _) = tokio_tungstenite::connect_async_with_config(url, Some(config), false)
            .await
            .map_err(|e| ClientError::WebSocket(e.to_string()))?;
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

        Ok((
            Self {
                tx: out_tx,
                writer,
                reader,
            },
            in_rx,
        ))
    }

    /// 将消息排入发送队列。
    ///
    /// 返回 `Ok(())` 只表示消息已入队，不代表已经写到 socket。
    /// 队列满或后台写任务已结束时返回 [`ClientError::Closed`]，不会阻塞调用方。
    ///
    /// `SignalingClient` 被 `drop` 时会中止后台任务，不保证发送 WebSocket Close 帧，
    /// 且尚未写出的已入队消息会被丢弃。
    pub fn send(&self, envelope: Envelope) -> Result<(), ClientError> {
        self.tx.try_send(envelope).map_err(|_| ClientError::Closed)
    }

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

impl Drop for SignalingClient {
    fn drop(&mut self) {
        // `split()` 后的两半共享同一连接，只丢发送端不会关闭 socket；不取消任务的话
        // reader 会永远停在 `stream.next()` 上，服务端的连接与注册也不会释放。
        // 代价是写任务来不及发 Close 帧，未写出的已入队消息随之丢弃（见类型文档）。
        self.writer.abort();
        self.reader.abort();
    }
}
