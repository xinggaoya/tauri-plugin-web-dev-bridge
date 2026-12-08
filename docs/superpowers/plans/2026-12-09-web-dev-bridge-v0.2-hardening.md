# tauri-plugin-web-dev-bridge v0.2 加固 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use subagent-driven-development to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 把审查发现的 P0/P1/P2/P3 全部落地：桥加鉴权、事件订阅语义对齐官方、Channel 与二进制响应可用、客户端生命周期受控、HTTP 层健壮化，并补齐测试、CI 与文档。

**Architecture:** Rust 侧把 `server.rs` 拆成「纯 HTTP 解析/响应格式化（`http.rs`）+ 鉴权（`auth.rs`）+ 描述文件（`descriptor.rs`）+ 路由/SSE（`server.rs`）」，事件注册表泛型化为 `EventRegistry<R: Runtime>` 以便用 `tauri::test` 的 MockRuntime 做真实 emit/emit_to 测试；`BridgeContext<R>` 携带 `invoke_key: Option<String>`，仅 `Wry` 路径填 `Some`。前端侧新增 `src/serialize.ts`（对齐官方 IPC 序列化 + base64），`internals.ts` 补齐官方 internals 形状并按 `handlerId` 建订阅表，传输层加 token/超时/失效重发现，事件轮询改为懒启动。

**Tech Stack:** Rust 2021（tauri 2.10+、tokio、serde、thiserror、getrandom、base64、log）、TypeScript 6（无运行时依赖，vitest + jsdom）、GitHub Actions。

**Spec:** 本文件「协议契约」与「全局约束」两节即权威规范；任务之间的一切跨语言/跨模块形状以它为准，冲突时以契约为准。

## 全局约束（所有任务共同遵守）

- 分支 `feat/v0.2-hardening`；每个任务自行 `git commit`（Conventional Commits，中文或英文均可）。
- Rust：`cargo fmt --all` 通过；`cargo clippy --all-targets -- -D warnings` 零告警；`cargo test` 全绿。注释写「为什么」，与仓库现有中文注释风格一致。
- Rust 新增依赖仅限：`getrandom = "0.3"`、`thiserror = "2"`、`base64 = "0.22"`、`log = "0.4"`；**移除** `tracing` 依赖（改用 `log`，便于 `tauri-plugin-log` 接入）。dev-dependencies 增加 `tauri = { version = "2.10", features = ["test"] }`。
- TS：不新增运行时依赖；prettier 风格（2 空格、单引号、无分号、printWidth 100）；`pnpm type-check`、`pnpm test`、`pnpm run build` 必须通过；浏览器侧模块**禁止** `node:` 导入（`browser-safety.test.ts` 守护）。
- 禁止卡片式 UI、禁止 emoji 图标等前端规范与本任务无关（本项目无 UI）。
- 不做未列入本计划的"顺手重构"；发现计划缺陷时在报告里写明，由协调者裁决。
- 所有对外可见的破坏性变更必须写进 `CHANGELOG.md`（Task 5 统一收口）。

## 协议契约（Rust 与 TS 共同遵守，精确值）

### 描述文件
路径：`<descriptor_path>`，默认 `std::env::temp_dir()/tauri-web-dev-bridge.json`；环境变量 `WEB_DEV_BRIDGE_DESCRIPTOR` 存在时**优先**（Rust 与 vite 插件都读它）。Unix 下文件权限 `0600`。写入必须原子（写同目录临时文件后 `rename`）。应用退出时删除。

```json
{
  "port": 6222,
  "pid": 1234,
  "url": "http://127.0.0.1:6222",
  "token": "64 位小写十六进制",
  "app": "com.example.app",
  "startedAt": 1733700000000
}
```

- `token` = `getrandom` 取 32 字节 → 小写 hex（64 字符）。
- `app` = `app.config().identifier`（取不到时用 `package_info().name`）。
- `startedAt` = 进程启动时刻的 Unix 毫秒。

### 鉴权与来源校验（所有端点，含 `/health`）
- `Host` 头必须匹配（大小写不敏感的主机部分）：`127.0.0.1:{port}`、`localhost:{port}`、`[::1]:{port}`；缺失或不匹配 → `403 {"ok":false,"error":"forbidden host"}`。
- 除 `/health` 与 `OPTIONS` 外，必须带 `X-Bridge-Token: <token>`；缺失或不匹配（常量时间比较）→ `401 {"ok":false,"error":"unauthorized"}`。`Builder::require_token(false)` 时跳过 token 校验（Host 校验仍然生效）。
- 若 `allow_origin != "*"` 且请求带 `Origin` 头且不等于 `allow_origin` → `403 {"ok":false,"error":"forbidden origin"}`。
- 所有响应头：`Access-Control-Allow-Origin: <allow_origin>`、`Access-Control-Allow-Methods: GET, POST, OPTIONS`、`Access-Control-Allow-Headers: Content-Type, X-Bridge-Token`、`Vary: Origin`、`Cache-Control: no-store`。预检额外 `Access-Control-Max-Age: 86400`、状态 `204`。

### `GET /health`（免 token，不含任何密钥）
```json
{ "ok": true, "bridge": "tauri-plugin-web-dev-bridge", "version": "0.2.0", "pid": 1234, "app": "com.example.app", "webview": "main", "startedAt": 1733700000000 }
```
`version` = `env!("CARGO_PKG_VERSION")`。前端探活必须校验 `bridge === "tauri-plugin-web-dev-bridge"`；已知 descriptor 的 `app` 时还必须相等。

