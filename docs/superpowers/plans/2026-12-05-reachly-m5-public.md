# Reachly M5 — 公网可用 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax.

**Goal:** 达到 spec §8 的 M5 验收“公网 + coturn 中继 + 鉴权 + 弱网调优，可日用”：两台机器跨公网能连上（打洞优先、失败自动走中继），中继时自动降档并在界面上说明，鉴权防篡改，断线可恢复。

**Architecture:** 信令服务保持 axum + WebSocket，部署在 Caddy 后面拿 TLS；新增 TURN 短期凭据签发（coturn `use-auth-secret`）并用已存在的 `TurnCredentials` 消息下推；两端补齐**trickle ICE**（Hub 已转发 `IceCandidate`，session 侧目前丢弃）；传输层支持带用户名/密码的 ICE server；中继模式由 selected candidate pair 判定并降档；鉴权加固用 SDP 内嵌 Ed25519 签名绑定 DTLS 指纹，控制器用设备公钥验签并校验公钥→设备 ID；信令断线指数退避重连、媒体不受影响，网络切换触发 ICE restart。

**Tech Stack:** 现有栈 + coturn（VPS 部署，不自研）、Caddy（TLS 终止）、`ed25519-dalek`（已有）、`base64`（新增，或手写 base64 小函数——优先手写避免新依赖）、`hmac`/`sha1`?（coturn REST 凭据需要 HMAC-SHA1;`sha1` 需新依赖，或改用 coturn 的 `static-auth-secret` 的 TURN REST API：base64(HMAC-SHA1(secret, username))，必须 SHA-1，需批准 `sha1` crate）。

**Spec:** `docs/superpowers/specs/2026-12-04-reachly-remote-desktop-design.md` §3.5（transport/ICE）、§4.1–4.3（连接、鉴权、消息）、§5（中继降档）、§6（错误处理/重连）、§7（性能）、§8（M5）

## 需要你提供的部署信息（开工前）

1. VPS 地址 + 是否已有域名（TLS 用）；2. coturn 的 `static-auth-secret`（或让我生成部署脚本由你填入）；3. 是否允许我给出 Caddy/coturn 的 systemd 配置与防火墙规则（UDP 3478、TCP 443、UDP 49152–65535 中继端口段）。

## Global Constraints

- 三条命令全绿；构建前置 `$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"`。
- **协议版本保持 1**：M5 不新增/修改任何 protobuf 消息字段——TURN 凭据复用已有 `TurnCredentials`，但由服务端在会话建立后主动下发；URL 与开关走 CLI/env；签名与公钥作为 SDP 属性 `a=x-reachly-*` 传输。spec §4.3 需记录该决定与理由。若实现中发现必须改 protobuf，则同提交升 `protocol_version = 2` 并写迁移说明。
- 禁止未声明的外发流量：只用自建 coturn（STUN+TURN）与自建信令；不引入 Google/公共 STUN。
- TURN 凭据短期有效（≤1 小时），由信令服务用共享 secret 现算；secret 只存在服务端环境变量，不得进日志、不得下发到客户端。
- 中继模式必须锁定降档（≤4 Mbps / ≤30 fps；1080p→720p 仍延后，spec §5 注明）并在控端窗口标题显示“中继模式·画质已降低”。
- 媒体流仍不得过信令；TURN 只做转发。
- `unsafe` 仅 `*-win` 与已豁免的 controller；热路径无逐帧日志；新增依赖必须写理由。

## Review Focus

1. **TURN 凭据泄漏/复用**：日志、命令行、错误消息里不得出现 secret 或明文凭据；过期凭据要被 coturn 拒绝且客户端能重新申请（Task 2/3 测试）。
2. **中继判定错误**：把直连误判为中继会无缘无故降画质；中继未识别则流量费失控（Task 5 用 stats 的 candidate-pair 类型测试）。
3. **签名校验可绕过**：控制器必须校验签名覆盖 `session_id + 双方 DTLS 指纹` 且公钥派生的设备 ID 等于用户输入的目标 ID；缺失签名时按失败处理而不是跳过（Task 6 测试）。
4. **断线重连风暴**：信令断开必须指数退避 + 上限，媒体不受影响；ICE restart 不能与重连互相触发死循环（Task 7 假时钟测试）。
5. **NAT 失败路径**：coturn 不可达/凭据被拒时，会话必须给出可区分的错误并退回直连尝试，而不是静默卡死（Task 3/8 测试）。

