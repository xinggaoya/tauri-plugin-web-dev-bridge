import { CHANNEL_EVENT_NAME } from './constants'
import { base64ToArrayBuffer } from './serialize'
import type { BridgeTransport } from './transport'
import type { BridgeEvent, InvokeOptions, TauriCallback, TauriInternals } from './types'

/** 事件插件的内部对象（`window.__TAURI_EVENT_PLUGIN_INTERNALS__`）。 */
export interface EventPluginInternals {
  unregisterListener(event: string, eventId: number): void
}

/** shim 的整体产物。 */
export interface TauriInternalsBundle {
  /** 注入 `window.__TAURI_INTERNALS__`。 */
  internals: TauriInternals
  /** 注入 `window.__TAURI_EVENT_PLUGIN_INTERNALS__`。 */
  eventPluginInternals: EventPluginInternals
  /** 把桥推送的事件分发给已注册的回调。 */
  dispatchEvent(event: BridgeEvent): void
}

/** 创建 internals 所需的参数。 */
export interface CreateInternalsOptions {
  /** 与桥通信的传输层。 */
  transport: BridgeTransport
  /** 承载 IPC 的窗口标签。 */
  windowLabel: string
  /** 承载 IPC 的 webview 标签，默认与 `windowLabel` 相同。 */
  webviewLabel?: string
  /** 首次订阅事件时回调（用于懒启动事件轮询）。 */
  onEventSubscribed?: () => void
  /** callback id 分配器（默认随机 u32；测试可注入）。 */
  callbackIds?: CallbackIdAllocator
}

const EVENT_LISTEN_CMD = 'plugin:event|listen'
const EVENT_UNLISTEN_CMD = 'plugin:event|unlisten'

/** callback id 的取值上界（u32）。 */
const U32_MAX = 0xffffffff

/**
 * 本页的随机种子（兜底路径用）。
 *
 * **每个页面一份**：模块初始化时用 `Math.random()` 生成一次。
 * 不同页面的种子不同，因此兜底路径给出的 id 序列也不会相同。
 *
 * **恒 > 0**：种子为 0 时兜底序列会退化成 `0 ^ 1 = 1`、`0 ^ 2 = 2`……
 * 也就是「每个页面从 1 开始递增」——正是本分配器要避免的老行为
 * （多标签页会分配到相同 id，跨客户端错投）。
 * `Math.random()` 取到 0 的概率约 2.3e-10，因此必须显式兜底。
 */
const PAGE_SEED: number = Math.floor(Math.random() * 0xffffffff) >>> 0 || 1

/**
 * callback id 分配器。
 *
 * 分配出去的 id 会被官方 `@tauri-apps/api` 的 `Channel` 序列化成
 * `__CHANNEL__:<id>`，并最终在**真实 webview** 里被认领。
 */
export interface CallbackIdAllocator {
  /** 分配一个新的 callback id（`> 0` 的 u32）。 */
  next(): number
}

/** 分配器的可替换依赖（测试用）。 */
export interface CallbackIdAllocatorOptions {
  /**
   * 随机源：返回随机的 u32。
   *
   * 返回 `null` 表示「随机能力不可用」，此时走兜底路径。
   */
  random?: () => number | null
  /** 本页的随机种子（兜底路径用；缺省取模块级种子）。 */
  seed?: number
}

/**
 * 从 `crypto.getRandomValues` 取一个随机 u32。
 *
 * 与官方 `tauri/scripts/core.js` 的 `uid()` 完全一致。
 *
 * 能力不可用时（非安全上下文 / 老浏览器 / 测试替换）返回 `null`，
 * 由调用方走兜底路径。
 */
