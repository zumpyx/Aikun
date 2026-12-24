// 登录页(core.js renderLogin 迁移)
import { useState } from 'react'
import { api, errMsg } from '@/lib/api'
import { useAuth } from '@/lib/auth'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Card, CardContent } from '@/components/ui/card'
import { sonnerToast } from '@/lib/toast'

export function LoginForm({ onBack }: { onBack?: () => void }) {
  const { login } = useAuth()
  const [username, setUsername] = useState('')
  const [password, setPassword] = useState('')
  const [busy, setBusy] = useState(false)

  const submit = async () => {
    setBusy(true)
    try {
      const r = await api<{ token?: string }>('POST', '/api/auth/login', { username, password })
      if (r.ok && r.data.token) {
        await login(r.data.token)
        sonnerToast.success('登录成功')
      } else {
        sonnerToast.error(errMsg(r) || '登录失败')
      }
    } catch {
      // login() 只在读账号信息被拒(401)时抛:token 已清掉,留在登录表单
      sonnerToast.error('登录态没能建立,请重试')
    } finally {
      setBusy(false)
    }
  }

  return (
    <div className="w-full max-w-sm">
      {onBack && (
        <button type="button" onClick={onBack} className="mb-4 text-sm text-cobalt hover:underline">
          返回主页
        </button>
      )}
      <Card>
        <CardContent className="p-8">
          <div className="mb-6 flex flex-col items-center gap-2 text-center">
            <svg width="28" height="28" viewBox="0 0 22 22" fill="none" aria-hidden className="text-foreground">
              <rect x="1" y="1" width="20" height="20" rx="5" stroke="currentColor" strokeWidth="1.75" />
              <path d="M6 11h10M11 6v10" stroke="currentColor" strokeWidth="1.75" />
            </svg>
            <h1 className="text-xl font-bold tracking-tight">Aikun</h1>
            <p className="text-sm text-muted-foreground">登录管理端</p>
          </div>
          <form
            className="space-y-4"
            onSubmit={(e) => {
              e.preventDefault()
              void submit()
            }}
          >
            <div className="space-y-1.5">
              <Label htmlFor="login-user">用户名</Label>
              <Input id="login-user" value={username} onChange={(e) => setUsername(e.target.value)} placeholder="用户名" autoFocus />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="login-pass">密码</Label>
              <Input id="login-pass" type="password" value={password} onChange={(e) => setPassword(e.target.value)} placeholder="密码" />
            </div>
            <Button type="submit" className="w-full" disabled={busy}>
              {busy ? '登录中…' : '登录'}
            </Button>
          </form>
          <p className="mt-4 text-center text-xs text-muted-foreground">账号由管理员创建</p>
        </CardContent>
      </Card>
    </div>
  )
}
