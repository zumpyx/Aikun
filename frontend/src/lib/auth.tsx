// 登录态:token + 当前用户 + 版本号(core.js state 迁移)
import { createContext, useCallback, useContext, useEffect, useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { api, clearToken, getToken } from './api'

export interface CurrentUser {
  id: string
  username: string
  display_name?: string
  role: string
  balance?: number
}

interface AuthCtx {
  user: CurrentUser | null
  version: string | null
  ready: boolean
  isAdmin: boolean
  login: (token: string) => Promise<void>
  logout: () => void
}

const Ctx = createContext<AuthCtx | null>(null)

export function AuthProvider({ children }: { children: React.ReactNode }) {
  const client = useQueryClient()
  const [user, setUser] = useState<CurrentUser | null>(null)
  const [version, setVersion] = useState<string | null>(null)
  const [ready, setReady] = useState(false)

  /** 拉当前用户与版本号;返回登录态是否有效(401 时 api() 直接抛 UnauthorizedError)。 */
  const load = useCallback(async () => {
    const r = await api('GET', '/api/users/me')
    if (!r.ok) return false
    setUser(r.data as unknown as CurrentUser)
    const v = await api<{ version?: string }>('GET', '/api/system/version')
    if (v.ok && v.data.version) setVersion(v.data.version)
    return true
  }, [])

  useEffect(() => {
    if (!getToken()) {
      setReady(true)
      return
    }
    // 存着的 token 已失效时 api() 抛 UnauthorizedError(它会顺手清掉 token):这里同样要走到
    // 就绪、落回登录表单——此前异常把 setReady(true) 跳过了,页面停在加载动画,刷新一次才好。
    ;(async () => {
      try {
        if (!(await load())) clearToken()
      } catch {
        clearToken()
      }
      setReady(true)
    })()
  }, [load])

  const login = useCallback(
    async (token: string) => {
      localStorage.setItem('token', token)
      try {
        await load()
      } catch (e) {
        // 刚登录就被拒:别把用不了的 token 留在浏览器里
        clearToken()
        throw e
      }
    },
    [load],
  )

  const logout = useCallback(() => {
    clearToken()
    client.clear()
    setUser(null)
  }, [client])

  return (
    <Ctx.Provider value={{ user, version, ready, isAdmin: user?.role === 'admin', login, logout }}>
      {children}
    </Ctx.Provider>
  )
}

export function useAuth() {
  const ctx = useContext(Ctx)
  if (!ctx) throw new Error('useAuth outside AuthProvider')
  return ctx
}
