//! 事件注册表：把应用 `emit` 出来的事件转发给浏览器。
//!
//! 浏览器的 `listen()` 会被 shim 转成 `plugin:event|listen` 调用，桥在这里用
//! [`tauri::Listener`] 在 **Rust 侧**注册真实监听；事件触发时进入该客户端的**队列**。
//!
//! ## 为什么按客户端隔离
//!
//! 每个浏览器标签页（含自动化测试里的多个上下文）是一个独立的 *client*，
//! 各自持有一组 Rust 监听器与一条事件队列。
//! 如果所有客户端共用一条队列，一个事件会被推送 N 次（N = 监听者数量），
//! 浏览器侧就会收到重复事件。
//!
//! ## 订阅目标 → Rust 监听目标
//!
//! Rust 侧的 [`tauri::Listener`] 只能注册到**具体**目标上（`App` / 某个窗口 / 某个视图），
//! 没有「任意目标」的公开入口。因此浏览器侧的订阅目标要展开成若干具体目标：
//!
//! | 浏览器侧目标 | 展开成的 Rust 监听目标 |
//! | --- | --- |
//! | `Any` | `App` + 每个视图窗口的 `Window` / `Webview` / `WebviewWindow`（新建的再补齐） |
//! | `App` | `App` |
//! | `Window{label}` | `Window{label}`（按**承载窗口**的 label 解析） |
//! | `Webview{label}` | `Webview{label}`（按**视图**的 label 解析） |
//! | `WebviewWindow{label}` | `WebviewWindow{label}` |
//! | `AnyLabel{label}` | 匹配该标签的条目的全部可用目标 |
//!
//! 展开后的多个监听器会被**同一次 emit** 同时命中，桥按 payload 身份去重，
//! 保证一条事件只入队一次（见 [`Delivery::deliver`]）。
//!
//! `Any` 的语义是「全收」：除了订阅当下已有的窗口/视图，还要覆盖**之后**新建的，
//! 因此注册表会监听 tauri 的 `tauri://window-created` / `tauri://webview-created`，
//! 收到后重新扫描并补齐缺失标签的监听器。
//!
//! 解析用的是**稳定** API（`Manager::get_webview_window` / `Manager::webview_windows`）；
//! tauri 只在 `unstable` 特性下公开 `Manager::get_window` / `Manager::get_webview`，
//! 因此**独立**窗口（非视图窗口）与**子**视图解析不到，会返回明确的错误。
//!
//! ## 为什么用「队列 + 游标」而不是长连接
//!
//! 浏览器自动化工具（Playwright / CDP 生态）普遍用 *networkidle* 判定页面就绪，
//! 而 **SSE / WebSocket 这类长连接会让 networkidle 永远无法达成**——
//! `agent-browser open` 之类的命令会一直挂起。
//!
//! 因此事件通道采用**短轮询**：客户端带游标来取，取完立即返回，
//! 两次轮询之间存在空闲窗口，networkidle 可以正常达成。

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Event, EventTarget, Listener, Manager, Runtime, WebviewWindow};

/// 事件名长度上限（字符数）。与协议契约一致。
pub(crate) const MAX_EVENT_NAME_LEN: usize = 200;

/// `clientId` 长度上限（字符数）。与协议契约一致。
pub(crate) const MAX_CLIENT_ID_LEN: usize = 64;

/// 客户端正处于 SSE 流模式时的错误文案（**线路契约**，逐字固定）。
///
/// 事件层（[`EventRegistry::poll`]）与 HTTP 层（`server.rs` 的 409 响应）必须用
/// **同一个**常量：文案一旦分叉，409 就会静默退化成 400，
/// 前端的「409 → 停止轮询」就变成了无限轮询。
pub(crate) const STREAMING_ERROR: &str = "client is streaming";

/// 客户端空闲多久后被清扫淘汰（默认）。
const DEFAULT_CLIENT_TTL: Duration = Duration::from_secs(300);

/// 清扫节流间隔（默认）：清扫最多每 30s 触发一次。
const DEFAULT_SWEEP_INTERVAL: Duration = Duration::from_secs(30);

/// 同时存在的客户端上限（默认）。
const DEFAULT_MAX_CLIENTS: usize = 64;

/// 单客户端事件队列容量（默认）。溢出时丢最旧的。
const DEFAULT_QUEUE_CAPACITY: usize = 1024;

/// tauri 在**窗口**创建后广播的事件名。
///
/// 桥监听它，好给已经建立的 `Any` 订阅补上新窗口的监听器。
const WINDOW_CREATED_EVENT: &str = "tauri://window-created";

/// tauri 在**视图（webview）**创建后广播的事件名。
const WEBVIEW_CREATED_EVENT: &str = "tauri://webview-created";

/// 毫秒级单调时钟。
///
/// 抽成 trait 是为了让测试能注入**可控时间**：客户端 TTL 与清扫节流都依赖时钟，
/// 测试里既不该真的等待，也不该依赖 `#[cfg(test)]` 专用入口。
pub(crate) trait Clock: Send + Sync {
    /// 当前时间（毫秒，单调递增）。
    fn now_millis(&self) -> u64;
}

/// 生产环境时钟：基于 [`std::time::Instant`]，单调、不受系统时间调整影响。
struct MonotonicClock {
    base: Instant,
}

impl MonotonicClock {
    fn new() -> Self {
        Self {
            base: Instant::now(),
        }
    }
}

impl Clock for MonotonicClock {
    fn now_millis(&self) -> u64 {
        self.base.elapsed().as_millis() as u64
    }
}

/// 客户端生命周期的可调参数。
///
/// 全部做成可注入，测试才能用「短 TTL + 小容量」把淘汰与溢出路径钉死，
/// 而不必在生产路径上真的等待。
#[derive(Debug, Clone)]
pub(crate) struct ClientOptions {
    /// 客户端空闲（未轮询）多久后被清扫淘汰。
    pub ttl: Duration,
    /// 清扫的节流间隔。
    pub sweep_interval: Duration,
    /// 同时存在的客户端上限，超出时淘汰最久未轮询的那个。
    pub max_clients: usize,
    /// 单客户端事件队列容量，溢出时丢最旧的事件。
    pub queue_capacity: usize,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            ttl: DEFAULT_CLIENT_TTL,
            sweep_interval: DEFAULT_SWEEP_INTERVAL,
            max_clients: DEFAULT_MAX_CLIENTS,
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
        }
    }
}

/// 一条待转发的事件。
#[derive(Debug, Clone, Serialize)]
pub(crate) struct BridgeEvent {
    /// 队列中的序号（客户端用游标来去重）。
    pub seq: u64,
    /// 事件名。
    pub event: String,
    /// 事件负载（已是 JSON 值，浏览器侧直接拿到对象而非字符串）。
    pub payload: serde_json::Value,
}

/// 一次轮询的结果。
#[derive(Debug, Clone)]
pub(crate) struct PollOutcome {
    /// 本次投递的事件（`seq` 均大于请求的游标）。
    pub events: Vec<BridgeEvent>,
    /// 客户端当前的游标（已分配的最大序号）。
    pub cursor: u64,
    /// 自上次成功轮询以来因队列溢出被丢弃的事件数。
    pub dropped: u64,
}

/// 客户端的取数模式：短轮询或 SSE 流。二者互斥。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientMode {
    /// 短轮询（`GET /events`）。
    Poll,
    /// SSE 流（`GET /events/stream`）。
    Stream,
}

/// 一条订阅：浏览器侧一次 `listen` 对应一条。
struct Subscription {
    /// 事件名。
    name: String,
    /// 实际注册的 Rust 监听目标。
    ///
    /// `Any` / `AnyLabel` 会展开成多个具体目标（app / window / webview / webviewWindow），
    /// 因为 Rust 侧的 `Listener` 只能注册到具体目标上。
    listener_targets: Vec<EventTarget>,
    /// 是否是 `Any` 订阅。
    ///
    /// `Any` 的语义是「全收」：除了订阅当下已有的窗口/视图，还要覆盖**之后**新建的，
    /// 因此需要在窗口/视图创建时补齐监听器。
    is_any: bool,
}

/// 一个 Rust 侧监听器的引用计数。
struct ListenerRef {
    /// tauri 侧的监听 id（`app.unlisten` 用）。
    rust_event_id: u32,
    /// 引用计数：归零时才真正 `app.unlisten`。
    refcount: u32,
}

/// 一次投递的标记，用来识别「同一次 emit 的重复投递」。
struct DeliveryMark {
    /// 事件名。
    name: String,
    /// 持有这次投递的 `Event`——**只为延长 payload 的生命周期**。
    ///
    /// tauri 在一次 emit 里给所有监听器派发**同一个** `Arc<str>`；
    /// 只要还持有它，后续 emit 的 payload 就不可能复用同一块内存，
    /// 于是「payload 首地址相同」就等价于「来自同一次 emit」。
    _event: Event,
    /// payload 的首地址。
    payload_ptr: usize,
    /// payload 长度（额外保险）。
    payload_len: usize,
}

