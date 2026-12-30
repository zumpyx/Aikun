// 在线登录弹窗:ZCode(国内 BigModel 账号)/ MiniMax Code / Grok Build / Kimi Code /
// WorkBuddy / Qoder(国内)。
// init → 开授权窗 → 轮询直到渠道建好;关闭弹窗即停止轮询。接口前缀按 def.onlineLogin
// 选(zcode / minimax / grok / kimi / workbuddy / qoder)。各家请求体与终态不同,不能只换前缀:
// - zcode:init 带 env,轮询多带 poll_token;过期 / 失败以 200 + status 返回;
//   成功后渠道在后台领取免费额度;
// - minimax:固定 3s 轮询、总超时 5 分钟;
// - grok / kimi:设备码契约——poll 只带 flow_id;轮询间隔取 init 的 interval,并在 pending
//   响应带回更大的 interval(slow_down)时跟着放慢;过期 / 拒绝由后端回 4xx problem,
//   传输故障(网络 / 502)时后端保留登录流,这里下一拍重试;
// - workbuddy / qoder:同属设备码式轮询(没有用户码,打开页面直接授权)。
import { useEffect, useRef, useState } from 'react'
import { api, errMsg, type ApiResult } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Dialog, DialogContent } from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { sonnerToast } from '@/lib/toast'
import type { BuiltinDef } from './registry'

type LoginState = { state: 'idle' | 'waiting' | 'done' | 'error'; authorizeUrl?: string; message?: string }

/** login-init 的返回:设备码流程(grok / kimi)还带 expires_in / interval;zcode 另带 poll_token。 */
interface LoginInit {
  flow_id: string
  authorize_url: string
  user_code?: string
  expires_in?: number
  interval?: number
  poll_token?: string
}

/** login-poll 的返回:未授权 pending(设备码流程在 slow_down 时带回抬高后的 interval);
 * 就绪 ready(zcode 带邮箱,其余带渠道名)。 */
interface LoginPoll {
  status: string
  interval?: number
  email?: string
  name?: string
}

const POLL_MS = 3000
const TIMEOUT_MS = 5 * 60_000
/** grok / kimi:init 与每次 poll 都要打上游 OAuth 端点(grok 还经代理),比默认 30s 多留余量。 */
const OAUTH_API_MS = 60000
/** 设备码流程轮询遇传输故障(网络 / 网关到上游)时后端保留登录流,等下一拍重试;连续这么多次才放弃。 */
const MAX_TRANSIENT_FAILURES = 5

