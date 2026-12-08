import { BRIDGE_HEALTH_MARKER, CLIENT_ID_STORAGE_KEY, DEFAULT_BRIDGE_PORT, DEFAULT_PROBE_TIMEOUT_MS, DISCOVERY_ROUTE, } from './constants';
import { createTimeout } from './timeout';
function resolveFetch(fetchImpl) {
    if (fetchImpl)
        return fetchImpl;
    if (typeof fetch === 'function')
        return fetch.bind(globalThis);
    throw new Error('[web-dev-bridge] 当前环境没有 fetch');
}
function isDescriptor(value) {
    return (typeof value === 'object' &&
        value !== null &&
        typeof value.port === 'number' &&
        Number.isFinite(value.port) &&
        value.port > 0);
}
/** 由端口拼出基地址。 */
export function buildBaseUrl(port) {
    return `http://127.0.0.1:${port}`;
}
/**
 * 读取浏览器侧客户端标识。
 *
 * 事件订阅在 Rust 侧按客户端隔离，因此每个标签页（含自动化测试的多个上下文）
 * 必须有稳定且互不相同的标识。放在 sessionStorage：同一标签页刷新后保持不变
 * （Rust 侧的监听器不用重建），不同标签页互不相同。
 */
export function getClientId() {
    try {
        const stored = globalThis.sessionStorage?.getItem(CLIENT_ID_STORAGE_KEY);
        if (stored)
            return stored;
    }
    catch {
        // 隐私模式下 sessionStorage 可能不可用，退化为内存内标识。
    }
    const generated = `client-${Math.random().toString(36).slice(2)}-${Date.now().toString(36)}`;
    try {
        globalThis.sessionStorage?.setItem(CLIENT_ID_STORAGE_KEY, generated);
    }
    catch {
        // 忽略写入失败。
    }
    return generated;
}
/**
 * 探活：确认某个地址上跑着的确实是**本桥**。
 *
 * 只看 `HTTP 200` 是不够的——本机上任何一个占用该端口的服务都会被误认成桥，
 * 因此必须校验 `/health` 里的 `bridge` 字段。
 */
async function probeHealth(url, fetchImpl, timeoutMs) {
    const timeout = createTimeout(timeoutMs);
    try {
        const response = await fetchImpl(`${url}/health`, {
            method: 'GET',
            headers: { Accept: 'application/json' },
            signal: timeout.signal,
        });
        if (!response.ok)
            return null;
        const body = (await response.json());
        if (!body || typeof body !== 'object')
            return null;
        if (body.bridge !== BRIDGE_HEALTH_MARKER)
            return null;
        return body;
    }
    catch {
        return null;
    }
    finally {
        timeout.clear();
    }
}
/**
 * 探测指定端口是否为桥。
 *
 * `expectedApp` 已知时，`/health` 返回的 `app` 必须与它一致——
 * 否则说明描述文件是上一次运行留下的陈旧数据。
 */
async function probePort(port, fetchImpl, timeoutMs, expectedApp) {
    const health = await probeHealth(buildBaseUrl(port), fetchImpl, timeoutMs);
    if (!health)
        return null;
    if (expectedApp && health.app !== expectedApp)
        return null;
    const descriptor = {
        port,
        pid: typeof health.pid === 'number' ? health.pid : 0,
        url: buildBaseUrl(port),
    };
    if (health.app)
        descriptor.app = health.app;
    return descriptor;
}
/**
 * 发现桥。
 *
 * 顺序：
 * 1. 显式 `baseUrl`；
 * 2. 显式 `port`（探测失败就直接放弃，**不回退**到发现路由或默认端口）；
 * 3. 同源发现路由（由 vite 中间件提供，读 Rust 侧写的描述文件）；
 * 4. 兜底探测默认端口。
 *
 * 四条路都失败时返回 `null`——通常意味着桌面应用还没启动。
 */
export async function discoverBridge(options = {}) {
    if (options.baseUrl) {
        return {
            port: options.port ?? parsePortFromUrl(options.baseUrl) ?? 0,
            pid: 0,
            url: options.baseUrl,
        };
    }
    const fetchImpl = resolveFetch(options.fetchImpl);
    const probeTimeoutMs = options.probeTimeoutMs ?? DEFAULT_PROBE_TIMEOUT_MS;
    if (options.port) {
        // 显式端口就是用户的明确意图：探测失败时直接放弃，
        // 不要再偷偷回退到别的端口——那只会把请求打到别的服务上。
        return probePort(options.port, fetchImpl, probeTimeoutMs);
    }
    const route = options.discoveryRoute ?? DISCOVERY_ROUTE;
    try {
        const response = await fetchImpl(route, {
            method: 'GET',
            headers: { Accept: 'application/json' },
        });
        if (response.ok) {
            const body = (await response.json());
            if (isDescriptor(body)) {
                // 描述文件可能是上一次运行留下的陈旧数据，因此再探活一次。
                const probed = await probePort(body.port, fetchImpl, probeTimeoutMs, body.app);
                if (probed) {
                    const descriptor = {
                        port: probed.port,
                        pid: body.pid || probed.pid,
                        url: probed.url,
                    };
                    if (body.token)
                        descriptor.token = body.token;
                    if (body.app)
                        descriptor.app = body.app;
                    if (typeof body.startedAt === 'number')
                        descriptor.startedAt = body.startedAt;
                    return descriptor;
                }
            }
        }
    }
    catch {
        // 未注册 vite 中间件时会走到这里，继续走兜底探测。
    }
    const fallbackPort = options.fallbackPort ?? DEFAULT_BRIDGE_PORT;
    return probePort(fallbackPort, fetchImpl, probeTimeoutMs);
}
/**
 * 轮询等待桥就绪。
 *
 * 桌面应用的启动通常晚于 vite dev server（页面先能打开），因此前端首次调用
 * 后端命令时桥可能还没起来——这里做有限次退避重试。
 */
export async function waitForBridge(options = {}) {
    const timeoutMs = options.timeoutMs ?? 15000;
    const intervalMs = options.intervalMs ?? 300;
    const deadline = Date.now() + timeoutMs;
    for (;;) {
        const descriptor = await discoverBridge(options);
        if (descriptor)
            return descriptor;
        if (Date.now() >= deadline)
            return null;
        await new Promise((resolve) => setTimeout(resolve, intervalMs));
    }
}
/** 从 URL 里解析端口。 */
function parsePortFromUrl(url) {
    try {
        const parsed = new URL(url);
        const port = Number.parseInt(parsed.port, 10);
        return Number.isFinite(port) ? port : null;
    }
    catch {
        return null;
    }
}
//# sourceMappingURL=discovery.js.map