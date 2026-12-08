//! 把浏览器发来的 `{ cmd, args }` 还原成一条**真正的** Tauri IPC 消息，
//! 投喂给运行中应用自己的命令处理器。
//!
//! 关键点在于 [`tauri::webview::Webview::on_message`] 是公开 API，且
//! [`tauri::App::invoke_key`] 也是公开的——Tauri 官方注释里明确写了后者就是
//! "构造 `InvokeRequest` 时必须引用的 key"。因此可以在应用进程内部合成一条
//! 与 WebView 完全等价的 IPC 消息，让它走**同一套**命令分发、ACL 与错误处理。

use std::collections::HashMap;
use std::time::Duration;

use serde_json::Value;
use tauri::http::{HeaderMap, HeaderName, HeaderValue};
use tauri::ipc::{CallbackFn, InvokeBody, InvokeResponse, InvokeResponseBody};
use tauri::webview::InvokeRequest;
use tauri::{AppHandle, EventTarget, Manager, Runtime};
use url::Url;

use crate::channel;
use crate::events::EventRegistry;

/// 事件插件的 listen 命令。浏览器侧的 shim 会把事件订阅转发到这里，
/// 由桥代为在 Rust 侧注册监听，再经事件队列推回浏览器。
const EVENT_LISTEN_CMD: &str = "plugin:event|listen";
/// 事件插件的 unlisten 命令。
const EVENT_UNLISTEN_CMD: &str = "plugin:event|unlisten";

/// 桥的运行时上下文。可克隆（内部全部是 `Arc` / 克隆句柄）。
///
/// 泛型化到 `R: Runtime` 是为了能用 `tauri::test` 的 `MockRuntime` 做真实的事件测试。
///
/// 这里**只保留 IPC 必需**的字段。鉴权相关（令牌、`require_token`、允许的来源）
/// 属于 HTTP 层，统一由 `BridgeConfig` 与服务端状态持有，避免出现两份可能不一致的来源。
pub(crate) struct BridgeContext<R: Runtime> {
    /// 应用句柄，用于取 webview、注册事件监听。
    pub(crate) app: AppHandle<R>,
    /// 事件注册表。
    pub(crate) events: EventRegistry<R>,
    /// 合成 IPC 消息必须携带的 invoke key。
    ///
    /// 只有桌面 `Wry` 运行时才拿得到（`App::invoke_key` 只在 `App<Wry>` 上公开），
    /// 因此这里是 `Option`：拿不到时 [`dispatch_ipc`] 直接返回明确错误，
    /// 而不是合成一条注定被丢弃的 IPC 消息。
    pub(crate) invoke_key: Option<String>,
    /// 承载 IPC 的 webview 标签。
    pub(crate) webview_label: String,
    /// 单次调用超时。
    pub(crate) timeout: Duration,
    /// 插件初始化时刻（Unix 毫秒，近似进程启动）。
    pub(crate) started_at: u64,
    /// 宿主应用标识（`app.config().identifier`）。
    pub(crate) app_id: String,
}

/// 手写 `Clone`：`#[derive(Clone)]` 会额外要求 `R: Clone`，
/// 而运行时（如 `Wry`）本身不是 `Clone`。
impl<R: Runtime> Clone for BridgeContext<R> {
    fn clone(&self) -> Self {
        Self {
            app: self.app.clone(),
            events: self.events.clone(),
            invoke_key: self.invoke_key.clone(),
            webview_label: self.webview_label.clone(),
            timeout: self.timeout,
            started_at: self.started_at,
            app_id: self.app_id.clone(),
        }
    }
}

/// 一次调用的参数。
///
/// 浏览器侧要么发 JSON（`args`），要么发 base64 编码的原始字节（`argsBase64`），
/// 后者对应官方的「顶层 raw body」。
#[derive(Debug, Clone)]
pub(crate) enum InvokeArgs {
    /// JSON 负载。
    Json(Value),
    /// 原始字节负载。
    Raw(Vec<u8>),
}

