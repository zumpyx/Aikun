// 渠道详情弹窗的布局(所有类型共用):标题下一条运行状态带(状态 / 用量 / 错误率 /
// 调度),中间是各类型自己的账号区和模型区(由 ChannelDetailDialog 传进来),最后是
// 折叠起来的渠道配置。原先整段的「条目信息」键值不再平铺——日常要看的进状态带,
// 只有改配置时才用的字段收进底部,类型和端点放在标题下。
import { Fragment, useEffect, useRef, type ReactNode } from 'react'
import { Button } from '@/components/ui/button'
import { DialogContent } from '@/components/ui/dialog'
import { cn } from '@/lib/utils'
import { typeLabel } from './registry'
import { Tag } from './AccountPanelShared'
import {
  cooldownLabel, cooldownLeftSecs, coolingDown, fmtAmount, fmtClock, fmtDuration,
  type ChannelCapacity, type ProviderDetail,
} from './types'

type Tone = 'ok' | 'warn' | 'bad' | 'muted'

const DOT: Record<Tone, string> = {
  ok: 'bg-emerald-600',
  warn: 'bg-amber-500',
  bad: 'bg-red-600',
  muted: 'bg-gray-400',
}

/** 状态格里的文字 + 圆点(颜色之外文字也说明状态)。 */
function StatusValue({ tone, children }: { tone: Tone; children: ReactNode }) {
  return (
    <span className="inline-flex items-center gap-1.5">
      <span className={cn('size-2 shrink-0 rounded-full', DOT[tone])} aria-hidden="true" />
      {children}
    </span>
  )
}

function Stat({ label, value, note, className }: { label: string; value: ReactNode; note?: ReactNode; className?: string }) {
  return (
    <div className={cn('min-w-0 bg-card px-4 py-3', className)}>
      <div className="truncate text-xs text-muted-foreground">{label}</div>
      <div className="mt-1.5 truncate text-xl font-semibold leading-none tabular-nums">{value}</div>
      <div className="mt-2 h-4 truncate text-xs text-muted-foreground">{note}</div>
    </div>
  )
}

/** 冷却时长覆盖:0 = 跟随全局默认。 */
const cooldownSecs = (v?: number) => (v ? `${v} 秒` : '默认')
const budget = (v?: number) => (v ? fmtAmount(v) : '不限')

/** 健康状态 → 语气色与中文;没探测过按「未测」。 */
function healthTone(status?: string | null): { tone: Tone; label: string } {
  switch ((status ?? '').toLowerCase()) {
    case 'healthy': return { tone: 'ok', label: '正常' }
    case 'degraded': return { tone: 'warn', label: '降级' }
    case 'down':
    case 'unhealthy': return { tone: 'bad', label: '故障' }
    default: return { tone: 'muted', label: '未测' }
  }
}

/** 运行状态带:五个格子 + 下面一行说明(异常优先,否则是最后检查时间)和少量操作。 */

/** 容量余量迷你趋势：最近若干次采样的 remaining_ratio。 */
function CapacitySpark({ points }: { points: number[] }) {
  if (points.length < 2) return null
  const W = 120, H = 28
  const min = Math.min(...points), max = Math.max(...points)
  const span = max - min || 1
  const d = points.map((v, i) => {
    const x = (i / (points.length - 1)) * W
    const y = H - ((v - min) / span) * (H - 4) - 2
    return `${i === 0 ? 'M' : 'L'}${x.toFixed(1)},${y.toFixed(1)}`
  }).join(' ')
  return (
    <svg width={W} height={H} className="text-amber-600" aria-label="余量趋势">
      <path d={d} fill="none" stroke="currentColor" strokeWidth="1.5" />
    </svg>
  )
}

