//! 渠道公共传输层:HTTP client 复用(按代理 + 超时缓存)、上游 URL 拼接、
//! 日志脱敏,以及经渠道适配器定制后的请求发送。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

use reqwest::Client;
use serde_json::{Value, json};
use tracing::{debug, warn};

use crate::models::Provider;

/// 上游响应体大小上限(8MB):异常上游的超大 body 不再造成内存 DoS。
pub const MAX_RESP_BODY: usize = 8 * 1024 * 1024;

/// [`read_json_limited`] 的失败原因。对话路径沿用英文文案(`Display`),
/// 管理端(模型实测 / fetch-models)沿用中文文案([`BodyReadError::zh`]),
/// 与合并前两份实现的对外文案逐字一致。
#[derive(Debug)]
pub enum BodyReadError {
    Read(String),
    TooLarge(usize),
    Parse(String),
}

impl std::fmt::Display for BodyReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BodyReadError::Read(e) => write!(f, "failed to read upstream body: {}", e),
            BodyReadError::TooLarge(max) => {
                write!(f, "upstream response body exceeded {} bytes", max)
            }
            BodyReadError::Parse(e) => write!(f, "failed to parse upstream response: {}", e),
        }
    }
}

impl BodyReadError {
    /// 管理端中文文案。
    pub fn zh(&self) -> String {
        match self {
            BodyReadError::Read(e) => format!("读取响应体失败: {}", e),
            BodyReadError::TooLarge(max) => format!("响应体超过 {} 字节上限", max),
            BodyReadError::Parse(e) => format!("响应体不是合法 JSON: {}", e),
        }
    }
}

/// 读取上游 JSON 响应体,带硬性字节上限。读取失败、超限或解析失败都返回
/// Err —— 解析失败必须报错而不是当空对象:否则 200+HTML 错误页/非 JSON
/// 响应会被当成"合法的 200"。对话、直通、模型实测、fetch-models 共用。
pub async fn read_json_limited(
    resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Value, BodyReadError> {
    use futures_util::StreamExt;
    let mut stream = std::pin::pin!(resp.bytes_stream());
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| BodyReadError::Read(e.to_string()))?;
        if buf.len() + bytes.len() > max_bytes {
            return Err(BodyReadError::TooLarge(max_bytes));
        }
        buf.extend_from_slice(&bytes);
    }
    serde_json::from_slice(&buf).map_err(|e| BodyReadError::Parse(e.to_string()))
}

/// 读取上游响应正文（不解析 JSON）。WorkBuddy / Qoder 的非流式调用实际上收到的是 SSE。
pub async fn read_text_limited(
    resp: reqwest::Response,
    max_bytes: usize,
) -> Result<String, BodyReadError> {
    use futures_util::StreamExt;
    let mut stream = std::pin::pin!(resp.bytes_stream());
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| BodyReadError::Read(e.to_string()))?;
        if buf.len() + bytes.len() > max_bytes {
            return Err(BodyReadError::TooLarge(max_bytes));
        }
        buf.extend_from_slice(&bytes);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Build a proper URL path based on provider type and base URL.
pub use aikun_channels::build_api_url; // 移至 channels crate,re-export 保持旧路径

pub fn sanitize_proxy_url(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.rsplit_once('@').map(|(_, h)| h).unwrap_or(rest);
            format!("{}://{}", scheme, host)
        }
        None => match url.rsplit_once('@') {
            Some((_, host)) => host.to_string(),
            None => url.to_string(),
        },
    }
}

/// 上游 URL 日志脱敏：剥掉 userinfo 与 query（query 常带 api-version、key 等参数）。
pub fn sanitize_log_url(url: &str) -> String {
    let no_creds = sanitize_proxy_url(url);
    no_creds.split('?').next().unwrap_or("").to_string()
}

/// reqwest 错误进日志 / request_logs 前的可读描述:顶层文案 + 错误链上的根因,
/// URL 不进文案(查询串可能带凭证)。reqwest 的 Display 只有一句
/// 「error sending request」,分不清是连接被拒、DNS 失败还是超时——根因在
/// `source()` 链的后面几层。消耗错误值(reqwest 的 without_url 按值取)。
pub fn describe_error(e: reqwest::Error) -> String {
    use std::error::Error as _;
    let e = e.without_url();
    let mut out = e.to_string();
    let mut cur = e.source();
    while let Some(s) = cur {
        out.push_str(": ");
        out.push_str(&s.to_string());
        cur = s.source();
    }
    out
}

