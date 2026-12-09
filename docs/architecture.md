# 架构与设计

本文说明 `tauri-plugin-web-dev-bridge` 的内部结构，以及若干**反直觉**设计背后的原因。
改代码前请先读这里，避免把刻意设计改回去。

线路协议的权威说明在 **[protocol.md](./protocol.md)**；兼容矩阵在
**[compatibility.md](./compatibility.md)**。

## 组件

```text
┌──────────────────────── 应用进程 ────────────────────────┐
│                                                          │
│  Tauri App                                               │
│    ├─ 业务命令处理器（generate_handler!）                │
│    ├─ 事件发射（app.emit）                               │
│    └─ Webview "main"                                     │
│         ▲                                                │
│         │ Webview::on_message(InvokeRequest)            │
│         │  ← 与真实 WebView 完全等价的 IPC 消息          │
│         │                                                │
│  ┌─────┴──────────────────────────────────────────┐      │
│  │  web-dev-bridge                               │      │
│  │   ├─ server.rs    HTTP 服务（路由 / 鉴权 / SSE）│      │
│  │   ├─ http.rs      纯 HTTP 解析与响应格式化     │      │
│  │   ├─ auth.rs      令牌 / Host / Origin 校验     │      │
│  │   ├─ descriptor.rs 描述文件（原子写 + 0600）   │      │
│  │   ├─ dispatch.rs  合成 InvokeRequest 并派发    │      │
│  │   ├─ events.rs    事件注册表（按客户端隔离）   │      │
│  │   ├─ channel.rs   Channel 桥接 + init script   │      │
│  │   ├─ error.rs     BridgeError                  │      │
│  │   └─ lib.rs       Builder / Plugin / start()   │      │
│  └────────────────────────────────────────────────┘      │
└──────────────────────────────────────────────────────────┘
         ▲
         │ HTTP（仅 127.0.0.1）
┌────────┴─────────┐
│  普通浏览器        │
│  __TAURI_INTERNALS__│  ← 被 shim 接管
└───────────────────┘
```

| 模块 | 职责 |
| --- | --- |
| `lib.rs` | `Builder` / `Plugin` / `start(app)`；对外 API；描述文件生命周期 |
| `server.rs` | 只监听 `127.0.0.1` 的极简 HTTP 服务；路由、限额、keep-alive、SSE |
| `http.rs` | **纯函数**：请求解析、响应头格式化、CORS、SSE 头（无 IO，可直接单测） |
| `auth.rs` | 令牌生成与常量时间比较、`Host` / `Origin` 校验 |
| `descriptor.rs` | 描述文件路径解析、**原子写**（Unix `0600`）、删除 |
| `dispatch.rs` | 把 `{cmd, args}` 还原成 `InvokeRequest`，投喂给应用命令处理器；请求头校验与透传 |
| `events.rs` | 事件注册表：Rust 侧监听 + 每客户端队列 + 游标 + 客户端生命周期 |
| `channel.rs` | Channel 桥接：扫描 `__CHANNEL__:` id、认领脚本、init script、消息入队 |
| `error.rs` | `BridgeError`（thiserror） |
| `src/`（TS） | 浏览器侧 shim、传输层、端口发现、序列化、超时、Vite 插件 |

## 关键决策

### 1. 为什么用 `Webview::on_message` 而不是自己实现命令分发

Tauri v2 把 `Webview::on_message` 与 `App::invoke_key` 都做成了公开 API，
并在文档里明确写了后者就是「构造 `InvokeRequest` 时必须引用的 key」。

走 `on_message` 意味着请求会经过应用**真实**的：

- 命令分发（`generate_handler!` 注册的处理器）；
- ACL 校验；
- 参数反序列化与错误转换。

因此**新增业务命令零改动**——插件不需要维护任何命令清单。
代价是必须依赖 `App<Wry>`（`invoke_key` 只在桌面运行时的 `App` 上公开），
所以启动动作必须放在应用自己的 `setup` 钩子里。