/// 去重标记的容量上限（保留最近若干次投递）。
///
/// ## 为什么不能只记住「上一次」
///
/// 一次 emit 会命中同一条订阅展开出的**多个** Rust 监听器（`Any` 展开成
/// 每个窗口 3 个目标），这些投递是**连续**的，只记住最后一条就能判重。
/// 但两次 emit **交错**时就不行了：
///
/// ```text
/// A1(tick, P1) → B1(data, P2) → A2(tick, P1)
/// ```
///
/// `A1` 记下的标记被 `B1` 覆盖，`A2` 判重失败 → 同一条 `tick` 入队两次，
/// 浏览器侧的回调被调用两次。因此这里保留**最近若干条**标记，
/// 判重时查「集合里是否存在」而不是「只看最后一条」。
///
/// ## 上限怎么取
///
/// 交错窗口的上限取决于「同一次 emit 里有多少个投递被别的 emit 插进来」，
/// 实际就是单个客户端在一次 emit 中命中的监听器数量（`Any` 展开成
/// 每个窗口 3 个目标）。取 16 足以覆盖常见规模（十几个窗口以内），
/// 同时把常驻引用控制住——每条标记持有一个 `Arc<str>`（payload），
/// 16 条就是最多 16 个 payload 留在内存里。
///
/// 淘汰策略是 **FIFO**：超过上限就丢最老的一条。丢掉的标记对应的 payload
/// 内存可能被后续 emit 复用，但那条标记已经不在集合里，
/// 因此不会造成误判（只会让那次投递不再被去重，即宁可多入队一次也不漏事件）。
const DELIVERY_MARK_CAPACITY: usize = 16;

/// 单个客户端的状态。
struct ClientState {
    /// 待投递的事件队列。
    queue: VecDeque<BridgeEvent>,
    /// 已分配的最大序号。
    cursor: u64,
    /// 自上次成功轮询以来被丢弃的事件数。
    dropped_since_poll: u64,
    /// 最近一次轮询的时间（毫秒）。
    last_seen_ms: u64,
    /// 取数模式。
    mode: Option<ClientMode>,
    /// 桥内订阅 id → 订阅。
    subscriptions: HashMap<u32, Subscription>,
    /// (事件名, Rust 监听目标) → 监听器引用计数。
    listeners: HashMap<(String, EventTarget), ListenerRef>,
    /// 最近若干次投递的标记（去重用）。
    ///
    /// 容量上限见 [`DELIVERY_MARK_CAPACITY`]：只记住最后一条会让**交错**的
    /// 两次 emit 把同一条事件入队两次。
    delivery_marks: VecDeque<DeliveryMark>,
}

impl ClientState {
    fn new(now_ms: u64) -> Self {
        Self {
            queue: VecDeque::new(),
            cursor: 0,
            dropped_since_poll: 0,
            last_seen_ms: now_ms,
            mode: None,
            subscriptions: HashMap::new(),
            listeners: HashMap::new(),
            delivery_marks: VecDeque::new(),
        }
    }

    /// 把一条事件压入队列，溢出时丢最旧的并累计丢弃数。
    fn push_event(&mut self, name: String, payload: serde_json::Value, capacity: usize) {
        self.cursor += 1;
        let seq = self.cursor;
        self.queue.push_back(BridgeEvent {
            seq,
            event: name,
            payload,
        });
        while self.queue.len() > capacity {
            self.queue.pop_front();
            self.dropped_since_poll += 1;
        }
    }

    /// 取走自 `since` 之后的事件，并把已投递的事件从队列里移除。
    fn take_events(&mut self, since: u64) -> PollOutcome {
        let events: Vec<BridgeEvent> = self
            .queue
            .iter()
            .filter(|event| event.seq > since)
            .cloned()
            .collect();

        // 清理**本次投递到的**那批事件，避免队列无限增长。
        //
        // ⚠️ 必须按「本次投递到的最大 seq」清理，**不能**按 `since` 清理：
        // 按 `since` 清理会把本次刚投递出去的事件**留在队列里**，
        // 于是下一次溢出时最先被挤掉的就是**已投递**的事件，
        // `dropped_since_poll` 于是无差别 +1——前端会收到「假的丢事件告警」，
        // 而真实丢失反而被掩盖（1024 的待投递容量被上一批事件占着）。
        let delivered_to = events.last().map(|event| event.seq).unwrap_or(since);
        while let Some(front) = self.queue.front() {
            if front.seq > delivered_to {
                break;
            }
            self.queue.pop_front();
        }

        let dropped = self.dropped_since_poll;
        self.dropped_since_poll = 0;

        PollOutcome {
            events,
            cursor: self.cursor,
            dropped,
        }
    }
}

/// 注册表内部状态。
struct RegistryState {
    /// 客户端 id → 客户端状态。
    clients: HashMap<String, ClientState>,
    /// 上次清扫的时间（毫秒），用于节流。
    last_sweep_ms: u64,
}

/// 事件投递用的共享状态。
///
/// 单独抽出来是为了让 Rust 监听回调只持有它——回调不需要 `AppHandle`，
/// 这样「App → 监听回调 → 注册表」的引用环不会出现。
struct Delivery {
    state: Mutex<RegistryState>,
    options: ClientOptions,
}

impl Delivery {
    /// 事件到达：入队到对应客户端。
    ///
    /// 同一次 emit 可能触发同一客户端的**多个** Rust 监听器
    /// （`Any` / `AnyLabel` 展开、或同名事件订阅了不同目标），此时只入队一次，
    /// 否则浏览器侧会收到重复事件。
    ///
    /// 判重看的是**最近若干次**投递的标记集合，而不是只看最后一次：
    /// 两次 emit 交错时（A1 → B1 → A2），只看最后一次会让 A2 判重失败。
    /// 详见 [`DELIVERY_MARK_CAPACITY`]。
    fn deliver(&self, client_id: &str, name: &str, event: Event) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(client) = state.clients.get_mut(client_id) else {
            // 客户端已被淘汰：它的 Rust 监听器可能还没来得及移除，事件直接丢弃。
            return;
        };

        let payload_ptr = event.payload().as_ptr() as usize;
        let payload_len = event.payload().len();
        if client.delivery_marks.iter().any(|mark| {
            mark.name == name && mark.payload_ptr == payload_ptr && mark.payload_len == payload_len
        }) {
            // 同一次 emit 的重复投递（命中了多个展开目标）。
            return;
        }

        // 先记下标记再入队：持有 `Event` 才能保证 payload 的内存不被回收，
        // 从而让「首地址相同」可靠地等价于「同一次 emit」。
        client.delivery_marks.push_back(DeliveryMark {
            name: name.to_string(),
            _event: event.clone(),
            payload_ptr,
            payload_len,
        });
        // 超出容量时丢最老的一条（FIFO）。
        while client.delivery_marks.len() > DELIVERY_MARK_CAPACITY {
            client.delivery_marks.pop_front();
        }

        let payload = serde_json::from_str::<serde_json::Value>(event.payload())
            .unwrap_or(serde_json::Value::Null);
        client.push_event(name.to_string(), payload, self.options.queue_capacity);
    }
}

/// 事件注册表。
///
/// 泛型化到 `R: Runtime` 是为了能用 `tauri::test` 的 `MockRuntime` 在单元测试里
/// 真实地 `emit` / `emit_to`，验证事件目标语义与官方一致。
pub(crate) struct EventRegistry<R: Runtime> {
    /// 应用句柄。
    ///
    /// 放在 `Arc` 里是为了让「窗口/视图创建」监听回调只持有一个 `Weak`：
    /// 否则会形成「App → 监听器 → 回调 → AppHandle」的强引用环。
    app: Arc<AppHandle<R>>,
    clock: Arc<dyn Clock>,
    delivery: Arc<Delivery>,
    next_subscription_id: Arc<AtomicU32>,
}

impl<R: Runtime> Clone for EventRegistry<R> {
    fn clone(&self) -> Self {
        Self {
            app: Arc::clone(&self.app),
            clock: Arc::clone(&self.clock),
            delivery: Arc::clone(&self.delivery),
            next_subscription_id: Arc::clone(&self.next_subscription_id),
        }
    }
}

impl<R: Runtime> EventRegistry<R> {
    /// 创建注册表（默认参数）。
    pub(crate) fn new(app: AppHandle<R>) -> Self {
        Self::with_options(app, ClientOptions::default())
    }

    /// 创建注册表并指定客户端生命周期参数。
    pub(crate) fn with_options(app: AppHandle<R>, options: ClientOptions) -> Self {
        Self::with_clock(app, options, Arc::new(MonotonicClock::new()))
    }

    /// 创建注册表并指定参数与时钟（测试用）。
    pub(crate) fn with_clock(
        app: AppHandle<R>,
        options: ClientOptions,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let delivery = Arc::new(Delivery {
            state: Mutex::new(RegistryState {
                clients: HashMap::new(),
                last_sweep_ms: 0,
            }),
            options,
        });
        let registry = Self {
            app: Arc::new(app),
            clock,
            delivery,
            // 订阅 id 从 1 开始单调递增。
            next_subscription_id: Arc::new(AtomicU32::new(1)),
        };
        registry.install_lifecycle_listeners();
        registry
    }