/// [`send_request`] / [`send_raw`] / Qoder `send_chat` 的发送失败:合成错误体
/// 给调用方(模型实测的结果展示)、状态码与延迟给记账,外加一条**只进日志**
/// 的根因。以前根因只在发送点打一行终端日志,失败日志里只剩一句
/// 「upstream transport error」——终端滚屏一冲就再也分不清那次失败是
/// DNS、连接被拒还是超时。
#[derive(Debug, Clone)]
pub struct SendFailure {
    /// 合成错误体(给客户端体 / 实测展示用,通用文案)。
    pub body: Value,
    pub status: u16,
    pub latency_ms: f64,
    /// 根因:错误链文案(已剥 URL)或超时说明。
    pub detail: String,
    /// 上游建议的等待秒数(如平台排队信封);None = 未给出。
    pub retry_after_secs: Option<u64>,
}

impl SendFailure {
    /// 合成 502「Upstream request failed」+ 根因。
    pub fn upstream_failed(latency_ms: f64, detail: impl Into<String>) -> Self {
        Self {
            body: json!({
                "error": {
                    "message": "Upstream request failed",
                    "type": "upstream_error"
                }
            }),
            status: 502,
            latency_ms,
            detail: detail.into(),
            retry_after_secs: None,
        }
    }
}

/// 9.8 凭证脱敏:把文本中出现的密钥明文替换为 `***`。短于 4 个字符的
/// "密钥"不替换(会把普通文本打烂,且无脱敏价值)。用于上游错误消息
/// 进入日志 / request_logs / 客户端错误体前的最后一道出口过滤——
/// one-api 系上游在 401/403 消息里常回显完整渠道 key。
pub fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        let s = secret.trim();
        if s.len() < 4 {
            continue;
        }
        if out.contains(s) {
            out = out.replace(s, "***");
        }
    }
    out
}

/// [`redact_secrets`] 的 JSON 版:对 JSON 值序列化后的文本做脱敏,再解析
/// 回 JSON(上游错误体可能在任意字符串字段回显凭证)。解析失败时回退
/// 对原始序列化文本脱敏后的安全字符串包装。
pub fn redact_json_secrets(body: &Value, secrets: &[&str]) -> Value {
    let raw = serde_json::to_string(body).unwrap_or_default();
    let redacted = redact_secrets(&raw, secrets);
    serde_json::from_str(&redacted).unwrap_or(json!({
        "error": {"message": redacted, "type": "upstream_error"}
    }))
}

/// 从渠道配置里收集"不得出现在任何出口"的凭证明文(上游 key 与代理
/// userinfo)。空串自动被 redact_secrets 的长度门槛滤掉。
pub fn provider_secrets(provider: &Provider) -> Vec<String> {
    let mut secrets = vec![provider.api_key.clone()];
    if let Some((_, rest)) = provider.proxy_url.split_once("://")
        && let Some((userinfo, _)) = rest.split_once('@')
        && userinfo.contains(':')
    {
        secrets.push(userinfo.to_string());
    }
    secrets
}

/// Build an HTTP client honoring the given proxy settings.
/// `timeout_secs` of 0 means no overall timeout (used for streaming requests,
/// where the total duration is unbounded). `connect_timeout_secs` is the
/// 9.2 connect timeout (was a hardcoded 15s). `force_direct` ignores both
/// `proxy_url` and the environment proxies (HTTP_PROXY / HTTPS_PROXY /
/// ALL_PROXY — reqwest inherits them by default, so an empty `proxy_url`
/// alone is not a direct connection). Build failures are logged
/// loudly and fall back to a default direct client.
fn build_client(
    proxy_url: &str,
    context: &str,
    timeout_secs: u64,
    connect_timeout_secs: u64,
    force_direct: bool,
) -> Client {
    let mut builder = Client::builder()
        .connect_timeout(std::time::Duration::from_secs(connect_timeout_secs.max(1)))
        // 网关不跟随重定向，防止跨主机 302 把 x-api-key 泄露给第三方主机
        .redirect(reqwest::redirect::Policy::none());
    if timeout_secs > 0 {
        builder = builder.timeout(std::time::Duration::from_secs(timeout_secs));
    }
    if force_direct {
        builder = builder.no_proxy();
    } else if !proxy_url.is_empty() {
        match reqwest::Proxy::all(proxy_url) {
            Ok(proxy) => {
                builder = builder.proxy(proxy);
            }
            Err(e) => {
                warn!(
                    "Invalid proxy_url '{}' for {}: {} — connecting directly",
                    sanitize_proxy_url(proxy_url),
                    context,
                    e
                );
            }
        }
    }
    match builder.build() {
        Ok(client) => client,
        Err(e) => {
            tracing::error!(
                "Failed to build HTTP client for {}: {} — falling back to default client",
                context,
                e
            );
            Client::new()
        }
    }
}