function RuntimeBand({ target, now, cap, capLoading, capBusy, resetting, clearingCooldown, onResetState, onRefreshCapacity, onClearCooldown }: {
  target: ProviderDetail
  now: number
  cap?: ChannelCapacity
  capLoading: boolean
  capBusy: boolean
  resetting: boolean
  clearingCooldown: boolean
  onResetState: () => void
  onRefreshCapacity: () => void
  onClearCooldown: () => void
}) {
  const history = useRef<number[]>([])
  useEffect(() => {
    if (cap?.remaining_ratio != null) {
      history.current = [...history.current.slice(-23), cap.remaining_ratio]
    }
  }, [cap?.remaining_ratio])
  const cooling = coolingDown(target)
  const cooldownLeft = cooldownLeftSecs(target, now)
  const health = healthTone(target.health_status)
  const status = !target.is_active
    ? { tone: 'bad' as const, label: '已禁用' }
    : cooling
      ? { tone: 'warn' as const, label: '冷却中' }
      : health
  const latency = target.latency_ms > 0 ? `延迟 ${Math.round(target.latency_ms)}ms` : ''
  const statusNote = cooling
    ? `${cooldownLabel(target.cooldown_kind)} · 剩余 ${fmtDuration(cooldownLeft)}`
    : latency || '—'

  // 异常与需要知道的事:禁用原因 / 冷却原因 / 耗尽 / 调度降权 / 限流余量 / 消耗速率
  const alerts: Array<{ text: string; tone: Tone }> = []
  if (!target.is_active && target.disabled_reason) alerts.push({ text: `已禁用:${target.disabled_reason}`, tone: 'bad' })
  if (cooling && target.cooldown_reason) alerts.push({ text: target.cooldown_reason, tone: 'warn' })
  if (cap?.exhausted_until) {
    alerts.push({
      text: `额度已耗尽 · 预计 ${fmtClock(cap.exhausted_until)} 恢复${cap.exhausted_reason ? `(${cap.exhausted_reason})` : ''}`,
      tone: 'warn',
    })
  }
  if (cap && cap.factor < 1) alerts.push({ text: `余量偏低,调度权重 ×${cap.factor.toFixed(2)}`, tone: 'warn' })
  if (cap?.eta_secs != null) alerts.push({ text: `按当前用量约 ${fmtDuration(cap.eta_secs)}耗尽`, tone: 'warn' })
  const rl = cap?.rate_limit
  if (rl && (rl.requests.remaining != null || rl.tokens.remaining != null)) {
    const parts = [
      rl.requests.remaining != null
        ? `请求 ${rl.requests.remaining}${rl.requests.limit ? `/${rl.requests.limit}` : ''}`
        : '',
      rl.tokens.remaining != null
        ? `Token ${fmtAmount(rl.tokens.remaining)}${rl.tokens.limit ? `/${fmtAmount(rl.tokens.limit)}` : ''}`
        : '',
    ].filter(Boolean)
    alerts.push({ text: `限流余量 ${parts.join(' · ')}`, tone: 'muted' })
  }
  if (cap && cap.burn_tokens_per_min > 0) alerts.push({ text: `消耗 ${fmtAmount(cap.burn_tokens_per_min)} tokens/分`, tone: 'muted' })
  const lastCheck = target.last_health_check ? `最后检查 ${fmtClock(target.last_health_check)}` : '还没有做过健康检查'

  const alertCls: Record<Tone, string> = {
    ok: 'text-emerald-700', warn: 'text-amber-700', bad: 'text-red-700', muted: 'text-muted-foreground',
  }

  return (
    <div className="space-y-2">
      {/* 格与格之间靠 1px 的底色缝分隔。五格在 660px 以上排成一行;更窄时两列,
          最后一格(优先级 / 权重)独占一行,免得旁边留一块空的底色 */}
      <div className="grid grid-cols-2 gap-px overflow-hidden rounded-lg border border-border bg-border min-[660px]:grid-cols-5">
        <Stat label="状态" value={<StatusValue tone={status.tone}>{status.label}</StatusValue>} note={statusNote} />
        <Stat
          label="今日 tokens"
          value={cap ? fmtAmount(cap.used_today) : capLoading ? '…' : '—'}
          note={cap?.daily_token_budget ? `预算 ${fmtAmount(cap.daily_token_budget)}` : null}
        />
        <Stat
          label="本月 tokens"
          value={cap ? fmtAmount(cap.used_month) : capLoading ? '…' : '—'}
          note={cap?.monthly_token_budget ? `预算 ${fmtAmount(cap.monthly_token_budget)}` : null}
        />
        <Stat
          label="错误率"
          value={typeof target.error_rate === 'number' ? `${(target.error_rate * 100).toFixed(1)}%` : '—'}
          note={`连败 ${target.consecutive_failures ?? 0}`}
        />
        <Stat className="col-span-2 min-[660px]:col-span-1" label="优先级 / 权重" value={`${target.priority} / ${target.weight}`} />
      </div>
      <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-1 text-xs">
        <div className="min-w-0 flex-1 basis-60">
          {alerts.length === 0 ? (
            <span className="text-muted-foreground">{lastCheck}</span>
          ) : (
            <>
              {alerts.map((a, i) => (
                <Fragment key={a.text}>
                  {i > 0 && <span className="text-muted-foreground"> · </span>}
                  <span className={alertCls[a.tone]}>{a.text}</span>
                </Fragment>
              ))}
            </>
          )}
          <CapacitySpark points={history.current} />
        </div>
        <div className="flex items-center gap-1">
          {cooling && (
            <Button size="sm" variant="ghost" disabled={clearingCooldown} onClick={onClearCooldown}>
              {clearingCooldown ? '解除中…' : '解除冷却'}
            </Button>
          )}
          <Button size="sm" variant="ghost" disabled={resetting} onClick={onResetState}>
            {resetting ? '重置中…' : '重置状态'}
          </Button>
          <Button size="sm" variant="ghost" disabled={capBusy} onClick={onRefreshCapacity}>
            {capBusy ? '同步中…' : '刷新容量'}
          </Button>
        </div>
      </div>
    </div>
  )
}

