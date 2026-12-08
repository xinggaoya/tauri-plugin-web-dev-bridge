import { describe, expect, it, vi } from 'vitest'
import { BridgeTransport } from '../transport'
import { bytesToBase64 } from '../serialize'
import type { BridgeDescriptor } from '../types'

const DESCRIPTOR: BridgeDescriptor = {
  port: 6222,
  pid: 1,
  url: 'http://127.0.0.1:6222',
}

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
    const transport = new BridgeTransport({ resolveDescriptor: async () => DESCRIPTOR, fetchImpl })

    const result = await transport.pollEvents(3)

    expect(result.cursor).toBe(7)
    expect(result.events).toEqual([{ event: 'traffic-data', payload: { up: 1 } }])
    expect(calls[0]).toContain('/events?client=')
    expect(calls[0]).toContain('since=3')
  })

  it('透出被丢弃的事件数', async () => {
    const fetchImpl = createFetch({ cursor: 2, dropped: 5, events: [] })
    const transport = new BridgeTransport({ resolveDescriptor: async () => DESCRIPTOR, fetchImpl })

    const result = await transport.pollEvents(0)

    expect(result.dropped).toBe(5)
  })

  it('桥不可用时抛出明确错误', async () => {
    const transport = new BridgeTransport({
      resolveDescriptor: async () => null,
      fetchImpl: createFetch({}),
    })

    await expect(transport.pollEvents(0)).rejects.toThrow(/未找到调试桥/)
  })

  it('409 时抛出明确错误', async () => {
    const fetchImpl = createStatusFetch(409, { ok: false, error: 'client is streaming' })
    const transport = new BridgeTransport({ resolveDescriptor: async () => DESCRIPTOR, fetchImpl })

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

    const transport = new BridgeTransport({ resolveDescriptor: async () => DESCRIPTOR, fetchImpl })
    await transport.invoke('db_get_app_config', { a: 1 })

    expect(body.cmd).toBe('db_get_app_config')
    expect(body.args).toEqual({ a: 1 })
    expect(typeof body.clientId).toBe('string')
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

    const transport = new BridgeTransport({ resolveDescriptor: async () => DESCRIPTOR, fetchImpl })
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

    const transport = new BridgeTransport({ resolveDescriptor, fetchImpl, invalidate })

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

    const transport = new BridgeTransport({ resolveDescriptor, fetchImpl, invalidate })

    await expect(transport.invoke('ping')).resolves.toBe('recovered')
    expect(invalidate).toHaveBeenCalledTimes(1)
    expect(fetchImpl).toHaveBeenCalledTimes(2)
  })

  it('重试后仍失败时抛出带原因的错误', async () => {
    const invalidate = vi.fn()
    const fetchImpl = createStatusFetch(401, { ok: false, error: 'unauthorized' })
    const transport = new BridgeTransport({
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
    const transport = new BridgeTransport({ resolveDescriptor: async () => DESCRIPTOR, fetchImpl })

    const result = await transport.invoke<ArrayBuffer>('read_bytes')

    expect(result).toBeInstanceOf(ArrayBuffer)
    expect(Array.from(new Uint8Array(result))).toEqual([1, 2, 3])
  })

  it('envelope.error 为 undefined 时抛出 Error', async () => {
    const fetchImpl = createFetch({ ok: false })
    const transport = new BridgeTransport({ resolveDescriptor: async () => DESCRIPTOR, fetchImpl })

    await expect(transport.invoke('boom')).rejects.toBeInstanceOf(Error)
  })

  it('envelope.error 有值时原样抛出', async () => {
    const fetchImpl = createFetch({ ok: false, error: '业务错误' })
    const transport = new BridgeTransport({ resolveDescriptor: async () => DESCRIPTOR, fetchImpl })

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

    const transport = new BridgeTransport({ resolveDescriptor: async () => DESCRIPTOR, fetchImpl })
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
