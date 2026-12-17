//! 渠道冷却(限流 / 额度不足):发现上游明确表示「暂时不能再用」时,
//! 让该渠道在一段时间内退出选路,到期自动恢复。
//!
//! 与熔断/自动禁用的区别:
//! * 不修改 `is_active`,管理端手动启停语义不受影响;
//! * 不计 `consecutive_failures`、不触发自动禁用(限流/额度不足不代表
//!   渠道坏,429/额度类 403 此前还会把 OAuth 渠道误判成凭证失效);
//! * 冷却状态落库(重启后仍生效),并镜像到拓扑快照(下一请求立即生效);
//! * 到期后选路自动重新考虑该渠道,不需要人工启用。

use axum::http::HeaderMap;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::Value;
use tracing::{info, warn};

use crate::AppState;
use crate::channel::registry;
use crate::models::Provider;

/// 冷却的最长时长(秒):上游给出的 Retry-After 再大也不无限停用。
pub const MAX_COOLDOWN_SECS: u64 = 86_400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CooldownKind {
    /// 上游限流(429 且不是额度类):短冷却,默认 5 分钟。
    RateLimit,
    /// 额度/余额不足(429 quota、402、额度类 403):默认 10 分钟。
    Quota,
}

impl CooldownKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RateLimit => "rate_limit",
            Self::Quota => "quota",
        }
    }
}

/// 从上游状态码 + 错误体判断是否是「限流 / 额度不足」。
///
/// * 429 默认按限流;错误体明确是额度不足时归为 quota;
/// * 402 Payment Required 一律是额度问题;
/// * 403 只有错误体明确说额度/余额不足时才归为 quota(其余 403 仍是
///   凭证失败,继续走原有「立即禁用 + 换渠道」路径)。
pub fn classify(status: u16, body: &Value) -> Option<CooldownKind> {
    match status {
        429 => {
            if body_mentions_quota(body) {
                Some(CooldownKind::Quota)
            } else {
                Some(CooldownKind::RateLimit)
            }
        }
        402 => Some(CooldownKind::Quota),
        403 if body_mentions_quota(body) => Some(CooldownKind::Quota),
        _ => None,
    }
}

fn body_mentions_quota(body: &Value) -> bool {
    let text = body.to_string().to_lowercase();
    const MARKERS: &[&str] = &[
        "insufficient_quota",
        "quota_exceeded",
        "quota exceeded",
        "exceeded your current quota",
        "insufficient balance",
        "balance is insufficient",
        "insufficient credit",
        "credit balance",
        "billing_hard_limit",
        "quota exhausted",
        "usage limit",
        "usage_limit",
        "余额不足",
        "额度不足",
        "额度已用尽",
        "额度用尽",
        "使用上限",
        "限额将在",
        "欠费",
    ];
    MARKERS.iter().any(|m| text.contains(m))
}

/// 从错误体里解析「限额将在 ... 重置」这类明确的重置时间。
///
/// 目前覆盖:
/// * ZCode 的 `[1308][已达到 5 小时的使用上限。您的限额将在 2026-12-16 13:37:54 重置。]`
///   ——上游给的是无时区的北京时间,按 UTC+8 解释(已过期则忽略)。
/// * 任何字段里的 RFC3339 时间(如 `next_reset_at`、`reset_time`)。
///
/// 返回的时间若已过期则忽略;只在错误体确实像额度/限流错误时调用。
pub fn reset_at_from_body(body: &Value, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let text = body.to_string();
    // 1) 中文「限额将在 YYYY-MM-DD HH:MM:SS 重置」或同一文案里的日期时间。
    let needles = ["限额将在", "重置时间", "重置"];
    for needle in needles {
        let Some(pos) = text.find(needle) else {
            continue;
        };
        let tail = &text[pos + needle.len()..];
        if let Some(dt) = first_naive_datetime(tail)
            && let Some(at) = beijing_or_utc(dt, now)
        {
            return Some(at);
        }
    }
    // 2) RFC3339 字符串(递归找,错误体一般很小)。
    fn walk(v: &Value, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match v {
            Value::String(s) => DateTime::parse_from_rfc3339(s.trim())
                .ok()
                .map(|d| d.with_timezone(&Utc))
                .filter(|d| *d > now),
            Value::Array(items) => items.iter().find_map(|i| walk(i, now)),
            Value::Object(map) => map.values().find_map(|i| walk(i, now)),
            _ => None,
        }
    }
    walk(body, now)
}

