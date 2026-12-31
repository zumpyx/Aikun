// 渠道页共用类型(运营总览与渠道管理共用)。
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
  /** 当前连续失败次数(成功清零;429/客户端 4xx 不计) */
  consecutive_failures?: number | null
  last_health_check?: string | null
  /** 限流/额度不足冷却截止(RFC3339);null = 未冷却。到期自动恢复,不改 is_active */
  cooldown_until?: string | null
  /** 冷却类型:rate_limit / quota;空串 = 无冷却 */
  cooldown_kind?: string | null
  cooldown_reason?: string | null
  /** 每渠道冷却时长覆盖(秒);0 = 全局默认 */
  rate_limit_cooldown_secs?: number
  quota_cooldown_secs?: number
  /** 每渠道每日/每月 Token 预算;0 = 不限制 */
  daily_token_budget?: number
  monthly_token_budget?: number
}

/** 渠道容量快照(GET /api/channels/capacity 的单条)。 */
export interface ChannelCapacity {
  provider_id: string
  name: string
  channel_kind: string
  is_active: boolean
  health_status?: string
  cooldown_until?: string | null
  cooldown_kind?: string
  credit_balance?: number | null
  credit_blocked?: boolean
  breaker_open?: boolean
  daily_token_budget: number
  monthly_token_budget: number
  used_today: number
  used_month: number
  tokens_10m: number
  tokens_1h: number
  requests_10m: number
  burn_tokens_per_min: number
  rate_limit: {
    requests: { remaining: number | null; limit: number | null; reset_at: string | null }
    tokens: { remaining: number | null; limit: number | null; reset_at: string | null }
    updated_at: string | null
  }
  quota: {
    source: string
    remaining: number | null
    total: number | null
    unit: string
    reset_at: string | null
    exhausted: boolean
    updated_at: string | null
  } | null
  remaining_ratio: number | null
  eta_secs: number | null
  factor: number
  exhausted_until: string | null
  exhausted_reason: string | null
  usage_updated_at: string | null
}

/** 渠道当前是否处于冷却窗口内(到期即恢复)。 */
export function coolingDown(p: Pick<ProviderDetail, 'cooldown_until'>): boolean {
  if (!p.cooldown_until) return false
  const until = Date.parse(p.cooldown_until)
  return Number.isFinite(until) && until > Date.now()
}

