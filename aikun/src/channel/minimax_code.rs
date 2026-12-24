//! MiniMax Code 账号信息：身份、模型、额度、每日签到。
//!
//! 对照 MiniMax-AI/minimax-code（runtime/public-gateway.ts、
//! account/matrix-account-client.ts、checkin/http-gateway.ts，2026-12-02 核对）：
//! * 账号网关按区域选（国内 `https://agent.minimaxi.com`，国际
//!   `https://agent.minimax.io`）：
//!   - 身份 `GET /v1/api/user/info`：只凭 access token 就能拿到 realUserID。
//!     国内登录拿到的是不可读的 token（不是 JWT），用户 id 只能从这里取。
//!   - 签到 `GET/POST /minimax-cloud/api/v1/signin/{status,claim}`：查询串必须
//!     带 `user_id=<realUserID>` 与 `timezone_offset`（秒），缺后者上游回
//!     `invalid timezone_id`。
//! * 额度：开放平台（国内 `https://www.minimaxi.com`，国际
//!   `https://platform.minimax.io`）`/v1/api/openplatform/coding_plan/remains`
//! * 模型：models-dev catalog 描述符，失败时回退官方 catalog
//!
//! 凭证（2026-12-03 修复）：渠道行的 `api_key` 存 **refresh token**，access token
//! 由 `channel::oauth::TokenManager` 在每次发送前换、过期前续（与 Grok Build /
//! Kimi Code 同一套）。此前只存登录时拿到的 access token——它寿命有限、网关
//! 也没有 refresh token 可续，过一阵整条渠道就 401。对照官方
//! `packages/oauth-core/src/oauth-client.ts` 的 `refreshToken`：换发与设备码授权
//! 一样要带 `scope` 与 `audience`，且响应里必须有 refresh token。

use md5::{Digest, Md5};
use serde_json::Value;

use crate::channel::health::ProbeOutcome;
use crate::channel::oauth::{OAuthApp, TokenManager};

const USER_INFO: &str = "/v1/api/user/info";
const SIGNIN_STATUS: &str = "/minimax-cloud/api/v1/signin/status";
const SIGNIN_CLAIM: &str = "/minimax-cloud/api/v1/signin/claim";
const REMAINS: &str = "/v1/api/openplatform/coding_plan/remains";
const MODELS_DESC: &str = "/mavis/api/v1/models-dev/catalog";
/// 签到请求查询串里的 desktop_version（官方送客户端版本号）。
const CLIENT_VERSION: &str = "0.6.9";
/// user/info 的「需要重新登录」业务码。
const NEED_LOGIN_CODE: i64 = 1_000_048;

/// 账号区域（与适配器的国内判定同口径）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Region {
    Cn,
    En,
}

impl Region {
    /// 账号网关（身份 / 签到 / 模型目录）。
    pub(crate) fn gateway(self) -> &'static str {
        match self {
            Self::Cn => "https://agent.minimaxi.com",
            Self::En => "https://agent.minimax.io",
        }
    }

    /// 开放平台（额度）。
    fn open_platform(self) -> &'static str {
        match self {
            Self::Cn => "https://www.minimaxi.com",
            Self::En => "https://platform.minimax.io",
        }
    }

    fn language(self) -> &'static str {
        match self {
            Self::Cn => "zh",
            Self::En => "en",
        }
    }

    /// 查询串里的 timezone_offset（秒，东为正）。官方客户端送本机偏移；国内
    /// 账号固定北京时间——上游按它判「今天」，要和网关的签到排程（北京时间）
    /// 是同一天。
    fn timezone_offset(self) -> i32 {
        match self {
            Self::Cn => 8 * 3600,
            Self::En => {
                let local = chrono::Local::now().timestamp();
                let utc = chrono::Utc::now().timestamp();
                (local - utc) as i32
            }
        }
    }
}