    /// 校验 `clientId`。
    ///
    /// 规则与协议契约一致：`^[A-Za-z0-9_.-]{1,64}$`。
    pub(crate) fn validate_client_id(id: &str) -> Result<(), String> {
        if id.is_empty() {
            return Err("clientId 不能为空".to_string());
        }
        if id.chars().count() > MAX_CLIENT_ID_LEN {
            return Err(format!(
                "clientId 过长（上限 {MAX_CLIENT_ID_LEN} 个字符）: {id}"
            ));
        }
        if !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        {
            return Err(format!("非法 clientId: {id}"));
        }
        Ok(())
    }

    /// 校验事件名。
    ///
    /// 规则与 tauri 的 `is_event_name_valid` 对齐（允许 Unicode 字母数字），
    /// 另外加上「非空」与「长度上限」两条协议约束。
    pub(crate) fn validate_event_name(name: &str) -> Result<(), String> {
        if name.is_empty() {
            return Err("事件名不能为空".to_string());
        }
        if name.chars().count() > MAX_EVENT_NAME_LEN {
            return Err(format!(
                "事件名过长（上限 {MAX_EVENT_NAME_LEN} 个字符）: {name}"
            ));
        }
        if !name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '/' | ':' | '_'))
        {
            return Err(format!("非法事件名: {name}"));
        }
        Ok(())
    }

    /// 订阅一个事件，返回桥内订阅 id。
    ///
    /// 同一客户端对同一事件名重复订阅会拿到**不同**的订阅 id，
    /// 浏览器侧据此做精确退订；底层 Rust 监听器按 `(事件名, 目标)` 引用计数，
    /// 归零才 `app.unlisten`。
    pub(crate) fn listen(
        &self,
        client_id: &str,
        name: &str,
        target: EventTarget,
    ) -> Result<u32, String> {
        Self::validate_client_id(client_id)?;
        Self::validate_event_name(name)?;

        // 目标不存在时直接失败：否则事件会永远收不到，还占着客户端配额。
        let listener_targets = Self::resolve_listener_targets(&self.app, &target)?;
        let is_any = matches!(target, EventTarget::Any);

        let mut state = self.lock();
        self.maybe_sweep(&mut state);

        let now = self.now_ms();
        let client = self.ensure_client(&mut state, client_id, now);

        // 先把监听器注册好，再改引用计数：注册失败时只需撤销本次新建的监听器。
        //
        // `registered` 里混了两种来源：
        // - **本次新建**的监听器（`newly_registered`）；
        // - **此前已存在**（同一客户端的其它订阅已注册过同一 `(事件名, 目标)`，这里复用其 id）。
        // 失败回滚时**只能**撤销本次新建的那一批——撤销复用来的监听器会让
        // 别的订阅静默失效，而 `client.listeners` 里的引用计数却还在，
        // 桥侧与 tauri 侧状态不一致。
        let mut registered: Vec<((String, EventTarget), u32)> =
            Vec::with_capacity(listener_targets.len());
        let mut newly_registered: Vec<u32> = Vec::new();
        for listener_target in &listener_targets {
            let key = (name.to_string(), listener_target.clone());
            let rust_event_id = match client.listeners.get(&key) {
                Some(entry) => entry.rust_event_id,
                None => match Self::register_listener(
                    &self.app,
                    &self.delivery,
                    name,
                    listener_target,
                    client_id,
                ) {
                    Ok(rust_event_id) => {
                        newly_registered.push(rust_event_id);
                        rust_event_id
                    }
                    Err(error) => {
                        // 撤销本次**新建**的监听器，避免泄漏；复用的不动。
                        for rust_event_id in &newly_registered {
                            self.app.unlisten(*rust_event_id);
                        }
                        return Err(error);
                    }
                },
            };
            registered.push((key, rust_event_id));
        }

        for (key, rust_event_id) in &registered {
            match client.listeners.get_mut(key) {
                Some(entry) => entry.refcount = entry.refcount.saturating_add(1),
                None => {
                    client.listeners.insert(
                        key.clone(),
                        ListenerRef {
                            rust_event_id: *rust_event_id,
                            refcount: 1,
                        },
                    );
                }
            }
        }

        let subscription_id = self.next_subscription_id.fetch_add(1, Ordering::Relaxed);
        client.subscriptions.insert(
            subscription_id,
            Subscription {
                name: name.to_string(),
                listener_targets: registered
                    .iter()
                    .map(|((_, target), _)| target.clone())
                    .collect(),
                is_any,
            },
        );

        Ok(subscription_id)
    }

    /// 取消一个订阅（未知 id 幂等忽略）。
    pub(crate) fn unlisten(&self, client_id: &str, subscription_id: u32) {
        let mut state = self.lock();
        let Some(client) = state.clients.get_mut(client_id) else {
            return;
        };
        let Some(subscription) = client.subscriptions.remove(&subscription_id) else {
            return;
        };

        let mut removed = Vec::new();
        for listener_target in &subscription.listener_targets {
            let key = (subscription.name.clone(), listener_target.clone());
            let Some(entry) = client.listeners.get_mut(&key) else {
                continue;
            };
            entry.refcount = entry.refcount.saturating_sub(1);
            if entry.refcount == 0 {
                removed.push((key, entry.rust_event_id));
            }
        }

        for (key, rust_event_id) in removed {
            client.listeners.remove(&key);
            self.app.unlisten(rust_event_id);
        }
    }

    /// 取走某客户端自 `since` 之后的事件。
    ///
    /// 客户端正处于 SSE 流模式时返回错误（协议契约：互斥，HTTP 侧映射为 409）。
    ///
    /// 注意：轮询过一次后该客户端的取数模式会被**永久**置为 `Poll`
    /// （不会被 [`Self::release_stream`] 改回去）——这是**有意的互斥语义**：
    /// 一个客户端要么走短轮询、要么走 SSE，不能两者兼用，
    /// 否则同一批事件会被两条通道重复消费。协议文档会写明这一点。
    pub(crate) fn poll(&self, client_id: &str, since: u64) -> Result<PollOutcome, String> {
        Self::validate_client_id(client_id)?;

        let mut state = self.lock();
        self.maybe_sweep(&mut state);

        let now = self.now_ms();
        let client = self.ensure_client(&mut state, client_id, now);
        if client.mode == Some(ClientMode::Stream) {
            return Err(STREAMING_ERROR.to_string());
        }
        client.mode = Some(ClientMode::Poll);
        client.last_seen_ms = now;

        Ok(client.take_events(since))
    }

    /// 取走某客户端自 `since` 之后的事件（流模式专用）。
    ///
    /// 与 [`Self::poll`] 的区别是不做 poll/stream 互斥检查——SSE 通道自己就是流模式。
    pub(crate) fn drain(&self, client_id: &str, since: u64) -> PollOutcome {
        let mut state = self.lock();
        let now = self.now_ms();
        let client = self.ensure_client(&mut state, client_id, now);
        client.last_seen_ms = now;
        client.take_events(since)
    }

    /// 认领 SSE 流。客户端已处于轮询模式时返回错误。
    pub(crate) fn claim_stream(&self, client_id: &str) -> Result<(), String> {
        Self::validate_client_id(client_id)?;

        let mut state = self.lock();
        self.maybe_sweep(&mut state);

        let now = self.now_ms();
        let client = self.ensure_client(&mut state, client_id, now);
        if client.mode == Some(ClientMode::Poll) {
            return Err("client is polling".to_string());
        }
        client.mode = Some(ClientMode::Stream);
        client.last_seen_ms = now;
        Ok(())
    }

    /// 释放 SSE 流。
    ///
    /// 只把 `Stream` 模式清回 `None`；已经 `poll` 过（模式为 `Poll`）的客户端不受影响。
    /// 这是与 [`Self::poll`] 对称的**有意**行为：poll 过一次的客户端不能再 claim SSE，
    /// 也就是「poll 过一次的 client 不能再 claim SSE」——互斥语义，协议文档会写明。
    pub(crate) fn release_stream(&self, client_id: &str) {
        let mut state = self.lock();
        let Some(client) = state.clients.get_mut(client_id) else {
            return;
        };
        if client.mode == Some(ClientMode::Stream) {
            client.mode = None;
        }
    }

    /// 写入一条合成事件（供 Channel 桥接使用）。
    #[allow(dead_code)]
    pub(crate) fn enqueue(&self, client_id: &str, event: &str, payload: serde_json::Value) {
        let mut state = self.lock();
        let now = self.now_ms();
        let capacity = self.delivery.options.queue_capacity;
        let client = self.ensure_client(&mut state, client_id, now);
        client.push_event(event.to_string(), payload, capacity);
    }

    /// 立即清扫一次（不理会节流间隔）。
    ///
    /// 供服务端定时清扫与单元测试使用。
    #[allow(dead_code)]
    pub(crate) fn sweep(&self) {
        let mut state = self.lock();
        let now = self.now_ms();
        let victims = self.collect_stale(&state, now);
        self.evict(&mut state, &victims);
    }

    // ---- 内部实现 ----

    fn lock(&self) -> MutexGuard<'_, RegistryState> {
        self.delivery
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn now_ms(&self) -> u64 {
        self.clock.now_millis()
    }

    /// 取得（或创建）客户端状态，并维护客户端数量上限。
    fn ensure_client<'a>(
        &self,
        state: &'a mut RegistryState,
        client_id: &str,
        now_ms: u64,
    ) -> &'a mut ClientState {
        if !state.clients.contains_key(client_id) {
            // 超出上限时先淘汰最久未轮询的客户端。
            let victims = self.collect_least_recent(state);
            self.evict(state, &victims);
            state
                .clients
                .insert(client_id.to_string(), ClientState::new(now_ms));
        }
        state.clients.get_mut(client_id).expect("客户端已插入")
    }

    /// 找出最久未轮询的客户端（数量超限时淘汰它）。
    fn collect_least_recent(&self, state: &RegistryState) -> Vec<String> {
        if state.clients.len() < self.delivery.options.max_clients {
            return Vec::new();
        }
        let mut victims: Vec<(&String, u64)> = state
            .clients
            .iter()
            .map(|(id, client)| (id, client.last_seen_ms))
            .collect();
        // 时间相同时按 id 排序，保证淘汰对象是确定的。
        victims.sort_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(right.0)));
        victims
            .into_iter()
            .take(1)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// 找出空闲超时（未轮询）的客户端。
    fn collect_stale(&self, state: &RegistryState, now_ms: u64) -> Vec<String> {
        let ttl_ms = self.delivery.options.ttl.as_millis() as u64;
        state
            .clients
            .iter()
            .filter(|(_, client)| now_ms.saturating_sub(client.last_seen_ms) > ttl_ms)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// 淘汰客户端，并取消它的全部 Rust 监听器。
    fn evict(&self, state: &mut RegistryState, victims: &[String]) {
        for id in victims {
            let Some(client) = state.clients.remove(id) else {
                continue;
            };
            for (_, entry) in client.listeners {
                self.app.unlisten(entry.rust_event_id);
            }
        }
    }

    /// 按节流间隔触发清扫。
    fn maybe_sweep(&self, state: &mut RegistryState) {
        let now = self.now_ms();
        let interval_ms = self.delivery.options.sweep_interval.as_millis() as u64;
        if now.saturating_sub(state.last_sweep_ms) < interval_ms {
            return;
        }
        state.last_sweep_ms = now;
        let victims = self.collect_stale(state, now);
        self.evict(state, &victims);
    }

    /// 注册 tauri 的「窗口/视图创建」广播监听（各注册一次）。
    ///
    /// 收到后重新扫描 `webview_windows()`，为所有 `Any` 订阅补齐缺失标签的监听器——
    /// 否则订阅之后新建的窗口/视图上的事件会漏掉。
    ///
    /// 创建事件的负载里带着**新实例的 label**（`{"label":"main"}`），
    /// 桥用它判断「该 label 的旧实例已经被换掉了」：tauri 在窗口/视图销毁时
    /// 会移除注册在该目标上的监听器，若不重新注册，`Any` 订阅会对
    /// **同 label 重建**的窗口永久失聪。
    ///
    /// 回调只持有一个 `Weak<AppHandle>`，因此不会形成
    /// 「App → 监听器 → 回调 → AppHandle」的强引用环。
    fn install_lifecycle_listeners(&self) {
        for (event_name, kind) in [
            (WINDOW_CREATED_EVENT, InstanceKind::Window),
            (WEBVIEW_CREATED_EVENT, InstanceKind::Webview),
        ] {
            let weak_app: Weak<AppHandle<R>> = Arc::downgrade(&self.app);
            let delivery = Arc::clone(&self.delivery);
            let handler = move |event: Event| {
                let Some(app) = weak_app.upgrade() else {
                    return;
                };
                let mut replaced = ReplacedTargets::default();
                // 负载里没有 label 时退化为「只按 desired 做差集」。
                if let Some(label) = created_label(&event) {
                    replaced.push(kind, label);
                }
                Self::top_up_any_targets(&app, &delivery, &replaced);
            };
            self.app.listen(event_name, handler);
        }
    }

    /// 手动触发一次「窗口/视图创建」补齐。
    ///
    /// 生产路径由 tauri 的创建事件驱动（见 [`Self::install_lifecycle_listeners`]）；
    /// 这个入口供单元测试直接验证补齐逻辑。
    #[allow(dead_code)]
    pub(crate) fn top_up_any_targets_now(&self) {
        Self::top_up_any_targets(&self.app, &self.delivery, &ReplacedTargets::default());
    }

    /// 测试用：模拟「某些 label 的实例被替换」并触发一次补齐。
    ///
    /// 生产路径是 `tauri://window-created` / `tauri://webview-created` 事件驱动
    /// （见 [`Self::install_lifecycle_listeners`]）。MockRuntime 复现不了那条路径：
    /// 窗口销毁不会从 tauri 的 manager 里移除窗口（`destroy()` 只发一条消息，
    /// 而 MockRuntime 的消息循环只在 `run()` 里跑），而**同 label 重建**会被
    /// tauri 的 `WindowLabelAlreadyExists` 拒绝。因此这里直接驱动同一个补齐函数，
    /// 用真实的「注册/注销 Rust 监听器」来验证行为。
    #[cfg(test)]
    pub(crate) fn top_up_with_replaced_instances_now(
        &self,
        window_label: Option<&str>,
        webview_label: Option<&str>,
    ) {
        let mut replaced = ReplacedTargets::default();
        if let Some(label) = window_label {
            replaced.push(InstanceKind::Window, label.to_string());
        }
        if let Some(label) = webview_label {
            replaced.push(InstanceKind::Webview, label.to_string());
        }
        Self::top_up_any_targets(&self.app, &self.delivery, &replaced);
    }

    /// 把订阅目标解析成实际要注册的 Rust 监听目标。
    ///
    /// ## 解析规则
    ///
    /// | 订阅目标 | 解析方式 |
    /// | --- | --- |
    /// | `Any` | `App` + 每个视图窗口的 `Window`/`Webview`/`WebviewWindow`（订阅之后新建的再补齐） |
    /// | `App` | `App` |
    /// | `Window{label}` | 在 `webview_windows()` 中找**承载窗口 label** 等于 `label` 的条目 |
    /// | `Webview{label}` | `get_webview_window(label)`（该接口按**视图 label** 索引） |
    /// | `WebviewWindow{label}` | `get_webview_window(label)` |
    /// | `AnyLabel{label}` | 匹配该标签的条目，其所有可用目标全注册 |
    ///
    /// 用到的都是**稳定** API：`Manager::get_webview_window` 与 `Manager::webview_windows`。
    /// `Manager::get_window` / `Manager::get_webview` / `Manager::windows` / `Manager::webviews`
    /// 都只在 `unstable` 特性下公开，因此**独立**窗口（非视图窗口）与**子**视图
    /// 解析不到，会返回明确的错误。
    fn resolve_listener_targets(
        app: &AppHandle<R>,
        target: &EventTarget,
    ) -> Result<Vec<EventTarget>, String> {
        match target {
            // Rust 侧的 `Listener` 只能注册到 `App` 或具体窗口/视图上，
            // 没有「任意目标」的公开入口；`Any` 展开成全部具体目标。
            EventTarget::Any => Ok(Self::desired_any_targets(app)),
            EventTarget::App => Ok(vec![EventTarget::App]),
            EventTarget::Window { label } => Self::find_by_window_label(app, label)
                .map(|_| {
                    vec![EventTarget::Window {
                        label: label.clone(),
                    }]
                })
                .ok_or_else(|| target_not_found("Window", label)),
            EventTarget::Webview { label } => app
                .get_webview_window(label)
                .map(|_| {
                    vec![EventTarget::Webview {
                        label: label.clone(),
                    }]
                })
                .ok_or_else(|| target_not_found("Webview", label)),
            EventTarget::WebviewWindow { label } => app
                .get_webview_window(label)
                .map(|_| {
                    vec![EventTarget::WebviewWindow {
                        label: label.clone(),
                    }]
                })
                .ok_or_else(|| target_not_found("WebviewWindow", label)),
            // `AnyLabel` 要匹配该标签下的窗口/视图/视图窗口三种目标，
            // Rust 侧只能分别注册——投递时会去重，不会重复入队。
            EventTarget::AnyLabel { label } => {
                let mut targets = Vec::new();
                for (webview_window_label, entry) in app.webview_windows() {
                    let window_label = entry.as_ref().window().label().to_string();
                    let webview_label = entry.as_ref().label().to_string();
                    if window_label == *label {
                        targets.push(EventTarget::Window {
                            label: window_label.clone(),
                        });
                    }
                    if webview_label == *label {
                        targets.push(EventTarget::Webview {
                            label: webview_label.clone(),
                        });
                    }
                    if webview_window_label == *label {
                        targets.push(EventTarget::WebviewWindow {
                            label: webview_window_label.clone(),
                        });
                    }
                }
                if targets.is_empty() {
                    return Err(target_not_found("AnyLabel", label));
                }
                Ok(targets)
            }
            _ => Err("未知的事件目标".to_string()),
        }
    }

    /// `Any` 订阅应该覆盖的全部 Rust 监听目标。
    ///
    /// `App` 覆盖全局 `emit` 与 `emit_to(App, ...)`；
    /// 每个视图窗口再贡献 `Window` / `Webview` / `WebviewWindow` 三个目标，
    /// 以覆盖 `emit_to(Window|Webview|WebviewWindow|AnyLabel, ...)`。
    fn desired_any_targets(app: &AppHandle<R>) -> Vec<EventTarget> {
        let mut targets = vec![EventTarget::App];
        for (webview_window_label, entry) in app.webview_windows() {
            targets.push(EventTarget::Window {
                label: entry.as_ref().window().label().to_string(),
            });
            targets.push(EventTarget::Webview {
                label: entry.as_ref().label().to_string(),
            });
            targets.push(EventTarget::WebviewWindow {
                label: webview_window_label,
            });
        }
        targets
    }

    /// 在 `webview_windows()` 中找到**承载窗口 label** 等于 `label` 的条目。
    fn find_by_window_label(app: &AppHandle<R>, label: &str) -> Option<WebviewWindow<R>> {
        app.webview_windows().into_values().find(|entry| {
            let window = entry.as_ref().window();
            window.label() == label
        })
    }

    /// 为所有 `Any` 订阅补齐缺失标签的监听器，并剔除已经失效的目标。
    ///
    /// ## 补齐（缺失）
    ///
    /// 当前存在、但还没被订阅覆盖的窗口/视图 → 注册监听器。
    /// 已存在的不重复注册；引用计数按订阅数累加，退订时仍能正确释放。
    ///
    /// ## 剔除（失效）
    ///
    /// - 目标已不在 `desired` 里 → 窗口/视图已被销毁，tauri 已经移除了
    ///   注册在该目标上的监听器，继续占着引用计数只会让退订时状态不一致；
    /// - 目标的 label 出现在 [`ReplacedTargets`] 里 → 窗口/视图被**重建**
    ///   （同 label 的新实例），旧监听器挂在已销毁的实例上，必须重新注册，
    ///   否则 `Any` 订阅对该 label 永久失聪。
    fn top_up_any_targets(
        app: &AppHandle<R>,
        delivery: &Arc<Delivery>,
        replaced: &ReplacedTargets,
    ) {
        let desired = Self::desired_any_targets(app);

        let mut state = delivery
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let client_ids: Vec<String> = state.clients.keys().cloned().collect();
        for client_id in client_ids {
            let Some(client) = state.clients.get_mut(&client_id) else {
                continue;
            };
            let subscription_ids: Vec<u32> = client.subscriptions.keys().copied().collect();
            for subscription_id in subscription_ids {
                let name = {
                    let Some(subscription) = client.subscriptions.get(&subscription_id) else {
                        continue;
                    };
                    if !subscription.is_any {
                        continue;
                    }
                    subscription.name.clone()
                };

                // 1) 剔除失效的目标。
                let stale: Vec<EventTarget> = {
                    let Some(subscription) = client.subscriptions.get(&subscription_id) else {
                        continue;
                    };
                    subscription
                        .listener_targets
                        .iter()
                        .filter(|target| !desired.contains(target) || replaced.is_replaced(target))
                        .cloned()
                        .collect()
                };
                for target in stale {
                    Self::drop_listener_target(client, app, &name, &target);
                    if let Some(subscription) = client.subscriptions.get_mut(&subscription_id) {
                        subscription.listener_targets.retain(|kept| *kept != target);
                    }
                }

                // 2) 补齐缺失的目标。
                let covered: Vec<EventTarget> = client
                    .subscriptions
                    .get(&subscription_id)
                    .map(|subscription| subscription.listener_targets.clone())
                    .unwrap_or_default();
                let missing: Vec<EventTarget> = desired
                    .iter()
                    .filter(|target| !covered.contains(target))
                    .cloned()
                    .collect();

                for target in missing {
                    let key = (name.clone(), target.clone());
                    let rust_event_id = match client.listeners.get(&key) {
                        Some(entry) => entry.rust_event_id,
                        None => {
                            match Self::register_listener(app, delivery, &name, &target, &client_id)
                            {
                                Ok(rust_event_id) => rust_event_id,
                                // 目标在这两次扫描之间没了：跳过，下一轮再补。
                                Err(_) => continue,
                            }
                        }
                    };
                    match client.listeners.get_mut(&key) {
                        Some(entry) => entry.refcount = entry.refcount.saturating_add(1),
                        None => {
                            client.listeners.insert(
                                key,
                                ListenerRef {
                                    rust_event_id,
                                    refcount: 1,
                                },
                            );
                        }
                    }
                    if let Some(subscription) = client.subscriptions.get_mut(&subscription_id) {
                        subscription.listener_targets.push(target);
                    }
                }
            }
        }
    }

    /// 剔除一个目标上的监听器：引用计数减一，归零才真正 `app.unlisten`。
    fn drop_listener_target(
        client: &mut ClientState,
        app: &AppHandle<R>,
        name: &str,
        target: &EventTarget,
    ) {
        let key = (name.to_string(), target.clone());
        let rust_event_id = {
            let Some(entry) = client.listeners.get_mut(&key) else {
                return;
            };
            entry.refcount = entry.refcount.saturating_sub(1);
            if entry.refcount > 0 {
                return;
            }
            entry.rust_event_id
        };
        client.listeners.remove(&key);
        app.unlisten(rust_event_id);
    }

    /// 在 Rust 侧注册监听器，返回 tauri 的监听 id。
    fn register_listener(
        app: &AppHandle<R>,
        delivery: &Arc<Delivery>,
        name: &str,
        target: &EventTarget,
        client_id: &str,
    ) -> Result<u32, String> {
        #[cfg(test)]
        if fault_injection::should_fail() {
            return Err("注入的监听器注册失败".to_string());
        }

        let delivery = Arc::clone(delivery);
        let owner = client_id.to_string();
        let event_name = name.to_string();
        let handler = move |event: Event| {
            delivery.deliver(&owner, &event_name, event);
        };

        match target {
            EventTarget::App => Ok(app.listen(name, handler)),
            EventTarget::Window { label } => {
                let entry = Self::find_by_window_label(app, label)
                    .ok_or_else(|| target_not_found("Window", label))?;
                // `WebviewWindow` 持有的 `Window` 就是承载该视图的原生窗口。
                Ok(entry.as_ref().window().listen(name, handler))
            }
            EventTarget::Webview { label } => {
                let entry = app
                    .get_webview_window(label)
                    .ok_or_else(|| target_not_found("Webview", label))?;
                Ok(entry.as_ref().clone().listen(name, handler))
            }
            EventTarget::WebviewWindow { label } => {
                let entry = app
                    .get_webview_window(label)
                    .ok_or_else(|| target_not_found("WebviewWindow", label))?;
                Ok(entry.listen(name, handler))
            }
            _ => Err("未知的事件目标".to_string()),
        }
    }
}

