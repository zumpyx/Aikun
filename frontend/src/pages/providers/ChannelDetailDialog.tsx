// 渠道详情弹窗(所有类型共用):条目信息 + 账号信息(ZCode:缓存优先,可拉新;
// MiniMax:模型 / 额度 / 签到;Grok Build / Kimi Code:身份 / 档位 / 套餐与额度)
// + 逐模型测试。
import { useEffect, useRef, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { api, errMsg } from '@/lib/api'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Dialog, DialogContent } from '@/components/ui/dialog'
import { fmtTime, healthLabel } from '@/lib/utils'
import { sonnerToast } from '@/lib/toast'
import { InfoBody } from '@/components/InfoView'
import { isDomestic } from './registry'
import { MiniMaxAccountPanel } from './MiniMaxAccount'
import { GrokAccountPanel } from './GrokAccount'
import { KimiAccountPanel } from './KimiAccount'
import { WorkBuddyAccountPanel } from './WorkBuddyAccount'
import {
  readAccountCache, writeAccountCache, type AccountPanelError,
} from './AccountPanelShared'
import { ModelPickerDialog, mergeModels, splitModelInput } from './ModelPicker'
import { ModelMappingEditor, mappingKind, toMapping, type ModelMapping } from './ModelMapping'
import { cooldownLabel, cooldownLeftSecs, coolingDown, fmtDuration, type ChannelCapacity, type ProviderDetail } from './types'

// ---- 账号信息(订阅 / 5h·周额度 / 重置次数) ----

