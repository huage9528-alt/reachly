# AGENTS.md — Reachly 项目规则

本文件约束在本仓库内工作的 AI 编码 agent，人类开发者也同样适用（同一套规则，不搞双标）。
与技术设计冲突时，以 `docs/superpowers/specs/` 下的设计文档为准；代码服从 spec，而不是反过来。

## 0. 项目本质

Reachly 是用 Rust 编写的 **Windows 专用、跨公网** 远程桌面软件。三个属性决定了所有规则：

1. **性能敏感**——热路径是 60fps 的「采集 → 编码 → 传输」流水线，每一帧都有预算。
2. **Windows 原生**——依赖 Win32 / WinRT / Media Foundation / D3D11，没有跨平台抽象可躲。
3. **远程控制**——做错就是给别人留后门，安全与隐私要求高于功能便利。

读代码前先读 spec：`docs/superpowers/specs/2026-12-04-reachly-remote-desktop-design.md`。

## 1. 架构红线（违反即视为错误，不是「建议」）

1. **画面路径禁止 GPU → CPU → GPU 回读**。缩放与色彩转换必须在 GPU shader 里完成，编码器输入直接用纹理。任何不得已的回读必须显式标注为降级路径，并在 UI 上报。
2. **媒体流不得经过信令服务器**。信令只转发 SDP / candidate / 凭据；画面与输入永远走 P2P 或 TURN。
3. **采集只能在交互式会话内完成**。服务态进程不得直接抓屏；锁屏/UAC 相关能力通过会话助手实现。
4. **帧传递是「最新值生效」语义，禁止堆帧**。用 `watch` 通道或三缓冲；若必须用通道，容量固定为 1，`try_send` 失败即丢帧，不得阻塞采集线程。
5. **采集/编码线程内禁止阻塞 IO、禁止每帧日志刷盘**。打点用内存计数器，定期汇总输出。
6. **CPU 密集任务不得占用 tokio worker**。采集、编码、色彩转换走独立线程；async 只负责网络与编排。
7. **禁止未声明的任何外发网络请求**。没有 telemetry、没有崩溃上报、没有版本检查请求。加任何一行外发流量都需要显式批准并写入 spec。
8. **受控端的密码校验必须在受控端完成**。信令服务永不接触密码明文。

## 2. 目录边界与依赖方向

```
reachly-controller ──► protocol, decode-win, input-win, transport, session, engine-events
reachly-agent      ──► capture-win, encode-win, input-win, transport, session, protocol, engine-events
reachly-session    ──► transport, signaling, protocol
reachly-client     ──► agent, controller, engine-events, protocol, capture-win（capture-win 只为 DPI 初始化与显示器枚举）
reachly-engine-events ──► （无依赖，纯字符串编解码）
reachly-transport  ──► （不依赖任何其他 reachly-* crate；不得依赖 capture/encode/decode/input）
reachly-*-win      ──► windows crates   （只有 input-win 还依赖 protocol；都不得依赖 transport；input-win 不认识会话）
reachly-signaling  ──► protocol
reachly-signaling-server ──► protocol
```

