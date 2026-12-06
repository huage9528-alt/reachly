//! 版本资源必须跟着 crate 版本走。
//!
//! `Reachly.exe` 的 ProductVersion 来自 `assets/reachly.rc`，而安装包脚本用
//! `Cargo.toml` 的版本与它比对：两边漂移时打包会在构建完之后才失败，或者装出来的
//! 「应用和功能」显示旧版本。这个测试把漂移提前到 `cargo test`。

/// `FILEVERSION a,b,c,0` 里的三段，来自 `CARGO_PKG_VERSION`。
fn expected_file_version() -> String {
    let version = env!("CARGO_PKG_VERSION");
    let mut parts = version.split('.');
    let major = parts.next().expect("version has a major component");
    let minor = parts.next().expect("version has a minor component");
    let patch = parts.next().expect("version has a patch component");
    format!("FILEVERSION {major},{minor},{patch},0")
}

#[test]
fn the_version_resource_matches_the_crate_version() {
    let rc = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/assets/reachly.rc"
    ))
    .expect("assets/reachly.rc is readable");
    let expected = expected_file_version();
    assert!(
        rc.contains(&expected),
        "assets/reachly.rc must declare `{expected}` for version {}",
        env!("CARGO_PKG_VERSION")
    );
    let expected_string = format!("\"FileVersion\", \"{}.0\"", env!("CARGO_PKG_VERSION"));
    assert!(
        rc.contains(&expected_string),
        "assets/reachly.rc must declare `{expected_string}`"
    );
}
