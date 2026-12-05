//! 签名 DTLS 指纹：受控端在 offer 里签，控端在接受的每一步校验。
//!
//! 信令服务（或被入侵的信令链路）能看到并改写 SDP。如果控端只照着 SDP 里的
//! `a=fingerprint` 建连，中间人可以把它换成自己的证书，从而看到媒体流。M5 的做法是：
//!
//! 1. 受控端在发出 offer 之前，用本机的 [`DeviceIdentity`] 对
//!    `session_id || 0x00 || SDP 指纹` 做 Ed25519 签名，并把签名与公钥追加进 SDP
//!    （属性格式见 [`reachly_protocol::sdp_ext`]）；
//! 2. 控端收到 offer 后先用附带的公钥验签，再确认公钥派生的设备 ID 就是用户输入的
//!    目标 ID；任何一步失败都以 [`SessionError::FingerprintRejected`] 中止会话，
//!    **不**退回「未签名也接受」；
//! 3. DTLS 建连后，控端从传输层读对端实际证书的指纹（[`fingerprint_matches`]）与
//!    签名覆盖的指纹比对；不一致时关闭传输并以
//!    [`SessionError::FingerprintMismatch`] 中止。
//!
//! 签名覆盖 `session_id`，所以同一张证书的签名不能被搬到另一条会话上重放。

use reachly_protocol::identity::DeviceIdentity;
use reachly_protocol::sdp_ext::{
    append_attributes, derive_device_id_of, fingerprint_of_sdp, parse_attributes, sign_payload,
    verify_signature,
};

use crate::SessionError;