/// 账号身份：签到签名要用的 realUserID，外加展示用的邮箱 / 昵称。
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct AccountIdentity {
    pub real_user_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// 解析账号身份。token 是带用户 id 的 JWT 时直接取；否则按官方客户端的做法
/// 调 user/info——只凭 access token 即可，不必重新登录。
pub async fn resolve_identity(
    client: &reqwest::Client,
    token: &str,
    region: Region,
) -> Result<AccountIdentity, String> {
    if let Some(id) = jwt_user_id(token).filter(|s| !s.trim().is_empty()) {
        return Ok(AccountIdentity {
            real_user_id: id,
            ..Default::default()
        });
    }
    let body = gateway_request(client, "GET", region, USER_INFO, None, token, None).await?;
    parse_identity(&body)
}

pub async fn account_info(client: &reqwest::Client, token: &str, region: Region) -> Value {
    let mut out = serde_json::json!({});

    let identity = resolve_identity(client, token, region).await;
    match &identity {
        Ok(id) => out["identity"] = serde_json::to_value(id).unwrap_or(Value::Null),
        // 身份解析不到只报这一条：签到依赖它，不再追加一条签到失败。
        Err(e) => out["identity_error"] = Value::String(e.clone()),
    }
    if let Ok(id) = &identity {
        match signin_status(client, token, region, &id.real_user_id).await {
            Ok(v) => out["signin"] = v,
            Err(e) => out["signin_error"] = Value::String(e),
        }
    }
    match client
        .get(format!("{}{REMAINS}", region.open_platform()))
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json")
        .send()
        .await
    {
        Ok(r) => {
            let status = r.status().as_u16();
            if status == 401 {
                TokenManager::shared().note_rejected(token);
            }
            match r.json::<Value>().await {
                // 401 的错误体不是额度数据:报错,别把 `{base_resp: …}` 当 quota 展示。
                Ok(v) if status != 401 => out["quota"] = v,
                Ok(v) => {
                    out["quota_error"] = Value::String(format!("HTTP {status}{}", status_msg(&v)))
                }
                Err(e) => out["quota_error"] = Value::String(e.to_string()),
            }
        }
        Err(e) => out["quota_error"] = Value::String(format!("请求失败: {}", describe(e))),
    }
    match fetch_models(client, token, region).await {
        Ok(m) => out["models"] = Value::Array(m.into_iter().map(Value::String).collect()),
        Err(e) => out["models_error"] = Value::String(e),
    }
    out
}

/// 签到面板（7 天：status 1 未到 / 2 可领 / 3 已领 / 4 禁用）。
pub async fn signin_status(
    client: &reqwest::Client,
    token: &str,
    region: Region,
    real_user_id: &str,
) -> Result<Value, String> {
    let body = gateway_request(
        client,
        "GET",
        region,
        SIGNIN_STATUS,
        Some(real_user_id),
        token,
        None,
    )
    .await?;
    let msg = status_msg(&body);
    if !msg.is_empty() {
        return Err(format!("签到状态查询失败:{msg}"));
    }
    Ok(body["data"].clone())
}

/// 每日签到。返回上游的 data（claim_result 1 = 本次领到、2 = 今天已领过，
/// day_no / points / panel）。
pub async fn claim_signin(
    client: &reqwest::Client,
    token: &str,
    region: Region,
) -> Result<Value, String> {
    let id = resolve_identity(client, token, region).await?;
    let body = gateway_request(
        client,
        "POST",
        region,
        SIGNIN_CLAIM,
        Some(&id.real_user_id),
        token,
        Some("{}"),
    )
    .await?;
    let msg = status_msg(&body);
    if !msg.is_empty() {
        return Err(format!("签到失败:{msg}"));
    }
    Ok(body["data"].clone())
}

/// 健康探测：llm 网关没有 /models（实测 401），改打账号网关的模型目录描述符
/// ——与账号信息拉模型是同一个请求。2xx 健康；401/403 是凭证失效；其余降级。
pub async fn probe_health(
    clients: &std::sync::Mutex<std::collections::HashMap<String, reqwest::Client>>,
    base_url: &str,
    api_key: &str,
    timeout_secs: u64,
    proxy_url: &str,
    connect_timeout_secs: u64,
) -> ProbeOutcome {
    let start = std::time::Instant::now();
    let client = crate::channel::transport::cached_client(
        clients,
        proxy_url,
        base_url,
        timeout_secs,
        connect_timeout_secs,
    );
    let region = region_of_base(base_url);
    let url = format!("{}{MODELS_DESC}", region.gateway());
    let result = client
        .get(&url)
        .header("Authorization", format!("Bearer {api_key}"))
        .send()
        .await;
    let latency = start.elapsed().as_millis() as f64;
    // 日志行与通用探测(check_provider_health)同款,终端里按渠道就能对上。
    let log_url = crate::channel::transport::sanitize_log_url(&url);
    match result {
        Ok(resp) if resp.status().is_success() => {
            tracing::info!(
                "Health check OK: {} -> {} ({}ms)",
                log_url,
                resp.status(),
                latency as i64
            );
            ProbeOutcome::healthy(&resp, latency)
        }
        Ok(resp)
            if resp.status().is_server_error()
                || resp.status() == reqwest::StatusCode::UNAUTHORIZED
                || resp.status() == reqwest::StatusCode::FORBIDDEN =>
        {
            tracing::info!(
                "Health check unhealthy: {} -> {} ({}ms)",
                log_url,
                resp.status(),
                latency as i64
            );
            ProbeOutcome::http("unhealthy", latency)
        }
        Ok(resp) => {
            tracing::info!(
                "Health check degraded: {} -> {} ({}ms)",
                log_url,
                resp.status(),
                latency as i64
            );
            ProbeOutcome::http("degraded", latency)
        }
        Err(e) => {
            tracing::info!(
                "Health check failed: {} -> {} ({}ms)",
                log_url,
                describe(e),
                latency as i64
            );
            ProbeOutcome::transport("unhealthy", latency)
        }
    }
}

pub async fn fetch_models(
    client: &reqwest::Client,
    token: &str,
    region: Region,
) -> Result<Vec<String>, String> {
    fetch_models_from(client, token, region.gateway()).await
}

/// 同 [`fetch_models`],网关根由调用方给:登录成功后的首拉在端到端测试里要改指
/// 模拟服务(见 `oauth::login_initial_fetch_base`)。
pub async fn fetch_models_from(
    client: &reqwest::Client,
    token: &str,
    gateway: &str,
) -> Result<Vec<String>, String> {
    let desc_url = format!("{}{MODELS_DESC}", gateway.trim_end_matches('/'));
    let Ok(r) = client
        .get(&desc_url)
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
    else {
        return Ok(fallback_models());
    };
    let Ok(body) = r.json::<Value>().await else {
        return Ok(fallback_models());
    };
    let Some(url) = body.get("catalog_url").and_then(|v| v.as_str()) else {
        return Ok(fallback_models());
    };
    let Ok(cat) = client.get(url).send().await else {
        return Ok(fallback_models());
    };
    let Ok(catalog) = cat.json::<Value>().await else {
        return Ok(fallback_models());
    };
    let models = extract_model_ids(&catalog);
    if models.is_empty() {
        Ok(fallback_models())
    } else {
        Ok(models)
    }
}

/// 官方 catalog 的兜底模型清单（管理面新建态拉模型也直接给它）。
pub fn fallback_models() -> Vec<String> {
    aikun_channels::adapters::minimax_code::DEFAULT_MODELS
        .iter()
        .map(|s| s.to_string())
        .collect()
}

fn extract_model_ids(catalog: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let Some(obj) = catalog.as_object() else {
        return out;
    };
    for (provider, body) in obj {
        if !provider.to_lowercase().contains("minimax") {
            continue;
        }
        if let Some(models) = body.get("models").and_then(|m| m.as_object()) {
            for id in models.keys() {
                if !out.iter().any(|x| x == id) {
                    out.push(id.clone());
                }
            }
        }
    }
    out
}

/// 账号网关的查询串。**顺序不能动**：yy 签名覆盖整段 `path?search`，必须与
/// 官方逐字一致。签到家族带桌面端标识（device_platform=web / is_desktop /
/// desktop_version），身份接口是 mcode；没有 realUserID 时 user_id 送 0。
fn gateway_query(region: Region, now_ms: i64, user_id: &str, signin: bool) -> String {
    let mut q: Vec<(&str, String)> = vec![
        (
            "device_platform",
            if signin { "web" } else { "mcode" }.to_string(),
        ),
        ("biz_id", "3".to_string()),
        ("app_id", "3001".to_string()),
        ("version_code", "22201".to_string()),
    ];
    if signin {
        q.push(("is_desktop", "1".to_string()));
        q.push(("desktop_version", CLIENT_VERSION.to_string()));
    }
    q.push(("unix", now_ms.to_string()));
    q.push(("timezone_offset", region.timezone_offset().to_string()));
    q.push(("sys_language", region.language().to_string()));
    q.push(("lang", region.language().to_string()));
    q.push(("device_id", "0".to_string()));
    q.push(("os_name", std::env::consts::OS.to_string()));
    q.push(("browser_name", "mcode".to_string()));
    q.push((
        "user_id",
        if user_id.is_empty() {
            "0".to_string()
        } else {
            user_id.to_string()
        },
    ));
    q.push(("client", "mcode".to_string()));
    q.into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// 账号网关请求（身份 / 签到）。GET 的签名体为空（官方：yy 用 `{}`，
/// x-signature 用空串）；POST 的 `{}` 两者都用。返回解析后的响应体，业务失败
/// （base_resp.status_code 非 0）由调用方按场景措辞。
async fn gateway_request(
    client: &reqwest::Client,
    method: &str,
    region: Region,
    path: &str,
    real_user_id: Option<&str>,
    token: &str,
    body: Option<&str>,
) -> Result<Value, String> {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let query = gateway_query(
        region,
        now_ms,
        real_user_id.unwrap_or(""),
        path.starts_with("/minimax-cloud/"),
    );
    let path_with_query = format!("{path}?{query}");
    let (yy, second, signature) = sign_headers(&path_with_query, body, now_ms);
    let method = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
    let mut req = client
        .request(method, format!("{}{path_with_query}", region.gateway()))
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .header("User-Agent", "MiniMaxCode")
        .header("Authorization", format!("Bearer {token}"))
        .header("yy", yy)
        .header("x-timestamp", second.to_string())
        .header("x-signature", signature);
    if let Some(b) = body {
        req = req.body(b.to_string());
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("请求失败: {}", describe(e)))?;
    let status = resp.status();
    let parsed: Value = resp.json().await.unwrap_or(Value::Null);
    if status.as_u16() == 401 {
        // access token 被上游提前吊销(本地缓存还没到期):标成已失效,下次取
        // token 先换发。
        TokenManager::shared().note_rejected(token);
    }
    if !status.is_success() {
        return Err(format!("HTTP {status}{}", status_msg(&parsed)));
    }
    Ok(parsed)
}

/// 账号网关的签名头 (yy, x-timestamp, x-signature)。两个 md5 字面量是官方
/// 客户端的线上常量(仅标记第一方客户端,不是凭证);GET 的签名体为空(官方:
/// yy 用 `{}`、x-signature 用空串),POST 的 `{}` 两者都用。
fn sign_headers(path_with_query: &str, body: Option<&str>, now_ms: i64) -> (String, i64, String) {
    let second = now_ms / 1000;
    let yy = md5_hex(&format!(
        "{}_{}{}ooui",
        urlencoding(path_with_query),
        body.unwrap_or("{}"),
        md5_hex(&now_ms.to_string())
    ));
    let signature = md5_hex(&format!(
        "{second}I*7Cf%WZ#S&%1RlZJ&C2{}",
        body.unwrap_or("")
    ));
    (yy, second, signature)
}

/// 上游业务失败（base_resp.status_code 非 0）的文案 `" <code>: <msg>"`；
/// 成功或没有该字段返回空串。
fn status_msg(body: &Value) -> String {
    match body["base_resp"]["status_code"].as_i64() {
        Some(code) if code != 0 => format!(
            " {}: {}",
            code,
            body["base_resp"]["status_msg"].as_str().unwrap_or_default()
        ),
        _ => String::new(),
    }
}

/// user/info 响应 → 身份。成功判定同官方：statusInfo.code 非 0 即失败
/// （1000048 = 登录已过期），base_resp.status_code 非 0 也算。
fn parse_identity(body: &Value) -> Result<AccountIdentity, String> {
    if let Some(code) = body["statusInfo"]["code"].as_i64()
        && code != 0
    {
        return Err(if code == NEED_LOGIN_CODE {
            "登录已过期,请重新在线登录".to_string()
        } else {
            format!(
                "账号信息查询失败(code {code} {})",
                body["statusInfo"]["message"].as_str().unwrap_or_default()
            )
        });
    }
    let msg = status_msg(body);
    if !msg.is_empty() {
        return Err(format!("账号信息查询失败:{msg}"));
    }
    let ui = [
        &body["data"]["userInfo"],
        &body["data"]["user_info"],
        &body["userInfo"],
        &body["user_info"],
    ]
    .into_iter()
    .find(|v| v.is_object());
    let Some(ui) = ui else {
        return Err("账号信息查询失败:响应里没有用户资料".to_string());
    };
    let pick = |keys: &[&str]| -> Option<String> {
        keys.iter()
            .find_map(|k| ui[k].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let real_user_id = pick(&["realUserID", "real_user_id"])
        .ok_or_else(|| "账号信息查询失败:响应里没有 realUserID".to_string())?;
    Ok(AccountIdentity {
        real_user_id,
        email: pick(&["email", "userMail", "user_email"]),
        name: pick(&["name", "userName", "user_name"]),
    })
}

/// reqwest 错误的可读描述：顶层文案 + 错误链。URL 不进文案（查询串带
/// user_id 等参数）；只看顶层会得到一句「error sending request」，分不清
/// 是代理拒连还是 TLS 失败。消耗错误值（reqwest 的 without_url 按值取）。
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

fn md5_hex(s: &str) -> String {
    let mut h = Md5::new();
    h.update(s.as_bytes());
    format!("{:x}", h.finalize())
}

fn urlencoding(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn jwt_user_id(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let bytes = b64_decode(payload)?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    for key in ["user_id", "uid", "sub", "real_user_id"] {
        if let Some(s) = v.get(key).and_then(|x| x.as_str())
            && !s.is_empty()
        {
            return Some(s.to_string());
        }
        if let Some(n) = v.get(key).and_then(|x| x.as_i64()) {
            return Some(n.to_string());
        }
    }
    None
}

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let mut s = s.replace('-', "+").replace('_', "/");
    while !s.len().is_multiple_of(4) {
        s.push('=');
    }
    base64_decode(&s)
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let bytes: Vec<u8> = s.bytes().filter(|b| *b != b'=').collect();
    let mut i = 0;
    while i + 4 <= bytes.len() + (4 - bytes.len() % 4) % 4 {
        if i + 1 >= bytes.len() {
            break;
        }
        let n = |c: u8| T.iter().position(|x| *x == c).unwrap_or(0) as u32;
        let a = n(*bytes.get(i)?);
        let b = n(*bytes.get(i + 1).unwrap_or(&b'A'));
        let c = n(*bytes.get(i + 2).unwrap_or(&b'A'));
        let d = n(*bytes.get(i + 3).unwrap_or(&b'A'));
        let triple = (a << 18) | (b << 12) | (c << 6) | d;
        out.push((triple >> 16) as u8);
        if i + 2 < bytes.len() {
            out.push((triple >> 8) as u8);
        }
        if i + 3 < bytes.len() {
            out.push(triple as u8);
        }
        i += 4;
    }
    Some(out)
}

/// 自动签到设置。库里有覆盖就用覆盖，否则用启动配置。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CheckinSchedule {
    pub enabled: bool,
    pub hour: u32,
    pub minute: u32,
    /// 到点后的随机抖动秒数。整批先抖一次，每个账号再抖一次。
    pub jitter_secs: u64,
}

impl CheckinSchedule {
    pub fn from_config(c: &crate::config::AppConfig) -> Self {
        Self {
            enabled: c.minimax_auto_checkin,
            hour: c.minimax_checkin_hour.min(23),
            minute: c.minimax_checkin_minute.min(59),
            jitter_secs: c.minimax_checkin_jitter_secs,
        }
    }
}

const SETTING_KEY: &str = "minimax_checkin";

pub async fn load_schedule(
    store: &crate::store::AppStore,
    fallback: &crate::config::AppConfig,
) -> CheckinSchedule {
    store
        .channels
        .get_setting(SETTING_KEY)
        .await
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_else(|| CheckinSchedule::from_config(fallback))
}

fn schedule_value(s: &CheckinSchedule) -> Value {
    serde_json::json!({
        "enabled": s.enabled,
        "hour": s.hour,
        "minute": s.minute,
        "jitter_secs": s.jitter_secs,
    })
}

pub async fn save_schedule(
    store: &crate::store::AppStore,
    s: &CheckinSchedule,
) -> Result<(), String> {
    store
        .channels
        .set_setting(SETTING_KEY, &schedule_value(s))
        .await
        .map_err(|e| e.to_string())
}

/// 每天北京时间 hour:minute 后，随机抖动再签到全部活跃 MiniMax 账号。
pub fn spawn_auto_checkin(
    store: std::sync::Arc<crate::store::AppStore>,
    config: crate::config::AppConfig,
) {
    tokio::spawn(async move {
        loop {
            let sched = load_schedule(&store, &config).await;
            if !sched.enabled {
                tokio::time::sleep(std::time::Duration::from_secs(300)).await;
                continue;
            }
            let now = chrono::Utc::now().timestamp();
            let wait = secs_until(sched.hour, sched.minute, now);
            tracing::info!(
                "minimax 自动签到:下次北京时间 {:02}:{:02}，抖动 {}s",
                sched.hour,
                sched.minute,
                sched.jitter_secs
            );
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            let jitter = rand_secs(sched.jitter_secs);
            if jitter > 0 {
                tracing::info!("minimax 自动签到:抖动 {jitter}s 后开始");
                tokio::time::sleep(std::time::Duration::from_secs(jitter)).await;
            }
            run_checkins(store.clone(), sched.jitter_secs).await;
        }
    });
}

async fn run_checkins(store: std::sync::Arc<crate::store::AppStore>, jitter_secs: u64) {
    let providers = match store.channels.active_channels().await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("minimax 自动签到:读渠道失败: {e}");
            return;
        }
    };
    let targets: Vec<_> = providers
        .into_iter()
        .filter(|p| p.channel_kind.trim() == "minimax-code")
        .collect();
    if targets.is_empty() {
        tracing::info!("minimax 自动签到:无活跃账号,跳过");
        return;
    }
    tracing::info!("minimax 自动签到开始:{} 个账号", targets.len());
    for p in targets {
        let gap = rand_secs(jitter_secs.clamp(1, 30));
        tokio::time::sleep(std::time::Duration::from_secs(gap)).await;
        // 行内 api_key 是 refresh token：换成 access token（过期前续期、轮换落库）。
        let mut row = p;
        row.api_key = crate::crypto::decrypt_or_plain(&store.cipher, &row.api_key);
        let region = region_of(&row);
        let clients = std::sync::Mutex::new(std::collections::HashMap::new());
        let token = match TokenManager::shared()
            .access_token(&store, &row, &clients)
            .await
        {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(
                    "minimax 自动签到({}) 取 access token 失败: {}",
                    row.id,
                    e.message()
                );
                continue;
            }
        };
        let client =
            crate::channel::transport::cached_client(&clients, &row.proxy_url, "minimax", 30, 15);
        match claim_signin(&client, &token, region).await {
            Ok(v) => tracing::info!(
                "minimax 自动签到({}) 完成:第 {} 天 +{} 积分",
                row.id,
                v["day_no"].as_i64().unwrap_or(0),
                v["points"].as_i64().unwrap_or(0)
            ),
            Err(e) => tracing::warn!("minimax 自动签到({}) 失败: {e}", row.id),
        }
    }
}

