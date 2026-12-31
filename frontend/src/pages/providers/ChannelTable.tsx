import { ChevronRight } from 'lucide-react'
import { ChannelIcon } from './ChannelIcon'
import { channelIconKind, typeLabel } from './registry'
import { balance, fmtAmount, fmtClock, schedule, scheduleLabels, type ChannelCapacity, type ProviderDetail } from './types'

export function Quota({ cap }: { cap?: ChannelCapacity }) {
  const { ratio, note } = balance(cap)
  const observedAt = cap?.quota?.updated_at
    ?? (note.includes('限流余量') ? cap?.rate_limit?.updated_at : cap?.usage_updated_at)
  const title = observedAt ? '上次更新 ' + fmtClock(observedAt) : undefined
  if (ratio == null) return <span className="subtle" title={title}>{note}</span>
  const n = Math.max(0, Math.min(100, ratio * 100))
  const value = n > 0 && n < 1 ? '<1' : n < 100 && n > 99 ? '>99' : Math.round(n)
  return <div className="max-w-[212px]" title={title}>
    <div className="flex items-center gap-2.5">
      <div className="h-1.5 flex-1 overflow-hidden rounded-full bg-slate-100">
        <div style={{ width: n + '%' }} className={'h-full rounded-full ' + (n <= 15 ? 'bg-rose-500' : n < 35 ? 'bg-amber-400' : 'bg-indigo-500')}/>
      </div>
      <b className="text-[13px] font-semibold">{value}%</b>
    </div>
    <div className="subtle truncate">{note}</div>
  </div>
}

const colors = {
  ready: 'bg-emerald-50 text-emerald-700', limited: 'bg-orange-50 text-orange-700',
  cooling: 'bg-sky-50 text-sky-700', disabled: 'bg-slate-100 text-slate-500', pending: 'bg-violet-50 text-violet-700',
}
export function ScheduleBadge({ p, cap }: { p: ProviderDetail; cap?: ChannelCapacity }) {
  const { state, reason } = schedule(p, cap)
  return <div title={reason}>
    <span className={'inline-flex items-center gap-1.5 rounded-full px-2.5 py-1 text-xs font-medium ' + colors[state]}>
      <i className="size-1.5 rounded-full bg-current"/>{scheduleLabels[state]}
    </span>
    {reason && state !== 'disabled' && <div className="subtle mt-0.5 truncate">{reason}</div>}
  </div>
}

export function ChannelTable({ rows, capMap, onDetail, selection }: {
  rows: ProviderDetail[]
  capMap: Map<string,ChannelCapacity>
  onDetail: (p: ProviderDetail) => void
  selection?: { selected: Set<string>; toggleOne: (id:string) => void; toggleAll: (items:ProviderDetail[]) => void }
}) {
  return <div className={'subscriptions ' + (selection ? '' : 'compact')}>
    <table className="w-full table-fixed text-left text-sm tabular-nums">
      <thead className="bg-slate-50/80 text-xs text-slate-500">
        <tr>
          {selection && <th className="w-10 text-center"><input type="checkbox" aria-label="全选当前结果" checked={rows.length > 0 && rows.every(p => selection.selected.has(p.id))}
            ref={el => { if(el) el.indeterminate = !el.checked && rows.some(p => selection.selected.has(p.id)) }} onChange={() => selection.toggleAll(rows)}/></th>}
          <th className={selection ? 'w-[24%]' : 'w-[32%]'}>渠道 / 订阅</th>
          <th className={selection ? 'w-[23%]' : 'w-[25%]'}>剩余额度</th>
          <th>今日 / 本月 Token</th>
          <th className={selection ? 'w-[18%]' : 'w-[21%]'}>调度状态</th>
          {selection && <th className="w-[12%]">优先级 / 权重</th>}
          <th className={selection ? 'w-[76px]' : 'w-9'}><span className="sr-only">详情</span></th>
        </tr>
      </thead>
      <tbody>{rows.map(p => {
        const cap = capMap.get(p.id)
        return <tr key={p.id} className="border-t border-slate-100 hover:bg-slate-50/70 aria-selected:bg-indigo-50/50" aria-selected={selection?.selected.has(p.id)}>
          {selection && <td className="check text-center"><input type="checkbox" aria-label={'选择 ' + p.name} checked={selection.selected.has(p.id)} onChange={() => selection.toggleOne(p.id)}/></td>}
          <td className="identity">
            <button className="flex w-full items-center gap-3 text-left hover:text-indigo-600" onClick={() => onDetail(p)}>
              <ChannelIcon kind={channelIconKind(p)}/><span className="min-w-0"><span className="block truncate font-semibold" title={p.name}>{p.name}</span>
              <span className="subtle block truncate">{typeLabel(p)}</span></span>
            </button>
          </td>
          <td className="quota"><span className="mobile-label">剩余额度</span><Quota cap={cap}/></td>
          <td className="usage"><span className="mobile-label">今日 / 本月 Token</span>
            {cap?.usage_updated_at ? <div title={cap.used_today + ' / ' + cap.used_month} className="font-medium">{fmtAmount(cap.used_today)}
              <span className="subtle block">{fmtAmount(cap.used_month)}</span></div> : '—'}
          </td>
          <td className="schedule"><ScheduleBadge p={p} cap={cap}/></td>
          {selection && <td className="priority"><span className="mobile-label">优先级 / 权重</span>{p.priority} <span className="text-slate-400">/</span> {p.weight}</td>}
          <td className="action"><button aria-label={p.name + ' 详情'} className="flex items-center gap-1 rounded-lg py-2 text-[13px] font-medium text-indigo-600 hover:text-indigo-800" onClick={() => onDetail(p)}>
            {selection && '详情'}<ChevronRight size={16}/></button></td>
        </tr>
      })}</tbody>
    </table>
  </div>
}
