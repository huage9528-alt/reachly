pub mod messages;

pub const PROTOCOL_VERSION: u32 = 1;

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