/// 渠道的账号区域:与适配器的国内判定同口径(备注 / 官网 / 地址含 minimax.cn)。
pub fn region_of(p: &aikun_channels::Provider) -> Region {
    if aikun_channels::adapters::minimax_code::is_cn(p) {
        Region::Cn
    } else {
        Region::En
    }
}

/// 只凭对话地址判区域(拿不到渠道行的场合):国际端点是 agent.minimax.io,
/// 其余(含空地址)按国内。
pub fn region_of_base(base_url: &str) -> Region {
    if base_url.to_lowercase().contains("minimax.io") {
        Region::En
    } else {
        Region::Cn
    }
}

fn secs_until(hour: u32, minute: u32, now_unix: i64) -> u64 {
    // 换到北京时间的「当天第几秒」再算差值,对一天取正余。此前直接用 UTC 的当日秒数
    // 相减、只补一次一天:签到时刻早于 08:00 时差值是负的,补完还是负的,转成 u64 后
    // 调度器一睡不醒。
    let target = i64::from(hour) * 3600 + i64::from(minute) * 60;
    let now = (now_unix + 8 * 3600).rem_euclid(86_400);
    let delta = (target - now).rem_euclid(86_400);
    // 正好在点上算到明天:调用方跑完这一轮才会再算下一次
    if delta == 0 { 86_400 } else { delta as u64 }
}

