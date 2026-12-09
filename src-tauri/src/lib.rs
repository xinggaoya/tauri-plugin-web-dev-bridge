//! `tauri-plugin-web-dev-bridge`
//!
//! 让**普通浏览器**（不是 Tauri WebView）也能驱动一个**正在运行的** Tauri v2 应用，
//! 并且拿到的是**真实数据**——真实数据库、真实内核 gRPC 查询、真实事件流——
//! 而不是任何形式的前端 mock。
//!
//! ## 工作原理
//!
//! Tauri v2 的前端与后端之间只有一条通路：`window.__TAURI_INTERNALS__.invoke()`。
//! 在桌面端，这条通路最终落到 WebView 的 `ipc://` 自定义协议上，普通浏览器无法访问。
//!
//! 本插件在应用进程内开一个只监听 `127.0.0.1` 的 HTTP 服务，把浏览器的请求**还原成
//! 一条真正的 Tauri IPC 消息**，再通过 [`tauri::webview::Webview::on_message`] 投喂给
//! 应用自身的命令处理器：
//!
//! ```text
//! 浏览器  ──HTTP POST /invoke──▶  桥（127.0.0.1:port）
//!                                    │  合成 InvokeRequest
//!                                    ▼
//!                                 运行中的 Tauri App
//!                                    │  真实命令处理器 / 真实 gRPC / 真实 SQLite
//!                                    ▼
//! 浏览器  ◀──JSON 响应──────────  桥
//!
//! 浏览器  ◀──SSE /events────────  桥 ◀──Rust Listener◀──app.emit(...)
//! ```
//!
//! 因为走的是应用**自己的**命令处理器，浏览器里的每一次点击都等价于在桌面窗口里点击：
//! 切换节点会真的切换内核、写入配置会真的落库。
//!
//! ## 安全模型
//!
//! 桥只监听 `127.0.0.1`，但**本机上的任意网页**都能向它发请求（CORS 只能限制*读取*
//! 响应，不能限制*发送*请求）。因此桥**默认**做两层校验：
//!
//! 1. `Host` 头必须是 `127.0.0.1:{port}` / `localhost:{port}` / `[::1]:{port}`
//!    （挡 DNS rebinding）；
//! 2. `Origin` 头必须在允许列表内（挡跨源网页）。
//!
//! 令牌（`X-Bridge-Token`）是**可选的第三层加强**，**默认关闭**：
//! 用 [`Builder::require_token`] 传 `true` 开启。开启后，除 `GET /health` 与 `OPTIONS` 外，
//! 所有端点都必须带令牌，否则返回 `401 unauthorized`。
//!
//! ### 默认关闭令牌的残余风险
//!
//! - **本机任意网页都可以调用应用命令**——而且是**真实副作用**（改配置、写数据库、
//!   调内部 gRPC）：CORS 只挡「读」，不挡「发」；
//! - 默认 `allow_origin = "*"` 时，跨源页面**还能读取** `/events` 的响应（真实事件流）；
//! - `Host` / `Origin` 校验**仍然总是生效**（`403 forbidden host` / `403 forbidden origin`）。
//!
//! ### 推荐的中间档：把来源收紧到 dev server
//!
//! ```rust,ignore
//! tauri_plugin_web_dev_bridge::Builder::new()
//!     .allow_origin("http://localhost:5173")
//!     .build()
//! ```
//!
//! 恶意网页的 `Origin` 不匹配 → `403 forbidden origin`；
//! 而**前端零改动**（页面自己就是那个来源）、**脚本照常可用**
//! （不带 `Origin` 头的非浏览器客户端一律放行）。
//!
//! ### 最强的一档：把令牌打开
//!
//! ```rust,ignore
//! tauri_plugin_web_dev_bridge::Builder::new()
//!     .require_token(true)
//!     .build()
//! ```
//!
//! 此时 `curl` / 脚本必须带 `X-Bridge-Token`，取值方式是描述文件
//! （`<系统临时目录>/tauri-web-dev-bridge.json`）里的 `token` 字段。
//!
//! 令牌每次启动重新生成，写在描述文件里（Unix 权限 `0600`）。
//!
//! ## 用法
//!
//! ```rust,ignore
//! tauri::Builder::default()
//!     .plugin(tauri_plugin_web_dev_bridge::Builder::new().build())
//!     .setup(|app| {
//!         // 桥需要 App<Wry> 才能取到 invoke_key（Tauri 仅在桌面运行时公开该 API），
//!         // 因此启动动作放在应用自己的 setup 钩子里——此时窗口/webview 已创建完毕。
//!         tauri_plugin_web_dev_bridge::start(app)?;
//!         Ok(())
//!     })
//!     .run(tauri::generate_context!())
//!     .expect("error while running tauri application");
//! ```
//!
//! 前端侧只需在挂载前安装一次 shim：
//!
//! ```ts
//! import { installWebDevBridge } from 'tauri-plugin-web-dev-bridge'
//! installWebDevBridge()
//! ```
//!
//! 在 Tauri 环境下 `installWebDevBridge()` 是**空操作**，不会影响桌面端行为。
//!
//! ## 需要端口 / 地址时
//!
//! `start()` 返回 `Result<Option<BridgeHandle>, BridgeError>`；**只有**需要知道
//! 端口 / 地址时才改用 `if let` 形式：
//!
//! ```rust,ignore
//! .setup(|app| {
//!     if let Some(handle) = tauri_plugin_web_dev_bridge::start(app)? {
//!         log::info!("web-dev-bridge 已启动：{}（端口 {}）", handle.url, handle.port);
//!     }
//!     Ok(())
//! })
//! ```
//!
//! 端口与地址也会打在启动日志里（含一行可直接复制的 `curl` 示例）。

