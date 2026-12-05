//! 跨 crate 契约：外壳构造的 argv 必须能被引擎的 `parse_options` 接受。
//!
//! 外壳不自己实现参数语义；这两个测试是防漂移的唯一保证——引擎新增/改名 flag 时这里会红，
//! 而不是等到用户点「开始」才发现子进程起不来。

#[test]
fn the_agent_accepts_the_arguments_the_shell_builds() {
    let config = reachly_client::config::Config::default();
    let args = config.agent_args(
        std::path::Path::new("identity.key"),
        std::path::Path::new("password.key"),
    );
    reachly_agent::app::parse_options(args).expect("agent must accept shell argv");
}

#[test]
fn the_controller_accepts_the_arguments_the_shell_builds() {
    let config = reachly_client::config::Config::default();
    let args = config.controller_args("482193776");
    reachly_controller::app::parse_options(args).expect("controller must accept shell argv");
}
