# M1 验收记录（采集 → GPU 转换 → H.264 编码 → Annex-B 落盘）

- 验收日期：2026-12-04（20:19–20:45 +08:00）
- 被测代码版本：`main` 分支上 Task 7/8 的提交 `7139533`（采集重建路径）、`8b2b881`（bench 支持重建）、`a118117`（bench 性能测量）
- 分支：`main`
- 验收标准：spec §8 —— 「桌面录成 `.h264` 文件且可正常播放（不涉及网络）」；性能参照 spec §7.1（1080p60、受控端 CPU < 15%、GPU 编码+转换 < 25%）

## 环境

| 项 | 值 |
| --- | --- |
| OS | Microsoft Windows 11 家庭版 中文版 |
| OS 版本 | 10.0.26200，build 26200，AMD64 |
| CPU | 13th Gen Intel(R) Core(TM) i5-13420H（8 核 / 12 线程） |
| GPU | Intel(R) UHD Graphics，驱动 31.0.101.4502（DXGI LUID `0xf93a`） |
| 其他显示适配器 | GameViewer Virtual Display Adapter 15.6.5.199、OrayIddDriver Device 17.50.19.949 |
| 显示器 | `\\.\DISPLAY5`，Dell 面板（PNP `DELD0E6`），物理 1920×1200，150% 缩放（进程未声明 DPI 感知时看到 1280×800） |
| 显示模式 | 1920×1200@144Hz（验收主场景）；补充测试切到 1920×1080@60Hz |
| rustc | 1.100.1 (20ddd0171 2026-11-25) |
| cargo | 1.100.1 (3acc79c0c 2026-11-05) |
| toolchain | stable-x86_64-pc-windows-gnu (default)，host triple `x86_64-pc-windows-gnu`，LLVM 23.1.5 |
| 媒体工具 | ffmpeg / ffprobe / ffplay 7.1.1-full_build-www.gyan.dev，位于 `D:\software\ffmpeg-7.1.1\bin\` |
| 编码器 | `Intel® Quick Sync Video H.264 Encoder MFT`（`backend=hardware`，`hardware_available=true`） |

环境备注：

- `enumerate_displays` 把主屏标成 `virtual=true`：adapter 友好名映射（`\\.\DISPLAY5`）命中了 GameViewer 虚拟适配器，而 DXGI output 的 LUID（`0xf93a`）指向 Intel UHD，WGC 实际按 Intel 采集。这是 Task 1 虚拟屏启发式在本机的误判，不影响本次验收（主屏仍被优先选中），记录为待修项。
- 测量期间另起一个 ffplay 进程制造 60fps 屏幕变化（见下）。本报告的「GPU 进程占用」只统计被测进程的引擎实例；「系统级 GPU」数字包含 ffplay 与桌面 GUI，仅作环境参照。

## 验收命令原文

构建（`cargo` 不在默认 PATH 时需要先补 PATH）：

```powershell
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"
cargo build --release -p reachly-capture-bench
```

录制（1920×1200 原生分辨率，`--stats` 每 5s 打印 CPU/GPU/延迟）：

```powershell
target\release\reachly-capture-bench.exe --display 0 --seconds 20 --fps 60 --bitrate 8000000 --out bench.h264 --stats
```

屏幕变化源（独立进程；WGC 是变化驱动的，静止桌面只有个位数帧/秒，无法代表 1080p60 满帧率场景）：

```powershell
# 等价命令；脚本见 .superpowers/sdd/2026-12-04-reachly-m1-capture-encode/scripts/screen-activity.ps1
D:\software\ffmpeg-7.1.1\bin\ffplay.exe -f lavfi -i "testsrc2=size=320x240:rate=60" -noborder -alwaysontop -left 40 -top 40 -loglevel error
```

ffprobe（裸流必须带 `-framerate 60`）：

```powershell
ffprobe -v error -f h264 -framerate 60 -count_frames -select_streams v:0 `
  -show_entries stream=codec_name,profile,width,height,avg_frame_rate,nb_read_frames `
  -of default=noprint_wrappers=1 bench.h264
```

完整解码：

```powershell
ffmpeg -v error -i bench.h264 -f null -
```

重建冒烟（运行 bench 期间用 `ChangeDisplaySettingsExW` 改分辨率；本机没有 `Set-DisplayResolution` cmdlet）：

```powershell
# 终端 A：录制 26 秒
target\release\reachly-capture-bench.exe --display 0 --seconds 26 --fps 60 --bitrate 8000000 --out rebuild-smoke.h264 --stats