---

## File Structure

```
crates/
├─ reachly-signaling-server/          # 改：TURN 凭据签发（config.rs 新增）
├─ reachly-signaling/                 # 改：重连（指数退避）与凭据接收
├─ reachly-session/                   # 改：trickle ICE、凭据透传、签名校验、重连编排
├─ reachly-transport/                 # 改：带凭据的 ICE server、候选收发、candidate-pair 统计、ICE restart
├─ reachly-protocol/                  # 不改 wire；新增 SDP 属性解析（纯逻辑）
├─ reachly-agent/ reachly-controller/ # 改：CLI（--turn/--stun）、中继降档、标题提示、重连 UX
└─ docs/m5-acceptance.md              # 验收记录
deploy/
├─ coturn.conf                        # 模板（secret 由环境变量注入）
├─ Caddyfile                          # TLS 反代信令 WebSocket
└─ README.md                          # 部署与自检步骤
```

---

### Task 1: SDP 签名与公钥属性（纯协议逻辑）

**Files:**
- Create: `crates/reachly-protocol/src/sdp_ext.rs`
- Create: `crates/reachly-protocol/tests/sdp_ext.rs`

**Interfaces:**
- Produces:
  - `pub const ATTR_SIG: &str = "x-reachly-sig";`、`ATTR_PUBKEY = "x-reachly-pubkey"`、`ATTR_FINGERPRINT = "a=fingerprint:"`
  - `pub fn fingerprint_of_sdp(sdp: &str) -> Option<String>`（取第一条 `a=fingerprint:sha-256 ...` 的 value，规整成大写无冒号形式或保留原样并文档化）
  - `pub fn sign_payload(session_id: &str, fingerprint: &str) -> Vec<u8>`（`session_id || 0x00 || fingerprint`）
  - `pub fn append_attributes(sdp: &str, sig: &[u8], pubkey: &[u8]) -> String`（base64，无 padding 处理需文档化）
  - `pub fn parse_attributes(sdp: &str) -> Option<(Vec<u8>, Vec<u8>)>`
  - `pub fn verify_signature(pubkey: &[u8], session_id: &str, fingerprint: &str, sig: &[u8]) -> bool`
- 纯逻辑，全部单测：指纹提取（多行、缺失、大小写）、属性追加/解析往返、签名验证（正确/错指纹/错 session/换公钥）、base64 边界。

- [ ] Step 1 失败测试 → Step 2 实现 → Step 3 通过 → Step 4 提交 `feat(protocol): add signed SDP attribute helpers`

---

### Task 2: 信令服务签发 TURN 凭据

**Files:**
- Modify: `crates/reachly-signaling-server/src/{config,main,hub}.rs`（新增 `config.rs`：`REACHLY_TURN_SECRET`、`REACHLY_TURN_URLS`、`REACHLY_TURN_TTL_SECS`）
- Create: `crates/reachly-signaling-server/tests/turn_credentials.rs`

**Interfaces:**
- Produces: `TurnConfig { secret, urls: Vec<String>, ttl: Duration }`；`Hub::with_turn(config)`；会话建立（AuthResult ok）后向 controller 与 agent 各下发一条 `TurnCredentials { username, password, ttl_seconds }`（username = `"{expiry_unix}:{session_id}"`，password = base64(HMAC-SHA1(secret, username))）。
- 测试：无 secret 时不签发；有 secret 时两侧各收到一条、username 含过期时间、ttl 合理、凭据不出现在服务端日志（用 tracing 捕获断言）；HMAC 结果符合 coturn REST 规格（固定向量）。

- [ ] Step 1 失败测试 → Step 2 实现 → Step 3 通过 → Step 4 提交 `feat(signaling): issue short-lived turn credentials`

---

### Task 3: transport 支持带凭据的 ICE server 与 trickle 候选

**Files:**
- Modify: `crates/reachly-transport/src/{config,peer,lib}.rs`
- Create: `crates/reachly-transport/tests/ice_trickle.rs`

