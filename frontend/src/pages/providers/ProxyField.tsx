// 出网代理选择:直连 / 代理池条目 / 手动填写。渠道的 proxy_url 存的是代理 URL
// 的拷贝值(不是外键),池条目在「代理」页维护。
import { useEffect, useState, type ReactNode } from 'react'
import { useQuery } from '@tanstack/react-query'
import { api } from '@/lib/api'
import { Input } from '@/components/ui/input'

/** 编辑态的「不改动代理」:接口回显的 proxy_url 是脱敏值(只回显 host:port),
 * 没法拿来回填下拉,所以默认不碰,由用户明确选择才改。 */
export const PROXY_KEEP = '__keep__'
const CUSTOM = '__custom__'
const mask = (u: string) => u.replace(/(:\/\/[^:/]+:)[^@]+@/, '$1***@')

export function ProxyField({ initial = '', onChange, hint }: {
  /** '' = 直连;PROXY_KEEP = 不改动(仅编辑态);其余 = 代理 URL */
  initial?: string
  /** null = 不改动代理 */
  onChange: (v: string | null) => void
  hint?: ReactNode
}) {
  const pool = useQuery({
    queryKey: ['proxy-pool'],
    queryFn: async () => (await api<{ items: { id: string; name: string; url: string }[] }>('GET', '/api/proxies')).data,
  })
  const [sel, setSel] = useState(initial)
  const [text, setText] = useState('')

  // 选择变化时才向上同步;onChange 是父组件的内联函数,不进依赖。
  useEffect(() => {
    onChange(sel === PROXY_KEEP ? null : sel === CUSTOM ? text.trim() : sel)
    // eslint 配置不存在于本项目;此处刻意不带 onChange
  }, [sel, text])

  // 内置定义带来的默认代理(Grok Build 的 7897)不在代理池里时补一个可选项。
  // <select> 没有与 value 匹配的 option 时浏览器只会显示第一项(看着像「直连」),
  // state 里却仍是初值、提交的还是代理——不能出现这种下拉无选中项的状态。
  // 池里有同地址条目时不重复列出;池还在加载时先按「不在池里」处理,加载完
  // 自动让位给池条目(两者 value 相同,选中项不变)。
  const poolItems = pool.data?.items ?? []
  const orphan = initial && initial !== PROXY_KEEP && initial !== CUSTOM && !poolItems.some((p) => p.url === initial)
    ? initial
    : ''

  return (
    <div className="space-y-1.5">
      <label className="text-xs font-medium text-muted-foreground">出网代理(可选)</label>
      <select
        className="flex h-9 w-full rounded-md border border-border bg-card px-3 py-1 text-sm shadow-sm"
        value={sel}
        onChange={(e) => setSel(e.target.value)}
      >
        {initial === PROXY_KEEP && <option value={PROXY_KEEP}>保持不变</option>}
        <option value="">直连(不走代理)</option>
        {orphan && <option value={orphan}>默认 · {mask(orphan)}</option>}
        {poolItems.map((p) => (
          <option key={p.id} value={p.url}>{p.name} · {mask(p.url)}</option>
        ))}
        <option value={CUSTOM}>手动填写…</option>
      </select>
      {sel === CUSTOM && (
        <Input value={text} onChange={(e) => setText(e.target.value)} placeholder="socks5://127.0.0.1:1080 或 http://127.0.0.1:8080" />
      )}
      <p className="text-xs text-muted-foreground">
        {hint}
        {hint ? ' · ' : ''}socks5/http 代理在「代理」页统一管理
      </p>
    </div>
  )
}
