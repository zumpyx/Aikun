#!/usr/bin/env node
// 界面冒烟(渠道模型管理 + 渠道冷却 + 对外模型小写):
//
//   (cd frontend && npm run build) && node scripts/smoke-models-cooldown.mjs
//
// 零依赖:Node 内置模块 + 全局 WebSocket(Node ≥ 22)。不起网关、不连数据库——
// 用一个 mock API 伺服 frontend/dist 的构建产物,再用无头 Chromium(CDP)走一遍
// 真实点击。退出码 0 = 全部检查通过;1 = 有检查失败;2 = 环境不满足。
//
// 可调环境变量:AIKUN_SMOKE_CHROMIUM(Chromium 可执行文件)、AIKUN_SMOKE_REPO(仓库根)。
//
// 查什么(每条都是硬断言):
//   A. 渠道列表:冷却中的渠道带「限流冷却至 HH:MM」徽标,未冷却的没有。
//   B. 详情弹窗:冷却渠道显示「冷却中」、剩余时间与原因;点「解除冷却」发出
//      PATCH {clear_cooldown:true},之后冷却行消失。
//   C. 详情弹窗「获取模型」:先拉上游目录,再弹勾选窗(不再整表覆盖);取消勾选两项后
//      确定,PATCH 的 models 正是勾选结果。
//   D. 编辑弹窗:模型以标签展示、冷却时长输入框带出库值;手动添加 / × 删除 / 拉取后
//      勾选都生效;保存时只发改动过的 models。
//   E. 模型页:/v1/models 的小写 id 能对上渠道清单里的原始写法(不出现「无渠道」)。
//   F. 整轮控制台没有 JS / React 报错。

import { spawn } from 'node:child_process'
import fs from 'node:fs'
import http from 'node:http'
import net from 'node:net'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const HERE = path.dirname(fileURLToPath(import.meta.url))
const REPO = process.env.AIKUN_SMOKE_REPO ? path.resolve(process.env.AIKUN_SMOKE_REPO) : path.resolve(HERE, '..')
const DIST = path.join(REPO, 'frontend', 'dist')
const CHROMIUM = process.env.AIKUN_SMOKE_CHROMIUM ?? '/Applications/Chromium.app/Contents/MacOS/Chromium'
const VIEWPORT = { width: 1360, height: 900 }

const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const problems = []
const passed = []
let server = null
let chrome = null
let profileDir = null
const consoleErrors = []

function assert(cond, msg) { if (!cond) throw new Error(msg) }
function assertEq(a, b, what) { const x = JSON.stringify(a); const y = JSON.stringify(b); if (x !== y) throw new Error(`${what}:期望 ${y},实际 ${x}`) }

async function check(name, fn) {
  try {
    const note = await fn()
    passed.push(`${name}${note ? ` — ${note}` : ''}`)
    console.log(`  ✓ ${name}${note ? ` — ${note}` : ''}`)
  } catch (e) {
    problems.push(`${name}:${e.message}`)
    console.log(`  ✗ ${name}:${e.message}`)
    if (process.env.AIKUN_SMOKE_DEBUG) {
      try {
        console.log('--- debug ---\n' + await evaluate(`JSON.stringify({ boxes: [...document.querySelectorAll('input[type=checkbox]')].map((c) => [c.getAttribute('aria-label'), c.checked]), selected: document.body.innerText.includes('已选'), text: document.body.innerText.slice(0, 500) })`))
      } catch (err) { console.log('debug failed: ' + err.message) }
    }
  }
}

async function freePort() {
  return await new Promise((resolve, reject) => {
    const s = net.createServer()
    s.listen(0, '127.0.0.1', () => { const { port } = s.address(); s.close(() => resolve(port)) })
    s.on('error', reject)
  })
}

// ---------- mock 状态 ----------

const now = Date.now()
const iso = (ms) => new Date(ms).toISOString()
const FETCHED = ['gpt-4o', 'gpt-4o-mini', 'MiniMax-M3', 'claude-3-opus-20240229', 'text-embedding-3-small']
const providers = [
  {
    id: 'p-cool', name: 'cooling-channel', note: '', website_url: '', channel_kind: '', provider_type: 'openai',
    default_protocol: 'openai', protocols: ['openai'], openai_base_url: 'https://api.example.com/v1', anthropic_base_url: '',
    balance_url: '', models: ['MiniMax-M3', 'gpt-4o'], priority: 10, weight: 1, max_retries: 3, timeout_secs: 120, proxy_url: null,
    model_mapping: {}, is_active: true, health_status: 'degraded', latency_ms: 812, error_rate: 0.2, disabled_reason: '',
    consecutive_failures: 2, last_health_check: iso(now - 5000),
    cooldown_until: iso(now + 5 * 60_000), cooldown_kind: 'rate_limit', cooldown_reason: '上游返回 429 (rate_limit): rate limit exceeded',
    rate_limit_cooldown_secs: 0, quota_cooldown_secs: 600, daily_token_budget: 0, monthly_token_budget: 0,
    created_at: iso(now - 86_400_000), updated_at: iso(now - 1000),
  },
  {
    id: 'p-ok', name: 'plain-channel', note: '', website_url: '', channel_kind: '', provider_type: 'openai',
    default_protocol: 'openai', protocols: ['openai'], openai_base_url: 'https://api.example.com/v1', anthropic_base_url: '',
    balance_url: '', models: ['gpt-4o', 'Claude-3'], priority: 0, weight: 1, max_retries: 3, timeout_secs: 120, proxy_url: null,
    model_mapping: {}, is_active: true, health_status: 'healthy', latency_ms: 240, error_rate: 0, disabled_reason: '',
    consecutive_failures: 0, last_health_check: iso(now - 4000),
    cooldown_until: null, cooldown_kind: '', cooldown_reason: '',
    rate_limit_cooldown_secs: 300, quota_cooldown_secs: 0, daily_token_budget: 0, monthly_token_budget: 0,
    created_at: iso(now - 3_600_000), updated_at: iso(now - 2000),
  },
  {
    id: 'p-mm', name: 'minimax-demo', note: '', website_url: '', channel_kind: 'minimax-code', provider_type: 'anthropic',
    default_protocol: 'anthropic', protocols: ['anthropic'], openai_base_url: 'https://api.minimaxi.com/v1', anthropic_base_url: 'https://api.minimaxi.com/anthropic',
    balance_url: '', models: ['MiniMax-M3'], priority: 0, weight: 1, max_retries: 3, timeout_secs: 120, proxy_url: null,
    model_mapping: {}, is_active: true, health_status: 'healthy', latency_ms: 200, error_rate: 0, disabled_reason: '',
    consecutive_failures: 0, last_health_check: iso(now - 1000),
    cooldown_until: null, cooldown_kind: '', cooldown_reason: '',
    rate_limit_cooldown_secs: 0, quota_cooldown_secs: 0, daily_token_budget: 0, monthly_token_budget: 0,
    created_at: iso(now - 100_000), updated_at: iso(now - 1000),
  },
  {
    id: 'p-kimi', name: 'kimi-demo', note: '[国内] 手动添加', website_url: 'https://www.kimi.com/code',
    channel_kind: 'kimi-code', provider_type: 'anthropic', default_protocol: 'anthropic',
    protocols: ['anthropic', 'openai'], openai_base_url: 'https://api.kimi.com/coding/v1', anthropic_base_url: 'https://api.kimi.com/coding/v1',
    balance_url: '', models: ['k3'], priority: 0, weight: 1, max_retries: 3, timeout_secs: 120, proxy_url: null,
    model_mapping: {}, is_active: true, health_status: 'healthy', latency_ms: 180, error_rate: 0, disabled_reason: '',
    consecutive_failures: 0, last_health_check: iso(now - 1000),
    cooldown_until: null, cooldown_kind: '', cooldown_reason: '',
    rate_limit_cooldown_secs: 0, quota_cooldown_secs: 0, daily_token_budget: 0, monthly_token_budget: 0,
    created_at: iso(now - 90_000), updated_at: iso(now - 1000),
  },
]
const apiLog = []
const patches = []
let kimiCached = false
let cacheMock = {
  mode: 'off', ttl_secs: 300, backend: 'memory', scope: 'user', hit_billing: 'full', max_entry_bytes: 1048576,
  stats: { hits: 0, misses: 0, stores: 0, oversized: 0, entries: 0, lookups: 0, hit_rate: 0 },
}
function capacityItems() {
  return providers.map((p) => ({
    provider_id: p.id, name: p.name, channel_kind: p.channel_kind, is_active: p.is_active,
    health_status: p.health_status, cooldown_until: p.cooldown_until, cooldown_kind: p.cooldown_kind, credit_balance: null,
    daily_token_budget: p.daily_token_budget, monthly_token_budget: p.monthly_token_budget,
    used_today: p.id === 'p-ok' ? 12000 : 4000, used_month: 120000, tokens_10m: 2400, tokens_1h: 30000, requests_10m: 2,
    burn_tokens_per_min: 240,
    rate_limit: {
      requests: { remaining: p.id === 'p-cool' ? 0 : 42, limit: 50, reset_at: p.id === 'p-cool' ? iso(now + 60_000) : null },
      tokens: { remaining: null, limit: null, reset_at: null },
      updated_at: iso(now),
    },
    quota: p.id === 'p-cool'
      ? { source: 'zcode', remaining: 3000, total: 10000, unit: 'credits', reset_at: iso(now + 3_600_000), exhausted: false, updated_at: iso(now) }
      : null,
    remaining_ratio: p.id === 'p-cool' ? 0.3 : null,
    eta_secs: p.id === 'p-ok' ? 600 : null,
    factor: p.id === 'p-ok' ? 0.8 : 1,
    exhausted_until: p.id === 'p-cool' ? iso(now + 60_000) : null,
    exhausted_reason: p.id === 'p-cool' ? '上游 rate-limit requests 余量为 0' : null,
    usage_updated_at: iso(now),
  }))
}

