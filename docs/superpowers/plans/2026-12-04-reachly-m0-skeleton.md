# Reachly M0 — 骨架、协议与信令服务 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 建立可编译的 Rust workspace，定义协议消息与设备身份，并实现信令服务与客户端，使「受控端注册 → 控端发起连接 → 鉴权挑战 → 鉴权通过 → SDP 转发」整条链路在两台机器上可验证。

**Architecture:** 三个 crate。`reachly-protocol` 只依赖 protobuf 与密码学库，无平台依赖，服务端可单独编译；`reachly-signaling-server` 用 axum 提供 WebSocket 接入，内部 `Hub` 负责设备注册与消息路由（纯逻辑，可无网络单测）；`reachly-signaling` 是客户端库，后台任务负责 WS 收发，业务通过 channel 交互。媒体流不进入本计划范围。

**Tech Stack:** Rust 2024 edition、tokio 1.x、axum 0.8（ws feature）、prost 0.13（直接 derive，不使用 .proto 与 protoc）、ed25519-dalek 2.x、hmac + sha2、tokio-tungstenite（仅测试与探针）、thiserror、tracing。

**Spec:** `docs/superpowers/specs/2026-12-04-reachly-remote-desktop-design.md`（§4 连接建立与鉴权、§6 错误处理、§8 里程碑 M0）

## Global Constraints

以下约束对**每个任务**都生效，不再逐条重复：

- edition = "2024"，workspace 统一版本；不追 nightly。
- `cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 三条必须全绿才算完成。
- 非测试代码禁止 `unwrap()` / `expect()`；测试禁止 `sleep` 等待时序（用 `tokio::time::timeout`）。
- 协议只允许 protobuf wire format，禁止 JSON 替代；`protocol_version = 1`。
- 禁止任何外发网络请求（无 telemetry、无版本检查）。
- 依赖 license 必须 Apache-2.0 兼容；禁止 GPL/AGPL。
- 提交遵循 Conventional Commits，一次提交一件事。
- 消息与字段命名以本文档为准，不得自行改名（后续任务依赖这些名字）。
- 开发环境为 Windows + 最新 stable Rust；测试只用 `127.0.0.1`，不依赖真实外网。

### 本机构建环境（已就绪，勿改）

- 主机三元组是 **`x86_64-pc-windows-gnu`**，不是默认的 `-msvc`：本机没有装 MSVC C++ 工具链与 Windows SDK。
- 仓库根的 `.cargo/config.toml` 已把链接器指向 `.cargo/linker-mingw.cmd`，该脚本补齐 PATH 后调用本机 mingw-w64 GCC。**不要删除或改动这两个文件**，否则 `cargo build` 会在链接阶段失败。
- PATH 里另有一个 `D:\software\TDM-GCC-64`，缺少 `libgcc_eh.a`，用它链接必失败；不要去"修"它，那是另一个项目的工具链。
- 若 `cargo` 不在 PATH 上，使用 `$env:USERPROFILE\.cargo\bin\cargo.exe`。
- 已用 hello-world 验证：`cargo build` 成功、产物可运行。任何任务开工前若发现构建环境异常，先停下来报告，不要自行更换工具链。

## File Structure

```
reachly/
├─ Cargo.toml                                   # workspace 根
├─ crates/
│  ├─ reachly-protocol/
│  │  ├─ Cargo.toml
│  │  ├─ src/
│  │  │  ├─ lib.rs                              # 模块导出、版本常量、编解码
│  │  │  ├─ messages.rs                         # protobuf 消息定义（prost derive）
│  │  │  ├─ error.rs                            # ProtocolError / IdentityError
│  │  │  └─ identity.rs                         # 设备身份、9 位 ID、鉴权证明
│  │  └─ tests/
│  │     ├─ protocol_codec.rs
│  │     └─ identity.rs
│  ├─ reachly-signaling-server/
│  │  ├─ Cargo.toml
│  │  ├─ src/
│  │  │  ├─ main.rs                             # 启动入口（读监听地址）
│  │  │  ├─ lib.rs                              # 导出 hub 与 router
│  │  │  ├─ hub_tests.rs                        # hub 单测（#[cfg(test)] 模块）
│  │  │  ├─ hub.rs                              # 注册表与路由（纯逻辑，无 IO）
│  │  │  └─ ws.rs                               # axum WebSocket 适配层
│  │  └─ tests/
│  │     └─ ws_protocol.rs                      # 裸 WS 客户端驱动服务端
│  └─ reachly-signaling/
│     ├─ Cargo.toml
│     ├─ src/
│     │  ├─ lib.rs                              # SignalingClient
│     │  └─ error.rs                            # ClientError
│     ├─ tests/
│     │  ├─ client.rs
│     │  └─ end_to_end.rs                       # 完整链路（放在客户端侧，避免 dev-dep 环）
│     └─ examples/
│        └─ probe.rs                            # M0 人工验收探针
```

职责边界：`hub.rs` 纯逻辑可无网络单测，`ws.rs` 只做传输适配（薄），客户端库只管连接与读写。三者不重叠。

> 为什么端到端测试放在 `reachly-signaling/tests/`：客户端 crate 的 dev-dependency 已经指向服务端 crate，测试放这边只形成单向引用；若放服务端侧再让服务端 dev-depend 客户端，就构成双向 dev-dependency。

---

### Task 1: workspace 骨架与协议消息定义

**Files:**
- Create: `Cargo.toml`
- Create: `crates/reachly-protocol/Cargo.toml`
- Create: `crates/reachly-protocol/src/lib.rs`
- Create: `crates/reachly-protocol/src/messages.rs`

**Interfaces:**
- Consumes: 无
- Produces:
  - `reachly_protocol::PROTOCOL_VERSION: u32`
  - `reachly_protocol::messages::{Envelope, envelope::Body, RegisterRequest, RegisterResponse, ConnectRequest, ConnectResponse, AuthChallenge, AuthResponse, AuthResult, SessionDescription, SdpType, IceCandidate, TurnCredentials, Heartbeat, Abort}`
  - `Envelope::new(body: envelope::Body, message_id: u64) -> Envelope`

- [ ] **Step 1: 建立 workspace 根 Cargo.toml**

```toml
[workspace]
resolver = "3"
members = ["crates/*"]

[workspace.package]
version = "0.1.0"
edition = "2024"
license = "Apache-2.0"

[workspace.dependencies]
tokio = { version = "1", features = ["rt-multi-thread", "macros", "net", "sync", "time", "signal"] }
axum = { version = "0.8", features = ["ws"] }
prost = "0.13"
ed25519-dalek = "2"
hmac = "0.12"
sha2 = "0.10"
subtle = "2"
getrandom = "0.3"
thiserror = "2"
tracing = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter"] }
tokio-tungstenite = "0.27"
futures-util = "0.3"
```

- [ ] **Step 2: 写第一个失败的测试**

创建 `crates/reachly-protocol/Cargo.toml`：

```toml
[package]
name = "reachly-protocol"
version.workspace = true
edition.workspace = true
license.workspace = true

[dependencies]
prost = { workspace = true }
ed25519-dalek = { workspace = true }
hmac = { workspace = true }
sha2 = { workspace = true }
subtle = { workspace = true }
getrandom = { workspace = true }
thiserror = { workspace = true }
```

创建 `crates/reachly-protocol/src/lib.rs`：

```rust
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
```

- [ ] **Step 3: 运行测试确认失败**

Run: `cargo test -p reachly-protocol`
Expected: 编译失败，报 `unresolved import` / 找不到 `Envelope`——因为 `messages.rs` 与 `Envelope::new` 尚不存在

- [ ] **Step 4: 写最小实现——消息定义**

创建 `crates/reachly-protocol/src/messages.rs`：

```rust
use prost::{Message, Oneof};

#[derive(Clone, PartialEq, Message)]
pub struct Envelope {
    #[prost(uint32, tag = "1")]
    pub protocol_version: u32,
    #[prost(uint64, tag = "2")]
    pub message_id: u64,
    #[prost(oneof = "envelope::Body", tags = "10,11,12,13,14,15,16,17,18,19,20,21")]
    pub body: Option<envelope::Body>,
}

impl Envelope {
    pub fn new(body: envelope::Body, message_id: u64) -> Self {
        Self {
            protocol_version: crate::PROTOCOL_VERSION,
            message_id,
            body: Some(body),
        }
    }
}