/// 按 `key` 取缓存的客户端,首次使用时构建并缓存(`context` 只进日志)。缓存锁
/// 中毒时退化为不缓存的即时构建。
fn cached_with(
    clients: &Mutex<HashMap<String, Client>>,
    key: String,
    context: &str,
    build: impl FnOnce() -> Client,
) -> Client {
    match clients.lock() {
        Ok(mut cache) => {
            // 防缓存无限增长：条目过多时整体清空重建
            if cache.len() >= 64 && !cache.contains_key(&key) {
                cache.clear();
            }
            cache.entry(key).or_insert_with(build).clone()
        }
        Err(_) => {
            warn!("Client cache lock poisoned — building uncached client for {context}");
            build()
        }
    }
}

/// Get a cached HTTP client for the (proxy_url, timeout_secs, connect) key,
/// building and caching one on first use. `context` is only used in logs.
pub fn cached_client(
    clients: &Mutex<HashMap<String, Client>>,
    proxy_url: &str,
    context: &str,
    timeout_secs: u64,
    connect_timeout_secs: u64,
) -> Client {
    let key = format!(
        "{}|{}|{}",
        proxy_url.trim(),
        timeout_secs,
        connect_timeout_secs
    );
    cached_with(clients, key, context, || {
        build_client(
            proxy_url,
            context,
            timeout_secs,
            connect_timeout_secs,
            false,
        )
    })
}

/// 强制直连客户端的缓存键前缀。与 [`cached_client`] 的键(`{proxy_url}|{timeout}|
/// {connect}`)不会相撞:代理地址不可能以 `no-proxy|` 开头(没有这种 scheme)。
const DIRECT_KEY_PREFIX: &str = "no-proxy|";

/// [`cached_client`] 的强制直连形态:忽略渠道代理与环境变量代理,按
/// (timeout, connect) 缓存。Kimi Code 这类「一律直连」的渠道在健康探测、拉模型、
/// 账号信息、登录等手里没有渠道行的调用点用它;有渠道行时走
/// [`cached_client_for`]。
pub fn cached_client_direct(
    clients: &Mutex<HashMap<String, Client>>,
    context: &str,
    timeout_secs: u64,
    connect_timeout_secs: u64,
) -> Client {
    let key = format!("{DIRECT_KEY_PREFIX}{timeout_secs}|{connect_timeout_secs}");
    cached_with(clients, key, context, || {
        build_client("", context, timeout_secs, connect_timeout_secs, true)
    })
}

/// 按渠道类型选客户端:适配器声明「一律直连」(`ChannelAdapter::force_direct`,Kimi
/// Code)→ [`cached_client_direct`],即便渠道行里填了代理也忽略;其余 →
/// [`cached_client`] 走渠道代理。发送、拉模型等手里有渠道行的调用点都经它取客户端,
/// 免得各处自己判断类型时漏掉一处。
pub fn cached_client_for(
    clients: &Mutex<HashMap<String, Client>>,
    provider: &Provider,
    context: &str,
    timeout_secs: u64,
    connect_timeout_secs: u64,
) -> Client {
    if aikun_channels::adapter_for(provider).force_direct() {
        cached_client_direct(clients, context, timeout_secs, connect_timeout_secs)
    } else {
        cached_client(
            clients,
            &provider.proxy_url,
            context,
            timeout_secs,
            connect_timeout_secs,
        )
    }
}

