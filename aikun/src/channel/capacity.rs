//! 渠道容量与消耗估算。
//!
//! 三个剩余量来源:
//! 1. 上游 rate-limit 响应头(`x-ratelimit-*` / `anthropic-ratelimit-*`),
//!    每次上游响应后立即更新;remaining=0 时把渠道冷却到 reset 时间。
//! 2. 订阅渠道账号额度快照(ZCode 限额窗口、MiniMax 额度百分比、
//!    WorkBuddy/Qoder credits、Kimi/Grok 额度),从已落库的账号信息解析。
//! 3. 每渠道 `daily_token_budget` / `monthly_token_budget`(0 = 不限制),
//!    用量按 `request_logs` 的 provider_id 定时聚合。
//!
//! 选路用 [`evaluate`]:明确耗尽 → 跳过(并可由后台/响应路径写入冷却);
//! 余量偏低或预计很快耗尽 → 降权,让其它渠道优先,即「提前切换」。
//! 本模块状态是进程内的、可重建的调度缓存;持久事实(额度快照、用量、
//! 冷却)仍在库里。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use axum::http::HeaderMap;
use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveDateTime, TimeZone, Utc};
use serde_json::{Value, json};

use crate::channel::cooldown::CooldownKind;
use crate::models::Provider;

/// 低余量阈值:剩余比例低于它时降权。
pub const LOW_RATIO: f64 = 0.15;
/// 预计耗尽阈值(秒):ETA 低于它时降权。
pub const LOW_ETA_SECS: u64 = 600;
/// 默认冷却(响应头 remaining=0 但没有 reset 时间时)。
const EXHAUSTED_DEFAULT_SECS: i64 = 120;

#[derive(Clone, Debug, Default)]
pub struct RateWindow {
    pub remaining: Option<u64>,
    pub limit: Option<u64>,
    pub reset_at: Option<DateTime<Utc>>,
}

impl RateWindow {
    /// 重置时间已过的窗口视为失效(上游进入新窗口,下一次响应会刷新)。
    fn effective_remaining(&self, now: DateTime<Utc>) -> Option<u64> {
        match self.reset_at {
            Some(reset) if reset <= now => None,
            _ => self.remaining,
        }
    }

    fn effective_reset(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.reset_at.filter(|r| *r > now)
    }
}

#[derive(Clone, Debug, Default)]
pub struct QuotaInfo {
    pub source: String,
    /// 剩余量;单位由 `unit` 决定。
    pub remaining: Option<f64>,
    /// 总量;百分比类额度为 100。
    pub total: Option<f64>,
    /// `credits` / `%` / `tokens`。
    pub unit: String,
    pub reset_at: Option<DateTime<Utc>>,
    /// 上游明确表态已用尽(如 Qoder `isQuotaExceeded`)或剩余 <= 0。
    pub exhausted: bool,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Default)]
pub struct UsageInfo {
    pub tokens_10m: u64,
    pub tokens_1h: u64,
    pub tokens_today: u64,
    pub tokens_month: u64,
    pub requests_10m: u64,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Default)]
pub struct ChannelState {
    pub requests: RateWindow,
    pub tokens: RateWindow,
    pub quota: Option<QuotaInfo>,
    pub usage: UsageInfo,
    pub headers_at: Option<DateTime<Utc>>,
}

fn states() -> &'static Mutex<HashMap<String, ChannelState>> {
    static STATES: OnceLock<Mutex<HashMap<String, ChannelState>>> = OnceLock::new();
    STATES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn with_state<R>(provider_id: &str, f: impl FnOnce(&mut ChannelState) -> R) -> R {
    let mut map = states().lock().unwrap_or_else(|e| e.into_inner());
    let st = map.entry(provider_id.to_string()).or_default();
    f(st)
}

fn snapshot_state(provider_id: &str) -> ChannelState {
    states()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(provider_id)
        .cloned()
        .unwrap_or_default()
}

/// 清空某渠道的运行态容量(删渠道/重置状态时用;额度快照下一次刷新重建)。
pub fn clear(provider_id: &str) {
    states()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(provider_id);
}

/// 明确耗尽信号:调用方据此把渠道冷却到 `until`(没有 reset 时间时按默认冷却)。
#[derive(Clone, Debug)]
pub struct Exhaustion {
    pub kind: CooldownKind,
    pub until: Option<DateTime<Utc>>,
    pub reason: String,
}

// ---------- 上游响应头 ----------

fn header_str<'a>(headers: &'a HeaderMap, names: &[&str]) -> Option<&'a str> {
    names
        .iter()
        .find_map(|n| headers.get(*n))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn header_u64(headers: &HeaderMap, names: &[&str]) -> Option<u64> {
    header_str(headers, names).and_then(|s| s.parse::<u64>().ok())
}

