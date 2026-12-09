# Changelog

本文件记录 `tauri-plugin-web-dev-bridge` 的所有重要变更。

格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，
版本号遵循 [语义化版本](https://semver.org/lang/zh-CN/)。

## [未发布]

### 变更

- **上手路径收敛**（只动用户可见的使用面，正确性与安全性不变）：
  - **vite 插件变成可选步骤**：Rust 侧默认监听 `6222`，前端会兜底探测该端口，
    因此**不注册 `webDevBridgeVitePlugin()` 也能零配置连上**；
    只有当 `6222` 被占用、Rust 侧退化为随机端口时才需要注册它。
    （例外：开启 `require_token(true)` 时前端必须拿到描述文件里的令牌，
    此时仍需注册 vite 插件或手动传入 `token`。）
  - **Rust 用法主路径改为一行**：`setup(|app| { start(app)?; Ok(()) })`；
    只有需要知道端口 / 地址时才改用 `if let Some(handle) = start(app)? { … }`。
  - **README 首屏新增「最小可用示例（三步）」**——Rust 注册 + 前端一行 + `pnpm tauri dev`。
  - **前端选项表新增「何时需要」一列**：所有选项都有合理默认值，一个都不用填也能跑。
- **错误文案更可执行**：「未找到调试桥」现在分情形给出下一步动作——
  桌面应用未启动 → 运行 `pnpm tauri dev`；桥可能用了随机端口 → 注册 vite 插件
  （或显式传 `port`）；显式 `port` 探测失败 → 「配置的端口上没有桥」。
  错误类型与 `error.name` 语义不变。
- **启动日志新增一行可直接复制的 `curl` 示例**（用实际端口；开启令牌校验时
  提示令牌从描述文件取，**绝不打印令牌本身**）。

## [0.2.0] - 2026-12-09

v0.2 的主题是**加固**：把桥从一个「本地玩具」变成一个**有明确契约、可被依赖**的组件。

完整的协议契约见 [docs/protocol.md](./docs/protocol.md)，
兼容矩阵见 [docs/compatibility.md](./docs/compatibility.md)。

> **实测**：v0.2.0 已在真实 Tauri 应用（[sing-box-windows](https://github.com/xinggaoya/sing-box-windows)）
> 上完成端到端验证——普通浏览器打开 vite dev server 后，无需改动任何业务代码即可调用真实命令
> （真实配置 / 真实订阅 / 真实内核状态），并持续收到真实事件流。

### 新增

- **鉴权**：
  - `Host`（挡 DNS rebinding）与 `Origin`（挡跨源网页）校验**默认生效**；
  - 令牌（`X-Bridge-Token`）是**可选的第三层加强**，**默认不要求**——
    用 `Builder::require_token(true)` 开启，开启后除 `GET /health` 与 `OPTIONS` 外
    所有端点都要求 `X-Bridge-Token`；
  - 令牌是 32 字节 CSPRNG → 64 位小写十六进制，**每次启动重新生成**，**常量时间**比较；
  - 描述文件新增 `token` 字段。
- **来源校验**：`Host` 头必须是 `127.0.0.1:{port}` / `localhost:{port}` / `[::1]:{port}`
  （挡 DNS rebinding），`Origin` 头必须匹配 `allow_origin`；
  两者不匹配都返回 `403`。
- **事件目标（`target`）透传**：`plugin:event|listen` 支持
  `Any` / `App` / `Window` / `Webview` / `WebviewWindow` / `AnyLabel`，
  桥按目标注册真实的 Rust 监听器；`Any` 覆盖 `App` + 所有**视图窗口**的
  `Window` / `Webview` / `WebviewWindow`（同一次 emit 去重，窗口创建后补齐）。
- **Channel 桥接**：Rust → 前端的 `tauri::ipc::Channel` 推送在浏览器里可用
  （经核心事件插件的 `emit` 转发，保留事件名 `tauri-web-dev-bridge:channel-data`；
  需要宿主 capability 含 `core:event:default`）。
- **二进制支持**：
  - 响应：`InvokeResponseBody::Raw` → `{ ok: true, data: "<base64>", encoding: "base64" }`；
  - 请求：`argsBase64` → `InvokeBody::Raw`；
  - Channel 消息：`data` 自有属性里的二进制走 `raw`（逐字段 base64）。
- **事件可观测性**：`GET /events` 的响应新增 `dropped` 字段
  （自上次成功 poll 以来因队列溢出被丢弃的事件数）。
- **限额与超时**（全部可注入，便于测试）：
  64 KiB 请求头 / 8 MiB 请求体 / 10s 头读取**总**截止时间 / 30s 体读取 /
  30s keep-alive 空闲 / 64 连接 / 32 并发 invoke / 16 SSE / 15s 心跳 / 200ms SSE 轮询 /
  30s 单次 IPC / 64 客户端 / 300s 客户端 TTL / 1024 队列。
- **前端选项**：`token`、`webviewLabel`、`probeTimeoutMs`、`invokeTimeoutMs`。
- **前端超时与重发现**：`fetch` 抛错 / `401` / `403` 会让缓存的描述信息失效并**重新发现一次**后重试；
  **超时不会**（命令可能仍在后端执行，重试会让写命令跑两遍）。
- **HTTP 层更严格**：
  - 请求头 / 请求体超限 → `413`；
  - 重复的 `Content-Length` 一律 `400`（请求走私）；
  - `Transfer-Encoding: chunked` 与缺 `Content-Length` 的 POST 一律 `400`；
  - 非 SSE 响应支持 **keep-alive**（一条连接上可以连续处理多个请求）；
  - HTTP/1.0 客户端回 `Connection: close`（不白等空闲超时）；
  - `204` 预检响应**不带** `Content-Length`（RFC 9110 §15.3.5）。
- **请求头读取是「总截止时间」**（10s），不是「每次 read 重置」——
  慢速滴字节的客户端不能再长期占住连接槽。
- **启动错误类型**：`BridgeError`（`PluginNotRegistered` / `AlreadyStarted` /
  `Bind` / `Descriptor`），用 `thiserror` 实现并保留真实的 `io::Error`。
- **CI**：`cargo audit`、MSRV job（Rust 1.92）、前端覆盖率门槛（85/75/85/90）、
  Node 20 / 22 矩阵。
- **发布流程**：tag 与 `package.json` / `Cargo.toml` 的版本一致性校验、
  发布前跑前端测试、npm 使用 `pnpm publish --provenance`。
- **文档**：[docs/protocol.md](./docs/protocol.md)（协议契约）、
  [docs/compatibility.md](./docs/compatibility.md)（兼容矩阵）。

### 变更

- **`start()` 改为同步绑定**：监听套接字在 `start()` 内绑定，
  绑定失败 / 描述文件写失败**直接**返回 `Err`，不再拖到后台任务里才失败。
- **`start()` 返回 `Result<Option<BridgeHandle>, BridgeError>`**：
  `Ok(None)` 表示桥被禁用；`Ok(Some(handle))` 携带 `port` / `url` / `token` /
  `descriptor_path`。
- **描述文件原子写 + 权限 0600**（Unix），应用退出时删除；
  环境变量 `WEB_DEV_BRIDGE_DESCRIPTOR` 的优先级高于显式配置的路径。
- **`BridgeHandle` 手写 `Debug`**，令牌脱敏为 `<redacted>`。
- **事件订阅 id 唯一化**：同一事件名多次 `listen` 拿到**不同的**桥内订阅 id，
  退订其中一个不影响另一个；未知 id 幂等返回 `null`。
- **`/events` 支持 `client` / `since` 查询参数**，非法 `since` 返回 `400`。
- **poll / SSE 互斥**：同一客户端要么短轮询要么 SSE；poll 过一次的客户端开 SSE 返回 `409`。
- **前端超时**：新增 `BridgeTimeoutError`（`error.name === 'BridgeTimeoutError'` 识别）；
  超时**不会**触发重新发现与重试（写命令可能被执行两遍）。
- **前端事件轮询懒启动**：首次 `plugin:event|listen` 之后才开始；
  页面隐藏时暂停、重新可见时立即拉一次；`409` 时停止轮询并告警。
- **`dropped > 0` 会告警一次**，恢复到 `dropped === 0` 之后允许再次告警。
- **显式指定 `port` 时探测失败不再回退**到发现路由或默认端口。
- **日志 facade 从 `tracing` 换成 `log`**（便于宿主接入 `tauri-plugin-log`）。
- **`crate-type` 收窄为 `["rlib"]`**（本插件是库，不需要 `cdylib` / `staticlib`）。
- **`rust-version` 设为 `1.92`**（跟随实际解析到的 tauri 2.13.0 的下限）。
- `package.json` 新增 `packageManager: "pnpm@10"` 与 `engines: { "node": ">=20" }`。

### 破坏性变更

- **令牌校验默认关闭，可选开启**（`Builder::require_token(true)`）：
  令牌是**可选的第三层加强**——默认**不**要求 `X-Bridge-Token`，
  v0.1.x 的 `curl` 用法（不带令牌头）继续可用。
  需要最强的一档时用 `Builder::require_token(true)` 开启，
  此时 `curl` / 脚本**必须**带 `X-Bridge-Token`（令牌在描述文件里，需从那里取）：

  ```bash
  DESC="${WEB_DEV_BRIDGE_DESCRIPTOR:-${TMPDIR:-${TEMP:-/tmp}}/tauri-web-dev-bridge.json}"
  URL=$(jq -r .url "$DESC")
  TOKEN=$(jq -r .token "$DESC")
  curl -H "X-Bridge-Token: $TOKEN" "$URL/health"
  ```

  另一条收紧路径（**零前端改动**，推荐的中间档）：
  `Builder::allow_origin("http://localhost:5173")`——
  恶意网页的 `Origin` 不匹配会被 `403 forbidden origin` 挡掉，而脚本照常可用。
- **`start()` 返回类型变更**：`Result<Option<BridgeHandle>, BridgeError>`。
  旧写法 `start(app)?;` 仍能编译，但**拿不到端口与令牌**——需要它们请改成：

  ```rust
  match tauri_plugin_web_dev_bridge::start(app)? {
      None => log::info!("web-dev-bridge 已禁用"),
      Some(handle) => log::info!("web-dev-bridge 已启动：{}", handle.url),
  }
  ```

- **错误体与状态码**：
  - 桥层的错误体是 `{"ok":false,"error":"..."}`；
  - **`JSON 键序不保证**（HTTP 层手拼为上述顺序，命令级失败走 serde 的字母序）；
  - 状态码语义固定为 `400` / `401` / `403` / `404` / `405` / `409` / `413` / `503`；
  - 请求头 / 请求体超限是 `413`，并发 / 连接 / SSE 数量超限是 `503`；
  - `/invoke` 的**业务失败仍然是 HTTP `200`**——成败看 `ok`。
- **事件订阅 id 语义**：返回的是**桥内订阅 id**（不是事件名），
  同一事件名的多次订阅各自独立。
- **`/events` 响应新增 `dropped` 字段**（溢出丢弃计数）。
- **描述文件新增字段**：`token`、`app`、`startedAt`
  （`startedAt` 是**插件 `initialize` 的时刻**，近似进程启动时间）。
- **日志 facade**：`tracing` → `log`。
- **MSRV 抬到 1.92**（跟随 tauri 2.13.0）。

### 修复

以下都是 **v0.1.x 里的实际缺陷**：

- **同一事件名多次 `listen` 返回的是同一个 id**（v0.1.x 直接复用了 Rust 监听器 id），
  退订其中一个会连累另一个——现在返回**桥内唯一的订阅 id**，退订互不影响。
- **订阅漏掉了所有定向 emit**：v0.1.x 只注册 `App` 级监听器，
  而官方的 `emit_to(Window|Webview|WebviewWindow|AnyLabel, ...)` 不会投递给 `App` 监听器——
  现在 `Any` 展开成 `App` + 所有**视图窗口**的 `Window` / `Webview` / `WebviewWindow`，
  并按 payload 身份去重（同一次 emit 只入队一次）。
- **`unlisten` 的 `eventId` 越界时被 `as u32` 截断**，会误退订**另一个**订阅——现在越界直接忽略。
- **事件名校验误杀合法名称**：v0.1.x 只允许 ASCII 字母数字，
  把 tauri 本身接受的中文等 Unicode 事件名判为非法——现在与 tauri 的
  `is_event_name_valid` 对齐（允许 Unicode），并加上 200 字符的长度上限。
- **队列溢出完全不可观测**：溢出会静默丢掉最旧的事件，客户端毫不知情——
  现在通过 `GET /events` 的 `dropped` 字段暴露，前端会告警一次。
- **客户端没有生命周期**：标签页关掉后，Rust 监听器会一直留着——
  现在空闲 300s 被清扫，且客户端总数上限为 64。
- **桥没有任何鉴权**：任何本机进程都能调用应用的**全部命令**——
  现在加上 `Host`（挡 DNS rebinding）与 `Origin`（挡跨源网页）校验，
  令牌校验则作为**可选的第三层**（`Builder::require_token(true)` 开启）。
- **绑定失败时应用会带着一个死桥跑起来**：v0.1.x 在后台任务里绑定端口，
  失败只会写一条日志，应用照常启动而桥根本不存在——现在 `start()` **同步绑定**，
  绑定失败 / 描述文件写失败直接返回 `Err`。

[未发布]: https://github.com/xinggaoya/tauri-plugin-web-dev-bridge/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/xinggaoya/tauri-plugin-web-dev-bridge/releases/tag/v0.2.0
[0.1.0]: https://github.com/xinggaoya/tauri-plugin-web-dev-bridge/releases/tag/v0.1.0