fn rand_secs(max: u64) -> u64 {
    if max == 0 {
        return 0;
    }
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    n % (max + 1)
}

/// MiniMax Code 在线登录：OAuth device code。
/// 对照 minimax-code：account.minimax.cn /oauth2/device/code + /oauth2/token。
const CLIENT_ID: &str = "mcode-public";
const SCOPE: &str = "agent.default";
const AUDIENCE: &str = "agent-backend";

fn oauth_origin_cell() -> &'static std::sync::Mutex<String> {
    static CELL: std::sync::OnceLock<std::sync::Mutex<String>> = std::sync::OnceLock::new();
    CELL.get_or_init(|| std::sync::Mutex::new(String::new()))
}

/// 启动时调用（main.rs）：`origin` 非空时把设备码登录与 token 刷新都指到它
/// （端到端测试的模拟服务），空 = 官方端点（按渠道的国内 / 国际判定选）；
/// 并把本应用登记进凭证管理器。
pub fn init(origin: String) {
    *oauth_origin_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = origin.trim().trim_end_matches('/').to_string();
    TokenManager::shared().register_app(KIND, oauth_app);
}

/// OAuth 端点根（不含尾斜杠）。
fn oauth_origin(region: Region) -> String {
    let overridden = oauth_origin_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if !overridden.is_empty() {
        return overridden;
    }
    match region {
        Region::Cn => "https://account.minimax.cn".to_string(),
        Region::En => "https://account.minimax.io".to_string(),
    }
}

