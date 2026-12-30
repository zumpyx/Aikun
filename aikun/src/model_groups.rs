//! 管理员配置的有序模型组。成员使用网关的模型名或已有的渠道别名。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::{Json, extract::State, http::StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::RwLock;

use crate::AppState;
use crate::channel::{breaker, capacity, cooldown, problem, registry, selector};
use crate::pipeline::admission::model_allowed;

const KEY: &str = "routing:model_groups";
const PREFIX: &str = "group/";

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModelGroup {
    pub id: String,
    pub models: Vec<String>,
}

pub(crate) type Groups = Arc<RwLock<BTreeMap<String, Vec<String>>>>;
type ApiError = (StatusCode, Json<Value>);

pub(crate) async fn load(state: &AppState) {
    match state.store.channels.get_setting(KEY).await {
        Ok(Some(value)) => match serde_json::from_value(value) {
            Ok(groups) => *state.model_groups.write().await = groups,
            Err(error) => tracing::error!("Invalid model groups in settings: {error}"),
        },
        Ok(None) => {}
        Err(error) => tracing::error!("Cannot load model groups: {error}"),
    }
}

pub(crate) async fn get(State(state): State<AppState>) -> Json<Vec<ModelGroup>> {
    Json(
        state
            .model_groups
            .read()
            .await
            .iter()
            .map(|(id, models)| ModelGroup {
                id: id.clone(),
                models: models.clone(),
            })
            .collect(),
    )
}

pub(crate) async fn update(
    State(state): State<AppState>,
    Json(mut groups): Json<Vec<ModelGroup>>,
) -> Result<Json<Vec<ModelGroup>>, ApiError> {
    let invalid = |detail| problem(StatusCode::BAD_REQUEST, "invalid_model_groups", detail);
    if groups.len() > 64 {
        return Err(invalid("最多配置 64 个模型组"));
    }
    let mut next = BTreeMap::new();
    for group in &mut groups {
        group.id = group.id.trim().to_ascii_lowercase();
        let valid_id = group.id.strip_prefix(PREFIX).is_some_and(|slug| {
            !slug.is_empty()
                && slug.len() <= 64
                && slug
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        });
        if !valid_id {
            return Err(invalid(
                "模型组名须以 group/ 开头，后接字母、数字、短横线或下划线",
            ));
        }
        if !(1..=16).contains(&group.models.len()) {
            return Err(invalid("每个模型组须包含 1 到 16 个模型"));
        }
        let mut unique = BTreeSet::new();
        for model in &mut group.models {
            *model = model.trim().to_lowercase();
            if model.is_empty()
                || model.len() > 200
                || model.starts_with(PREFIX)
                || model
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control() || c == '*')
                || !unique.insert(model.clone())
            {
                return Err(invalid("模型组成员须为互不重复的模型名或渠道别名"));
            }
        }
        if next
            .insert(group.id.clone(), group.models.clone())
            .is_some()
        {
            return Err(invalid("模型组名称重复"));
        }
    }
    let snapshot = registry::shared().current(&state.store).await;
    if next.keys().any(|id| snapshot.canonical_model(id).is_some()) {
        return Err(invalid("模型组名称与渠道模型冲突"));
    }
    let mut current = state.model_groups.write().await;
    state
        .store
        .channels
        .set_setting(KEY, &json!(next))
        .await
        .map_err(|error| {
            tracing::error!("Cannot save model groups: {error}");
            problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                "无法保存模型组",
            )
        })?;
    *current = next;
    Ok(Json(groups))
}

pub(crate) fn is_group_id(id: &str) -> bool {
    id.get(..PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(PREFIX))
}

pub(crate) async fn members(state: &AppState, id: &str) -> Option<Vec<String>> {
    if !is_group_id(id) {
        return None;
    }
    state
        .model_groups
        .read()
        .await
        .get(&id.to_ascii_lowercase())
        .cloned()
}

/// 传入同一份拓扑，判断是否有健康且当前可调度的渠道。
pub(crate) fn ready(entry: &registry::ChannelEntry, now: chrono::DateTime<chrono::Utc>) -> bool {
    let provider = &entry.provider;
    !matches!(provider.health_status.as_str(), "unhealthy" | "down")
        && !cooldown::is_active(provider)
        && !breaker::is_skipped(&provider.id)
        && !selector::credit_exhausted(provider)
        && capacity::evaluate(provider, now).exhausted_until.is_none()
}

pub(crate) fn supports_protocol(
    provider: &crate::models::Provider,
    client: aikun_protocol::Protocol,
) -> bool {
    let upstream = crate::models::upstream_protocol_for(provider, client);
    aikun_channels::channel_protocols(provider)
        .iter()
        .any(|protocol| protocol == upstream.as_str())
}

pub(crate) fn first_ready_model<'a>(
    entries: &[registry::ChannelEntry],
    models: &'a [String],
    allowed: &Option<Vec<String>>,
    client_protocol: aikun_protocol::Protocol,
) -> Option<&'a str> {
    let now = chrono::Utc::now();
    models
        .iter()
        .find(|model| {
            model_allowed(allowed, model)
                && entries.iter().any(|entry| {
                    entry.supports_model(model)
                        && supports_protocol(&entry.provider, client_protocol)
                        && ready(entry, now)
                })
        })
        .map(String::as_str)
}

/// 模型组与具体模型共用的目录。白名单须同时允许组名和至少一个可用成员。
pub(crate) async fn catalog(
    state: &AppState,
    allowed: &Option<Vec<String>>,
) -> (Vec<String>, Vec<ModelGroup>) {
    let snapshot = registry::shared().current(&state.store).await;
    let models = snapshot
        .available_models()
        .into_iter()
        .filter(|id| model_allowed(allowed, id))
        .collect::<Vec<_>>();
    let groups = state.model_groups.read().await;
    let visible = groups
        .iter()
        .filter_map(|(id, members)| {
            if !model_allowed(allowed, id) {
                return None;
            }
            let members = members
                .iter()
                .filter(|model| models.binary_search(model).is_ok())
                .cloned()
                .collect::<Vec<_>>();
            (!members.is_empty()).then(|| ModelGroup {
                id: id.clone(),
                models: members,
            })
        })
        .collect();
    (models, visible)
}
