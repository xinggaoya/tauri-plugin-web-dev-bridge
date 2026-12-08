/**
 * 请求超时。
 *
 * `AbortSignal.timeout()` 在部分运行环境（老浏览器、部分测试环境）里并不存在，
 * 因此这里做能力检测，缺失时退回手写的 `AbortController` + `setTimeout`。
 */
/** 一次请求的超时句柄。 */
export interface TimeoutHandle {
    /** 传给 `fetch` 的信号；环境完全不支持时为 `undefined`。 */
    readonly signal: AbortSignal | undefined;
    /** 请求结束后清理定时器。 */
    clear(): void;
}
/** 创建一个带超时的请求句柄。 */
export declare function createTimeout(timeoutMs: number): TimeoutHandle;
//# sourceMappingURL=timeout.d.ts.map