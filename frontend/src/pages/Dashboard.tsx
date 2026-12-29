import { QueryFailure } from '@/lib/pagination'
// 面板(管理员的运营总览):一眼回答四个问题——现在怎么样(今日关键指标,和昨日同一
// 时刻对比)、有什么要处理(渠道异常与额度告警)、流量怎么走(今日分时、近 30 天趋势)、
// 用在哪(各渠道表现、模型分布、失败分布)。数字来自 GET /api/usage-stats 的 overview
// (请求日志明细口径,日期沿用系统的 UTC 日)、渠道列表、容量与全局计数接口。
// 普通用户拿不到这些管理面接口,看到的是自己的用量与余额。
import { useEffect, useState, type ReactNode } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { AlertTriangle, CheckCircle2 } from 'lucide-react'
import { api, readData, errMsg, type Page } from '@/lib/api'
import { cn, fmtCost, fmtNum } from '@/lib/utils'
import { DAY_NOTE, onPageMuted, useWidth } from '@/lib/ui'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { sonnerToast } from '@/lib/toast'
import { useAuth } from '@/lib/auth'
import { useNavigate, Link } from 'react-router-dom'
import { ArrowRight, RefreshCw } from 'lucide-react'
import { fmtClock, fmtAmount, schedule, scheduleLabels, type Schedule } from './providers/types'
import { useChannels } from './providers/useChannels'
import { ChannelTable } from './providers/ChannelTable'

// ---- 数据形状(GET /api/usage-stats) ----

interface UsageTotals {
  requests: number
  tokens: number
  failures: number
  success_rate: number
  avg_latency_ms: number
  cost: number
  prompt_tokens: number
  cached_tokens: number
  active_users: number
}
interface HourItem { hour: number; requests: number; tokens: number; failures: number }
interface ChannelUsage { provider_id: string; requests: number; tokens: number; failures: number; cost: number; avg_latency_ms: number }
interface ModelUsage { model: string; requests: number; tokens: number; cost: number; cached_tokens: number }
interface ErrorCount { status_code: number; count: number }
interface MessageCount { message: string; count: number }
/** 运营总览(明细口径)。today = 今日 00:00 起(UTC 日),yesterday = 昨日 00:00 到同一时刻,day = 近 24 小时。 */
interface Overview {
  today: UsageTotals
  yesterday: UsageTotals
  day: UsageTotals
  hourly: HourItem[]
  peak_rpm: number
  channels: ChannelUsage[]
  models: ModelUsage[]
  errors: ErrorCount[]
  top_errors: MessageCount[]
}
interface DailyPoint { date: string; requests: number; tokens: number; success_rate?: number | null; avg_latency_ms?: number | null }
interface UsageStats {
  today: { requests: number; tokens: number }
  week: { requests: number; tokens: number }
  month: { requests: number; tokens: number }
  daily: DailyPoint[]
  overview?: Overview | null
}
interface GlobalStats { api_keys: number; users: number; providers: number }

type Tone = 'ok' | 'warn' | 'bad' | 'muted'
const DOT: Record<Tone, string> = {
  ok: 'bg-emerald-600',
  warn: 'bg-amber-500',
  bad: 'bg-red-600',
  muted: 'bg-gray-400',
}

// ---- 小工具 ----

/** 较对比值的变化(百分数);对比值为 0 时无从比较。 */
function pctChange(now: number, before: number): number | null {
  if (before <= 0) return null
  return ((now - before) / before) * 100
}

const fmtLatency = (ms: number) => (ms >= 1000 ? `${(ms / 1000).toFixed(1)} s` : `${Math.round(ms)} ms`)
const fmtPct = (v: number, digits = 0) => `${v.toFixed(digits)}%`

function statusLabel(code: number): string {
  if (code === 429) return '限流'
  if (code === 401 || code === 403) return '鉴权失败'
  if (code === 400) return '请求无效'
  if (code === 404) return '模型不存在'
  if (code === 499) return '客户端取消'
  if (code === 502 || code === 503) return '上游不可达'
  if (code === 504) return '上游超时'
  if (code >= 500) return '上游错误'
  if (code === 0) return '未拿到状态码'
  return `HTTP ${code}`
}

interface AlertItem { key: string; tone: Tone; title: string; detail: string }

// ---- 版块小件 ----

/** 变化幅度:涨跌是否算好事由指标决定(upIsGood)。 */
function Delta({ pct, upIsGood }: { pct: number | null; upIsGood: boolean }) {
  if (pct == null) return <span className="text-muted-foreground">昨日同时段没有请求</span>
  const flat = Math.abs(pct) < 0.5
  const up = pct > 0
  const good = flat ? null : up === upIsGood
  return (
    <span className={cn('tabular-nums', flat ? 'text-muted-foreground' : good ? 'font-medium text-emerald-700' : 'font-medium text-red-700')}>
      {flat ? '持平' : `${up ? '↑' : '↓'} ${Math.round(Math.abs(pct))}%`}
      <span className="whitespace-nowrap font-normal text-muted-foreground"> 较昨日同时段</span>
    </span>
  )
}