type ZcodeAccountInfo = {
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

/// 北京时间是否处于闲时免费窗口(与后端 is_off_peak 同口径:
/// 任意日 23:00–次日 09:00,周六/周日全天)。
function beijingOffPeakNow(): boolean {
  const now = new Date(Date.now() + 8 * 3600 * 1000)
  const day = now.getUTCDay() // 0=周日 … 6=周六
  const h = now.getUTCHours()
  return day === 0 || day === 6 || h >= 23 || h < 9
}

/// 时间戳(s)→ 本地短时间;空值 '-'。
function ts(v?: number | null): string {
  return v && v > 0 ? new Date(v * (v > 1e12 ? 1 : 1000)).toLocaleString('zh-CN', { hour12: false }) : '-'
}

/// 千分位紧凑量纲(token 数常为亿级)。
function fmtTokens(v?: number | null): string {
  if (v == null || !Number.isFinite(v)) return '-'
  if (v >= 1e8) return `${(v / 1e8).toFixed(2)} 亿`
  if (v >= 1e4) return `${(v / 1e4).toFixed(1)} 万`
  return v.toLocaleString()
}

/// monitor 额度条标签(客户端 i18n 口径:5 小时提示词池/每周配额/月度)。
function quotaLabel(l: { type?: string; unit?: number }): string {
  // unit 是窗口类型，不是总量：3=5小时窗，6=每周窗（ZCode 口径）
  if (l.unit === 3) return '5 小时额度'
  if (l.unit === 6) return '每周额度'
  const t = (l.type ?? '').toLowerCase()
  if (t.includes('five') || t.includes('5h')) return '5 小时额度'
  if (t.includes('week')) return '每周额度'
  if (t.includes('credit') || t.includes('limit') || t.includes('token')) return '订阅额度'
  return l.type || '额度'
}

function quotaUsedTotal(l: { usage?: number; remaining?: number; number?: number; unit?: number }): { used?: number; total?: number } {
  const used = l.usage
  // number 是窗口参数（5=5小时），不是 token 总量。总量用 usage+remaining。
  if (used != null && l.remaining != null) {
    return { used, total: used + l.remaining }
  }
  if (l.remaining != null) return { used: used ?? 0, total: (used ?? 0) + l.remaining }
  return { used, total: undefined }
}

function bucketLabel(show?: string): string {
  const s = (show ?? '').trim()
  if (!s || /credit|limit|quota/i.test(s)) return '额度'
  return s
}

/// 每秒刷新一次的当前时间(冷却剩余时间的倒计时用)。
function useNow(intervalMs = 1000): number {
  const [now, setNow] = useState(() => Date.now())
  useEffect(() => {
    const t = window.setInterval(() => setNow(Date.now()), intervalMs)
    return () => window.clearInterval(t)
  }, [intervalMs])
  return now
}

// 粗略数量格式:1.2M / 34.5K / 原值(保留最多两位小数)。
function fmtAmount(v?: number | null): string {
  if (v == null || !Number.isFinite(v)) return '-'
  const abs = Math.abs(v)
  if (abs >= 1_000_000_000) return `${(v / 1_000_000_000).toFixed(2)}B`
  if (abs >= 1_000_000) return `${(v / 1_000_000).toFixed(2)}M`
  if (abs >= 1_000) return `${(v / 1_000).toFixed(1)}K`
  return Number.isInteger(v) ? String(v) : v.toFixed(2)
}

/// 映射表的规范形态(键排序后序列化):服务端把键按字典序回,比较时不看插入顺序。
const canonMapping = (v: unknown): string => {
  const m = toMapping(v)
  return JSON.stringify(Object.keys(m).sort().map((k) => [k, m[k]]))
}

// ---- 详情 ----

export function ChannelDetailDialog({ target, onClose, onDone, onClaim, claiming }: {
  target: ProviderDetail
  onClose: () => void
  onDone: () => void
  onClaim: (id: string, name: string) => Promise<void>
  claiming: Set<string>
}) {
  const qc = useQueryClient()
  const kind = (target.channel_kind ?? '').trim()
  const isZcode = kind === 'zcode'
  const isMiniMax = kind === 'minimax-code'
  // OAuth 托管的订阅渠道:账号信息接口的前缀(grok / kimi)
  const isGrok = kind === 'grok-build'
  const isKimi = kind === 'kimi-code'
  const isWorkBuddy = kind === 'workbuddy'
  const isQoder = kind === 'qoder'
  const [mmInfo, setMmInfo] = useState<Record<string, unknown> | null>(() =>
    isMiniMax ? readAccountCache('minimax', target.id) : null,
  )
  const [mmBusy, setMmBusy] = useState(false)
  const [oauthInfo, setOauthInfo] = useState<Record<string, unknown> | null>(() =>
    isGrok || isKimi ? readAccountCache(isGrok ? 'grok' : 'kimi', target.id) : null,
  )
  const [oauthError, setOauthError] = useState<AccountPanelError | null>(null)
  const [oauthBusy, setOauthBusy] = useState(false)
  const [resetBusy, setResetBusy] = useState<string | null>(null)
  const [fetching, setFetching] = useState(false)
  const [pullingModels, setPullingModels] = useState(false)
  // 拉到上游目录后弹出的勾选窗(确认后才写回渠道)
  const [modelPicker, setModelPicker] = useState<string[] | null>(null)
  const [clearingCooldown, setClearingCooldown] = useState(false)
  const [resetting, setResetting] = useState(false)
  const [savingModels, setSavingModels] = useState(false)
  const [newModel, setNewModel] = useState('')
  const now = useNow()
  const [capBusy, setCapBusy] = useState(false)
  const capacityQuery = useQuery({
    queryKey: ['channel-capacity'],
    queryFn: async () => (await api<{ items: ChannelCapacity[] }>('GET', '/api/channels/capacity')).data.items ?? [],
    refetchInterval: 15000,
  })
  const cap = capacityQuery.data?.find((c) => c.provider_id === target.id)
  const refreshCapacity = async () => {
    setCapBusy(true)
    try {
      const r = await api('POST', '/api/channels/capacity')
      if (!r.ok) {
        sonnerToast.error(errMsg(r))
        return
      }
      await capacityQuery.refetch()
    } catch (e) {
      sonnerToast.error(e instanceof Error ? e.message : '容量同步失败')
    } finally {
      setCapBusy(false)
    }
  }
  const [testingModel, setTestingModel] = useState<string | null>(null)
  const [modelResult, setModelResult] = useState<Record<string, string>>({})

  // 模型映射(请求的模型名 → 发往上游的模型名):详情里直接改,编辑器先按新值显示。
  // 保存期间及其之后,列表自动刷新带回的旧值不覆盖本地(服务端把键按字典序回,
  // 比较先排序);失败才退回。
  const [mapping, setMapping] = useState<ModelMapping>(() => toMapping(target.model_mapping))
  const [savingMapping, setSavingMapping] = useState(false)
  // 「起别名」入口:预填右边的模型并把焦点挪到新增行
  const [aliasPrefill, setAliasPrefill] = useState<{ target: string; nonce: number } | null>(null)
  const mappingInFlight = useRef<string | null>(null)
  useEffect(() => {
    const incoming = canonMapping(target.model_mapping)
    if (mappingInFlight.current && incoming !== mappingInFlight.current) return
    mappingInFlight.current = null
    setMapping(toMapping(target.model_mapping))
  }, [target.model_mapping])

  const invalidate = () => {
    void qc.invalidateQueries({ queryKey: ['channels'] })
    onDone()
  }

  // silent:签到后紧接着的静默刷新(结果已经由签到本身的 toast 报告)。拉之前可能
  // 先换一次 access token(refresh token 续期),再串行打三个上游接口:给 60s。
  const refreshMiniMax = async (silent = false) => {
    setMmBusy(true)
    try {
      const r = await api<Record<string, unknown>>('POST', `/api/providers/${target.id}/minimax/account-info`, undefined, 60000)
      if (r.ok) {
        setMmInfo(r.data)
        writeAccountCache('minimax', target.id, r.data)
        if (!silent) sonnerToast.success('已拉取账号信息、额度与签到状态')
        invalidate()
      } else sonnerToast.error(`获取失败:${errMsg(r)}`)
    } finally { setMmBusy(false) }
  }
  const claimCheckin = async () => {
    setMmBusy(true)
    try {
      // 上游 data:claim_result 1 = 本次领到、2 = 今天已领过
      const r = await api<{ claim_result?: number; day_no?: number; points?: number }>(
        'POST', `/api/providers/${target.id}/minimax/checkin`, undefined, 60000)
      if (r.ok) {
        const d = r.data
        if (d.claim_result === 2) sonnerToast.info('今天已经签到过了')
        else sonnerToast.success(`签到成功:第 ${d.day_no ?? '-'} 天,领取 ${d.points ?? '-'} 积分`)
        await refreshMiniMax(true)
      } else sonnerToast.error(`签到失败:${errMsg(r)}`)
    } finally { setMmBusy(false) }
  }

  // Grok Build / Kimi Code 账号信息:要串行打 2~3 个上游接口(Grok 还经代理),可能再加
  // 一次换发——默认 30s 不够,给 60s。凭证作废时后端回 non-401 的 problem(code=
  // credentials_revoked)或 200 + revoked:true(api() 会把 401 当管理员会话过期),
  // 失败详情留给面板按 code / revoked 提示重新在线登录。
  const refreshOAuthAccount = async () => {
    const prefix = isGrok ? 'grok' : 'kimi'
    setOauthBusy(true)
    try {
      const r = await api<Record<string, unknown>>('POST', `/api/providers/${target.id}/${prefix}/account-info`, undefined, 60000)
      if (r.ok) {
        setOauthInfo(r.data)
        writeAccountCache(isGrok ? 'grok' : 'kimi', target.id, r.data)
        setOauthError(null)
        if (r.data.revoked === true) sonnerToast.warning('登录已失效,请重新在线登录')
        else sonnerToast.success('已拉取账号信息')
        invalidate()
      } else {
        setOauthError({ code: r.data.code, message: errMsg(r) })
        sonnerToast.error(`获取失败:${errMsg(r)}`)
      }
    } finally { setOauthBusy(false) }
  }

  const domestic = isZcode && isDomestic(target)

  // 缓存读(GET 零上游调用);「获取/重新获取」走 POST 拉新并刷新缓存
  const cached = useQuery({
    queryKey: ['zcode-account-cached', target.id],
    queryFn: async () => (await api<{ fetched_at?: string | null; info?: ZcodeAccountInfo | null }>(
      'GET', `/api/providers/${target.id}/zcode/account-info`)).data,
    enabled: isZcode, retry: false,
    // 后台自动刷新完成后,开着的详情页自动跟着更新(只读缓存,零上游调用);
    // 关闭详情后保留缓存一小时,重开先显示上次结果再静默校准。
    refetchInterval: 20000,
    gcTime: 60 * 60_000,
  })

  // 打开详情自动读缓存(MiniMax / Grok / Kimi 以前要点「获取」才显示):
  // GET 只读缓存(零上游调用);之后每 30s 轮询,后台自动刷新完成后结果
  // 会自己出现。单飞 + 出错不弹窗,避免打扰。
  useEffect(() => {
    if (!isMiniMax && !isGrok && !isKimi) return
    let alive = true
    let inflight = false
    const prefix = isMiniMax ? 'minimax' : isGrok ? 'grok' : 'kimi'
    const path = `/api/providers/${target.id}/${prefix}/account-info`
    const hasData = (v: unknown): v is Record<string, unknown> =>
      typeof v === 'object' && v !== null && !Array.isArray(v) && Object.keys(v as object).length > 0
    const load = async (first: boolean) => {
      if (inflight) return
      inflight = true
      try {
        // 只读缓存(零上游调用);后台调度刷新完成后轮询自动更新。
        const r = await api<Record<string, unknown>>('GET', path)
        if (!alive || !r.ok || !hasData(r.data)) return
        writeAccountCache(prefix, target.id, r.data)
        if (isMiniMax) setMmInfo(r.data)
        else {
          setOauthInfo(r.data)
          setOauthError(null)
        }
        void first
      } finally {
        inflight = false
      }
    }
    void load(true)
    const t = window.setInterval(() => { void load(false) }, 30000)
    return () => {
      alive = false
      window.clearInterval(t)
    }
  }, [isMiniMax, isGrok, isKimi, target.id])

  // 上游目录里还没加入渠道清单的模型:只提醒,不自动改渠道 models
  // (手动点「获取模型」/「重新获取」仍会按原行为把目录同步回渠道)。
  const upstreamModels = (() => {
    const raw = isZcode
      ? cached.data?.info?.models
      : isMiniMax
        ? mmInfo?.models
        : (isGrok || isKimi)
          ? oauthInfo?.models
          : null
    return Array.isArray(raw) ? raw.filter((m): m is string => typeof m === 'string' && m.trim() !== '') : []
  })()
  const currentModelsLower = new Set((target.models ?? []).map((m) => m.toLowerCase()))
  const newUpstreamModels = upstreamModels.filter((m) => !currentModelsLower.has(m.toLowerCase()))
  const accountFetchedAt = isZcode
    ? cached.data?.fetched_at
    : isMiniMax
      ? (mmInfo?.fetched_at as string | undefined)
      : (oauthInfo?.fetched_at as string | undefined)

  const refreshInfo = async (silent = false) => {
    setFetching(true)
    try {
      const r = await api<ZcodeAccountInfo & { name_updated: boolean }>(
        'POST', `/api/providers/${target.id}/zcode/account-info`)
      if (r.ok) {
        if (!silent) {
          const syncedModels = Array.isArray(r.data.models) ? r.data.models.length : 0
          sonnerToast.success(
            `${target.name}:账号信息已获取${r.data.name_updated ? '(名称已回填)' : ''}` +
              (syncedModels > 0 ? `，模型目录 ${syncedModels} 个已同步` : '，上游模型目录未取到(渠道模型未改动)'),
          )
        }
        void qc.invalidateQueries({ queryKey: ['zcode-account-cached', target.id] })
        invalidate()
      } else if (!silent) {
        sonnerToast.error(`${target.name} 获取失败:${errMsg(r)}`)
      }
    } finally {
      setFetching(false)
    }
  }

  // 从上游拉模型目录,再由勾选窗决定保留哪些(不再整表覆盖)。协议按渠道默认
  // 协议(responses 复用 openai 地址与鉴权);编辑态同理带 provider_id 回退库存密钥 / 代理。
  const pullModels = async () => {
    setPullingModels(true)
    try {
      const anthropic = target.default_protocol === 'anthropic'
      const base = anthropic
        ? (target.anthropic_base_url || target.openai_base_url)
        : (target.openai_base_url || target.anthropic_base_url)
      const r = await api<{ models?: string[] }>('POST', '/api/providers/fetch-models', {
        base_url: base,
        protocol: anthropic ? 'anthropic' : 'openai',
        channel_kind: kind,
        provider_id: target.id,
      })
      if (!r.ok || !(r.data.models ?? []).length) {
        sonnerToast.error(errMsg(r) || '上游没有返回模型')
        return
      }
      setModelPicker(r.data.models!)
    } finally {
      setPullingModels(false)
    }
  }
  // 写回模型清单(勾选窗确认 / 详情里手动添加、删除共用)。
  const applyModels = async (models: string[]) => {
    setSavingModels(true)
    try {
      const u = await api('PATCH', `/api/providers/${target.id}`, { models })
      if (u.ok) {
        sonnerToast.success(`已保存 ${models.length} 个模型`)
        invalidate()
      } else {
        sonnerToast.error(errMsg(u))
      }
    } finally {
      setModelPicker(null)
      setSavingModels(false)
    }
  }
  // 手动添加(逗号分隔多个)与逐个删除:不必进「编辑」弹窗。
  const addModels = () => {
    const items = splitModelInput(newModel)
    if (items.length === 0) return
    const next = mergeModels(target.models ?? [], items)
    if (next.length === (target.models ?? []).length) {
      setNewModel('')
      return sonnerToast.info('这些模型已在清单里')
    }
    setNewModel('')
    void applyModels(next)
  }
  const removeModel = (model: string) => {
    void applyModels((target.models ?? []).filter((m) => m !== model))
  }
  const saveMapping = async (next: ModelMapping) => {
    const prev = mapping
    setMapping(next)
    mappingInFlight.current = canonMapping(next)
    setSavingMapping(true)
    try {
      const r = await api('PATCH', `/api/providers/${target.id}`, { model_mapping: next })
      if (r.ok) {
        sonnerToast.success(Object.keys(next).length === 0 ? '模型映射已清空' : '模型映射已保存')
        invalidate()
      } else {
        mappingInFlight.current = null
        setMapping(prev)
        sonnerToast.error(errMsg(r))
      }
    } finally {
      setSavingMapping(false)
    }
  }
  // 指向某个模型的别名(键本身也是渠道模型的算「重定向」,不列在这里)
  const aliasesOf = (model: string) =>
    Object.entries(mapping)
      .filter(([a, t]) => t.toLowerCase() === model.toLowerCase() && mappingKind(a, target.models ?? []) === 'alias')
      .map(([a]) => a)
  // 重置运行态:清冷却 / 连败 / 错误率 / 延迟,健康回未测;自动禁用的会重新启用。
  const resetState = async () => {
    if (!confirm(`重置「${target.name}」的运行状态?\n清空冷却、连败计数、错误率与延迟,健康状态回到「未测」;被自动禁用的渠道会重新启用,手动禁用的保持禁用。`)) return
    setResetting(true)
    try {
      const r = await api('PATCH', `/api/providers/${target.id}`, { reset_state: true })
      if (r.ok) {
        sonnerToast.success(`${target.name}:状态已重置`)
        invalidate()
      } else {
        sonnerToast.error(errMsg(r))
      }
    } finally {
      setResetting(false)
    }
  }
  // 手动解除限流/额度冷却(到期本来也会自动恢复)。
  const clearCooldown = async () => {
    setClearingCooldown(true)
    try {
      const r = await api('PATCH', `/api/providers/${target.id}`, { clear_cooldown: true })
      if (r.ok) {
        sonnerToast.success(`${target.name}:已解除冷却`)
        invalidate()
      } else {
        sonnerToast.error(errMsg(r))
      }
    } finally {
      setClearingCooldown(false)
    }
  }

  const useReset = async (resetType: 'FIVE_HOUR' | 'WEEK') => {
    const label = resetType === 'FIVE_HOUR' ? '5 小时' : '每周'
    if (!confirm(`确定使用一次「${label}额度重置」吗?\n这是消耗性动作:扣一次重置机会,把${label}额度窗清零重来。`)) return
    setResetBusy(resetType)
    try {
      const r = await api<{ used: boolean }>(
        'POST', `/api/providers/${target.id}/zcode/reset-quota`, { reset_type: resetType })
      if (r.ok && r.data.used) {
        sonnerToast.success(`${target.name}:${label}额度已重置`)
        void refreshInfo()
      } else if (r.ok) {
        sonnerToast.warning(`${target.name}:上游未确认重置(used=false)`)
      } else {
        sonnerToast.error(`${target.name} 重置失败:${errMsg(r)}`)
      }
    } finally {
      setResetBusy(null)
    }
  }

  const testOne = async (laneKey: string, model: string) => {
    setTestingModel(laneKey)
    try {
      // 手动测试在闲时窗口会先到免费通道排队(默认预算 90s)再回退订阅通道,
      // 实测可达 100s 以上——套默认 30s 超时会在后端还在排队时显示网络错误。
      const r = await api<{ ok?: boolean; status?: number; error?: string; snippet?: string }>(
        'POST', `/api/providers/${target.id}/model-tests`, { model, message: '回复两个字:成功', stream: false }, 300000)
      if (r.ok) {
        const d = r.data
        const verdict = d.ok
          ? `✓ ${(d.snippet || '').slice(0, 30)}`
          : (d.error || `上游 ${d.status ?? ''}`)
        setModelResult((m) => ({ ...m, [laneKey]: verdict }))
        if (d.ok) sonnerToast.success(`${target.name} · ${model}:调用成功`)
        else sonnerToast.warning(`${target.name} · ${model}:${verdict}`)
      } else {
        const msg = errMsg(r)
        setModelResult((m) => ({ ...m, [laneKey]: msg }))
        sonnerToast.error(`${target.name} · ${model} 测试失败:${msg}`)
      }
    } finally {
      setTestingModel(null)
    }
  }

  const info = cached.data?.info
  const models = target.models ?? []
  const offPeak = beijingOffPeakNow()
  // 按实际模型列表展示,不写死车道。
  const lanes: Array<{ key: string; model: string; badge: string; tone: 'default' | 'success'; hint?: string }> =
    models.map((m) => {
      const flash = isZcode && m.toLowerCase().includes('flash')
      return {
        key: m,
        model: m,
        badge: flash ? (offPeak ? '闲时优先' : '订阅') : '',
        tone: flash && offPeak ? 'success' as const : 'default' as const,
        hint: flash
          ? (offPeak ? '闲时窗口内优先走免费桶' : '非闲时走订阅额度')
          : undefined,
      }
    })
  const endpoint = target.default_protocol === 'anthropic'
    ? (target.anthropic_base_url || target.openai_base_url)
    : (target.openai_base_url || target.anthropic_base_url)

  return (
    <Dialog open onOpenChange={onClose}>
      <DialogContent title={`详情 · ${target.name}`}>
        <div className="max-h-[70vh] space-y-4 overflow-y-auto pr-1 text-sm">
          {/* 条目信息 */}
          <section className="space-y-1.5">
            <h4 className="font-medium">条目信息</h4>
            <div className="grid grid-cols-[5rem_1fr] items-baseline gap-x-2 text-xs">
              <span className="text-muted-foreground">名称(备注)</span><span className="break-all">{target.name}</span>
              {target.note && <><span className="text-muted-foreground">备注</span><span className="break-all">{target.note}</span></>}
              <span className="text-muted-foreground">类型</span><span>{kind || '通用'}</span>
              <span className="text-muted-foreground">优先级 / 权重</span><span>{target.priority} / {target.weight}</span>
              <span className="text-muted-foreground">状态</span>
              <span>{!target.is_active ? '已禁用' : `${healthLabel(target.health_status)}${target.latency_ms > 0 ? ` · ${Math.round(target.latency_ms)}ms` : ''}`}</span>
              {/* 限流/额度不足的临时冷却:与「禁用」是两套状态,到期自动恢复 */}
              {coolingDown(target) && (
                <>
                  <span className="text-muted-foreground">冷却中</span>
                  <span className="flex flex-wrap items-center gap-2">
                    <Badge tone="warn" title={target.cooldown_reason ?? ''}>
                      {cooldownLabel(target.cooldown_kind)}冷却 · 剩余 {fmtDuration(cooldownLeftSecs(target, now))}
                    </Badge>
                    <Button size="sm" variant="outline" disabled={clearingCooldown} onClick={() => void clearCooldown()}>
                      {clearingCooldown ? '解除中…' : '解除冷却'}
                    </Button>
                    {target.cooldown_reason && (
                      <span className="w-full text-xs text-muted-foreground">{target.cooldown_reason}</span>
                    )}
                  </span>
                </>
              )}
              <span className="text-muted-foreground">运行指标</span>
              <span className="flex flex-wrap items-center gap-2 text-xs">
                <span>连败 {target.consecutive_failures ?? 0}</span>
                <span>错误率 {typeof target.error_rate === 'number' ? `${(target.error_rate * 100).toFixed(1)}%` : '-'}</span>
                <span>最后检查 {fmtTime(target.last_health_check)}</span>
                <Button size="sm" variant="outline" disabled={resetting} title="清冷却 / 连败 / 错误率 / 延迟,健康回未测;自动禁用的渠道会重新启用" onClick={() => void resetState()}>
                  {resetting ? '重置中…' : '重置状态'}
                </Button>
              </span>
              <span className="text-muted-foreground">冷却时长</span>
              <span className="text-xs text-muted-foreground">
                限流 {target.rate_limit_cooldown_secs ? `${target.rate_limit_cooldown_secs} 秒` : '默认'}
                {' / '}额度不足 {target.quota_cooldown_secs ? `${target.quota_cooldown_secs} 秒` : '默认'}
                (上游 Retry-After 优先;在「编辑」里改)
              </span>
              <span className="text-muted-foreground">容量 / 消耗</span>
              <span className="flex flex-wrap items-center gap-x-3 gap-y-1 text-xs">
                {cap ? (
                  <>
                    {cap.quota && (
                      <span title={`来源 ${cap.quota.source}${cap.quota.updated_at ? ` · 更新于 ${fmtTime(cap.quota.updated_at)}` : ''}`}>
                        账号额度{' '}
                        {cap.quota.unit === '%'
                          ? `${(cap.quota.remaining ?? 0).toFixed(0)}% 剩余`
                          : `${fmtAmount(cap.quota.remaining)}${cap.quota.total ? ` / ${fmtAmount(cap.quota.total)}` : ''} ${cap.quota.unit}`}
                        {cap.quota.reset_at ? ` · ${fmtTime(cap.quota.reset_at)} 重置` : ''}
                      </span>
                    )}
                    {(cap.rate_limit.requests.remaining != null || cap.rate_limit.tokens.remaining != null) && (
                      <span title="来自上游 rate-limit 响应头;remaining=0 时冷却到 reset 时间">
                        限流余量{' '}
                        {cap.rate_limit.requests.remaining != null
                          ? `请求 ${cap.rate_limit.requests.remaining}${cap.rate_limit.requests.limit ? `/${cap.rate_limit.requests.limit}` : ''}`
                          : ''}
                        {cap.rate_limit.requests.remaining != null && cap.rate_limit.tokens.remaining != null ? ' · ' : ''}
                        {cap.rate_limit.tokens.remaining != null
                          ? `Token ${fmtAmount(cap.rate_limit.tokens.remaining)}${cap.rate_limit.tokens.limit ? `/${fmtAmount(cap.rate_limit.tokens.limit)}` : ''}`
                          : ''}
                      </span>
                    )}
                    <span>
                      今日 {fmtAmount(cap.used_today)} tokens
                      {cap.daily_token_budget > 0 ? ` / ${fmtAmount(cap.daily_token_budget)}` : ''}
                    </span>
                    <span>
                      本月 {fmtAmount(cap.used_month)} tokens
                      {cap.monthly_token_budget > 0 ? ` / ${fmtAmount(cap.monthly_token_budget)}` : ''}
                    </span>
                    {cap.burn_tokens_per_min > 0 && <span>消耗速率 {fmtAmount(cap.burn_tokens_per_min)} tokens/分</span>}
                    {cap.eta_secs != null && <span>预计 {fmtDuration(cap.eta_secs)} 后耗尽</span>}
                    {cap.remaining_ratio != null && <span>最紧余量 {(cap.remaining_ratio * 100).toFixed(0)}%</span>}
                    {cap.factor < 1 && (
                      <span className="text-amber-600" title="余量偏低或预计很快耗尽,调度降权,其它渠道优先">
                        调度权重 ×{cap.factor.toFixed(2)}
                      </span>
                    )}
                    {cap.exhausted_until && (
                      <span className="text-amber-600" title={cap.exhausted_reason ?? ''}>
                        已耗尽 · 预计 {fmtTime(cap.exhausted_until)} 恢复
                      </span>
                    )}
                  </>
                ) : (
                  <span className="text-muted-foreground">{capacityQuery.isLoading ? '读取容量…' : '暂无容量数据'}</span>
                )}
                <Button size="sm" variant="outline" disabled={capBusy} onClick={() => void refreshCapacity()}>
                  {capBusy ? '同步中…' : '刷新容量'}
                </Button>
              </span>
              {/* 自动禁用的原因(凭证失效的订阅渠道会在这里写明需要重新在线登录) */}
              {!target.is_active && target.disabled_reason && (
                <>
                  <span className="text-muted-foreground">禁用原因</span>
                  <span className="break-all text-amber-600">{target.disabled_reason}</span>
                </>
              )}
              <span className="text-muted-foreground">端点</span>
              <span className="font-mono break-all text-[11px]">{endpoint}</span>
            </div>
          </section>

          {/* 账号信息(zcode;缓存优先,未获取可拉新) */}
          {isZcode && (
            <section className="space-y-2">
              <div className="flex items-center justify-between">
                <h4 className="font-medium">账号信息</h4>
                <div className="flex gap-2">
                  {domestic && (
                    <Button size="sm" variant="outline" disabled={claiming.has(target.id)}
                      onClick={() => void onClaim(target.id, target.name)}>
                      {claiming.has(target.id) ? '领取中…' : '领取闲时额度'}
                    </Button>
                  )}
                  <Button size="sm" variant="outline" disabled={fetching} onClick={() => void refreshInfo()}>
                    {fetching ? '获取中…' : info ? '重新获取' : '获取账号信息'}
                  </Button>
                </div>
              </div>
              {cached.isLoading ? (
                <p className="py-3 text-center text-xs text-muted-foreground">读取缓存…</p>
              ) : info ? (
                <>
                  {cached.data?.fetched_at && (
                    <p className="text-[11px] text-muted-foreground">
                      拉取于 {new Date(cached.data.fetched_at).toLocaleString('zh-CN', { hour12: false })} · 后台自动更新中
                    </p>
                  )}
                  <AccountInfoBody d={info} resetBusy={resetBusy} useReset={useReset} />
                </>
              ) : (
                <div className="space-y-2 rounded-md border border-dashed p-3">
                  <p className="text-xs text-muted-foreground">
                    尚未获取账号信息——后台会自动刷新;也可点「获取账号信息」立即查询(零消耗:免费额度桶、订阅、5 小时/每周额度、重置次数)。结果会保存在这里,下次打开直接显示。
                  </p>
                </div>
              )}
            </section>
          )}

          {isMiniMax && (
            <MiniMaxAccountPanel
              info={mmInfo}
              busy={mmBusy}
              onCheckin={() => void claimCheckin()}
              onRefresh={() => void refreshMiniMax()}
            />
          )}

          {isGrok && (
            <GrokAccountPanel
              info={oauthInfo}
              error={oauthError}
              busy={oauthBusy}
              onRefresh={() => void refreshOAuthAccount()}
            />
          )}
          {isKimi && (
            <KimiAccountPanel
              info={oauthInfo}
              error={oauthError}
              busy={oauthBusy}
              onRefresh={() => void refreshOAuthAccount()}
            />
          )}
          {(isMiniMax || isGrok || isKimi) && (
            <p className="text-[11px] text-muted-foreground">
              账号信息后台自动刷新中(约每 5 分钟,错峰限速){accountFetchedAt ? ` · 上次刷新:${fmtTime(accountFetchedAt)}` : ''}
            </p>
          )}
          {isWorkBuddy && <WorkBuddyAccountPanel id={target.id} />}
          {isQoder && <CnActivityPanel kind="qoder" id={target.id} />}

          {/* 逐模型测试(zcode 另标注闲时 / 订阅) */}
          <section className="space-y-1.5">
            <div className="flex items-center justify-between">
              <h4 className="font-medium">可用模型 <span className="text-xs font-normal text-muted-foreground">({lanes.length})</span></h4>
              <Button size="sm" variant="outline" disabled={pullingModels || savingModels} onClick={() => void pullModels()}>
                {pullingModels ? '获取中…' : '获取模型'}
              </Button>
            </div>
            {/* 手动增删:直接在这里改,不必进「编辑」弹窗 */}
            <div className="flex gap-2">
              <input
                value={newModel}
                onChange={(e) => setNewModel(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter') {
                    e.preventDefault()
                    addModels()
                  }
                }}
                placeholder="手动添加模型名(可逗号分隔多个),回车或点「添加」"
                className="flex h-8 w-full rounded-md border border-border bg-card px-2 py-1 text-xs shadow-sm placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary/40"
              />
              <Button size="sm" variant="outline" disabled={savingModels || !newModel.trim()} onClick={() => addModels()}>添加</Button>
            </div>
            {newUpstreamModels.length > 0 && (
              <div className="flex flex-wrap items-center gap-2 rounded-md border border-amber-300/70 bg-amber-50/70 px-2.5 py-2 text-xs text-amber-800">
                <span>
                  上游目录有 {newUpstreamModels.length} 个模型还未加入渠道(只提醒,不会自动修改):
                  {newUpstreamModels.slice(0, 8).join('、')}{newUpstreamModels.length > 8 ? ` 等` : ''}
                </span>
                <Button size="sm" variant="outline" onClick={() => setModelPicker(upstreamModels)}>查看并同步</Button>
              </div>
            )}
            {lanes.length === 0 ? (
              <p className="rounded-md border border-dashed p-2 text-xs text-muted-foreground">
                暂无模型。可在上方手动输入添加,或点「获取模型」从上游目录勾选。
              </p>
            ) : lanes.map((lane) => {
              const testing = testingModel === lane.key
              const result = modelResult[lane.key]
              return (
                <div key={lane.key} className="flex items-center gap-1.5">
                  <button
                    type="button"
                    disabled={testing}
                    className="flex flex-1 items-center justify-between gap-3 rounded-md border px-2 py-1.5 text-left text-xs hover:bg-accent disabled:opacity-60"
                    onClick={() => void testOne(lane.key, lane.model)}
                  >
                    <span className="flex flex-wrap items-center gap-2">
                      <span className="font-mono">{lane.model}</span>
                      {lane.badge && <Badge tone={lane.tone}>{lane.badge}</Badge>}
                      {lane.hint && <span className="text-[10px] text-muted-foreground">{lane.hint}</span>}
                      {aliasesOf(lane.model).length > 0 && (
                        <span className="text-[10px] text-muted-foreground">别名 {aliasesOf(lane.model).join('、')}</span>
                      )}
                    </span>
                    <span className={result?.startsWith('✓') ? 'text-emerald-600' : result ? 'text-amber-600' : 'text-muted-foreground'}>
                      {testing ? '测试中…' : result ?? '点击测试'}
                    </span>
                  </button>
                  <button
                    type="button"
                    aria-label={`给 ${lane.model} 起别名`}
                    title="给这个模型起一个请求时用的名字"
                    disabled={savingModels}
                    onClick={() => setAliasPrefill({ target: lane.model, nonce: Date.now() })}
                    className="shrink-0 rounded-md border border-border px-2 py-1 text-xs text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-50"
                  >
                    起别名
                  </button>
                  <button
                    type="button"
                    aria-label={`移除 ${lane.model}`}
                    title={`从渠道移除 ${lane.model}`}
                    disabled={savingModels}
                    onClick={() => removeModel(lane.model)}
                    className="shrink-0 rounded-md border border-border px-2 py-1 text-xs text-muted-foreground hover:bg-destructive/10 hover:text-destructive disabled:opacity-50"
                  >
                    ×
                  </button>
                </div>
              )
            })}
            {isZcode && (
              <p className="text-[11px] text-muted-foreground">
                闲时窗口(北京时间 23:00–09:00 / 周末全天)内网关优先消耗免费额度,免费桶并发超限自动落回订阅额度。
              </p>
            )}
          </section>

          {/* 模型映射:请求左边的名字,发往上游的是右边的模型;改完即保存 */}
          <section className="space-y-1.5">
            <div className="flex items-center justify-between">
              <h4 className="font-medium">
                模型映射 <span className="text-xs font-normal text-muted-foreground">({Object.keys(mapping).length})</span>
              </h4>
            </div>
            <ModelMappingEditor
              mapping={mapping}
              models={models}
              disabled={savingMapping}
              onChange={(next) => void saveMapping(next)}
              onTest={(alias) => void testOne(`map:${alias}`, alias)}
              testingKey={testingModel}
              testResult={modelResult}
              prefill={aliasPrefill ?? undefined}
            />
          </section>
        </div>
        {modelPicker && (
          <ModelPickerDialog
            open
            onOpenChange={(v) => { if (!v) setModelPicker(null) }}
            title={`选择模型 · ${target.name}`}
            fetched={modelPicker}
            selected={models}
            onConfirm={(next) => void applyModels(next)}
          />
        )}
      </DialogContent>
    </Dialog>
  )
}

