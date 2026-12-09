# 协议契约

本文是 `tauri-plugin-web-dev-bridge` 的**线路协议**权威说明：
桥的 HTTP 接口、事件通道、Channel 桥接、二进制编码、限额与超时、错误码。

> 本文描述的是**最终代码**的行为，不是设计草稿。
> 每条结论都能在源码里找到对应实现（文件:行号以 v0.2.0 为准）。

---

## 1. 传输与鉴权

### 1.1 监听地址

桥只监听 `127.0.0.1`（IPv4 loopback），端口默认 `6222`；
端口被占用时**自动退化为系统随机端口**（`src-tauri/src/lib.rs` 的 `bind_listener`）。
实际端口写在描述文件里。

### 1.2 令牌

| 项 | 值 | 出处 |
| --- | --- | --- |
| 请求头名 | `X-Bridge-Token` | `src-tauri/src/http.rs` 的 `ALLOW_HEADERS` / 前端 `src/constants.ts` 的 `BRIDGE_TOKEN_HEADER` |
| 令牌形态 | 64 位**小写十六进制**（32 字节 CSPRNG） | `src-tauri/src/auth.rs` 的 `generate_token` |
| 生命周期 | **每次启动重新生成**；桥重启后旧令牌立刻失效 | `src-tauri/src/lib.rs` 的 `start()` |
| 比较方式 | 常量时间（逐字节 XOR 累加） | `src-tauri/src/auth.rs` 的 `token_matches` |

**令牌校验默认关闭**：`Builder::require_token(true)` 开启后，
除 `GET /health` 与 `OPTIONS` 外**所有**端点都必须带 `X-Bridge-Token`；
缺失或不匹配 → `401 {"ok":false,"error":"unauthorized"}`。

默认**不**开启令牌时，服务端**忽略** `X-Bridge-Token` 请求头（带上也无妨），
`Host` / `Origin` 校验**仍然总是生效**；
但也因此，**任何**能访问 `127.0.0.1:{port}` 的进程与网页都能调用应用的全部命令。
两条收紧路径见 [SECURITY.md](../SECURITY.md)
（`Builder::allow_origin(...)` 或 `Builder::require_token(true)`）。

### 1.3 描述文件

浏览器侧发现桥的**唯一**入口。默认路径 `<系统临时目录>/tauri-web-dev-bridge.json`。

优先级（`src-tauri/src/descriptor.rs` 的 `resolve_descriptor_path`）：

```text
环境变量 WEB_DEV_BRIDGE_DESCRIPTOR  >  Builder::descriptor_path(path)  >  <temp>/tauri-web-dev-bridge.json
```

> 环境变量的优先级**更高**。Rust 侧与 vite 中间件（`src/vite.ts` 的 `resolveDescriptorPath`）
> 用的是同一套优先级，因此两边一定读到同一份文件。

内容（字段名是 camelCase）：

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

