// Qoder 账号区:可用积分(低于 100 这条渠道自动停用——余额见底继续用会被平台封号)
// 与三项领取操作(每日积分 / 全部可领 / Pro 包)的结果。数据是
// GET /api/providers/{id}/qoder/account-info 读到的缓存(后台自动刷新);网关不代做
// 桌面任务,只领取已经可领的东西。
import { useEffect, useState } from 'react'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { api, errMsg } from '@/lib/api'
import {
  Missing, OperationResult, PanelCard, PanelEmpty, PanelSkeleton, SectionHeader,
  hasData, isRecord, readAccountCache, str, writeAccountCache, type ResultStep,
} from './AccountPanelShared'
import { fmtClock } from './types'

/** 与后端选路的积分闸门同值:低于它这条渠道不再参与选路。 */
const MIN_CREDITS = 100
/** 低于它标「偏低」。 */
const LOW_CREDITS = 300

type Info = Record<string, unknown>

const pick = (o: unknown, path: string[]): unknown =>
  path.reduce<unknown>((acc, k) => (acc && typeof acc === 'object' ? (acc as Record<string, unknown>)[k] : undefined), o)
const arr = (v: unknown): unknown[] => (Array.isArray(v) ? v : [])

/** 可用积分:与后端 account_info::credits_of 同口径(解析不出返回 null)。 */
function creditsOf(info: Info | null): number | null {
  if (!info) return null
  const v = pick(info, ['quota', 'userQuota', 'remaining'])
  return typeof v === 'number' ? v : null
}

/** 一次领取的逐项结果:积分与 Pro 包各一项(接口是 200 + 结果体,成败写在 ok / failed / pro 里)。 */
function claimSteps(d: Info): ResultStep[] {
  const steps: ResultStep[] = []
  const failed = arr(d.failed).filter(isRecord)
  const reasons = failed
    .map((f) => str(f.failure) || str(f.error) || (typeof f.status === 'number' ? `HTTP ${f.status}` : ''))
    .filter(Boolean)
  if (str(d.error)) steps.push({ label: '积分', ok: false, text: str(d.error) })
  else if (failed.length > 0) steps.push({ label: '积分', ok: false, text: `${failed.length} 项没领到:${reasons.join(', ') || '原因未知'}` })
  else if (str(d.skipped)) steps.push({ label: '积分', ok: true, text: `已跳过:${str(d.skipped)}` })
  else if (d.blocked === true) steps.push({ label: '积分', ok: true, text: '同一身份已领过,6 小时内不再领' })
  else steps.push({ label: '积分', ok: true, text: arr(d.claimed).length > 0 ? `已领取 ${arr(d.claimed).length} 项` : '当前没有可领的' })

  const pro = isRecord(d.pro) ? d.pro : null
  if (pro) {
    if (pro.ok === false) {
      steps.push({
        label: 'Pro 包', ok: false,
        text: `没领到:${str(pro.error) || (typeof pro.status === 'number' ? `HTTP ${pro.status}` : '') || '原因未知'}`,
      })
    } else {
      steps.push({ label: 'Pro 包', ok: true, text: str(pro.detail) || '已领取' })
    }
  }
  return steps
}

/** 可用积分:大数 + 充足程度,总量已知时带一条剩余比例。 */
function CreditsCard({ credits, total }: { credits: number; total: unknown }) {
  const tone =
    credits < MIN_CREDITS
      ? { label: `低于 ${MIN_CREDITS},已停止选路`, cls: 'text-destructive', badge: 'destructive' as const, bar: 'bg-destructive' }
      : credits < LOW_CREDITS
        ? { label: '偏低', cls: 'text-amber-700', badge: 'warn' as const, bar: 'bg-amber-500' }
        : { label: '充足', cls: '', badge: 'success' as const, bar: 'bg-emerald-500' }
  const size = typeof total === 'number' && total > 0 ? total : 0
  const fmt = (n: number) => Math.floor(n + 1e-9).toLocaleString('zh-CN')
  return (
    <PanelCard>
      <div className="max-w-md">
        <div className="flex items-center gap-2">
          <span className="text-xs text-muted-foreground">可用积分</span>
          <Badge tone={tone.badge}>{tone.label}</Badge>
        </div>
        <div className={`mt-2 font-mono text-2xl font-semibold leading-none tabular-nums ${tone.cls}`}>
          {fmt(credits)}
          {size > 0 && <span className="ml-2 font-sans text-xs font-normal text-muted-foreground">共 {fmt(size)}</span>}
        </div>
        {size > 0 && (
          <div className="mt-3 h-2 overflow-hidden rounded-full bg-muted" aria-hidden="true">
            <div className={`h-full rounded-full ${tone.bar}`} style={{ width: `${Math.min(100, Math.max(0, (credits / size) * 100))}%` }} />
          </div>
        )}
        <p className="mt-2 text-xs leading-relaxed text-muted-foreground">低于 {MIN_CREDITS} 时自动停用这条渠道(余额见底继续用会被封号)。</p>
      </div>
    </PanelCard>
  )
}