/** 冷却剩余时间(秒,向下取整);未冷却为 0。 */
export function cooldownLeftSecs(p: Pick<ProviderDetail, 'cooldown_until'>, now = Date.now()): number {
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

/** 时间(RFC3339 或 'YYYY-MM-DD HH:MM:SS')→ 今天只写时刻,否则带月日;空值或认不出返回空串。 */
export function fmtClock(v?: string | null): string {
  if (!v) return ''
  const d = new Date(v.includes('T') ? v : v.replace(' ', 'T'))
  if (Number.isNaN(d.getTime())) return ''
  const sameDay = d.toDateString() === new Date().toDateString()
  return sameDay
    ? d.toLocaleTimeString('zh-CN', { hour12: false, hour: '2-digit', minute: '2-digit' })
    : `${d.toLocaleDateString('zh-CN', { month: '2-digit', day: '2-digit' })} ${d.toLocaleTimeString('zh-CN', { hour12: false, hour: '2-digit', minute: '2-digit' })}`
}

/** 冷却类型的中文标签。 */
export function cooldownLabel(kind?: string | null): string {
  return kind === 'quota' ? '额度不足' : kind === 'rate_limit' ? '限流' : '冷却'
}

/** token 数 / 额度的紧凑量纲:1.2M / 34.5K,小的数保留原值。 */
export function fmtAmount(v?: number | null): string {
  if (v == null || !Number.isFinite(v)) return '-'
  const abs = Math.abs(v)
  if (abs >= 1_000_000_000) return `${(v / 1_000_000_000).toFixed(2)}B`
  if (abs >= 1_000_000) return `${(v / 1_000_000).toFixed(2)}M`
  if (abs >= 1_000) return `${(v / 1_000).toFixed(1)}K`
  return Number.isInteger(v) ? String(v) : v.toFixed(2)
}

/** 渠道状态筛选:把一条渠道归入用户看得懂的状态集合(可同时命中多个)。 */
export type ChannelStatusFilter =
  | 'all' | 'enabled' | 'disabled' | 'cooling' | 'healthy' | 'degraded' | 'unhealthy' | 'unknown'

export function matchesStatusFilter(p: ProviderDetail, filter: ChannelStatusFilter): boolean {
  switch (filter) {
    case 'all': return true
    case 'enabled': return p.is_active
    case 'disabled': return !p.is_active
    case 'cooling': return coolingDown(p)
    case 'healthy': return p.health_status === 'healthy'
    case 'degraded': return p.health_status === 'degraded'
    case 'unhealthy': return p.health_status === 'unhealthy' || p.health_status === 'down'
    case 'unknown': return !['healthy', 'degraded', 'unhealthy', 'down'].includes(p.health_status)
  }
}

export const STATUS_FILTER_LABELS: Record<ChannelStatusFilter, string> = {
  all: '全部状态',
  enabled: '启用中',
  disabled: '已停用',
  cooling: '冷却中',
  healthy: '健康',
  degraded: '降级',
  unhealthy: '故障',
  unknown: '未测',
}

export const scheduleLabels = { ready: '正常调度', limited: '调度受限', cooling: '冷却中', disabled: '已停用', pending: '待确认' }
export type Schedule = keyof typeof scheduleLabels

export function schedule(p: ProviderDetail, c?: ChannelCapacity): { state: Schedule; reason: string } {
  if (!p.is_active) return { state: 'disabled', reason: p.disabled_reason || '未参与调度' }
  if (coolingDown(p)) return { state: 'cooling', reason: cooldownLabel(p.cooldown_kind) + ' · ' + fmtClock(p.cooldown_until) + ' 恢复' }
  if (!p.models?.length && !Object.keys(p.model_mapping ?? {}).length) return { state: 'limited', reason: '未配置模型' }
  if (!c) return { state: 'pending', reason: '暂无容量数据' }
  if (c.credit_blocked) return { state: 'limited', reason: '积分不足' }
  if (c.exhausted_until || c.quota?.exhausted) return { state: 'limited', reason: c.exhausted_reason || '额度耗尽' }
  if (c.breaker_open) return { state: 'limited', reason: '熔断中' }
  if (['unhealthy','down'].includes(p.health_status)) return { state: 'limited', reason: '健康异常' }
  if (c.factor < 1) return { state: 'limited', reason: '容量降权 × ' + Number(c.factor.toFixed(2)) }
  if (p.health_status === 'degraded') return { state: 'limited', reason: '健康降级' }
  if (p.health_status !== 'healthy') return { state: 'pending', reason: '尚未探测' }
  return { state: 'ready', reason: '' }
}

// remaining_ratio 还包含速率限制与本地预算，不能用它代替订阅余量。
export function balance(c?: ChannelCapacity) {
  const q = c?.quota
  if (q?.remaining != null) {
    const total = q.unit === '%' ? 100 : q.total
    return { ratio: total && total > 0 ? q.remaining / total : null,
      note: q.unit === '%' ? (q.reset_at ? fmtClock(q.reset_at) + ' 重置' : '订阅额度')
        : fmtAmount(q.remaining) + (total ? ' / ' + fmtAmount(total) : '') + ' ' + (q.source === 'zcode' ? '额度' : q.unit === 'credits' ? '积分' : q.unit) }
  }
  if (c?.credit_balance != null) return { ratio: null, note: fmtAmount(c.credit_balance) + ' 积分' }
  if (c?.usage_updated_at) {
    const budgets = [
      { total: c.daily_token_budget, used: c.used_today, note: '日预算' },
      { total: c.monthly_token_budget, used: c.used_month, note: '月预算' },
    ].filter(b => b.total > 0).map(b => ({ ratio: Math.max(0, 1 - b.used / b.total), note: b.note }))
    if (budgets.length) return budgets.sort((a,b) => a.ratio - b.ratio)[0]
  }
  const windows = [
    { window: c?.rate_limit?.tokens, label: 'Token 限流余量' },
    { window: c?.rate_limit?.requests, label: '请求限流余量' },
  ].flatMap(({ window, label }) => {
    if (window?.remaining == null) return []
    const ratio = window.limit && window.limit > 0 ? window.remaining / window.limit : null
    return [{ ratio, note: label + ' ' + fmtAmount(window.remaining) }]
  })
  if (windows.length) return windows.sort((a, b) => (a.ratio ?? 1) - (b.ratio ?? 1))[0]
  return { ratio: null, note: c ? '额度未上报' : '暂无数据' }
}
