//! 容量状态的后台刷新:
//! * 用量(rolling / 今日 / 本月)从 `request_logs` 聚合后写入容量状态;
//! * 已落库的账号额度快照解析进容量状态;
//! * 预算/额度/rate-limit 明确耗尽时给渠道写入冷却(直到 reset 时间);
//! * 定时刷新订阅渠道的上游账号额度快照(默认 300s,可调)。
//!
//! 只读 DB + 轻量上游额度查询,不参与请求热路径。

use std::time::Duration;

use chrono::{DateTime, Datelike, TimeZone, Utc};
use tracing::{info, warn};

use crate::AppState;
use crate::channel::{capacity, cooldown};
use crate::models::Provider;

fn env_secs(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(default)
}

/// 启动两个后台循环:用量/快照同步 + 上游额度刷新。
pub fn spawn(state: AppState, admin: aikun_admin::AdminService) {
    let usage_secs = env_secs("AIKUN_CAPACITY_USAGE_REFRESH_SECS", 30);
    let quota_secs = env_secs("AIKUN_QUOTA_REFRESH_SECS", 300);
    let st = state.clone();
    tokio::spawn(async move {
        usage_loop(st, usage_secs).await;
    });
    tokio::spawn(async move {
        quota_loop(state, admin, quota_secs).await;
    });
}

async fn sleep_or_shutdown(state: &AppState, secs: u64) {
    let _ = tokio::time::timeout(Duration::from_secs(secs), state.shutdown.cancelled()).await;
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

async fn quota_loop(state: AppState, admin: aikun_admin::AdminService, secs: u64) {
    // 先睡一轮,避免测试启动时就去打上游额度接口。
    sleep_or_shutdown(&state, secs).await;
    loop {
        if state.shutdown.is_cancelled() {
            break;
        }
        refresh_quota_once(&state, &admin).await;
        sleep_or_shutdown(&state, secs).await;
    }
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
    capacity::sync_usage(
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

    let (_, providers) = state
        .store
        .channels
        .list_providers("", None, 1000, 0)
        .await
        .map_err(|e| e.to_string())?;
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
        if let Ok(Some(row)) = state.store.channels.find_zcode_account(&p.id).await
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&row.info)
        {
            capacity::observe_account_info(&p.id, "zcode", &v);
        }
        return;
    }
    if !matches!(
        kind,
        "minimax-code" | "workbuddy" | "qoder" | "kimi-code" | "grok"
    ) {
        return;
    }
    if let Ok(Some(row)) = state.store.channels.find_account_info(&p.id).await {
        capacity::observe_account_info(&p.id, kind, &row.payload);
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

/// 一轮上游额度刷新:按渠道类型调用现有账号信息抓取逻辑(落库 + 更新容量)。
pub async fn refresh_quota_once(state: &AppState, admin: &aikun_admin::AdminService) {
    let providers = match state
        .store
        .channels
        .list_providers("", Some(true), 1000, 0)
        .await
    {
        Ok((_, rows)) => rows,
        Err(e) => {
            warn!("quota refresh: list providers failed: {e}");
            return;
        }
    };
    for p in providers {
        let kind = p.channel_kind.trim();
        let started = std::time::Instant::now();
        match kind {
            "zcode" => {
                let _ = admin.providers.admin_zcode_account_info(p.id.clone()).await;
            }
            "minimax-code" => {
                let _ = crate::minimax_account_info(
                    axum::extract::State(state.clone()),
                    axum::extract::Path(p.id.clone()),
                    axum::http::Method::POST,
                )
                .await;
            }
            "workbuddy" => crate::channel::workbuddy::refresh_account_info(state, &p.id).await,
            "qoder" => crate::channel::qoder::refresh_account_info(state, &p.id).await,
            "kimi-code" => crate::channel::kimi_code::refresh_account_info(state, &p.id).await,
            "grok" => crate::channel::grok_build::refresh_account_info(state, &p.id).await,
            _ => continue,
        }
        info!(
            "quota refresh: {} ({} / {}) took {}ms",
            p.name,
            p.id,
            kind,
            started.elapsed().as_millis()
        );
    }
}
