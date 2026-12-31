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
//!
//! WorkBuddy / Qoder（国内站）也在这里，用例编号 W1–W8 与 Q1–Q6：
//! * 上游根由 AIKUN_WORKBUDDY_API_BASE、AIKUN_WORKBUDDY_AUTH_BASE、AIKUN_QODER_GATEWAY、
//!   AIKUN_QODER_OPENAPI、AIKUN_QODER_SITE 指到同一个模拟服务。不设的话，token 刷新
//!   与对话打的是写死的官方地址——测试会带着假凭证敲真实上游。
//! * 两家的对话上游恒为 SSE：WorkBuddy 回标准 OpenAI chunk；Qoder 每帧包一层
//!   `statusCodeValue` 信封，请求体按官方字母表编码并带 COSY 签名。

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
use base64::Engine as _;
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
/// Qoder 的公开 client_id 与对话端点(适配器里的常量;这里写字面量,断言才有独立性)。
const QODER_CLIENT_ID: &str = "1c5e33e1-364d-4ce6-b02c-acaa81274a5c";
const QODER_CHAT: &str = "/algo/api/v2/service/pro/sse/agent_chat_generation";
/// Qoder 请求体的自定义字母表(与被测代码是同一张表;解码器在这里独立实现,
/// 顺带锚定编码形状)。
const QODER_ALPHABET: &str = "_doRTgHZBKcGVjlvpC,@aFSx#DPuNJme&i*MzLOEn)sUrthbf%Y^w.(kIQyXqWA!";
const STD_BASE64: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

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

    /// 是 token 端点:Grok / Kimi / MiniMax 的表单端点,WorkBuddy 的刷新端点,以及
    /// Qoder 按 refresh 前缀分流的三个换发端点。
    fn is_token_endpoint(&self) -> bool {
        const PATHS: [&str; 6] = [
            "/oauth2/token",
            "/api/oauth/token",
            "/v2/plugin/auth/token/refresh",
            "/api/v1/deviceToken/refresh",
            "/api/v1/jobToken/refresh",
            "/api/v1/jobToken/exchange",
        ];
        PATHS.contains(&self.path.as_str())
    }
}

/// 挂在某个路径上的应答步骤。
#[derive(Clone, Debug)]
enum Step {
    /// 回一次后出队。
    Once(u16, Value),
    /// 一直回它(用例需要一个稳定故障时用,比如 G3 的 invalid_grant)。
    Always(u16, Value),
    /// 一直回一段 SSE 原文(对话上游是流式时用)。
    AlwaysSse(String),
}

impl Step {
    fn once(status: u16, body: Value) -> Self {
        Step::Once(status, body)
    }

    fn always(status: u16, body: Value) -> Self {
        Step::Always(status, body)
    }

    fn sse(text: String) -> Self {
        Step::AlwaysSse(text)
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
    let record = Recorded {
        method: method.clone(),
        path: path.clone(),
        target: target.clone(),
        headers,
        body: body.clone(),
    };
    let scripted = {
        let mut st = st.lock().unwrap();
        st.requests.push(record.clone());
        st.script
            .get_mut(&path)
            .and_then(|queue| match queue.front() {
                Some(Step::Always(status, value)) => Some(Reply::Json(*status, value.clone())),
                Some(Step::AlwaysSse(text)) => Some(Reply::Sse(text.clone())),
                Some(Step::Once(..)) => queue.pop_front().map(|step| match step {
                    Step::Once(status, value) | Step::Always(status, value) => {
                        Reply::Json(status, value)
                    }
                    Step::AlwaysSse(text) => Reply::Sse(text),
                }),
                None => None,
            })
    };
    match scripted.unwrap_or_else(|| default_reply(&record)) {
        Reply::Json(status, value) => {
            (StatusCode::from_u16(status).unwrap(), Json(value)).into_response()
        }
        Reply::Sse(text) => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            text,
        )
            .into_response(),
    }
}

/// 模拟服务的一次应答:JSON,或一段 SSE 原文。
enum Reply {
    Json(u16, Value),
    Sse(String),
}

/// 没挂脚本的路径按真实上游同形应答。
fn default_reply(rec: &Recorded) -> Reply {
    let path = rec.path.as_str();
    let (status, value) = match path {
        // WorkBuddy:刷新端点按无状态轮换应答
        "/v2/plugin/auth/token/refresh" => workbuddy_token_default(rec),
        // Qoder:换发端点按无状态轮换应答
        "/api/v1/deviceToken/refresh" | "/api/v1/jobToken/refresh" => qoder_token_default(rec),
        // 对话上游恒为 SSE:WorkBuddy 回标准 chunk,Qoder 每帧包一层信封
        "/v2/chat/completions" => return Reply::Sse(workbuddy_sse("OK")),
        QODER_CHAT => return Reply::Sse(qoder_sse("OK")),
        _ => default_json(path, &rec.body),
    };
    Reply::Json(status, value)
}

/// 没挂脚本的路径按真实上游同形应答(JSON 部分)。
fn default_json(path: &str, body: &str) -> (u16, Value) {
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
        // ---- WorkBuddy(国内):授权服务、账号概况、个人活动 ----
        "/v2/plugin/auth/state" => (
            200,
            json!({"code": 0, "data": {
                "state": "wb_state_e2e",
                "authUrl": "https://www.workbuddy.cn/login?client=workbuddy"
            }}),
        ),
        // 设备授权轮询:默认一直没授权
        "/v2/plugin/auth/token" => (202, json!({"code": 11217})),
        "/v2/plugin/login/account" => (
            200,
            json!({"code": 0, "data": {"uid": "wb_uid_1", "nickname": "小雾"}}),
        ),
        "/v2/chat/busy" => (200, json!({"code": 0, "data": {"busy": false}})),
        "/v3/config" => (
            200,
            json!({"code": 0, "data": {"models": [
                {"id": "glm-5.3-live"}, {"id": "kimi-k3-live"}
            ]}}),
        ),
        "/v2/billing/meter/get-user-resource" => {
            (200, json!({"code": 0, "data": {"credits": 100}}))
        }
        "/v2/billing/meter/checkin-activity-status" => {
            (200, json!({"code": 0, "data": {"checked_in_today": false}}))
        }
        "/activity/growth/streak" => (
            200,
            json!({"code": 0, "data": {"redemption_status": {
                "tiers": [{"tier": "3"}, {"tier": "7"}],
                "tier_3_status": "claimable",
                "tier_7_status": "locked"
            }}}),
        ),
        "/v2/billing/meter/daily-checkin" => (200, json!({"code": 0, "data": {"credit": 5}})),
        "/activity/growth/redeem" => (200, json!({"code": 0})),
        "/activity/growth/lottery/summary" => (200, json!({"code": 0, "data": {"chances": 1}})),
        "/activity/growth/lottery/draw" => (200, json!({"code": 0})),
        "/billing/meter/check-gift-claimed" => (
            200,
            json!({"code": 0, "data": {"active": true, "claimed": false, "credit_num": 10}}),
        ),
        "/billing/meter/claim-gift" => (200, json!({"code": 0, "data": {"credit_num": 10}})),
        "/activity/growth/buddy/travel/status" => (
            200,
            json!({"code": 0, "data": {"state": "arrived", "record_id": 42}}),
        ),
        "/activity/growth/buddy/travel/claim" => (200, json!({"code": 0})),
        "/v2/report" => (200, json!({"code": 0})),
        "/v2/activity/growth/tasks" => (
            200,
            json!({"code": 0, "data": {"tasks": [
                {"task_code": "T_DONE", "accept_status": "accepted", "progress": {"current": 3, "target": 3}},
                {"task_code": "T_TODO", "accept_status": "accepted", "progress": {"current": 1, "target": 3}}
            ]}}),
        ),
        "/activity/growth/tasks/T_DONE/claim" => (200, json!({"code": 0})),
        "/v2/activity/growth/tasks/accept" => (200, json!({"code": 0})),
        // ---- Qoder(国内):账号、活动、模型目录 ----
        "/api/v1/deviceToken/poll" => (202, json!({})),
        "/api/v1/jobToken/exchange" => (
            200,
            json!({"accessToken": "pt_access_1", "expires_in": 86_400_000}),
        ),
        "/api/v1/userinfo" => (200, json!({"id": "q_uid_1", "name": "青禾"})),
        "/api/v2/quota/usage" => (200, json!({"credits": {"used": 10, "total": 500}})),
        "/api/v2/user/plan" => (200, json!({"plan": "free"})),
        "/sash/api/v1/me/campaigns" => (200, json!({"campaigns": []})),
        "/sash/api/v1/me/pro-upgrade/eligibility" => (200, json!({"eligible": false})),
        "/sash/api/v1/me/pro-upgrade/claim" => (200, json!({})),
        "/algo/api/v2/model/list" => (200, json!({"data": [{"key": "gmodel"}, {"key": "dmodel"}]})),
        p if p.starts_with("/sash/api/v1/me/campaigns/") && p.ends_with("/claim") => {
            (200, json!({}))
        }
        _ => (
            404,
            json!({"error": {"message": format!("模拟服务没有这个路径:{path}")}}),
        ),
    }
}

/// `refresh-N` / `drt-N` 这类「前缀-序号」里的序号。
fn token_number(presented: &str) -> Option<u32> {
    presented.rsplit_once('-').and_then(|(_, n)| n.parse().ok())
}

