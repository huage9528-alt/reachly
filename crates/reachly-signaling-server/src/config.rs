//! TURN 短期凭据配置（coturn `use-auth-secret` 的 REST 方案）。
//!
//! coturn 约定：`username = "<过期时间戳>:<任意标签>"`，
//! `password = base64(HMAC-SHA1(secret, username))`。secret 只存在于服务端进程
//! 环境变量与本模块内存中，绝不写入日志或错误消息。

use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use reachly_protocol::messages::TurnCredentials;
use sha1::Sha1;

const ENV_SECRET: &str = "REACHLY_TURN_SECRET";
const ENV_URLS: &str = "REACHLY_TURN_URLS";
const ENV_TTL_SECS: &str = "REACHLY_TURN_TTL_SECS";
const DEFAULT_TTL_SECS: u64 = 3600;

type HmacSha1 = Hmac<Sha1>;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TurnConfigError {
    #[error("REACHLY_TURN_TTL_SECS must be an integer between 1 and 4294967295")]
    InvalidTtl,

    #[error("REACHLY_TURN_URLS must be a non-empty comma-separated list of turn:/turns: URLs")]
    InvalidUrls,
}

/// 信令服务端签发 coturn REST 凭据所需的配置。
pub struct TurnConfig {
    secret: String,
    urls: Vec<String>,
    ttl: Duration,
}

impl TurnConfig {
    /// 直接构造配置。生产路径应使用 [`TurnConfig::from_env_result`]。
    pub fn new(secret: String, urls: Vec<String>, ttl: Duration) -> Self {
        Self { secret, urls, ttl }
    }

    /// 从环境变量读取配置；未设置 secret 时返回 `None`（TURN 未启用）。
    ///
    /// 该函数的签名只能返回 `Option`，因此读取或解析失败也被折叠成 `None`。
    /// **生产启动必须调用 [`TurnConfig::from_env_result`]**，否则写错的 TTL/URL
    /// 会被静默当成「未启用 TURN」。
    pub fn from_env() -> Option<Self> {
        Self::from_env_result().ok().flatten()
    }

    /// 同 [`TurnConfig::from_env`]，但把非法 TTL/URL 列表作为启动错误返回。
    ///
    /// secret 缺失（或为空）时返回 `Ok(None)`；此时不解析其余变量，避免 TURN
    /// 关闭状态下残留的旧变量导致启动失败。
    pub fn from_env_result() -> Result<Option<Self>, TurnConfigError> {
        Self::from_values(
            std::env::var(ENV_SECRET).ok(),
            std::env::var(ENV_URLS).ok(),
            std::env::var(ENV_TTL_SECS).ok(),
        )
    }

    fn from_values(
        secret: Option<String>,
        urls: Option<String>,
        ttl_secs: Option<String>,
    ) -> Result<Option<Self>, TurnConfigError> {
        let Some(secret) = secret.filter(|secret| !secret.is_empty()) else {
            return Ok(None);
        };
        let urls = parse_urls(urls)?;
        let ttl = parse_ttl(ttl_secs)?;
        Ok(Some(Self { secret, urls, ttl }))
    }

    /// 为 `label` 签发一份 coturn REST 凭据。
    ///
    /// username 为 `"{expiry_unix_seconds}:{label}"`，过期时间为 `now + ttl`；
    /// 秒级截断，正好落在 `ttl_seconds` 上。`now` 早于 Unix epoch 时按 0 处理，
    /// 超过 `u32::MAX` 的 TTL 在 `ttl_seconds` 字段饱和为 `u32::MAX`。
    pub fn credentials(&self, now: SystemTime, label: &str) -> TurnCredentials {
        let ttl_seconds = u32::try_from(self.ttl.as_secs()).unwrap_or(u32::MAX);
        let now_secs = now
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let expiry = now_secs.saturating_add(u64::from(ttl_seconds));
        let username = format!("{expiry}:{label}");
        let password = self.sign(&username);
        TurnCredentials {
            username,
            password,
            ttl_seconds,
        }
    }

    fn sign(&self, username: &str) -> String {
        // HMAC 对任意长度 key 都成立；hmac crate 仍返回 Result，这里不可能进入 Err。
        let Ok(mut mac) = HmacSha1::new_from_slice(self.secret.as_bytes()) else {
            unreachable!("HMAC-SHA1 accepts keys of any length");
        };
        mac.update(username.as_bytes());
        base64_encode(&mac.finalize().into_bytes())
    }

    pub fn urls(&self) -> &[String] {
        &self.urls
    }

    pub fn ttl(&self) -> Duration {
        self.ttl
    }
}

/// 手写标准 base64（带 padding），避免为一个 20 字节摘要引入新依赖。
fn base64_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(ALPHABET[((triple >> 18) & 0x3f) as usize]));
        out.push(char::from(ALPHABET[((triple >> 12) & 0x3f) as usize]));
        if chunk.len() > 1 {
            out.push(char::from(ALPHABET[((triple >> 6) & 0x3f) as usize]));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(ALPHABET[(triple & 0x3f) as usize]));
        } else {
            out.push('=');
        }
    }
    out
}

fn parse_ttl(value: Option<String>) -> Result<Duration, TurnConfigError> {
    let Some(value) = value else {
        return Ok(Duration::from_secs(DEFAULT_TTL_SECS));
    };
    let seconds = value
        .trim()
        .parse::<u64>()
        .map_err(|_| TurnConfigError::InvalidTtl)?;
    let seconds = u32::try_from(seconds).map_err(|_| TurnConfigError::InvalidTtl)?;
    if seconds == 0 {
        return Err(TurnConfigError::InvalidTtl);
    }
    Ok(Duration::from_secs(u64::from(seconds)))
}

