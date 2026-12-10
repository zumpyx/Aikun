// 订阅渠道的自动活动开关。时刻是服务端按北京时间写死的，这里只开关。
import { useEffect, useState } from 'react'
import { api, errMsg } from '@/lib/api'

interface Schedule { enabled: boolean }

export function ActivitySchedule({ path, label }: { path: string; label: string }) {
  const [enabled, setEnabled] = useState(true)
  const [saved, setSaved] = useState('')
  useEffect(() => {
    void (async () => {
      const r = await api<Schedule>('GET', path)
      if (r.ok) setEnabled(r.data.enabled)
    })()
  }, [path])
  const save = async (next: boolean) => {
    setEnabled(next)
    const r = await api<Schedule>('POST', path, { enabled: next })
    setSaved(r.ok ? '已保存' : errMsg(r))
  }
  return (
    <label className="flex flex-wrap items-center gap-2 rounded-md border bg-muted/30 px-3 py-2 text-sm">
      <input type="checkbox" checked={enabled} onChange={(e) => void save(e.target.checked)} />
      {label}
      {saved && <span className="text-xs text-muted-foreground">{saved}</span>}
    </label>
  )
}
