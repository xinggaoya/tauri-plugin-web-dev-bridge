import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterEach, describe, expect, it } from 'vitest'
import {
  readBridgeDescriptor,
  webDevBridgeVitePlugin,
  type ViteDevServerLike,
  type ViteResponseLike,
} from '../vite'

const DESCRIPTOR_ENV = 'WEB_DEV_BRIDGE_DESCRIPTOR'

/** 临时目录登记表，测试结束后清理。 */
const tempDirs: string[] = []

function createDescriptorFile(descriptor: Record<string, unknown>): string {
  const dir = mkdtempSync(join(tmpdir(), 'web-dev-bridge-vite-'))
  tempDirs.push(dir)
  const path = join(dir, 'descriptor.json')
  writeFileSync(path, JSON.stringify(descriptor), 'utf8')
  return path
}

type Middleware = (req: unknown, res: ViteResponseLike, next: () => void) => void

/** 装一个假的 vite server，收集中间件处理器。 */
function captureMiddleware(plugin: {
  configureServer(server: ViteDevServerLike): void
}): Middleware {
  const handlers: Middleware[] = []
  plugin.configureServer({
    middlewares: {
      use: (_route, middleware) => {
        handlers.push(middleware as Middleware)
      },
    },
  })
  return handlers[0] as Middleware
}

/** 调用中间件并收集响应体。 */
function invokeMiddleware(handler: Middleware): { body: string; headers: Record<string, string> } {
  const chunks: string[] = []
  const headers: Record<string, string> = {}
  handler(
    {},
    {
      setHeader: (name, value) => {
        headers[name] = value
      },
      end: (chunk?: string) => {
        chunks.push(chunk ?? '')
      },
    },
    () => undefined,
  )
  return { body: chunks.join(''), headers }
}

afterEach(() => {
  delete process.env[DESCRIPTOR_ENV]
  while (tempDirs.length > 0) {
    const dir = tempDirs.pop()
    if (dir) rmSync(dir, { recursive: true, force: true })
  }
})

describe('readBridgeDescriptor', () => {
  it('原样返回描述文件内容（含 token）', () => {
    const descriptor = {
      port: 6222,
      pid: process.pid,
      url: 'http://127.0.0.1:6222',
      token: 'a'.repeat(64),
      app: 'com.example.app',
      startedAt: 1733700000000,
    }
    const path = createDescriptorFile(descriptor)

    expect(readBridgeDescriptor(path)).toEqual(descriptor)
  })

  it('pid 不存在时返回 null', () => {
    const path = createDescriptorFile({
      port: 6222,
      pid: 2 ** 31 - 1,
      url: 'http://127.0.0.1:6222',
      token: 'a'.repeat(64),
    })

    expect(readBridgeDescriptor(path)).toBeNull()
  })

  it('描述文件不存在时返回 null', () => {
    expect(readBridgeDescriptor(join(tmpdir(), 'definitely-not-here.json'))).toBeNull()
  })

  it('WEB_DEV_BRIDGE_DESCRIPTOR 覆盖生效', () => {
    const path = createDescriptorFile({
      port: 7000,
      pid: process.pid,
      url: 'http://127.0.0.1:7000',
      token: 'b'.repeat(64),
    })
    process.env[DESCRIPTOR_ENV] = path

    expect(readBridgeDescriptor()?.port).toBe(7000)
    expect(readBridgeDescriptor()?.token).toBe('b'.repeat(64))
  })
})

describe('webDevBridgeVitePlugin', () => {
  it('把描述信息原样挂到同源路由上', () => {
    const descriptor = {
      port: 6222,
      pid: process.pid,
      url: 'http://127.0.0.1:6222',
      token: 'c'.repeat(64),
      app: 'com.example.app',
      startedAt: 1733700000000,
    }
    const path = createDescriptorFile(descriptor)

    const plugin = webDevBridgeVitePlugin({ descriptorPath: path })
    const handler = captureMiddleware(plugin)

    const { body, headers } = invokeMiddleware(handler)

    expect(headers['Content-Type']).toContain('application/json')
    expect(JSON.parse(body)).toEqual(descriptor)
  })

  it('桥未运行时返回 null 负载', () => {
    const path = createDescriptorFile({
      port: 6222,
      pid: 2 ** 31 - 1,
      url: 'http://127.0.0.1:6222',
    })

    const plugin = webDevBridgeVitePlugin({ descriptorPath: path })
    const handler = captureMiddleware(plugin)

    const { body } = invokeMiddleware(handler)

    expect(JSON.parse(body)).toBeNull()
  })
})
