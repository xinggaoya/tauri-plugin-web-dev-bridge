/**
 * 对齐官方 Tauri IPC 的序列化规则。
 *
 * 官方实现在 `tauri/scripts/process-ipc-message-fn.js` 里，规则是：
 * - 顶层 `ArrayBuffer` / TypedArray / `Array` → raw body；
 * - `Map` → 普通对象；
 * - 嵌套的 `Uint8Array` / `ArrayBuffer` → 数字数组；
 * - 带 `__TAURI_TO_IPC_KEY__` 的对象 → 调用该方法。
 *
 * 桥的 `/invoke` 端点用 `args` / `argsBase64` 两个字段表达同一件事：
 * 前者是 JSON 负载，后者是 base64 编码的原始字节（Rust 侧还原为 `InvokeBody::Raw`）。
 */

/** 官方用于自定义序列化的方法名。 */
export const SERIALIZE_TO_IPC_FN = '__TAURI_TO_IPC_KEY__'

/** `/invoke` 请求体里 `args` / `argsBase64` 的序列化结果。 */
export interface SerializedInvokeArgs {
  /** JSON 负载。与 `argsBase64` 互斥。 */
  args?: unknown
  /** base64 编码的原始字节。与 `args` 互斥。 */
  argsBase64?: string
}

const BASE64_ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/'

/** 纯 JS 的 base64 编码（`btoa` 不可用时的兜底）。 */
function encodeBase64Pure(binary: string): string {
  let output = ''
  let index = 0

  for (; index + 2 < binary.length; index += 3) {
    const chunk =
      (binary.charCodeAt(index) << 16) |
      (binary.charCodeAt(index + 1) << 8) |
      binary.charCodeAt(index + 2)
    output +=
      BASE64_ALPHABET[(chunk >> 18) & 63] +
      BASE64_ALPHABET[(chunk >> 12) & 63] +
      BASE64_ALPHABET[(chunk >> 6) & 63] +
      BASE64_ALPHABET[chunk & 63]
  }

  const remaining = binary.length - index
  if (remaining === 1) {
    const chunk = binary.charCodeAt(index) << 16
    output += BASE64_ALPHABET[(chunk >> 18) & 63] + BASE64_ALPHABET[(chunk >> 12) & 63] + '=='
  } else if (remaining === 2) {
    const chunk = (binary.charCodeAt(index) << 16) | (binary.charCodeAt(index + 1) << 8)
    output +=
      BASE64_ALPHABET[(chunk >> 18) & 63] +
      BASE64_ALPHABET[(chunk >> 12) & 63] +
      BASE64_ALPHABET[(chunk >> 6) & 63] +
      '='
  }

  return output
}

/** 纯 JS 的 base64 解码（`atob` 不可用时的兜底）。 */
function decodeBase64Pure(base64: string): string {
  const cleaned = base64.replace(/[\s\r\n]/g, '').replace(/=+$/, '')
  let output = ''
  let buffer = 0
  let bits = 0

  for (let index = 0; index < cleaned.length; index++) {
    const value = BASE64_ALPHABET.indexOf(cleaned.charAt(index))
    if (value < 0) continue
    buffer = (buffer << 6) | value
    bits += 6
    if (bits >= 8) {
      bits -= 8
      output += String.fromCharCode((buffer >> bits) & 0xff)
    }
  }

  return output
}

/** 兜底的 UTF-8 编码（`TextEncoder` 不可用时）。 */
function encodeUtf8Pure(text: string): Uint8Array {
  const bytes: number[] = []

  for (let index = 0; index < text.length; index++) {
    let code = text.charCodeAt(index)

    // 代理对 → 码点
    if (code >= 0xd800 && code <= 0xdbff && index + 1 < text.length) {
      const low = text.charCodeAt(index + 1)
      if (low >= 0xdc00 && low <= 0xdfff) {
        code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00)
        index++
      }
    }

    if (code < 0x80) {
      bytes.push(code)
    } else if (code < 0x800) {
      bytes.push(0xc0 | (code >> 6), 0x80 | (code & 0x3f))
    } else if (code < 0x10000) {
      bytes.push(0xe0 | (code >> 12), 0x80 | ((code >> 6) & 0x3f), 0x80 | (code & 0x3f))
    } else {
      bytes.push(
        0xf0 | (code >> 18),
        0x80 | ((code >> 12) & 0x3f),
        0x80 | ((code >> 6) & 0x3f),
        0x80 | (code & 0x3f),
      )
    }
  }

  return new Uint8Array(bytes)
}

