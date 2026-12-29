import { QueryFailure } from '@/lib/pagination'
// 日志审计:筛选 + 关键词搜索 + 统计 chips + 翻页列表 + 详情对话框(logs.js 迁移)
import { useEffect, useState, type ReactNode } from 'react'
import { useQuery } from '@tanstack/react-query'
import { api, readData, readAll, type Page } from '@/lib/api'
import { copyText, fmtCost, fmtNum, fmtTime } from '@/lib/utils'
import { sonnerToast } from '@/lib/toast'
import { useAuth } from '@/lib/auth'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent } from '@/components/ui/card'
import { Dialog, DialogContent } from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Table, TBody, TD, TH, THead, TR } from '@/components/ui/table'

const PAGE_SIZES = [20, 50, 100, 200]
const DEFAULT_PAGE_SIZE = 50

interface LogRow {
  id: string
  created_at: string
  request_id?: string | null
  /** 属主 / Key / 渠道的 id;对应记录已删除时为 null(名称列同为 null)。缓存命中的行没有渠道 */
  user_id?: string | null
  api_key_id?: string | null
  provider_id?: string | null
  username?: string | null
  provider_name?: string | null
  /** null = key 已删除;空串 = 没起过名字 */
  api_key_name?: string | null
  model: string
  request_type?: string
  prompt_tokens?: number
  completion_tokens?: number
  cached_tokens?: number
  total_tokens: number
  cost: number
  latency_ms: number
  status_code?: number
  success: boolean
  error_message?: string | null
}
interface LogStats {
  total_requests: number
  total_tokens: number
  total_cost: number
  avg_latency_ms: number
  success_rate: number
}

const TIME_RANGES: [string, string, number][] = [
  ['', '全部时间', 0],
  ['1h', '最近 1 小时', 3600_000],
  ['24h', '最近 24 小时', 86_400_000],
  ['7d', '最近 7 天', 604_800_000],
  ['30d', '最近 30 天', 2_592_000_000],
]

/** 已应用的筛选:点"筛选"那一刻的快照。since 在应用时就算好——放在渲染里取
 *  当前时间的话,每次渲染的查询键都不一样,会一遍遍地重新请求。 */
interface Applied {
  model: string
  user: string
  apiKey: string
  provider: string
  status: string
  q: string
  since: string
}
const EMPTY_APPLIED: Applied = { model: '', user: '', apiKey: '', provider: '', status: '', q: '', since: '' }

function buildQuery(a: Applied, isAdmin: boolean): string {
  const p = new URLSearchParams()
  if (a.model) p.set('model', a.model)
  if (a.status) p.set('success', a.status)
  if (isAdmin && a.user) p.set('user_id', a.user)
  if (a.apiKey) p.set('api_key_id', a.apiKey)
  if (isAdmin && a.provider) p.set('provider_id', a.provider)
  if (a.q) p.set('q', a.q)
  if (a.since) p.set('since', a.since)
  return p.toString()
}

const statusText = (l: LogRow) => (l.success ? '成功' : l.status_code ? `失败 HTTP ${l.status_code}` : '失败')