/// 解析 rate-limit reset 头:`1s` / `6m0s` / `1h2m3s` / `1.5s` / `500ms`、
/// Unix 秒或毫秒、RFC3339。
pub fn parse_reset_at(raw: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(n) = raw.parse::<i64>() {
        if n > 1_000_000_000_000 {
            return Utc.timestamp_millis_opt(n).single();
        }
        if n > 1_000_000_000 {
            return Utc.timestamp_opt(n, 0).single();
        }
        // 小整数:视为「多少秒后」。
        return (n > 0).then(|| now + Duration::seconds(n));
    }
    parse_duration_secs(raw).map(|secs| now + Duration::milliseconds((secs * 1000.0) as i64))
}

/// 解析 OpenAI 风格的时长字符串(如 `1s`、`6m0s`、`1h2m3s`、`500ms`)为秒。
pub fn parse_duration_secs(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let mut total = 0.0;
    let mut num = String::new();
    let mut unit = String::new();
    let flush = |num: &mut String, unit: &mut String, total: &mut f64| -> Option<()> {
        if num.is_empty() && unit.is_empty() {
            return Some(());
        }
        let n: f64 = num.parse().ok()?;
        let mult = match unit.as_str() {
            "ms" => 0.001,
            "s" | "" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            "d" => 86400.0,
            _ => return None,
        };
        *total += n * mult;
        num.clear();
        unit.clear();
        Some(())
    };
    for c in s.chars() {
        if c.is_ascii_digit() || c == '.' {
            if !unit.is_empty() {
                flush(&mut num, &mut unit, &mut total)?;
            }
            num.push(c);
        } else if c.is_ascii_alphabetic() {
            unit.push(c.to_ascii_lowercase());
        } else if c.is_whitespace() {
            continue;
        } else {
            return None;
        }
    }
    flush(&mut num, &mut unit, &mut total)?;
    if total <= 0.0 {
        return None;
    }
    Some(total)
}

/// 记录一次上游响应的 rate-limit 头;返回明确的耗尽信号。
pub fn observe_headers(provider_id: &str, headers: &HeaderMap) -> Option<Exhaustion> {
    let now = Utc::now();
    // 同一个窗口可能有多种前缀(OpenAI / Anthropic),按优先级取一组。
    let request_sets: &[(&str, &str, &str)] = &[
        (
            "x-ratelimit-remaining-requests",
            "x-ratelimit-limit-requests",
            "x-ratelimit-reset-requests",
        ),
        (
            "anthropic-ratelimit-requests-remaining",
            "anthropic-ratelimit-requests-limit",
            "anthropic-ratelimit-requests-reset",
        ),
    ];
    let token_sets: &[(&str, &str, &str)] = &[
        (
            "x-ratelimit-remaining-tokens",
            "x-ratelimit-limit-tokens",
            "x-ratelimit-reset-tokens",
        ),
        (
            "anthropic-ratelimit-tokens-remaining",
            "anthropic-ratelimit-tokens-limit",
            "anthropic-ratelimit-tokens-reset",
        ),
        (
            "anthropic-ratelimit-input-tokens-remaining",
            "anthropic-ratelimit-input-tokens-limit",
            "anthropic-ratelimit-input-tokens-reset",
        ),
    ];

    let pick = |sets: &[(&str, &str, &str)]| -> (Option<u64>, Option<u64>, Option<DateTime<Utc>>) {
        for (rem, lim, reset) in sets {
            let rem_v = header_u64(headers, &[rem]);
            let lim_v = header_u64(headers, &[lim]);
            let reset_v = header_str(headers, &[reset]).and_then(|s| parse_reset_at(s, now));
            if rem_v.is_some() || lim_v.is_some() || reset_v.is_some() {
                return (rem_v, lim_v, reset_v);
            }
        }
        (None, None, None)
    };
    let (req_rem, req_lim, req_reset) = pick(request_sets);
    let (tok_rem, tok_lim, tok_reset) = pick(token_sets);
    if req_rem.is_none()
        && req_lim.is_none()
        && req_reset.is_none()
        && tok_rem.is_none()
        && tok_lim.is_none()
        && tok_reset.is_none()
    {
        return None;
    }

    let mut exhaustion: Option<Exhaustion> = None;
    with_state(provider_id, |st| {
        // 先丢弃已过期的旧窗口,再写入本次观测。
        for w in [&mut st.requests, &mut st.tokens] {
            if w.reset_at.is_some_and(|r| r <= now) {
                w.remaining = None;
                w.reset_at = None;
            }
        }
        apply_window(&mut st.requests, req_rem, req_lim, req_reset);
        apply_window(&mut st.tokens, tok_rem, tok_lim, tok_reset);
        st.headers_at = Some(now);

        let mut until: Option<DateTime<Utc>> = None;
        let mut reasons = Vec::new();
        for (window, label) in [(&st.requests, "requests"), (&st.tokens, "tokens")] {
            if window.effective_remaining(now) == Some(0) {
                let r = window
                    .effective_reset(now)
                    .unwrap_or_else(|| now + Duration::seconds(EXHAUSTED_DEFAULT_SECS));
                until = Some(until.map_or(r, |prev| prev.max(r)));
                reasons.push(format!("上游 rate-limit {label} 余量为 0"));
            }
        }
        if let Some(until) = until {
            exhaustion = Some(Exhaustion {
                kind: CooldownKind::RateLimit,
                until: Some(until),
                reason: reasons.join("; "),
            });
        }
    });
    exhaustion
}

