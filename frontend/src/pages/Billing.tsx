import { usePagedList, QueryFailure } from '@/lib/pagination'
// 计费:价格 CRUD + 兑换码 + 调账流水(billing.js + redemption.js 迁移;
// 兑换码独立成 Redemption 页,与侧栏导航一致)
import { useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { api, errMsg, readAll } from '@/lib/api'
import { fmtCost, fmtPrice, fmtTime, roundTo } from '@/lib/utils'
import { onPageMuted } from '@/lib/ui'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent } from '@/components/ui/card'
import { Dialog, DialogContent } from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { Table, TBody, TD, TH, THead, TR } from '@/components/ui/table'
import { sonnerToast } from '@/lib/toast'

interface PriceRow {
  id: string
  model: string
  prompt_price: number
  completion_price: number
  cached_price: number | null
  updated_at: string
}
interface TxRow {
  id: string
  created_at: string
  username?: string
  user_id: string
  amount: number
  balance_after: number
  kind: string
  note?: string | null
}


interface PricePolicy {
  off_peak_multiplier?: number | null
  rules: { model_prefix: string; expression: string; multiplier: number }[]
}

function PricePolicyCard() {
  const qc = useQueryClient()
  const q = useQuery({
    queryKey: ['price-policy'],
    queryFn: async () => (await api<PricePolicy>('GET', '/api/settings/price-policy')).data,
  })
  const [off, setOff] = useState(q.data?.off_peak_multiplier != null ? String(q.data.off_peak_multiplier) : '')
  const [rules, setRules] = useState(q.data?.rules ?? [])
  const save = useMutation({
    mutationFn: async () => {
      const body: PricePolicy = {
        off_peak_multiplier: off.trim() === '' ? null : Number(off),
        rules: rules.filter((r) => r.multiplier > 0),
      }
      await api('POST', '/api/settings/price-policy', body)
    },
    onSuccess: () => { sonnerToast.success('价格策略已保存'); void qc.invalidateQueries({ queryKey: ['price-policy'] }) },
    onError: (e) => sonnerToast.error(String(e)),
  })
  return (
    <Card>
      <CardContent className="space-y-3 p-4">
        <div className="flex items-center justify-between">
          <div>
            <div className="font-medium">价格策略</div>
            <div className="text-xs text-muted-foreground">闲时倍率与条件表达式。表达式支持 offpeak、hour{">="}N、hour{"<"}N、&&、||</div>
          </div>
          <Button size="sm" onClick={() => save.mutate()} disabled={save.isPending}>保存</Button>
        </div>
        <div className="flex items-center gap-2">
          <Label className="whitespace-nowrap">闲时倍率</Label>
          <Input className="w-24" placeholder="0.8" value={off} onChange={(e) => setOff(e.target.value)} />
          <span className="text-xs text-muted-foreground">北京时间 23:00–09:00 及周末生效，空 = 不启用</span>
        </div>
        <div className="space-y-1.5">
          {rules.map((r, i) => (
            <div key={i} className="flex flex-wrap items-center gap-1.5">
              <Input className="w-32" placeholder="模型前缀" value={r.model_prefix} onChange={(e) => setRules((rs) => rs.map((x, j) => j === i ? { ...x, model_prefix: e.target.value } : x))} />
              <Input className="flex-1 min-w-40" placeholder="表达式 如 offpeak" value={r.expression} onChange={(e) => setRules((rs) => rs.map((x, j) => j === i ? { ...x, expression: e.target.value } : x))} />
              <Input className="w-20" placeholder="倍率" value={String(r.multiplier)} onChange={(e) => setRules((rs) => rs.map((x, j) => j === i ? { ...x, multiplier: Number(e.target.value) || 1 } : x))} />
              <Button size="sm" variant="ghost" onClick={() => setRules((rs) => rs.filter((_, j) => j !== i))}>删</Button>
            </div>
          ))}
          <Button size="sm" variant="outline" onClick={() => setRules((rs) => [...rs, { model_prefix: '', expression: 'offpeak', multiplier: 0.8 }])}>+ 规则</Button>
        </div>
      </CardContent>
    </Card>
  )
}

