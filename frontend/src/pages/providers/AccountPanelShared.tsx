// Grok / Kimi 账号面板共用的小件:两个面板结构相同(标题 + 获取按钮、失效提示、
// 分节错误、若干卡片)。数据形态见 account-info 契约:某一节的上游请求失败时该节
// 缺省、对应 *_error 是一句可读中文;凭证作废另见 isRevoked。
import { Fragment } from 'react'
import { InfoBody } from '@/components/InfoView'
import { Button } from '@/components/ui/button'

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

/// 分节错误列表:[错误键, 标签, 原因]。
export function errorLines(info: Record<string, unknown> | null, labels: Record<string, string>): Array<[string, string, string]> {
  if (!info) return []
  return Object.entries(labels)
    .map(([k, label]) => [k, label, str(info[k])] as [string, string, string])
    .filter(([, , message]) => message !== '')
}

/// 分节错误:某一节的上游请求失败时,后端在对应 *_error 里给一句可读中文。
/// suppress:含该子串的行不显示(凭证作废时四节都写同一句「重新在线登录」,已有失效提示,不再重复四遍)。
export function SectionErrors({ info, labels, suppress }: {
  info: Record<string, unknown> | null
  labels: Record<string, string>
  suppress?: string
}) {
  const lines = errorLines(info, labels).filter(([, , message]) => !(suppress && message.includes(suppress)))
  if (lines.length === 0) return null
  return (
    <div className="space-y-0.5 text-xs text-amber-600">
      {lines.map(([k, label, message]) => <div key={k}>{label}:{message}</div>)}
    </div>
  )
}

/// 登录已失效的提示:这条渠道存的 refresh token 已被上游作废,只能重新走一遍设备码
/// 授权(会新建渠道;旧渠道的凭证换不回来,可删除)。
export function RevokedNotice({ section }: { section: string }) {
  return (
    <div className="rounded-md border border-destructive/40 bg-destructive/5 p-2 text-xs text-destructive">
      <div className="font-medium">登录已失效,请重新在线登录</div>
      <p className="mt-0.5 leading-relaxed">
        这条渠道保存的 refresh token 已被上游作废(与官方客户端共用过凭证、在别处重新登录过,或轮换后的新值没能写回)。
        到渠道页「{section}」区块点「在线登录」重新授权——会新建一条渠道,这一条可删除。
      </p>
    </div>
  )
}

export function PanelHeader({ title, busy, loaded, onRefresh }: {
  title: string
  busy: boolean
  /** 已成功拉到过一次:按钮改叫「重新获取」 */
  loaded: boolean
  onRefresh: () => void
}) {
  return (
    <div className="flex items-center justify-between">
      <h4 className="font-medium">{title}</h4>
      <Button size="sm" variant="outline" disabled={busy} onClick={onRefresh}>
        {busy ? '获取中…' : loaded ? '重新获取' : '获取账号信息'}
      </Button>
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
      <div className="mt-1 h-1.5 overflow-hidden rounded-full bg-muted">
        <div
          className={`h-full rounded-full ${pct == null ? 'bg-muted' : pct >= 90 ? 'bg-destructive' : pct >= 70 ? 'bg-amber-500' : 'bg-emerald-500'}`}
          style={{ width: `${pct ?? 0}%` }}
        />
      </div>
      {resetText && <div className="mt-1 text-[11px] text-muted-foreground">{resetText} 重置</div>}
    </div>
  )
}

const isScalar = (v: unknown) =>
  typeof v === 'number' || typeof v === 'boolean' || (typeof v === 'string' && v.trim() !== '')

/// 上游原文:顶层标量字段平铺成键值,完整 JSON 折叠在下面(默认收起)。
export function RawFacts({ title, data }: { title: string; data: unknown }) {
  if (data == null || data === '') return null
  if (Array.isArray(data) && data.length === 0) return null
  if (isRecord(data) && Object.keys(data).length === 0) return null
  const scalars: Array<[string, string]> = isRecord(data)
    ? Object.entries(data)
      .filter(([, v]) => isScalar(v))
      .map(([k, v]) => [k, typeof v === 'boolean' ? (v ? '是' : '否') : String(v).trim()])
    : []
  return (
    <details className="rounded-md border p-2">
      <summary className="cursor-pointer text-xs text-muted-foreground">{title}</summary>
      {scalars.length > 0 && (
        <div className="mt-1.5 grid grid-cols-[auto_1fr] gap-x-3 gap-y-0.5 text-xs">
          {scalars.map(([k, v]) => (
            <Fragment key={k}>
              <span className="break-all text-muted-foreground">{k}</span>
              <span className="break-all">{v}</span>
            </Fragment>
          ))}
        </div>
      )}
      <div className="mt-1.5"><InfoBody data={data as Record<string, unknown>} /></div>
    </details>
  )
}
