import { describe, expect, it, vi } from 'vitest'
import { waitForBridge } from '../discovery'
import {
  buildNotFoundMessage,
  BridgeHttpError,
  BridgeTimeoutError,
  BridgeTransport,
} from '../transport'
import { bytesToBase64 } from '../serialize'
import type { BridgeDescriptor } from '../types'

const DESCRIPTOR: BridgeDescriptor = {
  port: 6222,
  pid: 1,
  url: 'http://127.0.0.1:6222',
}

/** 测试用的客户端标识（传输层**不再**自己取，由调用方注入）。 */
const CLIENT_ID = 'client-test'

/** 构造一个只返回固定 JSON 的假 fetch。 */
function createFetch(payload: unknown, calls: string[] = []) {
  return vi.fn(async (input: RequestInfo | URL) => {
    calls.push(String(input))
    return {
      ok: true,
      status: 200,
      json: async () => payload,
    } as unknown as Response
  }) as unknown as typeof fetch
}

/** 构造一个按状态码返回的假 fetch。 */
function createStatusFetch(status: number, payload: unknown = {}) {
  return vi.fn(async () => {
    return {
      ok: status >= 200 && status < 300,
      status,
      json: async () => payload,
    } as unknown as Response
  }) as unknown as typeof fetch
}

/**
 * 构造一个「一直挂到 signal 被中止」的假 fetch，
 * 用来复现真实的超时中止（而不是手工抛一个超时异常）。
 */
function createHangingFetch() {
  return vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
    await new Promise((_resolve, reject) => {
      const signal = init?.signal
      if (!signal) return
      const fail = (): void => {
        const reason = (signal as { reason?: unknown }).reason
        reject(reason instanceof Error ? reason : new DOMException('aborted', 'AbortError'))
      }
      if (signal.aborted) {
        fail()
        return
      }
      signal.addEventListener('abort', fail)
    })
    throw new Error('unreachable')
  }) as unknown as typeof fetch
}

/**
 * 构造一个「响应头立刻到达、响应体一直读不完」的假 fetch。
 *
 * 用来复现**慢速响应体**：响应头已经收到，但 body 迟迟不来。
 * `json()` 只在 signal 被中止时才会结束（另有一个兜底计时器，
 * 避免旧实现下测试挂死）。
 */
function createSlowBodyFetch() {
  return vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
    return {
      ok: true,
      status: 200,
      json: () =>
        new Promise((_resolve, reject) => {
          const signal = init?.signal
          if (!signal) return
          const fail = (): void => {
            const reason = (signal as { reason?: unknown }).reason
            reject(reason instanceof Error ? reason : new DOMException('aborted', 'AbortError'))
          }
          if (signal.aborted) {
            fail()
            return
          }
          signal.addEventListener('abort', fail, { once: true })
          // 兜底：信号一直没被中止时（超时定时器被提前清掉了）也要结束，
          // 否则测试会挂死。错误信息能直接指出问题。
          setTimeout(() => reject(new Error('响应体未被中止')), 300)
        }),
    } as unknown as Response
  }) as unknown as typeof fetch
}

/**
 * 构造一个「连接被拒绝」的假 fetch。
 *
 * 模拟「配置的地址上没有桥」：TCP 连接直接失败（`ECONNREFUSED`），
 * 而不是拿到某个 HTTP 状态码。
 */
function createConnectionRefusedFetch() {
  return vi.fn(async () => {
    const error = new TypeError('fetch failed')
    ;(error as { cause?: unknown }).cause = { code: 'ECONNREFUSED' }
    throw error
  }) as unknown as typeof fetch
}

/** 抓取 invoke 抛出的错误对象。 */
async function captureInvokeError(transport: BridgeTransport): Promise<Error & { name: string }> {
  try {
    await transport.invoke('db_get_app_config')
  } catch (error) {
    return error as Error & { name: string }
  }
  throw new Error('invoke 应当失败')
}

