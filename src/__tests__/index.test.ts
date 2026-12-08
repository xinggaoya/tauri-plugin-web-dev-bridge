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