function PriceModal({ open, onOpenChange, editing }: { open: boolean; onOpenChange: (v: boolean) => void; editing: PriceRow | null }) {
  const qc = useQueryClient()
  const [model, setModel] = useState(editing?.model ?? '')
  const [prompt, setPrompt] = useState(editing ? String(editing.prompt_price) : '')
  const [completion, setCompletion] = useState(editing ? String(editing.completion_price) : '')
  const [cached, setCached] = useState(editing?.cached_price != null ? String(editing.cached_price) : '')
  const [busy, setBusy] = useState(false)
  const save = async () => {
    setBusy(true)
    try {
      const body = {
        model: model.trim(),
        prompt_price: roundTo(parseFloat(prompt) || 0, 1),
        completion_price: roundTo(parseFloat(completion) || 0, 1),
        cached_price: cached.trim() === '' ? null : roundTo(parseFloat(cached) || 0, 1),
      }
      const r = editing ? await api('PATCH', `/api/prices/${editing.id}`, body) : await api('POST', '/api/prices', body)
      if (r.ok) {
        sonnerToast.success(editing ? '价格已更新' : '价格已创建')
        onOpenChange(false)
        void qc.invalidateQueries({ queryKey: ['prices'] })
      } else sonnerToast.error(errMsg(r))
    } finally {
      setBusy(false)
    }
  }
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent title={editing ? '编辑价格' : '添加价格'}>
        <form className="space-y-3.5" onSubmit={(e) => { e.preventDefault(); void save() }}>
          <div className="space-y-1.5"><Label>模型</Label><Input value={model} onChange={(e) => setModel(e.target.value)} placeholder="gpt-4 或 gpt-*" /></div>
          <div className="space-y-1.5"><Label title="最多 1 位小数">输入价(元/1M tokens)</Label><Input type="number" min={0} step="0.1" value={prompt} onChange={(e) => setPrompt(e.target.value)} /></div>
          <div className="space-y-1.5"><Label title="最多 1 位小数">输出价(元/1M tokens)</Label><Input type="number" min={0} step="0.1" value={completion} onChange={(e) => setCompletion(e.target.value)} /></div>
          <div className="space-y-1.5"><Label title="留空按输入价">缓存价(元/1M tokens)</Label><Input type="number" min={0} step="0.1" value={cached} onChange={(e) => setCached(e.target.value)} /></div>
          <div className="flex justify-end gap-2 pt-2">
            <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>取消</Button>
            <Button type="submit" disabled={busy}>{editing ? '保存' : '创建'}</Button>
          </div>
        </form>
      </DialogContent>
    </Dialog>
  )
}