describe('BridgeTransport.pollEvents', () => {
  it('解析游标与事件列表', async () => {
    const calls: string[] = []
    const fetchImpl = createFetch(
      {
        cursor: 7,
        events: [{ event: 'traffic-data', payload: { up: 1 } }],
      },
      calls,
    )
    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => DESCRIPTOR,
      fetchImpl,
    })

    const result = await transport.pollEvents(3)

    expect(result.cursor).toBe(7)
    expect(result.events).toEqual([{ event: 'traffic-data', payload: { up: 1 } }])
    expect(calls[0]).toContain('/events?client=')
    expect(calls[0]).toContain('since=3')
  })

  it('透出被丢弃的事件数', async () => {
    const fetchImpl = createFetch({ cursor: 2, dropped: 5, events: [] })
    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => DESCRIPTOR,
      fetchImpl,
    })

    const result = await transport.pollEvents(0)

    expect(result.dropped).toBe(5)
  })

  it('桥不可用时抛出明确错误', async () => {
    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => null,
      fetchImpl: createFetch({}),
    })

    await expect(transport.pollEvents(0)).rejects.toThrow(/未找到调试桥/)
  })

  it('409 时抛出明确错误', async () => {
    const fetchImpl = createStatusFetch(409, { ok: false, error: 'client is streaming' })
    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => DESCRIPTOR,
      fetchImpl,
    })

    await expect(transport.pollEvents(0)).rejects.toThrow(/409/)
  })
})

