//! 容量状态的后台刷新:
//! * 用量(rolling / 今日 / 本月)从 `request_logs` 聚合后写入容量状态;
//! * 已落库的账号额度快照解析进容量状态;
//! * 预算/额度/rate-limit 明确耗尽时给渠道写入冷却(直到 reset 时间);
//! * 定时刷新订阅渠道的上游账号额度快照(默认 300s,可调)。
//!
//! 只读 DB + 轻量上游额度查询,不参与请求热路径。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, TimeZone, Utc};
use tokio::sync::Notify;
use tracing::{info, warn};

use crate::AppState;
use crate::channel::{capacity, cooldown};
use crate::models::Provider;

/// Activity completions share the same refresh worker as periodic reads.
#[derive(Default)]
pub struct RefreshRequests {
    pending: Mutex<HashSet<String>>,
    wake: Notify,
    locks: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

impl RefreshRequests {
    pub(crate) fn request(&self, id: &str) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_owned());
        self.wake.notify_one();
    }

    /// A manually requested snapshot and the worker must publish in fetch order.
    pub(crate) async fn lock(&self, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
            locks.retain(|_, lock| lock.strong_count() != 0);
            if let Some(lock) = locks.get(id).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                locks.insert(id.to_owned(), Arc::downgrade(&lock));
                lock
            }
        };
        lock.lock_owned().await
    }

    fn drain(&self) -> HashSet<String> {
        std::mem::take(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn requeue(&self, ids: HashSet<String>) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(ids);
    }
}

fn env_secs(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(default)
}

fn env_secs_opt(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
}

/// 账号信息自动刷新:每渠道基础间隔(秒)。新变量优先,旧 `AIKUN_QUOTA_REFRESH_SECS`
/// 仍兼容;默认 5 分钟。
fn account_refresh_base_secs() -> u64 {
    env_secs_opt("AIKUN_ACCOUNT_INFO_REFRESH_SECS")
        .or_else(|| env_secs_opt("AIKUN_QUOTA_REFRESH_SECS"))
        .unwrap_or(300)
}

