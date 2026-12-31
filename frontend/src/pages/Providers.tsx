import { useSearchParams } from 'react-router-dom'
import { useChannels } from './providers/useChannels'
import { refreshAccountViews } from './providers/accountSnapshot'
import { Dialog, DialogContent } from '@/components/ui/dialog'
import { useEffect, useState, type ComponentProps } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { QueryFailure } from '@/lib/pagination'
import { Plus, Search, SlidersHorizontal, RefreshCw, Ellipsis, CalendarClock } from 'lucide-react'
import { api, errMsg, readData } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { sonnerToast } from '@/lib/toast'
import { ChannelTable } from './providers/ChannelTable'
import { ChannelFormDialog } from './providers/ChannelFormDialog'
import { ModelGroupsDialog } from './providers/ModelGroupsDialog'
import { AccountBatchDialog } from './providers/AccountBatchDialog'
import { AddChannelDialog, type AddPick } from './providers/AddChannelDialog'
import { OnlineLoginDialog } from './providers/OnlineLoginDialog'
import { ChannelDetailDialog } from './providers/ChannelDetailDialog'
import { ImportDialog } from './providers/ImportDialog'
import {
  typeLabel, builtinDefFor, sectionOf, type BuiltinDef,
} from './providers/registry'
import { ActivitySchedule } from './providers/ActivitySchedule'
import { WORKBUDDY_SCHEDULE_PATH, hhmm, workbuddyPlanText, type WorkbuddyLastRuns } from './providers/workbuddySchedule'
import { balance, schedule, scheduleLabels, type Schedule, matchesStatusFilter, STATUS_FILTER_LABELS, type ChannelStatusFilter, type ChannelCapacity, type ProviderDetail } from './providers/types'

/** 「领取闲时额度」的悬停说明(不占版面)。 */
const ZCODE_OFFPEAK_NOTE = '周末窗口（周五 23:00–周一 09:00）GLM-5.4 1 亿 tokens；GLM-5.3-Flash 活动已结束'

const ACTIVITY_SCHEDULES: Record<string, ComponentProps<typeof ActivitySchedule>> = {
  zcode: { path: '/api/settings/zcode-claim', label: 'ZCode 自动领取', describe: () => '适用于活跃的国内 ZCode 订阅。' },
  'minimax-code': { path: '/api/settings/minimax-checkin', label: 'MiniMax 自动签到' },
  workbuddy: {
    path: WORKBUDDY_SCHEDULE_PATH,
    label: 'WorkBuddy 自动签到与领奖',
    describe: (schedule, last) => workbuddyPlanText(schedule, last as WorkbuddyLastRuns),
  },
  qoder: {
    path: '/api/settings/qoder-activities',
    label: 'Qoder 自动领取',
    describe: ({ hour, minute }) => {
      const at = hour * 3600 + minute * 60
      return `每日领取 ${hhmm(at)} / ${hhmm(at + 12 * 3600)} · 续期 ${hhmm(at + 13 * 3600)}`
    },
  },
}

type Dialog =
  | { kind: 'picker' | 'settings' | 'tools' | 'model-groups' | 'activity' }
  | { kind: 'account'; def: BuiltinDef }
  | { kind: 'form'; def: BuiltinDef | null; batch: boolean; editing: ProviderDetail | null }
  | { kind: 'login'; def: BuiltinDef }
  | { kind: 'detail'; id: string }
  | { kind: 'import' }

