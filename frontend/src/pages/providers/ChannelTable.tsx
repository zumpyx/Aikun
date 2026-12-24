// 渠道区块共用的表格:多选 + 名称 / 类型·地址 / 模型 / 状态 / 延迟 / 优先级 /
// 权重 / 操作。行操作由各区块传入——反代类渠道留「详情、编辑、删除」(启停
// 走多选批量),自定义 / DeepSeek 渠道保留全部逐行操作。
import type { ReactNode } from 'react'
import { useQuery } from '@tanstack/react-query'
import { api } from '@/lib/api'
import { Badge } from '@/components/ui/badge'
import { Checkbox } from '@/components/ui/checkbox'
import { Table, TBody, TD, TH, THead, TR } from '@/components/ui/table'
import { healthLabel } from '@/lib/utils'
import { cooldownLabel, coolingDown, type ChannelCapacity, type ProviderDetail } from './types'
import { typeLabel } from './registry'
import { mappingKind } from './ModelMapping'

/** 冷却截止的本地时刻(跨天带日期),列表里不做逐秒倒计时。 */
function cooldownEnd(until: string): string {
  const d = new Date(until)
  if (Number.isNaN(d.getTime())) return ''
  const sameDay = d.toDateString() === new Date().toDateString()
  return d.toLocaleString('zh-CN', { hour12: false, ...(sameDay ? {} : { month: 'numeric', day: 'numeric' }), hour: '2-digit', minute: '2-digit' })
}

/** 状态徽标只需要这些字段(渠道页与仪表盘共用)。 */
type StatusLike = Pick<
  ProviderDetail,
  | 'is_active'
  | 'health_status'
  | 'disabled_reason'
  | 'cooldown_until'
  | 'cooldown_kind'
  | 'cooldown_reason'
  | 'consecutive_failures'
  | 'last_health_check'
  | 'error_rate'
>

export function StatusBadge({ p }: { p: StatusLike }) {
  if (!p.is_active) return <Badge tone="destructive" title={p.disabled_reason || '已手动禁用'}>已禁用</Badge>
  const tone = p.health_status === 'healthy' ? 'success' : p.health_status === 'degraded' ? 'warn' : p.health_status === 'down' ? 'destructive' : 'muted'
  // 限流/额度不足的临时冷却与禁用是两套状态:渠道仍启用,只是到期前不参与选路
  const cooling = coolingDown(p)
  const failures = p.consecutive_failures ?? 0
  const errRate = typeof p.error_rate === 'number' ? `${(p.error_rate * 100).toFixed(1)}%` : '-'
  const tip = [
    p.disabled_reason || '',
    `连败 ${failures} · 错误率 ${errRate}`,
    p.last_health_check ? `最后检查 ${new Date(p.last_health_check).toLocaleString('zh-CN', { hour12: false })}` : '',
  ].filter(Boolean).join('\n')
  return (
    <span className="inline-flex flex-wrap gap-1" title={tip}>
      <Badge tone={tone}>{healthLabel(p.health_status)}</Badge>
      {cooling && (
        <Badge tone="warn" title={`${p.cooldown_reason ?? ''}${p.cooldown_reason ? '\n' : ''}到期自动恢复`}>
          {cooldownLabel(p.cooldown_kind)}冷却至 {cooldownEnd(p.cooldown_until!)}
        </Badge>
      )}
      {failures > 0 && !cooling && <Badge tone="muted">连败 {failures}</Badge>}
    </span>
  )
}

function fmtCapAmount(v?: number | null): string {
  if (v == null || !Number.isFinite(v)) return '-'
  const abs = Math.abs(v)
  if (abs >= 1_000_000_000) return `${(v / 1_000_000_000).toFixed(2)}B`
  if (abs >= 1_000_000) return `${(v / 1_000_000).toFixed(2)}M`
  if (abs >= 1_000) return `${(v / 1_000).toFixed(1)}K`
  return Number.isInteger(v) ? String(v) : v.toFixed(2)
}

