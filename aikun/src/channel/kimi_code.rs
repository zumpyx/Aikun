//! Kimi Code 账号模块:区域、OAuth 应用定义、设备码在线登录、账号信息、拉模型。
//!
//! 对照 MoonshotAI/kimi-code(HEAD 262d0ce):
//! * 区域(packages/oauth/src/region.ts:29-46):国内 `auth.kimi.com` +
//!   `api.kimi.com/coding/v1`;国际 `auth.kimi.ai` + `api.kimi.ai/coding/v1`。两套账号
//!   体系互不鉴权(跨区 token 只会得到 401),OAuth host 与 API base 都必须跟渠道
//!   所在区域走。
//! * 设备码(oauth.ts:100-189):`POST {oauth_host}/api/oauth/device_authorization`,form
//!   只有 `client_id`;轮询 `POST {oauth_host}/api/oauth/token`,form `client_id`、
//!   `device_code`、`grant_type=urn:ietf:params:oauth:grant-type:device_code`。
//!   **成功判定 = HTTP 200 且有 `access_token`**(上游对 pending 也可能回 200);
//!   `authorization_pending` / `slow_down` 继续,`expired_token` / `access_denied` 终止。
//!   两个端点都带设备头(oauth.ts:63-73)。
//! * 刷新交给共用凭证管理器(channel/oauth.rs):同一个 token 端点,form
//!   `grant_type=refresh_token&refresh_token=…&client_id=…`(oauth.ts:256-262)。
//! * 账号 / 额度 / 目录(均挂 access token):`GET {base}/me`(managed-userinfo.ts:7-9)、
//!   `GET {base}/usages`(managed-usage.ts:21-23)、`GET {base}/models`
//!   (managed-kimi-code.ts:506-542)。这几个接口的根必须带 `/v1`:像 Claude Code 那样
//!   把地址配成不带 v1 的 `…/coding` 时,直接拼 `/usages` 会 404(cc-switch
//!   coding_plan.rs:198-208)。
//!
//! 登录与全部上游请求**一律直连**(用户指定):客户端显式 `no_proxy()`,既不走渠道
//! 代理也不读环境变量代理——reqwest 默认会继承 HTTP_PROXY / HTTPS_PROXY,把
//! `proxy_url` 留空并不等于直连(transport::cached_client_direct)。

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

use aikun_channels::adapters::kimi_code::{
    CN_BASE, DEFAULT_MODELS, INTL_BASE, KIND, OAUTH_CLIENT_ID,
};
use aikun_channels::{Provider, base_url_for, build_api_url};
use aikun_store::postgres::channels_store::{NewProvider, ProviderPatch};

use crate::AppState;
use crate::channel::oauth::{
    CredentialError, OAuthApp, RELOGIN_HINT, TokenManager, Tokens, UpstreamError, describe,
    error_message, json_or_upstream_error,
};
use crate::channel::problem;

/// 国际站 OAuth host(官方 region.ts:39;没有可配项)。
pub const INTL_OAUTH_HOST: &str = "https://auth.kimi.ai";

/// 国内站 OAuth host 的官方缺省;`AIKUN_KIMI_OAUTH_HOST` 可覆盖(冒烟 / 端到端测试
/// 用它封住外网)。
pub(crate) const DEFAULT_CN_OAUTH_HOST: &str = "https://auth.kimi.com";

pub const WEBSITE_CN: &str = "https://www.kimi.com/code";
pub const WEBSITE_INTL: &str = "https://www.kimi.ai";

const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// 上游没给 interval / expires_in 时的缺省(oauth.ts:136 `interval ?? 5`;设备码 30 分钟)。
const DEFAULT_POLL_INTERVAL_SECS: u64 = 5;
const DEFAULT_DEVICE_EXPIRY_SECS: u64 = 1800;
/// 上游回 slow_down 时轮询间隔的增量(RFC 8628 §3.5)。
const SLOW_DOWN_INCREMENT_SECS: u64 = 5;

/// 账号信息三个接口各自的单次超时。
const ACCOUNT_TIMEOUT: Duration = Duration::from_secs(15);

/// 钱包定点金额 → 美分的除数(官方 `FIXED_POINT_CENTS`,managed-usage.ts:140)。
const FIXED_POINT_CENTS: f64 = 1_000_000.0;

type Problem = (StatusCode, Json<Value>);

// ---------- 区域 ----------

/// 账号所在区域。两套账号体系互不鉴权,OAuth host 与 API base 都跟它走。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Region {
    /// 国内站:auth.kimi.com + api.kimi.com/coding/v1。
    Cn,
    /// 国际站:auth.kimi.ai + api.kimi.ai/coding/v1。
    En,
}