export function OnlineLoginDialog({ def, zcodeTarget, onClose, onDone }: {
  zcodeTarget?: { id: string; name: string; domestic: boolean }
  def: BuiltinDef
  onClose: () => void
  onDone: () => void
}) {
  const flow = def.onlineLogin
  const isZcode = flow === 'zcode'
  const zcodeEnv = zcodeTarget?.domestic === false ? 'intl' : 'cn'
  const zcodeAccount = zcodeEnv === 'cn' ? '智谱 BigModel' : 'Z.ai'
  const isDevice = flow === 'grok' || flow === 'kimi' || flow === 'workbuddy' || flow === 'qoder'
  // Grok Build:登录与建出的渠道走同一个出网代理,初值取内置定义(默认 7897)
  const [proxyUrl, setProxyUrl] = useState(def.defaultProxy ?? '')
  const [login, setLogin] = useState<LoginState>({ state: 'idle' })
  // 授权中 / 已完成:发起按钮与代理输入框都锁住
  const locked = login.state === 'waiting' || login.state === 'done'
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
    setLogin({ state: 'waiting', message: '正在发起授权…' })
    let r: ApiResult<LoginInit>
    switch (flow) {
      case 'zcode':
        r = await api<LoginInit>('POST', '/api/providers/zcode/login-init', { env: zcodeEnv, provider_id: zcodeTarget?.id })
        break
      case 'minimax':
        r = await api<LoginInit>('POST', '/api/providers/minimax/login-init', { env: 'cn' })
        break
      case 'grok':
        // 留空 = 直连;建出的渠道的 proxy_url 取的就是这一次的值
        r = await api<LoginInit>('POST', '/api/providers/grok/login-init', { proxy_url: proxyUrl.trim() }, OAUTH_API_MS)
        break
      case 'kimi':
        // 一律直连,后端忽略任何代理设置;区块只做国内站
        r = await api<LoginInit>('POST', '/api/providers/kimi/login-init', { region: 'cn' }, OAUTH_API_MS)
        break
      case 'workbuddy':
      case 'qoder':
        r = await api<LoginInit>('POST', `/api/providers/${flow}/login-init`, {}, OAUTH_API_MS)
        break
      default:
        setLogin({ state: 'error', message: '该类型不支持在线登录' })
        return
    }
    if (!alive.current) return
    if (!r.ok) {
      setLogin({ state: 'error', message: errMsg(r) })
      return
    }
    const init = r.data
    window.open(init.authorize_url, '_blank', 'noopener')
    setLogin({
      state: 'waiting',
      authorizeUrl: init.authorize_url,
      message: isZcode
        ? `已打开 ${zcodeAccount} 授权窗口。${zcodeTarget ? '请使用原渠道的账号完成授权。' : '完成授权后会自动创建渠道。'}`
        : `已打开授权窗口${init.user_code ? `,用户码 ${init.user_code}` : ''},完成后自动创建渠道`,
    })
    // 轮询间隔与总超时:设备码流程用 init 返回的 interval / expires_in(多给 30s 余量),
    // 其余沿用固定 3s / 5 分钟。pollMs 之后还会随 pending 响应里的 interval 调整。
    let pollMs = isDevice && init.interval && init.interval > 0 ? init.interval * 1000 : POLL_MS
    const budgetMs = isDevice && init.expires_in && init.expires_in > 0 ? (init.expires_in + 30) * 1000 : TIMEOUT_MS
    let transientFailures = 0
    const started = Date.now()
    const tick = async () => {
      if (!alive.current) return
      if (Date.now() - started > budgetMs) {
        setLogin({ state: 'error', message: `授权超时(${Math.round(budgetMs / 60000)} 分钟),请重试` })
        return
      }
      const p = isZcode
        ? await api<LoginPoll>('POST', '/api/providers/zcode/login-poll', {
          flow_id: init.flow_id, poll_token: init.poll_token, env: zcodeEnv,
          provider_id: zcodeTarget?.id,
        }, OAUTH_API_MS)
        : await api<LoginPoll>('POST', `/api/providers/${flow}/login-poll`, { flow_id: init.flow_id }, isDevice ? OAUTH_API_MS : undefined)
      if (!alive.current) return
      if (!p.ok) {
        // 设备码流程的传输故障(status 0 = 连不上网关 / 超时;502 等 = 网关到上游失败):
        // 后端保留登录流,等下一拍再试;连续失败太多次才当终态。
        const transient = p.status === 0 || p.status === 502 || p.status === 503 || p.status === 504
        if (isDevice && transient && ++transientFailures < MAX_TRANSIENT_FAILURES) {
          setLogin((prev) => ({
            ...prev,
            state: 'waiting',
            message: `连接不稳定,正在重试:${errMsg(p)}`,
          }))
          timer.current = window.setTimeout(() => void tick(), pollMs)
          return
        }
        // 设备码流程的「登录流不存在 / 已过期 / 被拒绝」都从这里出来(problem 的 detail)
        setLogin({ state: 'error', message: errMsg(p) })
        return
      }
      transientFailures = 0
      if (p.data.status === 'ready') {
        if (isZcode && zcodeTarget) {
          sonnerToast.success('原渠道的订阅查询凭证已更新')
          setLogin({ state: 'done', message: '授权成功，正在更新订阅与额度。' })
        } else if (isZcode) {
          sonnerToast.success(`授权成功(${p.data.email ?? 'zcode'}),渠道已创建并在后台领取免费额度`)
          setLogin({ state: 'done', message: '授权成功,渠道已创建,正在后台领取免费额度。' })
        } else {
          sonnerToast.success(`授权成功，渠道 ${p.data.name ?? ''} 已创建`)
          setLogin({
            state: 'done',
            message: isDevice
              ? `授权成功,渠道 ${p.data.name ?? ''} 已创建。`
              : '授权成功,渠道已创建。',
          })
        }
        onDone()
        return
      }
      // 设备码流程的 200 只有 pending / ready 两种(过期 / 拒绝走 4xx):出了别的状态名
      // 就不干等到超时,直接停下来
      if (isDevice && p.data.status !== 'pending') {
        setLogin({ state: 'error', message: `授权未完成(${p.data.status}),请重试` })
        return
      }
      if (isZcode && (p.data.status === 'expired' || p.data.status === 'failed')) {
        setLogin({ state: 'error', message: p.data.status === 'expired' ? '授权流已过期,请重试' : '授权失败' })
        return
      }
      // 设备码流程:上游要求放慢(slow_down)时后端在 pending 响应里抬高 interval
      if (isDevice && p.data.interval && p.data.interval > 0) pollMs = p.data.interval * 1000
      timer.current = window.setTimeout(() => void tick(), pollMs)
    }
    timer.current = window.setTimeout(() => void tick(), pollMs)
  }

  return (
    <Dialog open onOpenChange={(v) => { if (!v) onClose() }}>
      <DialogContent title={zcodeTarget ? `重新授权 · ${zcodeTarget.name}` : `${def.label} 在线登录`}>
        <div className="space-y-3 text-sm">
          <p className="leading-relaxed text-muted-foreground">
            {zcodeTarget
              ? `使用此渠道原有的 ${zcodeAccount} 账号授权，以恢复订阅和 5 小时／每周额度查询。`
              : `在打开的官方页面完成授权后，渠道会自动创建${isZcode ? '并领取免费额度' : ''}。`}
          </p>
          {!zcodeTarget && def.loginNote && <p className="text-xs leading-relaxed text-muted-foreground">{def.loginNote}</p>}
          {def.defaultProxy !== undefined && (
            <div className="space-y-1.5">
              <Label htmlFor="login-proxy">出网代理</Label>
              <Input
                id="login-proxy"
                value={proxyUrl}
                onChange={(e) => setProxyUrl(e.target.value)}
                placeholder="http://127.0.0.1:7897,留空则直连"
                disabled={locked}
              />
            </div>
          )}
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
            {/* 授权中不可重复发起;已完成也锁住——再点一次等于重新走一遍登录、再建一条渠道 */}
            <Button onClick={() => void start()} disabled={locked}>
              {login.state === 'waiting' ? '授权中…' : login.state === 'done' ? '已完成' : '开始授权'}
            </Button>
          </div>
        </div>
      </DialogContent>
    </Dialog>
  )
}
