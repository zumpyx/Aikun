import { QueryFailure } from '@/lib/pagination'
// 模型列表:/v1/models + admin 渠道健康矩阵(models.js 迁移)
import { useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { api, readData, readAll } from '@/lib/api'
import { fmtPrice } from '@/lib/utils'
import { onPageMuted } from '@/lib/ui'
import { useAuth } from '@/lib/auth'
import { sonnerToast } from '@/lib/toast'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent } from '@/components/ui/card'
import { Table, TBody, TD, TH, THead, TR } from '@/components/ui/table'

interface ProviderRow {
  id: string
  name: string
  models: string[]
  /** 模型映射:请求的模型名 → 发往上游的模型名(键也由这条渠道提供服务) */
  model_mapping?: Record<string, string> | null
  is_active: boolean
  health_status: string
  latency_ms: number
  error_rate?: number | null
  disabled_reason?: string | null
  channel_kind?: string | null
}
interface HealthRow {
  provider_id: string
  model: string
  status: string
  checked_at?: string
  latency_ms: number
  error?: string | null
}

interface PriceRow {
  model: string
  prompt_price?: number | null
  completion_price?: number | null
}

type CellKind = 'ok' | 'bad' | 'limited' | 'off'

function cellKind(p: ProviderRow, h?: HealthRow): CellKind {
  if (!p.is_active) return 'off'
  const err = (h?.error ?? '').toLowerCase()
  if (err.includes('429') || err.includes('rate') || err.includes('限速') || err.includes('排队')) return 'limited'
  // 有这条模型的实测就用实测(它测的是具体模型;渠道级健康探测只能证明
  // 渠道联网/凭据可用,发现不了「某个模型已下架」这类问题)。没有实测才
  // 跟渠道健康走。
  if (h && h.status && h.status !== 'unknown') {
    if (h.status === 'healthy') return 'ok'
    if (h.status === 'degraded') return 'limited'
    return 'bad'
  }
  if (p.health_status === 'healthy') return 'ok'
  if (p.health_status === 'degraded') return 'limited'
  if (p.health_status === 'down' || p.health_status === 'unhealthy') return 'bad'
  return 'off'
}

function cellColor(k: CellKind): string {
  if (k === 'ok') return 'bg-emerald-500'
  if (k === 'bad') return 'bg-red-500'
  if (k === 'limited') return 'bg-amber-400'
  return 'bg-gray-300'
}

function healthPct(p: ProviderRow, h?: HealthRow): number {
  if (h && h.status && h.status !== 'unknown') {
    if (h.status === 'healthy') return 100
    if (h.status === 'degraded') return 50
    return 0
  }
  if (typeof p.error_rate === 'number' && Number.isFinite(p.error_rate)) {
    return Math.round((1 - Math.min(1, Math.max(0, p.error_rate))) * 100)
  }
  const k = cellKind(p, h)
  if (k === 'ok') return 100
  if (k === 'limited') return 50
  return 0
}