impl Region {
    /// login-init 请求体里的区域取值:缺省 / `cn` → 国内;`global`(别名 `en` / `intl`)
    /// → 国际。认不出的非空值 → None(调用方回 400)。
    pub fn parse(value: Option<&str>) -> Option<Self> {
        match value.map(str::trim).unwrap_or_default() {
            "" | "cn" => Some(Self::Cn),
            "global" | "en" | "intl" => Some(Self::En),
            _ => None,
        }
    }

    /// 渠道所在区域:适配器的国内判定(备注含「国内」、官网或地址含 kimi.com),否则国际。
    pub fn of(provider: &Provider) -> Self {
        if aikun_channels::adapters::kimi_code::is_cn(provider) {
            Self::Cn
        } else {
            Self::En
        }
    }

    /// API base(对话 / 账号接口 / 模型目录同根)。
    pub fn api_base(self) -> &'static str {
        match self {
            Self::Cn => CN_BASE,
            Self::En => INTL_BASE,
        }
    }

    /// OAuth host:国内站取配置(`AIKUN_KIMI_OAUTH_HOST`,默认官方),国际站固定。
    pub fn oauth_host(self) -> String {
        match self {
            Self::Cn => cn_oauth_host(),
            Self::En => INTL_OAUTH_HOST.to_string(),
        }
    }

    fn website(self) -> &'static str {
        match self {
            Self::Cn => WEBSITE_CN,
            Self::En => WEBSITE_INTL,
        }
    }

    /// 建渠道时写入的备注。`[国内]` 前缀是之后判定国内账号的依据之一(适配器 is_cn),
    /// 不能丢。
    fn login_note(self) -> &'static str {
        match self {
            Self::Cn => "[国内] Kimi Code 在线登录",
            Self::En => "国际 Kimi Code 在线登录",
        }
    }
}

/// 账号接口 / 模型目录的根:渠道地址归一到带 `/v1`(`build_api_url` 的版本段判定——
/// 手填成不带 v1 的 `…/coding` 时补上,已带 `coding/v1` 的原样)。
pub fn api_root(base_url: &str) -> String {
    build_api_url(base_url.trim(), "")
}

/// 渠道的账号接口根:地址留空按区域取默认站。
fn api_root_of(provider: &Provider) -> String {
    let configured = base_url_for(provider, aikun_protocol::Protocol::OpenAi);
    let base = if configured.trim().is_empty() {
        aikun_channels::adapters::kimi_code::default_base(provider)
    } else {
        configured
    };
    api_root(base)
}

// ---------- 配置与 OAuth 应用登记 ----------

fn cn_oauth_host_cell() -> &'static Mutex<String> {
    static HOST: LazyLock<Mutex<String>> =
        LazyLock::new(|| Mutex::new(DEFAULT_CN_OAUTH_HOST.to_string()));
    &HOST
}

fn cn_oauth_host() -> String {
    cn_oauth_host_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// 启动时调用(main.rs):注入国内站 OAuth host、把网关版本交给适配器(UA /
/// X-Msh-Version),并把本应用登记进凭证管理器。配置在启动时一次性注入,不在
/// `app_for` 里读环境变量(与 `grok_build::init` 同一做法)。
pub fn init(cn_oauth_host: String) {
    *cn_oauth_host_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) =
        cn_oauth_host.trim().trim_end_matches('/').to_string();
    aikun_channels::adapters::kimi_code::set_gateway_version(env!("CARGO_PKG_VERSION"));
    TokenManager::shared().register_app(KIND, oauth_app);
}

/// 打 OAuth 端点的设备头:与适配器的恒定附加头同一清单(诚实 UA / 平台 / 版本 /
/// 设备标识),设备标识用进程级 UUID——登录时渠道还不存在,刷新沿用同一个。
fn device_headers() -> Vec<(&'static str, String)> {
    aikun_channels::registry()
        .resolve(KIND)
        .extra_headers(aikun_protocol::Protocol::OpenAi)
}

/// Kimi Code 的 OAuth 应用:token 端点随渠道区域变;**强制直连**。
pub fn oauth_app(provider: &Provider) -> OAuthApp {
    OAuthApp {
        kind: KIND,
        token_url: format!("{}/api/oauth/token", Region::of(provider).oauth_host()),
        client_id: OAUTH_CLIENT_ID,
        headers: device_headers(),
        force_direct: true,
        extra_form: Vec::new(),
        grant: crate::channel::oauth::TokenGrant::Form,
    }
}

// ---------- 设备码登录:协议层 ----------

/// 设备码授权响应(oauth.ts:130-137)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceFlow {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub interval: u64,
    pub expires_in: u64,
}

