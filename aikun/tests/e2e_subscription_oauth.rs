//! 订阅渠道(Grok Build / Kimi Code)端到端:OAuth 凭证托管、设备码在线登录、账号
//! 信息、拉模型——对应 .zcode/plans/plan-grok-build-kimi-code.md §5.2 的 G1–G7 与
//! K1–K5(测试名前缀就是用例编号)。
//!
//! 模拟服务全部在测试内自建,应用进程不碰任何真实上游、不依赖外网:
//! * 一个 axum 服务同时扮演 OAuth 端点(Grok `POST /oauth2/device/code` 与
//!   `/oauth2/token`;Kimi `POST /api/oauth/device_authorization` 与 `/api/oauth/token`)
//!   与上游(对话 / 账号 / 目录)。每个请求的方法、路径、头、体都落进记录器;按路径
//!   挂脚本(回一次出队 / 一直回),没脚本时走与真实上游同形的默认应答。
//! * 应用进程用 AIKUN_GROK_OAUTH_ISSUER、AIKUN_KIMI_OAUTH_HOST 与
//!   AIKUN_LOGIN_INITIAL_FETCH_BASE 指过来。后者是登录成功后首拉昵称 / 模型目录的
//!   目标根:默认是写死的官方根,首拉又发生在渠道落库之前——没有这个口,e2e 一跑
//!   在线登录成功就会带着 access token 打到真实上游(Kimi 还强制直连,出口代理拦不住)。
//! * Kimi 渠道一律带「国内」备注:区域判定为国内站,token 端点才是配置里的模拟服务;
//!   国际站的 OAuth host 写死 auth.kimi.ai,测试绝不碰。
//!
//! 几处与计划 §5.2 字面不同、按产品实际契约断言的地方(对应用例注释里有说明):
//! * G3:客户端拿到的是掩码后的 502(网关对上游 401/403 一律掩码,防凭证回显),
//!   「401 形态」体现在失败日志的状态码与文案上;
//! * G4:上游协议取渠道默认协议(只有 Responses 客户端原生直通),要让 Anthropic
//!   客户端打到 /messages,渠道默认协议得是 anthropic;
//! * G7:新建态不换发(换发会在落库之前把粘贴的 refresh token 轮换掉),直接给兜底
//!   目录;真实目录在带 provider_id 的编辑态路径上拉;
//! * K5:环境代理要同时设 HTTP_PROXY / HTTPS_PROXY / ALL_PROXY——reqwest 只拿
//!   HTTPS_PROXY 管 https 目标,模拟上游是 http,单设它连非直连客户端都劫持不了,
//!   什么也证明不了;另配一条 generic 渠道当对照,证明环境代理确实会劫持非直连客户端。

mod common;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    Json,
    body::to_bytes,
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::any,
};
use common::{TestApp, openai_completion, wait_success_log};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const WAIT: Duration = Duration::from_secs(10);
/// 等管理面的 fire-and-forget 写落库(自动禁用、记账)。
const WAIT_ADMIN: Duration = Duration::from_secs(5);

const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// 官方公开 client_id(适配器与账号模块里的常量;这里写字面量,断言才有独立性)。
const GROK_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const KIMI_CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";
/// MiniMax Code 的公开 client_id 与授权范围(oauth-core/src/contracts.ts)。
const MINIMAX_CLIENT_ID: &str = "mcode-public";
const MINIMAX_SCOPE: &str = "agent.default";
const MINIMAX_AUDIENCE: &str = "agent-backend";
/// Grok 代理的版本门禁头(缺 → 426)。
const GROK_CLIENT_VERSION: &str = "1.0.60";
/// channel/oauth.rs::RELOGIN_HINT 的字面量。
const RELOGIN_HINT: &str = "登录已失效,请重新在线登录";

/// 模拟上游的模型目录(两家布局不同,按路径前缀区分)。
const GROK_MODELS: [&str; 3] = ["grok-4.6", "grok-4.20", "grok-4.3"];
const KIMI_MODELS: [&str; 4] = ["kimi-for-coding", "k3", "k3-256k", "k3.1-pro"];

// ---------- 模拟服务:OAuth 端点 + 上游 ----------

/// 一个到达模拟服务的请求(头名已小写)。
#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    /// 路径(不含 query)。
    path: String,
    /// 路径 + query(断言 `?beta=true` / `?include=subscription` 用)。
    target: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Recorded {
    /// 按头名取值(大小写不敏感)。
    fn header(&self, name: &str) -> Option<String> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    }

    /// 表单字段值(`+` → 空格、%XX 解码)。
    fn form(&self, key: &str) -> Option<String> {
        form_field(&self.body, key)
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }

    /// 是 Grok / Kimi / MiniMax 的 token 端点。
    fn is_token_endpoint(&self) -> bool {
        self.path == "/oauth2/token" || self.path == "/api/oauth/token"
    }
}

/// 挂在某个路径上的应答步骤。
#[derive(Clone, Debug)]
enum Step {
    /// 回一次后出队。
    Once(u16, Value),
    /// 一直回它(用例需要一个稳定故障时用,比如 G3 的 invalid_grant)。
    Always(u16, Value),
}

impl Step {
    fn once(status: u16, body: Value) -> Self {
        Step::Once(status, body)
    }

    fn always(status: u16, body: Value) -> Self {
        Step::Always(status, body)
    }
}

#[derive(Default)]
struct MockState {
    /// 路径(不含 query)→ 应答队列。
    script: HashMap<String, VecDeque<Step>>,
    requests: Vec<Recorded>,
}

/// 模拟服务:OAuth 端点与上游在同一个进程、同一份记录里。
struct Mock {
    base: String,
    state: Arc<Mutex<MockState>>,
}

impl Mock {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(MockState::default()));
        let app = axum::Router::new()
            .fallback(any(mock_handler))
            .with_state(state.clone());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            base: format!("http://127.0.0.1:{port}"),
            state,
        }
    }

    /// 给路径挂脚本(先挂的先回;Always 不出队)。
    fn on(&self, path: &str, steps: Vec<Step>) {
        self.state
            .lock()
            .unwrap()
            .script
            .insert(path.to_string(), steps.into());
    }

    fn requests(&self) -> Vec<Recorded> {
        self.state.lock().unwrap().requests.clone()
    }

    /// 已记录的请求数——分阶段断言的起点标记(配合 [`Self::since`])。
    fn request_count(&self) -> usize {
        self.state.lock().unwrap().requests.len()
    }

    /// 第 `n` 个请求之后(含)到达的请求。分阶段断言不用「清空再记」:重启时启动健康
    /// 探测的换发可能早于 restart() 返回,清空会把它一并抹掉。
    fn since(&self, n: usize) -> Vec<Recorded> {
        self.requests().split_off(n.min(self.request_count()))
    }

    /// 打到某个路径(不含 query)的请求。
    fn to(&self, path: &str) -> Vec<Recorded> {
        to_in(&self.requests(), path)
    }

    /// token 端点上 `grant_type=refresh_token` 的请求(设备码轮询不算)。
    fn refresh_exchanges(&self) -> Vec<Recorded> {
        refresh_exchanges_in(&self.requests())
    }
}

fn to_in(requests: &[Recorded], path: &str) -> Vec<Recorded> {
    requests
        .iter()
        .filter(|r| r.path == path)
        .cloned()
        .collect()
}

fn refresh_exchanges_in(requests: &[Recorded]) -> Vec<Recorded> {
    requests
        .iter()
        .filter(|r| {
            r.is_token_endpoint() && r.form("grant_type").as_deref() == Some("refresh_token")
        })
        .cloned()
        .collect()
}