/// 从文本里找第一个 `YYYY-MM-DD[ T]HH:MM:SS` 形式的无时区时间。
fn first_naive_datetime(text: &str) -> Option<chrono::NaiveDateTime> {
    let bytes = text.as_bytes();
    let is_digit = |b: u8| b.is_ascii_digit();
    for start in 0..bytes.len().saturating_sub(18) {
        let b = &bytes[start..start + 19];
        let ok = b[0..4].iter().all(|c| is_digit(*c))
            && b[4] == b'-'
            && b[5..7].iter().all(|c| is_digit(*c))
            && b[7] == b'-'
            && b[8..10].iter().all(|c| is_digit(*c))
            && (b[10] == b' ' || b[10] == b'T')
            && b[11..13].iter().all(|c| is_digit(*c))
            && b[13] == b':'
            && b[14..16].iter().all(|c| is_digit(*c))
            && b[16] == b':'
            && b[17..19].iter().all(|c| is_digit(*c));
        if ok
            && let Ok(found) = std::str::from_utf8(&bytes[start..start + 19])
            && let Ok(dt) = chrono::NaiveDateTime::parse_from_str(found, "%Y-%m-%d %H:%M:%S")
        {
            return Some(dt);
        }
    }
    None
}

/// 中文上游文案里的无时区时间按北京时间(UTC+8)解释;过期则忽略。
/// 不尝试 UTC 解释:一条「已经过去 1 分钟」的北京时间若被当成 UTC,
/// 会变成 8 小时后的未来时间,把短冷却误拉长成 8 小时。
fn beijing_or_utc(naive: chrono::NaiveDateTime, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let beijing = chrono::FixedOffset::east_opt(8 * 3600)?;
    let at = naive
        .and_local_timezone(beijing)
        .single()
        .map(|d| d.with_timezone(&Utc))?;
    (at > now).then_some(at)
}

/// 解析上游 `Retry-After`(秒数或 HTTP 日期),返回等待秒数。
pub fn retry_after_secs(headers: &HeaderMap) -> Option<u64> {
    let raw = headers.get("retry-after")?.to_str().ok()?.trim();
    if let Ok(secs) = raw.parse::<i64>() {
        return u64::try_from(secs).ok();
    }
    let at = DateTime::parse_from_rfc2822(raw).ok()?;
    let secs = (at.with_timezone(&Utc) - Utc::now()).num_seconds();
    u64::try_from(secs).ok()
}

/// 最终冷却秒数:Retry-After(>0)优先 → 渠道覆盖 → 全局默认,统一夹到
/// 1..=MAX_COOLDOWN_SECS。
pub fn effective_secs(
    kind: CooldownKind,
    provider: &Provider,
    rate_limit_default: u64,
    quota_default: u64,
    retry_after: Option<u64>,
) -> u64 {
    if let Some(secs) = retry_after.filter(|s| *s > 0) {
        return secs.clamp(1, MAX_COOLDOWN_SECS);
    }
    let override_secs = match kind {
        CooldownKind::RateLimit => provider.rate_limit_cooldown_secs,
        CooldownKind::Quota => provider.quota_cooldown_secs,
    };
    let default_secs = match kind {
        CooldownKind::RateLimit => rate_limit_default,
        CooldownKind::Quota => quota_default,
    };
    let secs = if override_secs > 0 {
        override_secs as u64
    } else {
        default_secs
    };
    secs.clamp(1, MAX_COOLDOWN_SECS)
}

/// 渠道当前是否在冷却窗口内。到期即恢复可选(自动恢复)。
pub fn is_active(provider: &Provider) -> bool {
    provider
        .cooldown_until
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .is_some_and(|until| until.with_timezone(&Utc) > Utc::now())
}

/// 记录一次冷却:立即镜像到拓扑快照,落库在后台任务完成。
/// 调用方负责决定是否还要记 EMA/请求日志;这里只处理冷却状态。
pub fn spawn_apply(
    state: &AppState,
    provider: &Provider,
    kind: CooldownKind,
    retry_after: Option<u64>,
    reason: String,
) {
    let secs = effective_secs(
        kind,
        provider,
        state.config.rate_limit_cooldown_secs,
        state.config.quota_cooldown_secs,
        retry_after,
    );
    let until = Utc::now() + Duration::seconds(secs as i64);
    spawn_apply_until(state, provider, kind, until, reason);
}