mod auth;
mod channel;
mod descriptor;
mod dispatch;
mod error;
mod events;
mod http;
mod server;

pub use error::BridgeError;

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value as JsonValue;
use tauri::plugin::Plugin;
use tauri::{App, AppHandle, Manager, RunEvent, Wry};

/// 描述文件名（写入系统临时目录）。
///
/// 浏览器侧需要知道桥监听在哪个端口。Rust 侧把
/// `{ port, pid, url, token, app, startedAt }` 写进
/// `<temp_dir>/tauri-web-dev-bridge.json`，前端通过同源的 vite 中间件读取该文件，
/// 从而**零配置**发现端口（端口可以是系统随机分配的）。
pub const DESCRIPTOR_FILE_NAME: &str = "tauri-web-dev-bridge.json";

/// 默认监听端口。端口被占用时会自动退化为系统随机端口。
pub const DEFAULT_PORT: u16 = 6222;

/// 默认的单次 IPC 调用超时。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// 桥的运行配置。
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub(crate) port: u16,
    pub(crate) enabled: bool,
    pub(crate) allow_origin: String,
    pub(crate) descriptor_path: Option<PathBuf>,
    pub(crate) webview_label: String,
    pub(crate) timeout: Duration,
    pub(crate) require_token: bool,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            enabled: cfg!(debug_assertions),
            allow_origin: "*".to_string(),
            descriptor_path: None,
            webview_label: "main".to_string(),
            timeout: DEFAULT_TIMEOUT,
            require_token: false,
        }
    }
}

impl BridgeConfig {
    /// 监听端口（`0` 表示由系统分配）。
    pub fn port(&self) -> u16 {
        self.port
    }

    /// 桥是否启用。
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// 允许的跨域来源（`*` 表示不限制）。
    pub fn allow_origin(&self) -> &str {
        &self.allow_origin
    }

    /// 显式指定的描述文件路径。
    ///
    /// `None` 表示使用默认路径（系统临时目录）；注意环境变量
    /// `WEB_DEV_BRIDGE_DESCRIPTOR` 的优先级**更高**，实际生效的路径见
    /// [`BridgeHandle::descriptor_path`]。
    pub fn descriptor_path(&self) -> Option<&Path> {
        self.descriptor_path.as_deref()
    }

    /// 承载 IPC 的 webview 标签。
    pub fn webview_label(&self) -> &str {
        &self.webview_label
    }

    /// 单次 IPC 调用超时。
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// 是否要求携带鉴权令牌（默认 `false`——令牌是**可选**的第三层加强）。
    pub fn require_token(&self) -> bool {
        self.require_token
    }
}

/// 由插件注册、供 [`start`] 读取的应用状态。
pub struct BridgeState {
    pub(crate) config: BridgeConfig,
    pub(crate) app: AppHandle<Wry>,
    /// 插件初始化时刻（Unix 毫秒）。
    ///
    /// 在插件 `initialize` 阶段采集——那是应用生命周期里最早的时刻，
    /// 因此**近似**进程启动时刻，但不是严格的进程创建时间（跨平台取后者代价高）。
    pub(crate) started_at: u64,
}

/// 桥启动后的句柄（由 [`start`] 返回，并通过 `app.manage` 登记）。
#[derive(Clone)]
pub struct BridgeHandle {
    /// 桥**实际**监听的端口（配置端口被占用时可能是系统随机分配的）。
    pub port: u16,
    /// 桥的基地址。
    pub url: String,
    /// 本次启动的鉴权令牌（64 位小写十六进制）。
    pub token: String,
    /// 描述文件的实际路径。
    pub descriptor_path: PathBuf,
}

