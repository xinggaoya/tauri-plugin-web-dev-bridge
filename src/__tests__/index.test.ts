import { afterEach, describe, expect, it, vi } from 'vitest'
import { installWebDevBridge } from '../index'

interface BridgeGlobals {
  __TAURI_INTERNALS__?: unknown
  __TAURI_EVENT_PLUGIN_INTERNALS__?: unknown
  __TAURI_DEV_BRIDGE__?: unknown
  isTauri?: boolean
}

const scope = globalThis as BridgeGlobals

/** 构造一个按路径分流的假 fetch。 */
function createBridgeFetch() {
  const urls: string[] = []
  const fetchImpl = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input)
    urls.push(url)
    if (url.includes('/invoke')) {
      return {
        ok: true,
        status: 200,
        json: async () => ({ ok: true, data: 7 }),
      } as unknown as Response
    }
    if (url.includes('/events')) {
      return {
        ok: true,
        status: 200,
        json: async () => ({ ok: true, cursor: 1, dropped: 0, events: [] }),
      } as unknown as Response
    }
    return { ok: false, status: 404, json: async () => ({}) } as unknown as Response
  }) as unknown as typeof fetch
  return { fetchImpl, urls }
}

afterEach(() => {
  delete scope.__TAURI_INTERNALS__
  delete scope.__TAURI_EVENT_PLUGIN_INTERNALS__
  delete scope.__TAURI_DEV_BRIDGE__
  delete scope.isTauri
})

