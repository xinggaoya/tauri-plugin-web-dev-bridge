import { BRIDGE_TOKEN_HEADER, DEFAULT_BRIDGE_PORT, DEFAULT_INVOKE_TIMEOUT_MS } from './constants';
import { base64ToArrayBuffer, serializeInvokeArgs } from './serialize';
import { createTimeout } from './timeout';
/** 默认的事件轮询间隔（毫秒）。 */
export const DEFAULT_EVENT_POLL_INTERVAL_MS = 1000;
/** 桥返回 HTTP 错误时抛出的异常。 */
export class BridgeHttpError extends Error {
    constructor(message, status) {
        super(message);
        /** HTTP 状态码。 */
        Object.defineProperty(this, "status", {
            enumerable: true,
            configurable: true,
            writable: true,
            value: void 0
        });
        this.name = 'BridgeHttpError';
        this.status = status;
    }
}
/** 网络层失败（`fetch` 抛错）时抛出的异常。 */
export class BridgeNetworkError extends Error {
    constructor(message, originalError) {
        super(message);
        /** 原始异常。 */
        Object.defineProperty(this, "originalError", {
            enumerable: true,
            configurable: true,
            writable: true,
            value: void 0
        });
        this.name = 'BridgeNetworkError';
        this.originalError = originalError;
    }
}
/**
 * 请求超时（被 `AbortSignal` 中止）时抛出的异常。
 *
 * 与 `BridgeNetworkError` **刻意分开**：超时只说明「客户端等不下去了」，
 * 并不代表桥不可达——命令很可能仍在 Rust 侧继续执行。
 * 因此超时**不会**让描述信息失效、**不会**触发重发现与重试，
 * 否则同一条写命令会被执行两遍。
 */