export default function Logs() {
  const { isAdmin } = useAuth()
  const [model, setModel] = useState('')
  const [user, setUser] = useState('')
  const [apiKey, setApiKey] = useState('')
  const [provider, setProvider] = useState('')
  const [status, setStatus] = useState('')
  const [time, setTime] = useState('')
  const [search, setSearch] = useState('')
  const [applied, setApplied] = useState<Applied>(EMPTY_APPLIED)
  const [page, setPage] = useState(0)
  const [size, setSize] = useState(DEFAULT_PAGE_SIZE)
  const [detail, setDetail] = useState<LogRow | null>(null)

  const fq = buildQuery(applied, isAdmin)
  const apply = () => {
    const ms = TIME_RANGES.find(([v]) => v === time)?.[2] ?? 0
    setApplied({
      model, user, apiKey, provider, status,
      q: search.trim(),
      since: ms > 0 ? new Date(Date.now() - ms).toISOString() : '',
    })
    setPage(0)
  }
  const reset = () => {
    setModel(''); setUser(''); setApiKey(''); setProvider(''); setStatus(''); setTime(''); setSearch('')
    setApplied(EMPTY_APPLIED); setPage(0)
  }
  const hasFilter = Boolean(model || user || apiKey || provider || status || time || search)
  // 详情里「只看这个渠道」:其余已应用的筛选不动,只换渠道
  const onlyProvider = (id: string) => {
    setProvider(id)
    setApplied((a) => ({ ...a, provider: id }))
    setPage(0)
  }

  const models = useQuery({
    queryKey: ['v1-models'],
    queryFn: async () => ((await api<{ data?: { id: string }[] }>('GET', '/v1/models')).data.data ?? []),
    staleTime: 5 * 60_000,
  })
  const users = useQuery({
    queryKey: ['users', 'all'],
    queryFn: async () => readAll<{ id: string; username: string }>('/api/users'),
    enabled: isAdmin,
  })
  const providers = useQuery({
    queryKey: ['providers', 'logs'],
    queryFn: async () => readAll<{ id: string; name: string }>('/api/providers'),
    enabled: isAdmin,
    staleTime: 60_000,
  })
  // 选中的渠道不在列表里(列表加载完之后仍不在):给它补一个选项,免得下拉显示
  // 「全部渠道」而实际在筛选
  const providerMissing =
    providers.data !== undefined && Boolean(provider) && !providers.data.some((p) => p.id === provider)
  const keys = useQuery({
    queryKey: ['api-keys-for-logs', isAdmin ? (user || 'none') : 'me'],
    queryFn: async () => {
      const path = isAdmin && user
        ? `/api/api-keys?limit=200&user_id=${encodeURIComponent(user)}`
        : '/api/api-keys?limit=200'
      return readAll<{ id: string; name: string; key: string }>(path)
    },
    enabled: !isAdmin || Boolean(user),
  })
  const stats = useQuery({
    queryKey: ['log-stats', fq],
    queryFn: async () => await readData<LogStats>(`/api/logs/stats?${fq}`),
  })
  const logs = useQuery({
    queryKey: ['logs', fq, page, size],
    queryFn: async () => readData<Page<LogRow>>(`/api/logs?limit=${size}&offset=${page * size}&${fq}`),
  })

  const total = logs.data?.total ?? 0
  const pages = Math.max(1, Math.ceil(total / size))
  // 停在靠后的页上时记录变少(被清理 / 时间范围滑过去):把页码收回最后一页
  useEffect(() => {
    if (logs.data && page >= pages) setPage(pages - 1)
  }, [logs.data, page, pages])

  const chip = (label: string, value: string) => (
    <span key={label} className="inline-flex items-center gap-1.5 rounded-lg border border-border bg-card px-3.5 py-1.5 text-xs text-muted-foreground shadow-sm">
      {label} <strong className="text-sm text-foreground">{value}</strong>
    </span>
  )
  const s = stats.data

  return (
    <div className="space-y-3.5">
      <QueryFailure query={logs} />
      <QueryFailure query={stats} />
      <QueryFailure query={users} />
      <QueryFailure query={providers} />
      <QueryFailure query={keys} />
      <div className="flex items-center justify-between">
        <h2 className="text-xl font-bold">日志审计</h2>
        <Button variant="outline" size="sm" onClick={apply}>刷新</Button>
      </div>
      <Card>
        <CardContent className="flex flex-wrap items-end gap-3 p-4">
          <div className="min-w-0 flex-[2] basis-52 space-y-1">
            <Label>搜索</Label>
            <Input
              className="h-8"
              value={search}
              onChange={(e) => setSearch(e.target.value)}
              onKeyDown={(e) => { if (e.key === 'Enter') { e.preventDefault(); apply() } }}
              placeholder="搜索模型、渠道、用户、Key、错误或状态码"
              title="多个词用空格隔开(都要命中);纯数字按 HTTP 状态码匹配;回车或点「筛选」生效"
            />
          </div>
          <div className="min-w-0 flex-1 basis-36 space-y-1">
            <Label>模型</Label>
            <select className="h-8 w-full rounded-md border border-border bg-card px-2 text-sm" value={model} onChange={(e) => setModel(e.target.value)}>
              <option value="">全部模型</option>
              {(models.data ?? []).map((m) => <option key={m.id} value={m.id}>{m.id}</option>)}
            </select>
          </div>
          {isAdmin && (
            <div className="min-w-0 flex-1 basis-36 space-y-1">
              <Label>用户</Label>
              <select className="h-8 w-full rounded-md border border-border bg-card px-2 text-sm" value={user} onChange={(e) => { setUser(e.target.value); setApiKey('') }}>
                <option value="">全部用户</option>
                {(users.data ?? []).map((u) => <option key={u.id} value={u.id}>{u.username}</option>)}
              </select>
            </div>
          )}
          {isAdmin && (
            <div className="min-w-0 flex-1 basis-36 space-y-1">
              <Label>渠道</Label>
              <select className="h-8 w-full rounded-md border border-border bg-card px-2 text-sm" value={provider} onChange={(e) => setProvider(e.target.value)}>
                <option value="">全部渠道</option>
                {(providers.data ?? []).map((p) => <option key={p.id} value={p.id}>{p.name}</option>)}
                {providerMissing && <option value={provider}>已删除的渠道</option>}
              </select>
            </div>
          )}
          <div className="min-w-0 flex-1 basis-36 space-y-1">
            <Label>API Key</Label>
            <select className="h-8 w-full rounded-md border border-border bg-card px-2 text-sm" value={apiKey} onChange={(e) => setApiKey(e.target.value)} disabled={isAdmin && !user}>
              <option value="">{isAdmin && !user ? '先选用户' : '全部 Key'}</option>
              {(keys.data ?? []).map((k) => <option key={k.id} value={k.id}>{k.name} ({k.key})</option>)}
            </select>
          </div>
          <div className="min-w-0 basis-28 space-y-1">
            <Label>状态</Label>
            <select className="h-8 w-full rounded-md border border-border bg-card px-2 text-sm" value={status} onChange={(e) => setStatus(e.target.value)}>
              <option value="">全部状态</option>
              <option value="1">成功</option>
              <option value="0">失败</option>
            </select>
          </div>
          <div className="min-w-36 space-y-1">
            <Label>时间范围</Label>
            <select className="h-8 w-full rounded-md border border-border bg-card px-2 text-sm" value={time} onChange={(e) => setTime(e.target.value)}>
              {TIME_RANGES.map(([v, label]) => <option key={v} value={v}>{label}</option>)}
            </select>
          </div>
          <div className="flex gap-2">
            <Button size="sm" className="h-8" onClick={apply}>筛选</Button>
            {hasFilter && <Button size="sm" variant="ghost" className="h-8" onClick={reset}>重置</Button>}
          </div>
        </CardContent>
      </Card>
      {s && (
        <div className="flex flex-wrap gap-2.5">
          {chip('请求数量', fmtNum(s.total_requests ?? 0))}
          {chip('消耗 Token', fmtNum(s.total_tokens ?? 0))}
          {chip('消费(元)', fmtCost(s.total_cost))}
          {chip('平均延迟', `${Math.round(s.avg_latency_ms ?? 0)}ms`)}
          {chip('成功率', `${(s.success_rate ?? 0).toFixed(1)}%`)}
        </div>
      )}
      <Card>
        <CardContent className="p-0">
          {(logs.data?.items ?? []).length === 0 ? (
            <div className="py-10 text-center text-sm text-muted-foreground">
              {logs.isLoading ? '加载中...' : logs.isError ? '加载失败,点右上角「刷新」重试' : '暂无匹配的调用记录'}
            </div>
          ) : (
            <Table>
              <THead>
                <TR>
                  <TH>时间</TH>
                  {isAdmin && <TH>用户</TH>}
                  <TH>渠道</TH><TH>模型</TH><TH>Token</TH><TH>费用(元)</TH><TH>延迟</TH><TH>状态</TH><TH>错误</TH>
                </TR>
              </THead>
              <TBody>
                {(logs.data?.items ?? []).map((l) => (
                  <TR key={l.id} tabIndex={0} className="cursor-pointer" onClick={() => setDetail(l)} onKeyDown={(e) => { if (e.key === 'Enter') setDetail(l) }}>
                    <TD className="whitespace-nowrap text-xs text-muted-foreground">{fmtTime(l.created_at)}</TD>
                    {isAdmin && <TD className="text-xs">{l.username || '已删除'}</TD>}
                    <TD className="text-xs">{l.provider_name || '已删除'}</TD>
                    <TD><code className="text-xs">{l.model}</code></TD>
                    <TD>{fmtNum(l.total_tokens)}</TD>
                    <TD>{fmtCost(l.cost)}</TD>
                    <TD>{l.latency_ms}ms</TD>
                    <TD className="whitespace-nowrap">
                      <Badge tone={l.success ? 'success' : 'destructive'}>{statusText(l)}</Badge>
                    </TD>
                    <TD className="max-w-[22rem] text-xs text-destructive">
                      <div className="line-clamp-2 whitespace-normal break-words" title={l.error_message ?? undefined}>{l.error_message || '-'}</div>
                    </TD>
                  </TR>
                ))}
              </TBody>
            </Table>
          )}
          <div className="flex flex-wrap items-center justify-between gap-3 p-4">
            <div className="flex items-center gap-3 text-sm text-muted-foreground">
              <span>共 {fmtNum(total)} 条 · 第 {page + 1}/{pages} 页</span>
              <label className="flex items-center gap-1.5">
                每页
                <select className="h-8 rounded-md border border-border bg-card px-2 text-sm" value={size} onChange={(e) => { setSize(Number(e.target.value)); setPage(0) }}>
                  {PAGE_SIZES.map((n) => <option key={n} value={n}>{n}</option>)}
                </select>
              </label>
            </div>
            <div className="flex gap-2">
              <Button size="sm" variant="outline" disabled={page === 0 || logs.isLoading} onClick={() => setPage((p) => p - 1)}>上一页</Button>
              <Button size="sm" variant="outline" disabled={page + 1 >= pages || logs.isLoading} onClick={() => setPage((p) => p + 1)}>下一页</Button>
            </div>
          </div>
        </CardContent>
      </Card>
      {detail && (
        <LogDetailDialog
          log={detail}
          isAdmin={isAdmin}
          onClose={() => setDetail(null)}
          onOnlyProvider={isAdmin ? (id) => { onlyProvider(id); setDetail(null) } : undefined}
        />
      )}
    </div>
  )
}