// 活动接口都是 200 + 结果体:成败写在 ok / failed / *_error 里,提示语照实说。
const str = (v: unknown): string => (typeof v === 'string' ? v : '')
const obj = (v: unknown): Record<string, unknown> =>
  v !== null && typeof v === 'object' && !Array.isArray(v) ? (v as Record<string, unknown>) : {}
const arr = (v: unknown): unknown[] => (Array.isArray(v) ? v : [])

function accountNote(d: Record<string, unknown>): string {
  if (d.personal === false) return '企业号或静态 Key,没有个人账号信息'
  const missed = Object.keys(d).filter((k) => k.endsWith('_error')).map((k) => k.slice(0, -'_error'.length))
  if (missed.length === 0) return '已获取账号信息'
  const got = Object.keys(d).filter((k) => !k.endsWith('_error') && k !== 'uid' && k !== 'personal').length
  return got === 0 ? `账号信息没取到(${missed.join(' / ')})` : `已获取账号信息,${missed.join(' / ')} 没取到`
}

function claimPart(d: Record<string, unknown>): string {
  if (str(d.error)) return `领取失败:${d.error}`
  const failed = arr(d.failed).map(obj)
  if (failed.length > 0) {
    const reasons = failed
      .map((f) => str(f.failure) || str(f.error) || (typeof f.status === 'number' ? `HTTP ${f.status}` : ''))
      .filter(Boolean)
    return `${failed.length} 项领取失败:${reasons.join(', ') || '原因未知'}`
  }
  if (str(d.skipped)) return `已跳过:${d.skipped}`
  if (d.blocked === true) return '同一身份已领过,6 小时内不再领'
  return arr(d.claimed).length > 0 ? `已领取 ${arr(d.claimed).length} 项` : '当前没有可领的'
}

