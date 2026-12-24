// Grok Build 账号面板:账号(邮箱 / 档位)+ 套餐与本月用量。数据来自
// POST /api/providers/{id}/grok/account-info(契约:identity / subscription / billing /
// models 四节;某一节的上游请求失败时该节缺省,对应 *_error 是一句可读中文)。
// 档位与计费口径对照 chenyme/grok2api 的 cli/billing.go 与官方
// xai-org/grok-build 的 agent/subscription_check.rs。
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  ErrorCallout, Missing, PanelCard, PanelEmpty, PanelSkeleton, RevokedNotice, SectionHeader, Tag, UsedBar,
  RELOGIN_HINT, fmtTime, isRecord, isRevoked, num, str, type AccountPanelError,
} from './AccountPanelShared'
import { fmtClock } from './types'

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

export function GrokAccountPanel({ info, loading, error, busy, onRefresh }: {
  info: Record<string, unknown> | null
  /** 第一次读取还没回来 */
  loading: boolean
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
  const usageNote = [
    used != null && limit != null && limit > 0 ? `${fmtAmount(used)} / ${fmtAmount(limit)}` : used != null ? `已用 ${fmtAmount(used)}` : '',
    percent != null ? `${Math.round(percent)}%` : '',
  ].filter(Boolean).join(' · ') || undefined

  const revoked = isRevoked(info, error)
  // 凭证作废时四节写的是同一句提示,已有失效提示,不再逐节重复
  const sectionError = (key: keyof typeof ERROR_LABELS) => {
    const message = info ? str(info[key]) : ''
    return message && !(revoked && message.includes(RELOGIN_HINT)) ? message : ''
  }
  const identityError = sectionError('identity_error')
  const billingError = sectionError('billing_error')
  // 订阅原文与模型目录没有自己的卡片:没取到时只在提示里写一句
  const looseErrors = (['subscription_error', 'models_error'] as const)
    .filter((k) => sectionError(k))
    .map((k) => `${ERROR_LABELS[k]}没取到:${sectionError(k)}`)
  const callout = [
    ...looseErrors,
    ...(error && !revoked ? [`获取失败:${error.message}`] : []),
  ]
  const bare = !!info && !identity && !billing && callout.length === 0 && !revoked

  return (
    <section className="space-y-3">
      <SectionHeader
        title="账号与套餐"
        meta={info && <span title="后台自动刷新">更新于 {fmtClock(str(info.fetched_at)) || '—'}</span>}
        actions={info && (
          <Button size="sm" variant="outline" disabled={busy} onClick={onRefresh}>
            {busy ? '获取中…' : '刷新'}
          </Button>
        )}
      />

      {loading ? (
        <PanelSkeleton blocks="cards" />
      ) : !info && !error ? (
        <PanelEmpty
          title="还没有账号信息"
          text="后台会自动拉取,也可以现在拉取。"
          action={<Button size="sm" disabled={busy} onClick={onRefresh}>{busy ? '获取中…' : '获取账号信息'}</Button>}
        />
      ) : (
        <div className="space-y-3">
          {revoked && <RevokedNotice section="Grok Build" />}
          <ErrorCallout lines={callout} />
          {bare && (
            <p className="rounded-lg border border-dashed p-4 text-xs leading-relaxed text-muted-foreground">账号信息里没有可展示的内容。</p>
          )}
          {(identity || identityError) && !revoked && (
            <div className="grid gap-3 sm:grid-cols-2">
              {identity ? (
                <PanelCard title="身份">
                  <div className="mt-2 break-all text-base font-medium">{email || userId || '-'}</div>
                  <div className="mt-2 flex flex-wrap items-center gap-1.5">
                    <span className="text-xs text-muted-foreground">档位</span>
                    {/* 认不出的档位没有红绿含义,用描边标签(实底灰标签上的字对比度不够) */}
                    {tier.tone === 'muted' ? <Tag>{tier.label}</Tag> : <Badge tone={tier.tone}>{tier.label}</Badge>}
                  </div>
                  {userId && email && <div className="mt-1.5 break-all font-mono text-xs text-muted-foreground">{userId}</div>}
                  {tier.qualifies === false && (
                    <p className="mt-2 text-xs leading-relaxed text-amber-700">Build 通道需 SuperGrok 或 X Premium+ 订阅,当前档位的请求可能被上游拒绝。</p>
                  )}
                </PanelCard>
              ) : (
                <Missing title="身份" reason={identityError} />
              )}
              {billing ? (
                <PanelCard
                  title="套餐与用量"
                  extra={period.length > 0 && <span className="text-xs text-muted-foreground">{period.join(' ~ ')}</span>}
                >
                  <div className="mt-2 flex flex-wrap items-baseline gap-2">
                    <span className="text-base font-medium">{planName || planCode || '-'}</span>
                    {planName && planCode && <span className="font-mono text-xs text-muted-foreground">{planCode}</span>}
                  </div>
                  <div className="mt-3">
                    <UsedBar label="本月用量" percent={percent} note={usageNote} />
                  </div>
                </PanelCard>
              ) : (
                <Missing title="套餐与用量" reason={billingError} />
              )}
            </div>
          )}
        </div>
      )}
    </section>
  )
}
