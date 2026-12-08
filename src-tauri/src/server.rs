//! 只监听 `127.0.0.1` 的极简 HTTP 服务。
//!
//! 路由：
//! - `GET  /health` → 桥的基本信息（**免令牌**，且绝不泄露令牌）
//! - `POST /invoke` → `{ cmd, args \| argsBase64, clientId, headers }` → 真实命令执行结果
//! - `GET  /events?client=<id>&since=<cursor>` → 短轮询取事件
//! - `GET  /events/stream?client=<id>` → SSE 事件流（辅助通道）
//!
//! 协议细节（解析、响应头）都在 [`crate::http`] 里，这里只做 IO 与路由。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use base64::prelude::{Engine as _, BASE64_STANDARD};
use serde::Deserialize;
use serde_json::{json, Value};
use tauri::Runtime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::time::{self, Instant};

use crate::auth;
use crate::dispatch::{self, BridgeContext};
use crate::events::{EventRegistry, STREAMING_ERROR};
use crate::http::{self, CorsConfig, HttpError, HttpRequest};
use crate::BridgeConfig;

/// JSON 响应的内容类型。
const JSON_CONTENT_TYPE: &str = "application/json; charset=utf-8";

/// `/health` 里的桥标识。浏览器侧探活时必须校验它。
pub(crate) const BRIDGE_HEALTH_MARKER: &str = "tauri-plugin-web-dev-bridge";

/// 请求头读取的**总**截止时间。
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// 请求体读取超时。
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// keep-alive 连接的空闲超时。
const KEEPALIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// 同时存在的连接数上限。
const MAX_CONNECTIONS: usize = 64;

/// 同时执行的命令数上限。
const MAX_CONCURRENT_INVOKES: usize = 32;

/// 同时存在的 SSE 连接数上限。
const MAX_SSE_CLIENTS: usize = 16;

/// SSE 心跳间隔，避免中间代理把空闲连接掐掉。
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// SSE 辅助通道的轮询间隔。
const SSE_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// 已知的路由（用于区分 404 与 405）。
const KNOWN_PATHS: [&str; 4] = ["/health", "/invoke", "/events", "/events/stream"];

/// 服务端的限额（默认值 = 协议契约里的精确值）。
///
/// 做成可注入的结构而不是写死的常量：限额相关的分支（503）很难靠
/// “造足够多的并发连接” 来测试，注入后才能在测试里把额度调成 1。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ServerLimits {
    /// 同时存在的连接数上限。
    pub connections: usize,
    /// 同时执行的命令数上限。
    pub invokes: usize,
    /// 同时存在的 SSE 连接数上限。
    pub sse_clients: usize,
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            connections: MAX_CONNECTIONS,
            invokes: MAX_CONCURRENT_INVOKES,
            sse_clients: MAX_SSE_CLIENTS,
        }
    }
}

/// 服务端的超时（默认值 = 协议契约里的精确值）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ServerTimeouts {
    /// 请求头读取的**总**截止时间（对整块头生效，不是每次 read 重置）。
    pub header_read: Duration,
    /// 请求体读取超时。
    pub body_read: Duration,
    /// keep-alive 连接的空闲超时。
    pub keepalive_idle: Duration,
}

impl Default for ServerTimeouts {
    fn default() -> Self {
        Self {
            header_read: HEADER_READ_TIMEOUT,
            body_read: BODY_READ_TIMEOUT,
            keepalive_idle: KEEPALIVE_IDLE_TIMEOUT,
        }
    }
}

/// 服务端的限额与超时（可注入，便于测试）。
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ServerOptions {
    /// 限额。
    pub limits: ServerLimits,
    /// 超时。
    pub timeouts: ServerTimeouts,
}

/// 服务端共享状态。
pub(crate) struct ServerState<R: Runtime> {
    /// **实际**监听的端口（`Host` 校验要用它，而不是配置里的端口——
    /// 端口被占用时桥会退化成随机端口）。
    pub(crate) port: u16,
    /// 运行配置（鉴权相关的唯一来源：`require_token` / `allow_origin` 都在这里）。
    pub(crate) config: BridgeConfig,
    /// 运行时上下文（只含 IPC 必需字段）。
    pub(crate) context: BridgeContext<R>,
    /// 本次启动的鉴权令牌。
    ///
    /// 令牌是**运行时**产物（每次启动重新生成），不属于用户配置，
    /// 因此单独存在服务端状态里，而不是塞进 `BridgeConfig`。
    pub(crate) token: String,
    /// 跨域配置（由 `config.allow_origin` 派生）。
    pub(crate) cors: CorsConfig,
    /// 限额。
    pub(crate) limits: ServerLimits,
    /// 超时。
    pub(crate) timeouts: ServerTimeouts,
    /// 连接数信号量。
    pub(crate) connections: Arc<Semaphore>,
    /// 并发调用信号量。
    pub(crate) invokes: Arc<Semaphore>,
    /// SSE 连接数信号量。
    pub(crate) sse_clients: Arc<Semaphore>,
}