export function QoderAccountPanel({ id, onUpdated }: { id: string; onUpdated: () => void }) {
  const cached = readAccountCache('qoder', id)
  const [info, setInfo] = useState<Info | null>(cached)
  const [loading, setLoading] = useState(!cached)
  const [fetchedAt, setFetchedAt] = useState(() => str(cached?.fetched_at))
  const [busy, setBusy] = useState(false)
  const [result, setResult] = useState<{ title: string; steps: ResultStep[] } | null>(null)

  const apply = (data: Info) => {
    writeAccountCache('qoder', id, data)
    setInfo(data)
    setFetchedAt(str(data.fetched_at) || new Date().toISOString())
  }

  // 打开详情先读缓存(零上游调用);之后每 30s 轮询缓存,后台自动刷新的结果会自己出现。
  useEffect(() => {
    let alive = true
    let inflight = false
    let first = true
    const path = `/api/providers/${id}/qoder/account-info`
    const load = async () => {
      if (inflight) return
      inflight = true
      try {
        const r = await api<Info>('GET', path)
        if (alive && r.ok && hasData(r.data)) apply(r.data)
      } catch {
        // 轮询出错不打扰:下一轮再试
      } finally {
        inflight = false
        if (first) {
          first = false
          if (alive) setLoading(false)
        }
      }
    }
    void load()
    const t = window.setInterval(() => { void load() }, 30000)
    return () => {
      alive = false
      window.clearInterval(t)
    }
  }, [id])

  const refresh = async () => {
    setBusy(true)
    try {
      const r = await api<Info>('POST', `/api/providers/${id}/qoder/account-info`, undefined, 60000)
      if (r.ok && hasData(r.data)) {
        apply(r.data)
        onUpdated()
        setResult(null)
      } else {
        setResult({ title: '账号信息', steps: [{ label: '账号信息', ok: false, text: errMsg(r) }] })
      }
    } finally {
      setBusy(false)
    }
  }

  const claim = async (mode: 'daily' | 'all' | 'pro') => {
    setBusy(true)
    try {
      const title = mode === 'daily' ? '每日积分' : mode === 'pro' ? 'Pro 包' : '全部可领'
      const r = await api<Info>('POST', `/api/providers/${id}/qoder/claim`, { mode }, 60000)
      if (!r.ok) {
        setResult({ title, steps: [{ label: '请求', ok: false, text: errMsg(r) }] })
        return
      }
      await refresh()
      const all = claimSteps(r.data)
      const want = mode === 'pro' ? 'Pro 包' : mode === 'daily' ? '积分' : ''
      const steps = all.filter((s) => !want || s.label === want)
      const reported = steps.length ? steps : all.length ? all : [{ label: '请求', ok: true, text: '上游没有返回结果' }]
      setResult(previous => ({ title, steps: [...reported, ...(previous?.steps ?? [])] }))
    } finally {
      setBusy(false)
    }
  }

  const quotaError = info ? str(info.quota_error) : ''
  const credits = info && !quotaError ? creditsOf(info) : null
  const total = info ? pick(info, ['quota', 'userQuota', 'total']) : null

  return (
    <section className="space-y-3">
      <SectionHeader
        meta={info && <span title="后台自动刷新">更新于 {fmtClock(fetchedAt) || '—'}</span>}
        actions={info && (
          <>
            <Button size="sm" variant="outline" disabled={busy} onClick={() => void claim('daily')}>每日积分</Button>
            <Button size="sm" variant="outline" disabled={busy} onClick={() => void claim('all')}>全部可领</Button>
            <Button size="sm" variant="outline" disabled={busy} onClick={() => void claim('pro')}>Pro 包</Button>
            <Button size="sm" variant="outline" disabled={busy} onClick={() => void refresh()}>
              {busy ? '处理中…' : '更新账号与额度'}
            </Button>
          </>
        )}
      />

      {result && <OperationResult title={result.title} steps={result.steps} onClose={() => setResult(null)} />}
      {loading ? (
        <PanelSkeleton blocks="cards" />
      ) : !info ? (
        <PanelEmpty
          title="还没有账号信息"
          text="后台会定期更新，也可以现在获取。"
          action={<Button size="sm" disabled={busy} onClick={() => void refresh()}>{busy ? '刷新中…' : '更新账号与额度'}</Button>}
        />
      ) : quotaError ? (
        <Missing title="可用积分" reason={quotaError} />
      ) : credits == null ? (
        <PanelCard><p className="text-xs text-muted-foreground">没有读到可用积分。</p></PanelCard>
      ) : (
        <div className="space-y-3">
          <CreditsCard credits={credits} total={total} />
        </div>
      )}
    </section>
  )
}