/// 比较两个 DTLS 指纹：忽略大小写与 `:`、空白等分隔符，只比十六进制数字。
///
/// SDP 里的指纹由 webrtc 生成为大写冒号分隔，stats 报告里的远端指纹是小写冒号分隔，
/// 不同实现还可能省略分隔符。空值、只剩分隔符或含非十六进制字符时返回 `false`：
/// 「无法比较」不等于「一致」。
pub fn fingerprint_matches(a: &str, b: &str) -> bool {
    match (normalized_fingerprint(a), normalized_fingerprint(b)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

/// 取指纹里的十六进制数字（小写）；含非分隔符的非法字符时是 `None`。
fn normalized_fingerprint(value: &str) -> Option<String> {
    let mut digits = String::with_capacity(value.len());
    for character in value.chars() {
        if character.is_ascii_hexdigit() {
            digits.push(character.to_ascii_lowercase());
        } else if character == ':' || character.is_ascii_whitespace() {
            continue;
        } else {
            return None;
        }
    }
    (!digits.is_empty()).then_some(digits)
}

/// 取受控端 offer 里第一条 SHA-256 指纹，用 `identity` 签名后追加属性。
///
/// SDP 没有 `a=fingerprint:sha-256` 时返回 [`SessionError::FingerprintRejected`]：
/// 发不出一条可校验的 offer，就不发 offer。
pub(crate) fn sign_offer(
    identity: &DeviceIdentity,
    session_id: &str,
    sdp: &str,
) -> Result<String, SessionError> {
    let fingerprint = fingerprint_of_sdp(sdp).ok_or_else(|| SessionError::FingerprintRejected {
        reason: "the offer SDP carries no a=fingerprint:sha-256 value".to_owned(),
    })?;
    let signature = identity.sign(&sign_payload(session_id, &fingerprint));
    Ok(append_attributes(sdp, &signature, &identity.public_key()))
}

/// 校验受控端 offer：签名有效、覆盖 SDP 指纹与当前会话，且公钥派生的设备 ID 是
/// 控端配置的目标。成功时返回签名覆盖的指纹，供建连后与远端证书比对。
pub(crate) fn verify_signed_offer(
    sdp: &str,
    session_id: &str,
    target_device_id: &str,
) -> Result<String, SessionError> {
    let fingerprint = fingerprint_of_sdp(sdp).ok_or_else(|| SessionError::FingerprintRejected {
        reason: "the offer SDP carries no a=fingerprint:sha-256 value".to_owned(),
    })?;
    let (signature, public_key) =
        parse_attributes(sdp).ok_or_else(|| SessionError::FingerprintRejected {
            reason: "the offer carries no parseable x-reachly-sig / x-reachly-pubkey attributes"
                .to_owned(),
        })?;

    if !verify_signature(&public_key, session_id, &fingerprint, &signature) {
        return Err(SessionError::FingerprintRejected {
            reason: "the offer signature does not verify against its fingerprint and session id"
                .to_owned(),
        });
    }

    let derived =
        derive_device_id_of(&public_key).ok_or_else(|| SessionError::FingerprintRejected {
            reason: "the offer public key is not a 32-byte Ed25519 key".to_owned(),
        })?;
    if derived != target_device_id {
        return Err(SessionError::FingerprintRejected {
            reason: format!(
                "the offer public key derives device id {derived}, but the target is \
                 {target_device_id:?}"
            ),
        });
    }

    Ok(fingerprint)
}

#[cfg(test)]
mod tests {
    use reachly_protocol::sdp_ext::{append_attributes, fingerprint_of_sdp, sign_payload};

    use super::{fingerprint_matches, sign_offer, verify_signed_offer};
    use crate::SessionError;

    const SESSION: &str = "sess-1";
    const FINGERPRINT: &str = "AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89";
    const OTHER_FINGERPRINT: &str = "12:34:56:78:90:12:34:56:78:90:12:34:56:78:90:12:34:56:78:90:12:34:56:78:90:12:34:56:78:90:12:34";

    fn sdp_with(fingerprint: &str) -> String {
        format!(
            "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\na=fingerprint:sha-256 {fingerprint}\r\n"
        )
    }

    fn identity(seed: u8) -> reachly_protocol::identity::DeviceIdentity {
        reachly_protocol::identity::DeviceIdentity::from_seed([seed; 32])
    }

    #[test]
    fn fingerprints_match_across_case_and_separators() {
        let digits = FINGERPRINT.replace(':', "");
        assert!(fingerprint_matches(FINGERPRINT, FINGERPRINT));
        assert!(fingerprint_matches(
            FINGERPRINT,
            &FINGERPRINT.to_lowercase()
        ));
        assert!(fingerprint_matches(FINGERPRINT, &digits));
        assert!(
            fingerprint_matches(FINGERPRINT, &digits.to_lowercase()),
            "the live report is lower-case without separators"
        );
        assert!(fingerprint_matches(
            FINGERPRINT,
            &format!(" {FINGERPRINT} ")
        ));
    }

    #[test]
    fn different_or_unusable_fingerprints_do_not_match() {
        assert!(!fingerprint_matches(FINGERPRINT, OTHER_FINGERPRINT));
        assert!(
            !fingerprint_matches(FINGERPRINT, &FINGERPRINT[..FINGERPRINT.len() - 1]),
            "a truncated fingerprint is not the same certificate"
        );
        assert!(!fingerprint_matches("", ""));
        assert!(!fingerprint_matches(":", ":"));
        assert!(!fingerprint_matches(FINGERPRINT, "not-a-fingerprint"));
        assert!(
            !fingerprint_matches(FINGERPRINT, ""),
            "a missing remote fingerprint must never compare equal"
        );
    }

    #[test]
    fn signing_an_offer_round_trips_through_verification() {
        let identity = identity(7);
        let target = identity.device_id().as_str().to_owned();
        let signed = sign_offer(&identity, SESSION, &sdp_with(FINGERPRINT))
            .expect("an offer with a fingerprint can be signed");

        assert_eq!(
            fingerprint_of_sdp(&signed).as_deref(),
            Some(FINGERPRINT),
            "signing must not disturb the SDP fingerprint"
        );
        assert_eq!(
            verify_signed_offer(&signed, SESSION, &target).expect("the valid offer verifies"),
            FINGERPRINT
        );
    }

    #[test]
    fn an_offer_without_a_fingerprint_cannot_be_signed() {
        let error = sign_offer(
            &identity(7),
            SESSION,
            "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\n",
        )
        .expect_err("an offer without a fingerprint cannot be made verifiable");
        assert!(
            matches!(error, SessionError::FingerprintRejected { .. }),
            "got {error:?}"
        );
    }

    #[test]
    fn a_tampered_fingerprint_is_rejected() {
        let identity = identity(7);
        let target = identity.device_id().as_str().to_owned();
        let signed = sign_offer(&identity, SESSION, &sdp_with(FINGERPRINT)).expect("sign");
        let tampered = signed.replacen(FINGERPRINT, OTHER_FINGERPRINT, 1);

        let error = verify_signed_offer(&tampered, SESSION, &target)
            .expect_err("the signature covers the fingerprint, so swapping it must fail");
        assert!(
            matches!(error, SessionError::FingerprintRejected { .. }),
            "got {error:?}"
        );
    }

    #[test]
    fn a_signature_by_another_key_is_rejected() {
        let signer = identity(8);
        let target_identity = identity(7);
        let target = target_identity.device_id().as_str().to_owned();

        // The offer embeds the target's public key but the signature was made by a different
        // key: the verifier must not accept it just because the device id matches.
        let signature = signer.sign(&sign_payload(SESSION, FINGERPRINT));
        let forged = append_attributes(
            &sdp_with(FINGERPRINT),
            &signature,
            &target_identity.public_key(),
        );

        let error = verify_signed_offer(&forged, SESSION, &target)
            .expect_err("a signature from another key must not verify");
        assert!(
            matches!(error, SessionError::FingerprintRejected { .. }),
            "got {error:?}"
        );
    }

    #[test]
    fn a_public_key_that_derives_another_device_id_is_rejected() {
        let target = identity(7).device_id().as_str().to_owned();
        let other = identity(9);
        let signed = sign_offer(&other, SESSION, &sdp_with(FINGERPRINT)).expect("sign");

        let error = verify_signed_offer(&signed, SESSION, &target)
            .expect_err("the signature is valid but the key is not the configured target");
        assert!(
            matches!(error, SessionError::FingerprintRejected { .. }),
            "got {error:?}"
        );
        assert_ne!(
            other.device_id().as_str(),
            target,
            "the fixture keys must derive different device ids"
        );
    }

    #[test]
    fn an_offer_without_attributes_is_rejected() {
        let target = identity(7).device_id().as_str().to_owned();
        let error = verify_signed_offer(&sdp_with(FINGERPRINT), SESSION, &target)
            .expect_err("an unsigned offer must not be accepted");
        assert!(
            matches!(error, SessionError::FingerprintRejected { .. }),
            "got {error:?}"
        );
    }

    #[test]
    fn a_signature_for_another_session_is_rejected() {
        let identity = identity(7);
        let target = identity.device_id().as_str().to_owned();
        let signed = sign_offer(&identity, SESSION, &sdp_with(FINGERPRINT)).expect("sign");

        let error = verify_signed_offer(&signed, "sess-2", &target)
            .expect_err("the session id is part of the signed payload");
        assert!(
            matches!(error, SessionError::FingerprintRejected { .. }),
            "got {error:?}"
        );
    }

    #[test]
    fn verify_reports_a_missing_fingerprint_as_rejected() {
        let identity = identity(7);
        let target = identity.device_id().as_str().to_owned();
        let signature = identity.sign(&sign_payload(SESSION, FINGERPRINT));
        let no_fingerprint = append_attributes(
            "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 102\r\n",
            &signature,
            &identity.public_key(),
        );

        let error = verify_signed_offer(&no_fingerprint, SESSION, &target)
            .expect_err("there is nothing to bind the signature to");
        assert!(
            matches!(error, SessionError::FingerprintRejected { .. }),
            "got {error:?}"
        );
    }
}