### 2. 为什么事件用「短轮询」而不是 SSE / WebSocket

浏览器自动化工具（Playwright / CDP 生态）用 *networkidle* 判定页面就绪。
SSE 与 WebSocket 都是**长连接**，会让 networkidle **永远无法达成**：

```
agent-browser open http://localhost:6221   →  挂起 > 300s
```

改成短轮询（默认 1s 一次，取完立即返回）之后，两次轮询之间存在空闲窗口：

```
agent-browser open http://localhost:6221   →  ~1.1s 完成
```

代价是事件延迟从「即时」变成「最多一个轮询间隔」。
对调试工具来说这个取舍是划算的——**能被自动化工具驱动**比省 1 秒更重要。

SSE 通道（`GET /events/stream`）仍然保留，但只作为命令行调试的辅助手段。
**同一个客户端要么轮询、要么 SSE**：poll 过一次的客户端再开 SSE 会拿到 `409`，
否则同一批事件会被两条通道重复消费。

### 3. 为什么事件按「客户端」隔离

Rust 侧的事件监听器是**每个事件名一个**。如果所有浏览器标签页共用一条广播通道，
一个事件会被推送 N 次（N = 监听者数量），每个标签页都会收到重复事件。

因此每个客户端（标签页 / 自动化上下文）拥有：

- 自己的一组 Rust 监听器；
- 自己的事件队列；
- 自己的游标（`clientId` 由前端生成，存在 `sessionStorage`）。

同时，客户端的生命周期是**受控**的：最多 64 个、空闲 300s 被清扫、
单客户端队列 1024（溢出丢最旧并通过 `dropped` 暴露）。
不控制的话，一个忘记关闭的标签页会一直占着 Rust 监听器。

### 4. 为什么用「队列 + 游标」而不是广播通道

队列 + 游标让「长连接推送」与「短轮询拉取」共用同一份状态：
SSE 通道只是把队列按固定间隔排空后写进连接，轮询接口则是立刻排空一次返回。
两者语义一致，不会出现「一条事件被两条通道重复投递」的歧义。

### 5. 为什么 `Any` 必须展开成多个监听目标

官方的 `emit_to(Window|Webview|WebviewWindow|AnyLabel, ...)` **不会**投递给
`EventTarget::App` 的监听器。因此 `Any` 只注册 `App` 是不够的——
所有定向 emit 都会漏掉。

桥把 `Any` 展开成 `App` + 每个**视图窗口**的 `Window` / `Webview` / `WebviewWindow`，
并按 **payload 身份**去重（同一次 emit 只入队一次）。
新窗口通过 tauri 的 `tauri://window-created` / `tauri://webview-created` 事件**补齐**。

目标解析只用**稳定** API（`get_webview_window` / `webview_windows`）：
`get_window` / `get_webview` 只在 `unstable` 特性下公开，
所以**独立窗口**与**子 webview**解析不到——返回明确错误，而不是静默失聪。

**容量模型**（`Any` 展开后的 Rust 监听器数量）：

```text
监听器数 = O(客户端数 × 事件名数 × (1 + 3 × 视图窗口数))
```

其中 `1` 是 `App` 目标，`3` 是每个视图窗口的 `Window` / `Webview` / `WebviewWindow`。
典型 dev 场景（几个标签页 × 十几个事件名 × 一两个窗口）量级在百级，可以接受；
监听器按 `(事件名, 目标)` **引用计数**，重复订阅不会成倍增长。
若真要跑大规模的自动化矩阵（几十个上下文 × 上百个事件名），
瓶颈会在监听器数量而不是队列容量。

### 6. 为什么端口发现要写描述文件

Rust 侧优先监听 `6222`，但端口被占用时会退化为系统随机端口——
前端无法靠约定端口找到它。

**默认端口可用时，这一步是多余的**：前端的发现顺序最后一项就是「兜底探测 `6222`」，
因此桥拿到默认端口时，**不注册 vite 插件也能零配置连上**。
描述文件（与 vite 插件）只在「默认端口被占用、Rust 侧用了随机端口」时才成为必需。

