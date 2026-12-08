import { BRIDGE_TOKEN_HEADER, DEFAULT_INVOKE_TIMEOUT_MS } from './constants'
import { getClientId } from './discovery'
import { base64ToArrayBuffer, serializeInvokeArgs } from './serialize'
import { createTimeout } from './timeout'
import type { BridgeDescriptor, BridgeEvent, InvokeEnvelope, InvokeOptions } from './types'

/** 事件流通道。 */
export type EventStreamListener = (event: BridgeEvent) => void

/** 一次事件拉取的结果。 */
export interface EventPollResult {
  /** 新的游标（下次带上即可）。 */
  cursor: number
  /** 自上次成功拉取以来因队列溢出被丢弃的事件数。 */
  dropped: number
  /** 本次拉到的件。 */
  events: BridgeEvent[]
}

/** 默认的事件轮询间隔（毫秒）。 */
export const DEFAULT_EVENT_POLL_INTERVAL_MS = 1000

/** 桥返回 HTTP 错误时抛出的异常。 */
export class BridgeHttpError extends Error {
  /** HTTP 状态码。 */
  readonly status: number

  constructor(message: string, status: number) {
    super(message)
    this.name = 'BridgeHttpError'
    this.status = status
  }
}

/** 网络层失败（`fetch` 抛错）时抛出的异常。 */
export class BridgeNetworkError extends Error {
  /** 原始异常。 */
  readonly originalError: unknown

  constructor(message: string, originalError?: unknown) {
    super(message)
    this.name = 'BridgeNetworkError'
    this.originalError = originalError
  }
}

/** 传输层的构造参数。 */
export interface BridgeTransportOptions {
  /** 解析桥的描述信息（由 `index.ts` 负责缓存与失效）。 */
  resolveDescriptor: () => Promise<BridgeDescriptor | null>
  /** 注入的 fetch 实现（测试用）。 */
  fetchImpl?: typeof fetch
  /** 让缓存的描述信息失效（桥重启后 token 与端口都会变）。 */
  invalidate?: () => void
  /** 显式指定鉴权令牌，优先于描述文件里的令牌。 */
  token?: string
  /** 单次请求的超时（毫秒），默认 35000。 */
  timeoutMs?: number
}

const NOT_FOUND_MESSAGE =
  '[web-dev-bridge] 未找到调试桥：请确认桌面应用已启动（`pnpm tauri dev`），' +
  '且已注册 web-dev-bridge 插件。'

/** 把任意异常转成可读文本。 */
function describeError(error: unknown): string {
  if (error instanceof Error) return error.message
  if (typeof error === 'string') return error
  return String(error)
}

/**
 * 判断错误是否意味着「缓存的描述信息已经失效」。
 *
 * 桥重启后端口与 token 都会变，此时必须丢掉旧描述信息重新发现一次。
 */
function isStaleDescriptorError(error: unknown): boolean {
  if (error instanceof BridgeNetworkError) return true
  if (error instanceof BridgeHttpError) return error.status === 401 || error.status === 403
  return false
}

/**
 * 与桥通信的传输层。
 *
 * - 命令调用走 `POST /invoke`（同步、易用 curl 调试）；
 * - 事件流走 `GET /events`（短轮询，避免长连接让自动化工具的 networkidle 判定无法达成）。
 */
export class BridgeTransport {
  private readonly resolveDescriptor: () => Promise<BridgeDescriptor | null>
  private readonly fetchImpl?: typeof fetch
  private readonly invalidate?: () => void
  private readonly token?: string
  private readonly timeoutMs: number

  constructor(options: BridgeTransportOptions) {
    this.resolveDescriptor = options.resolveDescriptor
    this.fetchImpl = options.fetchImpl
    this.invalidate = options.invalidate
    this.token = options.token
    this.timeoutMs = options.timeoutMs ?? DEFAULT_INVOKE_TIMEOUT_MS
  }

  private get fetch(): typeof fetch {
    if (this.fetchImpl) return this.fetchImpl
    if (typeof fetch === 'function') return fetch.bind(globalThis)
    throw new Error('[web-dev-bridge] 当前环境没有 fetch')
  }

