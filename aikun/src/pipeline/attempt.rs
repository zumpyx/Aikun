//! 单次尝试(阶段 2 拆分出的第二个可单测单元):对一条已选定的渠道执行
//! (OAuth 托管渠道先换 access token →)协议转换 → 发送 → 响应分流(非流式 /
//! 流式移交 / 失败)。
//!
//! 失败出口统一为 [`GatewayError`](已记账、已计渠道健康),是否换渠道
//! 由候选迭代(`dispatch::attempt_loop`)依据 [`crate::pipeline::classify`]
//! 的硬边界判定——本单元不做任何重试决策。唯一的例外是凭证托管渠道的
//! 上游 401:丢弃缓存的 access token 强制换发一次并重发(access token 可能
//! 被上游提前吊销而本地缓存未到期);仍 401 再走原失败分支。

use std::sync::Arc;
use std::time::Instant;

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use tracing::{debug, warn};

use serde_json::Value;

use crate::AppState;
use crate::billing::ledger::{RequestLogParams, request_log_sync_billable, spawn_request_log};
use crate::channel::oauth::{CredentialError, RELOGIN_HINT, TokenManager};
use crate::channel::selector::{
    spawn_pin_channel, spawn_record_failure, spawn_record_failure_with_reason, spawn_record_result,
};
use crate::channel::transport::{SendFailure, provider_secrets, send_raw, send_request};
use crate::models::Provider;
use crate::pipeline::GatewayError;
use crate::pipeline::context::RequestCtx;
use crate::pipeline::dispatch::AttemptState;
use crate::pipeline::error::transport_log_message;
use crate::pipeline::stream::{StreamHandoff, idle_timeout};
use aikun_protocol::{
    Protocol, convert_request, convert_response, extract_usage_any, valid_response_shape,
};

/// 单次尝试的出口。
pub(crate) enum AttemptOutcome {
    /// 最终客户端响应(非流式成功 / 致命错误已整形),候选迭代直接返回。
    Done(Response),
    /// 流式候选:上游 200 + SSE 头。调用方(候选迭代)先过首事件闸门
    /// (`stream::first_event_gate`)——首个事件之前上游就断流 / 空流 / 超时
    /// 的,回到候选迭代换渠道;过了闸门才把整个 ctx move 进 SSE 生成器。
    /// 移交之后**不存在**再尝试的分支(9.4)。
    Stream {
        resp: reqwest::Response,
        /// 流转发单元要用的渠道侧参数。
        handoff: StreamHandoff,
    },
    /// 本渠道失败(失败日志与渠道健康已记),交候选迭代分类。
    Failed(GatewayError),
}

