import { Fragment, useState, type ReactNode } from 'react'
import { Button } from '@/components/ui/button'
import { DialogContent } from '@/components/ui/dialog'
import { channelIconKind, typeLabel } from './registry'
import { ChannelIcon } from './ChannelIcon'
import { Quota, ScheduleBadge } from './ChannelTable'
import { cooldownLeftSecs, coolingDown, fmtAmount, fmtClock, fmtDuration, type ChannelCapacity, type ProviderDetail } from './types'

const cooldownSecs = (v?: number) => (v ? `${v} 秒` : '默认')
const budget = (v?: number) => (v ? fmtAmount(v) : '不限')

function ConfigDisclosure({ target }: { target: ProviderDetail }) {
  const rows: Array<[string, ReactNode]> = [
    ['类型', typeLabel(target)],
    ['OpenAI', target.openai_base_url || '—'],
    ['Anthropic', target.anthropic_base_url || '—'],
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
      </summary>
      <dl className="mt-3 grid grid-cols-[5.5rem_1fr] gap-x-3 gap-y-2 text-xs">
        {rows.map(([k, v]) => (
          <Fragment key={k}>
            <dt className="text-muted-foreground">{k}</dt>
            <dd className="min-w-0 break-all">{v}</dd>
          </Fragment>
        ))}
      </dl>
    </details>
  )
}

export function DetailLayout({ target: p, now, cap, account, management, resetting, clearingCooldown, onResetState, onClearCooldown, children }: {
  target: ProviderDetail
  now: number
  cap?: ChannelCapacity
  resetting: boolean
  clearingCooldown: boolean
  onResetState: () => void
  onClearCooldown: () => void
  account: ReactNode
  management: ReactNode
  children: ReactNode
}) {
  const [tab, setTab] = useState(account ? '账号与额度' : '模型与映射')
  const rate = cap?.rate_limit
  const stats = [
    ['优先级 / 权重', p.priority + ' / ' + p.weight],
    ['响应延迟', p.latency_ms > 0 ? p.latency_ms + ' ms' : '—'],
    ['错误率', p.error_rate != null ? (p.error_rate * 100).toFixed(1) + '%' : '—'],
    ['连续失败', p.consecutive_failures ?? '—'],
    ['最近探测', fmtClock(p.last_health_check) || '—'],
    ['近一小时 Token', fmtAmount(cap?.tokens_1h)],
    ['消耗速度', fmtAmount(cap?.burn_tokens_per_min) + ' Token/min'],
    ['预计耗尽', cap?.eta_secs != null ? fmtDuration(cap.eta_secs) : '—'],
    ['用量更新', fmtClock(cap?.usage_updated_at) || '—'],
  ]
  for (const [key, label] of [['requests','请求'],['tokens','Token']] as const) {
    const limit = rate?.[key]
    if (limit?.remaining != null) stats.push([label + ' 限流余量', fmtAmount(limit.remaining) + ' / ' + fmtAmount(limit.limit) + ' ' + fmtClock(limit.reset_at)])
  }
  return <DialogContent className="w-[min(94vw,850px)] rounded-2xl sm:p-6" title={
    <span className="flex items-center gap-3"><ChannelIcon kind={channelIconKind(p)}/><span className="break-all">{p.name}<span className="subtle block font-normal">{typeLabel(p)}</span></span></span>
  }>
    <div className="grid grid-cols-2 gap-4 rounded-xl bg-slate-50 p-4 text-sm tabular-nums sm:grid-cols-4">
      <div><div className="subtle mb-1">剩余额度</div><Quota cap={cap}/></div>
      <div><div className="subtle mb-1">调度状态</div><ScheduleBadge p={p} cap={cap}/></div>
      {(['used_today','used_month'] as const).map(k => <div key={k}><div className="subtle mb-1">{k === 'used_today' ? '今日' : '本月'} Token</div>
        <strong className="text-base">{cap?.usage_updated_at ? cap[k].toLocaleString() : '—'}</strong></div>)}
    </div>
    <div className="mb-5 mt-2 flex gap-4 border-b text-[13px] sm:gap-7 sm:text-sm">
      {[...(account ? ['账号与额度'] : []), '模型与映射', '设置与维护'].map(t =>
        <button key={t} aria-pressed={tab === t} className="border-b-2 border-transparent py-3 font-medium text-slate-500 aria-pressed:border-indigo-600 aria-pressed:text-indigo-700" onClick={() => setTab(t)}>{t}</button>)}
    </div>
    <div className="text-sm" hidden={tab !== '账号与额度'}>{account}</div>
    <div className="text-sm" hidden={tab !== '模型与映射'}>{children}</div>
    <div className="space-y-4 text-sm" hidden={tab !== '设置与维护'}>
      {management}
      <ConfigDisclosure target={p}/>
      <dl className="grid grid-cols-2 gap-4 sm:grid-cols-3">{stats.map(([k,v]) => <div key={k}><dt className="subtle">{k}</dt><dd>{v}</dd></div>)}</dl>
      {p.disabled_reason && <p className="break-words text-orange-700">{p.disabled_reason}</p>}
      {coolingDown(p) && <p className="break-words text-sky-700">{p.cooldown_reason} · 剩余 {fmtDuration(cooldownLeftSecs(p, now))}</p>}
      <div className="flex gap-2 border-t pt-4">
        {coolingDown(p) && <Button size="sm" variant="outline" disabled={clearingCooldown} onClick={onClearCooldown}>解除冷却</Button>}
        <Button size="sm" variant="outline" disabled={resetting} onClick={onResetState}>重置运行状态</Button>
      </div>
    </div>
  </DialogContent>
}
