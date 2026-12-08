//! 把浏览器发来的 `{ cmd, args }` 还原成一条**真正的** Tauri IPC 消息，
//! 投喂给运行中应用自己的命令处理器。
//!
//! 关键点在于 [`tauri::webview::Webview::on_message`] 是公开 API，且
//! [`tauri::App::invoke_key`] 也是公开的——Tauri 官方注释里明确写了后者就是
//! "构造 `InvokeRequest` 时必须引用的 key"。因此可以在应用进程内部合成一条
//! 与 WebView 完全等价的 IPC 消息，让它走**同一套**命令分发、ACL 与错误处理。

use std::time::Duration;

use serde_json::Value;
use tauri::ipc::{CallbackFn, InvokeBody, InvokeResponse, InvokeResponseBody};
use tauri::webview::InvokeRequest;
use tauri::{AppHandle, EventTarget, Manager, Runtime};
use url::Url;

use crate::events::EventRegistry;

/// 事件插件的 listen 命令。浏览器侧的 shim 会把事件订阅转发到这里，
/// 由桥代为在 Rust 侧注册监听，再经事件队列推回浏览器。
const EVENT_LISTEN_CMD: &str = "plugin:event|listen";
/// 事件插件的 unlisten 命令。
const EVENT_UNLISTEN_CMD: &str = "plugin:event|unlisten";

/// 桥的运行时上下文。可克隆（内部全部是 `Arc` / 克隆句柄）。
///
/// 泛型化到 `R: Runtime` 是为了能用 `tauri::test` 的 `MockRuntime` 做真实的事件测试。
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
        }
    }
}

/// 执行一次来自浏览器的调用。
///
/// 返回 `Ok(value)` 表示命令成功，`Err(value)` 表示命令失败（与 Tauri IPC 的
/// 成功/失败语义一一对应）。
pub(crate) async fn invoke<R: Runtime>(
    context: &BridgeContext<R>,
    cmd: &str,
    args: Value,
    client_id: &str,
) -> Result<Value, Value> {
    // 事件命令走桥自己的注册表，必须先确认 clientId 合法：
    // 它是客户端可控的输入，会作为客户端表的键。
    if cmd == EVENT_LISTEN_CMD || cmd == EVENT_UNLISTEN_CMD {
        EventRegistry::<R>::validate_client_id(client_id).map_err(Value::String)?;
    }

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
                context.events.unlisten(client_id, event_id as u32);
            }
            Ok(Value::Null)
        }
        _ => dispatch_ipc(context, cmd, args).await,
    }
}

/// 合成一条 IPC 消息并投喂给应用自身的命令处理器。
async fn dispatch_ipc<R: Runtime>(
    context: &BridgeContext<R>,
    cmd: &str,
    args: Value,
) -> Result<Value, Value> {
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
    let request = InvokeRequest {
        cmd: cmd.to_string(),
        callback: CallbackFn(1),
        error: CallbackFn(2),
        url,
        body: InvokeBody::Json(args),
        headers: Default::default(),
        invoke_key,
    };

    webview.on_message(
        request,
        Box::new(move |_webview, _cmd, response, _callback, _error| {
            let _ = sender.send(response);
        }),
    );

    match tokio::time::timeout(context.timeout, receiver).await {
        Ok(Ok(InvokeResponse::Ok(body))) => Ok(response_body_to_value(body)),
        Ok(Ok(InvokeResponse::Err(error))) => Err(error.0),
        Ok(Err(_)) => Err(Value::String("IPC 响应通道已关闭".to_string())),
        Err(_) => Err(Value::String(format!("命令 `{cmd}` 执行超时"))),
    }
}

/// IPC 响应体 → JSON 值。
fn response_body_to_value(body: InvokeResponseBody) -> Value {
    match body {
        InvokeResponseBody::Json(text) => serde_json::from_str(&text).unwrap_or(Value::Null),
        InvokeResponseBody::Raw(bytes) => {
            Value::String(String::from_utf8_lossy(&bytes).to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{response_body_to_value, BridgeContext};
    use crate::events::EventRegistry;
    use serde_json::json;
    use std::time::Duration;
    use tauri::ipc::InvokeResponseBody;
    use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
    use tauri::App;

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
        assert_eq!(
            response_body_to_value(body),
            serde_json::json!({ "ok": true })
        );
    }

    #[test]
    fn falls_back_to_null_for_invalid_json_body() {
        let body = InvokeResponseBody::Json("not json".to_string());
        assert!(response_body_to_value(body).is_null());
    }
}
