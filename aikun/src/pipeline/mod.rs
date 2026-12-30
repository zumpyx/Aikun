//! 请求管线(roadmap-v0.5 目标架构的 `pipeline/`):准入 → 选路(渠道亲和 / 加权评分)→ 协议转换 → 渠道适配器发送
//! → 故障转移 → 响应/流式转换回客户端协议 → 记账。
//!
//! 三个标准入站端点(/v1/chat/completions、/v1/messages、/v1/responses)共用
//! [`proxy_completion`];通用端点(embeddings/moderations/images/rerank)作为
//! `NoConversion + OpenAiOnly + NoStream` 模式经 [`passthrough_completion`]
//! 并入同一管线(阶段 2)——准入、选路、故障转移、记账、request_id 全部
//! 同口径,无第二套实现。
//!
//! 模块分工(阶段 2 拆分):[`context`](RequestCtx) 收敛上下文,
//! [`admission`] 准入,[`dispatch`] 候选迭代,[`attempt`] 单次尝试,
//! [`classify`] 失败分类(9.4 硬边界),[`stream`] 流式转发,
//! [`error`](GatewayError) 统一错误形状。

use std::sync::Arc;
use std::time::Instant;

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use tracing::{debug, info_span, warn};

use crate::AppState;
use crate::auth::{AuthContext, Claims};
use crate::channel::selector::spawn_record_failure;
use crate::channel::transport::extract_model;
use aikun_protocol::{Protocol, protocol_error};

pub mod admission;
mod attempt;
mod classify;
pub(crate) mod context;
mod dispatch;
pub(crate) mod error;
mod reasoning;
mod stream;

use context::{Conversion, RequestCtx};
use error::GatewayError;

/// 可缓存请求的响应头:HIT(命中)/ MISS(未命中,已写入缓存)。
pub(crate) const CACHE_HEADER: &str = "x-aikun-cache";

/// 响应头:请求追踪号(9.6),与 request_logs.request_id、span 同值。
pub(crate) const REQUEST_ID_HEADER: &str = "x-request-id";

/// 允许字节级透传的路径白名单(/v1/ 之后):都是 body 带 model 的 JSON 端点。
/// 不放行 files/batches 等无 model 的端点——无法按模型选路,且会把渠道
/// 凭证暴露给上游的账号级接口。multipart 端点(audio/*)同样不在此列。
const ALLOWED_PASSTHROUGH_PATHS: &[&str] =
    &["embeddings", "moderations", "images/generations", "rerank"];

/// Shared proxy pipeline for both client protocols (OpenAI / Anthropic).
///
/// Selects a provider, converts the request to the provider's native protocol
/// when needed, forwards it, and converts the response (JSON or SSE stream)
/// back to the client protocol. On retryable failures (transport errors,
/// timeouts, 408/429/5xx, and 401/403 which indicate a dead channel) the
/// request automatically fails over to the next available provider — but
/// only while nothing has been written to the client yet (9.4).
pub async fn proxy_completion(
    state: AppState,
    claims: Claims,
    auth_ctx: AuthContext,
    client_protocol: Protocol,
    body: Value,
    headers: &axum::http::HeaderMap,
) -> Response {
    pipeline_entry(
        state,
        claims,
        auth_ctx,
        Conversion::Standard,
        client_protocol,
        body,
        headers,
    )
    .await
}

/// 通用端点的管线入口(阶段 2 并入):字节级透传 = NoConversion +
/// OpenAiOnly + NoStream——不做协议转换,按 model 选路、应用模型映射、
/// 换渠道凭证原样转发,响应 JSON 原样回传。计费:响应 JSON 里有 usage
/// 就按价格表折算(embeddings 有),没有的(images/moderations)按 0 元
/// 记账,日志照常落库。
pub async fn passthrough_completion(
    state: AppState,
    claims: Claims,
    auth_ctx: AuthContext,
    path: String,
    body: Value,
    headers: &axum::http::HeaderMap,
) -> Response {
    if !ALLOWED_PASSTHROUGH_PATHS.contains(&path.as_str()) {
        // 白名单外:404(不进管线、不触上游;仍按 9.6 附 X-Request-Id)
        let resp = (
            StatusCode::NOT_FOUND,
            Json(protocol_error(
                Protocol::OpenAi,
                "not_found_error",
                &format!("Endpoint /v1/{} is not supported by this gateway", path),
            )),
        )
            .into_response();
        return with_request_id(resp, &uuid::Uuid::new_v4().to_string());
    }
    pipeline_entry(
        state,
        claims,
        auth_ctx,
        Conversion::Passthrough { path },
        Protocol::OpenAi,
        body,
        headers,
    )
    .await
}

