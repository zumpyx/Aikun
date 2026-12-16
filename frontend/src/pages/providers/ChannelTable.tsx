// 渠道区块共用的表格:多选 + 名称 / 类型·地址 / 模型 / 状态 / 延迟 / 优先级 /
// 权重 / 操作。行操作由各区块传入——反代类渠道留「详情、编辑、删除」(启停
// 走多选批量),自定义 / DeepSeek 渠道保留全部逐行操作。
import type { ReactNode } from 'react'
import { Badge } from '@/components/ui/badge'
import { Checkbox } from '@/components/ui/checkbox'
import { Table, TBody, TD, TH, THead, TR } from '@/components/ui/table'
import { healthLabel } from '@/lib/utils'
import { cooldownLabel, coolingDown, type ProviderDetail } from './types'
import { typeLabel } from './registry'

/** 冷却截止的本地时刻(跨天带日期),列表里不做逐秒倒计时。 */
function cooldownEnd(until: string): string {
  const d = new Date(until)
  if (Number.isNaN(d.getTime())) return ''
  const sameDay = d.toDateString() === new Date().toDateString()
  return d.toLocaleString('zh-CN', { hour12: false, ...(sameDay ? {} : { month: 'numeric', day: 'numeric' }), hour: '2-digit', minute: '2-digit' })
}

export function StatusBadge({ p }: { p: ProviderDetail }) {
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

/** 模型单元格:前两个 + 「+N」。 */
export function ModelsCell({ p }: { p: ProviderDetail }) {
  const n = p.models?.length ?? 0
  return (
    <TD className="text-xs">
      {(p.models ?? []).slice(0, 2).join(', ')}
      {n > 2 && <Badge className="ml-1" tone="muted">+{n - 2}</Badge>}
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
  if (rows.length === 0) return <div className="py-8 text-center text-sm text-muted-foreground">{emptyText}</div>
  const allChecked = rows.every((p) => selected.has(p.id))
  return (
    <Table>
      <THead>
        <TR>
          <TH className="w-8"><Checkbox checked={allChecked} onChange={() => onToggleAll(rows)} aria-label="全选" /></TH>
          <TH>名称</TH><TH>{showType ? '类型 / 地址' : '地址'}</TH><TH>模型</TH><TH>状态</TH><TH>延迟</TH><TH>优先级</TH><TH>权重</TH><TH>操作</TH>
        </TR>
      </THead>
      <TBody>
        {rows.map((p) => (
          <TR key={p.id} className={selected.has(p.id) ? 'bg-primary/5' : undefined}>
            <TD><Checkbox checked={selected.has(p.id)} onChange={() => onToggle(p.id)} aria-label={`选择 ${p.name}`} /></TD>
            <TD><strong>{p.name}</strong></TD>
            <TD className="max-w-56">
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
            <TD><StatusBadge p={p} /></TD>
            <TD>{p.latency_ms > 0 ? `${Math.round(p.latency_ms)}ms` : '-'}</TD>
            <TD>{p.priority}</TD>
            <TD>{p.weight}</TD>
            <TD><div className="flex flex-wrap gap-1.5">{actions(p)}</div></TD>
          </TR>
        ))}
      </TBody>
    </Table>
  )
}