| 字段 | 含义 |
| --- | --- |
| `port` | 桥**实际**监听的端口 |
| `pid` | 宿主应用进程号 |
| `url` | 桥的基地址 |
| `token` | 本次启动的鉴权令牌 |
| `app` | `app.config().identifier`（取不到时退回 `package_info().name`） |
| `startedAt` | **插件 `initialize` 的时刻**（Unix 毫秒）——见 [§8.3](#83-startedat-的真实含义) |

安全属性：

- **Unix 下权限 `0600`**（只有本人可读）；
- **原子写**：先写同目录的 `<path>.tmp-<pid>-<nanos>`，再 `rename` 覆盖目标，
  浏览器要么读到旧内容要么读到新内容，**永远不会读到半截 JSON**；
- **应用退出时删除**（插件的 `on_event` 收到 `RunEvent::Exit` 时）。

### 1.4 `Host` 校验（挡 DNS rebinding）

`Host` 头必须**恰好一个**，且主机部分为 `127.0.0.1` / `localhost` / `[::1]`（大小写不敏感），
端口必须是桥的**实际**端口。否则 → `403 {"ok":false,"error":"forbidden host"}`。

**所有端点都校验 `Host`，包括 `/health`**。

### 1.5 `Origin` 校验（挡恶意网页）

`allow_origin` 默认为 `*`（不限制）。若配置了具体来源，且请求带 `Origin` 头且与之不等
→ `403 {"ok":false,"error":"forbidden origin"}`。**没有** `Origin` 头（curl 等非浏览器客户端）一律放行。

### 1.6 公共响应头

| 响应 | 头 |
| --- | --- |
| 全部 | `Access-Control-Allow-Origin: <allow_origin>`、`Access-Control-Allow-Methods: GET, POST, OPTIONS`、`Access-Control-Allow-Headers: Content-Type, X-Bridge-Token`、`Vary: Origin`、`Cache-Control: no-store` |
| 预检（`OPTIONS`） | 追加 `Access-Control-Max-Age: 86400`；状态 `204`，**不带 `Content-Length`** |
| SSE | `Content-Type: text/event-stream; charset=utf-8`、`Cache-Control: no-cache, no-transform`、`Connection: close`、`Transfer-Encoding: chunked` |

---

## 2. 端点表

| 方法 | 路径 | 令牌 | 成功 | 说明 |
| --- | --- | --- | --- | --- |
| `GET` | `/health` | **免** | `200` | 桥的基本信息，**不含任何密钥** |
| `POST` | `/invoke` | 默认免；开启令牌校验时必需 | `200` | 执行一条真实的 Tauri 命令 |
| `GET` | `/events?client=<id>&since=<cursor>` | 默认免；开启令牌校验时必需 | `200` | 短轮询拉事件 |
| `GET` | `/events/stream?client=<id>` | 默认免；开启令牌校验时必需 | `200` | SSE 事件流（辅助通道） |
| `OPTIONS` | 任意 | 免 | `204` | CORS 预检 |

> 「令牌」列说的是 `X-Bridge-Token`：**默认不要求**（`Builder::require_token(true)` 才要求）。

未知路径 → `404`；已知路径但方法不对 → `405`。

### 2.1 `GET /health`

```json
{
  "ok": true,
  "bridge": "tauri-plugin-web-dev-bridge",
  "version": "0.2.0",
  "pid": 1234,
  "app": "com.example.app",
  "webview": "main",
  "startedAt": 1733700000000
}
```

- `bridge` 是固定标识 `tauri-plugin-web-dev-bridge`，**前端探活必须校验它**
  （否则本机上任何占用该端口的服务都会被误认成桥）；
- `version` = `env!("CARGO_PKG_VERSION")`；
- **绝不包含令牌**；
- 已知描述文件里的 `app` 时，`/health` 的 `app` 必须与之一致，否则视为陈旧数据（前端会重新发现）。

### 2.2 `POST /invoke`

请求体：

```json
{
  "cmd": "db_get_app_config",
  "args": { "key": "value" },
  "clientId": "client-x",
  "headers": { "X-Foo": "bar" }
}
```

| 字段 | 必需 | 说明 |
| --- | --- | --- |
| `cmd` | 是 | Tauri 命令名（不能为空） |
| `args` | 二选一 | JSON 负载 |
| `argsBase64` | 二选一 | base64 编码的原始字节 → 桥侧还原为 `InvokeBody::Raw` |
| `clientId` | 否 | 缺省 `"default"`；必须匹配 `^[A-Za-z0-9_.-]{1,64}$` |
| `headers` | 否 | 透传给应用的请求头；键必须匹配 `^[A-Za-z0-9-]+$`，值不得含 CR/LF |

`args` 与 `argsBase64` **必须且只能提供其一**：同时出现或都缺失 → `400`。

响应（HTTP `200` 只表示「桥正常」，**业务成败看 `ok`**）：

```json
{ "ok": true, "data": { "...": "..." } }
{ "ok": true, "data": "AQID", "encoding": "base64" }
{ "ok": false, "error": "命令错误信息" }
```

- `data` 是二进制（`InvokeResponseBody::Raw`）时，信封形如
  `{ ok: true, data: "<base64>", encoding: "base64" }`；
- 命令失败时 `error` 是**命令的原始错误负载**（与 Tauri IPC 的 reject 值同构，可以是字符串也可以是对象）。

### 2.3 `GET /events?client=<id>&since=<cursor>`

```json
{
  "ok": true,
  "cursor": 42,
  "dropped": 0,
  "events": [ { "seq": 43, "event": "name", "payload": { } } ]
}
```

- `client` 缺省 `"default"`；非法 → `400`；
- `since` 缺省 `0`；**非法（非数字）→ `400`**（`invalid since cursor`），
  静默当 0 处理会把全部积压事件重放一遍；
- `cursor` 是**下次拉取要带的游标**（单调递增）；
- `dropped` 是**自该客户端上次成功 poll 以来**因队列溢出被丢弃的事件数；
  **只统计「从未投递给浏览器」的事件**——已投递的事件在投递后就会从队列里移除，
  既不占用队列容量，也不计入 `dropped`（否则前端会报「假的丢事件告警」）；
- `events[].payload` 是 JSON 值（不是字符串）。

### 2.4 `GET /events/stream?client=<id>`（SSE，辅助通道）

帧格式（**全部走默认的 `message` 通道**，不在 SSE 层声明 `event:` 字段；事件名放在 JSON 负载里）：

```text
data: {"seq":43,"event":"name","payload":{"...":"..."}}\n\n
data: {"dropped":7}\n\n
: ping\n\n
```

- `data: {"dropped":N}` 是**丢弃通知**：发生队列溢出时先发一帧，再继续发正常事件帧；
- `: ping` 是**心跳注释帧**（15s 一次），`EventSource` 会忽略它，但能保持连接活跃；
- 帧间隔：桥内部每 `200ms` 排空一次队列。

---

## 3. 事件语义

浏览器的 `listen()` 被前端 shim 转成 `plugin:event|listen` 调用，桥在 **Rust 侧**注册真实监听，
事件进入**该客户端**的队列，再由前端轮询取回。

### 3.1 订阅目标（`target`）

`plugin:event|listen` 的入参：

```json
{ "event": "name", "target": { "kind": "Any", "label": "main" } }
```

`target` 缺省等价于 `{ "kind": "Any" }`。`kind` 取值与官方 `EventTarget` 一致：

| `kind` | 语义 | 桥侧展开成的 Rust 监听目标 |
| --- | --- | --- |
| `Any` | 全收 | `App` + 每个**视图窗口**的 `Window` / `Webview` / `WebviewWindow` |
| `App` | 应用级 | `App` |
| `Window` | 承载窗口（label） | `Window{label}` |
| `Webview` | 视图（label） | `Webview{label}` |
| `WebviewWindow` | 视图窗口（label） | `WebviewWindow{label}` |
| `AnyLabel` | 标签匹配到的全部目标 | 匹配该 label 的 `Window` / `Webview` / `WebviewWindow` |

要点：

- `Any` **必须**覆盖 `emit_to(Window|Webview|WebviewWindow|AnyLabel, ...)`：
  官方的 `emit_to` **不会**投递给 `EventTarget::App` 的监听器，因此只注册 `App` 会漏掉所有定向 emit。
  桥按 **payload 身份去重**（同一次 emit 只入队一次）；
- `Any` 还会监听 tauri 的 `tauri://window-created` / `tauri://webview-created`，
  在窗口 / 视图创建后**补齐**新标签的监听器（并剔除已销毁目标的失效监听器）；
- **独立窗口（非视图窗口）与子 webview 需要 tauri 的 `unstable` 特性**，
  本插件**没有开启**（开启会通过 feature unification 影响消费方）。
  因此这两类目标解析不到，会返回**明确的错误**（`target not found: ...`），
  而不是静默地收不到事件；
- ⚠️ **`Any` 同样只覆盖「视图窗口」**：`Any` 展开出来的 Rust 监听目标是
  `App` + 每个**视图窗口**（`WebviewWindow`）的 `Window` / `Webview` / `WebviewWindow`。
  **独立窗口与子 webview 不在其中**——因此发往这些目标的**定向 emit 收不到，
  而且不报错**（`Any` 订阅不会因此失败，只是覆盖不到）。
  需要覆盖它们，请让应用把事件 `emit` 到 `App` 或某个视图窗口。

事件名规则：非空、长度 ≤ 200 字符、每个字符满足
`char::is_alphanumeric() || matches!(c, '-' | '/' | ':' | '_')`（与 tauri 的
`is_event_name_valid` 对齐，**允许 Unicode** 字母数字）。
非法事件名会让 tauri 的 `Listener::listen` 直接 **panic**，因此桥在注册前就拦下。

### 3.2 订阅 id

`plugin:event|listen` 的返回值是**桥内订阅 id**（`u32`，每个桥实例从 `1` 单调递增）。

- **同一事件名重复订阅会拿到不同的 id**，两条订阅**各自独立**；
- 退订其中一个**不影响**另一个（Rust 监听器按 `(事件名, 目标)` 引用计数，归零才 `app.unlisten`）；
- `plugin:event|unlisten` 的入参是 `{ "event": "name", "eventId": <id> }`，
  **未知 id 幂等返回 `null`**；越界的 id（≥ 2³²）被直接忽略（截断会误退订别的订阅）。

前端 shim 把订阅 id 包进回调负载，与官方 `listen` 的形状一致：

```ts
{ event: 'traffic-data', id: 1234, payload: { ... } }
```

### 3.3 客户端（clientId）生命周期

| 规则 | 值 | 出处 |
| --- | --- | --- |
| 格式 | `^[A-Za-z0-9_.-]{1,64}$` | `events.rs` 的 `validate_client_id` |
| 客户端数上限 | 64；超出时淘汰**最久未 poll** 的那个（并取消它的全部订阅） | `events.rs` 的 `DEFAULT_MAX_CLIENTS` |
| 空闲 TTL | 300s 未 poll → 下一次清扫时淘汰（清扫至多每 30s 触发一次） | `events.rs` 的 `DEFAULT_CLIENT_TTL` |
| 单客户端队列 | 1024；溢出时**丢最旧**的 | `events.rs` 的 `DEFAULT_QUEUE_CAPACITY` |
| 溢出可见性 | 通过 `/events` 的 `dropped` 字段暴露 | `events.rs` 的 `dropped_since_poll` |

### 3.4 清扫（sweep）的实际触发条件

空闲淘汰（TTL）不是由后台定时器驱动的，而是**搭车**在客户端活动上：

| 触发点 | 说明 |
| --- | --- |
| `poll`（`GET /events`） | 最常见的触发点 |
| `listen`（`plugin:event\|listen`） | 订阅时顺带清扫一次 |
| `claim_stream`（`GET /events/stream`） | 认领 SSE 流时顺带清扫一次 |

每次触发都会先看**节流间隔**（30s）：距上次清扫不足 30s 就直接跳过。

> ⚠️ **实际后果**：如果**所有**客户端都停止活动（没有 `poll` / `listen` / `claim_stream`），
> 清扫就**不会**发生——陈旧客户端会一直留到**下一个**客户端活动为止。
> 也就是说，“空闲 300s 后淘汰”实际上是“空闲 300s 且**之后**有人活动时淘汰”。

### 3.5 poll 与 SSE 互斥

同一个客户端**要么**走短轮询，**要么**走 SSE，不能两者兼用（否则同一批事件会被重复消费）。

| 情形 | 结果 |
| --- | --- |
| 客户端正处于 SSE 流模式，又来 `GET /events` | `409 {"ok":false,"error":"client is streaming"}` |
| 客户端**已经 poll 过**（哪怕只是轮询了一次），又来 `GET /events/stream` | `409`（`client is polling`） |
| SSE 连接断开 | 释放流模式，客户端回到「无模式」，**可以**再走轮询 |

> 「poll 过一次的客户端不能再开 SSE」是**有意**的：轮询模式一旦确立就**不会**被
> `release_stream` 改回去。

---

## 4. Channel 桥接

Tauri 的 `Channel` 是「Rust → 前端」的单向推送通道。浏览器里的回调 id 与真实 webview 里的
回调 id 是**两套互不相干**的空间，因此需要一层桥接。

### 4.1 链路

```text
浏览器  POST /invoke { cmd, args }        （args 里含 "__CHANNEL__:<随机 u32>"）
   │
   ├─ 桥在派发命令**之前**扫描 args（含嵌套），收集所有 "__CHANNEL__:<u32>" 的 id
   │    并在真实 webview 里执行认领脚本：
   │      window.__TAURI_DEV_BRIDGE_CLAIM__(<id>, "<clientId>")
   │
   ├─ 真实 webview 的 init script 拦截回调分发
   │    （命中已认领 id 的消息改投给桥，其余走官方实现）
   │
   ├─ init script 通过核心事件插件的 emit 发成一条**应用级**事件：
   │      plugin:event|emit { event: "tauri-web-dev-bridge:channel-data", payload: {...} }
   │
   ├─ 桥在 Rust 侧监听 "tauri-web-dev-bridge:channel-data"，
   │    校验 (clientId, callbackId) 是该客户端已认领的 id，
   │    再把消息写进对应客户端的队列（事件名固定 "__tauri_channel__"）
   │
   └─ 浏览器轮询到 "__tauri_channel__" 事件后，投给本地的回调
```

### 4.2 为什么走核心事件插件的 `emit`

本插件**没有**自己的 ACL 权限清单（没有 `permissions/`，也没有在 `build.rs` 里生成权限清单），
因此 `plugin:web-dev-bridge|channel_data` 这类**自定义命令**在**带 capability 的宿主应用**里
会被宿主 ACL 拒绝——命令在到达插件之前就被 tauri 拦下，Channel 桥接在真实应用里完全不通。

核心事件插件的 `emit` 属于 `core:event:default`（`core:default` 的一部分），宿主应用**零改动**即可放行。

> **已知边界**：宿主的 capability 里必须包含 `core:event:default`
> （否则应用自己的 `listen` 也不工作）。这是唯一需要宿主配合的地方。

保留的事件名（**不要改**，两端都写死并互相自检）：

| 名称 | 常量 | 用途 |
| --- | --- | --- |
| `tauri-web-dev-bridge:channel-data` | `channel.rs` 的 `CHANNEL_BRIDGE_EVENT_NAME` | 真实 webview → Rust 的转发事件 |
| `__tauri_channel__` | `channel.rs` 的 `CHANNEL_EVENT_NAME` | 桥 → 浏览器的队列事件名 |

### 4.3 init script 的拦截点

脚本注入**真实 webview**（`Plugin::initialization_script`）。

它拦截的是 `window.__TAURI_INTERNALS__.callbacks.get`（回调表），**不是** `runCallback`：

- tauri 用 `Object.defineProperty` 定义 `runCallback`，缺省属性即
  `writable: false, configurable: false`——直接赋值会**静默失败**，
  `Object.defineProperty` 重定义会抛 `TypeError`，**无法包装**；
- `runCallback` 内部是查 `__TAURI_INTERNALS__.callbacks` 这张表拿回调的，
  因此**拦截这张表的 `get`** 与「包装 `runCallback」在行为上完全等价，
  且对官方回调零影响：**未认领**的 id 原样返回官方实现。

### 4.4 真实 webview 里的 Channel 数据形状

Tauri 的 `Channel` 在真实 webview 里投递数据时，**`runCallback` 收到的参数永远是一个对象**
（`tauri-2.13.0/src/ipc/channel.rs:299,304,319,330`）：

| 场景 | `runCallback(id, …)` 收到的参数 |
| --- | --- |
| 小 JSON 负载 | `{ message: <JSON 值>, index: <序号> }` |
| 小二进制负载 | `{ message: <ArrayBuffer>, index: <序号> }` |
| 大二进制负载（走 fetch） | `{ message: <ArrayBuffer>, index: <序号> }` |
| 结束信号 | `{ end: true, index: <序号> }` |

`index` 是**每条 channel 自己的**递增序号（从 `0` 开始）。

**桥是原样转发的**：init script 拿到的就是这个对象，桥不解析、不改写它的业务字段，
只负责把其中的二进制换个能穿过 IPC 的表示（见 [§4.5](#45-消息负载与二进制)）。

### 4.5 消息负载与二进制

真实 webview → Rust → 浏览器的负载形状：

```json
{ "clientId": "client-a", "callbackId": 7, "data": { "index": 0 }, "raw": { "message": "AQID" } }
```

| 字段 | 语义 |
| --- | --- |
| `clientId` | 目标浏览器客户端。**由桥回填**，用于排查消息路由；浏览器侧**忽略**它 |
| `callbackId` | 回调 id（见 [§4.6](#46-回调-id)） |
| `data` | 消息负载——就是 `runCallback` 收到的那个对象（[§4.4](#44-真实-webview-里的-channel-数据形状)） |
| `encoding` | 仅当 `data` **整体**是 base64 字符串时出现，固定为 `"base64"` |
| `raw` | `data` 的**自有属性**里那些二进制字段的 base64（键 → base64 字符串） |

二进制处理规则：

- **对象里的**二进制字段（`data` 的自有属性是 `ArrayBuffer` / TypedArray）
  → init script 在**投递前**逐字段转成 base64 放进 `raw`，`data` 只保留其余字段。
  例如小二进制 channel 消息：
  `data = { message: ArrayBuffer, index: 0 }` →
  `data = { index: 0 }` + `raw = { message: "<base64>" }`；
- **顶层**二进制 → 整体转 base64，`data` 是 base64 字符串 + `encoding: "base64"`。
  ⚠️ 按 [§4.4](#44-真实-webview-里的-channel-数据形状)，tauri 真实投递的 Channel 数据
  **永远是对象**，因此这条分支在真实 webview 里**实际不会触发**——
  它只是**防御性保留**（万一将来 tauri 改了投递形状也不会丢数据）；
- **只覆盖一层**：`raw` 只处理 `data` 的**自有属性**。
  对象里**再嵌套**的 `ArrayBuffer`（例如 `data.message.some.buffer`）
  仍会被官方 IPC 序列化退化成**数字数组**（`[1,2,3]`），拿不到原始字节。
  这是官方序列化的既有行为，本插件没有改变它。

浏览器侧的还原：

1. `encoding === "base64"` → `data` 还原成 `ArrayBuffer`；
2. `raw` 里的每个键 → 还原成 `ArrayBuffer`，**合并回** `data`；
3. `runCallback(callbackId, data)`。

于是浏览器里的 `Channel.onmessage` 收到的参数与桌面端**完全同构**
（例如 `{ message: ArrayBuffer, index: 0 }`）。

### 4.6 回调 id

| 项 | 值 |
| --- | --- |
| 形态 | **随机 `u32`**（`crypto.getRandomValues`，不可用时退回「per-page 随机种子 + 计数器」） |
| 与官方一致 | 官方 `tauri/scripts/core.js` 用的就是 `window.crypto.getRandomValues(new Uint32Array(1))[0]` |

**为什么必须是随机的**：浏览器侧的回调 id 会被写进命令参数（`__CHANNEL__:<id>`），
Rust 侧据此把 channel 与某个客户端绑定。若 id 是「每个页面从 1 递增」，
**多个标签页**会分配到**相同的 id**（两个页面的第 7 个回调都是 `7`），
而真实 webview 只有一张认领表——后认领的标签页会覆盖先认领的，
导致消息**跨客户端错投**。随机 u32 让撞号概率可以忽略。

Rust 侧还有一层**兜底校验**：

> `(clientId, callbackId)` 必须是**该客户端已认领**的 id，否则这条消息**被丢弃**。

也就是说，即使发生撞号，也不会把 A 客户端的 Channel 消息投递给 B 客户端；
而且**任何能 `app.emit` 的代码**都无法往任意客户端的队列里写任意负载
（转发事件是应用级的，不校验就能伪造）。

认领表是**进程级**的一份（派发命令的一方登记、收到转发事件的一方校验，两边看同一张表），
并且**有界**：

| 项 | 上限 | 超限行为 |
| --- | --- | --- |
| 每个客户端保留的已认领 id 数 | 256 | 淘汰最旧的 |
| 跟踪的客户端数 | 64 | 整体淘汰最老的客户端 |

### 4.7 认领 id 的生命周期

**已认领的 callback id 不自动释放**：channel 可以在命令返回之后继续推送消息，
提前释放会让后续消息丢失（页面刷新时整张表自然作废）。

### 4.8 已知竞态：认领脚本是**异步**投递的

桥在派发命令**之前**用 `webview.eval(认领脚本)` 在真实 webview 里登记 callback id，
但 `eval` 是**异步投递**的：命令返回后，认领脚本**可能还没真正执行**。

若命令在认领生效**之前**就推送了第一条 Channel 数据，
这条消息会走官方的 `runCallback`——而浏览器侧根本没有这个 id 的回调，
于是它被**丢弃**（表现为该客户端漏掉了 Channel 的第一条消息）。

- **概率低**：认领脚本是同步的一段 JS，而命令通常要经过参数反序列化与业务逻辑；
- **只影响第一条**：认领一旦生效，后续消息都正常；
- **不报错**：这是官方回调分发机制的既有行为，本插件没有改变它。

---

## 5. 二进制与编码

| 方向 | 形态 | 说明 |
| --- | --- | --- |
| 请求（浏览器 → 桥） | `argsBase64: "<base64>"` | 桥侧还原为 `InvokeBody::Raw`（原始字节负载） |
| 响应（桥 → 浏览器） | `{ "ok": true, "data": "<base64>", "encoding": "base64" }` | 对应 `InvokeResponseBody::Raw` |

前端序列化规则与官方 IPC 对齐：

- 顶层 `Uint8Array` / `ArrayBuffer` / TypedArray → `argsBase64`（**真实字节**）；
- 顶层 `Array` → `argsBase64`（JSON 序列化后的字节，见下方 5.1）；
- 嵌套的 `Uint8Array` / `ArrayBuffer` → **数字数组**（与官方一致）；
- `Map` → 普通对象；
- 带 `__TAURI_TO_IPC_KEY__` 的对象 → 调用该方法。

### 5.1 与官方 IPC 的一处**有意偏离**：顶层 `Array`

| 项 | 官方 IPC | 本插件 |
| --- | --- | --- |
| 顶层 `Array` 的字节 | `String(array)` 的**原始字节**（`[1,2,3]` → `1,2,3`） | **JSON 文本**的字节（`[1,2,3]` → `[1,2,3]`） |

官方把顶层 `Array` 当成「原始 body」，序列化方式是 `String(array)`——
得到的**不是**合法 JSON（`1,2,3`）。本插件**有意偏离**：
统一按 JSON 文本编码，桥侧还原后仍然能拿到一个 JSON 数组。

- **为什么不改回官方行为**：改成 `String(array)` 是**破坏性变更**——
  已经按本插件约定传数组的页面会突然拿到无法解析的负载。
- **需要真正的二进制参数怎么办**：传 `Uint8Array` / `ArrayBuffer`。
  这两条走 `argsBase64` 且**是真实字节**（没有 base64 编码的 JSON 文本），
  与官方语义完全一致（见上表第一行）。
- 行为由测试钉住：`src/__tests__/serialize.test.ts` 的
  「顶层 Array 传的是 **JSON 文本**的字节（有意偏离官方的 String(array)）」。

---

## 6. 限额与超时

### 6.1 服务端

| 项 | 值 | 超限后果 |
| --- | --- | --- |
| 请求头上限 | 64 KiB | `413 {"ok":false,"error":"request header too large"}` |
| 请求体上限 | 8 MiB | `413 {"ok":false,"error":"request body too large"}` |
| 请求头读取**总**截止时间 | 10s | 连接被关闭（不返回响应） |
| 请求体读取超时 | 30s | 连接被关闭 |
| keep-alive 空闲超时 | 30s | 连接被关闭 |
| 同时连接数 | 64 | `503 {"ok":false,"error":"too many requests"}` |
| 并发 invoke | 32 | `503 {"ok":false,"error":"too many requests"}` |
| 同时 SSE 连接数 | 16 | `503 {"ok":false,"error":"too many requests"}` |
| SSE 心跳间隔 | 15s | – |
| SSE 内部排空间隔 | 200ms | – |
| 单次 IPC 超时 | 30s（`Builder::timeout`） | 命令级错误：`命令 \`x\` 执行超时` |

> **请求头读取是「总截止时间」，不是「每次 read 重置」**：
> 一个每次只滴一个字节的慢速客户端，必须在总预算耗尽后被断开；
> 否则 64 个连接槽位都能被这种连接长期占住。

### 6.2 事件注册表

| 项 | 值 |
| --- | --- |
| 客户端数上限 | 64 |
| 客户端空闲 TTL | 300s |
| 清扫节流间隔 | 30s |
| 单客户端队列容量 | 1024 |
| `clientId` 长度上限 | 64 字符 |
| 事件名长度上限 | 200 字符 |
| 每客户端已认领的 Channel callback id 数 | 256（超出淘汰最旧的） |
| 跟踪的 Channel 客户端数 | 64（超出整体淘汰最老的） |

### 6.3 浏览器侧

| 项 | 默认值 | 选项 |
| --- | --- | --- |
| 探活超时 | 5000ms | `probeTimeoutMs` |
| 单次调用超时 | 35000ms | `invokeTimeoutMs` |
| 事件轮询间隔 | 1000ms | `eventPollIntervalMs` |
| 等待桥就绪 | 15000ms | `timeoutMs` |

> 前端的调用超时（35s）**刻意大于**桥的单次 IPC 超时（30s）：
> 这样「命令超时」由桥返回明确错误，而不是浏览器先放弃。

---

## 7. 状态码与错误体

| 状态码 | 何时 | 响应体 |
| --- | --- | --- |
| `200` | 请求成功 | 端点各自的 JSON |
| `204` | CORS 预检 | 无响应体 |
| `400` | 载荷非法（`args`/`argsBase64` 冲突或缺失、非法 `clientId`、非法 `since`、非法透传请求头、请求体不是合法 JSON、缺 `cmd`） | `{"ok":false,"error":"..."}` |
| `401` | **仅在 `require_token(true)` 时**：缺少或错误的 `X-Bridge-Token` | `{"ok":false,"error":"unauthorized"}` |
| `403` | `Host` 不匹配 / `Origin` 不匹配 | `{"ok":false,"error":"forbidden host"}` / `{"ok":false,"error":"forbidden origin"}` |
| `404` | 未知路由 | `{"ok":false,"error":"unknown route"}` |
| `405` | 已知路径、方法不对 | `{"ok":false,"error":"method not allowed"}` |
| `409` | poll / SSE 互斥冲突 | `{"ok":false,"error":"client is streaming"}` |
| `413` | 请求头 / 请求体超限 | `{"ok":false,"error":"request header too large"}` / `{"ok":false,"error":"request body too large"}` |
| `503` | 并发 / 连接 / SSE 数量超限 | `{"ok":false,"error":"too many requests"}` |

**错误体的形状**是 `{"ok":false,"error":"..."}`。

> ⚠️ **JSON 键序不保证**：
> HTTP 层的错误体是**手拼**的字符串，逐字为 `{"ok":false,"error":"..."}`；
> 而命令级失败（`/invoke` 的 `ok:false`）走 `serde_json` 的 `Map`（默认 `BTreeMap`，按键名排序），
> 实际字节是 `{"error":"...","ok":false}`。
> **解析时不要依赖键序**，只依赖字段名。

`/invoke` 的业务失败**仍然是 HTTP `200`**——「桥正常」与「命令成功」是两件事。

---

## 8. 启动语义

### 8.1 `start()`

```rust
pub fn start(app: &mut App<Wry>) -> Result<Option<BridgeHandle>, BridgeError>;
```

**主路径（一行就够）**：

```rust
.setup(|app| {
    tauri_plugin_web_dev_bridge::start(app)?;
    Ok(())
})
```

- `Ok(None)`：**桥被禁用**（`Builder::enabled(false)`）；
- `Ok(Some(handle))`：启动成功；
- `Err(error)`：启动失败（四类，见下）。

**只有需要知道端口 / 地址时**才改用 `if let` 形式：

```rust
.setup(|app| {
    if let Some(handle) = tauri_plugin_web_dev_bridge::start(app)? {
        log::info!("web-dev-bridge 已启动：{}（端口 {}）", handle.url, handle.port);
    }
    Ok(())
})
```

监听套接字在 `start()` 内**同步**绑定（`std::net::TcpListener::bind` → `tokio::net::TcpListener::from_std`）：
绑定失败或描述文件写失败**直接**从 `start()` 返回 `Err`，不会拖到后台任务里才失败
（那时应用已经带着一个死桥跑起来了）。

| `BridgeError` | 何时 |
| --- | --- |
| `PluginNotRegistered` | 插件没注册到 `tauri::Builder` 上 |
| `AlreadyStarted` | 同一个进程里桥已经启动过 |
| `Bind { port, source }` | 监听端口绑定失败（连随机端口也失败） |
| `Descriptor { path, source }` | 描述文件写入失败 |

`BridgeError` 用 `thiserror` 实现，`Bind` / `Descriptor` 保留**真实的** `std::io::Error`
（`source()` 可取到，错误码不丢）。

### 8.2 `BridgeHandle`

```rust
pub struct BridgeHandle {
    pub port: u16,           // 实际监听端口
    pub url: String,         // http://127.0.0.1:{port}
    pub token: String,       // 本次启动的令牌
    pub descriptor_path: PathBuf,
}
```

`BridgeHandle` 手写了 `Debug`：**令牌被脱敏**为 `<redacted>`。
它会被 `app.manage` 登记，也会出现在日志与错误上下文里——派生出来的 `Debug` 会把令牌原样打出来。

### 8.3 `startedAt` 的真实含义

`startedAt` 是**插件 `initialize` 的时刻**（Unix 毫秒），
**不是**「进程启动时刻」——它是**近似值**：插件初始化发生在 Tauri 建窗口之前，
比 `setup` 钩子里的 `start()` 更早，但仍晚于操作系统创建进程。

### 8.4 迁移示例

v0.1.x 的写法仍然能编译（`start()` 的返回值被 `?` 丢弃），但**拿不到端口与令牌**：

```rust
// ❌ v0.1.x 写法：仍能编译，但端口 / 令牌拿不到
.setup(|app| {
    tauri_plugin_web_dev_bridge::start(app)?;
    Ok(())
})
```

v0.2 的**主路径**（推荐，绝大多数项目用这个就行）：

```rust
// ✅ 主路径：一行
.setup(|app| {
    tauri_plugin_web_dev_bridge::start(app)?;
    Ok(())
})
```

**需要端口 / 地址时**（可选）：

```rust
.setup(|app| {
    if let Some(handle) = tauri_plugin_web_dev_bridge::start(app)? {
        log::info!(
            "web-dev-bridge 已启动：{}（令牌见 {}）",
            handle.url,
            handle.descriptor_path.display()
        );
        // 需要端口/令牌时用 handle.port / handle.token
    }
    Ok(())
})
```

---

## 9. 用 `curl` 调试

**默认配置（`require_token(false)`）不需要令牌**——直接调就行。
令牌在**描述文件**里，不在命令行上；**只有开启令牌校验时**才需要先取令牌
（见 [§9.2](#92-启用了令牌校验时require_tokentrue)）。

### 9.1 macOS / Linux / Git Bash（默认配置：不需要令牌）

```bash
# 描述文件路径（环境变量优先）
DESC="${WEB_DEV_BRIDGE_DESCRIPTOR:-${TMPDIR:-${TEMP:-/tmp}}/tauri-web-dev-bridge.json}"

# 取地址（端口可能是系统随机分配的）
URL=$(jq -r .url "$DESC")

# 探活（永远免令牌）
curl "$URL/health"

# 调用一个真实后端命令
curl -X POST "$URL/invoke" \
  -H "Content-Type: application/json" \
  -d '{"cmd":"db_get_app_config","args":{}}'

# 拉取事件（短轮询）
curl "$URL/events?client=my-client&since=0"

# 订阅事件流（SSE，辅助通道）
curl -N "$URL/events/stream?client=my-client"
```

### 9.2 启用了令牌校验时（`require_token(true)`）

`Builder::require_token(true)` 开启后，上面每一条都要多带一个头，
否则返回 `401 {"ok":false,"error":"unauthorized"}`。
**取令牌的步骤只在这个小节里需要**：

```bash
# 令牌在描述文件里
TOKEN=$(jq -r .token "$DESC")

curl -X POST "$URL/invoke" \
  -H "Content-Type: application/json" \
  -H "X-Bridge-Token: $TOKEN" \
  -d '{"cmd":"db_get_app_config","args":{}}'

curl -H "X-Bridge-Token: $TOKEN" "$URL/events?client=my-client&since=0"
curl -N -H "X-Bridge-Token: $TOKEN" "$URL/events/stream?client=my-client"
```

> **没有 `jq` 时**（Windows 上很常见）可以用 Node 取：
>
> ```bash
> DESC="${WEB_DEV_BRIDGE_DESCRIPTOR:-${TMPDIR:-${TEMP:-/tmp}}/tauri-web-dev-bridge.json}"
> URL=$(node -e "console.log(JSON.parse(require('fs').readFileSync(process.argv[1],'utf8')).url)" "$DESC")
> # 仅「启用了令牌校验」时才需要这一行：
> TOKEN=$(node -e "console.log(JSON.parse(require('fs').readFileSync(process.argv[1],'utf8')).token)" "$DESC")
> ```
>
> 临时目录的位置随平台而变：macOS 有 `$TMPDIR`，Windows 的 Git Bash 导出 `$TEMP`，
> Linux 通常**两个都不设**。因此上面那条命令按
> `$TMPDIR` → `$TEMP` → `/tmp` 的顺序依次回退，三个平台都能取到文件。
> 直接写死路径也可以（按平台选一个）：`$TMPDIR/…`（macOS）、
> `$TEMP/…`（Windows Git Bash）、`/tmp/…`（Linux）。
> （默认配置下连令牌都不必取；上面的令牌命令是给「启用了令牌校验」用的。）

### 9.3 PowerShell

```powershell
$desc = if ($env:WEB_DEV_BRIDGE_DESCRIPTOR) {
  $env:WEB_DEV_BRIDGE_DESCRIPTOR
} else {
  Join-Path $env:TEMP "tauri-web-dev-bridge.json"
}

$info = Get-Content $desc -Raw | ConvertFrom-Json

# 默认配置：不需要请求头
Invoke-RestMethod -Uri "$($info.url)/health"
Invoke-RestMethod -Uri "$($info.url)/invoke" -Method Post `
  -ContentType "application/json" `
  -Body (@{ cmd = "db_get_app_config"; args = @{} } | ConvertTo-Json -Depth 10)

# 开启令牌校验后：必须带上这个头
$headers = @{ "X-Bridge-Token" = $info.token }
Invoke-RestMethod -Uri "$($info.url)/invoke" -Method Post -Headers $headers `
  -ContentType "application/json" `
  -Body (@{ cmd = "db_get_app_config"; args = @{} } | ConvertTo-Json -Depth 10)
```

---

## 10. 浏览器侧行为速查

| 行为 | 语义 |
| --- | --- |
| 令牌 | `options.token` 优先于描述文件里的 `token`；都没有则不带令牌头（默认**不**要求令牌；开启令牌校验时才会 `401`） |
| 探活 | 校验 `bridge === "tauri-plugin-web-dev-bridge"`；已知描述文件的 `app` 时还必须相等 |
| 显式 `port` | 探测失败**直接返回 null**，**不**回退到发现路由或默认端口 |
| 桥重启 | `fetch` 抛错 / `401` / `403` → 丢掉缓存的描述信息，重新发现一次后重试一次 |
| 超时 | **不会**触发重发现与重试（写命令可能被执行两遍）；识别方式：`error.name === 'BridgeTimeoutError'` |
| 事件轮询 | **懒启动**：首次 `plugin:event|listen` 之后才开始 |
| 页面隐藏 | `document.visibilityState === 'hidden'` 时暂停轮询，重新可见时**立即**拉一次 |
| `409` | 立即**停止**轮询并告警（客户端正处于流式模式） |
| `dropped > 0` | 告警**一次**；恢复到 `dropped === 0` 之后**允许再次告警** |
| `convertFileSrc` | **原样返回路径**（浏览器里没有 `asset://` 协议，无法真正转换） |

### 10.1 三种传输层错误类型

传输层抛出的异常分三类，**均未从包的主入口导出**
（避免破坏 `dist/` 的导出面），用 `error.name` 区分：

| `error.name` | 何时抛 | 额外信息 | 会触发「失效 + 重新发现 + 重试」吗 |
| --- | --- | --- | --- |
| `BridgeTimeoutError` | 请求被超时中止（`timeoutMs`，默认 35000） | `error.timeoutMs`（阈值）、`error.originalError` | **不会**（超时≠描述信息失效，重试会让写命令跑两遍） |
| `BridgeHttpError` | 桥返回了非 2xx | `error.status`（HTTP 状态码） | `401` / `403` 会；其它状态码不会 |
| `BridgeNetworkError` | `fetch` 本身抛错（桥不可达等） | `error.originalError` | **会** |

```ts
try {
  await invoke('save')
} catch (error) {
  switch ((error as { name?: string }).name) {
    case 'BridgeTimeoutError':
      // 命令可能仍在后端执行，**不要**盲目重试。
      break
    case 'BridgeHttpError':
      console.warn('HTTP 状态码：', (error as { status?: number }).status)
      break
    case 'BridgeNetworkError':
      // 桥不可达；传输层已自动重试过一次。
      break
  }
}
```

> `BridgeTimeoutError` **没有**从包的主入口导出（避免破坏 `dist/` 的导出面）。
> 用 `error.name === 'BridgeTimeoutError'` 识别它。