describe('BridgeTransport.invoke', () => {
  it('请求带上 X-Bridge-Token', async () => {
    const calls: string[] = []
    const fetchImpl = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      calls.push(String(input))
      expect((init?.headers as Record<string, string>)['X-Bridge-Token']).toBe(
        'token-from-descriptor',
      )
      return {
        ok: true,
        status: 200,
        json: async () => ({ ok: true, data: 'pong' }),
      } as unknown as Response
    }) as unknown as typeof fetch

    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => ({ ...DESCRIPTOR, token: 'token-from-descriptor' }),
      fetchImpl,
    })

    await expect(transport.invoke('ping')).resolves.toBe('pong')
    expect(calls[0]).toContain('/invoke')
  })

  it('显式传入的 token 优先于描述文件里的 token', async () => {
    const fetchImpl = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
      expect((init?.headers as Record<string, string>)['X-Bridge-Token']).toBe('explicit')
      return {
        ok: true,
        status: 200,
        json: async () => ({ ok: true, data: null }),
      } as unknown as Response
    }) as unknown as typeof fetch

    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => ({ ...DESCRIPTOR, token: 'from-descriptor' }),
      fetchImpl,
      token: 'explicit',
    })

    await transport.invoke('ping')
  })

  it('把命令、参数与 clientId 放进请求体', async () => {
    let body: Record<string, unknown> = {}
    const fetchImpl = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
      body = JSON.parse(String(init?.body)) as Record<string, unknown>
      return {
        ok: true,
        status: 200,
        json: async () => ({ ok: true, data: null }),
      } as unknown as Response
    }) as unknown as typeof fetch

    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => DESCRIPTOR,
      fetchImpl,
    })
    await transport.invoke('db_get_app_config', { a: 1 })

    expect(body.cmd).toBe('db_get_app_config')
    expect(body.args).toEqual({ a: 1 })
    expect(body.clientId).toBe(CLIENT_ID)
  })

  it('invoke 与 events 使用**同一个**注入的 clientId', async () => {
    // 传输层**不再**自己调 `getClientId()`：
    // sessionStorage 不可用时那会每次生成一个新 id，
    // 于是 Rust 侧订阅注册在一个客户端、浏览器轮询另一个客户端 → 事件全丢且无报错。
    let body: Record<string, unknown> = {}
    const calls: string[] = []
    const fetchImpl = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input)
      calls.push(url)
      if (url.includes('/invoke')) {
        body = JSON.parse(String(init?.body)) as Record<string, unknown>
        return {
          ok: true,
          status: 200,
          json: async () => ({ ok: true, data: null }),
        } as unknown as Response
      }
      return {
        ok: true,
        status: 200,
        json: async () => ({ cursor: 1, dropped: 0, events: [] }),
      } as unknown as Response
    }) as unknown as typeof fetch

    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => DESCRIPTOR,
      fetchImpl,
    })

    await transport.invoke('ping')
    await transport.pollEvents(0)

    expect(body.clientId).toBe(CLIENT_ID)
    expect(new URL(calls[1]).searchParams.get('client')).toBe(CLIENT_ID)
  })

  it('把 options.headers 放进请求体的 headers 字段', async () => {
    let body: Record<string, unknown> = {}
    const fetchImpl = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
      body = JSON.parse(String(init?.body)) as Record<string, unknown>
      return {
        ok: true,
        status: 200,
        json: async () => ({ ok: true, data: null }),
      } as unknown as Response
    }) as unknown as typeof fetch

    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => DESCRIPTOR,
      fetchImpl,
    })
    await transport.invoke('db_get_app_config', {}, { headers: { 'X-Foo': 'bar' } })

    expect(body.headers).toEqual({ 'X-Foo': 'bar' })
  })

  it('401 时使 descriptor 失效并重试一次', async () => {
    const invalidate = vi.fn()
    const descriptors: BridgeDescriptor[] = [
      DESCRIPTOR,
      { port: 7000, pid: 2, url: 'http://127.0.0.1:7000', token: 'fresh' },
    ]
    let index = 0
    const resolveDescriptor = vi.fn(
      async () => descriptors[Math.min(index++, descriptors.length - 1)],
    )
    const fetchImpl = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input)
      if (url.includes(':6222')) {
        return {
          ok: false,
          status: 401,
          json: async () => ({ ok: false, error: 'unauthorized' }),
        } as unknown as Response
      }
      return {
        ok: true,
        status: 200,
        json: async () => ({ ok: true, data: 'retried' }),
      } as unknown as Response
    }) as unknown as typeof fetch

    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor,
      fetchImpl,
      invalidate,
    })

    await expect(transport.invoke('ping')).resolves.toBe('retried')
    expect(invalidate).toHaveBeenCalledTimes(1)
    expect(fetchImpl).toHaveBeenCalledTimes(2)
  })

  it('fetch 抛错时使 descriptor 失效并重试一次', async () => {
    const invalidate = vi.fn()
    const descriptors: BridgeDescriptor[] = [
      DESCRIPTOR,
      { port: 7000, pid: 2, url: 'http://127.0.0.1:7000' },
    ]
    let index = 0
    const resolveDescriptor = vi.fn(
      async () => descriptors[Math.min(index++, descriptors.length - 1)],
    )
    const fetchImpl = vi.fn(async (input: RequestInfo | URL) => {
      if (String(input).includes(':6222')) throw new Error('network down')
      return {
        ok: true,
        status: 200,
        json: async () => ({ ok: true, data: 'recovered' }),
      } as unknown as Response
    }) as unknown as typeof fetch

    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor,
      fetchImpl,
      invalidate,
    })

    await expect(transport.invoke('ping')).resolves.toBe('recovered')
    expect(invalidate).toHaveBeenCalledTimes(1)
    expect(fetchImpl).toHaveBeenCalledTimes(2)
  })

  it('重试后仍失败时抛出带原因的错误', async () => {
    const invalidate = vi.fn()
    const fetchImpl = createStatusFetch(401, { ok: false, error: 'unauthorized' })
    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => DESCRIPTOR,
      fetchImpl,
      invalidate,
    })

    await expect(transport.invoke('ping')).rejects.toThrow(/401/)
    expect(invalidate).toHaveBeenCalledTimes(1)
    expect(fetchImpl).toHaveBeenCalledTimes(2)
  })

  it('encoding 为 base64 时把响应还原为 ArrayBuffer', async () => {
    const payload = new Uint8Array([1, 2, 3])
    const fetchImpl = createFetch({ ok: true, data: bytesToBase64(payload), encoding: 'base64' })
    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => DESCRIPTOR,
      fetchImpl,
    })

    const result = await transport.invoke<ArrayBuffer>('read_bytes')

    expect(result).toBeInstanceOf(ArrayBuffer)
    expect(Array.from(new Uint8Array(result))).toEqual([1, 2, 3])
  })

  it('envelope.error 为 undefined 时抛出 Error', async () => {
    const fetchImpl = createFetch({ ok: false })
    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => DESCRIPTOR,
      fetchImpl,
    })

    await expect(transport.invoke('boom')).rejects.toBeInstanceOf(Error)
  })

  it('envelope.error 有值时原样抛出', async () => {
    const fetchImpl = createFetch({ ok: false, error: '业务错误' })
    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => DESCRIPTOR,
      fetchImpl,
    })

    await expect(transport.invoke('boom')).rejects.toBe('业务错误')
  })

  it('invoke 传入 AbortSignal', async () => {
    let signal: AbortSignal | undefined
    const fetchImpl = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
      signal = init?.signal ?? undefined
      return {
        ok: true,
        status: 200,
        json: async () => ({ ok: true, data: null }),
      } as unknown as Response
    }) as unknown as typeof fetch

    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => DESCRIPTOR,
      fetchImpl,
    })
    await transport.invoke('ping')

    expect(signal).toBeInstanceOf(AbortSignal)
  })

  it('没有 AbortSignal.timeout 时退回手写 AbortController', async () => {
    const original = Object.getOwnPropertyDescriptor(AbortSignal, 'timeout')
    Object.defineProperty(AbortSignal, 'timeout', { value: undefined, configurable: true })
    try {
      let signal: AbortSignal | undefined
      const fetchImpl = vi.fn(async (_input: RequestInfo | URL, init?: RequestInit) => {
        signal = init?.signal ?? undefined
        return {
          ok: true,
          status: 200,
          json: async () => ({ ok: true, data: null }),
        } as unknown as Response
      }) as unknown as typeof fetch

      const transport = new BridgeTransport({
        clientId: CLIENT_ID,
        resolveDescriptor: async () => DESCRIPTOR,
        fetchImpl,
      })
      await transport.invoke('ping')

      expect(signal).toBeInstanceOf(AbortSignal)
    } finally {
      if (original) {
        Object.defineProperty(AbortSignal, 'timeout', original)
      } else {
        delete (AbortSignal as unknown as Record<string, unknown>).timeout
      }
    }
  })
})

