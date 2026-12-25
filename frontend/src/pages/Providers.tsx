// 渠道管理(单页,按类型分区块):内置应用(ZCode 国内 / MiniMax Code 国内 /
// Kimi Code 国内 / Grok Build / DeepSeek)各自一个配置点,其余渠道走通用表单
// (原「反代应用」页已并入——账号信息、额度领取、签到、批量启停删、导入导出都在这里)。
import { useEffect, useState } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { api, errMsg, type Page } from '@/lib/api'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Card, CardContent } from '@/components/ui/card'
import { sonnerToast } from '@/lib/toast'
import { ChannelTable } from './providers/ChannelTable'
import { ChannelFormDialog } from './providers/ChannelFormDialog'
import { AccountBatchDialog } from './providers/AccountBatchDialog'
import { AddChannelDialog, type AddPick } from './providers/AddChannelDialog'
import { OnlineLoginDialog } from './providers/OnlineLoginDialog'
import { ChannelDetailDialog } from './providers/ChannelDetailDialog'
import { ImportDialog } from './providers/ImportDialog'
import {
  DEEPSEEK, GROK_BUILD, KIMI_CN, MINIMAX_CN, QODER_CN, WORKBUDDY_CN, ZCODE_CN,
  builtinDefFor, sectionOf, type BuiltinDef, type SectionId,
} from './providers/registry'
import { ActivitySchedule } from './providers/ActivitySchedule'
import { WORKBUDDY_SCHEDULE_PATH, workbuddyPlanText, type WorkbuddyLastRuns } from './providers/workbuddySchedule'
import { coolingDown, matchesStatusFilter, STATUS_FILTER_LABELS, type ChannelStatusFilter, type ProviderDetail } from './providers/types'

/** 接口单页上限 200;超出部分不显示(页面顶部有提示)。 */
const PAGE_SIZE = 200
/** 「领取闲时额度」的悬停说明(不占版面)。 */
const ZCODE_OFFPEAK_NOTE = '周末窗口（周五 23:00–周一 09:00）GLM-5.4 1 亿 tokens；GLM-5.3-Flash 活动已结束。每天 07:10 自动领取官方投放'

type Dialog =
  | { kind: 'picker' }
  | { kind: 'account'; def: BuiltinDef }
  | { kind: 'form'; def: BuiltinDef | null; batch: boolean; editing: ProviderDetail | null }
  | { kind: 'login'; def: BuiltinDef }
  | { kind: 'detail'; id: string }
  | { kind: 'import' }