/// 目标解析失败时的统一错误文案。
fn target_not_found(kind: &str, label: &str) -> String {
    format!("target not found: {kind}:{label}（独立窗口或子 webview 需要 tauri unstable 特性）")
}

/// 实例类别：窗口实例 / 视图实例。
///
/// tauri 的「创建」广播分两种：窗口创建与视图（webview）创建，
/// 二者的 label 语义不同（窗口 label vs 视图 label）。
#[derive(Clone, Copy)]
enum InstanceKind {
    /// 窗口实例（`tauri://window-created`）。
    Window,
    /// 视图实例（`tauri://webview-created`）。
    Webview,
}

/// 一轮补齐里「实例被替换」的标签。
///
/// 窗口/视图销毁时，tauri 会移除注册在该目标上的监听器；
/// 若随后用**同一个 label** 重建，旧监听器已经失效，必须重新注册，
/// 否则 `Any` 订阅会对该 label 永久失聪。
///
/// 这里靠创建事件里的 label 判定「哪个 label 的实例被换掉了」：
/// `Window{label}` 对应窗口实例，`Webview{label}` / `WebviewWindow{label}`
/// 对应视图实例——两类分开记，不会互相误伤。
#[derive(Default)]
struct ReplacedTargets {
    /// 被替换的**窗口** label。
    window_labels: Vec<String>,
    /// 被替换的**视图** label。
    webview_labels: Vec<String>,
}

