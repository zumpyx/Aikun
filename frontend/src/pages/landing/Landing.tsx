// Aikun 产品主页。未登录时展示；登录后进入管理端。
import { useEffect, useMemo, useRef, useState } from 'react'
import {
  ArrowRight, Menu, Moon, Play, Search, Sun, X,
} from 'lucide-react'
import './landing.css'

type Lang = 'zh' | 'en'
type Theme = 'light' | 'dark'

const STEPS = [
  {
    id: 'select',
    name: { zh: '选路', en: 'Select' },
    ms: '12ms',
    kicker: { zh: '加权评分', en: 'weighted score' },
    title: { zh: '按延迟、优先级、健康和容量选渠道', en: 'Pick a channel by latency, priority, health and capacity' },
    body: {
      zh: '同一模型挂了三个渠道。评分把延迟低、健康、剩余额度高的排在前面。明确耗尽的渠道直接跳过。',
      en: 'Three channels serve the same model. Scoring prefers low latency, healthy status, and remaining quota. Exhausted channels are skipped.',
    },
    kind: 'diff' as const,
    file: 'selector.rs',
    diff: [
      { t: ' ', s: 'candidates: workbuddy, qoder, zcode' },
      { t: '+', s: 'score = latency × priority × weight × health × capacity' },
      { t: '+', s: 'prefer_free_quota → credit_boost × cost_factor' },
      { t: '-', s: 'skip if capacity.exhausted or credit < 10' },
    ],
  },
  {
    id: 'affinity',
    name: { zh: '亲和', en: 'Affinity' },
    ms: '2ms',
    kicker: { zh: '提示缓存', en: 'prompt cache' },
    title: { zh: '同一把 Key 和同一模型钉住渠道', en: 'Pin the same key and model to one channel' },
    body: {
      zh: '上游提示缓存按渠道分开。中途换渠道等于缓存作废。容量因子低于 0.35 时，soft 模式会放弃钉住，回退正常选路。',
      en: 'Upstream prompt cache is per channel. Switching mid-way invalidates it. In soft mode, affinity drops when capacity factor falls below 0.35.',
    },
    kind: 'diff' as const,
    file: 'affinity',
    diff: [
      { t: ' ', s: 'key=sk-… model=claude-sonnet → zcode-cn' },
      { t: '+', s: 'mode=soft  factor=0.82  keep pin' },
      { t: '-', s: 'mode=soft  factor=0.22  drop pin' },
    ],
  },
  {
    id: 'convert',
    name: { zh: '转换', en: 'Convert' },
    ms: '4ms',
    kicker: { zh: '协议', en: 'protocol' },
    title: { zh: 'OpenAI 请求转成渠道原生格式', en: 'Convert the OpenAI request to the channel native format' },
    body: {
      zh: '客户端走 /v1/chat/completions。渠道是 Anthropic。网关把 messages、tools、图片块转过去，流式事件再转回来。',
      en: 'The client hits /v1/chat/completions. The channel speaks Anthropic. Messages, tools and image blocks are converted; stream events are converted back.',
    },
    kind: 'diff' as const,
    file: 'openai → anthropic',
    diff: [
      { t: '-', s: '{"role":"user","content":"读 main.rs"}' },
      { t: '+', s: '{"role":"user","content":[{"type":"text","text":"读 main.rs"}]}' },
      { t: '+', s: 'max_tokens: 4096' },
    ],
  },
  {
    id: 'forward',
    name: { zh: '转发', en: 'Forward' },
    ms: '840ms',
    kicker: { zh: '上游', en: 'upstream' },
    title: { zh: '经渠道代理把请求发出去', en: 'Send the request through the channel proxy' },
    body: {
      zh: '这个渠道配了 Socks5。传输层只用 reqwest 做流式字节。首个 SSE 事件到达前，失败还可以换下一条渠道。',
      en: 'This channel uses a Socks5 proxy. The transport layer is reqwest streaming only. Before the first SSE event, a failure can still fail over.',
    },
    kind: 'term' as const,
  },
  {
    id: 'cooldown',
    name: { zh: '冷却', en: 'Cooldown' },
    ms: '6ms',
    kicker: { zh: '429', en: '429' },
    title: { zh: '上游限流，渠道临时冷却', en: 'Upstream rate-limited, channel cools down' },
    body: {
      zh: '默认限流冷却 5 分钟，额度不足 10 分钟。上游给了 Retry-After 以它为准。冷却期内请求直接走其它渠道。',
      en: 'Default cooldown is 5 minutes for rate limits, 10 for quota. Retry-After wins if present. Requests skip the channel until it recovers.',
    },
    kind: 'approve' as const,
    cmd: 'cooldown zcode-cn --reason rate_limit --secs 300',
  },
  {
    id: 'bill',
    name: { zh: '记账', en: 'Bill' },
    ms: '8ms',
    kicker: { zh: '微元', en: 'micro-unit' },
    title: { zh: '用量落入日志，按价格表扣费', en: 'Usage lands in the log and is billed from the price table' },
    body: {
      zh: '金额存整数微元，避免浮点漂移。闲时倍率或表达式规则会在基础价格上再乘一层。无价格配置的模型记 0 并打日志。',
      en: 'Amounts are integer micro-units. Off-peak multipliers or expression rules apply on top of the base price. Models without a price are logged at 0.',
    },
    kind: 'diff' as const,
    file: 'request_logs',
    diff: [
      { t: '+', s: 'model=claude-sonnet  prompt=1200  cached=800  completion=340' },
      { t: '+', s: 'cost=0.0042  (offpeak × 0.8)' },
      { t: ' ', s: 'request_id=01J…  provider=zcode-cn' },
    ],
  },
]