function proPart(pro: unknown): string {
  const p = obj(pro)
  if (Object.keys(p).length === 0) return ''
  if (p.ok === false) {
    return `Pro 包领取失败:${str(p.error) || (typeof p.status === 'number' ? `HTTP ${p.status}` : '') || '原因未知'}`
  }
  return str(p.detail) || '已领取 Pro 包'
}


/** Qoder 可用积分:与后端 account_info::credits_of 同口径(解析不出返回 null)。 */
const MIN_CREDITS = 100
function creditsOf(info: Record<string, unknown> | null): number | null {
  if (!info) return null
  const v = pick(info, ['quota', 'userQuota', 'remaining'])
  return typeof v === 'number' ? v : null
}
const pick = (o: unknown, path: string[]): unknown =>
  path.reduce<unknown>((acc, k) => (acc && typeof acc === 'object' ? (acc as Record<string, unknown>)[k] : undefined), o)

function CnActivityPanel({ kind, id }: { kind: 'qoder'; id: string }) {
  const [info, setInfo] = useState<Record<string, unknown> | null>(() => readAccountCache(kind, id))
  const [busy, setBusy] = useState(false)
  const [note, setNote] = useState('')
  const [fetchedAt, setFetchedAt] = useState(() => String(readAccountCache(kind, id)?.fetched_at ?? ''))
  // 打开详情页读缓存;之后每 30s 只轮询缓存(零上游调用),后台自动刷新
  // 的结果会自己出现。没有缓存时由后台调度拉取,也可点「账号信息」立即刷新。
  useEffect(() => {
    let alive = true
    let inflight = false
    const path = `/api/providers/${id}/${kind}/account-info`
    const hasData = (v: unknown): v is Record<string, unknown> =>
      typeof v === 'object' && v !== null && !Array.isArray(v) && Object.keys(v as object).length > 0
    const load = async (first: boolean) => {
      if (inflight) return
      inflight = true
      try {
        const r = await api<Record<string, unknown>>('GET', path)
        if (!alive || !r.ok || !hasData(r.data)) return
        writeAccountCache(kind, id, r.data)
        setInfo(r.data)
        setFetchedAt(String(r.data.fetched_at ?? ''))
        if (first) setNote(accountNote(r.data))
      } finally {
        inflight = false
      }
    }
    void load(true)
    const t = window.setInterval(() => { void load(false) }, 30000)
    return () => { alive = false; window.clearInterval(t) }
  }, [id, kind])
  const run = async (path: string, summarize: (d: Record<string, unknown>) => string, body?: unknown) => {
    setBusy(true)
    try {
      const r = await api<Record<string, unknown>>('POST', path, body, 60000)
      if (r.ok) {
        // 只有「账号信息」响应替换账号数据;签到 / 领取 / 任务的结果只更新
        // note,不能把已显示的账号信息覆盖掉。
        if (path.endsWith('/account-info')) {
          writeAccountCache(kind, id, r.data)
          setInfo(r.data)
          if (typeof r.data.fetched_at === 'string') setFetchedAt(r.data.fetched_at)
        }
        setNote(summarize(r.data))
      } else setNote(errMsg(r))
    } finally { setBusy(false) }
  }
  const credits = creditsOf(info)
  const claim = (mode: 'daily' | 'all' | 'pro') => {
    const summarize = (d: Record<string, unknown>) => {
      const pro = proPart(d.pro)
      if (mode === 'daily') return claimPart(d)
      if (mode === 'pro') return pro || claimPart(d)
      return [claimPart(d), pro].filter(Boolean).join(';')
    }
    void run(`/api/providers/${id}/qoder/claim`, summarize, { mode })
  }
  return (
    <section className="space-y-2">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h4 className="font-medium">账号与活动</h4>
        <div className="flex flex-wrap gap-2">
          <Button size="sm" variant="outline" disabled={busy} onClick={() => void run(`/api/providers/${id}/${kind}/account-info`, accountNote)}>
            账号信息
          </Button>
          <Button size="sm" variant="outline" disabled={busy} onClick={() => claim('daily')}>每日积分</Button>
          <Button size="sm" variant="outline" disabled={busy} onClick={() => claim('all')}>全部可领</Button>
          <Button size="sm" variant="outline" disabled={busy} onClick={() => claim('pro')}>Pro 包</Button>
        </div>
      </div>
      {credits !== null && (
        <p className={credits < MIN_CREDITS ? 'text-xs text-destructive' : 'text-xs text-muted-foreground'}>
          可用积分 {Math.round(credits * 100) / 100}
          {credits < MIN_CREDITS
            ? `(低于 ${MIN_CREDITS},渠道已停止使用,避免被封号)`
            : `(低于 ${MIN_CREDITS} 时会自动停用该渠道)`}
        </p>
      )}
      {note && <p className="text-xs text-muted-foreground">{note}</p>}
      <p className="text-[11px] text-muted-foreground">
        账号信息后台自动刷新中{fetchedAt ? ` · 上次刷新:${fmtTime(fetchedAt)}` : ''}
      </p>
      {info && (
        <div className="max-h-64 space-y-2 overflow-auto rounded-md border bg-muted/20 p-2">
          <InfoBody data={info} />
          <details className="text-[11px] text-muted-foreground">
            <summary className="cursor-pointer select-none">原始返回</summary>
            <pre className="mt-1 overflow-auto text-[11px]">{JSON.stringify(info, null, 2)}</pre>
          </details>
        </div>
      )}
    </section>
  )
}

