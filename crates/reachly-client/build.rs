//! 构建脚本：把 Windows 资源（应用图标、版本信息、应用程序清单）编进 `Reachly.exe`。
//!
//! 资源只改 PE 的外观与运行时行为（Common-Controls 6.0 主题、DPI 感知、UTF-8 代码页），
//! 不参与 Rust 代码，因此放在 build script 里：`embed-resource` 调 `windres` 生成 `.res`
//! 再交给链接器。清单必须嵌进 exe，不能作为外部文件分发，否则原生控件会退回经典外观。
//!
//! `windres` 从 PATH 查找：构建前置要求 PATH 含 MinGW 的 bin 目录（见 AGENTS.md「构建前置」）。

fn main() {
    // 资源文件改动要触发重编；图标由 scripts/make-icon.py 生成后同样需要重嵌。
    // 显式列全依赖，避免 Cargo 退化为扫描整个构建根。
    println!("cargo:rerun-if-changed=assets/reachly.rc");
    println!("cargo:rerun-if-changed=assets/reachly.manifest");
    println!("cargo:rerun-if-changed=assets/reachly.ico");

    // 找不到 windres 或资源编译失败都必须让构建失败：没有清单时按钮会退回经典外观，
    // 那正是本任务要修掉的缺陷，不能像装饰性资源那样静默跳过（`manifest_required` 把
    // NotAttempted 也算失败；`manifest_optional` 会吞掉缺编译器的情况）。
    if let Err(error) =
        embed_resource::compile("assets/reachly.rc", embed_resource::NONE).manifest_required()
    {
        panic!("cannot embed assets/reachly.rc: {error}");
    }
}