fn apply_window(
    window: &mut RateWindow,
    remaining: Option<u64>,
    limit: Option<u64>,
    reset_at: Option<DateTime<Utc>>,
) {
    if let Some(v) = remaining {
        window.remaining = Some(v);
    }
    if let Some(v) = limit {
        window.limit = Some(v);
    }
    if let Some(v) = reset_at {
        window.reset_at = Some(v);
    }
    // 只剩没有 reset 的旧 remaining 会被下一次观测覆盖;这里不额外清理。
}

// ---------- 账号额度快照 ----------

fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|value: &f64| value.is_finite())
}

/// 从错误/额度时间字符串解析(支持 RFC3339、epoch 秒/毫秒)。
fn parse_time_value(v: &Value) -> Option<DateTime<Utc>> {
    match v {
        Value::String(s) => {
            let s = s.trim();
            if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
                return Some(dt.with_timezone(&Utc));
            }
            let n = s.parse::<i64>().ok()?;
            epoch_to_utc(n)
        }
        Value::Number(n) => epoch_to_utc(n.as_i64()?),
        _ => None,
    }
}

fn epoch_to_utc(n: i64) -> Option<DateTime<Utc>> {
    if n > 1_000_000_000_000 {
        Utc.timestamp_millis_opt(n).single()
    } else if n > 1_000_000_000 {
        Utc.timestamp_opt(n, 0).single()
    } else {
        None
    }
}

/// 北京时间无时区文案(`2026-12-17 13:41:54`)→ UTC。
fn parse_beijing_text(v: &Value) -> Option<DateTime<Utc>> {
    let s = v.as_str()?.trim();
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(s, fmt)
            && let Some(offset) = FixedOffset::east_opt(8 * 3600)
            && let Some(dt) = naive.and_local_timezone(offset).single()
        {
            return Some(dt.with_timezone(&Utc));
        }
    }
    None
}