**Interfaces:**
- `PeerConfig { udp_addrs, ice_servers: Vec<IceServerConfig>, .. }`，`IceServerConfig { urls: Vec<String>, username: Option<String>, credential: Option<String> }`；映射到 `RTCIceServer`。
- `WebrtcTransport::local_candidates()` 已通过事件发出；新增 `add_remote_candidate(&str, Option<&str>, Option<u16>) -> Result<(), TransportError>`（M2 已有 `Transport` trait 方法，确认实现可用并修正文档）。
- `WebrtcTransport::ice_restart() -> Result<String, TransportError>`（返回新的 offer SDP）。
- 测试：本机用 coturn 或 loopback 直连验证候选能收发；`ice_restart` 返回含新 ufrag 的 SDP（纯文本断言）；带凭据的 ICE server 配置能构造成功。

- [ ] Step 1 失败测试 → Step 2 实现 → Step 3 通过 → Step 4 提交 `feat(transport): support turn servers trickle candidates and ice restart`

---

### Task 4: session 打通 trickle ICE 与 TURN 凭据

**Files:**
- Modify: `crates/reachly-session/src/{agent,controller,lib,media}.rs`
- Modify: `crates/reachly-session/tests/facade_loopback.rs`

**Interfaces:**
- 双端在 offer/answer 交换后持续把 `TransportEvent::LocalCandidate` 转成 `IceCandidate` 消息发出，收到对端候选就 `add_remote_candidate`；`TurnCredentials` 收到后更新 transport 的 ICE server 配置（若 too late，则在下一会话生效并记录，文档化）。
- `SessionConfig` 增加 `turn_urls`、`stun_urls`、`ice_policy`（全直连/允许中继）。
- 测试：fake 传输记录候选收发顺序；凭据消息被正确解析并传入媒体层；缺失凭据时仍尝试直连。

- [ ] Step 1 失败测试 → Step 2 实现 → Step 3 通过 → Step 4 提交 `feat(session): relay ice candidates and turn credentials`

---

### Task 5: 中继模式检测与降档

**Files:**
- Modify: `crates/reachly-transport/src/stats.rs`（解析 candidate-pair：selected、local/remote candidate type、当前 RTT）
- Modify: `crates/reachly-agent/src/{pipeline,main}.rs`、`crates/reachly-controller/src/{main,pipeline}.rs`
- Create: `crates/reachly-transport/tests/stats_pair.rs`

**Interfaces:**
- `TransportStats` 增加 `relay: Option<bool>`（selected pair 的 local 或 remote 类型为 relay）；`WebrtcTransport::stats()` 填充。
- agent 检测 `relay == Some(true)` → 锁 `fps ≤ 30`、`bitrate ≤ 4_000_000`（与自适应取 min），并每 5s 复查一次；控端标题追加“中继模式·画质已降低”，1 Hz 行显示 `relay=true`。
- 测试：纯函数 `relay_cap(base_fps, base_bitrate, relay) -> (fps, bitrate)` 真值表；stats 解析用固定 JSON/报告结构（若 rtc 报告不可构造，则把解析抽成接受小型结构体的纯函数）。

- [ ] Step 1 失败测试 → Step 2 实现 → Step 3 通过 → Step 4 提交 `feat: detect relay mode and cap quality`

---

### Task 6: DTLS 指纹签名校验（防信令篡改）

**Files:**
- Modify: `crates/reachly-session/src/{agent,controller}`、`crates/reachly-protocol/src/sdp_ext.rs` 使用方
- Modify: `crates/reachly-protocol/src/messages.rs`：**不改字段**；公钥通过 SDP 属性传给控制器（agent 在 offer 里同时放 `a=x-reachly-pubkey`）
- Create: `crates/reachly-session/tests/fingerprint_auth.rs`

**Interfaces:**
- agent 创建 offer 后：取 SDP 指纹，签名 `session_id || 0x00 || fingerprint`，把 sig + 自己的 Ed25519 公钥追加到 SDP。
- controller 收到 offer：解析属性 → 验签 → 校验 `derive_device_id(pubkey) == 用户输入的目标 ID`；任一失败 → `SessionError::FingerprintRejected`，**不**发 AuthResponse。
- 控制器在 DTLS 建立后取对端证书指纹（webrtc 提供 remote certificate fingerprint）与 SDP 指纹比对，不一致 → 断开。
- 测试：正确签名通过；篡改 SDP 指纹失败；用另一把公钥签名失败；公钥与目标 ID 不匹配失败；缺属性失败（不降级放行）。