describe('BridgeTransport 超时处理', () => {
  it('invoke 超时时抛出超时错误，不重试也不使描述信息失效', async () => {
    const invalidate = vi.fn()
    const fetchImpl = createHangingFetch()
    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => DESCRIPTOR,
      fetchImpl,
      invalidate,
      timeoutMs: 20,
    })

    const error = await transport.invoke('write_file').catch((e: unknown) => e)

    expect(error).toBeInstanceOf(BridgeTimeoutError)
    expect((error as Error).name).toBe('BridgeTimeoutError')
    expect((error as Error).message).toContain('write_file')
    expect((error as Error).message).toMatch(/超时（20ms）/)
    // 超时不得触发「失效 + 重发现 + 重试」——写命令不能跑第二遍。
    expect(invalidate).not.toHaveBeenCalled()
    expect(fetchImpl).toHaveBeenCalledTimes(1)
  })

  it('没有 AbortSignal.timeout 时（手写 AbortController）超时同样不重试', async () => {
    const original = Object.getOwnPropertyDescriptor(AbortSignal, 'timeout')
    Object.defineProperty(AbortSignal, 'timeout', { value: undefined, configurable: true })
    try {
      const invalidate = vi.fn()
      const fetchImpl = createHangingFetch()
      const transport = new BridgeTransport({
        clientId: CLIENT_ID,
        resolveDescriptor: async () => DESCRIPTOR,
        fetchImpl,
        invalidate,
        timeoutMs: 20,
      })

      const error = await transport.invoke('write_file').catch((e: unknown) => e)

      expect(error).toBeInstanceOf(BridgeTimeoutError)
      expect((error as Error).message).toMatch(/超时（20ms）/)
      expect(invalidate).not.toHaveBeenCalled()
      expect(fetchImpl).toHaveBeenCalledTimes(1)
    } finally {
      if (original) {
        Object.defineProperty(AbortSignal, 'timeout', original)
      } else {
        delete (AbortSignal as unknown as Record<string, unknown>).timeout
      }
    }
  })

  it('pollEvents 超时时抛出超时错误，同样不重试', async () => {
    const invalidate = vi.fn()
    const fetchImpl = createHangingFetch()
    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => DESCRIPTOR,
      fetchImpl,
      invalidate,
      timeoutMs: 20,
    })

    const error = await transport.pollEvents(0).catch((e: unknown) => e)

    expect(error).toBeInstanceOf(BridgeTimeoutError)
    expect((error as Error).message).toMatch(/超时（20ms）/)
    expect(invalidate).not.toHaveBeenCalled()
    expect(fetchImpl).toHaveBeenCalledTimes(1)
  })

  it('响应体迟迟读不完时，超时仍然中止请求并报超时错误', async () => {
    // 回归：超时定时器原先在 `fetch` resolve 后**立即**清理，
    // 于是「响应头已到、响应体未读完」的慢速响应**不会**被中止。
    const invalidate = vi.fn()
    const fetchImpl = createSlowBodyFetch()
    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => DESCRIPTOR,
      fetchImpl,
      invalidate,
      timeoutMs: 20,
    })

    const error = await transport.invoke('ping').catch((e: unknown) => e)

    expect(error).toBeInstanceOf(BridgeTimeoutError)
    expect((error as Error).name).toBe('BridgeTimeoutError')
    // 超时不得触发「失效 + 重新发现 + 重试」。
    expect(invalidate).not.toHaveBeenCalled()
    expect(fetchImpl).toHaveBeenCalledTimes(1)
  })

  it('没有 AbortSignal.timeout 时，慢速响应体同样被超时中止', async () => {
    // 手写 `AbortController` 路径下 `clear()` **真的**会取消定时器，
    // 因此只有把清理时机推迟到「读完响应体之后」，慢速响应体才会被中止。
    const original = Object.getOwnPropertyDescriptor(AbortSignal, 'timeout')
    Object.defineProperty(AbortSignal, 'timeout', { value: undefined, configurable: true })
    try {
      const fetchImpl = createSlowBodyFetch()
      const transport = new BridgeTransport({
        clientId: CLIENT_ID,
        resolveDescriptor: async () => DESCRIPTOR,
        fetchImpl,
        timeoutMs: 20,
      })

      const error = await transport.invoke('ping').catch((e: unknown) => e)

      expect(error).toBeInstanceOf(BridgeTimeoutError)
    } finally {
      if (original) {
        Object.defineProperty(AbortSignal, 'timeout', original)
      } else {
        delete (AbortSignal as unknown as Record<string, unknown>).timeout
      }
    }
  })

  it('pollEvents 的响应体迟迟读不完时同样按超时处理', async () => {
    const fetchImpl = createSlowBodyFetch()
    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => DESCRIPTOR,
      fetchImpl,
      timeoutMs: 20,
    })

    const error = await transport.pollEvents(0).catch((e: unknown) => e)

    expect(error).toBeInstanceOf(BridgeTimeoutError)
    expect((error as Error).message).toMatch(/超时（20ms）/)
  })
})

