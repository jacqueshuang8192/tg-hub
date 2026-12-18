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