/// 对 `provider` 执行一次上游尝试。`state` 是循环共享的记账去重集
/// (`failure_counted`,防止重试放大 consecutive_failures)。
pub(crate) async fn single_attempt(
    state: &AppState,
    ctx: &RequestCtx,
    provider: &Provider,
    attempts: &mut AttemptState,
) -> AttemptOutcome {
    let threshold = state.config.auto_disable_threshold;
    let started = Instant::now();

    // ---- OAuth 托管渠道:发送前换 access token ----
    // 渠道行 api_key 存的是 refresh token;换成内存缓存的 access token 副本,
    // 之后的脱敏 / 发送 / 失败处理一律用副本(下文的 `provider`),凭证
    // 管理器只认行内形态(`row`)。放在协议选择之前,标准与透传两个分支
    // 都覆盖到。
    let oauth = TokenManager::shared();
    let authed = if oauth.is_managed(provider) {
        match oauth
            .provider_with_token(&state.store, provider, &state.clients)
            .await
        {
            Ok(p) => Some(p),
            Err(e) => return credential_failure(state, ctx, provider, attempts, &e, started),
        }
    } else {
        None
    };
    let row = provider;
    let row_key = row.api_key.clone();
    let provider = authed.as_ref().unwrap_or(row);
    // 脱敏材料:副本的 access token、代理 userinfo,以及行内的 refresh token
    // (换发后副本里已没有它,但上游错误体 / 日志仍可能回显)。
    let mut secrets = provider_secrets(provider);
    if authed.is_some() && !row_key.is_empty() && !secrets.contains(&row_key) {
        secrets.push(row_key);
    }

    // ---- 协议选择与上游体构造 ----
    // 透传模式:无转换,恒按 OpenAI(字节级转发无法跨协议);标准模式按
    // 渠道声明选协议。
    let (provider_protocol, mut upstream_body) = match &ctx.conversion {
        crate::pipeline::context::Conversion::Passthrough { .. } => {
            let mut upstream_body = ctx.body.clone();
            super::apply_model_mapping(provider, &mut upstream_body);
            (Protocol::OpenAi, upstream_body)
        }
        crate::pipeline::context::Conversion::Standard => {
            let provider_protocol =
                crate::models::upstream_protocol_for(provider, ctx.client_protocol);
            let mut upstream_body =
                convert_request(&ctx.body, ctx.client_protocol, provider_protocol);
            super::apply_model_mapping(provider, &mut upstream_body);
            (provider_protocol, upstream_body)
        }
    };
    // 思考模式的上游(DeepSeek 等)要求把推理连同 tool_calls 传回去:客户端按别的
    // 协议对话、没把 `reasoning_content` 带回来的,按 tool_call id 补上
    // (见 [`super::reasoning`])。
    if provider_protocol == Protocol::OpenAi {
        let patched = super::reasoning::restore(provider, &mut upstream_body);
        if patched > 0 {
            debug!(
                request_id = %ctx.request_id,
                "Restored reasoning_content on {patched} tool-call message(s) for provider {}",
                provider.name
            );
        }
    }
    let adapter = aikun_channels::adapter_for(provider);

    debug!(
        request_id = %ctx.request_id,
        "Routing '{}' ({} client) → provider '{}' ({} upstream, health={} latency={}ms)",
        ctx.model,
        ctx.client_protocol,
        provider.name,
        provider_protocol,
        provider.health_status,
        provider.latency_ms as i64
    );

    // ---- 发送 ----
    // 托管渠道的上游 401 要重发一次,而 send_* 会把上游体 move 掉:先克隆。
    let body_for_retry = authed.as_ref().map(|_| upstream_body.clone());
    let send = send_upstream(state, ctx, provider, provider_protocol, upstream_body).await;
    let (resp, latency) = match send {
        Ok(v) => v,
        Err(f) => {
            // 适配器合成的限流/额度失败(如 Qoder 平台排队 429):按上游
            // 限流/额度处理——冷却该渠道并换渠道,不在同一渠道等待/重试。
            if let Some(kind) = crate::channel::cooldown::classify(f.status, &f.body) {
                return sent_failure_cooldown(state, ctx, provider, attempts, kind, f, &secrets);
            }
            return transport_failure(
                state,
                ctx,
                provider,
                attempts,
                f.status,
                f.latency_ms,
                f.detail,
            );
        }
    };
    let mut resp = resp;
    let mut latency = latency;

    // ---- OAuth 托管渠道的上游 401:丢弃缓存强制换发一次,重发一次 ----
    // access token 可能被上游提前吊销(本地缓存尚未到期)。被拦下的首次 401
    // 不进失败分支、不计健康;换发本身失败才走凭证失败出口。传入刚被拒的
    // access token:同一个 token 的并发 401 只换发一次,后来者直接拿新 token。
    let mut retried: Option<Provider> = None;
    if authed.is_some() && resp.status().as_u16() == 401 {
        warn!(
            request_id = %ctx.request_id,
            "Upstream 401 from OAuth-managed provider {}: refreshing access token and retrying once",
            provider.name
        );
        match oauth
            .force_refresh(&state.store, row, &state.clients, &provider.api_key)
            .await
        {
            Ok(token) => {
                let mut again = row.clone();
                again.api_key = token;
                secrets.push(again.api_key.clone());
                let body = body_for_retry.expect("托管渠道已为重发克隆上游体");
                match send_upstream(state, ctx, &again, provider_protocol, body).await {
                    Ok((r, l)) => {
                        resp = r;
                        latency = l;
                        retried = Some(again);
                    }
                    Err(f) => {
                        return transport_failure(
                            state,
                            ctx,
                            &again,
                            attempts,
                            f.status,
                            f.latency_ms,
                            f.detail,
                        );
                    }
                }
            }
            Err(e) => return credential_failure(state, ctx, provider, attempts, &e, started),
        }
    }
    let provider = retried.as_ref().unwrap_or(provider);

    let status = resp.status().as_u16();
    // 每次上游响应都记录 rate-limit 头(成功 / 失败都算):剩余量进入
    // 容量调度,remaining=0 时立刻冷却到 reset 时间。
    let header_exhaustion = crate::channel::capacity::observe_headers(&provider.id, resp.headers());

    // ---- 200:成功路径(非流式)或流式移交 ----
    if status == 200 {
        if let Some(ex) = &header_exhaustion {
            let until = ex.until.unwrap_or_else(|| {
                chrono::Utc::now()
                    + chrono::Duration::seconds(state.config.rate_limit_cooldown_secs as i64)
            });
            crate::channel::cooldown::spawn_apply_until(
                state,
                provider,
                ex.kind,
                until,
                format!("容量耗尽: {}", ex.reason),
            );
        }
        if !ctx.is_stream {
            return non_stream_success(
                state,
                ctx,
                provider,
                provider_protocol,
                &adapter,
                resp,
                latency,
                attempts,
            )
            .await;
        }
        // 流式:上游必须以 SSE 回应。部分网关对流式请求返回 200 + JSON
        // 错误体(限流/鉴权失败),直接移交会把错误 JSON 当数据帧转发并按
        // 成功记账。
        let is_sse = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.to_ascii_lowercase().contains("text/event-stream"))
            .unwrap_or(false);
        if !is_sse {
            let (client_msg, detail) = match super::read_json_limited(resp).await {
                Ok(resp_body) => (
                    "upstream answered a stream request with a non-SSE body".to_string(),
                    format!(
                        "upstream answered a stream request with a non-SSE body: {}",
                        super::truncate_json(&resp_body)
                    ),
                ),
                Err(m) => (m.clone(), m),
            };
            // 9.8:上游体可能回显渠道凭证,进日志前先脱敏。
            let detail = crate::channel::transport::redact_secrets(
                &detail,
                &secrets.iter().map(String::as_str).collect::<Vec<_>>(),
            );
            warn!(
                request_id = %ctx.request_id,
                "Upstream 200 from provider {} but not an SSE stream: {} — failing over",
                provider.name, detail
            );
            return bad_body_failure(
                state, ctx, provider, latency, attempts, client_msg, detail, &secrets,
            );
        }
        // 流式不在此记录成功:流结束时统一记一次(见 stream 模块),避免
        // 指标重复或自相矛盾。渠道亲和在交出 SSE 时就钉上:上游已经接受
        // 了这条对话;首事件之前断流或流中途失败都不改钉,下一次仍先试
        // 这个渠道(被熔断冷却时选路自然跳过)。
        spawn_pin_channel(
            state.store.clone(),
            ctx.api_key_id.clone(),
            ctx.model.clone(),
            provider.id.clone(),
        );
        ctx.span.record("channel", provider.name.as_str());
        // 移交:整个 ctx 将被候选迭代 move 进 SSE 生成器。
        return AttemptOutcome::Stream {
            resp,
            handoff: StreamHandoff {
                adapter,
                provider_protocol,
                provider_id: provider.id.clone(),
                idle: idle_timeout(state, provider.timeout_secs),
                started,
            },
        };
    }

    // ---- 上游返回 HTTP 错误 ----
    // Retry-After 要在读走响应体之前取;错误体读取后仍可用于判断是限流
    // 还是额度不足。
    let retry_after = crate::channel::cooldown::retry_after_secs(resp.headers());
    let err_body: serde_json::Value = super::read_json_limited(resp)
        .await
        .unwrap_or_else(|_| serde_json::json!({"error": {"message": "upstream error"}}));
    // 上游嫌没把推理传回来:记住它要这个字段(见 `reasoning`)。
    super::reasoning::note_required_if_rejected(&provider.id, status, &err_body);
    let cooldown_kind = crate::channel::cooldown::classify(status, &err_body);
    // 上游错误体里给出了明确的重置时间(ZCode「限额将在 ... 重置」等)时,
    // 冷却到重置时间而不是只冷却默认时长,避免在额度用尽期间反复撞同一错误。
    let body_reset = crate::channel::cooldown::reset_at_from_body(&err_body, chrono::Utc::now());
    let error = GatewayError::upstream(
        err_body,
        status,
        ctx.client_protocol,
        ctx.is_passthrough(),
        &secrets,
    );
    // 托管渠道的 401/403:换发成功后上游仍拒,说明账号侧已不认这份登录,
    // 禁用原因与日志写明重新在线登录(客户端响应照旧掩码为 502)。
    // 额度类 403 不是凭证失效:由下方冷却路径处理,不自动禁用。
    let relogin = authed.is_some() && (status == 401 || status == 403) && cooldown_kind.is_none();
    // 4xx 大多是我们发的请求不被上游接受(模型不可用、头不全、参数不合规),
    // 只记 "upstream error" 没法定位;把上游体(已脱敏)截一段一起记下来。
    let snippet = upstream_snippet(&error, status);
    let log_message = if relogin {
        Some(format!(
            "oauth credentials rejected by upstream: {RELOGIN_HINT}"
        ))
    } else {
        match (error.log_message(), &snippet) {
            (Some(m), Some(s)) => Some(format!("{m} | 上游响应: {s}")),
            (m, None) => m,
            (None, Some(s)) => Some(format!("上游响应: {s}")),
        }
    };
    warn!(
        request_id = %ctx.request_id,
        "Upstream error: model={} provider={} status={} msg={}",
        ctx.model,
        provider.name,
        status,
        log_message.clone().unwrap_or_default()
    );
    if let Some(kind) = cooldown_kind {
        // 限流/额度不足:进入临时冷却并到期自动恢复,不计连败、不禁用。
        let reason = match &snippet {
            Some(s) => format!("上游返回 {status} ({}): {s}", kind.as_str()),
            None => format!("上游返回 {status} ({})", kind.as_str()),
        };
        let now = chrono::Utc::now();
        let mut until = now
            + chrono::Duration::seconds(crate::channel::cooldown::effective_secs(
                kind,
                provider,
                state.config.rate_limit_cooldown_secs,
                state.config.quota_cooldown_secs,
                retry_after,
            ) as i64);
        if let Some(t) = body_reset {
            until = until.max(t);
        }
        if let Some(t) = header_exhaustion.as_ref().and_then(|e| e.until) {
            until = until.max(t);
        }
        crate::channel::cooldown::spawn_apply_failure_until(state, provider, kind, until, reason);
        if status == 403 {
            // 额度类 403 误触「401/403 立即禁用」是旧行为的风险点;按
            // 上游故障只记 EMA、不计连败(0 + count=false 不累加),不禁用。
            spawn_record_failure_with_reason(
                state.store.clone(),
                provider.id.clone(),
                latency,
                0,
                threshold,
                false,
                None,
            );
        } else {
            spawn_record_failure_with_reason(
                state.store.clone(),
                provider.id.clone(),
                latency,
                status,
                threshold,
                attempts.failure_counted.insert(provider.id.clone()),
                None,
            );
        }
    } else {
        spawn_record_failure_with_reason(
            state.store.clone(),
            provider.id.clone(),
            latency,
            status,
            threshold,
            attempts.failure_counted.insert(provider.id.clone()),
            relogin.then_some(RELOGIN_HINT),
        );
    }
    spawn_request_log(
        state,
        RequestLogParams::failure(
            &ctx.request_id,
            ctx.user_id.clone(),
            ctx.api_key_id.clone(),
            Some(provider.id.clone()),
            &ctx.model,
            &ctx.request_type(),
            latency as i32,
            status as i32,
            log_message,
        ),
    );
    AttemptOutcome::Failed(error)
}

