use reachly_protocol::identity::{
    DeviceId, DeviceIdentity, auth_proof, derive_device_id, verify_auth_proof,
};

#[test]
fn device_id_is_stable_for_same_key() {
    let identity = DeviceIdentity::from_seed([3u8; 32]);
    let first = identity.device_id();
    let second = derive_device_id(&identity.public_key());
    assert_eq!(first, second);
    assert_eq!(first.as_str(), second.as_str());
}

#[test]
fn device_id_is_always_nine_digits() {
    for seed_byte in 0..32u8 {
        let identity = DeviceIdentity::from_seed([seed_byte; 32]);
        let id = identity.device_id();
        let text = id.as_str();
        assert_eq!(text.len(), 9, "device id must be 9 chars, got {text}");
        assert!(
            text.bytes().all(|b| b.is_ascii_digit()),
            "device id must be digits only, got {text}"
        );
    }
}

#[test]
fn parse_rejects_wrong_shapes() {
    assert!(DeviceId::parse("123456789").is_ok());
    assert!(DeviceId::parse("12345678").is_err());
    assert!(DeviceId::parse("1234567890").is_err());
    assert!(DeviceId::parse("12345678a").is_err());
}

#[test]
fn auth_proof_depends_on_nonce_and_session() {
    let a = auth_proof(b"secret12", "sess-1", b"nonce-a").expect("hmac accepts any key length");
    let b = auth_proof(b"secret12", "sess-1", b"nonce-b").expect("hmac accepts any key length");
    let c = auth_proof(b"secret12", "sess-2", b"nonce-a").expect("hmac accepts any key length");
    assert_ne!(a, b);
    assert_ne!(a, c);
}

#[test]
fn verify_accepts_matching_proof_and_rejects_mismatch() {
    let proof = auth_proof(b"secret12", "sess-1", b"nonce-a").expect("hmac accepts any key length");
    assert!(verify_auth_proof(b"secret12", "sess-1", b"nonce-a", &proof));
    assert!(!verify_auth_proof(
        b"wrongpass",
        "sess-1",
        b"nonce-a",
        &proof
    ));
    assert!(!verify_auth_proof(
        b"secret12",
        "sess-1",
        b"nonce-b",
        &proof
    ));
    assert!(!verify_auth_proof(
        b"secret12",
        "sess-1",
        b"nonce-a",
        &[0u8; 8]
    ));
}

#[test]
fn signature_round_trips() {
    let identity = DeviceIdentity::generate().expect("os rng must work");
    let message = b"reachly-device-key";
    let signature = identity.sign(message);
    assert!(DeviceIdentity::verify(
        &identity.public_key(),
        message,
        &signature
    ));
    assert!(!DeviceIdentity::verify(
        &identity.public_key(),
        b"other",
        &signature
    ));
}
