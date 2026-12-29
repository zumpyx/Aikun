// WorkBuddy(国内)账号面板:可用积分(大数 + 按来源分组的积分包与到期)、每日签到、
// 连登阶梯、活动状态(猫猫旅行 / 抽奖 / 礼包 / 成长任务)。
//
// 数据是 GET /api/providers/{id}/workbuddy/account-info 读到的落库快照(后端
// account_snapshot 的契约):quota / checkin / streak / lottery / travel / gift / tasks
// 七节;某一节的上游请求失败时该节缺省、对应 *_error 是一句可读中文。
//
// 页面只给看得懂的结果:积分按来源分块并标出到期,签到只看「今天签没签」,连登
// 画成阶梯,活动只报状态;操作结果写回面板顶部,不摆原始 JSON。
import { useEffect, useState } from 'react'
import { Dices, Gift, ListChecks, Plane, type LucideIcon } from 'lucide-react'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { api, errMsg } from '@/lib/api'
import {
  Missing, OperationResult, PanelCard as Card, PanelEmpty, PanelSkeleton, SectionHeader, Stat, Tag,
  hasData, isRecord, num, readAccountCache, str, writeAccountCache, type ResultStep,
} from './AccountPanelShared'
import { fmtClock } from './types'
import { fmtRun, useWorkbuddySchedule, workbuddyPlan } from './workbuddySchedule'

/** 与后端选路的积分闸门同值:低于它这条渠道不再参与选路。 */
const MIN_CREDITS = 100
/** 低于它标「偏低」。 */
const LOW_CREDITS = 300
/** 积分包几天内到期算急。 */
const URGENT_DAYS = 3
const DAY_MS = 24 * 3600 * 1000
/** 任务列表默认露出的条数。 */
const TASK_PREVIEW = 6

type Info = Record<string, unknown>

interface Pack {
  remain: number
  size: number
  /** 上游原串,'2026-12-23 16:02:52'(北京时间);可能为空 */
  end: string
  endAt: number | null
  source: string
  reason: string
  name: string
}

interface PackGroup {
  key: string
  label: string
  remain: number
  size: number
  packs: Pack[]
  /** 这一组里最早到期的那个包:上游原串与解析出的时间 */
  end: string
  endAt: number | null
}

interface Tier {
  days: number
  tier: string
  cards: number
  credit: number
  energy: number
  chances: number
  status: string
}

type Step = ResultStep

const pick = (o: unknown, path: string[]): unknown =>
  path.reduce<unknown>((acc, k) => (isRecord(acc) ? acc[k] : undefined), o)

/** 上游给的是不带时区的北京时间('2026-12-23 16:02:52')。 */
function parseCst(v: unknown): number | null {
  const m = /^(\d{4}-\d{2}-\d{2})[ T](\d{2}:\d{2})(?::\d{2})?$/.exec(str(v))
  if (!m) return null
  const t = new Date(`${m[1]}T${m[2]}:00+08:00`).getTime()
  return Number.isNaN(t) ? null : t
}

/** '2026-12-23 16:02:52' → '12-23';认不出的格式原样返回。 */
function fmtDay(v: unknown): string {
  const s = str(v)
  const m = /^\d{4}-(\d{2}-\d{2})/.exec(s)
  return m ? m[1] : s
}

/** 时刻(时:分);无效时间返回空串。 */
function fmtHm(d: Date): string {
  return Number.isNaN(d.getTime())
    ? ''
    : d.toLocaleTimeString('zh-CN', { hour12: false, hour: '2-digit', minute: '2-digit' })
}

/** 到达时刻:上游给秒级时间戳(旅行中)或时间串;今天 / 明天写「今天 19:29」,其余写「12/25 09:00」。 */
function fmtArrival(v: unknown): string {
  let t: number
  if (typeof v === 'number' && Number.isFinite(v)) t = v > 1e12 ? v : v * 1000
  else {
    const parsed = parseCst(v)
    if (parsed != null) t = parsed
    else {
      const s = str(v)
      if (!s) return ''
      const p = new Date(s.includes('T') ? s : s.replace(' ', 'T')).getTime()
      if (Number.isNaN(p)) return s
      t = p
    }
  }
  const d = new Date(t)
  const hm = fmtHm(d)
  const startOfDay = (x: Date) => new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime()
  const diffDays = Math.round((startOfDay(d) - startOfDay(new Date())) / DAY_MS)
  if (diffDays === 0) return `今天 ${hm}`
  if (diffDays === 1) return `明天 ${hm}`
  return `${d.toLocaleDateString('zh-CN', { month: '2-digit', day: '2-digit' })} ${hm}`
}

