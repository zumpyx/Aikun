// 自定义渠道(通用表单)与 DeepSeek 的添加 / 编辑弹窗。传入内置定义时协议、
// 地址由适配器决定,表单不展示;编辑态一律以库存值构造请求体,只发变更字段。
// ZCode / MiniMax / Kimi / Grok 的凭证是逐行粘贴批量建号,见 AccountBatchDialog;
// 它们的编辑也走这里。
import { useEffect, useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { api, errMsg } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Dialog, DialogContent } from '@/components/ui/dialog'
import { Input, Textarea } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { sonnerToast } from '@/lib/toast'
import { PROXY_KEEP, ProxyField } from './ProxyField'
import { ModelsEditor, mergeModels, splitModelInput } from './ModelPicker'
import { ModelMappingEditor, toMapping, type ModelMapping } from './ModelMapping'
import { QUICK_FILLS, isOAuthManaged, type BuiltinDef, type QuickFill } from './registry'
import type { ProviderDetail } from './types'

interface FormState {
  name: string
  note: string
  website: string
  kind: string
  protocols: string[]
  defaultProtocol: string
  urlOpenai: string
  urlAnthropic: string
  balanceUrl: string
  key: string
  models: string
  priority: string
  weight: string
  retries: string
  timeout: string
  /** '' = 直连;PROXY_KEEP = 不改动;其余 = 代理 URL */
  proxy: string
  /** 模型映射:请求的模型名 → 发往上游的模型名 */
  mapping: ModelMapping
  modelsAuto: string
  modelsStatus: string
  balanceStatus: string
  /** 最近一次从上游拉到的模型目录(未拉过为 null) */
  fetched: string[] | null
  fetching: boolean
  /** 每渠道冷却时长覆盖(秒);0 = 全局默认 */
  rateLimitCooldown: string
  quotaCooldown: string
  /** 每渠道每日/每月 Token 预算;0 = 不限制 */
  dailyBudget: string
  monthlyBudget: string
}

const toInt = (v: string, d: number) => { const n = parseInt(v, 10); return Number.isNaN(n) ? d : n }
const toNum = (v: string, d: number) => { const n = parseFloat(v); return Number.isNaN(n) ? d : n }
const keyList = (v: string) => v.split('\n').map((s) => s.trim()).filter(Boolean)
const modelList = (v: string) => v.split(',').map((s) => s.trim()).filter(Boolean)

function initialForm(def: BuiltinDef | null, editing: ProviderDetail | null): FormState {
  const protocols = editing?.protocols?.length ? editing.protocols : def ? [...def.protocols] : ['openai']
  // OAuth 托管类型(Grok Build / Kimi Code):粘贴的 refresh token 不能在表单里换发
  // (见 registry.isOAuthManaged),没有「填 Key 后自动拉模型」这一步——新建时直接
  // 把内置默认目录摆进输入框,建好后在「详情」里带 provider_id 拉。
  const oauthDefaults = !editing && def && isOAuthManaged(def.kind) ? def.defaultModels ?? [] : []
  return {
    name: editing?.name ?? def?.name ?? '',
    note: editing?.note ?? '',
    website: editing?.website_url ?? def?.website_url ?? '',
    // 新建内置渠道落库为该内置类型;编辑态保持库存值不动
    kind: editing
      ? (editing.channel_kind && editing.channel_kind !== 'generic' ? editing.channel_kind : '')
      : (def?.kind ?? ''),
    protocols,
    defaultProtocol: editing?.default_protocol || protocols[0],
    urlOpenai: editing?.openai_base_url ?? def?.openai_base_url ?? '',
    urlAnthropic: editing?.anthropic_base_url ?? def?.anthropic_base_url ?? '',
    balanceUrl: editing?.balance_url ?? def?.balance_url ?? '',
    key: '',
    models: editing ? (editing.models ?? []).join(', ') : oauthDefaults.join(', '),
    priority: String(editing?.priority ?? 0),
    weight: String(editing?.weight ?? 1.0),
    retries: String(editing?.max_retries ?? 3),
    timeout: String(editing?.timeout_secs ?? 120),
    // 新建:内置定义带了默认代理就用它(Grok Build 默认 7897),否则直连;编辑态不改动
    proxy: editing ? PROXY_KEEP : (def?.defaultProxy ?? ''),
    mapping: toMapping(editing?.model_mapping),
    modelsAuto: '',
    fetched: null,
    fetching: false,
    rateLimitCooldown: String(editing?.rate_limit_cooldown_secs ?? 0),
    quotaCooldown: String(editing?.quota_cooldown_secs ?? 0),
    dailyBudget: String(editing?.daily_token_budget ?? 0),
    monthlyBudget: String(editing?.monthly_token_budget ?? 0),
    modelsStatus: def && !editing
      ? oauthDefaults.length > 0
        ? `默认 ${oauthDefaults.join(' / ')};创建后在「详情」里点「获取模型」同步上游目录`
        : '填入 API Key 后会自动从官方拉取最新模型'
      : '',
    balanceStatus: '',
  }
}