/** 改配置时才看的字段:折叠在最后,改动走列表里的「编辑」。 */
function ConfigDisclosure({ target }: { target: ProviderDetail }) {
  const rows: Array<[string, ReactNode]> = [
    ['类型', typeLabel(target)],
    ['协议', (target.protocols ?? []).join(' / ') || target.default_protocol],
    [
      '冷却时长',
      <span title="0 = 跟随全局默认;上游带了 Retry-After 时以为上游准">
        限流 {cooldownSecs(target.rate_limit_cooldown_secs)} · 额度不足 {cooldownSecs(target.quota_cooldown_secs)}
      </span>,
    ],
    ['预算', `每日 ${budget(target.daily_token_budget)} · 每月 ${budget(target.monthly_token_budget)}`],
    ['超时 / 重试', `${target.timeout_secs} 秒 / ${target.max_retries} 次`],
    ['代理', target.proxy_url || '直连'],
  ]
  if (target.note) rows.push(['备注', <span className="break-all font-mono text-xs">{target.note}</span>])
  return (
    <details className="rounded-lg border border-border px-4 py-3">
      <summary className="cursor-pointer select-none text-sm font-medium">
        渠道配置
        <span className="ml-2 text-xs font-normal text-muted-foreground">在列表的「编辑」里修改</span>
      </summary>
      <dl className="mt-3 grid grid-cols-[5.5rem_1fr] gap-x-3 gap-y-2 text-xs">
        {rows.map(([k, v]) => (
          <Fragment key={k}>
            <dt className="text-muted-foreground">{k}</dt>
            <dd className="min-w-0">{v}</dd>
          </Fragment>
        ))}
      </dl>
    </details>
  )
}

export function DetailLayout({
  target, now, cap, capLoading, capBusy, resetting, clearingCooldown,
  onResetState, onRefreshCapacity, onClearCooldown, children,
}: {
  target: ProviderDetail
  now: number
  cap?: ChannelCapacity
  capLoading: boolean
  capBusy: boolean
  resetting: boolean
  clearingCooldown: boolean
  onResetState: () => void
  onRefreshCapacity: () => void
  onClearCooldown: () => void
  /** 状态带与渠道配置之间的内容:该类型的账号区 + 模型区 */
  children: ReactNode
}) {
  const endpoint = target.default_protocol === 'anthropic'
    ? (target.anthropic_base_url || target.openai_base_url)
    : (target.openai_base_url || target.anthropic_base_url)
  return (
    <DialogContent
      title={
        <span className="flex flex-wrap items-center gap-x-2 gap-y-1">
          {target.name}
          <Tag>{typeLabel(target)}</Tag>
        </span>
      }
      description={endpoint && <span className="break-all font-mono leading-relaxed">{endpoint}</span>}
      className="w-[min(92vw,800px)]"
    >
      <div className="max-h-[75vh] space-y-5 overflow-y-auto pr-1 text-sm">
        <RuntimeBand
          target={target} now={now} cap={cap} capLoading={capLoading} capBusy={capBusy}
          resetting={resetting} clearingCooldown={clearingCooldown}
          onResetState={onResetState} onRefreshCapacity={onRefreshCapacity} onClearCooldown={onClearCooldown}
        />
        {children}
        <ConfigDisclosure target={target} />
      </div>
    </DialogContent>
  )
}
