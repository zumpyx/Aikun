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
}
