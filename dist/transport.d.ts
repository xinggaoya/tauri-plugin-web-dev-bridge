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
}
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
    constructor(options: BridgeTransportOptions);
    private get fetch();
    /** 请求头（鉴权令牌 + JSON 协商）。 */
    private buildHeaders;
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