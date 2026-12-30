// ZCode 账号区:订阅与套餐、额度重置次数、额度(5 小时 / 每周窗口,外加按模型的用量桶)。
//
// 数据是 GET /api/providers/{id}/zcode/account-info 读到的缓存(后台自动刷新;
// 「重新获取」走 POST 拉新并把上游模型目录同步回渠道)。批量粘贴 JWT 的渠道没有
// 订阅查询凭证(plan_credentials=false):只看得到用量桶,订阅与 5 小时 / 每周额度要
// 重新在线登录一次才有。
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  ErrorCallout, PanelCard, PanelEmpty, PanelSkeleton, SectionHeader, Tag,
} from './AccountPanelShared'
import { fmtClock } from './types'

export type ZcodeAccountInfo = {
  account_id?: string
  display?: string
  plan_name?: string
  name_updated: boolean
  plan_credentials: boolean
  warnings: string[]
  /** 上游 coding-plan 模型目录(后台刷新只更新这里,不改渠道 models) */
  models?: string[]
  balance: {
    balances?: Array<{ show_name?: string; used_units?: number; total_units?: number; remaining_units?: number; expires_at?: number }>
  }
  reset_status?: {
    available_five_hour_resets?: Array<{ expire_at: number }>
    available_week_resets?: Array<{ expire_at: number }>
    latest_five_hour_reset_history?: { used_at: number } | null
    latest_week_reset_history?: { used_at: number } | null
  } | null
  subscription?: unknown
  quota?: { level?: string; limits?: Array<{ type?: string; unit?: number; number?: number; usage?: number; remaining?: number; percentage?: number; nextResetTime?: number }> } | null
}