/** 把字符串编码成 UTF-8 字节。 */
export function utf8Encode(text: string): Uint8Array {
  const Encoder = (globalThis as { TextEncoder?: new () => { encode(input: string): Uint8Array } })
    .TextEncoder
  if (typeof Encoder === 'function') {
    return new Encoder().encode(text)
  }
  return encodeUtf8Pure(text)
}

/**
 * 把字节序列编码成 base64。
 *
 * 只用 `btoa` / `String.fromCharCode`——**不依赖 Node 的 `Buffer`**，
 * 否则这个模块就没法在浏览器里加载了。
 */
export function bytesToBase64(bytes: Uint8Array): string {
  let binary = ''
  const chunkSize = 0x8000

  for (let index = 0; index < bytes.length; index += chunkSize) {
    const chunk = bytes.subarray(index, index + chunkSize)
    binary += String.fromCharCode.apply(null, Array.from(chunk) as unknown as number[])
  }

  if (typeof btoa === 'function') {
    return btoa(binary)
  }
  return encodeBase64Pure(binary)
}

/** 把 base64 解码回字节序列。 */
export function base64ToBytes(base64: string): Uint8Array {
  let binary: string
  if (typeof atob === 'function') {
    binary = atob(base64)
  } else {
    binary = decodeBase64Pure(base64)
  }

  const bytes = new Uint8Array(binary.length)
  for (let index = 0; index < binary.length; index++) {
    bytes[index] = binary.charCodeAt(index) & 0xff
  }
  return bytes
}

/** 把 base64 解码成 `ArrayBuffer`（Channel 与二进制响应用的形状）。 */
export function base64ToArrayBuffer(base64: string): ArrayBuffer {
  const bytes = base64ToBytes(base64)
  return bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) as ArrayBuffer
}

function serializeValue(value: unknown, allowToJson: boolean): unknown {
  if (value === null || typeof value !== 'object') return value

  // `JSON.stringify` 的语义：`toJSON` 先于自定义序列化方法生效。
  if (allowToJson) {
    const toJson = (value as { toJSON?: unknown }).toJSON
    if (typeof toJson === 'function') {
      return serializeValue((toJson as () => unknown).call(value), false)
    }
  }

  if (value instanceof Map) {
    const result: Record<string, unknown> = {}
    for (const [key, item] of value.entries()) {
      result[String(key)] = serializeValue(item, true)
    }
    return result
  }

  if (value instanceof Uint8Array) return Array.from(value)
  if (value instanceof ArrayBuffer) return Array.from(new Uint8Array(value))
  if (ArrayBuffer.isView(value)) {
    const view = value as ArrayBufferView
    return Array.from(new Uint8Array(view.buffer, view.byteOffset, view.byteLength))
  }

  if (Array.isArray(value)) {
    return value.map((item) => serializeValue(item, true))
  }

  if (SERIALIZE_TO_IPC_FN in value) {
    const custom = (value as Record<string, unknown>)[SERIALIZE_TO_IPC_FN]
    if (typeof custom === 'function') {
      return serializeValue((custom as () => unknown).call(value), false)
    }
  }

  const result: Record<string, unknown> = {}
  for (const [key, item] of Object.entries(value)) {
    result[key] = serializeValue(item, true)
  }
  return result
}

/**
 * 按官方 IPC 规则序列化一个值。
 *
 * - `Map` → 普通对象；
 * - 嵌套的 `Uint8Array` / `ArrayBuffer` → 数字数组；
 * - 带 `__TAURI_TO_IPC_KEY__` 的对象 → 调用该方法。
 */
export function serializeIpcValue(value: unknown): unknown {
  return serializeValue(value, true)
}

/**
 * 把 `invoke` 的参数序列化成 `/invoke` 请求体里的 `args` / `argsBase64`。
 *
 * 顶层是 `Uint8Array` / `ArrayBuffer` / `Array` 时走 `argsBase64`
 * （与官方「顶层 raw body」的语义一致）；其余情况走 `args`。
 */
export function serializeInvokeArgs(args: unknown): SerializedInvokeArgs {
  if (args instanceof Uint8Array) {
    return { argsBase64: bytesToBase64(args) }
  }
  if (args instanceof ArrayBuffer) {
    return { argsBase64: bytesToBase64(new Uint8Array(args)) }
  }
  if (ArrayBuffer.isView(args)) {
    const view = args as ArrayBufferView
    return {
      argsBase64: bytesToBase64(new Uint8Array(view.buffer, view.byteOffset, view.byteLength)),
    }
  }
  if (Array.isArray(args)) {
    const serialized = serializeValue(args, true)
    return { argsBase64: bytesToBase64(utf8Encode(JSON.stringify(serialized))) }
  }
  return { args: serializeValue(args, true) }
}