### `POST /invoke`
请求：
```json
{ "cmd": "db_get_app_config", "args": {}, "clientId": "client-x", "headers": { "X-Foo": "bar" } }
```
- `args` 与 `argsBase64`（base64 原始字节 → `InvokeBody::Raw`）二选一，同时出现或都缺失 → `400`。
- `headers` 可选；键必须匹配 `^[A-Za-z0-9-]+$`，值不得含 CR/LF，否则 `400`。
- `clientId` 可选，缺省 `"default"`；必须匹配 `^[A-Za-z0-9_.-]{1,64}$`，否则 `400`。
响应（HTTP 200 表示"桥正常"，业务成败看 `ok`）：
```json
{ "ok": true, "data": { } }
{ "ok": true, "data": "<base64>", "encoding": "base64" }
{ "ok": false, "error": <命令原始错误负载> }
```
`encoding` 仅在 `InvokeResponseBody::Raw` 时出现。
错误状态码：`400` 载荷非法、`401` 未授权、`403` host/origin、`404` 未知路由、`405` 路径已知但方法不对、`413` 请求体超限、`503` 并发超限。

### 事件订阅（经 `/invoke` 走 `plugin:event|listen` / `plugin:event|unlisten`）
- `listen` 入参：`{ "event": "name", "target": { "kind": "Any" | "App" | "Window" | "Webview" | "WebviewWindow" | "AnyLabel", "label"?: "..." } }`，`target` 缺省 `{ "kind": "Any" }`；`label` 在需要时必填，缺失 → `400` 语义错误（以 `{ok:false,error}` 返回）。
- 返回值：**桥内订阅 id**（`u32`，每个桥实例从 1 单调递增，**同一事件名重复订阅也必须不同**）。
- `unlisten` 入参：`{ "event": "name", "eventId": <订阅 id> }`；未知 id 幂等返回 `null`。
- 事件名：非空、长度 ≤ 200、每个字符满足 `char::is_alphanumeric() || matches!(c, '-' | '/' | ':' | '_')`（与 tauri `is_event_name_valid` 对齐，允许 Unicode）。
- 监听器按 `(事件名, target)` 引用计数；引用归零才 `app.unlisten`。

### `GET /events?client=<id>&since=<cursor>`
```json
{ "ok": true, "cursor": 42, "dropped": 0, "events": [ { "seq": 43, "event": "name", "payload": { } } ] }
```
- `dropped` = 自该客户端上次成功 poll 以来因队列溢出被丢弃的事件数。
- 队列容量 1024，溢出丢最旧。
- 该客户端若正处于 SSE 流模式 → `409 {"ok":false,"error":"client is streaming"}`；反之 SSE 连接到一个正处于轮询模式的客户端 → `409`。
- 客户端上限 64（超出按最近最少 poll 淘汰，淘汰时取消其全部订阅）；300s 未 poll 的客户端在下一次清扫（至多每 30s 一次）时淘汰。

### `GET /events/stream?client=<id>`（SSE，辅助通道）
- 帧：`data: {"seq":N,"event":"name","payload":{...}}\n\n`；发生丢弃时先发 `data: {"dropped":N}\n\n`；心跳 `: ping\n\n`（15s）。
- 响应头含 `Content-Type: text/event-stream; charset=utf-8`、`Cache-Control: no-cache, no-transform`、`Connection: close`、`Transfer-Encoding: chunked`。
- 客户端被淘汰或连接写失败时结束。

### Channel 桥接
- 真实 webview 侧注入 init script：包装 `window.__TAURI_INTERNALS__.runCallback`，对**已认领**的 callback id 改为调用 `window.__TAURI_INTERNALS__.invoke('plugin:web-dev-bridge|channel_data', { clientId, callbackId, data, encoding })`，未认领的 id 走原实现。
- 桥在派发命令前扫描 args（含嵌套）里所有以 `__CHANNEL__:` 开头且后跟十进制数字的字符串，解析出 callback id，并 `webview.eval` 认领脚本 `window.__TAURI_DEV_BRIDGE_CLAIM__ && window.__TAURI_DEV_BRIDGE_CLAIM__(<id>, "<clientId>")`。
- `plugin:web-dev-bridge|channel_data` 命令把数据写入该客户端队列，事件名固定 `__tauri_channel__`，payload：`{ "callbackId": <u32>, "data": <json> | "<base64>", "encoding"?: "base64" }`。
- 前端 `dispatchEvent` 遇到 `__tauri_channel__` 时不再走事件回调表，而是 `internals.runCallback(callbackId, data)`（`encoding: "base64"` 时先还原 `ArrayBuffer`）。

### `start()` 与配置
```rust
pub struct BridgeHandle { pub port: u16, pub url: String, pub token: String, pub descriptor_path: PathBuf }
pub fn start(app: &mut App<Wry>) -> Result<Option<BridgeHandle>, BridgeError>;
```
- `Ok(None)` = 配置为禁用。
- 监听套接字在 `start()` 内**同步**绑定（`std::net::TcpListener` → `tokio::net::TcpListener::from_std`），绑定失败/描述文件写失败直接从 `start()` 返回 `Err`。
- `BridgeError`（thiserror）：`PluginNotRegistered`、`AlreadyStarted`、`Bind { port, source }`、`Descriptor { path, source }`。
- 未注册插件时返回 `Err(PluginNotRegistered)`（不再静默用默认配置启动）；重复 `start()` 返回 `Err(AlreadyStarted)`。
- `BridgeConfig` 字段保持 `pub(crate)`，但**必须**提供公开 getter：`port()`、`enabled()`、`allow_origin()`、`descriptor_path()`、`webview_label()`、`timeout()`；`WebDevBridge::config()` 保留。
- 新增 Builder 方法：`require_token(bool)`（默认 `true`）。

