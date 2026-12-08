import { describe, expect, it } from 'vitest'
import {
  base64ToArrayBuffer,
  base64ToBytes,
  bytesToBase64,
  serializeInvokeArgs,
  serializeIpcValue,
  utf8Encode,
} from '../serialize'

describe('serializeIpcValue', () => {
  it('把 Map 转成普通对象', () => {
    const value = serializeIpcValue(
      new Map<string, unknown>([
        ['a', 1],
        ['b', 'two'],
      ]),
    )

    expect(value).toEqual({ a: 1, b: 'two' })
  })

  it('把嵌套的 Uint8Array 与 ArrayBuffer 转成数字数组', () => {
    const value = serializeIpcValue({
      bytes: new Uint8Array([1, 2, 3]),
      buffer: new Uint8Array([4, 5]).buffer,
    })

    expect(value).toEqual({ bytes: [1, 2, 3], buffer: [4, 5] })
  })

  it('调用带 __TAURI_TO_IPC_KEY__ 的对象上的方法', () => {
    const value = serializeIpcValue({
      __TAURI_TO_IPC_KEY__: () => ({ replaced: true }),
    })

    expect(value).toEqual({ replaced: true })
  })

  it('保留普通字段并递归处理嵌套结构', () => {
    const value = serializeIpcValue({
      name: 'kernel',
      nested: { list: [new Uint8Array([7])] },
    })

    expect(value).toEqual({ name: 'kernel', nested: { list: [[7]] } })
  })
})

describe('serializeInvokeArgs', () => {
  it('普通对象走 args 字段', () => {
    expect(serializeInvokeArgs({ a: 1 })).toEqual({ args: { a: 1 } })
  })

  it('顶层 Uint8Array 走 argsBase64 字段', () => {
    const bytes = new Uint8Array([1, 2, 3])
    expect(serializeInvokeArgs(bytes)).toEqual({ argsBase64: bytesToBase64(bytes) })
  })

  it('顶层 ArrayBuffer 走 argsBase64 字段', () => {
    const bytes = new Uint8Array([9, 8, 7])
    expect(serializeInvokeArgs(bytes.buffer)).toEqual({ argsBase64: bytesToBase64(bytes) })
  })

  it('顶层 Array 走 argsBase64 字段，且能还原成 JSON 数组', () => {
    const result = serializeInvokeArgs([1, 'two', { three: 3 }])

    expect(result.args).toBeUndefined()
    expect(typeof result.argsBase64).toBe('string')

    const decoded = new TextDecoder().decode(base64ToBytes(result.argsBase64 as string))
    expect(JSON.parse(decoded)).toEqual([1, 'two', { three: 3 }])
  })

  it('顶层 Array 传的是 **JSON 文本**的字节（有意偏离官方的 String(array)）', () => {
    // 官方 IPC 把顶层 `Array` 当成「原始 body」，序列化方式是 `String(array)`
    // → `[1,2,3]` 变成 `'1,2,3'`（**不是**合法的 JSON）。
    // 本插件**有意偏离**：统一走 JSON 文本，Rust 侧还原后仍能拿到 JSON 数组。
    // 偏离的原因与影响见 docs/protocol.md §5。
    // 需要**真实二进制**参数时请传 `Uint8Array` / `ArrayBuffer`（那两条是真实字节）。
    const result = serializeInvokeArgs([1, 2, 3])
    const decoded = new TextDecoder().decode(base64ToBytes(result.argsBase64 as string))

    expect(decoded).toBe('[1,2,3]')
    expect(decoded).not.toBe(String([1, 2, 3]))
  })
})

describe('base64 编解码', () => {
  it('往返一致（含空数组与长度非 3 倍数）', () => {
    const cases = [
      new Uint8Array(),
      new Uint8Array([1]),
      new Uint8Array([1, 2]),
      new Uint8Array([1, 2, 3]),
      new Uint8Array([1, 2, 3, 4, 5]),
      new Uint8Array(256).map((_, index) => index % 256),
    ]

    for (const bytes of cases) {
      expect(base64ToBytes(bytesToBase64(bytes))).toEqual(bytes)
    }
  })

  it('base64ToArrayBuffer 返回 ArrayBuffer', () => {
    const buffer = base64ToArrayBuffer(bytesToBase64(new Uint8Array([1, 2, 3])))

    expect(buffer).toBeInstanceOf(ArrayBuffer)
    expect(Array.from(new Uint8Array(buffer))).toEqual([1, 2, 3])
  })

  it('没有 btoa / atob 时退回纯 JS 实现', () => {
    const bytes = new Uint8Array([0, 1, 2, 250, 251, 252, 253, 254, 255])
    // 先用 btoa 算出基准值。
    const expected = bytesToBase64(bytes)

    const originalBtoa = globalThis.btoa
    const originalAtob = globalThis.atob
    Object.defineProperty(globalThis, 'btoa', { value: undefined, configurable: true })
    Object.defineProperty(globalThis, 'atob', { value: undefined, configurable: true })
    try {
      expect(bytesToBase64(bytes)).toBe(expected)
      expect(base64ToBytes(expected)).toEqual(bytes)
    } finally {
      Object.defineProperty(globalThis, 'btoa', { value: originalBtoa, configurable: true })
      Object.defineProperty(globalThis, 'atob', { value: originalAtob, configurable: true })
    }
  })

  it('没有 TextEncoder 时退回纯 JS 的 UTF-8 编码', () => {
    const original = globalThis.TextEncoder
    Object.defineProperty(globalThis, 'TextEncoder', { value: undefined, configurable: true })
    try {
      const encoded = utf8Encode('中文 abc')
      const decoder = new TextDecoder()
      expect(decoder.decode(encoded)).toBe('中文 abc')
    } finally {
      Object.defineProperty(globalThis, 'TextEncoder', { value: original, configurable: true })
    }
  })
})