impl InvokeArgs {
    /// 取 JSON 负载（原始字节负载没有 JSON 形态）。
    fn into_json(self) -> Option<Value> {
        match self {
            InvokeArgs::Json(value) => Some(value),
            InvokeArgs::Raw(_) => None,
        }
    }
}

/// 一次调用的结果。
#[derive(Debug, Clone)]
pub(crate) enum InvokeOutcome {
    /// JSON 负载。
    Json(Value),
    /// 原始字节负载（服务端包成 `{ data: <base64>, encoding: "base64" }`）。
    Raw(Vec<u8>),
}

/// 处理事件插件的命令（`listen` / `unlisten`）。
///
/// 这两个命令由**桥自己的注册表**处理，**不经过** IPC 合成路径
/// （它们不是应用的业务命令，而是桥自己的协议）。
fn invoke_event_command<R: Runtime>(
    context: &BridgeContext<R>,
    cmd: &str,
    args: Value,
    client_id: &str,
) -> Result<Value, Value> {
    // 事件命令走桥自己的注册表，必须先确认 clientId 合法：
    // 它是客户端可控的输入，会作为客户端表的键。
    EventRegistry::<R>::validate_client_id(client_id).map_err(Value::String)?;

    match cmd {
        EVENT_LISTEN_CMD => {
            let name = args
                .get("event")
                .and_then(Value::as_str)
                .ok_or_else(|| Value::String("缺少 event 字段".to_string()))?;
            // `tauri::Listener::listen` 对非法事件名会 panic，必须提前拦下。
            EventRegistry::<R>::validate_event_name(name).map_err(Value::String)?;
            let target = match args.get("target") {
                Some(value) => serde_json::from_value::<EventTarget>(value.clone())
                    .map_err(|error| Value::String(format!("非法 target: {error}")))?,
                None => EventTarget::Any,
            };
            context
                .events
                .listen(client_id, name, target)
                .map(Value::from)
                .map_err(Value::String)
        }
        EVENT_UNLISTEN_CMD => {
            // 未知 id 幂等返回 null。
            if let Some(event_id) = args.get("eventId").and_then(Value::as_u64) {
                // 越界的 id 必须**直接忽略**：`as u32` 会把 2^32 截断成 0，
                // 于是退订到同一个客户端的**另一个**订阅上。
                if let Ok(subscription_id) = u32::try_from(event_id) {
                    context.events.unlisten(client_id, subscription_id);
                }
            }
            Ok(Value::Null)
        }
        // 调用方只会把事件命令传进来。
        _ => Err(Value::String(format!("不是事件命令: {cmd}"))),
    }
}

/// **兼容入口**（无请求头、参数只能是 JSON）。
///
/// ⚠️ **只在测试里使用**（`#[cfg(test)]`）：它对 `Raw` 响应做
/// `String::from_utf8_lossy`——那是**有损**的语义降级
/// （二进制响应被当成 UTF-8 文本，非法字节变成 U+FFFD）。
///
/// 生产路径走 [`invoke_with_headers`]：它保留原始字节，
/// 并由服务端包成 `{ data: <base64>, encoding: "base64" }` 信封。
#[cfg(test)]
pub(crate) async fn invoke<R: Runtime>(
    context: &BridgeContext<R>,
    cmd: &str,
    args: Value,
    client_id: &str,
) -> Result<Value, Value> {
    if cmd == EVENT_LISTEN_CMD || cmd == EVENT_UNLISTEN_CMD {
        return invoke_event_command(context, cmd, args, client_id);
    }

    match dispatch_ipc(
        context,
        cmd,
        InvokeArgs::Json(args),
        client_id,
        &HeaderMap::new(),
    )
    .await?
    {
        InvokeOutcome::Json(value) => Ok(value),
        // 兼容入口没有 `encoding` 标记，只能给出一个字符串。
        // 需要完整语义（base64 信封）请用 [`invoke_with_headers`]。
        InvokeOutcome::Raw(bytes) => Ok(Value::String(String::from_utf8_lossy(&bytes).to_string())),
    }
}