/// 两次上游账号信息刷新之间的全局最小间隔(毫秒);默认 1.5 秒。
fn account_refresh_min_gap_ms() -> u64 {
    std::env::var("AIKUN_ACCOUNT_INFO_MIN_GAP_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(1500)
}

/// 启动两个后台循环:容量用量/快照同步 + 账号信息限速自动刷新。
pub fn spawn(state: AppState, admin: aikun_admin::AdminService) {
    let usage_secs = env_secs("AIKUN_CAPACITY_USAGE_REFRESH_SECS", 30);
    let base_secs = account_refresh_base_secs();
    let min_gap_ms = account_refresh_min_gap_ms();
    let st = state.clone();
    tokio::spawn(async move {
        usage_loop(st, usage_secs).await;
    });
    tokio::spawn(async move {
        account_refresh_loop(state, admin, base_secs, min_gap_ms).await;
    });
}

async fn sleep_or_shutdown(state: &AppState, secs: u64) {
    sleep_duration_or_shutdown(state, Duration::from_secs(secs)).await;
}

async fn sleep_duration_or_shutdown(state: &AppState, dur: Duration) {
    let _ = tokio::time::timeout(dur, state.shutdown.cancelled()).await;
}

async fn usage_loop(state: AppState, secs: u64) {
    loop {
        if state.shutdown.is_cancelled() {
            break;
        }
        if let Err(e) = sync_once(&state).await {
            warn!("capacity sync failed: {e}");
        }
        sleep_or_shutdown(&state, secs).await;
    }
}

/// 账号信息自动刷新调度(单并发、限速、错峰、失败退避):
/// * 每渠道间隔 = `base_secs`(默认 300s)+ 按渠道 id 的确定性错峰(≤ base/4);
/// * 任意两次上游刷新之间至少间隔 `min_gap_ms`(默认 1500ms);
/// * 失败按 `base * 2^failures` 退避,上限 1 小时;成功后恢复基础间隔;
/// * 首次纳入调度时按缓存新鲜度排期:缓存还新就等到过期,没有缓存/已过期则错峰后尽快,
///   新渠道首次不会立刻打上游(最多等到一个基础间隔),避免刷接口。
async fn account_refresh_loop(
    state: AppState,
    admin: aikun_admin::AdminService,
    base_secs: u64,
    min_gap_ms: u64,
) {
    let tick = (base_secs / 4).clamp(1, 10);
    let mut book: HashMap<String, RefreshBook> = HashMap::new();
    let mut last_call: Option<Instant> = None;
    loop {
        if state.shutdown.is_cancelled() {
            break;
        }
        let requested_ids = state.account_refresh.drain();
        match state
            .store
            .channels
            .list_providers("", None, i64::MAX, 0)
            .await
        {
            Ok((_, mut providers)) => {
                let seen: HashSet<String> = providers.iter().map(|p| p.id.clone()).collect();
                book.retain(|id, _| seen.contains(id));
                if !requested_ids.is_empty() {
                    providers.sort_by_key(|p| !requested_ids.contains(&p.id));
                }
                for p in &providers {
                    let kind = p.channel_kind.trim();
                    if !is_refreshable(kind) && !supports_balance(p) {
                        continue;
                    }
                    let st = match book.get_mut(&p.id) {
                        Some(st) => st,
                        None => {
                            let age = cached_age_secs(&state, p).await;
                            let jitter = refresh_jitter_secs(&p.id, base_secs);
                            let delay = match age {
                                Some(age) if age >= base_secs => jitter,
                                Some(age) => (base_secs - age) + jitter,
                                // 没有缓存:先等一个基础间隔再错峰拉,避免启动/新渠道时打上游。
                                None => base_secs + jitter,
                            };
                            book.insert(
                                p.id.clone(),
                                RefreshBook {
                                    next_due: Instant::now() + Duration::from_secs(delay),
                                    failures: 0,
                                },
                            );
                            book.get_mut(&p.id).expect("刚插入")
                        }
                    };
                    let requested = requested_ids.contains(&p.id);
                    if !requested && Instant::now() < st.next_due {
                        continue;
                    }
                    // 全局最小间隔:串行刷新,不并发打上游。
                    if let Some(last) = last_call {
                        let gap = Duration::from_millis(min_gap_ms);
                        if let Some(wait) = gap.checked_sub(last.elapsed()) {
                            sleep_duration_or_shutdown(&state, wait).await;
                            if state.shutdown.is_cancelled() {
                                break;
                            }
                        }
                    }
                    let started = Instant::now();
                    let ok = refresh_one_account_info(&state, &admin, p).await;
                    last_call = Some(Instant::now());
                    st.failures = if ok {
                        0
                    } else {
                        st.failures.saturating_add(1).min(6)
                    };
                    let interval = if requested && !ok {
                        // An activity may precede upstream quota propagation or a transient error.
                        base_secs.min(15)
                    } else {
                        account_refresh_interval_secs(base_secs, st.failures)
                            + refresh_jitter_secs(&p.id, base_secs)
                    };
                    st.next_due = Instant::now() + Duration::from_secs(interval);
                    if ok {
                        info!(
                            "account refresh: {} ({} / {}) ok in {}ms; next in {}s",
                            p.name,
                            p.id,
                            kind,
                            started.elapsed().as_millis(),
                            interval
                        );
                    } else {
                        warn!(
                            "account refresh: {} ({} / {}) failed in {}ms; backoff next in {}s",
                            p.name,
                            p.id,
                            kind,
                            started.elapsed().as_millis(),
                            interval
                        );
                    }
                }
            }
            Err(e) => {
                state.account_refresh.requeue(requested_ids);
                warn!("account refresh: list providers failed: {e}");
            }
        }
        if state.shutdown.is_cancelled() {
            break;
        }
        tokio::select! {
            () = state.account_refresh.wake.notified() => {},
            () = sleep_or_shutdown(&state, tick) => {},
        }
    }
}

struct RefreshBook {
    next_due: Instant,
    failures: u32,
}

fn is_refreshable(kind: &str) -> bool {
    matches!(
        kind.trim(),
        "zcode" | "minimax-code" | "workbuddy" | "qoder" | "kimi-code" | "grok-build" | "grok"
    )
}

/// 按渠道 id 的确定性错峰(0..=base/4 秒):同一进程每次启动分布稳定,
/// 不会所有渠道同一秒打上游。
pub(crate) fn refresh_jitter_secs(provider_id: &str, base_secs: u64) -> u64 {
    let max = base_secs / 4;
    if max == 0 {
        return 0;
    }
    let mut h: u64 = 14_695_981_039_346_656_037;
    for b in provider_id.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(1_099_511_628_211);
    }
    h % (max + 1)
}

