import { Cable, Cloud } from 'lucide-react'
import zcode from '@/assets/channels/zcode.png?inline'
import workbuddy from '@/assets/channels/workbuddy.svg?inline'
import qoder from '@/assets/channels/qoder.svg?inline'
import grok from '@/assets/channels/grok.svg?inline'
import minimax from '@/assets/channels/minimax-color.svg?inline'
import deepseek from '@/assets/channels/deepseek-color.svg?inline'

const icons: Record<string, string> = {
  zcode, workbuddy, qoder, deepseek, 'grok-build': grok, 'minimax-code': minimax,
  'zai-plan': zcode, 'minimax-intl': minimax,
}

export function ChannelIcon({ kind }: { kind?: string | null }) {
  const src = icons[kind ?? '']
  const kimi = kind === 'kimi-code'
  const box = kimi ? 'bg-[#151821] text-white' : 'border border-slate-100 bg-white text-slate-500'
  return <span aria-hidden className={'grid size-9 shrink-0 place-items-center overflow-hidden rounded-xl ' + box}>
    {src ? <img alt="" src={src} className={kind === 'workbuddy' ? 'size-9' : 'size-6'}/> :
      kimi ? <b className="relative text-xl">K<span className="absolute -right-0.5 top-1 size-1 rounded-full bg-blue-400"/></b> :
      kind === 'tokenhub-intl' ? <Cloud className="text-blue-600" size={21}/> : <Cable size={19}/>}
  </span>
}
