//! WGC 采集冒烟验证：采集指定显示器 N 秒，打印帧数、帧尺寸与帧间隔 p50/p95。
//!
//! 用法：
//!
//! ```text
//! cargo run -p reachly-capture-win --bin capture_frames -- --display 0 --seconds 10
//! ```
//!
//! `--display` 是 `list_displays` 输出里的下标（主屏排在最前），默认 0；`--seconds` 默认 10。
//! 验收下限写在下面的常量里：≥150 帧 / 10 秒、p95 帧间隔 < 120ms、帧尺寸等于枚举到的物理像素。

use std::time::{Duration, Instant};

use reachly_capture_win::display::{
    Display, enumerate_displays, init_process_dpi_awareness, pick_default_display,
};
use reachly_capture_win::wgc::CaptureSource;

/// 验收下限：10 秒至少 150 帧（等价于 15 fps）。
const MIN_FRAMES_PER_SECOND: f64 = 15.0;
/// 验收上限：p95 帧间隔 < 120ms。
const MAX_P95_INTERVAL_MS: f64 = 120.0;
/// 默认采集时长。
const DEFAULT_SECONDS: u64 = 10;
/// 没有新帧时的空闲轮询间隔；`next_frame` 本身不阻塞，节流由调用方决定。
const IDLE_POLL: Duration = Duration::from_millis(1);
/// `--verbose` 打印前多少帧的间隔明细。
const VERBOSE_FRAMES: usize = 10;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = Options::parse(std::env::args().skip(1))?;

    // 必须在枚举显示器之前声明 per-monitor-v2 DPI 感知，否则宽高是逻辑像素，会和 WGC 的物理像素帧不一致。
    init_process_dpi_awareness()?;
    let displays = enumerate_displays()?;
    println!("displays: {}", displays.len());
    for (index, display) in displays.iter().enumerate() {
        println!(
            "  [{index}] {} {}x{} primary={} virtual={} luid={:#x}",
            display.name,
            display.width,
            display.height,
            display.is_primary,
            display.is_virtual,
            display.adapter_luid
        );
    }
    let target = select_display(&displays, options.display_index)?;
    println!(
        "capturing [{}] {} {}x{}",
        options.display_index, target.name, target.width, target.height
    );

    let mut source = CaptureSource::start(target)?;
    let started = Instant::now();
    let deadline = started + Duration::from_secs(options.seconds);
    let mut frame_count = 0usize;
    let mut frame_size = (0u32, 0u32);
    let mut first_frame_after = None;
    let mut last_frame_at: Option<Instant> = None;
    let mut last_compositor_time: Option<i64> = None;
    let mut intervals: Vec<Duration> = Vec::new();

    while Instant::now() < deadline {
        match source.next_frame()? {
            Some(frame) => {
                let now = Instant::now();
                frame_count += 1;
                first_frame_after.get_or_insert(now - started);
                frame_size = (frame.width, frame.height);
                let arrival_interval = last_frame_at.replace(now).map(|previous| now - previous);
                let compositor_interval = last_compositor_time
                    .replace(frame.system_relative_time_100ns)
                    .and_then(|previous| {
                        compositor_delta(previous, frame.system_relative_time_100ns)
                    });
                if let Some(interval) = arrival_interval {
                    intervals.push(interval);
                }
                if options.verbose && frame_count <= VERBOSE_FRAMES {
                    println!(
                        "  frame {frame_count}: arrival +{}, compositor +{}, {}x{}",
                        format_millis(arrival_interval),
                        format_millis(compositor_interval),
                        frame.width,
                        frame.height
                    );
                }
                // 立刻丢弃：把复制纹理还回池里，消费者不持帧时采集路径才能零分配地复用纹理。
                drop(frame);
            }
            None => std::thread::sleep(IDLE_POLL),
        }
    }
    let elapsed = started.elapsed();
    let stats = source.stats();
    // 先关采集再统计，避免退出瞬间还有帧在回调里复制。
    drop(source);

    intervals.sort_unstable();
    let p50 = percentile(&intervals, 0.50);
    let p95 = percentile(&intervals, 0.95);

    println!();
    println!(
        "frames: {frame_count} in {:.2} s ({:.1} fps)",
        elapsed.as_secs_f64(),
        frame_count as f64 / elapsed.as_secs_f64()
    );
    println!(
        "frame size: {}x{} (display {}x{})",
        frame_size.0, frame_size.1, target.width, target.height
    );
    println!(
        "interval p50: {}, p95: {} ({} intervals)",
        format_millis(p50),
        format_millis(p95),
        intervals.len()
    );
    let long_gap_threshold = Duration::from_millis(MAX_P95_INTERVAL_MS as u64);
    let long_gaps = intervals
        .iter()
        .filter(|interval| **interval > long_gap_threshold)
        .count();
    println!(
        "interval max: {}, gaps over {} ms: {long_gaps}",
        format_millis(intervals.last().copied()),
        MAX_P95_INTERVAL_MS as u64
    );
    if let Some(first_frame_after) = first_frame_after {
        println!(
            "first frame after: {}",
            format_millis(Some(first_frame_after))
        );
    }
    println!(
        "wgc callbacks: arrived={} empty_gets={} published={} copy_errors={}",
        stats.arrived, stats.empty_gets, stats.published, stats.copy_errors
    );

    let min_frames = MIN_FRAMES_PER_SECOND * elapsed.as_secs_f64();
    let size_ok = frame_size == (target.width, target.height);
    let rate_ok = frame_count as f64 >= min_frames;
    let p95_ms = p95.map_or(f64::INFINITY, |interval| interval.as_secs_f64() * 1000.0);
    let p95_ok = p95_ms < MAX_P95_INTERVAL_MS;

    println!();
    println!(
        "verdict: {} (frames {} >= {:.0}: {}, size {}x{} == {}x{}: {}, p95 {:.2} ms < {MAX_P95_INTERVAL_MS} ms: {})",
        if size_ok && rate_ok && p95_ok {
            "PASS"
        } else {
            "FAIL"
        },
        frame_count,
        min_frames,
        rate_ok,
        frame_size.0,
        frame_size.1,
        target.width,
        target.height,
        size_ok,
        p95_ms,
        p95_ok
    );

    if !(size_ok && rate_ok && p95_ok) {
        if !rate_ok {
            println!(
                "note: WGC raises FrameArrived only when the captured content changes, so a perfectly \
                 static desktop yields almost no frames (the same is true for DXGI desktop duplication). \
                 Measure with something moving on screen, e.g. a video or an animating window."
            );
        }
        return Err("capture smoke check failed".into());
    }
    Ok(())
}