describe('BridgeTransport.startEventPolling', () => {
  it('轮询并投递事件，直到停止', async () => {
    vi.useFakeTimers()
    try {
      let tick = 0
      const fetchImpl = vi.fn(async () => {
        tick += 1
        return {
          ok: true,
          status: 200,
          json: async () => ({
            cursor: tick,
            events: [{ event: 'log-data', payload: `line-${tick}` }],
          }),
        } as unknown as Response
      }) as unknown as typeof fetch

      const transport = new BridgeTransport({
        clientId: CLIENT_ID,
        resolveDescriptor: async () => DESCRIPTOR,
        fetchImpl,
      })
      const received: string[] = []
      const stop = transport.startEventPolling(
        (event) => received.push(String(event.payload)),
        1000,
      )

      await vi.advanceTimersByTimeAsync(0)
      expect(received).toEqual(['line-1'])

      await vi.advanceTimersByTimeAsync(1000)
      expect(received).toEqual(['line-1', 'line-2'])

      stop()
      await vi.advanceTimersByTimeAsync(5000)
      expect(received).toEqual(['line-1', 'line-2'])
    } finally {
      vi.useRealTimers()
    }
  })

  it('连续失败只在第一跳告警', async () => {
    vi.useFakeTimers()
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined)
    try {
      const fetchImpl = vi.fn(async () => {
        throw new Error('network down')
      }) as unknown as typeof fetch

      const transport = new BridgeTransport({
        clientId: CLIENT_ID,
        resolveDescriptor: async () => DESCRIPTOR,
        fetchImpl,
      })
      const stop = transport.startEventPolling(() => undefined, 1000)

      await vi.advanceTimersByTimeAsync(0)
      await vi.advanceTimersByTimeAsync(1000)
      await vi.advanceTimersByTimeAsync(1000)

      expect(warn).toHaveBeenCalledTimes(1)
      stop()
    } finally {
      vi.useRealTimers()
    }
  })

  it('恢复之后也不再输出告警', async () => {
    vi.useFakeTimers()
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined)
    try {
      let healthy = false
      const fetchImpl = vi.fn(async () => {
        if (!healthy) throw new Error('network down')
        return {
          ok: true,
          status: 200,
          json: async () => ({ cursor: 1, dropped: 0, events: [] }),
        } as unknown as Response
      })

      const transport = new BridgeTransport({
        clientId: CLIENT_ID,
        resolveDescriptor: async () => DESCRIPTOR,
        fetchImpl: fetchImpl as unknown as typeof fetch,
      })
      const stop = transport.startEventPolling(() => undefined, 1000)

      // 失败一跳：告警。
      await vi.advanceTimersByTimeAsync(0)
      expect(warn).toHaveBeenCalledTimes(1)

      // 恢复正常。
      healthy = true
      await vi.advanceTimersByTimeAsync(1000)

      // 再次失败：不再输出。
      healthy = false
      await vi.advanceTimersByTimeAsync(1000)
      await vi.advanceTimersByTimeAsync(1000)

      expect(warn).toHaveBeenCalledTimes(1)
      stop()
    } finally {
      vi.useRealTimers()
    }
  })

  it('dropped 大于 0 时告警一次，恢复后允许再次告警', async () => {
    vi.useFakeTimers()
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined)
    try {
      // 依次：丢弃 3 条 → 正常 → 正常 → 再丢弃 5 条。
      const droppedSequence = [3, 0, 0, 5]
      let tick = 0
      const fetchImpl = vi.fn(async () => {
        const dropped = droppedSequence[Math.min(tick, droppedSequence.length - 1)]
        tick += 1
        return {
          ok: true,
          status: 200,
          json: async () => ({ cursor: tick, dropped, events: [] }),
        } as unknown as Response
      }) as unknown as typeof fetch

      const transport = new BridgeTransport({
        clientId: CLIENT_ID,
        resolveDescriptor: async () => DESCRIPTOR,
        fetchImpl,
      })
      const stop = transport.startEventPolling(() => undefined, 1000)

      // 第一跳丢弃了 3 条：告警一次。
      await vi.advanceTimersByTimeAsync(0)
      expect(warn).toHaveBeenCalledTimes(1)
      expect(String(warn.mock.calls[0][0])).toContain('3')

      // 恢复正常：不再告警。
      await vi.advanceTimersByTimeAsync(1000)
      await vi.advanceTimersByTimeAsync(1000)
      expect(warn).toHaveBeenCalledTimes(1)

      // 再次溢出：恢复之后允许再次告警。
      await vi.advanceTimersByTimeAsync(1000)
      expect(warn).toHaveBeenCalledTimes(2)
      expect(String(warn.mock.calls[1][0])).toContain('5')

      stop()
    } finally {
      vi.useRealTimers()
    }
  })

  it('页面隐藏时暂停轮询，恢复可见后立即拉一次', async () => {
    vi.useFakeTimers()
    try {
      let tick = 0
      const fetchMock = vi.fn(async () => {
        tick += 1
        return {
          ok: true,
          status: 200,
          json: async () => ({ cursor: tick, dropped: 0, events: [] }),
        } as unknown as Response
      })

      const transport = new BridgeTransport({
        clientId: CLIENT_ID,
        resolveDescriptor: async () => DESCRIPTOR,
        fetchImpl: fetchMock as unknown as typeof fetch,
      })
      const stop = transport.startEventPolling(() => undefined, 1000)

      await vi.advanceTimersByTimeAsync(0)
      expect(fetchMock.mock.calls.length).toBe(1)

      // 切到后台：暂停轮询。
      Object.defineProperty(document, 'visibilityState', { value: 'hidden', configurable: true })
      document.dispatchEvent(new Event('visibilitychange'))
      await vi.advanceTimersByTimeAsync(5000)
      expect(fetchMock.mock.calls.length).toBe(1)

      // 回到前台：立即拉一次。
      Object.defineProperty(document, 'visibilityState', { value: 'visible', configurable: true })
      document.dispatchEvent(new Event('visibilitychange'))
      await vi.advanceTimersByTimeAsync(0)
      expect(fetchMock.mock.calls.length).toBe(2)

      stop()
      delete (document as unknown as Record<string, unknown>).visibilityState
    } finally {
      vi.useRealTimers()
    }
  })

  it('409 时立即停止轮询并告警', async () => {
    vi.useFakeTimers()
    const warn = vi.spyOn(console, 'warn').mockImplementation(() => undefined)
    try {
      const fetchMock = vi.fn(async () => {
        return {
          ok: false,
          status: 409,
          json: async () => ({ ok: false, error: 'client is streaming' }),
        } as unknown as Response
      })

      const transport = new BridgeTransport({
        clientId: CLIENT_ID,
        resolveDescriptor: async () => DESCRIPTOR,
        fetchImpl: fetchMock as unknown as typeof fetch,
      })
      const stop = transport.startEventPolling(() => undefined, 1000)

      await vi.advanceTimersByTimeAsync(0)
      expect(warn).toHaveBeenCalledTimes(1)

      const callsAfterStop = fetchMock.mock.calls.length
      await vi.advanceTimersByTimeAsync(5000)
      expect(fetchMock.mock.calls.length).toBe(callsAfterStop)
      stop()
    } finally {
      vi.useRealTimers()
    }
  })
})

