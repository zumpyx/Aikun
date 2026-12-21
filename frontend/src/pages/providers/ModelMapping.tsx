// 渠道的模型映射:请求的模型名 → 发往上游的模型名。
//
// 后端字段 model_mapping 是个 JSON 对象,键参与选路和对外模型列表:客户端请求键名时
// 这条渠道会被选中,发往上游的是对应的值。以前只能在表单最底下手写 JSON,这里做成
// 逐行的表,表单与详情共用。键若是渠道清单里已有的模型,这一行是「重定向」(请求它
// 会改发到右边的模型);否则是给右边模型起的「别名」。
import { useEffect, useId, useRef, useState, type KeyboardEvent } from 'react'
import { ArrowRight, X } from 'lucide-react'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'

export type ModelMapping = Record<string, string>

/** 后端的 model_mapping(可能为 null / 非对象 / 含空值)→ 只留「非空名 → 非空名」。 */
export function toMapping(v: unknown): ModelMapping {
  if (typeof v !== 'object' || v === null || Array.isArray(v)) return {}
  const out: ModelMapping = {}
  for (const [k, val] of Object.entries(v as Record<string, unknown>)) {
    if (k.trim() !== '' && typeof val === 'string' && val.trim() !== '') out[k] = val
  }
  return out
}

/** 键是渠道清单里的模型 = 重定向;否则是别名。 */
export function mappingKind(alias: string, models: string[]): 'redirect' | 'alias' {
  const a = alias.toLowerCase()
  return models.some((m) => m.toLowerCase() === a) ? 'redirect' : 'alias'
}

/** 新增一行时的问题(空串 = 可以添加)。 */
export function mappingProblem(alias: string, target: string, mapping: ModelMapping): string {
  const a = alias.trim()
  const t = target.trim()
  if (a === '') return '请填写请求时用的模型名'
  if (t === '') return '请填写发往上游的模型名'
  if (a === t) return '两个名字一样,不需要映射'
  if (Object.keys(mapping).some((k) => k.toLowerCase() === a.toLowerCase())) return '这个名字已经有映射了'
  return ''
}

const inputCls =
  'h-8 min-w-0 w-full rounded-md border border-border bg-card px-2 py-1 text-xs shadow-sm placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary/40 disabled:opacity-50'

export function ModelMappingEditor({
  mapping, models, onChange, disabled, onTest, testingKey, testResult, prefill,
}: {
  mapping: ModelMapping
  /** 渠道当前的模型清单:两边的候选 */
  models: string[]
  onChange: (next: ModelMapping) => void
  disabled?: boolean
  /** 传入后每行带「测试」(详情页用):按左边的名字发一次实测,后端会换成发往上游的名字 */
  onTest?: (alias: string) => void
  testingKey?: string | null
  testResult?: Record<string, string>
  /** 变化时把焦点挪到新增行并预填右边(详情页「起别名」入口) */
  prefill?: { target: string; nonce: number }
}) {
  const listId = useId()
  const [alias, setAlias] = useState('')
  const [target, setTarget] = useState('')
  const aliasRef = useRef<HTMLInputElement>(null)
  const entries = Object.entries(mapping)

  useEffect(() => {
    if (!prefill) return
    setTarget(prefill.target)
    aliasRef.current?.focus()
  }, [prefill])

  const add = () => {
    if (mappingProblem(alias, target, mapping) !== '') return
    onChange({ ...mapping, [alias.trim()]: target.trim() })
    setAlias('')
    setTarget('')
    aliasRef.current?.focus()
  }
  const problem = alias !== '' || target !== '' ? mappingProblem(alias, target, mapping) : ''
  const onKey = (e: KeyboardEvent<HTMLInputElement>) => {
    if (e.key === 'Enter') {
      e.preventDefault()
      add()
    }
  }

  return (
    <div className="space-y-1.5">
      {entries.length === 0 && (
        <p className="text-[11px] text-muted-foreground">
          还没有映射。例:请求时用 deepseek-flash,发往上游的是 deepseek-v4.1-flash。
        </p>
      )}
      {entries.map(([a, t]) => {
        const key = `map:${a}`
        const testing = testingKey === key
        const result = testResult?.[key]
        const redirect = mappingKind(a, models) === 'redirect'
        return (
          <div key={a} className="flex items-center gap-1.5 rounded-md border px-2 py-1.5 text-xs">
            <span className="min-w-0 flex-1 truncate font-mono" title={a}>{a}</span>
            <ArrowRight className="size-3 shrink-0 text-muted-foreground" aria-hidden="true" />
            <span className="min-w-0 flex-1 truncate font-mono" title={t}>{t}</span>
            {redirect && <Badge tone="warn" className="shrink-0">重定向</Badge>}
            {onTest && (
              <button
                type="button"
                disabled={testing}
                title={result}
                onClick={() => onTest(a)}
                className={`shrink-0 font-mono hover:underline disabled:opacity-60 ${
                  result?.startsWith('✓') ? 'text-emerald-600' : result ? 'text-amber-600' : 'font-sans text-muted-foreground'
                }`}
              >
                {testing ? '测试中…' : result?.startsWith('✓') ? '✓' : result ? '✗' : '测试'}
              </button>
            )}
            <button
              type="button"
              aria-label={`删除映射 ${a}`}
              title={`删除映射 ${a}`}
              disabled={disabled}
              onClick={() => onChange(Object.fromEntries(Object.entries(mapping).filter(([k]) => k !== a)))}
              className="shrink-0 rounded px-1 text-muted-foreground hover:bg-destructive/10 hover:text-destructive disabled:opacity-50"
            >
              <X className="size-3.5" />
            </button>
          </div>
        )
      })}
      <div className="grid grid-cols-[1fr_auto_1fr_auto] items-center gap-1.5">
        <input
          ref={aliasRef}
          aria-label="请求时用的模型名"
          value={alias}
          disabled={disabled}
          onChange={(e) => setAlias(e.target.value)}
          onKeyDown={onKey}
          placeholder="请求时用的模型名"
          list={`${listId}-alias`}
          className={inputCls}
        />
        <ArrowRight className="size-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />
        <input
          aria-label="发往上游的模型名"
          value={target}
          disabled={disabled}
          onChange={(e) => setTarget(e.target.value)}
          onKeyDown={onKey}
          placeholder="发往上游的模型名"
          list={`${listId}-target`}
          className={inputCls}
        />
        <Button size="sm" variant="outline" className="shrink-0" disabled={disabled || problem !== ''} onClick={add}>添加</Button>
      </div>
      {problem && <p className="text-[11px] text-amber-600">{problem}</p>}
      <datalist id={`${listId}-alias`}>
        {models.map((m) => <option key={m} value={m} />)}
      </datalist>
      <datalist id={`${listId}-target`}>
        {models.map((m) => <option key={m} value={m} />)}
      </datalist>
    </div>
  )
}