export default function Billing() {
  const qc = useQueryClient()
  const [showAll, setShowAll] = useState(false)
  const [modal, setModal] = useState<{ open: boolean; editing: PriceRow | null }>({ open: false, editing: null })
  const [txUser, setTxUser] = useState('')

  const prices = usePagedList<PriceRow>('prices', showAll ? '/api/prices' : '/api/prices?in_use=1')
  const users = useQuery({
    queryKey: ['users', 'all'],
    queryFn: async () => readAll<{ id: string; username: string }>('/api/users'),
  })
  const txs = usePagedList<TxRow>('transactions', txUser ? `/api/balance-transactions?user_id=${encodeURIComponent(txUser)}` : '/api/balance-transactions')
  const del = useMutation({
    mutationFn: async (id: string) => await api('DELETE', `/api/prices/${id}`),
    onSuccess: (r) => {
      if (r.ok) { sonnerToast.success('价格已删除'); void qc.invalidateQueries({ queryKey: ['prices'] }) } else sonnerToast.error(errMsg(r))
    },
  })

  return (
    <div className="space-y-4">
      <div className="flex items-center justify-between">
        <h2 className="text-xl font-bold">计费</h2>
        <div className="flex items-center gap-3.5">
          <label className={`flex cursor-pointer select-none items-center gap-1.5 text-xs leading-relaxed ${onPageMuted}`}>
            <input type="checkbox" checked={showAll} onChange={(e) => setShowAll(e.target.checked)} /> 显示全部价格
          </label>
          <Button onClick={() => setModal({ open: true, editing: null })}>+ 添加价格</Button>
        </div>
      </div>
      {modal.open && <PriceModal open={modal.open} onOpenChange={(v) => setModal({ open: v, editing: null })} editing={modal.editing} />}
      <PricePolicyCard />
      <Card>
        <CardContent className="p-0">
          <QueryFailure query={prices} />
          {prices.isError && !prices.data ? null : (prices.data ?? []).length === 0 ? (
            <div className="py-10 text-center text-sm text-muted-foreground">
              {prices.isLoading ? '加载中...' : showAll ? '暂无价格,未计费的请求按 0 元记账' : '渠道模型暂无价格条目,可切换"显示全部价格"或添加'}
            </div>
          ) : (
            <Table>
              <THead><TR><TH>模型</TH><TH>输入价(元/1M)</TH><TH>输出价(元/1M)</TH><TH>缓存价(元/1M)</TH><TH>更新时间</TH><TH>操作</TH></TR></THead>
              <TBody>
                {(prices.data ?? []).map((p) => (
                  <TR key={p.id}>
                    <TD><strong>{p.model}</strong></TD>
                    <TD>{fmtPrice(p.prompt_price)}</TD>
                    <TD>{fmtPrice(p.completion_price)}</TD>
                    <TD>{p.cached_price == null ? <span className="text-muted-foreground">同输入价</span> : fmtPrice(p.cached_price)}</TD>
                    <TD className="text-xs text-muted-foreground">{fmtTime(p.updated_at)}</TD>
                    <TD>
                      <div className="flex gap-1.5">
                        <Button size="sm" variant="outline" onClick={() => setModal({ open: true, editing: p })}>编辑</Button>
                        <Button size="sm" variant="destructive" onClick={() => { if (confirm('确定要删除此价格吗?')) del.mutate(p.id) }}>删除</Button>
                      </div>
                    </TD>
                  </TR>
                ))}
              </TBody>
            </Table>
          )}
          {prices.pager}
        </CardContent>
      </Card>

      <div className="pt-4"><h2 className="text-xl font-bold">调账记录</h2></div>
      <Card>
        <CardContent className="p-4">
          <div className="max-w-56 space-y-1">
            <Label>用户</Label>
            <select className="h-8 w-full rounded-md border border-border bg-card px-2 text-sm" value={txUser} onChange={(e) => setTxUser(e.target.value)}>
              <option value="">全部用户</option>
              {(users.data ?? []).map((u) => <option key={u.id} value={u.id}>{u.username}</option>)}
            </select>
          </div>
        </CardContent>
      </Card>
      <Card>
        <CardContent className="p-0">
          <QueryFailure query={txs} />
          {txs.isError && !txs.data ? null : (txs.data ?? []).length === 0 ? (
            <div className="py-10 text-center text-sm text-muted-foreground">{txs.isLoading ? '加载中...' : '暂无调账记录'}</div>
          ) : (
            <Table>
              <THead><TR><TH>时间</TH><TH>用户</TH><TH>金额(元)</TH><TH>调后余额(元)</TH><TH>类型</TH><TH>备注</TH></TR></THead>
              <TBody>
                {(txs.data ?? []).map((t) => (
                  <TR key={t.id}>
                    <TD className="text-xs text-muted-foreground">{fmtTime(t.created_at)}</TD>
                    <TD><strong>{t.username || t.user_id}</strong></TD>
                    <TD className={t.amount >= 0 ? 'text-emerald-700' : 'text-destructive'}>{t.amount >= 0 ? '+' : ''}{fmtCost(t.amount)}</TD>
                    <TD>{fmtCost(t.balance_after)}</TD>
                    <TD><Badge tone={t.kind === 'recharge' ? 'success' : 'muted'}>{t.kind === 'recharge' ? '充值' : '调整'}</Badge></TD>
                    <TD className="text-xs">{t.note || <span className="text-muted-foreground">-</span>}</TD>
                  </TR>
                ))}
              </TBody>
            </Table>
          )}
          {txs.pager}
        </CardContent>
      </Card>
    </div>
  )
}