/** 积分按整数显示(向下取整:余额 0.61 不该显示成 1)。 */
const fmtInt = (n: number) => Math.floor(n + 1e-9).toLocaleString('zh-CN')
const fmtStat = (v: number | undefined) => (v == null ? '—' : fmtInt(v))

function daysLeft(endAt: number): number {
  return Math.ceil((endAt - Date.now()) / DAY_MS)
}

/** 积分包:可用积分取法与后端 credits_of 同口径(精确值优先,退回整数列)。 */
function readPacks(info: Info): Pack[] {
  const accounts = pick(info, ['quota', 'Response', 'Data', 'Accounts'])
  if (!Array.isArray(accounts)) return []
  const out: Pack[] = []
  for (const a of accounts) {
    if (!isRecord(a)) continue
    const attrs: Record<string, string> = {}
    if (Array.isArray(a.AccountAttributes)) {
      for (const at of a.AccountAttributes) {
        if (isRecord(at)) attrs[str(at.Key)] = str(at.Value)
      }
    }
    const remain =
      num(a.CycleCapacityRemainPrecise) ?? num(a.CapacityRemainPrecise) ?? num(a.CycleCapacityRemain) ?? num(a.CapacityRemain)
    if (remain == null) continue
    const size =
      num(a.CycleCapacitySizePrecise) ?? num(a.CycleCapacitySize) ?? num(a.CapacitySizePrecise) ?? num(a.CapacitySize)
    out.push({
      remain,
      size: size ?? 0,
      end: str(a.CycleEndTime),
      endAt: parseCst(a.CycleEndTime),
      source: attrs.grantSource,
      reason: attrs.grantReason,
      name: str(a.PackageName),
    })
  }
  // 先到期的排前面
  return out.sort((x, y) => (x.endAt ?? Infinity) - (y.endAt ?? Infinity))
}

const SOURCE_LABEL: Record<string, string> = {
  daily_checkin: '签到奖励',
  growth_travel: '成长奖励',
  trial: '体验额度',
}
const SOURCE_COLOR: Record<string, string> = {
  trial: 'bg-primary',
  daily_checkin: 'bg-emerald-500',
  growth_travel: 'bg-sky-500',
}
const FALLBACK_COLORS = ['bg-violet-400', 'bg-rose-400', 'bg-teal-500', 'bg-slate-400']

/** 按来源分组:来源取积分包的 grantSource,没有就按包名认体验版,再退回发放原因。 */
function groupPacks(packs: Pack[]): PackGroup[] {
  const groups = new Map<string, PackGroup>()
  for (const p of packs) {
    const key = p.source || (/体验/.test(p.name) ? 'trial' : p.reason || 'other')
    const g = groups.get(key) ?? {
      key,
      label: SOURCE_LABEL[key] ?? (p.reason || p.name || '其他'),
      remain: 0,
      size: 0,
      packs: [],
      end: '',
      endAt: null,
    }
    g.remain += p.remain
    g.size += p.size
    g.packs.push(p)
    if (p.endAt != null && (g.endAt == null || p.endAt < g.endAt)) {
      g.endAt = p.endAt
      g.end = p.end
    }
    groups.set(key, g)
  }
  return [...groups.values()]
}

function readTiers(streak: Info | null): Tier[] {
  const rs = pick(streak, ['redemption_status'])
  const raw = isRecord(rs) ? rs.tiers : undefined
  if (!Array.isArray(raw)) return []
  return raw.flatMap((t) => {
    if (!isRecord(t)) return []
    const tier = str(t.tier)
    return [{
      days: num(t.days) ?? 0,
      tier,
      cards: num(t.cards) ?? 0,
      credit: num(t.credit) ?? 0,
      energy: num(t.energy) ?? 0,
      chances: num(t.chances) ?? 0,
      status: isRecord(rs) ? str(rs[`tier_${tier}_status`]) : '',
    }]
  })
}

