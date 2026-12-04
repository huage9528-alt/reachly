pub mod error;

use futures_util::{SinkExt, StreamExt};
use reachly_protocol::identity::DeviceIdentity;
use reachly_protocol::messages::{Envelope, RegisterRequest, envelope::Body};
use reachly_protocol::{decode, encode, validate};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

pub use error::ClientError;

pub struct SignalingClient {
    tx: mpsc::Sender<Envelope>,
    writer: JoinHandle<()>,
    reader: JoinHandle<()>,
}

impl SignalingClient {
    pub async fn connect(url: &str) -> Result<(Self, mpsc::Receiver<Envelope>), ClientError> {
        let (socket, _) = tokio_tungstenite::connect_async(url)
            .await
            .map_err(|e| ClientError::WebSocket(e.to_string()))?;
        let (mut sink, mut stream) = socket.split();

        let (out_tx, mut out_rx) = mpsc::channel::<Envelope>(64);
        let (in_tx, in_rx) = mpsc::channel::<Envelope>(64);

        let writer = tokio::spawn(async move {
            while let Some(envelope) = out_rx.recv().await {
                let Ok(bytes) = encode(&envelope) else {
                    continue;
                };
                if sink.send(Message::Binary(bytes.into())).await.is_err() {
                    break;
                }
            }
            // out 通道关闭（或底层写失败）后显式发 Close 帧，让服务端走正常清理路径。
            let _ = sink.close().await;
        });

        let reader = tokio::spawn(async move {
            loop {
                tokio::select! {
                    // 业务侧只丢弃 receiver 时也要退出，不能永远等对端发帧。
                    _ = in_tx.closed() => break,
                    message = stream.next() => {
                        let Some(message) = message else { break };
                        let Ok(Message::Binary(bytes)) = message else {
                            continue;
                        };
                        let Ok(envelope) = decode(bytes.as_ref()) else {
                            tracing::debug!("dropping undecodable signaling frame");
                            continue;
                        };
                        if validate(&envelope).is_err() {
                            tracing::debug!("dropping invalid signaling envelope");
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
        self.writer.abort();
        self.reader.abort();
    }
}