/// 根据渠道类型解析账号信息里的额度。解析不出返回 None(不覆盖旧快照)。
pub fn quota_from_payload(kind: &str, payload: &Value) -> Option<QuotaInfo> {
    if payload.get("revoked").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let now = Utc::now();
    let mk = |source: &str,
              remaining: Option<f64>,
              total: Option<f64>,
              unit: &str,
              reset_at: Option<DateTime<Utc>>|
     -> Option<QuotaInfo> {
        if remaining.is_none() && total.is_none() {
            return None;
        }
        let exhausted = remaining.is_some_and(|r| r <= 0.0);
        Some(QuotaInfo {
            source: source.to_string(),
            remaining,
            total,
            unit: unit.to_string(),
            reset_at,
            exhausted,
            updated_at: Some(now),
        })
    };
    match kind.trim() {
        "api-balance" => {
            let unit = payload["unit"].as_str()?;
            let mut quota = mk(
                "api-balance",
                payload.get("remaining").and_then(num),
                payload.get("total").and_then(num),
                unit,
                payload.get("reset_at").and_then(parse_time_value),
            )?;
            quota.exhausted |= payload["exhausted"] == true;
            Some(quota)
        }
        "zcode" => {
            // 分子、分母与重置时间必须来自同一个窗口。
            let subscription = payload
                .pointer("/quota/limits")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|l| {
                    let remaining = l.get("remaining").and_then(num)?;
                    // 新旧响应的 usage 分别可能是总额、已用。number 也可能是窗口长度，
                    // 只有与已用 + 剩余相符时才能作为总额（详情页同步此规则）。
                    let total = l
                        .get("usage")
                        .and_then(num)
                        .filter(|u| *u >= 0.0)
                        .map(|usage| {
                            let sum = usage + remaining;
                            if usage < remaining || l.get("number").and_then(num) == Some(sum) {
                                sum
                            } else {
                                usage
                            }
                        })
                        .filter(|t| *t > 0.0);
                    let reset = l
                        .get("nextResetTime")
                        .and_then(parse_time_value)
                        .filter(|r| *r > now);
                    let ratio = if remaining <= 0.0 {
                        0.0
                    } else {
                        total.map_or(1.0, |t| remaining / t)
                    };
                    Some((ratio, remaining, total, reset))
                })
                .min_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)))
                .and_then(|(_, remaining, total, reset)| {
                    mk("zcode", Some(remaining), total, "credits", reset)
                });
            subscription.or_else(|| {
                let balances = payload.pointer("/balance/balances")?.as_array()?;
                let (remaining, total) = balances
                    .iter()
                    .filter_map(|bucket| {
                        if bucket
                            .get("expires_at")
                            .and_then(parse_time_value)
                            .is_some_and(|at| at <= now)
                        {
                            return None;
                        }
                        let total = bucket
                            .get("total_units")
                            .and_then(num)
                            .filter(|n| *n > 0.0)?;
                        let remaining = bucket
                            .get("remaining_units")
                            .and_then(num)
                            .or_else(|| Some(total - bucket.get("used_units").and_then(num)?))?;
                        Some((remaining.clamp(0.0, total), total))
                    })
                    .fold(
                        (0.0, 0.0),
                        |(remaining, total), (next_remaining, next_total)| {
                            (remaining + next_remaining, total + next_total)
                        },
                    );
                if total <= 0.0 {
                    return None;
                }
                let mut quota = mk(
                    "zcode-reward",
                    Some(remaining),
                    Some(total),
                    "奖励 Token",
                    None,
                )?;
                // Rewards only apply to specific models, so they cannot gate the whole channel.
                quota.exhausted = false;
                Some(quota)
            })
        }
        "minimax-code" => {
            let remains = payload.pointer("/quota/model_remains")?.as_array()?;
            let mut min_pct: Option<(f64, Option<DateTime<Utc>>)> = None;
            for m in remains {
                let name = m.get("model_name").and_then(Value::as_str).unwrap_or("");
                if name == "video" {
                    continue;
                }
                for (prefix, end_key) in [
                    ("current_interval", "end_time"),
                    ("current_weekly", "weekly_end_time"),
                ] {
                    let field = |suffix: &str| m.get(format!("{prefix}_{suffix}")).and_then(num);
                    if field("status") == Some(3.0) {
                        continue;
                    }
                    let Some(pct) = field("remaining_percent")
                        .or_else(|| {
                            let total = field("total_count").filter(|t| *t > 0.0)?;
                            Some(field("usage_count")? / total * 100.0)
                        })
                        .map(|p| p.clamp(0.0, 100.0))
                    else {
                        continue;
                    };
                    let reset = m
                        .get(end_key)
                        .and_then(parse_time_value)
                        .filter(|r| *r > now);
                    match min_pct {
                        None => min_pct = Some((pct, reset)),
                        Some((p, r)) => {
                            if pct < p || (pct == p && r.is_none() && reset.is_some()) {
                                min_pct = Some((pct, reset));
                            }
                        }
                    }
                }
            }
            let (pct, reset_at) = min_pct?;
            let mut q = mk("minimax-code", Some(pct), Some(100.0), "%", reset_at)?;
            q.exhausted = pct <= 0.0;
            Some(q)
        }
        "workbuddy" => {
            let accounts = payload
                .pointer("/quota/Response/Data/Accounts")
                .and_then(Value::as_array)?;
            let mut remaining = 0.0;
            let mut total = 0.0;
            let mut reset_at: Option<DateTime<Utc>> = None;
            let mut any = false;
            for a in accounts {
                let rem = a
                    .get("CycleCapacityRemainPrecise")
                    .or_else(|| a.get("CapacityRemainPrecise"))
                    .and_then(num)
                    .or_else(|| a.get("CycleCapacityRemain").and_then(num));
                if let Some(r) = rem {
                    remaining += r;
                    any = true;
                }
                if let Some(size) = a
                    .get("CycleCapacitySizePrecise")
                    .or_else(|| a.get("CapacitySizePrecise"))
                    .and_then(num)
                    .or_else(|| a.get("CycleCapacitySize").and_then(num))
                {
                    total += size;
                }
                if let Some(end) = a.get("CycleEndTime").and_then(parse_beijing_text) {
                    reset_at = Some(match reset_at {
                        Some(prev) => prev.min(end),
                        None => end,
                    });
                }
            }
            if !any {
                return None;
            }
            let total = (total > 0.0).then_some(total);
            mk(
                "workbuddy",
                Some(remaining),
                total,
                "credits",
                reset_at.filter(|r| *r > now),
            )
        }
        "qoder" => {
            let q = payload.pointer("/quota/userQuota")?;
            let remaining = q.get("remaining").and_then(num);
            let total = q.get("total").and_then(num);
            let explicit = payload
                .pointer("/quota/isQuotaExceeded")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut out = mk("qoder", remaining, total, "credits", None)?;
            out.exhausted = explicit || remaining.is_some_and(|r| r <= 0.0);
            Some(out)
        }
        "kimi-code" => {
            let mut best: Option<(f64, Option<DateTime<Utc>>)> = None;
            for key in ["limit_5h", "limit_7d"] {
                let Some(entry) = payload.pointer(&format!("/usage/{key}")) else {
                    continue;
                };
                let Some(used) = entry.get("used_ratio").and_then(num) else {
                    continue;
                };
                let pct = ((1.0 - used).clamp(0.0, 1.0)) * 100.0;
                let reset = entry
                    .get("reset_time")
                    .and_then(parse_time_value)
                    .filter(|r| *r > now);
                match best {
                    None => best = Some((pct, reset)),
                    Some((p, _)) => {
                        if pct < p {
                            best = Some((pct, reset));
                        }
                    }
                }
            }
            let (pct, reset_at) = best?;
            let mut q = mk("kimi-code", Some(pct), Some(100.0), "%", reset_at)?;
            q.exhausted = pct <= 0.0;
            Some(q)
        }
        "grok-build" | "grok" => {
            let billing = payload.get("billing")?;
            let reset = billing
                .get("period_end")
                .and_then(parse_time_value)
                .filter(|r| *r > now);
            if let Some(pct) = billing.get("usage_percent").and_then(num) {
                let remaining = (100.0 - pct).clamp(0.0, 100.0);
                let mut q = mk("grok", Some(remaining), Some(100.0), "%", reset)?;
                q.exhausted = remaining <= 0.0;
                return Some(q);
            }
            let limit = billing.get("monthly_limit").and_then(num)?;
            let used = billing.get("used").and_then(num)?;
            let remaining = (limit - used).max(0.0);
            let mut q = mk("grok", Some(remaining), Some(limit), "credits", reset)?;
            q.exhausted = remaining <= 0.0;
            Some(q)
        }
        "minimax" => {
            // 通用 MiniMax API 渠道没有额度接口。
            let _ = payload;
            None
        }
        _ => None,
    }
}