function LogDetailDialog({
  log,
  isAdmin,
  onClose,
  onOnlyProvider,
}: {
  log: LogRow
  isAdmin: boolean
  onClose: () => void
  /** 管理员:带着当前其余筛选,切到只看这条记录的渠道 */
  onOnlyProvider?: (providerId: string) => void
}) {
  const copy = (text: string) => copyText(text, (m) => sonnerToast.success(m))
  const field = (label: string, value: ReactNode, wide = false) => (
    <div className={wide ? 'min-w-0 sm:col-span-2' : 'min-w-0'}>
      <dt className="text-xs text-muted-foreground">{label}</dt>
      <dd className="break-all text-sm">{value}</dd>
    </div>
  )

  return (
    <Dialog open onOpenChange={(o) => { if (!o) onClose() }}>
      <DialogContent title="请求详情" className="w-[min(92vw,760px)]">
        <div className="space-y-4">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <div className="flex flex-wrap items-center gap-2">
              <Badge tone={log.success ? 'success' : 'destructive'}>{statusText(log)}</Badge>
              <span className="text-sm text-muted-foreground">{fmtTime(log.created_at)}</span>
            </div>
            {onOnlyProvider && log.provider_id && (
              <Button size="sm" variant="outline" onClick={() => onOnlyProvider(log.provider_id!)}>只看这个渠道的记录</Button>
            )}
          </div>
          <dl className="grid grid-cols-1 gap-x-6 gap-y-3 sm:grid-cols-2">
            {field('模型', <code>{log.model}</code>)}
            {field('协议', log.request_type || '—')}
            {isAdmin && field('用户', log.username || '已删除')}
            {field('渠道', log.provider_name || '已删除')}
            {field('API Key', log.api_key_name == null ? '已删除' : log.api_key_name || '未命名')}
            {field('延迟', `${fmtNum(log.latency_ms)} ms`)}
            {field('Token(输入 / 输出 / 缓存)', `${fmtNum(log.prompt_tokens)} / ${fmtNum(log.completion_tokens)} / ${fmtNum(log.cached_tokens)}`)}
            {field('费用(元)', fmtCost(log.cost))}
            <div className="min-w-0 sm:col-span-2">
              <dt className="text-xs text-muted-foreground">请求 ID</dt>
              <dd className="flex flex-wrap items-center gap-2">
                {log.request_id ? (
                  <>
                    <code className="break-all text-xs">{log.request_id}</code>
                    <Button size="sm" variant="outline" onClick={() => copy(log.request_id!)}>复制</Button>
                  </>
                ) : <span className="text-muted-foreground">—</span>}
              </dd>
              {log.request_id && (
                <p className="mt-1 text-xs text-muted-foreground">
                  在服务端日志里搜 <code>request_id={log.request_id}</code> 能查到这次请求的完整过程。
                </p>
              )}
            </div>
          </dl>
          {log.error_message && (
            <div className="space-y-1.5">
              <div className="flex items-center justify-between">
                <span className="text-sm font-medium text-destructive">错误信息</span>
                <Button size="sm" variant="outline" onClick={() => copy(log.error_message!)}>复制</Button>
              </div>
              <pre className="max-h-80 overflow-auto whitespace-pre-wrap break-words rounded-md border border-border bg-muted/50 p-3 font-mono text-xs">{log.error_message}</pre>
            </div>
          )}
          <details className="text-xs">
            <summary className="cursor-pointer text-muted-foreground">原始数据(JSON)</summary>
            <pre className="mt-2 max-h-80 overflow-auto rounded-md border border-border bg-muted/50 p-3 font-mono text-xs">{JSON.stringify(log, null, 2)}</pre>
          </details>
        </div>
      </DialogContent>
    </Dialog>
  )
}
