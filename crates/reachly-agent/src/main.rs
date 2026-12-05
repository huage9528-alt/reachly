//! `reachly-agent`：受控端可执行文件。
//!
//! 本文件只做进程级装配：初始化 DPI 感知、解析命令行、按模式安装日志、建 tokio 运行时与
//! 退出码映射；会话装配（显示器、采集、编码、信令、注入桥接）在 [`reachly_agent::app`]，
//! 其模块文档是生命周期与线程模型的权威说明。

use std::process::ExitCode;

use reachly_agent::app::{StdoutOutput, init_logging, parse_options, print_usage, run};
use reachly_capture_win::display::init_process_dpi_awareness;

fn main() -> ExitCode {
    // DPI awareness must be process state before any display enumeration (plan: physical pixels).
    if let Err(error) = init_process_dpi_awareness() {
        // Error text goes to stderr so scripts can separate it from the evidence on stdout.
        eprintln!("reachly-agent: {error}");
        return ExitCode::FAILURE;
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args
        .iter()
        .any(|argument| argument == "--help" || argument == "-h")
    {
        print_usage();
        return ExitCode::SUCCESS;
    }
    let options = match parse_options(args) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("reachly-agent: {error}");
            return ExitCode::FAILURE;
        }
    };
    // Logging is installed after parsing because the writer depends on the mode: the supervised
    // engine (`--events`) logs to stderr for the shell's `agent.log`, the CLI keeps stdout.
    // Nothing logs before this point (parse errors already went to stderr).
    init_logging(options.events);

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("reachly-agent: {error}");
            return ExitCode::FAILURE;
        }
    };
    let out = StdoutOutput;
    match runtime.block_on(run(options, &out)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("reachly-agent: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use reachly_agent::app::{
        ActiveDisplay, AgentOptions, DEFAULT_BITRATE_BPS, DEFAULT_DISPLAY, DEFAULT_FPS,
        DEFAULT_URL, SessionEnd, adaptive_line, bitrate_summary, effective_bitrate_limits,
        parse_options, random_one_time_password, send_display_list, session_config,
        session_end_for,
    };
    use reachly_agent::{AdaptivePolicy, AgentCounters, StageStatus};
    use reachly_capture_win::display::{Display, DisplayId};
    use reachly_protocol::input::{self, InputEvent};
    use reachly_session::{CtrlSend, CtrlSender, IcePolicy};
    use reachly_transport::{TransportError, TransportEvent};
    use std::sync::{Arc, Mutex};

    /// Collects the records the agent sends on `ctrl`.
    struct RecordingCtrlSender {
        records: Arc<Mutex<Vec<Bytes>>>,
    }

    #[async_trait::async_trait]
    impl CtrlSend for RecordingCtrlSender {
        async fn send(&self, bytes: Bytes) -> Result<(), TransportError> {
            self.records
                .lock()
                .expect("the test record queue is not poisoned")
                .push(bytes);
            Ok(())
        }
    }

    fn fake_display(index: usize) -> Display {
        Display {
            id: DisplayId(index + 1),
            name: format!("fake-display-{index}"),
            width: 1_920,
            height: 1_080,
            is_primary: index == 0,
            is_virtual: false,
            adapter_luid: 0,
        }
    }

    async fn sent_display_list(active: usize, count: usize) -> InputEvent {
        let records = Arc::new(Mutex::new(Vec::new()));
        let sender = CtrlSender::new(Arc::new(RecordingCtrlSender {
            records: Arc::clone(&records),
        }));
        let active_display = ActiveDisplay {
            index: active,
            display: fake_display(active),
            count,
        };
        assert!(send_display_list(&sender, &active_display, "test-session").await);
        let records = records
            .lock()
            .expect("the test record queue is not poisoned");
        assert_eq!(records.len(), 1, "one DisplayList per success");
        input::decode(&records[0]).expect("the record is a valid ctrl record")
    }

    #[tokio::test]
    async fn the_display_list_reports_the_active_index_and_display_count() {
        assert_eq!(
            sent_display_list(1, 3).await,
            InputEvent::DisplayList {
                active: 1,
                count: 3
            }
        );
        assert_eq!(
            sent_display_list(0, 1).await,
            InputEvent::DisplayList {
                active: 0,
                count: 1
            }
        );
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn cli_defaults_match_the_brief() {
        let options = parse_options(args(&[])).expect("empty args use defaults");
        assert_eq!(
            options,
            AgentOptions {
                url: DEFAULT_URL.to_owned(),
                display: DEFAULT_DISPLAY,
                fps: DEFAULT_FPS,
                bitrate_bps: DEFAULT_BITRATE_BPS,
                max_bitrate_bps: DEFAULT_BITRATE_BPS,
                relay_bitrate_bps: reachly_agent::RELAY_MAX_BITRATE_BPS,
                password: None,
                fixed_password: None,
                diagnostic_cursor: false,
                stun_urls: Vec::new(),
                turn_urls: Vec::new(),
                ice_policy: None,
                identity: None,
                events: false,
            }
        );
    }

    #[test]
    fn cli_parses_every_option() {
        let options = parse_options(args(&[
            "--url",
            "ws://127.0.0.1:18080/ws",
            "--display",
            "1",
            "--fps",
            "30",
            "--bitrate",
            "4000000",
            "--max-bitrate",
            "6000000",
            "--relay-bitrate",
            "5000000",
            "--password",
            "12345678",
            "--stun",
            "stun:stun.example.com:3478",
            "--turn",
            "turn:a.example.com:3478?transport=udp,turn:b.example.com:3478",
            "--ice-policy",
            "relay",
        ]))
        .expect("all options parse");
        assert_eq!(
            options,
            AgentOptions {
                url: "ws://127.0.0.1:18080/ws".to_owned(),
                display: 1,
                fps: 30,
                bitrate_bps: 4_000_000,
                max_bitrate_bps: 6_000_000,
                relay_bitrate_bps: 5_000_000,
                password: Some("12345678".to_owned()),
                fixed_password: None,
                diagnostic_cursor: false,
                stun_urls: vec!["stun:stun.example.com:3478".to_owned()],
                turn_urls: vec![
                    "turn:a.example.com:3478?transport=udp".to_owned(),
                    "turn:b.example.com:3478".to_owned(),
                ],
                ice_policy: Some(IcePolicy::Relay),
                identity: None,
                events: false,
            }
        );
    }

    #[test]
    fn a_fixed_password_flag_is_parsed_and_conflicts_with_password() {
        let options = parse_options(args(&["--fixed-password", "pw.key"])).expect("parse");
        assert_eq!(
            options.fixed_password,
            Some(std::path::PathBuf::from("pw.key"))
        );

        let conflict = parse_options(args(&[
            "--password",
            "12345678",
            "--fixed-password",
            "pw.key",
        ]))
        .expect_err("conflict");
        assert!(conflict.contains("mutually exclusive"), "{conflict}");
    }

    #[test]
    fn a_fixed_password_sets_the_rejection_delay() {
        let fixed = AgentOptions {
            fixed_password: Some(std::path::PathBuf::from("pw.key")),
            ..AgentOptions::default()
        };
        assert_eq!(
            session_config(&fixed).rejection_delay,
            std::time::Duration::from_secs(2)
        );
        assert_eq!(
            session_config(&AgentOptions::default()).rejection_delay,
            std::time::Duration::ZERO
        );
    }

    #[test]
    fn the_hard_ceiling_clamps_both_the_target_and_the_relay_ceiling() {
        let defaults = parse_options(args(&[])).expect("defaults parse");
        assert_eq!(
            effective_bitrate_limits(&defaults),
            (8_000_000, 8_000_000),
            "the defaults keep the current 8 Mbit/s target and relay ceiling"
        );

        let over_target =
            parse_options(args(&["--bitrate", "12000000", "--max-bitrate", "8000000"]))
                .expect("over-target flags parse");
        assert_eq!(
            effective_bitrate_limits(&over_target),
            (8_000_000, 8_000_000),
            "the requested 12 Mbit/s target is clamped to --max-bitrate"
        );

        let lower_relay = parse_options(args(&[
            "--bitrate",
            "12000000",
            "--max-bitrate",
            "8000000",
            "--relay-bitrate",
            "6000000",
        ]))
        .expect("relay flags parse");
        assert_eq!(
            effective_bitrate_limits(&lower_relay),
            (8_000_000, 6_000_000),
            "a relay ceiling below the hard ceiling is kept"
        );

        let relay_above_max = parse_options(args(&[
            "--relay-bitrate",
            "8000000",
            "--max-bitrate",
            "6000000",
        ]))
        .expect("clamped relay flags parse");
        assert_eq!(
            effective_bitrate_limits(&relay_above_max),
            (6_000_000, 6_000_000),
            "the relay ceiling is min(--relay-bitrate, --max-bitrate)"
        );
    }

    #[test]
    fn the_summary_line_exposes_effective_relay_and_adaptive_bitrates() {
        let counters = AgentCounters::new();
        counters.update_status(StageStatus {
            bitrate_bps: 4_000_000,
            ..StageStatus::default()
        });
        let stats = counters.snapshot();
        let policy = AdaptivePolicy::new(8_000_000);
        let line = bitrate_summary(&stats, adaptive_line(&policy), Some(true));
        assert_eq!(line.effective_bitrate_bps, 4_000_000);
        assert_eq!(line.relay, "true");
        assert_eq!(line.adaptive, 8_000_000);
    }

    #[test]
    fn ice_urls_are_repeatable_and_comma_separated() {
        let options = parse_options(args(&[
            "--stun",
            "stun:a.example.com:3478",
            "--stun",
            "stun:b.example.com:3478",
            "--turn",
            "turn:a.example.com:3478",
            "--turn",
            "turn:b.example.com:3478,turn:c.example.com:3478",
        ]))
        .expect("URLs parse");
        assert_eq!(options.stun_urls.len(), 2);
        assert_eq!(options.turn_urls.len(), 3);
        assert!(options.turn_urls[2].starts_with("turn:c."));
        assert!(
            parse_options(args(&["--turn", "turn:a,,turn:b"])).is_err(),
            "an empty URL in a comma list must be rejected"
        );
    }

    #[test]
    fn the_ice_policy_defaults_to_the_session_derivation_and_can_be_overridden() {
        let configured = session_config(
            &parse_options(args(&["--turn", "turn:a.example.com:3478"])).expect("TURN URL parses"),
        );
        assert_eq!(
            configured.ice_policy,
            IcePolicy::AllowRelay,
            "a configured TURN URL defaults to allow-relay"
        );

        let direct = session_config(
            &parse_options(args(&[
                "--turn",
                "turn:a.example.com:3478",
                "--ice-policy",
                "direct",
            ]))
            .expect("explicit policy parses"),
        );
        assert_eq!(
            direct.ice_policy,
            IcePolicy::Direct,
            "an explicit --ice-policy wins over the derived default"
        );

        let without_turn = session_config(&parse_options(args(&[])).expect("defaults parse"));
        assert_eq!(without_turn.ice_policy, IcePolicy::Direct);
        assert!(
            parse_options(args(&["--ice-policy", "turbo"])).is_err(),
            "unknown policies must be rejected instead of silently ignored"
        );
    }

    #[test]
    fn the_cursor_diagnostic_flag_is_off_by_default_and_does_not_consume_a_value() {
        assert!(
            !parse_options(args(&[]))
                .expect("empty args use defaults")
                .diagnostic_cursor,
            "the acceptance diagnostic must be off by default"
        );
        let options = parse_options(args(&["--password", "12345678", "--diagnostic-cursor"]))
            .expect("the flag parses");
        assert!(options.diagnostic_cursor);
    }

    #[test]
    fn cli_rejects_bad_input() {
        assert!(
            parse_options(args(&["--display"]))
                .expect_err("missing value")
                .contains("missing value")
        );
        assert!(
            parse_options(args(&["--bogus", "1"]))
                .expect_err("unknown flag")
                .contains("unknown argument")
        );
        assert!(
            parse_options(args(&["--fps", "sixty"]))
                .expect_err("invalid number")
                .contains("invalid value")
        );
        for bad in [
            ["--fps", "0"],
            ["--bitrate", "0"],
            ["--max-bitrate", "0"],
            ["--relay-bitrate", "0"],
            ["--url", ""],
        ] {
            let error = parse_options(args(&bad)).expect_err("invalid value");
            assert!(!error.is_empty(), "arguments {bad:?} must be rejected");
        }
    }

    #[test]
    fn the_generated_password_is_eight_decimal_digits() {
        let password = random_one_time_password().expect("generate a password");
        assert_eq!(password.len(), 8);
        assert!(password.bytes().all(|byte| byte.is_ascii_digit()));
    }

    #[test]
    fn an_empty_password_is_rejected_at_the_cli() {
        let error = parse_options(args(&["--password", ""])).expect_err("empty password");
        assert_eq!(error, "--password must not be empty");
    }

    #[test]
    fn a_disconnected_transport_is_handled_by_ice_restart_but_a_failure_ends_the_session() {
        assert_eq!(
            session_end_for(&TransportEvent::Disconnected),
            None,
            "a transient disconnect must reach the ICE restart policy, not end the pipeline"
        );
        assert_eq!(
            session_end_for(&TransportEvent::Failed("ice failed".to_owned())),
            Some(SessionEnd::TransportFailed)
        );
        assert_eq!(
            session_end_for(&TransportEvent::Connected),
            None,
            "healthy events must not end the session"
        );
        assert_eq!(session_end_for(&TransportEvent::RemoteTrackOpened), None);
    }
}