function Kpi({ label, tip, value, delta, note, series, color }: {
  label: string
  tip?: string
  value: ReactNode
  delta: ReactNode
  note?: ReactNode
  series?: (number | null | undefined)[]
  color?: string
}) {
  const points = series?.slice(-14) ?? []
  const min = Math.min(...points.map(v => v ?? Infinity))
  const max = Math.max(...points.map(v => v ?? -Infinity))
  return <div className="surface min-w-0 p-4 xl:p-5">
    <div className="text-[13px] font-medium text-slate-500" title={tip}>{label}</div>
    <div className="my-2 flex flex-wrap items-center justify-between gap-1">
      <strong className="text-[25px] font-semibold tracking-tight tabular-nums" title={typeof value === 'string' ? value : undefined}>{value}</strong>
      {points.length > 1 && max >= min && <svg className="hidden w-[35%] sm:block" viewBox="0 0 94 34" role="img" aria-label={label + '近两周趋势'}>
        <title>最近 {points.length} 天趋势</title>
        <path fill="none" stroke={color} strokeLinecap="round" strokeLinejoin="round" strokeWidth="2.3"
          d={points.map((v,i) => v == null ? '' : (points[i-1] == null ? 'M' : 'L') + (2 + 90*i/(points.length-1)) + ',' + (max === min ? 17 : 30 - (v-min)*26/(max-min))).join(' ')}/>
      </svg>}
    </div>
    <div className="text-xs leading-5">{delta}</div>
    <div className="subtle">{note}</div>
  </div>
}

function ScheduleSummary({ counts }: { counts: Record<Schedule,number> }) {
  const colors = { ready:'#10b981', limited:'#f59e0b', cooling:'#38bdf8', disabled:'#cbd5e1', pending:'#8b5cf6' }
  const total = Object.values(counts).reduce((a,b) => a+b, 0)
  let end = 0
  const keys = Object.keys(colors) as Schedule[]
  const segments = keys.filter(k => counts[k]).map(k => {
    const start = end
    end += 100 * counts[k] / total
    return colors[k] + ' ' + start + '% ' + end + '%'
  })
  return <aside className="surface p-5">
    <h3 className="font-semibold">调度分布</h3>
    <div className="my-5 flex flex-wrap items-center justify-around gap-6 min-[1150px]:flex-col">
      <div style={{ background: total ? 'conic-gradient(' + segments.join(',') + ')' : '#f1f5f9' }} className="size-40 rounded-full p-[16px]">
        <div className="grid size-full place-content-center rounded-full bg-white text-center">
          <b className="text-3xl font-semibold">{total}</b><span className="subtle">全部渠道</span>
        </div>
      </div>
      <div className="w-full min-w-36 space-y-3 sm:w-52 min-[1150px]:w-full">
        {keys.map(k => <div className="flex items-center gap-2.5 text-[13px] text-slate-600" key={k}>
          <i className="size-2.5 rounded-full" style={{background:colors[k]}}/>{scheduleLabels[k]}
          <b className="ml-auto font-semibold tabular-nums text-slate-900">{counts[k]}</b>
          <span className="w-10 text-right tabular-nums text-slate-500">{total ? Math.round(counts[k]*100/total)+'%' : '—'}</span>
        </div>)}
      </div>
    </div>
    <p className="subtle border-t pt-3">实际选路还取决于请求模型、渠道优先级与会话亲和策略。</p>
  </aside>
}

function localHour(hour: number, now: Date) {
  const slot = new Date(now)
  slot.setUTCHours(hour, 0, 0, 0)
  return slot.toLocaleTimeString('zh-CN', {hour: '2-digit', minute: '2-digit', hourCycle: 'h23'})
}

/** 今日分时:24 根柱子,小时按浏览器本地时间标(数据是 UTC 小时),当前小时高亮。 */
function HourlyChart({ hourly, now }: { hourly: HourItem[]; now: Date }) {
  const [ref, width] = useWidth<HTMLDivElement>()
  const W = Math.max(width, 200)
  const H = 190
  const PT = 10
  const PB = 24
  const PL = 40
  const PR = 8
  const iw = W - PL - PR
  const ih = H - PT - PB
  const byUtc = new Map(hourly.map((h) => [h.hour, h]))
  const current = now.getUTCHours()
  const slots = Array.from({ length: 24 }, (_, h) => ({ h, ...(byUtc.get(h) ?? { requests: 0, tokens: 0, failures: 0 }) }))
  const max = Math.max(1, ...slots.map((s) => s.requests))
  const bw = iw / slots.length
  if (hourly.length === 0) return <div className="py-10 text-center text-sm text-muted-foreground">今天还没有请求</div>
  const labelEvery = W < 400 ? 8 : W < 600 ? 6 : 3
  return (
    <div ref={ref}>
    <svg viewBox={`0 0 ${W} ${H}`} className="block w-full" role="img" aria-label="今日分时请求量">
      {[0, 0.5, 1].map((f) => {
        const y = (PT + ih * (1 - f)).toFixed(1)
        return (
          <g key={f}>
            <line x1={PL} y1={y} x2={W - PR} y2={y} stroke="#e2e8f0" strokeWidth={1} strokeDasharray={f === 0 ? undefined : '3 4'} />
            <text x={PL - 6} y={+y + 4} textAnchor="end" fontSize={12} fill="#475569">{fmtNum(Math.round(max * f))}</text>
          </g>
        )
      })}
      {slots.map((s, i) => {
        const h = (s.requests / max) * ih
        const x = PL + i * bw
        return (
          <rect
            key={s.h}
            x={(x + bw * 0.15).toFixed(1)}
            y={(PT + ih - h).toFixed(1)}
            width={(bw * 0.7).toFixed(1)}
            height={Math.max(s.requests > 0 ? 2 : 0, h).toFixed(1)}
            rx={2}
            fill={s.h === current ? '#4f46e5' : '#a5b4fc'}
          >
            <title>{`${localHour(s.h, now)} · 请求 ${fmtNum(s.requests)} · Token ${fmtAmount(s.tokens)} · 失败 ${fmtNum(s.failures)}`}</title>
          </rect>
        )
      })}
      {slots.map((s, i) => (
        i % labelEvery === 0 ? (
          <text key={s.h} x={(PL + i * bw + bw / 2).toFixed(1)} y={H - 6} textAnchor="middle" fontSize={12} fill="#475569">
            {localHour(s.h, now)}
          </text>
        ) : null
      ))}
    </svg>
    </div>
  )
}