export class BridgeTimeoutError extends Error {
    constructor(message, timeoutMs, originalError) {
        super(message);
        /** 超时阈值（毫秒）。 */
        Object.defineProperty(this, "timeoutMs", {
            enumerable: true,
            configurable: true,
            writable: true,
            value: void 0
        });
        /** 原始异常。 */
        Object.defineProperty(this, "originalError", {
            enumerable: true,
            configurable: true,
            writable: true,
            value: void 0
        });
        this.name = 'BridgeTimeoutError';
        this.timeoutMs = timeoutMs;
        this.originalError = originalError;
    }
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
export function buildNotFoundMessage(hints = {}) {
    const head = '[web-dev-bridge] 未找到调试桥';
    if (hints.explicitPort !== undefined) {
        return (`${head}：配置的端口 ${hints.explicitPort} 上没有桥。` +
            '请确认桌面应用已启动（`pnpm tauri dev`），或换一个端口。');
    }
    const fallbackPort = hints.fallbackPort ?? DEFAULT_BRIDGE_PORT;
    return [
        `${head}。请按顺序排查：`,
        '1) 桌面应用未启动 → 运行 `pnpm tauri dev`；',
        `2) 应用已启动但桥可能用了随机端口（兜底探测端口 ${fallbackPort} 被占用）→ ` +
            '在 vite.config.ts 注册 `webDevBridgeVitePlugin()`，或给 installWebDevBridge 显式传 `port`。',
    ].join('\n');
}
/**
 * 生成 `401`（unauthorized）的可执行文案。
 *
 * 默认配置下**不要求**令牌（`Builder::require_token(true)` 才开启校验），
 * 因此 `401` 几乎必然意味着「**桥开启了令牌校验，但前端没拿到令牌**」：
 * 前端只有在**同源发现路由**那条路上才拿得到描述文件里的令牌
 * （兜底探测端口拿到的描述信息里**没有**令牌）。
 */
function buildUnauthorizedMessage(subject) {
    return (`[web-dev-bridge] ${subject}：HTTP 401 —— ` +
        '桥要求鉴权令牌，但前端没拿到令牌。' +
        '请在 vite.config.ts 注册 `webDevBridgeVitePlugin()`，' +
        '或给 `installWebDevBridge({ token })` 显式传入令牌。');
}
/** 把任意异常转成可读文本。 */
function describeError(error) {
    if (error instanceof Error)
        return error.message;
    if (typeof error === 'string')
        return error;
    return String(error);
}
/** 取异常的 `name`（`DOMException` 在部分环境里不是 `Error` 的子类）。 */
function errorName(error) {
    if (!error || typeof error !== 'object')
        return '';
    const name = error.name;
    return typeof name === 'string' ? name : '';
}
/**
 * 判断异常是否来自「超时中止」。
 *
 * - `AbortSignal.timeout()` 触发时，`fetch` 拒绝的异常 `name` 为 `TimeoutError`；
 * - 手写 `AbortController.abort()` 触发时，`name` 为 `AbortError`。
 *
 * 另有一种实现只把 signal 标记为 aborted、抛出的却是通用网络异常，
 * 因此再兜底检查一次 signal 状态——这个 signal 只有我们自己的超时定时器会中止它。
 */
function isAbortError(error, signal) {
    const name = errorName(error);
    if (name === 'TimeoutError' || name === 'AbortError')
        return true;
    return Boolean(signal?.aborted);
}
/**
 * 判断错误是否意味着「缓存的描述信息已经失效」。
 *
 * 桥重启后端口与 token 都会变，此时必须丢掉旧描述信息重新发现一次。
 *
 * 超时**不算**失效：桥可能完全正常，只是这次请求太慢。
 * 重试会让仍在执行的写命令跑第二遍。
 *
 * ## 关于 `403`
 *
 * `403` 也会触发一次「失效 + 重新发现 + 重试」，但它**也可能**来自
 * `Host` / `Origin` 不匹配（见 protocol.md §1.4 / §1.5）——
 * 那种情况下重试**必然**同样失败（重试的是同一条逻辑，只是换了端口）。
 * 这是**有意的取舍**：`403` 在实践中绝大多数意味着「令牌/端口已过期」
 * （桥重启后旧令牌失效），而 `Host` / `Origin` 不匹配是**配置错误**，
 * 用户会从错误信息里直接看到 `forbidden host` / `forbidden origin`，
 * 多这一次重试的代价（一次额外的发现请求）可以接受。
 */
function isStaleDescriptorError(error) {
    if (error instanceof BridgeTimeoutError)
        return false;
    if (error instanceof BridgeNetworkError)
        return true;
    if (error instanceof BridgeHttpError)
        return error.status === 401 || error.status === 403;
    return false;
}
/**
 * 与桥通信的传输层。
 *
 * - 命令调用走 `POST /invoke`（同步、易用 curl 调试）；
 * - 事件流走 `GET /events`（短轮询，避免长连接让自动化工具的 networkidle 判定无法达成）。
 */
export class BridgeTransport {
    constructor(options) {
        Object.defineProperty(this, "clientId", {
            enumerable: true,
            configurable: true,
            writable: true,
            value: void 0
        });
        Object.defineProperty(this, "resolveDescriptor", {
            enumerable: true,
            configurable: true,
            writable: true,
            value: void 0
        });
        Object.defineProperty(this, "fetchImpl", {
            enumerable: true,
            configurable: true,
            writable: true,
            value: void 0
        });
        Object.defineProperty(this, "invalidate", {
            enumerable: true,
            configurable: true,
            writable: true,
            value: void 0
        });
        Object.defineProperty(this, "token", {
            enumerable: true,
            configurable: true,
            writable: true,
            value: void 0
        });
        Object.defineProperty(this, "timeoutMs", {
            enumerable: true,
            configurable: true,
            writable: true,
            value: void 0
        });
        Object.defineProperty(this, "notFoundHints", {
            enumerable: true,
            configurable: true,
            writable: true,
            value: void 0
        });
        Object.defineProperty(this, "explicitBaseUrl", {
            enumerable: true,
            configurable: true,
            writable: true,
            value: void 0
        });
        this.clientId = options.clientId;
        this.resolveDescriptor = options.resolveDescriptor;
        this.fetchImpl = options.fetchImpl;
        this.invalidate = options.invalidate;
        this.token = options.token;
        this.timeoutMs = options.timeoutMs ?? DEFAULT_INVOKE_TIMEOUT_MS;
        this.explicitBaseUrl = options.explicitBaseUrl;
        this.notFoundHints = {
            explicitPort: options.explicitPort,
            fallbackPort: options.fallbackPort,
        };
    }
    get fetch() {
        if (this.fetchImpl)
            return this.fetchImpl;
        if (typeof fetch === 'function')
            return fetch.bind(globalThis);
        throw new Error('[web-dev-bridge] 当前环境没有 fetch');
    }
    /** 请求头（鉴权令牌 + JSON 协商）。 */
    buildHeaders(descriptor, json) {
        const headers = { Accept: 'application/json' };
        if (json)
            headers['Content-Type'] = 'application/json';
        const token = this.token ?? descriptor.token;
        if (token)
            headers[BRIDGE_TOKEN_HEADER] = token;
        return headers;
    }
    /**
     * 组装网络失败时的文案。
     *
     * 显式 `baseUrl` **不探测、不回退**（见 `src/discovery.ts`），
     * 所以「这个地址上没有桥」只有等**真正发请求失败**时才知道——
     * 这时必须说清「配置的地址 X 上没有桥」并给出下一步，
     * 而不是把 `ECONNREFUSED` 之类的底层细节甩给用户当主文案。
     */
    buildNetworkFailureMessage(subject, detail) {
        if (this.explicitBaseUrl) {
            return (`[web-dev-bridge] ${subject}：配置的地址 ${this.explicitBaseUrl} 上没有桥` +
                '（连接被拒绝或不可达）。请确认桌面应用已启动（`pnpm tauri dev`），' +
                `或换一个正确的地址。技术细节：${detail}`);
        }
        return `[web-dev-bridge] ${subject}：${detail}`;
    }
    /**
     * 调用一个后端命令。
     *
     * 失败时以**原始错误负载** reject——与 Tauri 官方 `invoke` 的语义一致，
     * 这样业务代码里的 `catch (e)` 无需区分两种错误来源。
     */
    async invoke(cmd, args = {}, options) {
        return this.withRediscovery((descriptor) => this.performInvoke(descriptor, cmd, args, options), `命令 ${cmd}`);
    }
    /**
     * 拉取自 `since` 之后的事件。
     */
    async pollEvents(since) {
        return this.withRediscovery((descriptor) => this.performPollEvents(descriptor, since), '拉取事件');
    }
    /**
     * 统一的「解析描述信息 → 发请求 → 失效后重试一次」流程。
     */
    async withRediscovery(run, label) {
        const descriptor = await this.resolveDescriptor();
        if (!descriptor)
            throw new Error(buildNotFoundMessage(this.notFoundHints));
        try {
            return await run(descriptor);
        }
        catch (error) {
            if (!isStaleDescriptorError(error))
                throw error;
            // 桥可能已经重启（端口与 token 都变了）：丢掉旧描述信息，重新发现一次再重试。
            this.invalidate?.();
            const fresh = await this.resolveDescriptor();
            if (!fresh) {
                throw new Error(`[web-dev-bridge] ${label} 失败：${describeError(error)}；且重新发现调试桥失败。`);
            }
            try {
                return await run(fresh);
            }
            catch (retryError) {
                if (isStaleDescriptorError(retryError)) {
                    throw new Error(`[web-dev-bridge] ${label} 失败：${describeError(retryError)}`);
                }
                throw retryError;
            }
        }
    }
    async performInvoke(descriptor, cmd, args, options) {
        const payload = serializeInvokeArgs(args);
        const body = { cmd, clientId: this.clientId, ...payload };
        if (options?.headers && Object.keys(options.headers).length > 0) {
            body.headers = { ...options.headers };
        }
        const timeout = createTimeout(this.timeoutMs);
        try {
            let response;
            try {
                response = await this.fetch(`${descriptor.url}/invoke`, {
                    method: 'POST',
                    headers: this.buildHeaders(descriptor, true),
                    body: JSON.stringify(body),
                    signal: timeout.signal,
                });
            }
            catch (error) {
                if (isAbortError(error, timeout.signal)) {
                    throw new BridgeTimeoutError(`[web-dev-bridge] 命令 ${cmd} 超时（${this.timeoutMs}ms）后中止：` +
                        `请求可能仍在后端执行，请勿盲目重试。`, this.timeoutMs, error);
                }
                throw new BridgeNetworkError(this.buildNetworkFailureMessage(`命令 ${cmd} 请求失败`, describeError(error)), error);
            }
            if (response.status === 401) {
                throw new BridgeHttpError(buildUnauthorizedMessage(`命令 ${cmd} 被拒绝`), response.status);
            }
            if (response.status === 403) {
                throw new BridgeHttpError(`[web-dev-bridge] 命令 ${cmd} 被拒绝：HTTP ${response.status}`, response.status);
            }
            if (!response.ok) {
                throw new BridgeHttpError(`[web-dev-bridge] 命令 ${cmd} 失败：HTTP ${response.status}`, response.status);
            }
            const envelope = await this.readEnvelope(response, cmd, timeout.signal);
            if (!envelope.ok) {
                // `error` 缺失时 `throw undefined` 对调用方毫无意义，抛一个真正的 Error。
                if (envelope.error === undefined) {
                    throw new Error(`[web-dev-bridge] 命令 ${cmd} 失败：桥没有返回错误负载。`);
                }
                throw envelope.error;
            }
            if (envelope.encoding === 'base64' && typeof envelope.data === 'string') {
                return base64ToArrayBuffer(envelope.data);
            }
            return envelope.data;
        }
        catch (error) {
            // 响应体没读完就被中止：按「超时」处理（而不是「无法解析的响应」）。
            if (error instanceof BridgeTimeoutError)
                throw error;
            if (isAbortError(error, timeout.signal)) {
                throw new BridgeTimeoutError(`[web-dev-bridge] 命令 ${cmd} 超时（${this.timeoutMs}ms）后中止：` +
                    `请求可能仍在后端执行，请勿盲目重试。`, this.timeoutMs, error);
            }
            throw error;
        }
        finally {
            // 超时定时器必须在**读完响应体之后**才清理：
            // 响应头到达不代表响应体读完——慢速响应体同样要被超时中止。
            timeout.clear();
        }
    }
    async performPollEvents(descriptor, since) {
        const url = `${descriptor.url}/events?client=${encodeURIComponent(this.clientId)}&since=${since}`;
        const timeout = createTimeout(this.timeoutMs);
        try {
            let response;
            try {
                response = await this.fetch(url, {
                    method: 'GET',
                    headers: this.buildHeaders(descriptor, false),
                    signal: timeout.signal,
                });
            }
            catch (error) {
                if (isAbortError(error, timeout.signal)) {
                    throw new BridgeTimeoutError(`[web-dev-bridge] 拉取事件超时（${this.timeoutMs}ms）后中止。`, this.timeoutMs, error);
                }
                throw new BridgeNetworkError(this.buildNetworkFailureMessage('拉取事件失败', describeError(error)), error);
            }
            if (response.status === 409) {
                throw new BridgeHttpError('[web-dev-bridge] 拉取事件失败：HTTP 409（该客户端正处于流式模式）', 409);
            }
            if (response.status === 401) {
                throw new BridgeHttpError(buildUnauthorizedMessage('拉取事件被拒绝'), response.status);
            }
            if (response.status === 403) {
                throw new BridgeHttpError('[web-dev-bridge] 拉取事件被拒绝：HTTP 403', response.status);
            }
            if (!response.ok) {
                throw new BridgeHttpError(`[web-dev-bridge] 拉取事件失败：HTTP ${response.status}`, response.status);
            }
            let body;
            try {
                body = (await response.json());
            }
            catch (error) {
                // 响应体没读完就被中止：按「超时」处理。
                if (isAbortError(error, timeout.signal)) {
                    throw new BridgeTimeoutError(`[web-dev-bridge] 拉取事件超时（${this.timeoutMs}ms）后中止。`, this.timeoutMs, error);
                }
                throw error;
            }
            return {
                cursor: typeof body.cursor === 'number' ? body.cursor : since,
                dropped: typeof body.dropped === 'number' ? body.dropped : 0,
                events: Array.isArray(body.events) ? body.events : [],
            };
        }
        finally {
            // 同 `performInvoke`：清理时机在**读完响应体之后**。
            timeout.clear();
        }
    }
    async readEnvelope(response, cmd, signal) {
        try {
            const envelope = (await response.json());
            if (!envelope || typeof envelope !== 'object') {
                throw new Error('响应不是 JSON 对象');
            }
            return envelope;
        }
        catch (error) {
            // 超时中止：原样抛出，由上层统一归类为「超时」而不是「无法解析的响应」。
            if (signal && isAbortError(error, signal))
                throw error;
            throw new Error(`[web-dev-bridge] 命令 ${cmd} 返回了无法解析的响应：${describeError(error)}`);
        }
    }
    /**
     * 启动事件轮询，返回一个停止函数。
     *
     * 用 `setTimeout` 串联而非 `setInterval`，避免上一次请求未完成时叠加上一次。
     *
     * 页面不可见（`document.visibilityState === 'hidden'`）时暂停轮询，
     * 重新可见后立即拉一次——后台标签页没必要持续打扰本机上的桥。
     */
    startEventPolling(listener, intervalMs = DEFAULT_EVENT_POLL_INTERVAL_MS) {
        let cursor = 0;
        let stopped = false;
        let paused = false;
        let warned = false;
        let droppedWarned = false;
        let timer = null;
        const isHidden = () => {
            try {
                return typeof document !== 'undefined' && document.visibilityState === 'hidden';
            }
            catch {
                return false;
            }
        };
        const schedule = () => {
            if (stopped || paused)
                return;
            timer = setTimeout(() => {
                void tick();
            }, intervalMs);
        };
        const tick = async () => {
            if (stopped || paused)
                return;
            try {
                const result = await this.pollEvents(cursor);
                cursor = result.cursor;
                if (result.dropped > 0) {
                    // 队列溢出意味着**有事件被丢了**——必须让人看得见。
                    // 与「连续失败只告警一次」同一套闩锁规则：溢出期间只告警一次，
                    // 恢复到 `dropped === 0` 之后允许再次告警。
                    if (!droppedWarned) {
                        droppedWarned = true;
                        console.warn(`[web-dev-bridge] 事件轮询丢弃了 ${result.dropped} 条事件（桥侧队列溢出）。`);
                    }
                }
                else {
                    droppedWarned = false;
                }
                for (const event of result.events) {
                    listener(event);
                }
            }
            catch (error) {
                if (error instanceof BridgeHttpError && error.status === 409) {
                    console.warn(`[web-dev-bridge] 事件轮询已停止：${describeError(error)}`);
                    stopped = true;
                    return;
                }
                // 连续失败只在第一跳告警，其余静默；恢复之后也不再输出，
                // 避免长轮询把控制台刷满。
                if (!warned) {
                    warned = true;
                    console.warn(`[web-dev-bridge] 事件轮询失败：${describeError(error)}`);
                }
            }
            schedule();
        };
        const onVisibilityChange = () => {
            if (isHidden()) {
                paused = true;
                if (timer) {
                    clearTimeout(timer);
                    timer = null;
                }
                return;
            }
            if (!paused)
                return;
            paused = false;
            // 重新可见时立即拉一次，别让用户等满一个轮询周期。
            void tick();
        };
        paused = isHidden();
        if (typeof document !== 'undefined' && typeof document.addEventListener === 'function') {
            document.addEventListener('visibilitychange', onVisibilityChange);
        }
        if (!paused)
            void tick();
        return () => {
            stopped = true;
            if (timer) {
                clearTimeout(timer);
                timer = null;
            }
            if (typeof document !== 'undefined' && typeof document.removeEventListener === 'function') {
                document.removeEventListener('visibilitychange', onVisibilityChange);
            }
        };
    }
}
//# sourceMappingURL=transport.js.map