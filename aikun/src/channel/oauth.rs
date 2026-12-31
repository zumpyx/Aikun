//! OAuth 凭证管理器(订阅渠道共用:Grok Build、Kimi Code、MiniMax Code)。
//!
//! 渠道行的 `api_key` 存 **refresh token**(长期凭证);access token 只放
//! 进程内存,过期前自动刷新。理由:新建 / 编辑 / 导入导出 / 查重都天然按
//! 长期凭证工作;导入同一账号会被查重拦下,避免两份渠道抢同一个轮换 token。
//!
//! 规则(plan §3.1;刷新阈值与 Kimi 官方客户端、Grok 第三方实现同口径):
//! 1. 缓存命中且剩余寿命 `> max(300s, expires_in × 0.5)` 直接用;
//! 2. 否则刷新,**同一渠道串行**(锁内二次检查缓存,避免并发请求各刷一次
//!    把 refresh token 互踢——两家都是单次轮换)。上游 401 触发的强制刷新
//!    同样单飞:排队的后来者发现缓存里已不是自己被拒的那个 access token
//!    就直接用,不再各换发一次;
//! 3. 刷新用**进程内已知的最新 refresh token**:缓存里有就用缓存的,否则
//!    用渠道行里的 `api_key`。行内值既不是本条目来源的 token、也不是缓存
//!    的最新值时,先在锁内回读库内 `api_key` 再定:库内仍是本条目的值,
//!    说明调用方手里的渠道行只是落后了几代(轮换落库会让选路快照重建,
//!    新请求拿到的是轮换链中间的值),照用缓存的最新值;库内就是行内值
//!    才视为「外部换凭证」,丢弃缓存改用行内值——否则用户在编辑弹窗换掉
//!    被官方 CLI 踢掉的旧 token 后,这里仍拿旧 token 去刷,刚修好的渠道
//!    又被判成认证失败;
//! 4. 换发:`POST {token_url}`,form `grant_type=refresh_token&refresh_token=…
//!    &client_id=…` 外加应用的 [`OAuthApp::extra_form`],带 [`OAuthApp::headers`];
//!    响应取 `access_token`、
//!    `refresh_token`(可能缺省 = 未轮换)、`expires_in`(缺省按 3600);
//! 5. 成功后写缓存;返回了新的 refresh token 就立刻落库。落库失败只告警
//!    (内存里已是新值,下次刷新仍用缓存的);
//! 6. HTTP 401/403 或 `error=invalid_grant`(及官方同样判终态的
//!    `invalid_client`)→ [`CredentialError::Permanent`] 并清掉该渠道缓存;
//!    其余 → [`CredentialError::Transient`];
//! 7. 日志只出现渠道 id、原因与错误码;任何 token 都不进日志。
//!
//! 接入新的渠道类型只需 [`TokenManager::register_app`] 登记一个「渠道行 →
//! [`OAuthApp`]」的构造函数(按 channel_kind 分发;token 端点随配置 / 区域
//! 变的差别留在各自的账号模块里)。进程级单例在启动时由各账号模块登记
//! (main.rs 调 `grok_build::init`),不在这里读环境变量。

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use aikun_channels::Provider;
use aikun_store::postgres::channels_store::ProviderPatch;
use serde_json::Value;
use tracing::{info, warn};

use crate::store::AppStore;

/// 凭证失败的两类:决定调用方是「按上游 401 立即禁用」还是「按传输失败换渠道」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialError {
    /// 凭证作废(token 端点 401/403 或 error=invalid_grant):必须重新在线登录。
    Permanent(String),
    /// 临时故障(网络、超时、429、5xx、响应无法解析):可换渠道或稍后重试。
    Transient(String),
}

impl CredentialError {
    pub fn is_permanent(&self) -> bool {
        matches!(self, Self::Permanent(_))
    }

    /// 失败原因(不含任何 token)。
    pub fn message(&self) -> &str {
        match self {
            Self::Permanent(m) | Self::Transient(m) => m,
        }
    }
}

/// 「需要重新登录」的统一文案:失败日志、自动禁用原因与账号面板共用一句。
pub const RELOGIN_HINT: &str = "登录已失效,请重新在线登录";