/** 档位奖励:积分 / 能量 / 补登卡 / 抽奖,只列有的。 */
function tierRewards(t: Tier): string[] {
  return [
    t.credit > 0 && `+${t.credit} 积分`,
    t.energy > 0 && `能量 ×${t.energy}`,
    t.cards > 0 && `补登卡 ×${t.cards}`,
    t.chances > 0 && `抽奖 ×${t.chances}`,
  ].filter(Boolean) as string[]
}

/** 旅行步骤在上游没活可干时把状态原样带回(还在路上 / 今天已派出)。 */
const TRAVEL_STATE: Record<string, string> = { traveling: '还在路上', idle: '今天已派出过' }

/** 活动接口都是 200 + 结果体:成败写在 ok / failed 里。 */
function stepText(step: string, detail: unknown, ok: boolean): string {
  if (isRecord(detail)) {
    const credit = num(detail.credit_num) ?? num(detail.credit) ?? num(detail.reward_credit)
    if (credit != null) return `+${credit} 积分`
    return ok ? '完成' : '失败'
  }
  const s = str(detail)
  if (!s) return ok ? (step === 'checkin' ? '已签到' : '完成') : '失败'
  return step === 'travel' ? (TRAVEL_STATE[s] ?? s) : s.length > 60 ? `${s.slice(0, 60)}…` : s
}

function benefitsSteps(d: Info): Step[] {
  if (str(d.skipped)) return [{ label: '活动', ok: false, text: str(d.skipped) }]
  const names: Record<string, string> = { checkin: '签到', streak: '连登兑换', gift: '礼包', travel: '猫猫旅行' }
  return (Array.isArray(d.steps) ? d.steps : []).flatMap((s): Step[] => {
    if (!isRecord(s)) return []
    const step = str(s.step)
    const name = names[step] ?? step
    if (s.ok === false) return [{ label: name, ok: false, text: stepText(step, s.detail, false) }]
    if (step === 'streak') {
      const redeemed = Array.isArray(s.redeemed) ? s.redeemed.filter(isRecord) : []
      const failed = redeemed.filter((r) => r.ok === false).length
      if (failed > 0) return [{ label: name, ok: false, text: `${failed} 档兑换被拒` }]
      return [{ label: name, ok: true, text: `兑换 ${redeemed.length} 档 · 抽奖 ${num(s.draws) ?? 0} 次` }]
    }
    return [{ label: name, ok: true, text: stepText(step, s.detail, true) }]
  })
}

function tasksSteps(d: Info): Step[] {
  const report = isRecord(d.report) ? d.report : {}
  const tasks = isRecord(d.tasks) ? d.tasks : {}
  const out: Step[] = [{
    label: '活跃上报',
    ok: report.ok === true,
    text: report.ok === true ? '已上报' : str(report.detail) || '失败',
  }]
  if (tasks.skipped === true) {
    out.push({ label: '成长任务', ok: true, text: '已跳过' })
    return out
  }
  const claimed = Array.isArray(tasks.claimed) ? tasks.claimed.length : 0
  const failed = Array.isArray(tasks.failed) ? tasks.failed.filter(isRecord) : []
  if (failed.length > 0) {
    const reasons = failed.map((f) => str(f.detail) || str(f.task)).filter(Boolean).join('、')
    out.push({ label: '成长任务', ok: false, text: `${failed.length} 项没领到:${reasons || '原因未知'}` })
  } else {
    out.push({ label: '成长任务', ok: true, text: claimed > 0 ? `领取 ${claimed} 个达标任务` : '没有达标可领的任务' })
  }
  return out
}

