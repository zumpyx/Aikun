// 渠道模型管理:标签式增删 + 一键获取上游模型 + 勾选弹窗。
//
// 以前渠道表单里是一个逗号分隔的文本框,「获取模型列表」会用上游目录整表
// 覆盖手工填写的清单。现在:
// * 已选模型以标签展示,逐个 × 即删除;输入框可手动添加(逗号分隔多个);
// * 「获取模型列表」拉到上游目录后弹出勾选窗:渠道还没有模型时默认全选,取消
//   勾选的就是这个渠道不对外提供的模型——给同一上游的不同账号只开部分模型靠这
//   一步;渠道已经有清单时默认只勾现有的,目录里其余的不勾——用户删掉的模型
//   不该因为打开勾选窗再点确定就回来(刷新账号信息同样不再改动清单);
// * 手动添加但上游目录里没有的模型在勾选窗里标「手动」,不会被冲掉。
// 库内保留各渠道自己的写法(大小写原样),对外统一小写由网关负责。
import { useEffect, useMemo, useState } from 'react'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import { Dialog, DialogContent } from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'

/** 逗号 / 分号 / 换行分隔的模型名 → 去空白去空项。 */
export const splitModelInput = (v: string) =>
  v.split(/[,\n，;；]+/).map((s) => s.trim()).filter(Boolean)

/** 顺序合并去重(保留先出现的写法)。 */
export function mergeModels(...lists: string[][]): string[] {
  const out: string[] = []
  for (const list of lists) for (const m of list) if (m && !out.includes(m)) out.push(m)
  return out
}

/**
 * 打开勾选窗时默认勾上哪些:渠道还没有模型 → 全选(当前已选 ∪ 上游目录),
 * 「一键获取」点完直接确定就是整表;已经有清单 → 只勾现有的,目录里其余的
 * 不勾(那是用户没加或删掉的,要加回来得自己勾)。
 */
const initialChecked = (selected: string[], fetched: string[]) =>
  new Set(selected.length === 0 ? mergeModels(selected, fetched) : selected);

export function ModelPickerDialog({ open, onOpenChange, fetched, selected, onConfirm, title = '选择模型' }: {
  open: boolean
  onOpenChange: (v: boolean) => void
  /** 上游目录(保持上游顺序) */
  fetched: string[]
  /** 当前已选;其中不在目录里的视为「手动」项,一并列为候选 */
  selected: string[]
  onConfirm: (models: string[]) => void
  title?: string
}) {
  const [checked, setChecked] = useState<Set<string>>(() => initialChecked(selected, fetched))
  const [q, setQ] = useState('')
  const [add, setAdd] = useState('')
  // 本次会话里在弹窗内手动添加的模型
  const [tempManual, setTempManual] = useState<string[]>([])
  // 每次打开按 initialChecked 重置(关闭期间 selected 的变化只在下次打开生效,
  // 避免边选边被父组件的更新覆盖)
  useEffect(() => {
    if (!open) return
    setChecked(initialChecked(selected, fetched))
    setTempManual([])
    setQ('')
    setAdd('')
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, fetched])

  /** 不在上游目录里的已选项 = 手动项(先于目录列出并标记)。
   *  既包括父组件传来的,也包括本次弹窗里刚添加的。 */
  const manual = useMemo(
    () => mergeModels(selected.filter((m) => !fetched.includes(m)), tempManual),
    [fetched, selected, tempManual],
  )
  const all = useMemo(() => mergeModels(manual, fetched), [fetched, manual])
  const candidates = useMemo(() => {
    const needle = q.trim().toLowerCase()
    return needle ? all.filter((m) => m.toLowerCase().includes(needle)) : all
  }, [all, q])
  const allChecked = candidates.length > 0 && candidates.every((m) => checked.has(m))

  const toggle = (m: string, on: boolean) => setChecked((s) => {
    const next = new Set(s)
    if (on) next.add(m)
    else next.delete(m)
    return next
  })
  const addManual = () => {
    const items = splitModelInput(add)
    if (items.length === 0) return
    setTempManual((t) => mergeModels(t, items))
    setChecked((s) => new Set([...s, ...items]))
    setAdd('')
  }
  const confirm = () => {
    // 按候选顺序输出勾选项(目录顺序),手动项排最前
    onConfirm(all.filter((m) => checked.has(m)))
  }

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent title={title} className="w-[min(92vw,640px)]">
        <div className="space-y-2.5 text-sm">
          <div className="flex flex-wrap items-center gap-2">
            <Input className="flex-1" value={q} onChange={(e) => setQ(e.target.value)} placeholder="搜索模型…" />
            <Button type="button" size="sm" variant="outline" onClick={() => setChecked(new Set(candidates))}>全选</Button>
            <Button type="button" size="sm" variant="outline" onClick={() => setChecked(new Set())}>全不选</Button>
          </div>
          <div className="flex gap-2">
            <Input
              value={add}
              onChange={(e) => setAdd(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Enter') {
                  e.preventDefault()
                  addManual()
                }
              }}
              placeholder="手动添加(目录里没有的模型,可逗号分隔多个)"
            />
            <Button type="button" variant="outline" className="shrink-0" onClick={addManual}>添加</Button>
          </div>
          <div className="max-h-[46vh] overflow-y-auto rounded-md border border-border">
            {candidates.length === 0 ? (
              <div className="py-8 text-center text-xs text-muted-foreground">没有匹配的模型</div>
            ) : (
              <div className="flex items-center gap-2 border-b border-border bg-muted/40 px-3 py-1.5 text-xs">
                <Checkbox
                  checked={allChecked}
                  onChange={() => setChecked(allChecked ? new Set() : new Set(candidates))}
                  aria-label="全选当前列表"
                />
                <span className="text-muted-foreground">全选当前列表(共 {candidates.length} 个)</span>
              </div>
            )}
            {candidates.map((m) => (
              <label key={m} className="flex cursor-pointer items-center gap-2 px-3 py-1.5 text-xs hover:bg-muted/50">
                <Checkbox checked={checked.has(m)} onChange={(e) => toggle(m, e.target.checked)} aria-label={`选择 ${m}`} />
                <span className="break-all font-mono">{m}</span>
                {!fetched.includes(m) && <Badge tone="muted">手动</Badge>}
              </label>
            ))}
          </div>
          <div className="flex items-center justify-between pt-1">
            <span className="text-xs text-muted-foreground">
              已选 {checked.size} 个 · 目录 {fetched.length} 个{manual.length > 0 ? ` · 手动 ${manual.length} 个` : ''}
            </span>
            <div className="flex gap-2">
              <Button type="button" variant="outline" onClick={() => onOpenChange(false)}>取消</Button>
              <Button type="button" onClick={confirm}>确定({checked.size})</Button>
            </div>
          </div>
        </div>
      </DialogContent>
    </Dialog>
  )
}