/// 管线主体:准入(共用同一口径)→ 缓存 → 整体 deadline 内的候选迭代。
async fn pipeline_entry(
    state: AppState,
    claims: Claims,
    auth_ctx: AuthContext,
    conversion: Conversion,
    client_protocol: Protocol,
    body: Value,
    headers: &axum::http::HeaderMap,
) -> Response {
    // ---- request_id + span(9.6):入口生成,贯穿日志、落库与响应头 ----
    let request_id = uuid::Uuid::new_v4().to_string();
    let span = info_span!(
        "proxy_request",
        request_id = %request_id,
        protocol = client_protocol.as_str(),
        model = tracing::field::Empty,
        channel = tracing::field::Empty,
        cache_hit = tracing::field::Empty,
        ttft_ms = tracing::field::Empty,
        total_ms = tracing::field::Empty,
        status = tracing::field::Empty,
    );

    let model = extract_model(&body);
    // 热路径每请求日志用 debug 级:生产默认 info 级下保持安静,
    // 高并发时不至于让 stdout 日志 I/O 成为瓶颈。
    debug!(
        request_id = %request_id,
        "Proxy completion: protocol={} model={} user={}{}",
        client_protocol,
        model,
        claims.username,
        if auth_ctx.api_key_id.is_some() {
            " (api-key)"
        } else {
            ""
        }
    );

    let requested_model = model;
    let is_stream = !matches!(conversion, Conversion::Passthrough { .. })
        && body["stream"].as_bool().unwrap_or(false);

    // ---- 模型名规范化(忽略大小写) ----
    // 用户按任意大小写请求模型:请求名在网关已知模型(启用渠道的清单与映射
    // key)里只有一种写法时,后续一律按那种写法走——白名单、计费、渠道亲和、
    // 日志不会把大小写变体当成不同模型;请求体里的 model 同步改写,发往上游
    // 的就是规范写法。各渠道清单写法不一致时交不出唯一规范形,以及网关不
    // 认识的名字:保留原请求名(选路仍忽略大小写,上游写法由
    // apply_model_mapping 按被选中的渠道再定)。这份快照下面算整体 deadline
    // 还要用,不多查一次库。
    let snap = crate::channel::registry::shared()
        .current(&state.store)
        .await;
    let members = crate::model_groups::members(&state, &requested_model).await;
    let (target_model, group_error) = match members.as_deref() {
        Some(members) if !matches!(conversion, Conversion::Passthrough { .. }) => {
            if !admission::model_allowed(&auth_ctx.allowed_models, &requested_model)
                || !members
                    .iter()
                    .any(|model| admission::model_allowed(&auth_ctx.allowed_models, model))
            {
                (
                    requested_model.as_str(),
                    Some(GatewayError::ModelNotAllowed(requested_model.clone())),
                )
            } else {
                match crate::model_groups::first_ready_model(
                    &snap.entries(),
                    members,
                    &auth_ctx.allowed_models,
                    client_protocol,
                ) {
                    Some(target) => (target, None),
                    None => (
                        requested_model.as_str(),
                        Some(GatewayError::NoProvider(requested_model.clone())),
                    ),
                }
            }
        }
        Some(_) => (
            requested_model.as_str(),
            Some(GatewayError::NoProvider(requested_model.clone())),
        ),
        None => (requested_model.as_str(), None),
    };
    let model = snap
        .canonical_model(target_model)
        .unwrap_or_else(|| target_model.to_string());
    let mut body = body;
    if model != requested_model {
        debug!("Model resolved: '{}' → '{}'", requested_model, model);
        body["model"] = json!(model);
    }
    span.record("model", model.as_str());

    let request_type = conversion.request_type(client_protocol);

    // 与 attempt_loop 共享的已尝试渠道(按选择顺序):整体 deadline 取消
    // 在途尝试时,对最后在试渠道补记一次失败——被取消的尝试不会走任何
    // record_failure,不补记的话"假死"渠道在指标里完全隐形。入口持一份
    // 克隆,超时兜底在 ctx 已 Drop 后仍可回读。
    let tried_order = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let mut ctx = RequestCtx {
        request_id: request_id.clone(),
        user_id: claims.sub.clone(),
        api_key_id: auth_ctx.api_key_id.clone(),
        client_protocol,
        model: model.clone(),
        requested_model,
        from_model_group: members.is_some(),
        conversion,
        body,
        is_stream,
        tried_order: tried_order.clone(),
        concurrency_guard: None,
        cache_key: None,
        // 9.2:关停派生的子令牌——流转发循环 select 它;客户端断开经
        // 生成器 Drop 生效(见 stream 模块头注释)。
        cancel: state.shutdown.child_token(),
        span: span.clone(),
        started: Instant::now(),
    };

    // ---- 准入(全部拒绝路径都写失败日志,保证审计完整) ----
    // 缺 model:统一拒绝空串与 "unknown"(旧 chat 只拦 unknown、旧透传只拦
    // 空串,合并后取并集)。
    if model.is_empty() || model == "unknown" {
        return admission_reject(&state, &ctx, &span, GatewayError::MissingModel);
    }
    if let Some(error) = group_error {
        return admission_reject(&state, &ctx, &span, error);
    }
    // Enforce the API key's model whitelist (if any): exact match, or prefix
    // match when the entry ends with '*' (e.g. "claude-*" allows claude-*).
    if auth_ctx.allowed_models.is_some()
        && !admission::model_allowed(&auth_ctx.allowed_models, &model)
    {
        return admission_reject(
            &state,
            &ctx,
            &span,
            GatewayError::ModelNotAllowed(model.clone()),
        );
    }
    // 余额预检:余额 <= 0 直接 402 拒绝。放在 key 限额检查之前:余额不足
    // 应稳定返回 402,而不是先消耗 RPM 窗口与并发槽位、刷满限额后漂移成
    // 429。只做入口预检、不做预留金——并发在途请求仍可能把单请求扣成
    // 负数(用量先发生费用后结算),这是有意的取舍,扣费侧注释见
    // insert_request_log。
    // 周末额度豁免:北京时间周末窗口内请求 GLM-5.4 走
    // zcode 渠道下游 0 元记账——0 元请求不应被预存余额一刀切卡死。
    // GLM-5.3-Flash 活动已结束,工作日夜间不再豁免。条件与计费侧
    // upstream_free 同一真值函数;且要求存在
    // 活跃 zcode 渠道(选路才可能落入免费车道)。若 failover 最终落在
    // 非 zcode 渠道,计费照收、余额可负——与"并发在途可扣成负数"的
    // 既有取舍一致(扣费侧 insert_request_log 注释)。
    let free_lane_possible =
        aikun_channels::adapters::zcode::upstream_free(&model, chrono::Utc::now().timestamp())
            && has_active_zcode_channel(&state).await;
    if !free_lane_possible && !admission::has_positive_balance(&state, &claims.sub).await {
        return admission_reject(&state, &ctx, &span, GatewayError::InsufficientBalance);
    }
    // API key 的每分钟限流、每日 token 额度与并发上限(仅 /v1 的 key 调用;
    // JWT 会话无此概念)。并发槽位 guard 随 ctx 存活到响应完全结束。
    if let Some(key_id) = &auth_ctx.api_key_id {
        match admission::enforce_key_limits(&state, key_id).await {
            Err(msg) => {
                return admission_reject(&state, &ctx, &span, GatewayError::KeyLimit(msg));
            }
            Ok(guard) => ctx.concurrency_guard = guard,
        }
    }

    // ---- 响应缓存:准入全部通过后才查,命中时不触达任何上游,但照常
    // 记日志(按 AIKUN_CACHE_HIT_BILLING 计费)。透传端点不缓存。 ----
    if matches!(ctx.conversion, Conversion::Standard) {
        ctx.cache_key = state.cache.key_for(
            client_protocol,
            &claims.sub,
            auth_ctx.api_key_id.as_deref(),
            &ctx.body,
            headers,
        );
    }
    if let Some(key) = &ctx.cache_key
        && let Some(mut hit) = state.cache.get(key).await
    {
        debug!(
            request_id = %request_id,
            "Cache hit: protocol={} model={} user={}",
            client_protocol, model, claims.username
        );
        span.record("cache_hit", true);
        // 缓存键按规范写法计算,大小写变体共用一条缓存;回显的模型名跟随
        // 本次请求的写法(与未命中路径回写 requested_model 同口径)。
        if hit.body.get("model").is_some_and(|v| v.is_string()) {
            hit.body["model"] = json!(ctx.requested_model);
        }
        crate::billing::ledger::record_cache_hit(
            &state,
            &request_id,
            claims.sub.clone(),
            auth_ctx.api_key_id.clone(),
            &model,
            &request_type,
            hit.usage,
            state.cache.hit_billing == crate::config::CacheHitBilling::Full,
        )
        .await;
        span.record("total_ms", 0u64);
        span.record("status", 200u16);
        // ctx(含并发槽位)在此 drop,槽位归还。
        return with_request_id(
            (StatusCode::OK, [(CACHE_HEADER, "HIT")], Json(hit.body)).into_response(),
            &request_id,
        );
    }
    span.record("cache_hit", false);

    // ---- 整体 deadline ----
    // 单次尝试的超时取全局与渠道级 timeout_secs 的较大者:渠道允许配到
    // 600s,整体 deadline 若只按全局值算会把它静默截断。取值走渠道拓扑
    // 快照(roadmap 阶段 3;与旧 SELECT MAX(timeout_secs) WHERE is_active=1
    // 同值)——就是上面规范化模型名时拿到的那份,不多查一次库。
    let max_channel_timeout = snap.max_timeout_secs();
    let per_attempt_secs = state
        .config
        .request_timeout_secs
        .max(max_channel_timeout.max(0) as u64);
    let max_attempts = state.config.max_retries.max(1);
    // 重试循环外包整体超时:避免 max_attempts × 单渠道超时让一次请求挂
    // 数分钟,超时按 504 返回并写失败日志。下限 300s;若单次超时 × 尝试
    // 次数超过下限则随之放大,保证全局与渠道级超时配置都实际生效。
    let overall_timeout = std::time::Duration::from_secs(300).max(std::time::Duration::from_secs(
        max_attempts as u64 * per_attempt_secs + 15,
    ));

    let req_start = ctx.started;
    match tokio::time::timeout(overall_timeout, dispatch::attempt_loop(state.clone(), ctx)).await {
        Ok(resp) => {
            // 非流式:响应即终点,此处打总耗时与状态;流式的两个字段由
            // stream 模块的记账收尾在流真正结束时打(生成器持有 ctx.span)。
            if !is_stream {
                span.record("total_ms", req_start.elapsed().as_millis() as u64);
                span.record("status", resp.status().as_u16());
            }
            with_request_id(resp, &request_id)
        }
        Err(_) => {
            let total_ms = req_start.elapsed().as_millis() as u64;
            span.record("total_ms", total_ms);
            span.record("status", 504u16);
            warn!(
                request_id = %request_id,
                "Overall retry deadline ({}s) exceeded: model={} attempts={}",
                overall_timeout.as_secs(),
                model,
                max_attempts
            );
            let last_provider = tried_order.lock().ok().and_then(|t| t.last().cloned());
            if let Some(pid) = last_provider.clone() {
                spawn_record_failure(
                    state.store.clone(),
                    pid,
                    req_start.elapsed().as_millis() as f64,
                    0,
                    state.config.auto_disable_threshold,
                    true,
                );
            }
            let err = GatewayError::OverallTimeout(overall_timeout.as_secs());
            crate::billing::ledger::spawn_request_log(
                &state,
                crate::billing::ledger::RequestLogParams::failure(
                    &request_id,
                    claims.sub.clone(),
                    auth_ctx.api_key_id.clone(),
                    last_provider,
                    &model,
                    &request_type,
                    req_start.elapsed().as_millis() as i32,
                    504,
                    err.log_message(),
                ),
            );
            with_request_id(err.into_response(client_protocol), &request_id)
        }
    }
}

