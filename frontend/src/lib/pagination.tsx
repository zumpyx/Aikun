import { useEffect, useState } from 'react'
import { useQuery } from '@tanstack/react-query'
import { Button } from '@/components/ui/button'
import { readPage } from './api'

export function usePagedList<T>(key: string, path: string) {
  const size = 50
  const [cursor, setCursor] = useState({ path, page: 0 })
  const page = cursor.path === path ? cursor.page : 0
  const query = useQuery({
    queryKey: [key, path, page, size],
    queryFn: () => readPage<T>(path, page * size, size),
  })
  const total = query.data?.total ?? 0
  const pages = Math.max(1, Math.ceil(total / size))
  useEffect(() => {
    if (cursor.path !== path || (query.data && page >= pages))
      setCursor({ path, page: Math.min(page, pages - 1) })
  }, [cursor.path, path, query.data, page, pages])
  const pager = query.data && pages > 1 && (
    <div className="flex items-center justify-end gap-3 border-t border-border p-3 text-xs text-muted-foreground">
      共 {total} 条 · {page + 1} / {pages}
      <Button size="sm" variant="outline" disabled={!page} onClick={() => setCursor({path, page: page - 1})}>上一页</Button>
      <Button size="sm" variant="outline" disabled={page + 1 >= pages} onClick={() => setCursor({path, page: page + 1})}>下一页</Button>
    </div>
  )
  return { ...query, data: query.data?.items, pager }
}

export function QueryFailure({ query }: { query: { error: Error | null; refetch: () => unknown } }) {
  if (!query.error) return null
  return <div role="alert" className="flex items-center justify-between gap-3 rounded-xl border border-rose-200 bg-rose-50 p-3 text-sm text-rose-900">
    读取失败 · {query.error.message}
    <Button variant="outline" size="sm" onClick={() => void query.refetch()}>重试</Button>
  </div>
}