/// token 端点的默认行为:设备码轮询一律 pending(要 ready 的用例自己挂脚本);refresh
/// token 换发按**无状态轮换**应答——拿 `refresh-N` 来就回 `access-{N+1}` +
/// `refresh-{N+1}`。无状态是为了让断言不依赖「启动健康探测与对话请求谁先换发」。
fn token_default(body: &str) -> (u16, Value) {
    if form_field(body, "grant_type").as_deref() == Some("refresh_token") {
        let presented = form_field(body, "refresh_token").unwrap_or_default();
        return match token_number(&presented) {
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

/// WorkBuddy 刷新端点的默认行为:refresh 在 `X-Refresh-Token` 头里,按无状态轮换
/// 应答(camelCase,`expiresIn` 是秒);不认识的 refresh token 按会话作废应答。
fn workbuddy_token_default(rec: &Recorded) -> (u16, Value) {
    let presented = rec.header("x-refresh-token").unwrap_or_default();
    match token_number(&presented) {
        Some(n) => (
            200,
            json!({
                "accessToken": format!("access-{}", n + 1),
                "refreshToken": format!("refresh-{}", n + 1),
                "expiresIn": 3600
            }),
        ),
        None => (
            401,
            json!({"code": 12153, "msg": "模拟服务不认识的 refresh token"}),
        ),
    }
}

/// Qoder 换发端点的默认行为:refresh 在 JSON 体的 `refresh_token` 里,前缀不变、
/// 序号 +1;`expires_in` 是毫秒。
fn qoder_token_default(rec: &Recorded) -> (u16, Value) {
    let body = rec.json();
    let presented = body["refresh_token"].as_str().unwrap_or_default();
    match token_number(presented) {
        Some(n) => {
            let (prefix, _) = presented.rsplit_once('-').unwrap_or(("", ""));
            (
                200,
                json!({
                    "deviceToken": format!("access-{}", n + 1),
                    "refresh_token": format!("{prefix}-{}", n + 1),
                    "expires_in": 3_600_000
                }),
            )
        }
        None => (
            401,
            json!({"code": 12153, "msg": "模拟服务不认识的 refresh token"}),
        ),
    }
}

/// OpenAI 风格的一帧 `data:`。
fn data_frame(chunk: &Value) -> String {
    format!("data: {chunk}\n\n")
}

/// WorkBuddy 上游的 SSE:一帧内容 + 收尾帧 + usage 帧(5 输入 + 3 输出)。
fn workbuddy_sse(text: &str) -> String {
    let frame = |delta: Value, finish: Option<&str>| {
        data_frame(&json!({
            "id": "chatcmpl-cn",
            "object": "chat.completion",
            "model": "upstream-model",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]
        }))
    };
    format!(
        "{}{}{}data: [DONE]\n\n",
        frame(json!({"role": "assistant", "content": text}), None),
        frame(json!({}), Some("stop")),
        data_frame(&json!({
            "id": "chatcmpl-cn",
            "object": "chat.completion",
            "model": "upstream-model",
            "choices": [],
            "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}
        })),
    )
}

/// Qoder 上游的 SSE:同样的帧,每帧包一层 `statusCodeValue` 信封。
fn qoder_sse(text: &str) -> String {
    workbuddy_sse(text)
        .split("\n\n")
        .filter(|frame| !frame.is_empty())
        .map(|frame| {
            let data = frame.strip_prefix("data: ").unwrap_or(frame);
            data_frame(&json!({"headers": {}, "body": data, "statusCodeValue": 200}))
        })
        .collect()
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
/// 首拉根、WorkBuddy / Qoder 国内站的上游根,全部指向模拟服务。
async fn spawn_app(mock: &Mock, initial_fetch_base: Option<String>) -> TestApp {
    let fetch_base = initial_fetch_base.unwrap_or_else(|| mock.base.clone());
    TestApp::spawn_with_env(&[
        ("AIKUN_GROK_OAUTH_ISSUER", mock.base.as_str()),
        ("AIKUN_KIMI_OAUTH_HOST", mock.base.as_str()),
        ("AIKUN_MINIMAX_OAUTH_ORIGIN", mock.base.as_str()),
        ("AIKUN_LOGIN_INITIAL_FETCH_BASE", fetch_base.as_str()),
        ("AIKUN_WORKBUDDY_API_BASE", mock.base.as_str()),
        ("AIKUN_WORKBUDDY_AUTH_BASE", mock.base.as_str()),
        ("AIKUN_QODER_GATEWAY", mock.base.as_str()),
        ("AIKUN_QODER_OPENAPI", mock.base.as_str()),
        ("AIKUN_QODER_SITE", mock.base.as_str()),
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

/// WorkBuddy 渠道(国内站):api_key 存 refresh token,地址指向模拟服务,备注带 uid
/// (对话头 `X-User-Id` 的来源)。
async fn seed_workbuddy(app: &TestApp, mock: &Mock, refresh_token: &str, note: &str) -> String {
    create_channel(
        app,
        json!({
            "name": "workbuddy-e2e",
            "channel_kind": "workbuddy",
            "api_key": refresh_token,
            "openai_base_url": mock.base,
            "models": ["deepseek-v4.1-flash"],
            "protocols": ["openai"],
            "default_protocol": "openai",
            "note": note,
            "website_url": "https://www.workbuddy.cn",
        }),
    )
    .await
}

/// Qoder 渠道(国内站):api_key 存 refresh token 或 `pt-` 个人令牌,备注带 uid。
/// 地址是官方网关——测试里对话与换发都由配置指到模拟服务,不看渠道行地址。
async fn seed_qoder(app: &TestApp, refresh_token: &str) -> String {
    create_channel(
        app,
        json!({
            "name": "qoder-e2e",
            "channel_kind": "qoder",
            "api_key": refresh_token,
            "openai_base_url": "https://gateway.qoder.com.cn",
            "models": ["GLM-5.3"],
            "protocols": ["openai"],
            "default_protocol": "openai",
            "note": "[国内] uid=q_uid_1",
            "website_url": "https://qoder.com.cn",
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

/// OpenAI 协议客户端的一次**流式**对话,返回收到的全部 SSE 正文。
async fn chat_openai_stream(app: &TestApp, api_key: &str, model: &str) -> String {
    let mut resp = app
        .client()
        .post(format!("{}/v1/chat/completions", app.base))
        .json(&json!({
            "model": model,
            "stream": true,
            "messages": [{"role": "user", "content": "你好"}]
        }))
        .bearer_auth(api_key)
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let mut text = String::new();
    while let Some(chunk) = resp.chunk().await.unwrap() {
        text.push_str(&String::from_utf8_lossy(&chunk));
    }
    assert_eq!(status, 200, "{text}");
    text
}

/// `POST /api/providers/{id}/qoder/claim`(断言 200),返回响应体。
async fn qoder_claim_mode(app: &TestApp, jwt: &str, pid: &str, mode: &str) -> Value {
    admin_post(
        app,
        jwt,
        &format!("/api/providers/{pid}/qoder/claim"),
        json!({"mode": mode}),
    )
    .await
}

/// `target`(路径 + query)里某个 query 参数的值。测试里的值都是裸字符,不做百分号解码。
fn query_param(target: &str, key: &str) -> Option<String> {
    let query = target.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        pair.strip_prefix(key)?
            .strip_prefix('=')
            .map(str::to_string)
    })
}

/// Qoder 请求体编码的逆运算(与被测代码各自实现):官方字母表 → 标准 base64,把
/// 轮转拼回去,再 base64 解码成 JSON。
fn qoder_decode(encoded: &str) -> Value {
    let standard: String = encoded
        .chars()
        .map(|c| {
            if c == '$' {
                '='
            } else {
                STD_BASE64
                    .chars()
                    .nth(QODER_ALPHABET.find(c).expect("官方字母表里的字符"))
                    .unwrap()
            }
        })
        .collect();
    let n = standard.len();
    let a = n / 3;
    let restored = format!(
        "{}{}{}",
        &standard[n - a..],
        &standard[a..n - a],
        &standard[..a]
    );
    serde_json::from_slice(
        &base64::engine::general_purpose::STANDARD
            .decode(restored)
            .unwrap(),
    )
    .unwrap()
}

/// WorkBuddy / Qoder 会改动账号状态的活动端点(签到、兑换、抽奖、礼包、旅行、上报、领任务)。
fn is_activity_mutation(path: &str) -> bool {
    [
        "/v2/billing/meter/daily-checkin",
        "/activity/growth/redeem",
        "/activity/growth/lottery/draw",
        "/billing/meter/claim-gift",
        "/activity/growth/buddy/travel/claim",
        "/activity/growth/buddy/travel/depart",
        "/v2/report",
        "/v2/activity/growth/tasks/accept",
    ]
    .contains(&path)
        || (path.starts_with("/activity/growth/tasks/") && path.ends_with("/claim"))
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

/// WorkBuddy 的刷新端点:refresh token 本来就走 `X-Refresh-Token` 头,不进请求体。
const REFRESH_IN_HEADER_ENDPOINT: &str = "/v2/plugin/auth/token/refresh";

/// refresh token 只允许出现在 token 端点:表单 / JSON 应用的在请求体里,WorkBuddy 的在
/// `X-Refresh-Token` 头里。其它任何请求的任何头、其它请求的体里都不出现。
fn assert_refresh_token_stays_on_token_endpoint(requests: &[Recorded], tokens: &[&str]) {
    for r in requests {
        for (name, value) in &r.headers {
            if r.path == REFRESH_IN_HEADER_ENDPOINT && name == "x-refresh-token" {
                continue;
            }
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
/// 上游目录只进缓存、**不写回渠道的模型清单**;某一节失败只影响自己那一节。
#[tokio::test]
async fn g6_account_info_returns_three_sections_and_keeps_channel_models() {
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

    // 上游目录只进账号信息缓存,不写回渠道:模型清单由用户自己管(删掉的不该
    // 刷一下就回来),要同步走「获取模型」勾选
    let p = app.provider(&pid).await;
    assert_eq!(
        p["models"],
        json!(["grok-stale"]),
        "手动刷新不改渠道模型清单:{p}"
    );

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
/// 落库之前把粘贴的 token 轮换掉——模型留空,不打上游、不落库;带
/// provider_id 且 key 留空的编辑态按渠道换 access token,真打上游目录。
#[tokio::test]
async fn g7_fetch_models_new_state_never_exchanges_and_edit_state_pulls_live() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let jwt = app.admin_token().await;
    let base = format!("{}/v1", mock.base);

    // 新建态:不换发、不打上游、不落库,模型留空
    let resp = fetch_models(
        &app,
        &jwt,
        json!({"base_url": &base, "api_key": "refresh-0", "protocol": "openai", "channel_kind": "grok-build"}),
    )
    .await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["models"], json!([]));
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

    // 编辑态里新填的 key 不是库里的当前值:同样不换发,模型留空。先等模拟服务安静:启动健康探测与建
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
    assert_eq!(body["models"], json!([]));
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

/// G8:账号接口(非对话路径)拿到 401——access token 被上游提前吊销、本地缓存还没到期。
/// 此前面板要把「上游返回 HTTP 401」挂到下一次定时刷新才换发(2026-12-22 修复):
/// 现在当场换发一次重拉,结果不带 `*_error`;之后别的路径(对话)拿到的也是新 token。
#[tokio::test]
async fn g8_account_info_401_refreshes_token_and_refetches() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let base = format!("{}/v1", mock.base);
    let pid = seed_grok(&app, &base, "refresh-0", "openai", &["grok-4.6"]).await;

    // 先拉一次:缓存里有了一枚「本地还有效」的 access token
    let warm = account_info(&app, &pid, "grok").await;
    assert!(warm["identity_error"].is_null(), "{warm}");
    let mark = mock.request_count();
    mock.on(
        "/v1/user",
        vec![Step::once(
            401,
            json!({"error": {"message": "access token revoked early"}}),
        )],
    );

    let info = account_info(&app, &pid, "grok").await;
    assert_eq!(info["revoked"], json!(false), "{info}");
    for key in [
        "identity_error",
        "subscription_error",
        "billing_error",
        "models_error",
    ] {
        assert!(info[key].is_null(), "{key}: {info}");
    }

    // /user 被拉两次:第一发带着被拒的 access-N,换发后的 access-(N+1) 成功
    let users = to_in(&mock.since(mark), "/v1/user");
    assert_eq!(users.len(), 2, "{users:?}");
    let used: Vec<u32> = users
        .iter()
        .map(|r| {
            token_number(
                r.header("authorization")
                    .as_deref()
                    .unwrap_or_default()
                    .trim_start_matches("Bearer "),
            )
            .expect("Bearer access-N")
        })
        .collect();
    assert_eq!(used[1], used[0] + 1, "第二发用换发后的 token:{users:?}");
    // token 端点只多换发这一次
    assert_eq!(refresh_exchanges_in(&mock.since(mark)).len(), 1);

    // 换发后的 token 也给别的路径用:下一个对话请求直接带新 token
    let user = app.seed_user_funded().await;
    let resp = chat_openai(&app, &user.api_key, "grok-4.6").await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    let sent = mock.to("/v1/chat/completions");
    let expected = format!("Bearer access-{}", used[0] + 1);
    assert_eq!(
        sent.last().unwrap().header("authorization").as_deref(),
        Some(expected.as_str()),
        "{sent:?}"
    );
}

/// G9:手动实测拿到 401(同 G8 的成因)→ 当场换发一次重测,结果按重测那一发算。
/// 此前直接把 401 记成「模型不可用」,要等用户再点一次才好。
#[tokio::test]
async fn g9_model_test_401_refreshes_token_and_reprobes() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let base = format!("{}/v1", mock.base);
    let pid = seed_grok(&app, &base, "refresh-0", "openai", &["grok-4.6"]).await;
    mock.on(
        "/v1/chat/completions",
        vec![
            Step::once(
                401,
                json!({"error": {"message": "access token revoked early"}}),
            ),
            Step::once(200, openai_completion("OK-after-refresh")),
        ],
    );

    let jwt = app.admin_token().await;
    let r = app
        .client()
        .post(format!("{}/api/providers/{pid}/model-tests", app.base))
        .bearer_auth(&jwt)
        .json(&json!({"model": "grok-4.6", "message": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{:?}", r.text().await);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["ok"], true, "{body}");
    assert!(
        body.to_string().contains("OK-after-refresh"),
        "结果取自重测那一发:{body}"
    );

    // 上游收到两发:被拒的 access-1,换发后的 access-2;token 端点恰好两次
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
    assert_eq!(mock.refresh_exchanges().len(), 2);

    // 结果记成健康(按重测那一发)
    app.wait_admin(
        &format!("/api/model-health?provider_id={pid}"),
        WAIT,
        |mh| {
            mh["items"].as_array().is_some_and(|items| {
                items
                    .iter()
                    .any(|m| m["model"] == json!("grok-4.6") && m["status"] == json!("healthy"))
            })
        },
    )
    .await;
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
/// 摘要一并解析,旧版没有钱包不算失败;上游模型目录只进缓存,不写回渠道。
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

    // 模型不写回渠道:清单是用户自己管的,刷新账号信息只更新缓存里的目录
    let p = app.provider(&pid).await;
    assert_eq!(
        p["models"],
        json!(["kimi-for-coding"]),
        "手动刷新不改渠道模型清单:{p}"
    );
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
    // 登录成功后的首拉目录:描述 → 目录 JSON(AIKUN_LOGIN_INITIAL_FETCH_BASE 把
    // 这一步指到了模拟服务)
    mock.on(
        "/mavis/api/v1/models-dev/catalog",
        vec![Step::once(
            200,
            json!({"catalog_url": format!("{}/catalog.json", mock.base)}),
        )],
    );
    mock.on(
        "/catalog.json",
        vec![Step::once(
            200,
            json!({"minimax": {"models": {"MiniMax-M9": {}, "MiniMax-M9.1": {}}}}),
        )],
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
    assert_eq!(
        row["models"],
        json!(["MiniMax-M9", "MiniMax-M9.1"]),
        "登录成功后用设备码流程给的 access token 首拉一次上游目录,填进模型清单:{row}"
    );

    // 地址指到模拟服务(登录建出的渠道地址是官方常量),换成下面对话要用的模型。
    // 刷新账号信息不再改动模型清单:之后要同步上游目录走「获取模型」。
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

// ---------- WorkBuddy(国内) ----------

/// W1:国内站在线登录。init 向授权服务要 state 并返回授权链接;poll 先 pending 后
/// ready;建出的渠道 kind / 协议 / 备注正确,api_key 是登录拿到的 refresh token——
/// 随后拉账号信息时刷新端点收到的就是它。登录流用完即弃。
#[tokio::test]
async fn w1_workbuddy_login_creates_channel_storing_refresh_token() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let jwt = app.admin_token().await;
    mock.on(
        "/v2/plugin/auth/token",
        vec![
            Step::once(200, json!({"code": 11217})),
            Step::once(
                200,
                json!({"code": 0, "data": {"accessToken": "wb_access_login", "refreshToken": "refresh-7"}}),
            ),
        ],
    );

    let init = admin_post(&app, &jwt, "/api/providers/workbuddy/login-init", json!({})).await;
    let authorize = init["authorize_url"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        authorize.starts_with(
            "https://www.workbuddy.cn/login?client=workbuddy&version=5.11.3&loginSessionId="
        ),
        "{init}"
    );
    assert!(
        uuid_shaped(authorize.rsplit('=').next().unwrap_or("")),
        "{authorize}"
    );
    assert_eq!(init["interval"], 3);
    assert_eq!(init["expires_in"], 600);
    let flow_id = init["flow_id"].as_str().unwrap().to_string();

    // 向授权服务要 state:POST,带客户端头族
    let state = mock.to("/v2/plugin/auth/state");
    assert_eq!(state.len(), 1);
    assert_eq!(state[0].method, "POST");
    assert_eq!(state[0].target, "/v2/plugin/auth/state?platform=workbuddy");
    assert_eq!(
        state[0].header("x-domain").as_deref(),
        Some("www.workbuddy.cn")
    );
    assert_eq!(
        state[0].header("x-no-authorization").as_deref(),
        Some("true")
    );

    let pending = admin_post(
        &app,
        &jwt,
        "/api/providers/workbuddy/login-poll",
        json!({"flow_id": &flow_id}),
    )
    .await;
    assert_eq!(pending, json!({"status": "pending"}));
    let ready = admin_post(
        &app,
        &jwt,
        "/api/providers/workbuddy/login-poll",
        json!({"flow_id": &flow_id}),
    )
    .await;
    assert_eq!(ready["status"], "ready", "{ready}");
    assert_eq!(ready["name"], "WorkBuddy 小雾", "名称取账号信息里的昵称");
    let pid = ready["provider_id"].as_str().unwrap().to_string();

    // 两次轮询都打授权服务的 token 端点,带的是 state;账号信息用登录拿到的 access token
    let polls = mock.to("/v2/plugin/auth/token");
    assert_eq!(polls.len(), 2);
    assert!(
        polls
            .iter()
            .all(|p| p.target == "/v2/plugin/auth/token?state=wb_state_e2e"),
        "{polls:?}"
    );
    let acct = mock.to("/v2/plugin/login/account");
    assert_eq!(acct.len(), 1);
    assert_eq!(
        acct[0].header("authorization").as_deref(),
        Some("Bearer wb_access_login")
    );
    assert!(acct[0].header("x-no-authorization").is_none(), "{acct:?}");

    // 登录流用完即弃:再轮询是 404
    let gone = app
        .client()
        .post(format!("{}/api/providers/workbuddy/login-poll", app.base))
        .bearer_auth(&jwt)
        .json(&json!({"flow_id": &flow_id}))
        .send()
        .await
        .unwrap();
    assert_eq!(gone.status(), 404);

    let row = app.provider(&pid).await;
    assert_eq!(row["channel_kind"], "workbuddy", "{row}");
    assert_eq!(row["note"], "[国内] uid=wb_uid_1 nick=小雾");
    // 出参把地址按 URL 规范化(空路径补尾斜杠),对任何渠道类型都一样
    assert_eq!(
        row["openai_base_url"],
        format!("{}/", mock.base),
        "登录建出的渠道地址取配置的 API 根"
    );
    assert_eq!(row["protocols"], json!(["openai"]));
    assert_eq!(row["default_protocol"], "openai");
    assert_eq!(row["models"], json!([]));
    assert_eq!(row["proxy_url"], "");
    assert!(row.get("api_key").is_none(), "api_key 永不出参:{row}");

    // key = refresh-7:拉账号信息时刷新端点收到它,换出 access-8
    let info = account_info(&app, &pid, "workbuddy").await;
    assert_eq!(info["uid"], "wb_uid_1");
    assert_eq!(info["personal"], true);
    assert_eq!(info["quota"]["credits"], 100, "{info}");
    for absent in [
        "quota_error",
        "checkin_error",
        "streak_error",
        "lottery_error",
        "travel_error",
        "gift_error",
        "tasks_error",
    ] {
        assert!(info.get(absent).is_none(), "{absent}: {info}");
    }
    // 只读的活动状态(抽奖 / 旅行 / 礼包 / 任务)跟账号概况一起落进快照,详情页直接读
    assert_eq!(info["lottery"]["chances"], 1, "{info}");
    assert_eq!(info["travel"]["state"], "arrived", "{info}");
    assert_eq!(info["gift"]["credit_num"], 10, "{info}");
    assert_eq!(info["tasks"]["claimable"], 1, "{info}");
    assert_eq!(info["tasks"]["in_progress"], 1, "{info}");
    // 快照只读:拉账号信息不碰任何会改状态的活动端点
    for untouched in [
        "/v2/billing/meter/daily-checkin",
        "/activity/growth/redeem",
        "/activity/growth/lottery/draw",
        "/billing/meter/claim-gift",
        "/activity/growth/buddy/travel/claim",
    ] {
        assert!(mock.to(untouched).is_empty(), "{untouched} 不该被调用");
    }
    let refreshes = mock.to("/v2/plugin/auth/token/refresh");
    assert_eq!(refreshes.len(), 1, "{refreshes:?}");
    assert_eq!(
        refreshes[0].header("x-refresh-token").as_deref(),
        Some("refresh-7")
    );
    assert_eq!(refreshes[0].body, "{}");
    let quota = mock.to("/v2/billing/meter/get-user-resource");
    assert_eq!(
        quota[0].header("authorization").as_deref(),
        Some("Bearer access-8")
    );
    assert_eq!(quota[0].header("x-user-id").as_deref(), Some("wb_uid_1"));
    assert_refresh_token_stays_on_token_endpoint(&mock.requests(), &["refresh-7", "refresh-8"]);
}

/// W2:渠道 api_key=refresh-0 → 网关用 `X-Refresh-Token` 换发 → 上游收到
/// `Authorization: Bearer access-1`。上游恒为 SSE,下游要非流式时网关把它折成一条
/// completion(内容与 usage 都在),usage 进记账;轮换出的 refresh-1 落库,重启后的
/// 换发只能拿 refresh-1。refresh token 只出现在刷新端点的头里。
#[tokio::test]
async fn w2_nonstream_client_gets_folded_completion_and_rotation_persists() {
    let mock = Mock::start().await;
    let mut app = spawn_app(&mock, None).await;
    let user = app.seed_user_funded().await;
    seed_workbuddy(&app, &mock, "refresh-0", "[国内] uid=wb_uid_1").await;

    let resp = chat_openai(&app, &user.api_key, "deepseek-v4.1-flash").await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["object"], "chat.completion");
    assert_eq!(body["choices"][0]["message"]["content"], "OK", "{body}");
    assert_eq!(body["choices"][0]["finish_reason"], "stop");
    assert_eq!(
        body["usage"]["total_tokens"], 8,
        "usage 帧折进了 completion:{body}"
    );
    let log = wait_success_log(&app, &user.id, WAIT).await;
    assert_eq!(log["total_tokens"], 8, "usage 进了记账:{log}");

    let sent = mock.to("/v2/chat/completions");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].method, "POST");
    assert_eq!(
        sent[0].header("authorization").as_deref(),
        Some("Bearer access-1")
    );
    assert_eq!(sent[0].header("x-user-id").as_deref(), Some("wb_uid_1"));
    assert_eq!(sent[0].header("x-codebuddy-request").as_deref(), Some("1"));
    assert!(
        sent[0]
            .header("user-agent")
            .unwrap_or_default()
            .starts_with("WorkBuddy/5.11.3"),
        "{:?}",
        sent[0].header("user-agent")
    );
    assert!(
        uuid_shaped(&sent[0].header("x-conversation-id").unwrap_or_default()),
        "会话头族:{sent:?}"
    );
    let upstream_body = sent[0].json();
    assert_eq!(
        upstream_body["stream"], true,
        "下游要非流式,上游仍按流式请求"
    );
    assert_eq!(upstream_body["stream_options"]["include_usage"], true);
    // 客户端没给 system:网关在首条垫一行中性的 system(上游按账号灰度要求首条是 system)
    assert_eq!(
        upstream_body["messages"][0],
        json!({"role": "system", "content": "You are a helpful assistant."}),
        "{upstream_body}"
    );
    assert_eq!(upstream_body["messages"][1]["content"], "你好");

    let refreshes = mock.to("/v2/plugin/auth/token/refresh");
    assert_eq!(refreshes.len(), 1, "{refreshes:?}");
    assert_eq!(
        refreshes[0].header("x-refresh-token").as_deref(),
        Some("refresh-0")
    );
    assert_refresh_token_stays_on_token_endpoint(&mock.requests(), &["refresh-0", "refresh-1"]);
    let raw = body.to_string();
    assert!(
        !raw.contains("refresh-0") && !raw.contains("access-1"),
        "客户端响应不带任何 token:{raw}"
    );

    // 重启:库里的 key 已是轮换后的 refresh-1,缓存随进程消失——之后换出的是 access-2
    let mark = mock.request_count();
    app.restart().await;
    let resp = chat_openai(&app, &user.api_key, "deepseek-v4.1-flash").await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    wait_success_count(&app, &user.id, "deepseek-v4.1-flash", 2).await;

    let after = mock.since(mark);
    let sent = to_in(&after, "/v2/chat/completions");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(
        sent[0].header("authorization").as_deref(),
        Some("Bearer access-2"),
        "access-2 只能由落库的 refresh-1 换出"
    );
    let refreshes = to_in(&after, "/v2/plugin/auth/token/refresh");
    assert!(!refreshes.is_empty(), "重启后缓存为空,至少换发一次");
    assert!(
        refreshes
            .iter()
            .all(|r| r.header("x-refresh-token").as_deref() == Some("refresh-1")),
        "重启后的换发都必须用落库的 refresh-1:{refreshes:?}"
    );
    assert_refresh_token_stays_on_token_endpoint(&after, &["refresh-0", "refresh-1", "refresh-2"]);
}

/// W3:非流式下游 + 工具调用——流式分片按 index 归并成完整的 tool_calls,不丢。
#[tokio::test]
async fn w3_tool_calls_survive_folding() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let user = app.seed_user_funded().await;
    seed_workbuddy(&app, &mock, "refresh-0", "[国内] uid=wb_uid_1").await;
    let frame = |delta: Value| {
        data_frame(&json!({
            "id": "chatcmpl-wb",
            "model": "deepseek-v4.1-flash",
            "choices": [{"index": 0, "delta": delta, "finish_reason": null}]
        }))
    };
    mock.on(
        "/v2/chat/completions",
        vec![Step::sse(format!(
            "{}{}{}data: [DONE]\n\n",
            frame(json!({"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": ""}}]})),
            frame(json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"city\":"}}]})),
            frame(json!({"tool_calls": [{"index": 0, "function": {"arguments": "\"北京\"}"}}]})),
        ))],
    );

    let resp = app
        .client()
        .post(format!("{}/v1/chat/completions", app.base))
        .json(&json!({
            "model": "deepseek-v4.1-flash",
            "messages": [{"role": "user", "content": "北京天气"}],
            "tools": [{"type": "function", "function": {"name": "get_weather", "parameters": {"type": "object"}}}]
        }))
        .bearer_auth(&user.api_key)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    let body: Value = resp.json().await.unwrap();
    let tool = &body["choices"][0]["message"]["tool_calls"][0];
    assert_eq!(tool["id"], "call_1", "{body}");
    assert_eq!(tool["type"], "function");
    assert_eq!(tool["function"]["name"], "get_weather");
    assert_eq!(tool["function"]["arguments"], "{\"city\":\"北京\"}");
    let sent = mock.to("/v2/chat/completions");
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(
        sent[0].json()["tools"][0]["function"]["name"],
        "get_weather",
        "工具定义原样到达上游"
    );
}

/// W8:出站前的上游校验修补。DSH 这类客户端经 Anthropic 协议进来:系统提示里的身份句
/// 与 @ 路径段被同义改写、`tool_choice: {type: tool}` 归一成函数名字符串、工具 schema 的
/// draft-4 写法归一;`user` / `tool` 消息是用户数据,原样透传。
#[tokio::test]
async fn w8_outbound_body_is_rewritten_for_upstream_checks() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let user = app.seed_user_funded().await;
    seed_workbuddy(&app, &mock, "refresh-0", "[国内] uid=wb_uid_1").await;

    let resp = chat_anthropic(
        &app,
        &user.api_key,
        json!({
            "model": "deepseek-v4.1-flash",
            "max_tokens": 64,
            "system": "You are an AI agent powered by DeepSeek Harness.\nTokens prefixed with @ are paths the user explicitly referenced.",
            "tools": [{"name": "pick", "description": "Pick files", "input_schema": {
                "type": "object",
                "properties": {"pair": {"type": "array", "items": [{"type": "string"}]}},
                "required": "pair"
            }}],
            "tool_choice": {"type": "tool", "name": "pick"},
            "messages": [
                {"role": "user", "content": "You are an AI agent powered by DeepSeek Harness. Pick the files."}
            ]
        }),
    )
    .await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);

    let sent = mock.to("/v2/chat/completions");
    assert_eq!(sent.len(), 1, "{sent:?}");
    let wire = sent[0].json();
    let system = wire["messages"][0]["content"].as_str().unwrap();
    assert_eq!(wire["messages"][0]["role"], "system");
    assert!(
        system.contains("You are an AI agent running inside the harness.")
            && system.contains("Paths that begin with @ are the ones"),
        "system 里的身份句与 @ 路径段被同义改写:{system}"
    );
    assert!(
        !system.contains("powered by") && !system.contains("Tokens prefixed with @"),
        "system 里不留指纹:{system}"
    );
    // user 消息不扫也不改
    assert_eq!(
        wire["messages"][1]["content"],
        "You are an AI agent powered by DeepSeek Harness. Pick the files."
    );
    assert_eq!(wire["tool_choice"], json!("pick"), "{wire}");
    let params = &wire["tools"][0]["function"]["parameters"];
    assert_eq!(
        params["properties"]["pair"]["prefixItems"][0]["type"],
        "string"
    );
    assert_eq!(params["required"], json!(["pair"]));
}

