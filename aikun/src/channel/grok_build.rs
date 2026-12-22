//! Grok Build 账号模块:OAuth 应用定义、设备码在线登录、账号信息、拉模型。
//!
//! 对照 xai-org/grok-build(HEAD 2bdd1d6a):
//! * 设备码:xai-grok-login/src/device_code.rs:100-255 —— `POST {issuer}/oauth2/device/code`,
//!   form `client_id`、`scope`(官方默认 scope 全量,config.rs:16-29)、
//!   `referrer=grok-build`;头 `x-grok-client-version` + `x-grok-client-surface`
//!   (授权由人在浏览器里完成 → `ui`)。轮询 `POST {issuer}/oauth2/token`,form
//!   `grant_type=urn:ietf:params:oauth:grant-type:device_code`、`device_code`、
//!   `client_id`;`authorization_pending` / `slow_down` 继续,`access_denied` /
//!   `expired_token` 终止;token 端点 5xx / 429 / `temporarily_unavailable` 是暂时
//!   不可用,登录流保留、回 502 等前端下一拍重试。
//! * 刷新交给共用凭证管理器(channel/oauth.rs):`POST {issuer}/oauth2/token`,
//!   form `grant_type=refresh_token&refresh_token=…&client_id=…`
//!   (oidc/protocol.rs:487-500)。
//! * 订阅 / 额度 / 目录(cli-chat-proxy,均挂 access token):
//!   `GET {base}/user?include=subscription`(shell/agent/subscription_check.rs:33-62)、
//!   `GET {base}/billing?format=credits`、`GET {base}/models`
//!   (chenyme/grok2api cli/adapter.go、billing.go 的解析口径)。
//!
//! 登录与全部上游请求都走渠道代理(默认 `http://127.0.0.1:7897`,由前端在
//! login-init 里传入并随渠道落库)。

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
};
use serde_json::{Value, json};
use tracing::{info, warn};

use aikun_channels::adapters::grok_build::{BASE, CLIENT_VERSION, DEFAULT_MODELS, KIND};
use aikun_channels::{Provider, base_url_for};
use aikun_store::postgres::channels_store::{NewProvider, ProviderPatch};

use crate::AppState;
use crate::channel::oauth::{CredentialError, OAuthApp, RELOGIN_HINT, TokenManager, Tokens};
use crate::channel::problem;

/// OAuth client_id(官方 CLI 明文:xai-grok-login/src/config.rs:380;chenyme、
/// AIClient2API 三方一致)。公开客户端,无 secret。
pub const CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";

/// 官方默认 OAuth issuer;`AIKUN_GROK_OAUTH_ISSUER` 可覆盖(端到端测试指向模拟服务)。
pub(crate) const DEFAULT_ISSUER: &str = "https://auth.x.ai";

/// 官方默认 scope(config.rs:16-29):`offline_access` 保证拿到 refresh token,
/// `grok-cli:access` 授权 token 打代理。
const SCOPE: &str = "openid profile email offline_access grok-cli:access api:access \
                     conversations:read conversations:write workspaces:read workspaces:write";

const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

pub const WEBSITE: &str = "https://grok.com";

/// 上游没给 interval / expires_in 时的缺省(与 chenyme 同口径)。
const DEFAULT_POLL_INTERVAL_SECS: u64 = 5;
const DEFAULT_DEVICE_EXPIRY_SECS: u64 = 1800;
/// 上游回 slow_down 时轮询间隔的增量(官方 DEVICE_SLOW_DOWN_INCREMENT_SECS)。
const SLOW_DOWN_INCREMENT_SECS: u64 = 5;

/// 账号信息三个接口各自的单次超时。
const ACCOUNT_TIMEOUT: Duration = Duration::from_secs(15);

type Problem = (StatusCode, Json<Value>);

// ---------- 配置与 OAuth 应用登记 ----------

fn issuer_cell() -> &'static Mutex<String> {
    static ISSUER: LazyLock<Mutex<String>> =
        LazyLock::new(|| Mutex::new(DEFAULT_ISSUER.to_string()));
    &ISSUER
}

fn issuer() -> String {
    issuer_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// 启动时调用(main.rs):注入 OAuth issuer 并把本应用登记进凭证管理器。
/// 配置在启动时一次性注入,不在 `app_for` 里读环境变量(与熔断器的
/// `breaker::configure` 同一做法)。
pub fn init(issuer: String) {
    *issuer_cell().lock().unwrap_or_else(|e| e.into_inner()) =
        issuer.trim().trim_end_matches('/').to_string();
    TokenManager::shared().register_app(KIND, oauth_app);
}

/// Grok Build 的 OAuth 应用:token 端点只随 issuer 变,与渠道行无关。
pub fn oauth_app(_provider: &Provider) -> OAuthApp {
    OAuthApp {
        kind: KIND,
        token_url: format!("{}/oauth2/token", issuer()),
        client_id: CLIENT_ID,
        headers: vec![
            ("x-grok-client-version", CLIENT_VERSION.to_string()),
            ("x-grok-client-surface", "ui".to_string()),
        ],
        // 登录与全部上游请求都走渠道代理
        force_direct: false,
        extra_form: Vec::new(),
        grant: crate::channel::oauth::TokenGrant::Form,
    }
}

// ---------- 设备码登录:协议层 ----------

/// 设备码授权响应(device_code.rs:67-74)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceFlow {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub interval: u64,
    pub expires_in: u64,
}

