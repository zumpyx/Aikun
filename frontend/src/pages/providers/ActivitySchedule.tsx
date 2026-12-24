// 订阅渠道的自动活动设置。只有开关的类型(Qoder)勾一下就存,时刻写死在服务端,用 note
// 交代一句;带时刻的类型(timed,WorkBuddy)还能设每天的起始时刻(北京时间)与抖动秒数,
// 填完点「保存」整份存下。
import { useEffect, useState, type ReactNode } from 'react'
import { api, errMsg } from '@/lib/api'
import { onPageMuted } from '@/lib/ui'
import { Button } from '@/components/ui/button'

interface Schedule {
  enabled: boolean
  hour?: number
  minute?: number
  jitter_secs?: number
  /** 带时刻的类型:GET 多带各任务最近一次自动执行的时刻(各类型自己的形状) */
  last_runs?: unknown
}

const clamp = (v: number, max: number) => Math.min(max, Math.max(0, Number.isNaN(v) ? 0 : v))
const MAX_JITTER = 3600

const field =
  'h-7 w-14 rounded-md border border-border bg-card px-2 text-right text-sm tabular-nums shadow-sm focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary/40'

export function ActivitySchedule({ path, label, timed, note, describe }: {
  path: string
  label: string
  /** 只有开关的类型:一句说明固定在几点跑 */
  note?: string
  /** 带时刻:可设每天的起始时间与抖动 */
  timed?: boolean
  /** 时刻怎么用的说明(几点领奖、几点续期、上次执行),画在设置行下面 */
  describe?: (s: Required<Omit<Schedule, 'last_runs'>>, lastRuns: unknown) => ReactNode
}) {
  const [s, setS] = useState<Required<Omit<Schedule, 'last_runs'>>>({ enabled: true, hour: 9, minute: 0, jitter_secs: 300 })
  const [lastRuns, setLastRuns] = useState<unknown>(null)
  const [saved, setSaved] = useState('')

  useEffect(() => {
    void (async () => {
      const r = await api<Schedule>('GET', path)
      if (!r.ok) return
      setS({ enabled: r.data.enabled, hour: r.data.hour ?? 9, minute: r.data.minute ?? 0, jitter_secs: r.data.jitter_secs ?? 300 })
      setLastRuns(r.data.last_runs ?? null)
    })()
  }, [path])

  // 只有开关的类型:勾一下就存
  const toggleNow = async (next: boolean) => {
    setS((prev) => ({ ...prev, enabled: next }))
    const r = await api<Schedule>('POST', path, { enabled: next })
    setSaved(r.ok ? '已保存' : errMsg(r))
  }

  const save = async () => {
    const next = {
      enabled: s.enabled,
      hour: clamp(s.hour, 23),
      minute: clamp(s.minute, 59),
      jitter_secs: clamp(s.jitter_secs, MAX_JITTER),
    }
    const r = await api<Schedule>('POST', path, next)
    if (r.ok) {
      setS(next)
      setSaved('已保存,下一轮按新时间执行')
    } else {
      setSaved(errMsg(r))
    }
  }

  return (
    <div className="space-y-1.5 rounded-md border bg-muted/30 px-3 py-2 text-sm">
      <div className="flex flex-wrap items-center gap-x-3 gap-y-2">
        <label className="flex items-center gap-2 leading-relaxed">
          <input
            type="checkbox"
            checked={s.enabled}
            onChange={(e) => (timed ? setS((prev) => ({ ...prev, enabled: e.target.checked })) : void toggleNow(e.target.checked))}
          />
          {label}
        </label>
        {timed && (
          <>
            <label className="flex items-center gap-1 leading-relaxed">
              北京时间
              <input className={field} aria-label="小时" type="number" min={0} max={23} value={s.hour}
                onChange={(e) => setS((prev) => ({ ...prev, hour: Number(e.target.value) }))} />
              :
              <input className={field} aria-label="分钟" type="number" min={0} max={59} value={s.minute}
                onChange={(e) => setS((prev) => ({ ...prev, minute: Number(e.target.value) }))} />
            </label>
            <label className="flex items-center gap-1">
              抖动
              <input className={`${field} w-20`} aria-label="抖动秒数" type="number" min={0} max={MAX_JITTER} value={s.jitter_secs}
                onChange={(e) => setS((prev) => ({ ...prev, jitter_secs: Number(e.target.value) }))} />
              秒
            </label>
            <Button size="sm" variant="outline" onClick={() => void save()}>保存</Button>
          </>
        )}
        {saved && <span className="text-xs text-muted-foreground">{saved}</span>}
      </div>
      {note && <div className={`text-xs leading-relaxed ${onPageMuted}`}>{note}</div>}
      {timed && describe && (
        <div className={`text-xs leading-relaxed ${onPageMuted}`}>{describe(s, lastRuns)}</div>
      )}
    </div>
  )
}
