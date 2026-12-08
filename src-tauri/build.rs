//! 构建脚本：Windows 上为测试可执行文件嵌入 Common-Controls v6 应用清单。
//!
//! 单元测试用 `tauri::test` 的 `MockRuntime`，而 `Builder::build()` 会实例化
//! `Webview<R>` → `tauri_runtime_wry::Webview` → `tao`；后者导入了 comctl32 v6 的
//! `TaskDialogIndirect`。没有清单时，Windows 加载器会把 `comctl32.dll` 解析到系统
//! 自带的 v5 版本，测试进程直接以 `STATUS_ENTRYPOINT_NOT_FOUND`（0xc0000139）退出。
//!
//! 做法与 tauri 自身一致（`tauri-2.13.0/build.rs` 的 `embed_manifest_for_tests`）：
//! 生成一份最小清单，用 `/MANIFEST:EMBED` 嵌进测试可执行文件。
//! 只对 MSVC 目标生效——GNU 链接器不认这两个参数。
//!
//! 安全说明：`cargo:rustc-link-arg` **不会**传播给依赖方，它只作用于**本 crate 自己的**
//! 编译目标（测试可执行文件 / 二进制），依赖本 crate 的下游工程不受影响；
//! 本文件也没有引入任何 build-dependencies。

use std::path::PathBuf;

/// 只依赖 Common-Controls v6 的最小清单。
const MANIFEST: &str = r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity
        type="win32"
        name="Microsoft.Windows.Common-Controls"
        version="6.0.0.0"
        processorArchitecture="*"
        publicKeyToken="6595b64144ccf1df"
        language="*"
      />
    </dependentAssembly>
  </dependency>
</assembly>
"#;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" || target_env != "msvc" {
        return;
    }

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR 未设置"));
    let manifest = out_dir.join("windows-app-manifest.xml");
    std::fs::write(&manifest, MANIFEST).expect("写入 Windows 应用清单失败");

    // 链接器只认 Windows 风格的路径。
    let manifest = manifest.to_string_lossy().replace('/', "\\");
    println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg=/MANIFESTINPUT:{manifest}");
}
