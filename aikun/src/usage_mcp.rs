//! Read-only MCP over stateless Streamable HTTP. Each request is authenticated
//! independently. The existing /v1 MCP relay is separate from this server.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
};
use chrono::{Datelike, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::pipeline::admission::model_allowed;
use crate::{
    AppState,
    auth::{AuthContext, Claims, auth_middleware},
    channel::{capacity, registry},
    model_groups,
};
use aikun_store::postgres::billing_store::LogFilters;

const VERSION: &str = "2025-11-25";
const COUNT_LIMIT: usize = 100;

pub(crate) fn routes(state: AppState) -> Router {
    Router::new()
        .route("/mcp", post(handle))
        .route("/mcp/", post(handle))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .layer(middleware::from_fn_with_state(state.clone(), check_origin))
        .with_state(state)
}

async fn check_origin(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let mut origins = request.headers().get_all("origin").iter();
    if let Some(origin) = origins.next()
        && (origins.next().is_some()
            || origin.to_str().map_or(true, |origin| {
                origin == "null"
                    || !state
                        .config
                        .cors_allowed_origins
                        .iter()
                        .any(|allowed| allowed == origin)
            }))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(request).await
}

fn supported(version: &str) -> bool {
    matches!(version, VERSION | "2025-06-18" | "2025-03-26")
}

fn rpc_error(status: StatusCode, id: Value, code: i32, message: &str) -> Response {
    (
        status,
        Json(json!({"jsonrpc": "2.0", "id": id, "error": {
            "code": code, "message": message
        }})),
    )
        .into_response()
}

async fn handle(
    State(state): State<AppState>,
    claims: Claims,
    auth: AuthContext,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    if headers
        .get("mcp-protocol-version")
        .is_some_and(|header| header.to_str().map_or(true, |version| !supported(version)))
    {
        return rpc_error(
            StatusCode::BAD_REQUEST,
            Value::Null,
            -32600,
            "Unsupported MCP protocol version",
        );
    }
    let Ok(message) = serde_json::from_slice::<Value>(&bytes) else {
        return rpc_error(StatusCode::BAD_REQUEST, Value::Null, -32700, "Parse error");
    };
    let id = message.get("id").cloned();
    if message["jsonrpc"] != "2.0"
        || id
            .as_ref()
            .is_some_and(|value| !value.is_string() && !value.is_i64() && !value.is_u64())
    {
        return rpc_error(
            StatusCode::BAD_REQUEST,
            Value::Null,
            -32600,
            "Invalid JSON-RPC request",
        );
    }
    let Some(method) = message["method"].as_str() else {
        return rpc_error(
            StatusCode::BAD_REQUEST,
            id.unwrap_or_default(),
            -32600,
            "Missing method",
        );
    };
    let Some(id) = id else {
        return if method.starts_with("notifications/") {
            StatusCode::ACCEPTED.into_response()
        } else {
            rpc_error(
                StatusCode::BAD_REQUEST,
                Value::Null,
                -32600,
                "Missing request ID",
            )
        };
    };
    let admin = claims.role == "admin" && auth.api_key_id.is_none();
    let params = &message["params"];
    let result = match method {
        "initialize" => {
            let Some(requested) = params["protocolVersion"].as_str() else {
                return rpc_error(StatusCode::OK, id, -32602, "Missing protocolVersion");
            };
            json!({
                "protocolVersion": if supported(requested) { requested } else { VERSION },
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "Aikun", "version": env!("CARGO_PKG_VERSION")}
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools": tools(admin, auth.api_key_id.is_some())}),
        "tools/call" => {
            let output = match params["name"].as_str() {
                Some("list_models") => list_models(&state, &auth, arguments(params)).await,
                Some("get_model_usage") => {
                    model_usage(&state, &claims, &auth, arguments(params)).await
                }
                Some("get_quota") if admin => quota(&state, arguments(params)).await,
                Some("get_key_quota") if auth.api_key_id.is_some() => {
                    key_quota(&state, &auth, arguments(params)).await
                }
                _ => return rpc_error(StatusCode::OK, id, -32602, "Unknown or unavailable tool"),
            };
            match output {
                Ok(data) => json!({
                    "content": [{"type": "text", "text": data.to_string()}],
                    "structuredContent": data
                }),
                Err(message) => {
                    json!({"isError": true, "content": [{"type": "text", "text": message}]})
                }
            }
        }
        _ => return rpc_error(StatusCode::OK, id, -32601, "Method not found"),
    };
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}

fn arguments(params: &Value) -> Value {
    params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}))
}

