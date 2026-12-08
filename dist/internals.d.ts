import type { BridgeTransport } from './transport';
import type { BridgeEvent, TauriInternals } from './types';
/** 事件插件的内部对象（`window.__TAURI_EVENT_PLUGIN_INTERNALS__`）。 */
export interface EventPluginInternals {
    unregisterListener(event: string, eventId: number): void;
}
/** shim 的整体产物。 */
export interface TauriInternalsBundle {
    /** 注入 `window.__TAURI_INTERNALS__`。 */
    internals: TauriInternals;
    /** 注入 `window.__TAURI_EVENT_PLUGIN_INTERNALS__`。 */
    eventPluginInternals: EventPluginInternals;
    /** 把桥推送的事件分发给已注册的回调。 */
    dispatchEvent(event: BridgeEvent): void;
}
/** 创建 internals 所需的参数。 */
export interface CreateInternalsOptions {
    /** 与桥通信的传输层。 */
    transport: BridgeTransport;
    /** 承载 IPC 的窗口标签。 */
    windowLabel: string;
    /** 承载 IPC 的 webview 标签，默认与 `windowLabel` 相同。 */
    webviewLabel?: string;
    /** 首次订阅事件时回调（用于懒启动事件轮询）。 */
    onEventSubscribed?: () => void;
    /** callback id 分配器（默认随机 u32；测试可注入）。 */
    callbackIds?: CallbackIdAllocator;
}
/**
 * callback id 分配器。
 *
 * 分配出去的 id 会被官方 `@tauri-apps/api` 的 `Channel` 序列化成
 * `__CHANNEL__:<id>`，并最终在**真实 webview** 里被认领。
 */
export interface CallbackIdAllocator {
    /** 分配一个新的 callback id（`> 0` 的 u32）。 */
    next(): number;
}
/** 分配器的可替换依赖（测试用）。 */
export interface CallbackIdAllocatorOptions {
    /**
     * 随机源：返回随机的 u32。
     *
     * 返回 `null` 表示「随机能力不可用」，此时走兜底路径。
     */
    random?: () => number | null;
    /** 本页的随机种子（兜底路径用；缺省取模块级种子）。 */
    seed?: number;
}
/**
 * 创建一个 callback id 分配器。
 *
 * ## 为什么必须是随机 id
 *
 * 真实 webview 里的 Channel 认领表是**整个 webview 共享**的，键**只有数字 id**。
 * 浏览器侧若用「从 1 开始递增」的 id，两个标签页的第一个 Channel 都会是 `1`
 * → 后认领者覆盖先认领者 → 先认领者永远收不到消息，
 * 后认领者却收到先认领者的负载（跨客户端错投 + 数据泄漏）。
 *
 * 因此这里与官方 `tauri/scripts/core.js` 保持一致：**随机 u32**。
 *
 * ## 兜底路径
 *
 * `crypto.getRandomValues` 不可用时退回「per-page 随机种子 + 计数器」：
 * `id = (seed ^ (++counter)) >>> 0`。种子在**模块初始化**时生成一次，
 * 因此不同页面的序列不会相同。
 */
export declare function createCallbackIdAllocator(options?: CallbackIdAllocatorOptions): CallbackIdAllocator;
/**
 * 构造一份 `window.__TAURI_INTERNALS__` 的浏览器实现。
 *
 * 官方 `@tauri-apps/api` 的所有能力最终都收敛到这一个对象上
 * （`invoke` / `transformCallback` / `runCallback` / `convertFileSrc`），
 * 因此只要把它替换掉，**业务代码一行都不用改**就能在普通浏览器里跑起来。
 *
 * 事件插件命令（`plugin:event|listen` / `plugin:event|unlisten`）在这里**本地处理**：
 * 官方实现会把回调注册进真实 WebView 的 JS 侧，浏览器里没有那个上下文；
 * 这里改为在浏览器内维护回调表，事件负载则经轮询通道送达。
 */
export declare function createTauriInternals(options: CreateInternalsOptions): TauriInternalsBundle;
//# sourceMappingURL=internals.d.ts.map