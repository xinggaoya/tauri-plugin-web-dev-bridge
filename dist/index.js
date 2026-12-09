import { discoverBridge, getClientId, waitForBridge } from './discovery';
import { DEFAULT_BRIDGE_PORT } from './constants';
import { createTauriInternals } from './internals';
import { BridgeTransport } from './transport';
export { getClientId } from './discovery';
export { BRIDGE_TOKEN_HEADER, CHANNEL_EVENT_NAME, DEFAULT_INVOKE_TIMEOUT_MS, DEFAULT_PROBE_TIMEOUT_MS, } from './constants';
/** 是否运行在 Tauri 环境里。 */
export function isTauriRuntime() {
    const scope = globalThis;
    // 我们自己的 shim 也会注入 `__TAURI_INTERNALS__`——那不是真实的 Tauri 环境。
    if (scope.__TAURI_DEV_BRIDGE__)
        return false;
    return Boolean(scope.isTauri || scope.__TAURI_INTERNALS__);
}
/**
 * 安装浏览器侧 shim。
 *
 * 在 Tauri 环境里这是**空操作**——真实环境已经有官方 `__TAURI_INTERNALS__`，
 * 覆盖它会破坏桌面端行为。
 *
 * 在普通浏览器里，它会接管 `window.__TAURI_INTERNALS__`，
 * 把 `@tauri-apps/api` 发出的每一次 `invoke` 转发给本地调试桥，
 * 从而让页面拿到**真实后端**的数据与事件。
 *
 * ```ts
 * import { installWebDevBridge } from 'tauri-plugin-web-dev-bridge'
 *
 * installWebDevBridge()
 * ```
 */
export function installWebDevBridge(options = {}) {
    const scope = globalThis;
    // 重复安装时返回同一个句柄：重复注入会覆盖掉正在工作的 shim，
    // 让业务代码手里的回调表与轮询状态对不上。
    const existing = scope.__TAURI_DEV_BRIDGE__;
    if (existing)
        return existing;
    if (isTauriRuntime()) {
        return {
            installed: false,
            clientId: getClientId(),
            ready: async () => null,
            dispose: () => undefined,
        };
    }
    // 客户端标识**只取一次**：sessionStorage 不可用时（隐私模式 / 沙箱 iframe /
    // 存储被禁用）`getClientId()` 每次调用都会新生成一个随机 id。
    // 若后续各处再取一次，句柄里的 id、`/invoke` 用的 id、`/events` 用的 id
    // 三者互不相同 → Rust 侧订阅注册在一个客户端、浏览器轮询另一个客户端
    // → **一条事件都收不到且没有任何报错**。
    const clientId = getClientId();
    let cached = null;
    let pending = null;
    /** 丢掉缓存的描述信息（桥重启后端口与 token 都会变）。 */
    const invalidate = () => {
        cached = null;
        pending = null;
    };
    const resolveDescriptor = () => {
        if (cached)
            return Promise.resolve(cached);
        if (!pending) {
            const current = waitForBridge({
                baseUrl: options.baseUrl,
                port: options.port,
                discoveryRoute: options.discoveryRoute,
                fallbackPort: options.fallbackPort,
                timeoutMs: options.timeoutMs,
                probeTimeoutMs: options.probeTimeoutMs,
                fetchImpl: options.fetchImpl,
            }).then((descriptor) => {
                // 期间可能被 `invalidate()` 作废了——这时不要把陈旧结果写回缓存。
                if (pending === current) {
                    pending = null;
                    if (descriptor)
                        cached = descriptor;
                }
                return descriptor;
            });
            pending = current;
        }
        return pending;
    };
    const transport = new BridgeTransport({
        clientId,
        resolveDescriptor,
        fetchImpl: options.fetchImpl,
        invalidate,
        token: options.token,
        timeoutMs: options.invokeTimeoutMs,
        // 显式指定的地址 / 端口只用于**错误文案**：
        // - 显式端口探测失败**不回退**，因此不能给「注册 vite 插件」的建议；
        // - 显式 baseUrl **不探测、不回退**，「这个地址上没有桥」只有等
        //   **网络失败**时才知道（见 `src/transport.ts`）。
        explicitPort: options.port,
        explicitBaseUrl: options.baseUrl,
        // 兜底探测端口：默认情形下的「未找到调试桥」文案要说清
        // **实际探测的是哪个端口**（`fallbackPort` 是公开可配的选项）。
        fallbackPort: options.fallbackPort ?? DEFAULT_BRIDGE_PORT,
    });
    const windowLabel = options.windowLabel ?? 'main';
    const webviewLabel = options.webviewLabel ?? windowLabel;
    let closeEventPolling = null;
    let startEventPolling = null;
    const bundle = createTauriInternals({
        transport,
        windowLabel,
        webviewLabel,
        // 事件轮询**懒启动**：首次 `plugin:event|listen` 之后才开始，
        // 没订阅事件的页面完全不必打扰本机上的桥。
        onEventSubscribed: () => startEventPolling?.(),
    });
    startEventPolling = () => {
        if (closeEventPolling || options.events === false)
            return;
        closeEventPolling = transport.startEventPolling((event) => bundle.dispatchEvent(event), options.eventPollIntervalMs);
    };
    scope.__TAURI_INTERNALS__ = bundle.internals;
    scope.__TAURI_EVENT_PLUGIN_INTERNALS__ = bundle.eventPluginInternals;
    const handle = {
        installed: true,
        clientId,
        ready: async () => resolveDescriptor(),
        dispose: () => {
            closeEventPolling?.();
            closeEventPolling = null;
            delete scope.__TAURI_INTERNALS__;
            delete scope.__TAURI_EVENT_PLUGIN_INTERNALS__;
            delete scope.__TAURI_DEV_BRIDGE__;
        },
    };
    // 暴露给调试工具 / 自动化测试：可以直接查询桥状态与客户端标识。
    scope.__TAURI_DEV_BRIDGE__ = handle;
    return handle;
}
export { discoverBridge, waitForBridge };
//# sourceMappingURL=index.js.map