- 上表是**直接**依赖；`signaling` 经由 `reachly-session` 进入两个 bin，bin 不直接调用信令客户端。`reachly-agent` 还直接使用 `reachly-protocol` 的设备身份类型（`DeviceIdentity`/`DeviceId`），`reachly-controller` 直接用 `reachly-protocol` 的输入记录编解码。M3 起两个 bin 都直接依赖 `reachly-input-win`：控端用它做 Raw Input 捕获、视频矩形↔归一化坐标与 Move 合并，受控端用 `Injector`/`SendInputInjector` 做 scancode/绝对坐标注入；M4 起 `input-win` 还提供剪贴板文本读写、序列号与 `should_send`（`Clipboard`/`decode_text`），两个 bin 的剪贴板 worker 共用它。M8b 起 `input-win` 的 `keyhook` 提供控端的低级键盘钩子（`KeyHook`/`KeyRouter`/`KeyboardMode`）：钩子生效时键盘只由它接管，Raw Input 只注册鼠标，两者不得同时持有键盘。`input-win` 只依赖 windows crates 与 `protocol`，不反向认识 transport/session。
- **客户端 ↔ 引擎的 `evt` 行协议由 `reachly-engine-events` 唯一定义**（`evt ready/waiting/connected/ended/connecting/media_ready/fatal` 的解析与生成）。`reachly-agent`、`reachly-controller` 与 `reachly-client` 三个消费方都只能用这一份编解码：改格式必须同时改 agent、controller、client 三处消费方并同步 M6 spec §6，不得在任何一处另写一份字符串协议。
- `ctrl` DataChannel 的 label 字面量 `"ctrl"` 在 `reachly-transport` 与 `reachly-protocol` 各钉了一份：transport 有意不依赖 protocol（见上表），所以没有共享常量。两边的字面量由 `reachly-session` 的测试 `both_crates_use_the_same_ctrl_label` 钉住一致；改 label 必须同时改两处并保持该测试绿色。`clip` 的 label `"clip"` 只在 `reachly-transport` 定义一次（protocol 不参与剪贴板，没有第二份字面量）。
- `reachly-controller` 的验收钩子 `--test-input` 只用于 M3 验收（`docs/m3-acceptance.md`）：ctrl 通道打开后把固定输入序列直接喂给真实 `InputForwarder`，绕过 Raw Input。它不是产品功能，新增/修改该钩子必须同步验收文档。
- `reachly-agent` 的 `--diagnostic-cursor` 是**仅验收用**的布尔开关（默认关）：打开后才在会话汇总里记录 `GetCursorPos` 前后值，用于证明绝对坐标注入落点。关闭时既不调用 `GetCursorPos`，也不输出 cursor 字段；它不属于产品日志路径。
- M4 起 `Ctrl+Alt+1..9` 是**产品热键**（不是验收钩子）：controller 窗口聚焦时按物理主键盘行数字键，把 `SelectDisplay{index}` 经专用 writer 直接写 ctrl（绕过 `InputForwarder` 的丢帧/限速，单独计 `display_switches_sent`）。agent 校验索引，越界丢弃并计 `control_records_ignored`；成功后重建采集/编码器并下发 `DisplayList{active,count}`，controller 只把它用于窗口标题。`RequestKeyframe` 在 encoder 有 forced-IDR API 之前 inert（R7）；这些控制记录不改变 `protocol_version`。
- M4 的剪贴板文本由两个 bin 各自的 200 ms worker 经 `clip` 通道双向同步（`CF_UNICODETEXT`，1 MiB 上限；7 字节帧头/32 KiB 分片由 transport 实现）。`reachly-session` 的 `AcceptedSession` 与 `ControllerSession` 都暴露 ctrl/clip 的 sender 与 receiver，`wait_ctrl`/`wait_clip` 有界等待通道打开；`clip` 与 `ctrl` 一样由 agent（offerer）创建。只同步文本，图片/HTML/文件不同步。
- **已知例外（M4 终审记录）**：`ClipboardWorker` 的记账状态机在两个 bin 里**刻意重复**（`reachly-agent/src/clipboard.rs` 与 `reachly-controller/src/clipboard.rs`），因为两者计数的类型不同、抽公共 crate 超出 M4 修复范围。**任何改动必须同时改两份**，两个文件顶部互相指认；后续里程碑应合并到 `reachly-input-win` 或独立 crate，不得让两份继续漂移。
- M4 的静态降档在 `reachly-agent`（策略 `static_scene`，签名由 `reachly-encode-win` 的 GPU 16×16 回读提供），码率自适应在 `reachly-agent::adaptive`；两者都复用切屏引入的编码器重建路径。M4 不实现 1080p→720p 分辨率档（R5）与自适应 60→30 帧率档。
- **部署目录** `deploy/reachly/` 是线上环境（`wss://ws.wehuag.top/ws`、coturn `turn:101.37.215.153:3479`）的唯一来源：Caddyfile、coturn 配置、host 网络 compose、systemd 单元与 `.env.example`。改端口/域名/TURN secret 必须同步这里与 `deploy/reachly/README.md`，并在 `docs/m5-acceptance.md` 记录验证命令；secret 只进服务器 `.env`，不进仓库、日志或验收输出。
- **TLS**：`reachly-signaling` 的 `tokio-tungstenite` 必须启用 `rustls-tls-native-roots`（见该 crate 的依赖理由注释），两个 bin 才能连 `wss://`；不要换成 native-tls 或 webpki-roots。证书由 Caddy 自动续期，客户端不 pin 证书，信任 Windows 证书存储。
- **中继降档（M5）** 在 `reachly-agent::relay`：`TransportStats::relay` 来自选中 candidate pair 的候选类型（任一端 `relay` 即 `true`，两端都已知非 relay 才是 `false`，未知保持当前模式）。`relay=true` 时锁定 30 fps，码率上限可配（`--relay-bitrate`，默认 8 Mbps，再受 `--max-bitrate` 约束），控端标题加 `中继模式·画质已降低`。**只降帧率与码率，720p 分辨率档未实现（R5）**；上限在编码线程最后应用，不得被静态降档/自适应抬高。
- **信令重连与 ICE restart（M5 T7）**：`reachly-signaling` 的 `ReconnectPolicy` / `SignalingClient::connect_resilient` 负责退避重拨、受控端自动重注册与「重连代数」；媒体传输不归它管，任何重连路径都不得关闭 PeerConnection。`reachly-session::restart` 是纯策略 + 受控端监督任务，重启 offer 必须走 `fingerprint::sign_offer` 重新签名。改这些行为必须同步 spec §4.1/§6 与 `docs/m5-acceptance.md`。
- **M7 关屏/固定密码/悬浮条**：`SC_MONITORPOWER` 只在 `reachly-capture-win::power` 一处调用；关屏策略、输入后重关与逃生热键在 `reachly-client::screen`，由外壳 tick 驱动，engine 不参与。固定密码存 `reachly-agent::password`（DPAPI，独立 `password.key`），外壳只在 argv 里传路径；`SessionConfig.rejection_delay` 是认证被拒后的冷却。`reachly-controller::overlay` 只依赖 windows 与 `renderer::Rect`，不反向依赖 window/session；全屏与输入抑制在 `window.rs`。三者都不改线协议、不改 `protocol_version`。
- 禁止循环依赖；bin crate 只做装配，不含业务逻辑。
- `reachly-capture-bench` 是 M1 的端到端验收工具（采集 → 转换 → 编码落盘），只依赖 `capture-win` 与 `encode-win`，不进入产品依赖图。
- `reachly-protocol` 不得引入任何平台相关依赖，保证可被服务端单独编译。
- `transport` 与业务通过 trait 交互，不得反查上层类型。
- M2 **不做软件编码回退**：`reachly-encode-win` 只接受 D3D11-aware 的 H.264 MFT；找不到时 agent 记录一条致命日志并结束会话，而不是每帧失败或偷偷做 GPU→CPU 回读。软件编码留待后续里程碑重新评估（spec §3.3）。
- 新增 crate 前先问：能否并入已有 crate 且不破坏单一职责？能就别加。