const KIND: &str = aikun_channels::adapters::minimax_code::KIND;

/// MiniMax Code 的 OAuth 应用：token 端点随渠道区域变；换发与设备码授权一样带
/// `scope` 与 `audience`（官方 oauth-client.ts 的 refreshToken）。走渠道代理。
pub fn oauth_app(provider: &aikun_channels::Provider) -> OAuthApp {
    OAuthApp {
        kind: KIND,
        token_url: format!("{}/oauth2/token", oauth_origin(region_of(provider))),
        client_id: CLIENT_ID,
        headers: Vec::new(),
        force_direct: false,
        extra_form: vec![
            ("scope", SCOPE.to_string()),
            ("audience", AUDIENCE.to_string()),
        ],
        grant: crate::channel::oauth::TokenGrant::Form,
    }
}

#[derive(Clone)]
pub struct DeviceFlow {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri_complete: String,
    pub code_verifier: String,
    pub poll_as_user_code: bool,
}

pub async fn start_device_flow(client: &reqwest::Client, cn: bool) -> Result<DeviceFlow, String> {
    let origin = oauth_origin(if cn { Region::Cn } else { Region::En });
    let verifier = random_b64url(32);
    let challenge = sha256_b64url(verifier.as_bytes());
    let resp = client
        .post(format!("{origin}/oauth2/device/code"))
        .form(&[
            ("client_id", CLIENT_ID),
            ("scope", SCOPE),
            ("audience", AUDIENCE),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ])
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("device/code HTTP {}", resp.status()));
    }
    let body: Value = resp.json().await.map_err(|e| e.to_string())?;
    let user_code = body["user_code"].as_str().unwrap_or("").to_string();
    let device_code = body["device_code"]
        .as_str()
        .unwrap_or(user_code.as_str())
        .to_string();
    let verification_uri = body["verification_uri"]
        .as_str()
        .or_else(|| body["verification_url"].as_str())
        .unwrap_or("")
        .to_string();
    if user_code.is_empty() || verification_uri.is_empty() {
        return Err("device/code 响应缺少 user_code 或 verification_uri".into());
    }
    let poll_as_user_code = body.get("device_code").and_then(|v| v.as_str()).is_none();
    Ok(DeviceFlow {
        device_code,
        user_code,
        verification_uri_complete: body["verification_uri_complete"]
            .as_str()
            .unwrap_or(&verification_uri)
            .to_string(),
        code_verifier: verifier,
        poll_as_user_code,
    })
}