/** 近 30 天:每日请求数(今天高亮)+ 下面的成功率细线。 */
function TrendChart({ daily }: { daily: DailyPoint[] }) {
  const [ref, width] = useWidth<HTMLDivElement>()
  const W = Math.max(width, 200)
  const H = 230
  const PT = 10
  const PL = 40
  const PR = 8
  const ih = 150
  const bandTop = PT + ih + 18
  const bandH = 28
  const iw = W - PL - PR
  if (daily.length === 0) return <div className="py-10 text-center text-sm text-muted-foreground">还没有调用数据</div>
  const max = Math.max(1, ...daily.map((d) => d.requests))
  const bw = iw / daily.length
  const rates = daily.map((d) => d.success_rate)
  const known = rates.filter((r): r is number => r != null)
  // 成功率都在高位时把纵轴下限收到最小值附近,细线才看得出波动
  const lo = known.length > 0 ? Math.min(95, Math.floor(Math.min(...known) - 1)) : 0
  const rateY = (r: number) => bandTop + bandH * (1 - Math.min(1, Math.max(0, (r - lo) / (100 - lo))))
  const last = daily.length - 1
  let path = ''
  rates.forEach((r, i) => {
    if (r == null) return
    const x = (PL + i * bw + bw / 2).toFixed(1)
    path += `${path ? ' L' : 'M'}${x} ${rateY(r).toFixed(1)}`
  })
  return (
    <div ref={ref}>
    <svg viewBox={`0 0 ${W} ${H}`} className="block w-full" role="img" aria-label="近 30 天请求量与成功率">
      {[0, 0.5, 1].map((f) => {
        const y = (PT + ih * (1 - f)).toFixed(1)
        return (
          <g key={f}>
            <line x1={PL} y1={y} x2={W - PR} y2={y} stroke="#e2e8f0" strokeWidth={1} strokeDasharray={f === 0 ? undefined : '3 4'} />
            <text x={PL - 6} y={+y + 4} textAnchor="end" fontSize={12} fill="#475569">{fmtNum(Math.round(max * f))}</text>
          </g>
        )
      })}
      {daily.map((d, i) => {
        const h = (d.requests / max) * ih
        const x = PL + i * bw
        const rate = d.success_rate == null ? '—' : fmtPct(d.success_rate, 1)
        return (
          <rect
            key={d.date}
            x={(x + bw * 0.15).toFixed(1)}
            y={(PT + ih - h).toFixed(1)}
            width={(bw * 0.7).toFixed(1)}
            height={Math.max(d.requests > 0 ? 2 : 0, h).toFixed(1)}
            rx={2}
            fill={i === last ? '#4f46e5' : '#c7d2fe'}
          >
            <title>{`${d.date} · 请求 ${fmtNum(d.requests)} · Token ${fmtAmount(d.tokens)} · 成功率 ${rate}`}</title>
          </rect>
        )
      })}
      <text x={PL - 6} y={bandTop + bandH * 0.75 + 4} textAnchor="end" fontSize={12} fill="#475569">{lo}%</text>
      <text x={PL - 6} y={bandTop + 4} textAnchor="end" fontSize={12} fill="#475569">100%</text>
      <line x1={PL} y1={bandTop} x2={W - PR} y2={bandTop} stroke="#e2e8f0" strokeWidth={1} strokeDasharray="3 4" />
      {path && <path d={path} fill="none" stroke="#059669" strokeWidth={1.5} strokeLinejoin="round" />}
      {[0, Math.floor(last / 2), last].map((i) => (
        <text
          key={i}
          x={i === 0 ? PL : i === last ? W - PR : (PL + i * bw + bw / 2).toFixed(1)}
          y={H - 6}
          textAnchor={i === 0 ? 'start' : i === last ? 'end' : 'middle'}
          fontSize={12}
          fill="#475569"
        >
          {daily[i].date.slice(5)}
        </text>
      ))}
    </svg>
    </div>
  )
}