/// 一个走 OAuth 的订阅应用(每渠道类型一份;Kimi 的 token 端点随区域变)。
#[derive(Clone, Debug)]
pub struct OAuthApp {
    pub kind: &'static str,
    pub token_url: String,
    pub client_id: &'static str,
    /// 打 OAuth 端点时附带的客户端标识头。
    pub headers: Vec<(&'static str, String)>,
    /// 打 OAuth 端点时忽略渠道代理与环境变量代理,强制直连(Kimi Code 用;
    /// Grok Build 走渠道代理)。
    pub force_direct: bool,
    /// 换发表单里 `grant_type` / `refresh_token` / `client_id` 之外还要带的
    /// 字段(MiniMax Code 的刷新与设备码授权一样要带 `scope` 与 `audience`)。
    pub extra_form: Vec<(&'static str, String)>,
    /// 换发形态。默认是 OAuth 表单；WorkBuddy / Qoder 不是这套表单。
    pub grant: TokenGrant,
}

/// 订阅渠道的换发协议。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenGrant {
    /// `grant_type=refresh_token` 表单，响应 `access_token` / `refresh_token` / `expires_in`(秒)。
    Form,
    /// `POST /v2/plugin/auth/token/refresh`，body `{}`，refresh 放在 `X-Refresh-Token`。
    WorkBuddy,
    /// 按 refresh 前缀走 deviceToken / jobToken；`expires_in` 是毫秒。
    Qoder,
}

/// 一次换发的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tokens {
    pub access_token: String,
    /// 新的 refresh token;None = 上游这次没轮换,继续用原来的。
    pub refresh_token: Option<String>,
    pub expires_in: u64,
}

/// 官方 `classify_terminal`(xai-grok-login/src/oidc/refresh.rs:21-27)判为
/// 终态的两个 OAuth 错误码:重试无益,只能重新登录。
const TERMINAL_OAUTH_ERRORS: &[&str] = &["invalid_grant", "invalid_client"];

/// 上游没给 `expires_in`(或给了非正数)时的假定寿命。
const DEFAULT_EXPIRES_IN_SECS: u64 = 3600;

/// 换发请求的连接 / 总超时(官方 CLI 对 token 端点同样取 15s)。
const TOKEN_HTTP_TIMEOUT_SECS: u64 = 15;

/// 缓存键:(store.id, provider.id)——测试多实例时不同库的同名渠道不串。
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct Key {
    store_id: u64,
    provider_id: String,
}

/// 一条渠道的缓存项。
#[derive(Clone)]
struct CacheEntry {
    access_token: String,
    /// 进程内已知的最新 refresh token;None = 与 `origin_row_token` 相同。
    latest_refresh: Option<String>,
    /// 本条目来源的渠道行 api_key(refresh token 明文),外部换凭证的比对基准。
    origin_row_token: String,
    expires_at: Instant,
    expires_in: u64,
}

/// 剩余寿命还有多久才值得直接用缓存:低于它就该刷新了(规则 1)。
fn refresh_threshold(expires_in: u64) -> Duration {
    Duration::from_secs((expires_in / 2).max(300))
}

/// 缓存是否仍然可用(规则 1)。
fn cache_is_fresh(entry: &CacheEntry, now: Instant) -> bool {
    entry.expires_at > now && entry.expires_at - now > refresh_threshold(entry.expires_in)
}

/// 行内 refresh token 是否属于这条缓存项的轮换链:条目来源的值,或进程内已知
/// 的最新值(没轮换过就是来源值本身)。
fn entry_matches(entry: &CacheEntry, token: &str) -> bool {
    token == entry.origin_row_token
        || token
            == entry
                .latest_refresh
                .as_deref()
                .unwrap_or(&entry.origin_row_token)
}

/// 锁内回读库内渠道行的 refresh token(明文)。渠道行不存在 / 读库失败都回
/// Transient:此时无法确认行内值是「调用方落后了几代」还是「管理面换过」,
/// 既不丢缓存也不拿可能已作废的值去换发,按临时故障换渠道。
async fn stored_token(store: &AppStore, id: &str) -> Result<String, CredentialError> {
    let row = store
        .channels
        .get_provider(id)
        .await
        .map_err(|e| CredentialError::Transient(format!("读取渠道凭证失败:{e}")))?
        .ok_or_else(|| CredentialError::Transient("渠道行已不存在".to_string()))?;
    Ok(crate::crypto::decrypt_or_plain(&store.cipher, &row.api_key)
        .trim()
        .to_string())
}

type AppBuilder = fn(&Provider) -> OAuthApp;

pub struct TokenManager {
    /// channel_kind → 应用构造函数。
    apps: Mutex<HashMap<&'static str, AppBuilder>>,
    /// 每渠道一把异步锁:同一渠道的刷新串行(规则 2)。与缓存分开存,清缓存
    /// 不影响在途刷新的互斥。
    locks: Mutex<HashMap<Key, Arc<tokio::sync::Mutex<()>>>>,
    cache: Mutex<HashMap<Key, CacheEntry>>,
}

