//! `reachly-capture-bench`：把 WGC 采集 → BGRA→NV12 转换 → H.264 MFT 编码 → Annex-B 落盘
//! 串成一条真实管线，是 M1 的验收工具（录出能被 `ffplay` 播放的 `.h264`）。
//!
//! # 帧节奏
//!
//! WGC 是**变化驱动**的：静止桌面时 `CaptureSource::next_frame` 会持续返回 `Ok(None)`。
//! 为得到恒定帧率的可播放文件，本 bench 以目标帧周期为节拍器，每个周期最多取一帧新画面；
//! 取不到就复用上一帧转换出的 NV12 纹理再喂一次编码器（编码器自己按帧序号生成 60fps 时间戳）。
//!
//! # 设备归属
//!
//! WGC 的帧纹理由采集线程自己创建的 D3D11 设备产出，编码链路（VideoProcessorMFT + H.264 MFT）
//! 必须绑在**同一块设备**的 DXGI device manager 上，否则纹理无法直接进编码器。因此本 bench
//! 不另外建设备，而是从第一帧纹理反查采集设备及其立即上下文。

use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use reachly_capture_win::display::{Display, enumerate_displays, init_process_dpi_awareness};
use reachly_capture_win::{CaptureSource, Frame};
use reachly_encode_win::annexb::split_nal_units;
use reachly_encode_win::{
    ColorConverter, DeviceManager, EncodedSample, Encoder, EncoderConfig, create_nv12_texture,
};
use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, FILETIME, HANDLE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};
use windows::Win32::System::Performance::{
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE,
    PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA, PdhAddEnglishCounterW, PdhCloseQuery,
    PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, GetCurrentProcess,
    GetProcessTimes, INFINITE, SetWaitableTimer, TIMER_ALL_ACCESS, WaitForSingleObject,
};
use windows::core::PCWSTR;

/// 默认采集的显示器索引（`enumerate_displays` 已把主屏排在 0）。
const DEFAULT_DISPLAY: usize = 0;
const DEFAULT_SECONDS: u32 = 20;
const DEFAULT_FPS: u32 = 60;
const DEFAULT_BITRATE_BPS: u32 = 8_000_000;
const DEFAULT_OUT: &str = "bench.h264";
/// `--stats` 的打印间隔。
const STATS_INTERVAL: Duration = Duration::from_secs(5);
/// 至少拿到一帧才真正开始；超时即报错退出，不挂着。
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(1);
/// 写文件的缓冲大小：码流按批写入，1MiB 缓冲让 flush 次数与 CPU 开销都保持很低。
const WRITE_BUFFER_BYTES: usize = 1024 * 1024;
/// 一个关键帧间隔（秒）。60fps 下 gop=120，即 2 秒一个 IDR。
const GOP_SECONDS: u32 = 2;

/// 命令行参数。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Options {
    display: usize,
    seconds: u32,
    fps: u32,
    bitrate_bps: u32,
    out: PathBuf,
    stats: bool,
}

/// 解析 `--flag value` 形式的命令行参数。
fn parse_options<I>(args: I) -> Result<Options, String>
where
    I: IntoIterator<Item = String>,
{
    let mut options = Options {
        display: DEFAULT_DISPLAY,
        seconds: DEFAULT_SECONDS,
        fps: DEFAULT_FPS,
        bitrate_bps: DEFAULT_BITRATE_BPS,
        out: PathBuf::from(DEFAULT_OUT),
        stats: false,
    };

    let mut args = args.into_iter();
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--display" => options.display = parse_argument(&mut args, "--display")?,
            "--seconds" => options.seconds = parse_argument(&mut args, "--seconds")?,
            "--fps" => options.fps = parse_argument(&mut args, "--fps")?,
            "--bitrate" => options.bitrate_bps = parse_argument(&mut args, "--bitrate")?,
            "--out" => options.out = PathBuf::from(next_argument(&mut args, "--out")?),
            "--stats" => options.stats = true,
            other => return Err(format!("unknown argument `{other}`")),
        }
    }

    if options.seconds == 0 {
        return Err("--seconds must be greater than zero".to_string());
    }
    if options.fps == 0 {
        return Err("--fps must be greater than zero".to_string());
    }
    if options.bitrate_bps == 0 {
        return Err("--bitrate must be greater than zero".to_string());
    }
    if options.out.as_os_str().is_empty() {
        return Err("--out must not be empty".to_string());
    }
    Ok(options)
}

fn next_argument<I>(args: &mut I, flag: &str) -> Result<String, String>
where
    I: Iterator<Item = String>,
{
    args.next()
        .ok_or_else(|| format!("missing value for `{flag}`"))
}

fn parse_argument<T, I>(args: &mut I, flag: &str) -> Result<T, String>
where
    T: std::str::FromStr,
    I: Iterator<Item = String>,
{
    let value = next_argument(args, flag)?;
    value
        .parse::<T>()
        .map_err(|_| format!("invalid value `{value}` for `{flag}`"))
}

/// 总目标帧数：`seconds * fps`。
fn frame_count(seconds: u32, fps: u32) -> u64 {
    u64::from(seconds) * u64::from(fps)
}

/// 第 `index` 帧相对起点的理想偏移（按整数纳秒累加，避免浮点漂移）。
fn frame_offset(period: Duration, index: u64) -> Duration {
    period.saturating_mul(u32::try_from(index).unwrap_or(u32::MAX))
}

/// 一组耗时样本（微秒），只保留内存中的数字，热路径不打日志。
#[derive(Debug, Default)]
struct LatencyStats {
    micros: Vec<u32>,
}

impl LatencyStats {
    /// 记录一次耗时。
    fn record(&mut self, elapsed: Duration) {
        let micros = elapsed.as_micros().min(u128::from(u32::MAX)) as u32;
        self.micros.push(micros);
    }