/// 授权链接:上游给了 `verification_uri_complete` 就用它;没给则把 user_code 拼进
/// `verification_uri`。
pub fn authorize_url(flow: &DeviceFlow) -> String {
    if let Some(uri) = flow
        .verification_uri_complete
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        return uri.to_string();
    }
    let separator = if flow.verification_uri.contains('?') {
        '&'
    } else {
        '?'
    };
    format!(
        "{}{separator}user_code={}",
        flow.verification_uri, flow.user_code
    )
}

/// 授权链接只接受 https,或本机 http(测试 / 自建 issuer);拒绝控制字符与其它 scheme
/// (防恶意 issuer 把用户引到 javascript: 之类的地址)。
fn valid_verification_uri(uri: &str) -> bool {
    if uri.chars().any(char::is_control) {
        return false;
    }
    uri.starts_with("https://")
        || uri.starts_with("http://localhost")
        || uri.starts_with("http://127.0.0.1")
}

/// device_authorization 响应 → DeviceFlow。官方要求 `user_code`、`device_code`、
/// `verification_uri_complete` 非空(oauth.ts:117-128);这里同样必填前两个,授权链接
/// 给了 complete 或裸 uri 任一即可(没 complete 时把 user_code 拼进去)。
pub fn parse_device_code(body: &Value) -> Result<DeviceFlow, String> {
    let text = |k: &str| {
        body[k]
            .as_str()
            .map(str::trim)
            .unwrap_or_default()
            .to_string()
    };
    // 官方用 Number(...) 取值:数字串也认;缺省 / 非正数回落缺省
    let seconds = |k: &str, default: u64| {
        number_of(&body[k])
            .filter(|v| *v > 0.0)
            .map_or(default, |v| v as u64)
    };
    let flow = DeviceFlow {
        device_code: text("device_code"),
        user_code: text("user_code"),
        verification_uri: text("verification_uri"),
        verification_uri_complete: Some(text("verification_uri_complete"))
            .filter(|s| !s.is_empty()),
        interval: seconds("interval", DEFAULT_POLL_INTERVAL_SECS),
        expires_in: seconds("expires_in", DEFAULT_DEVICE_EXPIRY_SECS),
    };
    if flow.device_code.is_empty() || flow.user_code.is_empty() {
        return Err("Kimi Device OAuth 返回字段不完整".to_string());
    }
    let link = authorize_url(&flow);
    if link.is_empty() || !valid_verification_uri(&link) {
        return Err("Kimi Device OAuth 返回的授权链接不合法".to_string());
    }
    Ok(flow)
}

/// 一次轮询的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PollOutcome {
    /// 用户还没授权,继续轮询;`slow_down` 为真表示上游要求放慢。
    Pending { slow_down: bool },
    /// 拿到 access token(成功判定 = HTTP 200 且有 access_token)。
    Ready(Tokens),
    /// 终止:用户拒绝 / 设备码过期 / 其它 OAuth 错误。
    Failed { code: String, message: String },
    /// token 端点 5xx / 429:登录流保留,稍后重试(官方对刷新的同类状态同样按可重试处理)。
    Transient(String),
}

