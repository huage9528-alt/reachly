//! `%LOCALAPPDATA%\Reachly\config.ini` 的读写（手写 INI，不引 serde/toml）。
//!
//! 语法刻意保持最小：去 UTF-8 BOM、按行解析、空行与 `#`/`;` 注释跳过、`[section]` 只作为分组
//! 标记（spec §7 的键表是扁平的，键名在哪一节都按同一张表解释）、`key=value` 两端空白去掉。
//! 已知键按 spec §7 的表校验，未知键忽略以允许旧外壳读新配置；已知键取值非法返回
//! [`ConfigError::Invalid`] 并带上键名，绝不静默回退。
//!
//! 写入用「写 `<path>.tmp` 再 `std::fs::rename`」的原子替换，避免断电/崩溃留下半截文件。

use std::path::{Path, PathBuf};

use thiserror::Error;

/// 默认信令地址（线上部署，见 `deploy/reachly/`）。
pub const DEFAULT_SIGNALING: &str = "wss://ws.wehuag.top/ws";

/// 默认 TURN 地址（线上部署的 coturn；空值表示纯直连）。
pub const DEFAULT_TURN: &str = "turn:101.37.215.153:3479?transport=udp";

/// 画质档。键名与 spec §7 的 `quality` 取值一致，默认「均衡」。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Quality {
    /// 30 fps / 3 Mbit·s⁻¹，省流量。
    Smooth,
    /// 60 fps / 8 Mbit·s⁻¹，默认档。
    #[default]
    Balanced,
    /// 60 fps / 12 Mbit·s⁻¹，清晰优先。
    Sharp,
}

impl Quality {
    /// 配置/INI 里的稳定小写键名。
    pub fn key(self) -> &'static str {
        match self {
            Self::Smooth => "smooth",
            Self::Balanced => "balanced",
            Self::Sharp => "sharp",
        }
    }

    /// 界面上显示的中文文案。
    pub fn label(self) -> &'static str {
        match self {
            Self::Smooth => "流畅",
            Self::Balanced => "均衡",
            Self::Sharp => "清晰",
        }
    }

    /// 从 INI 键名反解；未知取值返回 `None`，由调用方转成带键名的错误。
    pub fn from_key(value: &str) -> Option<Self> {
        match value {
            "smooth" => Some(Self::Smooth),
            "balanced" => Some(Self::Balanced),
            "sharp" => Some(Self::Sharp),
            _ => None,
        }
    }

    /// 受控端引擎的 `(fps, bitrate, max-bitrate)`，见 spec §7 的映射表。
    pub fn stream(self) -> (u32, u32, u32) {
        match self {
            Self::Smooth => (30, 3_000_000, 3_000_000),
            Self::Balanced => (60, 8_000_000, 8_000_000),
            Self::Sharp => (60, 12_000_000, 12_000_000),
        }
    }
}

/// 持久化设置；字段与 spec §7 的键表一一对应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// 信令地址，必须 `ws://` / `wss://` 开头。
    pub signaling: String,
    /// 逗号分隔的 TURN URL；空串表示纯直连。
    pub turn: String,
    /// 画质档，映射到引擎的 fps/bitrate。
    pub quality: Quality,
    /// 被控端采集哪块屏，`0` 为第一块（0-based，与引擎 `--display` 一致）。
    pub display: usize,
    /// 对方连上时关闭本机屏幕（显示器睡眠；尽力而为，见 `screen` 模块）。
    pub screen_off: bool,
    /// 使用 `password.key` 里的固定密码，而不是每次生成临时密码。
    pub fixed_password: bool,
    /// 登录后自动启动外壳（写 `HKCU\...\Run`）。
    pub autostart: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            signaling: DEFAULT_SIGNALING.to_owned(),
            turn: DEFAULT_TURN.to_owned(),
            quality: Quality::Balanced,
            display: 0,
            screen_off: false,
            fixed_password: false,
            autostart: false,
        }
    }
}

/// 配置读写错误。`Invalid` 带 `&'static str` 键名，保证错误文案能指明是哪一项，
/// 而 `value` 保留用户输入的原值便于在设置对话框里回显。
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    /// 文件读取、写入或 rename 失败；保留底层 `io::Error` 的文案。
    #[error("cannot access the config file: {0}")]
    Io(String),
    /// 已知键的取值非法（spec §7 的校验列）。
    #[error("invalid value `{value}` for `{key}`")]
    Invalid { key: &'static str, value: String },
}

