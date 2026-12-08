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
use crate::events::EventRegistry;
use crate::http::{self, CorsConfig, HttpError, HttpRequest};
use crate::BridgeConfig;

/// JSON 响应的内容类型。
const JSON_CONTENT_TYPE: &str = "application/json; charset=utf-8";

/// `/health` 里的桥标识。浏览器侧探活时必须校验它。
pub(crate) const BRIDGE_HEALTH_MARKER: &str = "tauri-plugin-web-dev-bridge";

/// 请求头读取超时。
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

/// 服务端共享状态。
pub(crate) struct ServerState<R: Runtime> {
    /// **实际**监听的端口（`Host` 校验要用它，而不是配置里的端口——
    /// 端口被占用时桥会退化成随机端口）。
    pub(crate) port: u16,
    /// 运行配置。
    pub(crate) config: BridgeConfig,
    /// 运行时上下文。
    pub(crate) context: BridgeContext<R>,
    /// 跨域配置。
    pub(crate) cors: CorsConfig,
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
        connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
        invokes: Arc::new(Semaphore::new(MAX_CONCURRENT_INVOKES)),
        sse_clients: Arc::new(Semaphore::new(MAX_SSE_CLIENTS)),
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
            let body = json!({ "ok": false, "error": "too many requests" });
            write_json(&mut stream, 503, &body, &state.cors, false).await?;
            return Ok(());
        }
    };
    let _permit = permit;

    let mut buffer: Vec<u8> = Vec::with_capacity(4096);
    loop {
        // 空闲等待：keep-alive 连接在 30 秒内没有新请求就关闭。
        if buffer.is_empty() {
            match time::timeout(KEEPALIVE_IDLE_TIMEOUT, stream.readable()).await {
                Err(_) => return Ok(()),
                Ok(Err(error)) => {
                    log::debug!("[web-dev-bridge] 等待下一个请求失败: {error}");
                    return Ok(());
                }
                Ok(Ok(())) => {}
            }
        }

        let (request, consumed) = match read_request(&mut stream, &mut buffer).await {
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
                let body = json!({ "ok": false, "error": message });
                let _ = write_json(&mut stream, status, &body, &state.cors, false).await;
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
async fn read_request(
    stream: &mut TcpStream,
    buffer: &mut Vec<u8>,
) -> Result<Option<(HttpRequest, usize)>, RequestError> {
    let mut chunk = [0u8; 4096];
    loop {
        match http::split_request(buffer) {
            Ok(parsed) => return Ok(Some(parsed)),
            Err(HttpError::Incomplete) => {}
            Err(error) => return Err(RequestError::Protocol(error)),
        }

        // 头没读完 → 用请求头超时；头已读完但体没读完 → 用请求体超时。
        let timeout = if http::find_header_end(buffer).is_some() {
            BODY_READ_TIMEOUT
        } else {
            HEADER_READ_TIMEOUT
        };
        match time::timeout(timeout, stream.read(&mut chunk)).await {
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
    if state.context.require_token && request.path != "/health" {
        let provided = http::header(request, "x-bridge-token");
        if !auth::token_matches(&state.context.token, provided) {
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
            let since = query_param(&request.query, "since")
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0);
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
                Err(reason) => {
                    // 契约：客户端正处于 SSE 流模式 → 409；clientId 非法 → 400。
                    write_error(stream, poll_error_status(&reason), &reason, &state.cors).await?;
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

/// 客户端是否希望保持连接（默认保持，除非它明确要求关闭）。
fn client_wants_keep_alive(request: &HttpRequest) -> bool {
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

/// 事件注册表的错误 → HTTP 状态码。
///
/// 契约：客户端正处于流模式 → 409；`clientId` 非法 → 400。
/// （`clientId` 在调用 `poll` 之前就校验过了，所以剩下的错误只可能是流模式。）
fn poll_error_status(reason: &str) -> u16 {
    if reason == "client is streaming" {
        409
    } else {
        400
    }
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
async fn write_error(
    stream: &mut TcpStream,
    status: u16,
    message: &str,
    cors: &CorsConfig,
) -> Result<(), String> {
    let body = json!({ "ok": false, "error": message });
    write_json(stream, status, &body, cors, false).await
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
    use super::{invoke_envelope, percent_decode, poll_error_status, query_param, run};
    use crate::dispatch::{BridgeContext, InvokeOutcome};
    use crate::events::EventRegistry;
    use crate::BridgeConfig;
    use serde_json::{json, Value};
    use std::time::Duration;
    use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
    use tauri::App;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    /// 测试用令牌。
    const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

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
    fn mock_app() -> App<MockRuntime> {
        let app = mock_builder()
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
        let app = mock_app();
        let events = EventRegistry::new(app.handle().clone());
        let context = BridgeContext {
            app: app.handle().clone(),
            events: events.clone(),
            // 拿不到 invoke_key：正好用来测「桥未取得 invoke_key」的错误路径。
            invoke_key: None,
            webview_label: "main".to_string(),
            timeout: Duration::from_secs(5),
            token: TOKEN.to_string(),
            require_token,
            started_at: 1_733_700_000_000,
            app_id: "com.example.app".to_string(),
        };
        let config = BridgeConfig {
            allow_origin: allow_origin.to_string(),
            ..BridgeConfig::default()
        };

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定端口");
        listener.set_nonblocking(true).expect("设为非阻塞");
        let listener = tokio::net::TcpListener::from_std(listener).expect("转换为 tokio 监听器");
        let port = listener.local_addr().expect("读取本地地址").port();

        tokio::spawn(async move {
            run(listener, config, context).await;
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
    }

    #[test]
    fn poll_error_status_maps_streaming_to_conflict() {
        assert_eq!(poll_error_status("client is streaming"), 409);
        assert_eq!(poll_error_status("非法 clientId: 中文"), 400);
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
