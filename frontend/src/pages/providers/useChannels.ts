import { useQuery } from '@tanstack/react-query'
import { readAll, readData } from '@/lib/api'
import { schedule, type ProviderDetail, type ChannelCapacity, type Schedule } from './types'

export function useChannels() {
  const list = useQuery({
    queryKey: ['channels'],
    queryFn: () => readAll<ProviderDetail>('/api/providers'),
    refetchInterval: 15_000,
  })
  const allRows = list.data ?? []
  const capacity = useQuery({
    queryKey: ['channel-capacity'],
    queryFn: async () => (await readData<{ items: ChannelCapacity[] }>('/api/channels/capacity')).items,
    refetchInterval: 10_000,
    enabled: allRows.length > 0,
  })
  const capMap = new Map((capacity.data ?? []).map(c => [c.provider_id, c]))
  const counts: Record<Schedule,number> = { ready: 0, limited: 0, cooling: 0, disabled: 0, pending: 0 }
  for (const p of allRows) counts[schedule(p,capMap.get(p.id)).state]++
  return { list, capacity, allRows, capMap, counts }
}
