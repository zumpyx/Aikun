//! 手写管理面路由:响应缓存状态 / 运行时设置,以及渠道容量快照。
//! 走与其它手写管理路由相同的 require_admin + auth_middleware 装配。

use axum::extract::State;
use axum::http::StatusCode;
use axum::{Json, response::IntoResponse};
use serde_json::{Value, json};

use crate::AppState;
use crate::channel::{capacity, problem};

/// `GET /api/cache`:当前缓存模式/TTL/统计(命中、写入、条目数、命中率)。
pub async fn cache_get(State(state): State<AppState>) -> Json<Value> {
    Json(state.cache.status_json())
}

/// `PATCH /api/cache`:运行时切换 mode / ttl_secs,并写入 settings 表,
/// 重启后仍生效(覆盖 env 默认值)。
pub async fn cache_patch(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let mut changed = false;
    if let Some(mode_raw) = body.get("mode") {
        let Some(mode_str) = mode_raw.as_str() else {
            return Err(problem(
                StatusCode::BAD_REQUEST,
                "invalid_cache_mode",
                "mode 必须是字符串:off / deterministic / always",
            ));
        };
        let Some(mode) = crate::config::CacheMode::parse(mode_str) else {
            return Err(problem(
                StatusCode::BAD_REQUEST,
                "invalid_cache_mode",
                "mode 仅支持 off / deterministic / always",
            ));
        };
        state.cache.set_mode(mode);
        changed = true;
    }
    if let Some(ttl_raw) = body.get("ttl_secs") {
        let Some(ttl) = ttl_raw.as_u64() else {
            return Err(problem(
                StatusCode::BAD_REQUEST,
                "invalid_cache_ttl",
                "ttl_secs 必须是 1..=86400 的整数",
            ));
        };
        if !(1..=86_400).contains(&ttl) {
            return Err(problem(
                StatusCode::BAD_REQUEST,
                "invalid_cache_ttl",
                "ttl_secs 必须是 1..=86400 的整数",
            ));
        }
        state.cache.set_ttl_secs(ttl);
        changed = true;
    }
    if !changed {
        return Err(problem(
            StatusCode::BAD_REQUEST,
            "no_fields_to_update",
            "至少要提供 mode 或 ttl_secs",
        ));
    }
    crate::cache::save_runtime(&state).await.map_err(|e| {
        problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "store_error",
            format!("缓存设置保存失败: {e}"),
        )
    })?;
    Ok(Json(state.cache.status_json()))
}

/// `GET /api/channels/capacity`:全部渠道的剩余量 / 消耗 / 预计耗尽时间快照。
pub async fn capacity_list(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let (_, providers) = state
        .store
        .channels
        .list_providers("", None, 1000, 0)
        .await
        .map_err(|e| {
            problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                format!("渠道读取失败: {e}"),
            )
        })?;
    let items: Vec<Value> = providers.iter().map(capacity::view).collect();
    Ok(Json(json!({
        "generated_at": chrono::Utc::now().to_rfc3339(),
        "items": items,
    })))
}

/// 手动触发一次容量同步(用量聚合 + 快照解析 + 耗尽冷却),便于管理端
/// 或排查时立即刷新;返回同步后的容量快照。
pub async fn capacity_refresh(
    State(state): State<AppState>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    crate::channel::capacity_runtime::sync_once(&state)
        .await
        .map_err(|e| {
            problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "capacity_sync_failed",
                format!("容量同步失败: {e}"),
            )
        })?;
    capacity_list(State(state)).await
}

/// 手写路由统一错误体在 handler 的 `Result` 里需要能转成 Response;
/// axum 对 `(StatusCode, Json)` 已实现 IntoResponse。
#[allow(dead_code)]
fn _assert_into_response() {
    fn take<T: IntoResponse>(_: T) {}
    let _ = take::<(StatusCode, Json<Value>)>;
}