> **例外**：这一条以「未开启令牌校验」为前提。若用 `Builder::require_token(true)` 开启令牌校验，
> 前端必须拿到描述文件里的令牌（令牌只在同源发现路由里下发，`/health` 不返回令牌），
> 此时**必须**注册 vite 插件，或手动 `installWebDevBridge({ token })`。

解法是 Rust 侧把 `{ port, pid, url, token, app, startedAt }` 写到
`<temp>/tauri-web-dev-bridge.json`，Vite 插件以**同源 JSON** 暴露该文件。这样：

- 前端不需要约定端口；
- 同源请求没有跨域问题；
- 不依赖任何固定的探测端口。

描述文件里有**令牌**，因此：Unix 权限 `0600`、**原子写**（先写临时文件再 `rename`）、
应用退出时删除。环境变量 `WEB_DEV_BRIDGE_DESCRIPTOR` 的优先级**高于**显式配置的路径，
Rust 侧与 vite 插件用同一套优先级，两边一定读到同一份文件。

前端的发现顺序是：显式 `baseUrl`/`port` → 同源发现路由 → 兜底探测 `6222`。
显式指定了 `port` 而探测失败时**不回退**——那只会把请求打到别的服务上。

### 7. 为什么鉴权默认只做两层，令牌是可选的第三层

桥只监听 `127.0.0.1`，但**本机上的任意网页**都能访问它
（CORS 只能限制*读取*响应，不能限制*发送*请求）。校验分三层，各挡一类攻击：

| 层 | 挡什么 | 默认 |
| --- | --- | --- |
| `Host` 必须是本机 + 正确端口 | **DNS rebinding**（恶意域名解析到 `127.0.0.1`，浏览器发出的 `Host` 是那个域名） | **总是生效** |
| `Origin` 必须在允许列表内 | 跨源网页直接发请求 | **总是生效** |
| `X-Bridge-Token` | 本机上的**其它进程** | **默认关闭**（`Builder::require_token(true)` 开启） |

令牌每次启动重新生成、常量时间比较；`BridgeHandle` 手写 `Debug` 把令牌脱敏。
细节见 [SECURITY.md](../SECURITY.md)。

### 8. 为什么默认不开令牌（便利性优先，残余风险用 `allow_origin` 兜）

这是一个**明确的取舍**，不是疏漏。

**理由**：

1. **桥的定位是本地开发调试工具**——它活在**应用进程**里、只监听 `127.0.0.1`、
   release 构建默认关闭。它的使用者是**开发者本人**，不是「一个对外的服务」。
2. **令牌会持续制造摩擦**：每次应用重启令牌都会变，`curl` / 脚本必须先从描述文件取令牌
   才能调接口——调试时每敲一条命令都要多两步，还容易因为令牌过期而拿到莫名其妙的 `401`。
3. **令牌防不住真正的对手**：能读 `%TEMP%` 下 `0600` 描述文件的**同用户进程**照样能拿到令牌；
   而**浏览器里的网页**本来就能读到令牌（前端要带着它调桥）。
   换句话说，令牌挡的主要是「**不知道令牌**的客户端」，不是「本机上的一切」。
4. **`Host` 校验已经挡住了 DNS rebinding**——那是最容易被利用、也最难靠约定绕过的一类攻击。

**代价（明写在案）**：默认关闭令牌意味着**本机任意网页都可以调用应用命令**（真实副作用：
改配置、写数据库、调内部 gRPC），且默认 `allow_origin = "*"` 时跨源页面**还能读取**
`/events` 的响应。

**怎么兜**：

- **推荐的中间档**：`Builder::allow_origin("http://localhost:5173")`——
  把来源收紧到 dev server，恶意网页的 `Origin` 不匹配 → `403 forbidden origin`，
  而**前端零改动**（页面自己就是那个源）、**脚本照常可用**（不带 `Origin` 头的客户端一律放行）。
  这层防护**不引入任何摩擦**，因此能作为默认值之外的推荐做法。