  /** 请求头（鉴权令牌 + JSON 协商）。 */
  private buildHeaders(descriptor: BridgeDescriptor, json: boolean): Record<string, string> {
    const headers: Record<string, string> = { Accept: 'application/json' }
    if (json) headers['Content-Type'] = 'application/json'
    const token = this.token ?? descriptor.token
    if (token) headers[BRIDGE_TOKEN_HEADER] = token
    return headers
  }

  /**
   * 调用一个后端命令。
   *
   * 失败时以**原始错误负载** reject——与 Tauri 官方 `invoke` 的语义一致，
   * 这样业务代码里的 `catch (e)` 无需区分两种错误来源。
   */
  async invoke<T>(
    cmd: string,
    args: Record<string, unknown> = {},
    options?: InvokeOptions,
  ): Promise<T> {
    return this.withRediscovery(
      (descriptor) => this.performInvoke<T>(descriptor, cmd, args, options),
      `命令 ${cmd}`,
    )
  }

  /**
   * 拉取自 `since` 之后的事件。
   */
  async pollEvents(since: number): Promise<EventPollResult> {
    return this.withRediscovery(
      (descriptor) => this.performPollEvents(descriptor, since),
      '拉取事件',
    )
  }

  /**
   * 统一的「解析描述信息 → 发请求 → 失效后重试一次」流程。
   */
  private async withRediscovery<T>(
    run: (descriptor: BridgeDescriptor) => Promise<T>,
    label: string,
  ): Promise<T> {
    const descriptor = await this.resolveDescriptor()
    if (!descriptor) throw new Error(NOT_FOUND_MESSAGE)

    try {
      return await run(descriptor)
    } catch (error) {
      if (!isStaleDescriptorError(error)) throw error

      // 桥可能已经重启（端口与 token 都变了）：丢掉旧描述信息，重新发现一次再重试。
      this.invalidate?.()
      const fresh = await this.resolveDescriptor()
      if (!fresh) {
        throw new Error(
          `[web-dev-bridge] ${label} 失败：${describeError(error)}；且重新发现调试桥失败。`,
        )
      }

      try {
        return await run(fresh)
      } catch (retryError) {
        if (isStaleDescriptorError(retryError)) {
          throw new Error(`[web-dev-bridge] ${label} 失败：${describeError(retryError)}`)
        }
        throw retryError
      }
    }
  }

  private async performInvoke<T>(
    descriptor: BridgeDescriptor,
    cmd: string,
    args: Record<string, unknown>,
    options?: InvokeOptions,
  ): Promise<T> {
    const payload = serializeInvokeArgs(args)
    const body: Record<string, unknown> = { cmd, clientId: getClientId(), ...payload }
    if (options?.headers && Object.keys(options.headers).length > 0) {
      body.headers = { ...options.headers }
    }

    const timeout = createTimeout(this.timeoutMs)
    let response: Response
    try {
      response = await this.fetch(`${descriptor.url}/invoke`, {
        method: 'POST',
        headers: this.buildHeaders(descriptor, true),
        body: JSON.stringify(body),
        signal: timeout.signal,
      })
    } catch (error) {
      throw new BridgeNetworkError(
        `[web-dev-bridge] 命令 ${cmd} 请求失败：${describeError(error)}`,
        error,
      )
    } finally {
      timeout.clear()
    }

    if (response.status === 401 || response.status === 403) {
      throw new BridgeHttpError(
        `[web-dev-bridge] 命令 ${cmd} 被拒绝：HTTP ${response.status}`,
        response.status,
      )
    }
    if (!response.ok) {
      throw new BridgeHttpError(
        `[web-dev-bridge] 命令 ${cmd} 失败：HTTP ${response.status}`,
        response.status,
      )
    }

    const envelope = await this.readEnvelope<T>(response, cmd)
    if (!envelope.ok) {
      // `error` 缺失时 `throw undefined` 对调用方毫无意义，抛一个真正的 Error。
      if (envelope.error === undefined) {
        throw new Error(`[web-dev-bridge] 命令 ${cmd} 失败：桥没有返回错误负载。`)
      }
      throw envelope.error
    }

    if (envelope.encoding === 'base64' && typeof envelope.data === 'string') {
      return base64ToArrayBuffer(envelope.data) as unknown as T
    }
    return envelope.data as T
  }