### 服务端限额与超时（精确值）
`MAX_HEADER_BYTES = 64 KiB`、`MAX_BODY_BYTES = 8 MiB`、请求头读取超时 `10s`、请求体读取超时 `30s`、keep-alive 空闲超时 `30s`、`MAX_CONNECTIONS = 64`、`MAX_CONCURRENT_INVOKES = 32`、`MAX_SSE_CLIENTS = 16`、`HEARTBEAT_INTERVAL = 15s`、`SSE_POLL_INTERVAL = 200ms`、单次 IPC 超时默认 `30s`。超限一律 `503 {"ok":false,"error":"too many requests"}`。非 SSE 响应支持 keep-alive（`Connection: keep-alive`，循环读下一请求）；SSE 与错误响应 `Connection: close`。

### 前端选项与常量
- `InstallWebDevBridgeOptions` 新增：`token?: string`、`webviewLabel?: string`（`metadata.currentWebview.label`，默认同 `windowLabel`）。
- 常量：`BRIDGE_TOKEN_HEADER = 'X-Bridge-Token'`、`CHANNEL_EVENT_NAME = '__tauri_channel__'`、`DEFAULT_INVOKE_TIMEOUT_MS = 35_000`、`DEFAULT_PROBE_TIMEOUT_MS = 5_000`。
- 失败重发现：`fetch` 抛错、`401`、`403` → 清空缓存的 descriptor 并重新发现一次后重试；仍失败则抛出带原因的错误。
- 显式 `port` 探测失败 → **直接返回 null**（不再回退到发现路由/默认端口）。
- 事件轮询懒启动：首次 `plugin:event|listen` 时开始；`document.visibilityState === 'hidden'` 时暂停，可见时恢复并立即拉一次。
- 轮询失败：连续失败的第一跳 `console.warn`，后续静默，恢复后不再输出；`409` 立即停止轮询并 `console.warn`。

## Review Focus（最可能咬人的输入，测试必须钉住）

1. 桥重启后 token 与端口都变了：前端缓存的 descriptor 必须失效并重新发现（`index.ts` + `transport.ts`）。
2. 同一标签页对同一事件名 `listen` 两次：两个回调都要收到事件；其中一个 `unlisten` 不影响另一个。
3. 应用用 `emit_to(window/webview/webviewWindow/anyLabel, ...)` 发事件：浏览器必须收到（`target` 透传 + 目标监听器）。
4. 任意网页（无 token、Host 为攻击者域名）访问桥：必须 401/403，且 `/health` 不泄露 token。
5. 命令返回 `tauri::ipc::Response`（二进制）或使用 `Channel`：浏览器拿到 `ArrayBuffer` / channel 消息，而不是乱码字符串。

---

## Task 1: 事件与客户端模型（Rust）

**Files:**
- Modify: `src-tauri/src/events.rs`（整体重写）
- Modify: `src-tauri/src/dispatch.rs`（仅事件命令拦截部分：`invoke()` 中 `EVENT_LISTEN_CMD` / `EVENT_UNLISTEN_CMD` 分支）
- Modify: `src-tauri/src/lib.rs`（仅 `mod` 声明与 `BridgeContext` 字段类型跟随泛型化所需的最小改动）
- Modify: `src-tauri/Cargo.toml`（dev-dependencies 增加 tauri `test` feature）
- Test: `src-tauri/src/events.rs` 内 `#[cfg(test)] mod tests`

**Interfaces:**
- Consumes: 无（首个任务）。
- Produces（后续任务依赖，签名必须一致）：
  ```rust
  pub(crate) struct EventRegistry<R: Runtime> { /* ... */ }
  impl<R: Runtime> Clone for EventRegistry<R> { /* ... */ }
  impl<R: Runtime> EventRegistry<R> {
      pub(crate) fn new(app: AppHandle<R>) -> Self;
      /// 校验并返回规范化后的 client id；非法返回 Err(字符串原因)。
      pub(crate) fn validate_client_id(id: &str) -> Result<(), String>;
      pub(crate) fn listen(&self, client_id: &str, name: &str, target: EventTarget) -> Result<u32, String>;
      pub(crate) fn unlisten(&self, client_id: &str, subscription_id: u32);
      pub(crate) fn poll(&self, client_id: &str, since: u64) -> Result<PollOutcome, String>;
      pub(crate) fn claim_stream(&self, client_id: &str) -> Result<(), String>;
      pub(crate) fn release_stream(&self, client_id: &str);
      /// 供 Channel 桥接写入合成事件。
      pub(crate) fn enqueue(&self, client_id: &str, event: &str, payload: serde_json::Value);
  }
  pub(crate) struct PollOutcome { pub events: Vec<BridgeEvent>, pub cursor: u64, pub dropped: u64 }
  pub(crate) struct BridgeEvent { pub seq: u64, pub event: String, pub payload: serde_json::Value }
  ```
  `BridgeEvent` 派生 `Serialize`（字段名 `seq`/`event`/`payload`）。`validate_client_id` 与事件名校验为关联函数（纯函数，可单测）。