/// 手写 `Debug`：**令牌必须脱敏**。
///
/// `BridgeHandle` 会被 `app.manage` 登记，也会出现在各种日志与错误上下文里；
/// 派生出来的 `Debug` 会把令牌原样打出来（令牌一泄露就能调用应用的全部命令）。
impl std::fmt::Debug for BridgeHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BridgeHandle")
            .field("port", &self.port)
            .field("url", &self.url)
            .field("token", &"<redacted>")
            .field("descriptor_path", &self.descriptor_path)
            .finish()
    }
}

/// `tauri-plugin-web-dev-bridge` 的构建器。
#[derive(Debug, Clone, Default)]
pub struct Builder {
    config: BridgeConfig,
}

impl Builder {
    /// 创建默认配置的构建器。
    ///
    /// 默认行为：
    /// - 仅在 debug 构建（`cfg!(debug_assertions)`）下启用，release 构建自动跳过；
    /// - 监听 `127.0.0.1` 的 `6222` 端口（被占用时退化为随机端口）；
    /// - 允许任意来源（服务仅本机可达的 dev 工具）；
    /// - 目标 webview 为 `main`；
    /// - **不要求**携带鉴权令牌（令牌是可选的第三层加强，见 [`Builder::require_token`]）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 指定监听端口。`0` 表示由操作系统分配。
    pub fn port(mut self, port: u16) -> Self {
        self.config.port = port;
        self
    }

    /// 显式开关。默认在 release 构建下为关闭。
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.config.enabled = enabled;
        self
    }

    /// 设置允许的跨域来源（`Access-Control-Allow-Origin`）。
    pub fn allow_origin(mut self, origin: impl Into<String>) -> Self {
        self.config.allow_origin = origin.into();
        self
    }

    /// 指定描述文件写入路径。默认写入系统临时目录。
    ///
    /// 环境变量 `WEB_DEV_BRIDGE_DESCRIPTOR` 的优先级更高。
    pub fn descriptor_path(mut self, path: PathBuf) -> Self {
        self.config.descriptor_path = Some(path);
        self
    }

    /// 指定用于承载 IPC 的 webview 标签。默认 `main`。
    pub fn webview_label(mut self, label: impl Into<String>) -> Self {
        self.config.webview_label = label.into();
        self
    }

    /// 设置单次 IPC 调用超时。
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.config.timeout = timeout;
        self
    }

    /// 设置是否要求携带鉴权令牌（默认 `false`）。
    ///
    /// 令牌是**可选的第三层加强**——默认**不**要求：这是本地开发调试工具，
    /// 便利性优先。开启（传 `true`）后，除 `GET /health` 与 `OPTIONS` 外，
    /// 所有端点都必须带 `X-Bridge-Token`，否则返回 `401 unauthorized`——
    /// `curl` / 脚本**也一样**（不能只让前端带）。
    /// 令牌在**描述文件**（`<系统临时目录>/tauri-web-dev-bridge.json`）的 `token` 字段里，
    /// 每次启动重新生成。
    ///
    /// 代价：脚本每次都要多带一个头，而且令牌会随应用重启而失效。
    /// 更划算的中间档是 [`Builder::allow_origin`]：把来源收紧到 dev server，
    /// 恶意网页被 `403 forbidden origin` 挡掉，而前端与脚本**都零改动**。
    pub fn require_token(mut self, require_token: bool) -> Self {
        self.config.require_token = require_token;
        self
    }

    /// 生成插件实例。
    pub fn build(self) -> WebDevBridge {
        WebDevBridge {
            config: self.config,
        }
    }
}

/// 插件实例。
#[derive(Debug, Clone)]
pub struct WebDevBridge {
    config: BridgeConfig,
}

impl WebDevBridge {
    /// 当前配置。
    pub fn config(&self) -> &BridgeConfig {
        &self.config
    }
}