# 终端 B：第 6 秒切到 1600×900@60，第 15 秒切回 1920×1200@144
#   scripts\switch-display.ps1 -Device '\\.\DISPLAY5' -Width 1600 -Height 900 -Hz 60
#   scripts\switch-display.ps1 -Device '\\.\DISPLAY5' -Width 1920 -Height 1200 -Hz 144
```

## 主链路结果（1920×1200 @60fps，20 秒）

### 进程输出（节选）

```text
pipeline: 1920x1200 NV12, encoder=Intel® Quick Sync Video H.264 Encoder MFT (backend=hardware, hardware_available=true), config=1920x1200 @ 60 fps, 8000000 bps, gop=120 frames, low_latency=true
first sample: 73767 bytes, nal types [9, 7, 8, 6, 5] (sps=true, pps=true, idr=true), head=[00 00 00 01 09 10 00 00 00 01 27 64 00 32 ac 2b]
[stats t=5.0s] frames=301 (fresh=214, repeated=87) samples=301 bytes=4016376 (6.40 Mbps) cpu=22.1% gpu=proc 33.1%/system 84.0% (676 engine instances) convert=p50=571us p95=1224us (n=214) push=p50=634us p95=1770us (n=301) drain=p50=14317us p95=15579us (n=301) e2e=p50=15380us p95=16840us (n=214)
[stats t=10.0s] frames=601 (fresh=442, repeated=159) samples=601 bytes=9016057 (7.21 Mbps) cpu=24.8% gpu=proc 33.1%/system 90.6% (676 engine instances) convert=p50=644us p95=1583us (n=442) push=p50=700us p95=1852us (n=601) drain=p50=14174us p95=16083us (n=601) e2e=p50=15380us p95=22550us (n=442)
[stats t=15.0s] frames=900 (fresh=673, repeated=227) samples=900 bytes=14034736 (7.48 Mbps) cpu=19.1% gpu=proc 34.0%/system 93.7% (676 engine instances) convert=p50=654us p95=1599us (n=673) push=p50=730us p95=1987us (n=900) drain=p50=14117us p95=20719us (n=900) e2e=p50=15436us p95=25119us (n=673)