- [ ] **Step 1: 写失败测试（`events.rs` 的 `mod tests`）**

  用 `tauri::test::{mock_builder, mock_context, noop_assets}` + `MockRuntime` 构造 `AppHandle<MockRuntime>`（若该版本 API 名称不同，先查 `tauri-2.13.0/src/test/mod.rs` 再写）。必须包含以下测试（名称固定）：
  - `same_event_two_subscriptions_get_distinct_ids_and_both_receive`
  - `unlisten_one_subscription_keeps_the_other_alive`
  - `refcount_reaches_zero_then_rust_listener_removed`（订阅两次、退订两次后，再 emit 不再入队）
  - `global_emit_reaches_any_target_subscription`
  - `emit_to_window_reaches_window_target_subscription`
  - `emit_to_window_does_not_reach_any_target_subscription`（证明 target 语义与官方一致）
  - `emit_to_webview_window_reaches_webview_window_target`
  - `any_label_target_receives_label_scoped_emits`
  - `queue_overflow_reports_dropped_count`
  - `poll_advances_cursor_and_drops_delivered_events`
  - `invalid_client_id_is_rejected`（空、超长 65、含空格/斜杠）
  - `event_name_allows_unicode_and_rejects_overlong`（`"中文"` 通过；201 字符被拒）
  - `stream_and_poll_are_mutually_exclusive`
  - `client_cap_evicts_least_recently_polled_and_unlistens`
  - `stale_client_is_evicted_and_unlistened`（用可注入的时钟或直接调用内部 sweep 函数，TTL 用 `Duration` 参数）
  - `enqueue_injects_synthetic_event`

- [ ] **Step 2: 运行测试确认失败**

  Run: `cd src-tauri && cargo test events`
  Expected: 编译失败或断言失败（接口尚不存在）。

- [ ] **Step 3: 实现 `EventRegistry<R>`**

  要点（不写实现细节由实现者决定，但必须满足）：客户端表 `HashMap<String, ClientState>`，含 `queue: VecDeque<BridgeEvent>`、`cursor: u64`、`dropped_since_poll: u64`、`last_seen: Instant`、`mode: Option<Mode>`、`subscriptions: HashMap<u32, Subscription>`、`listeners: HashMap<(String, TargetKey), ListenerRef{ rust_event_id: u32, refcount: u32 }>`；订阅 id 用 `AtomicU32`（从 1 起）；`TargetKey` 用 `EventTarget`（它已派生 `Hash + Eq`）。按 target 选择注册入口：`Any`/`App` → `app.listen`；`Window{label}` → `app.get_window(label).listen`；`Webview{label}` → `app.get_webview(label).listen`；`WebviewWindow{label}` → `app.get_webview_window(label).listen`；`AnyLabel{label}` → 对存在的 window/webview/webviewWindow 各注册一个（同一 `(name, target)` 引用计数按注册条目分别计）。目标对象不存在时 `listen` 返回 `Err("target not found: ...")`。锁用 `Mutex`，取锁用 `lock().unwrap_or_else(PoisonError::into_inner)`。清扫（sweep）在 `poll`/`listen` 时按 `SWEEP_INTERVAL = 30s` 节流触发。

- [ ] **Step 4: 接入 `dispatch.rs` 的事件命令分支**

  `invoke()` 中：`EVENT_LISTEN_CMD` 解析 `event`（字符串）与 `target`（`serde_json::from_value::<EventTarget>`，缺省 `EventTarget::Any`），校验后调用 `context.events.listen(client_id, name, target)`，成功返回 `Value::from(id)`，失败返回 `Err(Value::String(原因))`；`EVENT_UNLISTEN_CMD` 解析 `eventId`（u64 → u32）调用 `unlisten`，恒返回 `Ok(Value::Null)`。`client_id` 必须在进入事件分支前通过 `validate_client_id`（非法 → `Err`）。

- [ ] **Step 5: 运行测试与静态检查**

  Run: `cd src-tauri && cargo fmt --all && cargo clippy --all-targets -- -D warnings && cargo test`
  Expected: 全部通过（既有 7 个测试不得回归）。

- [ ] **Step 6: 提交**

  ```bash
  git add src-tauri/src/events.rs src-tauri/src/dispatch.rs src-tauri/src/lib.rs src-tauri/Cargo.toml
  git commit -m "feat(events): 订阅 id 唯一化、target 感知监听、客户端生命周期与溢出可观测"
  ```

## Task 2: HTTP 层、鉴权、描述文件与启动语义（Rust）

**Files:**
- Create: `src-tauri/src/http.rs`、`src-tauri/src/auth.rs`、`src-tauri/src/descriptor.rs`、`src-tauri/src/error.rs`
- Modify: `src-tauri/src/server.rs`（重写路由/鉴权/限额/keep-alive/SSE）、`src-tauri/src/lib.rs`（Builder/`start()`/`BridgeHandle`/`BridgeError`/getter/日志换 `log`/插件 `on_event` 清理描述文件）、`src-tauri/Cargo.toml`（依赖增删）
- Test: 各新模块内 `#[cfg(test)] mod tests`；`src-tauri/src/server.rs` 内 `#[cfg(test)] mod tests`