/// 账号信息主体(订阅 / 5h·周额度 / 重置次数)——详情弹窗内嵌,
/// 数据来自缓存或刚刚拉取的 POST 结果。
function AccountInfoBody({ d, resetBusy, useReset }: {
  d: ZcodeAccountInfo
  resetBusy: string | null
  useReset: (t: 'FIVE_HOUR' | 'WEEK') => void
}) {
  // 订阅:响应可能是对象(active 项)或数组;取第一个 active
  const subs: Array<Record<string, unknown>> = Array.isArray(d.subscription)
    ? d.subscription as Array<Record<string, unknown>>
    : d.subscription ? [d.subscription as Record<string, unknown>] : []
  const activeSub = subs.find((s) => String(s.status ?? 'active').toLowerCase() === 'active') ?? subs[0]

  return (
    <div className="space-y-3 text-sm">
      <section className="space-y-1.5">
        <div className="grid grid-cols-[5rem_1fr] items-baseline gap-x-2 text-xs">
          {(d.display || d.account_id) && (
            <>
              <span className="text-muted-foreground">标识</span>
              <span className="font-mono break-all">{d.display || d.account_id}</span>
            </>
          )}
          {d.plan_name && (
            <>
              <span className="text-muted-foreground">套餐</span>
              <span>{d.plan_name}</span>
            </>
          )}
        </div>
        {(d.balance?.balances ?? []).map((b, i) => (
          <div key={i} className="rounded-md border p-2">
            <UsageBar label={bucketLabel(b.show_name)} used={b.used_units} total={b.total_units} />
            {b.expires_at ? <div className="mt-1 text-[11px] text-muted-foreground">到期 {ts(b.expires_at)}</div> : null}
          </div>
        ))}
      </section>

      {/* 订阅(Lite 等付费计划;需在线登录补全的业务 token) */}
      <section className="space-y-1.5">
        {!d.plan_credentials ? (
          <p className="rounded-md border border-dashed p-2 text-xs text-muted-foreground">
            未持有订阅查询凭证——重新「在线登录」一次即可补全订阅与 5 小时/每周额度信息(批量粘贴 JWT 的渠道没有此凭证)
          </p>
        ) : activeSub ? (
          <div className="grid grid-cols-[5rem_1fr] items-baseline gap-x-2 text-xs">
            <span className="text-muted-foreground">计划</span>
            <span>{String(activeSub.productName ?? activeSub.productId ?? '-')}</span>
            {activeSub.billingCycle != null && <><span className="text-muted-foreground">周期</span><span>{String(activeSub.billingCycle)}</span></>}
            {activeSub.expireTime != null && <><span className="text-muted-foreground">到期</span><span>{ts(Number(activeSub.expireTime))}</span></>}
          </div>
        ) : (
          <p className="text-xs text-muted-foreground">无有效订阅记录</p>
        )}
      </section>

      {/* 5 小时 / 每周额度(monitor 域) */}
      {d.plan_credentials && (
        <section className="space-y-1.5">
          {d.quota?.limits?.length ? (
            d.quota.limits.map((l, i) => {
              const { used, total } = quotaUsedTotal(l)
              return (
                <div key={i} className="rounded-md border p-2">
                  <UsageBar label={quotaLabel(l)} used={used} total={total} percentage={l.percentage} />
                  <div className="mt-1 flex justify-between text-[11px] text-muted-foreground">
                    <span>剩余 {fmtTokens(l.remaining)}</span>
                    <span>重置于 {ts(l.nextResetTime)}</span>
                  </div>
                </div>
              )
            })
          ) : (
            <p className="text-xs text-muted-foreground">{d.quota ? '无额度记录(可能无付费订阅)' : '额度查询失败(见下方说明)'}</p>
          )}
        </section>
      )}

      {/* 重置次数 + 使用按钮 */}
      {d.reset_status ? (
        <section className="space-y-2">
          <div className="flex flex-wrap gap-2">
            <ResetChip title="5 小时重置" count={d.reset_status.available_five_hour_resets?.length ?? 0}
              lastUsed={d.reset_status.latest_five_hour_reset_history?.used_at}
              expires={d.reset_status.available_five_hour_resets?.[0]?.expire_at} />
            <ResetChip title="每周重置" count={d.reset_status.available_week_resets?.length ?? 0}
              lastUsed={d.reset_status.latest_week_reset_history?.used_at}
              expires={d.reset_status.available_week_resets?.[0]?.expire_at} />
          </div>
          <div className="flex gap-2">
            <Button size="sm" variant="outline" disabled={(d.reset_status.available_five_hour_resets?.length ?? 0) === 0 || resetBusy !== null}
              onClick={() => void useReset('FIVE_HOUR')}>
              {resetBusy === 'FIVE_HOUR' ? '重置中…' : '使用 5 小时重置'}
            </Button>
            <Button size="sm" variant="outline" disabled={(d.reset_status.available_week_resets?.length ?? 0) === 0 || resetBusy !== null}
              onClick={() => void useReset('WEEK')}>
              {resetBusy === 'WEEK' ? '重置中…' : '使用每周重置'}
            </Button>
          </div>
        </section>
      ) : (
        <p className="text-xs text-muted-foreground">重置次数查询失败(见下方说明)</p>
      )}

      {d.warnings?.length > 0 && (
        <p className="text-[11px] text-muted-foreground">⚠ {d.warnings.join(';')}</p>
      )}
    </div>
  )
}