export default function Providers() {
  const qc = useQueryClient()
  const routing = useQuery({
    queryKey: ['routing-pref'],
    queryFn: async () => (await api<{ prefer_free_quota: boolean; affinity_mode?: string }>('GET', '/api/settings/routing')).data,
  })
  const setPreferFree = useMutation({
    mutationFn: async (body: { prefer_free_quota: boolean; affinity_mode?: string }) => {
      await api('POST', '/api/settings/routing', body)
    },
    onSuccess: () => qc.invalidateQueries({ queryKey: ['routing-pref'] }),
  })
  const [dialog, setDialog] = useState<Dialog | null>(null)
  const [selected, setSelected] = useState<Set<string>>(new Set())
  const [testing, setTesting] = useState<string | null>(null)
  const [claiming, setClaiming] = useState<Set<string>>(new Set())
  const [claimingAll, setClaimingAll] = useState(false)
  const [statusFilter, setStatusFilter] = useState<ChannelStatusFilter>('all')

  const list = useQuery({
    queryKey: ['channels'],
    queryFn: async () => {
      const r = await api<Page<ProviderDetail>>('GET', `/api/providers?limit=${PAGE_SIZE}`)
      return r.ok ? r.data : { items: [], total: 0 }
    },
    // 健康探测/自动禁用恢复/冷却到期都是后台异步变化,列表定时刷新
    refetchInterval: 15_000,
  })
  const allRows = list.data?.items ?? []
  // 状态筛选(客户端过滤):按「启用/禁用/冷却/健康/降级/故障/未测」筛选,
  // 各区块只统计命中项;多选集合不因筛选丢失。
  const rows = statusFilter === 'all' ? allRows : allRows.filter((p) => matchesStatusFilter(p, statusFilter))
  // 被删掉的渠道不再留在多选集合里(rows 每次渲染都是新数组,以 list.data 为准)
  useEffect(() => {
    setSelected((prev) => {
      const next = new Set([...prev].filter((id) => allRows.some((r) => r.id === id)))
      return next.size === prev.size ? prev : next
    })
  }, [list.data])
  const invalidate = () => {
    void qc.invalidateQueries({ queryKey: ['channels'] })
    // 「模型」页的渠道缓存
    void qc.invalidateQueries({ queryKey: ['providers'] })
  }

  const groups: Record<SectionId, ProviderDetail[]> = {
    'zcode-cn': [], 'minimax-code-cn': [], 'kimi-code-cn': [], workbuddy: [], qoder: [], 'grok-build': [], deepseek: [], other: [], custom: [],
  }
  for (const p of rows) groups[sectionOf(p)].push(p)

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
    mutationFn: async (p: { action: 'enable' | 'disable' | 'delete' | 'clear_cooldown' | 'reset_state'; ids: string[] }) =>
      await api<{ requested?: number; succeeded?: number; failed?: { code: string; message?: string }[] }>('POST', '/api/providers/bulk', p),
    onSuccess: (r) => {
      if (r.ok) {
        sonnerToast.success(`批量操作完成:成功 ${r.data.succeeded ?? 0}/${r.data.requested ?? 0}`)
        setSelected(new Set())
        invalidate()
      } else sonnerToast.error(errMsg(r))
    },
  })
  const selIds = [...selected]
  const bulkBtn = (action: 'enable' | 'disable' | 'delete' | 'clear_cooldown' | 'reset_state', label: string, variant?: 'default' | 'destructive') => (
    <Button size="sm" variant={variant ?? 'outline'} disabled={selected.size === 0 || bulk.isPending}
      onClick={() => { if (action !== 'delete' || confirm(`确定删除所选 ${selected.size} 个渠道吗?(不可恢复)`)) bulk.mutate({ action, ids: selIds }) }}>
      {label}{selected.size > 0 ? `(${selected.size})` : ''}
    </Button>
  )

  // ---- 导出(全部渠道;文件含明文凭证) ----
  const doExport = async () => {
    const r = await fetch('/api/providers/export', { headers: { Authorization: `Bearer ${localStorage.getItem('token') ?? ''}` } })
    if (!r.ok) {
      sonnerToast.error('导出失败')
      return
    }
    const blob = await r.blob()
    const a = document.createElement('a')
    a.href = URL.createObjectURL(blob)
    a.download = `aikun-channels-${new Date().toISOString().slice(0, 10)}.json`
    a.click()
    URL.revokeObjectURL(a.href)
    sonnerToast.success('已导出(⚠ 文件含明文凭证,仅可信环境存储)')
  }

  // ---- ZCode 领取闲时额度 ----
  const doClaim = async (id: string, name: string) => {
    setClaiming((prev) => new Set(prev).add(id))
    const r = await api<{ claimed: string[]; skipped: string[]; problems: string[] }>('POST', `/api/providers/${id}/zcode/claim`)
    setClaiming((prev) => {
      const next = new Set(prev)
      next.delete(id)
      return next
    })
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
    invalidate()
  }
  const claimAll = async () => {
    const targets = groups['zcode-cn'].filter((p) => p.channel_kind === 'zcode')
    if (targets.length === 0) return sonnerToast.info('没有可领取的国内 ZCode 订阅渠道')
    sonnerToast.info(`开始领取 ${targets.length} 个渠道的免费额度…`)
    setClaimingAll(true)
    try {
      for (const p of targets) await doClaim(p.id, p.name)
    } finally {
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

  // ---- 自定义 / DeepSeek 的逐行操作 ----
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
      if (r.ok) { sonnerToast.success('渠道已删除'); invalidate() } else sonnerToast.error(errMsg(r))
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

  // 反代类账号:行操作留详情 / 编辑 / 删除(启停走多选批量,测试与领取在详情窗)
  const accountActions = (p: ProviderDetail) => (<>
    <Button size="sm" variant="outline" onClick={() => setDialog({ kind: 'detail', id: p.id })}>详情</Button>
    <Button size="sm" variant="outline" onClick={() => void openEdit(p)}>编辑</Button>
    {deleteBtn(p)}
  </>)
  const standardActions = (p: ProviderDetail) => (<>
    <Button size="sm" variant="outline" onClick={() => setDialog({ kind: 'detail', id: p.id })}>详情</Button>
    <Button size="sm" variant="outline" onClick={() => void openEdit(p)}>编辑</Button>
    <Button size="sm" variant="outline" onClick={() => duplicate.mutate(p.id)}>复制</Button>
    <Button size="sm" variant="outline" disabled={testing === p.id} onClick={() => void test(p.id)}>{testing === p.id ? '…' : '测试'}</Button>
    <Button size="sm" variant={p.is_active ? 'outline' : 'default'} onClick={() => toggle.mutate(p)}>{p.is_active ? '禁用' : '启用'}</Button>
    {deleteBtn(p)}
  </>)

  const onPick = (pick: AddPick) => setDialog(
    pick.kind === 'account'
      ? { kind: 'account', def: pick.def }
      : { kind: 'form', def: pick.def, batch: pick.batch, editing: null },
  )
  const close = () => setDialog(null)
  // 详情跟随列表刷新(「获取模型」写回后模型列表即时更新)
  const detailTarget = dialog?.kind === 'detail' ? rows.find((r) => r.id === dialog.id) ?? null : null
  const loading = list.isLoading

  return (
    <div className="space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="flex items-center gap-3">
          <h2 className="text-xl font-bold">渠道管理</h2>
          <label className="flex items-center gap-1.5 text-sm text-muted-foreground" title="开启后对高剩余积分的订阅渠道给予更强评分加成">
            <input
              type="checkbox"
              checked={routing.data?.prefer_free_quota ?? false}
              onChange={(e) => setPreferFree.mutate({ prefer_free_quota: e.target.checked, affinity_mode: routing.data?.affinity_mode ?? 'soft' })}
              className="size-3.5"
            />
            免费额度优先
          </label>
          <select
            className="h-7 rounded border bg-background px-1.5 text-xs"
            value={routing.data?.affinity_mode ?? 'soft'}
            onChange={(e) => setPreferFree.mutate({ prefer_free_quota: routing.data?.prefer_free_quota ?? false, affinity_mode: e.target.value })}
            title="亲和模式：soft 容量过低时降级；hard 永不降级；none 不钉"
          >
            <option value="soft">亲和 soft</option>
            <option value="hard">亲和 hard</option>
            <option value="none">无亲和</option>
          </select>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <select
            aria-label="按状态筛选"
            value={statusFilter}
            onChange={(e) => setStatusFilter(e.target.value as ChannelStatusFilter)}
            className="h-9 rounded-md border border-border bg-card px-2 text-sm shadow-sm focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary/40"
          >
            {(Object.keys(STATUS_FILTER_LABELS) as ChannelStatusFilter[]).map((k) => (
              <option key={k} value={k}>{STATUS_FILTER_LABELS[k]}</option>
            ))}
          </select>
          <Button variant="outline" onClick={() => void doExport()}>导出</Button>
          <Button variant="outline" onClick={() => setDialog({ kind: 'import' })}>导入</Button>
          <Button onClick={() => setDialog({ kind: 'picker' })}>+ 添加渠道</Button>
        </div>
      </div>

      {(list.data?.total ?? 0) > allRows.length && (
        <p className="text-xs text-amber-600">共 {list.data?.total} 条渠道,当前只显示前 {allRows.length} 条。</p>
      )}
      {statusFilter !== 'all' && (
        <p className="text-xs text-muted-foreground">{STATUS_FILTER_LABELS[statusFilter]} · {rows.length}/{allRows.length}</p>
      )}

      {selected.size > 0 && (
        <Card>
          <CardContent className="flex flex-wrap items-center gap-2 p-3">
            <span className="text-sm text-muted-foreground">已选 {selected.size} 项:</span>
            {bulkBtn('enable', '启用')}
            {bulkBtn('disable', '禁用')}
            {bulkBtn('clear_cooldown', '清除冷却')}
            {bulkBtn('reset_state', '重置状态')}
            {bulkBtn('delete', '删除', 'destructive')}
            <Button size="sm" variant="ghost" onClick={() => setSelected(new Set())}>取消选择</Button>
          </CardContent>
        </Card>
      )}

      <Section
        title={ZCODE_CN.label} rows={groups['zcode-cn']} unit="账号"
        toolbar={<>
          <Button variant="outline" onClick={() => setDialog({ kind: 'login', def: ZCODE_CN })}>在线登录</Button>
          <Button onClick={() => setDialog({ kind: 'account', def: ZCODE_CN })}>添加账号</Button>
          <Button variant="outline" disabled={claimingAll || claiming.size > 0} onClick={() => void claimAll()} title={ZCODE_OFFPEAK_NOTE}>领取闲时额度</Button>
          <Button variant="outline" onClick={() => void setGroupPriority(ZCODE_CN.label, groups['zcode-cn'])}>统一优先级</Button>
        </>}
      >
        <ChannelTable rows={groups['zcode-cn']} selected={selected} onToggle={toggleOne} onToggleAll={toggleAll} actions={accountActions} emptyText={loading ? '加载中...' : '暂无账号,点「在线登录」接入'} />
      </Section>

      <Section
        title={MINIMAX_CN.label} rows={groups['minimax-code-cn']} unit="账号"
        toolbar={<>
          <Button variant="outline" onClick={() => setDialog({ kind: 'login', def: MINIMAX_CN })}>在线登录</Button>
          <Button onClick={() => setDialog({ kind: 'account', def: MINIMAX_CN })}>添加账号</Button>
          <Button variant="outline" onClick={() => void setGroupPriority(MINIMAX_CN.label, groups['minimax-code-cn'])}>统一优先级</Button>
        </>}
      >
        <div className="px-4 pt-3"><ActivitySchedule path="/api/settings/minimax-checkin" label="自动签到" timed /></div>
        <ChannelTable rows={groups['minimax-code-cn']} selected={selected} onToggle={toggleOne} onToggleAll={toggleAll} actions={accountActions} emptyText={loading ? '加载中...' : '暂无账号,点「在线登录」接入'} />
      </Section>

      <Section
        title={WORKBUDDY_CN.label} rows={groups.workbuddy} unit="账号"
        toolbar={<>
          <Button variant="outline" onClick={() => setDialog({ kind: 'login', def: WORKBUDDY_CN })}>在线登录</Button>
          <Button onClick={() => setDialog({ kind: 'account', def: WORKBUDDY_CN })}>添加账号</Button>
          <Button variant="outline" onClick={() => void setGroupPriority(WORKBUDDY_CN.label, groups.workbuddy)}>统一优先级</Button>
        </>}
      >
        <div className="px-4 pt-3">
          <ActivitySchedule
            path={WORKBUDDY_SCHEDULE_PATH}
            label="自动领取"
            timed
            describe={(s, last) => workbuddyPlanText(s, last as WorkbuddyLastRuns)}
          />
        </div>
        <ChannelTable rows={groups.workbuddy} selected={selected} onToggle={toggleOne} onToggleAll={toggleAll} actions={accountActions} emptyText={loading ? '加载中...' : '暂无账号,点「在线登录」接入'} />
      </Section>

      <Section
        title={QODER_CN.label} rows={groups.qoder} unit="账号"
        toolbar={<>
          <Button variant="outline" onClick={() => setDialog({ kind: 'login', def: QODER_CN })}>在线登录</Button>
          <Button onClick={() => setDialog({ kind: 'account', def: QODER_CN })}>添加账号</Button>
          <Button variant="outline" onClick={() => void setGroupPriority(QODER_CN.label, groups.qoder)}>统一优先级</Button>
        </>}
      >
        <div className="px-4 pt-3"><ActivitySchedule path="/api/settings/qoder-activities" label="自动领取" note="每天 09:00 / 21:00 自动领取积分、兑换码与 Pro 包" /></div>
        <ChannelTable rows={groups.qoder} selected={selected} onToggle={toggleOne} onToggleAll={toggleAll} actions={accountActions} emptyText={loading ? '加载中...' : '暂无账号,点「在线登录」接入'} />
      </Section>

      <Section
        title={KIMI_CN.label} rows={groups['kimi-code-cn']} unit="账号"
        toolbar={<>
          <Button variant="outline" onClick={() => setDialog({ kind: 'login', def: KIMI_CN })}>在线登录</Button>
          <Button onClick={() => setDialog({ kind: 'account', def: KIMI_CN })}>添加账号</Button>
          <Button variant="outline" onClick={() => void setGroupPriority(KIMI_CN.label, groups['kimi-code-cn'])}>统一优先级</Button>
        </>}
      >
        <ChannelTable rows={groups['kimi-code-cn']} selected={selected} onToggle={toggleOne} onToggleAll={toggleAll} actions={accountActions} emptyText={loading ? '加载中...' : '暂无账号,点「在线登录」接入'} />
      </Section>

      <Section
        title={GROK_BUILD.label} rows={groups['grok-build']} unit="账号"
        toolbar={<>
          <Button variant="outline" onClick={() => setDialog({ kind: 'login', def: GROK_BUILD })}>在线登录</Button>
          <Button onClick={() => setDialog({ kind: 'account', def: GROK_BUILD })}>添加账号</Button>
          <Button variant="outline" onClick={() => void setGroupPriority(GROK_BUILD.label, groups['grok-build'])}>统一优先级</Button>
        </>}
      >
        <ChannelTable rows={groups['grok-build']} selected={selected} onToggle={toggleOne} onToggleAll={toggleAll} actions={accountActions} emptyText={loading ? '加载中...' : '暂无账号,点「在线登录」接入'} />
      </Section>

      <Section
        title={DEEPSEEK.label} rows={groups.deepseek} unit="渠道"
        toolbar={<Button onClick={() => setDialog({ kind: 'form', def: DEEPSEEK, batch: false, editing: null })}>添加渠道</Button>}
      >
        <ChannelTable rows={groups.deepseek} selected={selected} onToggle={toggleOne} onToggleAll={toggleAll} actions={standardActions} emptyText={loading ? '加载中...' : '暂无渠道,点「添加渠道」接入'} />
      </Section>

      {groups.other.length > 0 && (
        <Section
          title="其他内置渠道" desc="这些类型暂未开放添加入口"
          rows={groups.other} unit="渠道"
        >
          <ChannelTable rows={groups.other} selected={selected} onToggle={toggleOne} onToggleAll={toggleAll} actions={accountActions} showType />
        </Section>
      )}

      <Section
        title="自定义渠道"
        rows={groups.custom} unit="渠道"
        toolbar={<>
          <Button variant="outline" onClick={() => setDialog({ kind: 'form', def: null, batch: true, editing: null })}>批量添加</Button>
          <Button onClick={() => setDialog({ kind: 'form', def: null, batch: false, editing: null })}>+ 添加</Button>
        </>}
      >
        <ChannelTable rows={groups.custom} selected={selected} onToggle={toggleOne} onToggleAll={toggleAll} actions={standardActions} emptyText={loading ? '加载中...' : '暂无渠道,点「添加」接入'} />
      </Section>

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
        <ChannelDetailDialog target={detailTarget} onClose={close} onDone={invalidate} onClaim={doClaim} claiming={claiming} />
      )}
      {dialog?.kind === 'import' && <ImportDialog onClose={close} onDone={invalidate} />}
    </div>
  )
}