**Interfaces:**
- Consumes: Task 1 的 `EventRegistry<R>` / `PollOutcome` / `validate_client_id` / `claim_stream` / `release_stream`。
- Produces（Task 3 与前端依赖）：
  ```rust
  // http.rs —— 纯函数，无 IO
  pub(crate) struct HttpRequest { pub method: String, pub path: String, pub query: String, pub headers: Vec<(String, String)>, pub body: Vec<u8> }
  pub(crate) enum HttpError { Incomplete, HeaderTooLarge, BodyTooLarge, Malformed(String), LengthRequired }
  pub(crate) fn parse_request(buffer: &[u8]) -> Result<HttpRequest, HttpError>;   // buffer 含完整头 + 已到齐的 body
  pub(crate) fn header<'a>(req: &'a HttpRequest, name: &str) -> Option<&'a str>;   // 大小写不敏感
  pub(crate) fn status_reason(status: u16) -> &'static str;
  pub(crate) fn response_head(status: u16, content_type: &str, content_length: usize, cors: &CorsConfig, keep_alive: bool) -> String;
  pub(crate) fn preflight_head(cors: &CorsConfig) -> String;
  pub(crate) fn sse_head(cors: &CorsConfig) -> String;
  pub(crate) struct CorsConfig { pub allow_origin: String, pub allow_headers: &'static str }
  // auth.rs
  pub(crate) fn generate_token() -> String;                       // 64 位小写 hex
  pub(crate) fn token_matches(expected: &str, provided: Option<&str>) -> bool;  // 常量时间
  pub(crate) fn host_allowed(host: Option<&str>, port: u16) -> bool;
  pub(crate) fn origin_allowed(origin: Option<&str>, allow_origin: &str) -> bool;
  // descriptor.rs
  pub(crate) struct Descriptor { pub port: u16, pub pid: u32, pub url: String, pub token: String, pub app: String, pub started_at: u64 }
  pub(crate) fn descriptor_path(config: &BridgeConfig) -> PathBuf;   // 含 WEB_DEV_BRIDGE_DESCRIPTOR 覆盖
  pub(crate) fn write(path: &Path, descriptor: &Descriptor) -> Result<(), String>;  // 原子 + 0600
  pub(crate) fn remove(path: &Path);
  // error.rs
  #[derive(Debug, thiserror::Error)]
  pub enum BridgeError { /* PluginNotRegistered / AlreadyStarted / Bind / Descriptor */ }
  ```
  `BridgeContext<R: Runtime>`（Task 3 依赖）：`app: AppHandle<R>`、`invoke_key: Option<String>`、`webview_label: String`、`timeout: Duration`、`events: EventRegistry<R>`、`token: String`、`require_token: bool`、`started_at: u64`、`app_id: String`。

- [ ] **Step 1: 写失败测试**

  `http.rs`：请求行/头/体解析（含 `Content-Length` 恰好的 body、query 拆分、重复头、大小写不敏感取头）；头超限 → `HeaderTooLarge`；`Content-Length` 超 8 MiB → `BodyTooLarge`；无 `Content-Length` 且有 body 起始字节的 POST → `LengthRequired`；`Transfer-Encoding: chunked` → `LengthRequired`；响应头包含 `Access-Control-Allow-Headers: Content-Type, X-Bridge-Token`、`Vary: Origin`、`Cache-Control: no-store`、`Access-Control-Max-Age`（仅预检）、keep-alive/close 两种 `Connection`。
  `auth.rs`：`generate_token` 长度 64 且全为 `[0-9a-f]`；`token_matches` 对 `None`/前缀/大小写差异返回 false、相等返回 true；`host_allowed` 表驱动（`127.0.0.1:6222`/`LOCALHOST:6222`/`[::1]:6222` 通过；`evil.com:6222`/`127.0.0.1:6223`/缺失 不通过）；`origin_allowed`（`*` 全放行；指定 origin 时相等放行、不等拒绝、缺失放行）。
  `descriptor.rs`：写入后读回字段一致；Unix 下权限为 `0600`（`#[cfg(unix)]`）；覆盖已存在文件后内容完整（原子性：写入期间并发读要么读到旧内容要么读到新内容——用「写入前后各读一次」+ 不存在半截 JSON 的断言近似）；`WEB_DEV_BRIDGE_DESCRIPTOR` 覆盖生效；`remove` 后文件不存在。
  `server.rs`（`#[tokio::test]`，绑定端口 0，用 tokio TcpStream 发原始 HTTP）：`/health` 免 token 返回 `bridge`/`version`/`pid`/`app`/`startedAt` 且**不含** `token`；缺 token 的 `/invoke` → 401；错误 token → 401；`Host: evil.com` → 403；未知路由 → 404；`GET /invoke` → 405；超限 body → 413；`/events` 非法 client → 400；keep-alive 下同一连接连续两次 `/health` 都成功；`require_token(false)` 时无 token 的 `/events` 不返回 401。
  `lib.rs`：`start()` 在未注册插件时返回 `Err(PluginNotRegistered)`；重复 `start()` 返回 `Err(AlreadyStarted)`；`enabled(false)` 返回 `Ok(None)`（这三条用 `tauri::test::mock_builder()` 无法覆盖 `App<Wry>`，改为把判定逻辑抽成可单测的纯函数/辅助函数并测它）。

- [ ] **Step 2: 运行测试确认失败**

  Run: `cd src-tauri && cargo test`
  Expected: 编译失败（新模块/接口不存在）。

- [ ] **Step 3: 实现 `http.rs` / `auth.rs` / `descriptor.rs` / `error.rs`**

  按契约实现；`write` 先写 `<path>.tmp-<pid>-<nanos>` 再 `fs::rename`；Unix 用 `OpenOptions::mode(0o600)`；常量时间比较用逐字节 XOR 累加。

