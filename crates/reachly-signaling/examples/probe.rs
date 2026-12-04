//! M0 人工验收探针：在真实进程之间走完「注册 → 连接 → 挑战 → 证明 → 结果 → SDP」链路。
//!
//! 三个终端：
//! - 终端 A：`cargo run -p reachly-signaling-server`
//! - 终端 B：`cargo run -p reachly-signaling --example probe -- --role agent`
//! - 终端 C：`cargo run -p reachly-signaling --example probe -- --role controller --target <B 打印的 ID> --password <B 打印的一次性口令>`
//!
//! 受控端启动时用 `getrandom` 生成 8 位十进制数字的一次性口令并打印，可用 `--password`
//! 覆盖；控端用 `--password` 输入受控端打印的口令。服务端全程不接触密码：它只转发
//! `AuthChallenge` / `AuthResponse` / `AuthResult`，由受控端用 [`verify_auth_proof`] 做真实
//! 校验；控端用 [`auth_proof`] 算证明。因此换一个 `--password` 起控端，就能看到受控端
//! 真的拒绝错误密码，而不是探针自己假定成功。
//!
//! 与最初版本的两处差异（均为适配当前实现，不是功能扩展）：
//! - **控端不注册**：服务端把第一条非注册消息当作 controller 绑定，角色一旦确定不可切换；
//!   控端先注册会被当成 agent，随后的 `ConnectRequest` 会被拒绝。
//! - **受控端不再无脑回 `ok: true`**：它校验转发来的证明并回真实结果。
//!
//! 控端的 nonce 由它自己生成并随 `ConnectRequest` 发给服务端，服务端原样放进
//! `AuthChallenge`；控端算证明时用的就是自己记住的那个 nonce，无需服务端下发密码材料。
//!
//! 握手阶段每一步最多等 [`HANDSHAKE_TIMEOUT`]：注册确认、`ConnectResponse`、挑战之后的
//! 证明、`AuthResult`、SDP answer。超时会打印卡在哪一步再退出，不会在对端停住时静默挂死。
//! 受控端「等一台 controller 来连」属于待机，不设上限——人工验收时从启动 agent 到敲完
//! 控端命令的时间不可控。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use reachly_protocol::identity::{DeviceIdentity, auth_proof, verify_auth_proof};
use reachly_protocol::messages::{
    AuthResponse, AuthResult, ConnectRequest, Envelope, SdpType, SessionDescription, envelope::Body,
};
use reachly_signaling::SignalingClient;
use tokio::sync::mpsc::Receiver;

const DEFAULT_URL: &str = "ws://127.0.0.1:8080/ws";
const CONTROLLER_PASSWORD_HELP: &str =
    "controller needs --password <the one-time password printed by the agent>";
/// 握手阶段每一步等对端的上限：超时就打印卡在哪一步再退出，避免静默挂死。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

struct Options {
    role: String,
    url: String,
    target: String,
    password: Option<String>,
}

