import type { BridgeDescriptor, BridgeEvent, InvokeOptions } from './types';
/** 事件流通道。 */
export type EventStreamListener = (event: BridgeEvent) => void;
/** 一次事件拉取的结果。 */
export interface EventPollResult {
    /** 新的游标（下次带上即可）。 */
    cursor: number;
    /** 自上次成功拉取以来因队列溢出被丢弃的事件数。 */
    dropped: number;
    /** 本次拉到的件。 */
    events: BridgeEvent[];
}
/** 默认的事件轮询间隔（毫秒）。 */
export declare const DEFAULT_EVENT_POLL_INTERVAL_MS = 1000;
/** 桥返回 HTTP 错误时抛出的异常。 */
export declare class BridgeHttpError extends Error {
    /** HTTP 状态码。 */
    readonly status: number;
    constructor(message: string, status: number);
}
/** 网络层失败（`fetch` 抛错）时抛出的异常。 */
export declare class BridgeNetworkError extends Error {
    /** 原始异常。 */
    readonly originalError: unknown;
    constructor(message: string, originalError?: unknown);
}
/**
 * 请求超时（被 `AbortSignal` 中止）时抛出的异常。
 *
 * 与 `BridgeNetworkError` **刻意分开**：超时只说明「客户端等不下去了」，
 * 并不代表桥不可达——命令很可能仍在 Rust 侧继续执行。
 * 因此超时**不会**让描述信息失效、**不会**触发重发现与重试，
 * 否则同一条写命令会被执行两遍。
 */
export declare class BridgeTimeoutError extends Error {
    /** 超时阈值（毫秒）。 */
    readonly timeoutMs: number;
    /** 原始异常。 */
    readonly originalError: unknown;
    constructor(message: string, timeoutMs: number, originalError?: unknown);
}
/** 传输层的构造参数。 */
export interface BridgeTransportOptions {
    /**
     * 本客户端的标识（`clientId`）。
     *
     * **必须由调用方取一次后传进来**，传输层内部**不再**自己取：
     * `getClientId()` 在 sessionStorage 不可用时（隐私模式 / 沙箱 iframe /
     * 存储被禁用）每次调用都会**新生成**一个随机 id。若传输层每次请求都重新取，
     * 句柄里的 id、`/invoke` 用的 id、`/events` 用的 id 三者互不相同 →
     * Rust 侧把订阅注册在 B、浏览器却轮询 C → **一条事件都收不到且无任何报错**。
     */
    clientId: string;
    /** 解析桥的描述信息（由 `index.ts` 负责缓存与失效）。 */
    resolveDescriptor: () => Promise<BridgeDescriptor | null>;
    /** 注入的 fetch 实现（测试用）。 */
    fetchImpl?: typeof fetch;
    /** 让缓存的描述信息失效（桥重启后 token 与端口都会变）。 */
    invalidate?: () => void;
    /** 显式指定鉴权令牌，优先于描述文件里的令牌。 */
    token?: string;
    /** 单次请求的超时（毫秒），默认 35000。 */
    timeoutMs?: number;
    /**
     * 调用方显式指定的端口（**仅用于错误提示**）。
     *
     * 显式端口探测失败时**不回退**，因此错误文案必须说清「配置的端口上没有桥」，
     * 而不能建议「注册 vite 插件」——那条建议只对默认端口场景有意义。
     */
    explicitPort?: number;
    /**
     * 调用方显式指定的基地址（**仅用于错误提示**）。
     *
     * 显式 `baseUrl` **不探测、不回退**（见 `src/discovery.ts`），
     * 因此「这个地址上没有桥」只有等**真正的网络请求失败**时才知道——
     * 这时用它组装可执行文案（「配置的地址 X 上没有桥」+ 下一步）。
     */
    explicitBaseUrl?: string;
    /**
     * 兜底探测的端口（**仅用于错误提示**）。
     *
     * 默认情形下的「未找到调试桥」文案要说清**实际探测的是哪个端口**，
     * 不能写死 `6222`——`fallbackPort` 是公开可配的。
     */
    fallbackPort?: number;
}
/** 「未找到调试桥」时用来生成可执行提示的上下文。 */
export interface NotFoundHints {
    /** 调用方显式指定的端口。 */
    explicitPort?: number;
    /** 兜底探测的端口（默认 `DEFAULT_BRIDGE_PORT`）。 */
    fallbackPort?: number;
}
/**
 * 生成「未找到调试桥」的错误文案。
 *
 * 用户卡住时最常见的两个原因是：
 * 1. **桌面应用没启动**——桥活在应用进程里；
 * 2. **兜底探测端口被占用、Rust 侧用了随机端口**，而前端没注册 vite 插件，
 *    只能靠兜底探测（探不到）。
 *
 * 因此文案必须**直接给出下一步动作**，而不是只描述现象。
 * 显式指定了 `port` 时另作提示：显式端口探测失败**不回退**，
 * 「注册 vite 插件」那条建议在那里**不适用**。
 *
 * > **显式 `baseUrl` 不在这里**：它**不探测、不回退**，因此永远走不到
 * > 「未找到调试桥」这条路（见 `src/discovery.ts`）；对应文案在
 * > **网络失败**路径上组装（见 `BridgeTransport.buildNetworkFailureMessage`）。
 */