impl Plugin<Wry> for WebDevBridge {
    fn name(&self) -> &'static str {
        "web-dev-bridge"
    }

    /// 插件初始化阶段只登记配置与 AppHandle。
    ///
    /// 此时窗口/webview **尚未创建**（Tauri 先 `initialize_plugins`，再建窗口），
    /// 因此真正的启动推迟到应用自己的 `setup` 钩子——见 [`start`]。
    fn initialize(
        &mut self,
        app: &AppHandle<Wry>,
        _config: JsonValue,
    ) -> Result<(), Box<dyn std::error::Error>> {
        app.manage(BridgeState {
            config: self.config.clone(),
            app: app.clone(),
            started_at: now_millis(),
        });
        Ok(())
    }

    /// 应用退出时删除描述文件。
    ///
    /// 描述文件里有令牌，留着会让下一次运行的浏览器读到**过期**的令牌与端口。
    fn on_event(&mut self, app: &AppHandle<Wry>, event: &RunEvent) {
        if matches!(event, RunEvent::Exit) {
            remove_descriptor_on_exit(app);
        }
    }

    /// 往**真实 webview** 注入 Channel 桥接脚本。
    ///
    /// 脚本拦截回调分发：命中已认领 callback id 的消息改投给桥
    /// （通过核心事件插件的 `plugin:event|emit` 发成应用级事件），其余走官方实现。
    ///
    /// 这里**没有** `invoke_handler` / `extend_api`：本插件没有自己的 ACL 权限清单，
    /// 自定义命令在带 capability 的宿主应用里会被宿主 ACL 拒绝；
    /// 核心事件插件的 `emit` 属于 `core:event:default`，宿主零改动即可放行。
    fn initialization_script(&self) -> Option<String> {
        Some(channel::init_script())
    }
}

/// 应用退出时删除描述文件。
///
/// 抽成泛型函数是为了能用 `tauri::test` 的 `MockRuntime` 测它。
fn remove_descriptor_on_exit<R: tauri::Runtime>(app: &AppHandle<R>) {
    if let Some(handle) = app.try_state::<BridgeHandle>() {
        descriptor::remove(&handle.descriptor_path);
    }
}

/// `start()` 的前置判定结果。
#[derive(Debug, PartialEq, Eq)]
enum StartDecision {
    /// 配置为禁用：`start()` 返回 `Ok(None)`。
    Disabled,
    /// 正常启动。
    Start,
}

/// 判定 `start()` 该做什么（抽成纯函数以便单测）。
fn decide_start(
    config: &BridgeConfig,
    plugin_registered: bool,
    already_started: bool,
) -> Result<StartDecision, BridgeError> {
    if !plugin_registered {
        return Err(BridgeError::PluginNotRegistered);
    }
    if already_started {
        return Err(BridgeError::AlreadyStarted);
    }
    if !config.enabled {
        return Ok(StartDecision::Disabled);
    }
    Ok(StartDecision::Start)
}

/// 应用标识：优先用 `app.config().identifier`，取不到时退回包名。
fn resolve_app_id(identifier: String, package_name: String) -> String {
    if identifier.trim().is_empty() {
        package_name
    } else {
        identifier
    }
}

/// 当前时刻（Unix 毫秒）。
fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or_default()
}

/// 同步绑定监听套接字。
///
/// 优先使用配置的端口；端口被占用时退化为系统随机端口，
/// 此时前端只能通过描述文件发现（描述文件里写的是实际端口）。
fn bind_listener(port: u16) -> Result<std::net::TcpListener, std::io::Error> {
    let preferred = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    match std::net::TcpListener::bind(preferred) {
        Ok(listener) => Ok(listener),
        Err(error) if port != 0 => {
            log::warn!("[web-dev-bridge] 端口 {port} 不可用（{error}），改用随机端口");
            std::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        }
        Err(error) => Err(error),
    }
}

/// 生成一行**可直接复制粘贴**的调试命令（或一段平台中立的说明）。
///
/// 抽成纯函数是为了能直接单测——`log` facade 的输出不好断言，
/// 而这行命令是用户最常复制的东西，值得逐字校验。
///
/// **绝不**把令牌本身写进这行命令：启用令牌校验时只提示令牌**从哪取**
/// （描述文件里的 `token` 字段）与请求头的名字。
///
/// ## 为什么令牌情形不给一行 curl
///
/// 单引号在 Windows CMD 下是**字面量**（`JSON` 会变成非法），
/// `$(jq -r .token …)` 是 **bash 专有**语法，
/// 而 PowerShell 5.1 里的 `curl` 还是 `Invoke-WebRequest` 的别名——
/// 没有任何一行能同时在三个 shell 里跑。
/// 因此令牌情形改成**平台中立**的说明：令牌从哪取、请求头叫什么。
///
/// `token` 参数只为了让单测能证明「令牌绝不进入输出」而传进来——**刻意不使用**。
fn debug_example(port: u16, require_token: bool, descriptor_path: &Path, token: &str) -> String {
    // 令牌**只**用于让单测证明它不会泄漏；这里刻意不把它写进任何输出。
    let _ = token;

    let url = format!("http://127.0.0.1:{port}/invoke");
    let body = r#"{"cmd":"your_command","args":{}}"#;
    if require_token {
        return format!(
            "启用令牌校验：令牌在 {path} 的 token 字段，请求头为 X-Bridge-Token: <令牌>；\
             请求：POST {url}，Content-Type: application/json，body {body}",
            path = descriptor_path.display(),
        );
    }
    format!("curl -X POST {url} -H 'Content-Type: application/json' -d '{body}'")
}