impl Default for TokenManager {
    fn default() -> Self {
        Self::new()
    }
}

static SHARED: OnceLock<Arc<TokenManager>> = OnceLock::new();

/// 锁中毒(临界区内 panic)不传染:条目本身仍是完整的,接着用。
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// reqwest 错误的可读描述:顶层文案 + 错误链,URL 不进文案(统一实现见
/// [`crate::channel::transport::describe_error`])。
pub(crate) fn describe(e: reqwest::Error) -> String {
    crate::channel::transport::describe_error(e)
}

/// 上游 OAuth 错误体里取 error 码(`error` 为字符串;`{"error":{"code":…}}`
/// 形态也认)。
fn oauth_error_code(body: &Value) -> Option<&str> {
    body["error"]
        .as_str()
        .or_else(|| body["error"]["code"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn hex32() -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{n:032x}")
}

fn text_of(body: &Value) -> String {
    body.to_string()
}

/// 订阅渠道 token 端点「登录态已作废」的判定。业务码只认名为 `code` 的字段
/// （不对整个响应体做数字子串匹配——token、时间戳里都可能撞上同样的数字）；
/// 文案类标记在任意字符串字段里找。账号接口(WorkBuddy 的 `send`)也拿它认
/// 「HTTP 200 + 登录态作废业务码」形态的 401。
pub(crate) fn session_dead(body: &Value) -> bool {
    fn walk(v: &Value, key: &str, dead: &mut bool) {
        match v {
            Value::Number(n) if key.eq_ignore_ascii_case("code") => {
                *dead |= n.as_i64() == Some(12153);
            }
            Value::String(s) if key.eq_ignore_ascii_case("code") => {
                *dead |= s.trim() == "12153";
            }
            Value::String(s) => {
                let lower = s.to_ascii_lowercase();
                *dead |= s.contains("TOKEN_EXPIRE")
                    || s.contains("Offline user session not found")
                    || lower.contains("invalid_grant")
                    || s.contains("no accessToken");
            }
            Value::Object(map) => {
                for (k, val) in map {
                    walk(val, k, dead);
                }
            }
            Value::Array(items) => {
                for val in items {
                    walk(val, key, dead);
                }
            }
            _ => {}
        }
    }
    let mut dead = false;
    walk(body, "", &mut dead);
    dead
}

async fn post_token(req: reqwest::RequestBuilder) -> Result<(u16, Value), CredentialError> {
    let resp = req
        .send()
        .await
        .map_err(|e| CredentialError::Transient(format!("token 端点请求失败: {}", describe(e))))?;
    let status = resp.status().as_u16();
    let body = crate::channel::transport::read_json_limited(
        resp,
        crate::channel::transport::MAX_RESP_BODY,
    )
    .await
    .unwrap_or(Value::Null);
    Ok((status, body))
}

/// Qoder 的三个换发端点都挂在 openapi 根下；`OAuthApp::token_url` 记的是 deviceToken
/// 刷新这一个，从这里截出根。
fn openapi_root(token_url: &str) -> &str {
    token_url
        .rsplit_once("/api/v1/")
        .map(|(root, _)| root)
        .unwrap_or("")
}

/// `millis` 为真时 `expires_in` 按毫秒换算。字段兼容 camelCase 与 snake_case，
/// 以及 `{code, data}` 信封。
fn parse_camel_tokens(
    status: u16,
    body: &Value,
    refresh_token: &str,
    millis: bool,
) -> Result<Tokens, CredentialError> {
    let raw = text_of(body);
    let redacted = crate::channel::transport::redact_secrets(&raw, &[refresh_token]);
    let brief: String = redacted.chars().take(180).collect();
    if status == 401 || status == 403 || session_dead(body) {
        return Err(CredentialError::Permanent(format!(
            "{RELOGIN_HINT}(token 端点 HTTP {status} {brief})"
        )));
    }
    if !(200..300).contains(&status) {
        return Err(CredentialError::Transient(format!(
            "token 端点返回 HTTP {status} {brief}"
        )));
    }
    let data = body.get("data").filter(|d| d.is_object()).unwrap_or(body);
    if let Some(code) = body.get("code").and_then(|c| c.as_i64())
        && code != 0
    {
        return Err(CredentialError::Transient(format!(
            "token 端点业务码 {code} {brief}"
        )));
    }
    // access token 的字段名各家不同：camelCase 与 snake_case 都认（Qoder 的
    // deviceToken / jobToken 两个端点各自回各自的字段名）。
    let access = [
        "accessToken",
        "access_token",
        "token",
        "deviceToken",
        "device_token",
        "jobToken",
        "job_token",
    ]
    .iter()
    .find_map(|field| data[*field].as_str())
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .ok_or_else(|| {
        CredentialError::Transient(format!("token 端点响应缺少 access token({brief})"))
    })?;
    let rotated = data["refreshToken"]
        .as_str()
        .or_else(|| data["refresh_token"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != refresh_token)
        .map(str::to_string);
    let raw_exp = data["expiresIn"]
        .as_f64()
        .or_else(|| data["expires_in"].as_f64())
        .filter(|v| v.is_finite() && *v > 0.0);
    let expires_in = match raw_exp {
        Some(v) if millis => (v / 1000.0).max(60.0) as u64,
        Some(v) => v as u64,
        None if millis => 30 * 24 * 3600,
        None => DEFAULT_EXPIRES_IN_SECS,
    };
    Ok(Tokens {
        access_token: access.to_string(),
        refresh_token: rotated,
        expires_in,
    })
}

/// 进程级的强制直连客户端(`force_direct` 应用打 OAuth 端点用;reqwest 默认
/// 会继承环境变量 HTTP_PROXY / HTTPS_PROXY,`no_proxy` 才是真直连)。
fn direct_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        let timeout = Duration::from_secs(TOKEN_HTTP_TIMEOUT_SECS);
        match reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(timeout)
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("强制直连 HTTP 客户端构建失败: {e}");
                reqwest::Client::new()
            }
        }
    })
}

