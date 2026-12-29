// API 客户端:与管理面 problem+json 错误约定对齐(core.js 迁移)

export interface ApiResult<T = Record<string, unknown>> {
  ok: boolean
  status: number
  data: T & { error?: string; message?: string; code?: string; detail?: string }
}

export const TOKEN_KEY = 'token'
export const getToken = () => localStorage.getItem(TOKEN_KEY)
export const clearToken = () => localStorage.removeItem(TOKEN_KEY)

export class UnauthorizedError extends Error {}

/** 默认请求超时。后端可能长时间处理的接口单独传更长的(如模型测试)。 */
export const API_TIMEOUT_MS = 30000

export async function api<T = Record<string, unknown>>(
  method: string,
  path: string,
  body?: unknown,
  timeoutMs = API_TIMEOUT_MS,
): Promise<ApiResult<T>> {
  const h: Record<string, string> = { 'Content-Type': 'application/json' }
  const token = getToken()
  if (token) h['Authorization'] = `Bearer ${token}`
  try {
    const res = await fetch(path, {
      method,
      headers: h,
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: AbortSignal.timeout(timeoutMs),
    })
    let data: Record<string, unknown>
    try {
      data = (await res.json()) as Record<string, unknown>
    } catch {
      data = {}
    }
    if (data === null || typeof data !== 'object') data = {}
    if (!res.ok && !data.error && !data.message && !data.code && !data.detail)
      data = { error: 'unknown_error', code: 'unknown_error' }
    if (res.status === 401 && path !== '/api/auth/login') {
      clearToken()
      throw new UnauthorizedError('session expired')
    }
    return { ok: res.ok, status: res.status, data: data as ApiResult<T>['data'] }
  } catch (e) {
    if (e instanceof UnauthorizedError) throw e
    // 超时与连不上分开说:超时的时候服务端往往还在处理(例如排队中的模型
    // 测试),和"服务没起来"不是一回事。
    const timedOut = (e as { name?: string } | null)?.name === 'TimeoutError'
    return {
      ok: false,
      status: 0,
      data: {
        error: 'network_error',
        message: timedOut ? '请求超时,服务端可能仍在处理' : '无法连接服务',
      } as ApiResult<T>['data'],
    }
  }
}

// 错误消息提取(problem+json 的 detail 优先)
export function errMsg(r: { data: { message?: string; detail?: string; error?: string; code?: string } }) {
  return r.data.detail || r.data.message || r.data.error || r.data.code || '操作失败'
}

// 查询列表信封
export interface Page<T> { items: T[]; total: number }

/** React Query 必须收到 rejected promise，刷新出错时才能保留上一次成功结果。 */
export async function readData<T>(path: string): Promise<T> {
  const result = await api<T>('GET', path)
  if (!result.ok) throw new Error(errMsg(result))
  return result.data
}

export async function readPage<T>(path: string, offset: number, limit = 200) {
  const url = new URL(path, location.origin)
  url.searchParams.set('offset', String(offset))
  url.searchParams.set('limit', String(limit))
  const page = await readData<Page<T>>(url.pathname + url.search)
  if (!Array.isArray(page.items) || !Number.isSafeInteger(page.total) || page.total < 0)
    throw new Error('列表响应格式异常')
  return page
}

// 用于跨页汇总、筛选器和批量操作。以首屏总数为界，避免持续写入时无限追页。
export async function readAll<T>(path: string): Promise<T[]> {
  const { items, total } = await readPage<T>(path, 0)
  while (items.length < total) {
    const next = await readPage<T>(path, items.length)
    if (next.total !== total || !next.items.length) throw new Error('列表已变化，请刷新重试')
    items.push(...next.items)
  }
  return items
}