/** 一条横向占比条(请求量 / tokens)。 */
function ShareBar({ pct, color = 'bg-indigo-400' }: { pct: number; color?: string }) {
  return (
    <div className="h-1.5 w-full overflow-hidden rounded-full bg-muted">
      <div className={`h-full rounded-full ${color}`} style={{ width: `${Math.min(100, Math.max(0, pct))}%` }} />
    </div>
  )
}

function NeedAttention({ items, summary }: { items: AlertItem[]; summary: ReactNode }) {
  const [open, setOpen] = useState(false)
  const limit = 9
  const shown = open ? items : items.slice(0, limit)
  const rest = items.length - shown.length
  return (
    <div>
      <div className="mb-2 flex flex-wrap items-baseline justify-between gap-x-3 gap-y-1">
        <h3 className="font-semibold">需要关注{items.length > 0 ? <span className="ml-2 text-xs font-normal text-muted-foreground tabular-nums">{items.length}</span> : null}</h3>
        <span className={cn('text-xs leading-relaxed', onPageMuted)}>{summary}</span>
      </div>
      {items.length === 0 ? (
        <div className="flex items-center gap-2 rounded-lg border border-emerald-200 bg-emerald-50/60 px-3 py-2 text-sm text-emerald-800">
          <CheckCircle2 className="size-4 shrink-0" aria-hidden="true" />
          没有需要处理的异常
        </div>
      ) : (
        <>
          <ul className="grid grid-cols-1 gap-2 sm:grid-cols-2 xl:grid-cols-3">
            {shown.map((a) => (
              <li
                key={a.key}
                title={a.detail ? `${a.title} · ${a.detail}` : a.title}
                className={cn(
                  'flex min-w-0 items-center gap-2 rounded-lg border px-2.5 py-1.5 text-sm leading-snug',
                  a.tone === 'bad' ? 'border-red-200 bg-red-50/70' : 'border-border bg-card',
                )}
              >
                {a.tone === 'bad' ? (
                  <AlertTriangle className="size-3.5 shrink-0 text-red-600" aria-hidden="true" />
                ) : (
                  <span className={cn('size-2 shrink-0 rounded-full', DOT[a.tone])} aria-hidden="true" />
                )}
                <span className="min-w-0 truncate font-medium">{a.title}</span>
                {a.detail && <span className="min-w-0 truncate text-xs text-muted-foreground">{a.detail}</span>}
              </li>
            ))}
          </ul>
          {items.length > limit && (
            <button
              type="button"
              className="mt-2 text-xs text-cobalt hover:underline"
              onClick={() => setOpen((v) => !v)}
            >
              {open ? '收起' : `还有 ${rest} 条`}
            </button>
          )}
        </>
      )}
    </div>
  )
}

// ---- 响应缓存(管理端:命中统计 + 运行时切换模式 / TTL) ----

interface CacheStatus {
  mode: string
  ttl_secs: number
  max_entry_bytes: number
  stats: { hits: number; misses: number; stores: number; oversized: number; entries: number; lookups: number; hit_rate: number }
}

const CACHE_MODE_LABELS: Record<string, string> = {
  off: '关闭',
  deterministic: '仅确定性请求',
  always: '全部可缓存请求',
}

function CacheCard() {
  const qc = useQueryClient()
  const q = useQuery({
    queryKey: ['cache'],
    queryFn: async () => await readData<CacheStatus>('/api/cache'),
    refetchInterval: 5000,
  })
  const [mode, setMode] = useState('off')
  const [ttl, setTtl] = useState('300')
  const [busy, setBusy] = useState(false)
  useEffect(() => {
    if (q.data) {
      setMode(q.data.mode)
      setTtl(String(q.data.ttl_secs))
    }
  }, [q.data?.mode, q.data?.ttl_secs])
  const save = async () => {
    setBusy(true)
    try {
      const ttlSecs = Math.max(1, Math.min(86400, Math.round(Number(ttl) || 300)))
      const r = await api<CacheStatus>('PATCH', '/api/cache', { mode, ttl_secs: ttlSecs })
      if (!r.ok) {
        sonnerToast.error(errMsg(r))
        return
      }
      qc.setQueryData(['cache'], r.data)
      sonnerToast.success('缓存设置已保存')
    } catch (e) {
      sonnerToast.error(e instanceof Error ? e.message : '保存失败')
    } finally {
      setBusy(false)
    }
  }
  const c = q.data
  const st = c?.stats
  return (
    <Card>
      <CardHeader className="flex-row flex-wrap items-center justify-between gap-x-4 gap-y-2">
        <CardTitle>响应缓存</CardTitle>
        <div className="flex flex-wrap items-center gap-2">
          <select
            aria-label="缓存模式"
            value={mode}
            onChange={(e) => setMode(e.target.value)}
            className="h-8 rounded-md border border-border bg-card px-2 text-sm shadow-sm focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary/40"
          >
            {Object.entries(CACHE_MODE_LABELS).map(([k, label]) => (
              <option key={k} value={k}>{label}</option>
            ))}
          </select>
          <Input
            aria-label="缓存有效期(秒)"
            type="number"
            min={1}
            max={86400}
            value={ttl}
            onChange={(e) => setTtl(e.target.value)}
            className="h-8 w-24"
          />
          <Button size="sm" variant="outline" disabled={busy || q.isLoading} onClick={() => void save()}>{busy ? '保存中…' : '保存'}</Button>
        </div>
      </CardHeader>
      <CardContent className="flex flex-wrap gap-x-8 gap-y-2 text-sm">
        <div><span className="text-muted-foreground">命中率 </span><span className="font-semibold tabular-nums">{st && st.lookups > 0 ? fmtPct(st.hit_rate * 100, 1) : '—'}</span></div>
        <div><span className="text-muted-foreground">命中 </span><span className="font-semibold tabular-nums">{fmtNum(st?.hits ?? 0)}</span><span className="text-muted-foreground"> / 未命中 {fmtNum(st?.misses ?? 0)}</span></div>
        <div><span className="text-muted-foreground">条目 </span><span className="font-semibold tabular-nums">{fmtNum(st?.entries ?? 0)}</span></div>
        <div><span className="text-muted-foreground">单条上限 </span><span className="font-semibold tabular-nums">{c ? `${Math.round(c.max_entry_bytes / 1024)} KB` : '—'}</span></div>
      </CardContent>
    </Card>
  )
}