async fn mock_handler(State(st): State<Arc<Mutex<MockState>>>, req: Request) -> Response {
    let method = req.method().to_string();
    let path = req.uri().path().to_string();
    let target = req
        .uri()
        .path_and_query()
        .map(|p| p.to_string())
        .unwrap_or_else(|| path.clone());
    let headers: Vec<(String, String)> = req
        .headers()
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_ascii_lowercase(),
                v.to_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    let bytes = to_bytes(req.into_body(), 8 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let body = String::from_utf8_lossy(&bytes).to_string();
    let scripted = {
        let mut st = st.lock().unwrap();
        st.requests.push(Recorded {
            method: method.clone(),
            path: path.clone(),
            target: target.clone(),
            headers,
            body: body.clone(),
        });
        st.script
            .get_mut(&path)
            .and_then(|queue| match queue.front() {
                Some(Step::Always(status, value)) => Some((*status, value.clone())),
                Some(Step::Once(..)) => queue.pop_front().map(|step| match step {
                    Step::Once(status, value) | Step::Always(status, value) => (status, value),
                }),
                None => None,
            })
    };
    let (status, value) = scripted.unwrap_or_else(|| default_reply(&path, &body));
    (StatusCode::from_u16(status).unwrap(), Json(value)).into_response()
}

/// 没挂脚本的路径按真实上游同形应答。
fn default_reply(path: &str, body: &str) -> (u16, Value) {
    match path {
        "/oauth2/token" | "/api/oauth/token" => token_default(body),
        "/oauth2/device/code" => (
            200,
            json!({
                "device_code": "ET_dc_grok",
                "user_code": "ABCD-EFGH",
                "verification_uri": "https://accounts.x.ai/device",
                "expires_in": 900,
                "interval": 4
            }),
        ),
        "/api/oauth/device_authorization" => (
            200,
            json!({
                "device_code": "ET_dc_kimi",
                "user_code": "GSGQ-COQ1",
                "verification_uri": "https://www.kimi.com/code/authorize_device",
                "verification_uri_complete":
                    "https://www.kimi.com/code/authorize_device?user_code=GSGQ-COQ1",
                "expires_in": 1800,
                "interval": 5
            }),
        ),
        _ if path.ends_with("/chat/completions") => (200, openai_completion("OK")),
        _ if path.ends_with("/messages") => (200, anthropic_message("OK")),
        _ if path.ends_with("/models") => {
            let ids: &[&str] = if path.starts_with("/coding/") {
                &KIMI_MODELS
            } else {
                &GROK_MODELS
            };
            (
                200,
                json!({
                    "data": ids
                        .iter()
                        .map(|id| json!({"id": id, "display_name": id}))
                        .collect::<Vec<_>>()
                }),
            )
        }
        "/v1/user" | "/user" => (200, grok_user()),
        "/v1/billing" | "/billing" => (200, grok_billing()),
        _ if path.ends_with("/me") => (200, kimi_me()),
        _ if path.ends_with("/usages") => (200, kimi_usages()),
        _ => (
            404,
            json!({"error": {"message": format!("模拟服务没有这个路径:{path}")}}),
        ),
    }
}

/// token 端点的默认行为:设备码轮询一律 pending(要 ready 的用例自己挂脚本);refresh
/// token 换发按**无状态轮换**应答——拿 `refresh-N` 来就回 `access-{N+1}` +
/// `refresh-{N+1}`。无状态是为了让断言不依赖「启动健康探测与对话请求谁先换发」。
fn token_default(body: &str) -> (u16, Value) {
    if form_field(body, "grant_type").as_deref() == Some("refresh_token") {
        let presented = form_field(body, "refresh_token").unwrap_or_default();
        return match presented
            .rsplit_once('-')
            .and_then(|(_, n)| n.parse::<u32>().ok())
        {
            Some(n) => (
                200,
                json!({
                    "access_token": format!("access-{}", n + 1),
                    "refresh_token": format!("refresh-{}", n + 1),
                    "expires_in": 3600,
                    "token_type": "Bearer"
                }),
            ),
            None => (
                400,
                json!({
                    "error": "invalid_grant",
                    "error_description": format!("模拟服务不认识的 refresh token:{presented}")
                }),
            ),
        };
    }
    (400, json!({"error": "authorization_pending"}))
}

/// application/x-www-form-urlencoded 的字段值(`+` → 空格、%XX 解码)。
fn form_field(body: &str, key: &str) -> Option<String> {
    body.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (percent_decode(k) == key).then(|| percent_decode(v))
    })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let decoded = std::str::from_utf8(&bytes[i + 1..i + 3])
                    .ok()
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok());
                match decoded {
                    Some(b) => {
                        out.push(b);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

/// 不验签的 JWT(三段 base64url):登录响应里的 access token / id_token 用,只为让
/// payload 的 email claim 可读。
fn unsigned_jwt(payload: &Value) -> String {
    fn b64url(bytes: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            out.push(ALPHABET[(n >> 18) as usize & 63] as char);
            out.push(ALPHABET[(n >> 12) as usize & 63] as char);
            if chunk.len() > 1 {
                out.push(ALPHABET[(n >> 6) as usize & 63] as char);
            }
            if chunk.len() > 2 {
                out.push(ALPHABET[n as usize & 63] as char);
            }
        }
        out
    }
    format!(
        "{}.{}.e2e",
        b64url(br#"{"alg":"none"}"#),
        b64url(payload.to_string().as_bytes())
    )
}

// ---------- 上游应答夹具(与真实上游同形) ----------

fn anthropic_message(text: &str) -> Value {
    json!({
        "id": "msg_mock",
        "type": "message",
        "role": "assistant",
        "model": "mock-model",
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 5, "output_tokens": 3}
    })
}

/// `GET /v1/user?include=subscription`:档位 5 = supergrok_heavy。
fn grok_user() -> Value {
    json!({"userId": "u-1", "email": "zoe@x.ai", "subscriptionTier": 5})
}

/// `GET /v1/billing?format=credits`:观测到的 Build 载荷(顶层套餐名 + config 嵌套用量)。
fn grok_billing() -> Value {
    json!({
        "onDemandEnabled": false,
        "subscriptionTier": "SuperGrok Heavy",
        "config": {
            "creditUsagePercent": 42.5,
            "currentPeriod": {
                "type": "USAGE_PERIOD_TYPE_WEEKLY",
                "start": "2026-07-08T00:00:00+00:00",
                "end": "2026-07-15T00:00:00+00:00"
            },
            "onDemandCap": {"val": 0},
            "onDemandUsed": {"val": 0}
        }
    })
}

fn kimi_me() -> Value {
    json!({
        "user_id": "u-9",
        "nickname": "月牙",
        "email": "yue@kimi.com",
        "region": "cn",
        "user_level_name": "Boost",
        "phone": null
    })
}

/// 新版 usages 形态(四个窗口)+ Extra Usage 钱包。
fn kimi_usages() -> Value {
    json!({
        "usages": {
            "limit_5h": {"used_ratio": 0.42, "reset_time": "2026-12-02T21:00:00Z"},
            "limit_7d": {"used_ratio": "0.11", "reset_time": "2026-12-08T21:00:00Z"},
            "limit_month_total": {"used_ratio": 0.05, "reset_time": "2027-01-01T00:00:00Z"},
            "limit_month_code": {"used_ratio": 0.07}
        },
        "boosterWallet": {
            "balance": {"type": "BOOSTER", "amount": 10000000, "amountLeft": 8000000},
            "monthlyChargeLimit": {"priceInCents": 5000, "currency": "USD"},
            "monthlyUsed": {"priceInCents": 1200, "currency": "USD"},
            "monthlyChargeLimitEnabled": true
        }
    })
}

// ---------- 代理夹具 ----------

/// 一个本地代理的地址与它见过的请求行。
struct Proxy {
    url: String,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Proxy {
    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

/// 读到请求头结束(逐字节读,不越过头部去碰正文;超过 16KB 当垃圾连接丢弃)。
async fn read_head(stream: &mut TcpStream) -> Option<String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte).await {
            Ok(0) | Err(_) => return None,
            Ok(_) => {
                head.push(byte[0]);
                if head.ends_with(b"\r\n\r\n") {
                    return Some(String::from_utf8_lossy(&head).to_string());
                }
                if head.len() > 16 * 1024 {
                    return None;
                }
            }
        }
    }
}

/// 请求头文本 → (请求行, 其余头行;末尾有一个空串)。
fn split_head(head: &str) -> (String, Vec<String>) {
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_string();
    (request_line, lines.map(str::to_string).collect())
}

/// 极简 HTTP 正向代理:认明文 http 的绝对形式请求行(`POST http://host/path`),把请求
/// 转给 `allowed` 这一个目标主机并把字节原样回传;其余目标(CONNECT、别的主机)一律
/// 记下后断开——代理因此只可能通向模拟服务,绝不会替被测应用连到外网。每条连接只
/// 服务一个请求:转发时让上游答完即关,客户端连接池就不会把连接复用给别的目标。
/// Grok 的「登录与全部上游请求都走 init 指定的代理」靠它证明。
async fn start_forward_proxy(allowed: String) -> Proxy {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let rec = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut inbound, _)) = listener.accept().await {
            let rec = rec.clone();
            let allowed = allowed.clone();
            tokio::spawn(async move { relay(&mut inbound, &allowed, &rec).await });
        }
    });
    Proxy {
        url: format!("http://127.0.0.1:{port}"),
        seen,
    }
}

async fn relay(inbound: &mut TcpStream, allowed: &str, seen: &Mutex<Vec<String>>) {
    let Some(head) = read_head(inbound).await else {
        return;
    };
    let (request_line, header_lines) = split_head(&head);
    seen.lock().unwrap().push(request_line.clone());
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();
    // 绝对形式里取目标主机与 origin-form 路径;取不到(比如 CONNECT)就断开
    let Some((authority, path)) =
        target
            .strip_prefix("http://")
            .and_then(|rest| match rest.split_once('/') {
                Some((authority, tail)) => Some((authority.to_string(), format!("/{tail}"))),
                None if !rest.is_empty() => Some((rest.to_string(), "/".to_string())),
                None => None,
            })
    else {
        return;
    };
    if authority != allowed {
        return;
    }
    let Ok(mut outbound) = TcpStream::connect(authority.as_str()).await else {
        return;
    };
    let mut forwarded = format!("{method} {path} HTTP/1.1\r\n");
    for line in &header_lines {
        let lower = line.to_ascii_lowercase();
        if line.is_empty()
            || lower.starts_with("connection:")
            || lower.starts_with("proxy-connection:")
        {
            continue;
        }
        forwarded.push_str(line);
        forwarded.push_str("\r\n");
    }
    forwarded.push_str("connection: close\r\n\r\n");
    if outbound.write_all(forwarded.as_bytes()).await.is_err() {
        return;
    }
    let _ = tokio::io::copy_bidirectional(inbound, &mut outbound).await;
}

/// 「不可达」的环境代理:读完请求头记下请求行就断开,什么都不转发。
async fn start_blackhole_proxy() -> Proxy {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let rec = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut inbound, _)) = listener.accept().await {
            let rec = rec.clone();
            tokio::spawn(async move {
                if let Some(head) = read_head(&mut inbound).await {
                    rec.lock().unwrap().push(split_head(&head).0);
                }
                // 函数返回即断开:客户端看到的是连接被对端关闭
            });
        }
    });
    Proxy {
        url: format!("http://127.0.0.1:{port}"),
        seen,
    }
}

// ---------- 被测应用 / 管理面 / 客户端夹具 ----------

/// 拉起被测应用:Grok issuer、Kimi 国内站 OAuth host、MiniMax OAuth 端点根、登录后
/// 首拉根全部指向模拟服务。
async fn spawn_app(mock: &Mock, initial_fetch_base: Option<String>) -> TestApp {
    let fetch_base = initial_fetch_base.unwrap_or_else(|| mock.base.clone());
    TestApp::spawn_with_env(&[
        ("AIKUN_GROK_OAUTH_ISSUER", mock.base.as_str()),
        ("AIKUN_KIMI_OAUTH_HOST", mock.base.as_str()),
        ("AIKUN_MINIMAX_OAUTH_ORIGIN", mock.base.as_str()),
        ("AIKUN_LOGIN_INITIAL_FETCH_BASE", fetch_base.as_str()),
    ])
    .await
}

/// 经管理面建渠道(POST /api/providers,断言 201),返回 id。
async fn create_channel(app: &TestApp, body: Value) -> String {
    let resp = app
        .client()
        .post(format!("{}/api/providers", app.base))
        .bearer_auth(app.admin_token().await)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "建渠道失败: {:?}", resp.text().await);
    resp.json::<Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Grok Build 渠道:api_key 存 refresh token,三种协议全开,两路地址都指向 `base`。
async fn seed_grok(
    app: &TestApp,
    base: &str,
    refresh_token: &str,
    default_protocol: &str,
    models: &[&str],
) -> String {
    create_channel(
        app,
        json!({
            "name": "grok-e2e",
            "channel_kind": "grok-build",
            "api_key": refresh_token,
            "openai_base_url": base,
            "anthropic_base_url": base,
            "models": models,
            "protocols": ["openai", "anthropic", "responses"],
            "default_protocol": default_protocol,
        }),
    )
    .await
}

