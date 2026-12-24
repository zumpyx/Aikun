// WorkBuddy 自动领取的排程:与后端 channel::workbuddy.rs 的 PLAN 同口径——界面只设
// 一个「起始时刻」加抖动,领奖在起始时刻与 12 小时后各一轮,上报活跃 +1 小时,
// 领成长任务 +2 小时,续期 +13 小时。这里把起始时刻展开成几点干什么,设置行和
// 详情页共用。
import { useEffect, useState } from 'react'
import { api } from '@/lib/api'

export interface WorkbuddySchedule {
  enabled: boolean
  /** 北京时间 */
  hour: number
  minute: number
  /** 到点后的随机抖动秒数 */
  jitter_secs: number
}

/** 各任务最近一次自动执行的时刻(unix 秒;没跑过是 null)。 */
export type WorkbuddyLastRuns = Record<string, number | null> | null | undefined

/** GET 排程接口的返回:排程 + 各任务上次执行的时刻。 */
export interface WorkbuddyScheduleView extends WorkbuddySchedule {
  last_runs?: WorkbuddyLastRuns
}

export const WORKBUDDY_SCHEDULE_PATH = '/api/settings/workbuddy-activities'
/** 与服务端的上限一致。 */
export const MAX_JITTER_SECS = 3600

const pad = (n: number) => String(n).padStart(2, '0')

/** 一天里的第几秒 → HH:MM(过了一天的折回来)。 */
export function hhmm(secs: number): string {
  const minutes = Math.floor((((secs % 86_400) + 86_400) % 86_400) / 60)
  return `${pad(Math.floor(minutes / 60))}:${pad(minutes % 60)}`
}

/** 起始时刻展开成的几档。 */
export function workbuddyPlan(s: Pick<WorkbuddySchedule, 'hour' | 'minute'>) {
  const anchor = s.hour * 3600 + s.minute * 60
  return {
    /** 两轮:签到、连登兑换、抽奖、礼包、猫猫旅行 */
    claim: [hhmm(anchor), hhmm(anchor + 12 * 3600)],
    report: hhmm(anchor + 3600),
    tasks: hhmm(anchor + 2 * 3600),
    keepalive: hhmm(anchor + 13 * 3600),
  }
}

const sameDay = (a: Date, b: Date) => a.toDateString() === b.toDateString()

/** 上次执行的时刻:今天只写时分,昨天写「昨天」,更早写日期。 */
export function fmtRun(secs: number | null | undefined, now = new Date()): string {
  if (secs == null) return ''
  const d = new Date(secs * 1000)
  if (Number.isNaN(d.getTime())) return ''
  const time = d.toLocaleTimeString('zh-CN', { hour12: false, hour: '2-digit', minute: '2-digit' })
  if (sameDay(d, now)) return `今天 ${time}`
  const yesterday = new Date(now)
  yesterday.setDate(now.getDate() - 1)
  if (sameDay(d, yesterday)) return `昨天 ${time}`
  return `${d.toLocaleDateString('zh-CN', { month: '2-digit', day: '2-digit' })} ${time}`
}

/** 排程展开成一句话(设置行下面那行说明)。 */
export function workbuddyPlanText(s: WorkbuddySchedule, lastRuns: WorkbuddyLastRuns): string {
  const p = workbuddyPlan(s)
  const last = lastRuns?.benefits
  return (
    `签到领奖 ${p.claim.join(' / ')} · 上报活跃 ${p.report} · 成长任务 ${p.tasks} · 续期 ${p.keepalive}` +
    (last != null ? ` · 上次自动领取 ${fmtRun(last)}` : '')
  )
}

/** 读一次自动领取的排程与上次执行(详情页标出「几点自动领」用;读不到就什么都不标)。 */
export function useWorkbuddySchedule(): WorkbuddyScheduleView | null {
  const [view, setView] = useState<WorkbuddyScheduleView | null>(null)
  useEffect(() => {
    let alive = true
    void (async () => {
      const r = await api<WorkbuddyScheduleView>('GET', WORKBUDDY_SCHEDULE_PATH)
      if (alive && r.ok) setView(r.data)
    })()
    return () => {
      alive = false
    }
  }, [])
  return view
}