/** 列表里的容量概览:额度/预算、今日用量、低余量或耗尽提示;详情里有完整数据。 */
function CapacityCell({ cap }: { cap?: ChannelCapacity }) {
  if (!cap) return <TD className="text-xs text-muted-foreground">-</TD>
  const q = cap.quota
  const parts: string[] = []
  if (q && q.remaining != null) {
    if (q.unit === '%') parts.push(`额度 ${q.remaining.toFixed(0)}%`)
    else parts.push(`额度 ${fmtCapAmount(q.remaining)}${q.total ? `/${fmtCapAmount(q.total)}` : ''}`)
  }
  if (cap.daily_token_budget > 0) {
    parts.push(`今日 ${fmtCapAmount(cap.used_today)}/${fmtCapAmount(cap.daily_token_budget)}`)
  } else if (cap.used_today > 0) {
    parts.push(`今日 ${fmtCapAmount(cap.used_today)}`)
  }
  if (parts.length === 0) {
    parts.push(cap.used_month > 0 ? `本月 ${fmtCapAmount(cap.used_month)}` : '无额度数据')
  }
  const exhausted = !!cap.exhausted_until
  const low = !exhausted && cap.factor < 1
  const detail = [
    `今日 ${fmtCapAmount(cap.used_today)} tokens / 本月 ${fmtCapAmount(cap.used_month)}`,
    cap.daily_token_budget > 0 ? `每日预算 ${fmtCapAmount(cap.daily_token_budget)}` : '',
    cap.monthly_token_budget > 0 ? `每月预算 ${fmtCapAmount(cap.monthly_token_budget)}` : '',
    q ? `账号额度来源 ${q.source}(${fmtCapAmount(q.remaining)}${q.total ? `/${fmtCapAmount(q.total)}` : ''}${q.unit === '%' ? '%' : ` ${q.unit}`})` : '',
    cap.burn_tokens_per_min > 0 ? `消耗速率 ${fmtCapAmount(cap.burn_tokens_per_min)} tokens/分` : '',
    cap.eta_secs != null ? `预计 ${cap.eta_secs} 秒后耗尽` : '',
    cap.exhausted_reason || '',
    cap.exhausted_until ? `耗尽至 ${new Date(cap.exhausted_until).toLocaleString('zh-CN', { hour12: false })}` : '',
    cap.rate_limit.requests.remaining != null ? `限流余量 请求 ${cap.rate_limit.requests.remaining}/${cap.rate_limit.requests.limit ?? '-'}` : '',
    cap.rate_limit.tokens.remaining != null ? `限流余量 Token ${fmtCapAmount(cap.rate_limit.tokens.remaining)}/${cap.rate_limit.tokens.limit ? fmtCapAmount(cap.rate_limit.tokens.limit) : '-'}` : '',
    cap.factor < 1 ? `调度降权 ×${cap.factor.toFixed(2)}` : '',
  ].filter(Boolean).join('\n')
  return (
    <TD className="text-xs">
      <div className="flex flex-wrap items-center gap-1" title={detail}>
        <span className="whitespace-nowrap">{parts.join(' · ')}</span>
        {exhausted && (
          <Badge tone="warn" title={detail}>
            耗尽至 {new Date(cap.exhausted_until!).toLocaleTimeString('zh-CN', { hour12: false, hour: '2-digit', minute: '2-digit' })}
          </Badge>
        )}
        {low && <Badge tone="warn" title={detail}>低余量 ×{cap.factor.toFixed(2)}</Badge>}
        {cap.factor < 0.35 && (
          <Badge tone="muted" title="容量过低时亲和渠道会自动降级，避免继续打即将耗尽的账号">
            亲和可能跳过
          </Badge>
        )}
      </div>
      {(cap.burn_tokens_per_min > 0 || cap.eta_secs != null) && (
        <div className="mt-0.5 text-xs text-muted-foreground">
          {cap.burn_tokens_per_min > 0 ? `${fmtCapAmount(cap.burn_tokens_per_min)}/分` : ''}
          {cap.burn_tokens_per_min > 0 && cap.eta_secs != null ? ' · ' : ''}
          {cap.eta_secs != null ? `约 ${Math.max(1, Math.round(cap.eta_secs / 60))} 分钟后耗尽` : ''}
        </div>
      )}
    </TD>
  )
}

