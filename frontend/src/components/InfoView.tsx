// 渠道账号信息的可读视图:对象逐行展开、数组按条列、错误标红。
// 原始 JSON 折叠在详情里,排查时还能看到。

const LABELS: Record<string, string> = {
  uid: '账号标识', personal: '个人号', quota: '额度', quota_error: '额度读取',
  checkin: '签到', checkin_error: '签到状态读取', streak: '连登', streak_error: '连登状态读取',
  steps: '步骤', step: '步骤', ok: '结果', detail: '说明', skipped: '跳过',
  claimed: '已领取', blocked: '同身份已领过', failed: '失败', pro: 'Pro 包',
  report: '活跃上报', tasks: '成长任务', redeemed: '连登兑换', draws: '抽奖',
  tier: '档位', count: '数量', code: '积分码', reason: '原因', failure: '失败原因',
  status: '状态', result: '结果', error: '错误', msg: '上游消息', message: '上游消息',
  balance: '余额', credit: '额度', remain: '剩余', used: '已用', total: '总计',
  name: '名称', expire: '到期', expires_at: '到期', start: '开始', end: '结束',
}
const label = (k: string) => LABELS[k] ?? (k.endsWith('_error') ? `${k.slice(0, -6)}读取失败` : k)

const isObj = (v: unknown): v is Record<string, unknown> =>
  v !== null && typeof v === 'object' && !Array.isArray(v)
const isEmptyObj = (v: unknown) => isObj(v) && Object.keys(v).length === 0

/** 值是标量就直说;是对象/数组就压成一行人话,太长再省略。 */
function inlineValue(v: unknown, limit = 90): string {
  if (v === null || v === undefined) return '—'
  if (typeof v === 'boolean') return v ? '是' : '否'
  if (typeof v === 'number') return Number.isFinite(v) ? String(v) : '—'
  if (typeof v === 'string') {
    const t = v.trim()
    if (!t) return '—'
    return t.length > limit ? `${t.slice(0, limit)}…` : t
  }
  if (Array.isArray(v)) {
    const parts = v.map((x) => inlineValue(x, 30)).filter((x) => x && x !== '—')
    return parts.length === 0 ? '—' : parts.join('、')
  }
  const parts = Object.entries(v)
    .filter(([, x]) => x !== null && x !== '' && !isEmptyObj(x))
    .map(([k, x]) => `${label(k)} ${inlineValue(x, 40)}`)
  return parts.length === 0 ? '—' : parts.join('，')
}

/** 对象逐行展开;数组按条列;标量一行。深度到 2 层,再深就压成一行。 */
export function InfoBody({ data, depth = 0 }: { data: Record<string, unknown>; depth?: number }) {
  const rows = Object.entries(data).filter(([, v]) => v !== null && v !== undefined && !isEmptyObj(v))
  if (rows.length === 0) return <p className="text-xs text-muted-foreground">没有返回内容</p>
  return (
    <dl className="space-y-1">
      {rows.map(([k, v]) => {
        const bad = k.endsWith('_error') || (k === 'ok' && v === false) || k === 'error' || k === 'failed'
        const nested = isObj(v) && depth < 2
        const list = Array.isArray(v) && v.some((x) => isObj(x)) && depth < 2
        return (
          <div key={k} className="grid grid-cols-[6.5rem_1fr] items-baseline gap-x-2 text-xs">
            <dt className={bad ? 'text-destructive' : 'text-muted-foreground'}>{label(k)}</dt>
            <dd className={bad ? 'text-destructive' : ''}>
              {nested ? <InfoBody data={v as Record<string, unknown>} depth={depth + 1} />
                : list ? (
                  <ul className="space-y-1">
                    {(v as unknown[]).map((item, i) => (
                      <li key={i} className="flex items-baseline gap-1.5">
                        {isObj(item) && 'ok' in item && (
                          <span className={item.ok === false ? 'text-destructive' : 'text-emerald-600'}>{item.ok === false ? '✗' : '✓'}</span>
                        )}
                        <span>{isObj(item) ? inlineValue(item, 140) : inlineValue(item)}</span>
                      </li>
                    ))}
                  </ul>
                ) : inlineValue(v, 200)}
            </dd>
          </div>
        )
      })}
    </dl>
  )
}

