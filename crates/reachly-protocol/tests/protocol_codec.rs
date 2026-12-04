use prost::Message;
use reachly_protocol::error::ProtocolError;
use reachly_protocol::messages::{Envelope, Heartbeat, envelope::Body};
use reachly_protocol::{PROTOCOL_VERSION, decode, validate};

#[test]
fn decodes_valid_envelope() {
    let env = Envelope::new(Body::Heartbeat(Heartbeat { seq: 3 }), 1);
    let decoded = decode(&env.encode_to_vec()).expect("valid bytes must decode");
    assert_eq!(decoded.message_id, 1);
}

#[test]
fn rejects_wrong_version() {
    let mut env = Envelope::new(Body::Heartbeat(Heartbeat { seq: 3 }), 1);
    env.protocol_version = PROTOCOL_VERSION + 1;

    match validate(&env) {
        Err(ProtocolError::VersionMismatch { expected, got }) => {
            assert_eq!(expected, PROTOCOL_VERSION);
            assert_eq!(got, PROTOCOL_VERSION + 1);
        }
        other => panic!("expected VersionMismatch, got {other:?}"),
    }
}

#[test]
fn rejects_missing_body() {
    let env = Envelope {
        protocol_version: PROTOCOL_VERSION,
        message_id: 9,
        body: None,
    };
    assert!(matches!(validate(&env), Err(ProtocolError::MissingBody)));
}

#[test]
fn rejects_garbage_bytes_without_panicking() {
    let result = decode(&[0xff, 0x00, 0x13, 0x37]);
    assert!(
        result.is_err(),
        "garbage must produce an error, not a panic"
    );
}