pub async fn poll_device_token(
    client: &reqwest::Client,
    cn: bool,
    flow: &DeviceFlow,
) -> Result<Option<Value>, String> {
    let origin = oauth_origin(if cn { Region::Cn } else { Region::En });
    let mut form = vec![
        (
            "grant_type",
            "urn:ietf:params:oauth:grant-type:device_code".to_string(),
        ),
        ("client_id", CLIENT_ID.to_string()),
        ("code_verifier", flow.code_verifier.clone()),
    ];
    if flow.poll_as_user_code {
        form.push(("user_code", flow.user_code.clone()));
    } else {
        form.push(("device_code", flow.device_code.clone()));
    }
    let resp = client
        .post(format!("{origin}/oauth2/token"))
        .form(&form)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if status.is_success() {
        let st = body["status"].as_str().unwrap_or("");
        if st == "pending" || st == "slow_down" {
            return Ok(None);
        }
        if body.get("access_token").is_some() {
            return Ok(Some(body));
        }
        return Ok(None);
    }
    let err = body["error"].as_str().unwrap_or("");
    if err == "authorization_pending" || err == "slow_down" {
        return Ok(None);
    }
    Err(err.to_string())
}

fn random_b64url(n: usize) -> String {
    use rand::RngCore;
    let mut buf = vec![0u8; n];
    rand::rng().fill_bytes(&mut buf);
    b64url(&buf)
}