function validate(form: FormState, batch: boolean, editing: ProviderDetail | null, def: BuiltinDef | null) {
  if (!def && form.protocols.length === 0) return '请至少勾选一个支持协议'
  if (!form.name.trim()) return batch ? '请填写基础名称' : '请填写名称'
  if (batch && keyList(form.key).length === 0) return '请至少填写一个 API Key(每行一个)'
  if (!batch && !editing && !form.key.trim()) return '请填写名称和 API Key'
  if (!def) {
    const hasOpenai = form.protocols.includes('openai') || form.protocols.includes('responses')
    if (hasOpenai && !form.urlOpenai.trim()) return '已勾选 OpenAI/Responses 协议，请填写 Base URL'
    if (form.protocols.includes('anthropic') && !form.urlAnthropic.trim()) return '已勾选 Anthropic 协议，请填写 Base URL'
  }
  return null
}

function buildBody(form: FormState, batch: boolean, def: BuiltinDef | null, editing: ProviderDetail | null): Record<string, unknown> {
  // 新建内置渠道:协议 / 地址 / 余额地址取内置定义;编辑态一律用库存值。
  const d = def && !editing ? def : null
  const typedModels = modelList(form.models)
  const body: Record<string, unknown> = {
    name: form.name.trim(),
    // 备注带区域标记([国内])的内置渠道不开放改备注:原样带回,不进 diff。
    note: def?.note && editing ? (editing.note ?? '') : form.note.trim(),
    website_url: form.website.trim(),
    channel_kind: form.kind,
    protocols: d ? [...d.protocols] : form.protocols,
    default_protocol: d ? d.default_protocol : form.defaultProtocol,
    openai_base_url: d ? d.openai_base_url : form.urlOpenai.trim(),
    anthropic_base_url: d ? d.anthropic_base_url : form.urlAnthropic.trim(),
    balance_url: d ? (d.balance_url ?? '') : form.balanceUrl.trim(),
    // OAuth 托管类型新建时没有自动拉模型兜底:留空就用内置默认目录
    models: typedModels.length > 0 ? typedModels : d && isOAuthManaged(d.kind) ? (d.defaultModels ?? []) : typedModels,
    priority: toInt(form.priority, 0),
    weight: toNum(form.weight, 1.0),
    max_retries: toInt(form.retries, 3),
    timeout_secs: toInt(form.timeout, 120),
    // 限流 / 额度不足的冷却时长覆盖:0 = 用全局默认(上游 Retry-After 优先)
    rate_limit_cooldown_secs: Math.min(86_400, Math.max(0, toInt(form.rateLimitCooldown, 0))),
    quota_cooldown_secs: Math.min(86_400, Math.max(0, toInt(form.quotaCooldown, 0))),
    daily_token_budget: Math.max(0, toInt(form.dailyBudget, 0)),
    monthly_token_budget: Math.max(0, toInt(form.monthlyBudget, 0)),
    proxy_url: form.proxy,
  }
  if (batch) body.api_keys = keyList(form.key)
  else body.api_key = form.key
  body.model_mapping = form.mapping
  return body
}

type BatchResult = {
  providers: { id: string; name: string }[]
  failed: { index: number; message?: string; code?: string }[]
}