/// 记录一次账号额度快照(来自已落库的账号信息)。
pub fn observe_account_info(provider_id: &str, kind: &str, payload: &Value) {
    let Some(quota) = quota_from_payload(kind, payload) else {
        return;
    };
    with_state(provider_id, |st| {
        st.quota = Some(quota);
    });
}

// 重读落库快照不能把旧额度标成刚刚获取，也不能覆盖刚完成的手动刷新。
pub fn restore_account_info(provider_id: &str, kind: &str, payload: &Value, fetched_at: &str) {
    let Some(mut quota) = quota_from_payload(kind, payload) else {
        return;
    };
    quota.updated_at = DateTime::parse_from_rfc3339(fetched_at)
        .ok()
        .map(|t| t.with_timezone(&Utc));
    with_state(provider_id, |st| {
        if st.quota.as_ref().and_then(|q| q.updated_at) <= quota.updated_at {
            st.quota = Some(quota);
        }
    });
}

/// 账号已解绑且无落库快照时，清除读取前的额度。同期完成的新刷新仍有效。
pub fn clear_account_quota_before(provider_id: &str, read_started_at: DateTime<Utc>) {
    with_state(provider_id, |state| {
        if state.quota.as_ref().and_then(|quota| quota.updated_at) <= Some(read_started_at) {
            state.quota = None;
        }
    });
}

// ---------- 用量聚合 ----------

/// 一次 DB 聚合的结果(per-provider)。
#[derive(Clone, Debug, Default)]
pub struct UsageRow {
    pub provider_id: String,
    pub tokens_10m: u64,
    pub tokens_1h: u64,
    pub tokens_today: u64,
    pub tokens_month: u64,
    pub requests_10m: u64,
}

pub fn sync_usage<'a>(ids: impl Iterator<Item = &'a str>, rows: Vec<UsageRow>, now: DateTime<Utc>) {
    // 聚合没有返回的渠道本月用量为零。整批发布，避免选路短暂读到清零的预算。
    let mut usage: HashMap<_, _> = rows
        .into_iter()
        .map(|r| {
            (
                r.provider_id,
                UsageInfo {
                    tokens_10m: r.tokens_10m,
                    tokens_1h: r.tokens_1h,
                    tokens_today: r.tokens_today,
                    tokens_month: r.tokens_month,
                    requests_10m: r.requests_10m,
                    updated_at: Some(now),
                },
            )
        })
        .collect();
    let mut map = states().lock().unwrap_or_else(|e| e.into_inner());
    for id in ids {
        let st = map.entry(id.to_owned()).or_default();
        if st.usage.updated_at.is_none_or(|last| last <= now) {
            st.usage = usage.remove(id).unwrap_or(UsageInfo {
                updated_at: Some(now),
                ..Default::default()
            });
        }
    }
}

// ---------- 选路评估 ----------

#[derive(Clone, Debug, Default)]
pub struct CapacityEval {
    /// 明确耗尽:渠道应被跳过,并建议冷却到该时间。
    pub exhausted_until: Option<DateTime<Utc>>,
    /// 低于 1 表示降权,1 表示正常。
    pub factor: f64,
    /// 最紧的剩余比例(0..=1)。
    pub remaining_ratio: Option<f64>,
    /// 预计耗尽秒数(仅 token 口径可算时)。
    pub eta_secs: Option<u64>,
    pub reason: Option<String>,
}

fn next_utc_day(now: DateTime<Utc>) -> DateTime<Utc> {
    let date = now.date_naive().succ_opt().unwrap_or(now.date_naive());
    Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0).unwrap_or_default())
}

fn next_utc_month(now: DateTime<Utc>) -> DateTime<Utc> {
    let (y, m) = (now.year(), now.month());
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    Utc.with_ymd_and_hms(ny, nm, 1, 0, 0, 0)
        .single()
        .unwrap_or(now)
}