/// Send a chat request to the provider and return the raw HTTP response.
/// The caller decides whether to read it as JSON or as an SSE byte stream.
/// On transport failure returns a synthetic (body, 502, latency, root cause)
/// as [`SendFailure`].
///
/// Non-streaming requests use the provider's `timeout_secs`, falling back to
/// the global `fallback_timeout_secs` (REQUEST_TIMEOUT_SECS) when the
/// provider value is not positive (legacy rows). `connect_timeout_secs` /
/// `ttfb_timeout_secs` are the 9.2 connect / first-byte timeouts
/// (AIKUN_CONNECT_TIMEOUT_SECS / AIKUN_TTFB_TIMEOUT_SECS).
#[allow(clippy::too_many_arguments)]
pub async fn send_request(
    clients: &Mutex<HashMap<String, Client>>,
    provider: &Provider,
    protocol: aikun_protocol::Protocol,
    mut request_body: Value,
    stream: bool,
    fallback_timeout_secs: u64,
    connect_timeout_secs: u64,
    ttfb_timeout_secs: u64,
    offpeak_take: bool,
    bm_token: Option<&str>,
) -> Result<(reqwest::Response, f64), SendFailure> {
    let start = Instant::now();
    // Streaming responses can run arbitrarily long — no overall timeout
    // (mid-stream stalls are bounded by the idle timeout in the stream reader).
    let non_stream_timeout = if provider.timeout_secs > 0 {
        provider.timeout_secs as u64
    } else {
        fallback_timeout_secs
    };
    // URL、鉴权头与请求体修补都交给渠道适配器(见 aikun_channels)。客户端也按适配器
    // 的直连声明选:Kimi Code 一律直连,渠道行里填了代理也忽略。
    let adapter = aikun_channels::adapter_for(provider);
    let client = cached_client_for(
        clients,
        provider,
        &provider.name,
        if stream { 0 } else { non_stream_timeout },
        connect_timeout_secs,
    );

    if provider.channel_kind.trim() == aikun_channels::adapters::qoder::KIND {
        return crate::channel::qoder::send_chat(
            &client,
            provider,
            &request_body,
            ttfb_timeout_secs,
        )
        .await;
    }

    adapter.prepare_request(provider, protocol, &mut request_body);
    let url = adapter.chat_url(provider, protocol);

    // ZCode off-peak 通道(2026-11-20 上游改版:免费/Lite credits 全走
    // 排队取号制,plan 端点一律 1005):取号 → 排队(预算内)→ ready 后
    // 调 off-peak 专用端点。不可恢复(限额/超时/票失效)时回退 plan
    // 端点原路径保底(全量订阅用户仍有路)。
    if provider.channel_kind.trim() == aikun_channels::adapters::zcode::KIND
        && protocol == aikun_protocol::Protocol::Anthropic
    {
        // 周末窗口内、模型是 GLM-5.4 时才走 off-peak（1 亿额度）。
        // GLM-5.3-Flash 活动已结束，其它模型和工作日夜间直接走订阅路径。
        let model = request_body
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let prefer_free = aikun_channels::adapters::zcode::upstream_free(model, now);
        if prefer_free && offpeak_take {
            let base = if provider.anthropic_base_url.trim().is_empty() {
                provider.openai_base_url.trim()
            } else {
                provider.anthropic_base_url.trim()
            };
            match crate::zcode::offpeak::chat(
                base,
                &provider.api_key,
                &request_body,
                true,
                bm_token,
            )
            .await
            {
                Ok((resp, waited)) if resp.status().is_success() => {
                    let latency = start.elapsed().as_millis() as f64;
                    debug!("zcode 闲时免费优先命中(等待 {waited}s)");
                    return Ok((resp, latency));
                }
                Ok((resp, _)) => {
                    // 闲时免费桶用尽或不可用（常见「额度已用尽」）时继续走订阅路径，
                    // 不把免费桶的错误直接返回给用户。info 级并带上(脱敏后的)
                    // 上游原因:这是改走订阅通道的理由,排查时在终端就得看见。
                    let status = resp.status().as_u16();
                    let body: Value = read_json_limited(resp, MAX_RESP_BODY)
                        .await
                        .unwrap_or_else(|_| json!({}));
                    let msg = body["error"]["message"]
                        .as_str()
                        .or_else(|| body["msg"].as_str())
                        .unwrap_or("");
                    let secrets = provider_secrets(provider);
                    let secrets: Vec<&str> = secrets.iter().map(String::as_str).collect();
                    tracing::info!(
                        "zcode off-peak 非 2xx({status})，回退订阅路径: {}",
                        redact_secrets(msg, &secrets)
                    );
                }
                Err(e) => {
                    tracing::info!("zcode off-peak 失败，回退订阅路径: {e}");
                }
            }
        }
        // 官方 ZCode 逻辑：有业务 token 时签发 PAT，打 ultra 路径。
        // 订阅额度只认 PAT；纯 JWT 常被算到免费桶，免费桶空了就「额度已用尽」。
        if let Some(bm) = bm_token.filter(|t| !t.trim().is_empty()) {
            // 用 PAT 作为 key，打 adapter 决定的 ultra 路径（国内=ultra）
            let mut p = provider.clone();
            let ultra_adapter = aikun_channels::adapter_for(&p);
            ultra_adapter.prepare_request(&p, protocol, &mut request_body);
            let ultra_url = ultra_adapter.chat_url(&p, protocol);
            // 最多两轮:PAT 被上游 401 拒绝就丢弃这一枚、重签一次再发(官方
            // 客户端的恢复路径)。PAT 平时在到期前换新;401 只在它被提前吊销
            // 或本地时效算错时出现——2026-12-22 前这里把 401 直接当最终结果
            // 返回,转发链路会按"上游 401"立刻自动禁用渠道,两条 ZCode 渠道
            // 同时中招时 GLM 请求成片 503。
            for attempt in 0..2 {
                let pat = match crate::zcode::pat::ensure_pat(bm).await {
                    Ok(pat) => pat,
                    // 没签出 PAT(业务 token 过期等):下面走 JWT。
                    Err(e) => {
                        tracing::warn!("zcode PAT 签发失败:{e}");
                        break;
                    }
                };
                p.api_key = pat.clone();
                let mut req = client.post(&ultra_url).json(&request_body);
                for (k, v) in ultra_adapter.auth_headers(&p.api_key, protocol) {
                    req = req.header(k, v);
                }
                for (k, v) in ultra_adapter.extra_headers(protocol) {
                    req = req.header(k, v);
                }
                match req.send().await {
                    Ok(resp) if resp.status().is_success() => {
                        let latency = start.elapsed().as_millis() as f64;
                        debug!(
                            "zcode 官方 ultra 通道(PAT)命中:{}",
                            sanitize_log_url(&ultra_url)
                        );
                        return Ok((resp, latency));
                    }
                    Ok(resp) if resp.status().as_u16() == 401 && attempt == 0 => {
                        // 只丢弃被拒的这一枚:并发请求里迟到的 401 不会误删
                        // 已经换新的代次。
                        crate::zcode::pat::invalidate(bm, &pat);
                        tracing::warn!("zcode ultra(PAT) 回 401:丢弃这枚 PAT,重新签发后重试一次");
                        continue;
                    }
                    // 上游对订阅通道的正式答复(429 限额 / 4xx 等)即最终
                    // 结果:**不再回落裸 JWT**。免费桶要先取号(上面的
                    // off-peak 分支),裸 JWT 打 ultra 只会得到 401「令牌
                    // 已过期或验证不正确」——2026-11-29 实录:周额度用尽
                    // (429 [1310])被这层 401 盖住,界面上像凭据过期,
                    // 转发链路还会按"上游 401"把渠道自动禁用。
                    Ok(resp) => {
                        let status = resp.status().as_u16();
                        if status == 401 {
                            // 重签后仍被拒:这枚也不能留着给后面的请求用。
                            crate::zcode::pat::invalidate(bm, &pat);
                        }
                        let latency = start.elapsed().as_millis() as f64;
                        tracing::warn!("zcode ultra(PAT)非 2xx({status}),作为最终结果返回");
                        return Ok((resp, latency));
                    }
                    // 传输层失败(连接 / 超时):下面仍用渠道 JWT 再试一次。
                    Err(e) => {
                        tracing::warn!("zcode ultra(PAT)请求失败:{e}");
                        break;
                    }
                }
            }
        } else {
            tracing::warn!(
                "zcode 账号无业务 token，将用 JWT 打 ultra。若上游报额度已用尽，请在反代页重新在线登录以补全 business_token（订阅额度只认 PAT）"
            );
        }
        // 无业务 token、PAT 签发失败或 ultra 传输失败时，仍走 adapter 动态路径
        // （国内=ultra，国际=ultra-zai），使用渠道 JWT。不再强制降级到
        // off-peak / 旧 plan。(ultra 对 PAT 请求回了 HTTP 错误的不再回落到
        // 这里,见上。)
        // （off-peak 仅在显式需要免费额度排队时由调用方控制）
    }

    // 同 chat.rs:转发日志是每请求热路径,降级 debug。
    debug!(
        "Forwarding {} request to {} ({}){}",
        protocol,
        provider.name,
        sanitize_log_url(&url),
        // 强制直连的类型即便填了代理也不走,日志不说谎
        if provider.proxy_url.is_empty() || adapter.force_direct() {
            String::new()
        } else {
            format!(" via proxy {}", sanitize_proxy_url(&provider.proxy_url))
        }
    );

    let req = client
        .post(&url)
        .header("Content-Type", "application/json")
        .json(&request_body);
    let mut req = req;
    for (k, v) in adapter.auth_headers(&provider.api_key, protocol) {
        req = req.header(k, v);
    }
    // 带渠道行与(映射后的)请求体取附加头:Grok Build 这类适配器要据此发
    // model-override 与稳定派生的会话 id(prepare_request 已在上方跑过)。
    for (k, v) in adapter.extra_headers_for(Some(provider), protocol, Some(&request_body)) {
        req = req.header(k, v);
    }

    // 流式响应总时长任意,client 不带整体超时(中段 stall 由流读取侧的
    // idle 超时约束);但首字节必须有界:上游 accept 后迟迟不发响应头时
    // 按传输失败处理并故障转移,而不是挂到整体重试 deadline 才被取消。
    // 首字节上界来自 AIKUN_TTFB_TIMEOUT_SECS(9.2),不再借道渠道超时。
    // WorkBuddy 的上游恒为 SSE(适配器把 stream 改成了 true):下游要非流式时
    // 首字节同样要有界。
    let upstream_streams =
        stream || provider.channel_kind.trim() == aikun_channels::adapters::workbuddy::KIND;
    let send_result = if upstream_streams {
        match tokio::time::timeout(
            std::time::Duration::from_secs(ttfb_timeout_secs.max(1)),
            req.send(),
        )
        .await
        {
            Ok(r) => r,
            Err(_) => {
                let latency = start.elapsed().as_millis() as f64;
                warn!(
                    "Request to {} timed out waiting for response headers ({}s)",
                    provider.name, ttfb_timeout_secs
                );
                return Err(SendFailure::upstream_failed(
                    latency,
                    format!("timed out waiting for response headers ({ttfb_timeout_secs}s)"),
                ));
            }
        }
    } else {
        req.send().await
    };

    match send_result {
        Ok(resp) => {
            let latency = start.elapsed().as_millis() as f64;
            Ok((resp, latency))
        }
        Err(e) => {
            let latency = start.elapsed().as_millis() as f64;
            // 完整 reqwest 错误的 URL 可能带查询串凭证(key=…),剥离后
            // 才进服务端日志(9.8);带上错误链根因(连接被拒 / DNS / 超时),
            // 根因随 SendFailure 一路带到失败日志的 error_message。
            let detail = describe_error(e);
            warn!("Request to {} failed: {}", provider.name, detail);
            // 返回终端用户的文案保持通用，避免泄露渠道拓扑
            Err(SendFailure::upstream_failed(latency, detail))
        }
    }
}