// ---- 管理员:运营总览 ----

function AdminOverview() {
  const [now, setNow] = useState(() => new Date())
  useEffect(() => {
    const t = window.setInterval(() => setNow(new Date()), 30_000)
    return () => window.clearInterval(t)
  }, [])

  const { list: providers, capacity, capMap, counts: scheduleCounts, allRows: pData } = useChannels()
  const navigate = useNavigate()
  const [analysis, setAnalysis] = useState(false)
  const counts = useQuery({
    queryKey: ['dashboard', 'global-stats'],
    queryFn: async () => await readData<GlobalStats>('/api/system/stats'),
    refetchInterval: 60_000,
  })
  const usage = useQuery({
    queryKey: ['dashboard', 'usage'],
    queryFn: async () => await readData<UsageStats>('/api/usage-stats'),
    refetchInterval: 30_000,
  })
  const refreshAll = () => {
    void counts.refetch()
    void usage.refetch()
    void providers.refetch()
    void capacity.refetch()
  }

  const u = usage.data
  const o = u?.overview ?? null
  const byId = new Map(pData.map((p) => [p.id, p]))
  const nameOf = (id: string) => byId.get(id)?.name ?? '未知渠道 · ' + id.slice(0, 8)
  const alerts: AlertItem[] = []
  for (const p of pData) {
    const c = capMap.get(p.id)
    const { state, reason } = schedule(p,c)
    if (state === 'limited' || state === 'cooling' || (state === 'disabled' && p.disabled_reason)) {
      alerts.push({ key: p.id, tone: state === 'limited' ? 'bad' : 'warn', title: p.name + ' · ' + scheduleLabels[state], detail: reason })
    }
  }
  for (const ch of o?.channels ?? []) {
    if (ch.requests >= 20 && ch.failures / ch.requests >= 0.1) {
      alerts.push({ key: `fail-${ch.provider_id}`, tone: 'bad', title: `${nameOf(ch.provider_id)} 近 24 小时失败率 ${fmtPct((ch.failures / ch.requests) * 100)}`, detail: `${fmtNum(ch.failures)} / ${fmtNum(ch.requests)} 次失败` })
    }
  }

  const t = o?.today
  const y = o?.yesterday
  const d = o?.day
  const hasToday = !!t && t.requests > 0
  const rateDelta = t && y && hasToday && y.requests > 0 ? t.success_rate - y.success_rate : null
  const cachePct = t && t.prompt_tokens > 0 ? (t.cached_tokens / t.prompt_tokens) * 100 : null
  const total24 = d?.requests ?? 0
  const modelTotal = (o?.models ?? []).reduce((sum, m) => sum + m.tokens, 0)
  const errTotal = (o?.errors ?? []).reduce((sum, e) => sum + e.count, 0)
  const peakHour = (o?.hourly ?? []).reduce<HourItem | null>((top, h) => (!top || h.requests > top.requests ? h : top), null)

  return (
    <div className="space-y-5">
      <QueryFailure query={providers} />
      <QueryFailure query={usage} />
      <QueryFailure query={capacity} />
      <QueryFailure query={counts} />
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div><h2 className="page-title">运营总览</h2>
          <p className="mt-1.5 text-[13px] text-slate-500">今日用量按 UTC 统计 {u && ' · 更新于 ' + fmtClock(new Date(usage.dataUpdatedAt).toISOString())}</p>
        </div>
        <div className="flex items-center gap-2">
          <div className="flex rounded-xl border bg-white p-1 text-[13px]">
            {['订阅概览','流量分析'].map((t,i) => <button key={t} aria-pressed={analysis === !!i} onClick={() => setAnalysis(!!i)}
              className="rounded-lg px-4 py-1.5 font-medium text-slate-500 aria-pressed:bg-indigo-50 aria-pressed:text-indigo-700">{t}</button>)}
          </div>
          <Button variant="outline" size="icon" title="重新读取总览数据" aria-label="重新读取总览数据" disabled={usage.isFetching} onClick={refreshAll}><RefreshCw className={usage.isFetching ? 'animate-spin' : ''}/></Button>
        </div>
      </div>

      <div className="grid grid-cols-2 gap-3 lg:grid-cols-4 xl:gap-4">
        <Kpi
          label="今日请求" series={u?.daily.map(d => d.requests)} color="#6254ef" tip={DAY_NOTE}
          value={t ? fmtNum(t.requests) : '…'}
          delta={t && y ? <Delta pct={pctChange(t.requests, y.requests)} upIsGood /> : '…'}
          note={u ? `近 7 天 ${fmtAmount(u.week.requests)}` : '…'}
        />
        <Kpi
          label="请求成功率" series={u?.daily.map(d => d.success_rate)} color="#10b981" tip={DAY_NOTE}
          value={t && hasToday ? fmtPct(t.success_rate, 1) : '—'}
          delta={
            t && y ? (
              rateDelta == null ? (
                <span className="text-muted-foreground">昨日同时段没有请求</span>
              ) : Math.abs(rateDelta) < 0.05 ? (
                <span className="text-muted-foreground">持平</span>
              ) : (
                <span className={cn('tabular-nums font-medium', rateDelta > 0 ? 'text-emerald-700' : 'text-red-700')}>
                  {rateDelta > 0 ? '↑' : '↓'} {Math.abs(rateDelta).toFixed(1)} 个点
                  <span className="whitespace-nowrap font-normal text-muted-foreground"> 较昨日同时段</span>
                </span>
              )
            ) : '…'
          }
          note={t ? `失败 ${fmtNum(t.failures)} 次` : '…'}
        />
        <Kpi
          label="今日 Token" series={u?.daily.map(d => d.tokens)} color="#3182ee" tip={DAY_NOTE}
          value={t ? fmtAmount(t.tokens) : '…'}
          delta={t && y ? <Delta pct={pctChange(t.tokens, y.tokens)} upIsGood /> : '…'}
          note={cachePct == null ? '还没有缓存命中数据' : `缓存命中 ${fmtPct(cachePct, 1)}`}
        />
        <Kpi
          label="平均延迟" series={u?.daily.map(d => d.avg_latency_ms)} color="#f59e0b" tip={`${DAY_NOTE};只算成功的请求`}
          value={t && hasToday && t.requests > t.failures ? fmtLatency(t.avg_latency_ms) : '—'}
          delta={t && y && y.requests > y.failures && t.requests > t.failures ? <Delta pct={pctChange(t.avg_latency_ms, y.avg_latency_ms)} upIsGood={false} /> : <span className="text-muted-foreground">—</span>}
          note={o ? `峰值 ${fmtNum(o.peak_rpm)} 次/分` : '…'}
        />
      </div>

      {!analysis ? <>
        <div className="grid items-start gap-4 min-[1150px]:grid-cols-[minmax(0,1fr)_250px] 2xl:grid-cols-[minmax(0,1fr)_285px]">
          <section className="surface min-w-0 overflow-hidden">
            <div className="flex items-center justify-between gap-2 px-5 py-4">
              <h3 className="font-semibold">订阅与用量</h3>
              <Link to="/providers" className="flex items-center gap-1 text-[13px] font-medium text-indigo-600">管理渠道 <ArrowRight size={14}/></Link>
            </div>
            {pData.length ? <div className="max-h-[490px] overflow-y-auto sm:max-h-[570px]">
              <ChannelTable rows={pData} capMap={capMap} onDetail={p => navigate('/providers?channel=' + encodeURIComponent(p.id))}/>
            </div> : <p className="p-10 text-center text-sm text-slate-500">{providers.isLoading ? '读取中…' : '暂无渠道'}</p>}
          </section>
          <ScheduleSummary counts={scheduleCounts}/>
        </div>
        {alerts.length > 0 && <NeedAttention items={alerts} summary="调度异常与近期高失败率"/>}
      </> : <>
      <div className="grid grid-cols-2 gap-4">
        <Kpi
          label="消费" tip={DAY_NOTE}
          value={t ? `¥${fmtCost(t.cost)}` : '…'}
          delta={t && y ? <Delta pct={pctChange(t.cost, y.cost)} upIsGood /> : '…'}
          note={d ? `近 24 小时 ¥${fmtCost(d.cost)}` : '…'}
        />
        <Kpi
          label="活跃用户" tip={DAY_NOTE}
          value={t ? fmtNum(t.active_users) : '…'}
          delta={t && y ? <Delta pct={pctChange(t.active_users, y.active_users)} upIsGood /> : '…'}
          note={counts.data ? `共 ${fmtNum(counts.data.users)} 个用户` : '…'}
        />
      </div>
      <Card>
        <CardHeader className="flex-row flex-wrap items-baseline justify-between gap-x-3 gap-y-1">
          <CardTitle>今日分时</CardTitle>
          <span className="text-xs text-muted-foreground">
            {peakHour ? `最忙 ${localHour(peakHour.hour, now)} · ${fmtNum(peakHour.requests)} 次` : '按小时'}
          </span>
        </CardHeader>
        <CardContent>
          <HourlyChart hourly={o?.hourly ?? []} now={now} />
        </CardContent>
      </Card>

      <div className="grid gap-4 xl:grid-cols-5">
        <Card className="min-w-0 xl:col-span-3">
          <CardHeader className="flex-row items-baseline justify-between gap-x-3">
            <CardTitle>渠道表现</CardTitle>
            <span className="text-xs text-muted-foreground">近 24 小时</span>
          </CardHeader>
          <CardContent>
            {!o || o.channels.length === 0 ? (
              <div className="py-8 text-center text-sm text-muted-foreground">{o ? '近 24 小时没有经过渠道的请求' : '读取中…'}</div>
            ) : (
              <div className="max-h-[420px] overflow-y-auto">
                <table className="w-full text-sm table-fixed sm:table-auto">
                  <thead>
                    <tr className="text-left text-xs text-muted-foreground">
                      <th className="pb-2 font-normal">渠道</th>
                      <th className="w-16 pb-2 font-normal sm:w-[34%]"><span className="inline-block w-14 text-right">请求</span></th>
                      <th className="w-16 pb-2 text-right font-normal sm:w-auto">失败率</th>
                      <th className="hidden pb-2 text-right font-normal md:table-cell">平均延迟</th>
                      <th className="hidden pb-2 text-right font-normal md:table-cell">Tokens</th>
                    </tr>
                  </thead>
                  <tbody>
                    {o.channels.map((ch) => {
                      const p = byId.get(ch.provider_id)
                      const st = p ? schedule(p,capMap.get(p.id)).state : null
                      const share = total24 > 0 ? (ch.requests / total24) * 100 : 0
                      const failPct = ch.requests > 0 ? (ch.failures / ch.requests) * 100 : 0
                      return (
                        <tr key={ch.provider_id} className="border-t border-border align-middle">
                          <td className="py-2 pr-3 md:max-w-56">
                            <div className="flex items-center gap-2">
                              {st && <span className={cn('size-2 shrink-0 rounded-full', DOT[st === 'ready' ? 'ok' : st === 'disabled' ? 'muted' : 'warn'])} title={scheduleLabels[st]} aria-hidden="true" />}
                              <span className="truncate font-medium" title={nameOf(ch.provider_id)}>{nameOf(ch.provider_id)}</span>
                            </div>
                          </td>
                          <td className="w-16 py-2 pr-3 sm:w-[34%]">
                            <div className="flex items-center gap-2">
                              <span className="w-14 shrink-0 text-right tabular-nums">{fmtNum(ch.requests)}</span>
                              <ShareBar pct={share} />
                            </div>
                          </td>
                          <td className={cn('py-2 pr-3 text-right tabular-nums', ch.requests >= 20 && failPct >= 10 ? 'font-medium text-red-700' : failPct > 0 ? 'text-amber-700' : '')}>
                            {ch.requests > 0 ? fmtPct(failPct, failPct >= 10 ? 0 : 1) : '—'}
                          </td>
                          <td className="hidden py-2 pr-3 text-right tabular-nums md:table-cell">{ch.requests > ch.failures ? fmtLatency(ch.avg_latency_ms) : '—'}</td>
                          <td className="hidden py-2 text-right tabular-nums md:table-cell">{fmtAmount(ch.tokens)}</td>
                        </tr>
                      )
                    })}
                  </tbody>
                </table>
              </div>
            )}
          </CardContent>
        </Card>

        <Card className="min-w-0 xl:col-span-2">
          <CardHeader className="flex-row items-baseline justify-between gap-x-3">
            <CardTitle>模型分布</CardTitle>
            <span className="text-xs text-muted-foreground">近 24 小时</span>
          </CardHeader>
          <CardContent>
            {!o || o.models.length === 0 ? (
              <div className="py-8 text-center text-sm text-muted-foreground">{o ? '近 24 小时没有请求' : '读取中…'}</div>
            ) : (
              <ul className="space-y-3">
                {o.models.map((m) => (
                  <li key={m.model} title={`${m.model} · ${fmtNum(m.requests)} 次 · ${fmtAmount(m.tokens)} tokens`}>
                    <div className="flex items-baseline justify-between gap-3 text-sm">
                      <code className="min-w-0 truncate font-mono text-xs" title={m.model}>{m.model}</code>
                      <span className="shrink-0 text-xs text-muted-foreground tabular-nums">{fmtAmount(m.tokens)}<span className="hidden sm:inline"> · {fmtNum(m.requests)} 次</span></span>
                    </div>
                    <div className="mt-1.5 flex items-center gap-2">
                      <ShareBar pct={modelTotal > 0 ? (m.tokens / modelTotal) * 100 : 0} />
                      <span className="w-10 shrink-0 text-right text-xs text-muted-foreground tabular-nums">{modelTotal > 0 ? fmtPct((m.tokens / modelTotal) * 100) : '—'}</span>
                    </div>
                  </li>
                ))}
              </ul>
            )}
          </CardContent>
        </Card>
      </div>

      <div className="grid gap-4 xl:grid-cols-5">
        <Card className="min-w-0 xl:col-span-3">
          <CardHeader className="flex-row flex-wrap items-baseline justify-between gap-x-3 gap-y-1">
            <CardTitle>近 30 天趋势</CardTitle>
            <span className="text-xs text-muted-foreground">每日请求数,绿线是成功率</span>
          </CardHeader>
          <CardContent>
            <TrendChart daily={u?.daily ?? []} />
          </CardContent>
        </Card>

        <Card className="min-w-0 xl:col-span-2">
          <CardHeader className="flex-row items-baseline justify-between gap-x-3">
            <CardTitle>失败分布</CardTitle>
            <span className="text-xs text-muted-foreground">近 24 小时</span>
          </CardHeader>
          <CardContent>
            {!o ? (
              <div className="py-8 text-center text-sm text-muted-foreground">读取中…</div>
            ) : errTotal === 0 ? (
              <div className="flex items-center gap-2 py-8 text-sm text-emerald-700">
                <CheckCircle2 className="size-4 shrink-0" aria-hidden="true" />
                近 24 小时没有失败的请求
              </div>
            ) : (
              <div className="space-y-4">
                <ul className="space-y-2">
                  {o.errors.map((e) => (
                    <li key={e.status_code}>
                      <div className="flex items-baseline justify-between gap-3 text-sm">
                        <span className="min-w-0"><span className="font-medium">{statusLabel(e.status_code)}</span><span className="ml-1.5 whitespace-nowrap text-xs text-muted-foreground">{e.status_code > 0 ? `HTTP ${e.status_code}` : ''}</span></span>
                        <span className="shrink-0 whitespace-nowrap tabular-nums">{fmtNum(e.count)} <span className="text-xs text-muted-foreground">次 · {fmtPct((e.count / errTotal) * 100)}</span></span>
                      </div>
                      <div className="mt-1.5"><ShareBar pct={(e.count / errTotal) * 100} color="bg-red-400" /></div>
                    </li>
                  ))}
                </ul>
                {o.top_errors.length > 0 && (
                  <div>
                    <div className="mb-1.5 text-xs text-muted-foreground">常见原因</div>
                    <ul className="space-y-1.5">
                      {o.top_errors.map((m) => (
                        <li key={m.message} className="flex items-baseline justify-between gap-3 text-xs leading-relaxed">
                          <span className="min-w-0 truncate font-mono text-red-700" title={m.message}>{m.message}</span>
                          <span className="shrink-0 text-muted-foreground tabular-nums">{fmtNum(m.count)}</span>
                        </li>
                      ))}
                    </ul>
                  </div>
                )}
              </div>
            )}
          </CardContent>
        </Card>
      </div>

      <CacheCard />
      </>}
      {usage.isError && <p className="text-sm text-red-700">用量数据读取失败:{usage.error instanceof Error ? usage.error.message : '请稍后重试'}</p>}
    </div>
  )
}

