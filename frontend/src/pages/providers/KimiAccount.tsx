// Kimi Code 账号面板:账号(昵称 / 区域 / 档位)、额度(5 小时 / 周 / 月窗口的已用比例与重置
// 时间)、钱包摘要。数据来自 POST /api/providers/{id}/kimi/account-info(契约:
// identity / usage / wallet / models 四节;某一节的上游请求失败时该节缺省,对应
// *_error 是一句可读中文)。额度口径对照官方 MoonshotAI/kimi-code 的
// packages/oauth/src/managed-usage.ts、managed-userinfo.ts。
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  ErrorCallout, Missing, PanelCard, PanelEmpty, PanelSkeleton, RevokedNotice, SectionHeader, Stat, Tag, UsedBar,
  RELOGIN_HINT, isRecord, isRevoked, num, str, usedPercent, type AccountPanelError,
} from './AccountPanelShared'
import { fmtClock } from './types'

const ERROR_LABELS = {
  identity_error: '账号身份',
  usage_error: '额度',
  wallet_error: '钱包',
  models_error: '模型目录',
}

/// 额度窗口:契约键名 → 标题,按此顺序画。新计费计划(Go–Ultra)没有周限,对应键
/// 缺省就不画那一行。
const USAGE_LABELS: Record<string, string> = {
  limit_5h: '5 小时窗口',
  limit_7d: '每周',
  limit_month_total: '本月总额',
  limit_month_code: '本月编程',
}

/// 区域:上游 region 字段的已知取值;认不出的原样显示。
const REGION_LABELS: Record<string, string> = { cn: '国内', 'mainland-cn': '国内', global: '国际', en: '国际', intl: '国际' }
const regionLabel = (r: unknown) => REGION_LABELS[str(r).toLowerCase()] ?? str(r)

/// 手机号:字符串,或 {country_code, number} 对象。
function fmtPhone(p: unknown): string {
  if (isRecord(p)) return [str(p.country_code), str(p.number)].filter(Boolean).join('')
  return str(p)
}

/// 钱包金额:后端已把上游定点金额(/ 1_000_000)换算成显示值;最多留 4 位小数。
function fmtMoney(v: unknown, currency?: string): string {
  const n = num(v)
  if (n == null) return '-'
  return `${n.toLocaleString('zh-CN', { maximumFractionDigits: 4 })}${currency ? ` ${currency}` : ''}`
}

export function KimiAccountPanel({ info, loading, error, busy, onRefresh }: {
  info: Record<string, unknown> | null
  /** 第一次读取还没回来 */
  loading: boolean
  error: AccountPanelError | null
  busy: boolean
  onRefresh: () => void
}) {
  const identity = info && isRecord(info.identity) ? info.identity : null
  const nickname = str(identity?.nickname)
  const email = str(identity?.email)
  const phone = fmtPhone(identity?.phone)
  const userId = str(identity?.user_id)
  const level = str(identity?.level_name)
  const region = regionLabel(identity?.region)

  const usage = info && isRecord(info.usage) ? info.usage : null
  const windows = Object.entries(USAGE_LABELS).flatMap(([key, label]) => {
    const raw = usage ? usage[key] : undefined
    if (raw == null) return []
    const w = isRecord(raw) ? raw : null
    return [{ key, label, percent: usedPercent(w?.used_ratio), reset: w?.reset_time }]
  })

  const wallet = info && isRecord(info.wallet) ? info.wallet : null
  const currency = str(wallet?.currency) || undefined
  const balance = num(wallet?.balance)
  const monthlyUsed = num(wallet?.monthly_used)
  const monthlyLimit = num(wallet?.monthly_limit)
  const monthlyPct = monthlyUsed != null && monthlyLimit != null && monthlyLimit > 0 ? (monthlyUsed / monthlyLimit) * 100 : undefined

  const revoked = isRevoked(info, error)
  // 凭证作废时四节写的是同一句提示,已有失效提示,不再逐节重复
  const sectionError = (key: keyof typeof ERROR_LABELS) => {
    const message = info ? str(info[key]) : ''
    return message && !(revoked && message.includes(RELOGIN_HINT)) ? message : ''
  }
  const identityError = sectionError('identity_error')
  const usageError = sectionError('usage_error')
  // 模型目录没有自己的卡片:没取到时只在提示里写一句
  const callout = [
    ...(sectionError('models_error') ? [`${ERROR_LABELS.models_error}没取到:${sectionError('models_error')}`] : []),
    ...(error && !revoked ? [`获取失败:${error.message}`] : []),
  ]
  const bare = !!info && !identity && windows.length === 0 && !wallet && callout.length === 0 && !revoked

  return (
    <section className="space-y-3">
      <SectionHeader
        title="账号与额度"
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
          {revoked && <RevokedNotice section="Kimi Code（国内）" />}
          <ErrorCallout lines={callout} />
          {bare && (
            <p className="rounded-lg border border-dashed p-4 text-xs leading-relaxed text-muted-foreground">账号信息里没有可展示的内容。</p>
          )}
          {(identity || windows.length > 0 || identityError || usageError) && !revoked && (
            <div className="grid gap-3 sm:grid-cols-2">
              {identity ? (
                <PanelCard title="身份">
                  <div className="mt-2 flex flex-wrap items-center gap-2">
                    <span className="break-all text-base font-medium">{nickname || email || userId || '-'}</span>
                    {level && <Badge tone="success">{level}</Badge>}
                    {region && <Tag>{region}</Tag>}
                  </div>
                  {(email || phone) && (
                    <div className="mt-2 break-all text-xs text-muted-foreground">{[email, phone].filter(Boolean).join(' · ')}</div>
                  )}
                  {userId && <div className="mt-1 break-all font-mono text-xs text-muted-foreground">{userId}</div>}
                </PanelCard>
              ) : (
                <Missing title="身份" reason={identityError} />
              )}
              {windows.length > 0 ? (
                <PanelCard title="用量">
                  <div className="mt-3 space-y-3.5">
                    {windows.map((w) => <UsedBar key={w.key} label={w.label} percent={w.percent} reset={w.reset} />)}
                  </div>
                </PanelCard>
              ) : (
                <Missing title="额度" reason={usageError} />
              )}
            </div>
          )}
          {wallet && (
            <PanelCard title="钱包(Extra Usage)">
              <div className="mt-3 grid gap-x-8 gap-y-4 sm:grid-cols-[auto_1fr] sm:items-center">
                <div className="flex shrink-0 gap-8">
                  <Stat label="余额" value={fmtMoney(balance, currency)} />
                  <Stat
                    label="本月已用"
                    value={monthlyLimit != null && monthlyLimit > 0
                      ? `${fmtMoney(monthlyUsed, currency)} / ${fmtMoney(monthlyLimit, currency)}`
                      : fmtMoney(monthlyUsed, currency)}
                  />
                </div>
                {monthlyPct != null && <UsedBar label="本月支出上限" percent={monthlyPct} />}
              </div>
            </PanelCard>
          )}
        </div>
      )}
    </section>
  )
}