    /// 最近秩（nearest-rank）百分位；空样本返回 `None`。
    fn percentile(&self, percent: u32) -> Option<u32> {
        if self.micros.is_empty() {
            return None;
        }
        let mut sorted = self.micros.clone();
        sorted.sort_unstable();
        let sample_count = sorted.len() as u64;
        let rank = (u64::from(percent) * sample_count).div_ceil(100).max(1);
        sorted.get(rank.saturating_sub(1) as usize).copied()
    }

    fn len(&self) -> usize {
        self.micros.len()
    }
}

/// 进程 CPU 占用百分比：`cpu_used / wall_elapsed * 100`（多核可超过 100%）。
fn cpu_percent(previous_100ns: u64, current_100ns: u64, wall: Duration) -> f64 {
    let wall_100ns = wall.as_secs_f64() * 10_000_000.0;
    if wall_100ns <= 0.0 {
        return 0.0;
    }
    let used_100ns = current_100ns.saturating_sub(previous_100ns) as f64;
    used_100ns / wall_100ns * 100.0
}

/// 一次 GPU 采样：本进程与全系统的 GPU 引擎占用合计，以及本进程按引擎类型的拆分。
///
/// PDH 的 `\GPU Engine(*)\Utilization Percentage` 每个实例对应「某个进程的某个 GPU 引擎」，
/// 值是采样窗口内该引擎的忙碌时间百分比。把本进程所有引擎实例相加，就是 spec §7.1 里
/// 「受控端 GPU（编码 + 转换）占用」的度量方式；全系统合计包含其它应用，只作为环境参照。
/// 这个和可以超过 100%（多个引擎并行忙碌），不是「GPU 整体利用率」。
#[derive(Clone, Debug, Default)]
struct GpuSample {
    /// 本进程所有 GPU 引擎实例的 Utilization Percentage 之和。
    process: f64,
    /// 全系统所有实例之和。
    system: f64,
    /// 本进程的引擎类型拆分（`VideoProcessing` / `VideoEncode` / `3D` …）。
    process_by_engine: BTreeMap<String, f64>,
    /// 本次采样拿到的实例总数（全系统）。
    instances: u32,
}

/// 整个运行期间的 GPU 加权平均（权重是每个采样窗口的墙钟时长）。
#[derive(Debug, Default)]
struct GpuAccumulator {
    seconds: f64,
    process: f64,
    system: f64,
    engines: BTreeMap<String, f64>,
    samples: u32,
}

impl GpuAccumulator {
    fn record(&mut self, sample: &GpuSample, window: Duration) {
        let seconds = window.as_secs_f64().max(0.0);
        if seconds <= 0.0 {
            return;
        }
        self.seconds += seconds;
        self.process += sample.process * seconds;
        self.system += sample.system * seconds;
        for (engine, value) in &sample.process_by_engine {
            *self.engines.entry(engine.clone()).or_default() += value * seconds;
        }
        self.samples += 1;
    }

    fn mean(&self) -> Option<(f64, f64, BTreeMap<String, f64>)> {
        if self.seconds <= 0.0 || self.samples == 0 {
            return None;
        }
        let engines = self
            .engines
            .iter()
            .map(|(engine, weighted)| (engine.clone(), weighted / self.seconds))
            .collect();
        Some((
            self.process / self.seconds,
            self.system / self.seconds,
            engines,
        ))
    }
}

/// PDH 采样的生命周期管理：懒启动、单次失败后停止并如实报告原因。
struct GpuProbe {
    sampler: Option<GpuSampler>,
    unavailable: Option<String>,
    average: GpuAccumulator,
    last_sample_at: Duration,
    last: Option<GpuSample>,
}

impl GpuProbe {
    fn new() -> Self {
        Self {
            sampler: None,
            unavailable: None,
            average: GpuAccumulator::default(),
            last_sample_at: Duration::ZERO,
            last: None,
        }
    }

    /// 懒启动：等第一帧真正流过 GPU 管线后，本进程的 GPU 引擎实例才会出现在 PDH 的通配符
    /// 实例列表里；过早打开查询会永远看不到本进程。
    fn ensure_started(&mut self, now: Duration) {
        if self.sampler.is_some() || self.unavailable.is_some() {
            return;
        }
        match GpuSampler::new() {
            Ok(sampler) => {
                self.sampler = Some(sampler);
                self.last_sample_at = now;
            }
            Err(reason) => {
                println!("gpu            : measurement unavailable ({reason})");
                self.unavailable = Some(reason);
            }
        }
    }

    /// 采一次样并累加；失败时记录原因并停止采样（不编数字）。
    fn sample(&mut self, now: Duration) -> Option<GpuSample> {
        let sampler = self.sampler.as_mut()?;
        match sampler.sample() {
            Ok(sample) => {
                let window = now.saturating_sub(self.last_sample_at);
                self.average.record(&sample, window);
                self.last_sample_at = now;
                self.last = Some(sample.clone());
                Some(sample)
            }
            Err(reason) => {
                println!(
                    "gpu            : sampling failed ({reason}); further gpu numbers are unavailable"
                );
                self.unavailable = Some(reason);
                self.sampler = None;
                None
            }
        }
    }

    /// `--stats` 行里的简短 GPU 字段。
    fn stats_field(&self) -> String {
        match &self.last {
            Some(sample) => format!(
                "proc {:.1}%/system {:.1}% ({} engine instances)",
                sample.process, sample.system, sample.instances
            ),
            None => match &self.unavailable {
                Some(reason) => format!("unavailable: {reason}"),
                None => "starting".to_string(),
            },
        }
    }

    /// 汇总段落里的 GPU 行。
    fn summary_line(&self) -> String {
        let Some((process, system, engines)) = self.average.mean() else {
            return match &self.unavailable {
                Some(reason) => format!("measurement unavailable ({reason})"),
                None => "no sample (run too short)".to_string(),
            };
        };
        let engines: Vec<String> = engines
            .iter()
            .filter(|(_, value)| **value >= 0.05)
            .map(|(engine, value)| format!("{engine} {value:.1}%"))
            .collect();
        format!(
            "process {process:.1}% (sum over {} windows; engines: {}), system-wide {system:.1}%",
            self.average.samples,
            if engines.is_empty() {
                "<no active engine>".to_string()
            } else {
                engines.join(", ")
            }
        )
    }
}