/// 纯函数评估:便于单测。
pub fn evaluate_state(
    st: &ChannelState,
    daily_budget: i64,
    monthly_budget: i64,
    now: DateTime<Utc>,
) -> CapacityEval {
    let mut exhausted: Option<(DateTime<Utc>, String)> = None;
    let mut consider_exhaust = |until: DateTime<Utc>, reason: String| {
        exhausted = Some(match exhausted.take() {
            Some((prev, prev_reason)) if prev >= until => (prev, prev_reason),
            _ => (until, reason),
        });
    };

    for (window, label) in [
        (&st.requests, "rate-limit requests"),
        (&st.tokens, "rate-limit tokens"),
    ] {
        if window.effective_remaining(now) == Some(0) {
            let until = window
                .effective_reset(now)
                .unwrap_or_else(|| now + Duration::seconds(EXHAUSTED_DEFAULT_SECS));
            consider_exhaust(until, format!("上游 {label} 余量为 0"));
        }
    }
    if let Some(q) = &st.quota
        && q.source != "zcode-reward"
    {
        let empty = q.exhausted || q.remaining.is_some_and(|r| r <= 0.0);
        if empty {
            let until = q
                .reset_at
                .filter(|r| *r > now)
                .unwrap_or_else(|| now + Duration::seconds(300));
            consider_exhaust(until, format!("{} 额度已用尽", q.source));
        }
    }
    // 预算耗尽:冷却到日/月边界。
    if daily_budget > 0 && st.usage.tokens_today >= daily_budget as u64 {
        consider_exhaust(next_utc_day(now), "每日 Token 预算已用尽".to_string());
    }
    if monthly_budget > 0 && st.usage.tokens_month >= monthly_budget as u64 {
        consider_exhaust(next_utc_month(now), "每月 Token 预算已用尽".to_string());
    }

    // 软指标:最紧余量比例 + token 消耗 ETA。
    let mut ratios: Vec<f64> = Vec::new();
    for (window, label) in [(&st.requests, "requests"), (&st.tokens, "tokens")] {
        if let (Some(rem), Some(limit)) = (window.effective_remaining(now), window.limit)
            && limit > 0
        {
            let r = rem as f64 / limit as f64;
            ratios.push(r);
            let _ = label;
        }
    }
    if let Some(q) = &st.quota
        && q.source != "zcode-reward"
        && let (Some(rem), Some(total)) = (q.remaining, q.total)
        && total > 0.0
    {
        ratios.push((rem / total).clamp(0.0, 1.0));
    }
    if daily_budget > 0 {
        let rem = (daily_budget as u64).saturating_sub(st.usage.tokens_today);
        ratios.push(rem as f64 / daily_budget as f64);
    }
    if monthly_budget > 0 {
        let rem = (monthly_budget as u64).saturating_sub(st.usage.tokens_month);
        ratios.push(rem as f64 / monthly_budget as f64);
    }
    let remaining_ratio = ratios.iter().cloned().reduce(f64::min);

    // ETA:只对 token 口径(rate-limit tokens 或 Token 预算)有意义。
    let burn_per_sec = (st.usage.tokens_10m as f64 / 600.0).max(st.usage.tokens_1h as f64 / 3600.0);
    let mut eta_secs: Option<u64> = None;
    if burn_per_sec > 0.0 {
        let mut candidates: Vec<f64> = Vec::new();
        if let Some(rem) = st.tokens.effective_remaining(now) {
            candidates.push(rem as f64);
        }
        if daily_budget > 0 {
            candidates.push((daily_budget as u64).saturating_sub(st.usage.tokens_today) as f64);
        }
        if monthly_budget > 0 {
            candidates.push((monthly_budget as u64).saturating_sub(st.usage.tokens_month) as f64);
        }
        // 账号额度单位是 credits/% 时无法换算成 tokens,不参与 ETA。
        if let Some(rem) = candidates.into_iter().reduce(f64::min) {
            eta_secs = Some((rem / burn_per_sec).max(0.0).round() as u64);
        }
    }

    let mut factor = 1.0_f64;
    if let Some(r) = remaining_ratio {
        factor = factor.min(if r < 0.05 {
            0.1
        } else if r < LOW_RATIO {
            0.35
        } else if r < 0.3 {
            0.75
        } else {
            1.0
        });
    }
    if let Some(eta) = eta_secs {
        factor = factor.min(if eta < 120 {
            0.1
        } else if eta < LOW_ETA_SECS {
            0.4
        } else if eta < LOW_ETA_SECS * 3 {
            0.8
        } else {
            1.0
        });
    }

    let (exhausted_until, reason) = match exhausted {
        Some((until, reason)) => (Some(until), Some(reason)),
        None => (None, None),
    };
    CapacityEval {
        exhausted_until,
        factor,
        remaining_ratio,
        eta_secs,
        reason,
    }
}

/// 当前渠道的容量评估(读进程内状态;不访问网络/数据库)。
pub fn evaluate(provider: &Provider, now: DateTime<Utc>) -> CapacityEval {
    let st = snapshot_state(&provider.id);
    evaluate_state(
        &st,
        provider.daily_token_budget,
        provider.monthly_token_budget,
        now,
    )
}

