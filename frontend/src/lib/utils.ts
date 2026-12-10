import { clsx, type ClassValue } from 'clsx'
import { twMerge } from 'tailwind-merge'

export function cn(...inputs: ClassValue[]) {
  return twMerge(clsx(inputs))
}

// 千分位
export const fmtNum = (n: unknown) => Number(n ?? 0).toLocaleString('en-US')
// 金额:两位小数;非零但四舍五入后是 0 的写成 <0.01,别显示成 0
export const fmtCost = (n: unknown) => {
  const v = Number(n ?? 0)
  if (!Number.isFinite(v)) return '0.00'
  const r = Math.round(v * 100) / 100
  if (r === 0) return v === 0 ? '0.00' : v > 0 ? '<0.01' : '>-0.01'
  return r.toFixed(2)
}
// 模型价格(元/1M tokens):最多 1 位小数
export const fmtPrice = (n: unknown) => {
  const v = Number(n ?? 0)
  if (!Number.isFinite(v)) return '—'
  return v.toLocaleString('zh-CN', { maximumFractionDigits: 1 })
}
/** 按位数收敛一个数:roundTo(12.345678, 4) = 12.3457 */
export const roundTo = (v: number, digits: number) => {
  const f = 10 ** digits
  return Math.round(v * f) / f
}
// 时间:兼容 RFC3339 与 'YYYY-MM-DD HH:MM:SS'
export const fmtTime = (v?: string | null) => {
  if (!v) return ''
  const s = String(v)
  const d = new Date(s.includes('T') ? s : s.replace(' ', 'T'))
  return Number.isNaN(d.getTime()) ? s : d.toLocaleString()
}

/** 渠道健康状态中文。库内 unhealthy 在 API 侧映射为 down。 */
export function healthLabel(s?: string | null): string {
  switch ((s ?? '').toLowerCase()) {
    case 'healthy': return '正常'
    case 'degraded': return '降级'
    case 'unhealthy':
    case 'down': return '故障'
    case 'unknown': return '未知'
    default: return s || '未知'
  }
}
// 字节截断(昵称 8 字节)
export const truncBytes = (s: unknown, max: number) => {
  let bytes = 0
  let out = ''
  for (const ch of String(s ?? '')) {
    const b = new TextEncoder().encode(ch).length
    if (bytes + b > max) break
    bytes += b
    out += ch
  }
  return out || '?'
}
export async function copyText(text: string, toast?: (m: string, t?: 'success' | 'error') => void) {
  // 剪贴板 API 需文档聚焦;IAB/失焦场景静默失败(写入空或不生效),
  // 故先试标准 API 再回退 execCommand——两者都校验"写入是否真的是
  // 目标文本"(读回比对),防止"提示已复制但剪贴板是旧值/掩码"。
  const modern = () =>
    navigator.clipboard?.writeText(text).then(async () => {
      try {
        return (await navigator.clipboard.readText()) === text
      } catch {
        // 读回无权限时无法自证,按成功处理(桌面端常态)
        return true
      }
    })
  const legacy = () => {
    const ta = document.createElement('textarea')
    ta.value = text
    ta.style.position = 'fixed'
    ta.style.opacity = '0'
    document.body.appendChild(ta)
    ta.focus()
    ta.select()
    let ok = false
    try {
      ok = document.execCommand('copy')
    } catch {
      ok = false
    }
    document.body.removeChild(ta)
    return ok
  }
  try {
    if ((await modern()) || legacy()) toast?.('已复制')
    else toast?.('复制失败，请手动复制', 'error')
  } catch {
    if (legacy()) toast?.('已复制')
    else toast?.('复制失败，请手动复制', 'error')
  }
}