fn io_error(error: std::io::Error) -> ConfigError {
    ConfigError::Io(error.to_string())
}

/// 已知布尔键的取值：只接受 `true` / `false`，其余带键名报错。
fn parse_bool(value: &str, key: &'static str) -> Result<bool, ConfigError> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(ConfigError::Invalid {
            key,
            value: value.to_owned(),
        }),
    }
}

impl Config {
    /// 读取 `path`；文件不存在时返回默认配置（不是错误），其它 IO/语法错误原样上报。
    pub fn load_or_default(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(io_error(error)),
        }
    }

    /// 解析 INI 文本。语义见模块文档；解析完统一 `validate()`，所以手写配置与
    /// [`Config::save`] 的产物走同一条校验路径。
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let mut config = Self::default();
        for raw in text.strip_prefix('\u{feff}').unwrap_or(text).lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            // 节头只是给人看的分组；键表是扁平的，所以节头被消费掉但不改变解析状态。
            if line.starts_with('[') && line.ends_with(']') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                // 无法识别的行与未知键同等对待：忽略，保证旧版本能读新文件。
                continue;
            };
            config.apply(key.trim(), value.trim())?;
        }
        config.validate()?;
        Ok(config)
    }

    /// 校验所有字段；设置对话框保存前和外壳读到手改文件后都会走到这里。
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !(self.signaling.starts_with("ws://") || self.signaling.starts_with("wss://")) {
            return Err(ConfigError::Invalid {
                key: "signaling",
                value: self.signaling.clone(),
            });
        }
        let turn = self.turn.trim();
        if !turn.is_empty() && turn.split(',').any(|url| !url.trim().starts_with("turn:")) {
            return Err(ConfigError::Invalid {
                key: "turn",
                value: self.turn.clone(),
            });
        }
        Ok(())
    }

    /// 序列化为 spec §7 的三节格式；末尾带换行，便于终端查看与 diff。
    pub fn to_ini(&self) -> String {
        format!(
            "[connection]\nsignaling={}\nturn={}\n\n[stream]\nquality={}\ndisplay={}\n\n[privacy]\nscreen_off={}\n\n[security]\nfixed_password={}\n\n[app]\nautostart={}\n",
            self.signaling,
            self.turn,
            self.quality.key(),
            self.display,
            self.screen_off,
            self.fixed_password,
            self.autostart,
        )
    }

    /// 原子写入：先写 `<path>.tmp`，再 `rename` 覆盖目标；父目录不存在时创建。
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        self.validate()?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(io_error)?;
        }
        let mut temporary = path.as_os_str().to_owned();
        temporary.push(".tmp");
        let temporary = PathBuf::from(temporary);
        std::fs::write(&temporary, self.to_ini()).map_err(io_error)?;
        std::fs::rename(&temporary, path).map_err(|error| {
            // rename 失败时清掉临时文件，别在用户目录里留垃圾。
            let _ = std::fs::remove_file(&temporary);
            io_error(error)
        })
    }

    /// 受控端引擎 argv（不含 `--engine`，监督器负责前置它）。顺序固定，见任务书。
    ///
    /// `password` 是固定密码文件的路径；`fixed_password` 关闭时不会出现在 argv 里。
    pub fn agent_args(&self, identity: &Path, password: &Path) -> Vec<String> {
        let (fps, bitrate, max_bitrate) = self.quality.stream();
        let mut args = vec!["--url".to_owned(), self.signaling.clone()];
        self.push_turn(&mut args);
        self.push_stun(&mut args);
        args.push("--fps".to_owned());
        args.push(fps.to_string());
        args.push("--bitrate".to_owned());
        args.push(bitrate.to_string());
        args.push("--max-bitrate".to_owned());
        args.push(max_bitrate.to_string());
        args.push("--display".to_owned());
        args.push(self.display.to_string());
        args.push("--identity".to_owned());
        args.push(identity.to_string_lossy().into_owned());
        if self.fixed_password {
            args.push("--fixed-password".to_owned());
            args.push(password.to_string_lossy().into_owned());
        }
        args.push("--events".to_owned());
        args
    }

    /// 控端引擎 argv（不含 `--engine`）。密码只走 stdin，不进命令行。
    pub fn controller_args(&self, target: &str) -> Vec<String> {
        let mut args = vec!["--url".to_owned(), self.signaling.clone()];
        self.push_turn(&mut args);
        self.push_stun(&mut args);
        args.push("--target".to_owned());
        args.push(target.to_owned());
        args.push("--password-stdin".to_owned());
        args.push("--events".to_owned());
        args
    }

    /// 从第一个「能回答 STUN」的 TURN 地址派生一个 STUN 地址。
    ///
    /// coturn 在同一端口上同时回答 STUN 与 TURN，所以部署里不需要额外配置。跳过
    /// `turns:` 与 `?transport=tcp` 的条目：那两种端口不保证有 UDP 监听，派生出来的
    /// `stun:` 只会白等一次事务超时。缺端口时按 3478 补齐；`turn` 为空（纯局域网）
    /// 时返回空列表。只取第一条合格条目——一个 STUN 足够，多一条不通的就多一次等待。
    pub fn stun_urls(&self) -> Vec<String> {
        for entry in self.turn.split(',') {
            let entry = entry.trim();
            let Some(rest) = entry.strip_prefix("turn:") else {
                continue;
            };
            let (authority, query) = match rest.split_once('?') {
                Some((authority, query)) => (authority, Some(query)),
                None => (rest, None),
            };
            if authority.is_empty() {
                continue;
            }
            let tcp = query.is_some_and(|query| {
                query
                    .split('&')
                    .any(|parameter| parameter.eq_ignore_ascii_case("transport=tcp"))
            });
            if tcp {
                continue;
            }
            return vec![format!("stun:{}", with_default_port(authority))];
        }
        Vec::new()
    }

    /// `turn` 为空时省略 `--turn`（纯直连），否则按一个逗号分隔的参数传给引擎。
    fn push_turn(&self, args: &mut Vec<String>) {
        let turn = self.turn.trim();
        if !turn.is_empty() {
            args.push("--turn".to_owned());
            args.push(turn.to_owned());
        }
    }

    /// 派生到 STUN 地址时追加 `--stun`；没有可派生的条目就省略（纯局域网/纯 TCP）。
    fn push_stun(&self, args: &mut Vec<String>) {
        if let Some(url) = self.stun_urls().into_iter().next() {
            args.push("--stun".to_owned());
            args.push(url);
        }
    }

    fn apply(&mut self, key: &str, value: &str) -> Result<(), ConfigError> {
        match key {
            "signaling" => self.signaling = value.to_owned(),
            "turn" => self.turn = value.to_owned(),
            "quality" => {
                self.quality = Quality::from_key(value).ok_or_else(|| ConfigError::Invalid {
                    key: "quality",
                    value: value.to_owned(),
                })?;
            }
            "display" => {
                self.display = value.parse::<usize>().map_err(|_| ConfigError::Invalid {
                    key: "display",
                    value: value.to_owned(),
                })?;
            }
            "autostart" => self.autostart = parse_bool(value, "autostart")?,
            "screen_off" => self.screen_off = parse_bool(value, "screen_off")?,
            "fixed_password" => self.fixed_password = parse_bool(value, "fixed_password")?,
            // 未知键忽略：新外壳写的设置可能比当前构建多，整份加载失败会把用户锁在默认值上。
            _ => {}
        }
        Ok(())
    }
}

