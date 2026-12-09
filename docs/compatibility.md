# 兼容性

本文记录 `tauri-plugin-web-dev-bridge` v0.2.0 的**已验证**兼容矩阵、
MSRV（最低支持 Rust 版本）的来历、已知不支持项与替代方案。

> 「已验证」= 在本仓库的开发机上**实际跑过**，不是推断。
> 未在此列出的组合属于「未验证」，不代表不支持。

---

## 1. 已验证矩阵

### 1.1 Rust / Tauri

| 项 | 版本 | 验证方式 |
| --- | --- | --- |
| Tauri（Rust 侧） | **2.13.0** | `Cargo.toml` 写 `tauri = "2.10"`，本地 `Cargo.lock` 实际解析到 `2.13.0`；`cargo test` / `cargo clippy` / `cargo +1.92 check` 全部通过 |
| Rust（当前开发机） | 1.99.1 | `cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test` 全绿（140 个测试） |
| Rust（MSRV） | **1.92.0** | `rustup toolchain install 1.92` + `cargo +1.92 check --offline --all-targets` 通过（见 [§2](#2-msrv)） |
| Rust 编译目标 | `x86_64-pc-windows-msvc` | 本地开发机实测；CI 另跑 `ubuntu-latest` / `macos-latest` / `windows-latest` |

依赖声明是 `tauri = { version = "2.10", features = [] }`——
**下限是 2.10**，实际解析到哪个 minor 由消费方的 lockfile 决定（跟随 tauri 的兼容升级）。

### 1.2 前端

| 项 | 版本 | 验证方式 |
| --- | --- | --- |
| `@tauri-apps/api` | **v2**（任意 2.x） | shim 按官方 v2 的 `window.__TAURI_INTERNALS__` 形状实现：`invoke` / `transformCallback` / `unregisterCallback` / `runCallback` / `convertFileSrc` / `metadata` / `plugins` / `callbacks`，以及 `window.__TAURI_EVENT_PLUGIN_INTERNALS__.unregisterListener` |
| Node.js | **22 / 24** | CI 的 `frontend` job 在 Node 22 与 24 上各跑一遍完整前端检查。依赖树要求 Node >= 22.22.2（vitest 5 要求 >= 22.12，jsdom 30 要求 >= 22.22.2），**不支持 Node 20**（undici 8 在 Node 20 上无法启动） |
| pnpm | **10**（`packageManager` 固定）/ **12** | `package.json` 的 `packageManager` 固定为 `pnpm@10`；本地开发机用 pnpm 12.21.0 跑通全部前端检查 |
| TypeScript | ~6.0 | `pnpm type-check`（`tsc --noEmit`）通过 |
| Vitest | ^5.0 | `pnpm test`（103 个用例）/ `pnpm test:coverage` 通过 |
| Vite（peer） | `^5 \|\| ^6 \|\| ^7 \|\| ^8` | `peerDependencies`（optional） |
| 浏览器 | 任何支持 `fetch` / `AbortController` / `sessionStorage` 的现代浏览器 | – |

> 本包**不依赖** `@tauri-apps/api`——它是**应用**的依赖。
> 本包只负责替换 `window.__TAURI_INTERNALS__`，让应用里的 `@tauri-apps/api` 原样工作。

### 1.3 操作系统

| 平台 | 状态 | 备注 |
| --- | --- | --- |
| Windows | ✅ | 描述文件权限语义不同（没有 0600）；`build.rs` 只在 MSVC 目标上生效 |
| macOS | ✅ | CI 覆盖 |
| Linux | ✅ | CI 覆盖（需要 webkit2gtk 等系统库） |

---

## 2. MSRV

### 2.1 为什么是 1.92

MSRV **跟随实际解析到的 tauri 版本**，而不是插件自己拍一个数：

| tauri | 自身的 `rust-version` |
| --- | --- |
| 2.11.5 | `1.77.2` |
| **2.13.0**（当前解析结果） | **`1.92`** |

本仓库写的是 `tauri = "2.10"`，本地解析到 **2.13.0**，因此插件的 MSRV 必须是 **1.92**——
写一个更低的值（例如沿用 v0.1.x 的 `1.77.2`）会让依赖方在 1.9x 上**编译失败**，
而且失败信息指向依赖树里的 tauri，看起来与本插件无关，很难排查。

> 换言之：**MSRV 跟随 tauri 实际解析版本（2.13.0 需 1.92）**。
> 若你的 lockfile 把 tauri 锁在 2.11.5，那么实际可用的最低 Rust 版本是 1.77.2；
> 但 `Cargo.toml` 里声明的 `rust-version` 必须按**最坏情况**（2.13.0）写。

### 2.2 验证方式

```bash
rustup toolchain install 1.92
cd src-tauri
cargo +1.92 check --offline --all-targets
```

**实测结果**：通过（`Finished dev profile ... in 47.22s`）。

### 2.3 本仓库**不提交** `Cargo.lock`

本插件是**库 crate**（`crate-type = ["rlib"]`），按 crates.io 的官方建议**不提交**
`Cargo.lock`：

- 库不应该把传递依赖的版本**钉死**——消费方的 lockfile 才说了算；
- 提交锁文件会让库在升级传递依赖时反复产生无意义的 diff；
- 因此 CI 的 `audit` job 会在流水线里 `cargo generate-lockfile` 临时生成一份。

> 消费方**应以自己的 lockfile 为准**：你实际编译时解析到的 tauri 版本，
> 才是你实际需要满足的 MSRV。本仓库的 `rust-version` 写的是**最坏情况**
> （当前 tauri 2.13.0 要求的 1.92）。

### 2.4 CI 里的 MSRV job

CI 用 `dtolnay/rust-toolchain@1.92` 装同一条工具链，跑 `cargo check --all-targets`——
与上面的本地验证**完全一致**，因此「本地过了」不等于「CI 也会过」的窗口被关掉了。

⚠️ **这个 job 每次运行都会重新解析依赖**（仓库里没有锁文件），
因此它检的是「**今天**解析到的依赖树」能不能在 1.92 上编译。
这意味着：**一个与本插件完全无关的传递依赖抬高了 MSRV，也会让这个 job 变红**。

这是**有意的信号，而不是噪音**：

- 本插件声明的 `rust-version = "1.92"` 就是它对**当前**依赖树的承诺；
- 依赖解析一变（新的传递依赖发布），承诺可能就不成立了——
  这正是这个 job 要告诉我们的事情；
- 修法是**同步抬 `rust-version`**（或收紧依赖声明），
  而不是把 CI 的工具链版本钉死。钉工具链版本只会让「声明的 MSRV」与
  「实际能编译的依赖树」**静默地脱节**——那正是本节要避免的问题。

---

## 3. 已知不支持项与替代方案

| 不支持项 | 原因 | 替代方案 |
| --- | --- | --- |
| **独立窗口 / 子 webview 的事件目标** | 解析它们需要 tauri 的 `unstable` 特性；本插件**没有开启**（开启会通过 feature unification 影响消费方）。见 [protocol.md §3.1](./protocol.md#31-订阅目标target) | 用 `WebviewWindow{label}` 目标覆盖视图窗口；独立窗口请在应用侧把事件 `emit` 到 `App` 或某个视图窗口 |
| `convertFileSrc` 的真实转换 | 浏览器里没有 tauri 的 `asset://` 协议 | shim **原样返回路径**（`/tmp/logo.png` → `/tmp/logo.png`）。需要图片就由后端命令返回可访问的 URL 或 base64 |
| **嵌套**的二进制参数/负载 | 官方 IPC 序列化会把嵌套的 `ArrayBuffer` / TypedArray 变成**数字数组**；本插件与之对齐，不额外发明格式 | 顶层二进制走 `argsBase64` / `encoding: "base64"`；对象里的二进制字段走 Channel 的 `raw`（**只覆盖一层**） |
| `Transfer-Encoding: chunked` 请求体 | 没有 `Content-Length` 就无法确定请求边界（请求走私风险） | 请求必须带 `Content-Length`；桥返回 `400` |
| `Expect: 100-continue` | 未实现 | 客户端不要发这个头 |
| HTTP/1.1 以外的持久连接特性 | 只实现了 keep-alive 的最小子集 | HTTP/1.0 客户端会收到 `Connection: close`（符合预期） |
| 多 webview 标签的**自动**选择 | 桥只承载一个 webview 标签的 IPC | 用 `Builder::webview_label("...")` 与前端 `webviewLabel` **显式**指定 |
| 桥的请求 / 响应录制与回放 | 路线图项 | – |
| 一个客户端同时用 SSE 与短轮询 | 同一批事件会被两条通道重复消费 | 二选一；已 poll 过的客户端开 SSE 会拿到 `409` |
| Bridge 的请求在应用**退出后**继续 | 桥活在应用进程里 | 应用退出时描述文件被删除，前端探活失败并给出明确提示 |

---

## 4. `src-tauri/build.rs` 的作用

`build.rs` 只做一件事：**在 Windows（MSVC 目标）上为测试可执行文件嵌入
Common-Controls v6 应用清单**。

- 单元测试用 `tauri::test` 的 `MockRuntime`，而 `Builder::build()` 会实例化
  `Webview<R>` → `tao`，后者导入 comctl32 v6 的 `TaskDialogIndirect`。
  没有清单时，Windows 加载器会把 `comctl32.dll` 解析到系统自带的 v5 版本，
  测试进程直接以 `STATUS_ENTRYPOINT_NOT_FOUND`（0xc0000139）退出；
- 做法与 tauri 自身一致：生成一份最小清单，用 `/MANIFEST:EMBED` 嵌进测试可执行文件；
- **只对 MSVC 目标生效**（GNU 链接器不认这两个参数）。

### 4.1 它**不会**传播给依赖方

`cargo:rustc-link-arg` **不会**传播给依赖本 crate 的下游工程——
它只作用于**本 crate 自己的**编译目标。`build.rs` 也没有引入任何 build-dependencies。

因此：**依赖本插件的应用不会**被塞进这份清单，也**不会**因此多出任何链接参数。
副作用仅限于**本 crate 自己的测试可执行文件**（`cargo test` 编译出来的那几个）。
本插件的 `crate-type` 是 `["rlib"]`（见 [§5](#5-版本与发布节奏)），不产出 `cdylib` / `staticlib`，
因此**不存在**「给 cdylib/staticlib 多嵌一份清单资源」这回事。

---

## 5. 版本与发布节奏

| 项 | 规则 |
| --- | --- |
| Rust crate 版本 | `src-tauri/Cargo.toml` 的 `version` |
| npm 包版本 | `package.json` 的 `version` |
| 两者 | **必须一致**；`release.yml` 会在打 tag 时校验（tag `vX.Y.Z` ↔ 两处 `X.Y.Z`） |
| 破坏性变更 | 只在 major 版本发布（CHANGELOG 的 **Breaking** 段） |
| 兼容升级 | 跟随 tauri 的 minor 升级（`tauri = "2.10"` 允许 `2.10.x` ~ `2.x`） |
| `crate-type` | `["rlib"]`——本插件是**库**，不需要产出 `cdylib` / `staticlib` |