/// Kimi Code 渠道(国内站):备注带「国内」是区域判定依据——判定成国际站的话 token
/// 端点是写死的 auth.kimi.ai,测试就碰真实上游了。
async fn seed_kimi(app: &TestApp, base: &str, refresh_token: &str) -> String {
    create_channel(
        app,
        json!({
            "name": "kimi-e2e",
            "channel_kind": "kimi-code",
            "api_key": refresh_token,
            "openai_base_url": base,
            "anthropic_base_url": base,
            "models": ["kimi-for-coding"],
            "protocols": ["anthropic", "openai"],
            "default_protocol": "anthropic",
            "note": "[国内] e2e",
            "website_url": "https://www.kimi.com/code",
        }),
    )
    .await
}

/// 管理面 POST(断言 200),返回响应体。
async fn admin_post(app: &TestApp, jwt: &str, path: &str, body: Value) -> Value {
    let resp = app
        .client()
        .post(format!("{}{}", app.base, path))
        .bearer_auth(jwt)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "POST {path}: {:?}", resp.text().await);
    resp.json().await.unwrap()
}

/// `POST /api/providers/{id}/{grok|kimi}/account-info`(断言 200),返回响应体。
async fn account_info(app: &TestApp, pid: &str, app_kind: &str) -> Value {
    let jwt = app.admin_token().await;
    admin_post(
        app,
        &jwt,
        &format!("/api/providers/{pid}/{app_kind}/account-info"),
        json!({}),
    )
    .await
}

/// `POST /api/providers/fetch-models`,返回原始响应(用例自己断言状态码)。
async fn fetch_models(app: &TestApp, jwt: &str, body: Value) -> reqwest::Response {
    app.client()
        .post(format!("{}/api/providers/fetch-models", app.base))
        .bearer_auth(jwt)
        .json(&body)
        .send()
        .await
        .unwrap()
}

/// 把渠道的两路地址都改指 `base`(登录建出的渠道地址是官方常量,要打到模拟服务
/// 只能事后 PATCH)。
async fn point_channel_at(app: &TestApp, jwt: &str, pid: &str, base: &str) {
    let resp = app
        .client()
        .patch(format!("{}/api/providers/{pid}", app.base))
        .bearer_auth(jwt)
        .json(&json!({"openai_base_url": base, "anthropic_base_url": base}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "PATCH 渠道地址到模拟服务: {:?}",
        resp.text().await
    );
}

/// OpenAI 协议客户端的一次对话。
async fn chat_openai(app: &TestApp, api_key: &str, model: &str) -> reqwest::Response {
    app.client()
        .post(format!("{}/v1/chat/completions", app.base))
        .json(&json!({"model": model, "messages": [{"role": "user", "content": "你好"}]}))
        .bearer_auth(api_key)
        .send()
        .await
        .unwrap()
}

/// Anthropic 协议客户端的一次对话(body 由用例给全)。
async fn chat_anthropic(app: &TestApp, api_key: &str, body: Value) -> reqwest::Response {
    app.client()
        .post(format!("{}/v1/messages", app.base))
        .header("anthropic-version", "2023-06-01")
        .json(&body)
        .bearer_auth(api_key)
        .send()
        .await
        .unwrap()
}

/// 等某模型的对话成功日志到 `n` 条(重启后的用例靠条数区分新旧行)。
async fn wait_success_count(app: &TestApp, user_id: &str, model: &str, n: usize) {
    app.wait_admin(
        &format!("/api/logs?user_id={user_id}&limit=200"),
        WAIT,
        |page| {
            page["items"].as_array().is_some_and(|items| {
                items
                    .iter()
                    .filter(|l| l["success"] == json!(true) && l["model"] == json!(model))
                    .count()
                    >= n
            })
        },
    )
    .await;
}

// ---------- 断言夹具 ----------

fn uuid_shaped(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 5
        && [8usize, 4, 4, 4, 12]
            .iter()
            .zip(&parts)
            .all(|(n, p)| p.len() == *n && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Grok 代理必需的恒定头(缺 x-grok-client-version → 426)+ 进程级 agent 标识。
fn assert_grok_identity_headers(req: &Recorded) {
    for (name, want) in [
        ("x-xai-token-auth", "xai-grok-cli"),
        ("x-authenticateresponse", "authenticate-response"),
        ("x-grok-client-version", GROK_CLIENT_VERSION),
        ("x-grok-client-identifier", "grok-shell"),
        ("x-grok-client-mode", "headless"),
        ("user-agent", "grok-shell/1.0.60 (linux; x86_64)"),
    ] {
        assert_eq!(req.header(name).as_deref(), Some(want), "{name}: {req:?}");
    }
    assert!(
        uuid_shaped(&req.header("x-grok-agent-id").unwrap_or_default()),
        "x-grok-agent-id 应为 UUID:{req:?}"
    );
    assert!(
        uuid_shaped(&req.header("x-grok-req-id").unwrap_or_default()),
        "x-grok-req-id 应为 UUID:{req:?}"
    );
}

/// 对话请求在恒定头之外还有的每请求头:model-override 取请求体的 model,会话族由首条
/// user 消息稳定派生(有才发),conv-id 与 session-id 同值。
fn assert_grok_chat_headers(req: &Recorded, model: &str) {
    assert_grok_identity_headers(req);
    assert_eq!(req.header("x-grok-model-override").as_deref(), Some(model));
    let session = req.header("x-grok-session-id").unwrap_or_default();
    assert!(uuid_shaped(&session), "x-grok-session-id 应为 UUID:{req:?}");
    assert_eq!(
        req.header("x-grok-conv-id").as_deref(),
        Some(session.as_str())
    );
}

/// Kimi 的诚实身份头:网关自己的 UA / 平台 / 版本 / 设备标识,不伪装官方客户端。
fn assert_kimi_identity_headers(req: &Recorded) {
    let version = env!("CARGO_PKG_VERSION");
    assert_eq!(
        req.header("user-agent").as_deref(),
        Some(format!("aikun/{version}").as_str()),
        "{req:?}"
    );
    assert_eq!(req.header("x-msh-platform").as_deref(), Some("aikun"));
    assert_eq!(req.header("x-msh-version").as_deref(), Some(version));
    assert!(
        uuid_shaped(&req.header("x-msh-device-id").unwrap_or_default()),
        "x-msh-device-id 应为 UUID:{req:?}"
    );
    // 一期明确不发的头;鉴权也不走 x-api-key
    for absent in [
        "x-msh-session-id",
        "x-msh-trace-id",
        "x-msh-agent-mode",
        "x-api-key",
    ] {
        assert!(req.header(absent).is_none(), "{absent} 不应出现:{req:?}");
    }
    assert!(
        req.headers
            .iter()
            .all(|(_, v)| !v.contains("kimi-code-cli")),
        "不伪装官方客户端:{req:?}"
    );
}

/// refresh token 只允许出现在 token 端点的表单体里:任何请求的任何头、其它请求的体
/// 里都不出现。
fn assert_refresh_token_stays_on_token_endpoint(requests: &[Recorded], tokens: &[&str]) {
    for r in requests {
        for (name, value) in &r.headers {
            for t in tokens {
                assert!(
                    !value.contains(t),
                    "{} {} 的头 {name} 里出现了 refresh token {t}",
                    r.method,
                    r.target
                );
            }
        }
        if !r.is_token_endpoint() {
            for t in tokens {
                assert!(
                    !r.body.contains(t),
                    "{} {} 的请求体里出现了 refresh token {t}",
                    r.method,
                    r.target
                );
            }
        }
    }
}

// ---------- Grok Build ----------

/// G1:渠道 api_key=refresh-0 → 网关换发 → 上游收到 `Authorization: Bearer access-1` 与
/// 全部必需头,任何头里都不出现 refresh token;轮换出的 refresh-1 落库——重启应用
/// (access token 缓存随进程消失)后,下一次换发用的就是 refresh-1。
#[tokio::test]
async fn g1_grok_exchange_rotates_refresh_token_and_survives_restart() {
    let mock = Mock::start().await;
    let mut app = spawn_app(&mock, None).await;
    let user = app.seed_user_funded().await;
    let base = format!("{}/v1", mock.base);
    seed_grok(&app, &base, "refresh-0", "openai", &["grok-4.6"]).await;

    let resp = chat_openai(&app, &user.api_key, "grok-4.6").await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "OK");
    wait_success_log(&app, &user.id, WAIT).await;

    // 上游收到:access token 做 Bearer + 代理必需头 + 每请求头族
    let sent = mock.to("/v1/chat/completions");
    assert_eq!(sent.len(), 1, "对话只打了一次:{sent:?}");
    assert_eq!(sent[0].method, "POST");
    assert_eq!(sent[0].target, "/v1/chat/completions");
    assert_eq!(
        sent[0].header("authorization").as_deref(),
        Some("Bearer access-1")
    );
    assert_grok_chat_headers(&sent[0], "grok-4.6");
    let session_before = sent[0].header("x-grok-session-id").unwrap();
    assert_eq!(sent[0].json()["messages"][0]["content"], "你好");

    // token 端点:refresh-0 换出 access-1,带 Grok 的客户端标识头
    let exchanges = mock.refresh_exchanges();
    assert_eq!(exchanges.len(), 1, "首次换发一次:{exchanges:?}");
    assert_eq!(exchanges[0].path, "/oauth2/token");
    assert_eq!(
        exchanges[0].form("grant_type").as_deref(),
        Some("refresh_token")
    );
    assert_eq!(
        exchanges[0].form("refresh_token").as_deref(),
        Some("refresh-0")
    );
    assert_eq!(
        exchanges[0].form("client_id").as_deref(),
        Some(GROK_CLIENT_ID)
    );
    assert_eq!(
        exchanges[0].header("x-grok-client-version").as_deref(),
        Some(GROK_CLIENT_VERSION)
    );
    assert_eq!(
        exchanges[0].header("x-grok-client-surface").as_deref(),
        Some("ui")
    );

    // refresh token 只出现在 token 端点的表单体里;客户端响应里什么 token 都没有
    assert_refresh_token_stays_on_token_endpoint(&mock.requests(), &["refresh-0", "refresh-1"]);
    let raw = body.to_string();
    for token in ["refresh-0", "refresh-1", "access-1"] {
        assert!(!raw.contains(token), "客户端响应里出现了 {token}:{raw}");
    }

    // 重启:库里的 key 已是轮换后的 refresh-1,缓存已清空——之后每一次换发(启动
    // 健康探测或这条对话触发的)都只能拿 refresh-1 去换,换出的是 access-2。
    let mark = mock.request_count();
    app.restart().await;
    let resp = chat_openai(&app, &user.api_key, "grok-4.6").await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    assert_eq!(
        resp.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
        "OK"
    );
    wait_success_count(&app, &user.id, "grok-4.6", 2).await;

    let after = mock.since(mark);
    let sent = to_in(&after, "/v1/chat/completions");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(
        sent[0].header("authorization").as_deref(),
        Some("Bearer access-2"),
        "access-2 只能由 refresh-1 换出"
    );
    assert_grok_chat_headers(&sent[0], "grok-4.6");
    assert_eq!(
        sent[0].header("x-grok-session-id"),
        Some(session_before),
        "同一会话的 session id 跨重启恒定(由渠道 id + 首条 user 消息派生,不存状态)"
    );
    let exchanges = refresh_exchanges_in(&after);
    assert!(
        !exchanges.is_empty(),
        "重启后缓存为空,至少换发一次:{exchanges:?}"
    );
    assert!(
        exchanges
            .iter()
            .all(|e| e.form("refresh_token").as_deref() == Some("refresh-1")),
        "重启后的换发都必须用落库的 refresh-1:{exchanges:?}"
    );
    assert_refresh_token_stays_on_token_endpoint(&after, &["refresh-0", "refresh-1", "refresh-2"]);
}

/// G2:上游首次回 401 → 网关丢弃缓存强制换发并重发一次 → 成功;token 端点恰好被调用
/// 两次(首次换发 refresh-0 → access-1,强制换发用轮换后的 refresh-1 → access-2);被
/// 拦下的首次 401 不计健康。
#[tokio::test]
async fn g2_upstream_401_forces_refresh_and_resends_once() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let user = app.seed_user_funded().await;
    let base = format!("{}/v1", mock.base);
    let pid = seed_grok(&app, &base, "refresh-0", "openai", &["grok-4.6"]).await;
    mock.on(
        "/v1/chat/completions",
        vec![
            Step::once(
                401,
                json!({"error": {"message": "access token revoked early", "type": "authentication_error"}}),
            ),
            Step::once(200, openai_completion("OK-after-refresh")),
        ],
    );

    let resp = chat_openai(&app, &user.api_key, "grok-4.6").await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "OK-after-refresh");

    // 上游收到两次:第一次 access-1 被 401,换发后的 access-2 成功;重发不改装载与会话
    let sent = mock.to("/v1/chat/completions");
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert_eq!(
        sent[0].header("authorization").as_deref(),
        Some("Bearer access-1")
    );
    assert_eq!(
        sent[1].header("authorization").as_deref(),
        Some("Bearer access-2")
    );
    assert_eq!(sent[0].body, sent[1].body, "重发的是同一份请求体");
    assert_eq!(
        sent[0].header("x-grok-session-id"),
        sent[1].header("x-grok-session-id")
    );
    assert_grok_chat_headers(&sent[1], "grok-4.6");

    // token 端点恰好两次
    let exchanges = mock.refresh_exchanges();
    assert_eq!(exchanges.len(), 2, "{exchanges:?}");
    let presented: Vec<Option<String>> =
        exchanges.iter().map(|e| e.form("refresh_token")).collect();
    assert_eq!(
        presented,
        [Some("refresh-0".to_string()), Some("refresh-1".to_string())]
    );

    // 被拦下的首次 401 不进失败分支、不计健康:渠道仍启用,日志只有一条成功行
    wait_success_log(&app, &user.id, WAIT).await;
    let rows: Vec<Value> = app
        .logs(&user.id)
        .await
        .into_iter()
        .filter(|l| l["model"] == json!("grok-4.6"))
        .collect();
    assert_eq!(rows.len(), 1, "只应有一条成功日志:{rows:?}");
    assert_eq!(rows[0]["success"], json!(true));
    assert_eq!(rows[0]["status_code"], 200);
    let p = app.provider(&pid).await;
    assert_eq!(p["is_active"], json!(true), "{p}");
    assert!(p["disabled_reason"].as_str().unwrap_or("").is_empty());
    assert_refresh_token_stays_on_token_endpoint(&mock.requests(), &["refresh-0", "refresh-1"]);
}