fn tools(admin: bool, api_key: bool) -> Vec<Value> {
    let tool = |name, description, properties, required| {
        json!({
            "name": name,
            "description": description,
            "annotations": {"readOnlyHint": true, "openWorldHint": false},
            "inputSchema": {
                "type": "object", "properties": properties, "required": required, "additionalProperties": false
            }
        })
    };
    let model = json!({"type": "string", "minLength": 1, "maxLength": 200});
    let mut result = vec![
        tool(
            "list_models",
            "List models and ordered groups visible to this credential. Availability is a snapshot.",
            json!({"query": {"type": "string"}, "offset": {"type": "integer", "minimum": 0}}),
            json!([]),
        ),
        tool(
            "get_model_usage",
            "Read your request count, tokens and cost for a concrete gateway model from retained logs. An API key sees only its own usage. Periods use UTC.",
            json!({"model": model, "period": {"enum": ["today", "month"]}}),
            json!(["model"]),
        ),
    ];
    if api_key {
        result.push(tool(
            "get_key_quota",
            "Read the calling API key's limits and remaining daily token budget (UTC).",
            json!({}),
            json!([]),
        ));
    }
    if admin {
        result.push(tool("get_quota", "Read shared subscription quota and scheduling status per channel for a model. Do not sum percentage, credit and token windows together.",
            json!({"model": model, "offset": {"type": "integer", "minimum": 0}}), json!(["model"])));
    }
    result
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct ListArgs {
    query: String,
    offset: usize,
}

fn decode<T: serde::de::DeserializeOwned>(args: Value) -> Result<T, &'static str> {
    serde_json::from_value(args).map_err(|_| "Invalid tool arguments")
}

async fn list_models(
    state: &AppState,
    auth: &AuthContext,
    args: Value,
) -> Result<Value, &'static str> {
    let ListArgs { query, offset } = decode(args)?;
    let query = query.trim().to_lowercase();
    let (models, groups) = model_groups::catalog(state, &auth.allowed_models).await;
    let snapshot = registry::shared().current(&state.store).await;
    let entries = snapshot.entries();
    let now = Utc::now();
    let ready = |id: &str| {
        entries
            .iter()
            .any(|entry| entry.supports_model(id) && model_groups::ready(entry, now))
    };
    let mut items = models
        .into_iter()
        .filter(|id| id.contains(&query))
        .map(|id| {
            let protocols = entries.iter().filter(|entry| entry.supports_model(&id))
                .flat_map(|entry| aikun_channels::channel_protocols(&entry.provider))
                .collect::<std::collections::BTreeSet<_>>();
            json!({"id": id, "kind": "model", "available": ready(&id), "upstream_protocols": protocols})
        })
        .collect::<Vec<_>>();
    items.extend(groups.into_iter().filter(|group| {
        group.id.contains(&query) || group.models.iter().any(|id| id.contains(&query))
    }).map(|group| {
        let preferred = group.models.iter().find(|id| ready(id));
        json!({"id": group.id, "kind": "group", "members": group.models, "preferred_model": preferred})
    }));
    Ok(page(items, offset))
}

