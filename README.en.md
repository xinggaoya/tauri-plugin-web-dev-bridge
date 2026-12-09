<div align="center">

# tauri-plugin-web-dev-bridge

**Let a plain browser drive a running Tauri v2 app — with real data.**

[中文](./README.md) · [Protocol](./docs/protocol.md) · [Compatibility](./docs/compatibility.md) · [Troubleshooting](./docs/troubleshooting.md)

[![CI](https://github.com/xinggaoya/tauri-plugin-web-dev-bridge/actions/workflows/ci.yml/badge.svg)](https://github.com/xinggaoya/tauri-plugin-web-dev-bridge/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/tauri-plugin-web-dev-bridge.svg)](https://crates.io/crates/tauri-plugin-web-dev-bridge)
[![npm](https://img.shields.io/npm/v/tauri-plugin-web-dev-bridge.svg)](https://www.npmjs.com/package/tauri-plugin-web-dev-bridge)
[![License](https://img.shields.io/crates/l/tauri-plugin-web-dev-bridge.svg)](./LICENSE)

</div>

## The problem

A Tauri frontend can only reach the backend through `window.__TAURI_INTERNALS__.invoke()`.
On desktop that path ends at the WebView's `ipc://` custom protocol — **a plain browser cannot reach it**.

So when you open the frontend in a browser to debug a UI issue:

```
TypeError: Cannot read properties of undefined (reading 'transformCallback')
TypeError: Cannot read properties of undefined (reading 'invoke')
```

The page renders blank and every backend call fails.

## The fix

This plugin runs a **local debug bridge** inside the app process, so a plain browser can drive the
**running** application — and it gets **real data** (real database, real kernel queries, real events),
not a front-end mock.

```text
browser ──HTTP POST /invoke──▶ bridge (127.0.0.1:port)
                                  │  synthesizes InvokeRequest (with invoke_key)
                                  ▼
                              running Tauri app
                                  │  real command handlers / real gRPC / real SQLite
                                  ▼
browser ◀──JSON response──────── bridge

browser ◀──short poll /events─── bridge ◀──Rust Listener◀──app.emit(...)
```

Because the bridge dispatches into the app's **own** command handlers, every click in the browser is
equivalent to clicking in the desktop window: switching a node really switches the kernel, saving
config really persists it.

## Minimal example (three steps)

**1. Rust: register the plugin and start the bridge**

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

**2. Frontend: install the shim before mounting**

```ts
// src/main.ts
import { installWebDevBridge } from 'tauri-plugin-web-dev-bridge'

installWebDevBridge()
```

**3. Run it**

```bash
pnpm tauri dev
```

Then open your Vite dev server URL (Vite's default is `http://localhost:5173`) in a
**regular browser** — the page now works like it does in the desktop window, with real data.

> **Do you need the Vite plugin?** By default **no**.
> The Rust side listens on `6222` and the frontend probes that port as a fallback;
> only when `6222` is **taken** (the bridge then falls back to a random port) do you need
> `webDevBridgeVitePlugin()` in `vite.config.ts`
> (see [step 3](#3-let-the-dev-server-discover-the-bridge-port-optional)).
>
> **This holds only while token verification is off** — with `require_token(true)` the
> frontend needs the token from the descriptor file, and the token is only reachable
> through the Vite discovery route (or by passing `installWebDevBridge({ token })` explicitly).

## How it is possible

Tauri v2 exposes two APIs publicly:

| API | Purpose |
| --- | --- |
| [`tauri::webview::Webview::on_message`] | public method; lets you hand-craft an IPC request |
| [`tauri::App::invoke_key`] | public method; the key an `InvokeRequest` must carry |

The bridge builds an `InvokeRequest` that is **exactly equivalent** to the WebView's, so it goes
through the same command dispatch, ACL checks and error handling.

## Features

- **Real data** — not a mock. Real database, real kernel gRPC queries, real event stream.
- **Zero app changes** — only `window.__TAURI_INTERNALS__` is replaced; `@tauri-apps/api` works as-is.
- **No-op in Tauri** — `installWebDevBridge()` does nothing on desktop.
- **Automation friendly** — events use **short polling** instead of a long-lived connection, so
  *networkidle* detection works (`agent-browser open` went from hanging >300s to ~1.1s).
- **Per-tab isolation** — each browser context gets its own listeners and event queue.
- **Optional auth** — no token is required by default (a local debug tool puts convenience first);
  turn it on with `Builder::require_token(true)`; the token is regenerated on every start.
- **Channel & binary** — Rust → frontend `Channel` push works; binary responses travel as a base64 envelope.
- **curl-friendly** — the bridge's HTTP API is a first-class interface.
- **dev-only** — skipped in release builds; the HTTP server only listens on `127.0.0.1`.

## Install

### Rust

```toml
[dependencies]
tauri-plugin-web-dev-bridge = "0.2"
```

### Frontend

```bash
npm install tauri-plugin-web-dev-bridge
```

<details>
<summary>Install from Git (unreleased versions)</summary>

```bash
npm i "git+https://github.com/xinggaoya/tauri-plugin-web-dev-bridge.git#v0.2.0"
```

> ⚠️ **Use `git+https://`, not `github:owner/repo`**.
> pnpm normalizes `github:` into `git+ssh://git@github.com/...` and records that in the
> lockfile, so CI (and any anonymous environment) fails with
> `git@github.com: Permission denied (publickey)`.
> With `git+https://` pnpm switches to the codeload HTTPS tarball instead, and consumers
> need no git or SSH setup at all.

</details>

## Usage

> **The minimal path is step 1 + step 2 + step 4.**
> Step 3 is an **optional extra** — only needed when the default port is taken.

### 1. Register the plugin and start it from your `setup` hook

```rust
tauri::Builder::default()
    .plugin(tauri_plugin_web_dev_bridge::Builder::new().build())
    .setup(|app| {
        tauri_plugin_web_dev_bridge::start(app)?;
        Ok(())
    })
    .run(tauri::generate_context!())
```

`start()` returns `Result<Option<BridgeHandle>, BridgeError>`:

- `Ok(None)` — the bridge is disabled (the default in release builds);
- `Ok(Some(handle))` — started (`handle` carries `port` / `url` / `token` / `descriptor_path`);
- `Err(error)` — plugin not registered / already started / bind failed / descriptor write failed.

**Only when you need the port or the URL**, use the `if let` form:

```rust
.setup(|app| {
    if let Some(handle) = tauri_plugin_web_dev_bridge::start(app)? {
        log::info!("web-dev-bridge is up: {} (port {})", handle.url, handle.port);
    }
    Ok(())
})
```

> The port and URL are also printed in the startup log (together with a copy-pasteable
> `curl` example), so **most projects never need that line**.

### 2. Install the shim before mounting

```ts
import { installWebDevBridge } from 'tauri-plugin-web-dev-bridge'

installWebDevBridge() // no-op inside Tauri
```

### 3. Let the dev server discover the bridge port (optional)

The Rust side prefers port `6222` and the frontend probes it as a fallback —
so **by default this step is redundant and you do NOT need the Vite plugin**.

The Vite plugin is **only needed when the default port is taken**: the Rust side then falls back to a
random port, and the frontend can only learn the real port through the same-origin discovery route.

> **Exception**: the above assumes token verification is **off**. With `Builder::require_token(true)`
> the frontend must obtain the token from the descriptor file (tokens are only served by the
> same-origin discovery route — `/health` never returns one), so the Vite plugin **is** needed, or
> pass the token explicitly via `installWebDevBridge({ token })`.

The Rust side records `{ port, pid, url, token, app, startedAt }` in
`<temp dir>/tauri-web-dev-bridge.json`, and the Vite plugin exposes that file as same-origin JSON:

```ts
import { webDevBridgeVitePlugin } from 'tauri-plugin-web-dev-bridge/vite'

export default defineConfig({
  plugins: [vue(), webDevBridgeVitePlugin()],
})
```

> **What happens without the Vite plugin?**
> The frontend skips the discovery route and probes `6222` directly.
> That works whenever the bridge got the default port; when the bridge fell back to a random
> port the browser reports "bridge not found" and tells you to register
> `webDevBridgeVitePlugin()`.

### 4. Run it

```bash
pnpm tauri dev
```

Then open your Vite dev server URL (Vite's default is `http://localhost:5173`) in a
**regular browser**.

## API

### Rust: `Builder`

| Method | Default | Purpose |
| --- | --- | --- |
| `port(u16)` | `6222` | Listen port; `0` = assign one. Falls back to a random port when taken |
| `enabled(bool)` | `cfg!(debug_assertions)` | Off in release builds by default |
| `allow_origin(String)` | `"*"` | `Access-Control-Allow-Origin` |
| `descriptor_path(PathBuf)` | `<temp>/tauri-web-dev-bridge.json` | Descriptor path (`WEB_DEV_BRIDGE_DESCRIPTOR` wins) |
| `webview_label(String)` | `"main"` | Webview label that carries the IPC |
| `timeout(Duration)` | `30s` | Per-call IPC timeout |
| `require_token(bool)` | `false` | Require the auth token (**off by default**; when on, `curl` / scripts must send `X-Bridge-Token`) |

### Frontend: `installWebDevBridge(options?)`

**Every option has a sensible default — you can leave all of them unset.**
The "When needed" column says **when** you would actually touch one:

| Option | Default | Purpose | When needed |
| --- | --- | --- | --- |
| `baseUrl` | – | Explicit bridge base URL | Usually leave unset. Only when the bridge is not on the default port and you don't want auto-discovery |
| `port` | – | Explicit bridge port (a failed probe does **not** fall back) | Usually leave unset. Same; an explicit port never falls back |
| `windowLabel` | `"main"` | Label reported by `Window.getCurrent()` | Usually leave unset. Only when the IPC-carrying window is not named `main` |
| `webviewLabel` | same as `windowLabel` | Webview label carrying the IPC | Usually leave unset. Same |
| `events` | `true` | Subscribe to the event stream | Usually leave unset. Only to switch event subscription off entirely |
| `eventPollIntervalMs` | `1000` | Event polling interval | Usually leave unset. Only to poll faster with a high event volume |
| `discoveryRoute` | `/__tauri_dev_bridge__/info` | Same-origin discovery route | Usually leave unset. Only with a custom discovery middleware / route |
| `fallbackPort` | `6222` | Fallback probe port | Usually leave unset. Only when the bridge runs on a fixed port other than `6222` |
| `timeoutMs` | `15000` | How long to wait for the bridge | Usually leave unset. Only when the desktop app starts very slowly |
| `probeTimeoutMs` | `5000` | `/health` probe timeout | Usually leave unset. Only when probes time out (slow machine / container) |
| `invokeTimeoutMs` | `35000` | Per-command timeout | Usually leave unset. Only when backend commands are very slow |
| `token` | descriptor's `token` | Explicit auth token | Usually leave unset. Only with the token check on and no descriptor file reachable |

## HTTP API

The bridge's HTTP interface is a first-class citizen — you can drive it with `curl`.

**No token is required by default** (`Builder::require_token(true)` turns the check on),
so `curl` works out of the box:

```bash
# Descriptor path (env var wins)
DESC="${WEB_DEV_BRIDGE_DESCRIPTOR:-${TMPDIR:-${TEMP:-/tmp}}/tauri-web-dev-bridge.json"

URL=$(jq -r .url "$DESC")

curl "$URL/health"                       # health check (always token-free)
curl -X POST "$URL/invoke" \
  -H 'Content-Type: application/json' \
  -d '{"cmd":"db_get_app_config","args":{}}'
curl "$URL/events?client=my-client&since=0"
curl -N "$URL/events/stream?client=my-client"
```

> The startup log prints a **copy-pasteable** `curl` example (with the real port).

**With the token check enabled** (`Builder::require_token(true)`), every call must carry
`X-Bridge-Token`, otherwise the bridge answers `401 unauthorized`. The token lives in the
**descriptor file** (regenerated on every start, mode `0600` on Unix, written atomically,
removed when the app exits):

```bash
URL=$(jq -r .url "$DESC")
TOKEN=$(jq -r .token "$DESC")

curl -X POST "$URL/invoke" \
  -H 'Content-Type: application/json' \
  -H "X-Bridge-Token: $TOKEN" \
  -d '{"cmd":"db_get_app_config","args":{}}'
curl -H "X-Bridge-Token: $TOKEN" "$URL/events?client=my-client&since=0"
curl -N -H "X-Bridge-Token: $TOKEN" "$URL/events/stream?client=my-client"
```

**Windows / PowerShell**:

```powershell
$desc = if ($env:WEB_DEV_BRIDGE_DESCRIPTOR) { $env:WEB_DEV_BRIDGE_DESCRIPTOR } else { Join-Path $env:TEMP "tauri-web-dev-bridge.json" }
$info = Get-Content $desc -Raw | ConvertFrom-Json
# Default config (token check off): no headers needed
Invoke-RestMethod -Uri "$($info.url)/invoke" -Method Post `
  -ContentType "application/json" -Body (@{ cmd = "db_get_app_config"; args = @{} } | ConvertTo-Json)
# With the token check on: this header is mandatory
$headers = @{ "X-Bridge-Token" = $info.token }
Invoke-RestMethod -Uri "$($info.url)/invoke" -Method Post -Headers $headers `
  -ContentType "application/json" -Body (@{ cmd = "db_get_app_config"; args = @{} } | ConvertTo-Json)
```

**Without `jq`** (common on Windows) use Node:

```bash
TOKEN=$(node -e "console.log(JSON.parse(require('fs').readFileSync(process.argv[1],'utf8')).token)" "$DESC")
```

(The default config does not even need the token; the command above is for the
"token check enabled" variant.)

The `/invoke` response envelope:

```json
{ "ok": true, "data": { "...": "..." } }
{ "ok": true, "data": "AQID", "encoding": "base64" }
{ "ok": false, "error": "command failed" }
```

HTTP `200` only means "the bridge is fine" — **the business outcome is in `ok`**.
**JSON key order is not guaranteed**; parse by field name, not by position.

The full contract is in **[docs/protocol.md](./docs/protocol.md)**.

## Events

The browser's `listen()` is forwarded to `plugin:event|listen`; the bridge registers a **real**
Rust listener and the event lands in that client's queue.

The `target` is passed through and the bridge registers per target:

| `target.kind` | Meaning |
| --- | --- |
| `Any` (default) | everything: `App` + each view window's `Window` / `Webview` / `WebviewWindow` |
| `App` | app-level emits |
| `Window` / `Webview` / `WebviewWindow` | by label |
| `AnyLabel` | every target matching the label |

`listen` returns a **bridge-local subscription id**: subscribing twice to the same event name
yields two distinct ids, and unlistening one does not affect the other.

Client lifecycle: `clientId` must match `^[A-Za-z0-9_.-]{1,64}$`; at most **64** clients exist
(the least recently polled one is evicted); a client idle for **300s** is swept; each client has a
**1024**-slot queue — overflow drops the oldest and is reported through the `dropped` field of
`GET /events` (the frontend warns once).

> Standalone windows and child webviews need Tauri's `unstable` feature, which this plugin does
> **not** enable — those targets return an explicit error instead of silently never firing.

## Channel and binary payloads

- **Channel**: Rust → frontend `Channel` push works. The bridge claims `__CHANNEL__:<id>` before
  dispatching the command; the real webview's init script forwards the message through the **core
  event plugin's** `emit` (event name `tauri-web-dev-bridge:channel-data`) and the bridge queues it
  under `__tauri_channel__`.
  > The host app's capability must include `core:event:default` (otherwise the app's own `listen`
  > would not work either); the host needs **no** permission for this plugin.
  >
  > Callback ids are **random `u32`** (same as Tauri's `scripts/core.js`), so multiple tabs cannot
  > collide; the Rust side additionally requires `(clientId, callbackId)` to be a claimed id of that
  > client, otherwise the message is dropped.
- **Binary**: a `Raw` response becomes `{ ok: true, data: "<base64>", encoding: "base64" }`;
  `argsBase64` becomes a raw `InvokeBody`. Inside a Channel message, binary fields of `data`
  travel in `raw` (per-field base64) — **one level only**; deeper nesting still degrades to
  number arrays.

## Security model

The bridge only listens on `127.0.0.1`, but **any web page on the machine** can send it requests
(CORS limits *reading* a response, not *sending* one). **Two** checks guard it by default; the
token is an **optional third layer**:

| Layer | Stops | On mismatch | Default |
| --- | --- | --- | --- |
| `Host` must be `127.0.0.1:{port}` / `localhost:{port}` / `[::1]:{port}` | **DNS rebinding** | `403 forbidden host` | **always on** |
| `Origin` must be in the allow list (default `*`) | cross-origin pages | `403 forbidden origin` | **always on** |
| `X-Bridge-Token` | **other processes on the machine** | `401 unauthorized` | **off** (`Builder::require_token(true)` turns it on) |

### Residual risk with the token off

- **Any web page on the machine can call your app's commands** — with **real side effects**
  (writing config, touching the database, calling internal gRPC): CORS stops *reading*, not *sending*;
- with the default `allow_origin = "*"`, a cross-origin page can also **read** the `/events`
  response (the real event stream);
- the `Host` / `Origin` checks are unaffected — they **always** apply.

### Two ways to tighten it

**Tier A (recommended, zero front-end changes) — pin the origin to your dev server:**

```rust
tauri_plugin_web_dev_bridge::Builder::new()
    .allow_origin("http://localhost:5173")
    .build()
```

A malicious page's `Origin` does not match → `403 forbidden origin`; the **front end needs no
change** (the page *is* that origin) and **scripts keep working** (non-browser clients send no
`Origin` header and are always allowed).

**Tier B (strongest) — turn the token on:**

```rust
tauri_plugin_web_dev_bridge::Builder::new().require_token(true).build()
```

`curl` / scripts **must** then send `X-Bridge-Token`, otherwise the bridge answers
`401 unauthorized`. See [docs/protocol.md §9](./docs/protocol.md#9-用-curl-调试) for how to read
the token (the descriptor file's `token` field).

The token is 32 CSPRNG bytes rendered as 64 lowercase hex chars, regenerated on every start and
compared in constant time. It lives in the descriptor file (mode `0600` on Unix, written
atomically, deleted on exit) and `BridgeHandle`'s `Debug` redacts it.

Also note: release builds are off by default, but `Builder::enabled(true)` **turns the bridge on**;
the token does **not** stop other processes running as the **same user** (they can read the
`0600` descriptor file); and the Channel forwarding event name is an app-level event, so code
that can `app.emit` can forge Channel messages — the browser already has full command access,
so this does not widen the attack surface.

More details in **[SECURITY.md](./SECURITY.md)**.

## Compatibility

| Item | Version |
| --- | --- |
| Tauri (Rust) | `2.13.0` locally resolved from `tauri = "2.10"` |
| Rust MSRV | **1.92** (follows the resolved Tauri version) |
| `@tauri-apps/api` | v2 |
| Node.js | 20 / 22 |
| pnpm | 10 (`packageManager`) / 12 |

See **[docs/compatibility.md](./docs/compatibility.md)** for the verified matrix, the MSRV
rationale and the known unsupported items.

## Troubleshooting

See [docs/troubleshooting.md](./docs/troubleshooting.md).

## License

[MIT](./LICENSE)

[`tauri::webview::Webview::on_message`]: https://docs.rs/tauri/latest/tauri/webview/struct.Webview.html#method.on_message
[`tauri::App::invoke_key`]: https://docs.rs/tauri/latest/tauri/struct.App.html#method.invoke_key