/// 时间戳(s 或 ms)→ 本地短时间;空值 '-'。
function ts(v?: number | null): string {
  return v && v > 0 ? new Date(v * (v > 1e12 ? 1 : 1000)).toLocaleString('zh-CN', { hour12: false, month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit' }) : '-'
}

/// 千分位紧凑量纲(token 数常为亿级)。
function fmtTokens(v?: number | null): string {
  if (v == null || !Number.isFinite(v)) return '-'
  if (v >= 1e8) return `${(v / 1e8).toFixed(2)} 亿`
  if (v >= 1e4) return `${(v / 1e4).toFixed(1)} 万`
  return v.toLocaleString()
}

/// monitor 额度条标签(客户端 i18n 口径:5 小时提示词池 / 每周配额 / 月度)。
function quotaLabel(l: { type?: string; unit?: number }): string {
  // unit 是窗口类型,不是总量:3 = 5 小时窗,6 = 每周窗(ZCode 口径)
  if (l.unit === 3) return '5 小时额度'
  if (l.unit === 6) return '每周额度'
  const t = (l.type ?? '').toLowerCase()
  if (t.includes('five') || t.includes('5h')) return '5 小时额度'
  if (t.includes('week')) return '每周额度'
  if (t.includes('credit') || t.includes('limit') || t.includes('quota')) return '订阅额度'
  return l.type || '额度'
}

/// 用量桶的名字:泛称(credit / limit / quota)统一叫「订阅额度」,按模型的桶保留模型名。
function bucketLabel(show?: string): string {
  const s = (show ?? '').trim()
  if (!s || /credit|limit|quota/i.test(s)) return '订阅额度'
  return s
}

/** 用量进度条:左边标签,右边「已用 / 总量」或百分比;下面一行备注(剩余、重置、到期)。 */
function UsageBar({ label, used, total, percentage, note }: {
  label: string
  used?: number
  total?: number
  percentage?: number
  note?: string
}) {
  const pct = percentage != null && percentage >= 0 ? percentage
    : total && total > 0 && used != null ? (used / total) * 100 : 0
  const clamped = Math.min(100, Math.max(0, pct))
  return (
    <div>
      <div className="flex items-baseline justify-between gap-2 text-xs">
        <span>{label}</span>
        <span className="font-mono text-muted-foreground">
          {used != null && total ? `${fmtTokens(used)} / ${fmtTokens(total)}` : used != null ? `已用 ${fmtTokens(used)}` : `${Math.round(clamped)}%`}
        </span>
      </div>
      <div className="mt-1.5 h-1.5 overflow-hidden rounded-full bg-muted" aria-hidden="true">
        <div className={`h-full rounded-full ${clamped > 90 ? 'bg-destructive' : clamped > 70 ? 'bg-amber-500' : 'bg-emerald-500'}`} style={{ width: `${clamped}%` }} />
      </div>
      {note && <div className="mt-1 truncate text-xs text-muted-foreground" title={note}>{note}</div>}
    </div>
  )
}

/** 一种额度的重置机会:可用次数、机会的有效期 / 上次使用,以及「使用」按钮。 */
function ResetBlock({ title, count, lastUsed, expires, busy, onUse }: {
  title: string
  count: number
  lastUsed?: number | null
  expires?: number
  busy: boolean
  onUse: () => void
}) {
  const lines = [
    count > 0 && expires ? `机会过期 ${ts(expires)}` : '',
    lastUsed ? `上次使用 ${ts(lastUsed)}` : '',
  ].filter(Boolean)
  return (
    <div className="min-w-0">
      <div className="text-xs text-muted-foreground">{title}</div>
      <div className="mt-1.5 flex items-baseline gap-1.5">
        <span className={`font-mono text-base font-medium tabular-nums ${count > 0 ? '' : 'text-muted-foreground'}`}>{count}</span>
        <span className="text-xs text-muted-foreground">次可用</span>
      </div>
      <div className="mt-1 text-xs text-muted-foreground">
        {lines.length > 0 ? lines.map((l) => <div key={l} className="truncate" title={l}>{l}</div>) : '—'}
      </div>
      <Button size="sm" variant="outline" className="mt-2" disabled={count === 0 || busy} onClick={onUse}>
        {busy ? '重置中…' : '使用'}
      </Button>
    </div>
  )
}

export function ZcodeAccountPanel({ info, loading, fetching, fetchedAt, domestic, claiming, resetBusy, onRefresh, onAuthorize, onClaim, onReset }: {
  info: ZcodeAccountInfo | null | undefined
  /** 第一次读取还没回来 */
  loading: boolean
  fetching: boolean
  fetchedAt?: string | null
  domestic: boolean
  claiming: boolean
  resetBusy: string | null
  onRefresh: () => void
  onAuthorize: () => void
  onClaim: () => void
  onReset: (t: 'FIVE_HOUR' | 'WEEK') => void
}) {
  const d = info
  // 订阅:响应可能是对象(active 项)或数组;取第一个 active
  const subs: Array<Record<string, unknown>> = d && Array.isArray(d.subscription)
    ? d.subscription as Array<Record<string, unknown>>
    : d?.subscription ? [d.subscription as Record<string, unknown>] : []
  const activeSub = subs.find((s) => String(s.status ?? 'active').toLowerCase() === 'active') ?? subs[0]

  const planName = activeSub
    ? String(activeSub.productName ?? activeSub.productId ?? '-')
    : d?.plan_name || (d?.subscription != null ? '无有效订阅记录' : '订阅信息暂不可用')
  const planBadge = !d?.plan_credentials
    ? <Tag>无订阅凭证</Tag>
    : activeSub
      ? <Badge tone="success">生效中</Badge>
      : null
  const buckets = d?.balance?.balances ?? []
  const limits = d?.plan_credentials ? d.quota?.limits ?? [] : []
  const hasUsage = buckets.length > 0 || limits.length > 0
  const reset = d?.reset_status ?? null
  const fiveCount = reset?.available_five_hour_resets?.length ?? 0
  const weekCount = reset?.available_week_resets?.length ?? 0

  return (
    <section className="space-y-3">
      <SectionHeader
        meta={d && <span title="后台自动更新">更新于 {fmtClock(fetchedAt ?? '') || '—'}</span>}
        actions={
          <>
            <Button size="sm" variant="outline" disabled={fetching || claiming || !!resetBusy} onClick={onAuthorize}>
              {d?.plan_credentials ? '重新授权' : '授权订阅查询'}
            </Button>
            {d && domestic && (
              <Button size="sm" variant="outline" disabled={claiming || fetching || !!resetBusy} onClick={onClaim} title="周末窗口（周五 23:00–周一 09:00）GLM-5.4 1 亿 tokens。GLM-5.3-Flash 活动已结束。">
                {claiming ? '领取中…' : '领取闲时额度'}
              </Button>
            )}
            {d && <Button size="sm" variant="outline" disabled={fetching || claiming || !!resetBusy} onClick={onRefresh}>
              {fetching ? '获取中…' : '更新账号与额度'}
            </Button>}
          </>
        }
      />

      {loading ? (
        <PanelSkeleton blocks="cards" />
      ) : !d ? (
        <PanelEmpty
          title="还没有账号信息"
          text="后台会自动刷新;也可以现在查询,不消耗额度。"
          action={
            <Button size="sm" disabled={fetching || claiming || !!resetBusy} onClick={onRefresh}>
              {fetching ? '获取中…' : '更新账号与额度'}
            </Button>
          }
        />
      ) : (
        <div className="space-y-3">
          {d.warnings?.length > 0 && <ErrorCallout lines={d.warnings} />}

          <PanelCard>
            <div className="grid gap-x-8 gap-y-4 sm:grid-cols-[auto_1fr] sm:items-center">
              <div className="w-full min-w-0 sm:w-56 sm:shrink-0">
                <div className="flex items-center gap-2">
                  <span className="text-xs text-muted-foreground">订阅</span>
                  {planBadge}
                </div>
                <div className="mt-2 break-words text-base font-medium leading-snug">{planName}</div>
                {(d.display || d.account_id) && (
                  <div className="mt-2 truncate font-mono text-xs text-muted-foreground" title={d.display || d.account_id}>
                    {d.display || d.account_id}
                  </div>
                )}
                {activeSub && (
                  <div className="mt-1 text-xs text-muted-foreground">
                    {[String(activeSub.productId ?? ''), activeSub.billingCycle != null ? String(activeSub.billingCycle) : ''].filter(Boolean).join(' · ')}
                    {activeSub.expireTime != null ? ` · 到期 ${ts(Number(activeSub.expireTime))}` : ''}
                  </div>
                )}
              </div>
              {reset ? (
                <div className="grid min-w-0 grid-cols-2 gap-x-6 gap-y-4">
                  <ResetBlock
                    title="5 小时额度重置" count={fiveCount} busy={resetBusy !== null}
                    lastUsed={reset.latest_five_hour_reset_history?.used_at}
                    expires={reset.available_five_hour_resets?.[0]?.expire_at}
                    onUse={() => onReset('FIVE_HOUR')}
                  />
                  <ResetBlock
                    title="每周额度重置" count={weekCount} busy={resetBusy !== null}
                    lastUsed={reset.latest_week_reset_history?.used_at}
                    expires={reset.available_week_resets?.[0]?.expire_at}
                    onUse={() => onReset('WEEK')}
                  />
                </div>
              ) : (
                <p className="text-xs leading-relaxed text-amber-700">额度重置次数没取到{d.warnings?.length ? ',原因见上方提示' : ''}。</p>
              )}
            </div>
          </PanelCard>

          {d.plan_credentials && !d.quota && (
            <p className="text-xs leading-relaxed text-amber-700">5 小时 / 每周额度没取到{d.warnings?.length ? ',原因见上方提示' : ''}。</p>
          )}
          {hasUsage && (
            <PanelCard title="用量">
              <div className="mt-3 space-y-3.5">
                {limits.map((l, i) => {
                  // 与 capacity::quota_from_payload 一致。number 也可能代表窗口长度。
                  const total = l.usage != null && l.remaining != null
                    ? (l.usage < l.remaining || l.number === l.usage + l.remaining ? l.usage + l.remaining : l.usage)
                    : undefined
                  const used = total != null && l.remaining != null ? total - l.remaining : undefined
                  return (
                    <UsageBar
                      key={`${l.type}-${i}`} label={quotaLabel(l)} used={used} total={total} percentage={l.percentage}
                      note={[l.remaining != null ? `剩余 ${fmtTokens(l.remaining)}` : '', l.nextResetTime ? `重置于 ${ts(l.nextResetTime)}` : ''].filter(Boolean).join(' · ')}
                    />
                  )
                })}
                {buckets.map((b, i) => (
                  <UsageBar
                    key={`${b.show_name}-${i}`} label={`${bucketLabel(b.show_name)} 用量`}
                    used={b.used_units} total={b.total_units}
                    note={b.expires_at ? `到期 ${ts(b.expires_at)}` : ''}
                  />
                ))}
              </div>
            </PanelCard>
          )}
          {d.plan_credentials && d.quota && !hasUsage && (
            <p className="text-xs leading-relaxed text-muted-foreground">无额度记录(可能没有付费订阅)</p>
          )}
        </div>
      )}
    </section>
  )
}