/// 准入拒绝:写失败日志(零延迟、零用量)+ span 状态 + 错误响应。
fn admission_reject(
    state: &AppState,
    ctx: &RequestCtx,
    span: &tracing::Span,
    err: GatewayError,
) -> Response {
    span.record("status", err.status_code().as_u16());
    crate::billing::ledger::spawn_request_log(
        state,
        crate::billing::ledger::RequestLogParams::failure(
            &ctx.request_id,
            ctx.user_id.clone(),
            ctx.api_key_id.clone(),
            None,
            &ctx.model,
            &ctx.request_type(),
            0,
            err.log_status(),
            err.log_message(),
        ),
    );
    with_request_id(err.into_response(ctx.client_protocol), &ctx.request_id)
}

/// 给响应挂 `X-Request-Id`(9.6):所有 /v1 出口(成功、错误、SSE)统一。
fn with_request_id(mut resp: Response, request_id: &str) -> Response {
    if let Ok(v) = request_id.parse() {
        resp.headers_mut().insert(REQUEST_ID_HEADER, v);
    }
    resp
}

/// 按渠道自己的规矩定发往上游的模型名(用户侧模型名忽略大小写):
/// 1. 渠道模型清单里与请求名忽略大小写相同的写法——清单写 `MiniMax-M3`、
///    用户请求 `minimax-m3`,发出去的就是 `MiniMax-M3`;
/// 2. 渠道的模型映射:精确 key → 忽略大小写的精确 key → 最长前缀 key
///    (区分大小写)→ 最长前缀 key(忽略大小写);命中即换成映射值。
///
/// 两步都没命中则原样(非字符串的 model 不动)。
pub(crate) fn apply_model_mapping(provider: &crate::models::Provider, upstream_body: &mut Value) {
    let Some(current) = upstream_body["model"].as_str().map(str::to_string) else {
        return;
    };
    let models: Vec<String> = serde_json::from_str(&provider.models).unwrap_or_default();
    let mut resolved = models
        .iter()
        .find(|m| aikun_store::pricing::model_names_equal(m, &current))
        .cloned()
        .unwrap_or(current);
    let mapping: std::collections::HashMap<String, String> =
        serde_json::from_str(&provider.model_mapping).unwrap_or_default();
    // Exact match first, then the longest matching prefix key (deterministic,
    // unlike iterating a HashMap and taking the first prefix hit); both steps
    // fall back to a case-insensitive comparison.
    if !mapping.is_empty() {
        let mapped = mapping
            .get(&resolved)
            .or_else(|| {
                mapping
                    .iter()
                    .find(|(k, _)| aikun_store::pricing::model_names_equal(k, &resolved))
                    .map(|(_, v)| v)
            })
            .or_else(|| longest_prefix_key(&mapping, &resolved, false))
            .or_else(|| longest_prefix_key(&mapping, &resolved, true));
        if let Some(target) = mapped {
            debug!("Model mapping: '{}' → '{}'", resolved, target);
            resolved = target.clone();
        }
    }
    if upstream_body["model"] != json!(resolved) {
        upstream_body["model"] = json!(resolved);
    }
}

