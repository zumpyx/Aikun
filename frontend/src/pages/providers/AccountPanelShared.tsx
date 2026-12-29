// 各渠道账号面板共用的小件:分区标题、卡片、占位、骨架、操作结果、失效与错误提示,
// 外加读字段的小工具。数据形态见 account-info 契约:某一节的上游请求失败时该节
// 缺省、对应 *_error 是一句可读中文;凭证作废另见 isRevoked。
import type { ReactNode } from 'react'
import { X } from 'lucide-react'
import { cn } from '@/lib/utils'

/** 最近一次拉取失败(non-2xx problem)时的原因与错误码。 */
export interface AccountPanelError {
  code?: string
  message: string
}

export const isRecord = (v: unknown): v is Record<string, unknown> =>
  typeof v === 'object' && v !== null && !Array.isArray(v)

/** 数字字段:数字,或能解析成数字的字符串(上游的 used_ratio 两种形态都给过)。 */
export function num(v: unknown): number | undefined {
  if (typeof v === 'number') return Number.isFinite(v) ? v : undefined
  if (typeof v === 'string' && v.trim() !== '') {
    const n = Number(v)
    return Number.isFinite(n) ? n : undefined
  }
  return undefined
}

/** 字符串字段:数字也转成串(上游的 tier / user_id 偶尔是数字);其余为空串。 */
export function str(v: unknown): string {
  if (typeof v === 'string') return v.trim()
  return typeof v === 'number' && Number.isFinite(v) ? String(v) : ''
}

