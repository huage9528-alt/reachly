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
curl -s -o /dev/null -w '%{http_code}\n' https://ws.wehuag.top/ws   # 404 表示反代与 TLS 正常（WebSocket 升级前）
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
- coturn 使用 REST 临时凭据（`use-auth-secret`），secret 只存在 `.env` 与服务端环境变量，信令服务用同一 secret 现算凭据下推；客户端不保存 secret。
- 与服务器上已有的 CrossDesk（8080/9099、其自家 coturn 3478）和 OpenVPN（1194）**互不冲突**：我们只用 3479、49200-49700 和 127.0.0.1:18080。
- 证书由 Caddy 自动申请/续期，数据卷 `caddy_data` 保存证书，不要删。
- 如果要换子域名（例如 `reachly.wehuag.top`），只改本文件顶部 Caddyfile 的站点名与客户端 `--url`，DNS 加对应 A 记录即可。