/// 在**已绑定**的监听套接字上启动服务（accept 循环）。
///
/// 套接字由 [`crate::start`] 同步绑定：绑定失败必须在 `start()` 里报错，
/// 不能拖到异步任务里才失败。
pub(crate) async fn run<R: Runtime>(
    listener: TcpListener,
    config: BridgeConfig,
    context: BridgeContext<R>,
    token: String,
    options: ServerOptions,
) {
    let port = listener
        .local_addr()
        .map(|address| address.port())
        .unwrap_or(config.port);
    let state = Arc::new(ServerState {
        port,
        cors: CorsConfig::new(config.allow_origin.clone()),
        config,
        context,
        token,
        limits: options.limits,
        timeouts: options.timeouts,
        connections: Arc::new(Semaphore::new(options.limits.connections)),
        invokes: Arc::new(Semaphore::new(options.limits.invokes)),
        sse_clients: Arc::new(Semaphore::new(options.limits.sse_clients)),
    });

    loop {
        match listener.accept().await {
            Ok((stream, _peer)) => {
                let state = Arc::clone(&state);
                tauri::async_runtime::spawn(async move {
                    if let Err(error) = handle_connection(stream, state).await {
                        log::debug!("[web-dev-bridge] 连接处理结束: {error}");
                    }
                });
            }
            Err(error) => {
                log::warn!("[web-dev-bridge] 接受连接失败: {error}");
                time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// 处理单个连接（支持 keep-alive：一条连接上可以连续处理多个请求）。
pub(crate) async fn handle_connection<R: Runtime>(
    mut stream: TcpStream,
    state: Arc<ServerState<R>>,
) -> Result<(), String> {
    // 连接数超限：直接回 503 并关闭（不能排队——本机上的连接也可能是攻击流量）。
    let permit = match Arc::clone(&state.connections).try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            log::debug!(
                "[web-dev-bridge] 连接数超限（上限 {}）",
                state.limits.connections
            );
            write_error(&mut stream, 503, "too many requests", &state.cors).await?;
            return Ok(());
        }
    };
    let _permit = permit;

    let mut buffer: Vec<u8> = Vec::with_capacity(4096);
    let mut first_request = true;
    loop {
        // 头读取的**总**截止时间（不是每次 read 重置）。
        //
        // 为什么必须是总截止时间：如果每次 read 都重置 10s 计时器，
        // 一个慢速滴字节的客户端就能无限期地占住一个连接槽（64 个槽位
        // 都能被这种连接吃掉），桥就彻底不可用了。
        let header_deadline = if first_request {
            // 第一个请求：等待「客户端开始发送」的时间也算进同一份预算里。
            Instant::now() + state.timeouts.header_read
        } else {
            // 后续请求（keep-alive）：先按空闲超时等下一个请求到来，
            // 再给整块头一个独立的 10s 总截止时间。
            if buffer.is_empty() {
                match time::timeout(state.timeouts.keepalive_idle, stream.readable()).await {
                    Err(_) => return Ok(()),
                    Ok(Err(error)) => {
                        log::debug!("[web-dev-bridge] 等待下一个请求失败: {error}");
                        return Ok(());
                    }
                    Ok(Ok(())) => {}
                }
            }
            Instant::now() + state.timeouts.header_read
        };
        first_request = false;

        let (request, consumed) = match read_request(
            &mut stream,
            &mut buffer,
            header_deadline,
            state.timeouts.body_read,
        )
        .await
        {
            Ok(Some(parsed)) => parsed,
            Ok(None) => return Ok(()),
            Err(RequestError::Closed) | Err(RequestError::Timeout) => return Ok(()),
            Err(RequestError::Protocol(error)) => {
                let status = match error {
                    HttpError::HeaderTooLarge | HttpError::BodyTooLarge => 413,
                    _ => 400,
                };
                let message = match error {
                    HttpError::HeaderTooLarge => "request header too large",
                    HttpError::BodyTooLarge => "request body too large",
                    _ => "malformed request",
                };
                let _ = write_error(&mut stream, status, message, &state.cors).await;
                return Ok(());
            }
        };
        buffer.drain(..consumed);

        if !route_request(&mut stream, &state, &request).await? {
            return Ok(());
        }
    }
}

/// 读取错误。
enum RequestError {
    /// 协议错误（回复 400/413 后关闭连接）。
    Protocol(HttpError),
    /// 对端关闭或读失败。
    Closed,
    /// 读超时。
    Timeout,
}

/// 读取并解析一个 HTTP 请求（含请求体）。
///
/// `header_deadline` 是**整块头**的总截止时间（对所有 read 共享一个期限，
/// 不是每次 read 重置）；头一旦读完，请求体另给一个完整的 `body_timeout`。
async fn read_request(
    stream: &mut TcpStream,
    buffer: &mut Vec<u8>,
    header_deadline: Instant,
    body_timeout: Duration,
) -> Result<Option<(HttpRequest, usize)>, RequestError> {
    let mut chunk = [0u8; 4096];
    let mut body_deadline: Option<Instant> = None;
    loop {
        match http::split_request(buffer) {
            Ok(parsed) => return Ok(Some(parsed)),
            Err(HttpError::Incomplete) => {}
            Err(error) => return Err(RequestError::Protocol(error)),
        }

        // 头没读完 → 用头读取的**总**截止时间；
        // 头已读完但体没读完 → 从此刻起给请求体一个完整的超时。
        let deadline = if http::find_header_end(buffer).is_some() {
            *body_deadline.get_or_insert_with(|| Instant::now() + body_timeout)
        } else {
            header_deadline
        };
        match time::timeout_at(deadline, stream.read(&mut chunk)).await {
            Err(_) => return Err(RequestError::Timeout),
            Ok(Err(error)) => {
                log::debug!("[web-dev-bridge] 读取请求失败: {error}");
                return Err(RequestError::Closed);
            }
            Ok(Ok(0)) => return Ok(None),
            Ok(Ok(count)) => buffer.extend_from_slice(&chunk[..count]),
        }
    }
}

/// 路由并写响应。返回 `false` 表示连接应当关闭。
async fn route_request<R: Runtime>(
    stream: &mut TcpStream,
    state: &Arc<ServerState<R>>,
    request: &HttpRequest,
) -> Result<bool, String> {
    // 1. Host 校验（**所有**端点，含 `/health`）——挡 DNS rebinding。
    //    重名的 `Host` 一律拒绝：不同实现可能取第一个也可能取最后一个。
    let hosts: Vec<&str> = http::header_values(request, "host");
    if hosts.len() != 1 || !auth::host_allowed(hosts.first().copied(), state.port) {
        write_error(stream, 403, "forbidden host", &state.cors).await?;
        return Ok(false);
    }

    // 2. Origin 校验——挡恶意网页。
    let origin = http::header(request, "origin");
    if !auth::origin_allowed(origin, &state.config.allow_origin) {
        write_error(stream, 403, "forbidden origin", &state.cors).await?;
        return Ok(false);
    }

    // 3. 预检不需要令牌。
    if request.method == "OPTIONS" {
        write_preflight(stream, &state.cors).await?;
        return Ok(false);
    }

    // 4. 令牌校验（`/health` 免令牌，便于探活）。
    //    `require_token` 只有 `config` 这一个来源（不再从 context 里读第二份）。
    if state.config.require_token && request.path != "/health" {
        let provided = http::header(request, "x-bridge-token");
        if !auth::token_matches(&state.token, provided) {
            write_error(stream, 401, "unauthorized", &state.cors).await?;
            return Ok(false);
        }
    }

    // 客户端明确要求关闭连接时（`Connection: close`），响应后不再读下一个请求。
    let keep_alive = client_wants_keep_alive(request);

    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/health") => {
            let body = json!({
                "ok": true,
                "bridge": BRIDGE_HEALTH_MARKER,
                "version": env!("CARGO_PKG_VERSION"),
                "pid": std::process::id(),
                "app": state.context.app_id,
                "webview": state.context.webview_label,
                "startedAt": state.context.started_at,
            });
            write_json(stream, 200, &body, &state.cors, keep_alive).await?;
            Ok(keep_alive)
        }
        ("GET", "/events") => {
            let client_id =
                query_param(&request.query, "client").unwrap_or_else(|| "default".to_string());
            // 客户端 id 会作为客户端表的键，必须先校验。
            if let Err(reason) = EventRegistry::<R>::validate_client_id(&client_id) {
                write_error(stream, 400, &reason, &state.cors).await?;
                return Ok(false);
            }
            let since = match query_param(&request.query, "since") {
                Some(raw) => match raw.parse::<u64>() {
                    Ok(value) => value,
                    Err(_) => {
                        // 非法游标：静默当 0 处理会把全部积压事件重放一遍，
                        // 与「从游标继续」的语义不符——直接 400。
                        write_error(stream, 400, "invalid since cursor", &state.cors).await?;
                        return Ok(false);
                    }
                },
                None => 0,
            };
            match state.context.events.poll(&client_id, since) {
                Ok(outcome) => {
                    let body = json!({
                        "ok": true,
                        "cursor": outcome.cursor,
                        "dropped": outcome.dropped,
                        "events": outcome.events,
                    });
                    write_json(stream, 200, &body, &state.cors, keep_alive).await?;
                    Ok(keep_alive)
                }
                Err(_) => {
                    // `poll` 的错误**只可能是**「客户端正处于 SSE 流模式」：
                    // `clientId` 在调用之前已经校验过（非法 → 400）。
                    // 因此这里无条件映射为 409，不再拿错误文案做字符串匹配
                    // （文案一改，409 就会静默退化成 400，前端会陷入无限轮询）。
                    write_error(stream, 409, STREAMING_ERROR, &state.cors).await?;
                    Ok(false)
                }
            }
        }
        ("GET", "/events/stream") => {
            let client_id =
                query_param(&request.query, "client").unwrap_or_else(|| "default".to_string());
            if let Err(reason) = EventRegistry::<R>::validate_client_id(&client_id) {
                write_error(stream, 400, &reason, &state.cors).await?;
                return Ok(false);
            }
            // SSE 连接数上限。
            let permit = match Arc::clone(&state.sse_clients).try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => {
                    write_error(stream, 503, "too many requests", &state.cors).await?;
                    return Ok(false);
                }
            };
            // 流与轮询互斥：客户端已在轮询模式时拒绝这次连接。
            match state.context.events.claim_stream(&client_id) {
                Ok(()) => {
                    stream_events(stream, Arc::clone(state), client_id, permit).await;
                    Ok(false)
                }
                Err(reason) => {
                    write_error(stream, 409, &reason, &state.cors).await?;
                    Ok(false)
                }
            }
        }
        ("POST", "/invoke") => {
            // 并发调用上限。
            let permit = match Arc::clone(&state.invokes).try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => {
                    write_error(stream, 503, "too many requests", &state.cors).await?;
                    return Ok(false);
                }
            };
            let _permit = permit;

            let payload: InvokePayload = match serde_json::from_slice(&request.body) {
                Ok(payload) => payload,
                Err(error) => {
                    write_error(
                        stream,
                        400,
                        &format!("请求体不是合法的 invoke 负载: {error}"),
                        &state.cors,
                    )
                    .await?;
                    return Ok(false);
                }
            };

            let cmd = match payload.cmd {
                Some(cmd) if !cmd.trim().is_empty() => cmd,
                _ => {
                    write_error(stream, 400, "缺少 cmd 字段", &state.cors).await?;
                    return Ok(false);
                }
            };

            // `args` 与 `argsBase64` 二选一。
            let args = match (payload.args, payload.args_base64) {
                (Some(_), Some(_)) => {
                    write_error(stream, 400, "args 与 argsBase64 只能二选一", &state.cors).await?;
                    return Ok(false);
                }
                (None, None) => {
                    write_error(stream, 400, "args 与 argsBase64 必须提供其一", &state.cors)
                        .await?;
                    return Ok(false);
                }
                (Some(value), None) => dispatch::InvokeArgs::Json(value),
                (None, Some(encoded)) => match decode_base64(&encoded) {
                    Some(bytes) => dispatch::InvokeArgs::Raw(bytes),
                    None => {
                        write_error(stream, 400, "argsBase64 不是合法的 base64", &state.cors)
                            .await?;
                        return Ok(false);
                    }
                },
            };

            let client_id = payload.client_id.unwrap_or_else(|| "default".to_string());
            if let Err(reason) = EventRegistry::<R>::validate_client_id(&client_id) {
                write_error(stream, 400, &reason, &state.cors).await?;
                return Ok(false);
            }

            // 透传的请求头：键必须匹配 `^[A-Za-z0-9-]+$`，值不得含 CR/LF。
            let headers = payload.headers.unwrap_or_default();
            if let Err(reason) = dispatch::validate_headers(&headers) {
                write_error(stream, 400, &reason, &state.cors).await?;
                return Ok(false);
            }
            let header_map = dispatch::sanitize_headers(&headers);

            let outcome =
                dispatch::invoke_with_headers(&state.context, &cmd, args, &client_id, &header_map)
                    .await;
            let body = invoke_envelope(outcome);
            write_json(stream, 200, &body, &state.cors, keep_alive).await?;
            Ok(keep_alive)
        }
        _ => {
            if KNOWN_PATHS.contains(&request.path.as_str()) {
                write_error(stream, 405, "method not allowed", &state.cors).await?;
            } else {
                write_error(stream, 404, "unknown route", &state.cors).await?;
            }
            Ok(false)
        }
    }
}