## 3. Rust 代码规范

- workspace 统一 `edition = "2024"`，最低支持版本随最新 stable，不追 nightly。
- 格式化与静态检查必须零告警：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`。
- `unsafe` 只出现在 `*-win` crate，必须最小化封装，每个块配 `// SAFETY:` 说明「为什么这里成立」，而不是「这里做了什么」。
  - **已记录的例外（M2 裁定）**：`reachly-controller` 合法包含 Win32 窗口、D3D11 swapchain/渲染与
    `D3DCompile` 的 `unsafe` 代码。理由：该 crate 本身就是控端 UI，把这几百行拆到只被它使用的
    `controller-win` 只是为命名而命名，不会形成可复用边界。约束不变——每个 `unsafe` 块必须有
    `// SAFETY:`，并尽量封装在 `window`/`renderer`/`overlay` 模块内；`main.rs` 与业务逻辑不得新增 `unsafe`。
  - **同型例外（M6）**：`reachly-client` 合法包含 Win32/注册表 `unsafe`，集中在四处：
    `src/shell.rs`（窗口、GDI 绘制、控件、剪贴板、单实例、退出流程）、`src/settings.rs`（模态设置
    窗口控件与显示器下拉）、`src/startup.rs`（`HKCU\...\Run` 开机自启的注册表读写）与
    `src/screen.rs`（`SC_MONITORPOWER` 与逃生热键的 Win32 适配）。理由与
    controller 相同——这个 crate 本身就是外壳 UI，拆一个只被它使用的 `client-win` 不会形成可复用
    边界。约束不变：每个 `unsafe` 块必须有 `// SAFETY:`；`main.rs`、`engine.rs`、`ui_state.rs`、
    `config.rs` 等业务逻辑不得新增 `unsafe`。
  - **同型例外（M7 记录）**：`reachly-agent` 的 `src/dpapi.rs` 合法包含 DPAPI FFI
    （`CryptProtectData` / `CryptUnprotectData` / `LocalFree`）。这是 M6 `identity.rs` 里既有
    unsafe 的抽取，被设备身份与固定密码共用；`reachly-agent` 其余模块不得新增 `unsafe`。
