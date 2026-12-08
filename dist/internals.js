import { CHANNEL_EVENT_NAME } from './constants';
import { base64ToArrayBuffer } from './serialize';
const EVENT_LISTEN_CMD = 'plugin:event|listen';
const EVENT_UNLISTEN_CMD = 'plugin:event|unlisten';
/**
 * 规范化订阅目标。
 *
 * 官方 API 允许 `target` 省略（等价于 `{ kind: 'Any' }`），
 * 也可以是字符串（等价于 `{ kind: 'AnyLabel', label }`）。
 */
function normalizeTarget(target) {
    if (typeof target === 'string' && target.length > 0) {
        return { kind: 'AnyLabel', label: target };
    }
    if (typeof target === 'object' && target !== null) {
        const kind = target.kind;
        if (typeof kind === 'string' && kind.length > 0) {
            const label = target.label;
            return typeof label === 'string' ? { kind, label } : { kind };
        }
    }
    return { kind: 'Any' };
}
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
export function createTauriInternals(options) {
    const { transport, windowLabel } = options;
    const webviewLabel = options.webviewLabel ?? windowLabel;
    const callbacks = new Map();
    /** 事件名 → (handlerId → 桥端订阅 id)。 */
    const eventListeners = new Map();
    let callbackId = 1;
    const transformCallback = (callback, once = false) => {
        const id = callbackId++;
        if (once) {
            callbacks.set(id, (payload) => {
                callbacks.delete(id);
                callback(payload);
            });
        }
        else {
            callbacks.set(id, callback);
        }
        return id;
    };
    const unregisterCallback = (id) => {
        callbacks.delete(id);
    };
    const runCallback = (id, data) => {
        const callback = callbacks.get(id);
        if (callback) {
            callback(data);
            return;
        }
        // 轮询场景下这个分支并不罕见（例如 Channel 消息先于回调注册到达），
        // 用 debug 级别避免刷屏。
        console.debug(`[web-dev-bridge] 找不到回调 id ${id}，该回调可能已被注销。`);
    };
    const registerEventListener = (event, eventId, handlerId) => {
        const bucket = eventListeners.get(event) ?? new Map();
        bucket.set(handlerId, eventId);
        eventListeners.set(event, bucket);
    };
    /**
     * 按 `eventId` 找到并删除对应条目。
     *
     * 订阅表以 `handlerId` 为键，因此同一个 `eventId` 理论上可能对应多条记录
     * （桥端 id 出现碰撞时），这里一次性全部清掉。
     */
    const unregisterEventListener = (event, eventId) => {
        const bucket = eventListeners.get(event);
        if (!bucket)
            return;
        for (const [handlerId, registeredEventId] of Array.from(bucket.entries())) {
            if (registeredEventId === eventId)
                bucket.delete(handlerId);
        }
        if (bucket.size === 0)
            eventListeners.delete(event);
    };
    const invoke = async (cmd, args = {}, invokeOptions) => {
        if (cmd === EVENT_LISTEN_CMD) {
            const event = String(args.event ?? '');
            const handlerId = Number(args.handler);
            const target = normalizeTarget(args.target);
            const rawEventId = await transport.invoke(EVENT_LISTEN_CMD, { event, target });
            const eventId = Number(rawEventId);
            if (!Number.isFinite(eventId)) {
                throw new Error(`[web-dev-bridge] 订阅事件 ${event} 失败：桥没有返回合法的订阅 id。`);
            }
            registerEventListener(event, eventId, handlerId);
            options.onEventSubscribed?.();
            return eventId;
        }
        if (cmd === EVENT_UNLISTEN_CMD) {
            const event = String(args.event ?? '');
            const eventId = Number(args.eventId);
            unregisterEventListener(event, eventId);
            await transport.invoke(EVENT_UNLISTEN_CMD, { event, eventId });
            return null;
        }
        return transport.invoke(cmd, args, invokeOptions);
    };
    const internals = {
        invoke,
        transformCallback,
        unregisterCallback,
        runCallback,
        // 浏览器无法加载 Tauri 的 asset:// 协议，原样返回路径。
        convertFileSrc: (filePath) => filePath,
        metadata: {
            currentWindow: {
                label: windowLabel,
            },
            currentWebview: {
                label: webviewLabel,
            },
        },
        plugins: {},
        callbacks,
    };
    const eventPluginInternals = {
        unregisterListener: unregisterEventListener,
    };
    const dispatchEvent = (event) => {
        // Channel 消息不走事件回调表：它携带的是 callback id，直接投给对应的回调。
        if (event.event === CHANNEL_EVENT_NAME) {
            const payload = (event.payload ?? {});
            const callbackId = Number(payload.callbackId);
            if (!Number.isFinite(callbackId))
                return;
            let data = payload.data;
            if (payload.encoding === 'base64' && typeof data === 'string') {
                data = base64ToArrayBuffer(data);
            }
            runCallback(callbackId, data);
            return;
        }
        const bucket = eventListeners.get(event.event);
        if (!bucket || bucket.size === 0)
            return;
        for (const [handlerId, eventId] of Array.from(bucket.entries())) {
            runCallback(handlerId, { event: event.event, id: eventId, payload: event.payload });
        }
    };
    return { internals, eventPluginInternals, dispatchEvent };
}
//# sourceMappingURL=internals.js.map