/// 授权链接:上游给了 `verification_uri_complete` 就用它;没给则把 user_code
/// 拼进 `verification_uri`(官方 CLI 的防钓鱼做法,device_code.rs:281-292)。
pub fn authorize_url(flow: &DeviceFlow) -> String {
    if let Some(uri) = flow
        .verification_uri_complete
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        return uri.to_string();
    }
    let sep = if flow.verification_uri.contains('?') {
        '&'
    } else {
        '?'
    };
    format!("{}{sep}user_code={}", flow.verification_uri, flow.user_code)
}

/// 授权链接只接受 https,或本机 http(测试 / 自建 issuer);拒绝控制字符与其它
/// scheme(官方 validate_verification_uri,device_code.rs:464-475)。
fn valid_verification_uri(uri: &str) -> bool {
    if uri.chars().any(char::is_control) {
        return false;
    }
    uri.starts_with("https://")
        || uri.starts_with("http://localhost")
        || uri.starts_with("http://127.0.0.1")
}

/// device/code 响应 → DeviceFlow。字段缺失、user_code 含非 `[A-Z0-9-]` 字符、
/// 授权链接 scheme 不合法都报错(官方口径:防恶意 issuer 注入)。
pub fn parse_device_code(body: &Value) -> Result<DeviceFlow, String> {
    let text = |k: &str| {
        body[k]
            .as_str()
            .map(str::trim)
            .unwrap_or_default()
            .to_string()
    };
    let flow = DeviceFlow {
        device_code: text("device_code"),
        user_code: text("user_code"),
        verification_uri: text("verification_uri"),
        verification_uri_complete: Some(text("verification_uri_complete"))
            .filter(|s| !s.is_empty()),
        interval: body["interval"]
            .as_u64()
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_POLL_INTERVAL_SECS),
        expires_in: body["expires_in"]
            .as_u64()
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_DEVICE_EXPIRY_SECS),
    };
    if flow.device_code.is_empty() || flow.user_code.is_empty() || flow.verification_uri.is_empty()
    {
        return Err("xAI Device OAuth 返回字段不完整".to_string());
    }
    if !flow
        .user_code
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return Err("xAI Device OAuth 返回的 user_code 格式不合法".to_string());
    }
    if !valid_verification_uri(&flow.verification_uri)
        || flow
            .verification_uri_complete
            .as_deref()
            .is_some_and(|u| !valid_verification_uri(u))
    {
        return Err("xAI Device OAuth 返回的授权链接不合法".to_string());
    }
    Ok(flow)
}

/// 一次轮询的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PollOutcome {
    /// 用户还没授权,继续轮询;`slow_down` 为真表示上游要求放慢。
    Pending { slow_down: bool },
    /// 拿到 access token(成功判定 = 响应里有 access_token)。
    Ready(Tokens),
    /// 终止:用户拒绝 / 设备码过期 / 其它 OAuth 错误。
    Failed { code: String, message: String },
    /// token 端点 5xx / 429 / `temporarily_unavailable`(上游或代理抖动):登录流
    /// 保留,稍后重试(与 Kimi 同口径;前端对 502 自动重试)。
    Transient(String),
}

/// token 端点对设备码轮询的响应分类(device_code.rs:220-255;chenyme
/// oauth.go:116-137)。上游对 pending 也可能回 200,所以成功只认 access_token。
pub fn classify_poll(status: u16, body: &Value) -> PollOutcome {
    if let Some(tokens) = parse_tokens(body) {
        return PollOutcome::Ready(tokens);
    }
    let code = body["error"].as_str().unwrap_or_default().to_string();
    let description = body["error_description"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    // 暂时不可用的文案:带上上游状态码,有描述再附上
    let unavailable = || {
        PollOutcome::Transient(format!(
            "xAI 登录服务暂时不可用(HTTP {status}){}",
            if description.is_empty() {
                String::new()
            } else {
                format!(":{description}")
            }
        ))
    };
    match code.as_str() {
        "authorization_pending" => PollOutcome::Pending { slow_down: false },
        "slow_down" => PollOutcome::Pending { slow_down: true },
        "access_denied" => PollOutcome::Failed {
            code,
            message: "授权被拒绝,请重新发起登录并同意授权".to_string(),
        },
        "expired_token" => PollOutcome::Failed {
            code,
            message: "设备码已过期,请重新发起登录".to_string(),
        },
        // 上游或代理抖一次不该让用户在浏览器里授权到一半的登录作废
        "temporarily_unavailable" => unavailable(),
        _ if status >= 500 || status == 429 => unavailable(),
        _ => PollOutcome::Failed {
            code: if code.is_empty() {
                format!("http_{status}")
            } else {
                code
            },
            message: if description.is_empty() {
                format!("xAI 登录失败(HTTP {status})")
            } else {
                format!("xAI 登录失败:{description}")
            },
        },
    }
}

/// token 端点成功响应 → Tokens(expires_in 缺省 3600;refresh_token 可缺省)。
fn parse_tokens(body: &Value) -> Option<Tokens> {
    let access_token = body["access_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    Some(Tokens {
        access_token: access_token.to_string(),
        refresh_token: body["refresh_token"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        expires_in: body["expires_in"]
            .as_f64()
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v as u64)
            .unwrap_or(3600),
    })
}

