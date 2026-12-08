/**
 * 请求超时。
 *
 * `AbortSignal.timeout()` 在部分运行环境（老浏览器、部分测试环境）里并不存在，
 * 因此这里做能力检测，缺失时退回手写的 `AbortController` + `setTimeout`。
 */

/** 一次请求的超时句柄。 */
export interface TimeoutHandle {
  /** 传给 `fetch` 的信号；环境完全不支持时为 `undefined`。 */
  readonly signal: AbortSignal | undefined
  /** 请求结束后清理定时器。 */
  clear(): void
}

/** 创建一个带超时的请求句柄。 */
export function createTimeout(timeoutMs: number): TimeoutHandle {
  const signalCtor = (
    globalThis as { AbortSignal?: { timeout?: (milliseconds: number) => AbortSignal } }
  ).AbortSignal

  if (signalCtor && typeof signalCtor.timeout === 'function') {
    try {
      return { signal: signalCtor.timeout(timeoutMs), clear: () => undefined }
    } catch {
      // 环境不支持时（例如某些 polyfill）继续走兜底分支。
    }
  }

  const controllerCtor = (globalThis as { AbortController?: new () => AbortController })
    .AbortController

  if (typeof controllerCtor !== 'function') {
    return { signal: undefined, clear: () => undefined }
  }

  const controller = new controllerCtor()
  const timer = setTimeout(() => controller.abort(), timeoutMs)

  return {
    signal: controller.signal,
    clear: () => clearTimeout(timer),
  }
}