/// 失败退避后的间隔:`base * 2^failures`,上限 max(base, 3600) 秒。
pub(crate) fn account_refresh_interval_secs(base_secs: u64, failures: u32) -> u64 {
    let base = base_secs.max(1);
    let cap = base.max(3600);
    base.saturating_mul(1u64 << failures.min(6)).min(cap)
}

/// 读取账号信息缓存的新鲜度(秒);没有缓存返回 None。
async fn cached_age_secs(state: &AppState, p: &Provider) -> Option<u64> {
    let kind = p.channel_kind.trim();
    let fetched = if kind == "zcode" {
        state
            .store
            .channels
            .find_zcode_account(&p.id)
            .await
            .ok()
            .flatten()
            .map(|r| r.fetched_at)
    } else {
        state
            .store
            .channels
            .find_account_info(&p.id)
            .await
            .ok()
            .flatten()
            .map(|r| r.fetched_at)
    }?;
    DateTime::parse_from_rfc3339(&fetched)
        .ok()
        .map(|t| (Utc::now() - t.with_timezone(&Utc)).num_seconds().max(0) as u64)
}

/// 一次静默账号信息刷新(不覆盖渠道模型清单);返回成功与否供退避。
async fn refresh_one_account_info(
    state: &AppState,
    admin: &aikun_admin::AdminService,
    p: &Provider,
) -> bool {
    match p.channel_kind.trim() {
        "zcode" => {
            let result = admin
                .providers
                .admin_zcode_account_info_silent(p.id.clone())
                .await;
            if matches!(
                result,
                aikun_openapi::openapi::server::errors::AdminZcodeAccountInfoResponse::Ok(_)
            ) {
                observe_stored_snapshot(state, p).await;
                true
            } else {
                false
            }
        }
        "minimax-code" => crate::refresh_minimax_account_info(state, &p.id)
            .await
            .is_ok_and(|info| info.get("quota").is_some() && info.get("quota_error").is_none()),
        "workbuddy" => crate::channel::workbuddy::refresh_account_info(state, &p.id).await,
        "qoder" => crate::channel::qoder::refresh_account_info(state, &p.id).await,
        "kimi-code" => crate::channel::kimi_code::refresh_account_info(state, &p.id).await,
        "grok-build" | "grok" => {
            crate::channel::grok_build::refresh_account_info(state, &p.id).await
        }
        _ if supports_balance(p) => crate::channel::account_info::refresh_balance(state, p).await,
        _ => false,
    }
}

pub(crate) fn supports_balance(p: &Provider) -> bool {
    !is_refreshable(&p.channel_kind)
        && (!p.balance_url.trim().is_empty()
            || crate::channel::account_info::is_official_deepseek(p))
}

/// 一轮同步:DB 用量聚合 + 快照解析 + 明确耗尽写冷却。
pub async fn sync_once(state: &AppState) -> Result<(), String> {
    let now = Utc::now();
    let day_start = Utc
        .with_ymd_and_hms(now.year(), now.month(), now.day(), 0, 0, 0)
        .single()
        .unwrap_or(now);
    let month_start = Utc
        .with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
        .single()
        .unwrap_or(now);
    let rows = state
        .store
        .billing
        .provider_usage_windows(
            now - chrono::Duration::minutes(10),
            now - chrono::Duration::hours(1),
            day_start,
            month_start,
        )
        .await
        .map_err(|e| e.to_string())?;
    let (_, providers) = state
        .store
        .channels
        .list_providers("", None, i64::MAX, 0)
        .await
        .map_err(|e| e.to_string())?;
    capacity::sync_usage(
        providers.iter().map(|p| p.id.as_str()),
        rows.into_iter()
            .map(|r| capacity::UsageRow {
                provider_id: r.provider_id,
                tokens_10m: r.tokens_10m.max(0) as u64,
                tokens_1h: r.tokens_1h.max(0) as u64,
                tokens_today: r.tokens_today.max(0) as u64,
                tokens_month: r.tokens_month.max(0) as u64,
                requests_10m: r.requests_10m.max(0) as u64,
            })
            .collect(),
        now,
    );

    for p in &providers {
        observe_stored_snapshot(state, p).await;
    }
    for p in &providers {
        apply_exhaustion_cooldown(state, p, now);
    }
    Ok(())
}

