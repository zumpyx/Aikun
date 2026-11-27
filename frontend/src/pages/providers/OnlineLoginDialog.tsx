// 在线登录弹窗:ZCode(国内 BigModel 账号)/ MiniMax Code。init → 开授权窗 →
// 每 3s 轮询,总超时 5 分钟;关闭弹窗即停止轮询。
import { useEffect, useRef, useState } from 'react'
import { api, errMsg } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Dialog, DialogContent } from '@/components/ui/dialog'
import { sonnerToast } from '@/lib/toast'
import type { BuiltinDef } from './registry'

type LoginState = { state: 'idle' | 'waiting' | 'done' | 'error'; authorizeUrl?: string; message?: string }

const POLL_MS = 3000
const TIMEOUT_MS = 5 * 60_000

export function OnlineLoginDialog({ def, onClose, onDone }: {
  def: BuiltinDef
  onClose: () => void
  onDone: () => void
}) {
  const isZcode = def.onlineLogin === 'zcode'
  const [login, setLogin] = useState<LoginState>({ state: 'idle' })
  const timer = useRef(0)
  // 卸载后丢弃在途轮询的结果:只清定时器挡不住"请求返回后又排下一次"
  const alive = useRef(true)
  useEffect(() => {
    alive.current = true
    return () => {
      alive.current = false
      window.clearTimeout(timer.current)
    }
  }, [])

  const start = async () => {
    const account = isZcode ? '智谱 BigModel 账号' : 'MiniMax 账号'
    setLogin({ state: 'waiting', message: '正在发起授权…' })
    const r = isZcode
      ? await api<{ flow_id: string; authorize_url: string; poll_token: string }>('POST', '/api/providers/zcode/login-init', { env: 'cn' })
      : await api<{ flow_id: string; authorize_url: string; user_code: string }>('POST', '/api/providers/minimax/login-init', { env: 'cn' })
    if (!alive.current) return
    if (!r.ok) {
      setLogin({ state: 'error', message: errMsg(r) })
      return
    }
    window.open(r.data.authorize_url, '_blank', 'noopener')
    setLogin({
      state: 'waiting',
      authorizeUrl: r.data.authorize_url,
      message: isZcode
        ? `已打开授权窗口(${account}),完成授权后自动创建渠道并领取免费额度…`
        : `已打开授权窗口,用户码 ${(r.data as { user_code: string }).user_code},完成后自动创建渠道`,
    })
    const started = Date.now()
    const tick = async () => {
      if (!alive.current) return
      if (Date.now() - started > TIMEOUT_MS) {
        setLogin({ state: 'error', message: '授权超时(5 分钟),请重试' })
        return
      }
      const p = isZcode
        ? await api<{ status: string; email?: string }>('POST', '/api/providers/zcode/login-poll', {
          flow_id: r.data.flow_id, poll_token: (r.data as { poll_token: string }).poll_token, env: 'cn',
        })
        : await api<{ status: string; name?: string }>('POST', '/api/providers/minimax/login-poll', { flow_id: r.data.flow_id })
      if (!alive.current) return
      if (!p.ok) {
        setLogin({ state: 'error', message: errMsg(p) })
        return
      }
      if (p.data.status === 'ready') {
        if (isZcode) {
          sonnerToast.success(`授权成功(${(p.data as { email?: string }).email ?? 'zcode'}),渠道已创建并在后台领取免费额度`)
          setLogin({ state: 'done', message: '授权成功,渠道已创建,正在后台领取免费额度。' })
        } else {
          sonnerToast.success(`授权成功，渠道 ${(p.data as { name?: string }).name ?? ''} 已创建`)
          setLogin({ state: 'done', message: '授权成功,渠道已创建。' })
        }
        onDone()
        return
      }
      if (isZcode && (p.data.status === 'expired' || p.data.status === 'failed')) {
        setLogin({ state: 'error', message: p.data.status === 'expired' ? '授权流已过期,请重试' : '授权失败' })
        return
      }
      timer.current = window.setTimeout(() => void tick(), POLL_MS)
    }
    timer.current = window.setTimeout(() => void tick(), POLL_MS)
  }

  return (
    <Dialog open onOpenChange={(v) => { if (!v) onClose() }}>
      <DialogContent title={`${def.label} 在线登录`}>
        <div className="space-y-3 text-sm">
          <p className="text-muted-foreground">
            在打开的官方页面完成登录授权,授权成功后自动创建渠道{isZcode ? '并领取免费额度' : ''}。
            授权窗口被拦截时,从下方链接重新打开。
          </p>
          {login.state !== 'idle' && (
            <div className={`rounded-md border p-3 ${login.state === 'error' ? 'border-destructive/40 text-destructive' : 'text-muted-foreground'}`}>
              {login.message}
              {login.authorizeUrl && login.state === 'waiting' && (
                <> · <a className="text-primary hover:underline" href={login.authorizeUrl} target="_blank" rel="noopener">重开授权窗口</a></>
              )}
            </div>
          )}
          <div className="flex justify-end gap-2">
            <Button variant="outline" onClick={onClose}>关闭</Button>
            <Button onClick={() => void start()} disabled={login.state === 'waiting'}>
              {login.state === 'waiting' ? '授权中…' : login.state === 'done' ? '已完成' : '开始授权'}
            </Button>
          </div>
        </div>
      </DialogContent>
    </Dialog>
  )
}