impl ReplacedTargets {
    /// 记下一个被替换的实例。
    fn push(&mut self, kind: InstanceKind, label: String) {
        match kind {
            InstanceKind::Window => self.window_labels.push(label),
            InstanceKind::Webview => self.webview_labels.push(label),
        }
    }

    /// 判断某个已覆盖的目标是否因为实例被替换而失效。
    fn is_replaced(&self, target: &EventTarget) -> bool {
        match target {
            EventTarget::Window { label } => self.window_labels.iter().any(|known| known == label),
            EventTarget::Webview { label } | EventTarget::WebviewWindow { label } => {
                self.webview_labels.iter().any(|known| known == label)
            }
            _ => false,
        }
    }
}

/// 从「窗口/视图创建」事件的负载里取出新实例的 label。
///
/// tauri 的负载是 `{"label":"main"}`（见 tauri 的 `webview::CreatedEvent`）。
fn created_label(event: &Event) -> Option<String> {
    let payload: serde_json::Value = serde_json::from_str(event.payload()).ok()?;
    payload
        .get("label")?
        .as_str()
        .map(|label| label.to_string())
}

/// 测试用的故障注入：让第 N 次监听器注册失败。
///
/// ## 为什么需要它
///
/// `register_listener` 只在「目标解析成功、注册时目标恰好消失」时失败，
/// 这个窗口在真实运行时无法稳定复现；而「注册失败时的回滚」正是需要钉死的路径
/// （回滚不能误伤别的订阅正在用的监听器）。因此这里注入一个失败点。
///
/// 状态放在 **线程局部**里：Rust 的测试用例各自跑在自己的线程上，
/// 注入不会影响其它用例。
#[cfg(test)]
mod fault_injection {
    use std::cell::Cell;