const NAV = [
  { id: 'product', zh: '产品', en: 'Product' },
  { id: 'capabilities', zh: '能力', en: 'Capabilities' },
  { id: 'routing', zh: '调度', en: 'Routing' },
  { id: 'workbench', zh: '工作台', en: 'Workbench' },
  { id: 'install', zh: '安装', en: 'Install' },
]

const CHIPS = ['OpenAI', 'Responses', 'Anthropic', 'ZCode', 'WorkBuddy', 'Qoder', 'Kimi Code', 'MiniMax']

export default function Landing({ onLogin }: { onLogin: () => void }) {
  const [lang, setLang] = useState<Lang>(() => (localStorage.getItem('lp-lang') as Lang) || 'zh')
  const [theme, setTheme] = useState<Theme>(() => (localStorage.getItem('lp-theme') as Theme) || 'light')
  const [step, setStep] = useState(0)
  const [playing, setPlaying] = useState(true)
  const [approved, setApproved] = useState<'idle' | 'yes' | 'no'>('idle')
  const [tab, setTab] = useState(0)
  const [copied, setCopied] = useState<string | null>(null)
  const [q, setQ] = useState('')
  const [qi, setQi] = useState(0)
  const searchRef = useRef<HTMLDialogElement>(null)
  const menuRef = useRef<HTMLDialogElement>(null)
  const t = (zh: string, en: string) => (lang === 'zh' ? zh : en)

  useEffect(() => {
    localStorage.setItem('lp-lang', lang)
    document.documentElement.dataset.lang = lang
  }, [lang])
  useEffect(() => {
    localStorage.setItem('lp-theme', theme)
    document.documentElement.dataset.theme = theme
  }, [theme])

  useEffect(() => {
    if (!playing) return
    const id = setInterval(() => setStep((s) => (s + 1) % STEPS.length), 1800)
    return () => clearInterval(id)
  }, [playing])

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        e.preventDefault()
        searchRef.current?.showModal()
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [])

  const results = useMemo(() => {
    const items = [
      ...NAV.map((n) => ({ id: n.id, label: t(n.zh, n.en) })),
      { id: 'stats', label: t('数字', 'Numbers') },
    ]
    const s = q.trim().toLowerCase()
    return s ? items.filter((i) => i.label.toLowerCase().includes(s)) : items
  }, [q, lang])

  const go = (id: string) => {
    document.getElementById(id)?.scrollIntoView({ behavior: 'smooth', block: 'start' })
    searchRef.current?.close()
    menuRef.current?.close()
  }

  const copy = async (text: string, id: string) => {
    try { await navigator.clipboard.writeText(text) } catch { /* ignore */ }
    setCopied(id)
    setTimeout(() => setCopied(null), 1600)
  }

  const cur = STEPS[step]

  return (
    <div className="lp">
      <div className="lp-dots" />
      <div className="lp-wrap">
        <header className="lp-header">
          <a className="lp-logo" href="#top" onClick={(e) => { e.preventDefault(); window.scrollTo({ top: 0, behavior: 'smooth' }) }}>
            <svg width="22" height="22" viewBox="0 0 22 22" fill="none" aria-hidden>
              <rect x="1" y="1" width="20" height="20" rx="5" stroke="currentColor" strokeWidth="1.75" />
              <path d="M6 11h10M11 6v10" stroke="currentColor" strokeWidth="1.75" />
            </svg>
            Aikun
          </a>
          <nav className="lp-nav">
            {NAV.map((n) => (
              <a key={n.id} href={`#${n.id}`} onClick={(e) => { e.preventDefault(); go(n.id) }}>{t(n.zh, n.en)}</a>
            ))}
          </nav>
          <div className="lp-actions">
            <button className="lp-search" onClick={() => searchRef.current?.showModal()}>
              <Search size={14} strokeWidth={1.75} />
              <span style={{ flex: 1, textAlign: 'left' }}>{t('搜索段落', 'Search')}</span>
              <kbd>⌘K</kbd>
            </button>
            <button className="lp-iconbtn lp-search-icon" aria-label="search" onClick={() => searchRef.current?.showModal()}>
              <Search size={16} strokeWidth={1.75} />
            </button>
            <div className="lp-seg" role="group" aria-label="language">
              <button className={lang === 'zh' ? 'on' : ''} onClick={() => setLang('zh')}>中</button>
              <button className={lang === 'en' ? 'on' : ''} onClick={() => setLang('en')}>EN</button>
            </div>
            <button className="lp-iconbtn" aria-label="theme" onClick={() => setTheme(theme === 'dark' ? 'light' : 'dark')}>
              {theme === 'dark' ? <Sun size={16} strokeWidth={1.75} /> : <Moon size={16} strokeWidth={1.75} />}
            </button>
            <a className="lp-iconbtn" href="https://github.com/zumpyx/Aikun" target="_blank" rel="noreferrer" aria-label="source">
              <svg width="16" height="16" viewBox="0 0 16 16" fill="currentColor"><path d="M8 0C3.58 0 0 3.58 0 8a8 8 0 005.47 7.59c.4.07.55-.17.55-.38v-1.33c-2.22.48-2.69-1.07-2.69-1.07-.36-.92-.89-1.17-.89-1.17-.73-.5.06-.49.06-.49.8.06 1.23.83 1.23.83.71 1.22 1.87.87 2.33.66.07-.52.28-.87.5-1.07-1.77-.2-3.64-.89-3.64-3.95 0-.87.31-1.59.82-2.15-.08-.2-.36-1.02.08-2.12 0 0 .67-.21 2.2.82a7.6 7.6 0 014 0c1.53-1.03 2.2-.82 2.2-.82.44 1.1.16 1.92.08 2.12.51.56.82 1.28.82 2.15 0 3.07-1.87 3.75-3.65 3.95.29.25.54.73.54 1.48v2.19c0 .21.15.46.55.38A8 8 0 0016 8c0-4.42-3.58-8-8-8z"/></svg>
            </a>
            <button className="lp-login" onClick={onLogin}>{t('登录', 'Sign in')}</button>
            <button className="lp-iconbtn lp-menu" aria-label="menu" onClick={() => menuRef.current?.showModal()}>
              <Menu size={16} strokeWidth={1.75} />
            </button>
          </div>
        </header>

        <section className="lp-hero" id="top">
          <div className="lp-eyebrow">{t('轻量 AI 网关', 'Lightweight AI gateway')}</div>
          <h1 className="lp-title">
            {t('请求进来，渠道自己选', 'Requests in,')}<br />
            <span className="en">{t('失败再换一条', 'channels pick themselves')}</span>
          </h1>
          <p className="lp-lead">
            {t(
              'OpenAI、Responses、Anthropic 三个入口。同一模型可以挂多个渠道。第一次按评分选路，之后同一把 Key 钉住，失败、不健康或额度见底才切换。',
              'Three entrances: OpenAI, Responses, Anthropic. One model can sit on many channels. First pick is scored; the same key then sticks, and only fails over on error, unhealthy, or exhausted quota.',
            )}
          </p>
          <div className="lp-cta">
            <button className="lp-btn primary" onClick={onLogin}>
              <Play size={15} strokeWidth={1.75} /> {t('进入管理端', 'Open console')}
            </button>
            <a className="lp-btn ghost" href="#install" onClick={(e) => { e.preventDefault(); go('install') }}>
              {t('看安装', 'Install')}
            </a>
            <button className="lp-ghost-text" onClick={() => go('stats')}>{t('示例数据', 'Sample numbers')}</button>
          </div>
          <div className="lp-chips">
            {CHIPS.map((c) => <span key={c} className="lp-chip">{c}</span>)}
          </div>
        </section>

        <section className="lp-sec" id="product" style={{ paddingTop: 8 }}>
          <div className="lp-window" aria-live="polite">
            <div className="lp-winbar">
              <div className="lp-dots3"><i /><i /><i /></div>
              <div className="lp-path">aikun / request / {cur.id}</div>
              <div className="lp-stepno">{String(step + 1).padStart(2, '0')} / 06</div>
            </div>
            <div className="lp-winbody">
              <div className="lp-timeline">
                {STEPS.map((s, i) => (
                  <div
                    key={s.id}
                    className={`lp-trow ${i === step ? 'on' : ''}`}
                    onClick={() => { setStep(i); setPlaying(false); setApproved('idle') }}
                  >
                    <span className="n">{String(i + 1).padStart(2, '0')}</span>
                    <span>{t(s.name.zh, s.name.en)}</span>
                    <span className="t">{s.ms}</span>
                  </div>
                ))}
              </div>
              <div className="lp-stage">
                <div className="lp-kicker">{t(cur.kicker.zh, cur.kicker.en)}</div>
                <h3>{t(cur.title.zh, cur.title.en)}</h3>
                <p>{t(cur.body.zh, cur.body.en)}</p>
                {cur.kind === 'diff' && cur.diff && (
                  <div className="lp-diff">
                    <div className="hd"><span>{cur.file}</span><span>+{cur.diff.filter(d => d.t === '+').length} −{cur.diff.filter(d => d.t === '-').length}</span></div>
                    <pre>{cur.diff.map((d, i) => <div key={i} className={d.t === '+' ? 'add' : d.t === '-' ? 'del' : ''}>{d.t} {d.s}</div>)}</pre>
                  </div>
                )}
                {cur.kind === 'term' && (
                  <div className="lp-diff">
                    <div className="hd"><span>transport</span><span>reqwest stream</span></div>
                    <pre>{`POST https://api.example/v1/messages
proxy: socks5://127.0.0.1:1080
→ 200 text/event-stream
event: content_block_delta
data: {"type":"text_delta","text":"…"}`}</pre>
                  </div>
                )}
                {cur.kind === 'approve' && (
                  <div className="lp-approve">
                    <div style={{ fontSize: 13, color: 'var(--muted)' }}>
                      {approved === 'idle' && t('这条冷却还没写入。点一下只改这里的状态。', 'This cooldown is not written yet. Clicking only changes the status here.')}
                      {approved === 'yes' && t('已批准。状态只在这个窗口里变了。', 'Approved. Status changed only in this window.')}
                      {approved === 'no' && t('已拒绝。没有对渠道做任何事。', 'Rejected. Nothing was done to the channel.')}
                    </div>
                    <div className="cmd">{cur.cmd}</div>
                    <div className="row">
                      <button className="lp-btn primary" style={{ height: 36 }} onClick={() => setApproved('yes')}>{t('批准', 'Approve')}</button>
                      <button className="lp-btn ghost" style={{ height: 36 }} onClick={() => setApproved('no')}>{t('拒绝', 'Reject')}</button>
                    </div>
                  </div>
                )}
              </div>
            </div>
            <div className="lp-chapters">
              {STEPS.map((s, i) => (
                <div key={s.id} className={`lp-chap ${i < step ? 'done' : i === step ? 'cur' : ''}`}><i /></div>
              ))}
            </div>
          </div>
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', marginTop: 10, gap: 12, flexWrap: 'wrap' }}>
            <span style={{ fontFamily: 'var(--mono)', fontSize: 12, color: 'var(--dim)' }}>{t('窗口演示的是网关处理一次请求的顺序', 'The window shows one request moving through the gateway')}</span>
            <button className="lp-ghost-text" onClick={() => setPlaying((p) => !p)}>{playing ? t('暂停', 'Pause') : t('继续', 'Resume')}</button>
          </div>
        </section>

        <section className="lp-sec" id="capabilities">
          <div className="lp-eyebrow">{t('能力', 'Capabilities')}</div>
          <h2>{t('协议、渠道、计费，都在一个二进制里', 'Protocols, channels and billing in one binary')}</h2>
          <p className="lead">{t('客户端用熟悉的 SDK。网关负责选路、转换、冷却和记账。', 'Clients keep their SDK. The gateway handles routing, conversion, cooldown and billing.')}</p>
          <a className="lp-link" href="#routing" onClick={(e) => { e.preventDefault(); go('routing') }}>{t('看调度', 'See routing')} <ArrowRight size={14} strokeWidth={1.75} /></a>
          <div className="lp-bento">
            <div className="lp-card lp-span7">
              <h3>{t('三个入口', 'Three entrances')}</h3>
              <p>{t('/v1/chat/completions、/v1/responses、/v1/messages。流式、工具调用和图片都能双向转换。embeddings 等端点按模型透传。', '/v1/chat/completions, /v1/responses, /v1/messages. Streaming, tools and images convert both ways. Embeddings and similar endpoints pass through by model.')}</p>
              <div className="lp-tags" style={{ marginTop: 12 }}>
                <span className="lp-tag">openai</span><span className="lp-tag">responses</span><span className="lp-tag">anthropic</span>
              </div>
            </div>
            <div className="lp-card lp-span5">
              <h3>{t('渠道适配器', 'Channel adapters')}</h3>
              <p>{t('通用类型接任何 OpenAI / Anthropic 兼容上游。ZCode、WorkBuddy、Qoder、Kimi Code、MiniMax Code、Grok Build 各有适配器。', 'Generic covers any OpenAI or Anthropic compatible upstream. ZCode, WorkBuddy, Qoder, Kimi Code, MiniMax Code and Grok Build have their own adapters.')}</p>
            </div>
            <div className="lp-card lp-span6">
              <h3>{t('容量感知', 'Capacity aware')}</h3>
              <p>{t('订阅渠道读额度快照。剩余偏低时降权，明确耗尽则冷却到重置时间。详情里能看今日、本月消耗和迷你趋势。', 'Subscription channels read quota snapshots. Low remaining lowers the score; exhaustion cools until reset. The detail view shows today, this month, and a sparkline.')}</p>
            </div>
            <div className="lp-card lp-span6">
              <h3>{t('价格与策略', 'Price and policy')}</h3>
              <p>{t('按模型价格表计费，整数微元。可配闲时倍率和简单表达式。余额不足返回 402。', 'Billed from the model price table in integer micro-units. Off-peak multipliers and simple expressions are configurable. Insufficient balance returns 402.')}</p>
            </div>
          </div>
        </section>

        <section className="lp-sec" id="routing">
          <div className="lp-eyebrow">{t('调度', 'Routing')}</div>
          <h2>{t('评分、钉住、冷却，三件事分开', 'Score, pin, cool down — three separate jobs')}</h2>
          <p className="lead">{t('亲和保护上游缓存。容量太低时可以放开。限流和额度不足只冷却，不计入连续失败。', 'Affinity protects the upstream cache. It can release when capacity is too low. Rate limits and quota only cool down; they do not count as consecutive failures.')}</p>
          <div className="lp-roles">
            <div className="lp-mainrole">
              <div className="lp-eyebrow">{t('选路', 'Selection')}</div>
              <h3 style={{ fontSize: 22, margin: '8px 0', letterSpacing: '-0.03em', color: 'var(--bright)' }}>{t('加权随机，不是死优先级', 'Weighted random, not hard priority')}</h3>
              <p style={{ color: 'var(--muted)', margin: 0 }}>{t('延迟、优先级、权重、健康度、错误率、容量因子一起进评分。免费额度优先打开后，高剩余积分的订阅渠道再加一层。', 'Latency, priority, weight, health, error rate and capacity factor all enter the score. With free-quota preference on, subscription channels with high remaining credits get an extra boost.')}</p>
              <div className="lp-tags" style={{ marginTop: 14 }}>
                <span className="lp-tag">soft</span><span className="lp-tag">hard</span><span className="lp-tag">none</span>
              </div>
            </div>
            <div className="lp-rolelist">
              <div className="lp-role">
                <h3>{t('亲和', 'Affinity')}</h3>
                <div className="lp-tags">
                  <span className="lp-tag">{t('按 Key + 模型', 'per key + model')}</span>
                  <span className="lp-tag">factor ≥ 0.35</span>
                </div>
              </div>
              <div className="lp-role">
                <h3>{t('冷却', 'Cooldown')}</h3>
                <div className="lp-tags">
                  <span className="lp-tag">429 → 300s</span>
                  <span className="lp-tag">quota → 600s</span>
                </div>
              </div>
              <div className="lp-role">
                <h3>{t('熔断', 'Breaker')}</h3>
                <div className="lp-tags">
                  <span className="lp-tag">{t('连续失败禁用', 'disable on streak')}</span>
                  <span className="lp-tag">{t('健康通过再启用', 're-enable on health')}</span>
                </div>
              </div>
            </div>
          </div>
        </section>

        <section className="lp-sec" id="workbench">
          <div className="lp-eyebrow">{t('工作台', 'Workbench')}</div>
          <h2>{t('管理端就这几页', 'The console is these pages')}</h2>
          <p className="lead">{t('渠道、模型、价格、日志。没有多余的仪表盘装饰。', 'Channels, models, prices, logs. No extra dashboard decoration.')}</p>
          <div className="lp-tabs">
            {[
              { zh: '渠道', en: 'Channels' },
              { zh: '模型', en: 'Models' },
              { zh: '价格', en: 'Prices' },
              { zh: '日志', en: 'Logs' },
            ].map((x, i) => (
              <button key={x.zh} className={`lp-tab ${tab === i ? 'on' : ''}`} onClick={() => setTab(i)}>{t(x.zh, x.en)}</button>
            ))}
          </div>
          <div className="lp-panel">
            <div>
              <h3 style={{ margin: '0 0 8px', color: 'var(--bright)' }}>
                {tab === 0 && t('渠道表', 'Channel table')}
                {tab === 1 && t('模型映射', 'Model mapping')}
                {tab === 2 && t('价格策略', 'Price policy')}
                {tab === 3 && t('请求日志', 'Request logs')}
              </h3>
              <p style={{ color: 'var(--muted)', margin: 0 }}>
                {tab === 0 && t('看健康、容量、冷却。容量过低时标「亲和可能跳过」。', 'Health, capacity, cooldown. Low capacity is marked as affinity may skip.')}
                {tab === 1 && t('别名参与选路，响应里回显请求名。', 'Aliases participate in routing. The response echoes the requested name.')}
                {tab === 2 && t('闲时倍率和表达式规则，不改价格表结构。', 'Off-peak multiplier and expression rules, without changing the price table schema.')}
                {tab === 3 && t('按用户、渠道、模型筛选。缓存命中的行没有渠道。', 'Filter by user, channel, model. Cache hits have no channel.')}
              </p>
            </div>
            <div>
              {tab === 0 && (
                <>
                  <div className="lp-row"><div><b>zcode-cn</b><div style={{ fontSize: 13, color: 'var(--muted)' }}>{t('健康 · 容量 0.82', 'healthy · capacity 0.82')}</div></div><div className="lp-codes"><span className="lp-code">zcode</span><span className="lp-code">soft</span></div></div>
                  <div className="lp-row"><div><b>workbuddy-1</b><div style={{ fontSize: 13, color: 'var(--muted)' }}>{t('冷却中 · 限流', 'cooling · rate limit')}</div></div><div className="lp-codes"><span className="lp-code">workbuddy</span><span className="lp-code">4m</span></div></div>
                </>
              )}
              {tab === 1 && (
                <>
                  <div className="lp-row"><div><b>deepseek-flash</b><div style={{ fontSize: 13, color: 'var(--muted)' }}>{t('别名 → deepseek-v4.1-flash', 'alias → deepseek-v4.1-flash')}</div></div><div className="lp-codes"><span className="lp-code">alias</span></div></div>
                  <div className="lp-row"><div><b>claude-sonnet</b><div style={{ fontSize: 13, color: 'var(--muted)' }}>{t('三个渠道同名对外', 'three channels, one public name')}</div></div><div className="lp-codes"><span className="lp-code">map</span></div></div>
                </>
              )}
              {tab === 2 && (
                <>
                  <div className="lp-row"><div><b>{t('闲时', 'off-peak')}</b><div style={{ fontSize: 13, color: 'var(--muted)' }}>{t('北京时间 23:00–09:00 及周末', 'Beijing 23:00–09:00 and weekends')}</div></div><div className="lp-codes"><span className="lp-code">× 0.8</span></div></div>
                  <div className="lp-row"><div><b>claude-</b><div style={{ fontSize: 13, color: 'var(--muted)' }}>offpeak</div></div><div className="lp-codes"><span className="lp-code">× 0.6</span></div></div>
                </>
              )}
              {tab === 3 && (
                <>
                  <div className="lp-row"><div><b>01J…</b><div style={{ fontSize: 13, color: 'var(--muted)' }}>claude-sonnet · zcode-cn</div></div><div className="lp-codes"><span className="lp-code">200</span><span className="lp-code">0.0042</span></div></div>
                  <div className="lp-row"><div><b>01J…</b><div style={{ fontSize: 13, color: 'var(--muted)' }}>{t('缓存命中 · 无渠道', 'cache hit · no channel')}</div></div><div className="lp-codes"><span className="lp-code">cache</span></div></div>
                </>
              )}
            </div>
          </div>
        </section>

        <section className="lp-sec" id="stats">
          <div className="lp-eyebrow">{t('数字', 'Numbers')}</div>
          <h2>{t('能写死的就这些', 'What can be stated')}</h2>
          <p className="lead">{t('下面四格是产品事实或明确标成示例的演示数，不是运行成绩。', 'The four cells are product facts or numbers clearly marked as demo. They are not live results.')}</p>
          <div className="lp-stats">
            <div className="lp-dots accent" style={{ position: 'absolute', inset: 0 }} />
            <div className="grid">
              <div className="lp-stat"><div className="k">{t('线协议', 'Wire protocols')}</div><div className="n">3</div><div className="s">{t('OpenAI、Responses、Anthropic', 'OpenAI, Responses, Anthropic')}</div></div>
              <div className="lp-stat"><div className="k">{t('镜像体积', 'Image size')}</div><div className="n">~20MB</div><div className="s">{t('GHCR 多架构镜像，约数', 'GHCR multi-arch image, approximate')}</div></div>
              <div className="lp-stat"><div className="k">{t('数据库', 'Database')}</div><div className="n">PG 18</div><div className="s">{t('开发与测试基于 PostgreSQL 18', 'Dev and tests use PostgreSQL 18')}</div></div>
              <div className="lp-stat"><div className="k">{t('示例请求', 'Sample requests')}</div><div className="n">1,240</div><div className="s">{t('演示数字，不是线上统计', 'Demo figure, not a live count')}</div></div>
            </div>
          </div>
          <p className="lp-note">{t('第四格是示例。前三格来自仓库说明和发布配置。', 'The fourth cell is a sample. The first three come from the repository notes and release config.')}</p>
        </section>

        <section className="lp-sec" id="install">
          <div className="lp-eyebrow">{t('安装', 'Install')}</div>
          <h2>{t('二进制、Compose、源码', 'Binary, Compose, source')}</h2>
          <p className="lead">{t('需要一个 PostgreSQL。首次启动会打印一次随机 admin 密码。', 'You need PostgreSQL. The first start prints a random admin password once.')}</p>
          <div className="lp-install">
            <div className="lp-inst">
              <h3>{t('预编译', 'Binary')}</h3>
              <p>{t('从 Releases 下载对应平台的包，解压即跑。', 'Download the package for your platform from Releases and run it.')}</p>
              <div className="lp-cmd">
                <code>./aikun</code>
                <button className="lp-copy" onClick={() => copy('./aikun', 'bin')}>{copied === 'bin' ? t('已复制', 'Copied') : t('复制', 'Copy')}</button>
              </div>
            </div>
            <div className="lp-inst">
              <h3>Docker</h3>
              <p>{t('compose 带 postgres:18。先设 JWT secret 和数据库口令。', 'Compose includes postgres:18. Set the JWT secret and database password first.')}</p>
              <div className="lp-cmd">
                <code>docker compose up -d</code>
                <button className="lp-copy" onClick={() => copy('docker compose up -d', 'dk')}>{copied === 'dk' ? t('已复制', 'Copied') : t('复制', 'Copy')}</button>
              </div>
            </div>
            <div className="lp-inst">
              <h3>{t('源码', 'Source')}</h3>
              <p>{t('本机构建。静态交叉编译用 zigbuild。', 'Build locally. Use zigbuild for a static cross-compile.')}</p>
              <div className="lp-cmd">
                <code>cargo build --release</code>
                <button className="lp-copy" onClick={() => copy('cargo build --release', 'cg')}>{copied === 'cg' ? t('已复制', 'Copied') : t('复制', 'Copy')}</button>
              </div>
            </div>
          </div>
        </section>

        <div className="lp-band"><div className="lp-dots accent" style={{ position: 'absolute', inset: 0 }} /></div>
        <footer className="lp-foot">
          <div className="lp-footgrid">
            <div>
              <div className="lp-logo" style={{ marginBottom: 8 }}>Aikun</div>
              <p style={{ margin: 0, color: 'var(--muted)', fontSize: 14, maxWidth: '28em' }}>{t('轻量 AI 网关。多渠道、故障转移、双协议。单二进制，PostgreSQL。', 'A lightweight AI gateway. Multi-channel, failover, dual protocol. Single binary, PostgreSQL.')}</p>
            </div>
            <div>
              <h4>{t('产品', 'Product')}</h4>
              {NAV.map((n) => <a key={n.id} href={`#${n.id}`} onClick={(e) => { e.preventDefault(); go(n.id) }}>{t(n.zh, n.en)}</a>)}
            </div>
            <div>
              <h4>{t('协议', 'Protocols')}</h4>
              <a href="#capabilities" onClick={(e) => { e.preventDefault(); go('capabilities') }}>/v1/chat/completions</a>
              <a href="#capabilities" onClick={(e) => { e.preventDefault(); go('capabilities') }}>/v1/responses</a>
              <a href="#capabilities" onClick={(e) => { e.preventDefault(); go('capabilities') }}>/v1/messages</a>
            </div>
            <div>
              <h4>{t('来源', 'Source')}</h4>
              <a href="https://github.com/zumpyx/Aikun" target="_blank" rel="noreferrer">GitHub</a>
              <a href="https://github.com/zumpyx/Aikun/releases" target="_blank" rel="noreferrer">Releases</a>
              <button onClick={onLogin} style={{ background: 'none', border: 0, padding: '3px 0', color: 'var(--muted)', cursor: 'pointer', fontSize: 14 }}>{t('登录管理端', 'Sign in')}</button>
            </div>
          </div>
          <div className="lp-legal">AGPL-3.0 · {t('示例数字已在成绩区标明', 'Sample numbers are marked in the stats section')}</div>
        </footer>
      </div>

      <dialog className="lp-drawer" ref={menuRef} onClick={(e) => { if (e.target === menuRef.current) menuRef.current?.close() }}>
        <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', padding: '12px 16px', borderBottom: '1px solid var(--line)' }}>
          <b>Aikun</b>
          <button className="lp-iconbtn" onClick={() => menuRef.current?.close()}><X size={16} strokeWidth={1.75} /></button>
        </div>
        <nav>
          {NAV.map((n) => <a key={n.id} href={`#${n.id}`} onClick={(e) => { e.preventDefault(); go(n.id) }}>{t(n.zh, n.en)}</a>)}
          <a href="#login" onClick={(e) => { e.preventDefault(); menuRef.current?.close(); onLogin() }}>{t('登录', 'Sign in')}</a>
        </nav>
      </dialog>

      <dialog className="lp-searchdlg" ref={searchRef} onClick={(e) => { if (e.target === searchRef.current) searchRef.current?.close() }}>
        <input
          autoFocus
          placeholder={t('搜索段落', 'Search sections')}
          value={q}
          onChange={(e) => { setQ(e.target.value); setQi(0) }}
          onKeyDown={(e) => {
            if (e.key === 'ArrowDown') { e.preventDefault(); setQi((i) => Math.min(i + 1, results.length - 1)) }
            if (e.key === 'ArrowUp') { e.preventDefault(); setQi((i) => Math.max(i - 1, 0)) }
            if (e.key === 'Enter' && results[qi]) go(results[qi].id)
            if (e.key === 'Escape') searchRef.current?.close()
          }}
        />
        <div className="lp-sres">
          {results.length === 0 && <div className="lp-srow">{t('没有匹配的段落', 'No matching section')}</div>}
          {results.map((r, i) => (
            <div key={r.id} className={`lp-srow ${i === qi ? 'on' : ''}`} onClick={() => go(r.id)}>
              <span>{r.label}</span><span className="idx">{String(i + 1).padStart(2, '0')}</span>
            </div>
          ))}
        </div>
      </dialog>
    </div>
  )
}
