pub mod error;
pub mod identity;
pub mod input;
pub mod messages;
pub mod sdp_ext;

pub const PROTOCOL_VERSION: u32 = 1;

use error::ProtocolError;
use messages::Envelope;
use prost::Message;

pub fn encode(envelope: &Envelope) -> Result<Vec<u8>, ProtocolError> {
    let mut buf = Vec::with_capacity(64);
    envelope
        .encode(&mut buf)
        .map_err(|e| ProtocolError::Encode(e.to_string()))?;
    Ok(buf)
}

pub fn decode(bytes: &[u8]) -> Result<Envelope, ProtocolError> {
    Envelope::decode(bytes).map_err(|e| ProtocolError::Decode(e.to_string()))
}

pub fn validate(envelope: &Envelope) -> Result<(), ProtocolError> {
    if envelope.protocol_version != PROTOCOL_VERSION {
        return Err(ProtocolError::VersionMismatch {
            expected: PROTOCOL_VERSION,
            got: envelope.protocol_version,
        });
    }
    if envelope.body.is_none() {
        return Err(ProtocolError::MissingBody);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use prost::Message;

    use super::PROTOCOL_VERSION;
    use super::messages::{Envelope, RegisterRequest, envelope::Body};

    #[test]
    fn register_request_round_trips() {
        let original = Envelope::new(
            Body::RegisterRequest(RegisterRequest {
                public_key: vec![7u8; 32],
                device_id: "123456789".to_string(),
            }),
            42,
        );

        let bytes = original.encode_to_vec();
        let decoded = Envelope::decode(bytes.as_slice()).expect("decode should succeed");

        assert_eq!(original, decoded);
        assert_eq!(decoded.protocol_version, PROTOCOL_VERSION);
    }
}