/// 字节级透传发送(通用端点并入管线后的 NoConversion 形态):按适配器的
/// OpenAI 鉴权头原样转发 body 到 `{openai_base_url}/<path>`,无协议转换、
/// 无请求体修补。失败语义与 [`send_request`] 一致(合成 502 错误体 +
/// 根因,见 [`SendFailure`])。
#[allow(clippy::too_many_arguments)]
pub async fn send_raw(
    clients: &Mutex<HashMap<String, Client>>,
    provider: &Provider,
    path: &str,
    request_body: &Value,
    fallback_timeout_secs: u64,
    connect_timeout_secs: u64,
    ttfb_timeout_secs: u64,
) -> Result<(reqwest::Response, f64), SendFailure> {
    let start = Instant::now();
    let timeout = if provider.timeout_secs > 0 {
        provider.timeout_secs as u64
    } else {
        fallback_timeout_secs
    };
    let adapter = aikun_channels::adapter_for(provider);
    let client = cached_client_for(
        clients,
        provider,
        &provider.name,
        timeout,
        connect_timeout_secs,
    );
    let url = build_api_url(
        aikun_channels::base_url_for(provider, aikun_protocol::Protocol::OpenAi),
        &format!("/{path}"),
    );
    debug!(
        "Forwarding passthrough /{} to {} ({})",
        path,
        provider.name,
        sanitize_log_url(&url)
    );
    let req = client
        .post(&url)
        .header("Content-Type", "application/json")
        .json(request_body);
    let mut req = req;
    // 免密钥本地上游不携带 Authorization(空 Bearer 会让部分上游 401)。
    if !provider.api_key.is_empty() {
        for (k, v) in adapter.auth_headers(&provider.api_key, aikun_protocol::Protocol::OpenAi) {
            req = req.header(k, v);
        }
        for (k, v) in adapter.extra_headers_for(
            Some(provider),
            aikun_protocol::Protocol::OpenAi,
            Some(request_body),
        ) {
            req = req.header(k, v);
        }
    }
    // 透传恒为非流式:整体超时由 client(timeout)承担,与旧 passthrough
    // 一致;ttfb 参数在此路径仅保持签名对齐(整体超时已覆盖首字节)。
    let _ = ttfb_timeout_secs;
    match req.send().await {
        Ok(resp) => Ok((resp, start.elapsed().as_millis() as f64)),
        Err(e) => {
            let latency = start.elapsed().as_millis() as f64;
            let detail = describe_error(e);
            warn!(
                "Passthrough request to {} failed: {}",
                provider.name, detail
            );
            Err(SendFailure::upstream_failed(latency, detail))
        }
    }
}