describe('未找到调试桥时的错误提示', () => {
  it('默认情况给出两条可执行的下一步（启动应用 / 随机端口）', async () => {
    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => null,
      fetchImpl: createFetch({}),
    })

    const error = await captureInvokeError(transport)
    expect(error.message).toContain('未找到调试桥')
    // 桌面应用没启动 → 先跑起来。
    expect(error.message).toContain('`pnpm tauri dev`')
    // 应用已启动但端口随机 → 注册 vite 插件（或显式传 port）。
    expect(error.message).toContain('webDevBridgeVitePlugin()')
    expect(error.message).toContain('`port`')
    // 错误类型语义不变：仍是普通的 Error。
    expect(error.name).toBe('Error')
  })

  it('显式端口探测失败时说明「配置的端口上没有桥」', async () => {
    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => null,
      fetchImpl: createFetch({}),
      explicitPort: 7788,
    })

    const error = await captureInvokeError(transport)
    expect(error.message).toContain('未找到调试桥')
    expect(error.message).toContain('配置的端口 7788 上没有桥')
    // 显式端口时不回退，因此「注册 vite 插件」这条建议**不适用**。
    expect(error.message).not.toContain('webDevBridgeVitePlugin()')
    expect(error.name).toBe('Error')
  })

  it('兜底探测端口取自实际探测的端口，不写死 6222', async () => {
    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => null,
      fetchImpl: createFetch({}),
      fallbackPort: 7788,
    })

    const error = await captureInvokeError(transport)
    expect(error.message).toContain('兜底探测端口 7788')
    expect(error.message).not.toContain('6222')
  })

  it('buildNotFoundMessage 是纯函数：同样输入给出同样输出', () => {
    expect(buildNotFoundMessage()).toBe(buildNotFoundMessage())
    expect(buildNotFoundMessage({ explicitPort: 6222 })).toBe(
      buildNotFoundMessage({ explicitPort: 6222 }),
    )
  })

  it('buildNotFoundMessage 分情形输出', () => {
    const fallback = buildNotFoundMessage()
    expect(fallback).toContain('未找到调试桥')
    expect(fallback).toContain('pnpm tauri dev')
    expect(fallback).toContain('webDevBridgeVitePlugin()')
    // 默认情形说「兜底探测端口」并给出**实际**端口。
    expect(fallback).toContain('兜底探测端口 6222')

    const explicitPort = buildNotFoundMessage({ explicitPort: 7788 })
    expect(explicitPort).toContain('配置的端口 7788 上没有桥')
  })
})

