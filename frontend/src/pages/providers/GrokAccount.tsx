// Grok Build 账号面板:邮箱 / 档位 / 套餐与用量进度 / 模型。数据来自
// POST /api/providers/{id}/grok/account-info(契约:identity / subscription / billing /
// models 四节;某一节的上游请求失败时该节缺省,对应 *_error 是一句可读中文)。
// 档位与计费口径对照 chenyme/grok2api 的 cli/billing.go 与官方
// xai-org/grok-build 的 agent/subscription_check.rs。
import { Badge } from '@/components/ui/badge'
import {
  PanelHeader, RawFacts, RELOGIN_HINT, RevokedNotice, SectionErrors, UsedBar,
  errorLines, fmtTime, isRecord, isRevoked, num, str, type AccountPanelError,
} from './AccountPanelShared'

const ERROR_LABELS = {
  identity_error: '账号身份',
  subscription_error: '订阅信息',
  billing_error: '套餐与用量',
  models_error: '模型目录',
}

/// 档位:后端把上游 subscriptionTier 的数字映射成 0 free / 1 supergrok / 2 x_basic /
/// 3 x_premium / 4 x_premium_plus / 5 supergrok_heavy / 6 supergrok_lite;映射名本身
/// 与原样透传的字符串也认。Build 通道面向 SuperGrok / X Premium+(Heavy、Lite
/// 同属 SuperGrok 档),其余档位标黄提醒。
const TIERS: Record<string, { name: string; qualifies: boolean }> = {
  '0': { name: 'Free', qualifies: false },
  free: { name: 'Free', qualifies: false },
  '1': { name: 'SuperGrok', qualifies: true },
  supergrok: { name: 'SuperGrok', qualifies: true },
  '2': { name: 'X Basic', qualifies: false },
  x_basic: { name: 'X Basic', qualifies: false },
  '3': { name: 'X Premium', qualifies: false },
  x_premium: { name: 'X Premium', qualifies: false },
  '4': { name: 'X Premium+', qualifies: true },
  x_premium_plus: { name: 'X Premium+', qualifies: true },
  '5': { name: 'SuperGrok Heavy', qualifies: true },
  supergrok_heavy: { name: 'SuperGrok Heavy', qualifies: true },
  '6': { name: 'SuperGrok Lite', qualifies: true },
  supergrok_lite: { name: 'SuperGrok Lite', qualifies: true },
}

function tierInfo(tier: unknown): { label: string; tone: 'success' | 'warn' | 'muted'; qualifies?: boolean } {
  const raw = str(tier)
  if (!raw) return { label: '未知', tone: 'muted' }
  const hit = TIERS[raw.toLowerCase()]
  if (hit) return { label: hit.name, tone: hit.qualifies ? 'success' : 'warn', qualifies: hit.qualifies }
  return { label: raw, tone: 'muted' }
}

/// 用量数值:上游的 used / monthly_limit 是积分计数,千分位显示;小数留 2 位。
function fmtAmount(v: unknown): string {
  const n = num(v)
  return n == null ? '-' : n.toLocaleString('zh-CN', { maximumFractionDigits: 2 })
}

/// billing 节契约里的字段;其余键(上游原文与扩展字段)折叠进「原始数据」。
const BILLING_KNOWN = ['plan_code', 'plan_name', 'used', 'monthly_limit', 'usage_percent', 'period_start', 'period_end']