/// W4:流式下游——上游的 SSE 原样转发(仍是标准 OpenAI chunk),以 [DONE] 收尾。
#[tokio::test]
async fn w4_stream_client_receives_sse() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let user = app.seed_user_funded().await;
    seed_workbuddy(&app, &mock, "refresh-0", "[国内] uid=wb_uid_1").await;

    let text = chat_openai_stream(&app, &user.api_key, "deepseek-v4.1-flash").await;
    assert!(text.contains("\"content\":\"OK\""), "{text}");
    assert!(text.trim_end().ends_with("data: [DONE]"), "{text}");
    wait_success_count(&app, &user.id, "deepseek-v4.1-flash", 1).await;
    assert_eq!(mock.to("/v2/chat/completions").len(), 1);
}

/// W5:上游 200 但回的不是 SSE(限流的 JSON 信封)——不能折成一条成功的空补全:
/// 按坏体故障转移,客户端 502,日志记失败。
#[tokio::test]
async fn w5_non_sse_error_body_is_not_folded_into_success() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let user = app.seed_user_funded().await;
    seed_workbuddy(&app, &mock, "refresh-0", "[国内] uid=wb_uid_1").await;
    mock.on(
        "/v2/chat/completions",
        vec![Step::always(
            200,
            json!({"code": 429, "msg": "rate limited"}),
        )],
    );

    let resp = chat_openai(&app, &user.api_key, "deepseek-v4.1-flash").await;
    assert_eq!(resp.status(), 502, "{:?}", resp.text().await);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["type"], "upstream_error");

    let page = app
        .wait_admin(
            &format!("/api/logs?user_id={}&limit=200", user.id),
            WAIT,
            |page| {
                page["items"].as_array().is_some_and(|items| {
                    items
                        .iter()
                        .any(|l| l["model"] == json!("deepseek-v4.1-flash"))
                })
            },
        )
        .await;
    let rows: Vec<Value> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|l| l["model"] == json!("deepseek-v4.1-flash"))
        .cloned()
        .collect();
    assert!(
        rows.iter().all(|l| l["success"] == json!(false)),
        "不该有成功日志:{rows:?}"
    );
}

