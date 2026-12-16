use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures_util::future::join_all;
use tracing::{info, warn};

use crate::channel::transport::{
    cached_client, cached_client_direct, sanitize_log_url, sanitize_proxy_url,
};
use crate::channel::{clock, egress};
use crate::config::AppConfig;
use crate::store::AppStore;

/// 一次健康探测的结论(通用探测与各适配器自己的探测同形)。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProbeOutcome {
    /// `healthy` / `degraded` / `unhealthy`。
    pub status: &'static str,
    pub latency_ms: f64,
    /// 传输层失败:上游一个 HTTP 响应都没给(连不上 / DNS / 超时)。401 / 5xx
    /// 不算——那是"连得上,但上游拒绝了"。出网中断的判断靠它,见 [`egress`]。
    pub transport_failure: bool,
    /// 2xx 探测响应的 `Date` 头(上游时钟),系统时钟巡检用,见 [`clock`]。
    pub upstream_time: Option<chrono::DateTime<chrono::Utc>>,
}

impl ProbeOutcome {
    /// 拿到了上游的 HTTP 响应。
    pub(crate) fn http(status: &'static str, latency_ms: f64) -> Self {
        Self {
            status,
            latency_ms,
            transport_failure: false,
            upstream_time: None,
        }
    }

    /// 连不上:传输层失败。
    pub(crate) fn transport(status: &'static str, latency_ms: f64) -> Self {
        Self {
            transport_failure: true,
            ..Self::http(status, latency_ms)
        }
    }

    pub(crate) fn healthy(resp: &reqwest::Response, latency_ms: f64) -> Self {
        let mut out = Self::http("healthy", latency_ms);
        out.upstream_time = resp
            .headers()
            .get(reqwest::header::DATE)
            .and_then(|v| v.to_str().ok())
            .and_then(clock::parse_http_date);
        out
    }
}

/// Check the health of a single provider by making a lightweight request to the models endpoint.
#[allow(clippy::too_many_arguments)]
pub async fn check_provider_health(
    clients: &Mutex<HashMap<String, reqwest::Client>>,
    base_url: &str,
    api_key: &str,
    protocol: aikun_protocol::Protocol,
    timeout_secs: u64,
    proxy_url: &str,
    channel_kind: &str,
    connect_timeout_secs: u64,
) -> ProbeOutcome {
    // MiniMax Code:llm 网关没有 /models(实测 401),按它探测会把好渠道判成
    // 故障;改打账号网关的模型目录描述符(与账号信息拉模型是同一个请求)。
    if channel_kind.trim() == aikun_channels::adapters::workbuddy::KIND {
        return crate::channel::workbuddy::probe_health(
            clients,
            base_url,
            api_key,
            timeout_secs,
            proxy_url,
            connect_timeout_secs,
        )
        .await;
    }
    if channel_kind.trim() == aikun_channels::adapters::qoder::KIND {
        return crate::channel::qoder::probe_health(
            clients,
            base_url,
            api_key,
            timeout_secs,
            proxy_url,
            connect_timeout_secs,
        )
        .await;
    }
    if channel_kind.trim() == aikun_channels::adapters::minimax_code::KIND {
        return crate::channel::minimax_code::probe_health(
            clients,
            base_url,
            api_key,
            timeout_secs,
            proxy_url,
            connect_timeout_secs,
        )
        .await;
    }
    let start = Instant::now();
    // URL 与鉴权头由渠道适配器决定(见 aikun_channels)。
    let adapter = aikun_channels::registry().resolve(channel_kind);
    // 「一律直连」的类型(Kimi Code)忽略 proxy_url 与环境变量代理。
    let force_direct = adapter.force_direct();
    let client = if force_direct {
        cached_client_direct(clients, base_url, timeout_secs, connect_timeout_secs)
    } else {
        cached_client(
            clients,
            proxy_url,
            base_url,
            timeout_secs,
            connect_timeout_secs,
        )
    };

    // 模型列表 / 健康探测 URL。
    let url = adapter.models_url(base_url, protocol);
    // 日志脱敏:URL 可能带 userinfo 或 query(如 ?key=...),不落明文。
    let log_url = sanitize_log_url(&url);

    let mut req = client.get(&url);
    for (k, v) in adapter.auth_headers(api_key, protocol) {
        req = req.header(k, v);
    }
    // 探测没有渠道行与请求体:附加头的恒定部分照发(Grok Build 缺版本头
    // 会被 426 拦下),依赖上下文的头(model-override / 会话族)由适配器省略。
    for (k, v) in adapter.extra_headers_for(None, protocol, None) {
        req = req.header(k, v);
    }

    let result = req.send().await;

    let latency = start.elapsed().as_millis() as f64;

    match result {
        Ok(resp) => {
            let status = resp.status();
            let elapsed = latency;
            if status.is_success() {
                info!(
                    "Health check OK: {} -> {} ({}ms)",
                    log_url, status, elapsed as i64
                );
                ProbeOutcome::healthy(&resp, elapsed)
            } else if status.is_server_error()
                || status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
            {
                // 401/403 是凭证失效,与"响应慢"的 degraded 是两回事:与请求
                // 路径(record_failure 对 401/403 立即禁用)口径对齐,ping
                // 直接判不健康,提前拦下而不是等真实用户请求踩雷。
                info!(
                    "Health check unhealthy: {} -> {} ({}ms)",
                    log_url, status, elapsed as i64
                );
                ProbeOutcome::http("unhealthy", elapsed)
            } else {
                info!(
                    "Health check degraded: {} -> {} ({}ms)",
                    log_url, status, elapsed as i64
                );
                ProbeOutcome::http("degraded", elapsed)
            }
        }
        Err(e) => {
            info!(
                "Health check failed: {}{} -> {} ({}ms)",
                log_url,
                // 强制直连的类型即便填了代理也不走,日志不说谎
                if proxy_url.is_empty() || force_direct {
                    String::new()
                } else {
                    format!(" via proxy {}", sanitize_proxy_url(proxy_url))
                },
                e,
                latency as i64
            );
            ProbeOutcome::transport("unhealthy", latency)
        }
    }
}