/// 只知道 provider_id 的冷却入口(流式排队收尾等拿不到 Provider 引用的
/// 路径):从当前拓扑快照取渠道的冷却覆盖值,快照里已没有时按全局默认。
pub fn spawn_apply_by_id(
    state: &AppState,
    provider_id: &str,
    kind: CooldownKind,
    retry_after: Option<u64>,
    reason: String,
) {
    if let Some(provider) = registry::shared().cached().provider(provider_id) {
        spawn_apply(state, &provider, kind, retry_after, reason);
    } else {
        // 渠道刚被删/快照未重建:只落库冷却,不需要名字用于日志。
        spawn_apply_fallback(state, provider_id, kind, retry_after, reason);
    }
}

fn spawn_apply_fallback(
    state: &AppState,
    provider_id: &str,
    kind: CooldownKind,
    retry_after: Option<u64>,
    reason: String,
) {
    let default_secs = match kind {
        CooldownKind::RateLimit => state.config.rate_limit_cooldown_secs,
        CooldownKind::Quota => state.config.quota_cooldown_secs,
    };
    let secs = retry_after
        .filter(|s| *s > 0)
        .unwrap_or(default_secs)
        .clamp(1, MAX_COOLDOWN_SECS);
    let until = Utc::now() + Duration::seconds(secs as i64);
    let until_str = until.to_rfc3339_opts(SecondsFormat::Millis, true);
    let kind_str = kind.as_str();
    registry::shared().cached().set_cooldown(
        provider_id,
        Some(until_str.clone()),
        kind_str,
        &reason,
    );
    info!(
        "Channel {provider_id} entered cooldown: kind={} until={} ({}s) reason={}",
        kind_str, until_str, secs, reason
    );
    let store = state.store.clone();
    let provider_id = provider_id.to_string();
    let kind_owned = kind_str.to_string();
    tokio::spawn(async move {
        if let Err(e) = store
            .channels
            .set_provider_cooldown(&provider_id, &kind_owned, until, &reason)
            .await
        {
            warn!("persist cooldown failed for provider {provider_id}: {e}");
        }
    });
}

