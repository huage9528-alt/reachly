# M0 验收记录（信令服务端 ↔ 受控端 ↔ 控端）

- 验收日期：2026-12-04（14:21 +08:00）
- 被测代码版本：`feat/m0-skeleton` 上本次修复提交 `fix(probe): generate random one-time password`（探针改用随机一次性口令）
- 分支：`feat/m0-skeleton`
- 验收标准：spec §8 —— 「M0 骨架：workspace 可编译；两台机器能在信令服务上互相发现」

## 环境

| 项 | 值 |
| --- | --- |
| OS | Microsoft Windows 11 家庭版 中文版 |
| OS 版本 | 10.0.26200，build 26200 |
| 架构 | AMD64 |
| rustc | 1.100.1 (20ddd0171 2026-11-25) |
| host triple | `x86_64-pc-windows-gnu` |
| LLVM | 23.1.5 |
| cargo | 1.100.1 (3acc79c0c 2026-11-05) |
| 监听地址 | `127.0.0.1:18080`（端口由 `REACHLY_LISTEN` 指定，避免与默认 8080 冲突） |

## 命令原文

构建（`cargo` 不在默认 PATH 时需要先补 PATH）：

```powershell
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
cargo build -p reachly-signaling-server -p reachly-signaling --example probe
```

三个进程（下面直接运行构建产物，与 `cargo run -p reachly-signaling-server`、
`cargo run -p reachly-signaling --example probe -- ...` 等价，只是少了 cargo 的编译锁与启动开销）：

```powershell
# 终端 A：服务端
$env:REACHLY_LISTEN = '127.0.0.1:18080'
target\debug\reachly-signaling-server.exe

# 终端 B：受控端（agent）；启动后随机生成并打印 8 位一次性口令
target\debug\examples\probe.exe --role agent --url ws://127.0.0.1:18080/ws

# 终端 C：控端（controller），正确密码（使用 B 启动时打印的随机口令，不注册）
target\debug\examples\probe.exe --role controller --url ws://127.0.0.1:18080/ws --target <B 打印的 9 位 ID> --password <B 打印的 8 位一次性口令>

# 终端 C：控端，错误密码
target\debug\examples\probe.exe --role controller --url ws://127.0.0.1:18080/ws --target <B 打印的 9 位 ID> --password wrong-password
```

受控端也可用 `--password` 覆盖随机口令（用于自动化）；控端始终用 `--password` 输入受控端打印的口令。

三个进程都在同一台机器上，通过 `127.0.0.1:18080` 上的真实 WebSocket 连接交互；验收结束后常驻进程已停止。

## 四步真实输出

### 第 1 步：启动服务端

```
2026-12-04T06:21:07.073223Z  INFO reachly_signaling_server: signaling server listening addr=127.0.0.1:18080
```

### 第 2 步：启动受控端，记录它打印的 9 位设备 ID 与一次性口令

```
agent online, device id = 706258079
agent one-time password = 63270773
agent waiting for a controller (Ctrl-C to stop)
```

设备 ID：`706258079`。该 ID 由 Ed25519 公钥派生，进程内稳定；受控端每次重启都会重新生成密钥对，因此 ID 随之变化（spec §4.2 的 M0 已知限制）。

一次性口令：`63270773`。它由受控端启动时用 `getrandom` 随机生成，是本次运行的临时值；每次启动都会重新生成，不可复用。控端的 `--password` 输入的就是这个口令。

### 第 3 步：正确密码的控端

```
connect request sent to 706258079
ConnectResponse { ok: true, session_id: "sess-1" }
auth response sent for session sess-1
AuthResult { ok: true, session_id: "sess-1" }
sdp offer sent, waiting up to 5s for the relayed answer
relayed SDP answer: session = sess-1, type = 2, sdp = "v=0\r\nprobe-answer"
RESULT: registration, connect, auth and SDP relay all succeeded end to end
```

服务端分配会话 `sess-1`：`ConnectResponse{ok:true}` 表示两台设备已互相发现并建立会话；受控端用真实密码校验控端提交的 HMAC 证明，`AuthResult{ok:true}` 表示鉴权通过；随后同一会话的 SDP offer（type=1）下行、answer（type=2）上行均被转发。

### 第 4 步：错误密码的控端

```
connect request sent to 706258079
ConnectResponse { ok: true, session_id: "sess-2" }
auth response sent for session sess-2
AuthResult { ok: false, session_id: "sess-2", error: "password does not match" }
RESULT: the agent rejected the password, session stays unauthorized
```

服务端不接触密码，`ConnectResponse` 仍为 `ok:true`（会话正常建立）；受控端校验控端用错误密码算出的证明失败，回 `AuthResult{ok:false}`，会话 `sess-2` 保持未授权。这条结果直接验证了「鉴权确实能拦住错误密码」。

### 受控端完整日志（同一个 agent 进程连续处理两次连接）

```
agent online, device id = 706258079
agent one-time password = 63270773
agent waiting for a controller (Ctrl-C to stop)
auth challenge: session = sess-1, nonce = 32 bytes
auth proof for session sess-1: verified, password ok
auth result sent: ok = true
sdp from controller: session = sess-1, type = 1, 16 bytes
sdp answer sent
auth challenge: session = sess-2, nonce = 32 bytes
auth proof for session sess-2: REJECTED, password mismatch
auth result sent: ok = false
```

服务端与受控端的 stderr 均为 0 字节（无 panic、无未处理错误）。

## 结论

按 spec §8 的 M0 验收标准「两台机器能在信令服务上互相发现」，本次在**本机两个真实进程**（受控端 + 控端）之间验证通过：受控端注册并拿到 9 位设备 ID，控端通过信令服务发现该设备、建立会话 `sess-1`，完成挑战-应答鉴权，并在鉴权通过后双向转发 SDP；错误密码得到 `AuthResult{ok:false}` 被拒绝。

**多机（跨真实局域网的两台机器）验收留待用户在自有环境执行**：本机验收证明代码链路成立，但不能代替用户在自己网络里的实际部署验证。

## 本次验收未覆盖的内容

1. **跨 NAT / 公网穿透**：M0 不涉及 WebRTC、ICE、TURN，本次全部流量走 `127.0.0.1`，没有验证 NAT 打洞、中继与端口映射。
2. **媒体传输**：视频、音频、输入事件均未接入；本次只验证信令（注册、连接、鉴权、SDP 转发）。spec 中 M0 不包含媒体通路。
3. **多机时钟差异**：单机不存在两端时钟偏移问题，延迟测量、时钟同步等跨机差异未验证。
4. 另外未覆盖：用户授权/锁屏等 Windows 会话行为、设备 ID 持久化（M0 身份仅驻留内存）、多控端并发与重连退避。