- 错误类型：库 crate 用 `thiserror` 定义具体错误；`anyhow` 仅限 bin 的 `main` 与初始化阶段。
- 非测试代码禁止 `unwrap()` / `expect()`；bin 启动期允许，但必须注释说明为何不可能失败。
- FFI 句柄用 RAII 包装（`Drop` 释放），禁止裸指针跨线程传递。
- 依赖一律 `default-features = false` 起步，按需开启；新增依赖必须在提交信息里写理由。
- 日志用 `tracing`；热路径最多 `debug!` 且需可关闭，禁止逐帧输出。

## 4. 测试规则

- **新逻辑先写测试**（TDD）。先让它失败，再让它通过，再重构。
- 必须覆盖的单元测试：协议编解码往返、码率控制器状态机、时钟偏移估计、ICE 状态机、帧队列的丢弃行为。
- 与 OS 强耦合的代码（采集、注入、解码）必须抽出 trait，并提供 fake 实现以支持测试；不做纯手动验证就提交。
- 时间相关逻辑注入 `Clock` 抽象，测试里用可控时钟，禁止 `sleep` 等待。
- 修复 bug 前先写一个能复现它的测试。
- 测试不得依赖真实网络、真实显示器、真实 GPU；需要时标记 `#[ignore]` 并说明前置条件。

## 5. 性能变更规则

- 任何影响热路径的改动（采集、转换、编码、传输、渲染）必须提供**前后测量数据**：延迟 p50/p95、帧率、CPU/GPU 占用，写进提交信息或 PR 描述。
- 基准测试用 `criterion`，放在 `benches/`，不得用「跑了一下感觉快了」作为结论。
- 新增每帧分配视为缺陷（除非有测量证明可忽略）。
- 优化前先量。没有数据的优化一并拒绝，无论看起来多合理。

## 6. 提交规范

- 遵循 Conventional Commits：`feat|fix|perf|refactor|test|docs|style|revert|chore|build(scope): 描述`。
- 一次提交只做一件事；格式化与逻辑改动分开提交。
- 修改协议必须同一提交内升 `protocol_version` 并更新 spec §4.3。
- `perf` 类提交必须附测量数据，否则改用 `refactor`。

## 7. 文档同步

- 架构决策变化 → 同一提交内更新 `docs/superpowers/specs/` 下的 spec，并说明变更理由。
- 代码与 spec 冲突时，停下来改 spec 或改代码，不允许留下分歧。
- 新增依赖、新增 crate、新增对外接口 → 同步更新本文件第 2 节或 spec 的组件设计。

## 8. 交付前必须跑的命令

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

三条全绿才算完成。里程碑级别的验收标准见 spec §8，不以下面这些命令通过为准。

### 构建前置（Windows / gnu 工具链）

- 目标为 `x86_64-pc-windows-gnu`（本仓库不做 MSVC 构建）。linker 指向 `.cargo/mingw-gcc.cmd`，由它探测本机 MinGW-w64 并转调 GCC；配置里写的是相对工作区根的路径，仓库可任意移动。
- 构建前必须把 MinGW 的 bin 目录加进 PATH，否则 rustc 找不到 `dlltool`（`windows` crate 需要它）；PATH 里若还有另一套不完整的 MinGW（例如缺少 `libgcc_eh.a` 的旧工具链），它会抢在正确工具链之前被选中：

```powershell
$env:PATH = "C:\Users\huage\.cargo\bin;C:\msys64\mingw64\bin;$env:PATH"
```

- 包装脚本的文件名必须保持 `*-gcc.cmd`：rustc 按可执行文件名推断 linker flavor，名字含 `link` 会被当成 MSVC 的 `link.exe` 并收到 MSVC 专有参数。脚本内容保持纯 ASCII——cmd.exe 按 OEM 代码页解析，`rem` 行里的非 ASCII 字节会破坏解析。

## 9. 明确禁止

- 引入 GPL / AGPL 依赖（会污染分发许可）；如需引入必须显式批准并记录理由。
- 在热路径使用 `serde_json`，或把 protobuf 协议替换成 JSON。
- 用 `unwrap()` 处理来自网络或解码器的输入数据。
- 为了让测试通过而修改测试断言，或添加 `#[ignore]` 掩盖失败。
- 为了迁就现有代码而修改 spec 的验收标准。
- 顺手实现未被批准的功能：范围外的想法写进 `docs/ideas/`，不要写进代码。