/// 按转换模式把 `upstream_body` 发给 `provider`(透传走字节级透传,标准走
/// 适配器发送)。首次发送与 OAuth 托管渠道 401 后的重发共用这一处。
async fn send_upstream(
    state: &AppState,
    ctx: &RequestCtx,
    provider: &Provider,
    provider_protocol: Protocol,
    upstream_body: Value,
) -> Result<(reqwest::Response, f64), SendFailure> {
    match &ctx.conversion {
        crate::pipeline::context::Conversion::Passthrough { path } => {
            send_raw(
                &state.clients,
                provider,
                path,
                &upstream_body,
                state.config.request_timeout_secs,
                state.config.connect_timeout_secs,
                state.config.ttfb_timeout_secs,
            )
            .await
        }
        crate::pipeline::context::Conversion::Standard => {
            let bm_token = bm_token_of(&state.store, provider).await;
            send_request(
                &state.clients,
                provider,
                provider_protocol,
                upstream_body,
                ctx.is_stream,
                state.config.request_timeout_secs,
                state.config.connect_timeout_secs,
                state.config.ttfb_timeout_secs,
                true, // 真实转发允许 off-peak 取号(每日限额的正当消费者)
                bm_token.as_deref(),
            )
            .await
        }
    }
}

/// 传输失败出口:渠道健康记一次失败 + 失败日志(带根因)+ 合成 502(可换渠道)。
/// `detail` 是 [`crate::channel::transport::describe_error`] 的产物或超时说明
/// (已剥 URL):随失败日志落库,分清 DNS / 连接被拒 / 超时。
/// 适配器 SendFailure 里已经是明确的限流/额度失败:与上游 HTTP 429 同口径
/// ——冷却(等待秒数/重置时间/渠道默认)、按 429 记 EMA(不计连败)、失败日志,
/// 然后交给候选迭代换下一个渠道。
#[allow(clippy::too_many_arguments)]
fn sent_failure_cooldown(
    state: &AppState,
    ctx: &RequestCtx,
    provider: &Provider,
    attempts: &mut AttemptState,
    kind: crate::channel::cooldown::CooldownKind,
    f: SendFailure,
    secrets: &[String],
) -> AttemptOutcome {
    let status = f.status;
    let now = chrono::Utc::now();
    let body_reset = crate::channel::cooldown::reset_at_from_body(&f.body, now);
    let mut until = now
        + chrono::Duration::seconds(crate::channel::cooldown::effective_secs(
            kind,
            provider,
            state.config.rate_limit_cooldown_secs,
            state.config.quota_cooldown_secs,
            f.retry_after_secs,
        ) as i64);
    if let Some(t) = body_reset {
        until = until.max(t);
    }
    let error = GatewayError::upstream(
        f.body,
        status,
        ctx.client_protocol,
        ctx.is_passthrough(),
        secrets,
    );
    let snippet = upstream_snippet(&error, status);
    let log_message = match (error.log_message(), &snippet) {
        (Some(m), Some(s)) => Some(format!("{m} | 上游响应: {s}")),
        (m, None) => m,
        (None, Some(s)) => Some(format!("上游响应: {s}")),
    };
    let reason = match &snippet {
        Some(s) => format!("上游返回 {status} ({}): {s}", kind.as_str()),
        None => format!("{} 限流/排队: {}", provider.name, f.detail),
    };
    warn!(
        request_id = %ctx.request_id,
        "Upstream send failed: model={} provider={} status={} msg={} — failing over",
        ctx.model,
        provider.name,
        status,
        log_message.clone().unwrap_or_default()
    );
    crate::channel::cooldown::spawn_apply_failure_until(state, provider, kind, until, reason);
    if status == 403 {
        spawn_record_failure_with_reason(
            state.store.clone(),
            provider.id.clone(),
            f.latency_ms,
            0,
            state.config.auto_disable_threshold,
            false,
            None,
        );
    } else {
        spawn_record_failure_with_reason(
            state.store.clone(),
            provider.id.clone(),
            f.latency_ms,
            status,
            state.config.auto_disable_threshold,
            attempts.failure_counted.insert(provider.id.clone()),
            None,
        );
    }
    spawn_request_log(
        state,
        RequestLogParams::failure(
            &ctx.request_id,
            ctx.user_id.clone(),
            ctx.api_key_id.clone(),
            Some(provider.id.clone()),
            &ctx.model,
            &ctx.request_type(),
            f.latency_ms as i32,
            status as i32,
            log_message,
        ),
    );
    AttemptOutcome::Failed(error)
}