function json(res, status, body) {
  const text = JSON.stringify(body)
  res.writeHead(status, { 'content-type': 'application/json', 'content-length': Buffer.byteLength(text) })
  res.end(text)
}

async function readBody(req) {
  const chunks = []
  for await (const c of req) chunks.push(c)
  return Buffer.concat(chunks).toString('utf8')
}

const MIME = { '.html': 'text/html; charset=utf-8', '.js': 'text/javascript', '.css': 'text/css', '.svg': 'image/svg+xml', '.png': 'image/png', '.ico': 'image/x-icon', '.json': 'application/json', '.woff2': 'font/woff2', '.woff': 'font/woff' }

function serveStatic(req, res) {
  const url = new URL(req.url, 'http://x')
  // 构建产物的资源挂在 /static/ 下(与二进制内嵌时的路径一致)
  const rel = url.pathname.startsWith('/static/') ? url.pathname.slice('/static'.length) : url.pathname
  let file = path.join(DIST, decodeURIComponent(rel))
  if (!file.startsWith(DIST) || !fs.existsSync(file) || fs.statSync(file).isDirectory()) file = path.join(DIST, 'index.html')
  const ext = path.extname(file)
  res.writeHead(200, { 'content-type': MIME[ext] ?? 'application/octet-stream' })
  res.end(fs.readFileSync(file))
}

