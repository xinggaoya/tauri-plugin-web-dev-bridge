import { readFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { BRIDGE_DESCRIPTOR_FILE, DESCRIPTOR_PATH_ENV, DISCOVERY_ROUTE } from './constants.ts'
import type { BridgeDescriptor } from './types.ts'

/** 最小化的 vite dev server 形态（避免把 vite 变成硬依赖）。 */
export interface ViteDevServerLike {
  middlewares: {
    use(
      route: string,
      handler: (req: unknown, res: ViteResponseLike, next: (error?: unknown) => void) => void,
    ): void
  }
}

/** 最小化的 vite 响应对象形态。 */
export interface ViteResponseLike {
  setHeader(name: string, value: string): void
  statusCode?: number
  end(chunk?: string): void
}

/** 最小化的 vite 插件形态。 */
export interface VitePluginLike {
  name: string
  apply?: 'serve' | 'build'
  configureServer(server: ViteDevServerLike): void
}

/** 插件参数。 */
export interface WebDevBridgeVitePluginOptions {
  /** 描述文件路径，默认 `<系统临时目录>/tauri-web-dev-bridge.json`。 */
  descriptorPath?: string
  /** 发现路由，默认 `/__tauri_dev_bridge__/info`。 */
  route?: string
}

/**
 * 解析描述文件路径。
 *
 * `WEB_DEV_BRIDGE_DESCRIPTOR` 环境变量**优先**——与 Rust 侧保持一致，
 * 否则前端与后端会读到两份不同的描述文件。
 */
function resolveDescriptorPath(explicitPath?: string): string {
  const fromEnv = process.env[DESCRIPTOR_PATH_ENV]
  if (fromEnv && fromEnv.trim() !== '') return fromEnv
  if (explicitPath) return explicitPath
  return join(tmpdir(), BRIDGE_DESCRIPTOR_FILE)
}

/**
 * 进程是否还活着。
 *
 * `process.kill(pid, 0)` 不会真的发信号，只是做存在性检查；
 * `EPERM` 表示进程存在但当前用户无权发信号——那也算活着。
 */
function isProcessAlive(pid: number): boolean {
  if (!Number.isInteger(pid) || pid <= 0) return false
  try {
    process.kill(pid, 0)
    return true
  } catch (error) {
    const code = (error as NodeJS.ErrnoException | undefined)?.code
    return code === 'EPERM'
  }
}

function isDescriptor(value: unknown): value is BridgeDescriptor {
  if (typeof value !== 'object' || value === null) return false
  const descriptor = value as BridgeDescriptor
  return (
    typeof descriptor.port === 'number' &&
    Number.isFinite(descriptor.port) &&
    descriptor.port > 0 &&
    typeof descriptor.pid === 'number' &&
    Number.isInteger(descriptor.pid)
  )
}

/**
 * 读取 Rust 侧写下的描述文件。
 *
 * 描述文件在应用启动时写入，包含实际监听端口（可能是系统随机分配的）、
 * 鉴权令牌与应用标识。应用已经退出时（进程不在了）返回 `null`，
 * 避免把上一次运行留下的陈旧数据发给浏览器。
 */
export function readBridgeDescriptor(descriptorPath?: string): BridgeDescriptor | null {
  const path = resolveDescriptorPath(descriptorPath)

  let parsed: unknown
  try {
    parsed = JSON.parse(readFileSync(path, 'utf8'))
  } catch {
    // 应用还没启动，或描述文件不可读。
    return null
  }

  if (!isDescriptor(parsed)) return null
  if (!isProcessAlive(parsed.pid)) return null

  return parsed
}

/**
 * vite 插件：把桥的发现信息挂到 dev server 上。
 *
 * Rust 侧在**随机端口**上监听时，前端无法靠约定端口找到它；
 * 这个中间件读 Rust 写的描述文件并以同源 JSON 暴露出去，
 * 前端因此可以零配置发现桥——既不用约定端口，也没有跨域问题。
 *
 * ```ts
 * import { webDevBridgeVitePlugin } from 'tauri-plugin-web-dev-bridge/vite'
 *
 * export default defineConfig({
 *   plugins: [vue(), webDevBridgeVitePlugin()],
 * })
 * ```
 */
export function webDevBridgeVitePlugin(
  options: WebDevBridgeVitePluginOptions = {},
): VitePluginLike {
  const route = options.route ?? DISCOVERY_ROUTE
  const descriptorPath = options.descriptorPath

  return {
    name: 'tauri-plugin-web-dev-bridge:discovery',
    apply: 'serve',
    configureServer(server: ViteDevServerLike) {
      server.middlewares.use(route, (_req, res) => {
        const descriptor = readBridgeDescriptor(descriptorPath)
        res.setHeader('Content-Type', 'application/json; charset=utf-8')
        res.setHeader('Cache-Control', 'no-store')

        if (!descriptor) {
          // 桌面应用尚未启动：返回 `null` 负载，并附带一句提示（放在响应头里，
          // 保持响应体是合法的 JSON 值）。
          res.setHeader(
            'X-Tauri-Dev-Bridge-Hint',
            '桌面应用尚未启动：请运行 `pnpm tauri dev` 后刷新页面。',
          )
          res.end('null')
          return
        }

        res.end(JSON.stringify(descriptor))
      })
    },
  }
}