/// 给 `host` 补上 `:3478`；已经带数字端口时原样返回。
///
/// 空端口或非数字端口（`turn:host:` / `turn:host:abc`）按「缺端口」处理：拼出
/// `stun:host:abc:3478` 这种必然超时的地址只会白等一次 ICE 事务。
fn with_default_port(authority: &str) -> String {
    match authority.rsplit_once(':') {
        Some((host, port))
            if !host.is_empty() && !port.is_empty() && port.parse::<u16>().is_ok() =>
        {
            authority.to_owned()
        }
        Some((host, _)) if !host.is_empty() => format!("{host}:3478"),
        _ => format!("{authority}:3478"),
    }
}

/// 数据目录：`%LOCALAPPDATA%\Reachly`；`LOCALAPPDATA` 缺失时退回临时目录（测试/服务账户）。
pub fn data_dir() -> PathBuf {
    match std::env::var_os("LOCALAPPDATA") {
        Some(root) if !root.is_empty() => PathBuf::from(root).join("Reachly"),
        _ => std::env::temp_dir().join("Reachly"),
    }
}

/// 日志目录：`%LOCALAPPDATA%\Reachly\logs`（外壳与两个引擎的日志都落在这里）。
pub fn logs_dir() -> PathBuf {
    data_dir().join("logs")
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn defaults_apply_when_the_file_is_missing() {
        let config =
            Config::load_or_default(Path::new("definitely/not/here.ini")).expect("defaults");
        assert_eq!(config, Config::default());
    }

    #[test]
    fn save_then_load_round_trips_every_field() {
        let dir = std::env::temp_dir().join(format!("reachly-config-{}", std::process::id()));
        let path = dir.join("config.ini");
        let config = Config {
            signaling: "ws://127.0.0.1:8080/ws".into(),
            turn: String::new(),
            quality: Quality::Sharp,
            display: 2,
            screen_off: true,
            fixed_password: true,
            autostart: true,
        };
        config.save(&path).expect("save");
        assert_eq!(Config::load_or_default(&path).expect("load"), config);
        assert!(
            !path.with_extension("ini.tmp").exists(),
            "atomic write must not leave a temp file"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn invalid_values_name_the_key() {
        let error = Config::parse("[connection]\nsignaling=http://nope\n").expect_err("scheme");
        assert!(format!("{error}").contains("signaling"), "{error}");
        let error = Config::parse("[stream]\nquality=turbo\n").expect_err("quality");
        assert!(format!("{error}").contains("quality"), "{error}");
        let error = Config::parse("[stream]\ndisplay=-1\n").expect_err("display");
        assert!(format!("{error}").contains("display"), "{error}");
        let error = Config::parse("[privacy]\nscreen_off=maybe\n").expect_err("screen_off");
        assert!(format!("{error}").contains("screen_off"), "{error}");
        let error =
            Config::parse("[security]\nfixed_password=maybe\n").expect_err("fixed_password");
        assert!(format!("{error}").contains("fixed_password"), "{error}");
    }

    #[test]
    fn unknown_keys_and_a_bom_are_tolerated() {
        let config =
            Config::parse("\u{feff}[stream]\nquality=smooth\nfuture=1\n").expect("tolerant parse");
        assert_eq!(config.quality, Quality::Smooth);
    }

    #[test]
    fn quality_maps_to_the_spec_streams() {
        assert_eq!(Quality::Smooth.stream(), (30, 3_000_000, 3_000_000));
        assert_eq!(Quality::Balanced.stream(), (60, 8_000_000, 8_000_000));
        assert_eq!(Quality::Sharp.stream(), (60, 12_000_000, 12_000_000));
        assert_eq!(Quality::Balanced.label(), "均衡");
    }

    #[test]
    fn quality_keys_round_trip() {
        for quality in [Quality::Smooth, Quality::Balanced, Quality::Sharp] {
            assert_eq!(Quality::from_key(quality.key()), Some(quality));
        }
        assert_eq!(Quality::from_key("turbo"), None);
        assert_eq!(Quality::default(), Quality::Balanced);
    }

    #[test]
    fn comments_and_blank_lines_are_skipped() {
        let config =
            Config::parse("# comment\n; comment\n\n[app]\nautostart=true\n").expect("comments");
        assert!(config.autostart, "the only real entry must still apply");
    }

    #[test]
    fn empty_turn_omits_the_flag() {
        let config = Config {
            turn: String::new(),
            ..Config::default()
        };
        assert!(
            !config
                .agent_args(Path::new("id.key"), Path::new("pw.key"))
                .iter()
                .any(|argument| argument == "--turn")
        );
        assert!(
            !config
                .controller_args("482193776")
                .iter()
                .any(|argument| argument == "--turn")
        );
    }

    #[test]
    fn a_turn_list_must_contain_turn_urls() {
        assert!(
            Config::parse("[connection]\nturn=\n").is_ok(),
            "an empty turn value means direct only"
        );
        assert!(
            Config::parse("[connection]\nturn=turn:a.example.com:3478,turn:b.example.com:3478\n")
                .is_ok(),
            "a comma-separated list of turn: URLs is legal"
        );
        let error = Config::parse("[connection]\nturn=stun:a.example.com:3478\n")
            .expect_err("stun is not a TURN URL");
        assert!(format!("{error}").contains("turn"), "{error}");
    }

    #[test]
    fn stun_is_derived_from_the_first_udp_turn_url() {
        let config = Config {
            turn: "turn:1.2.3.4:3479?transport=udp,turn:5.6.7.8:3479".to_owned(),
            ..Config::default()
        };
        assert_eq!(config.stun_urls(), vec!["stun:1.2.3.4:3479".to_owned()]);
    }

    #[test]
    fn tcp_tls_and_portless_turn_urls_are_skipped_or_defaulted() {
        let tcp_and_portless = Config {
            turn: "turns:1.2.3.4:5349?transport=tcp,turn:5.6.7.8?transport=udp".to_owned(),
            ..Config::default()
        };
        assert_eq!(
            tcp_and_portless.stun_urls(),
            vec!["stun:5.6.7.8:3478".to_owned()],
            "a tcp/tls-only entry has no UDP port to ask, and a missing port defaults to 3478"
        );
        let empty = Config {
            turn: String::new(),
            ..Config::default()
        };
        assert!(empty.stun_urls().is_empty());
        let tcp_only = Config {
            turn: "turn:1.2.3.4:3479?transport=tcp".to_owned(),
            ..Config::default()
        };
        assert!(tcp_only.stun_urls().is_empty(), "tcp transport is skipped");
        let typo_port = Config {
            turn: "turn:1.2.3.4:abc?transport=udp".to_owned(),
            ..Config::default()
        };
        assert_eq!(
            typo_port.stun_urls(),
            vec!["stun:1.2.3.4:3478".to_owned()],
            "a non-numeric port is treated as missing, not appended a second time"
        );
    }

    #[test]
    fn both_engines_receive_the_derived_stun_url() {
        let config = Config::default();
        let agent = config.agent_args(Path::new("id.key"), Path::new("pw.key"));
        let controller = config.controller_args("123456789");
        for argv in [agent, controller] {
            let at = argv
                .iter()
                .position(|argument| argument == "--stun")
                .expect("--stun is passed");
            assert_eq!(argv[at + 1], "stun:101.37.215.153:3479");
        }
    }

    #[test]
    fn agent_args_follow_the_documented_order() {
        let config = Config::default();
        assert_eq!(
            config.agent_args(Path::new("identity.key"), Path::new("password.key")),
            strings(&[
                "--url",
                "wss://ws.wehuag.top/ws",
                "--turn",
                "turn:101.37.215.153:3479?transport=udp",
                "--stun",
                "stun:101.37.215.153:3479",
                "--fps",
                "60",
                "--bitrate",
                "8000000",
                "--max-bitrate",
                "8000000",
                "--display",
                "0",
                "--identity",
                "identity.key",
                "--events",
            ])
        );
    }

    #[test]
    fn a_fixed_password_adds_its_path_before_events() {
        let config = Config {
            fixed_password: true,
            ..Config::default()
        };
        let args = config.agent_args(Path::new("identity.key"), Path::new("password.key"));
        let flag = args
            .iter()
            .position(|argument| argument == "--fixed-password")
            .expect("the fixed password flag");
        assert_eq!(args[flag + 1], "password.key");
        assert_eq!(args.last().map(String::as_str), Some("--events"));
    }

    #[test]
    fn the_new_flags_default_to_off_and_round_trip() {
        let config = Config::default();
        assert!(!config.screen_off);
        assert!(!config.fixed_password);

        let config = Config {
            screen_off: true,
            fixed_password: true,
            ..Config::default()
        };
        assert_eq!(Config::parse(&config.to_ini()).expect("parse"), config);
        assert!(config.to_ini().contains("[privacy]"), "{}", config.to_ini());
        assert!(config.to_ini().contains("screen_off=true"));
        assert!(
            config.to_ini().contains("[security]"),
            "{}",
            config.to_ini()
        );
        assert!(config.to_ini().contains("fixed_password=true"));
    }

    #[test]
    fn controller_args_follow_the_documented_order() {
        let config = Config::default();
        assert_eq!(
            config.controller_args("482193776"),
            strings(&[
                "--url",
                "wss://ws.wehuag.top/ws",
                "--turn",
                "turn:101.37.215.153:3479?transport=udp",
                "--stun",
                "stun:101.37.215.153:3479",
                "--target",
                "482193776",
                "--password-stdin",
                "--events",
            ])
        );
    }

    #[test]
    fn to_ini_groups_the_keys_into_the_documented_sections() {
        let text = Config::default().to_ini();
        for section in [
            "[connection]",
            "[stream]",
            "[privacy]",
            "[security]",
            "[app]",
        ] {
            assert!(text.contains(section), "missing {section} in {text}");
        }
        assert!(text.contains("quality=balanced"), "{text}");
        assert!(text.contains("screen_off=false"), "{text}");
        assert!(text.contains("fixed_password=false"), "{text}");
        assert!(text.contains("autostart=false"), "{text}");
    }
}