// ---------- 在途登录流 ----------

struct PendingLogin {
    flow: DeviceFlow,
    proxy_url: String,
    started: Instant,
}

static FLOWS: LazyLock<Mutex<HashMap<String, PendingLogin>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn flows_mut() -> std::sync::MutexGuard<'static, HashMap<String, PendingLogin>> {
    FLOWS.lock().unwrap_or_else(|e| e.into_inner())
}

/// 清掉过期登录流(设备码到期即不可再用)。
fn purge_expired_flows() {
    flows_mut().retain(|_, p| p.started.elapsed().as_secs() < p.flow.expires_in.max(1));
}

/// 登录用的 HTTP 客户端:走 init 请求里指定的代理。
fn login_client(
    clients: &Mutex<HashMap<String, reqwest::Client>>,
    proxy_url: &str,
    connect_timeout_secs: u64,
) -> reqwest::Client {
    crate::channel::transport::cached_client(
        clients,
        proxy_url,
        "grok-login",
        30,
        connect_timeout_secs,
    )
}

async fn login_init(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, Problem> {
    purge_expired_flows();
    let proxy_url = body["proxy_url"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_string();
    let client = login_client(
        &state.clients,
        &proxy_url,
        state.config.connect_timeout_secs,
    );
    let flow = start_device_flow(&client).await.map_err(|e| {
        warn!("grok 在线登录发起失败: {e}");
        problem(StatusCode::BAD_GATEWAY, "device_code_failed", e)
    })?;
    let flow_id = uuid::Uuid::new_v4().to_string();
    flows_mut().insert(
        flow_id.clone(),
        PendingLogin {
            flow: flow.clone(),
            proxy_url,
            started: Instant::now(),
        },
    );
    Ok(Json(json!({
        "flow_id": flow_id,
        "authorize_url": authorize_url(&flow),
        "user_code": flow.user_code,
        "expires_in": flow.expires_in,
        "interval": flow.interval,
    })))
}

/// `POST {issuer}/oauth2/device/code`(device_code.rs:100-172)。
async fn start_device_flow(client: &reqwest::Client) -> Result<DeviceFlow, String> {
    let url = format!("{}/oauth2/device/code", issuer());
    let resp = client
        .post(&url)
        .header("x-grok-client-version", CLIENT_VERSION)
        .header("x-grok-client-surface", "ui")
        .form(&[
            ("client_id", CLIENT_ID),
            ("scope", SCOPE),
            ("referrer", "grok-build"),
        ])
        .send()
        .await
        .map_err(|e| format!("请求 xAI 设备码端点失败: {}", describe(e)))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(format!(
            "xAI 设备码端点返回 HTTP {status}: {}",
            snippet(&text)
        ));
    }
    let body: Value =
        serde_json::from_str(&text).map_err(|_| "xAI 设备码端点响应不是合法 JSON".to_string())?;
    parse_device_code(&body)
}

async fn login_poll(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, Problem> {
    purge_expired_flows();
    let flow_id = body["flow_id"].as_str().unwrap_or_default().to_string();
    let Some(pending) = flows_mut().remove(&flow_id) else {
        return Err(problem(
            StatusCode::NOT_FOUND,
            "not_found",
            "登录流不存在或已过期,请重新发起登录",
        ));
    };
    // 本地时钟也判过期:上游可能对失效的设备码一直回 pending。
    if pending.started.elapsed().as_secs() >= pending.flow.expires_in.max(1) {
        return Err(problem(
            StatusCode::GONE,
            "expired_token",
            "设备码已过期,请重新发起登录",
        ));
    }
    let client = login_client(
        &state.clients,
        &pending.proxy_url,
        state.config.connect_timeout_secs,
    );
    let mut pending = pending;
    let (outcome, id_token) = match poll_device_token(&client, &pending.flow).await {
        Ok(o) => o,
        Err(e) => {
            // 传输故障:登录流保留,前端稍后重试即可
            flows_mut().insert(flow_id, pending);
            return Err(problem(StatusCode::BAD_GATEWAY, "device_poll_failed", e));
        }
    };
    match outcome {
        PollOutcome::Pending { slow_down } => {
            // slow_down:按官方口径拉长间隔,随 pending 响应带给前端
            if slow_down {
                pending.flow.interval += SLOW_DOWN_INCREMENT_SECS;
            }
            let interval = pending.flow.interval;
            flows_mut().insert(flow_id, pending);
            Ok(Json(json!({ "status": "pending", "interval": interval })))
        }
        PollOutcome::Transient(message) => {
            // token 端点 5xx / 429:上游或代理抖动,登录流保留,前端稍后重试
            warn!("grok token 端点暂时不可用,登录流保留: {message}");
            flows_mut().insert(flow_id, pending);
            Err(problem(
                StatusCode::BAD_GATEWAY,
                "device_poll_failed",
                message,
            ))
        }
        PollOutcome::Failed { code, message } => {
            let status = if code == "expired_token" {
                StatusCode::GONE
            } else {
                StatusCode::BAD_REQUEST
            };
            Err(problem(status, &code, message))
        }
        PollOutcome::Ready(tokens) => {
            let created = create_channel(
                &state,
                &client,
                &pending.proxy_url,
                tokens,
                id_token.as_deref(),
            )
            .await?;
            Ok(Json(json!({
                "status": "ready",
                "provider_id": created.id,
                "name": created.name,
            })))
        }
    }
}

/// `POST {issuer}/oauth2/token`(设备码授权,device_code.rs:186-255)。成功时
/// 连同响应里的 `id_token` 一起带回(官方 CLI 从它取邮箱做展示名)。
async fn poll_device_token(
    client: &reqwest::Client,
    flow: &DeviceFlow,
) -> Result<(PollOutcome, Option<String>), String> {
    let url = format!("{}/oauth2/token", issuer());
    let resp = client
        .post(&url)
        .header("x-grok-client-version", CLIENT_VERSION)
        .header("x-grok-client-surface", "ui")
        .form(&[
            ("grant_type", DEVICE_GRANT),
            ("device_code", flow.device_code.as_str()),
            ("client_id", CLIENT_ID),
        ])
        .send()
        .await
        .map_err(|e| format!("请求 xAI token 端点失败: {}", describe(e)))?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let id_token = body["id_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok((classify_poll(status, &body), id_token))
}

/// 登录成功后建渠道:api_key 存 refresh token;名称取邮箱前缀;随后尽力拉一次
/// `/models` 写回,失败用兜底目录。
///
/// **建渠道前不走凭证管理器换发**:设备码流程已给出 access token,再换发一次
/// 会在 refresh token 落库之前就把它轮换掉。
async fn create_channel(
    state: &AppState,
    client: &reqwest::Client,
    proxy_url: &str,
    tokens: Tokens,
    id_token: Option<&str>,
) -> Result<Provider, Problem> {
    let Some(refresh_token) = tokens.refresh_token.filter(|t| !t.trim().is_empty()) else {
        return Err(problem(
            StatusCode::BAD_GATEWAY,
            "missing_refresh_token",
            "xAI 未返回 refresh_token,无法托管凭证,请重新登录",
        ));
    };
    let name = format!(
        "grok-{}",
        channel_name_suffix(&tokens.access_token, id_token)
    );
    let created = state
        .store
        .channels
        .create_provider(NewProvider {
            id: None,
            name,
            provider_type: "openai".into(),
            channel_kind: KIND.into(),
            openai_base_url: BASE.into(),
            anthropic_base_url: BASE.into(),
            api_key_plain: refresh_token,
            models_json: "[]".into(),
            model_mapping_json: "{}".into(),
            protocols_json: r#"["openai","anthropic","responses"]"#.into(),
            default_protocol: "openai".into(),
            priority: 0,
            weight: 1.0,
            max_retries: 3,
            timeout_secs: 120,
            proxy_url: proxy_url.into(),
            note: String::new(),
            website_url: WEBSITE.into(),
            balance_url: String::new(),
        })
        .await
        .map_err(|e| {
            tracing::error!("grok 在线登录建渠道失败: {e}");
            problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "create_failed",
                "建渠道失败",
            )
        })?;
    info!("grok 在线登录成功,已建渠道 {}", created.id);

    // 首拉模型目录:直接用设备码流程给的 access token(不换发)。目标根默认就是
    // 渠道地址;端到端测试经配置把它改指模拟服务(见 oauth::login_initial_fetch_base)。
    let models = match fetch_models(
        client,
        &tokens.access_token,
        &crate::channel::oauth::login_initial_fetch_base(&created.openai_base_url),
    )
    .await
    {
        Ok(m) if !m.is_empty() => m,
        Ok(_) => default_models(),
        Err(e) => {
            warn!(
                "grok 在线登录后拉模型失败,用兜底目录: provider={} {e}",
                created.id
            );
            default_models()
        }
    };
    let patch = ProviderPatch {
        models_json: Some(serde_json::to_string(&models).unwrap_or_default()),
        ..Default::default()
    };
    let _ = state
        .store
        .channels
        .update_provider(&created.id, patch)
        .await;
    Ok(created)
}

/// 适配器的兜底模型目录(登录后首拉失败、新建态拉模型都用它)。
pub fn default_models() -> Vec<String> {
    DEFAULT_MODELS.iter().map(|s| s.to_string()).collect()
}

/// 渠道名后缀:邮箱前缀——先看 `id_token`(官方 CLI 的做法,device_code.rs:
/// 409-413),没有再看 access token 的 `email` claim;都取不到用随机后缀。
/// 只保留字母数字与 `._-`,最多 32 字符。
fn channel_name_suffix(access_token: &str, id_token: Option<&str>) -> String {
    let email_of =
        |token: &str| jwt_claims(token).and_then(|c| c["email"].as_str().map(str::to_string));
    let email = id_token
        .and_then(email_of)
        .or_else(|| email_of(access_token));
    let suffix = email
        .and_then(|e| e.split('@').next().map(str::to_string))
        .map(|s| {
            s.chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                .take(32)
                .collect::<String>()
        })
        .filter(|s: &String| !s.is_empty());
    suffix.unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string()[..6].to_string())
}

/// JWT payload 段(不验签;只用于取展示用的 email / sub)。非法返回 None。
fn jwt_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64url_decode(payload)?;
    serde_json::from_slice(&bytes).ok()
}

