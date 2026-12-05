//! 信令重连的退避策略，以及可注入的时钟与抖动来源。
//!
//! 策略本身是纯函数（[`ReconnectPolicy::delay`]）：给定第几次重试与一个
//! `[0, 1)` 的抖动采样，返回等待时长。真实时间由 [`Sleeper`] 提供，测试注入一个
//! 只记录、不睡眠的实现，因此重连调度可以完全确定地断言，不用 `sleep` 等顺序。
//!
//! 默认节奏是 1s → 2s → 4s → …，单个间隔封顶 30s；抖动让同一时刻断线的多个客户端
//! 不会再次同时打到服务器（取 50%–100% 的区间，见 [`ReconnectPolicy::delay`]）。

use std::time::Duration;

use futures_util::future::BoxFuture;

/// 重连节奏：首次重试间隔、单个间隔上限与最大重试次数。
///
/// `max_attempts` 是**失败后**的重拨次数（不含第一次建连）。`0` 表示不重试，
/// 首次建连失败就直接返回错误。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReconnectPolicy {
    /// 第一次重试前的等待；之后每次翻倍。
    pub initial: Duration,
    /// 单个等待的上限（指数增长到此为止）。
    pub max: Duration,
    /// 失败后最多重拨几次；0 表示不重试。
    pub max_attempts: u32,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            initial: Duration::from_secs(1),
            max: Duration::from_secs(30),
            // 1+2+4+8+16+30+30+30 ≈ 2 分钟，足够覆盖一次服务器重启/网络切换。
            max_attempts: 8,
        }
    }
}

impl ReconnectPolicy {
    /// 第 `attempt` 次重试（从 1 开始）要等多久；`None` 表示不再重试。
    ///
    /// 指数部分为 `initial * 2^(attempt-1)` 并封顶 `max`；抖动把结果压到
    /// `[raw/2, raw]`：`jitter == 0` 返回完整间隔（测试可断言 1s/2s/4s），
    /// `jitter` 越接近 1 越短。越界采样（NaN、负数、≥1）按 0 / 1 夹取，不会 panic，
    /// 也不会返回超过 `max` 的间隔。
    pub fn delay(&self, attempt: u32, jitter: f64) -> Option<Duration> {
        if attempt == 0 || attempt > self.max_attempts {
            return None;
        }
        let factor = 1u32.checked_shl(attempt - 1).unwrap_or(u32::MAX);
        let raw = self.initial.saturating_mul(factor).min(self.max);
        if raw.is_zero() {
            return Some(Duration::ZERO);
        }
        let jitter = if jitter.is_finite() {
            jitter.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let span = raw / 2;
        let shortened = span.mul_f64(jitter);
        Some(raw - shortened)
    }
}

/// 可注入的时钟：只暴露「睡一会儿」，让重连循环不直接依赖 `tokio::time`。
pub trait Sleeper: Send + Sync {
    /// 等待 `duration`；生产实现用 tokio 定时器，测试实现立即返回并记录时长。
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()>;
}

/// 生产实现：tokio 定时器。
#[derive(Clone, Copy, Debug, Default)]
pub struct TokioSleeper;

impl Sleeper for TokioSleeper {
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        Box::pin(tokio::time::sleep(duration))
    }
}

/// 抖动采样来源：每次重试取一个 `[0, 1)` 的随机数。
pub trait Jitter: Send + Sync {
    /// 返回 `[0, 1)`；实现应保证有限值，策略本身也会夹取。
    fn next(&self) -> f64;
}

/// 生产实现：`getrandom` 的 53 位精度随机浮点。
#[derive(Clone, Copy, Debug, Default)]
pub struct RandomJitter;