/** 表单里的模型编辑器:标签增删 + 手动添加 + 一键获取 / 勾选。 */
export function ModelsEditor({ models, onChange, fetched, onFetch, fetching, canFetch = true, hint }: {
  models: string[]
  onChange: (models: string[]) => void
  /** 最近一次拉到的上游目录(未拉过为 null) */
  fetched: string[] | null
  /** 拉取上游目录;成功返回目录,失败返回 null(提示由调用方负责) */
  onFetch: () => Promise<string[] | null>
  fetching: boolean
  /** 不可拉取时置灰(如 OAuth 托管渠道新建态) */
  canFetch?: boolean
  hint?: string
}) {
  const [picker, setPicker] = useState(false)
  const [add, setAdd] = useState('')
  const addModels = (text: string) => {
    const items = splitModelInput(text)
    if (items.length === 0) return
    onChange(mergeModels(models, items))
    setAdd('')
  }
  const remove = (m: string) => onChange(models.filter((x) => x !== m))
  const fetchThenPick = async () => {
    const list = await onFetch()
    if (list && list.length > 0) setPicker(true)
  }

  return (
    <div className="space-y-1.5">
      <div className="flex items-center justify-between">
        <Label>模型</Label>
        <span className="text-xs text-muted-foreground">已选 {models.length} 个</span>
      </div>
      {models.length > 0 && (
        <div className="flex max-h-28 flex-wrap gap-1.5 overflow-y-auto rounded-md border border-border p-2">
          {models.map((m) => (
            <span key={m} className="inline-flex items-center gap-1 rounded-full bg-primary/10 py-0.5 pl-2 pr-1 text-xs text-blue-700">
              <span className="break-all font-mono">{m}</span>
              <button type="button" aria-label={`移除 ${m}`} onClick={() => remove(m)} className="rounded-full px-1 hover:bg-primary/20">×</button>
            </span>
          ))}
        </div>
      )}
      <div className="flex gap-2">
        <Input
          value={add}
          onChange={(e) => setAdd(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter') {
              e.preventDefault()
              addModels(add)
            }
          }}
          placeholder="手动添加模型,多个用逗号分隔"
        />
        <Button type="button" variant="outline" className="shrink-0" onClick={() => addModels(add)}>添加</Button>
      </div>
      <div className="flex flex-wrap gap-2">
        <Button type="button" variant="outline" disabled={fetching || !canFetch} onClick={() => void fetchThenPick()}>
          {fetching ? '获取中…' : '获取模型列表'}
        </Button>
        {fetched && fetched.length > 0 && (
          <Button type="button" variant="outline" onClick={() => setPicker(true)}>勾选({fetched.length} 个)</Button>
        )}
      </div>
      {hint && <p className="text-xs text-muted-foreground">{hint}</p>}
      <ModelPickerDialog
        open={picker}
        onOpenChange={setPicker}
        fetched={fetched ?? []}
        selected={models}
        onConfirm={(next) => {
          onChange(next)
          setPicker(false)
        }}
      />
    </div>
  )
}