export function GrokAccountPanel({ info, error, busy, onRefresh }: {
  info: Record<string, unknown> | null
  error: AccountPanelError | null
  busy: boolean
  onRefresh: () => void
}) {
  const identity = info && isRecord(info.identity) ? info.identity : null
  const email = str(identity?.email)
  const userId = str(identity?.user_id)
  const tier = tierInfo(identity?.tier)

  const billing = info && isRecord(info.billing) ? info.billing : null
  const planName = str(billing?.plan_name)
  const planCode = str(billing?.plan_code)
  const used = num(billing?.used)
  const limit = num(billing?.monthly_limit)
  // 用量百分比:后端给了就用;没给按 used / monthly_limit 折算
  const percent = num(billing?.usage_percent)
    ?? (used != null && limit != null && limit > 0 ? (used / limit) * 100 : undefined)
  const period = [fmtTime(billing?.period_start), fmtTime(billing?.period_end)].filter(Boolean)
  // 契约字段之外只剩后端附带的 raw(上游原文)时直接展示它,不再套一层 {"raw": …}
  const billingExtra = (() => {
    if (!billing) return null
    const extra = Object.fromEntries(Object.entries(billing).filter(([k]) => !BILLING_KNOWN.includes(k)))
    const keys = Object.keys(extra)
    return keys.length === 1 && keys[0] === 'raw' ? extra.raw : extra
  })()
  const usageNote = [
    used != null && limit != null && limit > 0 ? `${fmtAmount(used)} / ${fmtAmount(limit)}` : used != null ? `已用 ${fmtAmount(used)}` : '',
    percent != null ? `${Math.round(percent)}%` : '',
  ].filter(Boolean).join(' · ') || undefined

  const subscription = info?.subscription ?? null
  const models = info && Array.isArray(info.models) ? info.models : []
  const revoked = isRevoked(info, error)
  // 一节都没渲染出来(既无数据也无分节错误)时把原文摆出来,不留一片空白
  const bare = !!info && !identity && !billing && subscription == null && models.length === 0
    && errorLines(info, ERROR_LABELS).length === 0

  return (
    <section className="space-y-2">
      <PanelHeader title="账号 / 套餐 / 模型" busy={busy} loaded={!!info} onRefresh={onRefresh} />

      {!info && !error ? (
        <p className="text-xs text-muted-foreground">
          点「获取账号信息」从上游拉取账号邮箱、订阅档位、套餐与用量(模型目录会同步到渠道)。
          凭证是 OAuth refresh token,access token 由网关自动换发;不要与官方 Grok CLI 共用。
        </p>
      ) : bare ? (
        <pre className="max-h-48 overflow-auto rounded-md border bg-muted/40 p-2 text-[11px]">{JSON.stringify(info, null, 2)}</pre>
      ) : (
        <div className="space-y-2 text-xs">
          {revoked && <RevokedNotice section="Grok Build" />}
          <SectionErrors info={info} labels={ERROR_LABELS} suppress={revoked ? RELOGIN_HINT : undefined} />
          {error && !revoked && <div className="text-amber-600">获取失败:{error.message}</div>}

          {identity && (
            <div className="text-xs text-muted-foreground">
              <div className="flex flex-wrap items-center gap-1.5">
                <span>账号:</span>
                <span className="text-foreground">{email || userId || '-'}</span>
                <Badge tone={tier.tone}>档位 {tier.label}</Badge>
                {userId && email && <span className="font-mono text-[11px]">{userId}</span>}
              </div>
              {tier.qualifies === false && (
                <p className="mt-0.5 text-[11px] text-amber-600">Build 通道需 SuperGrok 或 X Premium+ 订阅,当前档位的请求可能被上游拒绝。</p>
              )}
            </div>
          )}

          {billing && (
            <div className="space-y-1.5 rounded-md border p-2">
              <div className="flex items-baseline justify-between gap-2">
                <span className="text-muted-foreground">套餐</span>
                <span>
                  {planName || planCode || '-'}
                  {planName && planCode && <span className="ml-1.5 font-mono text-[11px] text-muted-foreground">{planCode}</span>}
                </span>
              </div>
              <UsedBar label="本月用量" percent={percent} note={usageNote} />
              {period.length > 0 && <div className="text-[11px] text-muted-foreground">计费周期 {period.join(' ~ ')}</div>}
              <RawFacts title="计费原始数据(上游原文)" data={billingExtra} />
            </div>
          )}

          <RawFacts title="订阅原始信息(上游原文)" data={subscription} />

          {models.length > 0 && (
            <div className="text-[11px] text-muted-foreground">上游模型目录 {models.length} 个,已同步到渠道的可用模型(逐个测试见下方「可用模型」)。</div>
          )}
        </div>
      )}
    </section>
  )
}