fn parse_urls(value: Option<String>) -> Result<Vec<String>, TurnConfigError> {
    let raw = value.ok_or(TurnConfigError::InvalidUrls)?;
    let mut urls = Vec::new();
    for entry in raw.split(',') {
        let url = entry.trim();
        let lower = url.to_ascii_lowercase();
        let has_turn_scheme = lower.starts_with("turn:") && url.len() > "turn:".len();
        let has_turns_scheme = lower.starts_with("turns:") && url.len() > "turns:".len();
        if !has_turn_scheme && !has_turns_scheme {
            return Err(TurnConfigError::InvalidUrls);
        }
        urls.push(url.to_string());
    }
    if urls.is_empty() {
        return Err(TurnConfigError::InvalidUrls);
    }
    Ok(urls)
}

// secret 永远只显示为 `<redacted>`；Debug 输出可能进日志，不能泄漏密钥。
impl fmt::Debug for TurnConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TurnConfig")
            .field("secret", &"<redacted>")
            .field("urls", &self.urls)
            .field("ttl", &self.ttl)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::{TurnConfig, TurnConfigError, base64_encode, parse_ttl, parse_urls};

    const SECRET: &str = "test-secret";

    fn config(ttl: Duration) -> TurnConfig {
        TurnConfig::new(
            SECRET.to_string(),
            vec!["turn:turn.example.test:3478".to_string()],
            ttl,
        )
    }

    #[test]
    fn base64_matches_known_vectors() {
        let cases: &[(&[u8], &str)] = &[
            (b"", ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
            (&[0x00, 0x01, 0x02, 0xfd, 0xfe, 0xff], "AAEC/f7/"),
        ];
        for (input, expected) in cases {
            assert_eq!(base64_encode(input), *expected, "input = {input:?}");
        }
    }

    #[test]
    fn credentials_match_coturn_rest_known_answer_vector() {
        let config = config(Duration::from_secs(3600));
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let credentials = config.credentials(now, "sess-fixed:controller");

        assert_eq!(credentials.username, "1700003600:sess-fixed:controller");
        assert_eq!(credentials.password, "vuVjhbeKArmN4L+hPNS3xFtiSoY=");
        assert_eq!(credentials.ttl_seconds, 3600);
    }

    #[test]
    fn credentials_username_is_expiry_and_label() {
        let config = config(Duration::from_secs(120));
        let now = UNIX_EPOCH + Duration::from_secs(1_000);
        let credentials = config.credentials(now, "sess-7:agent");
        assert_eq!(credentials.username, "1120:sess-7:agent");
        assert_eq!(credentials.ttl_seconds, 120);
        assert!(
            !credentials.password.is_empty(),
            "password must not be empty"
        );
    }

    #[test]
    fn ttl_saturates_in_credentials() {
        let config = config(Duration::from_secs(u64::from(u32::MAX) + 10));
        let credentials = config.credentials(UNIX_EPOCH, "label");
        assert_eq!(credentials.ttl_seconds, u32::MAX);
        assert_eq!(credentials.username, format!("{}:label", u32::MAX));
    }

    #[test]
    fn debug_redacts_the_secret() {
        let config = config(Duration::from_secs(60));
        let rendered = format!("{config:?}");
        assert!(
            !rendered.contains(SECRET),
            "secret leaked in Debug: {rendered}"
        );
        assert!(rendered.contains("<redacted>"));
        assert!(rendered.contains("turn:turn.example.test:3478"));
        assert_eq!(config.urls(), ["turn:turn.example.test:3478"]);
        assert_eq!(config.ttl(), Duration::from_secs(60));
    }

    #[test]
    fn missing_or_empty_secret_disables_turn() {
        let urls = Some("turn:turn.example.test:3478".to_string());
        assert!(TurnConfig::from_values(None, None, None).unwrap().is_none());
        assert!(
            TurnConfig::from_values(Some(String::new()), urls.clone(), None)
                .unwrap()
                .is_none()
        );
        // TURN 关闭时，坏 TTL 不应阻止启动。
        assert!(
            TurnConfig::from_values(Some(String::new()), urls, Some("not-a-number".to_string()))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn missing_urls_is_an_error_when_secret_is_set() {
        assert!(matches!(
            TurnConfig::from_values(Some(SECRET.to_string()), None, None),
            Err(TurnConfigError::InvalidUrls)
        ));
    }

    #[test]
    fn url_list_is_trimmed_and_scheme_checked() {
        let parsed = parse_urls(Some(
            " turn:turn.example.test:3478 , turns:turn.example.test:5349 ".to_string(),
        ))
        .expect("valid urls");
        assert_eq!(
            parsed,
            [
                "turn:turn.example.test:3478",
                "turns:turn.example.test:5349"
            ]
        );

        for invalid in [
            "",
            " ",
            "turn:",
            "turns:",
            "http://example.test",
            "turn:a,,turn:b",
        ] {
            assert_eq!(
                parse_urls(Some(invalid.to_string())),
                Err(TurnConfigError::InvalidUrls),
                "value = {invalid:?}"
            );
        }
    }

    #[test]
    fn ttl_defaults_and_rejects_malformed_values() {
        assert_eq!(parse_ttl(None), Ok(Duration::from_secs(3600)));
        assert_eq!(
            parse_ttl(Some(" 90 ".to_string())),
            Ok(Duration::from_secs(90))
        );
        for invalid in ["", " ", "0", "-1", "abc", "4294967296"] {
            assert_eq!(
                parse_ttl(Some(invalid.to_string())),
                Err(TurnConfigError::InvalidTtl),
                "value = {invalid:?}"
            );
        }
    }
}