/** 模型单元格:前两个 + 「+N」;有别名映射时标出别名数。 */
export function ModelsCell({ p }: { p: ProviderDetail }) {
  const models = p.models ?? []
  const n = models.length
  const aliases = Object.keys(p.model_mapping ?? {}).filter((a) => mappingKind(a, models) === 'alias').length
  return (
    <TD className="text-xs">
      {models.slice(0, 2).join(', ')}
      {n > 2 && <Badge className="ml-1" tone="muted">+{n - 2}</Badge>}
      {aliases > 0 && (
        <Badge className="ml-1" tone="muted" title="另有可以通过别名请求的模型,见详情「模型映射」">别名 {aliases}</Badge>
      )}
    </TD>
  )
}

export function ChannelTable({ rows, selected, onToggle, onToggleAll, actions, showType, emptyText }: {
  rows: ProviderDetail[]
  selected: Set<string>
  onToggle: (id: string) => void
  onToggleAll: (rows: ProviderDetail[]) => void
  /** 为 true 时第二列带类型标签(「其他内置」区块里类型不一) */
  showType?: boolean
  actions: (p: ProviderDetail) => ReactNode
  /** 为空时显示;不传则只留一条空行高的占位 */
  emptyText?: ReactNode
}) {
  // 与 /api/channels/capacity 共用查询键:详情弹窗打开时两边数据同步更新。
  const capacity = useQuery({
    queryKey: ['channel-capacity'],
    queryFn: async () => (await api<{ items: ChannelCapacity[] }>('GET', '/api/channels/capacity')).data.items ?? [],
    refetchInterval: 15_000,
    enabled: rows.length > 0,
  })
  const capMap = new Map((capacity.data ?? []).map((c) => [c.provider_id, c]))
  if (rows.length === 0) return <div className="py-8 text-center text-sm text-muted-foreground">{emptyText}</div>
  const allChecked = rows.every((p) => selected.has(p.id))
  return (
    <Table>
      <THead>
        <TR>
          <TH className="w-8"><Checkbox checked={allChecked} onChange={() => onToggleAll(rows)} aria-label="全选" /></TH>
          <TH>名称</TH><TH>{showType ? '类型 / 地址' : '地址'}</TH><TH>模型</TH><TH>用量 / 余量</TH><TH className="whitespace-nowrap">状态</TH><TH className="whitespace-nowrap">延迟</TH><TH className="whitespace-nowrap">优先级</TH><TH className="whitespace-nowrap">权重</TH><TH className="whitespace-nowrap">操作</TH>
        </TR>
      </THead>
      <TBody>
        {rows.map((p) => (
          <TR key={p.id} className={selected.has(p.id) ? 'bg-primary/5' : undefined}>
            <TD><Checkbox checked={selected.has(p.id)} onChange={() => onToggle(p.id)} aria-label={`选择 ${p.name}`} /></TD>
            <TD className="max-w-52"><strong className="block truncate" title={p.name}>{p.name}</strong></TD>
            <TD className="max-w-48">
              <div className="flex items-center gap-1.5">
                {showType && <Badge className="shrink-0">{typeLabel(p)}</Badge>}
                <div className="truncate">
                  {p.website_url
                    ? /^https?:\/\//.test(p.website_url)
                      ? <a href={p.website_url} target="_blank" rel="noopener" className="truncate text-primary hover:underline" title={p.website_url}>{p.website_url}</a>
                      : <span className="truncate" title={p.website_url}>{p.website_url}</span>
                    : '-'}
                </div>
                {p.proxy_url && <Badge className="shrink-0" tone="muted" title={p.proxy_url}>代理</Badge>}
              </div>
            </TD>
            <ModelsCell p={p} />
            <CapacityCell cap={capMap.get(p.id)} />
            <TD><StatusBadge p={p} /></TD>
            <TD>{p.latency_ms > 0 ? `${Math.round(p.latency_ms)}ms` : '-'}</TD>
            <TD>{p.priority}</TD>
            <TD>{p.weight}</TD>
            <TD className="whitespace-nowrap"><div className="flex flex-nowrap gap-1.5">{actions(p)}</div></TD>
          </TR>
        ))}
      </TBody>
    </Table>
  )
}
