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
//! 编译目标，依赖本 crate 的下游工程不受影响；本文件也没有引入任何 build-dependencies。
//!
//! ## 两条「本来想改、实测改不了」的地方（都留了证据）
//!
//! ### 1. 为什么不给 `/MANIFESTINPUT:` 的路径加引号
//!
//! 评审担心「项目路径含空格时 MSVC 会截断参数」。实测（MSVC 19.x / link.exe）：
//! - **加引号会直接把链接打挂**：rustc 把 link 参数按 Windows 命令行规则转义，
//!   内层的 `"` 变成字面量，link.exe 于是把引号当成文件名的一部分，
//!   报 `LNK1104: 无法打开文件""C:\...\windows-app-manifest.xml""`
//!   （本仓库实测复现，见任务 1 报告 §3.5）；
//! - **不加引号反而没问题**：rustc 调用 MSVC 链接器时会把含空格的**整个参数**
//!   引用成一个 argv 元素，link.exe 收到的就是完整的路径。
//!   实测：把工程放在 `…\sp ace2\` 下用无引号写法，链接成功。
//!
//! 所以这里保持无引号写法（与 tauri 自身一致）。
//!
//! ### 2. 为什么不用 `cargo:rustc-link-arg-tests`
//!
//! `cargo:rustc-link-arg-tests` 只作用于**集成测试目标**（`[[test]]`）：
//! - 本包的单元测试在 `src/*.rs` 里（`cargo test --lib` 编译出的 lib 测试 harness），
//!   **不在**该指令的作用范围内——清单不会进单元测试可执行文件，
//!   Windows 上会重新出现 0xc0000139；
//! - 而且本包没有集成测试目标，用该指令 cargo 会直接报错
//!   「the package … does not have a test target」。
//!
//! cargo 没有「只作用于 lib 单元测试 harness」的链接参数指令，
//! 因此这里保留无限定写法：它会一并落到本 crate 产出的**所有**编译目标上。
//!
//! 本插件的 `crate-type` 是 `["rlib"]`（见 `Cargo.toml`）——**不产出**
//! `cdylib` / `staticlib`，因此实际受影响的只有本 crate 自己的测试可执行文件。
//! （而且 `cargo:rustc-link-arg` **不会**传播给依赖方，见上文。）
//! 换来的是单元测试可执行文件确实拿到了清单。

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
    // 路径**不加引号**：rustc 会把含空格的整个参数引用成一个 argv 元素，
    // link.exe 因此能拿到完整路径；手动加引号反而会让 link.exe
    // 把引号当成文件名的一部分而报 LNK1104（见模块注释）。
    let manifest = manifest.to_string_lossy().replace('/', "\\");
    println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg=/MANIFESTINPUT:{manifest}");
}