fn transport_failure(
    state: &AppState,
    ctx: &RequestCtx,
    provider: &Provider,
    attempts: &mut AttemptState,
    status: u16,
    latency: f64,
    detail: String,
) -> AttemptOutcome {
    let error = GatewayError::transport_with_log(transport_log_message(&detail));
    AttemptOutcome::Failed(record_transport_failure(
        state, ctx, provider, attempts, status, latency, &error,
    ))
}

/// 首事件闸门的失败出口:上游已回 200+SSE 头,但第一条完整事件之前就断流 /
/// 空流 / 超时(见 `stream::first_event_gate`)。此刻还没向客户端写出任何字节,
/// 与传输失败同口径——记渠道健康、带根因的失败日志、可换渠道的 502;不走
/// 流内错误帧,也不会给客户端一个"200 之后才报错"的响应。
pub(crate) fn stream_start_failure(
    state: &AppState,
    ctx: &RequestCtx,
    provider: &Provider,
    attempts: &mut AttemptState,
    // 本次尝试的起点:闸门等待的时间计入延迟。
    started: Instant,
    detail: &str,
) -> GatewayError {
    let error = GatewayError::transport_with_log(format!(
        "upstream stream error before first event: {detail}"
    ));
    record_transport_failure(
        state,
        ctx,
        provider,
        attempts,
        502,
        started.elapsed().as_millis() as f64,
        &error,
    )
}