/// 用量进度条(used/total 或直接给 percentage)。
function UsageBar({ label, used, total, percentage }: { label: string; used?: number; total?: number; percentage?: number }) {
  const pct = percentage != null && percentage >= 0 ? percentage
    : total && total > 0 && used != null ? (used / total) * 100 : 0
  const clamped = Math.min(100, Math.max(0, pct))
  return (
    <div>
      <div className="flex items-baseline justify-between text-xs">
        <span>{label}</span>
        <span className="font-mono text-muted-foreground">
          {used != null && total ? `${fmtTokens(used)} / ${fmtTokens(total)}` : used != null ? `已用 ${fmtTokens(used)}` : `${Math.round(clamped)}%`}
        </span>
      </div>
      <div className="mt-1 h-1.5 overflow-hidden rounded-full bg-muted">
        <div className={`h-full rounded-full ${clamped > 90 ? 'bg-destructive' : clamped > 70 ? 'bg-amber-500' : 'bg-emerald-500'}`} style={{ width: `${clamped}%` }} />
      </div>
    </div>
  )
}

/// 重置次数徽章(可用 N 次 + 最近使用 + 过期时间)。
function ResetChip({ title, count, lastUsed, expires }: { title: string; count: number; lastUsed?: number | null; expires?: number }) {
  return (
    <div className="rounded-md border p-2 text-xs">
      <div className="flex items-center gap-2">
        <span className="font-medium">{title}</span>
        <Badge tone={count > 0 ? 'success' : 'warn'}>可用 {count} 次</Badge>
      </div>
      <div className="mt-1 text-[11px] text-muted-foreground">
        上次使用 {ts(lastUsed)}{count > 0 && expires ? ` · 机会过期 ${ts(expires)}` : ''}
      </div>
    </div>
  )
}