/// Extract the model name from a request body.
pub fn extract_model(request_body: &Value) -> String {
    request_body["model"]
        .as_str()
        .unwrap_or("unknown")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 错误描述带错误链根因、不带 URL:对无人监听的端口发请求,文案里能看出是
    /// 连接被拒,而不是只有一句「error sending request」。
    #[test]
    fn describe_error_includes_root_cause_without_url() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(std::time::Duration::from_secs(3))
                .build()
                .unwrap();
            let err = client
                .get("http://127.0.0.1:9/v1/chat/completions?api_key=SECRET")
                .send()
                .await
                .unwrap_err();
            let described = describe_error(err);
            assert!(
                !described.contains("127.0.0.1:9"),
                "URL 不进文案:{described}"
            );
            assert!(!described.contains("SECRET"), "查询串不进文案:{described}");
            assert!(
                described.to_lowercase().contains("refused")
                    || described.to_lowercase().contains("connect"),
                "应带连接层根因:{described}"
            );
        });
    }

    #[test]
    fn api_url_appends_v1_when_missing() {
        assert_eq!(
            build_api_url("https://api.openai.com", "/chat/completions"),
            "https://api.openai.com/v1/chat/completions"
        );
        // Trailing slash on the base is trimmed.
        assert_eq!(
            build_api_url("https://api.openai.com/", "/models"),
            "https://api.openai.com/v1/models"
        );
    }

    #[test]
    fn api_url_keeps_existing_v1() {
        assert_eq!(
            build_api_url("https://api.openai.com/v1", "/models"),
            "https://api.openai.com/v1/models"
        );
        assert_eq!(
            build_api_url("https://x.com/v1/", "/messages"),
            "https://x.com/v1/messages"
        );
    }

    #[test]
    fn api_url_keeps_other_version_segments() {
        assert_eq!(
            build_api_url("https://x.com/v1beta", "/messages"),
            "https://x.com/v1beta/messages"
        );
        assert_eq!(
            build_api_url("https://x.com/v2", "/models"),
            "https://x.com/v2/models"
        );
        // 非版本段（如网关前缀）仍追加 /v1
        assert_eq!(
            build_api_url("https://x.com/gateway", "/models"),
            "https://x.com/gateway/v1/models"
        );
    }

    #[test]
    fn api_url_full_endpoint_not_appended() {
        // base 已含完整端点路径时原样使用（如 Azure 部署 URL）
        assert_eq!(
            build_api_url(
                "https://x.com/openai/deployments/d/chat/completions",
                "/chat/completions"
            ),
            "https://x.com/openai/deployments/d/chat/completions"
        );
        assert_eq!(
            build_api_url("https://x.com/v1/messages", "/messages"),
            "https://x.com/v1/messages"
        );
    }

    #[test]
    fn api_url_preserves_query() {
        assert_eq!(
            build_api_url("https://x.com/v1beta?key=abc", "/messages"),
            "https://x.com/v1beta/messages?key=abc"
        );
        assert_eq!(
            build_api_url("https://x.com?api-version=2024-01-01", "/chat/completions"),
            "https://x.com/v1/chat/completions?api-version=2024-01-01"
        );
        // 完整端点 + query：不追加，query 原样保留
        assert_eq!(
            build_api_url(
                "https://x.com/d/chat/completions?api-version=1&x=2",
                "/chat/completions"
            ),
            "https://x.com/d/chat/completions?api-version=1&x=2"
        );
    }

    #[test]
    fn proxy_url_sanitized_for_logs() {
        assert_eq!(
            sanitize_proxy_url("socks5://user:pass@proxy.local:1080"),
            "socks5://proxy.local:1080"
        );
        assert_eq!(
            sanitize_proxy_url("http://proxy.local:8080"),
            "http://proxy.local:8080"
        );
        assert_eq!(sanitize_proxy_url("user:pass@host:1"), "host:1");
        assert_eq!(sanitize_proxy_url(""), "");
    }

    #[test]
    fn log_url_strips_query_and_userinfo() {
        assert_eq!(
            sanitize_log_url("https://user:pw@x.com/v1/chat/completions?api-version=1&key=abc"),
            "https://x.com/v1/chat/completions"
        );
        assert_eq!(
            sanitize_log_url("https://x.com/v1/models"),
            "https://x.com/v1/models"
        );
    }

    #[test]
    fn model_extraction() {
        assert_eq!(extract_model(&json!({"model": "gpt-4"})), "gpt-4");
        assert_eq!(extract_model(&json!({})), "unknown");
        assert_eq!(extract_model(&json!({"model": null})), "unknown");
    }

    /// 9.8:带密钥的输入跑一遍,输出不得出现明文。
    #[test]
    fn redact_secrets_masks_upstream_keys() {
        let key = "sk-live-0123456789abcdef";
        let msg = format!("Invalid API key {key} provided by proxy user:pw@host");
        let out = redact_secrets(&msg, &[key, "user:pw"]);
        assert!(!out.contains(key), "key leaked: {out}");
        assert!(!out.contains("user:pw"), "proxy creds leaked: {out}");
        assert!(out.contains("***"));
        // 短"密钥"不替换(< 4 字符无脱敏价值,只会打烂文本)
        assert_eq!(redact_secrets("abc", &["abc"]), "abc");
        assert_eq!(redact_secrets("", &[""]), "");
    }

    #[test]
    fn redact_json_secrets_masks_every_string_field() {
        let key = "sk-up-abcdef123456";
        let body = json!({
            "error": {"message": format!("unauthorized: bad key {key}"), "type": "auth"},
            "detail": {"echo": key}
        });
        let out = redact_json_secrets(&body, &[key]);
        let raw = serde_json::to_string(&out).unwrap();
        assert!(!raw.contains(key), "key leaked: {raw}");
        assert!(raw.contains("***"));
    }

    #[test]
    fn provider_secrets_collects_key_and_proxy_userinfo() {
        let p = crate::models::Provider {
            api_key: "sk-xyz".into(),
            proxy_url: "socks5://alice:secret@proxy.local:1080".into(),
            ..transport_test_provider()
        };
        let secrets = provider_secrets(&p);
        assert!(secrets.contains(&"sk-xyz".to_string()));
        assert!(secrets.contains(&"alice:secret".to_string()));
        // 无代理 userinfo 的渠道只收集 api_key
        let p2 = crate::models::Provider {
            api_key: "sk-abc".into(),
            proxy_url: "http://proxy.local:8080".into(),
            ..transport_test_provider()
        };
        assert_eq!(provider_secrets(&p2), vec!["sk-abc".to_string()]);
    }

    /// 强制直连形态:缓存键与普通形态区分开(同一 timeout / connect 下不混用);
    /// `cached_client_for` 按渠道类型选——kimi-code 即便填了代理也拿直连客户端,
    /// generic 照常按代理建。
    #[test]
    fn direct_client_has_distinct_cache_key_and_ignores_proxy() {
        let clients: Mutex<HashMap<String, Client>> = Mutex::new(HashMap::new());
        cached_client_direct(&clients, "t", 30, 15);
        cached_client(&clients, "", "t", 30, 15);
        cached_client(&clients, "http://127.0.0.1:9", "t", 30, 15);
        let mut keys: Vec<String> = clients.lock().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                "http://127.0.0.1:9|30|15".to_string(),
                "no-proxy|30|15".to_string(),
                "|30|15".to_string(),
            ]
        );
        // 同键复用:不新增条目
        cached_client_direct(&clients, "another-context", 30, 15);
        assert_eq!(clients.lock().unwrap().len(), 3);
        // 按渠道类型选:Kimi Code 忽略代理(直连条目已存在),generic 按代理建
        let mut p = transport_test_provider();
        p.channel_kind = "kimi-code".into();
        p.proxy_url = "http://127.0.0.1:9".into();
        cached_client_for(&clients, &p, "t", 30, 15);
        assert_eq!(
            clients.lock().unwrap().len(),
            3,
            "直连条目已存在,代理被忽略"
        );
        p.channel_kind = "generic".into();
        p.proxy_url = "http://127.0.0.1:10".into();
        cached_client_for(&clients, &p, "t", 30, 15);
        assert!(
            clients
                .lock()
                .unwrap()
                .contains_key("http://127.0.0.1:10|30|15")
        );
    }

    fn transport_test_provider() -> crate::models::Provider {
        crate::models::Provider {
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
            api_key: String::new(),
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
}
