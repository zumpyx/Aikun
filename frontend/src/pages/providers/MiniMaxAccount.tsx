// MiniMax Code 账号面板:额度(5 小时窗 / 本周)+ 每日签到(7 格通栏),账号身份放在分区标题旁。
// 字段口径对照官方客户端 MiniMax-AI/minimax-code 的
// account/matrix-account-client.ts(额度)与 shared/daily-signin.ts(签到)。
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { cn } from '@/lib/utils'
import {
  ErrorCallout, PanelCard, PanelEmpty, PanelSkeleton, SectionHeader, str,
} from './AccountPanelShared'
import { fmtClock } from './types'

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

/** 签到格的状态文字与颜色(格宽只有四十来像素,文字都很短)。 */
const DAY_STATUS: Record<number, { label: string; cls: string }> = {
  1: { label: '未开始', cls: 'text-muted-foreground' },
  2: { label: '可领', cls: 'text-primary' },
  3: { label: '已领', cls: 'text-emerald-700' },
  4: { label: '不可用', cls: 'text-red-700' },
}

const ERROR_LABELS = {
  identity_error: '账号身份',
  signin_error: '签到状态',
  quota_error: '额度',
  models_error: '模型目录',
}

/// 剩余量进度条:条子画的是剩余比例,越少越红;不限量只给徽章。
function RemainingBar({ label, window: w }: { label: string; window: QuotaWindow }) {
  const pct = w.remainingPercent
  if (w.unlimited) {
    return (
      <div className="flex items-baseline justify-between gap-2 text-xs">
        <span>{label}</span>
        <Badge tone="success">不限量</Badge>
      </div>
    )
  }
  return (
    <div>
      <div className="flex items-baseline justify-between gap-2 text-xs">
        <span>{label}</span>
        <span className="font-mono text-muted-foreground">
          {w.text ?? (pct != null ? `剩余 ${Math.round(pct)}%` : '未知')}
        </span>
      </div>
      <div className="mt-1.5 h-1.5 overflow-hidden rounded-full bg-muted">
        <div
          className={`h-full rounded-full ${pct == null ? 'bg-muted' : pct <= 5 ? 'bg-destructive' : pct <= 20 ? 'bg-amber-500' : 'bg-emerald-500'}`}
          style={{ width: `${Math.min(100, Math.max(0, pct ?? 0))}%` }}
        />
      </div>
      {w.resetAt != null && (
        <div className="mt-1 text-xs text-muted-foreground">{fmtTime(w.resetAt)} 重置</div>
      )}
    </div>
  )
}

export function MiniMaxAccountPanel({ info, loading, busy, onCheckin, onRefresh }: {
  info: Record<string, unknown> | null
  /** 第一次读取还没回来 */
  loading: boolean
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
  const hasAny = buckets.length > 0 || days.length > 0 || !!identity
  const errorLines = (Object.keys(ERROR_LABELS) as (keyof typeof ERROR_LABELS)[])
    .filter((k) => str(info?.[k]) !== '')
    .map((k) => `${ERROR_LABELS[k]}没取到:${str(info?.[k])}`)
  const name = identity?.name || identity?.email || ''

  const quotaCard = buckets.length > 0 && (
    <PanelCard title="模型额度">
      <div className={cn('mt-3', buckets.length > 1 && 'grid gap-x-8 gap-y-4 sm:grid-cols-2')}>
        {buckets.map((b) => (
          <div key={b.name} className="space-y-2.5">
            {buckets.length > 1 && <div className="text-xs font-medium">{b.name}</div>}
            <RemainingBar label="5 小时窗口" window={b.fiveHour} />
            <RemainingBar label="本周" window={b.weekly} />
          </div>
        ))}
      </div>
    </PanelCard>
  )
  // 七格排成通栏一条。手机宽度下一格只有三十几像素,放不下「未开始」三个字,所以
  // 430px 以下折成两行(4 + 3);格内文字居中、左右不留内边距。
  const signinCard = days.length > 0 && (
    <PanelCard
      title="每日签到"
      extra={
        <span className="text-xs text-muted-foreground" title="每天 400 积分,连续第 4、7 天 1000">
          {streak > 0 ? `已连续 ${streak} 天` : '每天 400,连续第 4、7 天 1000'}
        </span>
      }
    >
      <div className="mt-3 grid grid-cols-4 gap-1 min-[430px]:grid-cols-7">
        {days.map((d) => {
          const st = DAY_STATUS[d.status] ?? { label: '未知', cls: 'text-muted-foreground' }
          const todayClaim = d.is_today && d.status === 2
          return (
            <div
              key={d.day_no}
              className={`min-w-0 rounded-md border px-0 py-2 text-center ${d.is_today ? 'border-primary ring-1 ring-primary' : 'border-border'}`}
              title={d.is_today ? '今天' : undefined}
            >
              <div className="truncate text-xs leading-4 text-muted-foreground">第{d.day_no}天</div>
              <div className="font-mono text-sm tabular-nums">{d.points}</div>
              <div className={cn('truncate text-xs leading-4', todayClaim ? 'font-medium text-amber-700' : st.cls)}>
                {todayClaim ? '可领' : st.label}
              </div>
            </div>
          )
        })}
      </div>
    </PanelCard>
  )

  return (
    <section className="space-y-3">
      <SectionHeader
        title="账号与额度"
        meta={info && (
          <span title={[identity?.email, '后台自动刷新'].filter(Boolean).join(' · ')}>
            {name ? `${name} · ` : ''}更新于 {fmtClock(str(info.fetched_at)) || '—'}
          </span>
        )}
        actions={info && (
          <>
            <Button size="sm" variant="outline" disabled={busy || (days.length > 0 && !claimable)} onClick={onCheckin}>
              {busy ? '处理中…' : claimable ? `签到领 ${claimable.points} 积分` : claimed ? '今日已签到' : '每日签到'}
            </Button>
            <Button size="sm" variant="outline" disabled={busy} onClick={onRefresh}>
              {busy ? '获取中…' : '刷新'}
            </Button>
          </>
        )}
      />

      {loading ? (
        <PanelSkeleton blocks="cards" />
      ) : !info ? (
        <PanelEmpty
          title="还没有账号信息"
          text="后台会自动拉取,也可以现在拉取。"
          action={<Button size="sm" disabled={busy} onClick={onRefresh}>{busy ? '获取中…' : '获取账号信息'}</Button>}
        />
      ) : (
        <div className="space-y-3">
          <ErrorCallout lines={errorLines} />
          {!hasAny && errorLines.length === 0 && (
            <p className="rounded-lg border border-dashed p-4 text-xs leading-relaxed text-muted-foreground">账号信息里没有可展示的内容。</p>
          )}
          {quotaCard}
          {signinCard}
        </div>
      )}
    </section>
  )
}