/// G3:token 端点回 invalid_grant(凭证作废)→ 渠道被自动禁用,disabled_reason 提示重新
/// 在线登录;失败日志是 401 形态。客户端拿到的是掩码后的通用 502——网关对上游
/// 401/403 一律掩码,绝不向终端用户泄露渠道凭证失败(error.rs::into_response)。
#[tokio::test]
async fn g3_invalid_grant_disables_channel_and_asks_for_relogin() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let user = app.seed_user_funded().await;
    let base = format!("{}/v1", mock.base);
    let pid = seed_grok(&app, &base, "refresh-0", "openai", &["grok-4.6"]).await;
    mock.on(
        "/oauth2/token",
        vec![Step::always(
            400,
            json!({"error": "invalid_grant", "error_description": "refresh token rotated elsewhere"}),
        )],
    );

    let resp = chat_openai(&app, &user.api_key, "grok-4.6").await;
    assert_eq!(resp.status(), 502, "{:?}", resp.text().await);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["type"], "upstream_error");
    assert_eq!(body["error"]["message"], "All upstream providers failed");
    let raw = body.to_string();
    assert!(
        !raw.contains("refresh-0") && !raw.contains("rotated elsewhere"),
        "客户端响应不得带出凭证细节:{raw}"
    );

    // 换发就失败了:对话上游一次都没被打到;token 端点收到的是 refresh-0
    assert!(
        mock.to("/v1/chat/completions").is_empty(),
        "没有 access token 就不该打对话上游"
    );
    let exchanges = mock.refresh_exchanges();
    assert!(!exchanges.is_empty());
    assert!(
        exchanges
            .iter()
            .all(|e| e.form("refresh_token").as_deref() == Some("refresh-0")),
        "{exchanges:?}"
    );
    assert_refresh_token_stays_on_token_endpoint(&mock.requests(), &["refresh-0"]);

    // 渠道被自动禁用,原因写明重新在线登录。(不断言 health_status:同一请求的几次
    // 重试各落一条失败记录,selector 的 EMA 写把 401 按「客户端 4xx」记成 healthy,
    // 与禁用写并发时可能盖掉 unhealthy——既有的通用路径问题,与渠道类型无关。)
    let p = app
        .wait_admin(&format!("/api/providers/{pid}"), WAIT_ADMIN, |p| {
            p["is_active"] == json!(false)
        })
        .await;
    let reason = p["disabled_reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("重新在线登录"),
        "禁用原因应提示重新在线登录:{p}"
    );

    // 失败日志:状态码 401、文案写明需要重新登录、不含任何 token
    let page = app
        .wait_admin(
            &format!("/api/logs?user_id={}&limit=200", user.id),
            WAIT_ADMIN,
            |page| {
                page["items"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|l| l["status_code"] == json!(401)))
            },
        )
        .await;
    let row = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["status_code"] == json!(401))
        .expect("401 日志行");
    let message = row["error_message"].as_str().unwrap_or_default();
    assert!(message.contains(RELOGIN_HINT), "{row}");
    assert!(!message.contains("refresh-0"), "日志不得出现 token:{row}");
    assert_eq!(row["success"], json!(false));
    assert!(
        page["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|l| l["success"] != json!(true)),
        "不该有成功日志:{page}"
    );
}

/// G4:Anthropic 协议客户端 → 上游 `/v1/messages`,只有 Bearer 鉴权(不发 x-api-key、
/// 不带 anthropic-version)。上游协议取渠道默认协议,所以这条渠道默认协议设为
/// anthropic。
#[tokio::test]
async fn g4_anthropic_client_reaches_messages_with_bearer_only() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let user = app.seed_user_funded().await;
    let base = format!("{}/v1", mock.base);
    seed_grok(&app, &base, "refresh-0", "anthropic", &["grok-4.6"]).await;

    let resp = chat_anthropic(
        &app,
        &user.api_key,
        json!({"model": "grok-4.6", "max_tokens": 64, "messages": [{"role": "user", "content": "你好"}]}),
    )
    .await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["type"], "message");
    assert_eq!(body["content"][0]["text"], "OK");

    let sent = mock.to("/v1/messages");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].target, "/v1/messages", "Anthropic 端点不带 query");
    assert_eq!(
        sent[0].header("authorization").as_deref(),
        Some("Bearer access-1")
    );
    for absent in ["x-api-key", "anthropic-version"] {
        assert!(
            sent[0].header(absent).is_none(),
            "{absent} 不应出现:{sent:?}"
        );
    }
    assert_grok_chat_headers(&sent[0], "grok-4.6");
    // Anthropic → Anthropic 不转换:请求体原样到达
    let sent_body = sent[0].json();
    assert_eq!(sent_body["messages"][0]["content"], "你好");
    assert_eq!(sent_body["max_tokens"], 64);
    assert_refresh_token_stays_on_token_endpoint(&mock.requests(), &["refresh-0", "refresh-1"]);
}

