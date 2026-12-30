// 渠道详情弹窗(所有类型共用)。这里只管逻辑:账号信息的读取与刷新、领取、额度重置、
// 模型实测 / 增删 / 获取、模型映射、运行状态重置与冷却解除。版式在 DetailLayout
// (运行状态带 + 折叠的渠道配置)与 DetailModels(模型区),中间的账号区各类型一个面板:
// ZCode / MiniMax / Grok Build / Kimi Code / WorkBuddy / Qoder,其余类型没有账号区。
import { useEffect, useRef, useState } from 'react'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { api, errMsg, readData } from '@/lib/api'
import { Badge } from '@/components/ui/badge'
import { Dialog } from '@/components/ui/dialog'
import { sonnerToast } from '@/lib/toast'
import { isDomestic, ZCODE_CN } from './registry'
import { OnlineLoginDialog } from './OnlineLoginDialog'
import { MiniMaxAccountPanel } from './MiniMaxAccount'
import { GrokAccountPanel } from './GrokAccount'
import { KimiAccountPanel } from './KimiAccount'
import { WorkBuddyAccountPanel } from './WorkBuddyAccount'
import { QoderAccountPanel } from './QoderAccount'
import { ZcodeAccountPanel, type ZcodeAccountInfo } from './ZcodeAccount'
import { DetailLayout } from './DetailLayout'
import { ModelsSection } from './DetailModels'
import {
  Tag, hasData, readAccountCache, writeAccountCache, type AccountPanelError,
} from './AccountPanelShared'
import { ModelPickerDialog, mergeModels } from './ModelPicker'
import { toMapping, type ModelMapping, type ModelTest } from './ModelMapping'
import { type ChannelCapacity, type ProviderDetail } from './types'

/// 北京时间是否处于周末额度窗口(与后端 is_off_peak 同口径:
/// 周五 23:00 至周一 09:00,含周六/周日全天。工作日夜间不在窗)。
function beijingOffPeakNow(): boolean {
  const now = new Date(Date.now() + 8 * 3600 * 1000)
  const day = now.getUTCDay() // 0=周日 … 6=周六
  const h = now.getUTCHours()
  if (day === 0 || day === 6) return true
  if (day === 5) return h >= 23
  if (day === 1) return h < 9
  return false
}

/// GLM-5.4(大小写与分隔符不敏感)。GLM-5.40 这类更长版本号不算。
function isGlm54(model: string): boolean {
  const norm = model.toLowerCase().replace(/[^a-z0-9]/g, '')
  const i = norm.indexOf('glm54')
  if (i < 0) return false
  const next = norm.charAt(i + 5)
  return next === '' || !/[0-9]/.test(next)
}

/// 映射表的规范形态(键排序后序列化):服务端把键按字典序回,比较时不看插入顺序。
const canonMapping = (v: unknown): string => {
  const m = toMapping(v)
  return JSON.stringify(Object.keys(m).sort().map((k) => [k, m[k]]))
}

// ---- 详情 ----