/// 传输类失败(发送失败 / 首事件前断流)的公共记账:渠道健康一次 + 失败
/// 日志(文案取 `error.log_message()`)。
fn record_transport_failure(
    state: &AppState,
    ctx: &RequestCtx,
    provider: &Provider,
    attempts: &mut AttemptState,
    status: u16,
    latency: f64,
    error: &GatewayError,
) -> GatewayError {
    warn!(
        request_id = %ctx.request_id,
        "Transport error from provider {}: {} — failing over",
        provider.name,
        error.log_message().as_deref().unwrap_or("")
    );
    spawn_record_failure(
        state.store.clone(),
        provider.id.clone(),
        latency,
        0,
        state.config.auto_disable_threshold,
        attempts.failure_counted.insert(provider.id.clone()),
    );
    spawn_request_log(
        state,
        RequestLogParams::failure(
            &ctx.request_id,
            ctx.user_id.clone(),
            ctx.api_key_id.clone(),
            Some(provider.id.clone()),
            &ctx.model,
            &ctx.request_type(),
            latency as i32,
            status as i32,
            error.log_message(),
        ),
    );
    error.clone()
}

/// OAuth 托管渠道换发失败的出口(`started` 是本次尝试的起点,延迟按实际
/// 等待计):
/// * [`CredentialError::Permanent`]:按上游 401 处理——走既有「401 立即自动
///   禁用」,禁用原因与失败日志写明需要重新在线登录;客户端响应照旧是
///   掩码后的通用 502(绝不向终端用户泄露渠道凭证失败)。
/// * [`CredentialError::Transient`]:按传输失败(502,可换渠道)。token 端点
///   抖动不该把渠道当场禁用;连续失败达阈值时照常自动禁用。
fn credential_failure(
    state: &AppState,
    ctx: &RequestCtx,
    provider: &Provider,
    attempts: &mut AttemptState,
    err: &CredentialError,
    started: Instant,
) -> AttemptOutcome {
    let latency = started.elapsed().as_millis() as f64;
    let counted = attempts.failure_counted.insert(provider.id.clone());
    let log = |status: i32, message: String| {
        spawn_request_log(
            state,
            RequestLogParams::failure(
                &ctx.request_id,
                ctx.user_id.clone(),
                ctx.api_key_id.clone(),
                Some(provider.id.clone()),
                &ctx.model,
                &ctx.request_type(),
                latency as i32,
                status,
                Some(message),
            ),
        );
    };
    match err {
        CredentialError::Permanent(msg) => {
            let message = format!("oauth credentials rejected, re-login required ({msg})");
            warn!(
                request_id = %ctx.request_id,
                "OAuth credentials rejected for provider {} ({}): {} — auto-disabling",
                provider.name, provider.channel_kind, msg
            );
            spawn_record_failure_with_reason(
                state.store.clone(),
                provider.id.clone(),
                latency,
                401,
                state.config.auto_disable_threshold,
                counted,
                Some(RELOGIN_HINT),
            );
            log(401, message);
            // 自建的 401 错误体不含任何上游原文,secrets 留空;分类与掩码沿用 Upstream。
            AttemptOutcome::Failed(GatewayError::upstream(
                serde_json::json!({
                    "error": {"message": RELOGIN_HINT, "type": "authentication_error"}
                }),
                401,
                ctx.client_protocol,
                ctx.is_passthrough(),
                &[],
            ))
        }
        CredentialError::Transient(msg) => {
            warn!(
                request_id = %ctx.request_id,
                "OAuth token exchange failed for provider {} ({}): {} — failing over",
                provider.name, provider.channel_kind, msg
            );
            spawn_record_failure(
                state.store.clone(),
                provider.id.clone(),
                latency,
                0,
                state.config.auto_disable_threshold,
                counted,
            );
            log(502, format!("oauth token exchange failed: {msg}"));
            AttemptOutcome::Failed(GatewayError::transport())
        }
    }
}