describe('显式 baseUrl 指向没有桥的地址时', () => {
  const BASE_URL = 'http://127.0.0.1:9999'

  it('说明「配置的地址上没有桥」并给出启动应用的下一步', async () => {
    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      // **真实链路**：显式 baseUrl 不探测、不回退，发现阶段直接给出描述信息，
      // 因此「地址上没有桥」这件事只有等真正发请求失败时才知道。
      resolveDescriptor: () => waitForBridge({ baseUrl: BASE_URL }),
      fetchImpl: createConnectionRefusedFetch(),
      explicitBaseUrl: BASE_URL,
    })

    const error = await captureInvokeError(transport)
    expect(error.message).toContain(`配置的地址 ${BASE_URL} 上没有桥`)
    expect(error.message).toContain('pnpm tauri dev')
    // 底层 errno 只作为「技术细节」出现，**不是**主文案。
    expect(error.message).toContain('技术细节')
  })

  it('拉取事件时同样说明「配置的地址上没有桥」', async () => {
    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: () => waitForBridge({ baseUrl: BASE_URL }),
      fetchImpl: createConnectionRefusedFetch(),
      explicitBaseUrl: BASE_URL,
    })

    const error = await transport.pollEvents(0).catch((e: unknown) => e)
    expect((error as Error).message).toContain(`配置的地址 ${BASE_URL} 上没有桥`)
    expect((error as Error).message).toContain('pnpm tauri dev')
  })
})