/// PDH 查询：`\GPU Engine(*)\Utilization Percentage`，按实例名区分本进程 / 全系统。
struct GpuSampler {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
    /// PDH 的 GPU Engine 实例名里包含 `pid_<process id>_`，用它把本进程的实例挑出来。
    process_marker: String,
}

impl GpuSampler {
    fn new() -> Result<Self, String> {
        let path = wide_string(r"\GPU Engine(*)\Utilization Percentage");
        let mut query = PDH_HQUERY::default();
        // SAFETY: 本地查询句柄与 UTF-16 路径在调用期间有效；API 只写 out-parameter。
        let status = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) };
        if status != ERROR_SUCCESS.0 {
            return Err(format!("PdhOpenQueryW failed (status {status:#x})"));
        }
        let mut counter = PDH_HCOUNTER::default();
        // SAFETY: query 已打开，路径以 NUL 结尾且比调用活得久；API 只写 out-parameter。
        let status =
            unsafe { PdhAddEnglishCounterW(query, PCWSTR(path.as_ptr()), 0, &mut counter) };
        if status != ERROR_SUCCESS.0 {
            // SAFETY: query 是上面刚打开的句柄，这里只在失败路径关闭一次。
            unsafe { PdhCloseQuery(query) };
            return Err(format!(
                "PdhAddEnglishCounterW(GPU Engine) failed (status {status:#x}); the GPU Engine performance counter set may be missing or disabled on this system"
            ));
        }
        // 第一次采集只建立速率基线：百分比是「两次采集之间」的值。
        // SAFETY: query 是活句柄。
        let status = unsafe { PdhCollectQueryData(query) };
        if status != ERROR_SUCCESS.0 {
            // SAFETY: query 是上面刚打开的句柄，这里只在失败路径关闭一次。
            unsafe { PdhCloseQuery(query) };
            return Err(format!("PdhCollectQueryData failed (status {status:#x})"));
        }
        Ok(Self {
            query,
            counter,
            process_marker: format!("pid_{}_", std::process::id()),
        })
    }

    fn sample(&mut self) -> Result<GpuSample, String> {
        // SAFETY: query 是活句柄。
        let status = unsafe { PdhCollectQueryData(self.query) };
        if status != ERROR_SUCCESS.0 {
            return Err(format!("PdhCollectQueryData failed (status {status:#x})"));
        }

        // 先问需要的缓冲区大小，再按 item 数组分配（保证对齐；字符串跟在数组后面）。
        let mut buffer_size = 0u32;
        let mut item_count = 0u32;
        // SAFETY: 两个 out-parameter 都是本地变量；item 缓冲区传 None 表示只查询大小。
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut buffer_size,
                &mut item_count,
                None,
            )
        };
        if status != ERROR_SUCCESS.0 && status != PDH_MORE_DATA {
            return Err(format!(
                "PdhGetFormattedCounterArrayW(size) failed (status {status:#x})"
            ));
        }
        if buffer_size == 0 || item_count == 0 {
            // 计数器存在但当前没有实例：GPU 空闲，按 0 处理而不是错误。
            return Ok(GpuSample::default());
        }
        let item_size = std::mem::size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
        let capacity = (buffer_size as usize).div_ceil(item_size) + 1;
        let mut items = vec![PDH_FMT_COUNTERVALUE_ITEM_W::default(); capacity];
        // SAFETY: items 的字节数 >= PDH 要求的 buffer_size 且对齐正确；API 只写缓冲区。
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut buffer_size,
                &mut item_count,
                Some(items.as_mut_ptr()),
            )
        };
        if status != ERROR_SUCCESS.0 {
            return Err(format!(
                "PdhGetFormattedCounterArrayW(data) failed (status {status:#x})"
            ));
        }
        let item_count = (item_count as usize).min(items.len());

        let mut sample = GpuSample {
            instances: u32::try_from(item_count).unwrap_or(u32::MAX),
            ..GpuSample::default()
        };
        for item in &items[..item_count] {
            if item.FmtValue.CStatus != PDH_CSTATUS_VALID_DATA
                && item.FmtValue.CStatus != PDH_CSTATUS_NEW_DATA
            {
                continue;
            }
            // SAFETY: 请求的格式是 PDH_FMT_DOUBLE，union 里的 doubleValue 是有效解释。
            let value = unsafe { item.FmtValue.Anonymous.doubleValue };
            if !value.is_finite() || value < 0.0 {
                continue;
            }
            sample.system += value;
            // SAFETY: szName 是 PDH 写在缓冲区里的 NUL 结尾实例名，生命周期与 items 一致。
            let name = unsafe { item.szName.to_string() }.unwrap_or_default();
            if name.contains(&self.process_marker) {
                sample.process += value;
                *sample
                    .process_by_engine
                    .entry(engine_type(&name))
                    .or_default() += value;
            }
        }
        Ok(sample)
    }
}

impl Drop for GpuSampler {
    fn drop(&mut self) {
        // SAFETY: query 由本结构独占，PdhCloseQuery 会释放它以及它的计数器。
        unsafe { PdhCloseQuery(self.query) };
    }
}

/// 从 PDH 实例名里解析 GPU 引擎类型（`..._engtype_VideoEncode)` → `VideoEncode`）。
fn engine_type(instance: &str) -> String {
    let Some(start) = instance.rfind("engtype_") else {
        return "unknown".to_string();
    };
    let rest = &instance[start + "engtype_".len()..];
    let end = rest.find(')').unwrap_or(rest.len());
    let engine = rest[..end].trim();
    if engine.is_empty() {
        "other".to_string()
    } else {
        engine.to_string()
    }
}

