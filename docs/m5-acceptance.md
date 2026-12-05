# M5 acceptance — public signaling, coturn relay, handshake hardening

Date: 2026-12-05 (Asia/Shanghai). Branch `main`.

This record contains the commands actually run and the raw excerpts they produced. §1 was
rewritten after the first version blamed an on-path middlebox for the failed `wss://` runs: the
standalone probe never sent a `ClientHello`, because rustls could not select a `CryptoProvider`
and **panicked**. During the re-run a second, server-side bug surfaced: Caddy's directive order
sent `/ws` to the static 404 responder instead of the reverse proxy. Both are fixed and recorded
below. §2 keeps the relay/direct numbers from the deployed server; they were collected through an
SSH port-forward while the client TLS path was broken and remain valid for the **media** path.

## Environment

| Item | Value |
|---|---|
| Client machine | Windows 11, 1920×1080 primary display, Wi-Fi (`192.168.10.7` → public `39.189.3.42`) |
| Client build | `cargo build --release -p reachly-agent -p reachly-controller -p reachly-signaling-server`, `x86_64-pc-windows-gnu` |
| Signaling (deployed) | `wss://ws.wehuag.top/ws` → Caddy → `127.0.0.1:18080`, systemd `reachly-signaling` |
| Server | `101.37.215.153` (Alibaba Cloud), Caddy `v2.11.9` (Let's Encrypt certificate), coturn `reachly-coturn-1` |
| TURN | `turn:101.37.215.153:3479?transport=udp`, credentials issued by the signaling server |
| Password / target | `12345678`, device IDs printed by the agent in each run |

Evidence files kept outside the repository under `.superpowers/m5/` (`relay-*.out`,
`direct-*.out`, `tls*.out`); this document quotes their relevant lines.

## 1. `wss://` — rustls provider panic plus a Caddy routing bug, both fixed

### 1.1 Root cause: rustls could not select a `CryptoProvider`

The standalone client died **before any TLS or WebSocket traffic**. Exact reproduction:

```powershell
cargo run -p reachly-signaling --example probe -- --role agent --url wss://ws.wehuag.top/ws
```

```
thread 'main' panicked at rustls-0.23.48/src/crypto/mod.rs:251:
Could not automatically determine the process-level CryptoProvider from Rustls crate features.
Call CryptoProvider::install_default() before this point to select a provider manually, or make
sure exactly one of the 'aws-lc-rs' and 'ring' features is enabled.
```

`tokio-tungstenite` 0.27 declares `rustls` with `default-features = false` and only `std`; its
`None` connector path calls `ClientConfig::builder()`, which needs a process-level provider.
`reachly-signaling` alone has neither `ring` nor `aws-lc-rs`, so the probe aborted before opening
a socket. The two bins did not panic only because `rtc`'s `crypto-ring` happened to unify rustls's
`ring` feature into the workspace build — an accidental dependency on another crate's feature
choice, not a working configuration. The earlier `IO error 10054` agent logs were therefore a
different failure mode, and the SSH-tunnel relay runs used `ws://` and bypassed TLS entirely.

What was fixed:

- `crates/reachly-signaling/Cargo.toml` now declares
  `rustls = { version = "0.23", default-features = false, features = ["ring", "std", "tls12"] }`
  directly (dependency-reason comment in the manifest), so the provider no longer depends on
  `rtc`/`webrtc` feature unification. `rustls-tls-native-roots` stays enabled for the trust
  store; the client also loads it explicitly with `rustls-native-certs` + `RootCertStore`.
- New `crates/reachly-signaling/src/tls.rs` installs
  `rustls::crypto::ring::default_provider()` once (`Once`, "already installed" ignored) **and**
  builds the `ClientConfig` with `ClientConfig::builder_with_provider(...)`, so no global
  auto-detection is needed even if another provider was installed first.
- `SignalingClient::connect` calls
  `connect_async_tls_with_config(url, Some(ws_config), false, Some(Connector::Rustls(Arc<ClientConfig>)))`
  for `wss://` (`Connector::Plain` for `ws://`). A TLS configuration failure returns
  `ClientError::TlsConfig` instead of panicking; `ws://` and the reconnect dialer keep working.
- Regression tests: `tls::tests::connector_can_be_built_twice` (idempotent install, two builds)
  and `tls::tests::tls_websocket_handshake_trusts_a_custom_root` (local `tokio-rustls` server,
  self-signed certificate in a custom `RootCertStore`, full `connect_async_tls_with_config`
  handshake). Two more unit tests pin the typed error for missing/unparsable native roots.

### 1.2 Second root cause: `/ws` never reached the reverse proxy

With the client fixed, the public URL answered **404** instead of upgrading:

```
Error: WebSocket("HTTP error: 404 Not Found")
```

The deployed Caddyfile put the static responder before the reverse proxy:

```caddyfile
@ws path /ws
reverse_proxy @ws 127.0.0.1:18080
respond "reachly signaling is websocket-only" 404
```

Caddy's directive order runs `respond` before `reverse_proxy` regardless of the order in the
file, so every request — including `/ws` — got the static 404 and never reached
`127.0.0.1:18080`. The previous record's `curl ... /ws` 404 was read as "reverse proxy and TLS
are healthy"; it was actually the fallback responder. The same Caddyfile also still carried the
TLS-1.3-only restriction added while chasing the panic theory.

What was fixed (`deploy/reachly/Caddyfile`, applied to the deployed server as well):

```caddyfile
ws.wehuag.top {
    # Caddy defaults (TLS 1.2 + 1.3) are intentional; do not restrict protocols.
    encode gzip
    @ws path /ws
    handle @ws {
        reverse_proxy 127.0.0.1:18080
    }
    respond "reachly signaling is websocket-only" 404
}
```

`handle @ws` runs the proxy before the catch-all responder. The `tls { protocols tls1.3 }` block
was removed: the client uses ring, which does not do a post-quantum handshake, so TLS-1.3-only
did not help it and only removed TLS 1.2 compatibility. Caddy defaults are intentional (also
noted in `deploy/reachly/README.md`).

### 1.3 Re-run evidence: public `wss://` registers

After both fixes, the fixed probe against the **public URL** registers (run on the VPS, then
stopped with SIGTERM; the `timeout` exit status 124 is the equivalent of Ctrl-C):

```text
$ timeout 8 ./target/debug/examples/probe --role agent --url wss://ws.wehuag.top/ws --password 12345678
agent online, device id = 520070612
agent one-time password = 12345678
agent waiting for a controller (Ctrl-C to stop)
```

The full two-probe handshake over the same public URL (agent + controller, run on the VPS)
also completes; the controller side ends with:

```text
ConnectResponse { ok: true, session_id: "sess-3" }
AuthResult { ok: true, session_id: "sess-3" }
relayed SDP answer: session = sess-3, type = 2, sdp = "v=0\r\nprobe-answer"
RESULT: registration, connect, auth and SDP relay all succeeded end to end
```

(The agent side verifies the password proof, receives the server-issued `TurnCredentials`, and
sends the SDP answer.) The short-lived TURN credentials printed by the probe are not copied into
this record.

`curl -s -o /dev/null -w '%{http_code}' https://ws.wehuag.top/ws` now returns `400` (the
signaling server's "Connection header did not include 'upgrade'"), not the previous Caddy 404:
the request reaches `reachly-signaling`.

**Remaining environment note (acceptance machine only):** the same fixed binary run from the
acceptance machine still fails during the TLS handshake with
`Error: WebSocket("IO error: ... (os error 10054)")`; it no longer panics or gets the Caddy 404.
An `openssl` cross-check from that machine shows the path resets classic TLS handshakes
(`-tls1_3 -groups X25519` and `-tls1_2` reset) while `-tls1_3 -groups X25519MLKEM768` succeeds.
That is a path-level condition on this access network, isolated after the client and Caddy bugs
were removed; it does not affect the VPS→public-URL result above and is not a reason to
reintroduce TLS restrictions. Relay acceptance over public `wss://` must be run from a network
that completes classic TLS; the relay numbers below remain from the tunnel run.

## 2. Relay acceptance through the deployed server (SSH port-forward)

To exercise the deployed signaling server, coturn and the real media path while the standalone
client still panicked and Caddy returned 404 for `/ws`, the same server was reached over an SSH
local port-forward using `ws://` (TLS terminated by the SSH tunnel instead of Caddy for this run
only):

```powershell
ssh -i C:\Users\huage\_huage.pem -N -L 127.0.0.1:18080:127.0.0.1:18080 root@101.37.215.153
```

The media path is unaffected by the tunnel: both peers still allocate TURN relays on
`101.37.215.153:3479` over UDP. These numbers remain valid for the media path; they are not a
`wss://` test.

### Relay run (forced TURN)

```powershell
target\release\reachly-agent.exe --url ws://127.0.0.1:18080/ws `
  --turn turn:101.37.215.153:3479?transport=udp --ice-policy relay `
  --password 12345678 --diagnostic-cursor

target\release\reachly-controller.exe --url ws://127.0.0.1:18080/ws `
  --target 385976487 --password 12345678 `
  --turn turn:101.37.215.153:3479?transport=udp --ice-policy relay
```

Agent startup/registration (`relay-agent.out`):

```
display[0]: \\.\DISPLAY1 1920x1080 primary=true virtual=false
INFO capture source ready display=\\.\DISPLAY1 width=1920 height=1080
INFO effective ICE configuration policy="relay" stun_urls=0 turn_urls=1
agent ice policy = relay (stun_urls=0, turn_urls=1)
INFO agent registered device_id=385976487
agent device id = 385976487
agent one-time password = 12345678
agent waiting for a controller (Ctrl-C to stop)
```

Controller window title sampled while the session ran:

```
title=Reachly — 显示器 1/1 — 中继模式·画质已降低
```

Controller 1 Hz summary (`relay-controller.out`), relay path and frames:

```
INFO controller pipeline summary event="tick" ... fps=22.9996 presented=198 dropped=0 decoded=198 ...
     loss=0.0% relay=true bitrate_tier=2 Mbps inbound=0.8 Mbps ...
INFO controller pipeline summary event="tick" ... presented=337 dropped=0 decoded=337 ...
     loss=0.0% relay=true ... inbound=0.7 Mbps ...
```

Controller final summary after `WM_CLOSE`:

```
==== controller summary ====
target         : 385976487
session        : sess-1
result         : WindowClosed
frames presented: 369
frames dropped  : 0
frames decoded  : 369
overwritten     : 115
link rtt        : unknown
link loss       : 0.0%
bitrate tier    : 2 Mbps (measured inbound 2.5 Mbps)
...
input ctrl open : 3594 ms after launch
...
```

Agent 1 Hz summary (`relay-agent.out`) — relay cap applied on the sending side:

```
INFO agent session summary event="tick" ... sent=415 dropped=0 ...
     static_mode="normal" ... relay=true relay_mode=true relay_mode_enters=1 relay_mode_exits=0 ...
     encode_p50_ms=5.09 encode_p95_ms=6.23 backend="hardware" ...
```

**Verified:** the session is established through the deployed signaling server; both sides report
`relay=true`; the agent applies the relay cap (`relay_mode=true`, one entry); the controller
presents 369 frames (`presented > 0`); the controller title carries
`中继模式·画质已降低`; the media path is TURN (`bitrate tier 2 Mbps`, no direct candidate pair).

### Direct control run (no TURN)

Same tunnel, both sides without `--turn` and with `--ice-policy direct`:

```powershell
target\release\reachly-agent.exe --url ws://127.0.0.1:18080/ws `
  --ice-policy direct --password 12345678 --diagnostic-cursor

target\release\reachly-controller.exe --url ws://127.0.0.1:18080/ws `
  --target 768940524 --password 12345678 --ice-policy direct
```

Raw excerpts (`direct-*.out`):

```
title=Reachly — 显示器 1/1
INFO controller pipeline summary event="tick" ... presented=342 dropped=0 decoded=342 ...
     relay=unknown bitrate_tier=4 Mbps inbound=5.6 Mbps ...
==== controller summary ====
frames presented: 531
...
INFO agent session summary event="tick" ... sent=675 dropped=0 ... relay=false relay_mode=false
     relay_mode_enters=0 ... encode_p50_ms=5.63 encode_p95_ms=6.39 backend="hardware"
```

**Verified:** with no TURN configured the same pair connects over host candidates (agent
`relay=false`), 531 frames presented, the controller title has no relay warning, and the 5.6 Mbps
inbound is above the relay cap (the cap is only applied on a relayed pair). The controller's own
relay sample is `unknown` on this run (its candidate-pair walk could not classify the pair), so
the direct verdict rests on the agent's `relay=false` plus the absence of any TURN URL; no claim
of a controller-side `relay=false` is made.

## 3. What is verified, and what is not

Verified by this record and by the automated suites:

- rustls provider selection and `wss://` connector construction: `reachly-signaling` unit tests
  build the connector twice (idempotent install) and complete a real TLS WebSocket handshake
  against a local `tokio-rustls` server with a self-signed certificate in a custom
  `RootCertStore`; `ClientError::TlsConfig` covers missing/unparsable native roots.
- Public `wss://` registration: the fixed probe registers against `wss://ws.wehuag.top/ws` from
  the VPS and prints the device ID and password (§1.3). `/ws` reaches the signaling server
  (non-upgrade `curl` now returns the server's 400, not Caddy's 404).
- Relay path: both peers `relay=true`, media through coturn, 369 frames presented on the
  controller, relay quality cap active on the agent, relay warning in the controller title.
- Direct path on the same machine: host candidates connect with no TURN (531 frames, agent
  `relay=false`).
- Signed DTLS fingerprints: unit/integration tests (`reachly-session` fingerprint suite, 9
  `fingerprint_auth` tests) plus a facade test where the agent sends an ICE-restart offer that is
  re-signed (`a=x-reachly-*`) and verified/accepted by the controller.
- Signaling reconnect: pure backoff schedule tests (1s/2s/4s/cap, jitter clamp, budget) with an
  injected clock, and fake-dialer facade tests for initial retry, agent re-registration, stable
  receive channel and generation advance (`reachly-signaling/tests/reconnect.rs`,
  `reachly-session/tests/reconnect_facade.rs`).
- ICE restart policy: pure `RestartTracker` tests with injected `Instant`s (grace, 30s rate
  limit, 60s second-disconnect close, 10s answer timeout, recovery) and the facade restart test.

Not verified here (needs another machine / longer window):

- Relay acceptance over public `wss://` from the acceptance machine: that path resets classic
  TLS handshakes (§1.3), so the relay evidence stays on the SSH-tunnel run in §2. Re-running the
  same commands with `--url wss://ws.wehuag.top/ws` from a network that completes classic TLS
  closes this item.
- Two-machine NAT traversal (hole punching between two different public networks) and a real
  `WiFi → 4G` switch (ICE restart is covered by policy + fake-transport facade tests only).
- 8-hour stability run (RSS curve, repeated display switches).
- IPv6 (none on the acceptance machine) and automatic certificate rotation.

## 4. Reproducing the runs

- Restore `RUST_LOG` defaults; the acceptance logs were produced with the default `info` level.
- The tunnel is only a transport substitute for Caddy during the pre-fix relay run; the product
  command is `--url wss://ws.wehuag.top/ws`, verified in §1.3. Run the relay pair with that URL
  from a network that completes classic TLS to repeat the relay numbers over `wss://`.
- The TURN secret is never printed by any of these commands; client logs contain only the
  short-lived username/password issued per session, and those are not copied into this record.