async fn observe_stored_snapshot(state: &AppState, p: &Provider) {
    let kind = p.channel_kind.trim();
    if kind == "zcode" {
        let read_started_at = Utc::now();
        match state.store.channels.find_zcode_account(&p.id).await {
            Ok(Some(row)) => {
                if let Ok(payload) = serde_json::from_str::<serde_json::Value>(&row.info) {
                    capacity::restore_account_info(&p.id, "zcode", &payload, &row.fetched_at);
                }
            }
            Ok(None) => capacity::clear_account_quota_before(&p.id, read_started_at),
            Err(_) => {}
        }
        return;
    }
    if !is_refreshable(kind) && !supports_balance(p) {
        capacity::clear_account_quota_before(&p.id, Utc::now());
        return;
    }
    if let Ok(Some(row)) = state.store.channels.find_account_info(&p.id).await {
        let source = if is_refreshable(kind) {
            kind
        } else {
            "api-balance"
        };
        capacity::restore_account_info(&p.id, source, &row.payload, &row.fetched_at);
    }
}

/// 容量明确定耗尽(rate-limit 余量 0 / 账号额度 0 / Token 预算用尽)时把
/// 渠道冷却到 reset 时间;已在同一冷却窗口内则不重复写。
fn apply_exhaustion_cooldown(state: &AppState, p: &Provider, now: DateTime<Utc>) {
    if !p.is_active {
        return;
    }
    let ev = capacity::evaluate(p, now);
    let Some(until) = ev.exhausted_until else {
        return;
    };
    let kind = match ev.reason.as_deref() {
        Some(r) if r.contains("rate-limit") => cooldown::CooldownKind::RateLimit,
        _ => cooldown::CooldownKind::Quota,
    };
    let current = crate::channel::registry::shared()
        .cached()
        .provider(&p.id)
        .and_then(|x| x.cooldown_until)
        .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
        .map(|t| t.with_timezone(&Utc));
    if current.is_some_and(|c| c + chrono::Duration::seconds(1) >= until) {
        return;
    }
    cooldown::spawn_apply_until(
        state,
        p,
        kind,
        until,
        format!("容量耗尽: {}", ev.reason.unwrap_or_default()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_jitter_is_bounded_and_deterministic() {
        for base in [0u64, 1, 8, 300] {
            let max = base / 4;
            let a = refresh_jitter_secs("provider-a", base);
            let b = refresh_jitter_secs("provider-a", base);
            assert_eq!(a, b);
            assert!(a <= max, "jitter {a} > max {max}");
            assert!(refresh_jitter_secs("provider-b", base) <= max);
        }
        // 不同渠道的错峰值不应全部相同(base 足够大时)
        let vals: HashSet<u64> = (0..24)
            .map(|i| refresh_jitter_secs(&format!("01M9PROVIDER{i:016}"), 300))
            .collect();
        assert!(vals.len() > 1, "错峰应分散:{vals:?}");
    }

    #[test]
    fn backoff_doubles_and_caps_at_one_hour() {
        assert_eq!(account_refresh_interval_secs(300, 0), 300);
        assert_eq!(account_refresh_interval_secs(300, 1), 600);
        assert_eq!(account_refresh_interval_secs(300, 2), 1200);
        assert_eq!(account_refresh_interval_secs(300, 3), 2400);
        assert_eq!(account_refresh_interval_secs(300, 4), 3600);
        assert_eq!(account_refresh_interval_secs(300, 9), 3600);
        // base 自身大于上限时不会被压到 1 小时以下
        assert_eq!(account_refresh_interval_secs(7200, 5), 7200);
        assert_eq!(account_refresh_interval_secs(0, 0), 1);
    }

    #[test]
    fn refreshable_kinds() {
        for k in [
            "zcode",
            "minimax-code",
            "workbuddy",
            "qoder",
            "kimi-code",
            "grok-build",
            "grok",
        ] {
            assert!(is_refreshable(k));
        }
        assert!(!is_refreshable("deepseek"));
        assert!(!is_refreshable(""));
    }
}
