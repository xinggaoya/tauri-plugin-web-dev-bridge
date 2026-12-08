import { describe, expect, it, vi } from 'vitest'
import { discoverBridge, getClientId, waitForBridge } from '../discovery'
import { BRIDGE_HEALTH_MARKER } from '../constants'

/** 构造一个按 URL 分流的假 fetch。 */
function createFetch(routes: Record<string, unknown>) {
  return vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    const key = Object.keys(routes).find((route) => url.includes(route))
    if (key === undefined) {
      return { ok: false, status: 404, json: async () => ({}) } as unknown as Response
    }
    return {
      ok: true,
      status: 200,
      json: async () => routes[key],
    } as unknown as Response
  }) as unknown as typeof fetch
}

/** 一份合法的 `/health` 响应。 */
function health(app = 'com.example.app') {
  return { ok: true, bridge: BRIDGE_HEALTH_MARKER, version: '0.2.0', pid: 42, app }
}

describe('discoverBridge', () => {
  it('优先使用同源发现路由，并探活确认端口可用', async () => {
    const fetchImpl = createFetch({
      '/__tauri_dev_bridge__/info': { port: 7000, pid: 42, url: 'http://127.0.0.1:7000' },
      '/health': health(),
    })

    const descriptor = await discoverBridge({ fetchImpl })

    expect(descriptor?.port).toBe(7000)
    expect(descriptor?.pid).toBe(42)
  })

  it('描述文件是陈旧数据时回退到默认端口探测', async () => {
    const fetchImpl = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input)
      if (url.includes('/__tauri_dev_bridge__/info')) {
        return {
          ok: true,
          status: 200,
          json: async () => ({ port: 7000, pid: 1, url: 'http://127.0.0.1:7000' }),
        } as unknown as Response
      }
      if (url.includes(':6222/health')) {
        return {
          ok: true,
          status: 200,
          json: async () => health(),
        } as unknown as Response
      }
      return { ok: false, status: 404, json: async () => ({}) } as unknown as Response
    }) as unknown as typeof fetch

    const descriptor = await discoverBridge({ fetchImpl })

    expect(descriptor?.port).toBe(6222)
    expect(descriptor?.pid).toBe(42)
  })

  it('显式给出 baseUrl 时不做任何探测', async () => {
    const fetchImpl = createFetch({})

    const descriptor = await discoverBridge({ baseUrl: 'http://127.0.0.1:1234', fetchImpl })

    expect(descriptor?.url).toBe('http://127.0.0.1:1234')
  })

  it('桥不可用时返回 null', async () => {
    const fetchImpl = createFetch({})

    const descriptor = await discoverBridge({ fetchImpl })

    expect(descriptor).toBeNull()
  })

  it('探测时网络异常也视为不可用', async () => {
    const fetchImpl = vi.fn(async (_input: RequestInfo | URL) => {
      throw new Error('connection refused')
    }) as unknown as typeof fetch

    const descriptor = await discoverBridge({ fetchImpl })

    expect(descriptor).toBeNull()
  })

  it('baseUrl 不是合法 URL 时端口退化为 0', async () => {
    const descriptor = await discoverBridge({ baseUrl: 'not-a-url' })

    expect(descriptor?.url).toBe('not-a-url')
    expect(descriptor?.port).toBe(0)
  })

  it('从发现路由带回 token 与 app', async () => {
    const fetchImpl = createFetch({
      '/__tauri_dev_bridge__/info': {
        port: 7000,
        pid: 42,
        url: 'http://127.0.0.1:7000',
        token: 'a'.repeat(64),
        app: 'com.example.app',
        startedAt: 1733700000000,
      },
      '/health': health(),
    })

    const descriptor = await discoverBridge({ fetchImpl })

    expect(descriptor?.token).toBe('a'.repeat(64))
    expect(descriptor?.app).toBe('com.example.app')
    expect(descriptor?.startedAt).toBe(1733700000000)
  })

  it('/health 的 bridge 字段不符时视为不可用', async () => {
    const fetchImpl = createFetch({
      '/health': { ok: true, bridge: 'some-other-bridge', pid: 42 },
    })

    const descriptor = await discoverBridge({ fetchImpl })

    expect(descriptor).toBeNull()
  })

  it('描述文件的 app 与 /health 不一致时视为不可用', async () => {
    const fetchImpl = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input)
      if (url.includes('/__tauri_dev_bridge__/info')) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            port: 7000,
            pid: 42,
            url: 'http://127.0.0.1:7000',
            app: 'com.example.app',
          }),
        } as unknown as Response
      }
      if (url.includes(':7000/health')) {
        return {
          ok: true,
          status: 200,
          json: async () => health('com.other.app'),
        } as unknown as Response
      }
      return { ok: false, status: 404, json: async () => ({}) } as unknown as Response
    }) as unknown as typeof fetch

    const descriptor = await discoverBridge({ fetchImpl })

    expect(descriptor).toBeNull()
  })

  it('显式给出 port 时探测失败直接返回 null，且不请求发现路由', async () => {
    const fetchMock = vi.fn(async (_input: RequestInfo | URL) => {
      return { ok: false, status: 404, json: async () => ({}) } as unknown as Response
    })

    const descriptor = await discoverBridge({
      port: 7000,
      fetchImpl: fetchMock as unknown as typeof fetch,
    })

    expect(descriptor).toBeNull()
    const urls = fetchMock.mock.calls.map((call) => String(call[0]))
    expect(urls).toHaveLength(1)
    expect(urls[0]).toContain(':7000/health')
    expect(urls.some((url) => url.includes('/__tauri_dev_bridge__/info'))).toBe(false)
    expect(urls.some((url) => url.includes(':6222/health'))).toBe(false)
  })
})

describe('waitForBridge', () => {
  it('超时后返回 null', async () => {
    const fetchImpl = vi.fn(async () => {
      return { ok: false, status: 404, json: async () => ({}) } as unknown as Response
    }) as unknown as typeof fetch

    const descriptor = await waitForBridge({ timeoutMs: 0, fetchImpl })

    expect(descriptor).toBeNull()
    expect(fetchImpl).toHaveBeenCalled()
  })
})

describe('getClientId', () => {
  it('同一会话内返回稳定标识', () => {
    const first = getClientId()
    const second = getClientId()
    expect(first).toBe(second)
    expect(first.length).toBeGreaterThan(0)
  })
})