/// 执行一次来自浏览器的调用（支持原始字节参数与请求头透传）。
///
/// 事件命令仍然走桥自己的注册表（参数只能是 JSON）。
pub(crate) async fn invoke_with_headers<R: Runtime>(
    context: &BridgeContext<R>,
    cmd: &str,
    args: InvokeArgs,
    client_id: &str,
    headers: &HeaderMap,
) -> Result<InvokeOutcome, Value> {
    if cmd == EVENT_LISTEN_CMD || cmd == EVENT_UNLISTEN_CMD {
        let json = args
            .into_json()
            .ok_or_else(|| Value::String("事件命令不支持原始字节参数".to_string()))?;
        return invoke_event_command(context, cmd, json, client_id).map(InvokeOutcome::Json);
    }
    dispatch_ipc(context, cmd, args, client_id, headers).await
}

/// 在派发命令前认领参数里的 Channel。
///
/// 真实 webview 里的 Channel 消息只会投给「**认领过**」的 callback id，
/// 因此必须在命令真正执行**之前**把 id 与浏览器客户端绑定起来，
/// 否则命令返回后的推送会丢。
///
/// 同时把 id **登记到 Rust 侧的认领表**：`handle_channel_payload` 会校验
/// 「(clientId, callbackId) 是这个客户端认领过的」，
/// 否则任何能 `app.emit` 的代码都能往任意客户端队列里写任意负载。
///
/// `eval` 以闭包传入：单元测试要能观察执行了哪些脚本
/// （`tauri::test` 的 MockRuntime 不暴露 webview dispatcher，读不到 eval 记录）。
fn claim_channel_ids<E>(
    args: &InvokeArgs,
    client_id: &str,
    claims: &channel::ChannelClaims,
    eval: E,
) where
    E: FnMut(String) -> Result<(), String>,
{
    let InvokeArgs::Json(value) = args else {
        // 原始字节参数里没有 JSON 字符串，扫不出 channel id。
        return;
    };
    let ids = channel::collect_channel_ids(value);
    if ids.is_empty() {
        return;
    }
    claims.claim(client_id, &ids);
    channel::claim_channels(&ids, client_id, eval);
}

/// 合成一条 IPC 消息并投喂给应用自身的命令处理器。
async fn dispatch_ipc<R: Runtime>(
    context: &BridgeContext<R>,
    cmd: &str,
    args: InvokeArgs,
    client_id: &str,
    headers: &HeaderMap,
) -> Result<InvokeOutcome, Value> {
    let invoke_key = context
        .invoke_key
        .clone()
        .ok_or_else(|| Value::String("桥未取得 invoke_key（仅桌面 Wry 运行时可用）".to_string()))?;

    let webview = context
        .app
        .get_webview_window(&context.webview_label)
        .map(|window| window.as_ref().clone())
        .ok_or_else(|| {
            Value::String(format!(
                "webview `{}` 不可用：应用可能尚未创建窗口",
                context.webview_label
            ))
        })?;

    // 必须使用 webview 自身的 URL：Tauri 会用它判断请求是否为"本地来源"，
    // 而本地来源是自定义命令通过 ACL 检查的前提条件。
    let url = webview
        .url()
        .unwrap_or_else(|_| Url::parse("tauri://localhost").expect("常量 URL 必然可解析"));

    let (sender, receiver) = tokio::sync::oneshot::channel();

    // 先认领 Channel：必须在命令执行**之前**完成，
    // 否则命令返回之后的 Channel 推送找不到归属的客户端。
    claim_channel_ids(&args, client_id, channel::claims(), |script| {
        webview.eval(script).map_err(|error| error.to_string())
    });

    let request = InvokeRequest {
        cmd: cmd.to_string(),
        callback: CallbackFn(1),
        error: CallbackFn(2),
        url,
        body: match args {
            InvokeArgs::Json(value) => InvokeBody::Json(value),
            InvokeArgs::Raw(bytes) => InvokeBody::Raw(bytes),
        },
        headers: headers.clone(),
        invoke_key,
    };

    webview.on_message(
        request,
        Box::new(move |_webview, _cmd, response, _callback, _error| {
            let _ = sender.send(response);
        }),
    );

    match tokio::time::timeout(context.timeout, receiver).await {
        Ok(Ok(InvokeResponse::Ok(body))) => Ok(response_body_to_outcome(body)),
        Ok(Ok(InvokeResponse::Err(error))) => Err(error.0),
        Ok(Err(_)) => Err(Value::String("IPC 响应通道已关闭".to_string())),
        Err(_) => Err(Value::String(format!("命令 `{cmd}` 执行超时"))),
    }
}