impl TokenManager {
    /// 空管理器(未登记任何应用)。测试用独立实例,不碰进程级单例。
    pub fn new() -> Self {
        Self {
            apps: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// 进程级单例。返回 `Arc`:取 token 的刷新跑在独立任务里(见
    /// [`Self::access_token`]),任务要持有管理器自身的所有权。
    pub fn shared() -> Arc<TokenManager> {
        SHARED.get_or_init(|| Arc::new(TokenManager::new())).clone()
    }

    /// 按 channel_kind 登记应用(同名后登记者覆盖先登记者)。
    pub fn register_app(&self, kind: &'static str, builder: AppBuilder) {
        lock(&self.apps).insert(kind, builder);
    }

    /// 渠道是否由本管理器托管凭证(channel_kind 已登记)。
    pub fn is_managed(&self, provider: &Provider) -> bool {
        lock(&self.apps).contains_key(provider.channel_kind.trim())
    }

    /// 渠道对应的应用;非托管类型 None。
    pub fn app_for(&self, provider: &Provider) -> Option<OAuthApp> {
        let kind = provider.channel_kind.trim();
        lock(&self.apps).get(kind).map(|build| build(provider))
    }

    /// 返回 api_key 已换成有效 access token 的渠道副本(其余字段原样)。
    pub async fn provider_with_token(
        self: &Arc<Self>,
        store: &Arc<AppStore>,
        provider: &Provider,
        clients: &Mutex<HashMap<String, reqwest::Client>>,
    ) -> Result<Provider, CredentialError> {
        let token = self.access_token(store, provider, clients).await?;
        let mut out = provider.clone();
        out.api_key = token;
        Ok(out)
    }

    /// 进程里这份渠道最近一次用过的 refresh token。对话签名要把同一份放进身份体，
    /// 但发送时渠道行上的 `api_key` 已经换成 access token 了。
    pub fn remembered_refresh(&self, provider_id: &str) -> Option<String> {
        let cache = lock(&self.cache);
        cache.iter().find_map(|(k, e)| {
            (k.provider_id == provider_id).then(|| {
                e.latest_refresh
                    .clone()
                    .unwrap_or_else(|| e.origin_row_token.clone())
            })
        })
    }

    /// 有效 access token(缓存命中直接给,否则刷新;同渠道串行)。
    pub async fn access_token(
        self: &Arc<Self>,
        store: &Arc<AppStore>,
        provider: &Provider,
        clients: &Mutex<HashMap<String, reqwest::Client>>,
    ) -> Result<String, CredentialError> {
        self.token_for(store, provider, clients, None).await
    }

    /// 上游回 401 时用:`rejected` 是刚被上游拒绝的 access token,缓存里还是它
    /// 就无视缓存强制换发一次(仍用进程内已知的最新 refresh token,不会把轮换
    /// 过的新值丢掉);缓存里已经不是它(同一 token 的并发 401 里先到的那次
    /// 强制刷新已换过)就直接给缓存里的,不多换发一次。
    pub async fn force_refresh(
        self: &Arc<Self>,
        store: &Arc<AppStore>,
        provider: &Provider,
        clients: &Mutex<HashMap<String, reqwest::Client>>,
        rejected: &str,
    ) -> Result<String, CredentialError> {
        self.token_for(store, provider, clients, Some(rejected))
            .await
    }

    /// 账号 / 活动类接口拿到上游 401 时用:`rejected` 是刚被拒绝的 access token
    /// (缓存按本地 `expires_in` 还认为它有效——被上游提前吊销了)。把它在缓存里
    /// 标成已失效:之后任何一次 [`Self::access_token`](账号面板、活动、模型目录、
    /// 实测)都会先换发,不用每条调用路径各写一遍重试。缓存里已是别的 token
    /// (并发请求先换新过)就不动。
    pub fn note_rejected(&self, rejected: &str) {
        if rejected.trim().is_empty() {
            return;
        }
        let now = Instant::now();
        let mut cache = lock(&self.cache);
        for e in cache.values_mut().filter(|e| e.access_token == rejected) {
            if e.expires_at > now {
                e.expires_at = now;
            }
        }
    }

    /// 这枚 access token 是否已被上游拒绝、且还没换新([`Self::note_rejected`])。
    /// 面板类调用方据此决定要不要当场换发再拉一次。
    pub fn is_rejected(&self, token: &str) -> bool {
        let now = Instant::now();
        lock(&self.cache)
            .values()
            .any(|e| e.access_token == token && e.expires_at <= now)
    }

    /// 不落库、不写缓存的一次性换发。
    /// `access_hint` 是进程里还记得的 access token（WorkBuddy 刷新要和 refresh 一起带）。
    pub async fn exchange(
        &self,
        app: &OAuthApp,
        refresh_token: &str,
        access_hint: Option<&str>,
        client: &reqwest::Client,
    ) -> Result<Tokens, CredentialError> {
        match app.grant {
            TokenGrant::Form => self.exchange_form(app, refresh_token, client).await,
            TokenGrant::WorkBuddy => {
                self.exchange_workbuddy(app, refresh_token, access_hint, client)
                    .await
            }
            TokenGrant::Qoder => self.exchange_qoder(app, refresh_token, client).await,
        }
    }

    async fn exchange_form(
        &self,
        app: &OAuthApp,
        refresh_token: &str,
        client: &reqwest::Client,
    ) -> Result<Tokens, CredentialError> {
        let mut form: Vec<(&str, &str)> = vec![
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", app.client_id),
        ];
        for (k, v) in &app.extra_form {
            form.push((k, v.as_str()));
        }
        let mut req = client
            .post(&app.token_url)
            .header("Accept", "application/json")
            .form(&form);
        for (k, v) in &app.headers {
            req = req.header(*k, v);
        }
        let resp = req.send().await.map_err(|e| {
            CredentialError::Transient(format!("token 端点请求失败: {}", describe(e)))
        })?;
        let status = resp.status().as_u16();
        let body = crate::channel::transport::read_json_limited(
            resp,
            crate::channel::transport::MAX_RESP_BODY,
        )
        .await
        .unwrap_or(Value::Null);
        // 错误描述进日志 / 面板前脱敏:万一端点回显了提交的 refresh token。
        let describe_err = || {
            let desc = body["error_description"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect::<String>();
            let desc = crate::channel::transport::redact_secrets(&desc, &[refresh_token]);
            let code = oauth_error_code(&body).unwrap_or("");
            if desc.is_empty() {
                format!("HTTP {status} {code}")
            } else {
                format!("HTTP {status} {code}: {desc}")
            }
        };
        let terminal = oauth_error_code(&body).is_some_and(|c| TERMINAL_OAUTH_ERRORS.contains(&c));
        if status == 401 || status == 403 || terminal {
            return Err(CredentialError::Permanent(format!(
                "{RELOGIN_HINT}(token 端点 {})",
                describe_err()
            )));
        }
        if !(200..300).contains(&status) {
            return Err(CredentialError::Transient(format!(
                "token 端点返回 {}",
                describe_err()
            )));
        }
        let access_token = body["access_token"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                CredentialError::Transient(format!(
                    "token 端点响应缺少 access_token({})",
                    describe_err()
                ))
            })?;
        // 上游回了新 refresh token 且与所用不同才算轮换;缺省 / 同值 = 未轮换。
        let rotated = body["refresh_token"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != refresh_token)
            .map(str::to_string);
        let expires_in = body["expires_in"]
            .as_f64()
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v as u64)
            .unwrap_or(DEFAULT_EXPIRES_IN_SECS);
        Ok(Tokens {
            access_token: access_token.to_string(),
            refresh_token: rotated,
            expires_in,
        })
    }

    /// WorkBuddy：`POST {token_url}` body `{}`，refresh 在 `X-Refresh-Token`。
    /// 响应是 `{accessToken, refreshToken, expiresIn}`，有时包在 `data` 里。
    async fn exchange_workbuddy(
        &self,
        app: &OAuthApp,
        refresh_token: &str,
        access_hint: Option<&str>,
        client: &reqwest::Client,
    ) -> Result<Tokens, CredentialError> {
        let ua = aikun_channels::adapters::workbuddy::chat_ua();
        let ver = aikun_channels::adapters::workbuddy::CLIENT_VERSION;
        let mut req = client
            .post(&app.token_url)
            .header("Accept", "application/json, text/plain, */*")
            .header("Content-Type", "application/json")
            .header("X-Product", "SaaS")
            .header("X-Auth-Refresh-Source", "plugin")
            .header("X-Refresh-Token", refresh_token)
            .header("X-Domain", "www.workbuddy.cn")
            .header("X-Request-ID", hex32())
            .header("User-Agent", ua)
            .header("X-Client-Version", ver)
            .header("X-Client-Platform", "windows")
            .header("X-Client-Product", "WorkBuddy")
            .body("{}");
        if let Some(at) = access_hint.filter(|s| !s.is_empty()) {
            req = req.header("Authorization", format!("Bearer {at}"));
        } else {
            req = req.header("X-No-Authorization", "true");
        }
        let (status, body) = post_token(req).await?;
        parse_camel_tokens(status, &body, refresh_token, false)
    }

    /// Qoder：`drt-` 走 deviceToken，`jrt-` 走 jobToken，`pt-` 走 jobToken/exchange。
    /// `expires_in` 按毫秒计。
    async fn exchange_qoder(
        &self,
        app: &OAuthApp,
        refresh_token: &str,
        client: &reqwest::Client,
    ) -> Result<Tokens, CredentialError> {
        let base = openapi_root(&app.token_url);
        let (url, payload) = if refresh_token.starts_with("pt-") {
            (
                format!("{base}/api/v1/jobToken/exchange"),
                serde_json::json!({ "personal_token": refresh_token }),
            )
        } else if refresh_token.starts_with("jrt-") {
            (
                format!("{base}/api/v1/jobToken/refresh"),
                serde_json::json!({ "refresh_token": refresh_token }),
            )
        } else {
            (
                format!("{base}/api/v1/deviceToken/refresh"),
                serde_json::json!({ "refresh_token": refresh_token }),
            )
        };
        let req = client
            .post(url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .header("User-Agent", "QoderWork/1.1.75")
            .body(payload.to_string());
        let (status, body) = post_token(req).await?;
        parse_camel_tokens(status, &body, refresh_token, true)
    }

    /// 打 token 端点用的 HTTP 客户端:应用声明直连就用进程级的 no_proxy 客户端
    /// (环境变量代理对它无效),否则走渠道自己的代理。
    fn client_for(
        &self,
        app: &OAuthApp,
        provider: &Provider,
        clients: &Mutex<HashMap<String, reqwest::Client>>,
    ) -> reqwest::Client {
        if app.force_direct {
            return direct_client().clone();
        }
        crate::channel::transport::cached_client(
            clients,
            &provider.proxy_url,
            "oauth-token",
            TOKEN_HTTP_TIMEOUT_SECS,
            TOKEN_HTTP_TIMEOUT_SECS,
        )
    }

    fn lock_for(&self, key: &Key) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = lock(&self.locks);
        // 上限防御(同熔断器):渠道删除后的残留条目,超限时清一轮。
        if locks.len() > 1024 && !locks.contains_key(key) {
            locks.clear();
        }
        locks
            .entry(key.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// `rejected` 为 `Some` = 强制刷新(`access_token` 传 `None`)。
    async fn token_for(
        self: &Arc<Self>,
        store: &Arc<AppStore>,
        provider: &Provider,
        clients: &Mutex<HashMap<String, reqwest::Client>>,
        rejected: Option<&str>,
    ) -> Result<String, CredentialError> {
        let Some(app) = self.app_for(provider) else {
            return Err(CredentialError::Permanent(format!(
                "渠道类型 {} 未登记 OAuth 应用",
                provider.channel_kind
            )));
        };
        let client = self.client_for(&app, provider, clients);
        // 取消屏蔽:换发成功到落库之间若调用方被取消(客户端断连、整体
        // deadline),轮换出去的 refresh token 会随 future 一起丢掉——旧值已
        // 作废、新值没落库,只能重新登录。整段刷新(含锁与缓存更新)放进独立
        // 任务,调用方被取消也照常跑完。
        let this = Arc::clone(self);
        let store = Arc::clone(store);
        let provider = provider.clone();
        let rejected = rejected.map(str::to_string);
        let handle = tokio::spawn(async move {
            this.refresh_locked(store, &provider, &app, client, rejected.as_deref())
                .await
        });
        handle.await.unwrap_or_else(|e| {
            Err(CredentialError::Transient(format!(
                "凭证换发任务异常退出: {e}"
            )))
        })
    }

    /// 每渠道串行的取 token 主体(规则 1-6);`rejected` 为真(`Some(刚被上游
    /// 拒绝的 access token)`)时只在缓存里还是它的情况下才换发。
    async fn refresh_locked(
        &self,
        store: Arc<AppStore>,
        provider: &Provider,
        app: &OAuthApp,
        client: reqwest::Client,
        rejected: Option<&str>,
    ) -> Result<String, CredentialError> {
        let key = Key {
            store_id: store.id,
            provider_id: provider.id.clone(),
        };
        let serial_lock = self.lock_for(&key);
        let _serial = serial_lock.lock().await;
        let pid = provider.id.as_str();
        let mut row_token = provider.api_key.trim().to_string();
        if row_token.is_empty() {
            return Err(CredentialError::Permanent(format!(
                "{RELOGIN_HINT}(渠道未配置 refresh token)"
            )));
        }

        // 外部换凭证检测(规则 3):行内值既不是本条目来源的 token、也不是缓存
        // 的最新值时,先在锁内回读库内 api_key 再定——调用方手里的渠道行可能
        // 只是落后了几代(轮换落库 → 选路快照重建 → 新请求拿到轮换链中间的
        // 值),拿这种行去换发用的就是已作废的旧值。库内仍是本条目的值 → 调用方
        // 过期,缓存照用;库内就是行内值(或已是第三个值)→ 管理面换过凭证,
        // 丢弃缓存改用库内的值。
        // (缓存项先取出来再判断:std Mutex 不可重入,块内还要再拿锁删条目。)
        let mut existing = lock(&self.cache).get(&key).cloned();
        let mut entry_valid = existing
            .as_ref()
            .is_some_and(|e| entry_matches(e, &row_token));
        if existing.is_some() && !entry_valid {
            let db_token = stored_token(&store, pid).await?;
            if existing
                .as_ref()
                .is_some_and(|e| entry_matches(e, &db_token))
            {
                entry_valid = true;
            } else {
                info!(
                    "OAuth 凭证已在管理面更换,丢弃内存缓存: provider={pid} kind={}",
                    app.kind
                );
                lock(&self.cache).remove(&key);
                existing = None;
                // 库里已是第三个值(管理面换完又被换过一次):以库内为准。
                if !db_token.is_empty() {
                    row_token = db_token;
                }
            }
        }

        // 锁内二次检查:排队的后来者直接拿先到者刷好的 token(规则 2)。强制
        // 刷新同样过这一关:缓存里已经不是调用方被拒的那个 access token,说明
        // 先到的强制刷新换过了,不再各换发一次。
        if entry_valid
            && let Some(e) = &existing
            && cache_is_fresh(e, Instant::now())
            && rejected != Some(e.access_token.as_str())
        {
            return Ok(e.access_token.clone());
        }
        // 缓存被判定失效(外部换凭证)时连同它记的最新 refresh token 一起丢弃。
        let cached_access = existing
            .as_ref()
            .filter(|_| entry_valid)
            .map(|e| e.access_token.clone());
        let cached_latest = if entry_valid {
            existing.and_then(|e| e.latest_refresh)
        } else {
            None
        };
        // 刷新用进程内已知的最新 refresh token:缓存里有就用缓存的,否则行内值。
        let used = cached_latest.clone().unwrap_or_else(|| row_token.clone());

        let tokens = match self
            .exchange(app, &used, cached_access.as_deref(), &client)
            .await
        {
            Ok(t) => t,
            Err(e) => {
                if e.is_permanent() {
                    lock(&self.cache).remove(&key);
                }
                warn!(
                    "OAuth 凭证刷新失败: provider={pid} kind={} permanent={} {}",
                    app.kind,
                    e.is_permanent(),
                    e.message()
                );
                return Err(e);
            }
        };
        // 返回了新的 refresh token 且与所用不同:立刻落库(规则 5)。走 store 级
        // update_provider(同一条 UPDATE 里同步 api_key 与 key_hash),不经管理面
        // 的查重。落库失败只告警:内存里已是新值,下次刷新仍用缓存的。
        if let Some(new_refresh) = &tokens.refresh_token {
            let patch = ProviderPatch {
                api_key_plain: Some(new_refresh.clone()),
                ..Default::default()
            };
            match store.channels.update_provider(pid, patch).await {
                Ok(_) => info!(
                    "OAuth 凭证已刷新,refresh token 已轮换落库: provider={pid} kind={}",
                    app.kind
                ),
                Err(e) => warn!(
                    "OAuth refresh token 已轮换但落库失败(进程内继续使用新值): provider={pid} kind={} {e}",
                    app.kind
                ),
            }
        } else {
            info!(
                "OAuth access token 已刷新: provider={pid} kind={}",
                app.kind
            );
        }
        lock(&self.cache).insert(
            key,
            CacheEntry {
                access_token: tokens.access_token.clone(),
                latest_refresh: tokens.refresh_token.or(cached_latest),
                origin_row_token: row_token,
                expires_at: Instant::now() + Duration::from_secs(tokens.expires_in),
                expires_in: tokens.expires_in,
            },
        );
        Ok(tokens.access_token)
    }
}

// ---------- 受管上游接口(账号信息 / 模型目录)共用 ----------

/// 账号接口 / 模型目录的一次失败。`Display` 是给面板看的一句中文;变体供管理面拉
/// 模型路径映射成对应的错误形态(连接失败 / 读取失败 / 上游状态)。Grok Build 与
/// Kimi Code 共用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpstreamError {
    /// 连接 / 传输失败。
    Transport(String),
    /// 响应体读取失败(含空目录这类「读到了但没用」)。
    Read(String),
    /// 上游非 200:状态码 + 上游的一句话(可空)。
    Status(u16, String),
}

impl std::fmt::Display for UpstreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(m) => write!(f, "请求失败:{m}"),
            Self::Read(m) => write!(f, "{m}"),
            Self::Status(status, m) => write!(f, "上游返回 HTTP {status}{m}"),
        }
    }
}