export default function Providers() {
  const qc = useQueryClient()
  const routing = useQuery({
    queryKey: ['routing-pref'],
    queryFn: async () => readData<{ prefer_free_quota: boolean; affinity_mode?: string }>('/api/settings/routing'),
  })
  const setPreferFree = useMutation({
    mutationFn: async (body: { prefer_free_quota: boolean; affinity_mode?: string }) => {
      const r = await api('POST', '/api/settings/routing', body)
      if (!r.ok) throw new Error(errMsg(r))
    },
    onError: (error) => sonnerToast.error(error.message),
    onSuccess: () => qc.invalidateQueries({ queryKey: ['routing-pref'] }),
  })
  const [dialog, setDialog] = useState<Dialog | null>(null)
  const [selected, setSelected] = useState<Set<string>>(new Set())
  const [testing, setTesting] = useState<string | null>(null)
  const [claiming, setClaiming] = useState<Set<string>>(new Set())
  const [claimingAll, setClaimingAll] = useState(false)
  const { list, capacity, allRows, capMap, counts } = useChannels()
  const [params, setParams] = useSearchParams()
  const [search, setSearch] = useState('')
  const [type, setType] = useState('')
  const [health, setHealth] = useState<ChannelStatusFilter>('all')
  const [order, setOrder] = useState('default')
  const [filter, setFilter] = useState<Schedule | 'all'>('all')
  const term = search.trim().toLowerCase()
  const rows = allRows.filter(p =>
    (filter === 'all' || schedule(p, capMap.get(p.id)).state === filter) &&
    (!type || typeLabel(p) === type) && matchesStatusFilter(p, health) &&
    (!term || [p.name, p.note, typeLabel(p), p.channel_kind, p.provider_type, ...(p.models ?? []), ...Object.keys(p.model_mapping ?? {})]
      .some(v => v?.toLowerCase().includes(term))))
  const score = (p: ProviderDetail) => {
    const c = capMap.get(p.id)
    if (order === 'quota') return balance(c).ratio ?? Infinity
    if (order === 'priority') return -p.priority
    return c?.usage_updated_at ? -(order === 'today' ? c.used_today : c.used_month) : Infinity
  }
  if (order !== 'default') rows.sort((a,b) => score(a) - score(b))
  const sync = useMutation({
    mutationFn: async () => {
      const r = await api<{ items: ChannelCapacity[] }>('POST', '/api/channels/capacity')
      if (!r.ok) throw new Error(errMsg(r))
      return r.data.items
    },
    onSuccess: async items => {
      await qc.cancelQueries({ queryKey: ['channel-capacity'] })
      qc.setQueryData(['channel-capacity'], items)
      void list.refetch()
      sonnerToast.success('已汇总所有渠道的本地用量')
    },
    onError: error => sonnerToast.error(error.message),
  })
  // 被删掉的渠道不再留在多选集合里(rows 每次渲染都是新数组,以 list.data 为准)
  useEffect(() => {
    setSelected((prev) => {
      const ids = new Set(allRows.map((r) => r.id))
      const next = new Set([...prev].filter((id) => ids.has(id)))
      return next.size === prev.size ? prev : next
    })
  }, [list.data])
  const invalidate = () => {
    void qc.invalidateQueries({ queryKey: ['channels'] })
    void qc.invalidateQueries({ queryKey: ['channel-capacity'] })
    // 「模型」页的渠道缓存
    void qc.invalidateQueries({ queryKey: ['providers'] })
  }

  // ---- 多选批量 ----
  const toggleOne = (id: string) => setSelected((prev) => {
    const next = new Set(prev)
    if (next.has(id)) next.delete(id)
    else next.add(id)
    return next
  })
  // 本区块全选 / 取消全选(只动本区块的行)
  const toggleAll = (items: ProviderDetail[]) => setSelected((prev) => {
    const next = new Set(prev)
    const all = items.every((p) => prev.has(p.id))
    for (const p of items) all ? next.delete(p.id) : next.add(p.id)
    return next
  })
  const bulk = useMutation({
    mutationFn: async (p: { action: 'enable' | 'disable' | 'delete' | 'clear_cooldown' | 'reset_state'; ids: string[] }) => {
      let succeeded = 0
      for (let i = 0; i < p.ids.length; i += 200) {
        const r = await api<{ succeeded: number }>('POST', '/api/providers/bulk', { action: p.action, ids: p.ids.slice(i, i + 200) })
        if (!r.ok) throw new Error(`已成功 ${succeeded} 项，${errMsg(r)}`)
        succeeded += r.data.succeeded
      }
      return succeeded
    },
    onSuccess: (count, p) => {
      if (count === p.ids.length) sonnerToast.success(`已完成 ${count} 项`)
      else sonnerToast.warning(`成功 ${count} 项，失败 ${p.ids.length - count} 项`)
    },
    onError: (error) => sonnerToast.error(error.message),
    onSettled: () => { setSelected(new Set()); invalidate() },
  })
  const selIds = [...selected]
  const bulkBtn = (action: 'enable' | 'disable' | 'delete' | 'clear_cooldown' | 'reset_state', label: string, variant?: 'default' | 'destructive') => (
    <Button size="sm" variant={variant ?? 'outline'} disabled={selected.size === 0 || bulk.isPending}
      onClick={() => { if (action !== 'delete' || confirm(`确定删除所选 ${selected.size} 个渠道吗?(不可恢复)`)) bulk.mutate({ action, ids: selIds }) }}>
      {label}
    </Button>
  )

  // ---- 导出(全部渠道;文件含明文凭证) ----
  const doExport = async () => {
    const r = await api<{ providers: unknown[] }>('GET', '/api/providers/export')
    if (!r.ok || !Array.isArray(r.data.providers)) {
      sonnerToast.error('导出失败，' + errMsg(r))
      return
    }
    const blob = new Blob([JSON.stringify(r.data)], { type: 'application/json' })
    const a = document.createElement('a')
    a.href = URL.createObjectURL(blob)
    a.download = `aikun-channels-${new Date().toISOString().slice(0, 10)}.json`
    a.click()
    URL.revokeObjectURL(a.href)
    sonnerToast.success(`已导出 ${r.data.providers.length} 条渠道，请妥善保管含凭证的文件`)
  }

  // ---- ZCode 领取闲时额度 ----
  const doClaim = async (id: string, name: string) => {
    setClaiming((prev) => new Set(prev).add(id))
    const r = await api<{ claimed: string[]; skipped: string[]; problems: string[] }>('POST', `/api/providers/${id}/zcode/claim`)
      .finally(() => setClaiming((prev) => {
        const next = new Set(prev)
        next.delete(id)
        return next
      }))
    if (!r.ok) {
      sonnerToast.error(`${name} 领取失败:${errMsg(r)}`)
      return
    }
    if (r.data.problems.length > 0) sonnerToast.warning(`${name} 领取存在问题:${r.data.problems.join(';')}`)
    const parts: string[] = []
    if (r.data.claimed.length > 0) parts.push(`已领取 ${r.data.claimed.join('、')}`)
    if (r.data.skipped.length > 0) parts.push(`已持有 ${r.data.skipped.join('、')}`)
    if (parts.length > 0) sonnerToast.success(`${name}:${parts.join(' · ')}`)
    else if (r.data.problems.length === 0) sonnerToast.info(`${name}:当前没有可领的额度`)
    refreshAccountViews(qc, id)
  }
  const claimAll = async () => {
    const targets = chosen.filter(p => sectionOf(p) === 'zcode-cn')
    if (targets.length === 0) return sonnerToast.info('没有可领取的国内 ZCode 订阅渠道')
    sonnerToast.info(`开始领取 ${targets.length} 个渠道的免费额度…`)
    setClaimingAll(true)
    try {
      for (const p of targets) await doClaim(p.id, p.name)
    } finally {
      invalidate()
      setClaimingAll(false)
    }
  }

  // ---- 组优先级:整体平移,组内相对顺序保持 ----
  const setGroupPriority = async (label: string, items: ProviderDetail[]) => {
    const maxPrio = Math.max(...items.map((p) => p.priority), 0)
    const input = prompt(`设置 ${label} 的优先级（当前最高 ${maxPrio}，组内相对顺序保持）`, String(maxPrio))
    const parsed = parseInt(input ?? '', 10)
    if (Number.isNaN(parsed)) return
    const target = Math.min(100, Math.max(0, parsed))
    let failed = 0
    for (const p of items) {
      const rel = maxPrio === 0 ? 0 : p.priority - maxPrio
      // 接口范围 0..=100,越界会被校验层拒掉
      const np = Math.min(100, Math.max(0, target + rel))
      if (np === p.priority) continue
      const r = await api('PATCH', `/api/providers/${p.id}`, { priority: np })
      if (!r.ok) failed++
    }
    if (failed === 0) sonnerToast.success(`${label} 优先级已更新`)
    else sonnerToast.warning(`${label} 优先级更新:${failed} 个失败`)
    invalidate()
  }

  // 详情中的维护操作
  const toggle = useMutation({
    mutationFn: async (p: ProviderDetail) => ({ r: await api('PATCH', `/api/providers/${p.id}`, { is_active: !p.is_active }), active: !p.is_active }),
    onSuccess: ({ r, active }) => {
      if (r.ok) { sonnerToast.success(active ? '渠道已启用' : '渠道已禁用'); invalidate() } else sonnerToast.error(errMsg(r))
    },
  })
  const duplicate = useMutation({
    mutationFn: async (id: string) => await api<{ name?: string }>('POST', `/api/providers/${id}/duplicates`),
    onSuccess: (r) => {
      if (r.ok) { sonnerToast.success(`已创建副本: ${r.data.name || '新渠道'}`); invalidate() } else sonnerToast.error('复制失败: ' + errMsg(r))
    },
  })
  const del = useMutation({
    mutationFn: async (id: string) => await api('DELETE', `/api/providers/${id}`),
    onSuccess: (r) => {
      if (r.ok) { sonnerToast.success('渠道已删除'); close(); invalidate() } else sonnerToast.error(errMsg(r))
    },
  })
  // 行内删除(所有类型共用):确认文案点名渠道;在途时该行按钮禁用,防重复点击
  const onDelete = (p: ProviderDetail) => {
    if (confirm(`确定删除渠道「${p.name}」吗？删除后不可恢复。`)) del.mutate(p.id)
  }
  const deleteBtn = (p: ProviderDetail) => (
    <Button size="sm" variant="destructive" disabled={del.isPending && del.variables === p.id} onClick={() => onDelete(p)}>
      {del.isPending && del.variables === p.id ? '删除中…' : '删除'}
    </Button>
  )
  const test = async (id: string) => {
    setTesting(id)
    try {
      const r = await api<{ status?: string; message?: string }>('POST', `/api/providers/${id}/tests`)
      if (r.ok) { if (r.data.status === 'healthy') sonnerToast.success(r.data.message || '测试完成'); else sonnerToast(r.data.message || '测试完成') }
      else sonnerToast.error('测试失败: ' + errMsg(r))
      invalidate()
    } finally {
      setTesting(null)
    }
  }
  const openEdit = async (p: ProviderDetail) => {
    const r = await api<ProviderDetail>('GET', `/api/providers/${p.id}`)
    if (!r.ok) return sonnerToast.error(errMsg(r) || '加载渠道详情失败')
    setDialog({ kind: 'form', def: builtinDefFor(r.data), batch: false, editing: r.data })
  }

  const management = (p: ProviderDetail) => <>
    <div className="flex flex-wrap gap-2">
      <Button size="sm" onClick={() => void openEdit(p)}>编辑配置</Button>
      <Button size="sm" variant="outline" disabled={!!testing} onClick={() => void test(p.id)}>{testing ? '测试中…' : '测试连接'}</Button>
      <Button size="sm" variant="outline" disabled={toggle.isPending} onClick={() => toggle.mutate(p)}>{p.is_active ? '停用' : '启用'}</Button>
      {['custom','deepseek'].includes(sectionOf(p)) && <Button size="sm" variant="outline" disabled={duplicate.isPending} onClick={() => duplicate.mutate(p.id)}>复制</Button>}
      <div className="ml-auto">{deleteBtn(p)}</div>
    </div>
    {p.channel_kind && ACTIVITY_SCHEDULES[p.channel_kind] &&
      (p.channel_kind !== 'zcode' || sectionOf(p) === 'zcode-cn') &&
      <ActivitySchedule key={p.channel_kind} {...ACTIVITY_SCHEDULES[p.channel_kind]} />}

  </>

  const onPick = (pick: AddPick) => setDialog(
    pick.kind === 'account'
      ? { kind: 'account', def: pick.def }
      : { kind: 'form', def: pick.def, batch: pick.batch, editing: null },
  )
  const close = () => setDialog(null)
  useEffect(() => {
    const id = params.get('channel')
    if (!id || !list.data) return
    if (list.data.some(p => p.id === id)) setDialog({ kind:'detail', id })
    else sonnerToast.error('未找到该渠道')
    setParams({}, { replace:true })
  }, [params, list.data, setParams])
  const detailTarget = dialog?.kind === 'detail' ? allRows.find(r => r.id === dialog.id) : undefined
  const chosen = allRows.filter(p => selected.has(p.id))
  const hidden = chosen.length - rows.filter(p => selected.has(p.id)).length
  const options = { all: '全部渠道', ...scheduleLabels }
  const selectClass = 'h-9 rounded-lg border bg-white px-2 text-[13px] text-slate-600'
  if (!list.data && list.error) return <QueryFailure query={list} />

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-center justify-between gap-4">
        <div><h2 className="page-title">渠道管理</h2>
          <p className="mt-1.5 text-[13px] text-slate-500">共 {allRows.length} 个渠道 · {new Set(allRows.map(typeLabel)).size} 种接入类型</p>
        </div>
        <div className="channel-tools flex flex-wrap items-center gap-2">
          <Button variant="outline" aria-label="导入与导出" title="导入与导出" onClick={() => setDialog({kind:'tools'})}><Ellipsis size={16}/></Button>
          <Button variant="outline" onClick={() => setDialog({kind:'settings'})}><SlidersHorizontal size={15}/>调度策略</Button>
          <Button variant="outline" onClick={() => setDialog({kind:'activity'})}><CalendarClock size={15}/>自动签到</Button>
          <Button variant="outline" title="重新汇总所有渠道的本地用量，更新订阅额度请进入渠道详情" disabled={sync.isPending} onClick={() => sync.mutate()}><RefreshCw size={15} className={sync.isPending ? 'animate-spin' : ''}/>同步用量</Button>
          <Button onClick={() => setDialog({kind:'picker'})}><Plus size={16}/>添加渠道</Button>
        </div>
      </div>
      <QueryFailure query={list}/><QueryFailure query={capacity}/>
      <div className="surface overflow-hidden">
        <div className="flex gap-4 overflow-x-auto border-b px-4 sm:gap-6 sm:px-5">
          {(Object.keys(options) as (keyof typeof options)[]).map(k => (
            <button key={k} aria-pressed={filter === k} onClick={() => setFilter(k)}
              className="flex shrink-0 items-center gap-2 border-b-2 border-transparent py-4 text-sm font-medium text-slate-500 aria-pressed:border-indigo-600 aria-pressed:text-indigo-700">
              {options[k]}<span className={'rounded-md px-1.5 text-xs leading-5 ' + (filter === k ? 'bg-indigo-50' : 'bg-slate-100')}>{k === 'all' ? allRows.length : counts[k]}</span>
            </button>))}
        </div>
        <div className="channel-filters flex flex-wrap gap-2.5 p-4 sm:px-5">
          <label className="flex h-9 min-w-44 flex-1 items-center gap-2 rounded-lg border px-3 sm:max-w-sm">
            <Search size={16} className="text-slate-400"/><input type="search" className="min-w-0 flex-1 text-[13px] outline-none" placeholder="搜索渠道、备注或模型" aria-label="搜索渠道" value={search} onChange={e => setSearch(e.target.value)}/>
          </label>
          <select className={selectClass} aria-label="接入类型" value={type} onChange={e => setType(e.target.value)}>
            <option value="">全部类型</option>{[...new Set(allRows.map(typeLabel))].map(t => <option key={t}>{t}</option>)}
          </select>
          <select className={selectClass} aria-label="健康筛选" value={health} onChange={e => setHealth(e.target.value as ChannelStatusFilter)}>
            {(Object.keys(STATUS_FILTER_LABELS) as ChannelStatusFilter[]).filter(k => k !== 'cooling').map(k => <option key={k} value={k}>{k === 'all' ? '健康与启停' : STATUS_FILTER_LABELS[k]}</option>)}
          </select>
          <select className={selectClass + ' sm:ml-auto'} aria-label="排序" value={order} onChange={e => setOrder(e.target.value)}>
            <option value="default">默认排序</option><option value="quota">剩余比例从低到高</option><option value="today">今日用量从高到低</option><option value="month">本月用量从高到低</option><option value="priority">优先级从高到低</option>
          </select>
        </div>
        {selected.size > 0 && <div className="flex flex-wrap items-center gap-2 bg-indigo-50 px-4 py-3 text-sm">
          已选 {selected.size} 项 {hidden > 0 && ('（含隐藏的 ' + hidden + ' 项）')}
          {bulkBtn('enable','启用')}{bulkBtn('disable','停用')}{bulkBtn('clear_cooldown','清除冷却')}{bulkBtn('reset_state','重置状态')}
          <Button variant="outline" size="sm" onClick={() => void setGroupPriority('所选渠道',chosen)}>调整优先级</Button>
          {chosen.length > 0 && chosen.every(p => sectionOf(p) === 'zcode-cn') && <Button size="sm" variant="outline" title={ZCODE_OFFPEAK_NOTE} disabled={claimingAll} onClick={() => void claimAll()}>领取闲时额度</Button>}
          {bulkBtn('delete','删除','destructive')}
          <Button variant="ghost" size="sm" onClick={() => setSelected(new Set())}>取消选择</Button>
        </div>}
        {rows.length ? <ChannelTable rows={rows} capMap={capMap} selection={{selected, toggleOne, toggleAll}} onDetail={p => setDialog({kind:'detail',id:p.id})}/> :
          <p className="p-12 text-center text-sm text-slate-500">{list.isLoading ? '正在读取渠道…' : allRows.length ? '没有匹配的渠道' : '点击「添加渠道」接入第一个订阅'}</p>}
        <div className="subtle border-t px-5 py-3">显示 {rows.length} 项 · 多个额度窗口取剩余比例最低的一项。用量按 UTC 统计，列表每 15 秒更新。</div>
      </div>
      {dialog?.kind === 'settings' && <Dialog open onOpenChange={close}><DialogContent title="调度策略" description="设置对全部渠道生效，修改后自动保存。">
        <div className="space-y-4">
          <QueryFailure query={routing}/>
          <label className="flex items-center gap-1.5 text-sm text-muted-foreground" title="开启后对高剩余积分的订阅渠道给予更强评分加成">
            <input
              type="checkbox"
              disabled={!routing.data || setPreferFree.isPending}
              checked={routing.data?.prefer_free_quota ?? false}
              onChange={(e) => setPreferFree.mutate({ prefer_free_quota: e.target.checked, affinity_mode: routing.data?.affinity_mode ?? 'soft' })}
              className="size-3.5"
            />
            免费额度优先
          </label>
          <select
            className="h-7 rounded border bg-background px-1.5 text-xs"
            aria-label="渠道亲和模式" disabled={!routing.data || setPreferFree.isPending}
            value={routing.data?.affinity_mode ?? 'soft'}
            onChange={(e) => setPreferFree.mutate({ prefer_free_quota: routing.data?.prefer_free_quota ?? false, affinity_mode: e.target.value })}
            title="亲和模式：soft 容量过低时降级；hard 可用时始终复用；none 不钉"
          >
            <option value="soft">优先复用，低额度时切换</option>
            <option value="hard">固定可用渠道</option>
            <option value="none">每次重新调度</option>
          </select>
          <div className="border-t pt-4">
            <Button variant="outline" onClick={() => setDialog({ kind: 'model-groups' })}>管理模型组</Button>
          </div>
        </div>
      </DialogContent></Dialog>}
      {dialog?.kind === 'model-groups' && <ModelGroupsDialog onClose={close} />}
      {dialog?.kind === 'activity' && (
        <Dialog open onOpenChange={close}>
          <DialogContent title="自动签到" description="各计划应用于对应渠道类型。任务在设定时间之后随机延迟，填写 0 可关闭抖动。">
            <div className="space-y-3">
              {Object.values(ACTIVITY_SCHEDULES).map(schedule => <ActivitySchedule key={schedule.path} {...schedule} />)}
            </div>
          </DialogContent>
        </Dialog>
      )}
      {dialog?.kind === 'tools' && <Dialog open onOpenChange={close}><DialogContent title="导入与导出" description="导出文件包含所有渠道的明文凭证，请妥善保管。">
        <div className="flex gap-2"><Button onClick={() => setDialog({kind:'import'})}>导入渠道</Button><Button variant="outline" onClick={() => void doExport()}>导出全部渠道</Button></div>
      </DialogContent></Dialog>}
      {dialog?.kind === 'picker' && <AddChannelDialog onPick={onPick} onClose={close} />}
      {dialog?.kind === 'account' && (
        <AccountBatchDialog
          def={dialog.def}
          onOpenChange={(v) => { if (!v) close() }}
          onOnlineLogin={() => setDialog({ kind: 'login', def: dialog.def })}
        />
      )}
      {dialog?.kind === 'form' && (
        <ChannelFormDialog
          def={dialog.def}
          batch={dialog.batch}
          editing={dialog.editing}
          onOpenChange={(v) => { if (!v) close() }}
        />
      )}
      {dialog?.kind === 'login' && <OnlineLoginDialog def={dialog.def} onClose={close} onDone={invalidate} />}
      {detailTarget && (
        <ChannelDetailDialog key={detailTarget.id} cap={capMap.get(detailTarget.id)} management={management(detailTarget)} target={detailTarget} onClose={close} onDone={invalidate} onClaim={doClaim} claiming={claiming} />
      )}
      {dialog?.kind === 'import' && <ImportDialog onClose={close} onDone={invalidate} />}
    </div>
  )
}
