// 导入渠道(文件 / 粘贴导出 JSON)。区域标记交给服务端规范化:ZCode 条目按
// 官网地址 / 备注里的「国内」补 [国内] 前缀,导出文件本身带着备注与官网。
import { useRef, useState } from 'react'
import { api, errMsg } from '@/lib/api'
import { Button } from '@/components/ui/button'
import { Dialog, DialogContent } from '@/components/ui/dialog'
import { Textarea } from '@/components/ui/input'
import { sonnerToast } from '@/lib/toast'

type ImportResult = { imported?: number; skipped?: number; failed?: { index: number; code: string; message?: string }[] }

export function ImportDialog({ onClose, onDone }: { onClose: () => void; onDone: () => void }) {
  const [text, setText] = useState('')
  const [busy, setBusy] = useState(false)
  const [result, setResult] = useState<ImportResult | null>(null)
  const fileRef = useRef<HTMLInputElement>(null)

  const submit = async (content: string) => {
    let body: unknown
    try {
      body = JSON.parse(content)
    } catch {
      return sonnerToast.error('不是有效的 JSON')
    }
    const rows = Array.isArray(body) ? body : body && typeof body === 'object' && 'providers' in body ? body.providers : null
    if (!Array.isArray(rows) || !rows.length) return sonnerToast.error('请选择包含渠道的导出文件')
    setBusy(true)
    setResult(null)
    let imported = 0
    let skipped = 0
    const failed: NonNullable<ImportResult['failed']> = []
    try {
      for (let start = 0; start < rows.length; start += 200) {
        const r = await api<ImportResult>('POST', '/api/providers/import', rows.slice(start, start + 200))
        if (!r.ok) {
          sonnerToast.error(`导入在第 ${start + 1} 条所在批次中断，${errMsg(r)}`)
          return
        }
        imported += r.data.imported ?? 0
        skipped += r.data.skipped ?? 0
        failed.push(...(r.data.failed ?? []).map((f) => ({ ...f, index: start + f.index })))
        setResult({ imported, skipped, failed: [...failed] })
      }
      if (failed.length) sonnerToast.warning(`有 ${failed.length} 条渠道导入失败`)
      else sonnerToast.success(`导入 ${imported} 条，跳过 ${skipped} 条`)
    } finally {
      if (imported) onDone()
      setBusy(false)
    }
  }

  return (
    <Dialog open onOpenChange={(v) => { if (!v) onClose() }}>
      <DialogContent title="导入渠道">
        <p className="mb-2 text-xs leading-relaxed text-destructive">文件含明文凭证,请在可信环境操作;已存在的渠道会被跳过,不覆盖。</p>
        <div className="mb-2 flex gap-2">
          <Button type="button" variant="outline" size="sm" disabled={busy} onClick={() => fileRef.current?.click()}>选择导出文件</Button>
          <input ref={fileRef} type="file" accept=".json,application/json" className="hidden"
            onChange={async (e) => {
              const f = e.target.files?.[0]
              if (!f) return
              const content = await f.text()
              setText(content)
              void submit(content)
            }} />
        </div>
        <Textarea rows={7} className="font-mono text-xs" value={text} onChange={(e) => setText(e.target.value)}
          placeholder="粘贴导出文件的内容" />
        {result && (
          <div className="mt-2 text-xs">
            导入 {result.imported ?? 0} · 跳过 {result.skipped ?? 0}
            {(result.failed ?? []).length > 0 && (
              <div className="mt-1 max-h-32 overflow-auto text-destructive">
                {(result.failed ?? []).map((f) => <div key={f.index}>#{f.index + 1} {f.code}: {f.message ?? ''}</div>)}
              </div>
            )}
          </div>
        )}
        <div className="mt-3 flex justify-end gap-2">
          <Button variant="outline" onClick={onClose}>关闭</Button>
          <Button disabled={busy || !text.trim()} onClick={() => void submit(text)}>{busy ? '导入中…' : '导入'}</Button>
        </div>
      </DialogContent>
    </Dialog>
  )
}