const fmtDate = (d: Date) =>
  d.toLocaleString('zh-CN', { hour12: false, month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit' })

/// 时间 → 本地短时间:秒 / 毫秒时间戳、RFC3339、'YYYY-MM-DD HH:MM:SS' 都认;
/// 纯日期与认不出的格式原样返回;空值返回空串。
export function fmtTime(v: unknown): string {
  if (v == null || v === '') return ''
  if (typeof v === 'number') return v > 0 ? fmtDate(new Date(v > 1e12 ? v : v * 1000)) : ''
  const s = String(v).trim()
  if (s === '') return ''
  if (/^\d+(\.\d+)?$/.test(s)) return fmtTime(Number(s))
  if (/^\d{4}-\d{2}-\d{2}$/.test(s)) return s
  const d = new Date(s.includes('T') ? s : s.replace(' ', 'T'))
  return Number.isNaN(d.getTime()) ? s : fmtDate(d)
}

/// 0..1 的已用占比 → 百分比(上游偶尔直接给 0..100 的百分比:大于 1 按百分比认)。
export function usedPercent(ratio: unknown): number | undefined {
  const r = num(ratio)
  if (r == null) return undefined
  return Math.min(100, Math.max(0, r > 1 ? r : r * 100))
}

export const RELOGIN_HINT = '重新在线登录'

// 会话内账号信息内存缓存:关闭详情再打开时**先用上次已获取的结果**立即渲染
// (不等待请求,也不再点「获取」),随后 GET 缓存 / 后台自动刷新的新结果到达再
// 替换。页面整页刷新后内存缓存失效,但服务端仍保留落库的账号信息缓存。
const accountInfoCache = new Map<string, Record<string, unknown>>()
const accountCacheKey = (kind: string, id: string) => `${kind}:${id}`
export const readAccountCache = (kind: string, id: string): Record<string, unknown> | null =>
  accountInfoCache.get(accountCacheKey(kind, id)) ?? null
export const writeAccountCache = (kind: string, id: string, info: Record<string, unknown>) => {
  accountInfoCache.set(accountCacheKey(kind, id), info)
}

/** 有内容的一个对象(非空、非数组)。GET 账号信息没抓过时返回 null,用它过滤。 */
export const hasData = (v: unknown): v is Record<string, unknown> =>
  isRecord(v) && Object.keys(v).length > 0

/// 凭证作废(登录已失效)。后端不用 401 报告——前端 api() 把除登录接口外的 401 一律
/// 当作管理员会话过期——而是 non-401 的 problem(code=credentials_revoked),或 200 且
/// 各节缺省、*_error 写明并带顶层 revoked:true。文案里带「重新在线登录」的也按此认。
export function isRevoked(info: Record<string, unknown> | null, error: AccountPanelError | null): boolean {
  if (info?.revoked === true || error?.code === 'credentials_revoked') return true
  if ((error?.message ?? '').includes(RELOGIN_HINT)) return true
  if (!info) return false
  return Object.entries(info).some(([k, v]) => k.endsWith('_error') && str(v).includes(RELOGIN_HINT))
}

// ---- 排版小件 ----

/// 详情页一个分区的标题行:标题 + 右侧的说明文字与操作按钮。
export function SectionHeader({ title, meta, actions }: {
  title?: string
  /** 标题旁的补充信息(计数、更新时间) */
  meta?: ReactNode
  actions?: ReactNode
}) {
  return (
    <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-2">
      <div className="flex flex-wrap items-baseline gap-x-2 gap-y-0.5">
        {title && <h3 className="font-medium">{title}</h3>}
        {meta && <span className="text-xs text-muted-foreground">{meta}</span>}
      </div>
      {actions && <div className="flex flex-wrap items-center gap-2">{actions}</div>}
    </div>
  )
}

/// 账号区里的一张卡:左上角小标题,右上角补充信息。
export function PanelCard({ title, extra, children, className }: {
  title?: ReactNode
  extra?: ReactNode
  children: ReactNode
  className?: string
}) {
  return (
    <div className={cn('rounded-lg border border-border p-4', className)}>
      {(title || extra) && (
        <div className="flex items-baseline justify-between gap-2">
          {title ? <span className="text-xs font-medium text-muted-foreground">{title}</span> : <span />}
          {extra}
        </div>
      )}
      {children}
    </div>
  )
}

/// 描边小标签:类型、区域这类只作说明的短标记。用描边而不是实底灰——实底灰标签上的
/// 字对比度只有 4.29:1。
export function Tag({ children, className, title }: { children: ReactNode; className?: string; title?: string }) {
  return (
    <span
      title={title}
      className={cn('rounded-full border border-border px-2 py-0.5 text-xs font-medium text-muted-foreground', className)}
    >
      {children}
    </span>
  )
}

/// 小统计:数值(带单位)在上、名称在下。
export function Stat({ label, value, unit }: { label: string; value: ReactNode; unit?: string }) {
  return (
    <div className="min-w-0">
      <div className="truncate font-mono text-base font-medium tabular-nums">
        {value}
        {unit && <span className="ml-1 font-sans text-xs font-normal text-muted-foreground">{unit}</span>}
      </div>
      <div className="truncate text-xs text-muted-foreground">{label}</div>
    </div>
  )
}

/** 某一节没取到:原位留一张虚线卡写明原因,其余各节照常显示。 */
export function Missing({ title, reason, children }: { title: string; reason?: string; children?: ReactNode }) {
  return (
    <div role="status" className="rounded-lg border border-dashed p-4">
      {title && <div className="text-xs font-medium text-muted-foreground">{title}</div>}
      <p className={cn('break-words text-xs leading-relaxed text-amber-700', title && 'mt-2')}>
        没取到:{reason || '上游没有返回'}
      </p>
      {children}
    </div>
  )
}

/** 还没有账号信息:一句说明 + 一个主按钮。 */
export function PanelEmpty({ title, text, action }: { title: string; text: string; action: ReactNode }) {
  return (
    <div className="rounded-lg border border-dashed p-4">
      <p className="text-sm font-medium">{title}</p>
      <p className="mt-1 text-xs leading-relaxed text-muted-foreground">{text}</p>
      <div className="mt-3">{action}</div>
    </div>
  )
}

/** 首次读取时的骨架:几块与后面版式相当的灰块。 */
export function PanelSkeleton({ blocks = 'credits' }: { blocks?: 'credits' | 'cards' }) {
  const block = 'rounded-lg border border-border bg-muted/40 motion-safe:animate-pulse'
  return (
    <div className="space-y-3" role="status" aria-label="正在读取账号信息">
      <div className={`${block} h-28`} />
      {blocks === 'credits' && (
        <div className="grid grid-cols-2 gap-3">
          <div className={`${block} h-40`} />
          <div className={`${block} h-40`} />
        </div>
      )}
      {blocks === 'cards' && <div className={`${block} h-40`} />}
    </div>
  )
}

export interface ResultStep {
  label: string
  ok: boolean
  text: string
}

/** 一次操作(签到 / 领取 / 刷新)的逐项结果,写在面板顶部,可关。 */
export function OperationResult({ title, steps, onClose }: { title: string; steps: ResultStep[]; onClose: () => void }) {
  return (
    <div role="status" className="flex items-start gap-3 rounded-lg border border-border py-2.5 pl-3 pr-1.5">
      <div className="min-w-0 flex-1">
        <div className="text-xs text-muted-foreground">{title}</div>
        <ul className="mt-1 flex flex-wrap gap-x-4 gap-y-0.5 text-xs leading-relaxed">
          {steps.map((s, i) => (
            <li key={i} className="min-w-0 max-w-full break-words">
              <span className={`mr-1 font-mono ${s.ok ? 'text-emerald-700' : 'text-red-700'}`} aria-hidden="true">
                {s.ok ? '✓' : '✗'}
              </span>
              <span>{s.label}</span>
              <span className="ml-1.5 text-muted-foreground">{s.text}</span>
            </li>
          ))}
        </ul>
      </div>
      <button
        type="button"
        aria-label="关闭操作结果"
        onClick={onClose}
        className="shrink-0 rounded p-1 text-muted-foreground hover:bg-muted hover:text-foreground"
      >
        <X className="size-3.5" aria-hidden="true" />
      </button>
    </div>
  )
}

/** 需要用户看一眼的提示(拉取失败、分节没取到):浅琥珀底的一小块。 */
export function ErrorCallout({ title, lines }: { title?: string; lines: string[] }) {
  if (lines.length === 0) return null
  return (
    <div role="status" className="rounded-lg border border-amber-300/70 bg-amber-50/70 px-3 py-2 text-xs text-amber-800">
      {title && <div className="font-medium">{title}</div>}
      <div className="min-w-0 space-y-0.5 leading-relaxed">
        {lines.map((l) => <div key={l} className="break-words">{l}</div>)}
      </div>
    </div>
  )
}

/// 登录已失效的提示:这条渠道存的 refresh token 已被上游作废,只能重新走一遍设备码
/// 授权(会新建渠道;旧渠道的凭证换不回来,可删除)。
export function RevokedNotice({ section }: { section: string }) {
  return (
    // 主题的 destructive 红偏亮,小字压在浅红底上只有 3.5:1;这里的文字用 red-800
    <div role="alert" className="rounded-lg border border-red-300/70 bg-red-50/70 px-3 py-2.5 text-sm text-red-800">
      <div className="font-medium">登录已失效,请重新在线登录</div>
      <p className="mt-1 leading-relaxed">
        这条渠道保存的 refresh token 已被上游作废(与官方客户端共用过凭证、在别处重新登录过,或轮换后的新值没能写回)。
        到渠道页「{section}」区块点「在线登录」重新授权——会新建一条渠道,这一条可删除。
      </p>
    </div>
  )
}

/// 已用比例进度条:percent 是 0..100 的已用百分比,越用越红;算不出来画灰条写「未知」。
export function UsedBar({ label, percent, note, reset }: {
  label: string
  percent?: number
  /** 右侧文案(如「1,234 / 10,000」);留空按已用百分比显示 */
  note?: string
  reset?: unknown
}) {
  const pct = percent != null ? Math.min(100, Math.max(0, percent)) : undefined
  const resetText = fmtTime(reset)
  return (
    <div>
      <div className="flex items-baseline justify-between gap-2 text-xs">
        <span>{label}</span>
        <span className="font-mono text-muted-foreground">{note ?? (pct != null ? `已用 ${Math.round(pct)}%` : '未知')}</span>
      </div>
      <div className="mt-1.5 h-1.5 overflow-hidden rounded-full bg-muted">
        <div
          className={`h-full rounded-full ${pct == null ? 'bg-muted' : pct >= 90 ? 'bg-destructive' : pct >= 70 ? 'bg-amber-500' : 'bg-emerald-500'}`}
          style={{ width: `${pct ?? 0}%` }}
        />
      </div>
      {resetText && <div className="mt-1 text-xs text-muted-foreground">{resetText} 重置</div>}
    </div>
  )
}
