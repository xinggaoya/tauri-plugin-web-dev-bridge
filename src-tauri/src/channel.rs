//! Channel 桥接：把 `tauri::ipc::Channel` 的消息从**真实 webview**搬回浏览器。
//!
//! ## 为什么需要这一层
//!
//! Tauri 的 `Channel` 是「Rust → 前端」的单向推送通道，前端侧的回调 id 存在于
//! **发起调用的那个上下文**里。浏览器里的回调 id 与真实 webview 里的回调 id 是两套
//! 互不相干的空间：Rust 侧收到 `__CHANNEL__:<id>` 后，会在**真实 webview**里执行
//!
//! ```text
//! window.__TAURI_INTERNALS__.runCallback(<id>, <data>)
//! ```
//!
//! 浏览器根本收不到这次调用——它只认识自己那套回调表。
//!
//! ## 桥的做法
//!
//! 1. 桥在派发命令**之前**扫描参数，收集所有 `__CHANNEL__:<u32>` 字符串里的 id，
//!    并在真实 webview 里执行认领脚本
//!    `window.__TAURI_DEV_BRIDGE_CLAIM__(<id>, "<clientId>")`；
//! 2. 真实 webview 侧的 init script 拦截了回调分发：命中已认领 id 的消息不再走本地
//!    回调表，而是通过**核心事件插件**的 `plugin:event|emit` 发成一条应用级事件
//!    `tauri-web-dev-bridge:channel-data`；
//! 3. 桥在 Rust 侧监听这条事件，把消息写进对应客户端的**事件队列**
//!    （事件名固定为 `__tauri_channel__`），浏览器轮询到后再投给本地的回调。
//!
//! 这样浏览器里的 `Channel.onmessage` 与桌面端**完全同构**。
//!
//! ## 为什么走 `plugin:event|emit` 而不是本插件自己的命令
//!
//! 本插件没有自己的 ACL 权限清单（没有 `permissions/`、也没有在 `build.rs` 里生成
//! 权限清单），因此 `plugin:web-dev-bridge|channel_data` 这类自定义命令在**带
//! capability 的宿主应用**里会被宿主的 ACL 拒绝——命令在到达插件之前就被 tauri 拦下，
//! Channel 桥接在真实应用里完全不通。
//!
//! 核心事件插件的 `emit` 属于 `core:event:default`（`core:default` 的一部分），
//! 宿主应用**零改动**即可放行；代价是宿主 capability 里需要包含 `core:event:default`。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use serde_json::{json, Value};
use tauri::{AppHandle, Listener, Runtime};

use crate::events::EventRegistry;

/// Channel id 在命令参数里的前缀。
///
/// 与 tauri 的 `tauri::ipc::channel::IPC_PAYLOAD_PREFIX` 一致（不能改：改了 Rust 侧就认不出来）。
pub(crate) const CHANNEL_ID_PREFIX: &str = "__CHANNEL__:";

/// Channel 消息在桥内使用的事件名（**推给浏览器**的那条）。
///
/// 必须能通过事件名校验（字母数字与 `-` / `/` / `:` / `_`）。
pub(crate) const CHANNEL_EVENT_NAME: &str = "__tauri_channel__";

/// 真实 webview → Rust 的转发事件名。
///
/// 真实 webview 的 init script 通过 `plugin:event|emit` 把 Channel 消息发成
/// 一条**应用级**事件，Rust 侧监听它并转写进客户端队列。
pub(crate) const CHANNEL_BRIDGE_EVENT_NAME: &str = "tauri-web-dev-bridge:channel-data";

/// 核心事件插件的 emit 命令名。
///
/// `core:event:allow-emit` 属于 `core:event:default`，宿主应用默认放行。
pub(crate) const EVENT_EMIT_COMMAND: &str = "plugin:event|emit";

/// 每个客户端最多保留多少个已认领的 callback id。
///
/// 认领表必须有界：客户端可以不断用新的 Channel 发起命令，每次都会认领新 id，
/// 不设上限的话长时间运行的进程会被撑爆。
pub(crate) const MAX_CLAIMED_CALLBACKS_PER_CLIENT: usize = 256;