/** 一个区块:标题行(名称 / 数量 / 健康度 + 该类型自己的操作栏)+ 表格。 */
function Section({ title, desc, rows, unit, toolbar, children }: {
  title: string
  /** 只在标题本身说不清时给一句(如「暂未开放添加入口」) */
  desc?: string
  rows: ProviderDetail[]
  unit: '账号' | '渠道'
  toolbar?: React.ReactNode
  children: React.ReactNode
}) {
  const healthy = rows.filter((p) => p.health_status === 'healthy').length
  const cooling = rows.filter((p) => coolingDown(p)).length
  // 还没探测过(未知)不算故障:只有确有禁用 / 降级 / 故障的渠道时才标红
  const hasTrouble = rows.some((p) => !p.is_active || p.health_status === 'degraded' || p.health_status === 'down')
  const healthTone = healthy === rows.length ? 'success' : healthy > 0 ? 'warn' : hasTrouble ? 'destructive' : 'muted'
  return (
    <Card>
      <div className="flex flex-wrap items-center justify-between gap-3 border-b border-border px-4 py-3">
        <div className="min-w-0">
          <div className="flex flex-wrap items-center gap-2">
            <h3 className="font-semibold">{title}</h3>
            {rows.length > 0 && <Badge tone="muted">{rows.length} 个{unit}</Badge>}
            {rows.length > 0 && (
              <Badge tone={healthTone}>
                {healthy}/{rows.length} 健康
              </Badge>
            )}
            {cooling > 0 && <Badge tone="warn">{cooling} 冷却中</Badge>}
          </div>
          {desc && <p className="mt-0.5 text-xs text-muted-foreground">{desc}</p>}
        </div>
        {toolbar && <div className="flex flex-wrap gap-2">{toolbar}</div>}
      </div>
      <CardContent className="p-0">{children}</CardContent>
    </Card>
  )
}