- [ ] **Step 4: 重写 `server.rs`**

  accept 循环用 `tokio::sync::Semaphore`（`MAX_CONNECTIONS`）；每连接循环读请求（keep-alive），头读取 `HEADER_READ_TIMEOUT`、体读取 `BODY_READ_TIMEOUT`、空闲 `KEEPALIVE_IDLE_TIMEOUT`；先做 Host 校验，再按路由分派；`/invoke` 额外用 `Semaphore`（`MAX_CONCURRENT_INVOKES`）与 `try_acquire`（超限 503）；SSE 用 `MAX_SSE_CLIENTS` 的 `Semaphore` 并 `claim_stream`/`release_stream`；所有 JSON 响应走 `response_head`；`/events` 返回 `{ ok, cursor, dropped, events }`（`PollOutcome`），409 语义按契约；`/invoke` 解析 `args`/`argsBase64`/`headers`/`clientId`，非法 → 400；`dispatch::invoke` 的 `Ok`/`Err` 按契约包信封（`encoding` 字段由 Task 3 填充，本任务先保留 `Raw` → base64 的实现位置但可留 TODO？**不允许 TODO**：本任务必须实现 `Raw` → `{ data: <base64>, encoding: "base64" }`，因为它只依赖 `base64` crate）。
  `dispatch.rs` 的 `response_body_to_value` 相应改为返回 `(Value, Option<&'static str>)` 或直接由 `server.rs` 组装——由实现者选择，但契约形状不变。

- [ ] **Step 5: 重写 `lib.rs` 的启动与配置**

  `start()` 同步绑定（`std::net::TcpListener::bind`，失败按 `BridgeConfig.port` 退化为随机端口后再失败才报错）、写描述文件、生成 token、`app.manage(BridgeHandle)`、用 `OnceLock`/`AtomicBool` 防重复、spawn accept 循环；日志改 `log::{info, warn, error}`，启动失败额外 `eprintln!`；`Plugin::on_event` 在 `RunEvent::Exit` 时 `descriptor::remove`。`BridgeConfig` 增加 `require_token: bool`（默认 `true`）与全部 getter。`BridgeContext` 泛型化并携带契约字段。

- [ ] **Step 6: 运行测试与静态检查**

  Run: `cd src-tauri && cargo fmt --all && cargo clippy --all-targets -- -D warnings && cargo test`
  Expected: 全绿。

- [ ] **Step 7: 提交**

  ```bash
  git add src-tauri
  git commit -m "feat(server): token 鉴权、Host/Origin 校验、限额与超时、原子描述文件、同步绑定启动"
  ```

## Task 3: Channel 桥接与请求头透传（Rust）

**Files:**
- Create: `src-tauri/src/channel.rs`
- Modify: `src-tauri/src/dispatch.rs`（args 扫描 + claim + headers 透传）、`src-tauri/src/lib.rs`（`mod channel;`、插件 `invoke_handler` 注册 `channel_data`、`js_init_script`）
- Test: `channel.rs` 与 `dispatch.rs` 的 `#[cfg(test)] mod tests`

**Interfaces:**
- Consumes: Task 1 `EventRegistry::enqueue`；Task 2 `BridgeContext<R>`。
- Produces:
  ```rust
  // channel.rs
  pub(crate) const CHANNEL_ID_PREFIX: &str = "__CHANNEL__:";
  pub(crate) const CHANNEL_EVENT_NAME: &str = "__tauri_channel__";
  /// 深度扫描 JSON，收集所有形如 `__CHANNEL__:<u32>` 的字符串里的 callback id（去重、升序）。
  pub(crate) fn collect_channel_ids(args: &serde_json::Value) -> Vec<u32>;
  /// 生成注入真实 webview 的 init script（字符串）。
  pub(crate) fn init_script() -> String;
  /// 生成认领脚本：window.__TAURI_DEV_BRIDGE_CLAIM__(<id>, "<clientId>")
  pub(crate) fn claim_script(id: u32, client_id: &str) -> String;
  pub(crate) fn channel_data_command<R: Runtime>(registry: EventRegistry<R>) -> impl Fn(tauri::ipc::Invoke) -> ...;
  ```

- [ ] **Step 1: 写失败测试**

  `collect_channel_ids`：顶层/嵌套对象/数组里的 `__CHANNEL__:7` 被收集；`__CHANNEL__:abc`、`__CHANNEL__:`、`channel:7` 不被收集；重复 id 去重；空 args 返回空。
  `init_script`：包含 `runCallback` 包装、`__TAURI_DEV_BRIDGE_CLAIM__` 定义、`plugin:web-dev-bridge|channel_data` 字面量。
  `claim_script`：对含特殊字符的 clientId 做 JSON 字符串转义（用 `"`+`\\` 的最小转义，断言输出可被 `serde_json::from_str::<String>` 解析出原值）。
  `dispatch.rs`：`sanitize_headers` 接受合法键值、拒绝含 CR/LF 的值与非法键名。
  `channel_data_command` 的入参解析：合法 `{ clientId, callbackId, data }` → 队列里出现 `__tauri_channel__` 事件且 payload 形状符合契约（用 `EventRegistry<MockRuntime>` 直接断言 `poll` 结果）；`encoding: "base64"` 时 data 原样保留字符串。

- [ ] **Step 2: 运行测试确认失败**

  Run: `cd src-tauri && cargo test channel dispatch`
  Expected: 失败/编译失败。