- **最强的一档**：`Builder::require_token(true)`——
  换回「每次都要带令牌」的摩擦，换来多一层与来源无关的凭证校验。

因此启动时若 `require_token == false`，桥会打一条 `log::warn!`，
把残余风险与这两条收紧路径写清楚（**绝不**把令牌本身写进日志）。

### 9. 为什么 Channel 走核心事件插件的 `emit`

本插件**没有**自己的 ACL 权限清单，因此 `plugin:web-dev-bridge|channel_data` 这类
**自定义命令**在带 capability 的宿主应用里会被宿主 ACL 拒绝——命令根本到不了插件。

核心事件插件的 `emit` 属于 `core:event:default`，宿主**零改动**即可放行。
代价是宿主的 capability 里需要包含 `core:event:default`（否则应用自己的 `listen` 也不工作）。

桥在派发命令**之前**扫描参数里的 `__CHANNEL__:<u32>` 并在真实 webview 里执行认领脚本，
**必须早于命令执行**——否则命令返回后的 Channel 推送找不到归属的客户端。

init script 拦截的是 `__TAURI_INTERNALS__.callbacks.get`（回调表）而不是 `runCallback`：
后者由 tauri 用 `Object.defineProperty` 定义（`writable: false, configurable: false`），
**无法包装**；而 `runCallback` 内部就是查这张表，拦截它行为等价且对官方回调零影响。

回调 id 必须是**随机 u32**（与官方 `tauri/scripts/core.js` 一致）：
若按「每页从 1 递增」，多个标签页会分配到相同的 id，
而真实 webview 只有一张认领表——后认领的会覆盖先认领的，导致**跨客户端错投**。
Rust 侧再加一层兜底：`(clientId, callbackId)` 必须是该客户端已认领的 id，否则丢弃。

### 10. 为什么 CORS 预检要带 `Access-Control-Max-Age`

`POST /invoke` 带 `Content-Type: application/json`，属于非简单请求，会触发 CORS 预检。
若预检响应不含 `Access-Control-Max-Age`，浏览器会把预检结果当作**不可缓存**，
于是**每一次** IPC 调用都先发一次 `OPTIONS`（实测 55 次 invoke → 55 次预检）。

加上 `Access-Control-Max-Age: 86400` 后，预检只发生一次。

### 11. 为什么请求头读取是「总截止时间」

如果每次 `read` 都重置 10s 计时器，一个**慢速滴字节**的客户端就能无限期地占住一个连接槽
（64 个槽位都能被这种连接吃掉），桥就彻底不可用了。

因此头读取用**一个绝对截止时间**覆盖整块头（`time::timeout_at`），
滴字节的客户端在总预算耗尽后被断开。
体读取另给一个完整的 30s 预算（头读完才开始计时）。

### 12. 为什么错误体要手拼

协议契约逐字写的是 `{"ok":false,"error":"..."}`，而 `serde_json` 的 `Map`
默认是 `BTreeMap`（按键名排序），`json!` + `to_string` 会得到 `{"error":"...","ok":false}`。
HTTP 层的错误体因此**手拼字符串**，保证线路上的字节与契约逐字相同。

但命令级失败（`/invoke` 的 `ok:false`）走 serde，**键序仍然不保证**——
所以文档写明「只依赖字段名，不依赖键序」。

### 13. 为什么前端入口不能 re-export Vite 插件

`src/vite.ts` 依赖 `node:fs` / `node:os` / `node:path`。
浏览器端无法加载这些模块——Vite 会把它们外部化成
`/@id/__vite-browser-external:node:fs`，在模块**求值阶段**抛错。

一旦浏览器入口静态引用了它，整个 `main.ts` 模块图都会加载失败：
页面白屏，且控制台里**看不到任何业务日志**（错误发生在业务代码执行之前）。