/// 客户端是否希望保持连接。
///
/// - HTTP/1.0 没有持久连接：直接关闭（否则服务器会白等 30s 空闲超时）；
/// - HTTP/1.1 默认保持，除非客户端明确要求 `Connection: close`。
fn client_wants_keep_alive(request: &HttpRequest) -> bool {
    if request.version == "HTTP/1.0" {
        return false;
    }
    match http::header(request, "connection") {
        Some(value) => !value
            .to_ascii_lowercase()
            .split(',')
            .any(|token| token.trim() == "close"),
        None => true,
    }
}

/// `/invoke` 的请求体。
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InvokePayload {
    /// 要执行的 Tauri 命令名。
    cmd: Option<String>,
    /// 命令参数（JSON）。
    args: Option<Value>,
    /// 命令参数（base64 编码的原始字节）。
    args_base64: Option<String>,
    /// 客户端标识（浏览器标签页）。事件订阅按它隔离。
    client_id: Option<String>,
    /// 透传给应用的请求头。
    headers: Option<HashMap<String, String>>,
}

/// 组装 `/invoke` 的响应信封。
///
/// - JSON 结果 → `{ ok: true, data }`；
/// - 二进制结果 → `{ ok: true, data: <base64>, encoding: "base64" }`；
/// - 命令失败 → `{ ok: false, error }`（HTTP 状态码仍是 200：
///   「桥正常」与「命令成功」是两件事）。
fn invoke_envelope(outcome: Result<dispatch::InvokeOutcome, Value>) -> Value {
    match outcome {
        Ok(dispatch::InvokeOutcome::Json(value)) => json!({ "ok": true, "data": value }),
        Ok(dispatch::InvokeOutcome::Raw(bytes)) => json!({
            "ok": true,
            "data": BASE64_STANDARD.encode(&bytes),
            "encoding": "base64",
        }),
        Err(error) => json!({ "ok": false, "error": error }),
    }
}