/// 错误体进日志 / 响应前的截断。
pub(crate) fn snippet(s: &str) -> String {
    s.chars().take(200).collect()
}

/// 上游错误体里的一句话(`error.message` / `message` / `detail` / `error`),前面带
/// `: `;没有则空串。
pub(crate) fn error_message(body: &Value) -> String {
    let msg = ["/error/message", "/message", "/detail", "/error"]
        .iter()
        .find_map(|p| body.pointer(p).and_then(Value::as_str));
    match msg {
        Some(m) if !m.trim().is_empty() => format!(": {}", snippet(m.trim())),
        _ => String::new(),
    }
}

/// 受管接口一次响应的收尾:带大小上限读 JSON(读不了 → [`UpstreamError::Read`]),
/// 非 2xx → [`UpstreamError::Status`](带上状态码与上游的一句话)。
pub(crate) async fn json_or_upstream_error(
    resp: reqwest::Response,
) -> Result<Value, UpstreamError> {
    let status = resp.status().as_u16();
    let body = crate::channel::transport::read_json_limited(
        resp,
        crate::channel::transport::MAX_RESP_BODY,
    )
    .await
    .map_err(|e| UpstreamError::Read(format!("读取上游响应失败:{}", e.zh())))?;
    if !(200..300).contains(&status) {
        return Err(UpstreamError::Status(status, error_message(&body)));
    }
    Ok(body)
}