/// 最多跟踪多少个客户端（超出时整体淘汰最老的客户端）。
pub(crate) const MAX_TRACKED_CLIENTS: usize = 64;

/// 认领表的状态。
#[derive(Default)]
struct ClaimsState {
    /// clientId → 已认领的 callback id（先进先出）。
    clients: HashMap<String, VecDeque<u32>>,
    /// 客户端的登记顺序（用于整体淘汰最老的客户端）。
    order: VecDeque<String>,
}

/// 有界的「已认领 callback id」表。
///
/// ## 为什么需要它
///
/// 真实 webview 里的认领表是**整个 webview 共享**的，键**只有数字 id**。
/// Rust 侧必须知道「哪些 (clientId, callbackId) 组合是桥自己认领过的」，
/// 否则任何能 `app.emit` 的代码都能伪造一条转发事件，
/// 往任意客户端的队列里写任意负载（跨客户端数据泄漏）。
///
/// ## 生命周期
///
/// 认领信息**不跟随**事件客户端的生命周期（`events.rs` 的客户端表）：
/// Channel 可以在命令返回之后继续推送消息，提前释放会让后续消息丢失。
/// 因此这里自己管有界策略：
/// - 每个客户端最多保留 [`MAX_CLAIMED_CALLBACKS_PER_CLIENT`] 个 id，超出淘汰最旧的；
/// - 最多跟踪 [`MAX_TRACKED_CLIENTS`] 个客户端，超出整体淘汰最老的客户端。
#[derive(Clone, Default)]
pub(crate) struct ChannelClaims {
    inner: Arc<Mutex<ClaimsState>>,
}

impl ChannelClaims {
    /// 创建一张空的认领表。
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, ClaimsState> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 登记一次认领（派发命令前调用）。
    ///
    /// 同一个 id 重复认领不会占用额外名额。
    pub(crate) fn claim(&self, client_id: &str, ids: &[u32]) {
        if ids.is_empty() {
            return;
        }
        let mut state = self.lock();

        // 客户端数量有界：超出时整体淘汰最老的客户端。
        if !state.clients.contains_key(client_id) {
            while state.clients.len() >= MAX_TRACKED_CLIENTS {
                let Some(oldest) = state.order.pop_front() else {
                    break;
                };
                state.clients.remove(&oldest);
            }
            state.order.push_back(client_id.to_string());
        }

        let bucket = state.clients.entry(client_id.to_string()).or_default();
        for id in ids {
            if bucket.contains(id) {
                continue;
            }
            bucket.push_back(*id);
            // 每个客户端的 id 数量有界：超出时淘汰最旧的。
            while bucket.len() > MAX_CLAIMED_CALLBACKS_PER_CLIENT {
                bucket.pop_front();
            }
        }
    }

    /// `(clientId, callbackId)` 是否是**已认领**的组合。
    pub(crate) fn contains(&self, client_id: &str, callback_id: u32) -> bool {
        let state = self.lock();
        state
            .clients
            .get(client_id)
            .is_some_and(|bucket| bucket.contains(&callback_id))
    }

    /// 某客户端当前登记的 id 数量（测试与排查用）。
    #[allow(dead_code)]
    pub(crate) fn claimed_count(&self, client_id: &str) -> usize {
        let state = self.lock();
        state.clients.get(client_id).map_or(0, VecDeque::len)
    }
}

/// 进程级的认领表（默认实例）。
static DEFAULT_CLAIMS: OnceLock<ChannelClaims> = OnceLock::new();

/// 进程级的认领表。
///
/// 真实 webview 里的认领表是**整个 webview 共享**的，
/// 因此 Rust 侧也必须是**进程级**的一份：派发命令的一方登记，
/// 收到转发事件的一方校验——两边必须看同一张表。
pub(crate) fn claims() -> &'static ChannelClaims {
    DEFAULT_CLAIMS.get_or_init(ChannelClaims::new)
}