/** 左边是可用积分的大数,右边按来源分块:各包剩余 / 总量与最近到期。 */
function Credits({ info }: { info: Info }) {
  const quotaError = str(info.quota_error)
  const packs = readPacks(info)
  const groups = groupPacks(packs)
  const precise = num(info.credits)
  if (quotaError || (precise == null && groups.length === 0)) {
    return <Missing title="可用积分" reason={quotaError} />
  }
  const total = precise ?? groups.reduce((s, g) => s + g.remain, 0)
  const size = groups.reduce((s, g) => s + g.size, 0)
  const used = Math.max(0, size - total)
  const tone =
    total < MIN_CREDITS
      ? { label: `低于 ${MIN_CREDITS},已停止选路`, cls: 'text-destructive', badge: 'destructive' as const }
      : total < LOW_CREDITS
        ? { label: '偏低', cls: 'text-amber-700', badge: 'warn' as const }
        : { label: '充足', cls: '', badge: 'success' as const }
  // 认不出的来源按出现顺序领一个备用色;同一次渲染里分段条与分块必须同色,所以先算成表
  const colors: Record<string, string> = {}
  let fallback = 0
  for (const g of groups) {
    colors[g.key] = SOURCE_COLOR[g.key] ?? FALLBACK_COLORS[fallback++ % FALLBACK_COLORS.length]
  }
  const colorOf = (key: string) => colors[key]

  return (
    <div className="rounded-lg border border-border p-4">
      <div className="grid gap-x-6 gap-y-4 sm:grid-cols-[auto_1fr] sm:items-center">
        <div className="w-full min-w-0 sm:w-44 sm:shrink-0">
          <div className="flex items-center gap-2">
            <span className="text-xs text-muted-foreground">可用积分</span>
            <Badge tone={tone.badge}>{tone.label}</Badge>
          </div>
          <div className={`mt-2 font-mono text-2xl font-semibold leading-none tabular-nums ${tone.cls}`}>
            {fmtInt(total)}
          </div>
          {size > 0 && (
            <>
              <div className="mt-2 font-mono text-xs text-muted-foreground">
                共 {fmtInt(size)} · 已用 {fmtInt(used)}
              </div>
              <div className="mt-3 flex h-2 overflow-hidden rounded-full bg-muted" aria-hidden="true">
                {groups.map((g) => (
                  <div
                    key={g.key}
                    className={`h-full ${colorOf(g.key)}`}
                    style={{ width: `${Math.min(100, Math.max(0, (g.remain / size) * 100))}%` }}
                  />
                ))}
              </div>
            </>
          )}
        </div>
        {groups.length > 0 ? (
          <ul className="grid min-w-0 grid-cols-[repeat(auto-fit,minmax(8.5rem,1fr))] gap-x-5 gap-y-4">
            {groups.map((g) => {
              const days = g.endAt != null ? daysLeft(g.endAt) : null
              const urgent = days != null && days <= URGENT_DAYS
              const endText =
                days == null ? '长期有效' : days <= 0 ? '已到期' : days <= URGENT_DAYS ? `${days} 天后到期` : `${fmtDay(g.end)} 到期`
              return (
                <li key={g.key} className="min-w-0">
                  <div className="flex items-center gap-1.5 text-xs">
                    <span className={`size-2 shrink-0 rounded-full ${colorOf(g.key)}`} aria-hidden="true" />
                    <span className="truncate">{g.label}</span>
                    {g.packs.length > 1 && <span className="shrink-0 text-muted-foreground">· {g.packs.length} 包</span>}
                  </div>
                  <div className="mt-1.5 truncate font-mono text-base font-medium tabular-nums">
                    {fmtInt(g.remain)}
                    {g.size > 0 && <span className="font-normal text-muted-foreground"> / {fmtInt(g.size)}</span>}
                  </div>
                  <div className={`mt-1 truncate text-xs tabular-nums ${urgent ? 'font-medium text-amber-700' : 'text-muted-foreground'}`}>
                    {endText}
                  </div>
                </li>
              )
            })}
          </ul>
        ) : (
          <p className="self-center text-xs text-muted-foreground">没有读到积分包明细</p>
        )}
      </div>
    </div>
  )
}

const WEEKDAYS = ['一', '二', '三', '四', '五', '六', '日']
const WEEKDAY_KEYS = ['Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat', 'Sun']

/** 北京时间的今天是周几(周一 = 0);算不出来返回 -1。 */
function beijingWeekday(): number {
  const name = new Intl.DateTimeFormat('en-US', { timeZone: 'Asia/Shanghai', weekday: 'short' }).format(new Date())
  return WEEKDAY_KEYS.indexOf(name)
}