    thread_local! {
        /// 已经尝试过的注册次数。
        static ATTEMPTS: Cell<usize> = const { Cell::new(0) };
        /// 要让第几次注册失败（0 = 不注入）。
        static FAIL_AT: Cell<usize> = const { Cell::new(0) };
    }

    /// 让接下来的第 `n` 次监听器注册失败。
    pub(super) fn fail_registration_at(n: usize) {
        ATTEMPTS.with(|attempts| attempts.set(0));
        FAIL_AT.with(|fail_at| fail_at.set(n));
    }

    /// 关闭注入。
    pub(super) fn reset() {
        fail_registration_at(0);
    }

    /// 本次注册是否应当失败。
    pub(super) fn should_fail() -> bool {
        FAIL_AT.with(|fail_at| {
            let target = fail_at.get();
            if target == 0 {
                return false;
            }
            ATTEMPTS.with(|attempts| {
                attempts.set(attempts.get() + 1);
                attempts.get() == target
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{fault_injection, ClientOptions, Clock, EventRegistry};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tauri::test::{mock_builder, mock_context, noop_assets, MockRuntime};
    use tauri::{App, Emitter, Event, EventTarget, Listener, WebviewWindowBuilder};

    /// 构造一个带 `main` 窗口（webview window）的 mock 应用。
    fn mock_app() -> App<MockRuntime> {
        let app = mock_builder()
            .build(mock_context(noop_assets()))
            .expect("构建 mock 应用");
        WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("创建 main 窗口");
        app
    }

    /// 捕获一次 emit 派发的事件对象。
    ///
    /// tauri 在一次 emit 里给所有监听器派发**同一个** `Arc<str>`，
    /// 因此同一批捕获到的 `Event` 的 payload 首地址相同——
    /// 这正是桥侧去重所依赖的「同一次 emit」标识。
    fn capture_events(app: &App<MockRuntime>, event_name: &str, listeners: usize) -> Vec<Event> {
        let captured: Arc<Mutex<Vec<Event>>> = Arc::new(Mutex::new(Vec::new()));
        for _ in 0..listeners {
            let sink = Arc::clone(&captured);
            app.listen(event_name, move |event| {
                sink.lock().expect("锁").push(event);
            });
        }
        app.emit(event_name, serde_json::json!({ "n": 1 }))
            .expect("触发事件");
        let events = captured.lock().expect("锁").clone();
        assert_eq!(events.len(), listeners);
        events
    }

    /// 可手动推进的时钟：测试里用它控制时间流逝，避免真的等待。
    struct ManualClock {
        now: AtomicU64,
    }

    impl ManualClock {
        fn new() -> Self {
            Self {
                now: AtomicU64::new(0),
            }
        }

        fn advance(&self, millis: u64) {
            self.now.fetch_add(millis, Ordering::Relaxed);
        }
    }

    impl Clock for ManualClock {
        fn now_millis(&self) -> u64 {
            self.now.load(Ordering::Relaxed)
        }
    }

    #[test]
    fn same_event_two_subscriptions_get_distinct_ids_and_both_receive() {
        let app = mock_app();
        let registry = EventRegistry::new(app.handle().clone());

        let first = registry
            .listen("client-a", "tick", EventTarget::Any)
            .expect("第一次订阅");
        let second = registry
            .listen("client-a", "tick", EventTarget::Any)
            .expect("第二次订阅");

        // 同一个事件名重复订阅必须拿到不同的桥内订阅 id。
        assert_ne!(first, second);

        app.emit("tick", serde_json::json!({ "n": 1 }))
            .expect("触发事件");

        // 一次 emit 只入队一次：浏览器侧按事件名分发，两个回调都会收到这一条。
        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.events[0].event, "tick");
        assert_eq!(outcome.events[0].payload, serde_json::json!({ "n": 1 }));
    }

    #[test]
    fn unlisten_one_subscription_keeps_the_other_alive() {
        let app = mock_app();
        let registry = EventRegistry::new(app.handle().clone());

        let first = registry
            .listen("client-a", "tick", EventTarget::Any)
            .expect("第一次订阅");
        let second = registry
            .listen("client-a", "tick", EventTarget::Any)
            .expect("第二次订阅");

        registry.unlisten("client-a", first);

        app.emit("tick", serde_json::json!({ "n": 1 }))
            .expect("触发事件");

        // 引用计数仍为 1 → Rust 监听器未被移除 → 另一个订阅依然能收到事件。
        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.events[0].payload, serde_json::json!({ "n": 1 }));

        registry.unlisten("client-a", second);
    }

    #[test]
    fn refcount_reaches_zero_then_rust_listener_removed() {
        let app = mock_app();
        let registry = EventRegistry::new(app.handle().clone());

        let first = registry
            .listen("client-a", "tick", EventTarget::Any)
            .expect("第一次订阅");
        let second = registry
            .listen("client-a", "tick", EventTarget::Any)
            .expect("第二次订阅");

        registry.unlisten("client-a", first);
        registry.unlisten("client-a", second);

        app.emit("tick", serde_json::json!({ "n": 1 }))
            .expect("触发事件");

        // 引用计数归零 → 已 `app.unlisten` → 事件不再入队。
        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert!(outcome.events.is_empty());

        let state = registry.delivery.state.lock().expect("锁");
        let client = state.clients.get("client-a").expect("客户端仍在");
        assert!(client.listeners.is_empty());
    }

    #[test]
    fn global_emit_reaches_any_target_subscription() {
        let app = mock_app();
        let registry = EventRegistry::new(app.handle().clone());

        registry
            .listen("client-a", "tick", EventTarget::Any)
            .expect("订阅");

        app.emit("tick", serde_json::json!({ "n": 1 }))
            .expect("触发事件");

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(outcome.events.len(), 1);
    }

    #[test]
    fn window_target_resolves_via_hosting_window() {
        let app = mock_app();
        let registry = EventRegistry::new(app.handle().clone());

        registry
            .listen(
                "client-a",
                "tick",
                EventTarget::Window {
                    label: "main".to_string(),
                },
            )
            .expect("订阅");

        app.emit_to(
            EventTarget::window("main"),
            "tick",
            serde_json::json!({ "n": 1 }),
        )
        .expect("定向触发事件");

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.events[0].payload, serde_json::json!({ "n": 1 }));
    }

    #[test]
    fn webview_target_resolves_via_webview_window() {
        let app = mock_app();
        let registry = EventRegistry::new(app.handle().clone());

        registry
            .listen(
                "client-a",
                "tick",
                EventTarget::Webview {
                    label: "main".to_string(),
                },
            )
            .expect("订阅");

        app.emit_to(
            EventTarget::webview("main"),
            "tick",
            serde_json::json!({ "n": 1 }),
        )
        .expect("定向触发事件");

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.events[0].payload, serde_json::json!({ "n": 1 }));
    }

    #[test]
    fn unresolvable_target_returns_error() {
        let app = mock_app();
        let registry = EventRegistry::new(app.handle().clone());

        let error = registry
            .listen(
                "client-a",
                "tick",
                EventTarget::Window {
                    label: "不存在".to_string(),
                },
            )
            .expect_err("解析不到的目标应当失败");
        assert_eq!(
            error,
            "target not found: Window:不存在（独立窗口或子 webview 需要 tauri unstable 特性）"
        );

        let error = registry
            .listen(
                "client-a",
                "tick",
                EventTarget::Webview {
                    label: "不存在".to_string(),
                },
            )
            .expect_err("解析不到的目标应当失败");
        assert_eq!(
            error,
            "target not found: Webview:不存在（独立窗口或子 webview 需要 tauri unstable 特性）"
        );

        let error = registry
            .listen(
                "client-a",
                "tick",
                EventTarget::WebviewWindow {
                    label: "不存在".to_string(),
                },
            )
            .expect_err("解析不到的目标应当失败");
        assert_eq!(
            error,
            "target not found: WebviewWindow:不存在（独立窗口或子 webview 需要 tauri unstable 特性）"
        );

        let error = registry
            .listen(
                "client-a",
                "tick",
                EventTarget::AnyLabel {
                    label: "不存在".to_string(),
                },
            )
            .expect_err("解析不到的目标应当失败");
        assert_eq!(
            error,
            "target not found: AnyLabel:不存在（独立窗口或子 webview 需要 tauri unstable 特性）"
        );
    }

    #[test]
    fn any_target_receives_emit_to_window() {
        let app = mock_app();
        let registry = EventRegistry::new(app.handle().clone());

        registry
            .listen("client-a", "tick", EventTarget::Any)
            .expect("订阅");

        // 官方语义：`Any` 监听器是全收的，定向到窗口的事件也要能收到。
        app.emit_to(
            EventTarget::window("main"),
            "tick",
            serde_json::json!({ "n": 1 }),
        )
        .expect("定向触发事件");

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.events[0].payload, serde_json::json!({ "n": 1 }));
    }