export declare function buildNotFoundMessage(hints?: NotFoundHints): string;
/**
 * 与桥通信的传输层。
 *
 * - 命令调用走 `POST /invoke`（同步、易用 curl 调试）；
 * - 事件流走 `GET /events`（短轮询，避免长连接让自动化工具的 networkidle 判定无法达成）。
 */
export declare class BridgeTransport {
    private readonly clientId;
    private readonly resolveDescriptor;
    private readonly fetchImpl?;
    private readonly invalidate?;
    private readonly token?;
    private readonly timeoutMs;
    private readonly notFoundHints;
    private readonly explicitBaseUrl?;
    constructor(options: BridgeTransportOptions);
    private get fetch();
    /** 请求头（鉴权令牌 + JSON 协商）。 */
    private buildHeaders;
    /**
     * 组装网络失败时的文案。
     *
     * 显式 `baseUrl` **不探测、不回退**（见 `src/discovery.ts`），
     * 所以「这个地址上没有桥」只有等**真正发请求失败**时才知道——
     * 这时必须说清「配置的地址 X 上没有桥」并给出下一步，
     * 而不是把 `ECONNREFUSED` 之类的底层细节甩给用户当主文案。
     */
    private buildNetworkFailureMessage;
    /**
     * 调用一个后端命令。
     *
     * 失败时以**原始错误负载** reject——与 Tauri 官方 `invoke` 的语义一致，
     * 这样业务代码里的 `catch (e)` 无需区分两种错误来源。
     */
    invoke<T>(cmd: string, args?: Record<string, unknown>, options?: InvokeOptions): Promise<T>;
    /**
     * 拉取自 `since` 之后的事件。
     */
    pollEvents(since: number): Promise<EventPollResult>;
    /**
     * 统一的「解析描述信息 → 发请求 → 失效后重试一次」流程。
     */
    private withRediscovery;
    private performInvoke;
    private performPollEvents;
    private readEnvelope;
    /**
     * 启动事件轮询，返回一个停止函数。
     *
     * 用 `setTimeout` 串联而非 `setInterval`，避免上一次请求未完成时叠加上一次。
     *
     * 页面不可见（`document.visibilityState === 'hidden'`）时暂停轮询，
     * 重新可见后立即拉一次——后台标签页没必要持续打扰本机上的桥。
     */
    startEventPolling(listener: EventStreamListener, intervalMs?: number): () => void;
}
//# sourceMappingURL=transport.d.ts.map