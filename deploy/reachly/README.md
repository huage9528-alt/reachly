# Reachly 公网部署（ws.wehuag.top / 101.37.215.153）

前置条件：
1. DNS：`A ws.wehuag.top -> 101.37.215.153`（只需这一条子域名记录；裸域不需要）。
2. 阿里云安全组放行：TCP 80、TCP 443、UDP 3479、UDP 49200-49700。

```bash
# 1. 上传仓库到服务器（或 git clone），进入 deploy/reachly
cp .env.example .env && openssl rand -hex 32   # 把输出写进 REACHLY_TURN_SECRET
# 2. 构建并启动
docker compose up -d --build
# 3. 自检
docker compose logs -f caddy        # 应看到 ws.wehuag.top 证书签发成功
curl -s -o /dev/null -w '%{http_code}\n' https://ws.wehuag.top/ws   # 404/426 都算反代通了
docker compose logs signaling       # 应看到 listening 127.0.0.1:18080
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
