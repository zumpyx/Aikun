import { useQuery, useQueryClient, type QueryClient } from '@tanstack/react-query'
import { readData } from '@/lib/api'

const snapshotKey = (id: string, kind: string) => ['account-info', id, kind]

export function useAccountSnapshot<T>(id: string, kind: string, enabled = true) {
  const qc = useQueryClient()
  const key = snapshotKey(id, kind)
  const query = useQuery({
    queryKey: key,
    queryFn: () => readData<T>(`/api/providers/${id}/${kind}/account-info`),
    enabled,
    retry: false,
    refetchInterval: 10_000,
  })
  const apply = async (data: T) => {
    await qc.cancelQueries({ queryKey: key })
    qc.setQueryData(key, data)
  }
  return { ...query, apply }
}

export function refreshAccountViews(qc: QueryClient, id: string) {
  void qc.invalidateQueries({ queryKey: ['account-info', id] })
  void qc.invalidateQueries({ queryKey: ['channel-capacity'] })
  void qc.invalidateQueries({ queryKey: ['channels'] })
}