function Checkin({ checkin }: { checkin: Info }) {
  const active = checkin.active !== false
  const today = checkin.today_checked_in === true
  const week = Array.isArray(checkin.week_progress) ? checkin.week_progress.map((v) => v === true) : []
  // 上游的周进度数组偶尔不反映今天(实测「今日已签到」而数组全空):今天那一格以 today_checked_in
  // 为准,免得同一张卡里这句话和圆点对不上。
  const todayIndex = beijingWeekday()
  if (today && week.length === WEEKDAYS.length && todayIndex >= 0) week[todayIndex] = true
  return (
    <Card
      title="每日签到"
      extra={fmtDay(checkin.end_time) ? <span className="text-xs text-muted-foreground">本期至 {fmtDay(checkin.end_time)}</span> : undefined}
    >
      <div className="mt-2 flex items-baseline justify-between gap-2">
        <span className="text-base font-medium">
          {today ? '今日已签到' : active ? '今日未签到' : '活动已结束'}
        </span>
        {(today || active) && (
          <Badge tone={today ? 'success' : 'warn'}>
            {today ? `+${num(checkin.today_credit) ?? '-'} 积分` : `可领 ${num(checkin.daily_credit) ?? '-'}`}
          </Badge>
        )}
      </div>
      {week.length > 0 && (
        <div className="mt-3 flex justify-between px-1" aria-label="本周签到进度">
          {week.map((done, i) => (
            <div key={i} className="flex flex-col items-center gap-1.5">
              <span
                className={`size-2.5 rounded-full ${done ? 'bg-emerald-500' : 'border border-border bg-card'}`}
                title={`周${WEEKDAYS[i] ?? ''}:${done ? '已签' : '未签'}`}
              />
              <span className="text-xs text-muted-foreground">{WEEKDAYS[i]}</span>
            </div>
          ))}
        </div>
      )}
      <div className="mt-3 grid grid-cols-3 gap-2">
        <Stat label="连续" value={fmtStat(num(checkin.streak_days))} unit="天" />
        <Stat label="累计" value={fmtStat(num(checkin.cumulative_days))} unit="天" />
        <Stat label="本期已领" value={fmtStat(num(checkin.total_credits))} unit="积分" />
      </div>
    </Card>
  )
}

function Streak({ streak }: { streak: Info }) {
  const s = isRecord(streak.streak) ? streak.streak : {}
  const days = num(s.days) ?? 0
  const nextTier = str(s.next_tier)
  const remaining = num(s.next_tier_remaining)
  const tiers = readTiers(streak)
  const makeup = isRecord(streak.makeup_cards) ? streak.makeup_cards : {}
  return (
    <Card title="连登">
      <div className="mt-2 text-base">
        连续 <span className="font-mono font-medium tabular-nums">{days}</span> 天
        {nextTier && remaining != null && remaining > 0 && (
          <span className="text-muted-foreground"> · 距 {nextTier.replace(/d$/, ' 天')}档还差 {remaining} 天</span>
        )}
      </div>
      {/* 阶梯竖排:几档奖励并排放不下 */}
      <ol className="mt-3">
        {tiers.map((t, i) => {
          const reached = t.status === 'claimed' || days >= t.days
          const next = !reached && t.tier === nextTier
          const last = i === tiers.length - 1
          const rewards = tierRewards(t)
          return (
            <li key={t.tier} className="flex gap-2.5 pb-2.5 last:pb-0">
              <span className="relative flex w-2.5 shrink-0 justify-center">
                <span
                  className={`mt-1.5 size-2.5 rounded-full ${
                    reached ? 'bg-emerald-500' : next ? 'bg-card ring-2 ring-primary' : 'border border-border bg-card'
                  }`}
                  aria-hidden="true"
                />
                {!last && <span className={`absolute bottom-0 top-4 w-px ${reached ? 'bg-emerald-500' : 'bg-border'}`} aria-hidden="true" />}
              </span>
              <span className={`w-10 shrink-0 text-xs font-medium leading-5 ${reached || next ? '' : 'text-muted-foreground'}`}>
                {t.days} 天
              </span>
              <span className="min-w-0 flex-1 text-xs leading-5 text-muted-foreground">
                {rewards.length === 0 ? '—' : rewards.map((item) => (
                  // 分隔点跟在前一项后面:换行时不会落到行首
                  <span key={item} className="inline-block after:ml-1 after:content-['·'] last:after:content-none">
                    {item}
                  </span>
                ))}
                {t.status === 'claimable' && <Badge tone="warn" className="ml-1.5 align-[1px]">可兑换</Badge>}
                {t.status === 'claimed' && <Tag className="ml-1.5 align-[1px]">已兑换</Tag>}
              </span>
            </li>
          )
        })}
      </ol>
      <div className="mt-3 text-xs text-muted-foreground">
        补登卡 {num(makeup.balance) ?? 0} / {num(makeup.max) ?? 0}
      </div>
    </Card>
  )
}