/// 深度扫描 JSON，收集所有形如 `__CHANNEL__:<u32>` 的字符串里的 callback id。
///
/// 结果**去重**且**升序**：同一个 id 可能在参数里出现多次（例如同一个 channel
/// 传给了两个参数），但只需要认领一次。
pub(crate) fn collect_channel_ids(args: &Value) -> Vec<u32> {
    let mut ids = std::collections::BTreeSet::new();
    collect_channel_ids_into(args, &mut ids);
    ids.into_iter().collect()
}

/// 递归扫描，把找到的 channel id 塞进集合。
fn collect_channel_ids_into(value: &Value, ids: &mut std::collections::BTreeSet<u32>) {
    match value {
        Value::String(text) => {
            if let Some(id) = parse_channel_id(text) {
                ids.insert(id);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_channel_ids_into(item, ids);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                collect_channel_ids_into(item, ids);
            }
        }
        _ => {}
    }
}

/// 解析 `__CHANNEL__:<u32>` 形式的字符串。
///
/// 后缀必须**全是十进制数字**：官方前端把 channel 序列化成
/// `__CHANNEL__:<id>`（见 `@tauri-apps/api` 的 `Channel`），
/// 其它形状（`__CHANNEL__:abc`、`__CHANNEL__:`）一律不认。
fn parse_channel_id(text: &str) -> Option<u32> {
    let suffix = text.strip_prefix(CHANNEL_ID_PREFIX)?;
    if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    suffix.parse::<u32>().ok()
}

/// 生成认领脚本：`window.__TAURI_DEV_BRIDGE_CLAIM__ && window.__TAURI_DEV_BRIDGE_CLAIM__(<id>, "<clientId>")`。
///
/// `clientId` 用 **JSON 字符串**转义：它是浏览器可控的输入，直接拼进 JS 字符串
/// 会造成注入（`"; malicious(); "` 之类）。
pub(crate) fn claim_script(id: u32, client_id: &str) -> String {
    format!(
        "window.__TAURI_DEV_BRIDGE_CLAIM__ && window.__TAURI_DEV_BRIDGE_CLAIM__({id}, {});",
        json_string_literal(client_id)
    )
}

/// 把字符串编码成 JSON 字符串字面量（含两侧引号）。
fn json_string_literal(value: &str) -> String {
    // `serde_json` 对字符串的序列化不会失败。
    serde_json::to_string(value).expect("字符串的 JSON 序列化不会失败")
}

/// 认领给定的 channel id（在真实 webview 里执行认领脚本）。
///
/// `eval` 以闭包传入有两个原因：
/// - 单元测试要能观察**执行了哪些脚本**（`tauri::test` 的 MockRuntime 不暴露
///   webview dispatcher，读不到 eval 记录）；
/// - 认领失败**不能**影响命令派发，因此错误只记日志。
pub(crate) fn claim_channels<E>(ids: &[u32], client_id: &str, mut eval: E)
where
    E: FnMut(String) -> Result<(), String>,
{
    for id in ids {
        let script = claim_script(*id, client_id);
        if let Err(error) = eval(script) {
            log::warn!("[web-dev-bridge] 认领 Channel {id} 失败: {error}");
        }
    }
}

/// 生成注入真实 webview 的 init script。
///
/// 脚本本身在 [`channel_init.js`]（独立文件，便于用假 `window` 求值测试），
/// 这里只负责把它读出来。
///
/// 脚本里的命令名与事件名是**写死的字面量**（这样前端测试能直接求值**生产用的那份**
/// 脚本，而不是拼出来的副本），因此这里做一次运行期自检：
/// 两边跑偏时至少能看出日志，而不是静默丢消息。单元测试会硬断言这一点。
pub(crate) fn init_script() -> String {
    if !INIT_SCRIPT.contains(EVENT_EMIT_COMMAND) || !INIT_SCRIPT.contains(CHANNEL_BRIDGE_EVENT_NAME)
    {
        log::error!(
            "[web-dev-bridge] init script 与 Rust 侧常量不一致（{EVENT_EMIT_COMMAND} / \
             {CHANNEL_BRIDGE_EVENT_NAME}），Channel 桥接不可用"
        );
    }
    INIT_SCRIPT.to_string()
}