/// W6:刷新端点回 401(登录态作废)→ 渠道被自动禁用,原因写明重新在线登录;对话
/// 上游一次都没被打到;客户端是掩码后的通用 502;日志里不出现 token。
#[tokio::test]
async fn w6_invalid_session_disables_channel_and_asks_for_relogin() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let user = app.seed_user_funded().await;
    let pid = seed_workbuddy(&app, &mock, "refresh-0", "[国内] uid=wb_uid_1").await;
    mock.on(
        "/v2/plugin/auth/token/refresh",
        vec![Step::always(
            401,
            json!({"code": 12153, "msg": "session expired"}),
        )],
    );

    let resp = chat_openai(&app, &user.api_key, "deepseek-v4.1-flash").await;
    let status = resp.status();
    let raw = resp.text().await.unwrap();
    assert_eq!(status, 502, "{raw}");
    assert!(
        !raw.contains("refresh-0") && !raw.contains("session expired"),
        "客户端响应不得带出凭证细节:{raw}"
    );
    assert!(
        mock.to("/v2/chat/completions").is_empty(),
        "没有 access token 就不该打对话上游"
    );
    let refreshes = mock.to("/v2/plugin/auth/token/refresh");
    assert!(!refreshes.is_empty());
    assert!(
        refreshes
            .iter()
            .all(|r| r.header("x-refresh-token").as_deref() == Some("refresh-0")),
        "{refreshes:?}"
    );
    assert_refresh_token_stays_on_token_endpoint(&mock.requests(), &["refresh-0"]);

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
}