/// token 端点对设备码轮询的响应分类(oauth.ts:162-188)。上游对 pending 也可能回
/// 200,所以成功只认「200 + access_token」。`expires_in` 缺省 3600;refresh_token
/// 可缺省(建渠道前由调用方把关)。
pub fn classify_poll(status: u16, body: &Value) -> PollOutcome {
    if status == 200
        && let Some(tokens) = parse_tokens(body)
    {
        return PollOutcome::Ready(tokens);
    }
    // 错误码与描述兼容扁平 {error, error_description} 与嵌套 {error: {code, message}}
    // 两种形态(官方 extractApiErrorCode / extractApiErrorMessage)。
    let text_in = |keys: &[&str]| -> String {
        keys.iter()
            .find_map(|k| body.pointer(k).and_then(Value::as_str))
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    let code = text_in(&["/error", "/error/code"]);
    let description = text_in(&[
        "/error_description",
        "/message",
        "/detail",
        "/error/message",
        "/error/error_description",
        "/error/detail",
    ]);
    match code.as_str() {
        "authorization_pending" => PollOutcome::Pending { slow_down: false },
        "slow_down" => PollOutcome::Pending { slow_down: true },
        "expired_token" => PollOutcome::Failed {
            code,
            message: "设备码已过期,请重新发起登录".to_string(),
        },
        "access_denied" => PollOutcome::Failed {
            code,
            message: "授权被拒绝,请重新发起登录并同意授权".to_string(),
        },
        _ if status >= 500 || status == 429 => PollOutcome::Transient(format!(
            "Kimi 登录服务暂时不可用(HTTP {status}){}",
            if description.is_empty() {
                String::new()
            } else {
                format!(":{description}")
            }
        )),
        _ => PollOutcome::Failed {
            code: if code.is_empty() {
                format!("http_{status}")
            } else {
                code
            },
            message: if description.is_empty() {
                format!("Kimi 登录失败(HTTP {status})")
            } else {
                format!("Kimi 登录失败:{description}")
            },
        },
    }
}

/// token 端点成功响应 → Tokens(官方 tokenFromResponse:access_token 必有)。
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
    region: Region,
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

/// 登录用的 HTTP 客户端:强制直连(忽略任何代理设置)。
fn login_client(
    clients: &Mutex<HashMap<String, reqwest::Client>>,
    connect_timeout_secs: u64,
) -> reqwest::Client {
    crate::channel::transport::cached_client_direct(clients, "kimi-login", 30, connect_timeout_secs)
}

async fn login_init(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, Problem> {
    purge_expired_flows();
    let region = Region::parse(body["region"].as_str()).ok_or_else(|| {
        problem(
            StatusCode::BAD_REQUEST,
            "invalid_region",
            "region 只能是 cn(国内)或 global(国际)",
        )
    })?;
    let client = login_client(&state.clients, state.config.connect_timeout_secs);
    let flow = start_device_flow(&client, region).await.map_err(|e| {
        warn!("kimi 在线登录发起失败: {e}");
        problem(StatusCode::BAD_GATEWAY, "device_code_failed", e)
    })?;
    let flow_id = uuid::Uuid::new_v4().to_string();
    flows_mut().insert(
        flow_id.clone(),
        PendingLogin {
            flow: flow.clone(),
            region,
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

/// `POST {oauth_host}/api/oauth/device_authorization`(oauth.ts:100-138)。
async fn start_device_flow(client: &reqwest::Client, region: Region) -> Result<DeviceFlow, String> {
    let url = format!("{}/api/oauth/device_authorization", region.oauth_host());
    let mut req = client
        .post(&url)
        .header("Accept", "application/json")
        .form(&[("client_id", OAUTH_CLIENT_ID)]);
    for (k, v) in device_headers() {
        req = req.header(k, v);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("请求 Kimi 设备码端点失败: {}", describe(e)))?;
    let status = resp.status().as_u16();
    let body = crate::channel::transport::read_json_limited(
        resp,
        crate::channel::transport::MAX_RESP_BODY,
    )
    .await
    .map_err(|e| format!("读取 Kimi 设备码端点响应失败: {}", e.zh()))?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "Kimi 设备码端点返回 HTTP {status}{}",
            error_message(&body)
        ));
    }
    parse_device_code(&body)
}

async fn login_poll(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, Problem> {
    purge_expired_flows();
    let flow_id = body["flow_id"].as_str().unwrap_or_default().to_string();
    let Some(mut pending) = flows_mut().remove(&flow_id) else {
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
    let client = login_client(&state.clients, state.config.connect_timeout_secs);
    let outcome = match poll_device_token(&client, &pending.flow, pending.region).await {
        Ok(o) => o,
        Err(e) => {
            // 传输故障:登录流保留,前端稍后重试即可
            warn!("kimi 设备码轮询失败,登录流保留: {e}");
            flows_mut().insert(flow_id, pending);
            return Err(problem(StatusCode::BAD_GATEWAY, "device_poll_failed", e));
        }
    };
    match outcome {
        PollOutcome::Pending { slow_down } => {
            // slow_down:按 RFC 8628 拉长间隔,随 pending 响应带给前端
            if slow_down {
                pending.flow.interval += SLOW_DOWN_INCREMENT_SECS;
            }
            let interval = pending.flow.interval;
            flows_mut().insert(flow_id, pending);
            Ok(Json(json!({ "status": "pending", "interval": interval })))
        }
        PollOutcome::Transient(message) => {
            warn!("kimi token 端点暂时不可用,登录流保留: {message}");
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
            let created = create_channel(&state, &client, pending.region, tokens).await?;
            Ok(Json(json!({
                "status": "ready",
                "provider_id": created.id,
                "name": created.name,
            })))
        }
    }
}

/// `POST {oauth_host}/api/oauth/token`(设备码授权)。
async fn poll_device_token(
    client: &reqwest::Client,
    flow: &DeviceFlow,
    region: Region,
) -> Result<PollOutcome, String> {
    let url = format!("{}/api/oauth/token", region.oauth_host());
    let mut req = client
        .post(&url)
        .header("Accept", "application/json")
        .form(&[
            ("client_id", OAUTH_CLIENT_ID),
            ("device_code", flow.device_code.as_str()),
            ("grant_type", DEVICE_GRANT),
        ]);
    for (k, v) in device_headers() {
        req = req.header(k, v);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("请求 Kimi token 端点失败: {}", describe(e)))?;
    let status = resp.status().as_u16();
    // 响应不是 JSON(网关错误页等)按空对象分类:没有 access_token、没有错误码 → 终止
    let body = crate::channel::transport::read_json_limited(
        resp,
        crate::channel::transport::MAX_RESP_BODY,
    )
    .await
    .unwrap_or(Value::Null);
    Ok(classify_poll(status, &body))
}

/// 登录成功后建渠道:api_key 存 refresh token、地址按区域、协议 Anthropic + OpenAI、
/// **代理留空**(一律直连);名称取昵称;随后尽力拉一次 `/models` 写回,失败用兜底目录。
///
/// **建渠道前不走凭证管理器换发**:设备码流程已给出 access token,再换发一次会在
/// refresh token 落库之前就把它轮换掉。
async fn create_channel(
    state: &AppState,
    client: &reqwest::Client,
    region: Region,
    tokens: Tokens,
) -> Result<Provider, Problem> {
    let Some(refresh_token) = tokens.refresh_token.filter(|t| !t.trim().is_empty()) else {
        return Err(problem(
            StatusCode::BAD_GATEWAY,
            "missing_refresh_token",
            "Kimi 未返回 refresh_token,无法托管凭证,请重新登录",
        ));
    };
    let base = region.api_base();
    // 昵称与首拉模型目录:直接用设备码流程给的 access token(不换发)。目标根默认
    // 就是官方根;端到端测试经配置把它改指模拟服务(见 oauth::login_initial_fetch_base)。
    let prefetch_root = crate::channel::oauth::login_initial_fetch_base(base);
    let nickname =
        match get_json(client, &format!("{prefetch_root}/me"), &tokens.access_token).await {
            Ok(body) => body["nickname"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            Err(e) => {
                warn!("kimi 在线登录后取昵称失败,名称用随机后缀: {e}");
                None
            }
        };
    let name = format!("kimi-{}", channel_name_suffix(nickname.as_deref()));
    let created = state
        .store
        .channels
        .create_provider(NewProvider {
            id: None,
            name,
            provider_type: "anthropic".into(),
            channel_kind: KIND.into(),
            openai_base_url: base.into(),
            anthropic_base_url: base.into(),
            api_key_plain: refresh_token,
            models_json: "[]".into(),
            model_mapping_json: "{}".into(),
            protocols_json: r#"["anthropic","openai"]"#.into(),
            default_protocol: "anthropic".into(),
            priority: 0,
            weight: 1.0,
            max_retries: 3,
            timeout_secs: 120,
            proxy_url: String::new(),
            note: region.login_note().into(),
            website_url: region.website().into(),
            balance_url: String::new(),
        })
        .await
        .map_err(|e| {
            tracing::error!("kimi 在线登录建渠道失败: {e}");
            problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "create_failed",
                "建渠道失败",
            )
        })?;
    info!(
        "kimi 在线登录成功,已建渠道 {}({})",
        created.id,
        region.login_note()
    );

    // 首拉模型目录:直接用设备码流程给的 access token(不换发)。
    let models = match fetch_models(client, &tokens.access_token, &prefetch_root).await {
        Ok(m) if !m.is_empty() => m,
        Ok(_) => default_models(),
        Err(e) => {
            warn!(
                "kimi 在线登录后拉模型失败,用兜底目录: provider={} {e}",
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

/// 渠道名后缀:昵称——保留字母数字(含中文)与 `._-`,最多 32 字符;取不到(或滤完
/// 为空)用 6 位随机后缀。
fn channel_name_suffix(nickname: Option<&str>) -> String {
    nickname
        .map(|s| {
            s.chars()
                .filter(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-'))
                .take(32)
                .collect::<String>()
        })
        .filter(|s: &String| !s.is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string()[..6].to_string())
}

// ---------- 模型目录 / 账号信息 ----------

/// 上游接口共用的请求:Bearer + 适配器的恒定附加头(诚实 UA / 设备头)。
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

/// `GET /models` 响应 → 模型 id 列表(`data[].id`,managed-kimi-code.ts:397-475):
/// 去重、保序。
pub fn parse_model_ids(body: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let Some(items) = body["data"].as_array() else {
        return out;
    };
    for item in items {
        if let Some(id) = item["id"].as_str().map(str::trim).filter(|s| !s.is_empty())
            && !out.iter().any(|x| x == id)
        {
            out.push(id.to_string());
        }
    }
    out
}

/// 一次账号接口 / 模型目录调用:非 2xx 报错(带上状态码与上游的一句话)。
async fn get_json(
    client: &reqwest::Client,
    url: &str,
    token: &str,
) -> Result<Value, UpstreamError> {
    let resp = account_request(client, url, token)
        .send()
        .await
        .map_err(|e| UpstreamError::Transport(describe(e)))?;
    if resp.status().as_u16() == 401 {
        // access token 被上游提前吊销(本地缓存还没到期):标成已失效,下次取
        // token 先换发。
        TokenManager::shared().note_rejected(token);
    }
    json_or_upstream_error(resp).await
}

/// `GET {api_root}/models` → 模型 id 列表(非 2xx / 读失败 / 空目录都报错)。
pub async fn fetch_models(
    client: &reqwest::Client,
    token: &str,
    api_root: &str,
) -> Result<Vec<String>, UpstreamError> {
    let body = get_json(
        client,
        &format!("{}/models", api_root.trim_end_matches('/')),
        token,
    )
    .await?;
    let models = parse_model_ids(&body);
    if models.is_empty() {
        return Err(UpstreamError::Read("上游模型目录为空".to_string()));
    }
    Ok(models)
}

/// 账号信息:`identity`(/me)、`usage` + `wallet`(同一个 /usages 请求)、`models`
/// 三节各自独立,失败只影响自己那一节。`api_root` 须已带 `/v1`([`api_root`])。
pub async fn account_info(
    client: &reqwest::Client,
    token: &str,
    api_root: &str,
    region: Region,
) -> Value {
    let root = api_root.trim_end_matches('/');
    let (me_url, usages_url, models_url) = (
        format!("{root}/me"),
        format!("{root}/usages"),
        format!("{root}/models"),
    );
    let (me, usages, models) = tokio::join!(
        get_json(client, &me_url, token),
        get_json(client, &usages_url, token),
        get_json(client, &models_url, token),
    );
    let mut out = json!({ "revoked": false });
    match me {
        Ok(body) => out["identity"] = parse_identity(&body, region),
        Err(e) => out["identity_error"] = json!(e.to_string()),
    }
    match usages {
        Ok(body) => {
            out["usage"] = parse_usage(&body);
            // 没有 Extra Usage 钱包(或不是 BOOSTER)时 wallet 为 null,不算失败
            out["wallet"] = parse_wallet(&body).unwrap_or(Value::Null);
        }
        Err(e) => {
            // usage 与 wallet 出自同一个 /usages 请求:一起缺省、一起报错
            out["usage_error"] = json!(e.to_string());
            out["wallet_error"] = json!(e.to_string());
        }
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
        "usage_error": RELOGIN_HINT,
        "wallet_error": RELOGIN_HINT,
        "models_error": RELOGIN_HINT,
    })
}

/// 换发暂时失败:同上形态,但 `revoked: false`(稍后重试即可)。
fn unavailable_account_info(reason: &str) -> Value {
    json!({
        "revoked": false,
        "identity_error": reason,
        "usage_error": reason,
        "wallet_error": reason,
        "models_error": reason,
    })
}

/// 字符串字段:字符串去空白,数字也转成串;空 / 其它类型 → None。
fn text_of(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => (!s.trim().is_empty()).then(|| s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// 有限数值:数字或数字串。
fn number_of(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|v| v.is_finite())
}

/// `/me` 响应 → `{ user_id, nickname, region, level_name, email, phone }`
/// (managed-userinfo.ts:57-81)。region 上游没给时用渠道所在区域;phone 是
/// `{country_code, number}` 对象或字符串,原样带回。
pub fn parse_identity(body: &Value, region: Region) -> Value {
    let region_text = text_of(&body["region"]).or_else(|| match region {
        Region::Cn => Some("cn".to_string()),
        Region::En => Some("global".to_string()),
    });
    let phone = match &body["phone"] {
        Value::Object(_) | Value::String(_) => body["phone"].clone(),
        _ => Value::Null,
    };
    json!({
        "user_id": text_of(&body["user_id"]),
        "nickname": text_of(&body["nickname"]),
        "region": region_text,
        "level_name": text_of(&body["user_level_name"]),
        "email": text_of(&body["email"]),
        "phone": phone,
    })
}

/// 额度窗口键:新形态 `usages.*` 的键名,也是返回给前端的键名。
const USAGE_KEYS: [&str; 4] = [
    "limit_5h",
    "limit_7d",
    "limit_month_total",
    "limit_month_code",
];

/// 一个窗口的用量:`{ used_ratio, reset_time }`(used_ratio 0..1)。
fn usage_entry(used_ratio: f64, reset_time: Option<String>) -> Value {
    json!({ "used_ratio": used_ratio, "reset_time": reset_time })
}

/// 重置时间:旧形态的 `resetTime` / `reset_at`(含新形态的 `reset_time`),字符串或
/// 秒 / 毫秒时间戳。
fn reset_time_of(detail: &Value) -> Option<String> {
    ["reset_time", "resetTime", "reset_at", "resetAt"]
        .iter()
        .find_map(|k| text_of(&detail[*k]))
}

/// 旧形态一个窗口条目的已用比例:`used` 直取,否则 `(limit - remaining) / limit`;
/// limit 非正或字段缺失 → None。
fn legacy_ratio(detail: &Value) -> Option<f64> {
    let limit = number_of(&detail["limit"]).filter(|l| *l > 0.0)?;
    let used = number_of(&detail["used"])
        .or_else(|| number_of(&detail["remaining"]).map(|r| limit - r))?;
    Some((used / limit).max(0.0))
}

/// 旧形态 `limits[]` 条目归属哪个窗口:看 `window.duration`(配 `timeUnit`),折算成
/// 小时后取最接近的标准窗口(5 小时 / 7 天 / 30 天);月窗口分不出总额与编程两桶,
/// 记在 `limit_month_total`。没有时长提示 → None(调用方按顺序落到 5 小时窗)。
fn legacy_window_key(item: &Value, detail: &Value) -> Option<&'static str> {
    let window = &item["window"];
    let duration = number_of(&window["duration"])
        .or_else(|| number_of(&item["duration"]))
        .or_else(|| number_of(&detail["duration"]))?;
    let unit = ["timeUnit", "time_unit", "unit"]
        .iter()
        .find_map(|k| [window, item, detail].iter().find_map(|v| v[*k].as_str()))
        .unwrap_or_default()
        .to_ascii_uppercase();
    let hours = if unit.contains("MINUTE") {
        duration / 60.0
    } else if unit.contains("SECOND") {
        duration / 3600.0
    } else if unit.contains("DAY") {
        duration * 24.0
    } else {
        duration
    };
    if hours <= 0.0 {
        return None;
    }
    // (窗口小时数, 键):取比值离 1 最近的
    const WINDOWS: [(f64, &str); 3] = [
        (5.0, "limit_5h"),
        (168.0, "limit_7d"),
        (720.0, "limit_month_total"),
    ];
    let distance = |window: f64| (hours / window).max(window / hours);
    WINDOWS
        .iter()
        .map(|(h, key)| (*h, *key))
        .min_by(|(a, _), (b, _)| {
            distance(*a)
                .partial_cmp(&distance(*b))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(_, key)| key)
}

/// `/usages` 响应 → 四个窗口 `{ limit_5h, limit_7d, limit_month_total, limit_month_code }`,
/// 每项 `{ used_ratio, reset_time }`,上游没给的窗口缺省。两种形态都认
/// (managed-usage.ts:119-138;cc-switch coding_plan.rs:234-313):
/// * 新版:`usages.<key>.used_ratio`(0..1,数字或数字串)+ `reset_time`;
/// * 旧版:`limits[].detail { limit, used | remaining, resetTime }`(5 小时窗)+ `usage`
///   (周窗),比例由 limit / remaining 推算。旧字段只补新版没给的窗口。
pub fn parse_usage(body: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for key in USAGE_KEYS {
        let entry = &body["usages"][key];
        if let Some(ratio) = number_of(&entry["used_ratio"]).filter(|r| *r >= 0.0) {
            out.insert(
                key.to_string(),
                usage_entry(ratio, text_of(&entry["reset_time"])),
            );
        }
    }
    // 旧形态:周窗在顶层 usage
    if !out.contains_key("limit_7d")
        && let Some(ratio) = legacy_ratio(&body["usage"])
    {
        out.insert(
            "limit_7d".to_string(),
            usage_entry(ratio, reset_time_of(&body["usage"])),
        );
    }
    // 旧形态:limits[] 逐条落窗(条目自带 detail,或条目本身就是 detail)
    if let Some(items) = body["limits"].as_array() {
        for item in items {
            let detail = if item["detail"].is_object() {
                &item["detail"]
            } else {
                item
            };
            let Some(ratio) = legacy_ratio(detail) else {
                continue;
            };
            let entry = usage_entry(ratio, reset_time_of(detail));
            match legacy_window_key(item, detail) {
                Some(key) => {
                    out.entry(key.to_string()).or_insert(entry);
                }
                // 没有时长提示:第一条落到 5 小时窗,其余无法归类,丢弃
                None => {
                    out.entry("limit_5h".to_string()).or_insert(entry);
                }
            }
        }
    }
    Value::Object(out)
}

/// 定点金额(除数 [`FIXED_POINT_CENTS`])→ 美分:官方口径,不足 1 美分的正值记 1。
fn fixed_point_to_cents(value: f64) -> f64 {
    let cents = value / FIXED_POINT_CENTS;
    if cents > 0.0 && cents < 1.0 {
        1.0
    } else {
        cents.round()
    }
}

/// `{priceInCents, currency}` 金额 → (美分, 币种)。
fn money_of(value: &Value) -> Option<(f64, String)> {
    let cents = number_of(&value["priceInCents"])?;
    let currency = value["currency"].as_str().unwrap_or_default().to_string();
    Some((cents.trunc(), currency))
}

/// 美分 → 展示用的主币种金额(保留 4 位小数,消掉浮点噪声)。
fn cents_to_display(cents: f64) -> f64 {
    (cents / 100.0 * 10_000.0).round() / 10_000.0
}

/// `/usages` 里的 `boosterWallet` → 钱包摘要(managed-usage.ts:156-186):
/// `{ balance, monthly_used, monthly_limit, currency, monthly_limit_enabled, raw }`。
/// 金额换算成展示用的主币种金额(定点金额先除以 1_000_000 得美分、再除以 100;
/// 月限额 / 月已用本来就是美分),上游原文放 `raw`。没有钱包(balance 缺失、类型不是
/// BOOSTER、amount 非正)→ None。
pub fn parse_wallet(body: &Value) -> Option<Value> {
    let wallet = body.get("boosterWallet")?;
    let balance = wallet.get("balance").filter(|b| b.is_object())?;
    if balance.get("type").and_then(Value::as_str) != Some("BOOSTER") {
        return None;
    }
    let amount = balance
        .get("amount")
        .and_then(number_of)
        .filter(|a| *a > 0.0)?;
    let amount_left = balance.get("amountLeft").and_then(number_of);
    let monthly_limit = money_of(&wallet["monthlyChargeLimit"]);
    let monthly_used = money_of(&wallet["monthlyUsed"]);
    let currency = monthly_limit
        .as_ref()
        .map(|(_, c)| c.clone())
        .filter(|c| !c.is_empty())
        .or_else(|| monthly_used.as_ref().map(|(_, c)| c.clone()))
        .unwrap_or_else(|| "USD".to_string());
    Some(json!({
        "balance": cents_to_display(amount_left.map(fixed_point_to_cents).unwrap_or(0.0)),
        "monthly_used": monthly_used.map(|(c, _)| cents_to_display(c)),
        "monthly_limit": monthly_limit.map(|(c, _)| cents_to_display(c)),
        "currency": currency,
        "monthly_limit_enabled": wallet.get("monthlyChargeLimitEnabled") == Some(&Value::Bool(true)),
        "raw": {
            "balance_cents": fixed_point_to_cents(amount_left.unwrap_or(0.0)),
            "total_cents": fixed_point_to_cents(amount),
            "booster_wallet": wallet,
        },
    }))
}

// ---------- 手写路由 ----------

/// `GET|POST /api/providers/{id}/kimi/account-info`:换好 access token 后拉三节;
/// 手动刷新时拿到模型会写回渠道 `models`(后台自动刷新不改)。凭证作废返回
/// 200 + `revoked: true`。全程强制直连。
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
            "不是 Kimi Code 渠道",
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
    let client = crate::channel::transport::cached_client_direct(
        &state.clients,
        "kimi-account",
        30,
        state.config.connect_timeout_secs,
    );
    let region = Region::of(&p);
    let root = api_root_of(&p);
    let mut info = account_info(&client, &token, &root, region).await;
    // 账号接口回 401(access token 被上游提前吊销,见 `TokenManager::note_rejected`):
    // 当场换发一次重拉。换发不回来按凭证作废处理(同上);暂时失败保留首次结果。
    if TokenManager::shared().is_rejected(&token) {
        match TokenManager::shared()
            .force_refresh(&state.store, &p, &state.clients, &token)
            .await
        {
            Ok(token) => info = account_info(&client, &token, &root, region).await,
            Err(CredentialError::Permanent(_)) => {
                return Ok(Json(revoked_account_info()));
            }
            Err(e) => tracing::warn!(
                "kimi 账号信息:access token 被上游拒绝,换发暂时失败:{}",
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
    crate::channel::account_info::save(state, id, "kimi-code", &info).await;
    Ok(Json(info))
}

/// Kimi Code 的手写管理面路由(不进 OpenAPI 生成)。中间件由 main.rs 按
/// minimax_routes 同样的两层合并(`require_admin` → `auth_middleware`)。
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/providers/kimi/login-init", post(login_init))
        .route("/api/providers/kimi/login-poll", post(login_poll))
        .route(
            "/api/providers/{id}/kimi/account-info",
            get(account_info_handler).post(account_info_handler),
        )
}

#[cfg(test)]
mod tests;
