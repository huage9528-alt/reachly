//! M0 人工验收探针：在真实进程之间走完「注册 → 连接 → 挑战 → 证明 → 结果 → SDP」链路。
//!
//! 三个终端：
//! - 终端 A：`cargo run -p reachly-signaling-server`
//! - 终端 B：`cargo run -p reachly-signaling --example probe -- --role agent`
//! - 终端 C：`cargo run -p reachly-signaling --example probe -- --role controller --target <B 打印的 ID>`
//!
//! 两端密码默认都是 `probe1234`，可用 `--password` 覆盖。服务端全程不接触密码：它只转发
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

use std::collections::HashMap;
use std::time::Duration;

use reachly_protocol::identity::{DeviceIdentity, auth_proof, verify_auth_proof};
use reachly_protocol::messages::{
    AuthResponse, AuthResult, ConnectRequest, Envelope, SdpType, SessionDescription, envelope::Body,
};
use reachly_signaling::SignalingClient;
use tokio::sync::mpsc::Receiver;

const DEFAULT_URL: &str = "ws://127.0.0.1:8080/ws";
const DEFAULT_PASSWORD: &str = "probe1234";
/// 等 SDP answer 的上限：超过就报告「鉴权成功但转发没回来」，而不是永久挂住。
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

struct Options {
    role: String,
    url: String,
    target: String,
    password: String,
}

impl Options {
    fn parse() -> Result<Self, Box<dyn std::error::Error>> {
        let mut options = Self {
            role: String::new(),
            url: DEFAULT_URL.to_string(),
            target: String::new(),
            password: DEFAULT_PASSWORD.to_string(),
        };
        let mut args = std::env::args().skip(1);
        while let Some(flag) = args.next() {
            match flag.as_str() {
                "--role" => options.role = args.next().ok_or("--role needs a value")?,
                "--url" => options.url = args.next().ok_or("--url needs a value")?,
                "--target" => options.target = args.next().ok_or("--target needs a value")?,
                "--password" => options.password = args.next().ok_or("--password needs a value")?,
                other => return Err(format!("unknown argument: {other}").into()),
            }
        }
        Ok(options)
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = Options::parse()?;
    let (client, incoming) = SignalingClient::connect(&options.url).await?;

    match options.role.as_str() {
        "agent" => run_agent(client, incoming, &options.password).await,
        "controller" => run_controller(client, incoming, &options).await,
        other => Err(format!(
            "unknown role {other:?}; usage: --role agent|controller [--url URL] [--target ID] [--password PW]"
        )
        .into()),
    }
}

/// 受控端：注册、打印设备 ID，然后对每个会话做真实的密码校验。
async fn run_agent(
    client: SignalingClient,
    mut incoming: Receiver<Envelope>,
    password: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let identity = DeviceIdentity::generate()?;
    client.register(&identity)?;

    // 注册确认后再打印设备 ID：否则人工记录 ID 的瞬间服务端可能还没处理完注册，
    // 控端立刻发起连接会拿到「设备离线」，把正常链路误判成故障。
    let device_id = loop {
        let Some(envelope) = incoming.recv().await else {
            println!("RESULT: signaling connection closed before registration was confirmed");
            return Ok(());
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
    println!("agent waiting for a controller (Ctrl-C to stop)");

    // session_id → 挑战里的 nonce；控端算证明时用的就是它在 `ConnectRequest` 里发的 nonce。
    let mut challenges: HashMap<String, Vec<u8>> = HashMap::new();
    let mut message_id = 0u64;

    while let Some(envelope) = incoming.recv().await {
        match envelope.body {
            Some(Body::AuthChallenge(challenge)) => {
                println!(
                    "auth challenge: session = {}, nonce = {} bytes",
                    challenge.session_id,
                    challenge.nonce.len()
                );
                challenges.insert(challenge.session_id, challenge.nonce);
            }
            Some(Body::AuthResponse(response)) => {
                let session_id = response.session_id;
                let Some(nonce) = challenges.remove(&session_id) else {
                    println!("auth response for unknown session {session_id}, ignoring");
                    continue;
                };
                let ok =
                    verify_auth_proof(password.as_bytes(), &session_id, &nonce, &response.proof);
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
    println!("signaling connection closed");

    Ok(())
}

/// 控端：**不注册**，直接发 `ConnectRequest`，然后按真实流程算证明、打印结果。
async fn run_controller(
    client: SignalingClient,
    mut incoming: Receiver<Envelope>,
    options: &Options,
) -> Result<(), Box<dyn std::error::Error>> {
    // nonce 由控端生成并随 ConnectRequest 上行，服务端原样放进受控端收到的挑战里。
    // 探针不引额外的随机数依赖，借 Ed25519 公钥取 32 字节密码学随机数。
    let nonce = DeviceIdentity::generate()?.public_key().to_vec();
    let mut message_id = 1u64;

    client.send(Envelope::new(
        Body::ConnectRequest(ConnectRequest {
            target_device_id: options.target.clone(),
            nonce: nonce.clone(),
        }),
        message_id,
    ))?;
    println!("connect request sent to {}", options.target);

    // 第一阶段：拿到会话 ID 并提交证明，直到收到鉴权结果。
    let session_id = loop {
        let Some(envelope) = incoming.recv().await else {
            println!("RESULT: signaling connection closed before the handshake finished");
            return Ok(());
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
                let proof = auth_proof(options.password.as_bytes(), &response.session_id, &nonce)?;
                message_id += 1;
                client.send(Envelope::new(
                    Body::AuthResponse(AuthResponse {
                        session_id: response.session_id.clone(),
                        proof: proof.to_vec(),
                    }),
                    message_id,
                ))?;
                println!("auth response sent for session {}", response.session_id);
            }
            Some(Body::AuthResult(result)) => {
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
    println!("sdp offer sent, waiting up to 5s for the relayed answer");

    match tokio::time::timeout(ANSWER_TIMEOUT, next_session_description(&mut incoming)).await {
        Ok(Some(answer)) => {
            println!(
                "relayed SDP answer: session = {}, sdp = {:?}",
                answer.session_id, answer.sdp
            );
            println!("RESULT: registration, connect, auth and SDP relay all succeeded end to end");
        }
        Ok(None) => println!("RESULT: signaling connection closed before the SDP answer"),
        Err(_) => println!("RESULT: no SDP answer within 5s (auth succeeded but relay did not)"),
    }

    Ok(())
}

/// 读到下一条 `SessionDescription`；其它消息打印后跳过。
async fn next_session_description(incoming: &mut Receiver<Envelope>) -> Option<SessionDescription> {
    while let Some(envelope) = incoming.recv().await {
        match envelope.body {
            Some(Body::SessionDescription(description)) => return Some(description),
            other => println!("controller received: {other:?}"),
        }
    }
    None
}