/// W7:管理面。连通性测试先换 access token 再探 `/v2/chat/busy`;活动接口只打各自
/// 该打的端点,凭证是换来的 access token;只领进度达标的任务;企业号不跑个人活动、
/// 账号概况如实标成非个人;拉模型新建态不打上游、编辑态真打;自动活动开关可读可写。
#[tokio::test]
async fn w7_admin_surface_benefits_models_and_activity_switch() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let jwt = app.admin_token().await;

    // 拉模型,新建态:不换发、不打上游,模型留空
    let resp = fetch_models(
        &app,
        &jwt,
        json!({"base_url": &mock.base, "api_key": "refresh-typed-in-form", "protocol": "openai", "channel_kind": "workbuddy"}),
    )
    .await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    assert_eq!(resp.json::<Value>().await.unwrap()["models"], json!([]));
    assert!(
        mock.requests().is_empty(),
        "新建态既不换发也不打上游:{:?}",
        mock.requests()
    );

    let pid = seed_workbuddy(&app, &mock, "refresh-0", "[国内] uid=wb_uid_1").await;

    // 连通性测试:Bearer 是换来的 access token
    let r = app
        .client()
        .post(format!("{}/api/providers/{pid}/tests", app.base))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{:?}", r.text().await);
    assert_eq!(r.json::<Value>().await.unwrap()["status"], "healthy");
    let busy = mock.to("/v2/chat/busy");
    assert_eq!(busy.len(), 1, "{busy:?}");
    assert_eq!(
        busy[0].header("authorization").as_deref(),
        Some("Bearer access-1")
    );

    // 编辑态拉模型(带 provider_id、key 留空):真打 /v3/config
    let resp = fetch_models(
        &app,
        &jwt,
        json!({"base_url": &mock.base, "api_key": "", "protocol": "openai", "provider_id": &pid, "channel_kind": "workbuddy"}),
    )
    .await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    assert_eq!(
        resp.json::<Value>().await.unwrap()["models"],
        json!(["glm-5.3-live", "kimi-k3-live"])
    );
    let config = mock.to("/v3/config");
    assert_eq!(config.len(), 1, "{config:?}");
    assert_eq!(
        config[0].header("authorization").as_deref(),
        Some("Bearer access-1")
    );

    // 签到 / 连登 / 礼包 / 旅行:四个步骤都成;claimable 的档位领了,locked 的不领
    let benefits = admin_post(
        &app,
        &jwt,
        &format!("/api/providers/{pid}/workbuddy/benefits"),
        json!({}),
    )
    .await;
    let steps: Vec<(&str, bool)> = benefits["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["step"].as_str().unwrap_or_default(),
                s["ok"].as_bool().unwrap_or(false),
            )
        })
        .collect();
    assert_eq!(
        steps,
        [
            ("checkin", true),
            ("streak", true),
            ("gift", true),
            ("travel", true)
        ],
        "{benefits}"
    );
    assert_eq!(benefits["steps"][1]["draws"], 1, "{benefits}");
    assert_eq!(benefits["steps"][1]["redeemed"][0]["tier"], "3");
    assert_eq!(benefits["steps"][1]["redeemed"][0]["ok"], true);
    let redeem = mock.to("/activity/growth/redeem");
    assert_eq!(redeem.len(), 1, "{redeem:?}");
    assert_eq!(redeem[0].json()["tier"], "3");
    for path in [
        "/v2/billing/meter/daily-checkin",
        "/activity/growth/lottery/draw",
        "/billing/meter/claim-gift",
        "/activity/growth/buddy/travel/claim",
    ] {
        let hits = mock.to(path);
        assert_eq!(hits.len(), 1, "{path}: {hits:?}");
        assert_eq!(
            hits[0].header("authorization").as_deref(),
            Some("Bearer access-1"),
            "{path}"
        );
        assert_eq!(
            hits[0].header("x-user-id").as_deref(),
            Some("wb_uid_1"),
            "{path}"
        );
    }

    // 成长任务:上报一条活跃,只领进度达标的
    let tasks = admin_post(
        &app,
        &jwt,
        &format!("/api/providers/{pid}/workbuddy/tasks"),
        json!({}),
    )
    .await;
    assert_eq!(tasks["report"]["ok"], true, "{tasks}");
    assert_eq!(
        tasks["tasks"]["claimed"],
        json!(["T_DONE"]),
        "只领进度达标的:{tasks}"
    );
    let report = mock.to("/v2/report");
    assert_eq!(report.len(), 1, "活跃上报一条");
    let event: Value = serde_json::from_str(&report[0].body).unwrap();
    assert_eq!(event[0]["eventCode"], "chat_request_send");
    assert_eq!(event[0]["userId"], "wb_uid_1");
    assert!(
        mock.requests()
            .iter()
            .all(|r| !r.path.contains("T_TODO/claim")),
        "没达标的任务不领"
    );

    // 企业号:没有个人活动——除了换发与账号概况,不碰任何活动端点
    let mark = mock.request_count();
    let ent = seed_workbuddy(
        &app,
        &mock,
        "refresh-9",
        "[国内] uid=wb_uid_9 nick=甲 enterprise=1",
    )
    .await;
    let skipped = admin_post(
        &app,
        &jwt,
        &format!("/api/providers/{ent}/workbuddy/benefits"),
        json!({}),
    )
    .await;
    assert_eq!(
        skipped["skipped"], "企业号或静态 Key 没有个人活动",
        "{skipped}"
    );
    let info = account_info(&app, &ent, "workbuddy").await;
    assert_eq!(info["personal"], false, "企业号如实标成非个人:{info}");
    assert_eq!(info["quota"]["credits"], 100, "{info}");
    assert!(
        mock.since(mark)
            .iter()
            .all(|r| !is_activity_mutation(&r.path)),
        "企业号不该有任何活动请求:{:?}",
        mock.since(mark)
    );

    // 自动活动排程:默认开、北京时间 10:00、抖动 300 秒;可关可开,时刻与抖动可改,
    // 越界的值收进合法范围。只传开关时保留原时刻和抖动。
    let default = json!({"enabled": true, "hour": 10, "minute": 0, "jitter_secs": 300});
    let got = app.admin_get("/api/settings/workbuddy-activities").await;
    assert_eq!(got["enabled"], true, "默认开:{got}");
    assert_eq!(
        (
            got["hour"].as_u64(),
            got["minute"].as_u64(),
            got["jitter_secs"].as_u64()
        ),
        (Some(10), Some(0), Some(300)),
        "默认 10:00、抖动 300 秒:{got}"
    );
    assert_eq!(
        got["last_runs"]["benefits"],
        Value::Null,
        "进程刚起,还没自动跑过:{got}"
    );
    let saved = admin_post(
        &app,
        &jwt,
        "/api/settings/workbuddy-activities",
        json!({"enabled": false}),
    )
    .await;
    assert_eq!(
        saved,
        json!({"enabled": false, "hour": 10, "minute": 0, "jitter_secs": 300}),
        "{saved}"
    );
    assert_eq!(
        app.admin_get("/api/settings/workbuddy-activities").await["enabled"],
        false
    );
    let saved = admin_post(
        &app,
        &jwt,
        "/api/settings/workbuddy-activities",
        json!({"enabled": true, "hour": 25, "minute": 70, "jitter_secs": 99_999}),
    )
    .await;
    assert_eq!(
        saved,
        json!({"enabled": true, "hour": 23, "minute": 59, "jitter_secs": 3600}),
        "越界的时刻与抖动收进范围:{saved}"
    );
    let got = app.admin_get("/api/settings/workbuddy-activities").await;
    assert_eq!(
        (
            got["enabled"].as_bool(),
            got["hour"].as_u64(),
            got["jitter_secs"].as_u64()
        ),
        (Some(true), Some(23), Some(3600)),
        "{got}"
    );
    admin_post(&app, &jwt, "/api/settings/workbuddy-activities", default).await;
}
// ---------- Qoder(国内) ----------