/// 非流式 200 的成功/坏体分流(标准与透传共用;透传跳过协议归一化与
/// 形状校验——字节级语义)。
#[allow(clippy::too_many_arguments)]
async fn non_stream_success(
    state: &AppState,
    ctx: &RequestCtx,
    provider: &Provider,
    provider_protocol: Protocol,
    adapter: &Arc<dyn crate::channel::ChannelAdapter>,
    resp: reqwest::Response,
    latency: f64,
    attempts: &mut AttemptState,
) -> AttemptOutcome {
    let secrets = provider_secrets(provider);
    let kind = provider.channel_kind.trim();
    // WorkBuddy / Qoder 上游始终回 SSE（即使下游要的是非流式 JSON）。
    let resp_body = if kind == aikun_channels::adapters::workbuddy::KIND
        || kind == aikun_channels::adapters::qoder::KIND
    {
        let text = match crate::channel::transport::read_text_limited(
            resp,
            crate::channel::transport::MAX_RESP_BODY,
        )
        .await
        {
            Ok(t) => t,
            Err(e) => {
                return bad_body_failure(
                    state,
                    ctx,
                    provider,
                    latency,
                    attempts,
                    e.zh(),
                    e.zh(),
                    &secrets,
                );
            }
        };
        let mut folded =
            crate::channel::sse_fold::fold(&text, kind == aikun_channels::adapters::qoder::KIND);
        // Qoder 被平台限流时会回排队信封（不是对话流）：这不是渠道故障，
        // 也不该被当成「响应体不符合协议」。回 429 让客户端自己重试，
        // 429 不计连续失败，渠道不会被自动禁用。
        if kind == aikun_channels::adapters::qoder::KIND
            && let Some((wait, len)) = crate::channel::qoder::queue_state(&text)
        {
            return queued_failure(
                state,
                ctx,
                provider,
                latency,
                attempts,
                wait,
                len,
                provider_protocol,
                &secrets,
            );
        }
        adapter.normalize_response(provider_protocol, &mut folded);
        if !valid_response_shape(&folded, provider_protocol) || folded.get("error").is_some() {
            let detail = format!(
                "upstream returned a response body that does not match its protocol: {}",
                super::truncate_json(&folded)
            );
            return bad_body_failure(
                state,
                ctx,
                provider,
                latency,
                attempts,
                "upstream returned a response body that does not match its protocol".into(),
                detail,
                &secrets,
            );
        }
        folded
    } else {
        // 读取并解析响应体(带 8MB 上限);上游 200 但 body 不可用时按失败
        // 处理并故障转移,绝不把错误形状 JSON 当 200 返回。
        let read = super::read_json_limited(resp).await.map(|mut b| {
            if !ctx.is_passthrough() {
                adapter.normalize_response(provider_protocol, &mut b);
            }
            b
        });
        match read {
            Ok(b) if ctx.is_passthrough() || valid_response_shape(&b, provider_protocol) => b,
            result => {
                // 审计/服务端日志带截断的上游响应体(便于排查 MiniMax 这类
                // 200+错误信封的上游),客户端只收通用文案(标准模式)。
                let (client_msg, detail) = match &result {
                    Err(msg) => (msg.clone(), msg.clone()),
                    Ok(resp_body) => (
                        "upstream returned a response body that does not match its protocol"
                            .to_string(),
                        format!(
                            "upstream returned a response body that does not match its protocol: {}",
                            super::truncate_json(resp_body)
                        ),
                    ),
                };
                warn!(
                    request_id = %ctx.request_id,
                    "Upstream 200 from provider {} but body unusable: {} — failing over",
                    provider.name, detail
                );
                return bad_body_failure(
                    state, ctx, provider, latency, attempts, client_msg, detail, &secrets,
                );
            }
        }
    };

    // ---- 成功:记账(计费级,await)→ 响应 ----
    // 推理 + 工具调用的非流式响应:记下推理,供下一轮回填(见 `reasoning`)。
    super::reasoning::capture_message(provider_protocol, &provider.id, &resp_body);
    spawn_record_result(state.store.clone(), provider.id.clone(), latency, true);
    spawn_pin_channel(
        state.store.clone(),
        ctx.api_key_id.clone(),
        ctx.model.clone(),
        provider.id.clone(),
    );
    let (p, c, t, k) = extract_usage_any(&resp_body);
    // 上游 200 却没报 usage:按 0 token / 0 元记账,是计费旁路——留一条告警
    // 便于发现,不替用户估算。
    if t == 0 {
        warn!(
            request_id = %ctx.request_id,
            "Upstream 200 from provider {} carried no usage — billed as 0 tokens",
            provider.name
        );
    }
    // ZCode 周末额度(周五 23:00–周一 09:00 的 GLM-5.4 上游零消耗):按请求模型名判定,
    // 渠道模型映射不参与(映射到别名则不享受,保守方向)。
    let free_upstream = provider.channel_kind.trim() == aikun_channels::adapters::zcode::KIND
        && aikun_channels::adapters::zcode::upstream_free(
            &ctx.model,
            chrono::Utc::now().timestamp(),
        );
    request_log_sync_billable(
        state,
        RequestLogParams {
            request_id: ctx.request_id.clone(),
            user_id: ctx.user_id.clone(),
            api_key_id: ctx.api_key_id.clone(),
            provider_id: Some(provider.id.clone()),
            model: ctx.model.clone(),
            request_type: ctx.request_type(),
            prompt_tokens: p,
            completion_tokens: c,
            total_tokens: t,
            cached_tokens: k,
            latency_ms: latency as i32,
            status_code: 200,
            success: true,
            error_message: None,
        },
        !free_upstream,
    )
    .await;
    debug!(
        request_id = %ctx.request_id,
        "Completed: model={} provider={} latency={}ms tokens={}",
        ctx.model, provider.name, latency as i64, t
    );
    ctx.span.record("channel", provider.name.as_str());
    ctx.span.record("ttft_ms", latency as u64);
    let client_body = if ctx.is_passthrough() {
        // 字节级透传:响应体原样回传(usage 照常提取计费)。
        resp_body
    } else {
        // 响应里的 model 回写成用户请求时的写法(ctx.model 是规范化 /
        // 渠道列表里的拼写,用户未必这么写)。
        convert_response(
            &resp_body,
            provider_protocol,
            ctx.client_protocol,
            &ctx.requested_model,
        )
    };
    if let Some(key) = &ctx.cache_key {
        // 同步写入(内存后端为纳秒级),保证响应返回后紧接着的同一请求
        // 必然命中。
        let entry = crate::cache::CacheEntry {
            body: client_body.clone(),
            usage: (p, c, t, k),
        };
        state.cache.put(key, entry).await;
        return AttemptOutcome::Done(
            (
                StatusCode::OK,
                [(super::CACHE_HEADER, "MISS")],
                Json(client_body),
            )
                .into_response(),
        );
    }
    AttemptOutcome::Done((StatusCode::OK, Json(client_body)).into_response())
}