export function ChannelFormDialog({ def, batch = false, editing = null, onOpenChange }: {
  /** 内置定义;null = 自定义渠道(通用表单) */
  def: BuiltinDef | null
  /** 自定义渠道批量添加(每个 key 一个渠道) */
  batch?: boolean
  editing?: ProviderDetail | null
  onOpenChange: (v: boolean) => void
}) {
  const qc = useQueryClient()
  const [form, setForm] = useState(() => initialForm(def, editing))
  const [busy, setBusy] = useState(false)
  const [result, setResult] = useState<BatchResult | null>(null)
  const [testResults, setTestResults] = useState<Record<string, string>>({})
  // 备注带区域标记的内置渠道:名称即备注,不开放改备注
  const noteLocked = !!def?.note
  const invalidate = () => {
    void qc.invalidateQueries({ queryKey: ['channels'] })
    void qc.invalidateQueries({ queryKey: ['providers'] })
  }

  const save = async () => {
    const body = buildBody(form, batch, def, editing)
    const v = validate(form, batch, editing, def)
    if (v) return sonnerToast.error(v)
    setBusy(true)
    try {
      if (editing) {
        // 「保持不变」不进请求;空串(直连)= 清除代理,参与 diff
        if (body.proxy_url === PROXY_KEEP) delete body.proxy_url
        // 只发变更字段
        const upd: Record<string, unknown> = {}
        for (const k of Object.keys(body)) {
          const nv = typeof body[k] === 'object' && body[k] !== null ? JSON.stringify(body[k]) : String(body[k])
          let old: unknown = (editing as unknown as Record<string, unknown>)[k]
          if (old === null || old === undefined || old === '') {
            old = typeof body[k] === 'object' && body[k] !== null ? (Array.isArray(body[k]) ? [] : {}) : ''
          }
          const ov = typeof old === 'object' && old !== null ? JSON.stringify(old) : String(old)
          if (nv !== ov) upd[k] = body[k]
        }
        if (Object.keys(upd).length === 0) {
          sonnerToast('没有修改')
          return
        }
        const r = await api('PATCH', `/api/providers/${editing.id}`, upd)
        if (!r.ok) return sonnerToast.error(errMsg(r))
        sonnerToast.success('渠道已更新')
        onOpenChange(false)
        invalidate()
      } else if (!batch) {
        const r = await api('POST', '/api/providers', body)
        if (!r.ok) return sonnerToast.error(errMsg(r))
        sonnerToast.success('渠道已创建')
        onOpenChange(false)
        invalidate()
      } else {
        const r = await api<{ providers?: BatchResult['providers']; failed?: BatchResult['failed'] }>('POST', '/api/providers/batch', body)
        if (!r.ok && !r.data.providers) return sonnerToast.error(errMsg(r) || '批量创建失败')
        const res: BatchResult = { providers: r.data.providers ?? [], failed: r.data.failed ?? [] }
        setResult(res)
        invalidate()
        // 逐个串行连通性测试,避免瞬时打满上游
        for (const p of res.providers) {
          setTestResults((t) => ({ ...t, [p.id]: '测试中…' }))
          const tr = await api<{ status?: string; message?: string }>('POST', `/api/providers/${p.id}/tests`)
          const ok = tr.ok && tr.data.status === 'healthy'
          setTestResults((t) => ({ ...t, [p.id]: `${ok ? '✓ ' : '✗ '}${tr.data.message || tr.data.status || '测试失败'}` }))
        }
        invalidate()
      }
    } finally {
      setBusy(false)
    }
  }

  if (result) {
    return (
      <Dialog open onOpenChange={(v) => { if (!v) onOpenChange(false) }}>
        <DialogContent title={`批量创建完成:成功 ${result.providers.length} 个${result.failed.length ? `,失败 ${result.failed.length} 个` : ''}`}>
          {result.failed.length > 0 && (
            <div className="mb-2.5">
              {result.failed.map((f) => <div key={f.index} className="text-xs text-destructive">第 {f.index + 1} 个 key:{f.message || f.code || '创建失败'}</div>)}
            </div>
          )}
          <div className="max-h-72 overflow-auto text-xs">
            {result.providers.map((p) => (
              <div key={p.id} className={`py-1 ${testResults[p.id]?.startsWith('✓') ? 'text-emerald-600' : ''}`}>
                {p.name} <span className={testResults[p.id]?.startsWith('✓') ? 'text-emerald-600' : testResults[p.id]?.startsWith('✗') ? 'text-destructive' : 'text-muted-foreground'}>{testResults[p.id] ?? '测试排队中…'}</span>
              </div>
            ))}
          </div>
          <div className="mt-4 flex justify-end">
            <Button onClick={() => onOpenChange(false)}>关闭</Button>
          </div>
        </DialogContent>
      </Dialog>
    )
  }

  return (
    <Dialog open onOpenChange={onOpenChange}>
      <DialogContent title={editing ? `编辑 · ${editing.name}` : def ? `添加${def.label}渠道` : batch ? '批量添加自定义渠道' : '添加自定义渠道'}>
        <form onSubmit={(e) => { e.preventDefault(); void save() }}>
          <ChannelFormFields form={form} setForm={setForm} batch={batch} def={def} editing={editing} noteLocked={noteLocked} />
          <div className="mt-4 flex justify-end gap-2">
            <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>取消</Button>
            <Button type="submit" disabled={busy}>
              {busy ? '请稍候…' : editing ? '保存' : batch ? '批量创建' : '创建'}
            </Button>
          </div>
        </form>
      </DialogContent>
    </Dialog>
  )
}

