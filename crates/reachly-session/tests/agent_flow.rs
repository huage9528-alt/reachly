//! 受控端握手状态机的脚本化测试。
//!
//! 状态机只吃 [`Envelope`]、吐 [`Action`]，密码校验用真实的
//! [`reachly_protocol::identity::verify_auth_proof`]，因此这里覆盖的是生产路径，
//! 不是测试里另写一套比较逻辑。
//!
//! 约定（M2 起，见 spec §4.1）：**受控端（媒体发送方）在鉴权通过后出 offer**，
//! 控端回 answer。

use reachly_protocol::identity::auth_proof;
use reachly_protocol::messages::{
    AuthChallenge, AuthResponse, Envelope, SdpType, SessionDescription, envelope::Body,
};
use reachly_session::{Action, AgentHandshake, SessionError};

const PASSWORD: &[u8] = b"pass1234";
const NONCE: &[u8] = b"nonce-0123456789";
const SESSION: &str = "sess-1";

fn challenge(session_id: &str, nonce: &[u8]) -> Envelope {
    Envelope::new(
        Body::AuthChallenge(AuthChallenge {
            session_id: session_id.to_string(),
            nonce: nonce.to_vec(),
        }),
        0,
    )
}

fn auth_response(session_id: &str, proof: &[u8]) -> Envelope {
    Envelope::new(
        Body::AuthResponse(AuthResponse {
            session_id: session_id.to_string(),
            proof: proof.to_vec(),
        }),
        0,
    )
}

fn sdp(session_id: &str, sdp_type: SdpType, sdp: &str) -> Envelope {
    Envelope::new(
        Body::SessionDescription(SessionDescription {
            session_id: session_id.to_string(),
            sdp_type: sdp_type as i32,
            sdp: sdp.to_string(),
        }),
        0,
    )
}

/// 取出所有 Send 动作里的信令消息。
fn sent_bodies(actions: &[Action]) -> Vec<&Body> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Send(envelope) => envelope.body.as_ref(),
            _ => None,
        })
        .collect()
}

#[test]
fn full_handshake_verifies_proof_then_offers() {
    let mut machine = AgentHandshake::new(PASSWORD.to_vec());

    // 1. 收到挑战：记住 session 与 nonce，此时还没有可发的消息。
    let actions = machine
        .handle(challenge(SESSION, NONCE))
        .expect("accept the challenge");
    assert!(
        actions.is_empty(),
        "a challenge alone sends nothing: {actions:?}"
    );

    // 2. 收到控端的证明：用真实密码校验，并回真实结果。
    let proof = auth_proof(PASSWORD, SESSION, NONCE).expect("compute the proof");
    let actions = machine
        .handle(auth_response(SESSION, &proof))
        .expect("verify the proof");
    assert_eq!(
        actions.len(),
        2,
        "expected AuthResult + CreateOffer: {actions:?}"
    );
    match sent_bodies(&actions).as_slice() {
        [Body::AuthResult(result)] => {
            assert!(result.ok, "the correct password must verify");
            assert_eq!(result.session_id, SESSION);
            assert!(result.error.is_empty());
        }
        other => panic!("expected exactly one AuthResult, got {other:?}"),
    }
    assert!(
        actions.contains(&Action::CreateOffer {
            session_id: SESSION.to_string(),
        }),
        "the media sender must offer after auth: {actions:?}"
    );

    // 3. 把 transport 生成的 offer 交回状态机。
    let offer = machine
        .created_offer("v=0\r\nagent-offer")
        .expect("send the local offer");
    let Action::Send(offer) = offer else {
        panic!("expected a Send action, got {offer:?}");
    };
    let Some(Body::SessionDescription(description)) = &offer.body else {
        panic!("expected a SessionDescription body, got {:?}", offer.body);
    };
    assert_eq!(description.session_id, SESSION);
    assert_eq!(description.sdp_type, SdpType::Offer as i32);
    assert_eq!(description.sdp, "v=0\r\nagent-offer");

    // 4. 控端回 answer：只校验、不在这里调 transport。
    let actions = machine
        .handle(sdp(SESSION, SdpType::Answer, "v=0\r\ncontroller-answer"))
        .expect("accept the answer");
    assert_eq!(
        actions,
        vec![Action::AcceptAnswer {
            sdp: "v=0\r\ncontroller-answer".to_string(),
        }]
    );

    // 5. 传输层 Connected 之后握手完成。
    let connected = machine.connected().expect("mark the session connected");
    assert_eq!(
        connected,
        Action::Connected {
            session_id: SESSION.to_string(),
        }
    );
    assert!(machine.is_connected());
    assert_eq!(machine.session_id(), Some(SESSION));
}

#[test]
fn wrong_password_produces_a_failed_auth_result_and_a_reject() {
    let mut machine = AgentHandshake::new(PASSWORD.to_vec());
    machine
        .handle(challenge(SESSION, NONCE))
        .expect("accept the challenge");

    let bad_proof = auth_proof(b"wrong-password", SESSION, NONCE).expect("compute a bad proof");
    let actions = machine
        .handle(auth_response(SESSION, &bad_proof))
        .expect("a wrong proof is a normal, handled outcome");
    assert_eq!(
        actions.len(),
        2,
        "expected AuthResult + Reject: {actions:?}"
    );

    match sent_bodies(&actions).as_slice() {
        [Body::AuthResult(result)] => {
            assert!(!result.ok, "the wrong password must not verify");
            assert_eq!(result.session_id, SESSION);
            assert!(
                !result.error.is_empty(),
                "the controller must learn why it was rejected"
            );
        }
        other => panic!("expected exactly one AuthResult, got {other:?}"),
    }
    assert!(
        matches!(actions[1], Action::Reject { .. }),
        "a rejected session must be abandoned: {actions:?}"
    );
    assert!(machine.is_rejected());
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, Action::CreateOffer { .. })),
        "the agent must never offer to an unauthenticated controller"
    );
}