/// 启动浏览器调试桥。
///
/// 需要在应用的 `setup` 钩子里调用：
///
/// ```rust,ignore
/// # fn main() {
/// tauri::Builder::default()
///     .plugin(tauri_plugin_web_dev_bridge::Builder::new().build())
///     .setup(|app| {
///         tauri_plugin_web_dev_bridge::start(app)?;
///         Ok(())
///     })
///     .run(tauri::generate_context!())
///     .expect("error while running tauri application");
/// # }
/// ```
///
/// 之所以放在这里而不是插件的 `initialize` 钩子里：
/// - `App<Wry>::invoke_key()` 是构造 IPC 消息的必备参数，而 Tauri 只在**桌面运行时**
///   的 `App` 上公开它（`AppHandle` 上没有）；
/// - 应用 `setup` 钩子执行时窗口与 webview 已创建完毕。
///
/// 返回值：
/// - `Ok(None)`：桥被禁用（`Builder::enabled(false)`）；
/// - `Ok(Some(handle))`：启动成功，`handle` 里是端口、地址、令牌与描述文件路径；
/// - `Err(error)`：插件未注册、重复启动、端口绑定失败或描述文件写入失败。
///
/// **只有需要知道端口 / 地址时**才改用 `if let` 形式
/// （`if let Some(handle) = start(app)? { … }`）；端口与地址也会打在启动日志里。
pub fn start(app: &mut App<Wry>) -> Result<Option<BridgeHandle>, BridgeError> {
    let state = app.try_state::<BridgeState>();
    let already_started = app.try_state::<BridgeHandle>().is_some();
    let config = state
        .as_ref()
        .map(|state| state.config.clone())
        .unwrap_or_default();

    match decide_start(&config, state.is_some(), already_started) {
        Ok(StartDecision::Disabled) => {
            log::info!("[web-dev-bridge] 已禁用：浏览器无法直连真实后端");
            return Ok(None);
        }
        Ok(StartDecision::Start) => {}
        Err(error) => {
            // 启动失败额外走 stderr：宿主应用未必装了日志 subscriber。
            eprintln!("[web-dev-bridge] 启动失败: {error}");
            return Err(error);
        }
    }

    let state = state.expect("已确认插件已注册");
    // `config` 稍后会被移进后台任务（`server::run`），因此先把要用到的字段取出来。
    let require_token = config.require_token;
    let handle = state.app.clone();
    let app_id = resolve_app_id(
        app.config().identifier.clone(),
        app.package_info().name.clone(),
    );
    let started_at = state.started_at;

    // 1. 同步绑定监听套接字：绑定失败必须在这里报错，
    //    不能拖到后台任务里才失败（那时应用已经带着一个死桥跑起来了）。
    let listener = match bind_listener(config.port) {
        Ok(listener) => listener,
        Err(source) => {
            let error = BridgeError::Bind {
                port: config.port,
                source,
            };
            eprintln!("[web-dev-bridge] 启动失败: {error}");
            return Err(error);
        }
    };
    if let Err(source) = listener.set_nonblocking(true) {
        let error = BridgeError::Bind {
            port: config.port,
            source,
        };
        eprintln!("[web-dev-bridge] 启动失败: {error}");
        return Err(error);
    }
    let port = listener
        .local_addr()
        .map(|address| address.port())
        .unwrap_or(config.port);
    let url = format!("http://127.0.0.1:{port}");

    // 2. 生成令牌：每次启动都换，旧令牌立刻失效。
    let token = auth::generate_token();

    // 3. 写描述文件（原子写 + 0600）：浏览器靠它发现端口与令牌。
    let descriptor_path = descriptor::descriptor_path(&config);
    let descriptor = descriptor::Descriptor {
        port,
        pid: std::process::id(),
        url: url.clone(),
        token: token.clone(),
        app: app_id.clone(),
        started_at,
    };
    if let Err(source) = descriptor::write_atomic(&descriptor_path, &descriptor) {
        let error = BridgeError::Descriptor {
            path: descriptor_path.clone(),
            source,
        };
        eprintln!("[web-dev-bridge] 启动失败: {error}");
        return Err(error);
    }

    // 4. 组装运行时上下文。
    let registry = events::EventRegistry::new(app.handle().clone());
    let context = dispatch::BridgeContext {
        app: handle,
        events: registry.clone(),
        // invoke_key 在 App 创建时生成一次并终身不变；
        // 合成 IPC 消息必须带上它，否则会被 Webview::on_message 直接丢弃。
        // 它只在桌面 `Wry` 运行时公开，因此这里是 `Option`（见 `BridgeContext`）。
        invoke_key: Some(app.invoke_key().to_string()),
        webview_label: config.webview_label.clone(),
        timeout: config.timeout,
        started_at,
        app_id,
    };

    // 5. 注册 Channel 转发监听器。
    //
    //    真实 webview 的 init script 通过核心事件插件的 `plugin:event|emit`
    //    把 Channel 消息发成应用级事件 `tauri-web-dev-bridge:channel-data`，
    //    这里接住并写进对应客户端的队列（事件名 `__tauri_channel__`）。
    //
    //    监听器持有注册表的一份克隆（内部是 `Arc`，与上下文里的是同一份状态），
    //    因此**不需要**把注册表登记成 managed state。
    //
    //    认领表用**进程级**的那一份（`channel::claims()`）：它必须与
    //    `dispatch_ipc` 登记时看到的是同一张表。
    channel::register_channel_listener(&context.app.clone(), registry.clone(), channel::claims());

    // 6. 登记句柄。
    //
    //    `manage` 重复登记会 panic，因此这一行必须放在**所有可能失败的步骤之后**；
    //    重复 `start()` 已经被上面的 `already_started` 挡住。
    let bridge_handle = BridgeHandle {
        port,
        url: url.clone(),
        token: token.clone(),
        descriptor_path: descriptor_path.clone(),
    };
    app.manage(bridge_handle.clone());

    // 7. 后台 accept 循环。
    //
    //    令牌在下面被移进后台任务，因此**先**把调试示例拼好
    //    （拼出来的字符串里**没有**令牌本身）。
    let debug_example_line = debug_example(port, require_token, &descriptor_path, &token);

    tauri::async_runtime::spawn(async move {
        // `from_std` 需要运行时的 IO 驱动，必须在异步上下文里做。
        let listener = match tokio::net::TcpListener::from_std(listener) {
            Ok(listener) => listener,
            Err(error) => {
                log::error!("[web-dev-bridge] 转换为异步监听器失败: {error}");
                return;
            }
        };
        server::run(
            listener,
            config,
            context,
            token,
            server::ServerOptions::default(),
        )
        .await;
    });

    log::info!("[web-dev-bridge] 已启动 → {url}（POST /invoke、GET /events、GET /health）");
    log::info!("[web-dev-bridge] 描述文件: {}", descriptor_path.display());
    // 给一行**可直接复制粘贴**的命令——用户不用自己去拼 URL、拼头、拼请求体。
    log::info!("[web-dev-bridge] 调试示例：{debug_example_line}");
    if !require_token {
        // 默认不开令牌时必须说清残余风险与两条收紧路径。
        // **绝不**把令牌本身写进日志。
        log::warn!(
            "[web-dev-bridge] 未启用鉴权令牌：本机任意网页均可调用应用命令（真实副作用）。\
             如需收紧，请设置 Builder::allow_origin(\"<dev server 来源>\") 或 Builder::require_token(true)"
        );
    }

    Ok(Some(bridge_handle))
}