fn page(items: Vec<Value>, offset: usize) -> Value {
    let total = items.len();
    let items = items
        .into_iter()
        .skip(offset)
        .take(COUNT_LIMIT)
        .collect::<Vec<_>>();
    let end = offset.saturating_add(items.len());
    json!({"items": items, "total": total, "next_offset": (end < total).then_some(end)})
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "snake_case")]
enum Period {
    #[default]
    Today,
    Month,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UsageArgs {
    model: String,
    #[serde(default)]
    period: Period,
}

async fn model_usage(
    state: &AppState,
    claims: &Claims,
    auth: &AuthContext,
    args: Value,
) -> Result<Value, &'static str> {
    let UsageArgs { model, period } = decode(args)?;
    let model = model.trim();
    if model.is_empty() || model.len() > 200 {
        return Err("Invalid model name");
    }
    if !model_allowed(&auth.allowed_models, model) {
        return Err("Model is not allowed for this credential");
    }
    if model_groups::members(state, model).await.is_some() {
        return Err("Query a member model. Model groups are accounted by the selected member.");
    }
    let snapshot = registry::shared().current(&state.store).await;
    let model = snapshot
        .canonical_model(model)
        .unwrap_or_else(|| model.to_string());
    let now = Utc::now();
    let today = now.date_naive();
    let (period, start) = match period {
        Period::Today => ("today", today),
        Period::Month => ("month", today.with_day(1).expect("first of month")),
    };
    let since = start.and_time(chrono::NaiveTime::MIN).and_utc();
    let stats = state
        .store
        .billing
        .log_stats(&LogFilters {
            user_id: Some(claims.sub.clone()),
            api_key_id: auth.api_key_id.clone(),
            model: Some(model.clone()),
            since: Some(since),
            until: Some(now),
            ..Default::default()
        })
        .await
        .map_err(|err| {
            tracing::warn!("MCP usage query failed: {err}");
            "Usage is temporarily unavailable"
        })?;
    Ok(json!({
        "model": model, "period": period, "from": since, "through": now,
        "source": "retained_request_logs", "retention_days": state.config.log_retention_days,
        "requests": stats.total_requests, "tokens": stats.total_tokens,
        "cost_micro": stats.total_cost_micro, "currency": "CNY"
    }))
}

async fn key_quota(
    state: &AppState,
    auth: &AuthContext,
    args: Value,
) -> Result<Value, &'static str> {
    if args.as_object().is_none_or(|object| !object.is_empty()) {
        return Err("This tool does not accept arguments");
    }
    let Some(key) = auth.api_key_id.as_deref() else {
        return Err("API key authentication is required");
    };
    let today = Utc::now().date_naive();
    let quota = state
        .store
        .billing
        .key_limits_and_usage(key, today)
        .await
        .map_err(|_| "Key quota is temporarily unavailable")?;
    let daily_limit = (quota.quota_daily_tokens > 0).then_some(quota.quota_daily_tokens);
    Ok(json!({
        "date_utc": today,
        "daily_token_limit": daily_limit,
        "daily_tokens_used": quota.tokens_spent,
        "daily_tokens_remaining": daily_limit.map(|limit| limit.saturating_sub(quota.tokens_spent).max(0)),
        "requests_per_minute_limit": (quota.rate_limit_rpm > 0).then_some(quota.rate_limit_rpm),
        "concurrency_limit": (quota.max_concurrent > 0).then_some(quota.max_concurrent)
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuotaArgs {
    model: String,
    #[serde(default)]
    offset: usize,
}

async fn quota(state: &AppState, args: Value) -> Result<Value, &'static str> {
    let QuotaArgs { model, offset } = decode(args)?;
    let model = model.trim();
    if model.is_empty() || model.len() > 200 {
        return Err("Invalid model name");
    }
    let models = model_groups::members(state, model)
        .await
        .unwrap_or_else(|| vec![model.to_string()]);
    let snapshot = registry::shared().current(&state.store).await;
    let entries = snapshot.entries();
    let now = Utc::now();
    let mut items = entries.iter().filter_map(|entry| {
        let members = models.iter().filter(|id| entry.supports_model(id)).collect::<Vec<_>>();
        if members.is_empty() {
            return None;
        }
        let view = capacity::view(&entry.provider);
        Some(json!({
            "channel_id": entry.provider.id, "channel": entry.provider.name,
            "models": members, "available": model_groups::ready(entry, now),
            "health_status": view["health_status"], "cooldown_until": view["cooldown_until"],
            "quota_scope": "channel", "quota": view["quota"],
            "rate_limit": view["rate_limit"], "exhausted_until": view["exhausted_until"],
            "used_today": view["used_today"], "used_month": view["used_month"],
            "usage_updated_at": view["usage_updated_at"],
            "daily_token_budget": view["daily_token_budget"], "monthly_token_budget": view["monthly_token_budget"]
        }))
    }).collect::<Vec<_>>();
    items.sort_by(|a, b| a["channel_id"].as_str().cmp(&b["channel_id"].as_str()));
    Ok(page(items, offset))
}