    #[test]
    fn any_target_receives_emit_to_webview_window() {
        let app = mock_app();
        let registry = EventRegistry::new(app.handle().clone());

        registry
            .listen("client-a", "tick", EventTarget::Any)
            .expect("订阅");

        app.emit_to(
            EventTarget::webview_window("main"),
            "tick",
            serde_json::json!({ "n": 1 }),
        )
        .expect("定向触发事件");

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.events[0].payload, serde_json::json!({ "n": 1 }));
    }

    #[test]
    fn any_target_covers_window_created_after_subscribe() {
        let app = mock_app();
        let registry = EventRegistry::new(app.handle().clone());

        registry
            .listen("client-a", "tick", EventTarget::Any)
            .expect("订阅");

        // 订阅**之后**才创建的窗口/视图。
        WebviewWindowBuilder::new(&app, "second", Default::default())
            .build()
            .expect("创建第二个窗口");

        // MockRuntime 下 `tauri://window-created` / `tauri://webview-created` 会**同步**触发，
        // 注册表已经自动为新窗口补齐了监听器。
        app.emit_to(
            EventTarget::webview_window("second"),
            "tick",
            serde_json::json!({ "n": 1 }),
        )
        .expect("定向触发事件");

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.events[0].payload, serde_json::json!({ "n": 1 }));

        // 手动再补齐一次：已存在的监听器不得重复注册，否则会重复入队。
        registry.top_up_any_targets_now();

        app.emit_to(
            EventTarget::webview_window("second"),
            "tick",
            serde_json::json!({ "n": 2 }),
        )
        .expect("定向触发事件");

        let outcome = registry.poll("client-a", outcome.cursor).expect("轮询");
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.events[0].payload, serde_json::json!({ "n": 2 }));
    }

    #[test]
    fn emit_to_webview_window_reaches_webview_window_target() {
        let app = mock_app();
        let registry = EventRegistry::new(app.handle().clone());

        registry
            .listen(
                "client-a",
                "tick",
                EventTarget::WebviewWindow {
                    label: "main".to_string(),
                },
            )
            .expect("订阅");

        app.emit_to(
            EventTarget::webview_window("main"),
            "tick",
            serde_json::json!({ "n": 1 }),
        )
        .expect("定向触发事件");

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(outcome.events.len(), 1);
    }

    #[test]
    fn any_label_target_receives_label_scoped_emits() {
        let app = mock_app();
        let registry = EventRegistry::new(app.handle().clone());

        registry
            .listen(
                "client-a",
                "tick",
                EventTarget::AnyLabel {
                    label: "main".to_string(),
                },
            )
            .expect("订阅");

        app.emit_to(
            EventTarget::window("main"),
            "tick",
            serde_json::json!({ "n": 1 }),
        )
        .expect("定向触发事件");

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(outcome.events.len(), 1);

        // `AnyLabel` 会展开成多个 Rust 监听器，全局 emit 仍然只入队一次。
        app.emit("tick", serde_json::json!({ "n": 2 }))
            .expect("触发事件");

        let outcome = registry.poll("client-a", outcome.cursor).expect("轮询");
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.events[0].payload, serde_json::json!({ "n": 2 }));
    }

    #[test]
    fn queue_overflow_reports_dropped_count() {
        let app = mock_app();
        let registry = EventRegistry::with_options(
            app.handle().clone(),
            ClientOptions {
                queue_capacity: 2,
                ..ClientOptions::default()
            },
        );

        registry
            .listen("client-a", "tick", EventTarget::Any)
            .expect("订阅");

        for index in 0..3 {
            app.emit("tick", serde_json::json!({ "n": index }))
                .expect("触发事件");
        }

        let outcome = registry.poll("client-a", 0).expect("轮询");
        // 队列容量 2 → 丢最旧的一条。
        assert_eq!(outcome.events.len(), 2);
        assert_eq!(outcome.dropped, 1);
        assert_eq!(outcome.events[0].payload, serde_json::json!({ "n": 1 }));
    }

    #[test]
    fn overflow_after_poll_does_not_count_delivered_events_as_dropped() {
        // 回归：已投递的事件**不该**继续占着队列。
        //
        // 旧实现按 `since` 清理队列，于是本次刚投递的那批事件仍留在队列里；
        // 下一次溢出时最先被挤掉的就是**已投递**的事件，
        // `dropped` 于是无差别 +1——前端会报「假的丢事件告警」，
        // 而真实丢失反而被掩盖（1024 的容量被上一批事件占着）。
        let app = mock_app();
        let registry = EventRegistry::with_options(
            app.handle().clone(),
            ClientOptions {
                queue_capacity: 4,
                ..ClientOptions::default()
            },
        );

        registry
            .listen("client-a", "tick", EventTarget::Any)
            .expect("订阅");

        for index in 0..3 {
            app.emit("tick", serde_json::json!({ "n": index }))
                .expect("触发事件");
        }

        let first = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(first.events.len(), 3);
        assert_eq!(first.dropped, 0);

        // 再发 3 条：队列容量 4，已投递的 3 条**不应该**继续占用队列。
        for index in 3..6 {
            app.emit("tick", serde_json::json!({ "n": index }))
                .expect("触发事件");
        }

        let second = registry.poll("client-a", first.cursor).expect("轮询");
        assert_eq!(second.events.len(), 3, "三条新事件都应收到");
        assert_eq!(
            second.dropped, 0,
            "已投递的事件被挤掉不算真实丢弃，`dropped` 必须是 0"
        );
    }

    #[test]
    fn poll_advances_cursor_and_drops_delivered_events() {
        let app = mock_app();
        let registry = EventRegistry::new(app.handle().clone());

        registry
            .listen("client-a", "tick", EventTarget::Any)
            .expect("订阅");

        app.emit("tick", serde_json::json!({ "n": 1 }))
            .expect("触发事件");
        app.emit("tick", serde_json::json!({ "n": 2 }))
            .expect("触发事件");

        let first = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(first.events.len(), 2);
        assert_eq!(first.cursor, 2);
        assert_eq!(first.events[0].seq, 1);
        assert_eq!(first.events[1].seq, 2);

        // 已投递的事件被丢弃，不会重复投递。
        let second = registry.poll("client-a", first.cursor).expect("轮询");
        assert!(second.events.is_empty());
        assert_eq!(second.cursor, 2);
    }

    #[test]
    fn invalid_client_id_is_rejected() {
        assert!(EventRegistry::<MockRuntime>::validate_client_id("").is_err());
        assert!(EventRegistry::<MockRuntime>::validate_client_id(&"a".repeat(65)).is_err());
        assert!(EventRegistry::<MockRuntime>::validate_client_id("has space").is_err());
        assert!(EventRegistry::<MockRuntime>::validate_client_id("has/slash").is_err());
        assert!(EventRegistry::<MockRuntime>::validate_client_id("has\\slash").is_err());

        assert!(EventRegistry::<MockRuntime>::validate_client_id("client-x").is_ok());
        assert!(EventRegistry::<MockRuntime>::validate_client_id("client_x.y-z").is_ok());
        assert!(EventRegistry::<MockRuntime>::validate_client_id(&"a".repeat(64)).is_ok());
    }

    #[test]
    fn event_name_allows_unicode_and_rejects_overlong() {
        // 与 tauri 的 `is_event_name_valid` 对齐：允许 Unicode 字母数字。
        assert!(EventRegistry::<MockRuntime>::validate_event_name("中文").is_ok());
        assert!(EventRegistry::<MockRuntime>::validate_event_name("ns:event/path").is_ok());

        assert!(EventRegistry::<MockRuntime>::validate_event_name("").is_err());
        assert!(EventRegistry::<MockRuntime>::validate_event_name("bad name").is_err());
        assert!(EventRegistry::<MockRuntime>::validate_event_name("bad;name").is_err());
        assert!(EventRegistry::<MockRuntime>::validate_event_name(&"a".repeat(201)).is_err());

        let app = mock_app();
        let registry = EventRegistry::new(app.handle().clone());
        assert!(registry
            .listen("client-a", &"a".repeat(201), EventTarget::Any)
            .is_err());
    }

    #[test]
    fn stream_and_poll_are_mutually_exclusive() {
        let app = mock_app();
        let registry = EventRegistry::new(app.handle().clone());

        registry.claim_stream("client-a").expect("认领流");
        let error = registry
            .poll("client-a", 0)
            .expect_err("流模式下轮询必须失败");
        // 错误文案是**线路契约**：必须与 HTTP 层（`server.rs` 的 409）用的是同一个常量。
        assert_eq!(error, super::STREAMING_ERROR);

        registry.release_stream("client-a");
        registry.poll("client-a", 0).expect("释放后可以轮询");

        // 反向：已经轮询过的客户端不能再被流认领。
        assert!(registry.claim_stream("client-a").is_err());
    }

    #[test]
    fn client_cap_evicts_least_recently_polled_and_unlistens() {
        let app = mock_app();
        let clock = Arc::new(ManualClock::new());
        let registry = EventRegistry::with_clock(
            app.handle().clone(),
            ClientOptions {
                max_clients: 2,
                ..ClientOptions::default()
            },
            clock.clone(),
        );

        registry
            .listen("client-a", "tick", EventTarget::Any)
            .expect("订阅 a");
        registry.poll("client-a", 0).expect("轮询 a");

        clock.advance(100);
        registry
            .listen("client-b", "tick", EventTarget::Any)
            .expect("订阅 b");
        registry.poll("client-b", 0).expect("轮询 b");

        clock.advance(100);
        // 第三个客户端挤进来 → 淘汰最久未轮询的 client-a。
        registry
            .listen("client-c", "tick", EventTarget::Any)
            .expect("订阅 c");

        {
            let state = registry.delivery.state.lock().expect("锁");
            assert!(!state.clients.contains_key("client-a"));
            assert!(state.clients.contains_key("client-b"));
            assert!(state.clients.contains_key("client-c"));
        }

        // 淘汰必须把该客户端的 Rust 监听器也注销掉。
        // 观测方式：用**同名**客户端重新订阅**另一个**事件名，
        // 再 emit 旧事件名——若旧监听器还在，它会把事件投到这个新客户端上。
        registry
            .listen("client-a", "data", EventTarget::Any)
            .expect("重新订阅");
        app.emit("tick", serde_json::json!({ "n": 1 }))
            .expect("触发事件");

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert!(
            outcome.events.is_empty(),
            "被淘汰客户端的 Rust 监听器必须已 unlisten"
        );
    }

    #[test]
    fn stale_client_is_evicted_and_unlistened() {
        let app = mock_app();
        let clock = Arc::new(ManualClock::new());
        let registry = EventRegistry::with_clock(
            app.handle().clone(),
            ClientOptions {
                ttl: Duration::from_millis(100),
                ..ClientOptions::default()
            },
            clock.clone(),
        );

        registry
            .listen("client-a", "tick", EventTarget::Any)
            .expect("订阅");
        registry.poll("client-a", 0).expect("轮询");

        clock.advance(1_000);
        registry.sweep();

        {
            let state = registry.delivery.state.lock().expect("锁");
            assert!(!state.clients.contains_key("client-a"));
        }

        // 同上：淘汰后该客户端的 Rust 监听器必须已注销。
        registry
            .listen("client-a", "data", EventTarget::Any)
            .expect("重新订阅");
        app.emit("tick", serde_json::json!({ "n": 1 }))
            .expect("触发事件");

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert!(
            outcome.events.is_empty(),
            "被淘汰客户端的 Rust 监听器必须已 unlisten"
        );
    }

    #[test]
    fn interleaved_emits_do_not_enqueue_the_same_event_twice() {
        let app = mock_app();
        let registry = EventRegistry::new(app.handle().clone());
        registry
            .listen("client-a", "tick", EventTarget::Any)
            .expect("订阅");

        // 同一次 emit 派发的两个事件：共享同一个 payload 分配。
        let tick_events = capture_events(&app, "probe-tick", 2);
        // 另一次 emit 的一个事件：payload 是另一块内存。
        let data_events = capture_events(&app, "probe-data", 1);

        assert_eq!(
            tick_events[0].payload().as_ptr(),
            tick_events[1].payload().as_ptr(),
            "同一次 emit 的 payload 首地址必须相同"
        );
        assert_ne!(
            tick_events[0].payload().as_ptr(),
            data_events[0].payload().as_ptr(),
            "不同 emit 的 payload 首地址必须不同"
        );

        // 构造交错序列：A1(tick) → B1(data) → A2(tick)。
        // 若只记住「上一次」投递，A2 的判重会失败 → tick 入队两次，
        // 浏览器侧的回调被调用两次。
        registry
            .delivery
            .deliver("client-a", "tick", tick_events[0].clone());
        registry
            .delivery
            .deliver("client-a", "data", data_events[0].clone());
        registry
            .delivery
            .deliver("client-a", "tick", tick_events[1].clone());

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(outcome.events.len(), 2, "tick 只应入队一次");
        assert_eq!(outcome.events[0].event, "tick");
        assert_eq!(outcome.events[1].event, "data");
    }

    #[test]
    fn failed_listen_rollback_keeps_existing_listeners_alive() {
        let app = mock_app();
        let registry = EventRegistry::new(app.handle().clone());

        // 先订阅 `App` 目标：它的 Rust 监听器是**既有**的。
        registry
            .listen("client-a", "tick", EventTarget::App)
            .expect("订阅 App");

        // `Any` 展开成 App / Window / Webview / WebviewWindow 四个目标，
        // 其中 `App` 已经存在（复用既有监听器，不会注册新的）。
        // 因此接下来的注册依次是 Window(1) → Webview(2) → WebviewWindow(3)，
        // 让第 3 次失败 → 回滚时只应撤销本次新建的 Window / Webview 两个。
        fault_injection::fail_registration_at(3);
        let error = registry
            .listen("client-a", "tick", EventTarget::Any)
            .expect_err("注册失败应当返回错误");
        fault_injection::reset();
        assert!(error.contains("注入"), "错误应来自注入的失败点: {error}");

        // 回滚不能误伤**既有**订阅正在用的监听器：那条 `App` 订阅仍然有效。
        app.emit("tick", serde_json::json!({ "n": 1 }))
            .expect("触发事件");

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(outcome.events.len(), 1, "既有订阅必须仍然能收到事件");
        assert_eq!(outcome.events[0].payload, serde_json::json!({ "n": 1 }));

        // 引用计数也必须保持一致：既有订阅仍占着 App 监听器。
        let state = registry.delivery.state.lock().expect("锁");
        let client = state.clients.get("client-a").expect("客户端仍在");
        let entry = client
            .listeners
            .get(&("tick".to_string(), EventTarget::App))
            .expect("App 监听器仍在");
        assert_eq!(entry.refcount, 1);
    }

    #[test]
    fn any_target_survives_window_recreated_with_same_label() {
        let app = mock_app();
        let registry = EventRegistry::new(app.handle().clone());

        registry
            .listen("client-a", "tick", EventTarget::Any)
            .expect("订阅");

        // 记下当前的监听器 id。
        let old_ids: Vec<u32> = {
            let state = registry.delivery.state.lock().expect("锁");
            let client = state.clients.get("client-a").expect("客户端仍在");
            client
                .listeners
                .iter()
                .filter(|((_, target), _)| {
                    matches!(
                        target,
                        EventTarget::Window { .. }
                            | EventTarget::Webview { .. }
                            | EventTarget::WebviewWindow { .. }
                    )
                })
                .map(|(_, entry)| entry.rust_event_id)
                .collect()
        };
        assert_eq!(old_ids.len(), 3, "Any 订阅应覆盖窗口的三个目标");

        // 模拟窗口销毁：tauri 在窗口销毁时会移除注册在该目标上的监听器
        // （`Listeners::remove_listeners_for_target`）。
        // MockRuntime 的 `destroy()` 不会走完销毁流程，这里直接复刻 tauri 的行为。
        for rust_event_id in &old_ids {
            app.unlisten(*rust_event_id);
        }

        // 用同一个 label 重建窗口 → 补齐逻辑必须重新注册该 label 上的监听器。
        registry.top_up_with_replaced_instances_now(Some("main"), Some("main"));

        let new_ids: Vec<u32> = {
            let state = registry.delivery.state.lock().expect("锁");
            let client = state.clients.get("client-a").expect("客户端仍在");
            client
                .listeners
                .iter()
                .filter(|((_, target), _)| {
                    matches!(
                        target,
                        EventTarget::Window { .. }
                            | EventTarget::Webview { .. }
                            | EventTarget::WebviewWindow { .. }
                    )
                })
                .map(|(_, entry)| entry.rust_event_id)
                .collect()
        };
        assert_eq!(new_ids.len(), 3);
        for new_id in &new_ids {
            assert!(
                !old_ids.contains(new_id),
                "重建后必须重新注册监听器（旧 id: {old_ids:?}）"
            );
        }

        // 重建后的窗口必须能把事件投进队列。
        app.emit_to(
            EventTarget::window("main"),
            "tick",
            serde_json::json!({ "n": 1 }),
        )
        .expect("定向触发事件");

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.events[0].payload, serde_json::json!({ "n": 1 }));
    }

    #[test]
    fn enqueue_injects_synthetic_event() {
        let app = mock_app();
        let registry = EventRegistry::new(app.handle().clone());

        registry.enqueue(
            "client-a",
            "__tauri_channel__",
            serde_json::json!({ "callbackId": 7 }),
        );

        let outcome = registry.poll("client-a", 0).expect("轮询");
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.events[0].event, "__tauri_channel__");
        assert_eq!(
            outcome.events[0].payload,
            serde_json::json!({ "callbackId": 7 })
        );
    }
}
