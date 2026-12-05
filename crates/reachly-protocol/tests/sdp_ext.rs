use reachly_protocol::identity::DeviceIdentity;
use reachly_protocol::sdp_ext::{
    ATTR_PUBKEY, ATTR_SIG, append_attributes, derive_device_id_of, fingerprint_of_sdp,
    parse_attributes, sign_payload, verify_signature,
};

const FINGERPRINT: &str = "AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89";

fn base_sdp() -> String {
    format!(
        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=fingerprint:sha-256 {FINGERPRINT}\r\n"
    )
}

#[test]
fn fingerprint_is_extracted_from_its_sdp_line() {
    assert_eq!(
        fingerprint_of_sdp(&base_sdp()).as_deref(),
        Some(FINGERPRINT)
    );
}

#[test]
fn fingerprint_is_none_when_absent() {
    let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n";
    assert_eq!(fingerprint_of_sdp(sdp), None);
    assert_eq!(fingerprint_of_sdp(""), None);
}

#[test]
fn fingerprint_is_none_for_sdp_without_any_fingerprint_attribute() {
    let sdp = "v=0\r\na=rtpmap:0 PCMU/8000\r\n";
    assert_eq!(fingerprint_of_sdp(sdp), None);
}

#[test]
fn first_fingerprint_wins_when_several_are_present() {
    let sdp = "v=0\r\na=fingerprint:sha-256 AA:AA\r\na=fingerprint:sha-256 BB:BB\r\n";
    assert_eq!(fingerprint_of_sdp(sdp).as_deref(), Some("AA:AA"));
}

#[test]
fn fingerprint_prefix_match_is_ascii_case_insensitive() {
    let sdp = "v=0\r\nA=Fingerprint:SHA-256 ab:cd:ef\r\n";
    assert_eq!(fingerprint_of_sdp(sdp).as_deref(), Some("ab:cd:ef"));
}

#[test]
fn fingerprint_value_keeps_colons_and_case_but_trims_whitespace() {
    let sdp = "v=0\r\na=fingerprint:sha-256   ab:CD:01  \r\n";
    assert_eq!(
        fingerprint_of_sdp(sdp).as_deref(),
        Some("ab:CD:01"),
        "colons and hex case must be preserved"
    );
    let lf_only = "v=0\na=fingerprint:sha-256 01:02:03\n";
    assert_eq!(fingerprint_of_sdp(lf_only).as_deref(), Some("01:02:03"));
}

#[test]
fn fingerprint_with_empty_value_is_none() {
    let sdp = "v=0\r\na=fingerprint:sha-256   \r\n";
    assert_eq!(fingerprint_of_sdp(sdp), None);
}

#[test]
fn sign_payload_is_session_nul_fingerprint() {
    let payload = sign_payload("session-1", "AA:BB");
    assert_eq!(payload, b"session-1\0AA:BB".to_vec());
    assert_eq!(sign_payload("", ""), vec![0u8]);
}

#[test]
fn append_and_parse_round_trip_crlf() {
    let identity = DeviceIdentity::from_seed([7u8; 32]);
    let signature = identity.sign(b"payload");
    let public_key = identity.public_key();
    let signed = append_attributes(&base_sdp(), &signature, &public_key);

    assert!(signed.ends_with("\r\n"), "sdp must end with CRLF");
    assert!(
        signed.contains("\r\na=x-reachly-sig:"),
        "appended attribute must start on a fresh CRLF line"
    );
    assert!(
        signed.contains("\r\na=x-reachly-pubkey:"),
        "appended attribute must start on a fresh CRLF line"
    );
    assert!(
        !signed.replace("\r\n", "").contains('\n'),
        "appended sdp must not contain bare LF line endings"
    );

    let (parsed_signature, parsed_key) =
        parse_attributes(&signed).expect("both attributes must parse");
    assert_eq!(parsed_signature.as_slice(), &signature);
    assert_eq!(parsed_key.as_slice(), &public_key);
}

#[test]
fn append_inserts_crlf_when_sdp_has_no_trailing_newline() {
    let signed = append_attributes("v=0", b"sig", b"key");
    assert!(signed.starts_with("v=0\r\na=x-reachly-sig:"));
    assert_eq!(
        parse_attributes(&signed),
        Some((b"sig".to_vec(), b"key".to_vec()))
    );
}

#[test]
fn append_normalizes_lf_only_trailing_newline_to_crlf() {
    let signed = append_attributes("v=0\n", b"sig", b"key");
    assert!(signed.starts_with("v=0\r\na=x-reachly-sig:"));
    assert!(
        !signed.replace("\r\n", "").contains('\n'),
        "a lone trailing LF must be normalized"
    );
}

#[test]
fn append_replaces_existing_reachly_attributes() {
    let old = append_attributes("v=0\r\n", b"old", b"old-key");
    let new = append_attributes(&old, b"new", b"new-key");

    assert_eq!(
        new.matches("a=x-reachly-sig:").count(),
        1,
        "existing signature must be replaced, not duplicated"
    );
    assert_eq!(
        new.matches("a=x-reachly-pubkey:").count(),
        1,
        "existing public key must be replaced, not duplicated"
    );
    assert_eq!(
        parse_attributes(&new),
        Some((b"new".to_vec(), b"new-key".to_vec()))
    );
    assert!(new.starts_with("v=0\r\n"), "other sdp lines must survive");
}

#[test]
fn attributes_use_standard_base64_with_padding() {
    let signed = append_attributes("v=0\r\n", b"f", b"fo");
    assert!(signed.contains("a=x-reachly-sig:Zg==\r\n"));
    assert!(signed.contains(&format!("a={ATTR_PUBKEY}:Zm8=\r\n")));
    assert!(signed.contains(&format!("a={ATTR_SIG}:Zg==\r\n")));
}

