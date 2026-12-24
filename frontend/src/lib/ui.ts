// 跨页面共用的小件:图表量宽的 hook、日期口径、页面底色上的弱化文字。
import { useLayoutEffect, useState } from 'react'

/** 「今日 / 近 N 天」一律按 UTC 日切分。页面上不写 (UTC),放进悬停说明。 */
export const DAY_NOTE = '按 UTC 日统计,北京时间早上 08:00 换日'

/** 直接落在页面底色上的说明文字:muted-foreground 在卡片里够对比度,在页面底色上差一点。 */
export const onPageMuted = 'text-slate-600'

/** 量容器宽度,让图表按真实像素画:窄屏下 SVG 整体缩放会把刻度字缩到看不清。
 *  回调式 ref——图表常在数据到达后才挂载,普通 ref 在首次 effect 里拿到的是 null。 */
export function useWidth<T extends HTMLElement>() {
  const [el, setEl] = useState<T | null>(null)
  const [w, setW] = useState(0)
  useLayoutEffect(() => {
    if (!el) return
    const measure = () => setW(Math.floor(el.clientWidth))
    measure()
    const ro = new ResizeObserver(measure)
    ro.observe(el)
    return () => ro.disconnect()
  }, [el])
  return [setEl, w] as const
}