/// 注入真实 webview 的脚本。
const INIT_SCRIPT: &str = include_str!("channel_init.js");

/// 一条 Channel 消息（来自真实 webview 的事件负载）。
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChannelMessage {
    /// 目标浏览器客户端。
    client_id: String,
    /// 真实 webview 里的 callback id。
    ///
    /// 先按 `i64` 收，再自己转 `u32`——这样越界时能给出**带字段名**的错误。
    callback_id: i64,
    /// 消息负载（JSON 值；`encoding` 为 `base64` 时是 base64 字符串）。
    data: Value,
    /// 顶层负载的编码方式（目前只有 `base64`）。
    #[serde(default)]
    encoding: Option<String>,
    /// 对象里逐字段的 base64 二进制（键 → base64 字符串）。
    #[serde(default)]
    raw: Option<Value>,
}

/// 处理一条 Channel 消息：写进目标客户端的队列。
///
/// 这是转发链路的**核心逻辑**（与 IPC 无关），单独拆出来是为了能直接单测。
///
/// `payload` 按**所有权**取入：解析后直接用，不必再克隆一份。
pub(crate) fn handle_channel_payload<R: Runtime>(
    registry: &EventRegistry<R>,
    claims: &ChannelClaims,
    payload: Value,
) -> Result<(), String> {
    let message: ChannelMessage = serde_json::from_value(payload)
        .map_err(|error| format!("Channel 消息参数非法: {error}"))?;

    // clientId 是客户端可控的输入，会作为客户端表的键。
    EventRegistry::<R>::validate_client_id(&message.client_id)?;

    let callback_id = u32::try_from(message.callback_id)
        .map_err(|_| format!("callbackId 越界: {}", message.callback_id))?;

    // 只接受**该客户端已认领**的 callback id。
    //
    // 转发事件是**应用级**的：任何能 `app.emit` 的代码都能发一条，
    // 不校验的话就能往任意客户端的队列里写任意负载。
    if !claims.contains(&message.client_id, callback_id) {
        log::debug!(
            "[web-dev-bridge] 丢弃未认领的 Channel 消息: client={} callback={}",
            message.client_id,
            callback_id
        );
        return Ok(());
    }

    let mut event_payload = json!({
        "clientId": message.client_id,
        "callbackId": callback_id,
    });
    // `encoding` 只在传入时出现。
    if let Some(encoding) = message.encoding {
        if encoding != "base64" {
            return Err(format!("Channel 消息不支持的 encoding: {encoding}"));
        }
        if !message.data.is_string() {
            return Err("Channel 消息的 base64 负载必须是字符串".to_string());
        }
        event_payload["encoding"] = Value::String(encoding);
    }
    // `raw` 里的每个值都必须是 base64 字符串（前端据此还原成 `ArrayBuffer`）。
    if let Some(raw) = message.raw {
        let map = raw
            .as_object()
            .ok_or_else(|| "Channel 消息的 raw 必须是对象".to_string())?;
        for (key, value) in map {
            if !value.is_string() {
                return Err(format!("Channel 消息的 raw.{key} 必须是 base64 字符串"));
            }
        }
        event_payload["raw"] = raw;
    }
    // `data` 直接搬过去（`message` 是自有值，不必再克隆一份）。
    event_payload["data"] = message.data;

    registry.enqueue(&message.client_id, CHANNEL_EVENT_NAME, event_payload);
    Ok(())
}

/// 处理一条**事件负载**（JSON 字符串）形式的 Channel 消息。
pub(crate) fn handle_channel_message<R: Runtime>(
    registry: &EventRegistry<R>,
    claims: &ChannelClaims,
    payload: &str,
) -> Result<(), String> {
    let value: Value = serde_json::from_str(payload)
        .map_err(|error| format!("Channel 消息不是合法 JSON: {error}"))?;
    handle_channel_payload(registry, claims, value)
}