#[cfg(test)]
mod tests {
    use super::{
        debug_example, decide_start, remove_descriptor_on_exit, resolve_app_id, BridgeConfig,
        BridgeError, BridgeHandle, Builder, StartDecision, DEFAULT_PORT,
    };
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use tauri::test::{mock_builder, mock_context, noop_assets};
    use tauri::Manager;

    #[test]
    fn start_decision_requires_a_registered_plugin() {
        let error =
            decide_start(&BridgeConfig::default(), false, false).expect_err("未注册插件时必须失败");
        assert!(matches!(error, BridgeError::PluginNotRegistered));
    }

    #[test]
    fn start_decision_rejects_a_second_start() {
        let error =
            decide_start(&BridgeConfig::default(), true, true).expect_err("重复启动必须失败");
        assert!(matches!(error, BridgeError::AlreadyStarted));
    }

    #[test]
    fn start_decision_is_disabled_when_config_says_so() {
        let config = BridgeConfig {
            enabled: false,
            ..BridgeConfig::default()
        };
        assert_eq!(
            decide_start(&config, true, false).expect("禁用不是错误"),
            StartDecision::Disabled
        );
    }

    #[test]
    fn start_decision_starts_when_enabled() {
        let config = BridgeConfig {
            enabled: true,
            ..BridgeConfig::default()
        };
        assert_eq!(
            decide_start(&config, true, false).expect("不应失败"),
            StartDecision::Start
        );
    }

