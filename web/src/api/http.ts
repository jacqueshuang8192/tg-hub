/**
 * 统一 HTTP 请求基础设施。
 *
 * - 默认携带 `credentials: 'include'` 以透传 HttpOnly JWT Cookie；
 * - 统一解析后端 JSON 错误载荷并抛出带状态码的 `ApiError`；
 * - 提供全局 `401 Unauthorized` 回调注册（登录会话过期或改密吊销时自动登出并断开 SSE）。
 */

export class ApiError extends Error {
  status: number
  constructor(status: number, message: string) {
    super(message)
    this.status = status
  }
}

let unauthorizedHandler: (() => void) | null = null

/** 注册全局 401 未认证拦截处理器（由全局状态 store 在应用启动时挂载）。 */
export function setUnauthorizedHandler(fn: () => void) {
  unauthorizedHandler = fn
}

/** 触发已注册的 401 处理器，供普通 JSON 请求及二进制导出下载复用。 */
export function notifyUnauthorized() {
  if (unauthorizedHandler) unauthorizedHandler()
}

/** 统一异步请求封装，自动设置 JSON 请求头并处理非 2xx 响应。 */
export async function request<T>(url: string, init?: RequestInit): Promise<T> {
  const headers: Record<string, string> = {}
  if (init?.body && !(init.body instanceof FormData)) {
    headers['Content-Type'] = 'application/json'
  }
  const resp = await fetch(url, {
    credentials: 'include',
    ...init,
    headers: { ...headers, ...(init?.headers as Record<string, string> | undefined) },
  })
  const text = await resp.text()
  let data: any = null
  try {
    data = text ? JSON.parse(text) : null
  } catch {
    data = null
  }
  if (!resp.ok) {
    if (
      resp.status === 401 &&
      !url.startsWith('/api/auth/login') &&
      !url.startsWith('/api/auth/me')
    ) {
      notifyUnauthorized()
    }
    const msg = data?.error || `请求失败 (${resp.status})`
    throw new ApiError(resp.status, msg)
  }
  return data as T
}

export interface DownloadedFileMeta {
  filename: string
  exportedCount: number | null
  totalCount: number | null
  truncated: boolean
}

function sanitizeDownloadFilename(raw: string, fallback: string): string {
  const leaf = raw
    .split(/[/\\]/)
    .pop()
    ?.replace(/[\x00-\x1f\x7f]/g, '')
    .trim()
    .replace(/^\.+|\.+$/g, '')
    .slice(0, 160)
  return leaf || fallback
}

export function parseContentDispositionFilename(headerVal: string | null, fallback: string): string {
  if (!headerVal) return fallback
  const utf8Match = headerVal.match(/filename\*\s*=\s*UTF-8''([^;]+)/i)
  if (utf8Match?.[1]) {
    try {
      const decoded = decodeURIComponent(utf8Match[1].trim().replace(/^"|"$/g, ''))
      if (decoded) return sanitizeDownloadFilename(decoded, fallback)
    } catch {
      // fall through to ASCII filename
    }
  }
  const plainMatch = headerVal.match(/filename\s*=\s*"?([^";]+)"?/i)
  if (plainMatch?.[1]?.trim()) return sanitizeDownloadFilename(plainMatch[1].trim(), fallback)
  return fallback
}

function parseOptionalHeaderInt(val: string | null): number | null {
  if (!val) return null
  const n = Number.parseInt(val.trim(), 10)
  return Number.isFinite(n) ? n : null
}

/**
 * 鉴权文件下载封装：携带 Cookie 请求后端导出接口，统一处理 401 登出、JSON 错误提示
 * 与 `X-Truncated` / `X-Total-Count` / `X-Exported-Count` 截断响应头，避免 `window.open` 弹出原始 JSON 错误页。
 */
export async function downloadAuthenticatedFile(
  url: string,
  fallbackFilename: string,
): Promise<DownloadedFileMeta> {
  const resp = await fetch(url, { credentials: 'include' })
  if (!resp.ok) {
    if (resp.status === 401) notifyUnauthorized()
    const text = await resp.text().catch(() => '')
    let msg = `导出失败 (${resp.status})`
    try {
      const parsed = text ? JSON.parse(text) : null
      if (parsed?.error) msg = parsed.error
    } catch {
      if (text.trim()) msg = text.trim().slice(0, 160)
    }
    throw new ApiError(resp.status, msg)
  }
  const blob = await resp.blob()
  const filename = parseContentDispositionFilename(
    resp.headers.get('content-disposition'),
    fallbackFilename,
  )
  const blobUrl = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = blobUrl
  a.download = filename
  document.body.appendChild(a)
  a.click()
  a.remove()
  setTimeout(() => URL.revokeObjectURL(blobUrl), 1500)
  return {
    filename,
    exportedCount: parseOptionalHeaderInt(resp.headers.get('x-exported-count')),
    totalCount: parseOptionalHeaderInt(resp.headers.get('x-total-count')),
    truncated: (resp.headers.get('x-truncated') || '').toLowerCase() === 'true',
  }
}