pub mod envelope {
    use super::*;

    #[derive(Clone, PartialEq, Oneof)]
    pub enum Body {
        #[prost(message, tag = "10")]
        RegisterRequest(RegisterRequest),
        #[prost(message, tag = "11")]
        RegisterResponse(RegisterResponse),
        #[prost(message, tag = "12")]
        ConnectRequest(ConnectRequest),
        #[prost(message, tag = "13")]
        ConnectResponse(ConnectResponse),
        #[prost(message, tag = "14")]
        AuthChallenge(AuthChallenge),
        #[prost(message, tag = "15")]
        AuthResponse(AuthResponse),
        #[prost(message, tag = "16")]
        AuthResult(AuthResult),
        #[prost(message, tag = "17")]
        SessionDescription(SessionDescription),
        #[prost(message, tag = "18")]
        IceCandidate(IceCandidate),
        #[prost(message, tag = "19")]
        TurnCredentials(TurnCredentials),
        #[prost(message, tag = "20")]
        Heartbeat(Heartbeat),
        #[prost(message, tag = "21")]
        Abort(Abort),
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct RegisterRequest {
    #[prost(bytes = "vec", tag = "1")]
    pub public_key: Vec<u8>,
    #[prost(string, tag = "2")]
    pub device_id: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct RegisterResponse {
    #[prost(bool, tag = "1")]
    pub ok: bool,
    #[prost(string, tag = "2")]
    pub error: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct ConnectRequest {
    #[prost(string, tag = "1")]
    pub target_device_id: String,
    #[prost(bytes = "vec", tag = "2")]
    pub nonce: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ConnectResponse {
    #[prost(bool, tag = "1")]
    pub ok: bool,
    #[prost(string, tag = "2")]
    pub error: String,
    #[prost(string, tag = "3")]
    pub session_id: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct AuthChallenge {
    #[prost(string, tag = "1")]
    pub session_id: String,
    #[prost(bytes = "vec", tag = "2")]
    pub nonce: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct AuthResponse {
    #[prost(string, tag = "1")]
    pub session_id: String,
    #[prost(bytes = "vec", tag = "2")]
    pub proof: Vec<u8>,
}

#[derive(Clone, PartialEq, Message)]
pub struct AuthResult {
    #[prost(string, tag = "1")]
    pub session_id: String,
    #[prost(bool, tag = "2")]
    pub ok: bool,
    #[prost(string, tag = "3")]
    pub error: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ::prost::Enumeration)]
#[repr(i32)]
pub enum SdpType {
    Unspecified = 0,
    Offer = 1,
    Answer = 2,
}

#[derive(Clone, PartialEq, Message)]
pub struct SessionDescription {
    #[prost(string, tag = "1")]
    pub session_id: String,
    #[prost(enumeration = "SdpType", tag = "2")]
    pub sdp_type: i32,
    #[prost(string, tag = "3")]
    pub sdp: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct IceCandidate {
    #[prost(string, tag = "1")]
    pub session_id: String,
    #[prost(string, tag = "2")]
    pub candidate: String,
    #[prost(string, tag = "3")]
    pub sdp_mid: String,
    #[prost(uint32, tag = "4")]
    pub sdp_mline_index: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct TurnCredentials {
    #[prost(string, tag = "1")]
    pub username: String,
    #[prost(string, tag = "2")]
    pub password: String,
    #[prost(uint32, tag = "3")]
    pub ttl_seconds: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct Heartbeat {
    #[prost(uint64, tag = "1")]
    pub seq: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct Abort {
    #[prost(string, tag = "1")]
    pub session_id: String,
    #[prost(string, tag = "2")]
    pub reason: String,
}
```

- [ ] **Step 5: 运行测试确认通过**

Run: `cargo test -p reachly-protocol`
Expected: PASS，1 个测试通过

- [ ] **Step 6: 提交**

```bash
git add Cargo.toml crates/reachly-protocol
git commit -m "feat(protocol): add workspace skeleton and protobuf message definitions"
```

---

### Task 2: 编解码、版本校验与错误类型

**Files:**
- Create: `crates/reachly-protocol/src/error.rs`
- Modify: `crates/reachly-protocol/src/lib.rs`（增加 `pub mod error;`、`encode`、`decode`、`validate`）
- Create: `crates/reachly-protocol/tests/protocol_codec.rs`

**Interfaces:**
- Consumes: Task 1 的 `Envelope`、`envelope::Body`、`PROTOCOL_VERSION`
- Produces:
  - `reachly_protocol::{encode, decode, validate}`
  - `encode(&Envelope) -> Result<Vec<u8>, ProtocolError>`
  - `decode(&[u8]) -> Result<Envelope, ProtocolError>`
  - `validate(&Envelope) -> Result<(), ProtocolError>`
  - `reachly_protocol::error::ProtocolError`（`Decode(String)` / `Encode(String)` / `VersionMismatch { expected, got }` / `MissingBody`）

- [ ] **Step 1: 写失败的测试**

创建 `crates/reachly-protocol/tests/protocol_codec.rs`：

```rust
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
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p reachly-protocol --test protocol_codec`
Expected: 编译失败，`unresolved import reachly_protocol::error`，函数 `decode` / `validate` 不存在

- [ ] **Step 3: 写最小实现**

创建 `crates/reachly-protocol/src/error.rs`：

```rust
/// 协议层错误。刻意不携带 `prost::DecodeError`，避免第三方错误类型泄漏进公共 API。
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("failed to decode envelope: {0}")]
    Decode(String),

    #[error("failed to encode envelope: {0}")]
    Encode(String),

    #[error("protocol version mismatch: expected {expected}, got {got}")]
    VersionMismatch { expected: u32, got: u32 },

    #[error("envelope has no body")]
    MissingBody,
}
```

修改 `crates/reachly-protocol/src/lib.rs`，整体替换为：

```rust
pub mod error;
pub mod messages;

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
```

> 注：此时 `identity` 模块还不存在，Task 3 会新增它。`pub mod messages;` 保持不动即可。

- [ ] **Step 4: 运行确认通过**

Run: `cargo test -p reachly-protocol`
Expected: PASS，`protocol_codec` 的 4 个测试 + 内联的 1 个测试全通过

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-protocol
git commit -m "feat(protocol): add codec helpers, version validation and ProtocolError"
```

---

### Task 3: 设备身份、9 位设备 ID 与鉴权证明

**Files:**
- Create: `crates/reachly-protocol/src/identity.rs`
- Modify: `crates/reachly-protocol/src/lib.rs`（增加 `pub mod identity;`）
- Create: `crates/reachly-protocol/tests/identity.rs`

**Interfaces:**
- Consumes: 无（仅第三方 crate）
- Produces:
  - `reachly_protocol::identity::{DeviceIdentity, DeviceId, derive_device_id, auth_proof, verify_auth_proof}`
  - `DeviceIdentity::{generate, from_seed, public_key, device_id, sign, verify}`
  - `derive_device_id(public_key: &[u8; 32]) -> DeviceId`
  - `auth_proof(password: &[u8], session_id: &str, nonce: &[u8]) -> Result<[u8; 32], IdentityError>`
  - `verify_auth_proof(password: &[u8], session_id: &str, nonce: &[u8], proof: &[u8]) -> bool`
  - `DeviceId::{as_str, parse}`，`DeviceId: Display + Eq + Hash`

- [ ] **Step 1: 写失败的测试**

创建 `crates/reachly-protocol/tests/identity.rs`：

```rust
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
    assert!(!verify_auth_proof(b"wrongpass", "sess-1", b"nonce-a", &proof));
    assert!(!verify_auth_proof(b"secret12", "sess-1", b"nonce-b", &proof));
    assert!(!verify_auth_proof(b"secret12", "sess-1", b"nonce-a", &[0u8; 8]));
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
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p reachly-protocol --test identity`
Expected: 编译失败，`unresolved import reachly_protocol::identity`

- [ ] **Step 3: 写最小实现**

创建 `crates/reachly-protocol/src/identity.rs`：

```rust
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

const DEVICE_ID_BASE: u32 = 100_000_000;
const DEVICE_ID_MODULUS: u32 = 900_000_000;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum IdentityError {
    #[error("device id must be exactly 9 ascii digits")]
    InvalidDeviceId,

    #[error("invalid hmac key: {0}")]
    InvalidKey(String),

    #[error("failed to generate random seed: {0}")]
    Rng(String),
}

/// 9 位数字设备 ID，由公钥指纹派生。
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct DeviceId(String);

impl DeviceId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn parse(value: &str) -> Result<Self, IdentityError> {
        let ok = value.len() == 9 && value.bytes().all(|b| b.is_ascii_digit());
        if ok {
            Ok(Self(value.to_string()))
        } else {
            Err(IdentityError::InvalidDeviceId)
        }
    }
}

impl std::fmt::Display for DeviceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// 由公钥派生稳定的 9 位设备 ID：SHA-256 取前 4 字节，映射到 [100000000, 999999999]。
pub fn derive_device_id(public_key: &[u8; 32]) -> DeviceId {
    let digest = Sha256::digest(public_key);
    let raw = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
    let value = DEVICE_ID_BASE + (raw % DEVICE_ID_MODULUS);
    DeviceId(format!("{value:09}"))
}

/// 受控端本地身份：Ed25519 密钥对。
#[derive(Clone)]
pub struct DeviceIdentity {
    key: SigningKey,
}

impl DeviceIdentity {
    pub fn generate() -> Result<Self, IdentityError> {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).map_err(|e| IdentityError::Rng(e.to_string()))?;
        Ok(Self::from_seed(seed))
    }

    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self {
            key: SigningKey::from_bytes(&seed),
        }
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }

    pub fn device_id(&self) -> DeviceId {
        derive_device_id(&self.public_key())
    }

    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.key.sign(message).to_bytes()
    }

    pub fn verify(public_key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
        let Ok(key) = VerifyingKey::from_bytes(public_key) else {
            return false;
        };
        let sig = Signature::from_bytes(signature);
        key.verify_strict(message, &sig).is_ok()
    }
}

/// 控端持有的密码 → 鉴权证明。
/// proof = HMAC-SHA256(key = password, message = session_id || 0x00 || nonce)
pub fn auth_proof(
    password: &[u8],
    session_id: &str,
    nonce: &[u8],
) -> Result<[u8; 32], IdentityError> {
    let mut mac =
        HmacSha256::new_from_slice(password).map_err(|e| IdentityError::InvalidKey(e.to_string()))?;
    mac.update(session_id.as_bytes());
    mac.update(&[0u8]);
    mac.update(nonce);
    let bytes = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

/// 受控端校验鉴权证明，常量时间比较。
pub fn verify_auth_proof(password: &[u8], session_id: &str, nonce: &[u8], proof: &[u8]) -> bool {
    let Ok(expected) = auth_proof(password, session_id, nonce) else {
        return false;
    };
    if proof.len() != expected.len() {
        return false;
    }
    expected.ct_eq(proof).into()
}
```

在 `crates/reachly-protocol/src/lib.rs` 顶部（`pub mod error;` 之后）增加一行：

```rust
pub mod identity;
```

- [ ] **Step 4: 运行确认通过**

Run: `cargo test -p reachly-protocol`
Expected: PASS，identity 的 6 个 + protocol_codec 的 4 个 + 内联 1 个全通过

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-protocol
git commit -m "feat(protocol): add device identity, 9-digit device id and auth proof"
```

---

### Task 4: Hub 注册表与路由（纯逻辑，无网络）

**Files:**
- Create: `crates/reachly-signaling-server/Cargo.toml`
- Create: `crates/reachly-signaling-server/src/lib.rs`
- Create: `crates/reachly-signaling-server/src/hub.rs`
- Create: `crates/reachly-signaling-server/src/hub_tests.rs`

**Interfaces:**
- Consumes: `reachly_protocol::messages::{Envelope, envelope::Body, ...}`
- Produces:
  - `reachly_signaling_server::hub::{Hub, HubError, Peer, EnvelopeSender}`
  - `Peer::Agent(String)` / `Peer::Controller(u64)`
  - `Hub::{new, register_agent, bind_controller, unregister_agent, next_controller_id, handle}`
  - `register_agent(&self, device_id: String, tx: EnvelopeSender) -> Result<(), HubError>`
  - `next_controller_id(&self) -> u64`
  - `handle(&self, peer: &Peer, envelope: Envelope) -> Result<(), HubError>`
  - 会话 ID 形如 `sess-1`、`sess-2`

- [ ] **Step 1: 写失败的测试**

创建 `crates/reachly-signaling-server/Cargo.toml`：

```toml
[package]
name = "reachly-signaling-server"
version.workspace = true
edition.workspace = true
license.workspace = true

[dependencies]
reachly-protocol = { path = "../reachly-protocol" }
tokio = { workspace = true }
axum = { workspace = true }
futures-util = { workspace = true }
tracing = { workspace = true }
tracing-subscriber = { workspace = true }
thiserror = { workspace = true }

[dev-dependencies]
tokio-tungstenite = { workspace = true }
```

创建 `crates/reachly-signaling-server/src/lib.rs`：

```rust
pub mod hub;

#[cfg(test)]
mod hub_tests;
```

创建 `crates/reachly-signaling-server/src/hub_tests.rs`：

```rust
use reachly_protocol::messages::{
    AuthResponse, AuthResult, ConnectRequest, Envelope, Heartbeat, IceCandidate, SdpType,
    SessionDescription, envelope::Body,
};
use reachly_signaling_server::hub::{Hub, HubError, Peer};
use tokio::sync::mpsc;

fn env(body: Body) -> Envelope {
    Envelope::new(body, 1)
}

async fn online_agent(hub: &Hub, device_id: &str) -> mpsc::Receiver<Envelope> {
    let (tx, rx) = mpsc::channel(8);
    hub.register_agent(device_id.to_string(), tx)
        .await
        .expect("register agent");
    rx
}

async fn online_controller(hub: &Hub, conn: u64) -> mpsc::Receiver<Envelope> {
    let (tx, rx) = mpsc::channel(8);
    hub.bind_controller(conn, tx).await;
    rx
}

#[tokio::test]
async fn controller_can_reach_online_agent() {
    let hub = Hub::new();
    let mut agent_rx = online_agent(&hub, "111111111").await;
    let mut ctrl_rx = online_controller(&hub, 1).await;

    hub.handle(
        &Peer::Controller(1),
        env(Body::ConnectRequest(ConnectRequest {
            target_device_id: "111111111".to_string(),
            nonce: b"n-1".to_vec(),
        })),
    )
    .await
    .expect("connect request");

    let on_agent = agent_rx.recv().await.expect("agent receives challenge");
    let Some(Body::AuthChallenge(challenge)) = on_agent.body else {
        panic!("expected AuthChallenge");
    };
    assert_eq!(challenge.nonce, b"n-1");

    let on_ctrl = ctrl_rx.recv().await.expect("controller receives response");
    let Some(Body::ConnectResponse(response)) = on_ctrl.body else {
        panic!("expected ConnectResponse");
    };
    assert!(response.ok);
    assert_eq!(response.session_id, challenge.session_id);
}

#[tokio::test]
async fn offline_agent_yields_device_offline() {
    let hub = Hub::new();
    let _ctrl_rx = online_controller(&hub, 1).await;

    let result = hub
        .handle(
            &Peer::Controller(1),
            env(Body::ConnectRequest(ConnectRequest {
                target_device_id: "222222222".to_string(),
                nonce: b"n-1".to_vec(),
            })),
        )
        .await;
    assert!(matches!(result, Err(HubError::DeviceOffline(_))));
}

#[tokio::test]
async fn auth_flow_forwards_proof_then_result_and_then_sdp() {
    let hub = Hub::new();
    let mut agent_rx = online_agent(&hub, "333333333").await;
    let mut ctrl_rx = online_controller(&hub, 1).await;

    hub.handle(
        &Peer::Controller(1),
        env(Body::ConnectRequest(ConnectRequest {
            target_device_id: "333333333".to_string(),
            nonce: b"n-2".to_vec(),
        })),
    )
    .await
    .expect("connect");
    let _ = ctrl_rx.recv().await.expect("connect response");
    let challenge = agent_rx.recv().await.expect("challenge");
    let Some(Body::AuthChallenge(challenge)) = challenge.body else {
        panic!("expected challenge");
    };
    let session_id = challenge.session_id;

    hub.handle(
        &Peer::Controller(1),
        env(Body::AuthResponse(AuthResponse {
            session_id: session_id.clone(),
            proof: vec![1, 2, 3],
        })),
    )
    .await
    .expect("forward proof");

    let forwarded = agent_rx.recv().await.expect("agent gets proof");
    assert!(matches!(forwarded.body, Some(Body::AuthResponse(_))));

    hub.handle(
        &Peer::Agent("333333333".to_string()),
        env(Body::AuthResult(AuthResult {
            session_id: session_id.clone(),
            ok: true,
            error: String::new(),
        })),
    )
    .await
    .expect("auth result");

    let result = ctrl_rx.recv().await.expect("controller gets result");
    let Some(Body::AuthResult(r)) = result.body else {
        panic!("expected AuthResult");
    };
    assert!(r.ok);

    hub.handle(
        &Peer::Controller(1),
        env(Body::SessionDescription(SessionDescription {
            session_id: session_id.clone(),
            sdp_type: SdpType::Offer as i32,
            sdp: "v=0".to_string(),
        })),
    )
    .await
    .expect("forward offer");
    assert!(matches!(
        agent_rx.recv().await.expect("offer").body,
        Some(Body::SessionDescription(_))
    ));

    hub.handle(
        &Peer::Agent("333333333".to_string()),
        env(Body::IceCandidate(IceCandidate {
            session_id,
            candidate: "candidate:1".to_string(),
            sdp_mid: "0".to_string(),
            sdp_mline_index: 0,
        })),
    )
    .await
    .expect("forward candidate");
    assert!(matches!(
        ctrl_rx.recv().await.expect("candidate").body,
        Some(Body::IceCandidate(_))
    ));
}

#[tokio::test]
async fn sdp_before_auth_is_rejected() {
    let hub = Hub::new();
    let _agent_rx = online_agent(&hub, "444444444").await;
    let _ctrl_rx = online_controller(&hub, 1).await;

    hub.handle(
        &Peer::Controller(1),
        env(Body::ConnectRequest(ConnectRequest {
            target_device_id: "444444444".to_string(),
            nonce: b"n-3".to_vec(),
        })),
    )
    .await
    .expect("connect");

    let result = hub
        .handle(
            &Peer::Controller(1),
            env(Body::SessionDescription(SessionDescription {
                session_id: "sess-1".to_string(),
                sdp_type: SdpType::Offer as i32,
                sdp: "v=0".to_string(),
            })),
        )
        .await;
    assert!(matches!(result, Err(HubError::NotAuthorized(_))));
}

#[tokio::test]
async fn heartbeat_is_swallowed() {
    let hub = Hub::new();
    let mut agent_rx = online_agent(&hub, "555555555").await;

    hub.handle(
        &Peer::Agent("555555555".to_string()),
        env(Body::Heartbeat(Heartbeat { seq: 1 })),
    )
    .await
    .expect("heartbeat ok");

    assert!(agent_rx.try_recv().is_err(), "heartbeat must not echo");
}

#[tokio::test]
async fn duplicate_registration_replaces_old_sender() {
    let hub = Hub::new();
    let (old_tx, mut old_rx) = mpsc::channel(8);
    hub.register_agent("666666666".to_string(), old_tx)
        .await
        .expect("first register");
    let mut new_rx = online_agent(&hub, "666666666").await;
    let _ctrl_rx = online_controller(&hub, 1).await;

    hub.handle(
        &Peer::Controller(1),
        env(Body::ConnectRequest(ConnectRequest {
            target_device_id: "666666666".to_string(),
            nonce: b"n-4".to_vec(),
        })),
    )
    .await
    .expect("connect");

    assert!(new_rx.recv().await.is_some(), "new sender must receive");
    assert!(old_rx.try_recv().is_err(), "old sender must be replaced");
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p reachly-signaling-server`
Expected: 编译失败，`unresolved import reachly_signaling_server::hub`

- [ ] **Step 3: 写最小实现**

创建 `crates/reachly-signaling-server/src/hub.rs`：

```rust
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use reachly_protocol::messages::{
    AuthChallenge, AuthResult, ConnectResponse, Envelope, Heartbeat, envelope::Body,
};
use tokio::sync::{RwLock, mpsc};

pub type EnvelopeSender = mpsc::Sender<Envelope>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Peer {
    Agent(String),
    Controller(u64),
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum HubError {
    #[error("device {0} is offline")]
    DeviceOffline(String),

    #[error("unknown session {0}")]
    UnknownSession(String),

    #[error("session {0} is not authorized")]
    NotAuthorized(String),

    #[error("peer is not registered")]
    NotRegistered,

    #[error("unexpected message: {0}")]
    Unexpected(String),
}

struct Session {
    agent: String,
    controller: u64,
    state: SessionState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionState {
    AwaitingAuth,
    Authorized,
}

pub struct Hub {
    agents: RwLock<HashMap<String, EnvelopeSender>>,
    controllers: RwLock<HashMap<u64, EnvelopeSender>>,
    sessions: RwLock<HashMap<String, Session>>,
    next_session: AtomicU64,
    next_controller: AtomicU64,
}

impl Hub {
    pub fn new() -> Self {
        Self {
            agents: RwLock::new(HashMap::new()),
            controllers: RwLock::new(HashMap::new()),
            sessions: RwLock::new(HashMap::new()),
            next_session: AtomicU64::new(1),
            next_controller: AtomicU64::new(1),
        }
    }

    pub async fn register_agent(
        &self,
        device_id: String,
        tx: EnvelopeSender,
    ) -> Result<(), HubError> {
        self.agents.write().await.insert(device_id, tx);
        Ok(())
    }

    pub async fn unregister_agent(&self, device_id: &str) {
        self.agents.write().await.remove(device_id);
    }

    pub async fn bind_controller(&self, conn_id: u64, tx: EnvelopeSender) {
        self.controllers.write().await.insert(conn_id, tx);
    }

    /// 为新接入的连接分配控制器序号。仅传输层使用。
    pub fn next_controller_id(&self) -> u64 {
        self.next_controller.fetch_add(1, Ordering::Relaxed)
    }

    pub async fn handle(&self, peer: &Peer, envelope: Envelope) -> Result<(), HubError> {
        let Some(body) = envelope.body.clone() else {
            return Err(HubError::Unexpected("missing body".to_string()));
        };

        match (&body, peer) {
            (Body::Heartbeat(Heartbeat { .. }), _) => Ok(()),

            (Body::ConnectRequest(req), Peer::Controller(conn_id)) => {
                self.open_session(*conn_id, &req.target_device_id, &req.nonce)
                    .await
            }
            (Body::ConnectRequest(_), _) => Err(HubError::Unexpected(
                "ConnectRequest must come from a controller".to_string(),
            )),

            (Body::AuthResponse(resp), Peer::Controller(_)) => {
                let agent = self.session_agent(&resp.session_id).await?;
                self.send_to_agent(&agent, envelope).await
            }

            (Body::AuthResult(result), Peer::Agent(device_id)) => {
                self.apply_auth_result(device_id, result).await
            }
            (Body::AuthResult(_), _) => Err(HubError::Unexpected(
                "AuthResult must come from the agent".to_string(),
            )),

            (Body::SessionDescription(desc), _) => {
                self.require_authorized(&desc.session_id).await?;
                self.forward_to_peer(peer, &desc.session_id, envelope).await
            }
            (Body::IceCandidate(cand), _) => {
                self.forward_to_peer(peer, &cand.session_id, envelope).await
            }
            (Body::Abort(abort), _) => {
                let forwarded = self.forward_to_peer(peer, &abort.session_id, envelope).await;
                self.sessions.write().await.remove(&abort.session_id);
                forwarded
            }

            (Body::RegisterRequest(_) | Body::RegisterResponse(_), _) => Err(HubError::Unexpected(
                "registration is handled by the transport layer".to_string(),
            )),
            (Body::TurnCredentials(_), _) => Err(HubError::Unexpected(
                "turn credentials are issued by the server".to_string(),
            )),
            (Body::ConnectResponse(_), _) => Err(HubError::Unexpected(
                "ConnectResponse is server-generated".to_string(),
            )),
        }
    }

    async fn open_session(
        &self,
        conn_id: u64,
        target: &str,
        nonce: &[u8],
    ) -> Result<(), HubError> {
        let agent_tx = {
            let agents = self.agents.read().await;
            agents
                .get(target)
                .cloned()
                .ok_or_else(|| HubError::DeviceOffline(target.to_string()))?
        };

        let controller_tx = {
            let controllers = self.controllers.read().await;
            controllers
                .get(&conn_id)
                .cloned()
                .ok_or(HubError::NotRegistered)?
        };

        let session_number = self.next_session.fetch_add(1, Ordering::Relaxed);
        let session_id = format!("sess-{session_number}");

        {
            let mut sessions = self.sessions.write().await;
            sessions.insert(
                session_id.clone(),
                Session {
                    agent: target.to_string(),
                    controller: conn_id,
                    state: SessionState::AwaitingAuth,
                },
            );
        }

        let challenge = Envelope::new(
            Body::AuthChallenge(AuthChallenge {
                session_id: session_id.clone(),
                nonce: nonce.to_vec(),
            }),
            0,
        );
        agent_tx
            .send(challenge)
            .await
            .map_err(|_| HubError::DeviceOffline(target.to_string()))?;

        let response = Envelope::new(
            Body::ConnectResponse(ConnectResponse {
                ok: true,
                error: String::new(),
                session_id,
            }),
            0,
        );
        controller_tx
            .send(response)
            .await
            .map_err(|_| HubError::NotRegistered)?;

        Ok(())
    }

    async fn apply_auth_result(
        &self,
        device_id: &str,
        result: &AuthResult,
    ) -> Result<(), HubError> {
        let controller_conn = {
            let mut sessions = self.sessions.write().await;
            let session = sessions
                .get_mut(&result.session_id)
                .ok_or_else(|| HubError::UnknownSession(result.session_id.clone()))?;
            if session.agent != device_id {
                return Err(HubError::NotAuthorized(result.session_id.clone()));
            }
            if result.ok {
                session.state = SessionState::Authorized;
            }
            session.controller
        };

        let controller_tx = {
            let controllers = self.controllers.read().await;
            controllers
                .get(&controller_conn)
                .cloned()
                .ok_or(HubError::NotRegistered)?
        };

        let envelope = Envelope::new(Body::AuthResult(result.clone()), 0);
        controller_tx
            .send(envelope)
            .await
            .map_err(|_| HubError::NotRegistered)
    }

    async fn forward_to_peer(
        &self,
        from: &Peer,
        session_id: &str,
        envelope: Envelope,
    ) -> Result<(), HubError> {
        let (agent_id, controller_conn) = {
            let sessions = self.sessions.read().await;
            let session = sessions
                .get(session_id)
                .ok_or_else(|| HubError::UnknownSession(session_id.to_string()))?;
            (session.agent.clone(), session.controller)
        };

        match from {
            Peer::Controller(_) => self.send_to_agent(&agent_id, envelope).await,
            Peer::Agent(_) => {
                let tx = {
                    let controllers = self.controllers.read().await;
                    controllers
                        .get(&controller_conn)
                        .cloned()
                        .ok_or(HubError::NotRegistered)?
                };
                tx.send(envelope).await.map_err(|_| HubError::NotRegistered)
            }
        }
    }

    async fn require_authorized(&self, session_id: &str) -> Result<(), HubError> {
        let sessions = self.sessions.read().await;
        let session = sessions
            .get(session_id)
            .ok_or_else(|| HubError::UnknownSession(session_id.to_string()))?;
        if session.state == SessionState::Authorized {
            Ok(())
        } else {
            Err(HubError::NotAuthorized(session_id.to_string()))
        }
    }

    async fn session_agent(&self, session_id: &str) -> Result<String, HubError> {
        let sessions = self.sessions.read().await;
        sessions
            .get(session_id)
            .map(|s| s.agent.clone())
            .ok_or_else(|| HubError::UnknownSession(session_id.to_string()))
    }

    async fn send_to_agent(&self, device_id: &str, envelope: Envelope) -> Result<(), HubError> {
        let tx = {
            let agents = self.agents.read().await;
            agents
                .get(device_id)
                .cloned()
                .ok_or_else(|| HubError::DeviceOffline(device_id.to_string()))?
        };
        tx.send(envelope)
            .await
            .map_err(|_| HubError::DeviceOffline(device_id.to_string()))
    }
}

impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}
```

- [ ] **Step 4: 运行确认通过**

Run: `cargo test -p reachly-signaling-server`
Expected: PASS，6 个 hub 测试全通过

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-signaling-server
git commit -m "feat(signaling): add hub registry, session state machine and routing"
```

---

### Task 5: WebSocket 接入层与启动入口

**Files:**
- Create: `crates/reachly-signaling-server/src/ws.rs`
- Create: `crates/reachly-signaling-server/src/main.rs`
- Modify: `crates/reachly-signaling-server/src/lib.rs`
- Create: `crates/reachly-signaling-server/tests/ws_protocol.rs`

**Interfaces:**
- Consumes: Task 4 的 `Hub` / `Peer` / `HubError`
- Produces:
  - `reachly_signaling_server::ws::AppState { hub: Arc<Hub> }`（`Clone`，`AppState::new(Hub)`）
  - `reachly_signaling_server::{router, ws::AppState}`
  - HTTP 路由：`GET /ws`（WebSocket 升级）、`GET /health`（返回纯文本 `ok`）

- [ ] **Step 1: 写失败的测试**

创建 `crates/reachly-signaling-server/tests/ws_protocol.rs`：

```rust
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use reachly_protocol::messages::{Envelope, Heartbeat, RegisterRequest, envelope::Body};
use reachly_protocol::{decode, encode};
use reachly_signaling_server::hub::Hub;
use reachly_signaling_server::router;
use reachly_signaling_server::ws::AppState;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

async fn spawn_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let app = router(AppState::new(Hub::new()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("server runs");
    });
    format!("ws://{addr}/ws")
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn next_envelope(socket: &mut Socket) -> Envelope {
    let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("must not time out")
        .expect("stream still open")
        .expect("frame is ok");
    match message {
        Message::Binary(bytes) => decode(bytes.as_ref()).expect("decodable envelope"),
        other => panic!("expected binary frame, got {other:?}"),
    }
}

#[tokio::test]
async fn register_over_websocket_succeeds() {
    let url = spawn_server().await;
    let (mut socket, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("connect");

    let request = Envelope::new(
        Body::RegisterRequest(RegisterRequest {
            public_key: vec![9u8; 32],
            device_id: "123456789".to_string(),
        }),
        1,
    );
    socket
        .send(Message::Binary(encode(&request).expect("encode").into()))
        .await
        .expect("send");

    let reply = next_envelope(&mut socket).await;
    let Some(Body::RegisterResponse(response)) = reply.body else {
        panic!("expected RegisterResponse");
    };
    assert!(response.ok, "registration should succeed: {}", response.error);
}

#[tokio::test]
async fn connection_survives_a_heartbeat() {
    let url = spawn_server().await;
    let (mut socket, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("connect");

    let beat = Envelope::new(Body::Heartbeat(Heartbeat { seq: 1 }), 2);
    socket
        .send(Message::Binary(encode(&beat).expect("encode").into()))
        .await
        .expect("send heartbeat");

    let register = Envelope::new(
        Body::RegisterRequest(RegisterRequest {
            public_key: vec![1u8; 32],
            device_id: "987654321".to_string(),
        }),
        3,
    );
    socket
        .send(Message::Binary(encode(&register).expect("encode").into()))
        .await
        .expect("send register");

    let reply = next_envelope(&mut socket).await;
    assert!(matches!(reply.body, Some(Body::RegisterResponse(_))));
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p reachly-signaling-server --test ws_protocol`
Expected: 编译失败，`unresolved import reachly_signaling_server::router` / `ws::AppState` 不存在

- [ ] **Step 3: 写最小实现**

创建 `crates/reachly-signaling-server/src/ws.rs`：

```rust
use std::sync::Arc;

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use reachly_protocol::messages::{Envelope, RegisterResponse, envelope::Body};
use reachly_protocol::{decode, encode};
use tokio::sync::mpsc;

use crate::hub::{Hub, Peer};

#[derive(Clone)]
pub struct AppState {
    pub hub: Arc<Hub>,
}

impl AppState {
    pub fn new(hub: Hub) -> Self {
        Self { hub: Arc::new(hub) }
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/ws", get(ws_handler))
        .route("/health", get(|| async { "ok" }))
        .with_state(state)
}

async fn ws_handler(ws: WebSocketUpgrade, State(state): State<AppState>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(socket: WebSocket, state: AppState) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::channel::<Envelope>(64);

    let writer = tokio::spawn(async move {
        while let Some(envelope) = rx.recv().await {
            let Ok(bytes) = encode(&envelope) else { break };
            if sink.send(Message::Binary(bytes.into())).await.is_err() {
                break;
            }
        }
    });

    let mut peer: Option<Peer> = None;

    while let Some(Ok(message)) = stream.next().await {
        let Message::Binary(bytes) = message else {
            continue;
        };
        let Ok(envelope) = decode(bytes.as_ref()) else {
            continue;
        };
        if reachly_protocol::validate(&envelope).is_err() {
            continue;
        }

        match envelope.body.clone() {
            Some(Body::RegisterRequest(request)) => {
                let device_id = request.device_id.clone();
                let _ = state
                    .hub
                    .register_agent(device_id.clone(), tx.clone())
                    .await;
                peer = Some(Peer::Agent(device_id));
                let reply = Envelope::new(
                    Body::RegisterResponse(RegisterResponse {
                        ok: true,
                        error: String::new(),
                    }),
                    0,
                );
                let _ = tx.send(reply).await;
            }
            _ => {
                let current = match peer.clone() {
                    Some(existing) => existing,
                    None => {
                        let id = state.hub.next_controller_id();
                        state.hub.bind_controller(id, tx.clone()).await;
                        let assigned = Peer::Controller(id);
                        peer = Some(assigned.clone());
                        assigned
                    }
                };
                let _ = state.hub.handle(&current, envelope).await;
            }
        }
    }

    if let Some(Peer::Agent(device_id)) = peer {
        state.hub.unregister_agent(&device_id).await;
    }
    writer.abort();
}
```

创建 `crates/reachly-signaling-server/src/main.rs`：

```rust
use std::net::SocketAddr;

use reachly_signaling_server::hub::Hub;
use reachly_signaling_server::router;
use reachly_signaling_server::ws::AppState;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();

    let addr: SocketAddr = std::env::var("REACHLY_LISTEN")
        .unwrap_or_else(|_| "127.0.0.1:8080".to_string())
        .parse()?;

    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "signaling server listening");
    axum::serve(listener, router(AppState::new(Hub::new()))).await?;
    Ok(())
}
```

把 `crates/reachly-signaling-server/src/lib.rs` 替换为：

```rust
pub mod hub;
pub mod ws;

pub use ws::router;

#[cfg(test)]
mod hub_tests;
```

- [ ] **Step 4: 运行确认通过**

Run: `cargo test -p reachly-signaling-server`
Expected: PASS，hub 6 个 + ws_protocol 2 个全通过

- [ ] **Step 5: 手动确认服务能起**

Run: `cargo run -p reachly-signaling-server`，另开终端 `curl http://127.0.0.1:8080/health`
Expected: 返回 `ok`；服务日志出现 `signaling server listening`

- [ ] **Step 6: 提交**

```bash
git add crates/reachly-signaling-server
git commit -m "feat(signaling): add websocket transport, router and server entrypoint"
```

---

### Task 6: 信令客户端库

**Files:**
- Create: `crates/reachly-signaling/Cargo.toml`
- Create: `crates/reachly-signaling/src/lib.rs`
- Create: `crates/reachly-signaling/src/error.rs`
- Create: `crates/reachly-signaling/tests/client.rs`

**Interfaces:**
- Consumes: Task 5 的 `router` / `AppState`（测试内）、`reachly_protocol::{encode, decode, validate}`
- Produces:
  - `reachly_signaling::{SignalingClient, ClientError}`
  - `SignalingClient::connect(url: &str) -> Result<(SignalingClient, mpsc::Receiver<Envelope>), ClientError>`
  - `SignalingClient::send(&self, envelope: Envelope) -> Result<(), ClientError>`
  - `SignalingClient::register(&self, identity: &DeviceIdentity) -> Result<(), ClientError>`

- [ ] **Step 1: 写失败的测试**

创建 `crates/reachly-signaling/Cargo.toml`：

```toml
[package]
name = "reachly-signaling"
version.workspace = true
edition.workspace = true
license.workspace = true

[dependencies]
reachly-protocol = { path = "../reachly-protocol" }
tokio = { workspace = true }
tokio-tungstenite = { workspace = true }
futures-util = { workspace = true }
thiserror = { workspace = true }
tracing = { workspace = true }

[dev-dependencies]
reachly-signaling-server = { path = "../reachly-signaling-server" }
axum = { workspace = true }
```

创建 `crates/reachly-signaling/tests/client.rs`：

```rust
use std::time::Duration;

use reachly_protocol::identity::DeviceIdentity;
use reachly_protocol::messages::{Envelope, Heartbeat, envelope::Body};
use reachly_signaling::SignalingClient;
use reachly_signaling_server::hub::Hub;
use reachly_signaling_server::router;
use reachly_signaling_server::ws::AppState;
use tokio::net::TcpListener;

async fn spawn_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let app = router(AppState::new(Hub::new()));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("server runs");
    });
    format!("ws://{addr}/ws")
}

#[tokio::test]
async fn client_registers_and_receives_register_response() {
    let url = spawn_server().await;
    let (client, mut incoming) = SignalingClient::connect(&url).await.expect("connect");
    let identity = DeviceIdentity::from_seed([5u8; 32]);

    client.register(&identity).expect("register send");

    let reply = tokio::time::timeout(Duration::from_secs(5), incoming.recv())
        .await
        .expect("must not time out")
        .expect("channel still open");
    let Some(Body::RegisterResponse(response)) = reply.body else {
        panic!("expected RegisterResponse");
    };
    assert!(response.ok);
}

#[tokio::test]
async fn client_can_send_arbitrary_envelope() {
    let url = spawn_server().await;
    let (client, _incoming) = SignalingClient::connect(&url).await.expect("connect");
    client
        .send(Envelope::new(Body::Heartbeat(Heartbeat { seq: 1 }), 1))
        .expect("send heartbeat");
}

#[tokio::test]
async fn connect_to_closed_port_fails() {
    let result = SignalingClient::connect("ws://127.0.0.1:9/ws").await;
    assert!(result.is_err(), "connection to a closed port must fail");
}
```

- [ ] **Step 2: 运行确认失败**

Run: `cargo test -p reachly-signaling --test client`
Expected: 编译失败，`unresolved import reachly_signaling::SignalingClient`

- [ ] **Step 3: 写最小实现**

创建 `crates/reachly-signaling/src/error.rs`：

```rust
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("websocket error: {0}")]
    WebSocket(String),

    #[error("send queue is closed")]
    Closed,
}
```

创建 `crates/reachly-signaling/src/lib.rs`：

```rust
pub mod error;

use futures_util::{SinkExt, StreamExt};
use reachly_protocol::identity::DeviceIdentity;
use reachly_protocol::messages::{Envelope, RegisterRequest, envelope::Body};
use reachly_protocol::{decode, encode, validate};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

pub use error::ClientError;

pub struct SignalingClient {
    tx: mpsc::Sender<Envelope>,
}

impl SignalingClient {
    pub async fn connect(url: &str) -> Result<(Self, mpsc::Receiver<Envelope>), ClientError> {
        let (socket, _) = tokio_tungstenite::connect_async(url)
            .await
            .map_err(|e| ClientError::WebSocket(e.to_string()))?;
        let (mut sink, mut stream) = socket.split();

        let (out_tx, mut out_rx) = mpsc::channel::<Envelope>(64);
        let (in_tx, in_rx) = mpsc::channel::<Envelope>(64);

        tokio::spawn(async move {
            while let Some(envelope) = out_rx.recv().await {
                let Ok(bytes) = encode(&envelope) else {
                    continue;
                };
                if sink.send(Message::Binary(bytes.into())).await.is_err() {
                    break;
                }
            }
        });

        tokio::spawn(async move {
            while let Some(message) = stream.next().await {
                let Ok(Message::Binary(bytes)) = message else {
                    continue;
                };
                let Ok(envelope) = decode(bytes.as_ref()) else {
                    continue;
                };
                if validate(&envelope).is_err() {
                    continue;
                }
                if in_tx.send(envelope).await.is_err() {
                    break;
                }
            }
        });

        Ok((Self { tx: out_tx }, in_rx))
    }

    pub fn send(&self, envelope: Envelope) -> Result<(), ClientError> {
        self.tx.try_send(envelope).map_err(|_| ClientError::Closed)
    }

    pub fn register(&self, identity: &DeviceIdentity) -> Result<(), ClientError> {
        self.send(Envelope::new(
            Body::RegisterRequest(RegisterRequest {
                public_key: identity.public_key().to_vec(),
                device_id: identity.device_id().as_str().to_string(),
            }),
            0,
        ))
    }
}
```

- [ ] **Step 4: 运行确认通过**

Run: `cargo test -p reachly-signaling`
Expected: PASS，3 个客户端测试通过

- [ ] **Step 5: 提交**

```bash
git add crates/reachly-signaling
git commit -m "feat(signaling): add websocket client library"
```

---

### Task 7: 端到端链路与 M0 验收探针

**Files:**
- Create: `crates/reachly-signaling/tests/end_to_end.rs`
- Create: `crates/reachly-signaling/examples/probe.rs`

**Interfaces:**
- Consumes: Task 6 的 `SignalingClient`、Task 5 的 `router`/`AppState`、Task 3 的 `DeviceIdentity`/`auth_proof`/`verify_auth_proof`
- Produces: 无新增公共 API；产出可运行的 `probe` 示例

- [ ] **Step 1: 写失败的测试**

创建 `crates/reachly-signaling/tests/end_to_end.rs`：

```rust
use std::time::Duration;

use reachly_protocol::identity::{DeviceIdentity, auth_proof, verify_auth_proof};
use reachly_protocol::messages::{
    AuthResponse, AuthResult, ConnectRequest, Envelope, SdpType, SessionDescription, envelope::Body,
};
use reachly_signaling::SignalingClient;
use reachly_signaling_server::hub::Hub;
use reachly_signaling_server::router;
use reachly_signaling_server::ws::AppState;
use tokio::net::TcpListener;
use tokio::sync::mpsc::Receiver;

async fn spawn_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(listener, router(AppState::new(Hub::new())))
            .await
            .expect("server runs");
    });
    format!("ws://{addr}/ws")
}

async fn recv(rx: &mut Receiver<Envelope>, what: &str) -> Envelope {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
        .unwrap_or_else(|| panic!("channel closed while waiting for {what}"))
}

#[tokio::test]
async fn full_handshake_from_connect_to_sdp_relay() {
    let url = spawn_server().await;
    let password = b"pass1234";

    let agent_identity = DeviceIdentity::from_seed([11u8; 32]);
    let (agent, mut agent_in) = SignalingClient::connect(&url).await.expect("agent connect");
    agent.register(&agent_identity).expect("agent register");
    let _ = recv(&mut agent_in, "agent register response").await;

    let (controller, mut ctrl_in) = SignalingClient::connect(&url).await.expect("ctrl connect");
    controller
        .send(Envelope::new(
            Body::ConnectRequest(ConnectRequest {
                target_device_id: agent_identity.device_id().as_str().to_string(),
                nonce: b"nonce-x".to_vec(),
            }),
            1,
        ))
        .expect("send connect request");

    let challenge = recv(&mut agent_in, "auth challenge").await;
    let Some(Body::AuthChallenge(challenge)) = challenge.body else {
        panic!("expected AuthChallenge");
    };

    let connect_response = recv(&mut ctrl_in, "connect response").await;
    let Some(Body::ConnectResponse(response)) = connect_response.body else {
        panic!("expected ConnectResponse");
    };
    assert!(response.ok);
    assert_eq!(response.session_id, challenge.session_id);

    let proof = auth_proof(password, &challenge.session_id, &challenge.nonce).expect("proof");
    controller
        .send(Envelope::new(
            Body::AuthResponse(AuthResponse {
                session_id: challenge.session_id.clone(),
                proof: proof.to_vec(),
            }),
            2,
        ))
        .expect("send proof");

    let forwarded = recv(&mut agent_in, "forwarded proof").await;
    let Some(Body::AuthResponse(forwarded_proof)) = forwarded.body else {
        panic!("expected AuthResponse");
    };
    let ok = verify_auth_proof(
        password,
        &challenge.session_id,
        &challenge.nonce,
        &forwarded_proof.proof,
    );
    assert!(ok, "agent must verify the proof");

    agent
        .send(Envelope::new(
            Body::AuthResult(AuthResult {
                session_id: challenge.session_id.clone(),
                ok,
                error: String::new(),
            }),
            3,
        ))
        .expect("send auth result");

    let result = recv(&mut ctrl_in, "auth result").await;
    let Some(Body::AuthResult(result)) = result.body else {
        panic!("expected AuthResult");
    };
    assert!(result.ok, "controller must learn auth succeeded");

    controller
        .send(Envelope::new(
            Body::SessionDescription(SessionDescription {
                session_id: challenge.session_id.clone(),
                sdp_type: SdpType::Offer as i32,
                sdp: "v=0\r\n".to_string(),
            }),
            4,
        ))
        .expect("send offer");

    let offer = recv(&mut agent_in, "relayed offer").await;
    let Some(Body::SessionDescription(offer)) = offer.body else {
        panic!("expected SessionDescription");
    };
    assert_eq!(offer.sdp, "v=0\r\n");

    agent
        .send(Envelope::new(
            Body::SessionDescription(SessionDescription {
                session_id: challenge.session_id,
                sdp_type: SdpType::Answer as i32,
                sdp: "v=0\r\nanswer".to_string(),
            }),
            5,
        ))
        .expect("send answer");

    let answer = recv(&mut ctrl_in, "relayed answer").await;
    let Some(Body::SessionDescription(answer)) = answer.body else {
        panic!("expected SessionDescription");
    };
    assert_eq!(answer.sdp, "v=0\r\nanswer");
}

#[tokio::test]
async fn wrong_password_does_not_verify() {
    let url = spawn_server().await;
    let agent_identity = DeviceIdentity::from_seed([12u8; 32]);
    let (agent, mut agent_in) = SignalingClient::connect(&url).await.expect("agent connect");
    agent.register(&agent_identity).expect("register");
    let _ = recv(&mut agent_in, "register response").await;

    let (controller, mut ctrl_in) = SignalingClient::connect(&url).await.expect("ctrl connect");
    controller
        .send(Envelope::new(
            Body::ConnectRequest(ConnectRequest {
                target_device_id: agent_identity.device_id().as_str().to_string(),
                nonce: b"nonce-y".to_vec(),
            }),
            1,
        ))
        .expect("connect");

    let challenge = recv(&mut agent_in, "challenge").await;
    let Some(Body::AuthChallenge(challenge)) = challenge.body else {
        panic!("expected challenge");
    };
    let _ = recv(&mut ctrl_in, "connect response").await;

    let bad_proof = auth_proof(b"wrongpass", &challenge.session_id, &challenge.nonce).expect("proof");
    controller
        .send(Envelope::new(
            Body::AuthResponse(AuthResponse {
                session_id: challenge.session_id.clone(),
                proof: bad_proof.to_vec(),
            }),
            2,
        ))
        .expect("send bad proof");
    let _ = recv(&mut agent_in, "forwarded bad proof").await;

    let ok = verify_auth_proof(
        b"pass1234",
        &challenge.session_id,
        &challenge.nonce,
        &bad_proof,
    );
    assert!(!ok, "wrong password must not verify");
}
```

- [ ] **Step 2: 运行测试，记录它是通过还是暴露集成缺陷**

Run: `cargo test -p reachly-signaling --test end_to_end`

Expected: 两种结果都必须如实记录——
- **失败**：说明某个任务的实现与跨 crate 假设不符（最常见的两处：控制器首次发消息前没有被 `bind_controller` 绑定；`AuthResult` 的 `Peer::Agent` 身份判定过严）。修实现，不改测试。
- **直接通过**：说明前面几个任务的实现已经满足链路。这不代表可以跳过本任务，仍必须完成 Step 4 与 Step 5，并把 Step 5 的实际输出贴进提交说明。

- [ ] **Step 3: 写探针程序**

创建 `crates/reachly-signaling/examples/probe.rs`：

```rust
//! M0 人工验收探针。
//! 终端 A：cargo run -p reachly-signaling-server
//! 终端 B：cargo run -p reachly-signaling --example probe -- --role agent
//! 终端 C：cargo run -p reachly-signaling --example probe -- --role controller --target <B 打印的 ID>

use std::time::Duration;

use reachly_protocol::identity::DeviceIdentity;
use reachly_protocol::messages::{AuthResult, ConnectRequest, Envelope, envelope::Body};
use reachly_signaling::SignalingClient;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut role = String::new();
    let mut url = String::from("ws://127.0.0.1:8080/ws");
    let mut target = String::new();

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--role" => role = args.next().unwrap_or_default(),
            "--url" => url = args.next().unwrap_or_default(),
            "--target" => target = args.next().unwrap_or_default(),
            other => eprintln!("unknown argument: {other}"),
        }
    }

    let (client, mut incoming) = SignalingClient::connect(&url).await?;

    match role.as_str() {
        "agent" => {
            let identity = DeviceIdentity::generate()?;
            client.register(&identity)?;
            println!("agent online, device id = {}", identity.device_id());
            loop {
                let envelope = match tokio::time::timeout(Duration::from_secs(60), incoming.recv())
                    .await
                {
                    Ok(Some(envelope)) => envelope,
                    Ok(None) => break,
                    Err(_) => continue,
                };
                match envelope.body {
                    Some(Body::AuthChallenge(challenge)) => {
                        println!("auth challenge for session {}", challenge.session_id);
                        client.send(Envelope::new(
                            Body::AuthResult(AuthResult {
                                session_id: challenge.session_id,
                                ok: true,
                                error: String::new(),
                            }),
                            0,
                        ))?;
                    }
                    other => println!("agent received: {other:?}"),
                }
            }
        }
        "controller" => {
            let identity = DeviceIdentity::generate()?;
            client.register(&identity)?;
            client.send(Envelope::new(
                Body::ConnectRequest(ConnectRequest {
                    target_device_id: target.clone(),
                    nonce: b"probe-nonce".to_vec(),
                }),
                1,
            ))?;
            println!("connect request sent to {target}");
            while let Some(envelope) = incoming.recv().await {
                println!("controller received: {:?}", envelope.body);
            }
        }
        _ => eprintln!("usage: --role agent|controller [--url ws://...] [--target ID]"),
    }

    Ok(())
}
```

- [ ] **Step 4: 运行端到端测试**

Run: `cargo test -p reachly-signaling`
Expected: PASS，client 3 个 + end_to_end 2 个全通过

- [ ] **Step 5: M0 人工验收（两个终端）**

终端 A：`cargo run -p reachly-signaling-server`
终端 B：`cargo run -p reachly-signaling --example probe -- --role agent` → 记下 9 位 device id
终端 C：`cargo run -p reachly-signaling --example probe -- --role controller --target <ID>`

Expected：C 打印 `connect request sent` 并收到 `ConnectResponse { ok: true, session_id: "sess-1" }`；B 打印 `auth challenge for session sess-1`。这就是 spec §8 的 M0 验收标准「两台机器能在信令服务上互相发现」。

- [ ] **Step 6: 提交**

```bash
git add crates/reachly-signaling
git commit -m "test(signaling): add end-to-end handshake test and M0 probe"
```

---

## 自检记录

**Spec 覆盖**

| Spec 条款 | 对应任务 |
|---|---|
| §4.1 连接流程（注册 → 连接 → 挑战 → 打通） | Task 4 / 5 / 7 |
| §4.2 身份（Ed25519 指纹、9 位 ID） | Task 3 |
| §4.2 受控端校验密码、信令不碰明文 | Task 3（HMAC proof）/ Task 4（只转发）/ Task 7（断言） |
| §4.2 防重放（nonce 绑定） | Task 3（proof 绑定 session_id + nonce）/ Task 7 |
| §4.3 信令消息定义 | Task 1 |
| §6 版本不匹配拒绝连接 | Task 2（`validate`）/ Task 5（ws 层丢弃非法版本） |
| §8 M0 验收「两台机器互相发现」 | Task 7 Step 5 |

**刻意不覆盖**（属于后续里程碑，本计划范围外）：TURN 凭据下发（`TurnCredentials` 消息已定义）、心跳超时断连、重连指数退避、媒体流与 WebRTC。

**类型一致性核对**

- `Envelope::new(body, message_id)` 在全部 7 个任务中签名一致。
- `Hub::handle(&self, peer: &Peer, envelope: Envelope) -> Result<(), HubError>` 在 Task 4 定义、Task 5 调用、Task 4 测试断言，签名一致。
- `next_controller_id(&self) -> u64` 为同步方法（内部仅原子自增），Task 5 的 `handle_socket` 中不 `.await` 调用，与定义一致。
- `SignalingClient::connect` 返回 `(Self, Receiver<Envelope>)`，Task 6/7 解构方式一致。
- 会话 ID 前缀固定 `sess-`，Task 4 生成、Task 7 断言一致。

**占位符扫描**：无 TBD / TODO / 「类似 Task N」/ 「适当处理错误」；每个代码步骤均给出可直接粘贴的实现，每个测试步骤均给出具体断言。

---

## 执行偏差记录（lead 记录）

计划在执行中被修正的地方，均已在对应提交中落地。汇总于此，避免后续读者按旧文本施工。

### Task 2-4

| 任务 | 偏差 | 原因与裁决 |
|---|---|---|
| Task 2 | protocol_codec 测试中一条 assert 被 rustfmt 展开为多行 | 计划给的代码超 rustfmt 宽度；格式规范化优先于逐字照抄 |
| Task 3 | spec 4.2 补充「M0 阶段设备身份仅驻留内存」 | spec 原要求持久化，但 M0 无任务承担；持久化归 P1 |
| Task 4 | hub_tests 的导入路径改为 crate::hub | 该文件是 crate 内内联测试模块，用自身 crate 名导入会 E0433，计划原文有误 |
| Task 4 | Hub::handle 补 AuthChallenge 与「AuthResponse 来自 Agent」两个分支 | 计划遗漏导致匹配非穷尽（E0004），补为返回 Unexpected |
| Task 4 | 新增会话参与方校验 require_participant | 审查发现跨会话 SDP/ICE 注入与越权 Abort；会话 ID 可预测，属真实攻击面 |
| Task 4 | message_id 合成消息一律传 0 | M0 客户端按消息类型流式处理，不靠 message_id 配对 |
| 全局 | 提交类型新增 style / revert | 原 AGENTS.md 第 6 节枚举遗漏标准类型 |

### Task 5-7

| 任务 | 偏差 | 原因与裁决 |
|---|---|---|
| Task 5 | 断线清理改为连接代际：AgentRegistration{conn,tx}、Session.agent_conn、unregister_agent(id, conn)、next_conn_id | 按 device_id 清理会让旧连接晚断时误删新连接 |
| Task 5 | RegisterRequest 增加公钥与设备 ID 的绑定校验；角色固定不可切换；心跳在 ws 层消费 | 原设计允许任意连接自称任意 ID；角色可切换会留下孤儿会话 |
| Task 5 | ConnectRequest 失败回 ConnectResponse{ok:false}；消息与帧上限 64 KiB | 原实现静默吞掉 HubError，控端表现为卡死 |
| Task 6 | SignalingClient 持有 writer/reader 句柄并在 Drop 中 abort；客户端 64 KiB 上限 | 原实现 drop 后读任务永久阻塞，连接与服务端注册泄漏 |
| Task 6 | drop 语义写入文档：不保证发 Close 帧，已入队未写出的消息会丢弃 | 修复引入的既有取舍，必须让调用方知道 |
| Task 7 | 探针的 controller 不注册；探针改为真实校验密码 | 角色固定后控端注册会导致 ConnectRequest 被拒；无脑回 ok:true 无法验证鉴权 |
| Task 7 | 探针改用 CSPRNG 生成的 8 位一次性口令；验收证据入库 docs/m0-acceptance.md | 原口径为静态默认口令，且证据只在 gitignore 的工作区与临时目录里 |

### 接口以代码与 spec 为准

本计划 Task 4 及之后代码块描述的是初版接口，实际签名为：

- Hub::next_conn_id(&self) -> u64
- Hub::register_agent(&self, device_id: String, conn: u64, tx: EnvelopeSender)
- Hub::unregister_agent(&self, device_id: &str, conn: u64)
- Hub::purge_agent_sessions(&self, conn: u64)
- Hub::purge_controller_sessions(&self, conn: u64)

已知并延后处理（非本计划范围）：协议测试缺少固定向量与 wire-format 锁定、会话与连接无上限、nonce 无长度上限、明文 ws 未落 TLS（M5 前必须）、依赖未关闭默认 feature。