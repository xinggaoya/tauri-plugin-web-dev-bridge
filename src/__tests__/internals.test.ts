import { describe, expect, it, vi } from 'vitest'
import { createTauriInternals } from '../internals'
import { bytesToBase64 } from '../serialize'
import type { BridgeTransport } from '../transport'
import type { InvokeOptions } from '../types'

/** 构造一个只关心命令名与参数的假传输层。 */
function createTransport(handlers: Record<string, unknown> = {}) {
  let nextEventId = 42
  const invoke = vi.fn(
    async (
      cmd: string,
      _args: Record<string, unknown> = {},
      _options?: InvokeOptions,
    ): Promise<unknown> => {
      if (cmd in handlers) return handlers[cmd]
      if (cmd === 'plugin:event|listen') return nextEventId++
      return null
    },
  )
  return { transport: { invoke } as unknown as BridgeTransport, invoke }
}

describe('createTauriInternals', () => {
  it('为回调分配稳定 id 并能正确触发', () => {
    const { transport } = createTransport()
    const { internals } = createTauriInternals({ transport, windowLabel: 'main' })

    const handler = vi.fn()
    const id = internals.transformCallback(handler)

    expect(typeof id).toBe('number')
    expect(id).toBeGreaterThan(0)

    internals.runCallback(id, { up: 1, down: 2 })
    expect(handler).toHaveBeenCalledWith({ up: 1, down: 2 })
  })

  it('once 回调只触发一次', () => {
    const { transport } = createTransport()
    const { internals } = createTauriInternals({ transport, windowLabel: 'main' })

    const handler = vi.fn()
    const id = internals.transformCallback(handler, true)

    internals.runCallback(id, 'first')
    internals.runCallback(id, 'second')

    expect(handler).toHaveBeenCalledTimes(1)
    expect(handler).toHaveBeenCalledWith('first')
  })

  it('注销后不再触发回调', () => {
    const { transport } = createTransport()
    const { internals } = createTauriInternals({ transport, windowLabel: 'main' })

    const handler = vi.fn()
    const id = internals.transformCallback(handler)

    internals.unregisterCallback(id)
    internals.runCallback(id, 'ignored')

    expect(handler).not.toHaveBeenCalled()
  })

  it('把事件分发给已注册的回调，并带上 eventId', async () => {
    const { transport } = createTransport()
    const { internals, dispatchEvent } = createTauriInternals({ transport, windowLabel: 'main' })

    const handler = vi.fn()
    const handlerId = internals.transformCallback(handler)

    const eventId = await internals.invoke('plugin:event|listen', {
      event: 'traffic-data',
      handler: handlerId,
    })
    expect(eventId).toBe(42)

    dispatchEvent({ event: 'traffic-data', payload: { up: 10 } })

    expect(handler).toHaveBeenCalledWith({
      event: 'traffic-data',
      id: 42,
      payload: { up: 10 },
    })
  })

  it('退订后不再收到事件', async () => {
    const { transport } = createTransport()
    const { internals, dispatchEvent } = createTauriInternals({ transport, windowLabel: 'main' })

    const handler = vi.fn()
    const handlerId = internals.transformCallback(handler)
    await internals.invoke('plugin:event|listen', { event: 'log-data', handler: handlerId })

    await internals.invoke('plugin:event|unlisten', { event: 'log-data', eventId: 42 })
    dispatchEvent({ event: 'log-data', payload: 'nope' })

    expect(handler).not.toHaveBeenCalled()
  })

  it('未注册的事件不会抛错', () => {
    const { transport } = createTransport()
    const { dispatchEvent } = createTauriInternals({ transport, windowLabel: 'main' })

    expect(() => dispatchEvent({ event: 'nobody-listens', payload: null })).not.toThrow()
  })

  it('普通命令原样转发给传输层', async () => {
    const { transport, invoke } = createTransport({ db_get_app_config: { apiPort: 9090 } })
    const { internals } = createTauriInternals({ transport, windowLabel: 'main' })

    const result = await internals.invoke('db_get_app_config', {})

    expect(result).toEqual({ apiPort: 9090 })
    // 第三个参数是 `InvokeOptions`：没有请求头时为 `undefined`。
    expect(invoke).toHaveBeenCalledWith('db_get_app_config', {}, undefined)
  })

  it('暴露当前窗口标签，供 Window.getCurrent() 使用', () => {
    const { transport } = createTransport()
    const { internals } = createTauriInternals({ transport, windowLabel: 'main' })

    expect(internals.metadata.currentWindow.label).toBe('main')
  })

  it('同一事件的两个监听器都能收到事件', async () => {
    const { transport } = createTransport()
    const { internals, dispatchEvent } = createTauriInternals({ transport, windowLabel: 'main' })

    const first = vi.fn()
    const second = vi.fn()
    const firstId = internals.transformCallback(first)
    const secondId = internals.transformCallback(second)

    const firstEventId = await internals.invoke('plugin:event|listen', {
      event: 'traffic-data',
      handler: firstId,
    })
    const secondEventId = await internals.invoke('plugin:event|listen', {
      event: 'traffic-data',
      handler: secondId,
    })

    expect(firstEventId).toBe(42)
    expect(secondEventId).toBe(43)

    dispatchEvent({ event: 'traffic-data', payload: { up: 10 } })

    expect(first).toHaveBeenCalledWith({
      event: 'traffic-data',
      id: 42,
      payload: { up: 10 },
    })
    expect(second).toHaveBeenCalledWith({
      event: 'traffic-data',
      id: 43,
      payload: { up: 10 },
    })
  })

  it('退订其中一个监听器不影响另一个', async () => {
    const { transport } = createTransport()
    const { internals, dispatchEvent } = createTauriInternals({ transport, windowLabel: 'main' })

    const first = vi.fn()
    const second = vi.fn()
    const firstId = internals.transformCallback(first)
    const secondId = internals.transformCallback(second)

    await internals.invoke('plugin:event|listen', { event: 'traffic-data', handler: firstId })
    await internals.invoke('plugin:event|listen', { event: 'traffic-data', handler: secondId })

    await internals.invoke('plugin:event|unlisten', { event: 'traffic-data', eventId: 42 })
    dispatchEvent({ event: 'traffic-data', payload: { up: 10 } })

    expect(first).not.toHaveBeenCalled()
    expect(second).toHaveBeenCalledTimes(1)
  })

  it('unregisterListener 按 eventId 找到并删除对应条目', async () => {
    const { transport } = createTransport()
    const { internals, eventPluginInternals, dispatchEvent } = createTauriInternals({
      transport,
      windowLabel: 'main',
    })

    const handler = vi.fn()
    const handlerId = internals.transformCallback(handler)
    await internals.invoke('plugin:event|listen', { event: 'traffic-data', handler: handlerId })

    eventPluginInternals.unregisterListener('traffic-data', 42)
    dispatchEvent({ event: 'traffic-data', payload: { up: 10 } })

    expect(handler).not.toHaveBeenCalled()
  })

  it('metadata 含 currentWebview.label，internals 含 plugins', () => {
    const { transport } = createTransport()
    const { internals } = createTauriInternals({
      transport,
      windowLabel: 'main',
      webviewLabel: 'main-webview',
    })

    expect(internals.metadata.currentWindow.label).toBe('main')
    expect(internals.metadata.currentWebview.label).toBe('main-webview')
    expect(internals.plugins).toEqual({})
  })

  it('webviewLabel 缺省时与 windowLabel 一致', () => {
    const { transport } = createTransport()
    const { internals } = createTauriInternals({ transport, windowLabel: 'secondary' })

    expect(internals.metadata.currentWebview.label).toBe('secondary')
  })

  it('invoke 把 options.headers 透传给传输层', async () => {
    const { transport, invoke } = createTransport()
    const { internals } = createTauriInternals({ transport, windowLabel: 'main' })

    await internals.invoke('db_get_app_config', {}, { headers: { 'X-Foo': 'bar' } })

    expect(invoke).toHaveBeenCalledWith('db_get_app_config', {}, { headers: { 'X-Foo': 'bar' } })
  })

  it('listen 时把 target 透传给传输层', async () => {
    const { transport, invoke } = createTransport()
    const { internals } = createTauriInternals({ transport, windowLabel: 'main' })

    const handlerId = internals.transformCallback(vi.fn())
    await internals.invoke('plugin:event|listen', {
      event: 'traffic-data',
      target: { kind: 'Window', label: 'main' },
      handler: handlerId,
    })

    expect(invoke).toHaveBeenCalledWith(
      'plugin:event|listen',
      expect.objectContaining({
        event: 'traffic-data',
        target: { kind: 'Window', label: 'main' },
      }),
    )
  })

  it('未指定 target 时默认按 Any 订阅', async () => {
    const { transport, invoke } = createTransport()
    const { internals } = createTauriInternals({ transport, windowLabel: 'main' })

    const handlerId = internals.transformCallback(vi.fn())
    await internals.invoke('plugin:event|listen', { event: 'traffic-data', handler: handlerId })

    expect(invoke).toHaveBeenCalledWith(
      'plugin:event|listen',
      expect.objectContaining({ target: { kind: 'Any' } }),
    )
  })

  it('__tauri_channel__ 事件路由到 runCallback，base64 还原为 ArrayBuffer', () => {
    const { transport } = createTransport()
    const { internals, dispatchEvent } = createTauriInternals({ transport, windowLabel: 'main' })

    const handler = vi.fn()
    const callbackId = internals.transformCallback(handler)

    dispatchEvent({
      event: '__tauri_channel__',
      payload: {
        callbackId,
        data: bytesToBase64(new Uint8Array([1, 2, 3])),
        encoding: 'base64',
      },
    })

    expect(handler).toHaveBeenCalledTimes(1)
    const received = handler.mock.calls[0][0]
    expect(received).toBeInstanceOf(ArrayBuffer)
    expect(Array.from(new Uint8Array(received as ArrayBuffer))).toEqual([1, 2, 3])
  })

  it('__tauri_channel__ 事件在非 base64 时原样投递', () => {
    const { transport } = createTransport()
    const { internals, dispatchEvent } = createTauriInternals({ transport, windowLabel: 'main' })

    const handler = vi.fn()
    const callbackId = internals.transformCallback(handler)

    dispatchEvent({
      event: '__tauri_channel__',
      payload: { callbackId, data: { hello: 'world' } },
    })

    expect(handler).toHaveBeenCalledWith({ hello: 'world' })
  })

  it('target 是字符串时按 AnyLabel 订阅', async () => {
    const { transport, invoke } = createTransport()
    const { internals } = createTauriInternals({ transport, windowLabel: 'main' })

    const handlerId = internals.transformCallback(vi.fn())
    await internals.invoke('plugin:event|listen', {
      event: 'traffic-data',
      target: 'secondary',
      handler: handlerId,
    })

    expect(invoke).toHaveBeenCalledWith(
      'plugin:event|listen',
      expect.objectContaining({ target: { kind: 'AnyLabel', label: 'secondary' } }),
    )
  })

  it('convertFileSrc 原样返回路径', () => {
    const { transport } = createTransport()
    const { internals } = createTauriInternals({ transport, windowLabel: 'main' })

    expect(internals.convertFileSrc('/tmp/logo.png')).toBe('/tmp/logo.png')
  })

  it('首次订阅事件时通知外部（用于懒启动轮询）', async () => {
    const { transport } = createTransport()
    const onEventSubscribed = vi.fn()
    const { internals } = createTauriInternals({
      transport,
      windowLabel: 'main',
      onEventSubscribed,
    })

    expect(onEventSubscribed).not.toHaveBeenCalled()

    const handlerId = internals.transformCallback(vi.fn())
    await internals.invoke('plugin:event|listen', { event: 'traffic-data', handler: handlerId })

    expect(onEventSubscribed).toHaveBeenCalledTimes(1)
  })
})