/// 映射表里作为 `current` 前缀的最长非空 key 对应的映射值(无则 None);
/// `ignore_case` 为真时按小写等价比较前缀。长度相同的 key 再按字典序
/// 取大,不随 HashMap 迭代顺序漂移。
fn longest_prefix_key<'a>(
    mapping: &'a std::collections::HashMap<String, String>,
    current: &str,
    ignore_case: bool,
) -> Option<&'a String> {
    mapping
        .iter()
        .filter(|(k, _)| !k.is_empty())
        .filter(|(k, _)| {
            if ignore_case {
                aikun_store::pricing::model_name_starts_with(current, k)
            } else {
                current.starts_with(k.as_str())
            }
        })
        .max_by(|(ka, _), (kb, _)| (ka.len(), ka.as_str()).cmp(&(kb.len(), kb.as_str())))
        .map(|(_, v)| v)
}

/// 读取上游 JSON 响应体(8MB 上限),错误转成对话路径的英文文案。
/// 统一实现见 [`crate::channel::transport::read_json_limited`]。
pub(crate) async fn read_json_limited(resp: reqwest::Response) -> Result<Value, String> {
    crate::channel::transport::read_json_limited(resp, crate::channel::transport::MAX_RESP_BODY)
        .await
        .map_err(|e| e.to_string())
}