export function ChannelDetailDialog({ target, cap, management, onClose, onDone, onClaim, claiming }: {
  cap?: ChannelCapacity
  management: React.ReactNode
  target: ProviderDetail
  onClose: () => void
  onDone: () => void
  onClaim: (id: string, name: string) => Promise<boolean>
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
  const oauthKind = isGrok || isKimi
  const [mmInfo, setMmInfo] = useState<Record<string, unknown> | null>(() =>
    isMiniMax ? readAccountCache('minimax', target.id) : null,
  )
  const [mmBusy, setMmBusy] = useState(false)
  const [oauthInfo, setOauthInfo] = useState<Record<string, unknown> | null>(() =>
    isGrok || isKimi ? readAccountCache(isGrok ? 'grok' : 'kimi', target.id) : null,
  )
  const [oauthError, setOauthError] = useState<AccountPanelError | null>(null)
  const [oauthBusy, setOauthBusy] = useState(false)
  // MiniMax / Grok / Kimi:第一次读缓存还没回来时面板画骨架
  const [accountLoaded, setAccountLoaded] = useState(() =>
    isMiniMax ? !!readAccountCache('minimax', target.id)
      : isGrok ? !!readAccountCache('grok', target.id)
        : isKimi ? !!readAccountCache('kimi', target.id)
          : true,
  )
  const [resetBusy, setResetBusy] = useState<string | null>(null)
  const [fetching, setFetching] = useState(false)
  const [authorizingZcode, setAuthorizingZcode] = useState(false)
  const [pullingModels, setPullingModels] = useState(false)
  // 拉到上游目录后弹出的勾选窗(确认后才写回渠道)
  const [modelPicker, setModelPicker] = useState<string[] | null>(null)
  const [clearingCooldown, setClearingCooldown] = useState(false)
  const [resetting, setResetting] = useState(false)
  const [savingModels, setSavingModels] = useState(false)
  // 每秒刷新一次的当前时间(冷却剩余时间的倒计时用)
  const [now, setNow] = useState(() => Date.now())
  useEffect(() => {
    const t = window.setInterval(() => setNow(Date.now()), 1000)
    return () => window.clearInterval(t)
  }, [])
  // 只传客户端请求的模型名，别名由后端按渠道解析。
  const [modelTests, setModelTests] = useState(() => new Map<string, ModelTest>())

  // 模型映射(请求的模型名 → 发往上游的模型名):详情里直接改,编辑器先按新值显示。
  // 保存期间及其之后,列表自动刷新带回的旧值不覆盖本地(服务端把键按字典序回,
  // 比较先排序);失败才退回。
  const [mapping, setMapping] = useState<ModelMapping>(() => toMapping(target.model_mapping))
  const [savingMapping, setSavingMapping] = useState(false)
  const mappingInFlight = useRef<string | null>(null)
  useEffect(() => {
    const incoming = canonMapping(target.model_mapping)
    if (mappingInFlight.current && incoming !== mappingInFlight.current) return
    mappingInFlight.current = null
    setMapping(toMapping(target.model_mapping))
  }, [target.model_mapping])

  const invalidate = onDone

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
        writeAccountCache(prefix, target.id, r.data)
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
    queryFn: () => readData<{ fetched_at?: string | null; info?: ZcodeAccountInfo | null }>(
      `/api/providers/${target.id}/zcode/account-info`),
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
    if (!isMiniMax && !oauthKind) return
    let alive = true
    let inflight = false
    let first = true
    const prefix = isMiniMax ? 'minimax' : isGrok ? 'grok' : 'kimi'
    const path = `/api/providers/${target.id}/${prefix}/account-info`
    const load = async () => {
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
      } catch {
        // 轮询出错不打扰:下一轮再试
      } finally {
        inflight = false
        // 首次读完就撤骨架:没数据的话面板显示空态与「获取账号信息」
        if (first) {
          first = false
          if (alive) setAccountLoaded(true)
        }
      }
    }
    void load()
    const t = window.setInterval(() => { void load() }, 30000)
    return () => {
      alive = false
      window.clearInterval(t)
    }
  }, [isMiniMax, oauthKind, isGrok, target.id])

  // 上游目录里还没加入渠道清单的模型:只提醒,不自动改渠道 models(刷新账号
  // 信息也不改);要同步就点「获取模型」勾选——勾选窗默认只勾现有的,删掉的不会
  // 自己回来。
  const upstreamModels = (() => {
    const raw = isZcode
      ? cached.data?.info?.models
      : isMiniMax
        ? mmInfo?.models
        : oauthKind
          ? oauthInfo?.models
          : null
    return Array.isArray(raw) ? raw.filter((m): m is string => typeof m === 'string' && m.trim() !== '') : []
  })()
  const currentModelsLower = new Set((target.models ?? []).map((m) => m.toLowerCase()))
  const newUpstreamModels = upstreamModels.filter((m) => !currentModelsLower.has(m.toLowerCase()))

  const refreshInfo = async (silent = false) => {
    setFetching(true)
    try {
      const r = await api<ZcodeAccountInfo & { name_updated: boolean }>(
        'POST', `/api/providers/${target.id}/zcode/account-info`)
      if (r.ok) {
        if (!silent) {
          // 刷新账号信息不改动模型清单(用户删掉的模型不该刷一下就回来);上游目录只进
          // 缓存,「模型」区会提醒有哪些没加入,要加就在「获取模型」里勾选。
          if (r.data.warnings?.length) {
            sonnerToast.warning('部分账号信息未能更新，请查看渠道详情中的提示')
          } else {
            sonnerToast.success(`${target.name} 的账号与额度已更新`)
          }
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
  // 手动添加(可逗号分隔多个)与逐个删除:不必进「编辑」弹窗。
  const addNames = (items: string[]) => {
    if (items.length === 0) return
    const current = target.models ?? []
    const next = mergeModels(current, items)
    if (next.length === current.length) return sonnerToast.info('这些模型已在清单里')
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
        setModelTests(new Map())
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

  const testOne = async (model: string) => {
    const current = modelTests.get(model)
    if (savingMapping || (current && current.result === undefined)) return
    const pending: ModelTest = {}
    setModelTests((prev) => new Map(prev).set(model, pending))
    let result: string | undefined
    try {
      // 手动测试在闲时窗口会先到免费通道排队(默认预算 90s)再回退订阅通道,
      // 实测可达 100s 以上——套默认 30s 超时会在后端还在排队时显示网络错误。
      const r = await api<{ ok?: boolean; status?: number; error?: string; snippet?: string }>(
        'POST', `/api/providers/${target.id}/model-tests`, { model, message: '回复两个字:成功', stream: false }, 300000)
      if (r.ok) {
        const d = r.data
        result = d.ok
          ? `✓ ${(d.snippet || '').slice(0, 30)}`
          : (d.error || `上游 ${d.status ?? ''}`)
        if (d.ok) sonnerToast.success(`${target.name} · ${model}:调用成功`)
        else sonnerToast.warning(`${target.name} · ${model}:${result}`)
      } else {
        result = errMsg(r)
        sonnerToast.error(`${target.name} · ${model} 测试失败:${result}`)
      }
    } finally {
      setModelTests((prev) => {
        // 映射变更前发出的请求不能覆盖新测试。
        if (prev.get(model) !== pending) return prev
        const next = new Map(prev)
        if (result === undefined) next.delete(model)
        else next.set(model, { result })
        return next
      })
    }
  }

  const info = cached.data?.info
  const models = target.models ?? []
  const offPeak = domestic && beijingOffPeakNow()
  // GLM-5.4 在周末窗口走 1 亿额度,其余模型(含已结束的 GLM-5.3-Flash)不标。
  const laneBadge = domestic ? (m: string) => {
    if (!isGlm54(m)) return null
    return offPeak ? (
      <Badge tone="success" title="周五 23:00–周一 09:00 优先走 1 亿额度">周末额度</Badge>
    ) : (
      <Tag title="窗口外走订阅额度">订阅</Tag>
    )
  } : undefined

  const account = isZcode ? (
    <ZcodeAccountPanel
      info={info} loading={cached.isLoading} fetching={fetching} fetchedAt={cached.data?.fetched_at}
      domestic={domestic} claiming={claiming.has(target.id)} resetBusy={resetBusy}
      onRefresh={() => void refreshInfo()}
      onAuthorize={() => setAuthorizingZcode(true)}
      onClaim={async () => { if (await onClaim(target.id, target.name)) await refreshInfo(true) }}
      onReset={(t) => void useReset(t)}
    />
  ) : isMiniMax ? (
    <MiniMaxAccountPanel
      info={mmInfo} loading={!accountLoaded} busy={mmBusy}
      onCheckin={() => void claimCheckin()}
      onRefresh={() => void refreshMiniMax()}
    />
  ) : isGrok ? (
    <GrokAccountPanel info={oauthInfo} loading={!accountLoaded} error={oauthError} busy={oauthBusy} onRefresh={() => void refreshOAuthAccount()} />
  ) : isKimi ? (
    <KimiAccountPanel info={oauthInfo} loading={!accountLoaded} error={oauthError} busy={oauthBusy} onRefresh={() => void refreshOAuthAccount()} />
  ) : isWorkBuddy ? (
    <WorkBuddyAccountPanel id={target.id} onUpdated={invalidate} />
  ) : isQoder ? (
    <QoderAccountPanel id={target.id} onUpdated={invalidate} />
  ) : null

  return (
    <Dialog open onOpenChange={onClose}>
      <DetailLayout
        target={target} now={now}
        cap={cap} account={account} management={management}
        resetting={resetting} clearingCooldown={clearingCooldown}
        onResetState={() => void resetState()}
        onClearCooldown={() => void clearCooldown()}
      >
        <ModelsSection
          models={models}
          modelTests={modelTests}
          onTest={testOne}
          onRemove={removeModel}
          onAdd={addNames}
          saving={savingModels}
          onPull={() => void pullModels()}
          pulling={pullingModels}
          upstreamNew={newUpstreamModels}
          onSync={() => setModelPicker(upstreamModels)}
          mapping={mapping}
          onSaveMapping={(next) => void saveMapping(next)}
          savingMapping={savingMapping}
          badgeOf={laneBadge}
          note={domestic ? '周末窗口（周五 23:00–周一 09:00）GLM-5.4 优先用 1 亿额度' : undefined}
        />
      </DetailLayout>
      {authorizingZcode && (
        <OnlineLoginDialog
          def={ZCODE_CN}
          zcodeTarget={{ id: target.id, name: target.name, domestic }}
          onClose={() => setAuthorizingZcode(false)}
          onDone={() => {
            setAuthorizingZcode(false)
            void refreshInfo()
          }}
        />
      )}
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
    </Dialog>
  )
}