describe('installWebDevBridge', () => {
  it('Tauri 环境下不安装，也不改动全局对象', async () => {
    const original = { marker: true }
    scope.__TAURI_INTERNALS__ = original

    const handle = installWebDevBridge()

    expect(handle.installed).toBe(false)
    expect(scope.__TAURI_INTERNALS__).toBe(original)
    expect(scope.__TAURI_EVENT_PLUGIN_INTERNALS__).toBeUndefined()
    expect(scope.__TAURI_DEV_BRIDGE__).toBeUndefined()

    await expect(handle.ready()).resolves.toBeNull()
    expect(() => handle.dispose()).not.toThrow()
    expect(scope.__TAURI_INTERNALS__).toBe(original)
  })

  it('events 为 false 时不轮询事件', async () => {
    const { fetchImpl, urls } = createBridgeFetch()

    const handle = installWebDevBridge({
      baseUrl: 'http://127.0.0.1:6222',
      events: false,
      fetchImpl,
    })
    const internals = scope.__TAURI_INTERNALS__ as {
      invoke(cmd: string, args: Record<string, unknown>): Promise<unknown>
      transformCallback(callback: (payload: unknown) => void): number
    }

    const handlerId = internals.transformCallback(() => undefined)
    await internals.invoke('plugin:event|listen', { event: 'traffic-data', handler: handlerId })

    await new Promise((resolve) => setTimeout(resolve, 30))
    expect(urls.some((url) => url.includes('/events'))).toBe(false)

    handle.dispose()
  })

  it('普通浏览器里注入 internals、事件插件 internals 与调试句柄', () => {
    const { fetchImpl } = createBridgeFetch()

    const handle = installWebDevBridge({ baseUrl: 'http://127.0.0.1:6222', fetchImpl })

    expect(handle.installed).toBe(true)
    expect(handle.clientId.length).toBeGreaterThan(0)
    expect(scope.__TAURI_INTERNALS__).toBeDefined()
    expect(scope.__TAURI_EVENT_PLUGIN_INTERNALS__).toBeDefined()
    expect(scope.__TAURI_DEV_BRIDGE__).toBe(handle)
  })

  it('未 listen 之前不发起事件轮询，首次 listen 之后才开始', async () => {
    const { fetchImpl, urls } = createBridgeFetch()

    const handle = installWebDevBridge({ baseUrl: 'http://127.0.0.1:6222', fetchImpl })
    const internals = scope.__TAURI_INTERNALS__ as {
      invoke(cmd: string, args: Record<string, unknown>): Promise<unknown>
      transformCallback(callback: (payload: unknown) => void): number
    }

    await new Promise((resolve) => setTimeout(resolve, 20))
    expect(urls.some((url) => url.includes('/events'))).toBe(false)

    const handlerId = internals.transformCallback(() => undefined)
    await internals.invoke('plugin:event|listen', { event: 'traffic-data', handler: handlerId })

    await vi.waitFor(() => {
      expect(urls.some((url) => url.includes('/events'))).toBe(true)
    })

    handle.dispose()
  })

  it('dispose() 停止轮询并清理全局对象', async () => {
    const { fetchImpl, urls } = createBridgeFetch()

    const handle = installWebDevBridge({ baseUrl: 'http://127.0.0.1:6222', fetchImpl })
    const internals = scope.__TAURI_INTERNALS__ as {
      invoke(cmd: string, args: Record<string, unknown>): Promise<unknown>
      transformCallback(callback: (payload: unknown) => void): number
    }
    const handlerId = internals.transformCallback(() => undefined)
    await internals.invoke('plugin:event|listen', { event: 'traffic-data', handler: handlerId })
    await vi.waitFor(() => {
      expect(urls.some((url) => url.includes('/events'))).toBe(true)
    })

    handle.dispose()

    expect(scope.__TAURI_INTERNALS__).toBeUndefined()
    expect(scope.__TAURI_EVENT_PLUGIN_INTERNALS__).toBeUndefined()
    expect(scope.__TAURI_DEV_BRIDGE__).toBeUndefined()

    const countAfterDispose = urls.length
    await new Promise((resolve) => setTimeout(resolve, 50))
    expect(urls.length).toBe(countAfterDispose)
  })

  it('重复安装返回同一个句柄', () => {
    const { fetchImpl } = createBridgeFetch()

    const first = installWebDevBridge({ baseUrl: 'http://127.0.0.1:6222', fetchImpl })
    const second = installWebDevBridge({ baseUrl: 'http://127.0.0.1:6222', fetchImpl })

    expect(second).toBe(first)
    expect(scope.__TAURI_DEV_BRIDGE__).toBe(first)
  })

  it('sessionStorage 不可用时，invoke 与事件轮询使用同一个 clientId', async () => {
    // 回归：sessionStorage 不可用（隐私模式 / 沙箱 iframe / 存储被禁用）时，
    // `getClientId()` 每次调用都会**新生成**一个随机 id。
    // 若传输层每次请求都重新取一次，句柄里的 id、`/invoke` 用的 id、
    // `/events` 用的 id 三者互不相同 → Rust 侧订阅注册在 B、浏览器轮询 C
    // → **一条事件都收不到且没有任何报错**。
    const hadOwn = Object.prototype.hasOwnProperty.call(globalThis, 'sessionStorage')
    const original = Object.getOwnPropertyDescriptor(globalThis, 'sessionStorage')
    Object.defineProperty(globalThis, 'sessionStorage', {
      configurable: true,
      get() {
        throw new Error('sessionStorage is disabled')
      },
    })

    try {
      const invokeBodies: Record<string, unknown>[] = []
      const eventUrls: string[] = []
      const fetchImpl = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input)
        if (url.includes('/invoke')) {
          invokeBodies.push(JSON.parse(String(init?.body)) as Record<string, unknown>)
          return {
            ok: true,
            status: 200,
            json: async () => ({ ok: true, data: 1 }),
          } as unknown as Response
        }
        if (url.includes('/events')) {
          eventUrls.push(url)
          return {
            ok: true,
            status: 200,
            json: async () => ({ ok: true, cursor: 1, dropped: 0, events: [] }),
          } as unknown as Response
        }
        return { ok: false, status: 404, json: async () => ({}) } as unknown as Response
      }) as unknown as typeof fetch

      const handle = installWebDevBridge({ baseUrl: 'http://127.0.0.1:6222', fetchImpl })
      const internals = scope.__TAURI_INTERNALS__ as {
        invoke(cmd: string, args?: Record<string, unknown>): Promise<unknown>
        transformCallback(callback: (payload: unknown) => void): number
      }

      const handlerId = internals.transformCallback(() => undefined)
      await internals.invoke('plugin:event|listen', { event: 'traffic-data', handler: handlerId })

      await vi.waitFor(() => {
        expect(eventUrls.length).toBeGreaterThan(0)
      })

      const invokeClientId = invokeBodies[0]?.clientId
      const eventsClientId = new URL(eventUrls[0]).searchParams.get('client')

      expect(invokeClientId).toBe(handle.clientId)
      expect(eventsClientId).toBe(handle.clientId)

      handle.dispose()
    } finally {
      if (hadOwn && original) {
        Object.defineProperty(globalThis, 'sessionStorage', original)
      } else {
        delete (globalThis as unknown as Record<string, unknown>).sessionStorage
      }
    }
  })

  it('webviewLabel 决定 metadata.currentWebview.label', () => {
    const { fetchImpl } = createBridgeFetch()

    installWebDevBridge({
      baseUrl: 'http://127.0.0.1:6222',
      windowLabel: 'main',
      webviewLabel: 'main-webview',
      fetchImpl,
    })

    const internals = scope.__TAURI_INTERNALS__ as {
      metadata: { currentWindow: { label: string }; currentWebview: { label: string } }
    }

    expect(internals.metadata.currentWindow.label).toBe('main')
    expect(internals.metadata.currentWebview.label).toBe('main-webview')
  })

  it('显式 baseUrl 指向没有桥的端口时，给出「配置的地址上没有桥」的可执行提示', async () => {
    // 真实链路：显式 baseUrl **不探测、不回退**（发现阶段直接给出描述信息），
    // 因此「地址上没有桥」只有等真正发请求失败时才知道——
    // 这时必须说清「配置的地址上没有桥」并给出「先跑 pnpm tauri dev」的下一步。
    const baseUrl = 'http://127.0.0.1:9999'
    const fetchImpl = vi.fn(async () => {
      const error = new TypeError('fetch failed')
      ;(error as { cause?: unknown }).cause = { code: 'ECONNREFUSED' }
      throw error
    }) as unknown as typeof fetch

    const handle = installWebDevBridge({ baseUrl, fetchImpl })
    const internals = scope.__TAURI_INTERNALS__ as {
      invoke(cmd: string, args?: Record<string, unknown>): Promise<unknown>
    }

    const error = await internals.invoke('db_get_app_config').catch((e: unknown) => e)

    expect((error as Error).message).toContain(`配置的地址 ${baseUrl} 上没有桥`)
    expect((error as Error).message).toContain('pnpm tauri dev')

    handle.dispose()
  })

  it('桥重启后（端口与 token 都变了）重新发现并重试一次', async () => {
    const urls: string[] = []
    let bridgePort = 6222

    const fetchImpl = vi.fn(async (input: RequestInfo | URL) => {
      const url = String(input)
      urls.push(url)

      if (url.includes('/__tauri_dev_bridge__/info')) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            port: bridgePort,
            pid: 42,
            url: `http://127.0.0.1:${bridgePort}`,
            token: `token-${bridgePort}`,
            app: 'com.example.app',
          }),
        } as unknown as Response
      }

      if (url.includes('/health')) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            bridge: 'tauri-plugin-web-dev-bridge',
            pid: 42,
            app: 'com.example.app',
          }),
        } as unknown as Response
      }

      if (url.includes(':6222/invoke')) {
        // 模拟桥重启：端口与 token 都变了，旧描述信息随即失效。
        bridgePort = 7000
        return {
          ok: false,
          status: 401,
          json: async () => ({ ok: false, error: 'unauthorized' }),
        } as unknown as Response
      }

      if (url.includes(':7000/invoke')) {
        return {
          ok: true,
          status: 200,
          json: async () => ({ ok: true, data: 'after-restart' }),
        } as unknown as Response
      }

      return { ok: false, status: 404, json: async () => ({}) } as unknown as Response
    }) as unknown as typeof fetch

    const handle = installWebDevBridge({ fetchImpl })
    const internals = scope.__TAURI_INTERNALS__ as {
      invoke(cmd: string, args?: Record<string, unknown>): Promise<unknown>
    }

    await expect(internals.invoke('db_get_app_config')).resolves.toBe('after-restart')
    expect(urls.some((url) => url.includes(':6222/invoke'))).toBe(true)
    expect(urls.some((url) => url.includes(':7000/invoke'))).toBe(true)

    handle.dispose()
  })
})
