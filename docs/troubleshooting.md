# 故障排查

> 默认配置**不要求** `X-Bridge-Token`，所以本文里的 `curl` 示例直接可用。
> 只有**开启令牌校验**（`Builder::require_token(true)`）时才需要多带一个头
> （多余的头会被服务端忽略）。
> 取法见 [protocol.md §9](./protocol.md#9-用-curl-调试)。

```bash
DESC="${WEB_DEV_BRIDGE_DESCRIPTOR:-${TMPDIR:-${TEMP:-/tmp}}/tauri-web-dev-bridge.json}"
URL=$(jq -r .url "$DESC")
# 仅「开启令牌校验」时才需要这一行：
# TOKEN=$(jq -r .token "$DESC")
```

> **vite 插件是可选的**：Rust 侧默认监听 `6222`，前端会兜底探测这个端口，
> 因此**不注册 `webDevBridgeVitePlugin()` 也能零配置连上**；
> 只有 `6222` 被占用、Rust 侧退化为随机端口时才需要注册它（见[端口冲突](#端口冲突这时才需要-vite-插件)）。
>
> **这一条以未开启令牌校验为前提** —— 开启 `require_token(true)` 后，前端需要描述文件里的令牌，
> 而令牌只能通过 vite 发现路由拿到（或手动 `installWebDevBridge({ token })` 显式传入）。

---

## 浏览器控制台报「未找到调试桥」

**现象**

```
[web-dev-bridge] 未找到调试桥。请按顺序排查：
1) 桌面应用未启动 → 运行 `pnpm tauri dev`；
2) 应用已启动但桥可能用了随机端口（兜底探测端口 6222 被占用）→ 在 vite.config.ts 注册 `webDevBridgeVitePlugin()`，或给 installWebDevBridge 显式传 `port`。
```

**原因**

桥活在**应用进程**里，因此有两个常见卡点：

1. **桌面应用没启动**——桥自然不存在；
2. **应用已启动，但 `6222` 被占用**——Rust 侧退化为随机端口，
   而前端只能靠兜底探测 `6222`（探不到）。
   *不注册 vite 插件时，桥拿到默认端口就一切正常*；
   只有桥用了随机端口时才需要 vite 插件。

**处理**

1. 先跑 `pnpm tauri dev`，等桌面窗口出现；
2. 刷新浏览器页面；
3. 若应用已启动仍报错，检查 `6222` 是否被占用
   （`lsof -i :6222` / `netstat -ano | findstr :6222`）；
   被占用时，在 `vite.config.ts` 里注册 `webDevBridgeVitePlugin()`，
   或给前端显式传 `port`（桥的实际端口打在启动日志里）。

> **显式传了 `port` 时**，错误文案会变成
> 「配置的端口 NNNN 上没有桥」——显式端口探测失败**不会回退**到别的端口。

用下面的命令确认桥是否活着（`/health` **免令牌**）：

```bash
curl "$URL/health"
# {"ok":true,"bridge":"tauri-plugin-web-dev-bridge","version":"0.2.0","pid":12345,"app":"com.example.app","webview":"main","startedAt":1733700000000}
```

注意 `bridge` 字段：前端探活**必须**校验它是 `tauri-plugin-web-dev-bridge`，
否则本机上任何占用该端口的服务都会被误认成桥。

---

## HTTP 401（unauthorized）

**这个状态码只在 `require_token(true)`（开启令牌校验）时出现**——
默认配置下桥**不要求**令牌，永远不会返回 `401`。

**现象**

```json
{ "ok": false, "error": "unauthorized" }
```

**原因**

- 请求**没有**带 `X-Bridge-Token`；
- 或者带的是**过期**的令牌（桥重启过，令牌每次启动都重新生成）；
- 或者 `installWebDevBridge({ token })` 显式传了一个错的令牌。

**处理**

1. 确认前端读到了描述文件里的 `token`（vite 中间件的发现路由会把描述文件**原样**转发，
   含 `token` 字段）；
2. 桥重启后前端会自动失效缓存并重新发现一次——如果仍然 401，
   说明**描述文件本身是旧的**（多半是应用已经退出，文件没被清理）；
3. 手工验证：

```bash
curl -i -H "X-Bridge-Token: $TOKEN" "$URL/health"
```

### 想要更严格怎么办？

- **推荐的中间档（零前端改动）**：把来源收紧到 dev server——
  恶意网页的 `Origin` 不匹配会被 `403 forbidden origin` 挡掉，
  而前端与脚本（不带 `Origin` 头）**都照常可用**：

  ```rust
  tauri_plugin_web_dev_bridge::Builder::new()
      .allow_origin("http://localhost:5173")
      .build()
  ```

- **最强的一档**：把令牌打开——此后 `curl` / 脚本**必须**带 `X-Bridge-Token`
  （取值见 [protocol.md §9](./protocol.md#9-用-curl-调试)）：

  ```rust
  tauri_plugin_web_dev_bridge::Builder::new().require_token(true).build()
  ```

---

## HTTP 403（forbidden host / forbidden origin）

```json
{ "ok": false, "error": "forbidden host" }
{ "ok": false, "error": "forbidden origin" }
```

- **forbidden host**：`Host` 头不是 `127.0.0.1:{port}` / `localhost:{port}` / `[::1]:{port}`。
  常见原因：通过代理访问、或用了非 loopback 的地址。
  这是挡 **DNS rebinding** 的第一道闸，别绕过它。
- **forbidden origin**：`Origin` 头与 `Builder::allow_origin(...)` 不匹配。

---

## 「webview `main` 不可用」

**原因**

桥在应用 `setup` 钩子里启动，正常情况下 webview 已经创建。
若报这个错，通常是：

- 应用用了自定义窗口标签（需要 `Builder::webview_label("你的标签")`，
  前端也要对应地传 `webviewLabel`）；
- 或者请求发生得过早（在应用完成初始化前）。

---

## 事件收不到

按顺序排查：

1. **应用真的在 `emit` 吗？** 内核未运行时不会有流量 / 连接类事件——
   桥是真实转发，不会凭空造数据。先在桌面窗口里确认对应功能有输出。
2. **事件名对得上吗？** 桥按**事件名**注册监听，名字必须与后端 `emit` 的完全一致。
3. **客户端隔离生效吗？** 事件按标签页隔离，浏览器收不到说明该标签页没有订阅这个事件。
4. **目标（`target`）对得上吗？** 应用用 `emit_to(window, ...)` 发的事件，
   订阅必须用 `{"kind":"Window","label":"..."}`（或 `Any`）。
   独立窗口 / 子 webview 需要 tauri 的 `unstable`，本插件**没有开启**，
   这类目标会返回明确的错误。

```bash
# 手动订阅一个事件，再拉一次
curl -X POST "$URL/invoke" \
  -H 'Content-Type: application/json' \
  -d '{"cmd":"plugin:event|listen","args":{"event":"kernel-status-changed"},"clientId":"debug"}'

curl "$URL/events?client=debug&since=0"
```

> 开启令牌校验时，上面每一条都要多带一个 `-H "X-Bridge-Token: $TOKEN"`。

---

## 事件轮询停止并告警 `HTTP 409`

**现象**

```
[web-dev-bridge] 事件轮询已停止：HTTP 409（该客户端正处于流式模式）
```

**原因**

同一个客户端**要么**走短轮询，**要么**走 SSE。轮询过一次之后，
该客户端的取数模式被**永久**置为 `Poll`，再开 SSE 就会拿到 `409`。

**处理**

同一个 `clientId` 不要同时用两种通道。SSE 通道主要用于命令行调试：

```bash
curl -N "$URL/events/stream?client=my-client"
```

---

## 队列溢出与 `dropped`

**现象**

```
[web-dev-bridge] 事件轮询丢弃了 N 条事件（桥侧队列溢出）。
```

**原因**

单个客户端的事件队列上限是 **1024**；事件产生得比轮询快时，最旧的会被丢弃。
`GET /events` 的响应里的 `dropped` 就是「自上次成功 poll 以来丢了多少条」。

**处理**

- 拉快一点：调小 `eventPollIntervalMs`；
- 或者减少事件量；
- 前端在 `dropped > 0` 时会**告警一次**（恢复到 `dropped === 0` 之后允许再次告警）。

---

## Channel 消息收不到

**现象**

浏览器里的 `Channel.onmessage` 从不触发。

**逐条排查**

1. **宿主应用的 capability 里有没有 `core:event:default`？**
   Channel 的转发走核心事件插件的 `emit`（`core:event:allow-emit`）。
   没有它，宿主**自己的** `listen` 也不会工作。
2. **参数里有没有 `__CHANNEL__:<id>`？**
   桥在派发命令**之前**扫描参数（含嵌套）收集 channel id；
   命令参数里的 channel 必须以 `__CHANNEL__:` 开头且后跟十进制数字。
3. **Rust 侧有没有真的往 channel 里推数据？**
   桥是**原样转发**的——Rust 侧不推，浏览器就收不到。
4. **控制台有没有 `[web-dev-bridge] Channel 消息投递失败`？**
   有的话是 `plugin:event|emit` 被拒绝了，回到第 1 条。

二进制 Channel 消息的形状见 [protocol.md §4](./protocol.md#4-channel-桥接)：
`data` 的**自有属性**里的二进制走 `raw`（逐字段 base64），**只覆盖一层**——
再嵌套的 `ArrayBuffer` 仍会退化成数字数组。

---

## 跨域错误

桥默认 `Access-Control-Allow-Origin: *`，且**只监听 `127.0.0.1`**。

- 若页面来自 `http://localhost:6221`，正常情况不会跨域；
- 若你的环境里还有其他本地用户可访问本机，请收紧来源：

```rust
tauri_plugin_web_dev_bridge::Builder::new()
    .allow_origin("http://localhost:6221")
    .build()
```

---

## 端口冲突（这时才需要 vite 插件）

Rust 侧优先监听 `6222`；被占用时**自动退化为系统随机端口**，
并把实际端口写进 `<temp>/tauri-web-dev-bridge.json`。

**端口冲突不会让桥“坏掉”**，只会让端口不再固定：

- 桥拿到默认端口（`6222`）时，前端兜底探测就能连上，**不需要 vite 插件**；
- 桥用了随机端口时，前端必须靠同源发现路由拿到真实端口，
  这才需要在 `vite.config.ts` 里注册 `webDevBridgeVitePlugin()`。

确认发现路由是否生效：

```bash
curl http://localhost:6221/__tauri_dev_bridge__/info
# {"port":6222,"pid":12345,"url":"http://127.0.0.1:6222","token":"...","app":"com.example.app","startedAt":1733700000000}
```

返回 `null` 说明桌面应用还没写描述文件（应用未启动，或进程已经退出）。
`X-Tauri-Dev-Bridge-Hint` 响应头里也有一句提示。

> 另一个更简单的办法：启动日志里会打出**桥的实际端口**
> （以及一行可直接复制的 `curl` 示例）。

---

## 自动化工具的 `open` 命令挂起

如果你用的是 SSE / WebSocket 版的旧实现，*networkidle* 判定可能永远无法达成。
当前版本的事件通道是**短轮询**，正常情况下 `open` 会在 1~2 秒内返回。

若仍然挂起，检查浏览器控制台是否有未捕获的异常——**未捕获异常会让页面一直处于加载态**。

---

## 想看桥上的原始流量

桥本身是普通 HTTP 服务，可以直接抓包：

```bash
# 看看请求头与响应头（含 CORS 与鉴权协商）
curl -v "$URL/health"

# 持续打印事件流（SSE 辅助通道；注意 -N 是给 SSE 用的，/health 不是流）
curl -N "$URL/events/stream?client=my-client"
```

> ⚠️ `curl -N` **只对 SSE 有意义**（关闭缓冲、逐帧输出）。
> 对 `/health` 这种一次性响应加 `-N` 没有任何效果——它不是流。

应用侧日志里也有桥的输出。桥用的是 **`log`** 这个 facade
（不是 `tracing`），因此需要宿主应用自己装一个 subscriber，
例如 `tauri-plugin-log`：

```rust
tauri::Builder::default()
    .plugin(tauri_plugin_log::Builder::default().build())
    // ...
```

日志形如：

```
[web-dev-bridge] 已启动 → http://127.0.0.1:6222（POST /invoke、GET /events、GET /health）
[web-dev-bridge] 描述文件: /tmp/tauri-web-dev-bridge.json
[web-dev-bridge] 调试示例：curl -X POST http://127.0.0.1:6222/invoke -H 'Content-Type: application/json' -d '{"cmd":"your_command","args":{}}'
```

最后一行是**可直接复制粘贴**的（端口是实际端口）；
开启令牌校验时它会改成**平台中立**的说明——指出令牌在描述文件的哪个字段、
请求头叫什么（令牌从描述文件里取，**令牌本身不会被打进日志**）：

```
[web-dev-bridge] 调试示例：启用令牌校验：令牌在 /tmp/tauri-web-dev-bridge.json 的 token 字段，请求头为 X-Bridge-Token: <令牌>；请求：POST http://127.0.0.1:6222/invoke，Content-Type: application/json，body {"cmd":"your_command","args":{}}
```

> 令牌情形**故意不给一行 curl**：单引号在 Windows CMD 下是字面量（JSON 会变非法），
> `$(jq …)` 是 bash 专有语法，而 PowerShell 5.1 里的 `curl` 还是
> `Invoke-WebRequest` 的别名——没有任何一行能同时在三个 shell 里跑。

---

## 超时了，该不该重试？

**不该盲目重试。**

`BridgeTimeoutError`（用 `error.name === 'BridgeTimeoutError'` 识别）
只说明「客户端等不下去了」——命令**很可能仍在 Rust 侧继续执行**。
自动重试会让仍在执行的**写命令跑第二遍**（例如点了两次「保存」）。

超时**不会**触发重新发现与重试；只有 `fetch` 抛错 / `401` / `403` 才会
（那说明描述信息可能失效了，桥重启过）。

写命令请用**幂等**的方式重试，或者让后端自己带去重键。

---

## 安装时 `git@github.com: Permission denied (publickey)`

依赖写成了 `github:owner/repo#ref`，pnpm 会把它归一化成 SSH 地址并写进 lock 文件，
于是 CI（以及任何没有 SSH key 的环境）拉取失败。

改成 `git+https://` 写法即可 —— pnpm 会转而使用 codeload 的 HTTPS tarball：

```bash
npm i "git+https://github.com/xinggaoya/tauri-plugin-web-dev-bridge.git#v0.2.0"
```

改完后需要重新生成 lock 文件（`rm -rf node_modules && pnpm install`），
确认 lock 里记的是 `https://codeload.github.com/...` 而不是 `git+ssh://...`。

---

## 还是不行？

请开 issue，并附上：

- `curl "$URL/health"` 的输出；
- 浏览器控制台的完整输出（`agent-browser console` 或 DevTools）；
- 你的 `Cargo.toml` 依赖片段与 `setup` 钩子代码；
- 操作系统、Tauri 版本与 Node / pnpm 版本；
- 描述文件的路径（**不要**贴令牌本身）。