describe('401 的错误提示', () => {
  it('说明「前端没拿到令牌」并给出可执行的下一步', async () => {
    const fetchImpl = createStatusFetch(401, { ok: false, error: 'unauthorized' })
    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => DESCRIPTOR,
      fetchImpl,
    })

    const error = await captureInvokeError(transport)
    expect(error.message).toContain('令牌')
    expect(error.message).toContain('webDevBridgeVitePlugin()')
    expect(error.message).toContain('installWebDevBridge({ token })')
    // 状态码语义不变：仍然是 401，且**不是**超时错误。
    expect(error.message).toContain('401')
    expect(error.name).not.toBe('BridgeTimeoutError')
  })

  it('拉取事件时同样给出「前端没拿到令牌」的可执行文案', async () => {
    const fetchImpl = createStatusFetch(401, { ok: false, error: 'unauthorized' })
    const transport = new BridgeTransport({
      clientId: CLIENT_ID,
      resolveDescriptor: async () => DESCRIPTOR,
      fetchImpl,
    })

    const error = await transport.pollEvents(0).catch((e: unknown) => e)
    expect((error as Error).message).toContain('令牌')
    expect((error as Error).message).toContain('webDevBridgeVitePlugin()')
  })

  it('BridgeHttpError 保持 status 与 name 语义', () => {
    const error = new BridgeHttpError('boom', 401)
    expect(error.name).toBe('BridgeHttpError')
    expect(error.status).toBe(401)
  })
})