==== capture_bench summary ====
pushed frames  : 1200 (fresh 898, repeated 302)
encoded samples: 1200 (flush tail 0)
wall time      : 19.997 s
actual fps     : 60.01
output         : bench.h264 (18998752 bytes = 18.12 MiB, average 7.60 Mbps)
encoder        : Intel® Quick Sync Video H.264 Encoder MFT
process cpu    : 19.4%
gpu            : process 33.7% (sum over 4 windows; engines: 3D 5.7%, VideoDecode 20.4%, VideoProcessing 7.5%), system-wide 90.4%
capture        : arrived=947 empty_gets=0 published=947 copy_errors=0 rebuilds=0
```

（`gpu` 行的统计口径见「性能实测 · GPU 口径说明」；这是三次重复中的一次，三次完整数据见性能表。）

### ffprobe（带 `-framerate 60`）

```text
codec_name=h264
profile=High
width=1920
height=1200
avg_frame_rate=60/1
nb_read_frames=1200
```

### 裸流默认 25fps 的陷阱

裸 Annex-B H.264 **没有容器层**，文件里没有帧率/时长元数据。ffprobe 对 `-f h264` 输入的默认帧率是 **25fps**，同一文件不带 `-framerate` 时输出：

```text
avg_frame_rate=25/1
```

这不代表录制掉到了 25fps——文件里 1200 帧对应 20 秒，编码器按 60fps 写时间戳。所有 ffprobe 命令必须显式 `-framerate 60`，否则帧率、时长、码率的换算全部错。

另外，`r_frame_rate` 在两种命令下都是 `120/1`：它是 ffmpeg 从 SPS VUI 的 timing 信息推出来的（把 tick 当作场速率），不是播放帧率；判断帧率应看 `avg_frame_rate`（配合 `-framerate`），拿 `r_frame_rate` 判断会得出「录了 120fps」的荒谬结论。

### 完整解码验证

```text
$ ffmpeg -v error -i bench.h264 -f null -
（无输出，退出码 0）
```

`ffprobe -count_frames` 读取到 `nb_read_frames=1200`，与 20s × 60fps 的目标完全一致。

### 帧内容抽查

用 ffmpeg 抽帧导出 PNG：`ffmpeg -f h264 -framerate 60 -i bench.h264 -vf "select=eq(n\,30)" -frames:v 1 frame-030.png`（第 1150 帧同理）。检查第 30 帧与第 1150 帧：内容是本机真实桌面（DeepSeek Harness 窗口、任务栏、系统时钟），无花屏、无绿屏、无黑帧。

## 性能实测

测量协议：release 构建；每次 20 秒；屏幕上持续播放 320×240@60fps 的 `testsrc2`（独立 ffplay 进程，它的 CPU/GPU 不计入被测进程）；`--stats` 每 5 秒采样；每次运行独立启动 bench。CPU% 来自 `GetProcessTimes`（100% = 一个核），GPU% 来自 PDH `\GPU Engine(*)\Utilization Percentage` 的求和。

### 1920×1200 @60fps（本机原生分辨率，3 次重复）

| 次数 | CPU% | GPU 进程合计 | 3D | 编码引擎 (VideoDecode) | 转换引擎 (VideoProcessing) | 编码+转换 | 实际 fps | 平均码率 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 19.4% | 33.7% | 5.7% | 20.4% | 7.5% | 27.9% | 60.01 | 7.60 Mbps |
| 2 | 16.0% | 31.4% | 5.5% | 18.9% | 7.0% | 25.9% | 59.93 | 7.59 Mbps |
| 3 | 17.8% | 31.0% | 5.4% | 18.6% | 7.0% | 25.6% | 60.01 | 7.60 Mbps |
| 均值 | **17.7%** | 32.0% | 5.5% | 19.3% | 7.2% | **26.5%** | 59.98 | 7.60 Mbps |

延迟（三次的 p50 / p95 范围，单位 µs）：

| 阶段 | p50 | p95 |
| --- | --- | --- |
| convert（BGRA→NV12） | 628–657 | 1188–1583 |
| push_frame | 710–749 | 1609–2020 |
| drain（取编码输出） | 13972–14073 | 20681–20734 |
| e2e（取帧 → 码流写完文件） | 15342–15431 | 23965–24886 |

### 1920×1080 @60fps（spec 目标分辨率，3 次重复）

把 `\\.\DISPLAY5` 切到 1920×1080@60Hz 后重新启动 bench（每次运行前桌面已稳定）：

| 次数 | CPU% | GPU 进程合计 | 3D | 编码引擎 | 转换引擎 | 编码+转换 | 实际 fps | 平均码率 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 12.4% | 28.1% | 4.3% | 18.3% | 5.5% | 23.8% | 60.02 | 7.60 Mbps |
| 2 | 13.1% | 33.1% | 4.4% | 22.8% | 5.9% | 28.7% | 59.98 | 7.60 Mbps |
| 3 | 12.6% | 30.1% | 4.5% | 19.9% | 5.8% | 25.7% | 59.87 | 7.58 Mbps |
| 均值 | **12.7%** | 30.4% | 4.4% | 20.3% | 5.7% | **26.1%** | 59.96 | 7.59 Mbps |

延迟：convert 574–660 / 1219–1294，push 579–666 / 1338–1368，drain 13630–14185 / 18604–20314，e2e 15043–15319 / 21477–23753（µs，p50 / p95）。

### 每帧 CPU 开销（CPU 根因证据，推导值）

`每帧 CPU 时间 = CPU% / 100 × 1000ms / fps`（用上面的实测值推导，不是直接采样）：

| 场景 | CPU% | 每帧 CPU 时间 |
| --- | --- | --- |
| 1920×1200 @60fps（3 次均值） | 17.7% | **2.95 ms** |
| 1920×1200 @30fps（1 次，同一屏幕活动） | 9.5% | **3.17 ms** |
| 1920×1080 @60fps（3 次均值） | 12.7% | **2.12 ms** |
| 1920×1200 @60fps，静止桌面（1 次） | 10.3% | **1.72 ms** |

60fps 与 30fps 的每帧 CPU 几乎相同（2.95 vs 3.17ms），说明开销是「每帧固定成本」而不是「等 GPU 的空转/轮询」；静止桌面 vs 活动桌面每帧差约 1.2ms，对应 fresh 帧上的采集复制与转换调用（fresh 帧边际成本约 1.7–2.2ms/帧，按两次运行的 CPU 差与 fresh 帧率差推算）。

### GPU 口径说明

- PDH 的每个实例是「进程 + GPU 引擎」，值是采样窗口内该引擎的忙碌时间百分比。把实例求和得到的是「引擎忙时合计」，可以超过 100%（多个引擎并行忙碌），**不是**「整块 GPU 的利用率」。
- 本报告用**被测进程**的实例求和，并按引擎类型拆分：编码走媒体引擎（本机 WDDM 把它报成 `VideoDecode` 实例），转换走 `VideoProcessing`，WGC 的 `CopyResource`/呈现出现在 `3D`。spec §7.1 的「GPU 编码+转换」对应 `VideoDecode + VideoProcessing` 两列之和。
- 媒体引擎忙时随编码帧率变化（60fps 时 18.6–20.4%，30fps 时 10.8%），证明它就是 QSV 的编码引擎；本进程不做任何解码。
- 「系统级 GPU」= 全部进程实例之和，测量期间 70–93% 的占用主要来自 ffplay 与桌面 GUI，只作环境参照，不作为被测管线的指标。

## 重建路径冒烟（Task 7）

### 方法

26 秒录制；第 6 秒把 `\\.\DISPLAY5` 从 1920×1200@144 切到 1600×900@60，第 15 秒切回 1920×1200@144；期间屏幕上有 ffplay 动画，保证重建后新会话能很快收到首帧。

### 日志（真实输出，原样）

```text
2026-12-04T12:33:21.657192Z  INFO rebuilding pipeline after the display size changed display=\\.\DISPLAY5 previous_width=1920 previous_height=1200 width=1600 height=900 rebuild=1
2026-12-04T12:33:22.723161Z  INFO rebuilding pipeline after the captured frame size changed display=\\.\DISPLAY5 width=1600 height=900 rebuild=2
pipeline: WGC frame size changed 1920x1200 -> 1600x900; rebuilding the color converter (output stays 1920x1200)
2026-12-04T12:33:30.858029Z  INFO rebuilding pipeline after the display size changed display=\\.\DISPLAY5 previous_width=1600 previous_height=900 width=1920 height=1200 rebuild=3
2026-12-04T12:33:31.456793Z  INFO rebuilding pipeline after the captured frame size changed display=\\.\DISPLAY5 width=1920 height=1200 rebuild=4
pipeline: WGC frame size changed 1600x900 -> 1920x1200; rebuilding the color converter (output stays 1920x1200)
```

每次分辨率切换实际触发两次重建：第一次由「显示器矩形变化」触发（状态机 `Action::Rebuild`）；重建出的新采集项先按旧尺寸短暂出帧，随后帧尺寸变为新尺寸，再触发一次「帧尺寸变化」重建，之后稳定。两次重建都等到新会话首帧才恢复编码（`WaitForFirstFrame`），重建期间旧代帧按 generation 丢弃，没有把旧尺寸帧喂给下游。

### 结果与解码结论

```text
display        : \\.\DISPLAY5 1920x1200 primary=true
target         : 26 s @ 60 fps = 1560 frames
pushed frames  : 1560 (fresh 1074, repeated 486)
encoded samples: 1560 (flush tail 0)
actual fps     : 60.00
output         : task7-rebuild-smoke.h264 (24998367 bytes = 23.84 MiB, average 7.69 Mbps)
capture        : arrived=1149 empty_gets=0 published=1149 copy_errors=0 rebuilds=4
```

```text
ffprobe（-framerate 60）: codec_name=h264, width=1920, height=1200, avg_frame_rate=60/1, nb_read_frames=1560
ffmpeg -v error -i task7-rebuild-smoke.h264 -f null -   → 无输出，退出码 0
```

1560 帧 = 26s × 60fps，切换前后没有丢帧或坏帧；抽帧检查第 240 帧（切换前）、第 600 帧（1600×900 期间）、第 1400 帧（恢复后）都是真实桌面内容。

### 边界说明

- bench 在重建后保持编码分辨率 1920×1200：新尺寸的帧由重建后的转换器按新源尺寸喂入。实测本机 `VideoProcessorMFT` 不把 1600×900 缩放到 1920×1200 画布（内容写在左上角、其余为黑边），文件仍是单一分辨率/SPS，可完整解码。验收只要求「重建后仍能继续写出可完整解码的文件」；产品实现会在分辨率变化时重配编码器并请求关键帧（spec §3.2）。
- 本机没有触发 `GraphicsCaptureItem::Closed`：分辨率切换期间采集项没有被关闭，「帧尺寸变化 → 重建」路径被真实触发。`ItemClosed → CaptureError::ItemClosed` 只有单元测试覆盖（真实关闭 item 需要关闭被采集的显示器/窗口，本机没有稳定复现手段）。

## 结论

**功能（spec §8 M1）：通过。** 20 秒录制的裸 H.264 文件可被 ffmpeg 完整解码（1200/1200 帧，0 error），ffplay 连续播放 8 秒无错误退出；重建冒烟文件（1560 帧）同样完整解码。

**性能（spec §7.1）：**

| 指标 | 目标 | 1920×1080@60（spec 分辨率） | 1920×1200@60（本机原生） | 判定 |
| --- | --- | --- | --- | --- |
| 受控端 CPU | < 15% | **12.4–13.1%（均值 12.7%）** | **16.0–19.4%（均值 17.7%）** | 1080p 达标；1200p 超预算（已知问题 1） |
| GPU 编码+转换 | < 25% | 23.8–28.7%（均值 26.1%） | 25.6–27.9%（均值 26.5%） | 边界，部分样本略超（已知问题 2） |
| 1080p60 稳定性 | 60fps | 59.87–60.02fps，1200/1200 帧，0 解码错误 | 59.93–60.01fps，1200/1200 帧，0 解码错误 | 达标 |
| 平均码率 | 4–8Mbps | 7.58–7.60Mbps | 7.59–7.60Mbps | 达标 |

关键区分：**超 CPU 预算的是 1920×1200（比 1080p 多 11% 像素），spec 指定的 1080p60 实测在预算内（12.7% < 15%）**。但 1920×1200 是这台机器的原生分辨率，M1 实际录制就是它，因此仍按已知问题记录，没有修改 spec 阈值、也没有用 1080p 数字冒充 1200p。

## 已知问题

### 1. CPU 超预算：1920×1200@60fps 为 16.0–19.4%，目标 < 15%

**排除项（有数据）：**

- **不是软件编码回退**：编码器是 `Intel® Quick Sync Video H.264 Encoder MFT`（hardware=true）；PDH 显示本进程媒体引擎（WDDM 名为 `VideoDecode`）忙时 18.6–20.4%（60fps），30fps 时降到 10.8%，与编码帧数线性相关。QSV 确实在 GPU 上执行。
- **不是 drain 自旋/忙等**：drain p50 ≈14.0ms 是阻塞在 `IMediaEventGenerator::GetEvent` 里的等待；30fps 下 drain p50 仍 ≈15.0ms（与帧率无关），等待线程不产生 CPU 占用。60fps 实测 59.93–60.01fps，没有因等待掉帧。
- **不是热路径日志/写盘**：热路径无日志；码流只有 7.6Mbps（约 1MB/s），且经 1MiB 缓冲批量写。

**最可能的主因**：串行管线里每帧约 2–3ms 的固定 CPU 开销（60fps 下占 17.7%，30fps 下每帧仍是 ~3ms）。按嫌疑排序：

1. **每帧新建 `IMFSample` + `MFDXGISurfaceBuffer`**：转换器输入、转换器输出、编码器输入各一个，60fps 下约 180 个 COM 对象/秒。这是已知项，也是最大的一块固定开销。
2. **同步 MFT 的逐帧提交/取回**：转换器每帧 `Flush` + `ProcessInput`/`ProcessOutput`；编码器每帧 `ProcessInput`/`ProcessOutput` 加码流的 `Lock`/拷贝/`Unlock`。
3. **采集回调每帧 `CopyResource` 提交 + 纹理池加锁 + 发布**（只在 fresh 帧上发生；静止桌面时 CPU 降到 10.3%）。
4. **采集线程与转换器共用同一个 D3D11 立即上下文且未显式串行化**（已知项）：立即上下文不是线程安全的，运行时会做内部串行化，可能带来额外提交开销；本轮没有单独量化它，因此不把它列为主因。

**已做的验证实验**：同一屏幕活动下把目标帧率从 60 降到 30，CPU 17.7% → 9.5%，每帧 CPU 2.95ms → 3.17ms。CPU 随编码帧数近似线性、每帧常数不变 → 瓶颈是每帧固定的 CPU 工作，而不是 GPU 等待或轮询。

**下一步可验证实验（本轮未执行）**：给转换器输入/输出与编码器输入做 `IMFSample` 池化——纹理是固定的（采集侧纹理池 + 单张 NV12 输出纹理），sample 可以复用，只需重设时间戳/长度。预期每帧 CPU 降低 0.3–0.6ms，60fps 总 CPU 从 17.7% 降到 13–15%。若降幅达不到预期，再验证立即上下文串行化（转换/编码使用独立 context，或把三段串到同一线程）的开销。

### 2. GPU「编码+转换」处于边界、部分样本略超：23.8–28.7%（目标 < 25%）

按 spec 字面的「编码 + 转换」两个引擎求和：1080p 三次为 23.8 / 28.7 / 25.7%（均值 26.1%），1200p 三次为 27.9 / 25.9 / 25.6%（均值 26.5%）；1080p 有 2 次、1200p 有 3 次超过 25%，超幅 0.6–3.7 个点。初判原因：

- 该口径是「引擎忙时合计」，对 GPU 动态调频敏感：静止桌面时 GPU 降频，同样工作量的忙时占比反而更高（1200p 静止 27.3%，活动 26.5%）。
- 1920×1200 比 1080p 多 11% 像素；转换引擎 5.5–7.5% 随 fresh 帧率变化。
- `3D` 引擎（WGC 拷贝/呈现）1–6% 未计入「编码+转换」。

下一步：用 GPUView/WPR 或 QSV 自身统计校准引擎归属与 DVFS 影响；若 25% 确实是两个引擎之和的口径，需要把每帧引擎忙时再降 1–4 个点（例如转换改用 QSV VPP 会话，或减少 fresh 帧的转换开销）。本轮不放宽阈值。

### 3. 主屏被枚举为 `virtual=true`（不阻塞，待修）

`\\.\DISPLAY5` 的 adapter 友好名命中 GameViewer 虚拟适配器，但 DXGI LUID 指向 Intel UHD；Task 1 的虚拟屏启发式在本机误判。当前不影响验收（主屏优先），建议后续以 DXGI output 所属适配器名称作为权威来源。

## 本次验收未覆盖的内容

1. **光标轨迹（M3）**：`SetIsCursorCaptureEnabled(false)`，录制画面不含光标；光标位置/形状采集与控端叠加完全未实现、未验证。
2. **多显示器同时采集**：只验证单显示器；显示器热插拔、跨适配器移动等拓扑变化未验证。
3. **HDR**：只走 SDR BGRA8→NV12；HDR / 10bit / 色调映射未验证。
4. **全屏独占游戏**：WGC 对独占全屏的行为、DXGI Desktop Duplication 回退（spec 中为 P1）未验证。
5. **软件编码回退**：本机 QSV 可用，软件 MFT 路径与「已降级」上报未触发。
6. **重建路径的自动化测试边界**：状态机有 8 个纯逻辑测试；真实 WGC 拆除/重开只能在真实桌面做手动冒烟。本次只验证两次分辨率切换（1600×900 ↔ 1920×1200），未覆盖休眠唤醒、驱动重置、显示器热插拔；`ItemClosed` 只有单元测试覆盖。
7. **端到端网络延迟**：M1 不涉及网络，本报告的 e2e 是「采集→写盘」的本地管线耗时（p50 ≈15.3ms，被 QSV 固定输出延迟占主导），不是 spec §7.1 的跨机端到端延迟。
8. **长稳与内存**：只跑 20 秒量级；spec §7.3 的 8 小时 RSS 曲线未验证。
9. **ffplay 主观观感**：本 agent 无法目视判断画质；可播放性用 ffmpeg 完整解码（0 error）+ ffplay 播放 8 秒无错误退出证明，实际观感需要人工确认。

## 附：产物与复现

- 原始产物（不入库；`.superpowers/` 与 `*.h264` 都在 `.gitignore` 里）：
  `.superpowers/sdd/2026-12-04-reachly-m1-capture-encode/artifacts/`
  —— 3 个 `.h264`（主验收、1080p 对照、重建冒烟）、全部测量日志、抽帧 PNG、环境信息。
- 测量脚本：同目录 `scripts/screen-activity.ps1`（ffplay 变化源）、`scripts/switch-display.ps1`（P/Invoke `ChangeDisplaySettingsExW` 切分辨率）。
- 测量注意：屏幕变化源用的是独立进程，它的 CPU/GPU 不计入被测进程；但会推高「系统级 GPU」数字，引用系统级数字时需剔除。