/// 无依赖的 base64url(RFC 4648 §5,容忍填充)解码。
fn base64url_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'-' => Some(62),
            b'_' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = s
        .bytes()
        .filter(|b| !matches!(b, b'\n' | b'\r' | b' ' | b'='))
        .collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut acc: u32 = 0;
        for (i, c) in chunk.iter().enumerate() {
            acc |= u32::from(val(*c)?) << (18 - 6 * i);
        }
        out.push((acc >> 16) as u8);
        if chunk.len() > 2 {
            out.push((acc >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(acc as u8);
        }
    }
    Some(out)
}

/// reqwest 错误的可读描述(URL 不进文案)。
fn describe(e: reqwest::Error) -> String {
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

/// 错误体进日志 / 响应前的截断。
fn snippet(s: &str) -> String {
    s.chars().take(200).collect()
}

// ---------- 模型目录 / 账号信息 ----------

/// 上游接口共用的请求:Bearer + 适配器的恒定附加头(版本门禁 → 缺则 426)。
fn account_request(client: &reqwest::Client, url: &str, token: &str) -> reqwest::RequestBuilder {
    let adapter = aikun_channels::registry().resolve(KIND);
    let mut req = client
        .get(url)
        .timeout(ACCOUNT_TIMEOUT)
        .header("Accept", "application/json");
    for (k, v) in adapter.auth_headers(token, aikun_protocol::Protocol::OpenAi) {
        req = req.header(k, v);
    }
    for (k, v) in adapter.extra_headers_for(None, aikun_protocol::Protocol::OpenAi, None) {
        req = req.header(k, v);
    }
    req
}

/// `GET /models` 响应 → 模型 id 列表:条目 id 取 `id`,依次回退 `model` /
/// `modelId` / `_meta.model` / `_meta.modelId`(chenyme buildModelCatalogEntry);
/// `hidden` 的条目跳过;去重、保序。
pub fn parse_model_ids(body: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Some(items) = body["data"].as_array() else {
        return out;
    };
    for item in items {
        let meta = &item["_meta"];
        if item["hidden"].as_bool() == Some(true) || meta["hidden"].as_bool() == Some(true) {
            continue;
        }
        let id = ["id", "model", "modelId"]
            .iter()
            .find_map(|k| item[k].as_str())
            .or_else(|| ["model", "modelId"].iter().find_map(|k| meta[k].as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(id) = id
            && !out.iter().any(|x| x == id)
        {
            out.push(id.to_string());
        }
    }
    out
}

/// 账号接口 / 模型目录的一次失败。定义挪到了凭证管理器模块(订阅渠道共用,
/// Kimi Code 也用它);这里 re-export 保持 `grok_build::UpstreamError` 路径可用。
pub use crate::channel::oauth::UpstreamError;

/// `GET {base}/models` → 模型 id 列表(非 200 / 读失败 / 空目录都报错)。
pub async fn fetch_models(
    client: &reqwest::Client,
    token: &str,
    base_url: &str,
) -> Result<Vec<String>, UpstreamError> {
    let body = get_json(
        client,
        &format!("{}/models", base_url.trim_end_matches('/')),
        token,
    )
    .await?;
    let models = parse_model_ids(&body);
    if models.is_empty() {
        return Err(UpstreamError::Read("上游模型目录为空".to_string()));
    }
    Ok(models)
}

/// 一次账号接口调用:非 200 报错(带上状态码与上游的一句话)。
async fn get_json(
    client: &reqwest::Client,
    url: &str,
    token: &str,
) -> Result<Value, UpstreamError> {
    let resp = account_request(client, url, token)
        .send()
        .await
        .map_err(|e| UpstreamError::Transport(describe(e)))?;
    let status = resp.status().as_u16();
    let body = crate::channel::transport::read_json_limited(
        resp,
        crate::channel::transport::MAX_RESP_BODY,
    )
    .await
    .map_err(|e| UpstreamError::Read(format!("读取上游响应失败:{}", e.zh())))?;
    if status == 401 {
        // access token 被上游提前吊销(本地缓存还没到期):标成已失效,下次取
        // token 先换发。
        TokenManager::shared().note_rejected(token);
    }
    if status != 200 {
        return Err(UpstreamError::Status(status, error_message(&body)));
    }
    Ok(body)
}

/// 上游错误体里的一句话(`error.message` / `message` / `detail`),前面带
/// `: `;没有则空串。
fn error_message(body: &Value) -> String {
    let msg = ["/error/message", "/message", "/detail", "/error"]
        .iter()
        .find_map(|p| body.pointer(p).and_then(Value::as_str));
    match msg {
        Some(m) if !m.trim().is_empty() => format!(": {}", snippet(m.trim())),
        _ => String::new(),
    }
}

/// 账号信息:`identity` / `subscription`(同一个 `/user` 请求)、`billing`、
/// `models` 三节各自独立,失败只影响自己那一节。
pub async fn account_info(client: &reqwest::Client, token: &str, base_url: &str) -> Value {
    let base = base_url.trim_end_matches('/');
    let user_url = format!("{base}/user?include=subscription");
    let billing_url = format!("{base}/billing?format=credits");
    let models_url = format!("{base}/models");
    let (user, billing, models) = tokio::join!(
        get_json(client, &user_url, token),
        get_json(client, &billing_url, token),
        get_json(client, &models_url, token),
    );
    let mut out = json!({ "revoked": false });
    match user {
        Ok(body) => {
            out["identity"] = parse_identity(&body, token);
            out["subscription"] = body;
        }
        Err(e) => {
            // identity 与 subscription 出自同一个 /user 请求:一起缺省、一起报错。
            out["identity_error"] = json!(e.to_string());
            out["subscription_error"] = json!(e.to_string());
        }
    }
    match billing {
        Ok(body) => {
            let mut summary = parse_billing(&body);
            summary["raw"] = body;
            out["billing"] = summary;
        }
        Err(e) => out["billing_error"] = json!(e.to_string()),
    }
    match models {
        Ok(body) => match parse_model_ids(&body) {
            m if !m.is_empty() => out["models"] = json!(m),
            _ => out["models_error"] = json!("上游模型目录为空"),
        },
        Err(e) => out["models_error"] = json!(e.to_string()),
    }
    out
}

/// 凭证作废时的账号信息:各节缺省,`*_error` 全部写明原因,`revoked: true`。
/// 刻意**不**用 401:前端把管理面的 401 当会话过期,会清掉管理员登录态。
pub fn revoked_account_info() -> Value {
    json!({
        "revoked": true,
        "identity_error": RELOGIN_HINT,
        "subscription_error": RELOGIN_HINT,
        "billing_error": RELOGIN_HINT,
        "models_error": RELOGIN_HINT,
    })
}

/// 换发暂时失败:同上形态,但 `revoked: false`(稍后重试即可)。
fn unavailable_account_info(reason: &str) -> Value {
    json!({
        "revoked": false,
        "identity_error": reason,
        "subscription_error": reason,
        "billing_error": reason,
        "models_error": reason,
    })
}

/// 订阅档位数字 → 名称(0 free / 1 supergrok / 2 x_basic / 3 x_premium /
/// 4 x_premium_plus / 5 supergrok_heavy / 6 supergrok_lite);字符串原样返回。
pub fn tier_name(tier: &Value) -> Option<String> {
    const NAMES: [&str; 7] = [
        "free",
        "supergrok",
        "x_basic",
        "x_premium",
        "x_premium_plus",
        "supergrok_heavy",
        "supergrok_lite",
    ];
    let named = |n: u64| NAMES.get(n as usize).map(|s| s.to_string());
    match tier {
        Value::Number(n) => n
            .as_f64()
            .filter(|f| *f >= 0.0 && f.fract() == 0.0)
            .and_then(|f| named(f as u64)),
        Value::String(s) => {
            let s = s.trim();
            if s.is_empty() {
                None
            } else if let Ok(n) = s.parse::<u64>() {
                named(n)
            } else {
                Some(s.to_string())
            }
        }
        _ => None,
    }
}

/// `/user?include=subscription` 响应 → `{ email, user_id, tier }`。tier 取
/// `subscriptionTier`(数字按上表映射;上游没给时退回 access token 的 `tier`
/// claim);字段在顶层或 `user` 对象里都认。
pub fn parse_identity(body: &Value, access_token: &str) -> Value {
    let claims = jwt_claims(access_token);
    let claim = |k: &str| {
        claims
            .as_ref()
            .and_then(|c| c[k].as_str())
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
    };
    let at = |obj: &Value, keys: &[&str]| {
        keys.iter()
            .find_map(|k| obj[k].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let user = &body["user"];
    let tier_keys = ["subscriptionTier", "subscription_tier"];
    // 档位可能是数字(0..6)也可能是名称,拿原值交给 tier_name。
    let tier = tier_keys
        .iter()
        .find_map(|k| body.get(*k))
        .or_else(|| tier_keys.iter().find_map(|k| user.get(*k)))
        .filter(|v| !v.is_null())
        .and_then(tier_name)
        .or_else(|| claims.as_ref().and_then(|c| tier_name(&c["tier"])));
    let email = at(body, &["email"])
        .or_else(|| at(user, &["email"]))
        .or_else(|| claim("email"));
    let user_id = at(body, &["userId", "user_id"])
        .or_else(|| at(user, &["userId", "user_id"]))
        .or_else(|| claim("sub"));
    json!({ "email": email, "user_id": user_id, "tier": tier })
}

/// `/billing?format=credits` 响应 → `{ plan_code, plan_name, used, monthly_limit,
/// usage_percent, period_start, period_end }`。`config` 嵌套与顶层两种形态都认,
/// 金额可以是数字、数字串或 `{"val": N}` 包装(chenyme billing.go 的 parseBilling)。
pub fn parse_billing(body: &Value) -> Value {
    let root = body
        .get("config")
        .filter(|v| v.is_object())
        .unwrap_or(&Value::Null);
    // 先看 config 嵌套,缺了再看顶层
    let first = |keys: &[&str]| -> Option<&Value> {
        keys.iter()
            .find_map(|k| root.get(*k))
            .or_else(|| keys.iter().find_map(|k| body.get(*k)))
            .filter(|v| !v.is_null())
    };
    let text_in = |v: &Value, keys: &[&str]| -> Option<String> {
        keys.iter()
            .find_map(|k| v.get(*k))
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let text = |keys: &[&str]| -> Option<String> {
        first(keys)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let number = |v: &Value| -> Option<f64> {
        match v {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse().ok(),
            Value::Object(_) => v.get("val").and_then(|x| x.as_f64()),
            _ => None,
        }
    };
    let num = |keys: &[&str]| first(keys).and_then(number);
    let plan_values = |v: &Value| -> (Option<String>, Option<String>) {
        let mut code = text_in(v, &["planCode", "plan_code", "tier"]);
        let mut name = text_in(
            v,
            &[
                "planName",
                "plan_name",
                "subscriptionName",
                "subscription_name",
                "subscriptionTier",
                "subscription_tier",
            ],
        );
        for key in ["plan", "subscription", "membership"] {
            let Some(nested) = v.get(key).filter(|x| x.is_object()) else {
                continue;
            };
            if code.is_none() {
                code = text_in(nested, &["code", "id", "tier", "slug"]);
            }
            if name.is_none() {
                name = text_in(nested, &["name", "displayName", "display_name", "label"]);
            }
        }
        (code, name)
    };
    let (mut plan_code, mut plan_name) = plan_values(root);
    if plan_code.is_none() || plan_name.is_none() {
        let (outer_code, outer_name) = plan_values(body);
        plan_code = plan_code.or(outer_code);
        plan_name = plan_name.or(outer_name);
    }
    let used = num(&["used", "totalUsed", "includedUsed"]);
    let monthly_limit = num(&["monthlyLimit", "monthly_limit"]);
    let on_demand_cap = num(&["onDemandCap", "on_demand_cap", "maxAmountPerMonth"]);
    let on_demand_used = num(&["onDemandUsed", "on_demand_used"]);
    let mut usage_percent = num(&["creditUsagePercent", "credit_usage_percent"]).unwrap_or(0.0);
    if usage_percent == 0.0 {
        if on_demand_cap.unwrap_or(0.0) > 0.0 {
            usage_percent = on_demand_used.unwrap_or(0.0) / on_demand_cap.unwrap_or(1.0) * 100.0;
        } else if monthly_limit.unwrap_or(0.0) > 0.0 {
            usage_percent = used.unwrap_or(0.0) / monthly_limit.unwrap_or(1.0) * 100.0;
        }
    }
    // 用量周期优先 currentPeriod(周额度窗口),没有再退回计费周期
    let current_period = |edge: &str| -> Option<String> {
        let pick = |v: &Value| v["currentPeriod"][edge].as_str().map(str::to_string);
        pick(root).or_else(|| pick(body))
    };
    let period_start =
        current_period("start").or_else(|| text(&["billingPeriodStart", "billing_period_start"]));
    let period_end =
        current_period("end").or_else(|| text(&["billingPeriodEnd", "billing_period_end"]));
    json!({
        "plan_code": plan_code,
        "plan_name": plan_name,
        "used": used,
        "monthly_limit": monthly_limit,
        "usage_percent": usage_percent,
        "period_start": period_start,
        "period_end": period_end,
    })
}

// ---------- 手写路由 ----------

/// `GET|POST /api/providers/{id}/grok/account-info`:换好 access token 后拉
/// 三节;手动刷新时拿到模型会写回渠道 `models`(后台自动刷新不改)。凭证作废
/// 返回 200 + `revoked: true`。
/// 后台定时刷新账号额度快照(容量与界面自动更新用):静默刷新,
/// **不覆盖**渠道模型清单(新模型只由界面提醒);失败只留痕。
pub(crate) async fn refresh_account_info(state: &crate::AppState, id: &str) -> bool {
    fetch_and_save_account_info(state, id, false).await.is_ok()
}

async fn account_info_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    method: axum::http::Method,
) -> Result<Json<Value>, Problem> {
    // GET = 只读上次落库的结果(零上游调用;没有缓存返回 null);
    // POST = 刷新并落库。详情页打开时若 GET 为空,由前端自动触发一次 POST。
    if method == axum::http::Method::GET {
        return Ok(Json(
            crate::channel::account_info::saved(&state, &id)
                .await
                .unwrap_or(Value::Null),
        ));
    }
    fetch_and_save_account_info(&state, &id, true).await
}

/// sync_models=true(手动刷新):拿到上游模型目录时写回渠道 `models`;
/// false(后台自动刷新):只更新账号信息缓存,不动渠道模型清单。
async fn fetch_and_save_account_info(
    state: &AppState,
    id: &str,
    sync_models: bool,
) -> Result<Json<Value>, Problem> {
    let mut p = state
        .store
        .channels
        .get_provider(id)
        .await
        .map_err(|_| {
            problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                "读取渠道失败",
            )
        })?
        .ok_or_else(|| problem(StatusCode::NOT_FOUND, "not_found", "渠道不存在"))?;
    if p.channel_kind.trim() != KIND {
        return Err(problem(
            StatusCode::BAD_REQUEST,
            "invalid_channel_kind",
            "不是 Grok Build 渠道",
        ));
    }
    p.api_key = crate::crypto::decrypt_or_plain(&state.store.cipher, &p.api_key);
    let token = match TokenManager::shared()
        .access_token(&state.store, &p, &state.clients)
        .await
    {
        Ok(t) => t,
        Err(CredentialError::Permanent(_)) => return Ok(Json(revoked_account_info())),
        Err(CredentialError::Transient(msg)) => {
            return Ok(Json(unavailable_account_info(&format!(
                "凭证换发暂时失败:{msg},请稍后重试"
            ))));
        }
    };
    let client = crate::channel::transport::cached_client(
        &state.clients,
        &p.proxy_url,
        "grok-account",
        30,
        state.config.connect_timeout_secs,
    );
    let base = base_url_for(&p, aikun_protocol::Protocol::OpenAi).to_string();
    let mut info = account_info(&client, &token, &base).await;
    // 账号接口回 401(access token 被上游提前吊销,见 `TokenManager::note_rejected`):
    // 当场换发一次重拉。换发不回来按凭证作废处理(同上);暂时失败保留首次结果。
    if TokenManager::shared().is_rejected(&token) {
        match TokenManager::shared()
            .force_refresh(&state.store, &p, &state.clients, &token)
            .await
        {
            Ok(token) => info = account_info(&client, &token, &base).await,
            Err(CredentialError::Permanent(_)) => {
                return Ok(Json(revoked_account_info()));
            }
            Err(e) => tracing::warn!(
                "grok 账号信息:access token 被上游拒绝,换发暂时失败:{}",
                e.message()
            ),
        }
    }
    if sync_models
        && let Some(models) = info["models"].as_array()
        && !models.is_empty()
    {
        let patch = ProviderPatch {
            models_json: Some(serde_json::to_string(models).unwrap_or_default()),
            ..Default::default()
        };
        let _ = state.store.channels.update_provider(id, patch).await;
    }
    crate::channel::account_info::save(state, id, "grok", &info).await;
    Ok(Json(info))
}

/// Grok Build 的手写管理面路由(不进 OpenAPI 生成)。中间件由 main.rs 按
/// minimax_routes 同样的两层合并(`require_admin` → `auth_middleware`)。
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/providers/grok/login-init", post(login_init))
        .route("/api/providers/grok/login-poll", post(login_poll))
        .route(
            "/api/providers/{id}/grok/account-info",
            get(account_info_handler).post(account_info_handler),
        )
}

#[cfg(test)]
mod tests;
