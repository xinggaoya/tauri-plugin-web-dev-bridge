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
- **Authenticated** — `X-Bridge-Token` is required by default; the token is regenerated on every start.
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

### 1. Register the plugin and start it from your `setup` hook

```rust
tauri::Builder::default()
    .plugin(tauri_plugin_web_dev_bridge::Builder::new().build())
    .setup(|app| {
        // The bridge needs `App<Wry>` for `invoke_key`, which Tauri only exposes on the
        // desktop runtime — and at this point the window/webview already exists.
        match tauri_plugin_web_dev_bridge::start(app)? {
            None => log::info!("web-dev-bridge is disabled"),
            Some(handle) => log::info!("web-dev-bridge is up: {}", handle.url),
        }
        Ok(())
    })
    .run(tauri::generate_context!())
```

`start()` returns `Result<Option<BridgeHandle>, BridgeError>`:

- `Ok(None)` — the bridge is disabled (the default in release builds);
- `Ok(Some(handle))` — started; `handle` carries `port` / `url` / `token` / `descriptor_path`;
- `Err(error)` — plugin not registered / already started / bind failed / descriptor write failed.

> The v0.1.x form `start(app)?;` **still compiles**, but you can no longer reach the port and
> the token. Use the `match` form above when you need them.

### 2. Install the shim before mounting

```ts
import { installWebDevBridge } from 'tauri-plugin-web-dev-bridge'

installWebDevBridge() // no-op inside Tauri
```

### 3. Let the dev server discover the bridge port

The Rust side prefers port `6222` and falls back to a random port when it is taken. It records
`{ port, pid, url, token, app, startedAt }` in `<temp dir>/tauri-web-dev-bridge.json`; the Vite
plugin exposes that file as same-origin JSON so the frontend can find the bridge with zero configuration:

```ts
import { webDevBridgeVitePlugin } from 'tauri-plugin-web-dev-bridge/vite'

export default defineConfig({
  plugins: [vue(), webDevBridgeVitePlugin()],
})
```

### 4. Run it

```bash
pnpm tauri dev
```

Then open the Vite dev server URL (e.g. `http://localhost:6221`) in a **regular browser**.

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
| `require_token(bool)` | `true` | Require the auth token (**turning it off is risky**) |

### Frontend: `installWebDevBridge(options?)`

| Option | Default | Purpose |
| --- | --- | --- |
| `baseUrl` | – | Explicit bridge base URL |
| `port` | – | Explicit bridge port (a failed probe does **not** fall back) |
| `windowLabel` | `"main"` | Label reported by `Window.getCurrent()` |
| `webviewLabel` | same as `windowLabel` | Webview label carrying the IPC |
| `events` | `true` | Subscribe to the event stream |
| `eventPollIntervalMs` | `1000` | Event polling interval |
| `discoveryRoute` | `/__tauri_dev_bridge__/info` | Same-origin discovery route |
| `fallbackPort` | `6222` | Fallback probe port |
| `timeoutMs` | `15000` | How long to wait for the bridge |
| `probeTimeoutMs` | `5000` | `/health` probe timeout |
| `invokeTimeoutMs` | `35000` | Per-command timeout |
| `token` | descriptor's `token` | Explicit auth token |

## HTTP API

The token lives in the **descriptor file** (regenerated on every start, mode `0600` on Unix,
written atomically, removed when the app exits). So `curl` must **fetch the token first**:

```bash
# Descriptor path (env var wins)
DESC="${WEB_DEV_BRIDGE_DESCRIPTOR:-${TMPDIR:-${TEMP:-/tmp}}/tauri-web-dev-bridge.json}"

URL=$(jq -r .url "$DESC")
TOKEN=$(jq -r .token "$DESC")

curl "$URL/health"                       # health check (token-free)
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
$headers = @{ "X-Bridge-Token" = $info.token }
Invoke-RestMethod -Uri "$($info.url)/invoke" -Method Post -Headers $headers `
  -ContentType "application/json" -Body (@{ cmd = "db_get_app_config"; args = @{} } | ConvertTo-Json)
```

**Without `jq`** (common on Windows) use Node:

```bash
TOKEN=$(node -e "console.log(JSON.parse(require('fs').readFileSync(process.argv[1],'utf8')).token)" "$DESC")
```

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
(CORS limits *reading* a response, not *sending* one). Three checks guard it:

| Layer | Stops | On mismatch |
| --- | --- | --- |
| `Host` must be `127.0.0.1:{port}` / `localhost:{port}` / `[::1]:{port}` | **DNS rebinding** | `403 forbidden host` |
| `Origin` must be in the allow list (default `*`) | malicious pages | `403 forbidden origin` |
| `X-Bridge-Token` (required by default) | **other processes on the machine** | `401 unauthorized` |

The token is 32 CSPRNG bytes rendered as 64 lowercase hex chars, regenerated on every start and
compared in constant time. It lives in the descriptor file (mode `0600` on Unix, written
atomically, deleted on exit) and `BridgeHandle`'s `Debug` redacts it.

> `Builder::require_token(false)` skips the token check — then **any process able to reach
> `127.0.0.1:{port}`** can call every command of your app. Only do that in a fully trusted
> environment (e.g. an isolated CI container).

Also note: release builds are off by default, but `Builder::enabled(true)` **turns the bridge on**;
and the Channel forwarding event name is an app-level event, so code that can `app.emit` can forge
Channel messages — the browser already has full command access, so this does not widen the
attack surface.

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