impl Jitter for RandomJitter {
    fn next(&self) -> f64 {
        let mut bytes = [0u8; 8];
        if getrandom::fill(&mut bytes).is_err() {
            // CSPRNG 不可用时退化为「无抖动」而不是让重连失败；抖动只影响负载分散。
            return 0.0;
        }
        // 52 位尾数足够表示 [0, 1) 的均匀分布，且不会因 u64→f64 舍入得到 1.0。
        (u64::from_le_bytes(bytes) >> 12) as f64 / (1u64 << 52) as f64
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::{Jitter, ReconnectPolicy, Sleeper};

    fn default_policy() -> ReconnectPolicy {
        ReconnectPolicy {
            initial: Duration::from_secs(1),
            max: Duration::from_secs(30),
            max_attempts: 8,
        }
    }

    #[test]
    fn the_backoff_doubles_and_caps_at_thirty_seconds() {
        let policy = default_policy();
        let delays: Vec<Duration> = (1..=6)
            .map(|attempt| {
                policy
                    .delay(attempt, 0.0)
                    .expect("an attempt inside the budget has a delay")
            })
            .collect();
        assert_eq!(
            delays,
            vec![
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
                Duration::from_secs(8),
                Duration::from_secs(16),
                Duration::from_secs(30),
            ],
            "the documented 1s -> 2s -> 4s -> ... -> 30s schedule"
        );
        assert_eq!(
            policy.delay(7, 0.0),
            Some(Duration::from_secs(30)),
            "the cap holds for every later attempt"
        );
    }

    #[test]
    fn attempts_outside_the_configured_budget_have_no_delay() {
        let policy = ReconnectPolicy {
            max_attempts: 2,
            ..default_policy()
        };
        assert_eq!(policy.delay(0, 0.0), None, "attempt numbering starts at 1");
        assert_eq!(policy.delay(2, 0.0), Some(Duration::from_secs(2)));
        assert_eq!(policy.delay(3, 0.0), None, "no retry past max_attempts");

        let no_retry = ReconnectPolicy {
            max_attempts: 0,
            ..default_policy()
        };
        assert_eq!(
            no_retry.delay(1, 0.0),
            None,
            "max_attempts = 0 disables reconnecting instead of allowing one retry"
        );
    }

    #[test]
    fn jitter_shortens_within_half_to_full_and_is_clamped() {
        let policy = default_policy();
        assert_eq!(
            policy.delay(1, 0.5),
            Some(Duration::from_millis(750)),
            "a 0.5 sample shortens 1s to 750ms"
        );
        assert_eq!(
            policy.delay(1, 0.999),
            Some(Duration::from_micros(500_500)),
            "the shortening never goes below half the raw interval"
        );
        assert_eq!(
            policy.delay(1, 5.0),
            Some(Duration::from_millis(500)),
            "an out-of-range sample is clamped, not propagated"
        );
        assert_eq!(
            policy.delay(1, f64::NAN),
            Some(Duration::from_secs(1)),
            "a non-finite sample falls back to the raw interval"
        );
        assert_eq!(
            policy.delay(1, -3.0),
            Some(Duration::from_secs(1)),
            "a negative sample is clamped to no jitter"
        );
    }

    #[test]
    fn the_jitter_contract_is_half_open_and_the_default_sources_are_finite() {
        let mut all_in_range = true;
        for _ in 0..64 {
            let sample = super::RandomJitter.next();
            all_in_range &= (0.0..1.0).contains(&sample);
        }
        assert!(all_in_range, "RandomJitter must stay inside [0, 1)");

        // A fake sleeper proves the injection seam: it records without waiting.
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let sleeper = RecordingSleeper(Arc::clone(&recorded));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("build a test runtime");
        runtime.block_on(sleeper.sleep(Duration::from_secs(30)));
        assert_eq!(
            recorded.lock().expect("recording is not poisoned").len(),
            1,
            "the injected clock is what the reconnect loop waits on"
        );
    }

    /// 立即返回并记录等待时长的测试时钟。
    struct RecordingSleeper(Arc<Mutex<Vec<Duration>>>);

    impl Sleeper for RecordingSleeper {
        fn sleep(&self, duration: Duration) -> futures_util::future::BoxFuture<'static, ()> {
            self.0
                .lock()
                .expect("the recording is not poisoned")
                .push(duration);
            Box::pin(std::future::ready(()))
        }
    }
}
