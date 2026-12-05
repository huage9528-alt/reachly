# Reachly 公网部署（ws.wehuag.top / 101.37.215.153）

前置条件：
1. DNS：`A ws.wehuag.top -> 101.37.215.153`（只需这一条子域名记录；裸域不需要）。
2. 阿里云安全组放行：TCP 80、TCP 443、UDP 3479、UDP 49200-49700。

本机（服务器）部署方式（已验证）：

```bash
# 1. 安装 Rust 并按 rsproxy 镜像构建（服务器只有 1.6GB 内存，已加 2GB swap）
export RUSTUP_DIST_SERVER=https://rsproxy.cn
curl -sSf https://rsproxy.cn/rustup/dist/x86_64-unknown-linux-gnu/rustup-init -o /tmp/rustup-init
chmod +x /tmp/rustup-init && /tmp/rustup-init -y --profile minimal
cd /opt/reachly && ~/.cargo/bin/cargo build --release --locked -p reachly-signaling-server

# 2. 信令交给 systemd（监听 127.0.0.1:18080）
cp deploy/reachly/reachly-signaling.service /etc/systemd/system/
systemctl daemon-reload && systemctl enable --now reachly-signaling

# 3. coturn + Caddy（host 网络）
cd deploy/reachly && cp .env.example .env   # 写入 REACHLY_TURN_SECRET
docker compose -f docker-compose.host.yml up -d
```

验证：

```bash
curl -s -o /dev/null -w '%{http_code}\n' https://ws.wehuag.top/ws   # 400 = 已到信令服务（它拒绝非升级请求）；404 说明被 Caddy 的兜底 respond 接住了
curl -s -o /dev/null -w '%{http_code}\n' https://ws.wehuag.top/not-ws # 404 = 非 /ws 路径的兜底
journalctl -u reachly-signaling -n 5
docker logs reachly-caddy-1 2>&1 | grep -i certificate
```

客户端：

```powershell
reachly-agent      --url wss://ws.wehuag.top/ws --turn turn:101.37.215.153:3479?transport=udp --password 12345678
reachly-controller --url wss://ws.wehuag.top/ws --target <9位ID> --password 12345678 --turn turn:101.37.215.153:3479?transport=udp
```

说明：

- TURN 用 IP 而不是域名：少一条 DNS 依赖，coturn 的 `external-ip` 本来就是 IP。
- **同一台 coturn 也回答 STUN**：客户端会从 `turn=` 地址自动派生
  `stun:<host>:<port>`（见 `reachly-client` 的 `stun_urls`），两端据此尝试 P2P 直连；
  打洞失败仍然回退中继，行为不变。不需要在设置里另配 STUN，也不要把 `turn=` 改成
  `turns:` 或 `?transport=tcp`——那两类条目不会派生 STUN。
- coturn 使用 REST 临时凭据（`use-auth-secret`），secret 只存在 `.env` 与服务端环境变量，信令服务用同一 secret 现算凭据下推；客户端不保存 secret。
- 与服务器上已有的 CrossDesk（8080/9099、其自家 coturn 3478）和 OpenVPN（1194）**互不冲突**：我们只用 3479、49200-49700 和 127.0.0.1:18080。
- **`/ws` 必须用 `handle @ws { reverse_proxy ... }` 包住**：Caddy 的指令顺序固定
  `respond` 在 `reverse_proxy` 之前，裸写 `respond` 会把 `/ws` 也接走并返回 404，请求
  根本到不了信令服务。验证码应是 400（来自信令服务），不是 404（来自 Caddy 兜底）。
- 证书由 Caddy 自动申请/续期，数据卷 `caddy_data` 保存证书，不要删。
- **Caddy 的 TLS 协议用默认值**（TLS 1.2 + 1.3），`Caddyfile` 里不要加
  `tls { protocols tls1.3 }` 一类的限制。客户端 rustls 固定用 ring provider（与
  `rtc`/`webrtc` 的 `crypto-ring` 一致），ring 不做后量子混合握手；把服务端限制成
  TLS 1.3-only 既不能让握手变成后量子，又会让 TLS 1.2 客户端直接失败。默认值是
  有意的，排查 `wss://` 问题时不要改它。
- 如果要换子域名（例如 `reachly.wehuag.top`），只改本文件顶部 Caddyfile 的站点名与客户端 `--url`，DNS 加对应 A 记录即可。


## 备用 TLS 端口（8443）

某些网络会对发往 `:443` 的 Rustls 握手注入 RST（openssl 能连、Rust 客户端被重置）。Caddy 同时在 `:8443` 提供同一证书的站点，这类网络可改用：

```powershell
--url wss://ws.wehuag.top:8443/ws
```

DNS 与证书不变；只需安全组放行 TCP 8443。`reverse_proxy /ws*` 必须写在 `respond` 之前（Caddy 指令顺序），否则 `/ws` 会命中 404 兜底。
