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
    cooldown_until: iso(now + 5 * 60_000), cooldown_kind: 'rate_limit', cooldown_reason: '上游返回 429 (rate_limit): rate limit exceeded',
    rate_limit_cooldown_secs: 0, quota_cooldown_secs: 600, created_at: iso(now - 86_400_000), updated_at: iso(now - 1000),
  },
  {
    id: 'p-ok', name: 'plain-channel', note: '', website_url: '', channel_kind: '', provider_type: 'openai',
    default_protocol: 'openai', protocols: ['openai'], openai_base_url: 'https://api.example.com/v1', anthropic_base_url: '',
    balance_url: '', models: ['gpt-4o', 'Claude-3'], priority: 0, weight: 1, max_retries: 3, timeout_secs: 120, proxy_url: null,
    model_mapping: {}, is_active: true, health_status: 'healthy', latency_ms: 240, error_rate: 0, disabled_reason: '',
    cooldown_until: null, cooldown_kind: '', cooldown_reason: '',
    rate_limit_cooldown_secs: 300, quota_cooldown_secs: 0, created_at: iso(now - 3_600_000), updated_at: iso(now - 2000),
  },
]
const apiLog = []
const patches = []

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
  if (p === '/api/providers' && req.method === 'GET') return json(res, 200, { items: providers, total: providers.length })
  if (p === '/api/providers/fetch-models' && req.method === 'POST') return json(res, 200, { models: FETCHED })
  const m = p.match(/^\/api\/providers\/([^/]+)$/)
  if (m) {
    const prov = providers.find((x) => x.id === m[1])
    if (!prov) return json(res, 404, { code: 'not_found', detail: '资源不存在' })
    if (req.method === 'GET') return json(res, 200, prov)
    if (req.method === 'PATCH') {
      patches.push({ id: prov.id, body })
      if (body.clear_cooldown === true) { prov.cooldown_until = null; prov.cooldown_kind = ''; prov.cooldown_reason = '' }
      for (const k of ['models', 'rate_limit_cooldown_secs', 'quota_cooldown_secs']) if (k in body) prov[k] = body[k]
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
  await evaluate(`(() => { const d = window.__smoke; return d.click('取消') || d.dialogCount() === 0 })()`)
  await sleep(200)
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
    return cooling.match(/限流冷却至 \d+:\d+/u)?.[0]
  })
}

async function stepB() {
  await check('B. 详情弹窗:冷却状态、原因与「解除冷却」', async () => {
    assert(await evaluate(`window.__smoke.rowAction('cooling-channel', '详情')`), '找不到 cooling-channel 行的「详情」')
    const t = await waitFor('详情弹窗出现冷却行', `window.__smoke.dialogText().includes('冷却中') && window.__smoke.dialogText().includes('解除冷却') ? window.__smoke.dialogText() : ''`)
    assert(/限流冷却 · 剩余 \d+ 分 \d+ 秒/.test(t), `应显示剩余时间,实际:${t}`)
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
    assertEq(Object.keys(sent.body), ['models'], '只发改动过的字段')
    assertEq(sent.body.models, tags1, '保存的 models')
    await waitFor('编辑弹窗关闭', `window.__smoke.dialogCount() === 0`, { timeout: 8000 })
    return `标签 ${tags1.length} 个;只 PATCH models`
  })
}

async function stepE(port) {
  await openPage(port, '/models')
  await check('E. 模型页:小写 id 对上渠道原始写法', async () => {
    await waitFor('模型页表格', `window.__smoke && window.__smoke.text().includes('minimax-m3') && window.__smoke.text().includes('gpt-4o')`, { timeout: 20_000 })
    const t = await evaluate(`window.__smoke.text()`)
    assert(!t.includes('无渠道'), `小写 id 应能对上渠道清单里的 MiniMax-M3 等原始写法,页面出现「无渠道」:${t.slice(0, 400)}`)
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
  await stepE(port)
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