/// 注册 Rust 侧的 Channel 转发监听器。
///
/// 监听目标是**应用级**（`EventTarget::App`）：`plugin:event|emit` 是全局 emit，
/// 任何目标都能收到，因此不需要指定窗口/视图。
///
/// 返回监听 id（调用方一般不需要用它）。
pub(crate) fn register_channel_listener<R: Runtime>(
    app: &AppHandle<R>,
    registry: EventRegistry<R>,
    claims: &ChannelClaims,
) -> u32 {
    let claims = claims.clone();
    app.listen(CHANNEL_BRIDGE_EVENT_NAME, move |event| {
        if let Err(error) = handle_channel_message(&registry, &claims, event.payload()) {
            // 非法消息只丢弃并记日志：不能影响应用本身。
            log::warn!("[web-dev-bridge] 丢弃非法 Channel 消息: {error}");
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{
        claim_channels, claim_script, collect_channel_ids, handle_channel_message,
        handle_channel_payload, init_script, register_channel_listener, ChannelClaims,
        CHANNEL_BRIDGE_EVENT_NAME, CHANNEL_EVENT_NAME, CHANNEL_ID_PREFIX, EVENT_EMIT_COMMAND,
        MAX_CLAIMED_CALLBACKS_PER_CLIENT, MAX_TRACKED_CLIENTS,
    };
    use crate::events::EventRegistry;
    use serde_json::json;
    use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
    use tauri::{App, Emitter};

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

    fn mock_registry(app: &App<MockRuntime>) -> EventRegistry<MockRuntime> {
        EventRegistry::new(app.handle().clone())
    }

    /// 构造一张认领表（已认领给定的 id）。
    fn claims_for(client_id: &str, ids: &[u32]) -> ChannelClaims {
        let claims = ChannelClaims::new();
        claims.claim(client_id, ids);
        claims
    }

    #[test]
    fn collect_channel_ids_finds_top_level_and_nested_ids() {
        let args = json!({
            "top": "__CHANNEL__:7",
            "nested": { "deep": ["__CHANNEL__:3", { "inner": "__CHANNEL__:11" }] }
        });
        assert_eq!(collect_channel_ids(&args), vec![3, 7, 11]);
    }

    #[test]
    fn collect_channel_ids_ignores_invalid_channel_strings() {
        let args = json!({
            "a": "__CHANNEL__:abc",
            "b": "__CHANNEL__:",
            "c": "channel:7",
            "d": "__CHANNEL__:7x",
            "e": "__CHANNEL__:-1",
            "f": "__CHANNEL__:4294967296",
            "g": 42,
            "h": null,
            "i": true
        });
        assert!(collect_channel_ids(&args).is_empty());
    }

    #[test]
    fn collect_channel_ids_deduplicates_and_sorts() {
        let args = json!([
            "__CHANNEL__:9",
            "__CHANNEL__:2",
            "__CHANNEL__:9",
            { "k": "__CHANNEL__:2" }
        ]);
        assert_eq!(collect_channel_ids(&args), vec![2, 9]);
    }

    #[test]
    fn collect_channel_ids_returns_empty_for_empty_args() {
        assert!(collect_channel_ids(&json!({})).is_empty());
        assert!(collect_channel_ids(&json!(null)).is_empty());
        assert!(collect_channel_ids(&json!([])).is_empty());
    }

    #[test]
    fn channel_id_prefix_matches_tauri() {
        // 与 `tauri::ipc::channel::IPC_PAYLOAD_PREFIX` 一致，改了 Rust 侧就认不出来。
        assert_eq!(CHANNEL_ID_PREFIX, "__CHANNEL__:");
    }

    #[test]
    fn init_script_contains_the_claim_hook_and_the_emit_command() {
        let script = init_script();
        assert!(
            script.contains("__TAURI_DEV_BRIDGE_CLAIM__"),
            "缺少认领入口"
        );
        assert!(script.contains("callbacks.get"), "缺少回调表拦截");
        assert!(script.contains("base64"), "缺少 base64 编码分支");
        assert!(script.contains("raw"), "缺少 raw 分支");
    }

    #[test]
    fn init_script_uses_the_same_names_as_the_rust_side() {
        // init script 里的命令名与事件名必须与 Rust 侧常量一致，
        // 否则真实 webview 发出来的事件没人监听。
        let script = init_script();
        assert!(
            script.contains(EVENT_EMIT_COMMAND),
            "init script 缺少 emit 命令名 {EVENT_EMIT_COMMAND}"
        );
        assert!(
            script.contains(CHANNEL_BRIDGE_EVENT_NAME),
            "init script 缺少转发事件名 {CHANNEL_BRIDGE_EVENT_NAME}"
        );
    }

    #[test]
    fn channel_event_names_are_valid() {
        assert!(EventRegistry::<MockRuntime>::validate_event_name(CHANNEL_EVENT_NAME).is_ok());
        assert!(
            EventRegistry::<MockRuntime>::validate_event_name(CHANNEL_BRIDGE_EVENT_NAME).is_ok()
        );
    }

    #[test]
    fn claim_script_escapes_the_client_id_as_a_json_string() {
        let client_id = "cl\"ient\\with\nspecial";
        let script = claim_script(7, client_id);

        let prefix = "window.__TAURI_DEV_BRIDGE_CLAIM__ && window.__TAURI_DEV_BRIDGE_CLAIM__(";
        let rest = script
            .strip_prefix(prefix)
            .expect("认领脚本前缀不对")
            .strip_suffix(");")
            .expect("认领脚本后缀不对");
        let (id, literal) = rest.split_once(", ").expect("认领脚本缺少分隔符");
        assert_eq!(id, "7");

        // 转义后的字面量必须能被 JSON 解析回原值。
        let parsed: String =
            serde_json::from_str(literal).expect("认领脚本里的 clientId 必须是合法 JSON 字符串");
        assert_eq!(parsed, client_id);
    }

    #[test]
    fn claim_channels_evaluates_one_script_per_id() {
        let mut scripts = Vec::new();
        claim_channels(&[3, 7], "client-a", |script| {
            scripts.push(script);
            Ok(())
        });
        assert_eq!(scripts.len(), 2);
        assert!(scripts[0].contains("__TAURI_DEV_BRIDGE_CLAIM__"));
        assert!(scripts[0].contains("(3,"));
        assert!(scripts[1].contains("(7,"));
    }

    #[test]
    fn claim_channels_survives_eval_failures() {
        // 认领失败只记日志，不能影响命令派发。
        let mut attempts = 0;
        claim_channels(&[1, 2], "client-a", |_script| {
            attempts += 1;
            Err("boom".to_string())
        });
        assert_eq!(attempts, 2);
    }

    #[test]
    fn channel_payload_is_enqueued_for_the_client() {
        let app = mock_app();
        let registry = mock_registry(&app);

        handle_channel_payload(
            &registry,
            &claims_for("client-a", &[7]),
            json!({ "clientId": "client-a", "callbackId": 7, "data": { "progress": 42 } }),
        )
        .expect("应当成功");

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.events[0].event, CHANNEL_EVENT_NAME);
        assert_eq!(
            outcome.events[0].payload,
            json!({ "clientId": "client-a", "callbackId": 7, "data": { "progress": 42 } })
        );
    }

    #[test]
    fn channel_payload_keeps_base64_encoding() {
        let app = mock_app();
        let registry = mock_registry(&app);

        handle_channel_payload(
            &registry,
            &claims_for("client-a", &[3]),
            json!({
                "clientId": "client-a",
                "callbackId": 3,
                "data": "aGVsbG8=",
                "encoding": "base64"
            }),
        )
        .expect("应当成功");

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(
            outcome.events[0].payload,
            json!({
                "clientId": "client-a",
                "callbackId": 3,
                "data": "aGVsbG8=",
                "encoding": "base64"
            })
        );
    }

    #[test]
    fn channel_payload_keeps_raw_binary_fields() {
        let app = mock_app();
        let registry = mock_registry(&app);

        // 对象里的二进制字段：init script 把它们转成 base64 放进 `raw`，
        // `data` 只保留其余的 JSON 字段。
        handle_channel_payload(
            &registry,
            &claims_for("client-a", &[5]),
            json!({
                "clientId": "client-a",
                "callbackId": 5,
                "data": { "index": 0 },
                "raw": { "message": "AQID" }
            }),
        )
        .expect("应当成功");

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(
            outcome.events[0].payload,
            json!({
                "clientId": "client-a",
                "callbackId": 5,
                "data": { "index": 0 },
                "raw": { "message": "AQID" }
            })
        );
    }

    #[test]
    fn channel_payload_rejects_invalid_client_id() {
        let app = mock_app();
        let registry = mock_registry(&app);

        let error = handle_channel_payload(
            &registry,
            &claims_for("client-a", &[1]),
            json!({ "clientId": "非法 client", "callbackId": 1, "data": null }),
        )
        .expect_err("非法 clientId 应当失败");
        assert!(error.contains("clientId"));
    }

    #[test]
    fn channel_payload_rejects_out_of_range_callback_id() {
        let app = mock_app();
        let registry = mock_registry(&app);

        let error = handle_channel_payload(
            &registry,
            &claims_for("client-a", &[1]),
            json!({ "clientId": "client-a", "callbackId": 4294967296u64, "data": null }),
        )
        .expect_err("越界的 callbackId 应当失败");
        assert!(error.contains("callbackId"));
    }

    #[test]
    fn channel_payload_rejects_unknown_encoding() {
        let app = mock_app();
        let registry = mock_registry(&app);

        let error = handle_channel_payload(
            &registry,
            &claims_for("client-a", &[1]),
            json!({
                "clientId": "client-a",
                "callbackId": 1,
                "data": "aGVsbG8=",
                "encoding": "rot13"
            }),
        )
        .expect_err("未知 encoding 应当失败");
        assert!(error.contains("encoding"));
    }

    #[test]
    fn channel_payload_rejects_non_string_raw_values() {
        let app = mock_app();
        let registry = mock_registry(&app);

        let error = handle_channel_payload(
            &registry,
            &claims_for("client-a", &[1]),
            json!({
                "clientId": "client-a",
                "callbackId": 1,
                "data": { "index": 0 },
                "raw": { "message": 42 }
            }),
        )
        .expect_err("raw 里必须是字符串");
        assert!(error.contains("raw"));
    }

    #[test]
    fn channel_message_rejects_invalid_json() {
        let app = mock_app();
        let registry = mock_registry(&app);

        let error = handle_channel_message(&registry, &ChannelClaims::new(), "not json")
            .expect_err("非法 JSON 应当失败");
        assert!(error.contains("JSON"));
    }

    #[test]
    fn emitted_channel_event_reaches_the_client_queue() {
        // 端到端：真实 webview 通过 `plugin:event|emit` 发出的应用级事件，
        // 应当被 Rust 侧监听器接住并写进客户端队列。
        let app = mock_app();
        let registry = mock_registry(&app);
        let claims = claims_for("client-a", &[7]);
        register_channel_listener(app.handle(), registry.clone(), &claims);

        app.emit(
            CHANNEL_BRIDGE_EVENT_NAME,
            json!({ "clientId": "client-a", "callbackId": 7, "data": { "progress": 42 } }),
        )
        .expect("触发事件");

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.events[0].event, CHANNEL_EVENT_NAME);
        assert_eq!(
            outcome.events[0].payload,
            json!({ "clientId": "client-a", "callbackId": 7, "data": { "progress": 42 } })
        );
    }

    #[test]
    fn emitted_channel_event_with_invalid_payload_is_dropped() {
        let app = mock_app();
        let registry = mock_registry(&app);
        let claims = claims_for("client-a", &[7]);
        register_channel_listener(app.handle(), registry.clone(), &claims);

        app.emit(
            CHANNEL_BRIDGE_EVENT_NAME,
            json!({ "clientId": "非法 client", "callbackId": 7, "data": null }),
        )
        .expect("触发事件");

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert!(outcome.events.is_empty(), "非法消息不应入队");
    }

    #[test]
    fn emitted_channel_event_for_unclaimed_callback_is_dropped() {
        // 转发事件是应用级的：任何能 `app.emit` 的代码都能发一条。
        // 未认领的 (clientId, callbackId) 必须丢弃。
        let app = mock_app();
        let registry = mock_registry(&app);
        let claims = claims_for("client-a", &[7]);
        register_channel_listener(app.handle(), registry.clone(), &claims);

        app.emit(
            CHANNEL_BRIDGE_EVENT_NAME,
            json!({ "clientId": "client-a", "callbackId": 999, "data": { "evil": true } }),
        )
        .expect("触发事件");

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert!(outcome.events.is_empty(), "未认领的消息不应入队");
    }

    // ---- 认领表 ----

    #[test]
    fn claimed_callbacks_are_recorded_per_client() {
        let claims = ChannelClaims::new();
        claims.claim("client-a", &[1, 2]);

        assert!(claims.contains("client-a", 1));
        assert!(claims.contains("client-a", 2));
        // 别的客户端没认领过。
        assert!(!claims.contains("client-b", 1));
        assert_eq!(claims.claimed_count("client-a"), 2);
        assert_eq!(claims.claimed_count("client-b"), 0);
    }

    #[test]
    fn claiming_the_same_id_twice_does_not_duplicate_it() {
        let claims = ChannelClaims::new();
        claims.claim("client-a", &[7]);
        claims.claim("client-a", &[7]);

        assert_eq!(claims.claimed_count("client-a"), 1);
        assert!(claims.contains("client-a", 7));
    }

    #[test]
    fn claimed_callbacks_are_bounded_per_client() {
        let claims = ChannelClaims::new();
        let ids: Vec<u32> = (1..=300).collect();
        claims.claim("client-a", &ids);

        assert_eq!(
            claims.claimed_count("client-a"),
            MAX_CLAIMED_CALLBACKS_PER_CLIENT
        );
        // 超出上限时淘汰**最旧**的。
        assert!(!claims.contains("client-a", 1));
        assert!(claims.contains("client-a", 300));
    }

    #[test]
    fn claimed_callbacks_are_bounded_across_clients() {
        let claims = ChannelClaims::new();
        for index in 0..(MAX_TRACKED_CLIENTS + 10) {
            claims.claim(&format!("client-{index}"), &[index as u32 + 1]);
        }

        // 最老的客户端被整体淘汰（每来一个新客户端就淘汰一个）。
        assert!(!claims.contains("client-0", 1));
        assert!(!claims.contains("client-1", 2));
        // 剩下的最老的一个还在。
        assert!(claims.contains("client-11", 12));
        // 最新的客户端还在。
        let newest = format!("client-{}", MAX_TRACKED_CLIENTS + 9);
        assert!(claims.contains(&newest, MAX_TRACKED_CLIENTS as u32 + 10));
    }

    #[test]
    fn channel_payload_for_unclaimed_callback_is_dropped() {
        let app = mock_app();
        let registry = mock_registry(&app);
        let claims = ChannelClaims::new();

        handle_channel_payload(
            &registry,
            &claims,
            json!({ "clientId": "client-a", "callbackId": 7, "data": { "progress": 42 } }),
        )
        .expect("未认领的消息应当被丢弃而不是报错");

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert!(outcome.events.is_empty(), "未认领的消息不应入队");
    }

    #[test]
    fn channel_payload_claimed_by_another_client_is_dropped() {
        let app = mock_app();
        let registry = mock_registry(&app);
        // id 7 是 client-a 认领的。
        let claims = claims_for("client-a", &[7]);

        handle_channel_payload(
            &registry,
            &claims,
            json!({ "clientId": "client-b", "callbackId": 7, "data": { "progress": 42 } }),
        )
        .expect("未认领的组合应当被丢弃而不是报错");

        let outcome = registry.poll("client-b", 0).expect("轮询");
        assert!(outcome.events.is_empty(), "别人的 id 不应入队");
    }
}