/// "200 但体不可用"失败:渠道健康 + 失败日志 + GatewayError::BadBody。
#[allow(clippy::too_many_arguments)]
fn bad_body_failure(
    state: &AppState,
    ctx: &RequestCtx,
    provider: &Provider,
    latency: f64,
    attempts: &mut AttemptState,
    client_msg: String,
    detail: String,
    secrets: &[String],
) -> AttemptOutcome {
    let error = GatewayError::bad_body(client_msg, detail, secrets);
    spawn_record_failure(
        state.store.clone(),
        provider.id.clone(),
        latency,
        0,
        state.config.auto_disable_threshold,
        attempts.failure_counted.insert(provider.id.clone()),
    );
    spawn_request_log(
        state,
        RequestLogParams::failure(
            &ctx.request_id,
            ctx.user_id.clone(),
            ctx.api_key_id.clone(),
            Some(provider.id.clone()),
            &ctx.model,
            &ctx.request_type(),
            latency as i32,
            502,
            error.log_message(),
        ),
    );
    AttemptOutcome::Failed(error)
}

/// 上游把请求排进队列（平台资源限制）：回 429 + 可读文案，记日志但不计连续失败。
#[allow(clippy::too_many_arguments)]
fn queued_failure(
    state: &AppState,
    ctx: &RequestCtx,
    provider: &Provider,
    latency: f64,
    attempts: &mut AttemptState,
    wait_secs: u64,
    queue_len: u64,
    client_protocol: aikun_protocol::Protocol,
    secrets: &[String],
) -> AttemptOutcome {
    let message = format!(
        "{} 正在排队（平台资源限制，前面 {queue_len} 个），约 {wait_secs} 秒后重试",
        provider.name
    );
    let error = GatewayError::upstream(
        serde_json::json!({"error": {"message": message, "type": "upstream_error"}}),
        429,
        client_protocol,
        ctx.is_passthrough(),
        secrets,
    );
    spawn_record_failure(
        state.store.clone(),
        provider.id.clone(),
        latency,
        429,
        state.config.auto_disable_threshold,
        attempts.failure_counted.insert(provider.id.clone()),
    );
    // 排队也是平台的限流信号:按等待秒数做一次临时冷却,避免下一次请求
    // 立刻又撞进同一个队列;到期自动恢复。
    crate::channel::cooldown::spawn_apply(
        state,
        provider,
        crate::channel::cooldown::CooldownKind::RateLimit,
        Some(wait_secs),
        format!("上游排队,约 {wait_secs} 秒后重试(队列 {queue_len})"),
    );
    spawn_request_log(
        state,
        RequestLogParams::failure(
            &ctx.request_id,
            ctx.user_id.clone(),
            ctx.api_key_id.clone(),
            Some(provider.id.clone()),
            &ctx.model,
            &ctx.request_type(),
            latency as i32,
            429,
            error.log_message(),
        ),
    );
    AttemptOutcome::Failed(error)
}