fn select_display(
    displays: &[Display],
    index: usize,
) -> Result<&Display, Box<dyn std::error::Error>> {
    match displays.get(index) {
        Some(display) => Ok(display),
        None => {
            let fallback = pick_default_display(displays).map(|display| display.name.as_str());
            Err(format!(
                "--display {index} is out of range ({} displays, picked default would be {})",
                displays.len(),
                fallback.unwrap_or("<none>")
            )
            .into())
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Options {
    display_index: usize,
    seconds: u64,
    verbose: bool,
}

impl Options {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Self, Box<dyn std::error::Error>> {
        let mut options = Self {
            display_index: 0,
            seconds: DEFAULT_SECONDS,
            verbose: false,
        };
        while let Some(argument) = args.next() {
            match argument.as_str() {
                "--display" => {
                    let value = args.next().ok_or("--display requires a display index")?;
                    options.display_index = value
                        .parse()
                        .map_err(|_| format!("invalid --display index: {value}"))?;
                }
                "--seconds" => {
                    let value = args.next().ok_or("--seconds requires a number")?;
                    let seconds: u64 = value
                        .parse()
                        .map_err(|_| format!("invalid --seconds: {value}"))?;
                    if seconds == 0 {
                        return Err("--seconds must be at least 1".into());
                    }
                    options.seconds = seconds;
                }
                "--verbose" => options.verbose = true,
                other => {
                    return Err(format!(
                        "unknown argument: {other} (usage: --display <index> --seconds <n> [--verbose])"
                    )
                    .into());
                }
            }
        }
        Ok(options)
    }
}

/// 从**已排序**的帧间隔里取分位数（最近秩法）。
fn percentile(sorted: &[Duration], percent: f64) -> Option<Duration> {
    if sorted.is_empty() {
        return None;
    }
    let last = sorted.len() - 1;
    let rank = (last as f64 * percent.clamp(0.0, 1.0)).round() as usize;
    sorted.get(rank.min(last)).copied()
}

fn format_millis(duration: Option<Duration>) -> String {
    match duration {
        Some(duration) => format!("{:.2} ms", duration.as_secs_f64() * 1000.0),
        None => "n/a".to_string(),
    }
}

/// WGC 的 `SystemRelativeTime` 单位是 100ns；`0` 表示时间戳不可用，此时不给出间隔。
fn compositor_delta(previous: i64, current: i64) -> Option<Duration> {
    if previous <= 0 || current <= 0 || current < previous {
        return None;
    }
    Some(Duration::from_nanos(
        (current - previous).unsigned_abs().saturating_mul(100),
    ))
}

#[cfg(test)]
mod tests {
    use super::{Options, percentile};
    use std::time::Duration;

    #[test]
    fn defaults_are_display_zero_and_ten_seconds() {
        let options = Options::parse(std::iter::empty()).expect("defaults must parse");
        assert_eq!(
            options,
            Options {
                display_index: 0,
                seconds: 10,
                verbose: false,
            }
        );
    }

    #[test]
    fn flags_override_defaults() {
        let args = ["--display", "1", "--seconds", "5", "--verbose"]
            .into_iter()
            .map(String::from);
        let options = Options::parse(args).expect("flags must parse");
        assert_eq!(
            options,
            Options {
                display_index: 1,
                seconds: 5,
                verbose: true,
            }
        );
    }

    #[test]
    fn unknown_flag_is_rejected() {
        let args = ["--frames", "5"].into_iter().map(String::from);
        assert!(Options::parse(args).is_err());
    }

    #[test]
    fn zero_seconds_is_rejected() {
        let args = ["--seconds", "0"].into_iter().map(String::from);
        assert!(Options::parse(args).is_err());
    }

    #[test]
    fn percentile_of_empty_is_none() {
        assert_eq!(percentile(&[], 0.95), None);
    }

    #[test]
    fn percentile_uses_nearest_rank() {
        let intervals: Vec<Duration> = (1..=100).map(Duration::from_millis).collect();
        assert_eq!(
            percentile(&intervals, 0.50),
            Some(Duration::from_millis(51))
        );
        assert_eq!(
            percentile(&intervals, 0.95),
            Some(Duration::from_millis(95))
        );
        assert_eq!(
            percentile(&intervals, 1.0),
            Some(Duration::from_millis(100))
        );
    }
}