// ---- 普通用户:自己的用量 ----

interface WalletData {
  balance: number
  today: { cost: number; requests: number }
  week: { cost: number; requests: number }
  month: { cost: number; requests: number }
}

function PersonalOverview() {
  const wallet = useQuery({
    queryKey: ['dashboard', 'wallet'],
    queryFn: async () => await readData<WalletData>('/api/users/me/wallet'),
    refetchInterval: 30_000,
  })
  const keys = useQuery({
    queryKey: ['dashboard', 'keys'],
    queryFn: async () => {
      const r = await api<Page<unknown>>('GET', '/api/api-keys')
      return r.data.total ?? r.data.items?.length ?? 0
    },
  })
  const w = wallet.data
  const tiles: { label: string; tip?: string; value: string; note?: string }[] = [
    { label: '余额', value: w ? `¥${fmtCost(w.balance)}` : '…' },
    { label: '今日消耗', tip: DAY_NOTE, value: w ? `¥${fmtCost(w.today.cost)}` : '…', note: w ? `${fmtNum(w.today.requests)} 次` : undefined },
    { label: '近 7 天消耗', tip: DAY_NOTE, value: w ? `¥${fmtCost(w.week.cost)}` : '…', note: w ? `${fmtNum(w.week.requests)} 次` : undefined },
    { label: '密钥', value: keys.data != null ? fmtNum(keys.data) : '…' },
  ]
  return (
    <div className="space-y-5">
      <h2 className="text-xl font-bold">我的用量</h2>
      <div className="grid grid-cols-2 gap-px overflow-hidden rounded-lg border border-border bg-border md:grid-cols-4">
        {tiles.map((t) => (
          <div key={t.label} className="min-w-0 bg-card px-3 py-3 md:px-4">
            <div className="truncate text-xs text-muted-foreground" title={t.tip}>{t.label}</div>
            <div className="mt-1.5 truncate text-2xl font-semibold leading-none tabular-nums" title={t.value}>{t.value}</div>
            {t.note && <div className="mt-2 text-xs leading-relaxed text-muted-foreground">{t.note}</div>}
          </div>
        ))}
      </div>
    </div>
  )
}

export default function Dashboard() {
  const { isAdmin } = useAuth()
  return isAdmin ? <AdminOverview /> : <PersonalOverview />
}