/// 4xx 时把上游错误体(已脱敏)截一段用于日志;其它状态码不记。错误信封自带业务码
/// (`code`)与内部原因(`msg`)时先把这两项摆到最前面:WorkBuddy / CodeBuddy 系的信封
/// 键按字母序排,`msg` 落在很长的 `displayTips` 后面,截 200 字时正好被切掉——
/// 2026-12-21 排查 11128「请求被拦截」时,内部原因只能从另一条路径的日志里翻出来。
fn upstream_snippet(error: &GatewayError, status: u16) -> Option<String> {
    if !(400..500).contains(&status) {
        return None;
    }
    let GatewayError::Upstream { body, .. } = error else {
        return None;
    };
    let text = body.to_string();
    if text.is_empty() || text == "null" || text == "{}" {
        return None;
    }
    let msg = body
        .get("msg")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut out = match (body.get("code"), msg) {
        (Some(code), Some(msg)) => format!("code={code} msg={msg} "),
        (Some(code), None) => format!("code={code} "),
        (None, _) => String::new(),
    };
    let mut chars = text.chars();
    out.extend(chars.by_ref().take(200));
    if chars.next().is_some() {
        out.push('…');
    }
    Some(out)
}

#[cfg(test)]
mod snippet_tests {
    use serde_json::json;

    use super::*;

    /// 信封里的业务码与内部原因排在截断之前;没有业务码的信封保持原样。
    #[test]
    fn snippet_puts_envelope_code_and_internal_msg_first() {
        let body = json!({
            "actions": ["EDIT_INPUT"],
            "code": 11128,
            "msg": "first message is not system prompt",
            "displayMsg": {"zh": "请求被拦截，请重新发送"},
            "displayTips": {"zh": "这次调用没通过渠道校验，可能不是官方客户端发出的。请用官方版本重新发送。"},
            "trace": "x".repeat(300)
        });
        let e = GatewayError::upstream(body, 400, Protocol::OpenAi, false, &[]);
        let s = upstream_snippet(&e, 400).unwrap();
        assert!(
            s.starts_with("code=11128 msg=first message is not system prompt {\"actions\":[\"EDIT_INPUT\"],\"code\":11128,"),
            "{s}"
        );
        assert!(s.ends_with('…'), "正文仍按 200 字截断: {s}");

        let plain = json!({"error": {"message": "input too long"}});
        let e = GatewayError::upstream(plain, 400, Protocol::OpenAi, false, &[]);
        assert_eq!(
            upstream_snippet(&e, 400).as_deref(),
            Some(r#"{"error":{"message":"input too long"}}"#)
        );
        assert_eq!(upstream_snippet(&e, 500), None);
    }
}

/// 渠道的 BigModel 业务 token(zcode_oauth 解密;无/失败 None——
/// off-peak PAT 签发的输入;缺省时 offpeak 走 JWT 兜底)。
async fn bm_token_of(store: &crate::store::AppStore, provider: &Provider) -> Option<String> {
    if provider.channel_kind.trim() != aikun_channels::adapters::zcode::KIND {
        return None;
    }
    let row = store.channels.find_zcode_oauth(&provider.id).await.ok()??;
    let plain = crate::crypto::decrypt_or_plain(&store.cipher, &row.business_token);
    (!plain.trim().is_empty()).then_some(plain)
}

#[cfg(test)]
#[path = "attempt_tests.rs"]
mod tests;
