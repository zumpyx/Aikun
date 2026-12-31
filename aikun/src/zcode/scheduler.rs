//! ZCode 每日自动领取(签到)调度器。
//!
//! 只调度活跃的国内 ZCode 渠道，每轮串行领取，并记录任务结果。

use std::sync::Arc;

use crate::channel::activity_schedule::{self, Schedule, SchedulePatch};
use crate::store::AppStore;
use aikun_openapi::openapi::server::errors::AdminZcodeClaimQuotaResponse;
use axum::{Json, extract::State, http::StatusCode};
use serde_json::Value;

const SETTING_KEY: &str = "zcode_claim_schedule";

fn schedule_defaults(config: &crate::config::AppConfig) -> Schedule {
    Schedule {
        enabled: config.zcode_auto_claim,
        hour: config.zcode_claim_hour,
        minute: config.zcode_claim_minute,
        jitter_secs: config.zcode_claim_jitter_secs,
    }
}

pub(crate) async fn schedule_get(
    State(state): State<crate::AppState>,
) -> Result<Json<Schedule>, (StatusCode, Json<Value>)> {
    activity_schedule::get(&state.store, SETTING_KEY, schedule_defaults(&state.config)).await
}

pub(crate) async fn schedule_set(
    State(state): State<crate::AppState>,
    Json(patch): Json<SchedulePatch>,
) -> Result<Json<Schedule>, (StatusCode, Json<Value>)> {
    activity_schedule::save(
        &state.store,
        SETTING_KEY,
        patch,
        schedule_defaults(&state.config),
    )
    .await
}

pub fn spawn_auto_claim(
    store: Arc<AppStore>,
    admin: aikun_admin::AdminService,
    config: &crate::config::AppConfig,
) {
    activity_schedule::spawn(
        store,
        SETTING_KEY,
        "zcode_claim_runs",
        schedule_defaults(config),
        &[("claim", 0)],
        move |store, _, _| {
            let admin = admin.clone();
            async move { run_once(&store, &admin).await }
        },
    );
}

/// 一轮领取:活跃 zcode 渠道逐个来,渠道间 2s。
async fn run_once(store: &Arc<AppStore>, admin: &aikun_admin::AdminService) {
    let providers = match store.channels.active_channels().await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("zcode 自动领取:读渠道失败: {e}");
            return;
        }
    };
    // 领取闲时额度只有国内账号有(用户口径 2026-11-19):note 前缀 [国内]
    // 是登录/批量建渠道时写入的归组标记(账号信息回填保留)。
    let targets: Vec<String> = providers
        .into_iter()
        .filter(|p| {
            p.channel_kind.trim() == aikun_channels::adapters::zcode::KIND
                && p.note.trim().starts_with("[国内]")
        })
        .map(|p| p.id)
        .collect();
    if targets.is_empty() {
        tracing::info!("zcode 自动领取:无活跃 zcode 渠道,跳过");
        return;
    }
    tracing::info!("zcode 自动领取开始:{} 个渠道", targets.len());
    for (i, id) in targets.iter().enumerate() {
        if i > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        match admin
            .providers
            .admin_zcode_claim_quota_sourced(id.clone(), "auto")
            .await
        {
            AdminZcodeClaimQuotaResponse::Ok(r) if r.problems.is_empty() => {
                tracing::info!(
                    "zcode 自动领取({id}):claimed={:?} skipped={:?}",
                    r.claimed,
                    r.skipped
                );
            }
            AdminZcodeClaimQuotaResponse::Ok(r) => {
                tracing::warn!(
                    "zcode 自动领取({id})有问题:claimed={:?} skipped={:?} problems={:?}",
                    r.claimed,
                    r.skipped,
                    r.problems
                );
            }
            _other => {
                tracing::warn!("zcode 自动领取({id})未执行(渠道可能已删除或非 zcode)");
            }
        }
    }
}
