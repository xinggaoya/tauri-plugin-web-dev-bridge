/**
 * 请求超时。
 *
 * `AbortSignal.timeout()` 在部分运行环境（老浏览器、部分测试环境）里并不存在，
 * 因此这里做能力检测，缺失时退回手写的 `AbortController` + `setTimeout`。
 */
/** 创建一个带超时的请求句柄。 */
export function createTimeout(timeoutMs) {
    const signalCtor = globalThis.AbortSignal;
    if (signalCtor && typeof signalCtor.timeout === 'function') {
        try {
            return { signal: signalCtor.timeout(timeoutMs), clear: () => undefined };
        }
        catch {
            // 环境不支持时（例如某些 polyfill）继续走兜底分支。
        }
    }
    const controllerCtor = globalThis
        .AbortController;
    if (typeof controllerCtor !== 'function') {
        return { signal: undefined, clear: () => undefined };
    }
    const controller = new controllerCtor();
    const timer = setTimeout(() => controller.abort(), timeoutMs);
    return {
        signal: controller.signal,
        clear: () => clearTimeout(timer),
    };
}
//# sourceMappingURL=timeout.js.map