/// G5:在线登录。init 返回授权链接与用户码,代理地址随 init 请求传入并落在渠道行上;
/// poll 先 pending 后 ready;建出的渠道 kind / 协议 / 地址正确,api_key 是登录拿到的
/// refresh token。登录流量(设备码、轮询、首拉模型)全部经过 init 指定的代理。
#[tokio::test]
async fn g5_device_login_creates_channel_and_honors_init_proxy() {
    let mock = Mock::start().await;
    // 代理只放行到模拟服务:被测应用就算想经它连别处也连不出去
    let proxy = start_forward_proxy(mock.base.trim_start_matches("http://").to_string()).await;
    // 首拉模型目录默认打官方根(渠道地址常量),把根改指模拟服务的 /v1 布局
    let app = spawn_app(&mock, Some(format!("{}/v1", mock.base))).await;
    let jwt = app.admin_token().await;

    mock.on(
        "/oauth2/token",
        vec![
            Step::once(400, json!({"error": "authorization_pending"})),
            Step::once(
                200,
                json!({
                    "access_token": unsigned_jwt(&json!({"sub": "u-1", "email": "zoe@x.ai"})),
                    "refresh_token": "refresh-7",
                    "expires_in": 3600,
                    "token_type": "Bearer",
                    "id_token": unsigned_jwt(&json!({"sub": "u-1", "email": "zoe@x.ai"}))
                }),
            ),
        ],
    );
    mock.on(
        "/v1/models",
        vec![Step::always(
            200,
            json!({"data": [{"id": "grok-4.6"}, {"id": "grok-4.20", "hidden": true}, {"model": "grok-4.3"}]}),
        )],
    );

    // init:authorize_url(上游没给 complete 链接 → user_code 拼进 verification_uri)
    let init = admin_post(
        &app,
        &jwt,
        "/api/providers/grok/login-init",
        json!({"proxy_url": &proxy.url}),
    )
    .await;
    assert_eq!(
        init["authorize_url"],
        "https://accounts.x.ai/device?user_code=ABCD-EFGH"
    );
    assert_eq!(init["user_code"], "ABCD-EFGH");
    assert_eq!(init["expires_in"], 900);
    assert_eq!(init["interval"], 4);
    let flow_id = init["flow_id"].as_str().unwrap().to_string();
    assert!(!flow_id.is_empty());

    // 设备码请求:表单与客户端标识头符合官方口径
    let device = mock.to("/oauth2/device/code");
    assert_eq!(device.len(), 1);
    assert_eq!(device[0].form("client_id").as_deref(), Some(GROK_CLIENT_ID));
    assert!(
        device[0].form("scope").unwrap().contains("offline_access"),
        "scope 须含 offline_access 才拿得到 refresh token"
    );
    assert_eq!(device[0].form("referrer").as_deref(), Some("grok-build"));
    assert_eq!(
        device[0].header("x-grok-client-version").as_deref(),
        Some(GROK_CLIENT_VERSION)
    );
    assert_eq!(
        device[0].header("x-grok-client-surface").as_deref(),
        Some("ui")
    );

    // poll:先 pending
    let pending = admin_post(
        &app,
        &jwt,
        "/api/providers/grok/login-poll",
        json!({"flow_id": &flow_id}),
    )
    .await;
    assert_eq!(pending, json!({"status": "pending", "interval": 4}));

    // poll:授权完成 → 建渠道
    let ready = admin_post(
        &app,
        &jwt,
        "/api/providers/grok/login-poll",
        json!({"flow_id": &flow_id}),
    )
    .await;
    assert_eq!(ready["status"], "ready", "{ready}");
    assert_eq!(ready["name"], "grok-zoe", "名称取 id_token 的邮箱前缀");
    let pid = ready["provider_id"].as_str().unwrap().to_string();

    // 两次轮询的表单;建渠道前没有拿 refresh token 换发过(换发会把还没落库的
    // refresh token 轮换掉)
    let polls = mock.to("/oauth2/token");
    assert_eq!(polls.len(), 2);
    for p in &polls {
        assert_eq!(p.form("grant_type").as_deref(), Some(DEVICE_GRANT));
        assert_eq!(p.form("device_code").as_deref(), Some("ET_dc_grok"));
        assert_eq!(p.form("client_id").as_deref(), Some(GROK_CLIENT_ID));
        assert_eq!(p.header("x-grok-client-surface").as_deref(), Some("ui"));
    }
    assert!(
        mock.refresh_exchanges().is_empty(),
        "建渠道前不换发:{:?}",
        mock.requests()
    );

    // 渠道行字段
    let row = app.provider(&pid).await;
    assert_eq!(row["channel_kind"], "grok-build");
    assert_eq!(row["proxy_url"], proxy.url, "代理取自 init 请求");
    assert_eq!(row["openai_base_url"], "https://cli-chat-proxy.grok.com/v1");
    assert_eq!(
        row["anthropic_base_url"],
        "https://cli-chat-proxy.grok.com/v1"
    );
    assert_eq!(
        row["protocols"],
        json!(["openai", "anthropic", "responses"])
    );
    assert_eq!(row["default_protocol"], "openai");
    assert_eq!(row["website_url"], "https://grok.com");
    assert_eq!(row["note"], "");
    assert!(row.get("api_key").is_none(), "api_key 永不出参:{row}");
    assert_eq!(
        row["models"],
        json!(["grok-4.6", "grok-4.3"]),
        "登录后首拉模型目录写回(hidden 的跳过、id 依次回退 model):{row}"
    );

    // 登录流量(设备码、两次轮询、首拉模型)全部经过 init 指定的代理,目标都是模拟服务
    let seen = proxy.seen();
    for path in ["/oauth2/device/code", "/oauth2/token", "/v1/models"] {
        assert!(
            seen.iter().any(|line| line.contains(path)),
            "代理应看到 {path}:{seen:?}"
        );
    }
    assert!(
        seen.iter().all(|line| line.contains(&mock.base)),
        "代理见到的绝对形式目标都应是模拟服务:{seen:?}"
    );

    // key = 登录拿到的 refresh token:把地址切到模拟服务后拉账号信息,token 端点收到
    // 的是 refresh-7;渠道的上游请求同样走它的代理
    point_channel_at(&app, &jwt, &pid, &format!("{}/v1", mock.base)).await;
    let info = account_info(&app, &pid, "grok").await;
    assert_eq!(info["identity"]["email"], "zoe@x.ai");
    let exchanges = mock.refresh_exchanges();
    assert_eq!(exchanges.len(), 1, "{exchanges:?}");
    assert_eq!(
        exchanges[0].form("refresh_token").as_deref(),
        Some("refresh-7")
    );
    let seen = proxy.seen();
    for path in ["/oauth2/token", "/v1/user", "/v1/billing"] {
        assert!(
            seen.iter().any(|line| line.contains(path)),
            "渠道流量应走代理,应看到 {path}:{seen:?}"
        );
    }
    assert_refresh_token_stays_on_token_endpoint(&mock.requests(), &["refresh-7", "refresh-8"]);
}

/// G6:账号信息返回三节(identity / subscription 出自同一个 /user、billing、models),
/// 模型写回渠道;某一节失败只影响自己那一节。
#[tokio::test]
async fn g6_account_info_returns_three_sections_and_writes_models_back() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let base = format!("{}/v1", mock.base);
    let pid = seed_grok(&app, &base, "refresh-0", "openai", &["grok-stale"]).await;

    let info = account_info(&app, &pid, "grok").await;
    assert_eq!(info["revoked"], json!(false), "{info}");
    assert_eq!(
        info["identity"],
        json!({"email": "zoe@x.ai", "user_id": "u-1", "tier": "supergrok_heavy"})
    );
    assert_eq!(info["subscription"], grok_user(), "订阅节是上游原文");
    assert_eq!(info["billing"]["plan_name"], "SuperGrok Heavy");
    assert_eq!(info["billing"]["usage_percent"], 42.5);
    assert_eq!(info["billing"]["period_end"], "2026-07-15T00:00:00+00:00");
    assert_eq!(info["billing"]["raw"], grok_billing(), "billing 附上游原文");
    assert_eq!(info["models"], json!(GROK_MODELS));
    for absent in [
        "identity_error",
        "subscription_error",
        "billing_error",
        "models_error",
    ] {
        assert!(info.get(absent).is_none(), "{absent} 不应出现:{info}");
    }

    // 三个接口各带 access token、查询串符合官方口径、refresh token 不出现。/models
    // 可能多一条启动健康探测(首轮探测与建渠道有调度竞态),只断言每一条的形态。
    let user = mock.to("/v1/user");
    let billing = mock.to("/v1/billing");
    let models = mock.to("/v1/models");
    assert_eq!(user.len(), 1);
    assert_eq!(user[0].target, "/v1/user?include=subscription");
    assert_eq!(billing.len(), 1);
    assert_eq!(billing[0].target, "/v1/billing?format=credits");
    assert!(!models.is_empty(), "账号信息应拉一次模型目录");
    let mut account_requests = vec![&user[0], &billing[0]];
    account_requests.extend(models.iter());
    for r in account_requests {
        assert_eq!(r.method, "GET");
        assert_eq!(
            r.header("authorization").as_deref(),
            Some("Bearer access-1")
        );
        assert_grok_identity_headers(r);
    }
    assert_refresh_token_stays_on_token_endpoint(&mock.requests(), &["refresh-0", "refresh-1"]);

    // 模型写回渠道
    let p = app.provider(&pid).await;
    assert_eq!(p["models"], json!(GROK_MODELS), "{p}");

    // 某一节失败只影响自己那一节
    mock.on(
        "/v1/billing",
        vec![Step::always(
            500,
            json!({"error": {"message": "billing backend down"}}),
        )],
    );
    let info = account_info(&app, &pid, "grok").await;
    assert!(info.get("billing").is_none(), "{info}");
    let err = info["billing_error"].as_str().unwrap_or_default();
    assert!(err.contains("500"), "billing_error 应带上游状态:{info}");
    assert_eq!(info["identity"]["email"], "zoe@x.ai");
    assert_eq!(info["models"], json!(GROK_MODELS));
    // 两次调用只换发一次:第二次命中缓存
    assert_eq!(mock.refresh_exchanges().len(), 1);
}

/// G7:拉模型。新建态(粘贴的 refresh token、无 provider_id)**不换发**——换发会在渠道
/// 落库之前把粘贴的 token 轮换掉——直接给适配器的兜底目录,不打上游、不落库;带
/// provider_id 且 key 留空的编辑态按渠道换 access token,真打上游目录。
#[tokio::test]
async fn g7_fetch_models_new_state_never_exchanges_and_edit_state_pulls_live() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let jwt = app.admin_token().await;
    let base = format!("{}/v1", mock.base);
    let defaults: Vec<&str> = aikun_channels::adapters::grok_build::DEFAULT_MODELS.to_vec();
    assert!(!defaults.is_empty(), "兜底目录不应为空");

    // 新建态:不换发、不打上游、不落库
    let resp = fetch_models(
        &app,
        &jwt,
        json!({"base_url": &base, "api_key": "refresh-0", "protocol": "openai", "channel_kind": "grok-build"}),
    )
    .await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["models"], json!(defaults));
    assert!(
        mock.requests().is_empty(),
        "新建态既不换发也不打上游:{:?}",
        mock.requests()
    );
    let list = app.admin_get("/api/providers?limit=50").await;
    assert_eq!(list["total"], 0, "不落库:{list}");

    // 编辑态(provider_id + key 留空):换 access token,真打上游目录
    let pid = seed_grok(&app, &base, "refresh-0", "openai", &["grok-4.6"]).await;
    mock.on(
        "/v1/models",
        vec![Step::always(
            200,
            json!({"data": [{"id": "grok-live-1"}, {"model": "grok-live-2"}]}),
        )],
    );
    let resp = fetch_models(
        &app,
        &jwt,
        json!({"base_url": &base, "api_key": "", "protocol": "openai", "provider_id": &pid, "channel_kind": "grok-build"}),
    )
    .await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["models"], json!(["grok-live-1", "grok-live-2"]));
    let exchanges = mock.refresh_exchanges();
    assert_eq!(exchanges.len(), 1, "{exchanges:?}");
    // 粘贴的 refresh-0 没被前面的新建态请求烧掉:这里拿它换到了 access-1
    assert_eq!(
        exchanges[0].form("refresh_token").as_deref(),
        Some("refresh-0")
    );
    // (目录请求可能另有一条启动健康探测,只断言每一条的形态)
    let models = mock.to("/v1/models");
    assert!(!models.is_empty(), "编辑态应真打上游目录");
    for r in &models {
        assert_eq!(
            r.header("authorization").as_deref(),
            Some("Bearer access-1")
        );
        assert_grok_identity_headers(r);
    }

    // 编辑态里新填的 key 不是库里的当前值:同样不换发(轮换出的新值要么被丢弃、要么
    // 随后被表单里的旧 key 覆盖),只给兜底目录。先等模拟服务安静:启动健康探测与建
    // 渠道有调度竞态,在途的探测会让「这次调用没有产生任何请求」的计数误报。
    let before = settle(&mock).await;
    let resp = fetch_models(
        &app,
        &jwt,
        json!({"base_url": &base, "api_key": "refresh-typed-in-form", "protocol": "openai", "provider_id": &pid, "channel_kind": "grok-build"}),
    )
    .await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["models"], json!(defaults));
    assert_eq!(settle(&mock).await, before, "新填的 key 既不换发也不打上游");
    assert!(
        mock.requests()
            .iter()
            .all(|r| !r.body.contains("refresh-typed-in-form")),
        "表单里新填的 key 不该被发给任何人"
    );
}

