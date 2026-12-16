// 渠道页共用类型(原 Providers.tsx 导出的 ProviderDetail;Dashboard / Models
// 页各自有本地行类型,不依赖这里)。
export interface ProviderDetail {
  id: string
  name: string
  note?: string | null
  website_url?: string | null
  channel_kind?: string | null
  protocols?: string[]
  provider_type: string
  default_protocol: string
  openai_base_url: string
  anthropic_base_url: string
  balance_url?: string | null
  api_key?: string
  models: string[]
  priority: number
  weight: number
  max_retries: number
  timeout_secs: number
  proxy_url?: string | null
  model_mapping?: Record<string, string> | null
  is_active: boolean
  health_status: string
  disabled_reason?: string | null
  latency_ms: number
  error_rate?: number | null
  /** 限流/额度不足冷却截止(RFC3339);null = 未冷却。到期自动恢复,不改 is_active */
  cooldown_until?: string | null
  /** 冷却类型:rate_limit / quota;空串 = 无冷却 */
  cooldown_kind?: string | null
  cooldown_reason?: string | null
  /** 每渠道冷却时长覆盖(秒);0 = 全局默认 */
  rate_limit_cooldown_secs?: number
  quota_cooldown_secs?: number
}

/** 渠道当前是否处于冷却窗口内(到期即恢复)。 */
export function coolingDown(p: ProviderDetail): boolean {
  if (!p.cooldown_until) return false
  const until = Date.parse(p.cooldown_until)
  return Number.isFinite(until) && until > Date.now()
}

/** 冷却剩余时间(秒,向下取整);未冷却为 0。 */
export function cooldownLeftSecs(p: ProviderDetail, now = Date.now()): number {
  if (!p.cooldown_until) return 0
  const until = Date.parse(p.cooldown_until)
  if (!Number.isFinite(until) || until <= now) return 0
  return Math.floor((until - now) / 1000)
}

/** 秒 → 「4分12秒」/「1小时03分」这类紧凑写法。 */
export function fmtDuration(secs: number): string {
  const s = Math.max(0, Math.floor(secs))
  if (s < 60) return `${s} 秒`
  const m = Math.floor(s / 60)
  if (m < 60) return `${m} 分 ${s % 60} 秒`
  const h = Math.floor(m / 60)
  if (h < 24) return `${h} 小时 ${String(m % 60).padStart(2, '0')} 分`
  return `${Math.floor(h / 24)} 天 ${h % 24} 小时`
}

/** 冷却类型的中文标签。 */
export function cooldownLabel(kind?: string | null): string {
  return kind === 'quota' ? '额度不足' : kind === 'rate_limit' ? '限流' : '冷却'
}
