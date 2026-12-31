import { useState, type FormEvent, type ReactNode } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { api, errMsg, readData } from '@/lib/api'
import { QueryFailure } from '@/lib/pagination'
import { onPageMuted } from '@/lib/ui'
import { Button } from '@/components/ui/button'

export interface Schedule {
  enabled: boolean
  hour: number
  minute: number
  jitter_secs: number
}

interface ScheduleView extends Schedule {
  last_runs?: unknown
}

export const activityScheduleKey = (path: string) => ['activity-schedule', path]
const MAX_JITTER = 3600

const field =
  'h-8 rounded-md border border-border bg-card px-2 text-sm tabular-nums shadow-sm focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary/40'

export function ActivitySchedule({ path, label, describe }: {
  path: string
  label: string
  describe?: (s: Schedule, lastRuns: unknown) => ReactNode
}) {
  const qc = useQueryClient()
  const [draft, setDraft] = useState<Schedule | undefined>()
  const query = useQuery({
    queryKey: activityScheduleKey(path),
    queryFn: () => readData<ScheduleView>(path),
    refetchInterval: 15_000,
  })
  const save = useMutation({
    mutationFn: async (changes: Schedule) => {
      const response = await api<Schedule>('POST', path, changes)
      if (!response.ok) throw new Error(errMsg(response))
      return response.data
    },
    onSuccess: async (saved) => {
      await qc.cancelQueries({ queryKey: activityScheduleKey(path) })
      qc.setQueryData<ScheduleView>(activityScheduleKey(path), (current) => ({ ...current, ...saved }))
      setDraft(undefined)
    },
  })
  const schedule = draft ?? query.data

  function change(patch: Partial<Schedule>) {
    if (!schedule) return
    save.reset()
    setDraft({ ...schedule, ...patch })
  }

  function submit(event: FormEvent) {
    event.preventDefault()
    if (draft) save.mutate(draft)
  }

  const time = schedule && [schedule.hour, schedule.minute].map(value => String(value).padStart(2, '0')).join(':')

  return (
    <form className="space-y-2 rounded-lg border bg-muted/30 p-3 text-sm" onSubmit={submit}>
      <QueryFailure query={query} />
      {!schedule ? (
        query.isLoading && <p className={onPageMuted}>正在读取{label}的签到设置…</p>
      ) : (
        <>
          <fieldset disabled={save.isPending} className="flex flex-wrap items-end gap-x-4 gap-y-2">
            <label className="mr-auto flex h-8 items-center gap-2 font-medium">
              <input type="checkbox" checked={schedule.enabled} onChange={event => change({ enabled: event.target.checked })} />
              {label}
            </label>
            <label className="flex flex-col gap-1 text-xs">
              北京时间
              <input className={field} type="time" required value={time} onChange={(event) => {
                const [hour, minute] = event.target.value.split(':').map(Number)
                if (Number.isFinite(hour) && Number.isFinite(minute)) change({ hour, minute })
              }} />
            </label>
            <label className="flex flex-col gap-1 text-xs">
              最大抖动（秒）
              <input className={`${field} w-24`} type="number" required min={0} max={MAX_JITTER} step={1}
                value={schedule.jitter_secs} onChange={(event) => change({ jitter_secs: Number(event.target.value) })} />
            </label>
            <Button type="submit" size="sm" variant="outline" disabled={!draft || save.isPending}>
              {save.isPending ? '保存中…' : '保存'}
            </Button>
          </fieldset>
          {describe && <p className={`text-xs leading-relaxed ${onPageMuted}`}>{describe(schedule, query.data?.last_runs)}</p>}
          {save.isSuccess && <p role="status" className={`text-xs ${onPageMuted}`}>已保存</p>}
          {save.error && <p role="alert" className="text-xs text-destructive">{save.error.message}</p>}
        </>
      )}
    </form>
  )
}