#[test]
fn auth_response_for_an_unknown_session_is_a_protocol_error() {
    let mut machine = AgentHandshake::new(PASSWORD.to_vec());
    machine
        .handle(challenge(SESSION, NONCE))
        .expect("accept the challenge");

    let proof = auth_proof(PASSWORD, SESSION, NONCE).expect("compute the proof");
    let error = machine
        .handle(auth_response("sess-2", &proof))
        .expect_err("a proof for another session must be rejected");
    assert!(matches!(error, SessionError::Protocol(_)), "got {error:?}");
}

#[test]
fn agent_refuses_an_offer_because_it_is_the_offerer() {
    let mut machine = AgentHandshake::new(PASSWORD.to_vec());
    machine
        .handle(challenge(SESSION, NONCE))
        .expect("accept the challenge");
    let proof = auth_proof(PASSWORD, SESSION, NONCE).expect("compute the proof");
    machine
        .handle(auth_response(SESSION, &proof))
        .expect("verify the proof");
    machine
        .created_offer("v=0\r\nagent-offer")
        .expect("send the offer");

    let error = machine
        .handle(sdp(SESSION, SdpType::Offer, "v=0\r\ncontroller-offer"))
        .expect_err("M2 has the agent offering, so an incoming offer is a protocol violation");
    assert!(matches!(error, SessionError::Protocol(_)), "got {error:?}");
}

#[test]
fn auth_response_before_a_challenge_is_rejected() {
    let mut machine = AgentHandshake::new(PASSWORD.to_vec());
    let proof = auth_proof(PASSWORD, SESSION, NONCE).expect("compute the proof");
    let error = machine
        .handle(auth_response(SESSION, &proof))
        .expect_err("no proof can arrive before a challenge");
    assert!(
        matches!(error, SessionError::UnexpectedMessage { .. }),
        "got {error:?}"
    );
}

#[test]
fn created_offer_before_authentication_is_rejected() {
    let mut machine = AgentHandshake::new(PASSWORD.to_vec());
    assert!(
        machine.created_offer("v=0\r\nearly-offer").is_err(),
        "the agent must not offer before auth succeeds"
    );
}

#[test]
fn connecting_before_answering_is_a_protocol_error() {
    let mut machine = AgentHandshake::new(PASSWORD.to_vec());
    machine
        .handle(challenge(SESSION, NONCE))
        .expect("accept the challenge");
    let proof = auth_proof(PASSWORD, SESSION, NONCE).expect("compute the proof");
    machine
        .handle(auth_response(SESSION, &proof))
        .expect("verify the proof");
    machine
        .created_offer("v=0\r\nagent-offer")
        .expect("send the offer");
    assert!(
        machine.connected().is_err(),
        "Connected may only be reported after the answer is accepted"
    );
}

#[test]
fn candidates_are_sent_only_after_the_local_offer() {
    let candidate = "candidate:1 1 udp 2122260223 127.0.0.1 5000 typ host";

    let mut machine = AgentHandshake::new(PASSWORD.to_vec());
    assert!(
        machine
            .local_candidate(candidate, Some("0"), Some(0))
            .is_none(),
        "a machine without a challenge can never send a candidate"
    );

    machine
        .handle(challenge(SESSION, NONCE))
        .expect("accept the challenge");
    assert!(
        machine
            .local_candidate(candidate, Some("0"), Some(0))
            .is_none(),
        "authentication has not succeeded yet"
    );

    let proof = auth_proof(PASSWORD, SESSION, NONCE).expect("compute the proof");
    machine
        .handle(auth_response(SESSION, &proof))
        .expect("verify the proof");
    assert!(
        machine
            .local_candidate(candidate, Some("0"), Some(0))
            .is_none(),
        "there is no local description before the offer is created"
    );

    let offer = machine
        .created_offer("v=0\r\nagent-offer")
        .expect("send the offer");
    let Action::Send(offer) = offer else {
        panic!("expected a Send action, got {offer:?}");
    };
    let offer_message_id = offer.message_id;

    let Some(Action::SendCandidate {
        session_id,
        candidate: relayed,
        mid,
        index,
        message_id,
    }) = machine.local_candidate(candidate, Some("0"), Some(0))
    else {
        panic!("a candidate must be sent once the offer is out");
    };
    assert_eq!(session_id, SESSION);
    assert_eq!(relayed, candidate);
    assert_eq!(mid.as_deref(), Some("0"));
    assert_eq!(index, Some(0));
    assert!(
        message_id > offer_message_id,
        "candidate message ids must continue the SDP sequence: {message_id} <= {offer_message_id}"
    );

    // 等 answer 应用之后（AwaitingConnected）仍然可以发候选。
    machine
        .handle(sdp(SESSION, SdpType::Answer, "v=0\r\ncontroller-answer"))
        .expect("accept the answer");
    let Some(Action::SendCandidate {
        message_id: later, ..
    }) = machine.local_candidate("candidate:2 1 udp 1 127.0.0.1 5001 typ host", None, None)
    else {
        panic!("candidates keep flowing while the transport connects");
    };
    assert!(later > message_id, "ids must stay strictly increasing");

    machine.connected().expect("mark the session connected");
    assert!(
        machine
            .local_candidate("candidate:3 1 udp 1 127.0.0.1 5002 typ host", None, None)
            .is_none(),
        "a completed handshake no longer emits candidate actions"
    );
}
