// MiniMax Code 自动签到排程(全局一份,落在 setting 记录;服务端按北京时间执行)。
import { useEffect, useState } from 'react'
import { api, errMsg } from '@/lib/api'
import { Button } from '@/components/ui/button'

interface Schedule { enabled: boolean; hour: number; minute: number; jitter_secs: number }

const DEFAULT: Schedule = { enabled: true, hour: 8, minute: 0, jitter_secs: 300 }
const clamp = (v: number, max: number) => Math.min(max, Math.max(0, Number.isNaN(v) ? 0 : v))

export function MiniMaxSchedule() {
  const [s, setS] = useState<Schedule>(DEFAULT)
  const [saved, setSaved] = useState('')
  useEffect(() => {
    void (async () => {
      const r = await api<Schedule>('GET', '/api/settings/minimax-checkin')
      if (r.ok) setS(r.data)
    })()
  }, [])
  const save = async () => {
    const next: Schedule = { ...s, hour: clamp(s.hour, 23), minute: clamp(s.minute, 59), jitter_secs: clamp(s.jitter_secs, 3600) }
    const r = await api<Schedule>('POST', '/api/settings/minimax-checkin', next)
    if (r.ok) { setS(r.data); setSaved('已保存，下一轮按新时间执行') }
    else setSaved(errMsg(r))
  }
  return (
    <div className="flex flex-wrap items-end gap-3 rounded-md border bg-muted/30 px-3 py-2 text-sm">
      <label className="flex items-center gap-2">
        <input type="checkbox" checked={s.enabled} onChange={(e) => setS({ ...s, enabled: e.target.checked })} />
        自动签到
      </label>
      <label className="flex items-center gap-1">
        北京时间
        <input className="w-14 rounded border border-border bg-card px-1" type="number" min={0} max={23} value={s.hour}
          onChange={(e) => setS({ ...s, hour: Number(e.target.value) })} />
        :
        <input className="w-14 rounded border border-border bg-card px-1" type="number" min={0} max={59} value={s.minute}
          onChange={(e) => setS({ ...s, minute: Number(e.target.value) })} />
      </label>
      <label className="flex items-center gap-1">
        抖动
        <input className="w-20 rounded border border-border bg-card px-1" type="number" min={0} max={3600} value={s.jitter_secs}
          onChange={(e) => setS({ ...s, jitter_secs: Number(e.target.value) })} />
        秒
      </label>
      <Button size="sm" variant="outline" onClick={() => void save()}>保存</Button>
      {saved && <span className="text-xs text-muted-foreground">{saved}</span>}
    </div>
  )
}