- [ ] **Step 3: 实现 `channel.rs` + `dispatch.rs` 改动 + `lib.rs` 注册**

  init script 必须：保存原 `runCallback`；维护 `Map<id, clientId>`；`__TAURI_DEV_BRIDGE_CLAIM__ = (id, clientId) => map.set(id, clientId)`；包装后 `runCallback(id, data)` 命中 map 时 `invoke('plugin:web-dev-bridge|channel_data', { clientId, callbackId: id, data, encoding })` 并 `return`（data 为 ArrayBuffer/typed array 时 `encoding: 'base64'` 且 data 为 base64 字符串），未命中时调用原实现；`delete map` 的时机由实现者决定（收到一次后保留亦可，但不得重复投递同一 id 的后续消息）。
  `dispatch_ipc`：在 `on_message` 之前 `collect_channel_ids(&args)`，对每个 id `webview.eval(claim_script(id, client_id))`（失败仅 `log::warn`）；`InvokeRequest.headers` 由 `sanitize_headers` 结果构造（`http::HeaderMap`，用 `HeaderName::from_bytes`/`HeaderValue::from_str`，非法项跳过并 `log::debug`）。
  `lib.rs`：插件构建时 `.invoke_handler(tauri::generate_handler![channel_data])`（命令名 `channel_data`，插件名 `web-dev-bridge` → `plugin:web-dev-bridge|channel_data`）与 `.js_init_script(channel::init_script())`。命令签名从 `tauri::ipc::Invoke`/`Request` 取参（参考 tauri 2.13 `event/plugin.rs` 的 `#[command(root = "crate")]` 写法）。

- [ ] **Step 4: 运行测试与静态检查**

  Run: `cd src-tauri && cargo fmt --all && cargo clippy --all-targets -- -D warnings && cargo test`
  Expected: 全绿。

- [ ] **Step 5: 提交**

  ```bash
  git add src-tauri
  git commit -m "feat(channel): 桥接 tauri::ipc::Channel 与请求头，Raw 响应改 base64 信封"
  ```

## Task 4: 浏览器侧 shim / 传输 / 发现 / vite 插件（TS）

**Files:**
- Create: `src/serialize.ts`、`src/__tests__/index.test.ts`、`src/__tests__/vite.test.ts`、`src/__tests__/serialize.test.ts`
- Modify: `src/constants.ts`、`src/types.ts`、`src/internals.ts`、`src/transport.ts`、`src/discovery.ts`、`src/index.ts`、`src/vite.ts`、既有 4 个测试文件
- Modify: `package.json`（新增 `test:coverage` 脚本与 `@vitest/coverage-v8` devDependency）、`vitest.config.ts`（coverage 阈值）
- Modify: `dist/**`（`pnpm run build` 产物，必须提交）

**Interfaces:**
- Consumes: 协议契约（HTTP 形状、token 头、`__tauri_channel__` 事件、base64 信封）。
- Produces（Task 5 文档依赖）：最终的前端选项与常量清单。

- [ ] **Step 1: 写失败测试**

  `serialize.test.ts`：`Map` → 普通对象；嵌套 `Uint8Array`/`ArrayBuffer` → 数字数组；带 `__TAURI_TO_IPC_KEY__` 的对象调用该方法；顶层 `Uint8Array`/`ArrayBuffer`/`Array` → `{ argsBase64 }`；`bytesToBase64`/`base64ToBytes` 往返一致（含空数组、长度非 3 倍数）。
  `internals.test.ts`（新增用例）：同一事件两个监听器都收到事件；退订其一不影响其二；`metadata` 含 `currentWebview.label` 与 `plugins`；`invoke` 把 `options.headers` 透传给传输层；`__tauri_channel__` 事件路由到 `runCallback`（base64 → `ArrayBuffer`）。
  `transport.test.ts`（新增用例）：请求带 `X-Bridge-Token`；`401` → 使 descriptor 失效并重试一次；`fetch` 抛错 → 失效并重试；`dropped` 透出；`409` 抛明确错误；`encoding: "base64"` 的响应还原为 `ArrayBuffer`；`envelope.error` 为 `undefined` 时抛 `Error`；`invoke` 传入 `AbortSignal`。
  `discovery.test.ts`（新增用例）：`/health` 非本桥（`bridge` 字段不符）→ 视为不可用；descriptor 的 `app` 与 `/health` 不一致 → 不可用；显式 `port` 探测失败 → 返回 `null` 且**不**请求发现路由；`waitForBridge` 超时返回 `null`。
  `index.test.ts`：Tauri 环境（存在 `__TAURI_INTERNALS__`）→ `installed === false` 且不改动全局；普通浏览器 → 注入 `__TAURI_INTERNALS__`/`__TAURI_EVENT_PLUGIN_INTERNALS__`/`__TAURI_DEV_BRIDGE__`；未 `listen` 前不发起 `/events` 轮询，首次 `listen` 后开始；`dispose()` 停止轮询并清理全局；重复 `installWebDevBridge()` 返回同一句柄。
  `vite.test.ts`：读到描述文件时原样返回（含 `token`）；pid 不存在（用 `process.kill(pid, 0)` 抛错的 pid，例如 `2**31-1`）→ 返回 `null` 负载；`WEB_DEV_BRIDGE_DESCRIPTOR` 覆盖生效。

- [ ] **Step 2: 运行测试确认失败**

  Run: `pnpm test`
  Expected: 新增用例失败。

