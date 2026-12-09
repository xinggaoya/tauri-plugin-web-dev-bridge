# 贡献指南

感谢你考虑为 `tauri-plugin-web-dev-bridge` 做贡献。

## 开发环境

| 组件 | 版本 | 说明 |
| --- | --- | --- |
| Rust | **MSRV 1.92+**（推荐 stable） | MSRV 跟随实际解析到的 tauri 版本（2.13.0 需 1.92），见 [docs/compatibility.md](./docs/compatibility.md) |
| Node.js | **22.22.2+**（或 24.15+） | `package.json` 的 `engines.node` 就是 `>=22.22.2`；依赖树（vitest 5 / jsdom 30 / undici 8）不再支持 Node 20 |
| pnpm | **10**（`packageManager` 固定）/ 12 | 仓库用 `corepack enable` 起的 pnpm 10；pnpm 12 也实测可用 |

```bash
corepack enable   # 用 package.json 里钉住的 pnpm 版本
```

## 本地开发

```bash
git clone https://github.com/xinggaoya/tauri-plugin-web-dev-bridge.git
cd tauri-plugin-web-dev-bridge

# Rust 侧
cd src-tauri
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
cd ..

# 前端侧
pnpm install
pnpm type-check
pnpm test
pnpm test:coverage
pnpm run build                 # 重建 dist/（必须与 src/ 同步）
pnpm exec prettier --check "**/*.{ts,json}"
```

### MSRV 自检

改动依赖后，请确认 MSRV 仍然成立：

```bash
rustup toolchain install 1.92
cd src-tauri && cargo +1.92 check --all-targets
```

CI 里的 MSRV job 用的是**同一条**工具链跑同一条命令。

## 代码风格

- **Rust**：`cargo fmt` 默认风格；clippy 必须零告警（CI 用 `-D warnings` 卡）。
- **TypeScript**：2 空格、单引号、无分号、行宽 100；由 `prettier` 统一格式化
  （`pnpm run format`）。
- **注释写「为什么」，不写「做了什么」**。尤其是反直觉的设计（例如事件通道为什么用短轮询
  而不是 SSE），请在代码里留下原因，避免后人「优化」回去。

## 提交信息

遵循 Conventional Commits：

```
feat: 支持自定义桥端口
fix: 修复事件名非法时导致应用 panic
docs: 补充跨平台说明
chore: 升级 tauri 依赖
```

## 提交 PR 前

确保以下全部通过（**没有 `pnpm lint` 这个脚本**，格式检查用 `pnpm run format:check`）：

```bash
pnpm type-check && pnpm test && pnpm test:coverage && pnpm run format:check && pnpm run build
cd src-tauri && cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test
```

另外，`dist/` 随仓库提交（让 git 依赖「即装即用」），因此**改了 `src/` 就必须重建产物**：

```bash
pnpm run build
git diff --exit-code -- dist   # 应当干净
```

CI 也会校验这一点。

## 改协议时

线路协议的任何改动都要**同时**更新：

1. `docs/protocol.md`（权威契约）；
2. `CHANGELOG.md`（破坏性变更写进 **Breaking** 段）；
3. Rust 侧的实现**与**前端实现（两端必须一起改）；
4. 相应的测试。

改事件语义、限额、超时、状态码或错误体时，请先开 issue 讨论。

## 兼容性约定

本插件跟随 **Tauri v2** 的 minor 版本：

- `tauri = "2.10"` —— 允许 `2.10.x` ~ `2.x` 的兼容升级；
- `rust-version` 跟随**实际解析到的** tauri 版本（2.13.0 → 1.92）；
- 破坏性变更只在 major 版本发布。

## 需要讨论的改动

以下改动请**先开 issue 讨论**，不要直接开 PR：

- 事件通道模型（当前是短轮询，改成 SSE / WebSocket 会影响自动化工具的 networkidle 判定）；
- IPC 合成方式（当前依赖 `Webview::on_message` + `App::invoke_key`）；
- 鉴权模型（当前默认两层：`Host` + `Origin`；`X-Bridge-Token` 是**可选的第三层**，
  默认关闭、用 `Builder::require_token(true)` 开启）；
- Channel 的转发通道（当前走核心事件插件的 `emit`）；
- 桥的默认端口与描述文件位置；
- 限额与超时常量。

## 报告安全问题

请勿用公开 issue 报告安全漏洞，见 [SECURITY.md](./SECURITY.md)。
