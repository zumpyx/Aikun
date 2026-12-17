// Kimi Code 账号面板:昵称 / 区域 / 档位、5 小时与周与月额度(used_ratio)+ 重置时间、
// 钱包摘要、模型。数据来自 POST /api/providers/{id}/kimi/account-info(契约:
// identity / usage / wallet / models 四节;某一节的上游请求失败时该节缺省,对应
// *_error 是一句可读中文)。额度口径对照官方 MoonshotAI/kimi-code 的
// packages/oauth/src/managed-usage.ts、managed-userinfo.ts。
import { Badge } from '@/components/ui/badge'
import {
  PanelHeader, RELOGIN_HINT, RevokedNotice, SectionErrors, UsedBar,
  errorLines, isRecord, isRevoked, num, str, usedPercent, type AccountPanelError,
} from './AccountPanelShared'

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

export function KimiAccountPanel({ info, error, busy, onRefresh }: {
  info: Record<string, unknown> | null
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

  const models = info && Array.isArray(info.models) ? info.models : []
  const revoked = isRevoked(info, error)
  // 一节都没渲染出来(既无数据也无分节错误)时把原文摆出来,不留一片空白
  const bare = !!info && !identity && windows.length === 0 && !wallet && models.length === 0
    && errorLines(info, ERROR_LABELS).length === 0

  return (
    <section className="space-y-2">
      <PanelHeader title="账号 / 额度 / 钱包" busy={busy} loaded={!!info} onRefresh={onRefresh} />

      {!info && !error ? (
        <p className="text-xs text-muted-foreground">
          账号信息由后台自动刷新,打开详情即可看到最新结果;也可点「获取账号信息」立即拉取(手动拉取时模型目录会同步到渠道)。
          凭证是 OAuth refresh token,access token 由网关自动换发;不要与官方 Kimi Code CLI 共用。
        </p>
      ) : bare ? (
        <pre className="max-h-48 overflow-auto rounded-md border bg-muted/40 p-2 text-[11px]">{JSON.stringify(info, null, 2)}</pre>
      ) : (
        <div className="space-y-2 text-xs">
          {revoked && <RevokedNotice section="Kimi Code（国内）" />}
          <SectionErrors info={info} labels={ERROR_LABELS} suppress={revoked ? RELOGIN_HINT : undefined} />
          {error && !revoked && <div className="text-amber-600">获取失败:{error.message}</div>}

          {identity && (
            <div className="text-xs text-muted-foreground">
              <div className="flex flex-wrap items-center gap-1.5">
                <span>账号:</span>
                <span className="text-foreground">{nickname || email || userId || '-'}</span>
                {level && <Badge tone="success">{level}</Badge>}
                {region && <Badge tone="muted">{region}</Badge>}
              </div>
              {(email || phone) && <div className="mt-0.5 text-[11px]">{[email, phone].filter(Boolean).join(' · ')}</div>}
              {userId && <div className="mt-0.5 break-all font-mono text-[11px]">{userId}</div>}
            </div>
          )}

          {windows.length > 0 && (
            <div className="space-y-2 rounded-md border p-2">
              {windows.map((w) => <UsedBar key={w.key} label={w.label} percent={w.percent} reset={w.reset} />)}
            </div>
          )}

          {wallet && (
            <div className="space-y-1.5 rounded-md border p-2">
              <div className="text-muted-foreground">钱包(Extra Usage)</div>
              <div className="grid grid-cols-[5rem_1fr] items-baseline gap-x-2 gap-y-0.5">
                <span className="text-muted-foreground">余额</span>
                <span className="font-mono">{fmtMoney(balance, currency)}</span>
                <span className="text-muted-foreground">本月已用</span>
                <span className="font-mono">
                  {monthlyLimit != null && monthlyLimit > 0 ? `${fmtMoney(monthlyUsed, currency)} / ${fmtMoney(monthlyLimit, currency)}` : fmtMoney(monthlyUsed, currency)}
                </span>
              </div>
              {monthlyPct != null && <UsedBar label="本月支出上限" percent={monthlyPct} />}
            </div>
          )}

          {models.length > 0 && (
            <div className="text-[11px] text-muted-foreground">上游模型目录 {models.length} 个,已同步到渠道的可用模型(逐个测试见下方「可用模型」)。</div>
          )}
        </div>
      )}
    </section>
  )
}