    #[test]
    fn builder_exposes_every_option_through_the_config_getters() {
        let config = Builder::new()
            .port(1234)
            .enabled(true)
            .allow_origin("http://localhost:5173")
            .descriptor_path(PathBuf::from("/tmp/bridge.json"))
            .webview_label("dev")
            .timeout(Duration::from_secs(5))
            .require_token(true)
            .build()
            .config()
            .clone();

        assert_eq!(config.port(), 1234);
        assert!(config.enabled());
        assert_eq!(config.allow_origin(), "http://localhost:5173");
        assert_eq!(
            config.descriptor_path(),
            Some(PathBuf::from("/tmp/bridge.json").as_path())
        );
        assert_eq!(config.webview_label(), "dev");
        assert_eq!(config.timeout(), Duration::from_secs(5));
        assert!(config.require_token());
    }

    /// 令牌校验**默认关闭**——它是可选的第三层加强，不是默认必需项。
    #[test]
    fn token_is_optional_by_default() {
        assert!(
            !BridgeConfig::default().require_token(),
            "默认配置必须不要求令牌"
        );
        assert!(
            !Builder::new().build().config().require_token(),
            "默认构建器必须不要求令牌"
        );
    }

    /// 需要更强防护时，用 `Builder::require_token(true)` 显式开启。
    #[test]
    fn require_token_can_be_enabled_explicitly() {
        let config = Builder::new().require_token(true).build().config().clone();
        assert!(config.require_token());
    }

    #[test]
    fn default_config_uses_the_documented_port() {
        assert_eq!(BridgeConfig::default().port(), DEFAULT_PORT);
        assert_eq!(BridgeConfig::default().webview_label(), "main");
        assert_eq!(BridgeConfig::default().allow_origin(), "*");
    }

    #[test]
    fn app_id_falls_back_to_the_package_name() {
        assert_eq!(
            resolve_app_id("com.example.app".to_string(), "example".to_string()),
            "com.example.app"
        );
        assert_eq!(
            resolve_app_id(String::new(), "example".to_string()),
            "example"
        );
        assert_eq!(
            resolve_app_id("   ".to_string(), "example".to_string()),
            "example"
        );
    }

    #[test]
    fn handle_debug_redacts_the_token() {
        let token = "b".repeat(64);
        let handle = BridgeHandle {
            port: 6222,
            url: "http://127.0.0.1:6222".to_string(),
            token: token.clone(),
            descriptor_path: PathBuf::from("/tmp/bridge.json"),
        };

        let rendered = format!("{handle:?}");
        assert!(
            !rendered.contains(&token),
            "Debug 输出泄露了令牌: {rendered}"
        );
        assert!(rendered.contains("<redacted>"));
        // 其余字段照常输出。
        assert!(rendered.contains("6222"));
        assert!(rendered.contains("http://127.0.0.1:6222"));
        assert!(rendered.contains("bridge.json"));
    }

    /// README / protocol.md §8.1 里推荐的**主路径写法**必须能编译，
    /// 且**不产生任何警告**（用户项目里常有 `#![deny(warnings)]`）。
    ///
    /// 这里用同形状的闭包模拟 Tauri 的 `setup` 钩子：
    /// 闭包返回 `Result<(), Box<dyn Error>>`，`?` 作用在
    /// `Result<Option<BridgeHandle>, BridgeError>` 上，`Option` 被丢弃。
    #[test]
    fn the_documented_one_liner_setup_snippet_type_checks() {
        fn setup_like(
            start: impl Fn() -> Result<Option<BridgeHandle>, BridgeError>,
        ) -> Result<(), Box<dyn std::error::Error>> {
            start()?;
            Ok(())
        }

        let outcome = setup_like(|| {
            Ok(Some(BridgeHandle {
                port: 6222,
                url: "http://127.0.0.1:6222".to_string(),
                token: "a".repeat(64),
                descriptor_path: PathBuf::from("/tmp/bridge.json"),
            }))
        });
        assert!(outcome.is_ok(), "主路径写法应当编译并正常返回");
    }

