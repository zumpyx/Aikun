//! ZCode PAT(订阅鉴权的短期令牌)的 401 恢复,端到端。
//!
//! 2026-12-22 实录:PAT 约 30 分钟一过期,而网关固定缓存 30 分钟、不看签发响应里
//! 的 `expiresIn`,被 401 拒绝后也不重签——每个周期末尾两条 ZCode 渠道同一秒 401
//! 被自动禁用,GLM 请求成片 503「no available provider」,等周期模型实测重签才恢复。
//!
//! 模拟服务按路径分发(通用的 `MockUpstream` 只会按队列回放):BigModel 签发链三步
//! 校验业务 token 的形态,ultra 端点按请求头里带的是哪枚 PAT 决定 401 还是 200。
//! 进程用 AIKUN_ZCODE_BM_ORIGIN 把签发链指过来,不碰真实 BigModel。

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use common::{ProviderSeed, TestApp, wait_success_log};
use serde_json::{Value, json};

/// 渠道侧表里的 BigModel 业务 token。
const BM: &str = "bm-token-1";
const WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, Default)]
struct ZsState {
    /// 全部请求:(方法, 路径)。
    hits: Vec<(String, String)>,
    /// 每次签发:(路径, authorization 头)。
    issues: Vec<(String, String)>,
    /// 每次模型请求:(x-coding-plan-api-key, authorization)。
    chats: Vec<(String, String)>,
}

#[derive(Clone)]
struct ZcodeMock {
    base: String,
    state: Arc<Mutex<ZsState>>,
}

impl ZcodeMock {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(ZsState::default()));
        let app = axum::Router::new()
            .fallback(axum::routing::any(zs_handler))
            .with_state(state.clone());
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            base: format!("http://127.0.0.1:{port}"),
            state,
        }
    }

    fn snapshot(&self) -> ZsState {
        self.state.lock().unwrap().clone()
    }
}

