//! 控端握手状态机的脚本化测试。
//!
//! 状态机只吃 [`Envelope`]、吐 [`Action`]，不碰 webrtc、不做 IO，因此这里用固定 nonce
//! 与手写消息就能覆盖「成功」「密码错误」「乱序」三类路径。
//!
//! 约定（M2 起，见 spec §4.1）：**受控端（媒体发送方）出 offer**，控端回 answer。
//! 所以控端在 `AuthResult{ok:true}` 之后等的是 `SessionDescription{Offer}`。

use reachly_protocol::identity::auth_proof;
use reachly_protocol::messages::{
    AuthResult, ConnectResponse, Envelope, SdpType, SessionDescription, envelope::Body,
};
use reachly_session::{Action, ControllerHandshake, SessionError};

const PASSWORD: &[u8] = b"pass1234";
const NONCE: &[u8] = b"nonce-0123456789";
const TARGET: &str = "123456789";
const SESSION: &str = "sess-1";

fn connect_response(ok: bool, session_id: &str) -> Envelope {
    Envelope::new(
        Body::ConnectResponse(ConnectResponse {
            ok,
            error: if ok {
                String::new()
            } else {
                "device 123456789 is offline".to_string()
            },
            session_id: session_id.to_string(),
        }),
        0,
    )
}

