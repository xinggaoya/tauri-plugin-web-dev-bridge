<div align="center">

# tauri-plugin-web-dev-bridge

**让普通浏览器直连运行中的 Tauri v2 应用，拿到真实数据。**

[English](./README.en.md) · [协议契约](./docs/protocol.md) · [兼容性](./docs/compatibility.md) · [架构](./docs/architecture.md) · [问题反馈](https://github.com/xinggaoya/tauri-plugin-web-dev-bridge/issues)

[![CI](https://github.com/xinggaoya/tauri-plugin-web-dev-bridge/actions/workflows/ci.yml/badge.svg)](https://github.com/xinggaoya/tauri-plugin-web-dev-bridge/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/tauri-plugin-web-dev-bridge.svg)](https://crates.io/crates/tauri-plugin-web-dev-bridge)
[![npm](https://img.shields.io/npm/v/tauri-plugin-web-dev-bridge.svg)](https://www.npmjs.com/package/tauri-plugin-web-dev-bridge)
[![License](https://img.shields.io/crates/l/tauri-plugin-web-dev-bridge.svg)](./LICENSE)

</div>

## 一句话

把前端页面丢进浏览器调试 Tauri 应用时，页面能打开，但每一个后端调用都会炸。
本插件在应用进程内架起一座**本地调试桥**，让浏览器能驱动**正在运行的**应用——
而且拿到的是**真实数据**（真实数据库、真实内核查询、真实事件流），不是任何形式的前端 mock。

## 最小可用示例（三步）

**1. Rust：注册插件并启动桥**

```rust
// src-tauri/src/lib.rs
tauri::Builder::default()
    .plugin(tauri_plugin_web_dev_bridge::Builder::new().build())
    .setup(|app| {
        tauri_plugin_web_dev_bridge::start(app)?;
        Ok(())
    })
    .run(tauri::generate_context!())
```

**2. 前端：挂载前装一行 shim**

```ts
// src/main.ts
import { installWebDevBridge } from 'tauri-plugin-web-dev-bridge'

installWebDevBridge()
```

**3. 跑起来**

```bash
pnpm tauri dev
```

然后用**普通浏览器**打开你的 vite dev server 地址（vite 默认 `http://localhost:5173`），
页面就能像在桌面窗口里一样工作，并拿到真实数据。

> **需要 vite 插件吗？** 默认**不需要**。
> Rust 侧默认监听 `6222`，前端会兜底探测这个端口；
> 只有当 `6222` **被占用**、Rust 侧退化为随机端口时，才需要在 `vite.config.ts` 里
> 注册 `webDevBridgeVitePlugin()`（见[第 3 步](#3-让-dev-server-能发现桥的端口可选)）。
>
> **这一条以未开启令牌校验为前提** —— 开启 `require_token(true)` 后，前端需要描述文件里的令牌，
> 而令牌只能通过 vite 发现路由拿到（或手动 `installWebDevBridge({ token })` 显式传入）。

## 它解决什么问题

Tauri 应用的端逻辑只能通过 `window.__TAURI_INTERNALS__.invoke()` 触达后端。
在桌面端，这条通路最终落到 WebView 的 `ipc://` 自定义协议上——**普通浏览器访问不到**。

于是把前端页面丢到浏览器里调试时：

```
TypeError: Cannot read properties of undefined (reading 'transformCallback')
TypeError: Cannot read properties of undefined (reading 'invoke')
```

页面一片空白，开发者只能反复「改代码 → 重新打包桌面端 → 点一下 → 看日志」，
调试一个 UI 问题要付出十分钟的构建等待。

本插件把这条通路**延伸**到普通浏览器：

```text
浏览器  ──HTTP POST /invoke──▶  桥（127.0.0.1:port）
                                   │  合成 InvokeRequest（带 invoke_key）
                                   ▼
                                运行中的 Tauri App
                                   │  真实命令处理器 / 真实 gRPC / 真实 SQLite
                                   ▼
浏览器  ◀──JSON 响应───────────  桥

浏览器  ◀──短轮询 /events─────  桥 ◀──Rust Listener◀──app.emit(...)
```

关键点：走的是应用**自己的**命令处理器，因此浏览器里的每一次点击都等价于在桌面窗口里点击——
切换节点会真的切换内核、写入配置会真的落库。

## 为什么能合成 IPC 消息

Tauri v2 把两个关键 API 做成了公开的：

| API | 作用 |
| --- | --- |
| [`tauri::webview::Webview::on_message`] | 公开方法，可以手工投递一条 IPC 请求 |
| [`tauri::App::invoke_key`] | 公开方法，官方注释写着 *"Gets the invoke key that must be referenced when using `crate::webview::InvokeRequest`"* |

桥据此构造一条与 WebView **完全等价**的 `InvokeRequest`，
让它走**同一套**命令分发、ACL 校验与错误处理逻辑。

## 特性

- **真实数据**：不是 mock，浏览器里看到的就是真实数据库 / 真实内核 gRPC 查询 / 真实事件流。
- **零业务改动**：只替换 `window.__TAURI_INTERNALS__`，`@tauri-apps/api` 原样工作。
- **Tauri 环境无感**：`installWebDevBridge()` 在桌面端是**空操作**，不改动任何全局状态。
- **AI 自动化友好**：事件用**短轮询**而非长连接，自动化工具的 *networkidle* 判定能正常达成
  （实测 `agent-browser open` 从挂起 >300s 降到约 1.1s）。
- **按标签页隔离**：每个浏览器上下文有独立的监听器与事件队列，多标签页互不串扰。
- **可选鉴权**：默认**不**要求令牌（本地调试工具，便利性优先）；
  需要时用 `Builder::require_token(true)` 开启，令牌每次启动重新生成。
- **支持 Channel 与二进制**：Rust → 前端的 `Channel` 推送可用；二进制响应以 base64 信封透传。
- **可 curl**：桥的 HTTP 接口是一等公民，命令行调试同样顺手。
- **dev-only**：release 构建自动跳过；HTTP 服务只监听 `127.0.0.1`。

## 安装

### Rust

```toml
[dependencies]
tauri-plugin-web-dev-bridge = "0.2"
```

<details>
<summary>从 Git 依赖（registry 尚未发布时用这个）</summary>

```toml
[dependencies]
tauri-plugin-web-dev-bridge = { git = "https://github.com/xinggaoya/tauri-plugin-web-dev-bridge", tag = "v0.2.0" }
```

</details>

### 前端

```bash
npm install tauri-plugin-web-dev-bridge
# pnpm add tauri-plugin-web-dev-bridge
```

> registry 尚未发布时，请用下面的 Git 依赖方式。

<details>
<summary>从 Git 依赖（想用未发布版本时）</summary>

```bash
npm i "git+https://github.com/xinggaoya/tauri-plugin-web-dev-bridge.git#v0.2.0"
```

> ⚠️ **请务必写 `git+https://`，不要写 `github:owner/repo`**。
> pnpm 会把 `github:` 归一化成 `git+ssh://git@github.com/...` 并写进 lock 文件，
> 于是 CI / 匿名环境会以 `git@github.com: Permission denied (publickey)` 失败。
> 写成 `git+https://` 时 pnpm 会改用 codeload 的 HTTPS tarball，
> 消费方无需任何 git 或 SSH 配置。

</details>

> **关于产物形态**：npm 包携带**编译产物**（`dist/`，随仓库提交），因此：
> - git 依赖**不会**触发 `prepare` 脚本，消费方无需配置任何 `allowBuilds` 白名单；
> - `vite.config.ts` 由 Node 直接加载，而 Node 无法剥离 `node_modules` 下 TypeScript 的类型，
>   所以包内必须自带可执行的 `.js`。
>
> 源码在 `src/`，类型声明在 `dist/*.d.ts`；改动源码后请执行 `pnpm run build` 并提交产物
> （CI 会校验 `dist/` 与 `src/` 同步）。

## 用法

> **最小路径 = 第 1 步 + 第 2 步 + 第 4 步。**
> 第 3 步是**可选增强**，只在默认端口被占用时才需要。

### 1. 注册插件并在 `setup` 钩子里启动

```rust
tauri::Builder::default()
    .plugin(tauri_plugin_web_dev_bridge::Builder::new().build())
    .setup(|app| {
        tauri_plugin_web_dev_bridge::start(app)?;
        Ok(())
    })
    .run(tauri::generate_context!())
```

> **为什么不在插件的 `initialize` 钩子里启动？**
> 一是 `invoke_key` 只在 `App<Wry>` 上公开（`AppHandle` 上没有）；
> 二是 Tauri 的顺序是「先 `initialize_plugins`，再建窗口，最后跑应用 `setup`」，
> 只有应用 `setup` 执行时 webview 才存在。

`start()` 的返回类型是 `Result<Option<BridgeHandle>, BridgeError>`：

- `Ok(None)`：桥被禁用（release 构建默认如此）；
- `Ok(Some(handle))`：启动成功（`handle` 里有 `port` / `url` / `token` / `descriptor_path`）；
- `Err(error)`：插件未注册 / 重复启动 / 端口绑定失败 / 描述文件写失败（四类）。

**只有需要知道端口 / 地址时**，才改用 `if let` 形式：

```rust
.setup(|app| {
    if let Some(handle) = tauri_plugin_web_dev_bridge::start(app)? {
        log::info!("web-dev-bridge 已启动：{}（端口 {}）", handle.url, handle.port);
    }
    Ok(())
})
```

> 端口与地址也会打在启动日志里（含一行可直接复制的 `curl` 示例），
> 因此**绝大多数情况下不需要写这行**。

### 2. 前端挂载前安装 shim

```ts
// main.ts
import { installWebDevBridge } from 'tauri-plugin-web-dev-bridge'

installWebDevBridge() // 在 Tauri 环境下是空操作

// ... 正常创建并挂载应用
```

### 3. 让 dev server 能发现桥的端口（可选）

Rust 侧默认监听 `6222`，前端会**兜底探测**这个端口——
因此**默认情况下这一步是多余的，不需要注册 vite 插件**。

vite 插件**只在默认端口被占用时**才需要：Rust 侧此时退化为系统随机端口，
前端只能靠「同源发现路由」拿到真实端口。

> **例外**：以上以**未开启令牌校验**为前提。若用 `Builder::require_token(true)` 开启了令牌校验，
> 前端必须拿到描述文件里的令牌（令牌只在同源发现路由里下发，`/health` 不返回令牌），
> 此时**需要**注册 vite 插件，或手动 `installWebDevBridge({ token })`。

为此 Rust 侧会把
`{ port, pid, url, token, app, startedAt }` 写到
`<系统临时目录>/tauri-web-dev-bridge.json`，
vite 插件负责把这个文件以**同源 JSON** 暴露出来（没有跨域问题）：

```ts
// vite.config.ts
import { webDevBridgeVitePlugin } from 'tauri-plugin-web-dev-bridge/vite'

export default defineConfig({
  plugins: [vue(), webDevBridgeVitePlugin()],
})
```

前端会依次尝试：显式 `baseUrl`/`port` → 同源发现路由 → 兜底探测 `6222`。
显式指定了 `port` 而探测失败时**不会回退**（避免把请求打到别的服务上）。

> **不注册 vite 插件时会发生什么？**
> 前端会跳过「同源发现路由」这一步，直接兜底探测 `6222`。
> 桥拿到默认端口时一切正常；桥退化为随机端口时，浏览器会报
> 「未找到调试桥」并提示你注册 `webDevBridgeVitePlugin()`。

### 4. 跑起来

```bash
pnpm tauri dev      # 桌面应用 + vite dev server 一起起来
```

然后用**普通浏览器**打开你的 vite dev server 地址（vite 默认 `http://localhost:5173`），
页面就能像在桌面窗口里一样工作，且拿到的是真实数据。

## API

### Rust：`Builder`

| 方法 | 默认值 | 说明 |
| --- | --- | --- |
| `port(u16)` | `6222` | 监听端口；`0` 表示由系统分配。被占用时自动退化为随机端口 |
| `enabled(bool)` | `cfg!(debug_assertions)` | release 构建默认关闭；**`enabled(true)` 会强制打开** |
| `allow_origin(String)` | `"*"` | `Access-Control-Allow-Origin` |
| `descriptor_path(PathBuf)` | `<temp>/tauri-web-dev-bridge.json` | 描述文件路径（`WEB_DEV_BRIDGE_DESCRIPTOR` 优先级更高） |
| `webview_label(String)` | `"main"` | 承载 IPC 的 webview 标签 |
| `timeout(Duration)` | `30s` | 单次 IPC 调用超时 |
| `require_token(bool)` | `false` | 是否要求携带鉴权令牌（**默认关闭**；开启后 `curl` / 脚本必须带 `X-Bridge-Token`，见 [安全模型](#安全模型)） |

所有配置都有对应的公开 getter：`config().port()` / `.enabled()` / `.allow_origin()` /
`.descriptor_path()` / `.webview_label()` / `.timeout()` / `.require_token()`。

### 前端：`installWebDevBridge(options?)`

**所有选项都有合理默认值，一个都不用填也能跑。**
下表的「何时需要」一列说明了**什么情况下**才需要动它：

| 选项 | 默认值 | 说明 | 何时需要 |
| --- | --- | --- | --- |
| `baseUrl` | – | 显式指定桥的基地址 | 一般不用填。桥不在默认端口、且你不想依赖自动发现时 |
| `port` | – | 显式指定桥的端口（探测失败**不回退**） | 一般不用填。同上；显式端口探测失败**不会**回退 |
| `windowLabel` | `"main"` | `Window.getCurrent()` 返回的标签 | 一般不用填。承载 IPC 的窗口不叫 `main` 时 |
| `webviewLabel` | 同 `windowLabel` | 承载 IPC 的 webview 标签（`metadata.currentWebview.label`） | 一般不用填。同上 |
| `events` | `true` | 是否订阅事件流 | 一般不用填。想彻底关掉事件订阅时 |
| `eventPollIntervalMs` | `1000` | 事件轮询间隔（毫秒） | 一般不用填。事件量大、想拉快一点时 |
| `discoveryRoute` | `/__tauri_dev_bridge__/info` | 同源发现路由 | 一般不用填。自建了发现中间件、或换了路由时 |
| `fallbackPort` | `6222` | 兜底探测端口 | 一般不用填。桥固定跑在非 `6222` 的端口时 |
| `timeoutMs` | `15000` | 等待桥就绪的最长时间 | 一般不用填。桌面应用启动特别慢时 |
| `probeTimeoutMs` | `5000` | 探活（`GET /health`）超时 | 一般不用填。探活经常超时（慢机器 / 慢容器）时 |
| `invokeTimeoutMs` | `35000` | 单次命令调用超时 | 一般不用填。后端命令特别慢时 |
| `token` | 描述文件里的 `token` | 显式指定鉴权令牌 | 一般不用填。开启了令牌校验、且前端拿不到描述文件时 |

返回值是一个句柄：

```ts
const handle = installWebDevBridge()
await handle.ready() // 等待桥就绪，返回 { port, pid, url, token, app, startedAt }
handle.dispose()     // 拆除 shim（主要用于测试）
```

在 Tauri 环境下返回的句柄 `installed === false`，**不改动任何全局状态**。

## HTTP 接口

桥的接口本身也是一等公民，可以直接用 `curl` 调试。
完整契约见 **[docs/protocol.md](./docs/protocol.md)**。

> 桥启动时会在日志里打一行**可直接复制粘贴**的 `curl` 示例（端口是实际端口）。

**默认不需要令牌**（`Builder::require_token(true)` 才开启校验），
所以 `curl` 直接调就行：

```bash
# 描述文件路径（环境变量优先）
DESC="${WEB_DEV_BRIDGE_DESCRIPTOR:-${TMPDIR:-${TEMP:-/tmp}}/tauri-web-dev-bridge.json}"

# 取地址（端口可能是系统随机分配的）
URL=$(jq -r .url "$DESC")

# 健康检查（永远免令牌）
curl "$URL/health"

# 调用一个真实后端命令
curl -X POST "$URL/invoke" \
  -H 'Content-Type: application/json' \
  -d '{"cmd":"db_get_app_config","args":{}}'

# 拉取自游标之后的事件（短轮询，与浏览器侧同款）
curl "$URL/events?client=my-client&since=0"

# 订阅事件流（SSE 辅助通道，主要给命令行调试用）
curl -N "$URL/events/stream?client=my-client"
```

**开启令牌校验后**（`Builder::require_token(true)`），同一个接口必须带上 `X-Bridge-Token`，
否则返回 `401 unauthorized`。令牌在描述文件里
（每次启动重新生成，Unix 权限 `0600`，原子写，应用退出时删除）：

```bash
# 取地址与令牌
URL=$(jq -r .url "$DESC")
TOKEN=$(jq -r .token "$DESC")

curl -X POST "$URL/invoke" \
  -H 'Content-Type: application/json' \
  -H "X-Bridge-Token: $TOKEN" \
  -d '{"cmd":"db_get_app_config","args":{}}'

curl -H "X-Bridge-Token: $TOKEN" "$URL/events?client=my-client&since=0"
curl -N -H "X-Bridge-Token: $TOKEN" "$URL/events/stream?client=my-client"
```

> **Windows / PowerShell**：
>
> ```powershell
> $desc = if ($env:WEB_DEV_BRIDGE_DESCRIPTOR) { $env:WEB_DEV_BRIDGE_DESCRIPTOR } else { Join-Path $env:TEMP "tauri-web-dev-bridge.json" }
> $info = Get-Content $desc -Raw | ConvertFrom-Json
> # 默认配置（不开令牌）：不需要请求头
> Invoke-RestMethod -Uri "$($info.url)/invoke" -Method Post `
>   -ContentType "application/json" -Body (@{ cmd = "db_get_app_config"; args = @{} } | ConvertTo-Json)
> # 开启令牌校验后：必须带上这个头
> $headers = @{ "X-Bridge-Token" = $info.token }
> Invoke-RestMethod -Uri "$($info.url)/invoke" -Method Post -Headers $headers `
>   -ContentType "application/json" -Body (@{ cmd = "db_get_app_config"; args = @{} } | ConvertTo-Json)
> ```
>
> **没有 `jq` 时**（Windows 上很常见）可以用 Node 取：
> `TOKEN=$(node -e "console.log(JSON.parse(require('fs').readFileSync(process.argv[1],'utf8')).token)" "$DESC")`
> （默认配置下连令牌都不必取；需要时用它跑上面的「开启令牌后」示例）。

`POST /invoke` 的响应信封：

```json
{ "ok": true, "data": { "...": "..." } }
{ "ok": true, "data": "AQID", "encoding": "base64" }
{ "ok": false, "error": "命令错误信息" }
```

- HTTP `200` 只表示「桥正常」，**业务成败看 `ok`**；
- `encoding: "base64"` 表示 `data` 是 base64 编码的原始字节（Rust 侧返回 `InvokeResponseBody::Raw`）；
- **JSON 键序不保证**（HTTP 层错误体手拼为 `{"ok":false,"error":"..."}`，
  命令级失败走 serde 的字母序），解析时只依赖字段名。

## 事件

浏览器的 `listen()` 会被 shim 转成 `plugin:event|listen` 调用，桥在 **Rust 侧**注册真实监听，
事件进入该客户端的队列，再由前端轮询取回。

事件按**客户端**隔离：每个标签页有自己的监听器集合与事件队列，
因此多个标签页（含自动化测试的多个上下文）不会互相收到重复事件。

前端拿到的事件对象与官方 `listen` 完全一致：

```ts
{ event: 'traffic-data', id: 1234, payload: { ... } }
```

### 订阅目标（`target`）

`target` 会**透传**给桥，桥按目标注册真实的 Rust 监听器：

| `target.kind` | 语义 |
| --- | --- |
| `Any`（默认） | 全收：`App` + 每个**视图窗口**的 `Window` / `Webview` / `WebviewWindow`（同一次 emit 去重；窗口创建后补齐） |
| `App` | 应用级（`app.emit` / `emit_to(App, ...)`） |
| `Window` | 承载窗口（label） |
| `Webview` | 视图（label） |
| `WebviewWindow` | 视图窗口（label） |
| `AnyLabel` | 标签匹配到的全部目标 |

> **独立窗口（非视图窗口）与子 webview 需要 tauri 的 `unstable` 特性，本插件没有开启**
> （开启会通过 feature unification 影响消费方）。这两类目标会返回**明确的错误**，
> 而不是静默地收不到事件。

### 订阅 id

`plugin:event|listen` 返回的是**桥内订阅 id**：

- 同一事件名**多次 `listen` 各自独立**，拿到不同的 id；
- 退订其中一个**不影响**另一个；
- `unlisten` 传的是这个 id（不是事件名），未知 id 幂等返回 `null`。

### 客户端生命周期与限额

| 项 | 值 |
| --- | --- |
| `clientId` 格式 | `^[A-Za-z0-9_.-]{1,64}$` |
| 同时存在的客户端 | 64（超出淘汰最久未 poll 的那个） |
| 客户端空闲 TTL | 300s |
| 单客户端事件队列 | 1024（溢出丢最旧） |
| 事件名长度 | ≤ 200 字符（与 tauri 的合法性规则一致，允许 Unicode） |

队列溢出时，`/events` 的响应会带上 `dropped`（自上次成功 poll 以来丢弃了多少条）；
前端会**告警一次**（恢复到 `dropped === 0` 之后允许再次告警）。

### 为什么是短轮询而不是 SSE / WebSocket

浏览器自动化工具（Playwright / CDP 生态）普遍用 *networkidle* 判定页面就绪，
而 **SSE / WebSocket 这类长连接会让 networkidle 永远无法达成**——
`agent-browser open` 之类的命令会一直挂起（实测 > 300s）。

因此事件通道采用**短轮询**（默认 1s 一次）：客户端带游标来取，取完立即返回，
两次轮询之间留出了空闲窗口，networkidle 可以正常达成。

SSE 通道（`GET /events/stream`）仍然保留，但只作为命令行调试的辅助手段。
**同一个客户端要么轮询、要么 SSE**：poll 过一次的客户端再开 SSE 会拿到 `409`。

## Channel 与二进制

- **Channel**：Rust → 前端的 `Channel` 推送可用。
  桥在派发命令前认领参数里的 `__CHANNEL__:<id>`，真实 webview 的 init script
  把消息通过**核心事件插件**的 `emit` 转发（保留事件名 `tauri-web-dev-bridge:channel-data`），
  桥再写进对应客户端的队列（事件名 `__tauri_channel__`），浏览器轮询到后投给本地回调。
  > 需要宿主应用的 capability 含 `core:event:default`（否则应用自己的 `listen` 也不工作）；
  > 宿主**不需要**为本插件添加任何权限。
  >
  > 回调 id 是**随机 `u32`**（与官方 `tauri/scripts/core.js` 一致），
  > 避免多标签页撞号导致跨客户端错投；Rust 侧还会校验
  > `(clientId, callbackId)` 必须是该客户端已认领的 id，否则丢弃。
- **二进制**：
  - 响应：`InvokeResponseBody::Raw` → `{ ok: true, data: "<base64>", encoding: "base64" }`；
  - 请求：`argsBase64` → `InvokeBody::Raw`（原始字节负载）；
  - Channel 消息里 `data` 的**自有属性**里的二进制走 `raw`（逐字段 base64，**只覆盖一层**——
    再嵌套的 `ArrayBuffer` 仍会退化成数字数组）。

## 安全模型

桥只监听 `127.0.0.1`，但**本机上的任意网页**都能向它发请求
（CORS 只能限制*读取*响应，不能限制*发送*请求）。因此桥**默认**做两层校验，
令牌是**可选的第三层加强**：

| 层 | 挡住什么 | 不匹配时 | 默认 |
| --- | --- | --- | --- |
| `Host` 头必须是 `127.0.0.1:{port}` / `localhost:{port}` / `[::1]:{port}` | **DNS rebinding**（恶意域名解析到 `127.0.0.1`，浏览器发出的 `Host` 是那个域名） | `403 forbidden host` | **总是生效** |
| `Origin` 头必须在允许列表内（默认 `*`） | 跨源网页直接发请求 | `403 forbidden origin` | **总是生效** |
| `X-Bridge-Token` | 本机上的**其它进程** | `401 unauthorized` | **默认关闭**（`Builder::require_token(true)` 开启） |

### 默认关闭令牌的残余风险

- **本机任意网页都可以调用应用命令**——而且是**真实副作用**（改配置、写数据库、
  调内部 gRPC）：CORS 只挡「读」，不挡「发」；
- 默认 `allow_origin = "*"` 时，跨源页面**还能读取** `/events` 的响应（真实事件流）；
- `Host` / `Origin` 校验不受影响，**总是**生效。

### 收紧鉴权：两档可选方案

**档 A（推荐，零前端改动）——把来源收紧到 dev server：**

```rust
tauri_plugin_web_dev_bridge::Builder::new()
    .allow_origin("http://localhost:5173")
    .build()
```

恶意网页的 `Origin` 不匹配 → `403 forbidden origin`；
而**前端零改动**（页面自己就是那个来源），**脚本照常可用**
（不带 `Origin` 头的非浏览器客户端一律放行）。

**档 B（最强）——把令牌打开：**

```rust
tauri_plugin_web_dev_bridge::Builder::new().require_token(true).build()
```

此时 `curl` / 脚本**必须**带 `X-Bridge-Token`，否则 `401 unauthorized`。
取值方式见 [docs/protocol.md §9](./docs/protocol.md#9-用-curl-调试)
（描述文件的 `token` 字段）。

### 令牌

- 32 字节 CSPRNG → **64 位小写十六进制**，**每次启动重新生成**（桥重启后旧令牌立刻失效）；
- 常量时间比较，避免通过响应时间猜前缀；
- 写在描述文件里：Unix 权限 **0600**、**原子写**（先写临时文件再 `rename`）、**应用退出时删除**；
- `BridgeHandle` 手写了 `Debug`，令牌被脱敏为 `<redacted>`（它会被 `app.manage` 登记、
  也会出现在日志里）。

### 令牌可能从哪里泄漏

| 路径 | 状态 |
| --- | --- |
| 描述文件权限 | Unix `0600`（仅本人可读）；Windows 依赖 ACL |
| 日志 | `BridgeHandle` 的 `Debug` 已脱敏；桥的日志不打印令牌 |
| 进程命令行 | **不会**出现——令牌只在描述文件里 |
| 浏览器 / vite 中间件 | 发现路由会把描述文件**原样**转发给浏览器（含令牌）——这是设计如此（前端需要它），因此**不要**把 dev server 暴露到局域网 |

### 其它已知边界

- release 构建**默认关闭**，但 `Builder::enabled(true)` 会**强制打开**——
  别在生产包里这么写；
- `/health` **免令牌**（无论是否开启令牌校验），且**不含任何密钥**（没有 `token` 字段）；
- 令牌**防不住同用户**的本地进程（`0600` 的描述文件同用户可读）；
- Channel 的转发事件名 `tauri-web-dev-bridge:channel-data` 是**应用级**事件，
  因此**能 `app.emit` 的代码可以伪造 Channel 消息**。
  本插件没有为此额外收紧——**浏览器侧本来就已经拥有调用应用全部命令的能力**，
  多一个伪造 Channel 消息的入口并不扩大实际攻击面。

更多细节见 **[SECURITY.md](./SECURITY.md)**。

## 故障排查

| 现象 | 原因与处理 |
| --- | --- |
| 浏览器控制台报 `未找到调试桥` | 两种常见原因：① 桌面应用没启动 → 先跑 `pnpm tauri dev`，再刷新浏览器；② 应用已启动但 `6222` 被占用、桥用了随机端口 → 在 `vite.config.ts` 注册 `webDevBridgeVitePlugin()`（或显式传 `port`） |
| `HTTP 401` | **仅在 `require_token(true)` 时出现**：令牌缺失或过期（桥重启过）。从描述文件重新取令牌；或检查 `installWebDevBridge({ token })` |
| `HTTP 403` | `Host` / `Origin` 不匹配。检查是否通过代理或非 loopback 地址访问 |
| 桥返回 `webview \`main\` 不可用` | 应用窗口尚未创建；桥在应用 `setup` 之后才可用，稍等重试 |
| 事件收不到 | 确认应用在 `emit` 该事件；内核未运行时不会有流量/连接类事件 |
| 事件轮询停止并告警 `HTTP 409` | 该客户端已处于 SSE 流模式。同一客户端不能同时用轮询与 SSE |
| 端口被占用 | 自动退化为随机端口，此时只能通过描述文件发现（注册 vite 插件，或给前端显式传 `port`） |
| 跨域报错 | 桥只监听 `127.0.0.1`；若页面来自其他源，用 `Builder::allow_origin()` 收紧/放开 |

更多见 **[docs/troubleshooting.md](./docs/troubleshooting.md)**。

## 已知边界

- **必须先启动桌面应用**（例如 `pnpm tauri dev`）。桥活在应用进程里。
- 仅桌面端可用（依赖 `App<Wry>::invoke_key`）。
- `plugin:window:*` 这类窗口命令作用于**真实窗口**（桌面窗口会跟着动）——
  这正是「像在桌面窗口里点一样」的预期行为。
- release 构建默认不启用（`Builder::enabled(true)` 会强制打开）。
- `convertFileSrc` 在浏览器里**原样返回路径**（浏览器没有 `asset://` 协议）。
- 独立窗口 / 子 webview 的事件目标需要 tauri 的 `unstable`，本插件未开启。
- 完整的兼容矩阵与已知不支持项见 **[docs/compatibility.md](./docs/compatibility.md)**。

## 与其他方案的对比

| 方案 | 数据真实性 | 改动量 | 自动化友好 |
| --- | --- | --- | --- |
| 前端 mock（MSW / json-server） | ❌ 假数据 | 中 | ✅ |
| 本插件 | ✅ 真实 | ✅ 极小 | ✅ |
| 只跑桌面端 + 远程调试（WebDriver） | ✅ 真实 | 大 | ❌ 依赖桌面环境 |

## 路线图

- [ ] 支持 `Builder::allow_origin` 之外的来源白名单
- [ ] 提供可选的 WebSocket 事件通道（长连接场景）
- [ ] 桥的请求/响应录制与回放（用于复现线上问题）
- [ ] 与 `tauri-plugin-devtools` 联动，一键开启浏览器调试

## 参与贡献

见 [CONTRIBUTING.md](./CONTRIBUTING.md)。行为准则见 [CODE_OF_CONDUCT.md](./CODE_OF_CONDUCT.md)。

## 许可证

[MIT](./LICENSE)

[`tauri::webview::Webview::on_message`]: https://docs.rs/tauri/latest/tauri/webview/struct.Webview.html#method.on_message
[`tauri::App::invoke_key`]: https://docs.rs/tauri/latest/tauri/struct.App.html#method.invoke_key