#[test]
fn parse_accepts_standard_base64_for_known_bytes() {
    let sdp = format!("v=0\r\na={ATTR_SIG}:Zm9v\r\na={ATTR_PUBKEY}:YmFy\r\n");
    assert_eq!(
        parse_attributes(&sdp),
        Some((b"foo".to_vec(), b"bar".to_vec()))
    );
}

#[test]
fn base64_edge_lengths_round_trip() {
    for len in 1..=5u8 {
        let signature: Vec<u8> = (0..len)
            .map(|i| i.wrapping_mul(37).wrapping_add(11))
            .collect();
        let public_key: Vec<u8> = (0..len).map(|i| 255 - i).collect();
        let signed = append_attributes("v=0\r\n", &signature, &public_key);
        assert_eq!(
            parse_attributes(&signed),
            Some((signature, public_key)),
            "base64 round trip failed for length {len}"
        );
    }
}

#[test]
fn parse_is_none_when_either_attribute_is_missing() {
    let sig_only = format!("v=0\r\na={ATTR_SIG}:Zg==\r\n");
    let key_only = format!("v=0\r\na={ATTR_PUBKEY}:Zg==\r\n");
    assert_eq!(parse_attributes(&sig_only), None);
    assert_eq!(parse_attributes(&key_only), None);
    assert_eq!(parse_attributes("v=0\r\n"), None);
}

#[test]
fn parse_is_none_for_malformed_base64() {
    let prefix = format!("a={ATTR_PUBKEY}:Zg==\r\n");
    for bad in ["!!!!", "Zg=", "Z=g=", "Zg===", "Zg", "Zh=="] {
        let sdp = format!("a={ATTR_SIG}:{bad}\r\n{prefix}");
        assert_eq!(parse_attributes(&sdp), None, "must reject {bad:?}");
    }
}

#[test]
fn parse_is_none_for_attribute_without_value() {
    let sdp = "a=x-reachly-sig\r\na=x-reachly-pubkey:Zg==\r\n";
    assert_eq!(parse_attributes(sdp), None);
    let empty = "a=x-reachly-sig:\r\na=x-reachly-pubkey:Zg==\r\n";
    assert_eq!(parse_attributes(empty), None);
}

#[test]
fn verify_accepts_real_device_signature() {
    let identity = DeviceIdentity::from_seed([11u8; 32]);
    let session_id = "session-42";
    let signature = identity.sign(&sign_payload(session_id, FINGERPRINT));

    assert!(verify_signature(
        &identity.public_key(),
        session_id,
        FINGERPRINT,
        &signature
    ));
}

#[test]
fn verify_rejects_tampered_inputs() {
    let identity = DeviceIdentity::from_seed([11u8; 32]);
    let other = DeviceIdentity::from_seed([12u8; 32]);
    let session_id = "session-42";
    let signature = identity.sign(&sign_payload(session_id, FINGERPRINT));
    let public_key = identity.public_key();

    assert!(!verify_signature(
        &public_key,
        session_id,
        "00:11",
        &signature
    ));
    assert!(!verify_signature(
        &public_key,
        "session-43",
        FINGERPRINT,
        &signature
    ));
    assert!(!verify_signature(
        &other.public_key(),
        session_id,
        FINGERPRINT,
        &signature
    ));
}

#[test]
fn verify_rejects_malformed_lengths_and_keys() {
    let identity = DeviceIdentity::from_seed([13u8; 32]);
    let session_id = "session-42";
    let signature = identity.sign(&sign_payload(session_id, FINGERPRINT));
    let public_key = identity.public_key();

    assert!(!verify_signature(
        &public_key,
        session_id,
        FINGERPRINT,
        &signature[..63]
    ));
    assert!(!verify_signature(&public_key, session_id, FINGERPRINT, &[]));
    assert!(!verify_signature(&[], session_id, FINGERPRINT, &signature));
    assert!(!verify_signature(
        &public_key[..31],
        session_id,
        FINGERPRINT,
        &signature
    ));
    assert!(!verify_signature(
        &[0u8; 32],
        session_id,
        FINGERPRINT,
        &signature
    ));
    assert!(!verify_signature(
        &[0xFFu8; 32],
        session_id,
        FINGERPRINT,
        &signature
    ));
}

#[test]
fn derive_device_id_of_matches_device_identity() {
    let identity = DeviceIdentity::from_seed([21u8; 32]);
    assert_eq!(
        derive_device_id_of(&identity.public_key()).as_deref(),
        Some(identity.device_id().as_str())
    );
    assert_eq!(derive_device_id_of(&[]), None);
    assert_eq!(derive_device_id_of(&[0u8; 31]), None);
    assert_eq!(derive_device_id_of(&[0u8; 33]), None);
}

#[test]
fn signed_sdp_survives_a_full_round_trip() {
    let identity = DeviceIdentity::from_seed([31u8; 32]);
    let session_id = "session-99";
    let sdp = base_sdp();
    let fingerprint = fingerprint_of_sdp(&sdp).expect("base sdp carries a fingerprint");
    let signature = identity.sign(&sign_payload(session_id, &fingerprint));
    let signed = append_attributes(&sdp, &signature, &identity.public_key());

    let (parsed_sig, parsed_key) = parse_attributes(&signed).expect("attributes must parse");
    let parsed_fp = fingerprint_of_sdp(&signed).expect("fingerprint must survive");
    assert_eq!(parsed_fp, fingerprint);
    assert!(verify_signature(
        &parsed_key,
        session_id,
        &parsed_fp,
        &parsed_sig
    ));
    assert_eq!(
        derive_device_id_of(&parsed_key).as_deref(),
        Some(identity.device_id().as_str())
    );
}