/// IPC 响应体 → 调用结果。
///
/// `InvokeResponseBody::Raw` 是二进制响应，不能直接塞进 JSON：
/// 交给调用方包成 `{ data: <base64>, encoding: "base64" }` 信封。
fn response_body_to_outcome(body: InvokeResponseBody) -> InvokeOutcome {
    match body {
        InvokeResponseBody::Json(text) => {
            InvokeOutcome::Json(serde_json::from_str(&text).unwrap_or(Value::Null))
        }
        InvokeResponseBody::Raw(bytes) => InvokeOutcome::Raw(bytes),
    }
}

/// 校验浏览器透传的请求头（协议契约：非法 → 400）。
///
/// 键必须匹配 `^[A-Za-z0-9-]+$`，值不得含 CR/LF（否则可以注入响应头）。
pub(crate) fn validate_headers(headers: &HashMap<String, String>) -> Result<(), String> {
    for (name, value) in headers {
        if !is_valid_header_name(name) {
            return Err(format!("非法请求头名: {name}"));
        }
        if !is_valid_header_value(value) {
            return Err(format!("请求头 `{name}` 的值含有非法字符"));
        }
    }
    Ok(())
}

/// 把浏览器透传的请求头转成 `InvokeRequest` 需要的头表（非法项跳过）。
///
/// 这里的「跳过」是第二道防线——服务端已经用 [`validate_headers`] 拒绝过非法项，
/// 但 [`invoke_with_headers`] 也可能被其它调用方直接使用。
pub(crate) fn sanitize_headers(headers: &HashMap<String, String>) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        if !is_valid_header_name(name) || !is_valid_header_value(value) {
            log::debug!("[web-dev-bridge] 跳过非法请求头: {name}");
            continue;
        }
        match (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            (Ok(key), Ok(value)) => {
                map.insert(key, value);
            }
            _ => {
                log::debug!("[web-dev-bridge] 跳过无法解析的请求头: {name}");
            }
        }
    }
    map
}

/// 头名是否合法：`^[A-Za-z0-9-]+$`。
fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// 头值是否合法：不得含 CR/LF。
fn is_valid_header_value(value: &str) -> bool {
    !value.contains('\r') && !value.contains('\n')
}

#[cfg(test)]
mod tests {
    use super::{
        claim_channel_ids, response_body_to_outcome, sanitize_headers, validate_headers,
        BridgeContext, InvokeArgs, InvokeOutcome,
    };
    use crate::channel;
    use crate::events::EventRegistry;
    use serde_json::json;
    use std::collections::HashMap;
    use std::time::Duration;
    use tauri::ipc::InvokeResponseBody;
    use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
    use tauri::{App, Emitter};

    const EVENT_LISTEN_CMD: &str = "plugin:event|listen";
    const EVENT_UNLISTEN_CMD: &str = "plugin:event|unlisten";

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

    /// 构造只用于事件命令的上下文（事件命令不经过 IPC 合成路径）。
    fn mock_bridge_context(app: &App<MockRuntime>) -> BridgeContext<MockRuntime> {
        BridgeContext {
            app: app.handle().clone(),
            events: EventRegistry::new(app.handle().clone()),
            invoke_key: None,
            webview_label: "main".to_string(),
            timeout: Duration::from_secs(1),
            started_at: 0,
            app_id: "com.example.app".to_string(),
        }
    }

    #[tokio::test]
    async fn listen_command_returns_subscription_id_and_unlisten_is_idempotent() {
        let app = mock_app();
        let context = mock_bridge_context(&app);

        let id = super::invoke(
            &context,
            EVENT_LISTEN_CMD,
            json!({ "event": "tick" }),
            "client-a",
        )
        .await
        .expect("订阅成功");
        assert!(id.as_u64().is_some_and(|value| value >= 1));

        // 未知 id 幂等返回 null。
        let result = super::invoke(
            &context,
            EVENT_UNLISTEN_CMD,
            json!({ "event": "tick", "eventId": 9999 }),
            "client-a",
        )
        .await
        .expect("退订成功");
        assert!(result.is_null());
    }