/// 清理保留期外的请求日志(实现见计费域 `purge_expired_logs`:按
/// (user, 日) 聚合进 usage_daily 再删,对账依据永久保留;分批、幂等)。
async fn purge_old_request_logs(store: &Arc<AppStore>, retention_days: u32) {
    match store.billing.purge_expired_logs(retention_days).await {
        Ok(n) if n > 0 => {
            info!(
                "Purged {n} request logs older than {retention_days} days (aggregated into usage_daily)"
            );
        }
        Ok(_) => {}
        Err(e) => tracing::error!("Failed to purge old request logs: {e}"),
    }
}

/// Run periodic health checks on all active providers.
/// This runs in a background tokio task. 读写都是 async 数据库查询
/// (启用渠道快照密文出库,探测前解一次)。
pub async fn run_health_check_loop(
    store: Arc<AppStore>,
    config: Arc<AppConfig>,
    clients: Arc<Mutex<HashMap<String, reqwest::Client>>>,
) {
    let interval = std::time::Duration::from_secs(config.health_check_interval);
    // 启动即跑首轮,再按 interval 周期执行——否则启动后最长一个 interval
    // 内零探测,而 model_test 循环的注释假设 health ping 覆盖启动期。
    // 时钟告警的状态跨轮持有:同一个偏移只报一次,恢复时再提一句。
    let mut clock_reported = None;
    loop {
        run_health_check_round(&store, &config, &clients, &mut clock_reported).await;
        tokio::time::sleep(interval).await;
    }
}