/// 等模拟服务安静下来(请求数连续 400ms 不变),返回此时的请求数。
async fn settle(mock: &Mock) -> usize {
    let mut last = mock.request_count();
    let mut calm_rounds = 0;
    while calm_rounds < 4 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let now = mock.request_count();
        if now == last {
            calm_rounds += 1;
        } else {
            calm_rounds = 0;
            last = now;
        }
    }
    last
}

/// 健康探测(管理面「连通性测试」与后台健康循环走同一条探测路径)对凭证托管渠道:
/// 先把行内的 refresh token 换成 access token 再探 /models;token 端点 invalid_grant 时
/// 直接判不健康(与请求路径「401 立即禁用」口径一致),不打上游、也不改启用状态。
#[tokio::test]
async fn oauth_health_probe_exchanges_token_and_judges_revoked() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let jwt = app.admin_token().await;
    let base = format!("{}/v1", mock.base);
    let pid = seed_grok(&app, &base, "refresh-0", "openai", &["grok-4.6"]).await;

    // 探测:Bearer 是换来的 access token,不是行内的 refresh token
    let r = app
        .client()
        .post(format!("{}/api/providers/{pid}/tests", app.base))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{:?}", r.text().await);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["status"], "healthy", "{body}");
    assert_eq!(body["provider_id"], pid);
    let probes = mock.to("/v1/models");
    assert_eq!(probes.len(), 1, "{probes:?}");
    assert_eq!(
        probes[0].header("authorization").as_deref(),
        Some("Bearer access-1")
    );
    assert_grok_identity_headers(&probes[0]);
    assert_eq!(mock.refresh_exchanges().len(), 1);
    assert_refresh_token_stays_on_token_endpoint(&mock.requests(), &["refresh-0", "refresh-1"]);

    // 凭证作废:换发失败直接判不健康,不打上游;探测本身不禁用渠道
    mock.on(
        "/oauth2/token",
        vec![Step::always(400, json!({"error": "invalid_grant"}))],
    );
    let revoked = seed_grok(&app, &base, "refresh-9", "openai", &["grok-4.6"]).await;
    let r = app
        .client()
        .post(format!("{}/api/providers/{revoked}/tests", app.base))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{:?}", r.text().await);
    assert_eq!(r.json::<Value>().await.unwrap()["status"], "down");
    assert_eq!(mock.to("/v1/models").len(), 1, "凭证作废时不打上游");
    let p = app.provider(&revoked).await;
    assert_eq!(p["health_status"], "down", "{p}");
    assert_eq!(p["is_active"], json!(true), "探测不禁用渠道:{p}");
}

// ---------- Kimi Code ----------

/// K1:同 G1,断言 Kimi 的头。OpenAI 协议客户端 → Kimi 默认协议 anthropic:上游
/// `/coding/v1/messages?beta=true`,诚实 UA / X-Msh-Platform;token 端点是配置里的国内站
/// 模拟服务;重启后下一次换发用的是落库的 refresh-1。
#[tokio::test]
async fn k1_kimi_exchange_sends_honest_identity_headers() {
    let mock = Mock::start().await;
    let mut app = spawn_app(&mock, None).await;
    let user = app.seed_user_funded().await;
    let base = format!("{}/coding/v1", mock.base);
    seed_kimi(&app, &base, "refresh-0").await;

    let resp = chat_openai(&app, &user.api_key, "kimi-for-coding").await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "OK");
    wait_success_log(&app, &user.id, WAIT).await;

    let sent = mock.to("/coding/v1/messages");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].target, "/coding/v1/messages?beta=true");
    assert_eq!(
        sent[0].header("authorization").as_deref(),
        Some("Bearer access-1")
    );
    assert_eq!(
        sent[0].header("anthropic-version").as_deref(),
        Some("2023-06-01")
    );
    assert_kimi_identity_headers(&sent[0]);
    let device_before = sent[0].header("x-msh-device-id").unwrap();
    // OpenAI 请求已转成 Anthropic 形态(content 变成文本块数组)
    assert_eq!(sent[0].json()["messages"][0]["content"][0]["text"], "你好");

    // token 端点:国内站的(配置指到模拟服务),同样带诚实身份头
    let exchanges = mock.refresh_exchanges();
    assert_eq!(exchanges.len(), 1, "{exchanges:?}");
    assert_eq!(exchanges[0].path, "/api/oauth/token");
    assert_eq!(
        exchanges[0].form("grant_type").as_deref(),
        Some("refresh_token")
    );
    assert_eq!(
        exchanges[0].form("refresh_token").as_deref(),
        Some("refresh-0")
    );
    assert_eq!(
        exchanges[0].form("client_id").as_deref(),
        Some(KIMI_CLIENT_ID)
    );
    assert_kimi_identity_headers(&exchanges[0]);
    assert_refresh_token_stays_on_token_endpoint(&mock.requests(), &["refresh-0", "refresh-1"]);
    let raw = body.to_string();
    for token in ["refresh-0", "refresh-1", "access-1"] {
        assert!(!raw.contains(token), "客户端响应里出现了 {token}:{raw}");
    }

    // 重启后同 G1:缓存清空,下一次换发用的是落库的 refresh-1
    let mark = mock.request_count();
    app.restart().await;
    let resp = chat_openai(&app, &user.api_key, "kimi-for-coding").await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    wait_success_count(&app, &user.id, "kimi-for-coding", 2).await;

    let after = mock.since(mark);
    let sent = to_in(&after, "/coding/v1/messages");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(
        sent[0].header("authorization").as_deref(),
        Some("Bearer access-2"),
        "access-2 只能由 refresh-1 换出"
    );
    assert_eq!(sent[0].target, "/coding/v1/messages?beta=true");
    assert_kimi_identity_headers(&sent[0]);
    assert_eq!(
        sent[0].header("x-msh-device-id"),
        Some(device_before),
        "设备标识由渠道 id 稳定派生,跨重启恒定"
    );
    let exchanges = refresh_exchanges_in(&after);
    assert!(!exchanges.is_empty(), "{exchanges:?}");
    assert!(
        exchanges
            .iter()
            .all(|e| e.form("refresh_token").as_deref() == Some("refresh-1")),
        "重启后的换发都必须用落库的 refresh-1:{exchanges:?}"
    );
    assert_refresh_token_stays_on_token_endpoint(&after, &["refresh-0", "refresh-1", "refresh-2"]);
}

/// K2:`/usages` 新旧两种上游形态 → `account-info.usage` 的四个窗口;新版附带的钱包
/// 摘要一并解析,旧版没有钱包不算失败;模型写回渠道。
#[tokio::test]
async fn k2_usages_new_and_legacy_shapes_map_to_usage() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let base = format!("{}/coding/v1", mock.base);
    let pid = seed_kimi(&app, &base, "refresh-0").await;
    mock.on(
        "/coding/v1/usages",
        vec![
            Step::once(200, kimi_usages()),
            Step::once(
                200,
                json!({"limits": [
                    {"window": {"duration": 300, "timeUnit": "MINUTE"},
                     "detail": {"limit": 1000, "remaining": 750, "resetTime": "2026-12-03T05:00:00Z"}},
                    {"window": {"duration": 7, "timeUnit": "DAY"},
                     "detail": {"limit": 2000, "remaining": 1000, "resetTime": "2026-12-08T05:00:00Z"}},
                    {"window": {"duration": 30, "timeUnit": "DAY"},
                     "detail": {"limit": 8000, "remaining": 4000, "resetTime": "2027-01-01T00:00:00Z"}}
                ]}),
            ),
        ],
    );

    // 新形态:usages.* 直给 used_ratio(数字或数字串),钱包按定点金额换算
    let info = account_info(&app, &pid, "kimi").await;
    assert_eq!(info["revoked"], json!(false), "{info}");
    assert_eq!(
        info["usage"],
        json!({
            "limit_5h": {"used_ratio": 0.42, "reset_time": "2026-12-02T21:00:00Z"},
            "limit_7d": {"used_ratio": 0.11, "reset_time": "2026-12-08T21:00:00Z"},
            "limit_month_total": {"used_ratio": 0.05, "reset_time": "2027-01-01T00:00:00Z"},
            "limit_month_code": {"used_ratio": 0.07, "reset_time": null}
        })
    );
    assert_eq!(info["wallet"]["balance"], json!(0.08), "{info}");
    assert_eq!(info["wallet"]["monthly_used"], json!(12.0));
    assert_eq!(info["wallet"]["monthly_limit"], json!(50.0));
    assert_eq!(info["wallet"]["currency"], "USD");
    assert_eq!(
        info["identity"],
        json!({
            "user_id": "u-9", "nickname": "月牙", "region": "cn", "level_name": "Boost",
            "email": "yue@kimi.com", "phone": null
        })
    );

    // 旧形态:limits[].detail 由 limit / remaining 推算比例,按时长提示落窗
    let info = account_info(&app, &pid, "kimi").await;
    assert_eq!(
        info["usage"],
        json!({
            "limit_5h": {"used_ratio": 0.25, "reset_time": "2026-12-03T05:00:00Z"},
            "limit_7d": {"used_ratio": 0.5, "reset_time": "2026-12-08T05:00:00Z"},
            "limit_month_total": {"used_ratio": 0.5, "reset_time": "2027-01-01T00:00:00Z"}
        })
    );
    assert!(info["wallet"].is_null(), "旧形态没有钱包,不算失败:{info}");

    // 两次调用只换发一次(第二次命中缓存);三个接口都带 access token
    assert_eq!(mock.refresh_exchanges().len(), 1);
    let usages = mock.to("/coding/v1/usages");
    let me = mock.to("/coding/v1/me");
    assert_eq!(usages.len(), 2);
    assert_eq!(me.len(), 2);
    for r in [&usages[0], &usages[1], &me[0], &me[1]] {
        assert_eq!(
            r.header("authorization").as_deref(),
            Some("Bearer access-1")
        );
        assert_kimi_identity_headers(r);
    }
    assert_refresh_token_stays_on_token_endpoint(&mock.requests(), &["refresh-0", "refresh-1"]);

    // 模型写回渠道
    let p = app.provider(&pid).await;
    assert_eq!(p["models"], json!(KIMI_MODELS), "{p}");
}