- [ ] Step 1 失败测试 → Step 2 实现 → Step 3 通过 → Step 4 提交 `feat(session): verify signed dtls fingerprints`

---

### Task 7: 信令重连、ICE restart 与失败分类

**Files:**
- Modify: `crates/reachly-signaling/src/lib.rs`（重连封装：指数退避 1s→2s→…→30s，jitter，最多 N 次）
- Modify: `crates/reachly-session/src/{controller,agent}.rs`（重连后重新注册/恢复会话；媒体状态不受影响）
- Modify: `crates/reachly-transport/src/peer.rs`（ICE restart 触发与状态机）
- Create: `tests/reconnect.rs`（fake clock）

**Interfaces:**
- `SignalingClient::connect_with_retry(url, policy)`；重连成功回调；失败分类（DNS/拒绝/超时）。
- 媒体 `Disconnected` 持续 ≥5s → 发起 `ice_restart`（每 30s 最多一次），把新 offer 经信令发对端；对端接受后重试。
- 测试：假时钟验证退避序列与上限；`restart` 节流；重连失败 N 次后给出明确错误。

- [ ] Step 1 失败测试 → Step 2 实现 → Step 3 通过 → Step 4 提交 `feat: reconnect signaling and restart ice on network change`

---

### Task 8: 部署物与自检脚本

**Files:**
- Create: `deploy/{coturn.conf,Caddyfile,README.md}`
- Create: `deploy/check.ps1`（本机探测：信令 wss 可达、STUN binding 成功、TURN 凭据签发成功）

- [ ] Step 1 写配置模板（secret 用 env，中继端口段与防火墙说明，Caddy 反代 `/ws`）
- [ ] Step 2 写自检脚本（UPnP 不需要；输出每步结果）
- [ ] Step 3 README：VPS 步骤、coturn 自检（`turnutils_uclient`）、常见失败排查
- [ ] Step 4 提交 `docs(deploy): add coturn and tls deployment templates`

---

### Task 9: 公网验收与文档

**Files:**
- Create: `docs/m5-acceptance.md`
- Modify: spec §4.1（trickle ICE 与 TURN 凭据时序）、§4.3（SDP 属性、TURN 凭据下发）、§5（中继降档实数）、§6（重连/ICE restart）、§8（M5）
- Modify: `AGENTS.md` §2（deploy 目录、TURN 配置）

- [ ] Step 1 **本机回环 + 本机 coturn**：起 coturn（本机）、两进程强制 `--ice-policy relay`，验证走中继、画面可用、降档生效、标题提示正确、`relay=true`
- [ ] Step 2 **两机公网**（需要你执行）：家庭 ↔ 公司/热点，记录打洞成功/失败、连接时间、p95 延迟、码率、中继流量；给出命令与判读标准
- [ ] Step 3 断线演练：拔网 30s / 切 WiFi→热点，验证信令退避重连、ICE restart、画面恢复；记录失败路径提示
- [ ] Step 4 写验收文档（命令、原始输出、未覆盖：8 小时长稳、多机 NAT 类型、TLS 证书轮换、IPv6）
- [ ] Step 5 三条命令 + 提交 `feat(m5): public deployment relay mode and hardened auth`

---

## Self-Review Notes

- 覆盖 spec §8 M5：公网连通（T1–T4、T8）、coturn 中继（T2、T3、T5）、鉴权加固（T1、T6）、弱网调优与恢复（T7，叠加 M4 的自适应）、验收（T9）。
- 明确不做：TLS 由 Caddy 终止（不自研）、不自研 relay、IPv6、UDP 端口预测、SCTP 多路复用优化、8 小时长稳（M5 后单独跑）。
- 风险：coturn 的 REST 凭据必须 HMAC-SHA1，若不允许新增 `sha1` 依赖，则退到 coturn 静态用户 + 服务端凭据轮换（需重新裁定并在 spec 记录）；两台不同 NAT 类型的打洞成功率只能靠真实两机验收，本机只能验证中继路径。