/// 构造错误响应体（**逐字**按协议契约的字段顺序）。
///
/// 协议契约写的是 `{"ok":false,"error":"..."}`，而 `serde_json` 的 `Map`
/// 默认是 `BTreeMap`（按键名排序），`json!` + `to_string` 会得到
/// `{"error":"...","ok":false}`——顺序与契约不一致。
/// 这里手拼字符串，保证线路上的字节与契约逐字相同。
fn error_body(message: &str) -> String {
    let encoded =
        serde_json::to_string(message).unwrap_or_else(|_| "\"unknown error\"".to_string());
    format!("{{\"ok\":false,\"error\":{encoded}}}")
}

/// 解 base64（标准字母表，允许补齐）。
fn decode_base64(encoded: &str) -> Option<Vec<u8>> {
    BASE64_STANDARD.decode(encoded.trim()).ok()
}

/// 维持一条 SSE 连接，把应用事件实时推给浏览器。
///
/// 这是**辅助**通道，主要给 `curl -N` 这类命令行调试用；
/// 浏览器侧走的是短轮询（`GET /events`），否则长连接会让自动化工具的
/// *networkidle* 判定永远无法达成。
///
/// 事件统一走默认的 `message` 通道（不在 SSE 层声明 `event:` 字段），
/// 事件名放在 JSON 负载里——这样前端只需挂一个 `onmessage` 即可接收全部事件。
async fn stream_events<R: Runtime>(
    stream: &mut TcpStream,
    state: Arc<ServerState<R>>,
    client_id: String,
    _permit: tokio::sync::OwnedSemaphorePermit,
) {
    let head = http::sse_head(&state.cors);
    if stream.write_all(head.as_bytes()).await.is_err() || stream.flush().await.is_err() {
        state.context.events.release_stream(&client_id);
        return;
    }

    let mut cursor = 0u64;
    let mut heartbeat = time::interval_at(Instant::now() + HEARTBEAT_INTERVAL, HEARTBEAT_INTERVAL);

    loop {
        tokio::select! {
            _ = time::sleep(SSE_POLL_INTERVAL) => {
                // 流模式用 `drain`：它不做 poll/stream 互斥检查（本身就是流模式）。
                let outcome = state.context.events.drain(&client_id, cursor);
                cursor = outcome.cursor;
                if outcome.dropped > 0 {
                    let frame = format!("data: {{\"dropped\":{}}}\n\n", outcome.dropped);
                    if write_chunk(&mut *stream, frame.as_bytes()).await.is_err() {
                        break;
                    }
                }
                let mut failed = false;
                for event in outcome.events {
                    let frame = format!(
                        "data: {{\"seq\":{seq},\"event\":{name},\"payload\":{payload}}}\n\n",
                        seq = event.seq,
                        name = serde_json::to_string(&event.event).unwrap_or_else(|_| "\"\"".to_string()),
                        payload = event.payload,
                    );
                    if write_chunk(&mut *stream, frame.as_bytes()).await.is_err() {
                        failed = true;
                        break;
                    }
                }
                if failed {
                    break;
                }
            }
            _ = heartbeat.tick() => {
                // 注释帧：EventSource 会忽略，但能保持连接活跃。
                if write_chunk(&mut *stream, b": ping\n\n").await.is_err() {
                    break;
                }
            }
        }
    }

    // 断开后释放流，允许客户端回到轮询模式。
    state.context.events.release_stream(&client_id);
}

/// 以 chunked 编码写一块数据。
async fn write_chunk(stream: &mut TcpStream, data: &[u8]) -> Result<(), String> {
    if data.is_empty() {
        return Ok(());
    }
    let header = format!("{:x}\r\n", data.len());
    stream
        .write_all(header.as_bytes())
        .await
        .map_err(|error| format!("写 chunk 头失败: {error}"))?;
    stream
        .write_all(data)
        .await
        .map_err(|error| format!("写 chunk 失败: {error}"))?;
    stream
        .write_all(b"\r\n")
        .await
        .map_err(|error| format!("写 chunk 结尾失败: {error}"))?;
    stream
        .flush()
        .await
        .map_err(|error| format!("刷新 chunk 失败: {error}"))
}

/// 写一个 JSON 响应。
async fn write_json(
    stream: &mut TcpStream,
    status: u16,
    payload: &Value,
    cors: &CorsConfig,
    keep_alive: bool,
) -> Result<(), String> {
    let body = serde_json::to_string(payload)
        .unwrap_or_else(|_| "{\"ok\":false,\"error\":\"序列化响应失败\"}".to_string());
    write_raw_json(stream, status, &body, cors, keep_alive).await
}

/// 写一个**已经序列化好**的 JSON 响应体（字段顺序由调用方决定）。
async fn write_raw_json(
    stream: &mut TcpStream,
    status: u16,
    body: &str,
    cors: &CorsConfig,
    keep_alive: bool,
) -> Result<(), String> {
    let head = http::response_head(status, JSON_CONTENT_TYPE, body.len(), cors, keep_alive);
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|error| format!("写响应头失败: {error}"))?;
    stream
        .write_all(body.as_bytes())
        .await
        .map_err(|error| format!("写响应体失败: {error}"))?;
    stream
        .flush()
        .await
        .map_err(|error| format!("刷新响应失败: {error}"))
}

/// 写一个错误响应（`Connection: close`）。
///
/// 响应体逐字为 `{"ok":false,"error":"<message>"}`（见 [`error_body`]）。
async fn write_error(
    stream: &mut TcpStream,
    status: u16,
    message: &str,
    cors: &CorsConfig,
) -> Result<(), String> {
    let body = error_body(message);
    write_raw_json(stream, status, &body, cors, false).await
}

/// 写 CORS 预检响应。
async fn write_preflight(stream: &mut TcpStream, cors: &CorsConfig) -> Result<(), String> {
    let head = http::preflight_head(cors);
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|error| format!("写预检响应失败: {error}"))?;
    stream
        .flush()
        .await
        .map_err(|error| format!("刷新预检响应失败: {error}"))
}

/// 从查询串里取参数。
fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        if name == key {
            Some(percent_decode(value))
        } else {
            None
        }
    })
}

