import test from 'node:test'
import assert from 'node:assert/strict'
import { readAll, readPage } from '../src/lib/api.ts'

globalThis.location = { origin: 'http://example.invalid' }
Object.defineProperty(globalThis, 'localStorage', { value: { getItem: () => null } })

test('汇总跨越 200 条边界的列表，保留筛选参数', async (t) => {
  const offsets = []
  t.mock.method(globalThis, 'fetch', async path => {
    const params = new URL(path, location.origin).searchParams
    const offset = Number(params.get('offset'))
    offsets.push([offset, params.get('kind'), params.get('limit')])
    const items = Array.from({ length: Math.min(200, 401 - offset) }, (_, i) => offset + i)
    return Response.json({ items, total: 401 })
  })
  const rows = await readAll('/api/providers?kind=qoder&limit=5')
  assert.deepEqual(rows, Array.from({ length: 401 }, (_, i) => i))
  assert.deepEqual(offsets, [0, 200, 400].map(n => [n, 'qoder', '200']))
})

test('读取失败时不返回部分数据', async (t) => {
  let calls = 0
  t.mock.method(globalThis, 'fetch', async () => ++calls === 1
    ? Response.json({ items: [1], total: 2 })
    : Response.json({ detail: '数据库不可用' }, {status: 500}))
  await assert.rejects(readAll('/api/providers'), /数据库不可用/)
})

test('后续空页中止汇总，防止循环', async (t) => {
  t.mock.method(globalThis, 'fetch', async () => Response.json({ items: [], total: 1 }))
  await assert.rejects(readAll('/api/providers'), /列表已变化/)
})

test('空页保留总数，格式错误不能当作空页', async (t) => {
  let valid = true
  t.mock.method(globalThis, 'fetch', async () => Response.json(valid ? { items: [], total: 50 } : {}))
  assert.equal((await readPage('/api/users', 50, 50)).total, 50)
  valid = false
  await assert.rejects(readPage('/api/users', 0), /格式异常/)
})