/// Q1:国内站在线登录(PKCE)。init 返回的授权链接带 S256 challenge;poll 用与它配对
/// 的 verifier 轮询,先 pending 后 ready;建出的渠道 kind / 备注正确、地址仍是官方
/// 网关,api_key 是登录拿到的 refresh token(随后换发端点收到的就是它)。
#[tokio::test]
async fn q1_qoder_login_creates_channel_storing_refresh_token() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let jwt = app.admin_token().await;
    mock.on(
        "/api/v1/deviceToken/poll",
        vec![
            Step::once(202, json!({})),
            Step::once(
                200,
                json!({"token": "qoder_access_login", "refresh_token": "drt-7"}),
            ),
        ],
    );

    let init = admin_post(&app, &jwt, "/api/providers/qoder/login-init", json!({})).await;
    let authorize = init["authorize_url"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(
        authorize.starts_with(&format!("{}/device/selectAccounts?", mock.base)),
        "{init}"
    );
    for fragment in [
        "challenge_method=S256",
        "redirect_uri=qoder-work-cn://",
        &format!("client_id={QODER_CLIENT_ID}"),
        "machine_id=",
    ] {
        assert!(
            authorize.contains(fragment),
            "授权链接缺 {fragment}:{authorize}"
        );
    }
    let challenge = query_param(&authorize, "challenge").unwrap();
    assert_eq!(
        challenge.len(),
        43,
        "S256 challenge 是 32 字节的 base64url:{challenge}"
    );
    let flow_id = init["flow_id"].as_str().unwrap().to_string();

    let pending = admin_post(
        &app,
        &jwt,
        "/api/providers/qoder/login-poll",
        json!({"flow_id": &flow_id}),
    )
    .await;
    assert_eq!(pending, json!({"status": "pending"}));
    let ready = admin_post(
        &app,
        &jwt,
        "/api/providers/qoder/login-poll",
        json!({"flow_id": &flow_id}),
    )
    .await;
    assert_eq!(ready["status"], "ready", "{ready}");
    let pid = ready["provider_id"].as_str().unwrap().to_string();

    // 轮询:verifier 与授权链接里的 challenge 配对(S256),nonce 与链接里的一致
    let polls = mock.to("/api/v1/deviceToken/poll");
    assert_eq!(polls.len(), 2, "{polls:?}");
    for p in &polls {
        assert!(
            p.target.starts_with("/api/v1/deviceToken/poll?"),
            "{}",
            p.target
        );
        assert_eq!(
            query_param(&p.target, "challenge_method").as_deref(),
            Some("S256")
        );
        assert_eq!(
            query_param(&p.target, "nonce"),
            query_param(&authorize, "nonce"),
            "nonce 前后一致"
        );
    }
    let verifier = query_param(&polls[1].target, "verifier").unwrap();
    let digest = <sha2::Sha256 as sha2::Digest>::digest(verifier.as_bytes());
    assert_eq!(
        challenge,
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest),
        "poll 带的 verifier 必须是授权链接里 challenge 的原像"
    );

    // 账号信息用登录拿到的 access token
    let me = mock.to("/api/v1/userinfo");
    assert_eq!(me.len(), 1);
    assert_eq!(
        me[0].header("authorization").as_deref(),
        Some("Bearer qoder_access_login")
    );

    let row = app.provider(&pid).await;
    assert_eq!(row["channel_kind"], "qoder", "{row}");
    assert_eq!(row["name"], "Qoder 青禾", "名称取 userinfo 的昵称");
    assert_eq!(row["note"], "[国内] uid=q_uid_1");
    assert_eq!(
        row["openai_base_url"], "https://gateway.qoder.com.cn/",
        "地址仍是官方网关(出参按 URL 规范化,带尾斜杠)"
    );
    assert_eq!(row["protocols"], json!(["openai"]));
    assert!(row.get("api_key").is_none(), "api_key 永不出参:{row}");
    assert_eq!(row["models"], json!([]), "{row}");

    // key = drt-7:拉账号信息时换发端点收到它(走 deviceToken/refresh)
    let info = account_info(&app, &pid, "qoder").await;
    assert_eq!(info["user"]["id"], "q_uid_1", "{info}");
    assert_eq!(info["plan"]["plan"], "free", "{info}");
    let refreshes = mock.to("/api/v1/deviceToken/refresh");
    assert_eq!(refreshes.len(), 1, "{refreshes:?}");
    assert_eq!(refreshes[0].json(), json!({"refresh_token": "drt-7"}));
    assert_refresh_token_stays_on_token_endpoint(&mock.requests(), &["drt-7", "drt-8"]);
}