impl Options {
    fn parse() -> Result<Self, Box<dyn std::error::Error>> {
        let mut options = Self {
            role: String::new(),
            url: DEFAULT_URL.to_string(),
            target: String::new(),
            password: None,
        };
        let mut args = std::env::args().skip(1);
        while let Some(flag) = args.next() {
            match flag.as_str() {
                "--role" => options.role = args.next().ok_or("--role needs a value")?,
                "--url" => options.url = args.next().ok_or("--url needs a value")?,
                "--target" => options.target = args.next().ok_or("--target needs a value")?,
                "--password" => {
                    options.password = Some(args.next().ok_or("--password needs a value")?)
                }
                other => return Err(format!("unknown argument: {other}").into()),
            }
        }
        Ok(options)
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = Options::parse()?;
    if options.role == "controller" && options.password.is_none() {
        return Err(CONTROLLER_PASSWORD_HELP.into());
    }
    let (client, incoming) = SignalingClient::connect(&options.url).await?;

    match options.role.as_str() {
        "agent" => run_agent(client, incoming, options.password.as_deref()).await,
        "controller" => {
            let password = options
                .password
                .as_deref()
                .ok_or(CONTROLLER_PASSWORD_HELP)?;
            run_controller(client, incoming, &options.target, password).await
        }
        other => Err(format!(
            "unknown role {other:?}; usage: --role agent|controller [--url URL] [--target ID] [--password PW]"
        )
        .into()),
    }
}

/// 生成 8 位十进制数字的一次性口令。逐字节拒绝采样（只接受 `< 250` 的字节），
/// 避免 `byte % 10` 的模偏差。
fn random_one_time_password() -> Result<String, Box<dyn std::error::Error>> {
    let mut password = String::with_capacity(8);
    let mut bytes = [0u8; 16];
    while password.len() < 8 {
        getrandom::fill(&mut bytes)
            .map_err(|error| format!("failed to generate one-time password: {error}"))?;
        for byte in bytes {
            if byte < 250 {
                password.push(char::from(b'0' + byte % 10));
                if password.len() == 8 {
                    break;
                }
            }
        }
    }
    Ok(password)
}

/// 受控端：注册、打印设备 ID 与一次性口令，然后对每个会话做真实的密码校验。
async fn run_agent(
    client: SignalingClient,
    mut incoming: Receiver<Envelope>,
    password: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let password = match password {
        Some(password) => password.to_string(),
        None => random_one_time_password()?,
    };
    let identity = DeviceIdentity::generate()?;
    client.register(&identity)?;

    // 注册确认后再打印设备 ID：否则人工记录 ID 的瞬间服务端可能还没处理完注册，
    // 控端立刻发起连接会拿到「设备离线」，把正常链路误判成故障。
    let device_id = loop {
        let envelope = match recv_before_timeout(&mut incoming, "RegisterResponse").await {
            Ok(Some(envelope)) => envelope,
            Ok(None) => {
                println!("RESULT: signaling connection closed before registration was confirmed");
                return Ok(());
            }
            Err(reason) => {
                println!("RESULT: {reason}, giving up");
                return Ok(());
            }
        };
        match envelope.body {
            Some(Body::RegisterResponse(response)) if response.ok => {
                break identity.device_id().to_string();
            }
            Some(Body::RegisterResponse(response)) => {
                println!("register failed: {:?}", response.error);
                println!("RESULT: registration failed, agent cannot accept connections");
                return Ok(());
            }
            other => println!("agent received before registration: {other:?}"),
        }
    };
    println!("agent online, device id = {device_id}");
    println!("agent one-time password = {password}");
    println!("agent waiting for a controller (Ctrl-C to stop)");

    // session_id → 未完成的挑战；控端算证明时用的就是它在 `ConnectRequest` 里发的 nonce。
    let mut pending: HashMap<String, PendingChallenge> = HashMap::new();
    let mut message_id = 0u64;

    loop {
        let envelope = match next_agent_envelope(&mut incoming, &pending).await {
            Ok(Some(envelope)) => envelope,
            Ok(None) => {
                println!("signaling connection closed");
                break;
            }
            Err(stalled_session) => {
                println!(
                    "RESULT: session {stalled_session} got no AuthResponse within {}s, giving up",
                    HANDSHAKE_TIMEOUT.as_secs()
                );
                return Ok(());
            }
        };
        match envelope.body {
            Some(Body::AuthChallenge(challenge)) => {
                println!(
                    "auth challenge: session = {}, nonce = {} bytes",
                    challenge.session_id,
                    challenge.nonce.len()
                );
                pending.insert(
                    challenge.session_id,
                    PendingChallenge {
                        nonce: challenge.nonce,
                        received_at: Instant::now(),
                    },
                );
            }
            Some(Body::AuthResponse(response)) => {
                let session_id = response.session_id;
                let Some(challenge) = pending.remove(&session_id) else {
                    println!("auth response for unknown session {session_id}, ignoring");
                    continue;
                };
                let ok = verify_auth_proof(
                    password.as_bytes(),
                    &session_id,
                    &challenge.nonce,
                    &response.proof,
                );
                let error = if ok {
                    String::new()
                } else {
                    "password does not match".to_string()
                };
                println!(
                    "auth proof for session {session_id}: {}",
                    if ok {
                        "verified, password ok"
                    } else {
                        "REJECTED, password mismatch"
                    }
                );
                message_id += 1;
                client.send(Envelope::new(
                    Body::AuthResult(AuthResult {
                        session_id,
                        ok,
                        error,
                    }),
                    message_id,
                ))?;
                println!("auth result sent: ok = {ok}");
            }
            Some(Body::SessionDescription(description)) => {
                println!(
                    "sdp from controller: session = {}, type = {}, {} bytes",
                    description.session_id,
                    description.sdp_type,
                    description.sdp.len()
                );
                message_id += 1;
                client.send(Envelope::new(
                    Body::SessionDescription(SessionDescription {
                        session_id: description.session_id,
                        sdp_type: SdpType::Answer as i32,
                        sdp: "v=0\r\nprobe-answer".to_string(),
                    }),
                    message_id,
                ))?;
                println!("sdp answer sent");
            }
            other => println!("agent received: {other:?}"),
        }
    }

    Ok(())
}

/// 控端：**不注册**，直接发 `ConnectRequest`，然后按真实流程算证明、打印结果。
async fn run_controller(
    client: SignalingClient,
    mut incoming: Receiver<Envelope>,
    target: &str,
    password: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    // nonce 由控端生成并随 ConnectRequest 上行，服务端原样放进受控端收到的挑战里。
    // 借 Ed25519 公钥取 32 字节密码学随机数，无需另写一套随机数生成。
    let nonce = DeviceIdentity::generate()?.public_key().to_vec();
    let mut message_id = 1u64;

    client.send(Envelope::new(
        Body::ConnectRequest(ConnectRequest {
            target_device_id: target.to_string(),
            nonce: nonce.clone(),
        }),
        message_id,
    ))?;
    println!("connect request sent to {target}");

    // 第一阶段：拿到会话 ID 并提交证明，直到收到鉴权结果。每一步都受 5s 约束。
    let mut waited_for = "ConnectResponse";
    let mut expected_session: Option<String> = None;
    let session_id = loop {
        let envelope = match recv_before_timeout(&mut incoming, waited_for).await {
            Ok(Some(envelope)) => envelope,
            Ok(None) => {
                println!("RESULT: signaling connection closed while waiting for {waited_for}");
                return Ok(());
            }
            Err(reason) => {
                println!("RESULT: {reason}, giving up");
                return Ok(());
            }
        };
        match envelope.body {
            Some(Body::ConnectResponse(response)) => {
                if !response.ok {
                    println!(
                        "ConnectResponse {{ ok: false, session_id: {:?}, error: {:?} }}",
                        response.session_id, response.error
                    );
                    println!("RESULT: connect failed, no session was opened");
                    return Ok(());
                }
                println!(
                    "ConnectResponse {{ ok: true, session_id: {:?} }}",
                    response.session_id
                );
                expected_session = Some(response.session_id.clone());
                let proof = auth_proof(password.as_bytes(), &response.session_id, &nonce)?;
                message_id += 1;
                client.send(Envelope::new(
                    Body::AuthResponse(AuthResponse {
                        session_id: response.session_id.clone(),
                        proof: proof.to_vec(),
                    }),
                    message_id,
                ))?;
                println!("auth response sent for session {}", response.session_id);
                waited_for = "AuthResult";
            }
            Some(Body::AuthResult(result)) => {
                // 只认本次会话的结果：别的会话（或没有会话）的 AuthResult 不能当成成功。
                if expected_session.as_deref() != Some(result.session_id.as_str()) {
                    println!(
                        "RESULT: AuthResult for session {:?} does not match the open session {:?}, treating as protocol error",
                        result.session_id, expected_session
                    );
                    return Ok(());
                }
                if !result.ok {
                    println!(
                        "AuthResult {{ ok: false, session_id: {:?}, error: {:?} }}",
                        result.session_id, result.error
                    );
                    println!("RESULT: the agent rejected the password, session stays unauthorized");
                    return Ok(());
                }
                println!(
                    "AuthResult {{ ok: true, session_id: {:?} }}",
                    result.session_id
                );
                break result.session_id;
            }
            other => println!("controller received: {other:?}"),
        }
    };

    // 第二阶段：只有已授权会话的 SDP 才会被转发，发一条 offer 等受控端的 answer。
    message_id += 1;
    client.send(Envelope::new(
        Body::SessionDescription(SessionDescription {
            session_id: session_id.clone(),
            sdp_type: SdpType::Offer as i32,
            sdp: "v=0\r\nprobe-offer".to_string(),
        }),
        message_id,
    ))?;
    println!(
        "sdp offer sent, waiting up to {}s for the relayed answer",
        HANDSHAKE_TIMEOUT.as_secs()
    );

    match tokio::time::timeout(HANDSHAKE_TIMEOUT, next_answer(&mut incoming, &session_id)).await {
        Ok(Some(answer)) => {
            println!(
                "relayed SDP answer: session = {}, type = {}, sdp = {:?}",
                answer.session_id, answer.sdp_type, answer.sdp
            );
            println!("RESULT: registration, connect, auth and SDP relay all succeeded end to end");
        }
        Ok(None) => println!("RESULT: signaling connection closed before the SDP answer"),
        Err(_) => println!(
            "RESULT: no SDP answer for session {session_id} within {}s (auth succeeded but relay did not)",
            HANDSHAKE_TIMEOUT.as_secs()
        ),
    }

    Ok(())
}

/// 一条尚未完成的挑战：nonce 与它到达的时刻（用于给证明设 5s 期限）。
struct PendingChallenge {
    nonce: Vec<u8>,
    received_at: Instant,
}

/// 等受控端的下一条消息。
///
/// 没有未完成挑战时是待机，等多久由人决定，不设上限；一旦有挑战未完成，等待就受最近
/// 一个 [`HANDSHAKE_TIMEOUT`] 期限约束，超时返回该会话 ID，让调用方明确报告而不是静默挂死。
async fn next_agent_envelope(
    incoming: &mut Receiver<Envelope>,
    pending: &HashMap<String, PendingChallenge>,
) -> Result<Option<Envelope>, String> {
    let Some((session_id, challenge)) = pending
        .iter()
        .min_by_key(|(_, challenge)| challenge.received_at)
    else {
        return Ok(incoming.recv().await);
    };
    let deadline = challenge.received_at + HANDSHAKE_TIMEOUT;
    let remaining = deadline.saturating_duration_since(Instant::now());
    match tokio::time::timeout(remaining, incoming.recv()).await {
        Ok(envelope) => Ok(envelope),
        Err(_) => Err(session_id.clone()),
    }
}

/// 等一条消息，超时返回「卡在哪一步」的原因，供调用方打印后退出。
async fn recv_before_timeout(
    incoming: &mut Receiver<Envelope>,
    what: &str,
) -> Result<Option<Envelope>, String> {
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, incoming.recv()).await {
        Ok(envelope) => Ok(envelope),
        Err(_) => Err(format!("no {what} within {}s", HANDSHAKE_TIMEOUT.as_secs())),
    }
}

/// 读到本会话的 `Answer`。
///
/// 只认 `session_id` 与本会话一致且类型为 `Answer` 的 SDP；其它 SDP（别的会话、或同会话
/// 的其它类型）打印后继续等，避免把不相关的消息误判成「SDP 转发成功」。
async fn next_answer(
    incoming: &mut Receiver<Envelope>,
    session_id: &str,
) -> Option<SessionDescription> {
    while let Some(envelope) = incoming.recv().await {
        match envelope.body {
            Some(Body::SessionDescription(description))
                if description.session_id.as_str() == session_id
                    && description.sdp_type == SdpType::Answer as i32 =>
            {
                return Some(description);
            }
            Some(Body::SessionDescription(description)) => {
                println!(
                    "ignoring unexpected SDP: session = {}, type = {}",
                    description.session_id, description.sdp_type
                );
            }
            other => println!("controller received: {other:?}"),
        }
    }
    None
}
