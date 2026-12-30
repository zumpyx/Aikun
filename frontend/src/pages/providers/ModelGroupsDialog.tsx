import { useState, type FormEvent } from 'react'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Plus, Trash2 } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { Dialog, DialogContent } from '@/components/ui/dialog'
import { api, errMsg, readData } from '@/lib/api'
import { QueryFailure } from '@/lib/pagination'
import { sonnerToast } from '@/lib/toast'

type ModelGroup = { id: string; models: string[] }
type Draft = { key: number; name: string; models: string }
const endpoint = '/api/settings/model-groups'
const field = 'w-full rounded-md border bg-background px-3 py-2 font-mono text-sm'

export function ModelGroupsDialog({ onClose }: { onClose: () => void }) {
  const groups = useQuery({
    queryKey: ['model-groups'],
    queryFn: () => readData<ModelGroup[]>(endpoint),
  })
  return (
    <Dialog open onOpenChange={(open) => { if (!open) onClose() }}>
      <DialogContent title="模型组" description="客户端请求组名时，网关按列表顺序选择第一个有可用渠道的模型。">
        <QueryFailure query={groups} />
        {groups.isLoading && <p className="text-sm text-muted-foreground">正在读取模型组…</p>}
        {groups.data && <Editor groups={groups.data} onClose={onClose} />}
      </DialogContent>
    </Dialog>
  )
}

function Editor({ groups, onClose }: { groups: ModelGroup[]; onClose: () => void }) {
  const qc = useQueryClient()
  const [drafts, setDrafts] = useState<Draft[]>(() => groups.map(({ id, models }, key) => ({
    key, name: id.slice('group/'.length), models: models.join('\n'),
  })))
  const [nextKey, setNextKey] = useState(groups.length)
  const save = useMutation({
    mutationFn: async (body: ModelGroup[]) => {
      const response = await api<ModelGroup[]>('PUT', endpoint, body)
      if (!response.ok) throw new Error(errMsg(response))
      return response.data
    },
    onSuccess: (saved) => {
      qc.setQueryData(['model-groups'], saved)
      void qc.invalidateQueries({ queryKey: ['v1-models'] })
      sonnerToast.success('模型组已保存')
      onClose()
    },
  })

  function change(key: number, patch: Partial<Draft>) {
    setDrafts((rows) => rows.map((row) => row.key === key ? { ...row, ...patch } : row))
  }

  function submit(event: FormEvent) {
    event.preventDefault()
    save.mutate(drafts.map((row) => ({
      id: `group/${row.name.trim()}`,
      models: row.models.split(/[\n,，]/).map((model) => model.trim()).filter(Boolean),
    })))
  }

  return (
    <form className="space-y-4" onSubmit={submit}>
      {drafts.length === 0 && <p className="text-sm text-muted-foreground">还没有模型组。</p>}
      {drafts.map((row) => (
        <fieldset key={row.key} disabled={save.isPending} className="space-y-3 rounded-lg border p-3">
          <div className="flex items-end gap-2">
            <label className="flex-1 space-y-1 text-sm">
              <span>请求模型名</span>
              <span className="flex items-center gap-2">
                <code className="text-muted-foreground">group/</code>
                <input className={field} value={row.name} placeholder="fast" required maxLength={64}
                  pattern="[A-Za-z0-9_\-]+" onChange={(event) => change(row.key, { name: event.target.value })} />
              </span>
            </label>
            <Button type="button" variant="ghost" size="icon" aria-label="移除此模型组"
              onClick={() => setDrafts((rows) => rows.filter((item) => item.key !== row.key))}>
              <Trash2 size={16} />
            </Button>
          </div>
          <label className="block space-y-1 text-sm">
            <span>候选模型，每行一个，优先模型放最上方</span>
            <textarea className={field} rows={3} value={row.models} required
              placeholder={'kimi-k3.2-flash\n其他可以互换的模型名'}
              onChange={(event) => change(row.key, { models: event.target.value })} />
          </label>
        </fieldset>
      ))}
      {save.error && <p role="alert" className="text-sm text-destructive">{save.error.message}</p>}
      <div className="flex flex-wrap justify-between gap-2">
        <Button type="button" variant="outline" disabled={save.isPending || drafts.length >= 64} onClick={() => {
          setDrafts((rows) => [...rows, { key: nextKey, name: '', models: '' }])
          setNextKey((key) => key + 1)
        }}><Plus size={15} />添加模型组</Button>
        <Button type="submit" disabled={save.isPending}>{save.isPending ? '保存中…' : '保存'}</Button>
      </div>
    </form>
  )
}
