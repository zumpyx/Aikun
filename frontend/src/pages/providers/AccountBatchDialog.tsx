// ZCode / MiniMax / Kimi Code / Grok Build 的添加账号弹窗:凭证逐行粘贴,每个凭证建
// 一个渠道(账号)。协议 / 地址 / 备注取内置定义;推荐入口是「在线登录」(见
// OnlineLoginDialog)。
import { useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { api, errMsg } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Dialog, DialogContent } from '@/components/ui/dialog'
import { Input, Textarea } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { sonnerToast } from '@/lib/toast'
import { ProxyField } from './ProxyField'
import { ModelsEditor } from './ModelPicker'
import { isOAuthManaged, type BuiltinDef } from './registry'

const keyList = (v: string) => v.split('\n').map((s) => s.trim()).filter(Boolean)

export function AccountBatchDialog({ def, onOpenChange, onOnlineLogin }: {
  def: BuiltinDef
  onOpenChange: (v: boolean) => void
  /** 切到「在线登录」弹窗 */
  onOnlineLogin: () => void
}) {
  const qc = useQueryClient()
  // OAuth 托管类型(Grok Build / Kimi Code):粘贴的是 refresh token,不能在表单里
  // 换发(见 registry.isOAuthManaged),所以这里不拉模型,用内置默认目录建渠道。
  const oauthManaged = isOAuthManaged(def.kind)
  const [keys, setKeys] = useState('')
  // 新建时的代理初值:Grok Build 默认 7897,其余直连(ProxyField 挂载后会再同步一次)
  const [proxyUrl, setProxyUrl] = useState(def.defaultProxy ?? '')
  const [models, setModels] = useState<string[]>([])
  // 最近一次从上游拉到的目录(勾选窗用;未拉过为 null)
  const [fetched, setFetched] = useState<string[] | null>(null)
  const [fetching, setFetching] = useState(false)
  const [modelsStatus, setModelsStatus] = useState(
    def.kind === 'zcode'
      ? '可留空。建号后会自动获取账号信息并写入模型'
      : oauthManaged
        ? `可留空,默认 ${def.defaultModels?.join(' / ') ?? '-'};建好后在「详情」里点「获取模型」同步上游目录`
        : def.defaultModels
          ? `可留空,默认 ${def.defaultModels.join(' / ')}`
          : '可留空',
  )
  const [priority, setPriority] = useState('0')
  const [weight, setWeight] = useState('1.0')
  const [busy, setBusy] = useState(false)

  // 拉上游目录;成功返回目录(ModelsEditor 随即弹勾选窗),失败返回 null。
  const pullModels = async (): Promise<string[] | null> => {
    if (oauthManaged) {
      // 拿粘贴的 refresh token 去 /models 换发一次就会把它轮换掉,新值又没处落库
      setModelsStatus('订阅渠道请先创建,再到「详情」里点「获取模型」')
      return null
    }
    const key = keyList(keys)[0]
    if (!key) {
      setModelsStatus('请先粘贴凭证')
      return null
    }
    setFetching(true)
    setModelsStatus('正在从上游获取模型…')
    try {
      const r = await api<{ models?: string[] }>('POST', '/api/providers/fetch-models', {
        base_url: def.anthropic_base_url || def.openai_base_url,
        api_key: key,
        protocol: def.default_protocol,
        channel_kind: def.kind,
        proxy_url: proxyUrl,
      })
      if (r.ok && (r.data.models ?? []).length > 0) {
        setFetched(r.data.models!)
        setModelsStatus(`已获取 ${r.data.models!.length} 个模型,勾选要开放的`)
        return r.data.models!
      }
      setModelsStatus(errMsg(r) || '未能获取，可手动添加')
      return null
    } finally {
      setFetching(false)
    }
  }

  const submit = async () => {
    const list = keyList(keys)
    if (list.length === 0) return sonnerToast.error('请至少粘贴一个凭证(每行一个)')
    setBusy(true)
    try {
      const parsed = models
      const r = await api<{ created?: number; failed?: { index: number; message?: string; code?: string }[] }>(
        'POST', '/api/providers/batch', {
          name: def.name,
          website_url: def.website_url,
          channel_kind: def.kind,
          protocols: def.protocols,
          default_protocol: def.default_protocol,
          openai_base_url: def.openai_base_url,
          anthropic_base_url: def.anthropic_base_url,
          api_keys: list,
          note: def.note,
          proxy_url: proxyUrl,
          models: parsed.length ? parsed : (def.defaultModels ?? []),
          priority: parseInt(priority, 10) || 0,
          weight: parseFloat(weight) || 1.0,
        })
      if (!r.ok) return sonnerToast.error(errMsg(r))
      const failed = r.data.failed ?? []
      sonnerToast.success(`批量创建完成:成功 ${r.data.created ?? 0} 个`)
      if (failed.length > 0) {
        sonnerToast.warning(`${failed.length} 个失败:${failed.slice(0, 3).map((f) => `第 ${f.index + 1} 个 ${f.message || f.code || '创建失败'}`).join(';')}`)
      }
      onOpenChange(false)
      void qc.invalidateQueries({ queryKey: ['channels'] })
      void qc.invalidateQueries({ queryKey: ['providers'] })
    } finally {
      setBusy(false)
    }
  }

  return (
    <Dialog open onOpenChange={onOpenChange}>
      <DialogContent title={`添加${def.label}账号`}>
        <form className="space-y-3.5" onSubmit={(e) => { e.preventDefault(); void submit() }}>
          <p className="text-xs text-muted-foreground">
            {def.hint}
            {def.docs_url && <> · <a className="text-primary hover:underline" href={def.docs_url} target="_blank" rel="noopener">文档</a></>}
          </p>
          {def.onlineLogin && (
            <Button type="button" variant="outline" className="w-full" onClick={onOnlineLogin}>用「在线登录」一键授权(推荐)</Button>
          )}
          <div className="space-y-1.5">
            <Label>{def.keyPlaceholder}</Label>
            <Textarea rows={4} className="font-mono text-xs" value={keys} onChange={(e) => setKeys(e.target.value)} placeholder={'凭证1\n凭证2\n凭证3'} />
          </div>
          <ProxyField
            initial={def.defaultProxy ?? ''}
            onChange={(v) => setProxyUrl(v ?? '')}
            hint={def.proxyIgnored ? '该类型一律直连,选了代理也会被网关忽略' : undefined}
          />
          {/* OAuth 托管类型不在建号前拉模型(见 pullModels);建好后在「详情」里拉 */}
          <ModelsEditor
            models={models}
            onChange={setModels}
            fetched={fetched}
            onFetch={pullModels}
            fetching={fetching}
            canFetch={!oauthManaged}
            hint={`${modelsStatus}${oauthManaged ? `;留空则使用默认模型(${def.defaultModels?.join(' / ') ?? '-'})` : ';留空则建号后自动获取'}`}
          />
          <div className="grid grid-cols-2 gap-2">
            <div className="space-y-1.5">
              <Label>优先级</Label>
              <Input type="number" value={priority} onChange={(e) => setPriority(e.target.value)} />
            </div>
            <div className="space-y-1.5">
              <Label>权重</Label>
              <Input type="number" step="0.1" value={weight} onChange={(e) => setWeight(e.target.value)} />
            </div>
          </div>
          <div className="flex justify-end gap-2 pt-2">
            <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>取消</Button>
            <Button type="submit" disabled={busy}>{busy ? '创建中…' : '批量创建'}</Button>
          </div>
        </form>
      </DialogContent>
    </Dialog>
  )
}