function Tile({ icon: Icon, label, value, note, highlight, failed }: {
  icon: LucideIcon
  label: string
  value: string
  note?: string
  highlight?: boolean
  /** 这一节没取到时的原因:格子里只写「没取到」,原因放在悬停提示里 */
  failed?: string
}) {
  return (
    <div className="flex min-w-0 items-start gap-2.5 rounded-lg border border-border p-3">
      <Icon className="mt-0.5 size-4 shrink-0 text-muted-foreground" aria-hidden="true" />
      <div className="min-w-0">
        <div className="truncate text-xs text-muted-foreground">{label}</div>
        <div className={`mt-1 truncate text-sm ${highlight ? 'font-medium text-amber-700' : ''}`} title={value}>{value}</div>
        {failed ? (
          <div className="mt-0.5 truncate text-xs text-amber-700" title={failed}>没取到</div>
        ) : note ? (
          <div className="mt-0.5 truncate text-xs text-muted-foreground" title={note}>{note}</div>
        ) : null}
      </div>
    </div>
  )
}

function Activities({ info }: { info: Info }) {
  const failed = (key: string) => (str(info[`${key}_error`]) ? str(info[`${key}_error`]) : undefined)
  const travel = isRecord(info.travel) ? info.travel : null
  const lottery = isRecord(info.lottery) ? info.lottery : null
  const gift = isRecord(info.gift) ? info.gift : null
  const tasks = isRecord(info.tasks) ? info.tasks : null

  const travelValue = !travel
    ? '—'
    : travel.state === 'arrived'
      ? `可领 ${num(travel.reward_credit) ?? '-'} 积分`
      : travel.state === 'traveling'
        ? '旅行中'
        : travel.daily_limit_reached === true
          ? '今日已派出'
          : '可以派出'
  const arrive = fmtArrival(travel?.arrive_at)
  const travelNote =
    travel?.state === 'traveling' && arrive
      ? `${arrive} 到达`
      : travel?.state === 'idle'
        ? '每天一次'
        : undefined
  const giftClaimable = gift?.active === true && gift.claimed !== true && (num(gift.credit_num) ?? 0) > 0
  const chances = num(lottery?.chances)

  return (
    <div className="grid grid-cols-2 gap-2 md:grid-cols-4">
      <Tile icon={Plane} label="猫猫旅行" value={travelValue} note={travelNote} highlight={travel?.state === 'arrived'} failed={failed('travel')} />
      <Tile icon={Dices} label="抽奖机会" value={chances == null ? '—' : `${chances} 次`} note="连登兑换可得" highlight={(chances ?? 0) > 0} failed={failed('lottery')} />
      <Tile
        icon={Gift}
        label="礼包"
        value={giftClaimable ? `可领 ${num(gift?.credit_num)} 积分` : gift?.claimed === true ? '已领取' : '暂无'}
        highlight={giftClaimable}
        failed={failed('gift')}
      />
      <Tile
        icon={ListChecks}
        label="成长任务"
        value={tasks ? `${num(tasks.claimable) ?? 0} 个可领` : '—'}
        note={tasks ? `${num(tasks.in_progress) ?? 0} 个进行中 · 已领 ${num(tasks.claimed) ?? 0}` : undefined}
        highlight={(num(tasks?.claimable) ?? 0) > 0}
        failed={failed('tasks')}
      />
    </div>
  )
}