/// 一轮健康检查:日志清理 + 并发探测所有启用渠道 + 持久化结果 + 出网状态与
/// 系统时钟巡检。
async fn run_health_check_round(
    store: &Arc<AppStore>,
    config: &AppConfig,
    clients: &Arc<Mutex<HashMap<String, reqwest::Client>>>,
    clock_reported: &mut Option<i64>,
) {
    info!("Running periodic health check...");

    // Enforce the log retention policy on every round.
    purge_old_request_logs(store, config.log_retention_days).await;

    // 到期的限流/额度冷却自动恢复:清掉运行态标记(选路本身也按时间
    // 判定,这里只是让管理端展示与库内状态及时收口)。
    match store
        .channels
        .clear_expired_provider_cooldowns(&chrono::Utc::now().to_rfc3339())
        .await
    {
        Ok(n) if n > 0 => info!("Cleared {n} expired channel cooldown(s)"),
        Ok(_) => {}
        Err(e) => tracing::warn!("Failed to clear expired channel cooldowns: {e}"),
    }

    // 启用渠道快照(api_key 为密文,出库解密一次;协议选择口径与旧
    // SQL 的 COALESCE(NULLIF(default_protocol,''), provider_type) 一致)。
    // 保留完整渠道行:OAuth 托管渠道换 access token 要用渠道行本身。
    let providers: Vec<crate::models::Provider> = match store.channels.active_channels().await {
        Ok(rows) => rows
            .into_iter()
            .map(|mut p| {
                p.api_key = crate::crypto::decrypt_or_plain(&store.cipher, &p.api_key);
                p
            })
            .collect(),
        Err(e) => {
            tracing::error!("Failed to query providers for health check: {e}");
            return;
        }
    };

    // 自动禁用(is_active=false 且 disabled_reason 非空)的渠道也探测:恢复健康
    // 就自动重新启用(「自动禁用后自动恢复」)。手动禁用(disabled_reason 为空)
    // 不在这里,不会被自动恢复。
    let auto_disabled: Vec<crate::models::Provider> =
        match store.channels.auto_disabled_channels().await {
            Ok(rows) => rows
                .into_iter()
                .map(|mut p| {
                    p.api_key = crate::crypto::decrypt_or_plain(&store.cipher, &p.api_key);
                    p
                })
                .collect(),
            Err(e) => {
                tracing::warn!("Failed to query auto-disabled providers for health check: {e}");
                Vec::new()
            }
        };
    // (渠道, 是否自动禁用)
    let mut targets: Vec<(crate::models::Provider, bool)> =
        providers.into_iter().map(|p| (p, false)).collect();
    targets.extend(auto_disabled.into_iter().map(|p| (p, true)));

    // Probe all providers concurrently (each one only reads its own config,
    // no DB access is held while awaiting). Each probe gets its own timeout
    // (min(timeout_secs, 60)) so one slow channel can never cancel the
    // whole round — a timed-out probe simply counts as unhealthy and is
    // persisted like any other result.
    let probes = join_all(targets.iter().map(|(p, auto_disabled)| {
        let clients = clients.clone();
        let auto_disabled = *auto_disabled;
        async move {
            let id = p.id.clone();
            // Clamp defensively: timeout_secs is validated 1..=600 at the
            // API layer, but old rows may hold out-of-range values.
            let probe_timeout = p.timeout_secs.clamp(1, 600).min(60) as u64;
            // 按默认协议选对应的上游地址,留空的一路回退到另一个。
            // 默认协议列为空时退回 provider_type(azure/custom 等讲 OpenAI)。
            let protocol_name = if p.default_protocol.is_empty() {
                p.provider_type.as_str()
            } else {
                p.default_protocol.as_str()
            };
            let protocol = aikun_protocol::Protocol::parse(protocol_name)
                .unwrap_or_else(|| aikun_protocol::Protocol::for_provider_type(protocol_name));
            let base_url =
                crate::models::pick_base_url(protocol, &p.openai_base_url, &p.anthropic_base_url);
            // OAuth 托管渠道(Grok Build / Kimi Code):行内 api_key 是 refresh
            // token,先换 access token。放在探测超时**之外**:换发途中被取消
            // 会丢掉轮换出去的 refresh token(换发自身有 15s 上界,不会拖死
            // 一轮)。凭证作废直接判 unhealthy(与请求路径的「401 立即禁用」
            // 口径一致);换发暂时失败只是这次没探成,判 degraded。
            let started = Instant::now();
            let oauth = crate::channel::oauth::TokenManager::shared();
            let authed = if oauth.is_managed(p) {
                match oauth.provider_with_token(store, p, &clients).await {
                    Ok(a) => Some(a),
                    Err(crate::channel::oauth::CredentialError::Permanent(_)) => {
                        info!(
                            "Health check [{}]: OAuth 凭证作废,请重新在线登录 ({}ms)",
                            id,
                            started.elapsed().as_millis()
                        );
                        return (
                            id,
                            ProbeOutcome::http("unhealthy", started.elapsed().as_millis() as f64),
                            auto_disabled,
                        );
                    }
                    Err(crate::channel::oauth::CredentialError::Transient(_)) => {
                        info!(
                            "Health check [{}]: OAuth 凭证换发暂时失败,本轮未探测 ({}ms)",
                            id,
                            started.elapsed().as_millis()
                        );
                        // 换发是打 token 端点的网络请求:暂时失败按传输层失败
                        // 计(断网时托管渠道走的是这条分支,而不是下面的探测)。
                        return (
                            id,
                            ProbeOutcome::transport(
                                "degraded",
                                started.elapsed().as_millis() as f64,
                            ),
                            auto_disabled,
                        );
                    }
                }
            } else {
                None
            };
            let probed = authed.as_ref().unwrap_or(p);
            let out = match tokio::time::timeout(
                std::time::Duration::from_secs(probe_timeout),
                check_provider_health(
                    &clients,
                    base_url,
                    &probed.api_key,
                    protocol,
                    probe_timeout,
                    &probed.proxy_url,
                    &probed.channel_kind,
                    config.connect_timeout_secs,
                ),
            )
            .await
            {
                Ok(r) => r,
                Err(_) => {
                    info!("Health check [{}]: timed out after {}s", id, probe_timeout);
                    ProbeOutcome::transport("unhealthy", probe_timeout as f64 * 1000.0)
                }
            };
            info!(
                "Health check [{}]: status={}, latency={}ms",
                id, out.status, out.latency_ms as i64
            );
            (id, out, auto_disabled)
        }
    }));

    let results: Vec<(String, ProbeOutcome, bool)> = probes.await;

    // 出网状态:整轮每个探测都在传输层失败 → 大概率是本机出网断了,而不是
    // 每家上游同时挂了。只在翻转时打日志(断 / 恢复各一行)。
    let probed = results.len();
    let transport_failures = results
        .iter()
        .filter(|(_, o, _)| o.transport_failure)
        .count();
    match egress::record(egress::judge(probed, transport_failures)) {
        Some(true) => warn!(
            "出网链路疑似中断:本轮 {probed}/{probed} 个探测都在传输层失败(连不上 / DNS / 超时)。\
             渠道的 unhealthy 反映的是本机出网,不是各家上游;后台模型实测在恢复前跳过。"
        ),
        Some(false) => info!(
            "出网链路恢复:本轮有探测拿到了上游的 HTTP 响应({transport_failures}/{probed} 个传输层失败)。"
        ),
        _ => {}
    }

    // 系统时钟巡检(出网正常时才有参照可取)。
    if !egress::is_down() {
        let samples: Vec<_> = results
            .iter()
            .filter_map(|(_, o, _)| o.upstream_time)
            .map(|upstream| (upstream, chrono::Utc::now()))
            .collect();
        match clock::observe(&samples, clock_reported) {
            Some(clock::ClockNotice::Skewed(secs)) => warn!(
                "系统时钟与上游时间对不上:本地时钟 {} 上游时间(参照:上游 HTTP 响应的 Date 头)。\
                 闲时免费窗口、OAuth 凭证有效期、TLS 证书校验都按本机时钟算——请检查 NTP / 时间同步",
                clock::describe_skew(secs)
            ),
            Some(clock::ClockNotice::Recovered) => info!(
                "系统时钟与上游时间重新对上(偏差回到 {}s 以内)",
                clock::SKEW_WARN_SECS
            ),
            None => {}
        }
    }

    // Only record the ping outcome: latency_ms is the real-request EMA
    // used for routing and must not be overwritten by ping latency
    // (record_health_ping 只写 health_status + last_health_check)。
    // 健康态同时镜像到拓扑快照(该写不进表令牌;进程内直接同步,
    // 选路下一请求立即看到)。
    let snap = crate::channel::registry::shared().cached();
    for (id, outcome, auto_disabled) in results.iter() {
        let status = outcome.status;
        if *auto_disabled {
            if status == "healthy" {
                match store.channels.recover_auto_disabled_channel(id).await {
                    Ok(true) => info!(
                        "Health check [{id}]: 自动禁用的渠道探测健康,已自动重新启用(清冷却 / 连败)"
                    ),
                    Ok(false) => {}
                    Err(e) => {
                        tracing::error!("Failed to re-enable auto-disabled channel {id}: {e}")
                    }
                }
            } else if let Err(e) = store.channels.record_health_ping(id, status).await {
                tracing::error!("Failed to update provider health: {e}");
            }
            continue;
        }
        if let Err(e) = store.channels.record_health_ping(id, status).await {
            tracing::error!("Failed to update provider health: {e}");
            continue;
        }
        snap.set_health(id, status);
    }
}

#[cfg(test)]
mod tests {
    // purge 的库内行为(聚合→删除、幂等、分批一致)由 aikun-store 的
    // billing_store 单测覆盖;端到端由 e2e 覆盖。健康探测的纯 HTTP 行为由 e2e_admin_providers
    // 的 mock 上游覆盖。
}