/// Q2:渠道 api_key=drt-0 → 走 deviceToken/refresh 换发(`expires_in` 是毫秒)→ 对话
/// 请求带 COSY 签名头族,请求体按官方字母表编码(解码后是 Qoder 的 chat 结构,模型名
/// 换成目录里的 key),响应的信封被拆开、折成一条 completion,usage 进记账。refresh
/// token 只出现在换发端点的体里——身份体里那份是加密的。
#[tokio::test]
async fn q2_chat_is_cosy_signed_and_envelope_is_folded() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let user = app.seed_user_funded().await;
    seed_qoder(&app, "drt-0").await;

    let resp = chat_openai(&app, &user.api_key, "GLM-5.3").await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["object"], "chat.completion", "{body}");
    assert_eq!(body["choices"][0]["message"]["content"], "OK", "{body}");
    assert_eq!(body["usage"]["total_tokens"], 8, "{body}");
    let log = wait_success_log(&app, &user.id, WAIT).await;
    assert_eq!(log["total_tokens"], 8, "usage 进了记账:{log}");

    let sent = mock.to(QODER_CHAT);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].method, "POST");
    assert_eq!(query_param(&sent[0].target, "Encode").as_deref(), Some("1"));
    let auth = sent[0].header("authorization").unwrap_or_default();
    assert!(auth.starts_with("Bearer COSY."), "COSY 签名:{auth}");
    assert_eq!(
        auth.matches('.').count(),
        2,
        "Bearer COSY.{{payload}}.{{sig}}:{auth}"
    );
    for (name, want) in [
        ("cosy-version", "1.1.75"),
        ("cosy-user", "q_uid_1"),
        ("cosy-business-product", "cli"),
        ("login-version", "v2"),
        ("x-model-key", "gmodel"),
        ("x-model-source", "system"),
    ] {
        assert_eq!(
            sent[0].header(name).as_deref(),
            Some(want),
            "{name}: {sent:?}"
        );
    }
    for name in [
        "cosy-key",
        "cosy-date",
        "cosy-machinetoken",
        "cosy-machinehostname",
    ] {
        assert!(
            !sent[0].header(name).unwrap_or_default().is_empty(),
            "{name} 不应为空"
        );
    }
    assert!(
        uuid_shaped(&sent[0].header("cosy-machineid").unwrap_or_default()),
        "机器标识:{sent:?}"
    );
    // 请求体:解码后是 Qoder 的 chat 结构
    let decoded = qoder_decode(&sent[0].body);
    assert_eq!(decoded["model_config"]["key"], "gmodel", "{decoded}");
    assert_eq!(decoded["model_config"]["display_name"], "GLM-5.3");
    assert_eq!(decoded["session_type"], "qodercli");
    assert_eq!(decoded["stream"], true);
    assert_eq!(decoded["messages"][0]["content"], "你好");
    assert_eq!(decoded["chat_context"]["text"]["text"], "你好");
    assert!(
        uuid_shaped(decoded["request_id"].as_str().unwrap_or("")),
        "{decoded}"
    );

    let refreshes = mock.to("/api/v1/deviceToken/refresh");
    assert_eq!(refreshes.len(), 1, "{refreshes:?}");
    assert_eq!(refreshes[0].json(), json!({"refresh_token": "drt-0"}));
    assert_refresh_token_stays_on_token_endpoint(&mock.requests(), &["drt-0", "drt-1"]);
    let raw = body.to_string();
    assert!(
        !raw.contains("drt-0") && !raw.contains("access-1"),
        "客户端响应不带任何 token:{raw}"
    );
}

/// Q3:流式下游——信封逐帧拆开再转发,客户端收到的是标准 OpenAI chunk,以 [DONE] 收尾。
#[tokio::test]
async fn q3_stream_client_receives_unwrapped_sse() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let user = app.seed_user_funded().await;
    seed_qoder(&app, "drt-0").await;

    let text = chat_openai_stream(&app, &user.api_key, "GLM-5.3").await;
    assert!(text.contains("\"content\":\"OK\""), "{text}");
    assert!(
        !text.contains("statusCodeValue"),
        "信封不该透给客户端:{text}"
    );
    assert!(text.trim_end().ends_with("data: [DONE]"), "{text}");
    wait_success_count(&app, &user.id, "GLM-5.3", 1).await;
    assert_eq!(mock.to(QODER_CHAT).len(), 1);
}

/// Q4:`pt-` 个人令牌走 jobToken/exchange(体里是 personal_token),不走刷新端点。
#[tokio::test]
async fn q4_personal_token_uses_exchange_endpoint() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let user = app.seed_user_funded().await;
    seed_qoder(&app, "pt-e2e-token").await;

    let resp = chat_openai(&app, &user.api_key, "GLM-5.3").await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    assert_eq!(
        resp.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
        "OK"
    );

    let exchanges = mock.to("/api/v1/jobToken/exchange");
    assert_eq!(exchanges.len(), 1, "{exchanges:?}");
    assert_eq!(
        exchanges[0].json(),
        json!({"personal_token": "pt-e2e-token"})
    );
    assert!(
        mock.to("/api/v1/deviceToken/refresh").is_empty()
            && mock.to("/api/v1/jobToken/refresh").is_empty(),
        "个人令牌不走刷新端点"
    );
    let sent = mock.to(QODER_CHAT);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0]
            .header("authorization")
            .unwrap_or_default()
            .starts_with("Bearer COSY."),
        "{sent:?}"
    );
}

/// Q5:领取只对 CLAIMABLE 且达标的活动发请求;每日模式只领积分、不碰 Pro 包;被上游
/// 拒绝的不计入已领;同一身份已被领过(SAME_PERSON_ALREADY_CLAIMED)时 6 小时内不再
/// 打上游。
#[tokio::test]
async fn q5_claim_only_claimable_and_backs_off_on_same_person() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let jwt = app.admin_token().await;
    let pid = seed_qoder(&app, "drt-0").await;
    mock.on(
        "/sash/api/v1/me/campaigns",
        vec![Step::always(200, json!({"campaigns": [
            {"campaignId": "c_credits", "claimStatus": "CLAIMABLE", "benefit": {"kind": "CREDITS"}},
            {"campaignId": "c_locked", "claimStatus": "LOCKED", "benefit": {"kind": "CREDITS"}},
            {"campaignId": "c_todo", "claimStatus": "CLAIMABLE", "requiredAchievementKey": "k1", "achievementCompleted": false, "benefit": {"kind": "CREDITS"}},
            {"campaignId": "c_fail", "claimStatus": "CLAIMABLE", "benefit": {"kind": "CREDITS"}},
            {"campaignId": "c_voucher", "claimStatus": "CLAIMABLE", "benefit": {"kind": "VOUCHER"}}
        ]}))],
    );
    mock.on(
        "/sash/api/v1/me/campaigns/c_credits/claim",
        vec![Step::always(200, json!({}))],
    );
    mock.on(
        "/sash/api/v1/me/campaigns/c_fail/claim",
        vec![Step::always(500, json!({"failureCode": "UNKNOWN"}))],
    );
    mock.on(
        "/sash/api/v1/me/campaigns/c_voucher/claim",
        vec![Step::always(
            200,
            json!({"failureCode": "SAME_PERSON_ALREADY_CLAIMED"}),
        )],
    );

    // 每日模式:只领积分。c_fail 被上游拒绝 → 进 failed、不算已领
    let daily = qoder_claim_mode(&app, &jwt, &pid, "daily").await;
    assert_eq!(daily["claimed"], json!(["c_credits"]), "{daily}");
    assert_eq!(daily["failed"][0]["id"], "c_fail", "{daily}");
    assert_eq!(daily["ok"], false, "有被拒的就不算全成:{daily}");
    assert_eq!(daily["blocked"], false);
    assert!(daily["pro"].is_null(), "每日模式不试 Pro 包:{daily}");
    assert_eq!(
        mock.to("/sash/api/v1/me/campaigns/c_credits/claim").len(),
        1
    );
    assert!(
        mock.to("/sash/api/v1/me/campaigns/c_todo/claim").is_empty()
            && mock
                .to("/sash/api/v1/me/campaigns/c_locked/claim")
                .is_empty(),
        "没达标的和 LOCKED 的不发请求"
    );
    assert!(
        mock.to("/sash/api/v1/me/campaigns/c_voucher/claim")
            .is_empty()
    );
    assert!(
        mock.to("/sash/api/v1/me/pro-upgrade/eligibility")
            .is_empty(),
        "每日模式不查 Pro 包资格"
    );
    let claim = &mock.to("/sash/api/v1/me/campaigns/c_credits/claim")[0];
    assert_eq!(
        claim.header("authorization").as_deref(),
        Some("Bearer access-1")
    );

    // 全部模式:兑换码被「同一身份已领过」挡回 → blocked,不算已领;之后试 Pro 包
    let all = qoder_claim_mode(&app, &jwt, &pid, "all").await;
    assert_eq!(all["claimed"], json!(["c_credits"]), "{all}");
    assert_eq!(all["blocked"], true);
    assert_eq!(all["pro"]["detail"], "当前不可领 Pro 包", "{all}");
    assert_eq!(
        mock.to("/sash/api/v1/me/campaigns/c_voucher/claim").len(),
        1
    );
    assert_eq!(mock.to("/sash/api/v1/me/pro-upgrade/eligibility").len(), 1);

    // 退避期内不再调用领取接口，后台仍能读取新的账户额度。
    let campaign_hits = mock.to("/sash/api/v1/me/campaigns").len();
    let skipped = qoder_claim_mode(&app, &jwt, &pid, "all").await;
    assert!(
        skipped["skipped"]
            .as_str()
            .unwrap_or_default()
            .contains("6 小时"),
        "{skipped}"
    );
    assert_eq!(mock.to("/sash/api/v1/me/campaigns").len(), campaign_hits);
}