export default function Models() {
  const { isAdmin } = useAuth()
  const qc = useQueryClient()
  const [testing, setTesting] = useState(false)
  const [progress, setProgress] = useState('')
  const models = useQuery({
    queryKey: ['v1-models'],
    queryFn: async () => ((await readData<{ data?: { id: string; owned_by: string }[] }>('/v1/models')).data ?? []),
    refetchInterval: 60_000,
  })
  const providers = useQuery({
    queryKey: ['providers'],
    queryFn: async () => readAll<ProviderRow>('/api/providers'),
    enabled: isAdmin,
    refetchInterval: 30_000,
  })
  const health = useQuery({
    queryKey: ['model-health'],
    queryFn: async () => readAll<HealthRow>('/api/model-health'),
    enabled: isAdmin,
    // 后台每 30 分钟实测一轮;页面打开期间定时拉取,测完不用刷新页面
    refetchInterval: 30_000,
  })
  const prices = useQuery({
    queryKey: ['model-prices'],
    queryFn: () => readAll<PriceRow>('/api/models/prices'),
    enabled: isAdmin,
  })

  async function testAll() {
    const rows = providers.data ?? []
    const jobs = rows.flatMap((p) => (p.models ?? []).map((model) => ({ id: p.id, model })))
    if (jobs.length === 0) {
      sonnerToast.message('没有可测的渠道模型')
      return
    }
    setTesting(true)
    let done = 0
    let failed = 0
    let next = 0
    const worker = async () => {
      for (;;) {
        const job = jobs[next++]
        if (!job) return
        const r = await api<{ ok?: boolean }>(
          'POST',
          `/api/providers/${job.id}/model-tests`,
          { model: job.model, message: 'Say OK', stream: false },
          180000,
        )
        if (!r.ok || r.data.ok === false) failed += 1
        done += 1
        setProgress(`${done}/${jobs.length}`)
      }
    }
    try {
      await Promise.all([worker(), worker(), worker()])
      await Promise.all([
        qc.invalidateQueries({ queryKey: ['providers'] }),
        qc.invalidateQueries({ queryKey: ['model-health'] }),
      ])
      sonnerToast.success(failed === 0 ? `已测 ${done} 个，全部通过` : `已测 ${done} 个，${failed} 个失败`)
    } catch (e) {
      sonnerToast.error(e instanceof Error ? e.message : '测试中断')
    } finally {
      setTesting(false)
      setProgress('')
    }
  }

  const data = models.data ?? []
  if (models.isLoading) return <div className="py-10 text-center text-sm text-muted-foreground">加载中...</div>
  if (!models.data) return <QueryFailure query={models} />

  if (isAdmin && providers.error && !providers.data) return <QueryFailure query={providers} />
  if (!isAdmin || !providers.data) {
    return (
      <div className="space-y-4">
        <h2 className="text-xl font-bold">模型列表</h2>
        <Card><CardContent className="p-0">
          {data.length === 0 ? (
            <div className="py-10 text-center text-sm text-muted-foreground">暂无可用模型，请先配置上游渠道</div>
          ) : (
            <Table>
              <THead><TR><TH>模型 ID</TH><TH>来源</TH></TR></THead>
              <TBody>
                {data.map((m) => <TR key={m.id}><TD><code>{m.id}</code></TD><TD><Badge>{m.owned_by}</Badge></TD></TR>)}
              </TBody>
            </Table>
          )}
        </CardContent></Card>
      </div>
    )
  }

  const provMap: Record<string, ProviderRow[]> = {}
  // /v1/models 对外统一小写;渠道清单保留各自写法,按小写归并后才能对上。
  // 模型映射的键(别名)也由这条渠道提供服务:行要能对上渠道,方块取映射目标的实测。
  const aliasTarget: Record<string, string> = {}
  const addProv = (key: string, p: ProviderRow) => {
    const list = (provMap[key] ??= [])
    if (!list.includes(p)) list.push(p)
  }
  for (const p of providers.data) {
    for (const m of p.models ?? []) addProv(m.toLowerCase(), p)
    for (const [alias, target] of Object.entries(p.model_mapping ?? {})) {
      addProv(alias.toLowerCase(), p)
      aliasTarget[`${p.id}|${alias.toLowerCase()}`] = target
    }
  }
  const healthMap: Record<string, HealthRow> = {}
  for (const h of health.data ?? []) healthMap[`${h.provider_id}|${h.model.toLowerCase()}`] = h
  const priceMap = new Map<string, PriceRow>()
  for (const p of prices.data ?? []) priceMap.set(p.model.toLowerCase(), p)

  return (
    <div className="space-y-4">
      <QueryFailure query={providers} />
      <QueryFailure query={health} />
      <QueryFailure query={prices} />
      <div className="flex items-start justify-between gap-3">
        <h2 className="text-xl font-bold">模型列表</h2>
        <Button type="button" size="sm" disabled={testing} onClick={() => void testAll()}>
          {testing ? `测试中 ${progress}` : '测试全部渠道模型'}
        </Button>
      </div>
      <div className={`flex flex-wrap items-center gap-4 text-xs leading-relaxed ${onPageMuted}`}>
        <span className="flex items-center gap-1.5"><i className="size-2.5 rounded-[2px] bg-emerald-500" />正常</span>
        <span className="flex items-center gap-1.5"><i className="size-2.5 rounded-[2px] bg-amber-400" />限速</span>
        <span className="flex items-center gap-1.5"><i className="size-2.5 rounded-[2px] bg-red-500" />故障</span>
        <span className="flex items-center gap-1.5"><i className="size-2.5 rounded-[2px] bg-gray-300" />未测/禁用</span>
        <span className="ml-auto">共 {data.length} 个模型</span>
      </div>
      <Card><CardContent className="p-0">
        <Table>
          <THead><TR><TH className="w-[28%]">模型 ID</TH><TH>输入价(元/1M)</TH><TH>输出价(元/1M)</TH><TH>渠道健康</TH></TR></THead>
          <TBody>
            {data.map((m) => {
              const provs = provMap[m.id.toLowerCase()] ?? []
              if (m.id.startsWith('group/') && provs.length === 0) {
                return <TR key={m.id}>
                  <TD><code>{m.id}</code></TD>
                  <TD colSpan={3} className="text-sm text-muted-foreground">模型组 · 按实际选用的成员计费</TD>
                </TR>
              }
              const price = priceMap.get(m.id.toLowerCase())
              return (
                <TR key={m.id}>
                  <TD><code>{m.id}</code></TD>
                  <TD>{fmtPrice(price?.prompt_price)}</TD>
                  <TD>{fmtPrice(price?.completion_price)}</TD>
                  <TD>
                    {provs.length === 0 ? (
                      <span className="text-xs text-muted-foreground">无渠道</span>
                    ) : (
                      <div
                        className="inline-grid gap-px rounded border bg-background p-1"
                        style={{ gridTemplateColumns: `repeat(${Math.min(12, Math.max(4, Math.ceil(Math.sqrt(provs.length))))}, 10px)` }}
                      >
                        {provs.map((p) => {
                          // 别名自己没实测记录时,看映射目标的实测(它测的就是这条上游路径)
                          const mapped = aliasTarget[`${p.id}|${m.id.toLowerCase()}`]
                          const h = healthMap[`${p.id}|${m.id.toLowerCase()}`]
                            ?? (mapped ? healthMap[`${p.id}|${mapped.toLowerCase()}`] : undefined)
                          const kind = cellKind(p, h)
                          const pct = healthPct(p, h)
                          const tip = `${p.name}\n健康度 ${pct}%\n${kind === 'ok' ? '正常' : kind === 'limited' ? '限速' : kind === 'bad' ? '故障' : '未测/禁用'}${h?.latency_ms ? ` · ${Math.round(h.latency_ms)}ms` : ''}${h?.checked_at ? `\n最近实测 ${new Date(h.checked_at).toLocaleString('zh-CN', { hour12: false })}` : ''}${h?.error ? `\n${h.error}` : ''}`
                          return (
                            <i
                              key={p.id}
                              title={tip}
                              className={`size-2.5 rounded-[1px] ${cellColor(kind)}`}
                            />
                          )
                        })}
                      </div>
                    )}
                  </TD>
                </TR>
              )
            })}
          </TBody>
        </Table>
      </CardContent></Card>
    </div>
  )
}
