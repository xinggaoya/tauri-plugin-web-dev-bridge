import { readFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { createCallbackIdAllocator, createTauriInternals } from '../internals'
import { bytesToBase64 } from '../serialize'
import type { BridgeTransport } from '../transport'
import type { InvokeOptions } from '../types'

/**
 * 真实 webview 的 Channel init script。
 *
 * Rust 侧用 `include_str!` 嵌入的是**同一份文件**（`src-tauri/src/channel_init.js`），
 * 因此这里求值的就是生产环境真正注入 webview 的那段脚本。
 */
const INIT_SCRIPT = readFileSync(
  resolve(dirname(fileURLToPath(import.meta.url)), '../../src-tauri/src/channel_init.js'),
  'utf8',
)

/** 核心事件插件的 emit 命令（与 Rust 侧 `EVENT_EMIT_COMMAND` 一致）。 */
const EVENT_EMIT_COMMAND = 'plugin:event|emit'

/** 真实 webview → Rust 的转发事件名（与 Rust 侧 `CHANNEL_BRIDGE_EVENT_NAME` 一致）。 */
const CHANNEL_BRIDGE_EVENT_NAME = 'tauri-web-dev-bridge:channel-data'

/** 假 `window` 的形状。 */
interface FakeWindow {
  __TAURI_INTERNALS__: {
    callbacks: Map<number, unknown>
    invoke: (cmd: string, args?: Record<string, unknown>) => Promise<unknown>
  }
  __TAURI_DEV_BRIDGE_CLAIM__?: (id: number, clientId: string) => boolean
}

/**
 * 用假 `window` 求值 init script。
 *
 * 回调表里预置了一个**未认领**的 id（42），用来验证官方回调不受影响。
 */
function evaluateInitScript(): FakeWindow {
  const callbacks = new Map<number, unknown>([[42, '官方回调']])
  const invoke = vi.fn(
    async (_cmd: string, _args?: Record<string, unknown>): Promise<unknown> => null,
  )
  const fakeWindow: FakeWindow = {
    __TAURI_INTERNALS__: { callbacks, invoke },
  }

  const factory = new Function('window', INIT_SCRIPT) as (win: unknown) => void
  factory(fakeWindow)
  return fakeWindow
}

/** 认领一个 callback id，并返回它的转发回调。 */
function claimChannel(
  fakeWindow: FakeWindow,
  id: number,
  clientId: string,
): (data: unknown) => void {
  fakeWindow.__TAURI_DEV_BRIDGE_CLAIM__?.(id, clientId)
  return fakeWindow.__TAURI_INTERNALS__.callbacks.get(id) as (data: unknown) => void
}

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

  it('__tauri_channel__ 事件带 raw 时把 base64 还原成 ArrayBuffer', () => {
    const { transport } = createTransport()
    const { internals, dispatchEvent } = createTauriInternals({ transport, windowLabel: 'main' })

    const handler = vi.fn()
    const callbackId = internals.transformCallback(handler)

    // 真实 webview 的小二进制路径：`{ message: ArrayBuffer, index }`。
    // init script 在投递前把 `message` 转成 base64 放进 `raw`。
    dispatchEvent({
      event: '__tauri_channel__',
      payload: {
        callbackId,
        data: { index: 0 },
        raw: { message: bytesToBase64(new Uint8Array([1, 2, 3])) },
      },
    })

    expect(handler).toHaveBeenCalledTimes(1)
    const received = handler.mock.calls[0][0] as { message: ArrayBuffer; index: number }
    expect(received.index).toBe(0)
    expect(received.message).toBeInstanceOf(ArrayBuffer)
    expect(Array.from(new Uint8Array(received.message))).toEqual([1, 2, 3])
  })

  it('__tauri_channel__ 事件的 raw 不影响 data 的其余字段', () => {
    const { transport } = createTransport()
    const { internals, dispatchEvent } = createTauriInternals({ transport, windowLabel: 'main' })

    const handler = vi.fn()
    const callbackId = internals.transformCallback(handler)

    dispatchEvent({
      event: '__tauri_channel__',
      payload: {
        callbackId,
        data: { index: 7, label: 'chunk' },
        raw: { message: bytesToBase64(new Uint8Array([9])) },
      },
    })

    const received = handler.mock.calls[0][0] as Record<string, unknown>
    expect(received.label).toBe('chunk')
    expect(received.index).toBe(7)
    expect(received.message).toBeInstanceOf(ArrayBuffer)
  })

  it('__tauri_channel__ 事件只投给对应的 callback id', () => {
    const { transport } = createTransport()
    const { internals, dispatchEvent } = createTauriInternals({ transport, windowLabel: 'main' })

    const first = vi.fn()
    const second = vi.fn()
    internals.transformCallback(first)
    const secondId = internals.transformCallback(second)

    dispatchEvent({
      event: '__tauri_channel__',
      payload: { callbackId: secondId, data: { n: 2 } },
    })

    expect(second).toHaveBeenCalledWith({ n: 2 })
    expect(first).not.toHaveBeenCalled()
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

describe('callback id 分配', () => {
  afterEach(() => {
    // `vi.stubGlobal` 不会随 `restoreMocks` 自动回滚，必须显式清掉。
    vi.unstubAllGlobals()
  })

  it('同一页面内的 callback id 互不相同，且都是 u32', () => {
    const { transport } = createTransport()
    const { internals } = createTauriInternals({ transport, windowLabel: 'main' })

    const ids = new Set<number>()
    for (let index = 0; index < 200; index += 1) {
      const id = internals.transformCallback(vi.fn())
      expect(Number.isInteger(id)).toBe(true)
      expect(id).toBeGreaterThan(0)
      expect(id).toBeLessThanOrEqual(0xffffffff)
      ids.add(id)
    }
    expect(ids.size).toBe(200)
  })

  it('优先使用 crypto.getRandomValues 给出的随机 u32', () => {
    const getRandomValues = vi.fn((array: Uint32Array) => {
      array[0] = 0xdeadbeef
      return array
    })
    vi.stubGlobal('crypto', { getRandomValues })

    const { transport } = createTransport()
    const { internals } = createTauriInternals({ transport, windowLabel: 'main' })

    expect(internals.transformCallback(vi.fn())).toBe(0xdeadbeef)
    expect(getRandomValues).toHaveBeenCalled()
  })

  it('随机到 0 时重取', () => {
    const values = [0, 0, 42]
    let index = 0
    const getRandomValues = vi.fn((array: Uint32Array) => {
      array[0] = values[index] ?? 42
      index += 1
      return array
    })
    vi.stubGlobal('crypto', { getRandomValues })

    const { transport } = createTransport()
    const { internals } = createTauriInternals({ transport, windowLabel: 'main' })

    expect(internals.transformCallback(vi.fn())).toBe(42)
    expect(getRandomValues).toHaveBeenCalledTimes(3)
  })

  it('crypto.getRandomValues 不可用时退回 per-page 种子 + 计数器', () => {
    vi.stubGlobal('crypto', undefined)

    const { transport } = createTransport()
    const { internals } = createTauriInternals({ transport, windowLabel: 'main' })

    const ids = new Set<number>()
    for (let index = 0; index < 50; index += 1) {
      const id = internals.transformCallback(vi.fn())
      expect(id).toBeGreaterThan(0)
      expect(id).toBeLessThanOrEqual(0xffffffff)
      ids.add(id)
    }
    expect(ids.size).toBe(50)
  })

  it('兜底路径按 (seed ^ (++counter)) >>> 0 生成 id', () => {
    const allocator = createCallbackIdAllocator({ random: () => null, seed: 0x1234 })
    expect(allocator.next()).toBe((0x1234 ^ 1) >>> 0)
    expect(allocator.next()).toBe((0x1234 ^ 2) >>> 0)
    expect(allocator.next()).toBe((0x1234 ^ 3) >>> 0)
  })

  it('兜底路径不会给出 0', () => {
    // seed = 1 时第一次 xor 出 0：必须继续加计数器，而不是把 0 发出去。
    const allocator = createCallbackIdAllocator({ random: () => null, seed: 1 })
    expect(allocator.next()).toBeGreaterThan(0)
  })

  it('兜底路径下不同种子的两个分配器给出不同序列', () => {
    const pageA = createCallbackIdAllocator({ random: () => null, seed: 0x11111111 })
    const pageB = createCallbackIdAllocator({ random: () => null, seed: 0x22222222 })

    expect(pageA.next()).not.toBe(pageB.next())
    expect([pageA.next(), pageA.next()]).not.toEqual([pageB.next(), pageB.next()])
  })

  it('兜底路径下不同页面的 id 序列不相同，且模块级种子恒 > 0', async () => {
    // 每个「页面」一份模块实例，模块初始化时各自生成随机种子。
    const random = vi.spyOn(Math, 'random').mockReturnValueOnce(0.1).mockReturnValueOnce(0.9)

    vi.resetModules()
    const pageA = await import('../internals')
    vi.resetModules()
    const pageB = await import('../internals')

    const allocatorA = pageA.createCallbackIdAllocator({ random: () => null })
    const allocatorB = pageB.createCallbackIdAllocator({ random: () => null })

    const idsA = [allocatorA.next(), allocatorA.next(), allocatorA.next()]
    const idsB = [allocatorB.next(), allocatorB.next(), allocatorB.next()]

    expect(idsA).not.toEqual(idsB)
    expect(idsA[0]).not.toBe(idsB[0])

    // 模块级种子必须恒 > 0：种子为 0 时兜底序列会退化成 1,2,3……
    // （等于回到「每个页面从 1 开始递增」的老行为，多标签页会撞号）。
    // 这里把 Math.random() 固定为 0，强制走种子最坏情况。
    random.mockReturnValue(0)
    vi.resetModules()
    const pageC = await import('../internals')
    random.mockRestore()

    const allocatorC = pageC.createCallbackIdAllocator({ random: () => null })
    const idsC = [allocatorC.next(), allocatorC.next(), allocatorC.next()]

    idsC.forEach((id) => {
      expect(id).toBeGreaterThan(0)
      expect(id).toBeLessThanOrEqual(0xffffffff)
    })
    expect(idsC).not.toEqual([1, 2, 3])
  })

  it('callback id 可以放进 __CHANNEL__:<id> 形式的字符串里', () => {
    const { transport } = createTransport()
    const { internals } = createTauriInternals({ transport, windowLabel: 'main' })

    const id = internals.transformCallback(vi.fn())
    expect(`__CHANNEL__:${id}`).toMatch(/^__CHANNEL__:\d+$/)
  })
})

describe('真实 webview 的 Channel init script', () => {
  it('未认领的 callback id 走官方实现', () => {
    const fakeWindow = evaluateInitScript()

    // 42 没有被认领：必须原样返回官方回调表里的东西。
    expect(fakeWindow.__TAURI_INTERNALS__.callbacks.get(42)).toBe('官方回调')
  })

  it('已认领的 callback id 改投 plugin:event|emit', () => {
    const fakeWindow = evaluateInitScript()
    const deliver = claimChannel(fakeWindow, 7, 'client-a')

    deliver({ progress: 42 })

    expect(fakeWindow.__TAURI_INTERNALS__.invoke).toHaveBeenCalledWith(EVENT_EMIT_COMMAND, {
      event: CHANNEL_BRIDGE_EVENT_NAME,
      payload: { clientId: 'client-a', callbackId: 7, data: { progress: 42 } },
    })
  })

  it('顶层 ArrayBuffer 走 encoding: base64', () => {
    const fakeWindow = evaluateInitScript()
    const deliver = claimChannel(fakeWindow, 7, 'client-a')

    deliver(new Uint8Array([1, 2, 3]).buffer)

    expect(fakeWindow.__TAURI_INTERNALS__.invoke).toHaveBeenCalledWith(EVENT_EMIT_COMMAND, {
      event: CHANNEL_BRIDGE_EVENT_NAME,
      payload: { clientId: 'client-a', callbackId: 7, data: 'AQID', encoding: 'base64' },
    })
  })

  it('对象里的 ArrayBuffer 走 raw', () => {
    const fakeWindow = evaluateInitScript()
    const deliver = claimChannel(fakeWindow, 7, 'client-a')

    // 官方 Channel 的小二进制路径：`{ message: ArrayBuffer, index }`。
    deliver({ message: new Uint8Array([1, 2, 3]).buffer, index: 0 })

    expect(fakeWindow.__TAURI_INTERNALS__.invoke).toHaveBeenCalledWith(EVENT_EMIT_COMMAND, {
      event: CHANNEL_BRIDGE_EVENT_NAME,
      payload: {
        clientId: 'client-a',
        callbackId: 7,
        data: { index: 0 },
        raw: { message: 'AQID' },
      },
    })
  })

  it('认领之前不会转发（官方回调不受影响）', () => {
    const fakeWindow = evaluateInitScript()

    // 没认领就没有转发函数：拿到的还是官方回调表里的东西。
    expect(fakeWindow.__TAURI_INTERNALS__.callbacks.get(7)).toBeUndefined()
    expect(fakeWindow.__TAURI_INTERNALS__.invoke).not.toHaveBeenCalled()
  })
})