/// K3:国内站在线登录 → 渠道备注带 `[国内]`、地址是官方的 `api.kimi.com/coding/v1`、
/// 无代理;名称取 /me 的昵称;首拉模型写回;api_key 是登录拿到的 refresh token。
#[tokio::test]
async fn k3_cn_device_login_creates_direct_channel() {
    let mock = Mock::start().await;
    // 渠道地址是官方常量(强制直连,拦不住),首拉(昵称 + 目录)只能靠配置改指模拟服务
    let app = spawn_app(&mock, Some(format!("{}/coding/v1", mock.base))).await;
    let jwt = app.admin_token().await;

    // 上游对 pending 也可能回 200:成功只认「200 + access_token」
    mock.on(
        "/api/oauth/token",
        vec![
            Step::once(200, json!({"error": "authorization_pending"})),
            Step::once(
                200,
                json!({
                    "access_token": "kimi-access-login",
                    "refresh_token": "refresh-7",
                    "expires_in": 900,
                    "token_type": "Bearer"
                }),
            ),
        ],
    );

    let init = admin_post(
        &app,
        &jwt,
        "/api/providers/kimi/login-init",
        json!({"region": "cn"}),
    )
    .await;
    assert_eq!(
        init["authorize_url"], "https://www.kimi.com/code/authorize_device?user_code=GSGQ-COQ1",
        "上游给了 complete 链接就用它"
    );
    assert_eq!(init["user_code"], "GSGQ-COQ1");
    assert_eq!(init["expires_in"], 1800);
    assert_eq!(init["interval"], 5);
    let flow_id = init["flow_id"].as_str().unwrap().to_string();
    assert!(!flow_id.is_empty());

    // 设备码请求:表单只有 client_id;带诚实身份的设备头
    let device = mock.to("/api/oauth/device_authorization");
    assert_eq!(device.len(), 1);
    assert_eq!(device[0].body, format!("client_id={KIMI_CLIENT_ID}"));
    assert_kimi_identity_headers(&device[0]);

    let pending = admin_post(
        &app,
        &jwt,
        "/api/providers/kimi/login-poll",
        json!({"flow_id": &flow_id}),
    )
    .await;
    assert_eq!(pending, json!({"status": "pending", "interval": 5}));
    let ready = admin_post(
        &app,
        &jwt,
        "/api/providers/kimi/login-poll",
        json!({"flow_id": &flow_id}),
    )
    .await;
    assert_eq!(ready["status"], "ready", "{ready}");
    assert_eq!(ready["name"], "kimi-月牙", "名称取 /me 的昵称");
    let pid = ready["provider_id"].as_str().unwrap().to_string();

    // 两次轮询的表单与设备头;建渠道前没有拿 refresh token 换发过
    let polls = mock.to("/api/oauth/token");
    assert_eq!(polls.len(), 2);
    for p in &polls {
        assert_eq!(p.form("grant_type").as_deref(), Some(DEVICE_GRANT));
        assert_eq!(p.form("device_code").as_deref(), Some("ET_dc_kimi"));
        assert_eq!(p.form("client_id").as_deref(), Some(KIMI_CLIENT_ID));
        assert_kimi_identity_headers(p);
    }
    assert!(
        mock.refresh_exchanges().is_empty(),
        "建渠道前不换发:{:?}",
        mock.requests()
    );

    // 首拉(昵称 + 模型目录)打到配置的根,带的是设备码流程给的 access token
    let me = mock.to("/coding/v1/me");
    let models = mock.to("/coding/v1/models");
    assert_eq!(me.len(), 1);
    assert_eq!(models.len(), 1);
    for r in [&me[0], &models[0]] {
        assert_eq!(
            r.header("authorization").as_deref(),
            Some("Bearer kimi-access-login")
        );
        assert_kimi_identity_headers(r);
    }

    // 渠道行字段
    let row = app.provider(&pid).await;
    assert_eq!(row["channel_kind"], "kimi-code");
    assert!(
        row["note"].as_str().unwrap_or("").starts_with("[国内]"),
        "国内标记进备注前缀:{row}"
    );
    assert_eq!(row["note"], "[国内] Kimi Code 在线登录");
    assert_eq!(row["openai_base_url"], "https://api.kimi.com/coding/v1");
    assert_eq!(row["anthropic_base_url"], "https://api.kimi.com/coding/v1");
    assert_eq!(row["proxy_url"], "", "一律直连:代理留空");
    assert_eq!(row["protocols"], json!(["anthropic", "openai"]));
    assert_eq!(row["default_protocol"], "anthropic");
    assert_eq!(row["website_url"], "https://www.kimi.com/code");
    assert_eq!(row["models"], json!(KIMI_MODELS), "登录后首拉模型目录写回");
    assert!(row.get("api_key").is_none(), "api_key 永不出参:{row}");

    // key = refresh-7:地址切到模拟服务后拉账号信息,token 端点收到 refresh-7
    point_channel_at(&app, &jwt, &pid, &format!("{}/coding/v1", mock.base)).await;
    let info = account_info(&app, &pid, "kimi").await;
    assert_eq!(info["identity"]["nickname"], "月牙");
    let exchanges = mock.refresh_exchanges();
    assert_eq!(exchanges.len(), 1, "{exchanges:?}");
    assert_eq!(exchanges[0].path, "/api/oauth/token");
    assert_eq!(
        exchanges[0].form("refresh_token").as_deref(),
        Some("refresh-7")
    );
    assert_kimi_identity_headers(&exchanges[0]);
    assert_refresh_token_stays_on_token_endpoint(&mock.requests(), &["refresh-7", "refresh-8"]);
}

/// K4:Anthropic 协议客户端的请求体被修补后到达上游:`thinking.budget_tokens` 删除、
/// 工具 schema 归一化(内联 `$ref`、根节点补 `type: object`),其余字段原样。
#[tokio::test]
async fn k4_anthropic_body_is_patched_for_kimi() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let user = app.seed_user_funded().await;
    let base = format!("{}/coding/v1", mock.base);
    seed_kimi(&app, &base, "refresh-0").await;

    let resp = chat_anthropic(
        &app,
        &user.api_key,
        json!({
            "model": "kimi-for-coding",
            "max_tokens": 1024,
            "thinking": {"type": "enabled", "budget_tokens": 4096},
            "output_config": {"effort": "high"},
            "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
            "tools": [
                {"name": "shell", "description": "run", "input_schema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "properties": {
                        "cmd": {"$ref": "#/$defs/Command"},
                        "opts": {"$ref": "#/$defs/Options", "description": "选项"},
                        "count": {"type": "integer"}
                    },
                    "required": ["cmd"],
                    "$defs": {
                        "Command": {"type": "array", "items": {"$ref": "#/$defs/Word"}},
                        "Word": {"type": "string", "minLength": 1},
                        "Options": {"type": "object", "properties": {"cwd": {"$ref": "#/$defs/Word"}}}
                    }
                }},
                {"name": "bare", "input_schema": {"properties": {"path": {"type": "string"}}}},
                {"name": "external", "input_schema": {
                    "type": "object",
                    "properties": {"a": {"$ref": "https://example.com/x.json#/A"}},
                    "$defs": {"Unused": {"type": "string"}}
                }}
            ],
            "messages": [{"role": "user", "content": "hi"}]
        }),
    )
    .await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    assert_eq!(resp.json::<Value>().await.unwrap()["type"], "message");

    let sent = mock.to("/coding/v1/messages");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].target, "/coding/v1/messages?beta=true");
    assert_eq!(
        sent[0].header("authorization").as_deref(),
        Some("Bearer access-1")
    );
    assert_kimi_identity_headers(&sent[0]);

    let b = sent[0].json();
    // budget_tokens 删除;type 与推理档位、缓存控制原样
    assert_eq!(
        b["thinking"],
        json!({"type": "enabled"}),
        "Kimi 的 thinking 只有 type"
    );
    assert_eq!(
        b["output_config"]["effort"], "high",
        "档位不替客户端填也不删"
    );
    assert_eq!(b["system"][0]["cache_control"]["type"], "ephemeral");
    // 工具 0:$defs 逐层内联、$ref 的兄弟键并入、定义表删掉
    assert_eq!(
        b["tools"][0]["input_schema"],
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "cmd": {"type": "array", "items": {"type": "string", "minLength": 1}},
                "opts": {"type": "object", "description": "选项",
                         "properties": {"cwd": {"type": "string", "minLength": 1}}},
                "count": {"type": "integer"}
            },
            "required": ["cmd"]
        })
    );
    // 工具 1:根节点缺 type 时补 object
    assert_eq!(
        b["tools"][1]["input_schema"],
        json!({"type": "object", "properties": {"path": {"type": "string"}}})
    );
    // 工具 2:解析不了的外部引用原样保留,定义表也留着(文档保持自洽)
    assert_eq!(
        b["tools"][2]["input_schema"]["properties"]["a"]["$ref"],
        "https://example.com/x.json#/A"
    );
    assert_eq!(
        b["tools"][2]["input_schema"]["$defs"],
        json!({"Unused": {"type": "string"}})
    );
    // 其余原样
    assert_eq!(b["tools"][0]["name"], "shell");
    assert_eq!(b["messages"][0]["content"], "hi");
    assert_eq!(b["max_tokens"], 1024);
    assert_eq!(b["model"], "kimi-for-coding");
}