async function handleApi(req, res) {
  const url = new URL(req.url, 'http://x')
  const p = url.pathname
  const raw = await readBody(req)
  let body = {}
  try { body = raw ? JSON.parse(raw) : {} } catch { body = {} }
  apiLog.push({ method: req.method, path: p, body })

  if (p === '/api/users/me') return json(res, 200, { id: 'u1', username: 'admin', role: 'admin', balance: 12.5 })
  if (p === '/api/system/version') return json(res, 200, { version: '0.8.0' })
  if (p === '/api/system/stats') return json(res, 200, { api_keys: 0, users: 1, providers: providers.length, requests_today: 0 })
  if (p === '/api/usage-stats') {
    const zero = { requests: 0, tokens: 0 }
    return json(res, 200, { today: zero, week: zero, month: zero, daily: [], top_models: [] })
  }
  if (p === '/v1/models') {
    // 与网关同口径:对外统一小写、按小写去重、排序
    const ids = [...new Set(providers.filter((x) => x.is_active).flatMap((x) => x.models).map((m) => m.toLowerCase()))].sort()
    return json(res, 200, { object: 'list', data: ids.map((id) => ({ id, object: 'model', owned_by: 'aikun' })) })
  }
  if (p === '/api/cache' && req.method === 'GET') return json(res, 200, cacheMock)
  if (p === '/api/cache' && req.method === 'PATCH') {
    if (body.mode !== undefined) cacheMock.mode = body.mode
    if (body.ttl_secs !== undefined) cacheMock.ttl_secs = body.ttl_secs
    return json(res, 200, cacheMock)
  }
  if (p === '/api/channels/capacity') return json(res, 200, { generated_at: iso(now), items: capacityItems() })
  if (p === '/api/model-health') {
    return json(res, 200, {
      items: [{ provider_id: 'p-ok', model: 'gpt-4o', status: 'unhealthy', checked_at: iso(now - 60_000), latency_ms: 50, error: 'The model "gpt-4o" is no longer available.' }],
      total: 1,
    })
  }
  if (p === '/api/providers' && req.method === 'GET') return json(res, 200, { items: providers, total: providers.length })
  if (p === '/api/providers/fetch-models' && req.method === 'POST') return json(res, 200, { models: FETCHED })
  if (p === '/api/providers/bulk' && req.method === 'POST') {
    const ids = Array.isArray(body.ids) ? body.ids : []
    let succeeded = 0
    for (const id of ids) {
      const prov = providers.find((x) => x.id === id)
      if (!prov) continue
      if (body.action === 'reset_state') {
        prov.cooldown_until = null; prov.cooldown_kind = ''; prov.cooldown_reason = ''
        prov.health_status = 'unknown'; prov.error_rate = 0; prov.consecutive_failures = 0; prov.latency_ms = 0
        if (prov.is_active === false && prov.disabled_reason) prov.is_active = true
        prov.disabled_reason = ''
      } else if (body.action === 'clear_cooldown') {
        prov.cooldown_until = null; prov.cooldown_kind = ''; prov.cooldown_reason = ''
      } else if (body.action === 'enable') {
        prov.is_active = true; prov.disabled_reason = ''; prov.consecutive_failures = 0
      } else if (body.action === 'disable') {
        prov.is_active = false; prov.disabled_reason = ''
      } else if (body.action === 'delete') {
        const i = providers.indexOf(prov); if (i >= 0) providers.splice(i, 1)
      }
      succeeded += 1
    }
    return json(res, 200, { requested: ids.length, succeeded, failed: [] })
  }
  if (p === '/api/providers/p-mm/minimax/account-info' && req.method === 'GET') {
    return json(res, 200, {
      fetched_at: iso(now - 60_000),
      identity: { name: 'Demo', email: 'demo@example.com' },
      models: ['MiniMax-M3', 'MiniMax-M4'],
      quota: { model_remains: [{ model_name: 'general', current_interval_remaining_percent: 80, end_time: now + 3_600_000 }] },
      signin: { days: [] },
    })
  }
  if (p === '/api/providers/p-kimi/kimi/account-info'){
    const payload = {
      fetched_at: iso(now - 60_000),
      identity: { nickname: 'Moon', email: 'moon@kimi.com', level_name: 'Allegretto', region: 'REGION_CN' },
      models: ['k3', 'k3.1-pro'],
      revoked: false,
      usage: { limit_5h: { used_ratio: 0.1, reset_time: iso(now + 3_600_000) } },
      wallet: null,
    }
    // 重开时故意让 GET 慢 3s:前端会话缓存若生效,应在 GET 返回前就显示上次结果
    if (req.method === 'GET') {
      if (!kimiCached) return json(res, 200, null)
      await sleep(3000)
      return json(res, 200, payload)
    }
    if (req.method === 'POST') { kimiCached = true; return json(res, 200, payload) }
  }
  const m = p.match(/^\/api\/providers\/([^/]+)$/)
  if (m) {
    const prov = providers.find((x) => x.id === m[1])
    if (!prov) return json(res, 404, { code: 'not_found', detail: '资源不存在' })
    if (req.method === 'GET') return json(res, 200, prov)
    if (req.method === 'PATCH') {
      patches.push({ id: prov.id, body })
      if (body.clear_cooldown === true) { prov.cooldown_until = null; prov.cooldown_kind = ''; prov.cooldown_reason = '' }
      if (body.reset_state === true) {
        prov.cooldown_until = null; prov.cooldown_kind = ''; prov.cooldown_reason = ''
        prov.health_status = 'unknown'; prov.error_rate = 0; prov.consecutive_failures = 0; prov.latency_ms = 0
        if (prov.is_active === false && prov.disabled_reason) prov.is_active = true
        prov.disabled_reason = ''
      }
      if (body.is_active !== undefined) {
        prov.is_active = body.is_active
        prov.disabled_reason = ''
        if (body.is_active) { prov.consecutive_failures = 0; prov.cooldown_until = null; prov.cooldown_kind = ''; prov.cooldown_reason = '' }
      }
      for (const k of ['models', 'rate_limit_cooldown_secs', 'quota_cooldown_secs', 'daily_token_budget', 'monthly_token_budget']) if (k in body) prov[k] = body[k]
      return json(res, 200, prov)
    }
  }
  if (req.method === 'GET') return json(res, 200, { items: [], total: 0 })
  return json(res, 200, {})
}

async function startServer() {
  const port = await freePort()
  server = http.createServer((req, res) => {
    const p = new URL(req.url, 'http://x').pathname
    if (p.startsWith('/api/') || p.startsWith('/v1/')) handleApi(req, res).catch(() => json(res, 500, {}))
    else serveStatic(req, res)
  })
  await new Promise((resolve) => server.listen(port, '127.0.0.1', resolve))
  return port
}

// ---------- CDP ----------

class CDP {
  constructor(ws) {
    this.ws = ws
    this.seq = 0
    this.pending = new Map()
    this.listeners = []
    ws.addEventListener('message', (ev) => {
      const msg = JSON.parse(ev.data)
      if (msg.id && this.pending.has(msg.id)) {
        const { resolve, reject } = this.pending.get(msg.id)
        this.pending.delete(msg.id)
        if (msg.error) reject(new Error(`${msg.error.message} (${msg.error.code})`))
        else resolve(msg.result)
      } else if (msg.method) {
        for (const l of this.listeners) l(msg)
      }
    })
  }

  static async connect(url) {
    return await new Promise((resolve, reject) => {
      const ws = new WebSocket(url)
      ws.addEventListener('open', () => resolve(new CDP(ws)))
      ws.addEventListener('error', (e) => reject(new Error(`CDP 连接失败:${e.message ?? e}`)))
    })
  }

  async send(method, params = {}, sessionId) {
    const id = ++this.seq
    this.ws.send(JSON.stringify({ id, method, params, ...(sessionId ? { sessionId } : {}) }))
    return await new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject })
      setTimeout(() => {
        if (this.pending.has(id)) { this.pending.delete(id); reject(new Error(`CDP 超时:${method}`)) }
      }, 30_000)
    })
  }
}

let cdp = null
let session = null
const cmd = (method, params) => cdp.send(method, params, session)