fn header(headers: &axum::http::HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

async fn zs_handler(
    State(st): State<Arc<Mutex<ZsState>>>,
    req: axum::extract::Request,
) -> Response {
    let method = req.method().to_string();
    let path = req.uri().path().to_string();
    let auth = header(req.headers(), "authorization");
    let cpak = header(req.headers(), "x-coding-plan-api-key");
    let body = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .unwrap_or_default();
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let mut st = st.lock().unwrap();
    st.hits.push((method.clone(), path.clone()));
    let (status, out) = match (method.as_str(), path.as_str()) {
        // 1) 组织 / 项目定位:裸业务 token(Bearer 会被误判成登录失效)
        ("GET", "/api/biz/customer/getCustomerInfo") if auth == BM => (
            200,
            json!({"code": 200, "data": {"organizations": [{
                "organizationId": "org-1", "organizationName": "默认组织",
                "projects": [{"projectId": "proj-1", "projectName": "默认项目"}]
            }]}}),
        ),
        // 2) API Key 列表:裸业务 token,已有 zcode-api-key
        ("GET", "/api/biz/v1/organization/org-1/projects/proj-1/api_keys") if auth == BM => (
            200,
            json!({"code": 200, "data": {"total": 1, "data": [
                {"name": "zcode-api-key", "apiKey": "key-1"}
            ]}}),
        ),
        // 3) 签发 PAT:Bearer 业务 token;第 n 次签发回 pat-n
        ("POST", "/api/biz/v1/organization/org-1/projects/proj-1/api_keys/key-1/access_tokens")
            if auth == format!("Bearer {BM}") && parsed["clientType"] == "zcode" =>
        {
            st.issues.push((path.clone(), auth.clone()));
            (
                200,
                json!({"code": 200, "data": {
                    "enable": true,
                    "accessToken": format!("pat-{}", st.issues.len()),
                    "tokenType": "Bearer", "expiresIn": 1800
                }}),
            )
        }
        // 模型请求(ultra 路径):第一枚 PAT 被上游拒(提前吊销 / 本地时效算错),
        // 之后签的都认。
        ("POST", "/api/v1/ultra/anthropic/v1/messages") => {
            st.chats.push((cpak.clone(), auth.clone()));
            if cpak == "pat-1" {
                (
                    401,
                    json!({"error": {
                        "message": "Authorization Token已过期，请重新生成/获取。", "type": "1003"
                    }}),
                )
            } else {
                (
                    200,
                    json!({
                        "id": "msg_mock", "type": "message", "role": "assistant", "model": "GLM-5.4",
                        "content": [{"type": "text", "text": "OK"}],
                        "stop_reason": "end_turn",
                        "usage": {"input_tokens": 5, "output_tokens": 3}
                    }),
                )
            }
        }
        // 健康探测:2xx 即健康
        ("GET", "/api/v1/client/configs") => (200, json!({})),
        _ => (404, json!({"code": 404, "msg": "no mock route"})),
    };
    (StatusCode::from_u16(status).unwrap(), Json(out)).into_response()
}

async fn chat(app: &TestApp, api_key: &str) -> (u16, Value) {
    let resp = app
        .client()
        .post(format!("{}/v1/chat/completions", app.base))
        .json(&json!({"model": "GLM-5.4", "messages": [{"role": "user", "content": "hi"}]}))
        .bearer_auth(api_key)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    (status, body)
}

#[tokio::test]
async fn zcode_pat_rejected_with_401_is_reissued_and_request_retried() {
    let mock = ZcodeMock::start().await;
    let app = TestApp::spawn_with_env(&[("AIKUN_ZCODE_BM_ORIGIN", mock.base.as_str())]).await;
    let user = app.seed_user_funded().await;
    let pid = app
        .seed_provider(&ProviderSeed {
            name: "zcode-pat",
            protocol: "anthropic",
            base_url: &mock.base,
            models: &["GLM-5.4"],
            api_key: "fake-zcode-jwt-token",
            ..ProviderSeed::default()
        })
        .await;
    // 渠道类型 + 国内标记(走 ultra 路径),与正式渠道同形
    let admin = app.admin_token().await;
    let r = app
        .client()
        .patch(format!("{}/api/providers/{pid}", app.base))
        .bearer_auth(&admin)
        .json(&json!({"channel_kind": "zcode", "note": "[国内] PAT 时效"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200, "PATCH kind=zcode: {:?}", r.text().await);
    // 业务 token 落侧表(明文入库:读取侧对不带加密前缀的值原样返回)
    let pool = app.db_pool().await;
    pool.client()
        .await
        .unwrap()
        .execute(
            "INSERT INTO zcode_oauth (provider_id, business_token, refreshed_at)
             VALUES ($1, $2, now())
             ON CONFLICT (provider_id) DO UPDATE SET
                 business_token = EXCLUDED.business_token,
                 refreshed_at = now()",
            &[&pid, &BM.to_string()],
        )
        .await
        .unwrap();
    pool.close();

    // ---- 请求:pat-1 被 401 → 丢弃重签 pat-2 → 重发成功;客户端只看到 200 ----
    let (status, body) = chat(&app, &user.api_key).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["choices"][0]["message"]["content"], "OK");

    let snap = mock.snapshot();
    // 模型请求两发:第一发 pat-1 被拒,第二发带着重签的 pat-2
    assert_eq!(snap.chats.len(), 2, "{snap:?}");
    assert_eq!(
        snap.chats[0],
        ("pat-1".to_string(), "Bearer pat-1".to_string())
    );
    assert_eq!(
        snap.chats[1],
        ("pat-2".to_string(), "Bearer pat-2".to_string())
    );
    // 签发链完整走了两遍,业务 token 的形态不变(前两步裸 token,第三步 Bearer)
    assert_eq!(snap.issues.len(), 2, "{snap:?}");
    assert!(
        snap.issues
            .iter()
            .all(|(p, a)| p.ends_with("/access_tokens") && a.as_str() == format!("Bearer {BM}"))
    );
    let count = |suffix: &str| {
        snap.hits
            .iter()
            .filter(|(m, p)| m == "GET" && p.ends_with(suffix))
            .count()
    };
    assert_eq!(count("/api/biz/customer/getCustomerInfo"), 2);
    assert_eq!(count("/projects/proj-1/api_keys"), 2);

    // 被拦下的 401 不进失败分支:渠道没被自动禁用,日志只有一条成功行
    wait_success_log(&app, &user.id, WAIT).await;
    let rows = app.logs(&user.id).await;
    assert_eq!(rows.len(), 1, "只应有一条成功日志:{rows:?}");
    assert_eq!(rows[0]["success"], json!(true));
    assert_eq!(rows[0]["status_code"], 200);
    let p = app.provider(&pid).await;
    assert_eq!(p["is_active"], json!(true), "{p}");
    assert!(
        p["disabled_reason"].as_str().unwrap_or("").is_empty(),
        "{p}"
    );

    // ---- 重签的 PAT 留在缓存里:下一个请求直接用 pat-2,不再签发 ----
    let (status, body) = chat(&app, &user.api_key).await;
    assert_eq!(status, 200, "{body}");
    let snap = mock.snapshot();
    assert_eq!(snap.issues.len(), 2, "没到换新点不再签发:{snap:?}");
    assert_eq!(snap.chats.len(), 3);
    assert_eq!(snap.chats[2].0, "pat-2");
}
