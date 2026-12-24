// 渠道详情的模型区(新布局):模型清单两列排,点一行就是一次实测;手动添加收在
// 「添加模型」后面;模型映射空着时只留一句说明和入口。实测、写回清单、保存映射
// 的逻辑都在 ChannelDetailDialog 里,这里只管排版。
import { useEffect, useRef, useState, type ReactNode } from 'react'
import { X } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { cn } from '@/lib/utils'
import { splitModelInput } from './ModelPicker'
import { ModelMappingEditor, type ModelMapping } from './ModelMapping'
import { SectionHeader } from './AccountPanelShared'

const inputCls =
  'h-8 min-w-0 flex-1 rounded-md border border-border bg-card px-2 py-1 text-xs shadow-sm placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary/40 disabled:opacity-50'

export function ModelsSection({
  models, testingKey, testResult, onTest, onRemove, onAdd, saving, onPull, pulling,
  upstreamNew, onSync, mapping, onSaveMapping, savingMapping, badgeOf, note,
}: {
  models: string[]
  /** 正在实测的那一行(模型名,或映射行的 `map:` 前缀键) */
  testingKey: string | null
  /** 各行的实测结论:'✓ …' 开头是成功,其余是失败原因 */
  testResult: Record<string, string>
  onTest: (model: string) => void
  onRemove: (model: string) => void
  /** 手动添加的模型名(已切分去空),合并进清单由调用方负责 */
  onAdd: (names: string[]) => void
  saving: boolean
  onPull: () => void
  pulling: boolean
  /** 上游目录里还没加入清单的模型(只提醒,不自动改) */
  upstreamNew: string[]
  /** 打开勾选窗同步上游目录 */
  onSync: () => void
  mapping: ModelMapping
  onSaveMapping: (next: ModelMapping) => void
  savingMapping: boolean
  /** 模型名旁的附加标记(如 ZCode 的闲时 / 订阅) */
  badgeOf?: (model: string) => ReactNode
  /** 清单下面的一句说明(如 ZCode 的闲时窗口规则) */
  note?: ReactNode
}) {
  const [adding, setAdding] = useState(false)
  const [name, setName] = useState('')
  const inputRef = useRef<HTMLInputElement>(null)
  // 映射区默认只在已有映射时展开;「别名」入口把它展开并把右边预填成这个模型
  const [mappingOpen, setMappingOpen] = useState(() => Object.keys(mapping).length > 0)
  const [prefill, setPrefill] = useState<{ target: string; nonce: number } | null>(null)

  useEffect(() => {
    if (adding) inputRef.current?.focus()
  }, [adding])

  const add = () => {
    const items = splitModelInput(name)
    if (items.length === 0) return
    onAdd(items)
    setName('')
  }
  const alias = (model: string) => {
    setMappingOpen(true)
    setPrefill({ target: model, nonce: Date.now() })
  }

  return (
    <section className="space-y-2.5">
      <SectionHeader
        title="模型"
        meta={models.length > 0 && `(${models.length})`}
        actions={<>
          <Button size="sm" variant="outline" disabled={saving} onClick={() => setAdding((v) => !v)}>
            {adding ? '取消' : '添加模型'}
          </Button>
          <Button size="sm" variant="outline" disabled={pulling || saving} onClick={onPull}>
            {pulling ? '获取中…' : '获取模型'}
          </Button>
        </>}
      />
      {adding && (
        <div className="flex gap-2">
          <input
            ref={inputRef}
            value={name}
            disabled={saving}
            onChange={(e) => setName(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Enter') {
                e.preventDefault()
                add()
              } else if (e.key === 'Escape') {
                e.preventDefault()
                setAdding(false)
              }
            }}
            placeholder="模型名,多个用逗号分隔"
            aria-label="要添加的模型名"
            className={inputCls}
          />
          <Button size="sm" variant="outline" disabled={saving || !name.trim()} onClick={add}>添加</Button>
        </div>
      )}
      {upstreamNew.length > 0 && (
        <div className="flex flex-wrap items-center justify-between gap-2 rounded-md border border-amber-300/70 bg-amber-50/70 px-3 py-2 text-xs text-amber-800">
          <span className="min-w-0 leading-relaxed">
            上游目录还有 {upstreamNew.length} 个模型没加入:{upstreamNew.slice(0, 4).join('、')}{upstreamNew.length > 4 ? ' 等' : ''}
          </span>
          <Button size="sm" variant="outline" onClick={onSync}>查看并同步</Button>
        </div>
      )}
      {models.length === 0 ? (
        <p className="rounded-md border border-dashed p-3 text-xs leading-relaxed text-muted-foreground">
          还没有模型:手动添加,或从上游目录获取。
        </p>
      ) : (
        <div className="grid gap-2 sm:grid-cols-2">
          {models.map((m) => {
            const testing = testingKey === m
            const result = testResult[m]
            const ok = result?.startsWith('✓')
            // 失败原因可能很长:这一行占满整列,原因另起一行写全
            const failed = !!result && !ok
            return (
              <div key={m} className={cn('min-w-0', failed && 'col-span-2')}>
                <div className="flex h-9 items-center gap-1 rounded-md border border-border pl-3 pr-1 text-xs">
                  <span className="min-w-0 flex-1 truncate font-mono" title={m}>{m}</span>
                  {badgeOf?.(m)}
                  <button
                    type="button"
                    disabled={testing}
                    title={result || '实测这个模型'}
                    onClick={() => onTest(m)}
                    className={cn(
                      'shrink-0 rounded px-1.5 py-1.5 hover:bg-muted disabled:opacity-60',
                      testing ? 'text-muted-foreground' : ok ? 'text-emerald-700' : failed ? 'text-amber-700' : 'text-muted-foreground hover:text-foreground',
                    )}
                  >
                    {testing ? '测试中…' : ok ? '✓ 成功' : failed ? '✗ 失败' : '测试'}
                  </button>
                  <button
                    type="button"
                    aria-label={`给 ${m} 起别名`}
                    title="给这个模型起一个请求时用的名字"
                    onClick={() => alias(m)}
                    className="shrink-0 rounded px-1.5 py-1.5 text-muted-foreground hover:bg-muted hover:text-foreground"
                  >
                    起别名
                  </button>
                  <button
                    type="button"
                    aria-label={`移除 ${m}`}
                    title={`从渠道移除 ${m}`}
                    disabled={saving}
                    onClick={() => onRemove(m)}
                    className="shrink-0 rounded p-1.5 text-muted-foreground hover:bg-destructive/10 hover:text-destructive disabled:opacity-50"
                  >
                    <X className="size-3.5" aria-hidden="true" />
                  </button>
                </div>
                {failed && <p className="mt-1 break-words px-1 text-xs leading-relaxed text-amber-700">{result}</p>}
              </div>
            )
          })}
        </div>
      )}
      {note && <p className="text-xs leading-relaxed text-muted-foreground">{note}</p>}

      <div className="space-y-2 border-t border-border pt-3">
        <SectionHeader
          title="模型映射"
          meta={Object.keys(mapping).length > 0 && `(${Object.keys(mapping).length})`}
          actions={!mappingOpen && (
            <Button size="sm" variant="outline" onClick={() => setMappingOpen(true)}>新增映射</Button>
          )}
        />
        {mappingOpen ? (
          <ModelMappingEditor
            mapping={mapping}
            models={models}
            disabled={savingMapping}
            onChange={onSaveMapping}
            onTest={(alias) => onTest(`map:${alias}`)}
            testingKey={testingKey}
            testResult={testResult}
            prefill={prefill ?? undefined}
          />
        ) : (
          <p className="text-xs leading-relaxed text-muted-foreground">
            还没有映射:可以给模型起别名,或把请求的模型名改发到另一个模型。
          </p>
        )}
      </div>
    </section>
  )
}