fn sha256_b64url(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(data);
    b64url(&h.finalize())
}

fn b64url(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i < data.len() {
        let a = data[i] as u32;
        let b = *data.get(i + 1).unwrap_or(&0) as u32;
        let c = *data.get(i + 2).unwrap_or(&0) as u32;
        let triple = (a << 16) | (b << 8) | c;
        out.push(T[((triple >> 18) & 63) as usize] as char);
        out.push(T[((triple >> 12) & 63) as usize] as char);
        if i + 1 < data.len() {
            out.push(T[((triple >> 6) & 63) as usize] as char);
        }
        if i + 2 < data.len() {
            out.push(T[(triple & 63) as usize] as char);
        }
        i += 3;
    }
    out.replace('+', "-").replace('/', "_")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 到下一时刻的秒数:任何时刻都要落在 (0, 86400]。此前签到时刻早于北京时间 08:00
    /// 时,当天过了点会算出负数(转成 u64 后近乎无穷大),自动签到每个进程只跑一次。
    #[test]
    fn secs_until_wraps_for_early_morning_slots() {
        // 北京时间 h:m 对应的 unix 当日秒数(与时刻无关的那部分取 0)
        let at = |h: i64, m: i64| (h * 3600 + m * 60 - 8 * 3600).rem_euclid(86_400);
        assert_eq!(secs_until(7, 0, at(6, 59)), 60);
        // 07:03 看当天 07:00:下一次是 23 小时 57 分后
        assert_eq!(secs_until(7, 0, at(7, 3)), 86_400 - 180);
        assert_eq!(secs_until(7, 0, at(7, 0)), 86_400);
        // 默认的 08:00 与 23:30 这些原本就对的情况不变
        assert_eq!(secs_until(8, 0, at(7, 0)), 3_600);
        assert_eq!(secs_until(8, 0, at(9, 0)), 86_400 - 3_600);
        assert_eq!(secs_until(23, 30, at(23, 29)), 60);
        assert_eq!(secs_until(23, 30, at(23, 31)), 86_400 - 60);
    }

    /// 向量由官方算法在 Node 里算出(encodeURIComponent + 两段 md5 字面量,
    /// 见 public-gateway.ts / matrix-account-client.ts)。
    #[test]
    fn signature_matches_official_client() {
        let pq = "/minimax-cloud/api/v1/signin/status?device_platform=web&biz_id=3&app_id=3001&version_code=22201&is_desktop=1&desktop_version=0.6.9&unix=1796194800123&timezone_offset=28800&sys_language=zh&lang=zh&device_id=0&os_name=darwin&browser_name=mcode&user_id=u-123&client=mcode";
        assert_eq!(
            sign_headers(pq, None, 1_796_194_800_123),
            (
                "17d91d736314fd79453a0c55994518bc".to_string(),
                1_796_194_800,
                "597d035f9459e4b3de5c3a348f6f05ef".to_string()
            )
        );
        // POST 的 `{}`:yy 相同,x-signature 把请求体算进去
        assert_eq!(
            sign_headers(pq, Some("{}"), 1_796_194_800_123).2,
            "959e1a80bd530fa752e8443f04b99ea3"
        );
    }

    /// 查询串的顺序与内容:timezone_offset(秒)缺了上游回 invalid timezone_id;
    /// 签到家族带桌面端标识,身份接口是 mcode;没有 realUserID 时 user_id 送 0。
    #[test]
    fn gateway_query_shape_and_order() {
        let q = gateway_query(Region::Cn, 1_796_194_800_123, "u-1", true);
        let keys: Vec<&str> = q
            .split('&')
            .map(|kv| kv.split('=').next().unwrap())
            .collect();
        assert_eq!(
            keys,
            [
                "device_platform",
                "biz_id",
                "app_id",
                "version_code",
                "is_desktop",
                "desktop_version",
                "unix",
                "timezone_offset",
                "sys_language",
                "lang",
                "device_id",
                "os_name",
                "browser_name",
                "user_id",
                "client",
            ]
        );
        assert!(q.starts_with(
            "device_platform=web&biz_id=3&app_id=3001&version_code=22201&is_desktop=1&desktop_version=0.6.9&unix=1796194800123&timezone_offset=28800&sys_language=zh&lang=zh&device_id=0&os_name="
        ));
        assert!(q.ends_with("&browser_name=mcode&user_id=u-1&client=mcode"));

        let q2 = gateway_query(Region::Cn, 1, "", false);
        assert!(
            q2.starts_with("device_platform=mcode&biz_id=3&app_id=3001&version_code=22201&unix=1&")
        );
        assert!(!q2.contains("is_desktop") && !q2.contains("desktop_version"));
        assert!(q2.ends_with("&user_id=0&client=mcode"));
        assert!(gateway_query(Region::En, 1, "", false).contains("&sys_language=en&lang=en&"));
    }

    #[test]
    fn parse_identity_variants() {
        let v = json!({"statusInfo": {"code": 0}, "data": {"userInfo": {"realUserID": "r1", "email": "a@b.c", "name": "N"}}});
        assert_eq!(
            parse_identity(&v).unwrap(),
            AccountIdentity {
                real_user_id: "r1".to_string(),
                email: Some("a@b.c".to_string()),
                name: Some("N".to_string()),
            }
        );
        // snake_case、顶层、只有 base_resp 的成功响应也认
        let v = json!({"base_resp": {"status_code": 0}, "user_info": {"real_user_id": "r2"}});
        assert_eq!(parse_identity(&v).unwrap().real_user_id, "r2");
        // 登录过期给出可操作的提示;其他业务码带码;缺 realUserID 报错
        let v = json!({"statusInfo": {"code": 1000048, "message": "login required"}});
        assert_eq!(
            parse_identity(&v),
            Err("登录已过期,请重新在线登录".to_string())
        );
        assert!(
            parse_identity(&json!({"statusInfo": {"code": 42, "message": "boom"}}))
                .unwrap_err()
                .contains("code 42")
        );
        assert!(parse_identity(&json!({"data": {"userInfo": {"name": "x"}}})).is_err());
    }

    #[test]
    fn status_msg_only_on_failure() {
        assert_eq!(
            status_msg(&json!({"base_resp": {"status_code": 0, "status_msg": "ok"}})),
            ""
        );
        assert_eq!(
            status_msg(
                &json!({"base_resp": {"status_code": 1406010011, "status_msg": "invalid timezone_id"}})
            ),
            " 1406010011: invalid timezone_id"
        );
        assert_eq!(status_msg(&json!({})), "");
    }

    #[test]
    fn region_hosts_and_offset() {
        assert_eq!(Region::Cn.gateway(), "https://agent.minimaxi.com");
        assert_eq!(Region::En.gateway(), "https://agent.minimax.io");
        assert_eq!(Region::Cn.open_platform(), "https://www.minimaxi.com");
        assert_eq!(Region::En.open_platform(), "https://platform.minimax.io");
        assert_eq!(Region::Cn.timezone_offset(), 28800);
        // 国际端点按国际,其余(含空地址)按国内
        assert_eq!(
            region_of_base("https://agent.minimax.io/mavis/api/v1/llm/v1"),
            Region::En
        );
        assert_eq!(
            region_of_base("https://agent.minimax.cn/mavis/api/v1/llm/v1"),
            Region::Cn
        );
        assert_eq!(region_of_base(""), Region::Cn);
    }
}