fn auth_result(session_id: &str, ok: bool, error: &str) -> Envelope {
    Envelope::new(
        Body::AuthResult(AuthResult {
            session_id: session_id.to_string(),
            ok,
            error: error.to_string(),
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

/// 取出「恰好一条 Send」动作里的 Envelope。
fn single_send(actions: &[Action]) -> &Envelope {
    match actions {
        [Action::Send(envelope)] => envelope,
        other => panic!("expected exactly one Send action, got {other:?}"),
    }
}

/// 一条动作里的信令消息；非 Send 动作返回 None。
fn sent_body(action: &Action) -> Option<&Body> {
    match action {
        Action::Send(envelope) => envelope.body.as_ref(),
        _ => None,
    }
}

#[test]
fn full_handshake_emits_connect_auth_and_answer() {
    let mut machine = ControllerHandshake::new(TARGET, PASSWORD.to_vec(), NONCE.to_vec());

    // 1. 发起连接：target 与控端自己生成的 nonce 原样上行。
    let start = machine.start().expect("start the handshake");
    let Action::Send(connect_request) = &start else {
        panic!("expected a ConnectRequest, got {start:?}");
    };
    let Some(Body::ConnectRequest(request)) = &connect_request.body else {
        panic!(
            "expected a ConnectRequest body, got {:?}",
            connect_request.body
        );
    };
    assert_eq!(request.target_device_id, TARGET);
    assert_eq!(request.nonce, NONCE);

    // 2. 拿到会话 ID 后用自己的 nonce 算 HMAC。
    let actions = machine
        .handle(connect_response(true, SESSION))
        .expect("accept the connect response");
    let auth_response = single_send(&actions);
    let Some(Body::AuthResponse(response)) = &auth_response.body else {
        panic!(
            "expected an AuthResponse body, got {:?}",
            auth_response.body
        );
    };
    assert_eq!(response.session_id, SESSION);
    let expected = auth_proof(PASSWORD, SESSION, NONCE).expect("compute the expected proof");
    assert_eq!(
        response.proof,
        expected.to_vec(),
        "the proof must be HMAC-SHA256(password, session_id || 0x00 || nonce)"
    );

    // 3. 鉴权通过只是进入等 offer，没有要发的消息。
    let actions = machine
        .handle(auth_result(SESSION, true, ""))
        .expect("accept the auth result");
    assert!(
        actions.is_empty(),
        "ok auth result sends nothing: {actions:?}"
    );

    // 4. 受控端（媒体发送方）出 offer，控端只负责生成 answer。
    let actions = machine
        .handle(sdp(SESSION, SdpType::Offer, "v=0\r\nfake-offer"))
        .expect("accept the offer");
    assert_eq!(
        actions,
        vec![Action::AcceptOffer {
            session_id: SESSION.to_string(),
            sdp: "v=0\r\nfake-offer".to_string(),
        }]
    );

    // 5. 把 transport 生成的 answer 交回状态机，由它补 session_id 与 message_id。
    let answered = machine
        .answered("v=0\r\nfake-answer")
        .expect("answer the offer");
    let Action::Send(answer) = &answered else {
        panic!("expected the answer to be a Send action, got {answered:?}");
    };
    let Some(Body::SessionDescription(description)) = &answer.body else {
        panic!("expected a SessionDescription body, got {:?}", answer.body);
    };
    assert_eq!(description.session_id, SESSION);
    assert_eq!(description.sdp_type, SdpType::Answer as i32);
    assert_eq!(description.sdp, "v=0\r\nfake-answer");

    // 6. 消息 ID 必须严格递增：服务端与对端都靠它排序。
    let ids = [
        connect_request.message_id,
        auth_response.message_id,
        answer.message_id,
    ];
    assert!(
        ids.windows(2).all(|pair| pair[0] < pair[1]),
        "message ids must increase strictly, got {ids:?}"
    );

    // 7. 传输层 Connected 之后握手完成。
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
fn wrong_password_returns_auth_rejected_without_an_answer() {
    let mut machine = ControllerHandshake::new(TARGET, PASSWORD.to_vec(), NONCE.to_vec());
    machine.start().expect("start");
    machine
        .handle(connect_response(true, SESSION))
        .expect("connect response");

    let error = machine
        .handle(auth_result(SESSION, false, "password does not match"))
        .expect_err("a rejected proof must fail the handshake");
    match error {
        SessionError::AuthRejected { message } => {
            assert_eq!(
                message, "password does not match",
                "the agent's message must be surfaced verbatim"
            );
        }
        other => panic!("expected AuthRejected, got {other:?}"),
    }

    // 已经终止的会话不允许再产出 answer：没有 offer 被接受过。
    assert!(
        machine.answered("v=0\r\nmust-not-be-sent").is_err(),
        "a rejected session must never send an answer"
    );
    assert!(
        machine.session_id().is_some(),
        "the session id is still known for logs"
    );
}

#[test]
fn offline_target_returns_connect_failed() {
    let mut machine = ControllerHandshake::new(TARGET, PASSWORD.to_vec(), NONCE.to_vec());
    machine.start().expect("start");

    let error = machine
        .handle(connect_response(false, ""))
        .expect_err("ok = false must fail the handshake");
    match error {
        SessionError::ConnectFailed { message } => {
            assert!(message.contains("offline"), "unexpected message: {message}");
        }
        other => panic!("expected ConnectFailed, got {other:?}"),
    }
}

#[test]
fn auth_result_for_another_session_is_a_protocol_error() {
    let mut machine = ControllerHandshake::new(TARGET, PASSWORD.to_vec(), NONCE.to_vec());
    machine.start().expect("start");
    machine
        .handle(connect_response(true, SESSION))
        .expect("connect response");

    let error = machine
        .handle(auth_result("sess-2", true, ""))
        .expect_err("an AuthResult for another session must not be accepted");
    assert!(matches!(error, SessionError::Protocol(_)), "got {error:?}");
}

#[test]
fn answer_before_offer_is_a_protocol_error() {
    let mut machine = ControllerHandshake::new(TARGET, PASSWORD.to_vec(), NONCE.to_vec());
    machine.start().expect("start");
    machine
        .handle(connect_response(true, SESSION))
        .expect("connect response");
    machine
        .handle(auth_result(SESSION, true, ""))
        .expect("auth result");

    let error = machine
        .handle(sdp(SESSION, SdpType::Answer, "v=0\r\nnot-an-offer"))
        .expect_err("the controller must wait for the agent's offer");
    assert!(matches!(error, SessionError::Protocol(_)), "got {error:?}");
}

#[test]
fn messages_before_start_are_rejected() {
    let mut machine = ControllerHandshake::new(TARGET, PASSWORD.to_vec(), NONCE.to_vec());
    let error = machine
        .handle(connect_response(true, SESSION))
        .expect_err("nothing may arrive before start()");
    assert!(
        matches!(error, SessionError::UnexpectedMessage { .. }),
        "got {error:?}"
    );
}

#[test]
fn starting_twice_is_a_protocol_error() {
    let mut machine = ControllerHandshake::new(TARGET, PASSWORD.to_vec(), NONCE.to_vec());
    machine.start().expect("first start");
    assert!(machine.start().is_err(), "a handshake may only start once");
}

#[test]
fn controller_never_creates_an_offer() {
    let mut machine = ControllerHandshake::new(TARGET, PASSWORD.to_vec(), NONCE.to_vec());
    let start = machine.start().expect("start");
    let Action::Send(envelope) = start else {
        panic!("expected a Send action");
    };
    assert!(
        matches!(
            sent_body(&Action::Send(envelope)),
            Some(Body::ConnectRequest(_))
        ),
        "the controller's first message must be a ConnectRequest"
    );
}

#[test]
fn candidates_are_sent_only_after_the_answer() {
    let candidate = "candidate:1 1 udp 2122260223 127.0.0.1 6000 typ host";
    let mut machine = ControllerHandshake::new(TARGET, PASSWORD.to_vec(), NONCE.to_vec());

    assert!(
        machine
            .local_candidate(candidate, Some("0"), Some(0))
            .is_none(),
        "a handshake that has not started cannot send candidates"
    );

    machine.start().expect("start");
    machine
        .handle(connect_response(true, SESSION))
        .expect("connect response");
    machine
        .handle(auth_result(SESSION, true, ""))
        .expect("auth result");
    assert!(
        machine
            .local_candidate(candidate, Some("0"), Some(0))
            .is_none(),
        "there is no local description before the offer arrives"
    );

    machine
        .handle(sdp(SESSION, SdpType::Offer, "v=0\r\nfake-offer"))
        .expect("accept the offer");
    assert!(
        machine
            .local_candidate(candidate, Some("0"), Some(0))
            .is_none(),
        "the answer has not been sent, so the local description is not committed"
    );

    let answered = machine
        .answered("v=0\r\nfake-answer")
        .expect("answer the offer");
    let Action::Send(answer) = answered else {
        panic!("expected the answer to be a Send action, got {answered:?}");
    };
    let answer_message_id = answer.message_id;

    let Some(Action::SendCandidate {
        session_id,
        candidate: relayed,
        mid,
        index,
        message_id,
    }) = machine.local_candidate(candidate, Some("0"), Some(0))
    else {
        panic!("a candidate must be sent once the answer is out");
    };
    assert_eq!(session_id, SESSION);
    assert_eq!(relayed, candidate);
    assert_eq!(mid.as_deref(), Some("0"));
    assert_eq!(index, Some(0));
    assert!(
        message_id > answer_message_id,
        "candidate message ids must continue the SDP sequence: {message_id} <= {answer_message_id}"
    );

    machine.connected().expect("mark the session connected");
    assert!(
        machine
            .local_candidate("candidate:2 1 udp 1 127.0.0.1 6001 typ host", None, None)
            .is_none(),
        "a completed handshake no longer emits candidate actions"
    );
}