/// K5:应用进程带着不可达的环境代理启动,Kimi 渠道的请求仍到达本机模拟上游(换发与
/// 对话都强制直连,未被环境代理劫持)。对照组:同一进程里的 generic 渠道请求被同一个
/// 环境代理截下——没有对照,「Kimi 没被劫持」什么也证明不了。
#[tokio::test]
async fn k5_env_proxy_does_not_capture_kimi_traffic() {
    let mock = Mock::start().await;
    let blackhole = start_blackhole_proxy().await;
    // reqwest 从环境变量读代理:HTTP_PROXY 管 http 目标、HTTPS_PROXY 管 https 目标、
    // ALL_PROXY 两者都管,NO_PROXY 是例外名单——全部显式给值,不受跑测试的机器影响。
    let app = TestApp::spawn_with_env(&[
        ("AIKUN_GROK_OAUTH_ISSUER", mock.base.as_str()),
        ("AIKUN_KIMI_OAUTH_HOST", mock.base.as_str()),
        ("AIKUN_LOGIN_INITIAL_FETCH_BASE", mock.base.as_str()),
        ("HTTP_PROXY", blackhole.url.as_str()),
        ("http_proxy", blackhole.url.as_str()),
        ("HTTPS_PROXY", blackhole.url.as_str()),
        ("https_proxy", blackhole.url.as_str()),
        ("ALL_PROXY", blackhole.url.as_str()),
        ("all_proxy", blackhole.url.as_str()),
        ("NO_PROXY", ""),
        ("no_proxy", ""),
    ])
    .await;
    let user = app.seed_user_funded().await;

    // 对照:generic 渠道(读环境代理)→ 请求被黑洞代理截下,到不了模拟上游
    create_channel(
        &app,
        json!({
            "name": "generic-control",
            "api_key": "sk-generic-control",
            "openai_base_url": &mock.base,
            "models": ["gpt-generic"],
            "protocols": ["openai"],
            "max_retries": 0
        }),
    )
    .await;
    let resp = chat_openai(&app, &user.api_key, "gpt-generic").await;
    assert_eq!(resp.status(), 502, "{:?}", resp.text().await);
    let seen = blackhole.seen();
    assert!(
        seen.iter()
            .any(|line| line.contains("/v1/chat/completions")),
        "generic 渠道的请求应被环境代理截下:{seen:?}"
    );
    assert!(
        mock.requests()
            .iter()
            .all(|r| !r.body.contains("gpt-generic")),
        "被截下的请求不该到达模拟上游"
    );

    // Kimi:token 端点(强制直连)与 /messages?beta=true(强制直连)都直达模拟上游
    let base = format!("{}/coding/v1", mock.base);
    seed_kimi(&app, &base, "refresh-0").await;
    let resp = chat_openai(&app, &user.api_key, "kimi-for-coding").await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "OK");

    let sent = mock.to("/coding/v1/messages");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].target, "/coding/v1/messages?beta=true");
    assert_eq!(
        sent[0].header("authorization").as_deref(),
        Some("Bearer access-1")
    );
    assert_kimi_identity_headers(&sent[0]);
    let exchanges = mock.refresh_exchanges();
    assert_eq!(exchanges.len(), 1, "{exchanges:?}");
    assert_eq!(
        exchanges[0].form("refresh_token").as_deref(),
        Some("refresh-0")
    );

    // 黑洞代理见过 generic 对照的流量,但从没见过 Kimi 的任何目标(换发端点与 /coding/)
    let seen = blackhole.seen();
    assert!(
        seen.iter()
            .all(|line| { !line.contains("/coding/") && !line.contains("/api/oauth/token") }),
        "Kimi 的任何流量都不该经过环境代理:{seen:?}"
    );
    assert_refresh_token_stays_on_token_endpoint(&mock.requests(), &["refresh-0", "refresh-1"]);
}

// ---------- MiniMax Code(同一套凭证托管;2026-12-03 修复「凭据会过期」) ----------

/// M1:MiniMax Code 在线登录建出的渠道,行内存的是 **refresh token**(此前存的是
/// access token——它寿命有限、网关手里没有 refresh token 可续,过一阵整条渠道就
/// 失效)。设备码授权的表单与官方一致;对话请求发送前换 access token,换发表单带
/// scope / audience;refresh token 只出现在 token 端点。
#[tokio::test]
async fn m1_minimax_login_stores_refresh_token_and_chat_sends_access_token() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let jwt = app.admin_token().await;

    mock.on(
        "/oauth2/token",
        vec![
            Step::once(400, json!({"error": "authorization_pending"})),
            Step::once(
                200,
                json!({
                    "access_token": "access-7",
                    "refresh_token": "refresh-7",
                    "expires_in": 3600,
                    "token_type": "Bearer"
                }),
            ),
        ],
    );

    // init:设备码请求的表单与官方 minimax-code 一致
    let init = admin_post(
        &app,
        &jwt,
        "/api/providers/minimax/login-init",
        json!({"env": "cn"}),
    )
    .await;
    assert_eq!(init["user_code"], "ABCD-EFGH", "{init}");
    // 上游没给 verification_uri_complete 时授权链接就是 verification_uri(用户码
    // 另给,由用户在页面上输入)
    assert_eq!(
        init["authorize_url"], "https://accounts.x.ai/device",
        "{init}"
    );
    let flow_id = init["flow_id"].as_str().unwrap().to_string();
    let device = mock.to("/oauth2/device/code");
    assert_eq!(device.len(), 1);
    assert_eq!(
        device[0].form("client_id").as_deref(),
        Some(MINIMAX_CLIENT_ID)
    );
    assert_eq!(device[0].form("scope").as_deref(), Some(MINIMAX_SCOPE));
    assert_eq!(
        device[0].form("audience").as_deref(),
        Some(MINIMAX_AUDIENCE)
    );
    assert_eq!(
        device[0].form("code_challenge_method").as_deref(),
        Some("S256")
    );

    // poll:先 pending,再 ready → 建渠道
    let pending = admin_post(
        &app,
        &jwt,
        "/api/providers/minimax/login-poll",
        json!({"flow_id": &flow_id}),
    )
    .await;
    assert_eq!(pending, json!({"status": "pending"}));
    let ready = admin_post(
        &app,
        &jwt,
        "/api/providers/minimax/login-poll",
        json!({"flow_id": &flow_id}),
    )
    .await;
    assert_eq!(ready["status"], "ready", "{ready}");
    let pid = ready["provider_id"].as_str().unwrap().to_string();

    // 两次轮询的表单:PKCE 设备码授权
    let polls = mock.to("/oauth2/token");
    assert_eq!(polls.len(), 2, "{polls:?}");
    for p in &polls {
        assert_eq!(p.form("grant_type").as_deref(), Some(DEVICE_GRANT));
        assert_eq!(p.form("client_id").as_deref(), Some(MINIMAX_CLIENT_ID));
        assert_eq!(p.form("device_code").as_deref(), Some("ET_dc_grok"));
        assert!(
            p.form("code_verifier").is_some_and(|v| v.len() >= 43),
            "PKCE code_verifier"
        );
    }

    // 渠道行:api_key 永不出参
    let row = app.provider(&pid).await;
    assert_eq!(row["channel_kind"], "minimax-code", "{row}");
    assert_eq!(row["default_protocol"], "anthropic");
    assert!(row.get("api_key").is_none(), "api_key 永不出参:{row}");

    // 地址指到模拟服务(登录建出的渠道地址是官方常量),补上模型清单(登录建出的
    // 渠道清单为空,真实流程由「获取账号信息」从官方目录回填)
    point_channel_at(&app, &jwt, &pid, &mock.base).await;
    let patched = app
        .client()
        .patch(format!("{}/api/providers/{pid}", app.base))
        .bearer_auth(&jwt)
        .json(&json!({"models": ["MiniMax-M3"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(patched.status(), 200, "{:?}", patched.text().await);
    let user = app.seed_user_funded().await;

    let resp = chat_anthropic(
        &app,
        &user.api_key,
        json!({
            "model": "MiniMax-M3",
            "max_tokens": 32,
            "messages": [{"role": "user", "content": "你好"}]
        }),
    )
    .await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);

    // 发送前换发:token 端点收到行内的 refresh-7(证明渠道行存的是 refresh token,
    // 不是登录响应里的 access-7),表单与官方 refreshToken 一致
    let exchanges = mock.refresh_exchanges();
    assert!(!exchanges.is_empty(), "对话前应换发:{:?}", mock.requests());
    let first = &exchanges[0];
    for (field, want) in [
        ("grant_type", "refresh_token"),
        ("refresh_token", "refresh-7"),
        ("client_id", MINIMAX_CLIENT_ID),
        ("scope", MINIMAX_SCOPE),
        ("audience", MINIMAX_AUDIENCE),
    ] {
        assert_eq!(first.form(field).as_deref(), Some(want), "表单字段 {field}");
    }
    // 上游 /v1/messages 拿到的是换来的 access token,不是 refresh token
    let sent = mock.to("/v1/messages");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(
        sent[0].header("authorization").as_deref(),
        Some("Bearer access-8"),
        "换发拿到的 access token(refresh-7 → access-8)"
    );
    assert_eq!(sent[0].json()["model"], "MiniMax-M3");
    assert_refresh_token_stays_on_token_endpoint(&mock.requests(), &["refresh-7", "refresh-8"]);
    wait_success_count(&app, &user.id, "MiniMax-M3", 1).await;
}

/// M2:上游设备码授权没返回 refresh_token 时不建渠道——建了也是一条过一阵就失效
/// 的渠道(旧缺陷的成因);错误文案说明原因。
#[tokio::test]
async fn m2_login_without_refresh_token_creates_no_channel() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let jwt = app.admin_token().await;

    let init = admin_post(
        &app,
        &jwt,
        "/api/providers/minimax/login-init",
        json!({"env": "cn"}),
    )
    .await;
    let flow_id = init["flow_id"].as_str().unwrap().to_string();
    mock.on(
        "/oauth2/token",
        vec![Step::once(
            200,
            json!({"access_token": "access-only", "expires_in": 3600, "token_type": "Bearer"}),
        )],
    );
    let resp = app
        .client()
        .post(format!("{}/api/providers/minimax/login-poll", app.base))
        .bearer_auth(&jwt)
        .json(&json!({"flow_id": &flow_id}))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body = resp.text().await.unwrap();
    assert_eq!(status, 502, "{body}");
    assert!(
        body.contains("refresh_token"),
        "文案点明缺 refresh_token:{body}"
    );

    let list = app.admin_get("/api/providers?limit=50").await;
    assert_eq!(list["total"], 0, "不落库:{list}");
}