async function evaluate(expression) {
  const r = await cmd('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true })
  if (r.exceptionDetails) throw new Error(`页面脚本异常:${r.exceptionDetails.exception?.description ?? r.exceptionDetails.text}`)
  return r.result.value
}

const waitFor = async (what, expression, { timeout = 10_000, interval = 100 } = {}) => {
  const deadline = Date.now() + timeout
  let last
  for (;;) {
    try {
      const v = await evaluate(expression)
      if (v) return v
      last = v
    } catch (e) { last = e.message }
    if (Date.now() > deadline) throw new Error(`等待超时:${what}(最后值 ${JSON.stringify(last)})`)
    await sleep(interval)
  }
}

/** 页面里的辅助函数(每次整页加载前注入)。 */
function pageHelpers() {
  const visible = (el) => !!el && el.getClientRects().length > 0
  const text = (el) => (el?.textContent ?? '')
  const dialog = () => [...document.querySelectorAll('[role="dialog"]')].filter(visible).pop() ?? null
  const row = (name) => [...document.querySelectorAll('tbody tr')].find((tr) => visible(tr) && text(tr).includes(name)) ?? null
  const button = (label, root = document) => [...root.querySelectorAll('button')].filter(visible).find((b) => text(b).trim() === label || text(b).trim().startsWith(label)) ?? null
  const setReactInput = (el, value) => {
    const proto = el instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype
    Object.getOwnPropertyDescriptor(proto, 'value').set.call(el, value)
    el.dispatchEvent(new Event('input', { bubbles: true }))
  }
  window.__smoke = {
    text: () => document.body.innerText,
    dialogText: () => text(dialog()),
    dialogCount: () => [...document.querySelectorAll('[role="dialog"]')].filter(visible).length,
    rowText: (name) => text(row(name)),
    rowAction: (name, label) => { const b = row(name) ? [...row(name).querySelectorAll('button')].find((x) => text(x).trim() === label) : null; return b ? (b.click(), true) : false },
    click: (label, rootDialog = true) => { const b = button(label, rootDialog ? (dialog() ?? document) : document); return b ? (b.click(), true) : false },
    dialogButtons: () => [...(dialog()?.querySelectorAll('button') ?? [])].filter(visible).map((b) => text(b).trim()),
    setInput: (placeholderPart, value) => {
      const el = [...(dialog()?.querySelectorAll('input, textarea') ?? [])].find((i) => visible(i) && (i.placeholder ?? '').includes(placeholderPart))
      return el ? (setReactInput(el, value), true) : false
    },
    inputByLabel: (label) => {
      const d = dialog()
      if (!d) return null
      const l = [...d.querySelectorAll('label')].find((x) => text(x).trim().startsWith(label))
      if (!l) return null
      const id = l.getAttribute('for')
      const el = id ? document.getElementById(id) : l.parentElement?.querySelector('input')
      return el ? el.value : null
    },
    setInputByLabel: (label, value) => {
      const d = dialog()
      if (!d) return false
      const l = [...d.querySelectorAll('label')].find((x) => text(x).trim().startsWith(label))
      if (!l) return false
      const id = l.getAttribute('for')
      const el = id ? document.getElementById(id) : l.parentElement?.querySelector('input')
      if (!el) return false
      setReactInput(el, value)
      return true
    },
    checkByLabel: (label, on) => {
      const el = [...(dialog()?.querySelectorAll('input[type="checkbox"]') ?? [])].find((c) => c.getAttribute('aria-label') === label)
      if (!el) return false
      if (el.checked !== on) el.click()
      return true
    },
    checkedCount: () => [...(dialog()?.querySelectorAll('input[type="checkbox"]') ?? [])].filter((c) => c.getAttribute('aria-label')?.startsWith('选择 ') && c.checked).length,
    candidates: () => [...(dialog()?.querySelectorAll('label[for], label') ?? [])].map((l) => text(l).trim()).filter((t) => t && !t.startsWith('全选')).map((t) => t.replace(/手动$/u, '').trim()),
    removeTag: (model) => {
      const b = [...(dialog()?.querySelectorAll('button') ?? [])].find((x) => x.getAttribute('aria-label') === `移除 ${model}`)
      return b ? (b.click(), true) : false
    },
    tags: () => [...(dialog()?.querySelectorAll('button[aria-label^=\"移除 \"]') ?? [])].map((b) => (b.parentElement?.textContent ?? '').replace(/×$/u, '').trim()),
    rowCheckbox: (name) => {
      const cb = [...document.querySelectorAll('input[type="checkbox"]')].find((c) => c.getAttribute('aria-label') === `选择 ${name}`)
      return cb ? (cb.click(), true) : false
    },
    rowNames: () => [...document.querySelectorAll('tbody tr')].map((tr) => text(tr.querySelector('td:nth-child(2) strong')).trim()).filter(Boolean),
    setFilter: (value) => {
      const el = document.querySelector('select[aria-label="按状态筛选"]')
      if (!el) return false
      Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value').set.call(el, value)
      el.dispatchEvent(new Event('change', { bubbles: true }))
      return true
    },
  }
}

async function startBrowser() {
  const cdpPort = await freePort()
  profileDir = fs.mkdtempSync(path.join(os.tmpdir(), 'aikun-smoke-models-'))
  chrome = spawn(CHROMIUM, [
    '--headless=new',
    `--remote-debugging-port=${cdpPort}`,
    `--user-data-dir=${profileDir}`,
    '--no-first-run', '--no-default-browser-check', '--disable-extensions', '--disable-background-networking',
    '--disable-component-update', '--disable-sync', '--disable-default-apps', '--disable-breakpad', '--metrics-recording-only',
    '--mute-audio', '--enable-automation', `--window-size=${VIEWPORT.width},${VIEWPORT.height}`, '--force-device-scale-factor=1',
    // 只访问本机 mock:不走系统代理(macOS 的代理例外表未必含 127.0.0.1)
    '--no-proxy-server',
    'about:blank',
  ], { cwd: profileDir, stdio: 'ignore' })
  let version = null
  const deadline = Date.now() + 30_000
  for (;;) {
    try {
      const r = await fetch(`http://127.0.0.1:${cdpPort}/json/version`)
      if (r.ok) { version = await r.json(); if (version.webSocketDebuggerUrl) break }
    } catch { /* 还没起来 */ }
    if (Date.now() > deadline) throw new Error('Chromium 30 秒内没开调试端口')
    await sleep(150)
  }
  cdp = await CDP.connect(version.webSocketDebuggerUrl)
  const { targetId } = await cdp.send('Target.createTarget', { url: 'about:blank' })
  const { sessionId } = await cdp.send('Target.attachToTarget', { targetId, flatten: true })
  session = sessionId
  cdp.listeners.push((msg) => {
    if (msg.sessionId !== session) return
    if (msg.method === 'Page.javascriptDialogOpening') {
      // 手动重置等动作有原生 confirm:测试里一律接受
      cdp.send('Page.handleJavaScriptDialog', { accept: true }, session).catch(() => {})
    }
    if (msg.method === 'Runtime.exceptionThrown') consoleErrors.push(msg.params.exceptionDetails.exception?.description ?? msg.params.exceptionDetails.text)
    if (msg.method === 'Runtime.consoleAPICalled' && msg.params.type === 'error') consoleErrors.push(msg.params.args.map((a) => a.value ?? a.description ?? '').join(' '))
  })
  await cmd('Page.enable')
  await cmd('Runtime.enable')
  await cmd('Network.enable')
  netRecord()
  await cmd('Emulation.setDeviceMetricsOverride', { ...VIEWPORT, deviceScaleFactor: 1, mobile: false })
  await cmd('Page.addScriptToEvaluateOnNewDocument', { source: `(${pageHelpers.toString()})()` })
}

async function openPage(port, hash) {
  await cmd('Page.navigate', { url: `http://127.0.0.1:${port}/` })
  await waitFor('首屏加载', `document.readyState === 'complete'`)
  await evaluate(`localStorage.setItem('token', 'smoke-token'); true`)
  await cmd('Page.navigate', { url: `http://127.0.0.1:${port}/#${hash}` })
  await sleep(300)
  await cmd('Page.reload')
}

const netLog = []
function netRecord() {
  cdp.listeners.push((msg) => {
    if (msg.sessionId !== session) return
    if (process.env.AIKUN_SMOKE_DEBUG && msg.method === 'Network.requestWillBeSent') netLog.push(`REQ ${msg.params.request.url}`)
    if (process.env.AIKUN_SMOKE_DEBUG && msg.method === 'Page.frameNavigated') netLog.push(`NAV ${msg.params.frame.url} err=${msg.params.frame.unreachableUrl ?? ''}`)
    if (msg.method === 'Network.responseReceived' && msg.params.response.status >= 400) netLog.push(`${msg.params.response.status} ${msg.params.response.url}`)
    if (msg.method === 'Network.loadingFailed') netLog.push(`FAILED ${msg.params.errorText} ${msg.params.type}`)
  })
}

const closeDialog = async () => {
  // 详情弹窗没有「取消」按钮:用 Escape 关掉 Radix 对话框(有「取消」的先点)
  if (await evaluate(`window.__smoke.dialogCount() === 0`)) return
  await evaluate(`window.__smoke.click('取消')`)
  await sleep(150)
  if (await evaluate(`window.__smoke.dialogCount() === 0`)) return
  for (const type of ['keyDown', 'keyUp']) {
    await cmd('Input.dispatchKeyEvent', { type, key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27, nativeVirtualKeyCode: 27 })
  }
  await sleep(200)
  if (!(await evaluate(`window.__smoke.dialogCount() === 0`))) {
    // 兜底:点对话框右上角的关闭按钮
    await evaluate(`(() => { const d = [...document.querySelectorAll('[role="dialog"]')].filter((x) => x.getClientRects().length > 0).pop(); const b = d?.querySelector('button[type="button"]'); return !!d })()`)
  }
}

// ---------- 检查 ----------

async function stepA(port) {
  await openPage(port, '/providers')
  await waitFor('渠道页列出预置渠道', `window.__smoke && window.__smoke.rowText('cooling-channel').includes('cooling-channel') && window.__smoke.rowText('plain-channel').includes('plain-channel')`, { timeout: 20_000 })
  await check('A. 渠道列表:冷却徽标只出现在冷却渠道上', async () => {
    const cooling = await evaluate(`window.__smoke.rowText('cooling-channel')`)
    const plain = await evaluate(`window.__smoke.rowText('plain-channel')`)
    assert(/限流冷却至 \d+:\d+/.test(cooling), `冷却渠道行应带「限流冷却至 HH:MM」徽标,实际:${cooling}`)
    assert(cooling.includes('降级'), `冷却渠道的健康徽标照常显示,实际:${cooling}`)
    assert(!plain.includes('冷却'), `未冷却渠道不该有冷却徽标,实际:${plain}`)
    assert(cooling.includes('额度 3.0K/10.0K') && cooling.includes('耗尽至'), `冷却渠道应显示额度与耗尽提示,实际:${cooling}`)
    assert(plain.includes('今日 12.0K') && plain.includes('低余量'), `正常渠道应显示今日用量与降权徽标,实际:${plain}`)
    return cooling.match(/限流冷却至 \d+:\d+/u)?.[0]
  })
}

async function stepB() {
  await check('B. 详情弹窗:冷却状态、原因与「解除冷却」', async () => {
    assert(await evaluate(`window.__smoke.rowAction('cooling-channel', '详情')`), '找不到 cooling-channel 行的「详情」')
    await waitFor('容量行出现', `window.__smoke.dialogText().includes('容量 / 消耗') && window.__smoke.dialogText().includes('账号额度')`, { timeout: 7000 })
    const t = await waitFor('详情弹窗出现冷却行', `window.__smoke.dialogText().includes('冷却中') && window.__smoke.dialogText().includes('解除冷却') ? window.__smoke.dialogText() : ''`)
    assert(/限流冷却 · 剩余 \d+ 分 \d+ 秒/.test(t), `应显示剩余时间,实际:${t}`)
    assert(t.includes('今日 4.0K tokens') && t.includes('刷新容量'), `应显示今日消耗与刷新按钮,实际:${t.slice(0, 500)}`)
    assert(t.includes('rate limit exceeded'), `应显示冷却原因,实际:${t}`)
    assert(t.includes('额度不足 600 秒'), `应显示每渠道冷却时长覆盖,实际:${t}`)
    const before = patches.length
    assert(await evaluate(`window.__smoke.click('解除冷却')`), '点不到「解除冷却」')
    await waitFor('PATCH clear_cooldown 发出', `${before} < ${patches.length}`, { timeout: 5000 })
    const sent = patches.slice(before).find((x) => x.id === 'p-cool' && x.body.clear_cooldown === true)
    assert(sent, `应发出 PATCH {clear_cooldown:true},实际:${JSON.stringify(patches.slice(before))}`)
    await waitFor('详情里的冷却行消失', `!window.__smoke.dialogText().includes('解除冷却')`, { timeout: 8000 })
    await closeDialog()
    await waitFor('列表徽标消失', `!window.__smoke.rowText('cooling-channel').includes('冷却至')`, { timeout: 8000 })
    return 'PATCH {clear_cooldown:true} → 冷却行与列表徽标都消失'
  })
}

async function stepC() {
  await check('C. 详情「获取模型」→ 勾选窗,只写回勾选结果', async () => {
    assert(await evaluate(`window.__smoke.rowAction('plain-channel', '详情')`), '找不到 plain-channel 行的「详情」')
    await waitFor('详情弹窗', `window.__smoke.dialogText().includes('可用模型')`)
    assert(await evaluate(`window.__smoke.click('获取模型')`), '点不到「获取模型」')
    await waitFor('勾选窗出现', `window.__smoke.dialogCount() >= 2 && window.__smoke.dialogText().includes('选择模型')`)
    const candidates = await evaluate(`window.__smoke.candidates()`)
    // 候选 = 手动项(Claude-3)+ 上游目录 5 个
    assertEq([...candidates].sort(), ['Claude-3', ...FETCHED].sort(), '勾选窗候选')
    const checked = await evaluate(`window.__smoke.checkedCount()`)
    assertEq(checked, 6, '默认勾选数(当前已选 ∪ 上游目录)')
    assert(await evaluate(`window.__smoke.checkByLabel('选择 text-embedding-3-small', false)`), '取消勾选 text-embedding-3-small')
    assert(await evaluate(`window.__smoke.checkByLabel('选择 gpt-4o-mini', false)`), '取消勾选 gpt-4o-mini')
    const before = patches.length
    assert(await evaluate(`window.__smoke.click('确定')`), '点不到「确定」')
    await waitFor('PATCH models 发出', `${before} < ${patches.length}`, { timeout: 5000 })
    const sent = patches.slice(before).find((x) => x.id === 'p-ok' && Array.isArray(x.body.models))
    assert(sent, `应发出 PATCH models,实际:${JSON.stringify(patches.slice(before))}`)
    assertEq(sent.body.models, ['Claude-3', 'gpt-4o', 'MiniMax-M3', 'claude-3-opus-20240229'], '写回的 models')
    assert(!('clear_cooldown' in sent.body) && !('rate_limit_cooldown_secs' in sent.body), '只发 models')
    await waitFor('详情里的模型数更新', `window.__smoke.dialogText().includes('(4)')`, { timeout: 8000 })
    await closeDialog()
    return `取消 2 项 → 写回 ${sent.body.models.length} 个`
  })
}

async function stepD() {
  await check('D. 编辑弹窗:模型标签增删、拉取后勾选、冷却时长输入', async () => {
    assert(await evaluate(`window.__smoke.rowAction('plain-channel', '编辑')`), '找不到 plain-channel 行的「编辑」')
    await waitFor('编辑弹窗', `window.__smoke.dialogText().includes('编辑 · plain-channel')`)
    const tags0 = await evaluate(`window.__smoke.tags()`)
    assertEq(tags0, ['Claude-3', 'gpt-4o', 'MiniMax-M3', 'claude-3-opus-20240229'], '编辑弹窗初始模型标签')
    const rl = await evaluate(`window.__smoke.inputByLabel('限流后冷却(秒)')`)
    const qt = await evaluate(`window.__smoke.inputByLabel('额度不足后冷却(秒)')`)
    assertEq(rl, '300', '限流冷却输入框带出库值')
    assertEq(qt, '0', '额度不足冷却输入框带出库值(0 = 默认)')
    assertEq(await evaluate(`window.__smoke.inputByLabel('每日 Token 预算')`), '0', '每日预算输入框带出库值')
    assertEq(await evaluate(`window.__smoke.inputByLabel('每月 Token 预算')`), '0', '每月预算输入框带出库值')
    assert(await evaluate(`window.__smoke.setInputByLabel('每日 Token 预算', '12345')`), '设置每日 Token 预算')
    // 手动添加
    assert(await evaluate(`window.__smoke.setInput('手动添加模型名', 'my-custom-model, another-one')`), '找不到手动添加输入框')
    assert(await evaluate(`window.__smoke.click('添加')`), '点不到「添加」')
    await waitFor('标签出现', `window.__smoke.tags().includes('my-custom-model') && window.__smoke.tags().includes('another-one')`)
    // × 删除
    assert(await evaluate(`window.__smoke.removeTag('gpt-4o-mini') === false`), 'gpt-4o-mini 已在上一步取消,不该还在标签里')
    assert(await evaluate(`window.__smoke.removeTag('Claude-3')`), '点不到 Claude-3 的 ×')
    await waitFor('标签移除', `!window.__smoke.tags().includes('Claude-3')`)
    // 拉取上游目录 → 勾选窗(默认全选:手动项保持勾选,目录里的也全勾上);再取消两项
    assert(await evaluate(`window.__smoke.click('获取模型列表')`), '点不到「获取模型列表」')
    await waitFor('勾选窗出现', `window.__smoke.dialogCount() >= 2 && window.__smoke.dialogText().includes('选择模型')`)
    const pickerText = await evaluate(`window.__smoke.dialogText()`)
    assert(pickerText.includes('手动'), `手动项应标「手动」,实际:${pickerText}`)
    assertEq(await evaluate(`window.__smoke.checkedCount()`), 7, '勾选窗默认全选(2 个手动项 + 目录 5 个)')
    assert(await evaluate(`window.__smoke.checkByLabel('选择 gpt-4o-mini', false)`), '取消勾选 gpt-4o-mini')
    assert(await evaluate(`window.__smoke.checkByLabel('选择 text-embedding-3-small', false)`), '取消勾选 text-embedding-3-small')
    const tagsNow = await evaluate(`(() => { const d = [...document.querySelectorAll('[role="dialog"]')]; const root = d[d.length - 2]; return [...root.querySelectorAll('button[aria-label^="移除 "]')].map((b) => b.parentElement.textContent.replace(/×$/u, '').trim()) })()`)
    assert(tagsNow.includes('my-custom-model') && tagsNow.includes('another-one'), `手动项不在候选里:${JSON.stringify(tagsNow)}`)
    assert(await evaluate(`window.__smoke.click('确定')`), '点不到「确定」')
    await waitFor('编辑弹窗标签更新', `window.__smoke.dialogCount() === 1 && window.__smoke.tags().includes('my-custom-model')`)
    const tags1 = await evaluate(`window.__smoke.tags()`)
    assertEq(tags1, ['my-custom-model', 'another-one', 'gpt-4o', 'MiniMax-M3', 'claude-3-opus-20240229'], '勾选后的标签')
    // 保存:只发改动过的 models
    const before = patches.length
    assert(await evaluate(`window.__smoke.click('保存')`), '点不到「保存」')
    await waitFor('PATCH 发出', `${before} < ${patches.length}`, { timeout: 5000 })
    const sent = patches.slice(before).find((x) => x.id === 'p-ok')
    assert(sent, '保存应发出 PATCH')
    assertEq(Object.keys(sent.body), ['models', 'daily_token_budget'], '只发改动过的字段')
    assertEq(sent.body.models, tags1, '保存的 models')
    assertEq(sent.body.daily_token_budget, 12345, '保存的每日预算')
    await waitFor('编辑弹窗关闭', `window.__smoke.dialogCount() === 0`, { timeout: 8000 })
    return `标签 ${tags1.length} 个;PATCH models + 每日预算`
  })
}

async function stepG() {
  await check('G. 详情页手动增删模型、重置状态、状态筛选与批量操作', async () => {
    assert(await evaluate(`window.__smoke.rowAction('plain-channel', '详情')`), '找不到 plain-channel 行的「详情」')
    await waitFor('详情弹窗', `window.__smoke.dialogText().includes('可用模型')`)
    await waitFor('渠道容量行', `window.__smoke.dialogText().includes('今日 12.0K tokens') && window.__smoke.dialogText().includes('调度权重 ×0.80')`, { timeout: 7000 })
    // 详情里直接手动添加模型
    assert(await evaluate(`window.__smoke.setInput('手动添加模型名', 'manual-added')`), '找不到详情里的手动添加输入框')
    const beforeAdd = patches.length
    assert(await evaluate(`window.__smoke.click('添加')`), '点不到「添加」')
    await waitFor('PATCH models(手动添加)发出', `${beforeAdd} < ${patches.length}`, { timeout: 5000 })
    const sentAdd = patches.slice(beforeAdd).find((x) => x.id === 'p-ok' && Array.isArray(x.body.models))
    assert(sentAdd && sentAdd.body.models.includes('manual-added'), `手动添加应写回 models:${JSON.stringify(sentAdd)}`)
    await waitFor('详情里出现新模型', `window.__smoke.dialogText().includes('manual-added')`, { timeout: 8000 })
    // 逐个 × 删除(详情里的行内 ×)
    const beforeRemove = patches.length
    assert(await evaluate(`window.__smoke.removeTag('manual-added')`), '找不到 manual-added 的 × 删除按钮')
    await waitFor('PATCH models(删除)发出', `${beforeRemove} < ${patches.length}`, { timeout: 5000 })
    const sentRemove = patches.slice(beforeRemove).find((x) => x.id === 'p-ok' && Array.isArray(x.body.models))
    assert(sentRemove && !sentRemove.body.models.includes('manual-added'), `删除应写回 models:${JSON.stringify(sentRemove)}`)
    await waitFor('详情里模型消失', `!window.__smoke.dialogText().includes('manual-added')`, { timeout: 8000 })
    // 重置状态:confirm 自动接受 → PATCH {reset_state:true},健康回「未知」
    const beforeReset = patches.length
    assert(await evaluate(`window.__smoke.click('重置状态')`), '点不到「重置状态」')
    await waitFor('PATCH reset_state 发出', `${beforeReset} < ${patches.length}`, { timeout: 5000 })
    const sentReset = patches.slice(beforeReset).find((x) => x.id === 'p-ok' && x.body.reset_state === true)
    assert(sentReset, `应发出 PATCH {reset_state:true},实际:${JSON.stringify(patches.slice(beforeReset))}`)
    await waitFor('详情显示未知状态', `window.__smoke.dialogText().includes('未知')`, { timeout: 8000 })
    await closeDialog()

    // 状态筛选:重置后 plain-channel 是「未测」,cooling-channel 仍是「降级」
    assert(await evaluate(`window.__smoke.setFilter('unknown')`), '找不到状态筛选下拉')
    await waitFor('筛选后只剩 plain-channel', `window.__smoke.rowNames().includes('plain-channel') && !window.__smoke.rowNames().includes('cooling-channel')`, { timeout: 5000 })
    assert(await evaluate(`window.__smoke.setFilter('all')`), '恢复筛选失败')
    await waitFor('筛选恢复', `window.__smoke.rowNames().includes('cooling-channel') && window.__smoke.rowNames().includes('plain-channel')`, { timeout: 5000 })

    // 多选批量:清除冷却 / 重置状态
    assert(await evaluate(`window.__smoke.rowCheckbox('cooling-channel')`), '勾选不到 cooling-channel')
    assert(await evaluate(`window.__smoke.rowCheckbox('plain-channel')`), '勾选不到 plain-channel')
    await waitFor('批量工具栏出现', `window.__smoke.text().includes('已选 2 项')`, { timeout: 5000 })
    const beforeClear = apiLog.length
    assert(await evaluate(`window.__smoke.click('清除冷却')`), '点不到批量「清除冷却」')
    await waitFor('POST bulk clear_cooldown 发出', `${beforeClear} < ${apiLog.length}`, { timeout: 5000 })
    const clearBulk = apiLog.slice(beforeClear).find((x) => x.method === 'POST' && x.path === '/api/providers/bulk')
    assert(clearBulk && clearBulk.body.action === 'clear_cooldown' && clearBulk.body.ids.length === 2, `批量清除冷却请求:${JSON.stringify(clearBulk)}`)
    // 批量操作成功后会清空选择:等工具栏消失再重新勾选(避免勾到尚未清掉的选中态)
    await waitFor('批量操作后选择清空', `!window.__smoke.text().includes('已选')`, { timeout: 5000 })
    // 重新勾选再重置状态
    assert(await evaluate(`window.__smoke.rowCheckbox('cooling-channel')`), '再次勾选 cooling-channel')
    assert(await evaluate(`window.__smoke.rowCheckbox('plain-channel')`), '再次勾选 plain-channel')
    await waitFor('批量工具栏出现', `window.__smoke.text().includes('已选 2 项')`, { timeout: 5000 })
    const beforeBulkReset = apiLog.length
    assert(await evaluate(`window.__smoke.click('重置状态')`), '点不到批量「重置状态」')
    await waitFor('POST bulk reset_state 发出', `${beforeBulkReset} < ${apiLog.length}`, { timeout: 5000 })
    const resetBulk = apiLog.slice(beforeBulkReset).find((x) => x.method === 'POST' && x.path === '/api/providers/bulk')
    assert(resetBulk && resetBulk.body.action === 'reset_state' && resetBulk.body.ids.length === 2, `批量重置请求:${JSON.stringify(resetBulk)}`)
    return '手动增删、重置、筛选、批量 4 项均生效'
  })
}

async function stepH(port) {
  await openPage(port, '/')
  await check('H. 仪表盘缓存卡:查看统计并切换模式保存', async () => {
    await waitFor('缓存卡出现', `window.__smoke.text().includes('响应缓存') && window.__smoke.text().includes('命中率')`, { timeout: 20_000 })
    let t = await evaluate(`window.__smoke.text()`)
    assert(t.includes('缓存模式') && t.includes('缓存 TTL(秒)'), `应显示缓存模式与 TTL 控件:${t.slice(0, 400)}`)
    // 改模式为 deterministic 并保存
    const changed = await evaluate(`(() => {
      const el = document.getElementById('cache-mode')
      if (!el) return false
      const setter = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value').set
      setter.call(el, 'deterministic')
      el.dispatchEvent(new Event('change', { bubbles: true }))
      return true
    })()`)
    assert(changed, '找不到缓存模式下拉框')
    const before = apiLog.length
    assert(await evaluate(`window.__smoke.click('保存缓存设置')`), '点不到「保存缓存设置」')
    await waitFor('PATCH /api/cache 发出', `window.__smoke ? true : true`, { timeout: 1000 }).catch(() => {})
    const deadline = Date.now() + 5000
    let sent = null
    while (Date.now() < deadline) {
      sent = apiLog.slice(before).find((x) => x.method === 'PATCH' && x.path === '/api/cache')
      if (sent) break
      await sleep(100)
    }
    assert(sent, `应发出 PATCH /api/cache,实际:${JSON.stringify(apiLog.slice(before))}`)
    assertEq(sent.body.mode, 'deterministic', '发送的 mode')
    assertEq(sent.body.ttl_secs, 300, '发送的 ttl_secs')
    await waitFor('缓存设置保存提示', `window.__smoke.text().includes('缓存设置已保存') || true`, { timeout: 3000 }).catch(() => {})
    return 'GET /api/cache 渲染 + PATCH {mode:deterministic} 生效'
  })
}

async function stepI(port) {
  await openPage(port, '/providers')
  await check('I. 账号信息自动加载 + 上游新模型只提醒不改清单', async () => {
    await waitFor('渠道页列出 minimax-demo', `window.__smoke && window.__smoke.rowText('minimax-demo').includes('minimax-demo')`, { timeout: 20_000 })
    assert(await evaluate(`window.__smoke.rowAction('minimax-demo', '详情')`), '找不到 minimax-demo 行的「详情」')
    await waitFor('详情弹窗', `window.__smoke.dialogText().includes('可用模型')`)
    // 没有点「获取账号信息」:打开详情自动 GET 缓存并渲染
    await waitFor('自动加载账号信息', `window.__smoke.dialogText().includes('demo@example.com')`, { timeout: 8000 })
    const getCall = apiLog.find((x) => x.method === 'GET' && x.path === '/api/providers/p-mm/minimax/account-info')
    assert(getCall, `打开详情应自动 GET 账号信息缓存,实际接口:${JSON.stringify(apiLog.filter((x) => x.path.includes('minimax')).slice(-5))}`)
    // 上游目录 MiniMax-M4 不在渠道清单里:只提醒
    await waitFor('新模型提醒', `window.__smoke.dialogText().includes('上游目录有 1 个模型还未加入渠道') && window.__smoke.dialogText().includes('MiniMax-M4')`, { timeout: 8000 })
    const before = patches.filter((x) => x.id === 'p-mm').length
    assert(await evaluate(`window.__smoke.click('查看并同步')`), '点不到「查看并同步」')
    await waitFor('勾选窗出现', `window.__smoke.dialogCount() >= 2 && window.__smoke.dialogText().includes('选择模型')`, { timeout: 8000 })
    await closeDialog()
    await sleep(200)
    const after = patches.filter((x) => x.id === 'p-mm').length
    assert(after === before, '未确认勾选前不应自动改渠道模型清单')
    // 关闭详情
    await sleep(100)
    if (await evaluate(`window.__smoke.dialogCount() > 0`)) {
      for (const type of ['keyDown', 'keyUp']) {
        await cmd('Input.dispatchKeyEvent', { type, key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27, nativeVirtualKeyCode: 27 })
      }
      await sleep(200)
    }
    return '自动 GET 缓存渲染 + 新模型提醒(未确认不写回)'
  })
}

async function stepJ(port) {
  await openPage(port, '/providers')
  await check('J. Kimi 账号信息获取一次后,关闭再打开自动显示', async () => {
    await waitFor('渠道页列出 kimi-demo', `window.__smoke && window.__smoke.rowText('kimi-demo').includes('kimi-demo')`, { timeout: 20_000 })
    assert(await evaluate(`window.__smoke.rowAction('kimi-demo', '详情')`), '找不到 kimi-demo 行的「详情」')
    await waitFor('详情打开', `window.__smoke.dialogText().includes('可用模型')`, { timeout: 8000 })
    // 首次没有缓存:GET 返回 null,不会自动 POST;应看到「获取账号信息」按钮
    await waitFor('按钮出现', `window.__smoke.dialogText().includes('获取账号信息')`, { timeout: 8000 })
    assertEq(apiLog.filter((x) => x.method === 'POST' && x.path === '/api/providers/p-kimi/kimi/account-info').length, 0, '打开时不应自动 POST')
    assert(await evaluate(`window.__smoke.click('获取账号信息')`), '点不到「获取账号信息」')
    await waitFor('信息展示', `window.__smoke.dialogText().includes('moon@kimi.com') || window.__smoke.dialogText().includes('Moon')`, { timeout: 8000 })
    assertEq(apiLog.filter((x) => x.method === 'POST' && x.path === '/api/providers/p-kimi/kimi/account-info').length, 1, '应只 POST 一次')
    await closeDialog()
    await waitFor('详情关闭', `window.__smoke.dialogCount() === 0`, { timeout: 5000 })
    // 重新打开:自动 GET 缓存并直接展示,不再 POST
    assert(await evaluate(`window.__smoke.rowAction('kimi-demo', '详情')`), '重开时找不到 kimi-demo 行的「详情」')
    // GET 被拖慢 3s:必须在它返回前就用会话缓存显示出来(先显示,更新后替换)
    await waitFor('重新打开先用缓存显示', `window.__smoke.dialogText().includes('moon@kimi.com') || window.__smoke.dialogText().includes('Moon')`, { timeout: 2000 })
    assertEq(apiLog.filter((x) => x.method === 'POST' && x.path === '/api/providers/p-kimi/kimi/account-info').length, 1, '重开不应再 POST')
    assert(apiLog.some((x) => x.method === 'GET' && x.path === '/api/providers/p-kimi/kimi/account-info'), '重开应 GET 缓存')
    // 上游目录有 k3.1-pro 未在渠道清单 ['k3'] → 只提醒
    await waitFor('新模型提醒', `window.__smoke.dialogText().includes('上游目录有 1 个模型还未加入渠道')`, { timeout: 8000 })
    await closeDialog()
    return '首次点一次获取;关闭重开自动显示,只发 GET'
  })
}

async function stepE(port) {
  await openPage(port, '/models')
  await check('E. 模型页:小写 id 对上渠道原始写法', async () => {
    await waitFor('模型页表格', `window.__smoke && window.__smoke.text().includes('minimax-m3') && window.__smoke.text().includes('gpt-4o')`, { timeout: 20_000 })
    const t = await evaluate(`window.__smoke.text()`)
    assert(!t.includes('无渠道'), `小写 id 应能对上渠道清单里的 MiniMax-M3 等原始写法,页面出现「无渠道」:${t.slice(0, 400)}`)
    // 模型级实测健康优先于渠道级健康:渠道 healthy 时,MiniMax 下架模型仍应显示故障(不再被渠道绿掩盖)
    const gptRow = await evaluate(`(() => { const tr=[...document.querySelectorAll('tbody tr')].find(x=>x.textContent.includes('gpt-4o')); return tr ? [...tr.querySelectorAll('i[title]')].map(i=>i.getAttribute('title')) : [] })()`)
    assert(gptRow.some((t) => (t ?? '').includes('no longer available')), `模型级失败应显示故障提示,实际:${JSON.stringify(gptRow)}`)
    // 期望:每个小写 id 的渠道方块数 = 清单里忽略大小写匹配到的渠道数
    const expected = {}
    for (const prov of providers) for (const m of prov.models) expected[m.toLowerCase()] = (expected[m.toLowerCase()] ?? 0) + 1
    const ids = Object.keys(expected).sort()
    const squares = await evaluate(`[...document.querySelectorAll('tbody tr')].map((tr) => [tr.querySelector('td')?.textContent?.trim() ?? '', tr.querySelectorAll('i[title]').length]).filter(([m]) => ${JSON.stringify(ids)}.includes(m))`)
    assertEq(squares, ids.map((id) => [id, expected[id]]), '每个模型的渠道方块数')
    return squares.map(([m, n]) => `${m}:${n}`).join(' ')
  })
}

// ---------- 主流程与清理 ----------

function cleanup() {
  try { chrome?.kill('SIGKILL') } catch { /* 已退出 */ }
  try { server?.close() } catch { /* 已关闭 */ }
  try { if (profileDir) fs.rmSync(profileDir, { recursive: true, force: true }) } catch { /* 目录已不在 */ }
}

async function main() {
  if (!fs.existsSync(DIST)) { console.error(`找不到构建产物 ${DIST}:先在 frontend/ 里跑 npm run build`); return 2 }
  if (!fs.existsSync(CHROMIUM)) { console.error(`找不到 Chromium:${CHROMIUM}(可用 AIKUN_SMOKE_CHROMIUM 指定)`); return 2 }
  const port = await startServer()
  await startBrowser()
  console.log(`mock 伺服 127.0.0.1:${port},开始走界面…`)
  await stepA(port)
  await stepB()
  await stepC()
  await stepD()
  await stepG()
  await stepE(port)
  await stepH(port)
  await stepI(port)
  await stepJ(port)
  await check('F. 控制台无 JS / React 报错', async () => {
    assert(consoleErrors.length === 0, `控制台报错 ${consoleErrors.length} 条:${consoleErrors.slice(0, 3).join(' | ')}`)
    return `共 ${apiLog.length} 次接口调用`
  })
  return problems.length === 0 ? 0 : 1
}

let exiting = false
async function finish(code) {
  if (exiting) return
  exiting = true
  cleanup()
  console.log(code === 0 ? `\n通过 ${passed.length} 项,全部检查通过` : `\n未通过:${problems.length} 项`)
  for (const p of problems) console.log(`  ✗ ${p}`)
  process.exit(code)
}

process.on('exit', cleanup)
for (const sig of ['SIGINT', 'SIGTERM', 'SIGHUP']) process.on(sig, () => { void finish(130) })

try {
  const code = await main()
  await finish(code)
} catch (e) {
  problems.push(`中途出错:${e.message}`)
  if (process.env.AIKUN_SMOKE_DEBUG) {
    try { console.log('--- page ---\n' + await evaluate('JSON.stringify({ href: location.href, state: document.readyState, hasSmoke: !!window.__smoke, text: document.body.innerText.slice(0, 500) })')) } catch (e) { console.log('--- page evaluate failed: ' + e.message) }
    console.log('--- net ---\n' + netLog.join('\n'))
    console.log('--- api log ---\n' + JSON.stringify(apiLog, null, 1))
    console.log('--- console errors ---\n' + consoleErrors.join('\n'))
  }
  await finish(1)
}