    #[tokio::test]
    async fn listen_command_rejects_invalid_client_id() {
        let app = mock_app();
        let context = mock_bridge_context(&app);

        let result = super::invoke(
            &context,
            EVENT_LISTEN_CMD,
            json!({ "event": "tick" }),
            "非法 client",
        )
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn listen_command_rejects_unknown_target() {
        let app = mock_app();
        let context = mock_bridge_context(&app);

        let result = super::invoke(
            &context,
            EVENT_LISTEN_CMD,
            json!({ "event": "tick", "target": { "kind": "Window", "label": "不存在" } }),
            "client-a",
        )
        .await;
        assert!(result.is_err());
    }

    #[test]
    fn accepts_tauri_style_event_names() {
        assert!(EventRegistry::<MockRuntime>::validate_event_name("traffic-data").is_ok());
        assert!(EventRegistry::<MockRuntime>::validate_event_name("kernel_status_changed").is_ok());
        assert!(EventRegistry::<MockRuntime>::validate_event_name("ns:event/path").is_ok());
    }

    #[test]
    fn rejects_event_names_that_would_panic_tauri() {
        // `tauri::Listener::listen` 对非法事件名直接 panic，必须提前拦下。
        // 规则与 tauri 的 `is_event_name_valid` 对齐：**允许 Unicode** 字母数字。
        assert!(EventRegistry::<MockRuntime>::validate_event_name("").is_err());
        assert!(EventRegistry::<MockRuntime>::validate_event_name("bad name").is_err());
        assert!(EventRegistry::<MockRuntime>::validate_event_name("bad;name").is_err());
        assert!(EventRegistry::<MockRuntime>::validate_event_name("中文").is_ok());
        // 长度上限 200 字符。
        assert!(EventRegistry::<MockRuntime>::validate_event_name(&"a".repeat(200)).is_ok());
        assert!(EventRegistry::<MockRuntime>::validate_event_name(&"a".repeat(201)).is_err());
    }

    #[test]
    fn parses_json_response_body() {
        let body = InvokeResponseBody::Json("{\"ok\":true}".to_string());
        assert!(matches!(
            response_body_to_outcome(body),
            InvokeOutcome::Json(value) if value == json!({ "ok": true })
        ));
    }

    #[test]
    fn falls_back_to_null_for_invalid_json_body() {
        let body = InvokeResponseBody::Json("not json".to_string());
        assert!(matches!(
            response_body_to_outcome(body),
            InvokeOutcome::Json(value) if value.is_null()
        ));
    }

    #[test]
    fn keeps_raw_response_body_as_bytes() {
        let body = InvokeResponseBody::Raw(vec![1, 2, 3]);
        assert!(matches!(
            response_body_to_outcome(body),
            InvokeOutcome::Raw(bytes) if bytes == vec![1, 2, 3]
        ));
    }

    #[test]
    fn validates_passthrough_headers() {
        let mut headers = HashMap::new();
        headers.insert("X-Foo".to_string(), "bar".to_string());
        assert!(validate_headers(&headers).is_ok());

        headers.insert("X Bad".to_string(), "bar".to_string());
        assert!(validate_headers(&headers).is_err());

        let mut headers = HashMap::new();
        headers.insert("X-Foo".to_string(), "bar\r\nX-Evil: 1".to_string());
        assert!(validate_headers(&headers).is_err());
    }

    #[test]
    fn sanitize_headers_skips_invalid_entries() {
        let mut headers = HashMap::new();
        headers.insert("X-Good".to_string(), "value".to_string());
        headers.insert("X-Bad Name".to_string(), "value".to_string());
        headers.insert("X-Injected".to_string(), "value\r\nX-Evil: 1".to_string());

        let map = sanitize_headers(&headers);
        assert_eq!(
            map.get("x-good").and_then(|value| value.to_str().ok()),
            Some("value")
        );
        assert!(map.get("x-bad name").is_none());
        assert!(map.get("x-injected").is_none());
    }

    #[tokio::test]
    async fn unlisten_ignores_out_of_range_subscription_ids() {
        let app = mock_app();
        let context = mock_bridge_context(&app);

        let first = super::invoke(
            &context,
            EVENT_LISTEN_CMD,
            json!({ "event": "tick" }),
            "client-a",
        )
        .await
        .expect("订阅成功");
        let second = super::invoke(
            &context,
            EVENT_LISTEN_CMD,
            json!({ "event": "tick" }),
            "client-a",
        )
        .await
        .expect("订阅成功");
        let first_id = first.as_u64().expect("订阅 id");
        let second_id = second.as_u64().expect("订阅 id");
        assert_ne!(first_id, second_id);

        // 越界的 id：`as u32` 会把它截断成 `second_id`，
        // 于是误退订了**另一个**订阅。越界必须直接忽略。
        let overflow = second_id + (1u64 << 32);
        let result = super::invoke(
            &context,
            EVENT_UNLISTEN_CMD,
            json!({ "event": "tick", "eventId": overflow }),
            "client-a",
        )
        .await
        .expect("退订成功");
        assert!(result.is_null());

        // 正常退订第一个订阅后，第二个订阅仍然活着（还能收到事件）。
        super::invoke(
            &context,
            EVENT_UNLISTEN_CMD,
            json!({ "event": "tick", "eventId": first_id }),
            "client-a",
        )
        .await
        .expect("退订成功");

        app.emit("tick", json!({ "n": 1 })).expect("触发事件");
        let outcome = context.events.poll("client-a", 0).expect("轮询");
        assert_eq!(
            outcome.events.len(),
            1,
            "越界的 eventId 不应误退订同一个客户端的其它订阅"
        );
    }

    #[test]
    fn claim_channel_ids_evaluates_one_claim_script_per_channel() {
        let args = InvokeArgs::Json(json!({
            "channel": "__CHANNEL__:7",
            "other": { "nested": "__CHANNEL__:3" },
            "plain": "not-a-channel"
        }));

        let mut scripts = Vec::new();
        let claims = channel::ChannelClaims::new();
        claim_channel_ids(&args, "client-a", &claims, |script| {
            scripts.push(script);
            Ok(())
        });

        assert_eq!(scripts.len(), 2);
        assert!(scripts
            .iter()
            .all(|script| script.contains("__TAURI_DEV_BRIDGE_CLAIM__")));
        assert!(scripts.iter().any(|script| script.contains("(7,")));
        assert!(scripts.iter().any(|script| script.contains("(3,")));
        // clientId 必须以 JSON 字符串出现（不能裸拼）。
        assert!(scripts.iter().all(|script| script.contains("\"client-a\"")));
    }

    #[test]
    fn claim_channel_ids_records_the_claimed_ids() {
        // 认领必须**登记**到 Rust 侧的认领表：
        // 否则 `handle_channel_payload` 无法区分「桥自己认领过的 id」
        // 与「任何人伪造的转发事件」。
        let args = InvokeArgs::Json(json!({
            "channel": "__CHANNEL__:7",
            "other": { "nested": "__CHANNEL__:3" }
        }));

        let claims = channel::ChannelClaims::new();
        claim_channel_ids(&args, "client-a", &claims, |_script| Ok(()));

        assert!(claims.contains("client-a", 7));
        assert!(claims.contains("client-a", 3));
        // 不属于别的客户端。
        assert!(!claims.contains("client-b", 7));
    }

    #[test]
    fn claim_channel_ids_ignores_raw_arguments() {
        let args = InvokeArgs::Raw(vec![1, 2, 3]);
        let mut scripts = Vec::new();
        let claims = channel::ChannelClaims::new();
        claim_channel_ids(&args, "client-a", &claims, |script| {
            scripts.push(script);
            Ok(())
        });
        assert!(scripts.is_empty());
        assert_eq!(claims.claimed_count("client-a"), 0);
    }
}