// ---------- 在线登录成功后的首拉(昵称 / 模型目录)----------

fn login_initial_fetch_cell() -> &'static Mutex<String> {
    static BASE: LazyLock<Mutex<String>> = LazyLock::new(|| Mutex::new(String::new()));
    &BASE
}

/// 启动时调用(main.rs):注入登录成功后首拉昵称 / 模型目录所打的 API 根;
/// 空白 = 不覆盖(各渠道官方根)。
pub fn set_login_initial_fetch_base(base: String) {
    *login_initial_fetch_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = base.trim().trim_end_matches('/').to_string();
}

/// 首拉请求实际使用的 API 根:有覆盖用覆盖,否则官方根 `official`。
///
/// 默认就是官方根(渠道地址常量)。单独留这个覆盖口是因为首拉发生在渠道落库
/// **之前**,请求里带着设备码流程刚发的 access token:端到端测试只能把 OAuth
/// 端点指到模拟服务,首拉却仍会带 token 打到真实上游——Kimi 更是强制直连,
/// 出口代理也拦不住。MiniMax 的账号和签到接口也复用此覆盖供端到端测试，
/// 已保存的渠道推理地址不受影响。
pub(crate) fn login_initial_fetch_base(official: &str) -> String {
    let overridden = login_initial_fetch_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if overridden.is_empty() {
        official.trim().trim_end_matches('/').to_string()
    } else {
        overridden
    }
}

#[cfg(test)]
mod tests;