    /// 默认（未启用令牌）时的调试示例：**不带任何令牌头**。
    #[test]
    fn debug_example_without_token_carries_no_token_header() {
        let token = "e".repeat(64);
        let command = debug_example(
            6222,
            false,
            Path::new("/tmp/tauri-web-dev-bridge.json"),
            &token,
        );
        assert!(
            command.contains("http://127.0.0.1:6222/invoke"),
            "调试示例必须指向实际端口: {command}"
        );
        assert!(
            command.contains("'Content-Type: application/json'"),
            "调试示例必须带上 JSON 协商头: {command}"
        );
        assert!(
            command.contains(r#"{"cmd":"your_command","args":{}}"#),
            "调试示例必须带一个可替换的命令体: {command}"
        );
        assert!(
            !command.contains("X-Bridge-Token"),
            "默认配置下不得出现令牌头: {command}"
        );
        assert!(command.starts_with("curl -X POST "));
    }

    /// 启用令牌校验时：提示令牌**从哪取**、请求头叫什么，
    /// 但**绝不**打印令牌本身。
    #[test]
    fn debug_example_with_token_points_at_the_descriptor() {
        let token = "c".repeat(64);
        let command = debug_example(6222, true, Path::new("/tmp/bridge.json"), &token);
        assert!(
            command.contains("X-Bridge-Token"),
            "启用令牌校验时必须提示请求头: {command}"
        );
        assert!(
            command.contains("/tmp/bridge.json"),
            "必须指出令牌在描述文件里: {command}"
        );
        assert!(
            !command.contains(&token),
            "调试示例绝不能泄露令牌: {command}"
        );
    }

    /// 令牌情形的文案必须**跨平台**：
    /// 单引号在 CMD 下是字面量、`$(jq …)` 是 bash 专有语法、
    /// PowerShell 5.1 的 `curl` 还是 `Invoke-WebRequest` 的别名——
    /// 因此**不能**给出一行只能在某个 shell 里跑的命令。
    #[test]
    fn debug_example_with_token_is_platform_neutral() {
        let token = "f".repeat(64);
        let command = debug_example(6222, true, Path::new("/tmp/bridge.json"), &token);
        assert!(
            !command.contains("jq"),
            "令牌情形不得写 bash 专有的 jq 取值: {command}"
        );
        assert!(
            !command.contains("$("),
            "令牌情形不得写 bash 专有的命令替换: {command}"
        );
        assert!(
            !command.contains("'"),
            "令牌情形不得用 CMD 下不成立的单引号: {command}"
        );
        assert!(
            command.contains("X-Bridge-Token: <令牌>"),
            "令牌情形必须写明请求头的形状: {command}"
        );
    }

    /// 令牌**绝不**进入输出：传进去的令牌既不出现，片段也不出现。
    #[test]
    fn debug_example_never_leaks_the_token() {
        let token = "b".repeat(64);
        let command = debug_example(6222, true, Path::new("/tmp/bridge.json"), &token);
        assert!(
            !command.contains(&token),
            "调试示例泄露了完整令牌: {command}"
        );
        assert!(
            !command.contains(&token[..16]),
            "调试示例泄露了令牌片段: {command}"
        );
        assert!(
            !command.contains(&token[32..]),
            "调试示例泄露了令牌片段: {command}"
        );
    }

    /// 端口必须用**实际**端口，不能写死 `6222`。
    #[test]
    fn debug_example_uses_the_actual_port() {
        let token = "a".repeat(64);
        let command = debug_example(45123, false, Path::new("/tmp/bridge.json"), &token);
        assert!(
            command.contains("http://127.0.0.1:45123/invoke"),
            "调试示例必须用实际端口: {command}"
        );
        assert!(
            !command.contains("6222"),
            "调试示例不得写死默认端口: {command}"
        );

        let with_token = debug_example(45123, true, Path::new("/tmp/bridge.json"), &token);
        assert!(
            with_token.contains("45123"),
            "令牌情形也必须用实际端口: {with_token}"
        );
        assert!(
            !with_token.contains("6222"),
            "令牌情形不得写死默认端口: {with_token}"
        );
    }

    #[test]
    fn exit_removes_the_descriptor_file() {
        let app = mock_builder()
            .build(mock_context(noop_assets()))
            .expect("构建 mock 应用");

        let dir = std::env::temp_dir().join("web-dev-bridge-test-exit");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let path = dir.join("bridge.json");
        std::fs::write(&path, "{}").expect("写入描述文件");

        app.manage(BridgeHandle {
            port: 6222,
            url: "http://127.0.0.1:6222".to_string(),
            token: "a".repeat(64),
            descriptor_path: path.clone(),
        });

        remove_descriptor_on_exit(app.handle());
        assert!(!path.exists());
    }
}