function Tasks({ tasks }: { tasks: Info }) {
  const [expanded, setExpanded] = useState(false)
  const items = (Array.isArray(tasks.items) ? tasks.items : []).filter(isRecord)
  const active = items.filter((t) => t.status === 'claimable' || t.status === 'in_progress' || t.status === 'not_accepted')
  const shown = expanded ? active : active.slice(0, TASK_PREVIEW)
  if (active.length === 0) return null
  return (
    <Card title="进行中的任务">
      <ul className="mt-2.5 grid gap-x-8 gap-y-2.5 sm:grid-cols-2">
        {shown.map((t) => {
          const current = num(t.current) ?? 0
          const target = num(t.target) ?? 0
          const claimable = t.status === 'claimable'
          const pct = target > 0 ? Math.min(100, Math.max(0, (current / target) * 100)) : 0
          return (
            <li key={str(t.code) || str(t.title)} className="min-w-0 text-xs">
              <div className="flex items-baseline justify-between gap-2">
                <span className="min-w-0 truncate">
                  {str(t.title) || str(t.code)}
                  {target > 0 && <span className="ml-1.5 font-mono text-muted-foreground">{current} / {target}</span>}
                </span>
                <span className={`shrink-0 font-mono tabular-nums ${claimable ? 'text-amber-700' : 'text-muted-foreground'}`}>
                  {num(t.credit) ? `+${t.credit}` : ''}
                </span>
              </div>
              {target > 0 && (
                <div className="mt-1 h-1 overflow-hidden rounded-full bg-muted" aria-hidden="true">
                  <div className={`h-full rounded-full ${claimable ? 'bg-amber-500' : 'bg-primary'}`} style={{ width: `${pct}%` }} />
                </div>
              )}
            </li>
          )
        })}
      </ul>
      {active.length > TASK_PREVIEW && (
        <button
          type="button"
          className="mt-2 text-xs text-primary hover:underline"
          onClick={() => setExpanded((v) => !v)}
        >
          {expanded ? '收起' : `展开全部 ${active.length} 个`}
        </button>
      )}
    </Card>
  )
}