/// 管理端查看:渠道容量快照(JSON,手写管理路由消费)。
pub fn view(provider: &Provider) -> Value {
    let st = snapshot_state(&provider.id);
    let now = Utc::now();
    let eval = evaluate_state(
        &st,
        provider.daily_token_budget,
        provider.monthly_token_budget,
        now,
    );
    let rate = |w: &RateWindow, now: DateTime<Utc>| {
        json!({
            "remaining": w.effective_remaining(now),
            "limit": w.limit,
            "reset_at": w.effective_reset(now).map(|r| r.to_rfc3339()),
        })
    };
    let quota = st.quota.as_ref().map(|q| {
        json!({
            "source": q.source,
            "remaining": q.remaining,
            "total": q.total,
            "unit": q.unit,
            "reset_at": q.reset_at.filter(|r| *r > now).map(|r| r.to_rfc3339()),
            "exhausted": q.exhausted,
            "updated_at": q.updated_at.map(|t| t.to_rfc3339()),
        })
    });
    let burn_per_min = (st.usage.tokens_10m as f64 / 10.0)
        .max(st.usage.tokens_1h as f64 / 60.0)
        .round();
    json!({
        "provider_id": provider.id,
        "name": provider.name,
        "channel_kind": provider.channel_kind,
        "is_active": provider.is_active,
        "health_status": provider.health_status,
        "cooldown_until": provider.cooldown_until,
        "cooldown_kind": provider.cooldown_kind,
        "credit_balance": provider.credit_balance,
        "credit_blocked": super::selector::credit_exhausted(provider),
        "breaker_open": super::breaker::is_skipped(&provider.id),
        "daily_token_budget": provider.daily_token_budget,
        "monthly_token_budget": provider.monthly_token_budget,
        "used_today": st.usage.tokens_today,
        "used_month": st.usage.tokens_month,
        "tokens_10m": st.usage.tokens_10m,
        "tokens_1h": st.usage.tokens_1h,
        "requests_10m": st.usage.requests_10m,
        "burn_tokens_per_min": burn_per_min,
        "rate_limit": {
            "requests": rate(&st.requests, now),
            "tokens": rate(&st.tokens, now),
            "updated_at": st.headers_at.map(|t| t.to_rfc3339()),
        },
        "quota": quota,
        "remaining_ratio": eval.remaining_ratio,
        "eta_secs": eval.eta_secs,
        "factor": eval.factor,
        "exhausted_until": eval.exhausted_until.map(|t| t.to_rfc3339()),
        "exhausted_reason": eval.reason,
        "usage_updated_at": st.usage.updated_at.map(|t| t.to_rfc3339()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn duration_strings_parse() {
        assert_eq!(parse_duration_secs("1s"), Some(1.0));
        assert_eq!(parse_duration_secs("6m0s"), Some(360.0));
        assert_eq!(parse_duration_secs("1h2m3s"), Some(3723.0));
        assert_eq!(parse_duration_secs("1.5s"), Some(1.5));
        assert_eq!(parse_duration_secs("500ms"), Some(0.5));
        assert_eq!(parse_duration_secs(""), None);
        assert_eq!(parse_duration_secs("abc"), None);
    }

    #[test]
    fn reset_header_values_parse() {
        let now = Utc::now();
        let d = parse_reset_at("6m0s", now).unwrap();
        assert!((d - now).num_seconds() - 360 <= 2);
        let d = parse_reset_at("42", now).unwrap();
        assert!((d - now).num_seconds() - 42 <= 2);
        let epoch = (now + Duration::seconds(90)).timestamp();
        let d = parse_reset_at(&epoch.to_string(), now).unwrap();
        assert!((d - now).num_seconds() - 90 <= 2);
        let iso = (now + Duration::seconds(60)).to_rfc3339();
        assert!(parse_reset_at(&iso, now).is_some());
        assert!(parse_reset_at("not-a-reset", now).is_none());
    }

    #[test]
    fn header_exhaustion_marks_channel() {
        let mut h = HeaderMap::new();
        h.insert("x-ratelimit-remaining-requests", "0".parse().unwrap());
        h.insert("x-ratelimit-limit-requests", "100".parse().unwrap());
        h.insert("x-ratelimit-reset-requests", "6m0s".parse().unwrap());
        let ex = observe_headers("test-cap-headers", &h).expect("should be exhausted");
        assert_eq!(ex.kind, CooldownKind::RateLimit);
        let until = ex.until.unwrap();
        assert!((until - Utc::now()).num_seconds() - 360 <= 3);
        let mut h2 = HeaderMap::new();
        h2.insert("x-ratelimit-remaining-requests", "99".parse().unwrap());
        h2.insert("x-ratelimit-limit-requests", "100".parse().unwrap());
        h2.insert("x-ratelimit-reset-requests", "6m0s".parse().unwrap());
        assert!(observe_headers("test-cap-headers", &h2).is_none());
        clear("test-cap-headers");
    }

    #[test]
    fn zcode_quota_picks_tightest_window() {
        let payload = json!({"quota": {"limits": [
            {"remaining": 2000, "usage": 2000, "unit": 3, "number": 5},
            {"remaining": 5026, "usage": 10000, "nextResetTime": 1797512347983i64}
        ]}});
        let q = quota_from_payload("zcode", &payload).unwrap();
        // 两个窗口取剩余比例更紧的(5026/10000)而不是绝对值更小的 2000/2000。
        assert_eq!(q.remaining, Some(5026.0));
        assert_eq!(q.total, Some(10000.0));
        assert_eq!(q.source, "zcode");
        assert!(!q.exhausted);
        let legacy = json!({"quota":{"limits":[
            {"remaining":90,"usage":30,"number":120,"percentage":25},
            {"remaining":40,"usage":80,"number":120,"percentage":66}
        ]}});
        let q = quota_from_payload("zcode", &legacy).unwrap();
        assert_eq!((q.remaining, q.total), (Some(40.0), Some(120.0)));
        let payload = json!({"quota":{"limits":[
            {"remaining":50,"usage":200},
            {"remaining":800,"usage":1000,"nextResetTime":4102444800000i64}
        ]}});
        let q = quota_from_payload("zcode", &payload).unwrap();
        assert_eq!(
            (q.remaining, q.total, q.reset_at),
            (Some(50.0), Some(200.0), None)
        );
    }

    #[test]
    fn subscription_quota_windows() {
        let kimi = json!({"usage": {"limit_5h": {"used_ratio": 0.2, "reset_time": "2030-01-01T00:00:00Z"}, "limit_7d": {"used_ratio": 0.9, "reset_time": "2030-01-02T00:00:00Z"}}});
        let q = quota_from_payload("kimi-code", &kimi).unwrap();
        assert!(q.remaining.unwrap() < 11.0 && q.remaining.unwrap() > 9.0);
        let mm = json!({"quota": {"model_remains": [
            {"model_name": "general", "current_interval_remaining_percent": 51, "current_weekly_remaining_percent": 100, "end_time": 1797404400000i64, "weekly_end_time": 1797782400000i64},
            {"model_name": "video", "current_interval_remaining_percent": 0, "current_weekly_remaining_percent": 0}
        ]}});
        let q = quota_from_payload("minimax-code", &mm).unwrap();
        assert_eq!(q.remaining, Some(51.0));
        let mm = json!({"quota":{"model_remains":[{"current_interval_remaining_percent":0,"current_interval_status":3,"current_weekly_total_count":80,"current_weekly_usage_count":20}]}});
        assert_eq!(
            quota_from_payload("minimax-code", &mm).unwrap().remaining,
            Some(25.0)
        );
        let grok = json!({"billing":{"usage_percent":32}});
        assert_eq!(
            quota_from_payload("grok-build", &grok).unwrap().remaining,
            Some(68.0)
        );
        let wb = json!({"quota": {"Response": {"Data": {"Accounts": [
            {"CycleCapacityRemainPrecise": "0.68", "CycleCapacitySizePrecise": "5", "CycleEndTime": "2030-01-01 00:00:00"},
            {"CycleCapacityRemainPrecise": "1.5", "CycleCapacitySizePrecise": "10"}
        ]}}}});
        let q = quota_from_payload("workbuddy", &wb).unwrap();
        assert!((q.remaining.unwrap() - 2.18).abs() < 1e-9);
        assert!((q.total.unwrap() - 15.0).abs() < 1e-9);
        let qd = json!({"quota": {"isQuotaExceeded": true, "userQuota": {"remaining": 0.0, "total": 500.0}}});
        let q = quota_from_payload("qoder", &qd).unwrap();
        assert!(q.exhausted);
        assert_eq!(q.total, Some(500.0));
    }

    #[test]
    fn evaluate_budgets_and_soft_deprioritize() {
        let now = Utc::now();
        let mut st = ChannelState::default();
        st.usage.tokens_today = 1000;
        st.usage.tokens_month = 1000;
        let ev = evaluate_state(&st, 1000, 0, now);
        assert!(ev.exhausted_until.is_some(), "日预算用尽应硬跳过");
        assert!(ev.exhausted_until.unwrap() > now);
        let ev = evaluate_state(&st, 10000, 0, now);
        assert!(ev.exhausted_until.is_none());
        assert!(ev.remaining_ratio.unwrap() < 0.95);

        // rate-limit 剩余低 → 降权
        st.requests = RateWindow {
            remaining: Some(5),
            limit: Some(100),
            reset_at: Some(now + Duration::seconds(120)),
        };
        let ev = evaluate_state(&st, 0, 0, now);
        assert!(ev.factor < 1.0);
        assert!(ev.remaining_ratio.unwrap() < LOW_RATIO);

        // 预算耗尽后的重置边界在明天 UTC 零点
        let day = next_utc_day(now);
        assert!(day > now);
        assert_eq!(
            day.time(),
            chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap()
        );
        assert!(next_utc_month(now) > now);
    }

    #[test]
    fn evaluate_quota_exhaustion_uses_reset() {
        let now = Utc::now();
        let reset = now + Duration::seconds(1200);
        let st = ChannelState {
            quota: Some(QuotaInfo {
                source: "zcode".into(),
                remaining: Some(0.0),
                total: Some(10000.0),
                unit: "credits".into(),
                reset_at: Some(reset),
                exhausted: true,
                updated_at: Some(now),
            }),
            ..Default::default()
        };
        let ev = evaluate_state(&st, 0, 0, now);
        assert_eq!(ev.exhausted_until, Some(reset));
    }
}