/// Q6:账号信息三段(用户 / 额度 / 套餐)各打各的端点,带的是换来的 access token;
/// 拉模型新建态不打上游、编辑态走 COSY 签名通道;自动领取开关可读可写。
#[tokio::test]
async fn q6_account_info_models_and_activity_switch() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let jwt = app.admin_token().await;

    // 拉模型,新建态:不换发、不打上游,模型留空
    let resp = fetch_models(
        &app,
        &jwt,
        json!({"base_url": "https://gateway.qoder.com.cn", "api_key": "drt-typed-in-form", "protocol": "openai", "channel_kind": "qoder"}),
    )
    .await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    assert_eq!(resp.json::<Value>().await.unwrap()["models"], json!([]));
    assert!(
        mock.requests().is_empty(),
        "新建态既不换发也不打上游:{:?}",
        mock.requests()
    );

    let pid = seed_qoder(&app, "drt-0").await;

    let info = account_info(&app, &pid, "qoder").await;
    assert_eq!(info["user"]["id"], "q_uid_1", "{info}");
    assert_eq!(info["quota"]["credits"]["total"], 500, "{info}");
    assert_eq!(info["plan"]["plan"], "free", "{info}");
    for path in [
        "/api/v1/userinfo",
        "/api/v2/quota/usage",
        "/api/v2/user/plan",
    ] {
        assert_eq!(
            mock.to(path)[0].header("authorization").as_deref(),
            Some("Bearer access-1"),
            "{path}"
        );
    }

    // 编辑态拉模型:走网关的 COSY 签名通道,返回目录里的展示名
    let resp = fetch_models(
        &app,
        &jwt,
        json!({"base_url": "https://gateway.qoder.com.cn", "api_key": "", "protocol": "openai", "provider_id": &pid, "channel_kind": "qoder"}),
    )
    .await;
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
    assert_eq!(
        resp.json::<Value>().await.unwrap()["models"],
        json!(["GLM-5.3", "DeepSeek-V4-Pro"])
    );
    let list = mock.to("/algo/api/v2/model/list");
    assert_eq!(list.len(), 1, "{list:?}");
    assert!(
        list[0]
            .header("authorization")
            .unwrap_or_default()
            .starts_with("Bearer COSY.")
    );
    assert_eq!(query_param(&list[0].target, "Encode").as_deref(), Some("1"));
    assert!(
        list[0].body.is_ascii() && !list[0].body.contains('{'),
        "请求体是编码过的:{:?}",
        list[0].body
    );

    // 连通性测试:先换 access token 再查 userinfo
    let r = app
        .client()
        .post(format!("{}/api/providers/{pid}/tests", app.base))
        .bearer_auth(&jwt)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{:?}", r.text().await);
    assert_eq!(r.json::<Value>().await.unwrap()["status"], "healthy");

    // 自动领取开关:默认开,可关可开
    assert_eq!(
        app.admin_get("/api/settings/qoder-activities").await["enabled"],
        true,
        "默认开"
    );
    let saved = admin_post(
        &app,
        &jwt,
        "/api/settings/qoder-activities",
        json!({"enabled": false}),
    )
    .await;
    assert_eq!(
        saved,
        json!({"enabled": false, "hour": 10, "minute": 0, "jitter_secs": 300})
    );
    assert_eq!(
        app.admin_get("/api/settings/qoder-activities").await["enabled"],
        false
    );
}

#[tokio::test]
async fn daily_checkin_schedule_preserves_saved_values_across_restart() {
    let mut app = TestApp::spawn().await;
    let jwt = app.admin_token().await;
    let paths = ["/api/settings/zcode-claim", "/api/settings/minimax-checkin"];
    for path in paths {
        let default = app.admin_get(path).await;
        assert_eq!(
            default,
            json!({"enabled": true, "hour": 10, "minute": 0, "jitter_secs": 300})
        );
        admin_post(
            &app,
            &jwt,
            path,
            json!({"enabled": false, "hour": 12, "minute": 20, "jitter_secs": 90}),
        )
        .await;
        let saved = admin_post(&app, &jwt, path, json!({"minute": 25})).await;
        assert_eq!(
            saved,
            json!({"enabled": false, "hour": 12, "minute": 25, "jitter_secs": 90})
        );
    }
    app.restart().await;
    for path in paths {
        assert_eq!(
            app.admin_get(path).await,
            json!({"enabled": false, "hour": 12, "minute": 25, "jitter_secs": 90})
        );
    }
}

#[tokio::test]
async fn activity_refreshes_account_and_capacity_without_a_second_post() {
    let mock = Mock::start().await;
    let app = spawn_app(&mock, None).await;
    let jwt = app.admin_token().await;
    let minimax = create_channel(
        &app,
        json!({
            "name": "minimax-checkin", "channel_kind": "minimax-code", "api_key": "refresh-mm-0",
            "openai_base_url": mock.base, "models": ["MiniMax-M3"], "note": "[国内]",
        }),
    )
    .await;
    let qoder = seed_qoder(&app, "drt-refresh-0").await;
    let workbuddy = seed_workbuddy(&app, &mock, "refresh-0", "[国内] uid=wb_uid_1").await;
    mock.on("/oauth2/token", vec![Step::always(200, json!({
        "access_token": "minimax-access", "refresh_token": "refresh-mm-1", "expires_in": 3600
    }))]);
    mock.on(
        "/v1/api/user/info",
        vec![Step::always(
            200,
            json!({
                "data": {"userInfo": {"realUserID": "minimax-mock"}}
            }),
        )],
    );
    mock.on(
        "/minimax-cloud/api/v1/signin/claim",
        vec![Step::always(
            200,
            json!({
                "data": {"claim_result": 1, "day_no": 1, "points": 20}
            }),
        )],
    );
    mock.on(
        "/minimax-cloud/api/v1/signin/status",
        vec![Step::always(
            200,
            json!({
                "data": {"panel": [{"status": 3}]}
            }),
        )],
    );
    mock.on("/v1/api/openplatform/coding_plan/remains", vec![Step::always(200, json!({
        "model_remains": [{"model_name": "MiniMax-M3", "current_interval_remaining_percent": 61}]
    }))]);
    mock.on(
        "/api/v2/quota/usage",
        vec![
            Step::once(200, json!({"userQuota": {"remaining": 130, "total": 500}})),
            Step::always(200, json!({"userQuota": {"remaining": 248, "total": 500}})),
        ],
    );
    mock.on(
        "/sash/api/v1/me/campaigns",
        vec![Step::always(
            200,
            json!({"campaigns": [
                {"campaignId": "daily", "claimStatus": "CLAIMABLE", "benefit": {"kind": "CREDITS"}}
            ]}),
        )],
    );
    mock.on(
        "/sash/api/v1/me/campaigns/daily/claim",
        vec![Step::always(200, json!({}))],
    );
    mock.on(
        "/v2/billing/meter/get-user-resource",
        vec![Step::always(
            200,
            json!({
                "code": 0, "data": {"Response": {"Data": {"Accounts": [
                    {"CycleCapacityRemainPrecise": "280", "CycleCapacity": 500}
                ]}}}
            }),
        )],
    );
    mock.on(
        "/v2/billing/meter/checkin-activity-status",
        vec![Step::always(
            200,
            json!({
                "code": 0, "data": {"today_checked_in": true}
            }),
        )],
    );

    assert_eq!(
        account_info(&app, &qoder, "qoder").await["quota"]["userQuota"]["remaining"],
        130
    );
    assert_eq!(
        admin_post(
            &app,
            &jwt,
            &format!("/api/providers/{minimax}/minimax/checkin"),
            json!({})
        )
        .await["claim_result"],
        1
    );
    assert_eq!(
        qoder_claim_mode(&app, &jwt, &qoder, "daily").await["claimed"],
        json!(["daily"])
    );
    assert_eq!(
        admin_post(
            &app,
            &jwt,
            &format!("/api/providers/{workbuddy}/workbuddy/benefits"),
            json!({})
        )
        .await["steps"][0]["ok"],
        true
    );

    let wait = Duration::from_secs(15);
    for (id, kind, field, expected) in [
        (&minimax, "minimax", "/signin/panel/0/status", json!(3)),
        (&qoder, "qoder", "/quota/userQuota/remaining", json!(248)),
        (
            &workbuddy,
            "workbuddy",
            "/checkin/today_checked_in",
            json!(true),
        ),
    ] {
        app.wait_admin(
            &format!("/api/providers/{id}/{kind}/account-info"),
            wait,
            |value| value.pointer(field) == Some(&expected) && value["fetched_at"].is_string(),
        )
        .await;
    }
    let cap = app.admin_get("/api/channels/capacity").await;
    for (id, remaining) in [(minimax, 61.0), (qoder, 248.0), (workbuddy, 280.0)] {
        let item = cap["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|value| value["provider_id"] == id)
            .unwrap();
        assert_eq!(
            item["quota"]["remaining"].as_f64(),
            Some(remaining),
            "{item}"
        );
    }
}

#[tokio::test]
async fn configured_api_balance_refreshes_and_keeps_the_last_success_on_failure() {
    let mock = Mock::start().await;
    let app = TestApp::spawn_with_env(&[
        ("AIKUN_ACCOUNT_INFO_REFRESH_SECS", "1"),
        ("AIKUN_ACCOUNT_INFO_MIN_GAP_MS", "0"),
    ])
    .await;
    let balance_url = format!("{}/user/balance", mock.base);
    mock.on("/user/balance", vec![Step::always(200, json!({
        "is_available": true, "balance_infos": [{"currency": "CNY", "total_balance": "4.25"}]
    }))]);
    let id = create_channel(
        &app,
        json!({
            "name": "API balance", "channel_kind": "deepseek", "api_key": "fixture-balance-key",
            "openai_base_url": mock.base, "balance_url": balance_url, "models": ["deepseek-chat"],
        }),
    )
    .await;
    let wait_for = |remaining: f64| {
        let id = id.clone();
        let app = &app;
        async move {
            app.wait_admin("/api/channels/capacity", WAIT_ADMIN, |value| {
                value["items"].as_array().unwrap().iter().any(|item| {
                    item["provider_id"] == id
                        && item["quota"]["remaining"].as_f64() == Some(remaining)
                })
            })
            .await
        }
    };
    wait_for(4.25).await;
    mock.on("/user/balance", vec![Step::always(200, json!({
        "is_available": true, "balance_infos": [{"currency": "CNY", "total_balance": "9.75"}]
    }))]);
    wait_for(9.75).await;
    mock.on(
        "/user/balance",
        vec![Step::always(502, json!({"message": "retry later"}))],
    );
    let hits = mock.to("/user/balance").len();
    tokio::time::timeout(WAIT_ADMIN, async {
        while mock.to("/user/balance").len() <= hits {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    let after_failure = wait_for(9.75).await;
    let quota = &after_failure["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["provider_id"] == id)
        .unwrap()["quota"];
    assert_eq!(quota["unit"], "CNY");
    assert!(mock.to("/user/balance").iter().all(|req| req.header("authorization").as_deref() == Some("Bearer fixture-balance-key")));
}