function ChannelFormFields({ form, setForm, batch, def, editing, noteLocked }: {
  form: FormState
  setForm: (updater: (f: FormState) => FormState) => void
  batch: boolean
  def: BuiltinDef | null
  editing: ProviderDetail | null
  noteLocked: boolean
}) {
  // OAuth 托管类型按表单里的 kind 判定(新建取内置定义、编辑取库存值)
  const oauthManaged = isOAuthManaged(form.kind)
  const urlFor = (proto: string) => (proto === 'anthropic' ? form.urlAnthropic.trim() || form.urlOpenai.trim() : form.urlOpenai.trim() || form.urlAnthropic.trim())
  const applyQuickFill = (q: QuickFill) => setForm((f) => {
    // 只在名称 / 官网还是空或是别的常用地址的值时才覆盖
    const isFillName = !f.name.trim() || QUICK_FILLS.some((x) => x.name === f.name.trim())
    const isFillSite = !f.website.trim() || QUICK_FILLS.some((x) => x.website_url === f.website.trim())
    return {
      ...f,
      defaultProtocol: q.protocol,
      protocols: [q.protocol],
      urlOpenai: q.protocol === 'anthropic' ? '' : q.base_url,
      urlAnthropic: q.protocol === 'anthropic' ? q.base_url : '',
      name: isFillName ? q.name : f.name,
      website: isFillSite ? q.website_url : f.website,
    }
  })

  // 从上游拉模型目录。explicit=true 是用户点「获取模型列表」:拉到后由
  // ModelsEditor 弹出勾选窗,不直接改动清单;false 是填 Key 后的自动拉取:
  // 人没改过模型框时直接整表填入(一键获取),改过就不动。
  const fetchUpstream = async (explicit: boolean): Promise<string[] | null> => {
    const proto = form.protocols.includes(form.defaultProtocol) ? form.defaultProtocol : 'openai'
    const apiKey = batch ? keyList(form.key)[0] ?? '' : form.key.trim()
    // OAuth 托管类型(Grok Build / Kimi Code)的凭证是 refresh token:拿它换 access token
    // 会把它轮换掉。新建态(粘贴的那份)与编辑态新填凭证时都不在这里拉——前者提示
    // 先创建,后者提示先保存;编辑态没填新凭证时带 provider_id 走库存值,由网关换发
    // 并把轮换后的新值写回渠道,这条路径是安全的。
    if (oauthManaged && (apiKey.length > 0 || !editing?.id)) {
      setForm((f) => ({
        ...f,
        modelsStatus: editing?.id
          ? '已填入新的 refresh token:请先保存,再到「详情」里点「获取模型」'
          : '订阅渠道请先创建,再到「详情」里点「获取模型」',
      }))
      return null
    }
    if (apiKey.length < 8 && !editing?.id) {
      setForm((f) => ({ ...f, modelsStatus: def ? '填入 API Key 后会自动从官方拉取最新模型' : '' }))
      return null
    }
    if (!apiKey && !editing?.id) return null
    setForm((f) => ({ ...f, modelsStatus: '正在获取最新模型…', fetching: true }))
    try {
      const r = await api<{ models?: string[] }>('POST', '/api/providers/fetch-models', {
        base_url: def ? (def.anthropic_base_url || def.openai_base_url) : urlFor(proto),
        api_key: apiKey,
        protocol: proto,
        proxy_url: form.proxy === PROXY_KEEP ? '' : form.proxy.trim(),
        channel_kind: def ? def.kind : form.kind,
        // provider_id 只在编辑态带(回退库存密钥/代理)。生成路由按 spec 校验,
        // 该字段是非空 string:新建态发 null 会被 422 request_validation_failed 拒绝。
        ...(editing?.id ? { provider_id: editing.id } : {}),
      })
      if (r.ok && (r.data.models ?? []).length > 0) {
        const list = r.data.models!
        const text = list.join(', ')
        setForm((f) => ({
          ...f,
          fetched: list,
          modelsStatus: `已获取 ${list.length} 个模型（官方当前列表），可勾选只保留要开放的`,
          // 自动拉取且人没改过模型框:一键填入全部
          ...(!explicit && !(f.models.trim() && f.models.trim() !== f.modelsAuto)
            ? { models: mergeModels(splitModelInput(f.models), list).join(', '), modelsAuto: text }
            : {}),
        }))
        return list
      }
      setForm((f) => ({ ...f, modelsStatus: errMsg(r) || '未能获取模型列表，可点「获取模型列表」重试' }))
      return null
    } finally {
      setForm((f) => ({ ...f, fetching: false }))
    }
  }

  // 填入 Key 后防抖自动拉取(人手改过模型框则不覆盖)。放在 effect 里:
  // onChange 的闭包拿到的是变更前那次渲染的 form(粘贴时 Key 还是空串),
  // 从那里调 pullModels 会被"Key 太短"的前置判断拦掉,自动拉取从不触发。
  // 只跟 key 变化触发;pullModels 用的是 key 变化那次渲染的表单值。
  useEffect(() => {
    // OAuth 托管类型不自动拉:填 Key 就是填了一份 refresh token,一拉就把它轮换掉了
    if (oauthManaged || !form.key.trim()) return
    const t = window.setTimeout(() => {
      const manual = form.models.trim() && form.models.trim() !== form.modelsAuto
      if (!manual) void fetchUpstream(false)
    }, 600)
    return () => window.clearTimeout(t)
  }, [form.key])

  const pullBalance = async () => {
    const url = def?.balance_url ?? form.balanceUrl.trim()
    if (!url) return setForm((f) => ({ ...f, balanceStatus: '未配置余额地址，不支持查询' }))
    const apiKey = batch ? keyList(form.key)[0] ?? '' : form.key.trim()
    setForm((f) => ({ ...f, balanceStatus: '正在查询余额…' }))
    const r = await api<Record<string, unknown>>('POST', '/api/providers/fetch-balance', {
      balance_url: url,
      api_key: apiKey,
      ...(editing?.id ? { provider_id: editing.id } : {}),
    })
    if (r.ok) {
      const infos = (r.data as { balance_infos?: Array<{ currency?: string; total_balance?: string }> }).balance_infos
      const text = infos?.length
        ? infos.map((i) => `${i.currency ?? ''} ${i.total_balance ?? ''}`.trim()).join(' · ')
        : JSON.stringify(r.data)
      setForm((f) => ({ ...f, balanceStatus: text || '已返回' }))
    } else {
      setForm((f) => ({ ...f, balanceStatus: errMsg(r) || '查询失败' }))
    }
  }

  const activeFill = QUICK_FILLS.find((q) => q.base_url === form.urlOpenai.trim() && q.name === form.name.trim())

  return (
    <div className="space-y-3.5">
      {def && (
        <p className="text-xs text-muted-foreground">
          {def.hint}
          {def.docs_url && <> · <a className="text-primary hover:underline" href={def.docs_url} target="_blank" rel="noopener">文档</a></>}
        </p>
      )}
      {!def && !editing && (
        <div className="space-y-1.5">
          <Label>常用地址(点一下自动填写,仍可修改)</Label>
          <div className="flex flex-wrap gap-1.5">
            {QUICK_FILLS.map((q) => (
              <button
                key={q.id}
                type="button"
                onClick={() => applyQuickFill(q)}
                className={`rounded-full border px-3 py-1 text-xs font-medium transition-colors ${activeFill?.id === q.id ? 'border-primary bg-primary/10 text-primary' : 'border-border text-muted-foreground hover:bg-muted'}`}
              >
                {q.name}
              </button>
            ))}
          </div>
        </div>
      )}
      <div className="grid grid-cols-2 gap-3">
        <div className="space-y-1.5"><Label>名称{noteLocked ? '(即备注)' : ''}</Label><Input value={form.name} onChange={(e) => setForm((f) => ({ ...f, name: e.target.value }))} placeholder={batch ? '基础名称(自动编号 -01..)' : '例如: OpenAI'} /></div>
        {!noteLocked && <div className="space-y-1.5"><Label>备注</Label><Input value={form.note} onChange={(e) => setForm((f) => ({ ...f, note: e.target.value }))} /></div>}
      </div>
      {noteLocked && (
        <p className="text-xs text-muted-foreground">列表里显示的就是这个名称;自动生成的 zcode- 前缀名会在获取账号信息时回填为账号标识,手动改过后不再覆盖。</p>
      )}
      <div className="space-y-1.5"><Label>官网地址</Label><Input value={form.website} onChange={(e) => setForm((f) => ({ ...f, website: e.target.value }))} placeholder="https://..." /></div>
      {!def && (
        <>
          <div className="space-y-2">
            <Label>协议类型</Label>
            <div className="flex flex-wrap gap-3 text-sm">
              {([
                ['openai', 'OpenAI 对话'],
                ['responses', 'OpenAI Responses'],
                ['anthropic', 'Anthropic'],
              ] as const).map(([t, label]) => (
                <label key={t} className="flex items-center gap-1.5">
                  <input
                    type="radio"
                    checked={form.defaultProtocol === t}
                    onChange={() => setForm((f) => ({
                      ...f,
                      protocols: [t],
                      defaultProtocol: t,
                    }))}
                  />
                  {label}
                </label>
              ))}
            </div>
          </div>
          <div className="space-y-1.5">
            <Label>Base URL</Label>
            <Input
              value={form.defaultProtocol === 'anthropic' ? form.urlAnthropic : form.urlOpenai}
              onChange={(e) => setForm((f) => (
                f.defaultProtocol === 'anthropic'
                  ? { ...f, urlAnthropic: e.target.value, urlOpenai: '' }
                  : { ...f, urlOpenai: e.target.value, urlAnthropic: '' }
              ))}
              placeholder={form.defaultProtocol === 'anthropic' ? 'https://api.anthropic.com' : 'https://api.example.com/v1'}
            />
          </div>
          <div className="space-y-1.5">
            <Label>余额地址（可选）</Label>
            <Input
              value={form.balanceUrl}
              onChange={(e) => setForm((f) => ({ ...f, balanceUrl: e.target.value }))}
              placeholder="不填则不支持查余额，例如 https://api.example.com/user/balance"
            />
          </div>
        </>
      )}
      {batch ? (
        <div className="space-y-1.5">
          <Label>API Keys(每行一个,每个 key 建一个渠道)</Label>
          <Textarea rows={4} className="font-mono text-xs" value={form.key} onChange={(e) => setForm((f) => ({ ...f, key: e.target.value }))} placeholder={'sk-aaa\nsk-bbb\nsk-ccc'} />
        </div>
      ) : (
        <div className="space-y-1.5">
          <Label>API Key{editing ? '（留空不修改）' : ''}</Label>
          <Input
            type="password"
            value={form.key}
            onChange={(e) => setForm((f) => ({ ...f, key: e.target.value }))}
            placeholder={oauthManaged && editing ? '留空不修改;更换凭证请粘贴新的 refresh token' : def?.keyPlaceholder ?? 'sk-...'}
          />
        </div>
      )}
      <ModelsEditor
        models={modelList(form.models)}
        onChange={(ms) => setForm((f) => ({ ...f, models: ms.join(', ') }))}
        fetched={form.fetched}
        onFetch={() => fetchUpstream(true)}
        fetching={form.fetching}
        hint={form.modelsStatus || (oauthManaged ? '留空则使用默认模型' : undefined)}
      />
      <div className="space-y-1.5">
        <div className="flex items-center justify-between">
          <Label>模型映射（可选）</Label>
          <span className="text-xs text-muted-foreground">已设 {Object.keys(form.mapping).length} 个</span>
        </div>
        <ModelMappingEditor
          mapping={form.mapping}
          models={modelList(form.models)}
          onChange={(m) => setForm((f) => ({ ...f, mapping: m }))}
        />
      </div>
      {(def?.balance_url || form.balanceUrl.trim()) && (
        <div className="flex items-center gap-2">
          <Button type="button" variant="outline" onClick={() => void pullBalance()}>查询余额</Button>
          {form.balanceStatus && <span className="text-xs text-muted-foreground">{form.balanceStatus}</span>}
        </div>
      )}
      <div className="grid grid-cols-4 gap-3">
        <div className="space-y-1.5"><Label>优先级</Label><Input type="number" value={form.priority} onChange={(e) => setForm((f) => ({ ...f, priority: e.target.value }))} /></div>
        <div className="space-y-1.5"><Label>权重</Label><Input type="number" step="0.1" value={form.weight} onChange={(e) => setForm((f) => ({ ...f, weight: e.target.value }))} /></div>
        <div className="space-y-1.5"><Label>最大重试</Label><Input type="number" value={form.retries} onChange={(e) => setForm((f) => ({ ...f, retries: e.target.value }))} /></div>
        <div className="space-y-1.5"><Label>超时(秒)</Label><Input type="number" value={form.timeout} onChange={(e) => setForm((f) => ({ ...f, timeout: e.target.value }))} /></div>
      </div>
      <div className="grid grid-cols-2 gap-3">
        <div className="space-y-1.5">
          <Label>限流后冷却(秒)</Label>
          <Input type="number" min={0} max={86400} value={form.rateLimitCooldown} onChange={(e) => setForm((f) => ({ ...f, rateLimitCooldown: e.target.value }))} />
        </div>
        <div className="space-y-1.5">
          <Label>额度不足后冷却(秒)</Label>
          <Input type="number" min={0} max={86400} value={form.quotaCooldown} onChange={(e) => setForm((f) => ({ ...f, quotaCooldown: e.target.value }))} />
        </div>
      </div>
      <p className="text-xs text-muted-foreground">上游限流(429)或额度不足(402 / 余额不足)时渠道临时退出选路,到期自动恢复;0 = 用全局默认(限流 5 分钟、额度不足 10 分钟),上游给了 Retry-After 或错误体写了重置时间则以它为准。</p>
      <div className="grid grid-cols-2 gap-3">
        <div className="space-y-1.5">
          <Label>每日 Token 预算</Label>
          <Input type="number" min={0} value={form.dailyBudget} onChange={(e) => setForm((f) => ({ ...f, dailyBudget: e.target.value }))} />
        </div>
        <div className="space-y-1.5">
          <Label>每月 Token 预算</Label>
          <Input type="number" min={0} value={form.monthlyBudget} onChange={(e) => setForm((f) => ({ ...f, monthlyBudget: e.target.value }))} />
        </div>
      </div>
      <p className="text-xs text-muted-foreground">预算用于没有上游额度接口的渠道估算剩余量(0 = 不限制,按 UTC 零点/月初重置);用量从请求日志聚合。剩余偏低时该渠道会自动降权,其它渠道优先。</p>
      <ProxyField
        initial={editing ? PROXY_KEEP : (def?.defaultProxy ?? '')}
        onChange={(v) => setForm((f) => ({ ...f, proxy: v ?? PROXY_KEEP }))}
        hint={[
          editing?.proxy_url ? `当前 ${editing.proxy_url}` : '',
          def?.proxyIgnored ? '该类型一律直连,选了代理也会被网关忽略' : '',
        ].filter(Boolean).join(' · ') || undefined}
      />
    </div>
  )
}