function defaultRandomU32(): number | null {
  const cryptoApi = globalThis.crypto
  if (!cryptoApi || typeof cryptoApi.getRandomValues !== 'function') return null
  try {
    const buffer = new Uint32Array(1)
    cryptoApi.getRandomValues(buffer)
    return buffer[0] >>> 0
  } catch {
    return null
  }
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
export function createCallbackIdAllocator(
  options: CallbackIdAllocatorOptions = {},
): CallbackIdAllocator {
  const random = options.random ?? defaultRandomU32
  const seed = (options.seed ?? PAGE_SEED) >>> 0
  let counter = 0

  return {
    next(): number {
      // 优先走随机 u32（官方实现的做法）。
      // 随机到 0 时重取：0 不是合法的 callback id。
      for (let attempt = 0; attempt < 8; attempt += 1) {
        const value = random()
        if (value !== null && value > 0) return value >>> 0
      }
      // 兜底：per-page 随机种子 + 计数器。
      // xor 结果为 0 只在 `counter === seed` 时出现，再加一次即可。
      do {
        counter += 1
        const value = (seed ^ counter) >>> 0
        if (value > 0) return value
      } while (counter < U32_MAX)
      return 1
    },
  }
}

/** 事件订阅的目标（与官方 `EventTarget` 一致）。 */
interface EventTargetLike {
  kind: string
  label?: string
}

/**
 * 规范化订阅目标。
 *
 * 官方 API 允许 `target` 省略（等价于 `{ kind: 'Any' }`），
 * 也可以是字符串（等价于 `{ kind: 'AnyLabel', label }`）。
 */
function normalizeTarget(target: unknown): EventTargetLike {
  if (typeof target === 'string' && target.length > 0) {
    return { kind: 'AnyLabel', label: target }
  }
  if (typeof target === 'object' && target !== null) {
    const kind = (target as EventTargetLike).kind
    if (typeof kind === 'string' && kind.length > 0) {
      const label = (target as EventTargetLike).label
      return typeof label === 'string' ? { kind, label } : { kind }
    }
  }
  return { kind: 'Any' }
}

/** Channel 事件负载。 */
interface ChannelPayload {
  /** 目标客户端 id（Rust 侧回填，便于排查）。 */
  clientId?: string
  /** 真实 webview 里的 callback id。 */
  callbackId?: number
  /** 消息负载。 */
  data?: unknown
  /** `data` 是 base64 字符串时的编码标记。 */
  encoding?: string
  /** 对象里逐字段的 base64 二进制（键 → base64 字符串）。 */
  raw?: Record<string, string>
}

/**
 * 把 `raw` 里的 base64 字段还原成 `ArrayBuffer`。
 *
 * 真实 webview 的 Channel 消息在小二进制路径上是 `{ message: ArrayBuffer, index }`，
 * 而官方 IPC 序列化会把**嵌套**的 `ArrayBuffer` 变成数字数组——
 * 因此真实 webview 里的 init script 在**投递前**就把这类字段转成 base64 放进 `raw`，
 * 这里负责还原（`data` 的其余部分保持原样）。
 */
function restoreRawFields(data: unknown, raw: Record<string, string> | undefined): unknown {
  if (!raw || typeof raw !== 'object') return data
  if (typeof data !== 'object' || data === null || Array.isArray(data)) return data

  const restored: Record<string, unknown> = { ...(data as Record<string, unknown>) }
  for (const [key, value] of Object.entries(raw)) {
    if (typeof value === 'string') {
      restored[key] = base64ToArrayBuffer(value)
    }
  }
  return restored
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
export function createTauriInternals(options: CreateInternalsOptions): TauriInternalsBundle {
  const { transport, windowLabel } = options
  const webviewLabel = options.webviewLabel ?? windowLabel

  const callbacks = new Map<number, TauriCallback>()
  /** 事件名 → (handlerId → 桥端订阅 id)。 */
  const eventListeners = new Map<string, Map<number, number>>()
  /**
   * callback id 分配器。
   *
   * 用**随机 u32** 而不是递增计数器：真实 webview 的 Channel 认领表是整个
   * webview 共享的，递增 id 会让多个浏览器标签页串号（详见
   * `createCallbackIdAllocator` 的注释）。
   */
  const callbackIds = options.callbackIds ?? createCallbackIdAllocator()

  const transformCallback = (callback: TauriCallback, once = false): number => {
    const id = callbackIds.next()
    if (once) {
      callbacks.set(id, (payload) => {
        callbacks.delete(id)
        callback(payload)
      })
    } else {
      callbacks.set(id, callback)
    }
    return id
  }

  const unregisterCallback = (id: number): void => {
    callbacks.delete(id)
  }

  const runCallback = (id: number, data?: unknown): void => {
    const callback = callbacks.get(id)
    if (callback) {
      callback(data)
      return
    }
    // 轮询场景下这个分支并不罕见（例如 Channel 消息先于回调注册到达），
    // 用 debug 级别避免刷屏。
    console.debug(`[web-dev-bridge] 找不到回调 id ${id}，该回调可能已被注销。`)
  }

  const registerEventListener = (event: string, eventId: number, handlerId: number): void => {
    const bucket = eventListeners.get(event) ?? new Map<number, number>()
    bucket.set(handlerId, eventId)
    eventListeners.set(event, bucket)
  }

  /**
   * 按 `eventId` 找到并删除对应条目。
   *
   * 订阅表以 `handlerId` 为键，因此同一个 `eventId` 理论上可能对应多条记录
   * （桥端 id 出现碰撞时），这里一次性全部清掉。
   */
  const unregisterEventListener = (event: string, eventId: number): void => {
    const bucket = eventListeners.get(event)
    if (!bucket) return
    for (const [handlerId, registeredEventId] of Array.from(bucket.entries())) {
      if (registeredEventId === eventId) bucket.delete(handlerId)
    }
    if (bucket.size === 0) eventListeners.delete(event)
  }

  const invoke = async (
    cmd: string,
    args: Record<string, unknown> = {},
    invokeOptions?: InvokeOptions,
  ): Promise<unknown> => {
    if (cmd === EVENT_LISTEN_CMD) {
      const event = String(args.event ?? '')
      const handlerId = Number(args.handler)
      const target = normalizeTarget(args.target)
      const rawEventId = await transport.invoke<unknown>(EVENT_LISTEN_CMD, { event, target })
      const eventId = Number(rawEventId)
      if (!Number.isFinite(eventId)) {
        throw new Error(`[web-dev-bridge] 订阅事件 ${event} 失败：桥没有返回合法的订阅 id。`)
      }
      registerEventListener(event, eventId, handlerId)
      options.onEventSubscribed?.()
      return eventId
    }

    if (cmd === EVENT_UNLISTEN_CMD) {
      const event = String(args.event ?? '')
      const eventId = Number(args.eventId)
      unregisterEventListener(event, eventId)
      await transport.invoke(EVENT_UNLISTEN_CMD, { event, eventId })
      return null
    }

    return transport.invoke(cmd, args, invokeOptions)
  }

  const internals: TauriInternals = {
    invoke,
    transformCallback,
    unregisterCallback,
    runCallback,
    // 浏览器无法加载 Tauri 的 asset:// 协议，原样返回路径。
    convertFileSrc: (filePath: string) => filePath,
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
  }

  const eventPluginInternals: EventPluginInternals = {
    unregisterListener: unregisterEventListener,
  }

  const dispatchEvent = (event: BridgeEvent): void => {
    // Channel 消息不走事件回调表：它携带的是 callback id，直接投给对应的回调。
    if (event.event === CHANNEL_EVENT_NAME) {
      const payload = (event.payload ?? {}) as ChannelPayload
      const callbackId = Number(payload.callbackId)
      if (!Number.isFinite(callbackId)) return

      let data = payload.data
      if (payload.encoding === 'base64' && typeof data === 'string') {
        data = base64ToArrayBuffer(data)
      }
      // 对象里的二进制字段（`raw`）还原成 `ArrayBuffer`。
      data = restoreRawFields(data, payload.raw)
      runCallback(callbackId, data)
      return
    }

    const bucket = eventListeners.get(event.event)
    if (!bucket || bucket.size === 0) return
    for (const [handlerId, eventId] of Array.from(bucket.entries())) {
      runCallback(handlerId, { event: event.event, id: eventId, payload: event.payload })
    }
  }

  return { internals, eventPluginInternals, dispatchEvent }
}