export function WorkBuddyAccountPanel({ id, onUpdated }: { id: string; onUpdated: () => void }) {
  const cached = readAccountCache('workbuddy', id)
  const [info, setInfo] = useState<Info | null>(cached)
  const [loading, setLoading] = useState(!cached)
  const [fetchedAt, setFetchedAt] = useState(() => str(cached?.fetched_at))
  const [busy, setBusy] = useState<'refresh' | 'benefits' | 'tasks' | null>(null)
  const [result, setResult] = useState<{ title: string; steps: Step[] } | null>(null)
  // 自动领取的排程(渠道页设的):标题旁标出每天几点自动领
  const schedule = useWorkbuddySchedule()

  const apply = (data: Info) => {
    writeAccountCache('workbuddy', id, data)
    setInfo(data)
    setFetchedAt(str(data.fetched_at) || new Date().toISOString())
  }

  // 打开详情先读缓存(零上游调用);之后每 30s 轮询缓存,后台自动刷新的结果会自己出现。
  useEffect(() => {
    let alive = true
    let inflight = false
    let first = true
    const path = `/api/providers/${id}/workbuddy/account-info`
    const load = async () => {
      if (inflight) return
      inflight = true
      try {
        const r = await api<Info>('GET', path)
        if (alive && r.ok && hasData(r.data)) apply(r.data)
      } catch {
        // 轮询出错不打扰:下一轮再试
      } finally {
        inflight = false
        // 首次读完就撤骨架:没快照的话下面显示空态与「立即刷新」
        if (first) {
          first = false
          if (alive) setLoading(false)
        }
      }
    }
    void load()
    const t = window.setInterval(() => { void load() }, 30000)
    return () => {
      alive = false
      window.clearInterval(t)
    }
  }, [id])

  const refresh = async (afterClaim = false): Promise<boolean> => {
    if (!afterClaim) setResult(null)
    setBusy('refresh')
    try {
      const r = await api<Info>('POST', `/api/providers/${id}/workbuddy/account-info`, undefined, 60000)
      if (r.ok && hasData(r.data)) {
        apply(r.data)
        onUpdated()
        return true
      }
      setResult(prev => ({ title: prev?.title || '更新账号与额度', steps: [...(prev?.steps ?? []), { label: '账号信息', ok: false, text: errMsg(r) }] }))
      return false
    } finally {
      setBusy(null)
    }
  }

  // 活动(签到与旅行 / 成长任务)要串行打多个上游接口,给 60s;跑完重新拉一次快照让各卡片跟上。
  const run = async (kind: 'benefits' | 'tasks') => {
    setBusy(kind)
    try {
      const r = await api<Info>('POST', `/api/providers/${id}/workbuddy/${kind}`, undefined, 60000)
      if (!r.ok) {
        setResult({
          title: kind === 'benefits' ? '签到与旅行' : '成长任务',
          steps: [{ label: '请求', ok: false, text: errMsg(r) }],
        })
        return
      }
      const steps = kind === 'benefits' ? benefitsSteps(r.data) : tasksSteps(r.data)
      setResult({
        title: kind === 'benefits' ? '签到与旅行' : '成长任务',
        steps: steps.length > 0 ? steps : [{ label: '请求', ok: true, text: '上游没有返回步骤结果' }],
      })
      await refresh(true)
    } finally {
      setBusy(null)
    }
  }

  const personal = info?.personal !== false
  const checkin = isRecord(info?.checkin) ? info.checkin : null
  const streak = isRecord(info?.streak) ? info.streak : null
  const tasks = isRecord(info?.tasks) ? info.tasks : null
  // 某一节缺省且带着 *_error:原位显示「没取到」和原因
  const sectionError = (key: string) => (info && !isRecord(info[key]) ? str(info[`${key}_error`]) : '')
  const checkinError = sectionError('checkin')
  const streakError = sectionError('streak')
  const working = busy !== null

  return (
    <section className="space-y-3">
      <SectionHeader
        meta={info && (
          <>
            <span title="后台自动刷新">更新于 {fmtClock(fetchedAt) || '—'}</span>
            {personal && schedule && (
              <span title={schedule.enabled ? `上次自动领取:${fmtRun(schedule.last_runs?.benefits) || '还没有记录'};时间在渠道页「自动领取」里改` : '在渠道页「自动领取」里打开'}>
                · {schedule.enabled ? `自动领取 ${workbuddyPlan(schedule).claim.join(' / ')}` : '自动领取已关'}
              </span>
            )}
          </>
        )}
        actions={info && (
          <>
            {personal && (
              <>
                <Button size="sm" variant="outline" disabled={working} onClick={() => void run('benefits')}>
                  {busy === 'benefits' ? '执行中…' : '签到与旅行'}
                </Button>
                <Button size="sm" variant="outline" disabled={working} onClick={() => void run('tasks')}>
                  {busy === 'tasks' ? '执行中…' : '成长任务'}
                </Button>
              </>
            )}
            <Button size="sm" variant="outline" disabled={working} onClick={() => void refresh()}>
              {busy === 'refresh' ? '刷新中…' : '更新账号与额度'}
            </Button>
          </>
        )}
      />

      {result && <OperationResult title={result.title} steps={result.steps} onClose={() => setResult(null)} />}
      {loading ? (
        <PanelSkeleton />
      ) : !info ? (
        <PanelEmpty
          title="还没有账号信息"
          text="后台会定期更新，也可以现在获取。"
          action={<Button size="sm" disabled={working} onClick={() => void refresh()}>{busy === 'refresh' ? '刷新中…' : '更新账号与额度'}</Button>}
        />
      ) : !personal ? (
        <p className="rounded-lg border border-dashed p-4 text-xs leading-relaxed text-muted-foreground">
          企业号或静态 Key:可以对话,没有签到、积分包这些个人活动。
        </p>
      ) : (
        <div className="space-y-3">
          <Credits info={info} />
          {(checkin || checkinError || streak || streakError) && (
            <div className="grid gap-3 sm:grid-cols-2">
              {checkin ? <Checkin checkin={checkin} /> : checkinError ? <Missing title="每日签到" reason={checkinError} /> : null}
              {streak ? <Streak streak={streak} /> : streakError ? <Missing title="连登" reason={streakError} /> : null}
            </div>
          )}
          <Activities info={info} />
          {tasks && <Tasks tasks={tasks} />}
        </div>
      )}
    </section>
  )
}
