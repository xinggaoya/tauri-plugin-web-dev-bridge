/**
 * 桥的常量。Rust 侧与前端必须保持一致。
 */
/**
 * 描述文件名（位于系统临时目录）。
 *
 * Rust 侧启动后写入 `{ port, pid, url, token, app, startedAt }`，浏览器侧经 vite 中间件读取，
 * 从而在 Rust 侧使用随机端口时也能**零配置**发现桥。
 */
export declare const BRIDGE_DESCRIPTOR_FILE = "tauri-web-dev-bridge.json";
/**
 * 描述文件路径的环境变量覆盖名。
 *
 * Rust 侧与 vite 插件都读它；存在时**优先于**默认路径（以及显式传入的路径）。
 */
export declare const DESCRIPTOR_PATH_ENV = "WEB_DEV_BRIDGE_DESCRIPTOR";
/**
 * 兜底探测端口。
 *
 * Rust 侧默认优先尝试绑定此端口；端口被占用时自动退化为系统随机端口，
 * 此时只能通过描述文件发现。
 */
export declare const DEFAULT_BRIDGE_PORT = 6222;
/** 同源发现路由（由 `webDevBridgeVitePlugin()` 提供）。 */
export declare const DISCOVERY_ROUTE = "/__tauri_dev_bridge__/info";
/** 客户端标识在 sessionStorage 中的键。 */
export declare const CLIENT_ID_STORAGE_KEY = "__tauri_web_dev_bridge_client_id__";
/**
 * 鉴权令牌头。
 *
 * 桥**默认不要求**令牌（`Builder::require_token(true)` 才开启校验）。
 * 前端在**有**令牌时带上它（描述文件里的，或调用方显式传入的）——
 * 服务端默认忽略这个头，因此日后开启令牌校验时前端**无需改动**。
 */
export declare const BRIDGE_TOKEN_HEADER = "X-Bridge-Token";
/** Channel 桥接使用的事件名（payload 形状见协议契约）。 */
export declare const CHANNEL_EVENT_NAME = "__tauri_channel__";
/** 单次命令调用的默认超时（毫秒）。 */
export declare const DEFAULT_INVOKE_TIMEOUT_MS = 35000;
/** 探活（`GET /health`）的默认超时（毫秒）。 */
export declare const DEFAULT_PROBE_TIMEOUT_MS = 5000;
/**
 * `/health` 响应里的桥标识。
 *
 * 探活时必须校验它——否则任何占用该端口的本地服务都会被误认成桥。
 */
export declare const BRIDGE_HEALTH_MARKER = "tauri-plugin-web-dev-bridge";
//# sourceMappingURL=constants.d.ts.map