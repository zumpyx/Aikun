import test from 'node:test'
import assert from 'node:assert/strict'
import { balance, schedule } from '../src/pages/providers/types.ts'

test('订阅额度独立于限流比例，未知余额不能显示成零，预算单独标注', () => {
  const cap = { remaining_ratio: 0.01, usage_updated_at: '2026-01-01', used_today: 10, daily_token_budget: 100 }
  assert.equal(balance({ ...cap, quota: { remaining: 6, total: 10, unit: 'credits' } }).ratio, 0.6)
  assert.deepEqual(balance(cap), { ratio: 0.9, note: '日预算' })
  assert.equal(balance({remaining_ratio:0}).ratio, null)
  assert.equal(balance({quota:{remaining:0, unit:'%'}}).ratio, 0)
  const limits = { rate_limit: { requests: { remaining: 2, limit: 10 } } }
  assert.deepEqual(balance(limits), { ratio: 0.2, note: '请求限流余量 2' })
  assert.deepEqual(balance({ ...limits, ...cap }), { ratio: 0.9, note: '日预算' })
})

test('调度状态优先展示停用与冷却，并识别降权和积分不足', () => {
  const p = { is_active: true, models:['example'], health_status:'healthy' }
  const cooling = { ...p, cooldown_until: new Date(Date.now() + 60_000).toISOString() }
  assert.equal(schedule({...cooling, is_active:false}).state, 'disabled')
  assert.equal(schedule(cooling, {factor:0.2}).state, 'cooling')
  assert.equal(schedule(p, {factor:0.2}).state, 'limited')
  assert.equal(schedule(p, {credit_blocked:true}).state, 'limited')
  assert.equal(schedule(p, {factor:1}).state, 'ready')
})