- [ ] **Step 3: 实现**

  按契约实现；`internals.ts` 的订阅表改为 `Map<event, Map<handlerId, eventId>>`；`runCallback` 未命中时用 `console.debug`；`serialize.ts` 的 base64 用 `btoa`/`atob`（无 `node:` 依赖）；`transport.ts` 通过构造参数注入 `invalidate()` 回调与超时；`index.ts` 的 `resolveDescriptor` 支持失效重发现并去掉 `ready()` 死分支。

- [ ] **Step 4: 运行全部前端检查并重建产物**

  Run: `pnpm type-check && pnpm test && pnpm exec prettier --write "src/**/*.ts" && pnpm run build`
  Expected: 全绿；`dist/` 更新。

- [ ] **Step 5: 提交**

  ```bash
  git add src package.json vitest.config.ts dist
  git commit -m "feat(bridge): token 透传、官方 internals 形状、Channel 事件、序列化对齐、懒启动轮询"
  ```

## Task 5: 文档、CI 与版本收口

**Files:**
- Modify: `README.md`、`README.en.md`、`docs/architecture.md`、`docs/troubleshooting.md`、`SECURITY.md`、`CONTRIBUTING.md`、`CHANGELOG.md`、`.github/workflows/ci.yml`、`.github/workflows/release.yml`、`src-tauri/Cargo.toml`（`rust-version`、`crate-type`）、`package.json`（`version`、`packageManager`、`engines`）
- Create: `docs/protocol.md`、`docs/compatibility.md`

**Interfaces:**
- Consumes: Task 1–4 的最终代码（必须先读代码再写文档，禁止凭计划臆写）。

- [ ] **Step 1: 读代码确认事实**

  逐一核对：HTTP 状态码与响应形状、token 头名称、事件订阅 id 语义、`target` 支持范围、Channel 事件名、base64 信封、客户端上限/TTL/队列容量、超时与限额常量、`start()` 返回类型与错误、前端选项与默认值。

- [ ] **Step 2: 写 `docs/protocol.md`**

  包含：端点表（方法/路径/鉴权/状态码）、请求与响应示例（含 `argsBase64`、`encoding`）、事件游标与 `dropped` 语义、clientId 规则与 poll/stream 互斥、Channel 桥接机制、限额与超时常量表、错误码表。

- [ ] **Step 3: 写 `docs/compatibility.md`**

  已验证矩阵：Tauri 版本（本地实测 2.13.0；MSRV 见下）、`@tauri-apps/api` v2、Node 版本、浏览器；已知不支持项与替代方案。

- [ ] **Step 4: 更新 README（中英）、architecture、troubleshooting、SECURITY、CONTRIBUTING、CHANGELOG**

  必须包含：token 鉴权与 `curl` 用法变化（从描述文件取 token）、`require_token(false)`、事件 `target` 语义、Channel 支持、base64 二进制、客户端生命周期、限额与超时、威胁模型（DNS rebinding、本机进程、token 泄漏路径）、`convertFileSrc` 仍为原样返回、MSRV 说明、`start()` 返回 `Result<Option<BridgeHandle>, BridgeError>`。修正 `troubleshooting.md` 里 `curl -N /health` 的错误示例与 tracing 说法；CONTRIBUTING 去掉不存在的 `pnpm lint`、统一 Node/pnpm/Rust 版本；CHANGELOG 新增 `0.2.0` 段（Added/Changed/Breaking/Fixed）。

- [ ] **Step 5: 更新 CI 与发布流程**

  `ci.yml` 增加：MSRV job（`dtolnay/rust-toolchain@<rust-version>` + `cargo check`）、`cargo audit`（`rustsec/audit-check`）、前端覆盖率（`pnpm test:coverage`）与 Node 20/22 矩阵。`release.yml` 增加：tag 与 `package.json`/`Cargo.toml` 版本一致性校验、前端测试、`pnpm publish --provenance`。

- [ ] **Step 6: 版本与元数据**

  `package.json` 与 `src-tauri/Cargo.toml` 版本 → `0.2.0`；`package.json` 增加 `"packageManager": "pnpm@10"`、`"engines": { "node": ">=20" }`；`Cargo.toml` 的 `rust-version` 设为与 CI MSRV job 一致的值（先在本地用 `cargo +<ver> check` 验证；无法安装工具链时保留原值并在 `docs/compatibility.md` 注明"MSRV 跟随 tauri 实际解析版本"，同时把 CI job 的工具链设为该值）；`crate-type` 改为 `["rlib"]`。

- [ ] **Step 7: 校验并提交**

  Run: `pnpm type-check && pnpm test && pnpm run build && cd src-tauri && cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test`
  Expected: 全绿；`git diff --exit-code -- dist` 干净。
  ```bash
  git add -A
  git commit -m "docs: v0.2 协议/兼容/安全文档，CI 补 MSRV、审计与覆盖率"
  ```

---

## 自检记录（写计划时已完成）

- 契约覆盖：P0-1（Task 2）、P0-2（Task 1）、P0-3（Task 1）、P1-1（Task 3）、P1-2（Task 1）、P1-3（Task 4）、P1-4（Task 2）、P1-5（Task 2）、P1-6（Task 2）、P1-7（Task 5）、F1/F2/F3/F4/F5/F6（Task 4/1）、S1–S6（Task 2/4）、Q1–Q12（Task 1/2/4/5）、A1–A4（Task 1/2/3/4）、T1–T4（Task 1/2/3/4/5）、D1–D5（Task 5）。
- 未纳入：keep-alive 之外的 HTTP/1.1 特性（chunked 请求体、100-continue）、多 webview 标签的自动选择、桥的请求录制回放（路线图项）。