/// Rust 字符串 → NUL 结尾的 UTF-16，供 Win32 宽字符 API 使用。
fn wide_string(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 把耗时样本格式化成 `p50=..us p95=..us (n=..)`。
fn format_latency(stats: &LatencyStats) -> String {
    match (stats.percentile(50), stats.percentile(95)) {
        (Some(p50), Some(p95)) => format!("p50={p50}us p95={p95}us (n={})", stats.len()),
        _ => "n/a".to_string(),
    }
}

/// 平均码率（Mbps），按给定墙钟时间折算。
fn bitrate_mbps(bytes: u64, elapsed: Duration) -> f64 {
    let seconds = elapsed.as_secs_f64();
    if seconds <= 0.0 {
        return 0.0;
    }
    bytes as f64 * 8.0 / seconds / 1_000_000.0
}

/// bench 的错误：始终带上失败的具体阶段，便于定位是枚举/设备/采集/转换/编码/写盘哪一步。
#[derive(Debug)]
struct BenchError {
    stage: &'static str,
    detail: String,
}

impl BenchError {
    fn new(stage: &'static str, error: impl fmt::Display) -> Self {
        Self {
            stage,
            detail: error.to_string(),
        }
    }

    fn plain(stage: &'static str, detail: impl Into<String>) -> Self {
        Self {
            stage,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for BenchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "[{}] {}", self.stage, self.detail)
    }
}

/// 给任意 `Result<T, E: Display>` 标上失败阶段。
trait Stage<T> {
    fn stage(self, stage: &'static str) -> Result<T, BenchError>;
}

impl<T, E: fmt::Display> Stage<T> for Result<T, E> {
    fn stage(self, stage: &'static str) -> Result<T, BenchError> {
        self.map_err(|error| BenchError::new(stage, error))
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("bench error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), BenchError> {
    // DPI 感知必须是进程启动的第一件事：晚于显示器枚举的话，150% 缩放下 `Display` 的宽高
    // 会是逻辑像素（1280x800），与 WGC 交付的物理像素帧尺寸对不上。
    init_process_dpi_awareness().stage("dpi awareness")?;
    init_logging();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args
        .iter()
        .any(|argument| argument == "--help" || argument == "-h")
    {
        print_usage();
        return Ok(());
    }
    let options = parse_options(args).map_err(|message| BenchError::plain("cli", message))?;

    // MFT 通过 COM 激活；主线程与采集线程都使用 MTA。
    windows::core::init_mta().stage("com (MTA)")?;

    // ---- 枚举与选屏 ----
    let displays = enumerate_displays().stage("enumerate displays")?;
    for (index, display) in displays.iter().enumerate() {
        println!(
            "display[{index}]: {} {}x{} primary={} virtual={}",
            display.name, display.width, display.height, display.is_primary, display.is_virtual
        );
    }
    let display = displays.get(options.display).ok_or_else(|| {
        BenchError::plain(
            "enumerate displays",
            format!(
                "--display {} is out of range: {} display(s) found",
                options.display,
                displays.len()
            ),
        )
    })?;

    let total_frames = frame_count(options.seconds, options.fps);
    println!(
        "target: {} s @ {} fps = {} frames, {} bps, out={}, stats={}",
        options.seconds,
        options.fps,
        total_frames,
        options.bitrate_bps,
        options.out.display(),
        options.stats
    );

    // ---- 先打开输出文件，把写盘错误挡在启动期 ----
    let file = File::create(&options.out).stage("open output")?;
    let mut writer = BufWriter::with_capacity(WRITE_BUFFER_BYTES, file);

    // ---- 启动 WGC 采集 ----
    let mut source = CaptureSource::start(display).stage("start capture")?;
    println!("capture: started on {}", display.name);
    let first_frame = wait_for_first_frame(&mut source)?;
    println!(
        "capture: first frame {}x{} qpc={}",
        first_frame.width, first_frame.height, first_frame.qpc_ticks
    );

    // ---- 用采集设备建转换器/编码器（同块设备，纹理零拷贝）----
    let mut pipeline = Pipeline::start(&first_frame, &options, display)?;
    let mut pending = Some(first_frame);

    let pacer = FramePacer::new(options.fps);
    let run_start = pacer.start;
    let cpu_start = ProcessCpu::now();
    let mut cpu_last = cpu_start;
    let mut last_stats_at = Duration::ZERO;
    let mut next_stats_at = STATS_INTERVAL;

    let mut bytes_written = 0u64;
    let mut samples_written = 0u64;
    let mut fresh_frames = 0u64;
    let mut repeated_frames = 0u64;
    let mut convert_stats = LatencyStats::default();
    let mut push_stats = LatencyStats::default();
    let mut drain_stats = LatencyStats::default();
    let mut e2e_stats = LatencyStats::default();
    let mut first_sample_reported = false;
    let mut gpu = GpuProbe::new();

    for index in 0..total_frames {
        // 目标是「每个周期最多一帧」：先按目标节拍等到本帧的发送时刻。
        pacer.wait_until(index);

        // 端到端耗时的起点：本次尝试取帧的时刻（取到帧才算一次有效样本）。
        let fetch_started = Instant::now();
        // 取本周期最新一帧；积压的旧帧直接丢弃（drop 即把纹理还给帧池）。
        while let Some(frame) = source.next_frame().stage("capture (next_frame)")? {
            pending = Some(frame);
        }

        let (samples, e2e_started) = match pending.take() {
            Some(frame) => {
                let convert_started = Instant::now();
                pipeline.convert(&frame)?;
                convert_stats.record(convert_started.elapsed());
                fresh_frames += 1;
                pipeline.last_qpc = frame.qpc_ticks;
                let samples =
                    pipeline.encode(frame.qpc_ticks, &mut push_stats, &mut drain_stats)?;
                (samples, Some(fetch_started))
            }
            // 本周期画面没有变化：把上一帧的 NV12 纹理再编码一次，并让编码器按 1/fps 推进时间戳。
            None => {
                repeated_frames += 1;
                (
                    pipeline.encode(pipeline.last_qpc, &mut push_stats, &mut drain_stats)?,
                    None,
                )
            }
        };

        for sample in &samples {
            writer.write_all(&sample.data).stage("write output")?;
            bytes_written += sample.data.len() as u64;
            samples_written += 1;
            if !first_sample_reported {
                report_first_sample(sample);
                first_sample_reported = true;
            }
        }
        // 端到端耗时：从取到这一帧到它的码流写完文件。
        if let Some(started) = e2e_started {
            e2e_stats.record(started.elapsed());
        }
        // 至少有一帧真正流过 GPU 管线后再开 PDH 查询，保证本进程的引擎实例已经在通配符列表里。
        if samples_written > 0 {
            gpu.ensure_started(run_start.elapsed());
        }

        if options.stats {
            let elapsed = run_start.elapsed();
            if elapsed >= next_stats_at {
                let window = elapsed.saturating_sub(last_stats_at);
                let cpu_now = ProcessCpu::now();
                let cpu = match (cpu_last, cpu_now) {
                    (Some(previous), Some(current)) => {
                        format!(
                            "{:.1}%",
                            cpu_percent(previous.total_100ns, current.total_100ns, window)
                        )
                    }
                    _ => "n/a".to_string(),
                };
                cpu_last = cpu_now;
                last_stats_at = elapsed;
                next_stats_at += STATS_INTERVAL;
                gpu.sample(elapsed);
                println!(
                    "[stats t={:.1}s] frames={} (fresh={fresh_frames}, repeated={repeated_frames}) samples={samples_written} bytes={bytes_written} ({:.2} Mbps) cpu={cpu} gpu={} convert={} push={} drain={} e2e={}",
                    elapsed.as_secs_f64(),
                    index + 1,
                    bitrate_mbps(bytes_written, elapsed),
                    gpu.stats_field(),
                    format_latency(&convert_stats),
                    format_latency(&push_stats),
                    format_latency(&drain_stats),
                    format_latency(&e2e_stats),
                );
            }
        }
    }

    // ---- 收尾：DRAIN 编码器 → 写完尾部码流 → flush + fsync ----
    let wall = run_start.elapsed();
    let cpu_end = ProcessCpu::now();
    // 最后一次 GPU 采样覆盖剩余窗口，让汇总的平均值覆盖整个运行期间。
    gpu.sample(wall);
    let tail = pipeline.flush()?;
    for sample in &tail {
        writer.write_all(&sample.data).stage("write output")?;
        bytes_written += sample.data.len() as u64;
        samples_written += 1;
        if !first_sample_reported {
            report_first_sample(sample);
            first_sample_reported = true;
        }
    }
    writer.flush().stage("flush output")?;
    writer.get_ref().sync_all().stage("flush output")?;
    let file_bytes = std::fs::metadata(&options.out).stage("flush output")?.len();

    // ---- 汇总 ----
    let actual_fps = if wall.is_zero() {
        0.0
    } else {
        (fresh_frames + repeated_frames) as f64 / wall.as_secs_f64()
    };
    let cpu_total = match (cpu_start, cpu_end) {
        (Some(previous), Some(current)) => {
            format!(
                "{:.1}%",
                cpu_percent(previous.total_100ns, current.total_100ns, wall)
            )
        }
        _ => "n/a".to_string(),
    };
    let capture_stats = source.stats();

    println!();
    println!("==== capture_bench summary ====");
    println!(
        "display        : {} {}x{} primary={}",
        display.name, display.width, display.height, display.is_primary
    );
    println!(
        "target         : {} s @ {} fps = {} frames",
        options.seconds, options.fps, total_frames
    );
    println!(
        "pushed frames  : {} (fresh {}, repeated {})",
        fresh_frames + repeated_frames,
        fresh_frames,
        repeated_frames
    );
    println!(
        "encoded samples: {} (flush tail {})",
        samples_written,
        tail.len()
    );
    println!("wall time      : {:.3} s", wall.as_secs_f64());
    println!("actual fps     : {actual_fps:.2}");
    println!(
        "output         : {} ({} bytes = {:.2} MiB, average {:.2} Mbps)",
        options.out.display(),
        file_bytes,
        file_bytes as f64 / (1024.0 * 1024.0),
        bitrate_mbps(file_bytes, wall)
    );
    println!("encoder        : {}", pipeline.encoder.name());
    println!("process cpu    : {cpu_total}");
    println!("gpu            : {}", gpu.summary_line());
    println!("convert        : {}", format_latency(&convert_stats));
    println!("push_frame     : {}", format_latency(&push_stats));
    println!("drain          : {}", format_latency(&drain_stats));
    println!(
        "e2e (fresh)    : {} (next_frame -> bytes written)",
        format_latency(&e2e_stats)
    );
    println!(
        "capture        : arrived={} empty_gets={} published={} copy_errors={} rebuilds={}",
        capture_stats.arrived,
        capture_stats.empty_gets,
        capture_stats.published,
        capture_stats.copy_errors,
        capture_stats.rebuilds
    );
    if bytes_written != file_bytes {
        println!("warning        : tracked {bytes_written} bytes but file is {file_bytes} bytes");
    }
    Ok(())
}

/// 安装 `tracing` subscriber：采集层的重建/错误日志是验收证据，必须能在标准输出里看到。
///
/// 默认级别 `info`（重建与告警都在这一级）；`RUST_LOG=reachly_capture_win=debug` 可看到
/// WGC 会话级细节。热路径不做逐帧日志，所以这里不会拖慢 bench。
fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

/// 最多等 1 秒拿到首帧；WGC 是变化驱动的，但首帧通常立即到达，等不到说明目标屏/会话有问题。
fn wait_for_first_frame(source: &mut CaptureSource) -> Result<Frame, BenchError> {
    let started = Instant::now();
    loop {
        if let Some(frame) = source.next_frame().stage("capture (next_frame)")? {
            return Ok(frame);
        }
        if started.elapsed() >= FIRST_FRAME_TIMEOUT {
            return Err(BenchError::plain(
                "start capture",
                format!(
                    "WGC delivered no frame within {} ms. Capture is change-driven, but the first frame normally arrives immediately; check that --display points at an interactive desktop monitor and that the session is not locked.",
                    FIRST_FRAME_TIMEOUT.as_millis()
                ),
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn report_first_sample(sample: &EncodedSample) {
    let nals = split_nal_units(&sample.data);
    let nal_types: Vec<u8> = nals.iter().map(|nal| nal[0] & 0x1f).collect();
    let has_sps = nal_types.contains(&7);
    let has_pps = nal_types.contains(&8);
    let has_idr = nal_types.contains(&5);
    let head: Vec<String> = sample
        .data
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    println!(
        "first sample: {} bytes, nal types {:?} (sps={has_sps}, pps={has_pps}, idr={has_idr}), head=[{}]",
        sample.data.len(),
        nal_types,
        head.join(" ")
    );
    if !has_sps || !has_pps {
        println!(
            "warning: first sample does not carry SPS+PPS; the file may not start playing from byte 0"
        );
    }
}

fn print_usage() {
    println!("Usage: reachly-capture-bench [options]");
    println!();
    println!(
        "  --display <index>   monitor index as printed by the enumeration (default {DEFAULT_DISPLAY})"
    );
    println!("  --seconds <n>       capture duration in seconds (default {DEFAULT_SECONDS})");
    println!("  --fps <n>           padded output frame rate (default {DEFAULT_FPS})");
    println!(
        "  --bitrate <bps>     encoder bitrate target in bits/s (default {DEFAULT_BITRATE_BPS})"
    );
    println!("  --out <path>        Annex-B output file (default {DEFAULT_OUT})");
    println!(
        "  --stats             print every 5 s: CPU%, GPU% (PDH), convert/push/drain/e2e p50/p95"
    );
}

/// 用高分辨率 waitable timer 做帧节拍。
///
/// `std::thread::sleep` 在默认系统定时器分辨率（15.6ms）下会把 60fps 的 16.7ms 周期睡成
/// ~31ms，帧率直接掉到 ~30fps；`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`（Win10 1803+）可把
/// 误差压到亚毫秒，且不需要像 `timeBeginPeriod` 那样改全局定时器状态。
struct FramePacer {
    start: Instant,
    period: Duration,
    timer: Option<WaitableTimer>,
}

impl FramePacer {
    fn new(fps: u32) -> Self {
        let period = Duration::from_nanos(1_000_000_000 / u64::from(fps));
        Self {
            start: Instant::now(),
            period,
            timer: WaitableTimer::new(),
        }
    }

    /// 阻塞到第 `index` 帧的目标时刻；期间不做忙等（timer 没创建成功时退化为短 sleep）。
    fn wait_until(&self, index: u64) {
        let deadline = self.start + frame_offset(self.period, index);
        loop {
            let now = Instant::now();
            let Some(remaining) = deadline.checked_duration_since(now) else {
                return;
            };
            if remaining.is_zero() {
                return;
            }
            match &self.timer {
                Some(timer) => timer.wait(remaining),
                None => std::thread::sleep(remaining.min(Duration::from_millis(4))),
            }
        }
    }
}

/// 高分辨率可等待定时器（RAII 关闭句柄）。
struct WaitableTimer(HANDLE);

impl WaitableTimer {
    fn new() -> Option<Self> {
        // SAFETY: CreateWaitableTimerExW 只创建内核对象；无名字、默认安全属性，返回的 HANDLE
        // 由本结构体独占并在 Drop 中 CloseHandle。
        unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }
        .ok()
        .map(Self)
    }

    fn wait(&self, duration: Duration) {
        // SetWaitableTimer 的相对到期时间单位是 100ns，负值表示「从现在起」。
        let hundred_ns = i64::try_from(duration.as_nanos().div_ceil(100))
            .unwrap_or(i64::MAX)
            .max(1);
        let due = -hundred_ns;
        // SAFETY: self.0 是仍存活的 timer 句柄；due 是本地栈变量的指针，调用期间有效；
        // 无 APC、无周期、不唤醒挂起系统。
        let scheduled = unsafe { SetWaitableTimer(self.0, &raw const due, 0, None, None, false) };
        if scheduled.is_ok() {
            // SAFETY: 同一个 timer 句柄；INFINITE 表示阻塞到定时器到期，不忙等。
            let _ = unsafe { WaitForSingleObject(self.0, INFINITE) };
        } else {
            std::thread::sleep(duration);
        }
    }
}

impl Drop for WaitableTimer {
    fn drop(&mut self) {
        // SAFETY: 句柄由 CreateWaitableTimerExW 创建，且只在这里关闭一次。
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// 进程累计 CPU 时间（kernel + user，单位 100ns）。
#[derive(Clone, Copy)]
struct ProcessCpu {
    total_100ns: u64,
}

impl ProcessCpu {
    fn now() -> Option<Self> {
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: GetCurrentProcess 返回伪句柄（无需关闭）；四个 out-parameter 都是本地栈变量，
        // 调用期间有效。失败时返回 None，不影响主流程。
        let result = unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &raw mut creation,
                &raw mut exit,
                &raw mut kernel,
                &raw mut user,
            )
        };
        result.ok()?;
        Some(Self {
            total_100ns: filetime_ticks(kernel).saturating_add(filetime_ticks(user)),
        })
    }
}

fn filetime_ticks(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

/// 采集纹理 → NV12 → H.264 的 GPU 管线。
struct Pipeline {
    converter: ColorConverter,
    encoder: Encoder,
    nv12: ID3D11Texture2D,
    /// 转换器与编码器共用的 DXGI device manager；重建转换器时复用它。
    manager: DeviceManager,
    /// 编码输出的固定尺寸（第一次采集到的帧尺寸）。重建后仍保持该分辨率。
    width: u32,
    height: u32,
    /// 当前转换器接受的源尺寸；采集重建后可能变化。
    source_width: u32,
    source_height: u32,
    /// 最近一帧采集时刻的 QPC，补帧时原样透传给编码器（不影响 MF 时间戳）。
    last_qpc: i64,
    // 设备与立即上下文必须由我们持有到 MFT 之后：MFT 只保存 manager 指针，这里保守地
    // 让设备引用比转换器/编码器活得更久（字段按声明顺序 drop，设备在最后）。
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}

impl Pipeline {
    fn start(frame: &Frame, options: &Options, expected: &Display) -> Result<Self, BenchError> {
        let width = frame.width;
        let height = frame.height;
        if width != expected.width || height != expected.height {
            println!(
                "warning: WGC frame is {}x{} but display {} reports {}x{}; encoding at the frame size. \
                 A mismatch usually means the process is not per-monitor DPI aware.",
                width, height, expected.name, expected.width, expected.height
            );
        }

        // SAFETY: frame.texture 是活纹理；GetDevice 返回一个新的设备引用。
        let device = unsafe { frame.texture.GetDevice() }.stage("build device")?;
        // SAFETY: device 是活设备；GetImmediateContext 返回一个新的立即上下文引用。
        let context = unsafe { device.GetImmediateContext() }.stage("build device")?;
        let manager = DeviceManager::new(&device).stage("build device")?;

        let converter = ColorConverter::with_device_manager(
            &manager, &device, &context, width, height, width, height,
        )
        .stage("create color converter")?;

        let config = EncoderConfig {
            width,
            height,
            fps: options.fps,
            bitrate_bps: options.bitrate_bps,
            gop_frames: options.fps.saturating_mul(GOP_SECONDS).max(1),
            low_latency: true,
        };
        let (encoder, capabilities) =
            Encoder::with_device_manager(config, &manager, &device, &context)
                .stage("create encoder")?;
        let nv12 = create_nv12_texture(&device, width, height).stage("create nv12 texture")?;

        println!(
            "pipeline: {width}x{height} NV12, encoder={} (backend={}, hardware_available={}), config={}x{} @ {} fps, {} bps, gop={} frames, low_latency=true",
            encoder.name(),
            capabilities.chosen.as_str(),
            capabilities.hardware_available,
            config.width,
            config.height,
            config.fps,
            config.bitrate_bps,
            config.gop_frames
        );
        if !encoder.unsupported_settings().is_empty() {
            println!(
                "pipeline: encoder rejected optional settings (kept running): {:?}",
                encoder.unsupported_settings()
            );
        }

        Ok(Self {
            converter,
            encoder,
            nv12,
            manager,
            width,
            height,
            source_width: width,
            source_height: height,
            last_qpc: 0,
            device,
            context,
        })
    }

    /// 把一帧 BGRA 转成 NV12。
    ///
    /// 采集层因为分辨率变化重建后，帧的源尺寸可能变化；这里保持**编码分辨率不变**，只重建
    /// 转换器并把新尺寸的源喂进去。这样同一次录制里 SPS/分辨率恒定，文件仍能被完整解码。
    /// （实测本机的 VideoProcessorMFT 不会把新尺寸缩放到旧画布，未覆盖区域是黑边——验收工具
    /// 只需要证明「重建后还能继续写出可完整解码的文件」，产品实现会在分辨率变化时重配编码器。）
    fn convert(&mut self, frame: &Frame) -> Result<(), BenchError> {
        if frame.width != self.source_width || frame.height != self.source_height {
            println!(
                "pipeline: WGC frame size changed {}x{} -> {}x{}; rebuilding the color converter (output stays {}x{})",
                self.source_width,
                self.source_height,
                frame.width,
                frame.height,
                self.width,
                self.height
            );
            self.converter = ColorConverter::with_device_manager(
                &self.manager,
                &self.device,
                &self.context,
                frame.width,
                frame.height,
                self.width,
                self.height,
            )
            .stage("rebuild color converter")?;
            self.source_width = frame.width;
            self.source_height = frame.height;
        }
        self.converter
            .convert(&frame.texture, &self.nv12)
            .stage("convert (bgra->nv12)")
    }

    fn encode(
        &mut self,
        qpc_ticks: i64,
        push_stats: &mut LatencyStats,
        drain_stats: &mut LatencyStats,
    ) -> Result<Vec<EncodedSample>, BenchError> {
        let push_started = Instant::now();
        self.encoder
            .push_frame(&self.nv12, qpc_ticks)
            .stage("encode (push_frame)")?;
        push_stats.record(push_started.elapsed());

        let drain_started = Instant::now();
        let samples = self.encoder.drain().stage("encode (drain)")?;
        drain_stats.record(drain_started.elapsed());
        Ok(samples)
    }

    fn flush(&mut self) -> Result<Vec<EncodedSample>, BenchError> {
        self.encoder.flush().stage("encode (flush)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn cli_defaults_match_the_brief() {
        let options = parse_options(args(&[])).expect("empty args must use defaults");
        assert_eq!(
            options,
            Options {
                display: 0,
                seconds: 20,
                fps: 60,
                bitrate_bps: 8_000_000,
                out: PathBuf::from("bench.h264"),
                stats: false,
            }
        );
        assert_eq!(DEFAULT_DISPLAY, options.display);
        assert_eq!(DEFAULT_SECONDS, options.seconds);
        assert_eq!(DEFAULT_FPS, options.fps);
        assert_eq!(DEFAULT_BITRATE_BPS, options.bitrate_bps);
        assert_eq!(DEFAULT_OUT, options.out.to_string_lossy());
    }

    #[test]
    fn cli_parses_every_option() {
        let options = parse_options(args(&[
            "--display",
            "1",
            "--seconds",
            "3",
            "--fps",
            "30",
            "--bitrate",
            "4000000",
            "--out",
            "out.h264",
            "--stats",
        ]))
        .expect("all options must parse");
        assert_eq!(
            options,
            Options {
                display: 1,
                seconds: 3,
                fps: 30,
                bitrate_bps: 4_000_000,
                out: PathBuf::from("out.h264"),
                stats: true,
            }
        );
    }

    #[test]
    fn cli_rejects_missing_values_unknown_flags_and_invalid_numbers() {
        let missing = parse_options(args(&["--out"])).expect_err("missing value");
        assert!(missing.contains("missing value"), "got: {missing}");

        let unknown = parse_options(args(&["--bogus", "1"])).expect_err("unknown flag");
        assert!(unknown.contains("unknown argument"), "got: {unknown}");

        let invalid = parse_options(args(&["--fps", "sixty"])).expect_err("invalid number");
        assert!(invalid.contains("invalid value"), "got: {invalid}");
    }

    #[test]
    fn cli_rejects_zero_seconds_fps_and_bitrate() {
        for bad in [
            args(&["--seconds", "0"]),
            args(&["--fps", "0"]),
            args(&["--bitrate", "0"]),
        ] {
            let error = parse_options(bad.clone()).expect_err("zero values must be rejected");
            assert!(
                error.contains("greater than zero"),
                "args {bad:?} produced: {error}"
            );
        }
    }

    #[test]
    fn frame_count_is_seconds_times_fps() {
        assert_eq!(frame_count(20, 60), 1_200);
        assert_eq!(frame_count(0, 60), 0);
        assert_eq!(frame_count(1, 1), 1);
        assert_eq!(frame_count(3, 30), 90);
    }

    #[test]
    fn frame_offsets_accumulate_without_floating_point_drift() {
        let period = Duration::from_nanos(1_000_000_000 / 60);
        assert_eq!(frame_offset(period, 0), Duration::ZERO);
        assert_eq!(frame_offset(period, 1), period);
        assert_eq!(
            frame_offset(period, 60),
            Duration::from_nanos(16_666_666 * 60)
        );
    }

    #[test]
    fn percentiles_use_nearest_rank() {
        let mut stats = LatencyStats::default();
        for micros in [10u64, 20, 30, 40, 50, 60, 70, 80, 90, 100] {
            stats.record(Duration::from_micros(micros));
        }
        assert_eq!(stats.len(), 10);
        assert_eq!(stats.percentile(50), Some(50));
        assert_eq!(stats.percentile(95), Some(100));
        assert_eq!(stats.percentile(100), Some(100));
    }

    #[test]
    fn empty_latency_stats_have_no_percentile() {
        let stats = LatencyStats::default();
        assert_eq!(stats.percentile(50), None);
        assert_eq!(stats.percentile(95), None);
        assert_eq!(stats.len(), 0);
    }

    #[test]
    fn cpu_percent_is_cpu_delta_over_wall_time() {
        // 1 秒 wall 内用了 0.4 秒 CPU（4_000_000 个 100ns）= 40%。
        let percent = cpu_percent(1_000_000, 5_000_000, Duration::from_secs(1));
        assert!((percent - 40.0).abs() < 1e-9, "got {percent}");
        // 两个核心跑满：1 秒 wall 用掉 2 秒 CPU = 200%。
        let percent = cpu_percent(0, 20_000_000, Duration::from_secs(1));
        assert!((percent - 200.0).abs() < 1e-9, "got {percent}");
    }

    #[test]
    fn cpu_percent_with_zero_wall_time_is_zero() {
        assert_eq!(cpu_percent(0, 1_000, Duration::ZERO), 0.0);
    }

    #[test]
    fn bitrate_is_bits_per_second() {
        // 1 MiB 在 1 秒内 = 8.388608 Mbps。
        let mbps = bitrate_mbps(1024 * 1024, Duration::from_secs(1));
        assert!((mbps - 8.388_608).abs() < 1e-9, "got {mbps}");
        assert_eq!(bitrate_mbps(1_000, Duration::ZERO), 0.0);
    }

    #[test]
    fn engine_type_is_parsed_from_the_pdh_instance_name() {
        let decode = r"\GPU Engine(pid_42_luid_0x00000000_0x0000f93a_phys_0_eng_1_engtype_VideoDecode)\Utilization Percentage";
        assert_eq!(engine_type(decode), "VideoDecode");
        assert_eq!(
            engine_type("pid_42_luid_0x0_eng_11_engtype_)"),
            "other",
            "the empty engine type shows up on some drivers"
        );
        assert_eq!(engine_type("no-engine-type"), "unknown");
    }

    #[test]
    fn gpu_accumulator_weights_each_window_by_its_duration() {
        let mut accumulator = GpuAccumulator::default();
        assert!(
            accumulator.mean().is_none(),
            "no samples must not produce a mean"
        );
        let first = GpuSample {
            process: 10.0,
            system: 20.0,
            process_by_engine: BTreeMap::from([("VideoDecode".to_string(), 10.0)]),
            instances: 5,
        };
        let second = GpuSample {
            process: 20.0,
            system: 40.0,
            process_by_engine: BTreeMap::from([("VideoDecode".to_string(), 20.0)]),
            instances: 7,
        };
        accumulator.record(&first, Duration::from_secs(5));
        accumulator.record(&second, Duration::from_secs(5));
        // 等长窗口 → 简单平均。
        let (process, system, engines) = accumulator.mean().expect("two samples");
        assert!((process - 15.0).abs() < 1e-9, "got {process}");
        assert!((system - 30.0).abs() < 1e-9, "got {system}");
        assert!((engines["VideoDecode"] - 15.0).abs() < 1e-9);
        assert_eq!(accumulator.samples, 2);

        // 不等长窗口按秒数加权：10% × 3s + 20% × 1s = 12.5%。
        let mut weighted = GpuAccumulator::default();
        weighted.record(&first, Duration::from_secs(3));
        weighted.record(&second, Duration::from_secs(1));
        let (process, _, _) = weighted.mean().expect("weighted mean");
        assert!((process - 12.5).abs() < 1e-9, "got {process}");

        // 零长窗口被忽略，不污染分母。
        let mut zero = GpuAccumulator::default();
        zero.record(&first, Duration::ZERO);
        assert!(zero.mean().is_none());
        assert_eq!(zero.samples, 0);
    }
}
