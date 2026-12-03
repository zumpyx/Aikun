// MiniMax Code 账号面板:身份 + 额度(5 小时窗 / 本周)+ 每日签到(7 天)。
// 字段口径对照官方客户端 MiniMax-AI/minimax-code 的
// account/matrix-account-client.ts(额度)与 shared/daily-signin.ts(签到)。
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'

type Remains = Record<string, unknown>

/** 一个额度窗口:status 3 = 不限量;否则按剩余百分比。 */
interface QuotaWindow {
  unlimited: boolean
  /** 0..100;算不出来为空 */
  remainingPercent?: number
  /** 毫秒 */
  resetAt?: number
  /** 右侧文案;留空按剩余百分比显示 */
  text?: string
}

interface QuotaBucket {
  name: string
  fiveHour: QuotaWindow
  weekly: QuotaWindow
}

interface SigninDay {
  day_no: number
  points: number
  /** 1 未开始 / 2 可领取 / 3 已领取 / 4 不可用 */
  status: number
  is_today: boolean
}

const num = (o: Remains | null | undefined, k: string): number | undefined => {
  const v = o?.[k]
  return typeof v === 'number' && Number.isFinite(v) ? v : undefined
}

/// 毫秒时间戳 → 本地短时间;无效为空。
function fmtTime(ms?: number): string {
  if (!ms || ms <= 0) return ''
  return new Date(ms).toLocaleString('zh-CN', { hour12: false, month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit' })
}

/// 官方 readQuotaWindow 同口径:优先 remaining_percent;旧响应没有时按
/// usage_count / total_count 折算。
function readWindow(item: Remains, kind: 'interval' | 'weekly'): QuotaWindow {
  const prefix = kind === 'interval' ? 'current_interval' : 'current_weekly'
  const status = num(item, `${prefix}_status`)
  const total = num(item, `${prefix}_total_count`)
  const usage = num(item, `${prefix}_usage_count`)
  const remaining = num(item, `${prefix}_remaining_percent`)
  const calculated =
    remaining ?? (total && total > 0 && usage != null ? (usage / total) * 100 : undefined)
  const resetAt = num(item, kind === 'interval' ? 'end_time' : 'weekly_end_time')
  return {
    unlimited: status === 3,
    remainingPercent:
      status === 3 || calculated == null
        ? undefined
        : Math.round(Math.min(100, Math.max(0, calculated))),
    resetAt: resetAt && resetAt > 0 ? resetAt : undefined,
  }
}

/// 官方口径:第一项是主额度(通用模型);视频额度只在 total_count > 0 时才展示,
/// 且按次数计(字段名叫 usage_count,实际是剩余次数)。
export function quotaBuckets(quota: unknown): QuotaBucket[] {
  const list = Array.isArray((quota as Remains | null)?.model_remains)
    ? ((quota as Remains).model_remains as Remains[])
    : []
  const primary = list[0]
  if (!primary) return []
  const out: QuotaBucket[] = [
    { name: '通用模型', fiveHour: readWindow(primary, 'interval'), weekly: readWindow(primary, 'weekly') },
  ]
  const video = list.find(
    (it) => /video/i.test(String(it.model_name ?? '')) && (num(it, 'current_interval_total_count') ?? 0) > 0,
  )
  if (video) {
    const total = num(video, 'current_interval_total_count') ?? 0
    const remaining = Math.max(0, num(video, 'current_interval_usage_count') ?? 0)
    const status = num(video, 'current_interval_status')
    const resetAt = num(video, 'end_time')
    out.push({
      name: '视频模型',
      fiveHour: {
        unlimited: status === 3,
        remainingPercent: status === 3 ? undefined : total > 0 ? (remaining / total) * 100 : undefined,
        resetAt: resetAt && resetAt > 0 ? resetAt : undefined,
        text: status === 3 ? undefined : `剩余 ${remaining} / ${total} 次`,
      },
      weekly: readWindow(video, 'weekly'),
    })
  }
  return out
}

/// 官方 getCurrentSigninStreak 同口径:今天已领算上今天,今天可领则从昨天往前数。
export function signinStreak(days: SigninDay[]): number {
  const sorted = [...days].sort((a, b) => a.day_no - b.day_no)
  const today = sorted.findIndex((d) => d.is_today)
  if (today < 0) return 0
  const status = sorted[today]?.status
  let i = status === 3 ? today : status === 2 ? today - 1 : -1
  let streak = 0
  for (; i >= 0; i--) {
    if (sorted[i]?.status !== 3) break
    streak += 1
  }
  return streak
}

const DAY_STATUS: Record<number, { label: string; tone: 'muted' | 'default' | 'success' | 'destructive' }> = {
  1: { label: '未开始', tone: 'muted' },
  2: { label: '可领取', tone: 'default' },
  3: { label: '已领取', tone: 'success' },
  4: { label: '不可用', tone: 'destructive' },
}

/// 剩余量进度条:条子画的是剩余比例,越少越红;不限量只给徽章。
function RemainingBar({ label, window: w }: { label: string; window: QuotaWindow }) {
  const pct = w.remainingPercent
  return (
    <div>
      <div className="flex items-baseline justify-between text-xs">
        <span>{label}</span>
        {w.unlimited ? (
          <Badge tone="success">不限量</Badge>
        ) : (
          <span className="font-mono text-muted-foreground">
            {w.text ?? (pct != null ? `剩余 ${Math.round(pct)}%` : '未知')}
          </span>
        )}
      </div>
      {!w.unlimited && (
        <div className="mt-1 h-1.5 overflow-hidden rounded-full bg-muted">
          <div
            className={`h-full rounded-full ${pct == null ? 'bg-muted' : pct <= 5 ? 'bg-destructive' : pct <= 20 ? 'bg-amber-500' : 'bg-emerald-500'}`}
            style={{ width: `${Math.min(100, Math.max(0, pct ?? 0))}%` }}
          />
        </div>
      )}
      {w.resetAt != null && !w.unlimited && (
        <div className="mt-1 text-[11px] text-muted-foreground">{fmtTime(w.resetAt)} 重置</div>
      )}
    </div>
  )
}

function ErrorLines({ info }: { info: Record<string, unknown> }) {
  const keys = ['identity_error', 'signin_error', 'quota_error', 'models_error'] as const
  const labels: Record<(typeof keys)[number], string> = {
    identity_error: '账号身份',
    signin_error: '签到状态',
    quota_error: '额度',
    models_error: '模型目录',
  }
  const lines = keys.filter((k) => typeof info[k] === 'string' && info[k])
  if (lines.length === 0) return null
  return (
    <div className="space-y-0.5 text-xs text-amber-600">
      {lines.map((k) => (
        <div key={k}>{labels[k]}:{String(info[k])}</div>
      ))}
    </div>
  )
}

export function MiniMaxAccountPanel({ info, busy, onCheckin, onRefresh }: {
  info: Record<string, unknown> | null
  busy: boolean
  onCheckin: () => void
  onRefresh: () => void
}) {
  const identity = (info?.identity ?? null) as { name?: string | null; email?: string | null } | null
  const buckets = quotaBuckets(info?.quota)
  const signin = (info?.signin ?? null) as { days?: SigninDay[] } | null
  const days = Array.isArray(signin?.days) ? signin!.days : []
  const claimable = days.find((d) => d.is_today && d.status === 2)
  const claimed = days.some((d) => d.is_today && d.status === 3)
  const streak = signinStreak(days)
  const modelCount = Array.isArray(info?.models) ? info!.models.length : 0
  const hasAny = !!info && (buckets.length > 0 || days.length > 0 || modelCount > 0 || !!identity)

  return (
    <section className="space-y-2">
      <div className="flex items-center justify-between">
        <h4 className="font-medium">账号 / 额度 / 签到</h4>
        <div className="flex gap-2">
          <Button size="sm" variant="outline" disabled={busy || (days.length > 0 && !claimable)} onClick={onCheckin}>
            {busy ? '处理中…' : claimable ? `签到领 ${claimable.points} 积分` : claimed ? '今日已签到' : '每日签到'}
          </Button>
          <Button size="sm" variant="outline" disabled={busy} onClick={onRefresh}>
            {busy ? '获取中…' : '获取账号信息'}
          </Button>
        </div>
      </div>

      {!info ? (
        <p className="text-xs text-muted-foreground">
          点「获取账号信息」从官方拉取身份、额度与签到状态(模型目录会同步到渠道)。每日签到领积分:每天 400,连续第 4、7 天 1000。
        </p>
      ) : !hasAny ? (
        <pre className="max-h-48 overflow-auto rounded-md border bg-muted/40 p-2 text-[11px]">{JSON.stringify(info, null, 2)}</pre>
      ) : (
        <div className="space-y-2 text-xs">
          <ErrorLines info={info} />

          {(identity?.name || identity?.email) && (
            <div className="text-xs text-muted-foreground">
              账号:<span className="text-foreground">{identity.name || identity.email}</span>
              {identity.name && identity.email ? <span className="ml-1.5">({identity.email})</span> : null}
            </div>
          )}

          {buckets.length > 0 && (
            <div className="space-y-2 rounded-md border p-2">
              {buckets.map((b) => (
                <div key={b.name} className="space-y-1.5">
                  <div className="mb-1 text-muted-foreground">{b.name}额度</div>
                  <RemainingBar label="5 小时窗口" window={b.fiveHour} />
                  <RemainingBar label="本周" window={b.weekly} />
                </div>
              ))}
            </div>
          )}

          {days.length > 0 && (
            <div className="rounded-md border p-2">
              <div className="mb-1.5 flex items-center justify-between">
                <span className="text-muted-foreground">
                  每日签到{streak > 0 ? `(已连续 ${streak} 天)` : ''}
                </span>
                <span className="text-[11px] text-muted-foreground">每天 400,连续第 4、7 天 1000</span>
              </div>
              <div className="grid grid-cols-7 gap-1.5">
                {days.map((d) => {
                  const st = DAY_STATUS[d.status] ?? { label: '未知', tone: 'muted' as const }
                  return (
                    <div
                      key={d.day_no}
                      className={`rounded-md border px-1 py-1.5 text-center ${d.is_today ? 'ring-1 ring-primary' : ''} ${d.status === 3 ? 'bg-primary/5' : ''}`}
                      title={d.is_today ? '今天' : undefined}
                    >
                      <div className="text-[11px] text-muted-foreground">第 {d.day_no} 天</div>
                      <div className="font-mono text-sm">{d.points}</div>
                      <div className="mt-0.5">
                        <Badge tone={st.tone}>{d.is_today && d.status === 2 ? '今日可领' : st.label}</Badge>
                      </div>
                    </div>
                  )
                })}
              </div>
            </div>
          )}

          {modelCount > 0 && (
            <div className="text-[11px] text-muted-foreground">官方模型目录 {modelCount} 个,已同步到渠道的可用模型。</div>
          )}
        </div>
      )}
    </section>
  )
}
