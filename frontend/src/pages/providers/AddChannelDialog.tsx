// 「添加渠道」的第一步:选类型。内置应用各自有专属表单,其余走通用表单。
// 卡片按 BUILTINS 渲染:新增内置定义(如 Kimi Code / Grok Build)自动出现,
// batchKeys 的走「添加账号」弹窗,其余走单条表单。
import { Button } from '@/components/ui/button'
import { Dialog, DialogContent } from '@/components/ui/dialog'
import { BUILTINS, COMING_SOON, type BuiltinDef } from './registry'

export type AddPick =
  | { kind: 'account'; def: BuiltinDef }
  | { kind: 'form'; def: BuiltinDef | null; batch: boolean }

const CARD = 'rounded-lg border p-3 text-left transition-colors disabled:cursor-not-allowed disabled:opacity-50'

/// 卡片摘要:只说要什么凭证(客户端 JWT / refresh token / API Key)。
function builtinSummary(def: BuiltinDef): string {
  if (def.onlineLogin && def.batchKeys) return `在线登录 · ${def.credentialLabel ?? '凭证'}`
  return 'API Key'
}

export function AddChannelDialog({ onPick, onClose }: { onPick: (p: AddPick) => void; onClose: () => void }) {
  return (
    <Dialog open onOpenChange={(v) => { if (!v) onClose() }}>
      <DialogContent title="添加渠道">
        <div className="space-y-4">
          <div className="space-y-2">
            <h4 className="text-xs font-medium text-muted-foreground">内置支持</h4>
            <div className="grid gap-2 sm:grid-cols-2">
              {BUILTINS.map((def) => (
                <button key={def.id} type="button" className={`${CARD} hover:bg-muted`} onClick={() => onPick(def.batchKeys ? { kind: 'account', def } : { kind: 'form', def, batch: false })}>
                  <div className="text-sm font-semibold leading-relaxed">{def.label}</div>
                  <div className="mt-0.5 text-xs leading-relaxed text-muted-foreground">{builtinSummary(def)}</div>
                </button>
              ))}
              {COMING_SOON.map((c) => (
                <button key={c.id} type="button" className={CARD} disabled>
                  <div className="text-sm font-semibold text-muted-foreground">{c.label} <span className="text-xs font-normal">待接入</span></div>
                </button>
              ))}
            </div>
          </div>
          <div className="space-y-2">
            <h4 className="text-xs font-medium text-muted-foreground">自定义</h4>
            <button type="button" className={`${CARD} block w-full hover:bg-muted`} onClick={() => onPick({ kind: 'form', def: null, batch: false })}>
              <div className="text-sm font-semibold">自定义渠道</div>
              <div className="mt-0.5 text-xs leading-relaxed text-muted-foreground">OpenAI / Anthropic 兼容接口</div>
            </button>
            <Button type="button" variant="outline" size="sm" onClick={() => onPick({ kind: 'form', def: null, batch: true })}>
              批量添加自定义渠道
            </Button>
          </div>
        </div>
      </DialogContent>
    </Dialog>
  )
}