/// 截断 JSON 值用于日志/审计:上游错误信封可能很大,只保留前 200 字符。
fn truncate_json(v: &Value) -> String {
    let s = serde_json::to_string(v).unwrap_or_default();
    s.chars().take(200).collect()
}

/// 是否存在活跃的 zcode 渠道(闲时免费车道豁免的前提;查询失败按无处理,
/// fail-closed——预检回到原口径)。
async fn has_active_zcode_channel(state: &AppState) -> bool {
    matches!(
        state.store.channels.active_channels().await.map(|chans| {
            chans
                .iter()
                .any(|c| c.channel_kind.trim() == aikun_channels::adapters::zcode::KIND)
        }),
        Ok(true)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Provider;

    fn provider_with_mapping(mapping: &str) -> Provider {
        Provider {
            credit_balance: None,
            cooldown_until: None,
            cooldown_kind: String::new(),
            cooldown_reason: String::new(),
            cooldown_failures: 0,
            rate_limit_cooldown_secs: 0,
            quota_cooldown_secs: 0,
            daily_token_budget: 0,
            monthly_token_budget: 0,
            id: "p".into(),
            name: "p".into(),
            provider_type: "openai".into(),
            openai_base_url: "http://x".into(),
            anthropic_base_url: "http://x".into(),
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
            model_mapping: mapping.into(),
            consecutive_failures: 0,
            disabled_reason: String::new(),
            protocols: "[\"openai\"]".into(),
            default_protocol: "openai".into(),
            note: String::new(),
            website_url: String::new(),
            channel_kind: String::new(),
            balance_url: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn mapping_exact_match_wins() {
        let p = provider_with_mapping(r#"{"gpt-4": "real-gpt-4", "gpt-": "fallback"}"#);
        let mut body = json!({"model": "gpt-4"});
        apply_model_mapping(&p, &mut body);
        assert_eq!(body["model"], "real-gpt-4");
    }

    #[test]
    fn mapping_longest_prefix_wins() {
        let p = provider_with_mapping(
            r#"{"gpt-": "short", "gpt-4o": "six-chars", "gpt-4": "five-chars"}"#,
        );
        // "gpt-4o" (len 6) beats "gpt-4" (len 5) beats "gpt-" (len 4).
        let mut body = json!({"model": "gpt-4o-mini"});
        apply_model_mapping(&p, &mut body);
        assert_eq!(body["model"], "six-chars");

        let mut body = json!({"model": "gpt-4-turbo"});
        apply_model_mapping(&p, &mut body);
        assert_eq!(body["model"], "five-chars");
    }

    #[test]
    fn mapping_empty_key_never_matches() {
        let p = provider_with_mapping(r#"{"": "catch-all"}"#);
        let mut body = json!({"model": "anything"});
        apply_model_mapping(&p, &mut body);
        assert_eq!(body["model"], "anything");
    }

    #[test]
    fn mapping_no_match_or_malformed_is_noop() {
        let p = provider_with_mapping(r#"{"claude-": "x"}"#);
        let mut body = json!({"model": "gpt-4"});
        apply_model_mapping(&p, &mut body);
        assert_eq!(body["model"], "gpt-4");

        let p = provider_with_mapping("not json");
        apply_model_mapping(&p, &mut body);
        assert_eq!(body["model"], "gpt-4");

        let p = provider_with_mapping("");
        apply_model_mapping(&p, &mut body);
        assert_eq!(body["model"], "gpt-4");
    }

    /// 渠道清单的写法即渠道的规矩:用户请求忽略大小写命中清单时,发往上游
    /// 的是清单里的写法(没有映射也一样);清单里没有的名字原样。
    #[test]
    fn upstream_model_follows_channel_list_spelling() {
        let mut p = provider_with_mapping("");
        p.models = r#"["MiniMax-M3","GLM-5.3"]"#.into();
        let mut body = json!({"model": "minimax-m3"});
        apply_model_mapping(&p, &mut body);
        assert_eq!(body["model"], "MiniMax-M3");
        let mut body = json!({"model": "GLM-5.3"});
        apply_model_mapping(&p, &mut body);
        assert_eq!(body["model"], "GLM-5.3");
        // 清单里没有(只靠选路的忽略大小写前缀命中或未知模型):不改写
        let mut body = json!({"model": "MINIMAX-M3-FLASH"});
        apply_model_mapping(&p, &mut body);
        assert_eq!(body["model"], "MINIMAX-M3-FLASH");
        // model 不是字符串:不动
        let mut body = json!({"model": 7});
        apply_model_mapping(&p, &mut body);
        assert_eq!(body["model"], 7);
    }

    /// 映射的精确 key 与前缀 key 都忽略大小写;精确(含忽略大小写)仍优先于
    /// 前缀,前缀仍取最长。
    #[test]
    fn mapping_matches_ignoring_case() {
        let p = provider_with_mapping(
            r#"{"gpt-4": "exact", "GPT-4O": "ci-exact", "claude-": "prefix"}"#,
        );
        let mut body = json!({"model": "GPT-4"});
        apply_model_mapping(&p, &mut body);
        assert_eq!(body["model"], "exact", "精确 key 忽略大小写");
        let mut body = json!({"model": "gpt-4o"});
        apply_model_mapping(&p, &mut body);
        assert_eq!(body["model"], "ci-exact", "精确 key 优先于前缀");
        let mut body = json!({"model": "CLAUDE-3-OPUS"});
        apply_model_mapping(&p, &mut body);
        assert_eq!(body["model"], "prefix", "前缀 key 忽略大小写");
    }

    /// 清单写法先于映射:请求名先改成清单里的写法,再按映射 key 匹配。
    #[test]
    fn list_spelling_applies_before_mapping() {
        let mut p = provider_with_mapping(r#"{"MiniMax-M3": "upstream-m3"}"#);
        p.models = r#"["MiniMax-M3"]"#.into();
        let mut body = json!({"model": "MINIMAX-M3"});
        apply_model_mapping(&p, &mut body);
        assert_eq!(body["model"], "upstream-m3");
    }

    /// 9.6:所有出口都带 X-Request-Id。
    #[test]
    fn with_request_id_sets_header() {
        let resp = with_request_id(
            (StatusCode::OK, Json(json!({"ok": 1}))).into_response(),
            "0b0f0f0f-1111-2222-3333-444444444444",
        );
        assert_eq!(
            resp.headers().get("x-request-id").unwrap(),
            "0b0f0f0f-1111-2222-3333-444444444444"
        );
    }

    /// 透传白名单:旧四端点放行,其余(含 audio 多部分端点)拒绝。
    #[test]
    fn passthrough_whitelist_unchanged() {
        for allowed in ["embeddings", "moderations", "images/generations", "rerank"] {
            assert!(ALLOWED_PASSTHROUGH_PATHS.contains(&allowed));
        }
        for denied in [
            "files",
            "audio/transcriptions",
            "batches",
            "chat/completions",
        ] {
            assert!(!ALLOWED_PASSTHROUGH_PATHS.contains(&denied));
        }
    }
}
