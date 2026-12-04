pub mod error;

use futures_util::{SinkExt, StreamExt};
use reachly_protocol::identity::DeviceIdentity;
use reachly_protocol::messages::{Envelope, RegisterRequest, envelope::Body};
use reachly_protocol::{decode, encode, validate};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

pub use error::ClientError;

pub struct SignalingClient {
    tx: mpsc::Sender<Envelope>,
}

impl SignalingClient {
    pub async fn connect(url: &str) -> Result<(Self, mpsc::Receiver<Envelope>), ClientError> {
        let (socket, _) = tokio_tungstenite::connect_async(url)
            .await
            .map_err(|e| ClientError::WebSocket(e.to_string()))?;
        let (mut sink, mut stream) = socket.split();

        let (out_tx, mut out_rx) = mpsc::channel::<Envelope>(64);
        let (in_tx, in_rx) = mpsc::channel::<Envelope>(64);

        tokio::spawn(async move {
            while let Some(envelope) = out_rx.recv().await {
                let Ok(bytes) = encode(&envelope) else {
                    continue;
                };
                if sink.send(Message::Binary(bytes.into())).await.is_err() {
                    break;
                }
            }
        });

        tokio::spawn(async move {
            while let Some(message) = stream.next().await {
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
        });

        Ok((Self { tx: out_tx }, in_rx))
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