/// 按明确的到期时间记录冷却(上游给出了 reset 时间时用)。到期时间夹在
/// 「现在」与「现在 + MAX_COOLDOWN_SECS」之间;已过期则忽略。
pub fn spawn_apply_until(
    state: &AppState,
    provider: &Provider,
    kind: CooldownKind,
    until: DateTime<Utc>,
    reason: String,
) {
    let now = Utc::now();
    let cap = now + Duration::seconds(MAX_COOLDOWN_SECS as i64);
    let until = until.min(cap);
    if until <= now {
        return;
    }
    let secs = (until - now).num_seconds().max(1);
    let until_str = until.to_rfc3339_opts(SecondsFormat::Millis, true);
    let kind_str = kind.as_str();
    // 下一请求立即跳过(不等后台落库/快照重建)。
    registry::shared().cached().set_cooldown(
        &provider.id,
        Some(until_str.clone()),
        kind_str,
        &reason,
    );
    info!(
        "Channel {} ({}) entered cooldown: kind={} until={} ({}s) reason={}",
        provider.name, provider.id, kind_str, until_str, secs, reason
    );
    let store = state.store.clone();
    let provider_id = provider.id.clone();
    let kind_owned = kind_str.to_string();
    tokio::spawn(async move {
        if let Err(e) = store
            .channels
            .set_provider_cooldown(&provider_id, &kind_owned, until, &reason)
            .await
        {
            warn!("persist cooldown failed for provider {provider_id}: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn provider(rate: i32, quota: i32) -> Provider {
        Provider {
            id: "p".into(),
            name: "p".into(),
            provider_type: "openai".into(),
            openai_base_url: "http://x".into(),
            anthropic_base_url: String::new(),
            api_key: "k".into(),
            key_decrypt_failed: false,
            models: "[]".into(),
            priority: 0,
            weight: 1.0,
            is_active: true,
            health_status: "healthy".into(),
            latency_ms: 0.0,
            error_rate: 0.0,
            last_health_check: None,
            max_retries: 3,
            timeout_secs: 120,
            proxy_url: String::new(),
            model_mapping: String::new(),
            consecutive_failures: 0,
            disabled_reason: String::new(),
            protocols: String::new(),
            default_protocol: String::new(),
            note: String::new(),
            website_url: String::new(),
            channel_kind: String::new(),
            balance_url: String::new(),
            credit_balance: None,
            cooldown_until: None,
            cooldown_kind: String::new(),
            cooldown_reason: String::new(),
            rate_limit_cooldown_secs: rate,
            quota_cooldown_secs: quota,
            daily_token_budget: 0,
            monthly_token_budget: 0,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn classify_rate_limit_vs_quota() {
        assert_eq!(classify(429, &json!({})), Some(CooldownKind::RateLimit));
        assert_eq!(
            classify(
                429,
                &json!({"error": {"type": "insufficient_quota", "message": "quota exceeded"}})
            ),
            Some(CooldownKind::Quota)
        );
        assert_eq!(classify(402, &json!({})), Some(CooldownKind::Quota));
        assert_eq!(
            classify(403, &json!({"error": {"message": "余额不足"}})),
            Some(CooldownKind::Quota)
        );
        assert_eq!(
            classify(403, &json!({"error": {"message": "forbidden"}})),
            None
        );
        assert_eq!(classify(500, &json!({})), None);
    }

    #[test]
    fn zcode_reset_time_in_body_is_parsed_as_beijing() {
        let now = Utc::now();
        let target = now + Duration::seconds(7200);
        let bj = target
            .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        let body = json!({
            "error": {"message": format!("[1308][已达到 5 小时的使用上限。您的限额将在 {bj} 重置。]")}
        });
        assert_eq!(classify(429, &body), Some(CooldownKind::Quota));
        let parsed = reset_at_from_body(&body, now).expect("应解析出重置时间");
        assert!((parsed - target).num_seconds().abs() <= 2);
        // 过期的重置时间忽略。
        let past = (now - Duration::seconds(60))
            .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        let body = json!({"error": {"message": format!("限额将在 {past} 重置")}});
        assert_eq!(reset_at_from_body(&body, now), None);
        // 不含时间时不误报。
        assert_eq!(
            reset_at_from_body(&json!({"error": {"message": "rate limited"}}), now),
            None
        );
    }

    #[test]
    fn effective_seconds_prefers_retry_after_then_override_then_default() {
        let p = provider(0, 0);
        assert_eq!(
            effective_secs(CooldownKind::RateLimit, &p, 300, 600, Some(42)),
            42
        );
        assert_eq!(
            effective_secs(CooldownKind::RateLimit, &p, 300, 600, None),
            300
        );
        assert_eq!(effective_secs(CooldownKind::Quota, &p, 300, 600, None), 600);
        let p = provider(90, 1200);
        assert_eq!(
            effective_secs(CooldownKind::RateLimit, &p, 300, 600, None),
            90
        );
        assert_eq!(
            effective_secs(CooldownKind::Quota, &p, 300, 600, Some(0)),
            1200
        );
        // 超长 Retry-After 被夹到上限
        assert_eq!(
            effective_secs(CooldownKind::RateLimit, &p, 300, 600, Some(10_000_000)),
            MAX_COOLDOWN_SECS
        );
    }

    #[test]
    fn retry_after_header_seconds_and_http_date() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", "75".parse().unwrap());
        assert_eq!(retry_after_secs(&headers), Some(75));
        headers.insert(
            "retry-after",
            "Sun, 06 Nov 1994 08:49:37 GMT".parse().unwrap(),
        );
        assert_eq!(retry_after_secs(&headers), None);
        let future = (Utc::now() + Duration::seconds(30)).to_rfc2822();
        headers.insert("retry-after", future.parse().unwrap());
        assert!((25..=31).contains(&retry_after_secs(&headers).unwrap()));
    }

    #[test]
    fn cooldown_active_until_parsed_time() {
        let mut p = provider(0, 0);
        assert!(!is_active(&p));
        p.cooldown_until = Some((Utc::now() - Duration::seconds(1)).to_rfc3339());
        assert!(!is_active(&p), "到期自动恢复");
        p.cooldown_until = Some((Utc::now() + Duration::seconds(60)).to_rfc3339());
        assert!(is_active(&p));
        p.cooldown_until = Some("not-a-time".into());
        assert!(!is_active(&p));
    }
}