  private async performPollEvents(
    descriptor: BridgeDescriptor,
    since: number,
  ): Promise<EventPollResult> {
    const url = `${descriptor.url}/events?client=${encodeURIComponent(getClientId())}&since=${since}`
    const timeout = createTimeout(this.timeoutMs)
    let response: Response
    try {
      response = await this.fetch(url, {
        method: 'GET',
        headers: this.buildHeaders(descriptor, false),
        signal: timeout.signal,
      })
    } catch (error) {
      throw new BridgeNetworkError(`[web-dev-bridge] 拉取事件失败：${describeError(error)}`, error)
    } finally {
      timeout.clear()
    }

    if (response.status === 409) {
      throw new BridgeHttpError(
        '[web-dev-bridge] 拉取事件失败：HTTP 409（该客户端正处于流式模式）',
        409,
      )
    }
    if (response.status === 401 || response.status === 403) {
      throw new BridgeHttpError(
        `[web-dev-bridge] 拉取事件被拒绝：HTTP ${response.status}`,
        response.status,
      )
    }
    if (!response.ok) {
      throw new BridgeHttpError(
        `[web-dev-bridge] 拉取事件失败：HTTP ${response.status}`,
        response.status,
      )
    }

    const body = (await response.json()) as {
      cursor?: number
      dropped?: number
      events?: BridgeEvent[]
    }
    return {
      cursor: typeof body.cursor === 'number' ? body.cursor : since,
      dropped: typeof body.dropped === 'number' ? body.dropped : 0,
      events: Array.isArray(body.events) ? body.events : [],
    }
  }

  private async readEnvelope<T>(response: Response, cmd: string): Promise<InvokeEnvelope<T>> {
    try {
      const envelope = (await response.json()) as InvokeEnvelope<T>
      if (!envelope || typeof envelope !== 'object') {
        throw new Error('响应不是 JSON 对象')
      }
      return envelope
    } catch (error) {
      throw new Error(`[web-dev-bridge] 命令 ${cmd} 返回了无法解析的响应：${describeError(error)}`)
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
  startEventPolling(
    listener: EventStreamListener,
    intervalMs: number = DEFAULT_EVENT_POLL_INTERVAL_MS,
  ): () => void {
    let cursor = 0
    let stopped = false
    let paused = false
    let warned = false
    let timer: ReturnType<typeof setTimeout> | null = null

    const isHidden = (): boolean => {
      try {
        return typeof document !== 'undefined' && document.visibilityState === 'hidden'
      } catch {
        return false
      }
    }

    const schedule = (): void => {
      if (stopped || paused) return
      timer = setTimeout(() => {
        void tick()
      }, intervalMs)
    }

    const tick = async (): Promise<void> => {
      if (stopped || paused) return
      try {
        const result = await this.pollEvents(cursor)
        cursor = result.cursor
        for (const event of result.events) {
          listener(event)
        }
      } catch (error) {
        if (error instanceof BridgeHttpError && error.status === 409) {
          console.warn(`[web-dev-bridge] 事件轮询已停止：${describeError(error)}`)
          stopped = true
          return
        }
        // 连续失败只在第一跳告警，其余静默；恢复之后也不再输出，
        // 避免长轮询把控制台刷满。
        if (!warned) {
          warned = true
          console.warn(`[web-dev-bridge] 事件轮询失败：${describeError(error)}`)
        }
      }
      schedule()
    }

    const onVisibilityChange = (): void => {
      if (isHidden()) {
        paused = true
        if (timer) {
          clearTimeout(timer)
          timer = null
        }
        return
      }
      if (!paused) return
      paused = false
      // 重新可见时立即拉一次，别让用户等满一个轮询周期。
      void tick()
    }

    paused = isHidden()
    if (typeof document !== 'undefined' && typeof document.addEventListener === 'function') {
      document.addEventListener('visibilitychange', onVisibilityChange)
    }
    if (!paused) void tick()

    return () => {
      stopped = true
      if (timer) {
        clearTimeout(timer)
        timer = null
      }
      if (typeof document !== 'undefined' && typeof document.removeEventListener === 'function') {
        document.removeEventListener('visibilitychange', onVisibilityChange)
      }
    }
  }
}