/// 极简百分号解码（只处理 `%XX`，其余原样保留）。
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
            if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        error_body, invoke_envelope, percent_decode, query_param, run, ServerLimits, ServerOptions,
        ServerTimeouts,
    };
    use crate::dispatch::{BridgeContext, InvokeOutcome};
    use crate::events::{EventRegistry, STREAMING_ERROR};
    use crate::BridgeConfig;
    use serde_json::{json, Value};
    use std::time::Duration;
    use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
    use tauri::App;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    /// 测试用令牌。
    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// 慢命令 `slow` 的挂起时长（够用来把并发额度占住，又不至于让测试变慢）。
    const SLOW_COMMAND_DELAY: Duration = Duration::from_secs(2);

    /// 一次 HTTP 响应。
    struct TestResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl TestResponse {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        }

        fn json(&self) -> Value {
            serde_json::from_str(&self.body).unwrap_or(Value::Null)
        }
    }

    /// 构造一个带 `main` 窗口的 mock 应用。
    ///
    /// 应用注册了一个「慢命令」`slow`：它会挂起 2 秒才回应。
    /// 用来把一个 `/invoke` 悬在“进行中”，从而占住并发额度。
    fn mock_app() -> App<MockRuntime> {
        let app = mock_builder()
            .invoke_handler(|invoke| {
                if invoke.message.command() == "slow" {
                    let resolver = invoke.resolver.clone();
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(SLOW_COMMAND_DELAY).await;
                        resolver.resolve(Ok::<(), String>(()));
                    });
                } else {
                    invoke.resolver.resolve(Ok::<(), String>(()));
                }
                true
            })
            .build(mock_context(noop_assets()))
            .expect("构建 mock 应用");
        tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("创建 main 窗口");
        app
    }

    /// 起一个桥（端口由系统分配）。
    ///
    /// 返回 `App` 是为了让测试期间 mock 应用一直活着。
    async fn start_server(
        require_token: bool,
        allow_origin: &str,
    ) -> (u16, App<MockRuntime>, EventRegistry<MockRuntime>) {
        start_server_with(
            require_token,
            allow_origin,
            ServerOptions::default(),
            None,
            Duration::from_secs(5),
        )
        .await
    }

    /// 起一个桥（可注入限额、超时与 invoke_key）。
    ///
    /// `invoke_key` 传 `None` 时，桥拿不到 invoke_key（正好用来测
    /// 「桥未取得 invoke_key」的错误路径）；传 `Some(tauri::test::INVOKE_KEY)`
    /// 时，IPC 消息能真正走到应用的命令处理器（慢命令 `slow` 就在那里）。
    async fn start_server_with(
        require_token: bool,
        allow_origin: &str,
        options: ServerOptions,
        invoke_key: Option<String>,
        invoke_timeout: Duration,
    ) -> (u16, App<MockRuntime>, EventRegistry<MockRuntime>) {
        let config = BridgeConfig {
            allow_origin: allow_origin.to_string(),
            require_token,
            ..BridgeConfig::default()
        };
        start_server_with_config(config, options, invoke_key, invoke_timeout).await
    }

    /// 起一个桥，配置**完全由调用方给出**（不覆写任何字段）。
    ///
    /// 传 `BridgeConfig::default()` 时，`require_token` 用的是**默认值**——
    /// 这样才能验证「默认配置下不带令牌的请求会被放行」。
    async fn start_server_with_config(
        config: BridgeConfig,
        options: ServerOptions,
        invoke_key: Option<String>,
        invoke_timeout: Duration,
    ) -> (u16, App<MockRuntime>, EventRegistry<MockRuntime>) {
        let app = mock_app();
        let events = EventRegistry::new(app.handle().clone());
        let context = BridgeContext {
            app: app.handle().clone(),
            events: events.clone(),
            // 默认拿不到 invoke_key：正好用来测「桥未取得 invoke_key」的错误路径。
            invoke_key,
            webview_label: "main".to_string(),
            timeout: invoke_timeout,
            started_at: 1_733_700_000_000,
            app_id: "com.example.app".to_string(),
        };

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定端口");
        listener.set_nonblocking(true).expect("设为非阻塞");
        let listener = tokio::net::TcpListener::from_std(listener).expect("转换为 tokio 监听器");
        let port = listener.local_addr().expect("读取本地地址").port();

        tokio::spawn(async move {
            run(listener, config, context, TOKEN.to_string(), options).await;
        });
        (port, app, events)
    }

    /// 发一个请求并读回响应。
    async fn send(port: u16, request: &str) -> TestResponse {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("连接桥");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("写入请求");
        stream.flush().await.expect("刷新请求");
        read_response(&mut stream).await
    }

    /// 读一个完整响应（按 `Content-Length` 截断）。
    async fn read_response(stream: &mut TcpStream) -> TestResponse {
        let mut buffer: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break position;
            }
            let read = stream.read(&mut chunk).await.expect("读取响应");
            assert!(read > 0, "连接在响应头读完前就关闭了");
            buffer.extend_from_slice(&chunk[..read]);
        };

        let head = String::from_utf8_lossy(&buffer[..head_end]).to_string();
        let mut lines = head.split("\r\n");
        let status_line = lines.next().unwrap_or_default();
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|value| value.parse::<u16>().ok())
            .expect("解析状态码");
        let headers: Vec<(String, String)> = lines
            .filter_map(|line| {
                line.split_once(':')
                    .map(|(key, value)| (key.trim().to_ascii_lowercase(), value.trim().to_string()))
            })
            .collect();

        let content_length = headers
            .iter()
            .find(|(key, _)| key == "content-length")
            .and_then(|(_, value)| value.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = buffer[head_end + 4..].to_vec();
        while body.len() < content_length {
            let read = stream.read(&mut chunk).await.expect("读取响应体");
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read]);
        }

        TestResponse {
            status,
            headers,
            body: String::from_utf8_lossy(&body).to_string(),
        }
    }

    /// 构造一个带正确 `Host` 的请求。
    fn request(
        port: u16,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<&str>,
    ) -> String {
        let body = body.unwrap_or_default();
        let mut text = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n",
            body.len()
        );
        if let Some(token) = token {
            text.push_str(&format!("X-Bridge-Token: {token}\r\n"));
        }
        text.push_str("\r\n");
        text.push_str(body);
        text
    }

    #[tokio::test]
    async fn health_is_token_free_and_never_exposes_the_token() {
        let (port, _app, _events) = start_server(true, "*").await;
        let response = send(port, &request(port, "GET", "/health", None, None)).await;

        assert_eq!(response.status, 200);
        let body = response.json();
        assert_eq!(body["ok"], true);
        assert_eq!(body["bridge"], "tauri-plugin-web-dev-bridge");
        assert!(body["version"].is_string());
        assert!(body["pid"].is_number());
        assert_eq!(body["app"], "com.example.app");
        assert_eq!(body["webview"], "main");
        assert_eq!(body["startedAt"], 1_733_700_000_000_u64);
        // 绝不泄露令牌。
        assert!(!response.body.contains(TOKEN));
        assert!(body.get("token").is_none());
    }

    #[tokio::test]
    async fn invoke_without_token_is_unauthorized() {
        let (port, _app, _events) = start_server(true, "*").await;
        let response = send(
            port,
            &request(port, "POST", "/invoke", None, Some("{\"cmd\":\"x\"}")),
        )
        .await;

        assert_eq!(response.status, 401);
        assert_eq!(response.json()["error"], "unauthorized");
    }

    #[tokio::test]
    async fn invoke_with_wrong_token_is_unauthorized() {
        let (port, _app, _events) = start_server(true, "*").await;
        let response = send(
            port,
            &request(
                port,
                "POST",
                "/invoke",
                Some("f".repeat(64).as_str()),
                Some("{\"cmd\":\"x\"}"),
            ),
        )
        .await;

        assert_eq!(response.status, 401);
        assert_eq!(response.json()["error"], "unauthorized");
    }

    #[tokio::test]
    async fn foreign_host_header_is_forbidden() {
        let (port, _app, _events) = start_server(true, "*").await;
        let raw = "GET /health HTTP/1.1\r\nHost: evil.com\r\nContent-Length: 0\r\n\r\n";
        let response = send(port, raw).await;

        assert_eq!(response.status, 403);
        assert_eq!(response.json()["error"], "forbidden host");
    }

    #[tokio::test]
    async fn unknown_route_is_not_found() {
        let (port, _app, _events) = start_server(true, "*").await;
        let response = send(port, &request(port, "GET", "/nope", Some(TOKEN), None)).await;

        assert_eq!(response.status, 404);
        assert_eq!(response.json()["ok"], false);
    }

    #[tokio::test]
    async fn wrong_method_on_known_route_is_method_not_allowed() {
        let (port, _app, _events) = start_server(true, "*").await;
        let response = send(port, &request(port, "GET", "/invoke", Some(TOKEN), None)).await;

        assert_eq!(response.status, 405);
    }

    #[tokio::test]
    async fn oversized_body_is_rejected_with_413() {
        let (port, _app, _events) = start_server(true, "*").await;
        let raw = format!(
            "POST /invoke HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Bridge-Token: {TOKEN}\r\nContent-Length: {}\r\n\r\n",
            9 * 1024 * 1024
        );
        let response = send(port, &raw).await;

        assert_eq!(response.status, 413);
    }

    #[tokio::test]
    async fn events_with_invalid_client_is_bad_request() {
        let (port, _app, _events) = start_server(true, "*").await;
        let response = send(
            port,
            &request(
                port,
                "GET",
                "/events?client=%E4%B8%AD%E6%96%87",
                Some(TOKEN),
                None,
            ),
        )
        .await;

        assert_eq!(response.status, 400);
        assert_eq!(response.json()["ok"], false);
    }

    #[tokio::test]
    async fn keep_alive_serves_two_requests_on_one_connection() {
        let (port, _app, _events) = start_server(true, "*").await;
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("连接桥");

        for _ in 0..2 {
            stream
                .write_all(request(port, "GET", "/health", None, None).as_bytes())
                .await
                .expect("写入请求");
            stream.flush().await.expect("刷新请求");
            let response = read_response(&mut stream).await;
            assert_eq!(response.status, 200);
            assert_eq!(response.json()["bridge"], "tauri-plugin-web-dev-bridge");
        }
    }

    #[tokio::test]
    async fn require_token_false_skips_the_token_check() {
        let (port, _app, _events) = start_server(false, "*").await;
        let response = send(
            port,
            &request(port, "GET", "/events?client=client-a", None, None),
        )
        .await;

        assert_ne!(response.status, 401);
        assert_eq!(response.status, 200);
        assert_eq!(response.json()["ok"], true);
    }

    /// `require_token = false` 时，**不带令牌**的 `POST /invoke` 必须真的跑起来
    /// （HTTP 200 且 `ok: true`），而不只是「不是 401」。
    #[tokio::test]
    async fn invoke_without_token_succeeds_when_the_token_is_optional() {
        let (port, _app, _events) = start_server_with(
            false,
            "*",
            ServerOptions::default(),
            Some(tauri::test::INVOKE_KEY.to_string()),
            Duration::from_secs(5),
        )
        .await;
        let response = send(
            port,
            &request(
                port,
                "POST",
                "/invoke",
                None,
                Some("{\"cmd\":\"x\",\"args\":{}}"),
            ),
        )
        .await;

        assert_eq!(response.status, 200);
        let body = response.json();
        assert_eq!(body["ok"], true);
        assert!(body.get("error").is_none());
    }

    /// **默认配置**下（`BridgeConfig::default()`，即 `require_token = false`）
    /// 不带令牌的 `POST /invoke` 同样跑得通。
    #[tokio::test]
    async fn default_config_allows_invoke_without_a_token() {
        let (port, _app, _events) = start_server_with_config(
            BridgeConfig::default(),
            ServerOptions::default(),
            Some(tauri::test::INVOKE_KEY.to_string()),
            Duration::from_secs(5),
        )
        .await;
        let response = send(
            port,
            &request(
                port,
                "POST",
                "/invoke",
                None,
                Some("{\"cmd\":\"x\",\"args\":{}}"),
            ),
        )
        .await;

        assert_eq!(response.status, 200);
        assert_eq!(response.json()["ok"], true);
    }

    #[tokio::test]
    async fn preflight_returns_204_with_cors_headers() {
        let (port, _app, _events) = start_server(true, "*").await;
        let raw = format!(
            "OPTIONS /invoke HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\n\r\n"
        );
        let response = send(port, &raw).await;

        assert_eq!(response.status, 204);
        assert_eq!(
            response.header("access-control-allow-headers"),
            Some("Content-Type, X-Bridge-Token")
        );
        assert_eq!(response.header("access-control-max-age"), Some("86400"));
        assert_eq!(response.header("vary"), Some("Origin"));
    }

    #[tokio::test]
    async fn mismatched_origin_is_forbidden() {
        let (port, _app, _events) = start_server(true, "http://localhost:5173").await;
        let raw = format!(
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://evil.com\r\nContent-Length: 0\r\n\r\n"
        );
        let response = send(port, &raw).await;

        assert_eq!(response.status, 403);
        assert_eq!(response.json()["error"], "forbidden origin");
    }

    #[tokio::test]
    async fn matching_origin_is_allowed() {
        let (port, _app, _events) = start_server(true, "http://localhost:5173").await;
        let raw = format!(
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://localhost:5173\r\nContent-Length: 0\r\n\r\n"
        );
        let response = send(port, &raw).await;

        assert_eq!(response.status, 200);
    }

    #[tokio::test]
    async fn invoke_without_invoke_key_reports_a_bridge_error() {
        let (port, _app, _events) = start_server(true, "*").await;
        let response = send(
            port,
            &request(
                port,
                "POST",
                "/invoke",
                Some(TOKEN),
                Some("{\"cmd\":\"db_get_app_config\",\"args\":{}}"),
            ),
        )
        .await;

        // HTTP 200 表示「桥正常」，业务成败看 `ok`。
        assert_eq!(response.status, 200);
        let body = response.json();
        assert_eq!(body["ok"], false);
        assert!(body["error"]
            .as_str()
            .is_some_and(|error| error.contains("invoke_key")));
    }

    #[tokio::test]
    async fn invoke_rejects_both_args_and_args_base64() {
        let (port, _app, _events) = start_server(true, "*").await;
        let response = send(
            port,
            &request(
                port,
                "POST",
                "/invoke",
                Some(TOKEN),
                Some("{\"cmd\":\"x\",\"args\":{},\"argsBase64\":\"AQID\"}"),
            ),
        )
        .await;

        assert_eq!(response.status, 400);
    }

    #[tokio::test]
    async fn invoke_rejects_missing_args() {
        let (port, _app, _events) = start_server(true, "*").await;
        let response = send(
            port,
            &request(
                port,
                "POST",
                "/invoke",
                Some(TOKEN),
                Some("{\"cmd\":\"x\"}"),
            ),
        )
        .await;

        assert_eq!(response.status, 400);
    }

    #[tokio::test]
    async fn invoke_rejects_invalid_passthrough_headers() {
        let (port, _app, _events) = start_server(true, "*").await;
        let response = send(
            port,
            &request(
                port,
                "POST",
                "/invoke",
                Some(TOKEN),
                Some("{\"cmd\":\"x\",\"args\":{},\"headers\":{\"X-Bad Name\":\"v\"}}"),
            ),
        )
        .await;

        assert_eq!(response.status, 400);
    }

    #[tokio::test]
    async fn sse_stream_pushes_events_as_json_frames() {
        let (port, _app, events) = start_server(true, "*").await;

        let mut sse = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("连接桥");
        sse.write_all(
            request(
                port,
                "GET",
                "/events/stream?client=client-a",
                Some(TOKEN),
                None,
            )
            .as_bytes(),
        )
        .await
        .expect("写入 SSE 请求");
        sse.flush().await.expect("刷新 SSE 请求");

        // 先读 SSE 响应头。
        let mut buffer: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 1024];
        while !buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = sse.read(&mut chunk).await.expect("读取 SSE 头");
            assert!(read > 0);
            buffer.extend_from_slice(&chunk[..read]);
        }
        let head = String::from_utf8_lossy(&buffer).to_string();
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(head.contains("Content-Type: text/event-stream; charset=utf-8\r\n"));
        assert!(head.contains("Transfer-Encoding: chunked\r\n"));

        // 写入一条事件，服务端会在 200ms 的轮询周期内推过来。
        events.enqueue("client-a", "tick", json!({ "n": 1 }));

        let frame = read_sse_chunk(&mut sse).await;
        assert_eq!(
            frame,
            "data: {\"seq\":1,\"event\":\"tick\",\"payload\":{\"n\":1}}\n\n"
        );
    }

    /// 读一个 chunked 编码的 SSE 数据块。
    async fn read_sse_chunk(stream: &mut TcpStream) -> String {
        let mut buffer: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 1024];
        // 先读 chunk 长度行。
        let length = loop {
            if let Some(position) = buffer.windows(2).position(|window| window == b"\r\n") {
                let text = String::from_utf8_lossy(&buffer[..position]).to_string();
                break usize::from_str_radix(text.trim(), 16).expect("解析 chunk 长度");
            }
            let read = stream.read(&mut chunk).await.expect("读取 SSE 数据");
            assert!(read > 0, "SSE 连接在收到数据前就关闭了");
            buffer.extend_from_slice(&chunk[..read]);
        };
        let head_len = buffer
            .windows(2)
            .position(|window| window == b"\r\n")
            .expect("chunk 长度行")
            + 2;
        // 再读满 chunk 数据。
        while buffer.len() < head_len + length {
            let read = stream.read(&mut chunk).await.expect("读取 SSE 数据");
            assert!(read > 0);
            buffer.extend_from_slice(&chunk[..read]);
        }
        String::from_utf8_lossy(&buffer[head_len..head_len + length]).to_string()
    }

    #[tokio::test]
    async fn polling_while_streaming_is_a_conflict() {
        let (port, _app, _events) = start_server(true, "*").await;

        // 先占住这个客户端的流模式。
        let mut sse = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("连接桥");
        sse.write_all(
            request(
                port,
                "GET",
                "/events/stream?client=client-a",
                Some(TOKEN),
                None,
            )
            .as_bytes(),
        )
        .await
        .expect("写入 SSE 请求");
        sse.flush().await.expect("刷新 SSE 请求");
        // 读到 SSE 响应头即说明流模式已认领。
        let mut head = Vec::new();
        let mut chunk = [0u8; 256];
        while !head.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = sse.read(&mut chunk).await.expect("读取 SSE 头");
            assert!(read > 0);
            head.extend_from_slice(&chunk[..read]);
        }

        let response = send(
            port,
            &request(
                port,
                "GET",
                "/events?client=client-a&since=0",
                Some(TOKEN),
                None,
            ),
        )
        .await;

        assert_eq!(response.status, 409);
        assert_eq!(response.json()["error"], "client is streaming");
        // 响应体逐字固定（协议契约）。
        assert_eq!(
            response.body,
            "{\"ok\":false,\"error\":\"client is streaming\"}"
        );
    }

    #[tokio::test]
    async fn concurrent_invoke_over_the_limit_is_too_many_requests() {
        // 把并发额度调成 1：第一个 /invoke 悬着不返回，第二个必然超限。
        let options = ServerOptions {
            limits: ServerLimits {
                invokes: 1,
                ..ServerLimits::default()
            },
            ..ServerOptions::default()
        };
        let (port, _app, _events) = start_server_with(
            true,
            "*",
            options,
            Some(tauri::test::INVOKE_KEY.to_string()),
            Duration::from_secs(30),
        )
        .await;

        let payload = "{\"cmd\":\"slow\",\"args\":{}}";
        let mut first = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("连接桥");
        first
            .write_all(request(port, "POST", "/invoke", Some(TOKEN), Some(payload)).as_bytes())
            .await
            .expect("写入第一个请求");
        first.flush().await.expect("刷新第一个请求");

        // 等第一个请求真的进入 invoke 阶段（`slow` 会挂起 2 秒，占住额度）。
        tokio::time::sleep(Duration::from_millis(300)).await;

        let response = send(
            port,
            &request(port, "POST", "/invoke", Some(TOKEN), Some(payload)),
        )
        .await;

        assert_eq!(response.status, 503);
        // 响应体逐字固定。
        assert_eq!(
            response.body,
            "{\"ok\":false,\"error\":\"too many requests\"}"
        );
    }

    #[tokio::test]
    async fn http_1_0_client_gets_a_connection_close() {
        let (port, _app, _events) = start_server(true, "*").await;
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("连接桥");
        let raw = format!("GET /health HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        stream.write_all(raw.as_bytes()).await.expect("写入请求");
        stream.flush().await.expect("刷新请求");

        let response = read_response(&mut stream).await;
        assert_eq!(response.status, 200);
        assert_eq!(response.header("connection"), Some("close"));

        // 服务端随后关闭连接。
        let mut chunk = [0u8; 64];
        let read = stream.read(&mut chunk).await.expect("读取响应尾部");
        assert_eq!(read, 0, "HTTP/1.0 之后连接应当被关闭");
    }

    #[tokio::test]
    async fn events_with_invalid_since_is_bad_request() {
        let (port, _app, _events) = start_server(true, "*").await;
        let response = send(
            port,
            &request(
                port,
                "GET",
                "/events?client=client-a&since=not-a-number",
                Some(TOKEN),
                None,
            ),
        )
        .await;

        assert_eq!(response.status, 400);
        assert_eq!(
            response.body,
            "{\"ok\":false,\"error\":\"invalid since cursor\"}"
        );
    }

    #[tokio::test]
    async fn duplicate_content_length_is_bad_request() {
        let (port, _app, _events) = start_server(true, "*").await;
        let raw = format!(
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 0\r\nContent-Length: 0\r\n\r\n"
        );
        let response = send(port, &raw).await;

        assert_eq!(response.status, 400);
        assert_eq!(
            response.body,
            "{\"ok\":false,\"error\":\"malformed request\"}"
        );
    }

    #[tokio::test]
    async fn header_read_timeout_closes_the_connection() {
        // 把头读取总截止时间调到 150ms：不必真等 10s。
        let options = ServerOptions {
            timeouts: ServerTimeouts {
                header_read: Duration::from_millis(150),
                ..ServerTimeouts::default()
            },
            ..ServerOptions::default()
        };
        let (port, _app, _events) =
            start_server_with(true, "*", options, None, Duration::from_secs(5)).await;

        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("连接桥");
        // 只发一半的头，然后什么都不发。
        stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1")
            .await
            .expect("写入半截请求");
        stream.flush().await.expect("刷新");

        let mut buffer: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 256];
        loop {
            let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
                .await
                .expect("连接应当被服务端关闭")
                .expect("读取响应");
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
        }
        assert!(buffer.is_empty(), "超时前不应返回任何响应: {buffer:?}");
    }

    #[tokio::test]
    async fn slow_drip_client_is_cut_off_by_the_total_header_deadline() {
        // 头读取是**总**截止时间，而不是「每次 read 重置」。
        //
        // 鉴别力：这里让客户端每 100ms 只滴一个字节（远小于 400ms 的总预算），
        // 一直滴 2s。如果实现是「每次 read 重置计时器」，
        // 服务端会一直等到滴完（≥2s）才放弃；真正的总截止时间会在 ~400ms 处断开。
        let options = ServerOptions {
            timeouts: ServerTimeouts {
                header_read: Duration::from_millis(400),
                ..ServerTimeouts::default()
            },
            ..ServerOptions::default()
        };
        let (port, _app, _events) =
            start_server_with(true, "*", options, None, Duration::from_secs(5)).await;

        let stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("连接桥");
        let (mut reader, mut writer) = stream.into_split();

        // 后台滴字节：每 100ms 一个字节，共 20 个（2s）。
        let drip = tokio::spawn(async move {
            let chunk = [b'x'; 1];
            for _ in 0..20 {
                if writer.write_all(&chunk).await.is_err() {
                    // 服务端已经断开（这正是本用例期望的结果）。
                    return;
                }
                let _ = writer.flush().await;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });

        let started = tokio::time::Instant::now();
        let mut buffer: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 256];
        loop {
            let read = tokio::time::timeout(Duration::from_secs(5), reader.read(&mut chunk))
                .await
                .expect("连接应当被服务端关闭")
                .expect("读取响应");
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
        }
        let elapsed = started.elapsed();

        drip.abort();

        assert!(buffer.is_empty(), "超时前不应返回任何响应: {buffer:?}");
        assert!(
            elapsed < Duration::from_millis(1500),
            "总截止时间没有生效：连接在 {elapsed:?} 后才被关闭（滴字节仍在持续）"
        );
        assert!(
            elapsed >= Duration::from_millis(300),
            "连接被过早关闭（{elapsed:?}），总截止时间不应小于配置值"
        );
    }

    #[test]
    fn error_body_keeps_the_contract_field_order() {
        // 协议契约逐字写的是 `{"ok":false,"error":"..."}`。
        assert_eq!(
            error_body("too many requests"),
            "{\"ok\":false,\"error\":\"too many requests\"}"
        );
    }

    #[test]
    fn streaming_error_is_one_shared_constant() {
        // 事件层（`events.rs` 的 `poll`）与 HTTP 层（409 响应体）必须用**同一个**常量。
        // 文案一旦分叉，409 会静默退化成 400，前端的「409 → 停止轮询」就失效了。
        assert_eq!(STREAMING_ERROR, "client is streaming");
        assert_eq!(
            error_body(STREAMING_ERROR),
            "{\"ok\":false,\"error\":\"client is streaming\"}"
        );
        // 同一个常量也必须能从事件层取到（不是各写一份字面量）。
        assert_eq!(crate::events::STREAMING_ERROR, STREAMING_ERROR);
    }

    #[test]
    fn invoke_envelope_encodes_raw_payload_as_base64() {
        let envelope = invoke_envelope(Ok(InvokeOutcome::Raw(vec![1, 2, 3])));
        assert_eq!(envelope["ok"], true);
        assert_eq!(envelope["data"], "AQID");
        assert_eq!(envelope["encoding"], "base64");

        let envelope = invoke_envelope(Ok(InvokeOutcome::Json(json!({ "a": 1 }))));
        assert_eq!(envelope["data"], json!({ "a": 1 }));
        assert!(envelope.get("encoding").is_none());

        let envelope = invoke_envelope(Err(json!("boom")));
        assert_eq!(envelope["ok"], false);
        assert_eq!(envelope["error"], "boom");
    }

    #[test]
    fn extracts_query_parameters() {
        assert_eq!(query_param("client=abc", "client").as_deref(), Some("abc"));
        assert_eq!(
            query_param("a=1&client=abc&b=2", "client").as_deref(),
            Some("abc")
        );
        assert_eq!(query_param("a=1", "client"), None);
    }

    #[test]
    fn decodes_percent_escapes() {
        assert_eq!(percent_decode("abc"), "abc");
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("100%"), "100%");
    }
}