`src/__tests__/browser-safety.test.ts` 会对这条约束做守护。

### 14. 为什么超时不能触发重试

`fetch` 抛错 / `401` / `403` 说明**描述信息可能已失效**（桥重启过），
此时丢掉缓存、重新发现一次再重试是安全的。

但**超时不一样**：超时只说明「客户端等不下去了」，命令很可能仍在 Rust 侧继续执行。
自动重试会让仍在执行的**写命令**跑第二遍（例如点了两次「保存」）。
因此超时**不**让描述信息失效、**不**触发重发现与重试——
`BridgeTimeoutError` 与 `BridgeNetworkError` 是两个不同的错误类型。

## 数据流：一次 `invoke` 的完整旅程

1. 浏览器调用 `@tauri-apps/api` 的 `invoke(cmd, args)`；
2. 它落到 `window.__TAURI_INTERNALS__.invoke(cmd, args)` ——已被 shim 接管；
3. shim 判断是否为事件插件命令：
   - `plugin:event|listen` → 在浏览器内登记回调 → 向桥请求**订阅 id**；
   - `plugin:event|unlisten` → 浏览器内摘除回调 → 通知桥；
   - 其他 → 直接转发；
4. 转发走 `POST /invoke`，body 为 `{ cmd, args | argsBase64, clientId, headers? }`；
5. 桥的 `dispatch.rs` 合成 `InvokeRequest`（带 `invoke_key` 与 webview 自身的 URL），
   交给 `Webview::on_message`；
6. Tauri 走真实的命令分发，返回 `InvokeResponse`；
7. 桥把它包成 `{ ok, data | error }`（二进制则是 `{ ok, data: <base64>, encoding: "base64" }`）返回；
8. shim 按官方语义 resolve / reject。

## 数据流：一条 Channel 消息的完整旅程

1. 浏览器调用一个带 `Channel` 参数的命令 → 参数里出现 `__CHANNEL__:<随机 u32>`；
2. 桥在派发命令**之前**扫描参数，收集所有 channel id；
3. 桥在**真实 webview** 里执行 `window.__TAURI_DEV_BRIDGE_CLAIM__(<id>, "<clientId>")`；
4. 命令执行完，Rust 侧的 `Channel` 推送数据 → tauri 在真实 webview 里
   `runCallback(<id>, { message, index })`（永远是对象，见 protocol.md §4.4）；
5. 真实 webview 的 init script 拦截到已认领的 id → 把消息经
   `plugin:event|emit` 发成应用级事件 `tauri-web-dev-bridge:channel-data`；
6. 桥在 Rust 侧接住，校验 `(clientId, callbackId)` 是该客户端已认领的 id，
   再写进该客户端的队列（事件名 `__tauri_channel__`）；
7. 浏览器轮询到这条事件 → 还原二进制（`raw` / `encoding`）→ `runCallback(callbackId, data)`。

## 失败模式

| 失败 | 表现 | 兜底 |
| --- | --- | --- |
| 应用未启动 | 桥不存在 | 前端给出明确提示，而不是一堆 `undefined` 报错 |
| 桥重启过 | 端口变了（默认配置下表现为连接失败；**开启令牌校验时**是 `401`） | 丢掉缓存的描述信息，重新发现一次后重试一次 |
| webview 尚未创建 | `webview \`main\` 不可用` | 稍后重试 |
| 事件名非法 | Tauri 的 `listen` 会 **panic** | 桥在注册前校验字符集，拦截畸形输入 |
| 命令超时 | 30s 后返回错误 | 不阻塞应用主线程；**前端不自动重试**（可能执行两遍） |
| 事件队列溢出 | 丢弃最旧的事件 | 队列上限 1024，并通过 `dropped` 暴露 |
| 慢速滴字节的客户端 | 占住连接槽 | 头读取**总**截止时间，到点断开 |
| 客户端忘了关闭 | 一直占着 Rust 监听器 | 空闲 300s 被清扫；客户端数上限 64 |
