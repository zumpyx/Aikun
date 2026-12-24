//! Grok 账号模块单测:设备码响应解析、轮询分类、user / billing / models 解析,
//! 用本地 axum 模拟 cli-chat-proxy 的账号信息三节,以及设备码登录 / 账号信息
//! 两个手写 handler(夹具见 `channel::test_support`)。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::{
    Router,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::json;

use super::*;
use crate::channel::test_support::{
    MockServer, Reply, row_key, run_big_stack, seed_provider, test_store,
};

fn b64url(s: &str) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let bytes = s.as_bytes();
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let a = chunk[0] as u32;
        let b = chunk.get(1).copied().unwrap_or(0) as u32;
        let c = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (a << 16) | (b << 8) | c;
        out.push(T[(triple >> 18 & 63) as usize] as char);
        out.push(T[(triple >> 12 & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(T[(triple >> 6 & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(T[(triple & 63) as usize] as char);
        }
    }
    out
}

fn jwt(payload: serde_json::Value) -> String {
    format!("h.{}.s", b64url(&payload.to_string()))
}

/// 设备码响应解析:必填字段、缺省值、授权链接的两种形态、恶意输入拒绝。
#[test]
fn parse_device_code_shapes() {
    let full = parse_device_code(&json!({
        "device_code": "dc-1", "user_code": "ABCD-1234",
        "verification_uri": "https://accounts.x.ai/device",
        "verification_uri_complete": "https://accounts.x.ai/device?user_code=ABCD-1234",
        "expires_in": 600, "interval": 7
    }))
    .unwrap();
    assert_eq!(full.device_code, "dc-1");
    assert_eq!(full.interval, 7);
    assert_eq!(full.expires_in, 600);
    assert_eq!(
        authorize_url(&full),
        "https://accounts.x.ai/device?user_code=ABCD-1234"
    );

    // 没给 complete:把 user_code 拼进 verification_uri;interval / expires_in 取缺省
    let bare = parse_device_code(&json!({
        "device_code": "dc-2", "user_code": "WXYZ-9876",
        "verification_uri": "https://accounts.x.ai/device?x=1"
    }))
    .unwrap();
    assert_eq!(bare.interval, 5);
    assert_eq!(bare.expires_in, 1800);
    assert_eq!(
        authorize_url(&bare),
        "https://accounts.x.ai/device?x=1&user_code=WXYZ-9876"
    );
    // 非法 interval / expires_in 回落缺省
    let odd = parse_device_code(&json!({
        "device_code": "dc", "user_code": "A", "verification_uri": "https://a.b/c", "interval": 0, "expires_in": -3
    }))
    .unwrap();
    assert_eq!((odd.interval, odd.expires_in), (5, 1800));
    // 本机 http(测试 / 自建 issuer)也接受
    assert!(parse_device_code(&json!({"device_code": "d", "user_code": "A", "verification_uri": "http://127.0.0.1:1/dev"})).is_ok());

    // 缺字段 / user_code 带控制字符 / 非 https 的授权链接 → 报错
    assert!(parse_device_code(&json!({"device_code": "d", "user_code": "A"})).is_err());
    assert!(
        parse_device_code(&json!({"device_code": "d", "verification_uri": "https://a.b"})).is_err()
    );
    assert!(
        parse_device_code(
            &json!({"device_code": "d", "user_code": "A B", "verification_uri": "https://a.b"})
        )
        .is_err()
    );
    assert!(parse_device_code(&json!({"device_code": "d", "user_code": "A", "verification_uri": "javascript:alert(1)"})).is_err());
    assert!(parse_device_code(&json!({"device_code": "d", "user_code": "A", "verification_uri": "http://evil.example"})).is_err());
    assert!(parse_device_code(&json!({"device_code": "d", "user_code": "A", "verification_uri": "https://a.b", "verification_uri_complete": "http://evil.example"})).is_err());
}

/// 轮询分类:pending / slow_down 继续,denied / expired 终止,有 access_token 即成功。
#[test]
fn classify_poll_outcomes() {
    assert_eq!(
        classify_poll(400, &json!({"error": "authorization_pending"})),
        PollOutcome::Pending { slow_down: false }
    );
    assert_eq!(
        classify_poll(400, &json!({"error": "slow_down"})),
        PollOutcome::Pending { slow_down: true }
    );
    // 上游对 pending 也可能回 200
    assert_eq!(
        classify_poll(200, &json!({"error": "authorization_pending"})),
        PollOutcome::Pending { slow_down: false }
    );
    let ready = classify_poll(
        200,
        &json!({"access_token": "acc", "refresh_token": "ref", "expires_in": 900}),
    );
    assert_eq!(
        ready,
        PollOutcome::Ready(Tokens {
            access_token: "acc".into(),
            refresh_token: Some("ref".into()),
            expires_in: 900,
        })
    );
    // 缺省:expires_in 3600、refresh_token None
    assert_eq!(
        classify_poll(200, &json!({"access_token": "acc"})),
        PollOutcome::Ready(Tokens {
            access_token: "acc".into(),
            refresh_token: None,
            expires_in: 3600,
        })
    );
    for (code, want_code) in [
        ("access_denied", "access_denied"),
        ("expired_token", "expired_token"),
        ("server_error", "server_error"),
    ] {
        match classify_poll(400, &json!({"error": code, "error_description": "boom"})) {
            PollOutcome::Failed { code, message } => {
                assert_eq!(code, want_code);
                assert!(!message.is_empty());
            }
            other => panic!("{code} 应终止,得到 {other:?}"),
        }
    }
    // 429 / 5xx(含非 JSON 响应体)、temporarily_unavailable:上游或代理抖动,暂时不可用
    // 而非终止(登录流保留)
    for (status, body) in [
        (429, json!({})),
        (503, json!({"error": "server_error"})),
        (502, json!(null)),
        (400, json!({"error": "temporarily_unavailable"})),
    ] {
        match classify_poll(status, &body) {
            PollOutcome::Transient(message) => {
                assert!(message.contains(&status.to_string()), "{message}")
            }
            other => panic!("HTTP {status} 应为暂时不可用,得到 {other:?}"),
        }
    }
    // 其余 4xx 错误码照旧终止
    match classify_poll(400, &json!({"error": "invalid_client"})) {
        PollOutcome::Failed { code, .. } => assert_eq!(code, "invalid_client"),
        other => panic!("得到 {other:?}"),
    }
}

/// 订阅档位:数字按表映射,字符串原样,未知为 None。
#[test]
fn tier_name_mapping() {
    for (n, name) in [
        (0, "free"),
        (1, "supergrok"),
        (2, "x_basic"),
        (3, "x_premium"),
        (4, "x_premium_plus"),
        (5, "supergrok_heavy"),
        (6, "supergrok_lite"),
    ] {
        assert_eq!(tier_name(&json!(n)).as_deref(), Some(name));
        assert_eq!(
            tier_name(&json!(n.to_string())).as_deref(),
            Some(name),
            "数字串也映射"
        );
    }
    assert_eq!(
        tier_name(&json!("SuperGrok Heavy")).as_deref(),
        Some("SuperGrok Heavy")
    );
    assert_eq!(
        tier_name(&json!("  SuperGrokPlus  ")).as_deref(),
        Some("SuperGrokPlus")
    );
    assert_eq!(tier_name(&json!(9)), None);
    assert_eq!(tier_name(&json!(1.5)), None);
    assert_eq!(tier_name(&json!("")), None);
    assert_eq!(tier_name(&json!(null)), None);
}

/// `/user` 响应 → identity:顶层 / user 嵌套都认;上游没给的退回 access token
/// 的 claim(tier / email / sub)。
#[test]
fn parse_identity_variants() {
    let token = jwt(json!({"sub": "u-jwt", "email": "jwt@x.ai", "tier": 5}));
    assert_eq!(
        parse_identity(
            &json!({"userId": "u-1", "email": "a@b.c", "subscriptionTier": 3}),
            &token
        ),
        json!({"email": "a@b.c", "user_id": "u-1", "tier": "x_premium"})
    );
    assert_eq!(
        parse_identity(
            &json!({"user": {"userId": "u-2", "email": "d@e.f", "subscriptionTier": "SuperGrok Heavy"}}),
            &token
        ),
        json!({"email": "d@e.f", "user_id": "u-2", "tier": "SuperGrok Heavy"})
    );
    // 上游没给档位 / 身份:退回 token claim
    assert_eq!(
        parse_identity(&json!({}), &token),
        json!({"email": "jwt@x.ai", "user_id": "u-jwt", "tier": "supergrok_heavy"})
    );
    // token 也不是 JWT:全部缺省
    assert_eq!(
        parse_identity(&json!({}), "not-a-jwt"),
        json!({"email": null, "user_id": null, "tier": null})
    );
}

/// billing 两种形态:`config` 嵌套与顶层都认,金额支持 {"val":N} / 数字 / 数字串,
/// usage_percent 缺省时按 on-demand 或月额度推算,周期优先 currentPeriod。
#[test]
fn parse_billing_two_shapes() {
    // 月额度形态(config 嵌套、val 包装)
    let monthly = parse_billing(&json!({"config": {
        "monthlyLimit": {"val": 100}, "used": {"val": 25}, "onDemandCap": {"val": 0},
        "billingPeriodStart": "2026-07-01T00:00:00Z", "billingPeriodEnd": "2026-08-01T00:00:00Z"
    }}));
    assert_eq!(monthly["used"], json!(25.0));
    assert_eq!(monthly["monthly_limit"], json!(100.0));
    assert_eq!(monthly["usage_percent"], json!(25.0));
    assert_eq!(monthly["period_start"], json!("2026-07-01T00:00:00Z"));
    assert_eq!(monthly["period_end"], json!("2026-08-01T00:00:00Z"));

    // credits 形态:套餐在外层 subscription 对象,周期取 currentPeriod,按 on-demand 推算
    let credits = parse_billing(&json!({
        "subscription": {"code": "super", "name": "Super Plan"},
        "config": {"currentPeriod": {"start": "2026-07-08T00:00:00Z", "end": "2026-07-15T00:00:00Z"},
                   "onDemandCap": {"val": 50}, "onDemandUsed": {"val": 12.5}}
    }));
    assert_eq!(credits["plan_code"], json!("super"));
    assert_eq!(credits["plan_name"], json!("Super Plan"));
    assert_eq!(credits["usage_percent"], json!(25.0));
    assert_eq!(credits["used"], json!(null));
    assert_eq!(credits["period_start"], json!("2026-07-08T00:00:00Z"));
    assert_eq!(credits["period_end"], json!("2026-07-15T00:00:00Z"));

    // 观测到的 Build 载荷:顶层 subscriptionTier 作套餐名,config.creditUsagePercent 直给
    let observed = parse_billing(&json!({
        "onDemandEnabled": false, "subscriptionTier": "SuperGrok Heavy",
        "config": {"creditUsagePercent": 42.5,
                   "currentPeriod": {"type": "USAGE_PERIOD_TYPE_WEEKLY", "start": "2026-07-08T00:00:00+00:00", "end": "2026-07-15T00:00:00+00:00"},
                   "onDemandCap": {"val": 0}, "onDemandUsed": {"val": 0}}
    }));
    assert_eq!(observed["plan_name"], json!("SuperGrok Heavy"));
    assert_eq!(observed["plan_code"], json!(null));
    assert_eq!(observed["usage_percent"], json!(42.5));
    assert_eq!(observed["period_end"], json!("2026-07-15T00:00:00+00:00"));

    // 顶层平铺 + 数字串
    let flat = parse_billing(
        &json!({"planCode": "p", "planName": "P", "monthlyLimit": "200", "used": 50}),
    );
    assert_eq!(flat["plan_code"], json!("p"));
    assert_eq!(flat["plan_name"], json!("P"));
    assert_eq!(flat["monthly_limit"], json!(200.0));
    assert_eq!(flat["usage_percent"], json!(25.0));
    assert_eq!(parse_billing(&json!({}))["usage_percent"], json!(0.0));
}

/// 模型目录:id 优先,依次回退 model / modelId / _meta;hidden 跳过;去重保序。
#[test]
fn parse_model_ids_shapes() {
    let body = json!({"data": [
        {"id": "grok-4.6"},
        {"model": "grok-4.5"},
        {"modelId": "grok-4"},
        {"_meta": {"model": "grok-4.3"}},
        {"id": "grok-imagine-video-1.5", "hidden": true},
        {"id": "hidden-2", "_meta": {"hidden": true}},
        {"id": " grok-4.6 "},
        {"id": ""},
        {"context_window": 1}
    ]});
    assert_eq!(
        parse_model_ids(&body),
        vec!["grok-4.6", "grok-4.5", "grok-4", "grok-4.3"]
    );
    assert!(parse_model_ids(&json!({"data": "oops"})).is_empty());
    assert!(parse_model_ids(&json!({})).is_empty());
}

/// 渠道名后缀:邮箱前缀(优先 id_token,其次 access token;只留字母数字与
/// `._-`、最多 32 字符),取不到用 6 位随机后缀。
#[test]
fn channel_name_suffix_from_email() {
    let token = jwt(json!({"email": "Zoe.Smith+x@x.ai"}));
    assert_eq!(channel_name_suffix(&token, None), "Zoe.Smithx");
    // id_token 优先(官方 CLI 的做法)
    let id_token = jwt(json!({"email": "from-id@x.ai"}));
    assert_eq!(channel_name_suffix(&token, Some(&id_token)), "from-id");
    // id_token 不是 JWT / 没有 email:退回 access token
    assert_eq!(channel_name_suffix(&token, Some("oops")), "Zoe.Smithx");
    let id_no_email = jwt(json!({"sub": "u"}));
    assert_eq!(
        channel_name_suffix(&token, Some(&id_no_email)),
        "Zoe.Smithx"
    );
    let long = "a".repeat(40);
    let token = jwt(json!({"email": format!("{long}@x.ai")}));
    assert_eq!(channel_name_suffix(&token, None).len(), 32);
    let token = jwt(json!({"email": "@x.ai"}));
    let fallback = channel_name_suffix(&token, None);
    assert_eq!(fallback.len(), 6, "邮箱前缀为空 → 随机后缀: {fallback}");
    assert_eq!(channel_name_suffix("not-a-jwt", None).len(), 6);
    assert_ne!(
        channel_name_suffix("not-a-jwt", None),
        channel_name_suffix("not-a-jwt", None)
    );
}

/// OAuth 应用:token 端点 = {issuer}/oauth2/token,client_id 与头符合官方设备码口径;
/// 作废 / 暂不可用的账号信息形态。
#[test]
fn oauth_app_and_revoked_shapes() {
    // 进程级 issuer 可能被别的测试(pipeline 的集成单测)临时指向模拟服务
    let _issuer = crate::channel::test_support::lock_issuer();
    let app = oauth_app(&Provider {
        id: "p".into(),
        ..bare()
    });
    assert_eq!(app.kind, KIND);
    assert_eq!(app.token_url, format!("{DEFAULT_ISSUER}/oauth2/token"));
    assert_eq!(app.client_id, "b1a00492-073a-47ea-816f-4c329264a828");
    assert!(!app.force_direct, "Grok 走渠道代理");
    assert_eq!(
        app.headers[0],
        ("x-grok-client-version", CLIENT_VERSION.to_string())
    );
    assert_eq!(app.headers[1], ("x-grok-client-surface", "ui".to_string()));
    assert!(SCOPE.contains("offline_access") && SCOPE.contains("grok-cli:access"));

    let revoked = revoked_account_info();
    assert_eq!(revoked["revoked"], json!(true));
    for key in [
        "identity_error",
        "subscription_error",
        "billing_error",
        "models_error",
    ] {
        assert_eq!(revoked[key], json!(RELOGIN_HINT), "{key}");
    }
    for key in ["identity", "subscription", "billing", "models"] {
        assert!(revoked.get(key).is_none(), "{key}");
    }
    let unavailable = unavailable_account_info("稍后重试");
    assert_eq!(unavailable["revoked"], json!(false));
    assert_eq!(unavailable["models_error"], json!("稍后重试"));
}

/// 最小渠道行(与其它测试夹具同形)。
fn bare() -> Provider {
    Provider {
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
        anthropic_base_url: String::new(),
        api_key: "k".into(),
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
        channel_kind: KIND.into(),
        balance_url: String::new(),
        created_at: String::new(),
        updated_at: String::new(),
    }
}

/// problem 形态:前端 errMsg 取 detail;字段与 main.rs 的 minimax_error 同形。
#[test]
fn problem_shape() {
    let (status, body) =
        crate::channel::problem(StatusCode::BAD_GATEWAY, "device_code_failed", "xaiy 挂了");
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(body["code"], json!("device_code_failed"));
    assert_eq!(body["error"], json!("device_code_failed"));
    assert_eq!(body["detail"], json!("xaiy 挂了"));
    assert_eq!(body["status"], json!(502));
    assert_eq!(body["title"], json!("Bad Gateway"));
}

// ---------- 账号信息:本地模拟 cli-chat-proxy ----------

#[derive(Clone, Default)]
struct Upstream {
    /// (路径含 query) → (状态码, 响应体)。
    routes: Arc<Mutex<HashMap<String, (StatusCode, serde_json::Value)>>>,
    seen: Arc<Mutex<Vec<(String, HeaderMap)>>>,
}

impl Upstream {
    async fn start(self) -> String {
        let app = Router::new()
            .route("/v1/user", get(handle))
            .route("/v1/billing", get(handle))
            .route("/v1/models", get(handle))
            .with_state(self);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}/v1")
    }
}

async fn handle(
    State(up): State<Upstream>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    headers: HeaderMap,
) -> Response {
    let path = uri.path().to_string();
    let full = match uri.query() {
        Some(q) => format!("{path}?{q}"),
        None => path.clone(),
    };
    up.seen.lock().unwrap().push((full, headers.clone()));
    let (status, body) = up.routes.lock().unwrap().get(&path).cloned().unwrap_or((
        StatusCode::NOT_FOUND,
        json!({"error": {"message": "not found"}}),
    ));
    (status, Json(body)).into_response()
}

fn direct_client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

/// 三节齐全:identity / subscription / billing(+raw)/ models;请求带 Bearer、
/// 版本门禁头与正确的 query。
#[tokio::test]
async fn account_info_three_sections() {
    let token = jwt(json!({"sub": "u-1", "email": "me@x.ai"}));
    let upstream = Upstream {
        routes: Arc::new(Mutex::new(HashMap::from([
            (
                "/v1/user".to_string(),
                (
                    StatusCode::OK,
                    json!({"userId": "u-1", "email": "me@x.ai", "subscriptionTier": 1}),
                ),
            ),
            (
                "/v1/billing".to_string(),
                (
                    StatusCode::OK,
                    json!({"config": {"monthlyLimit": {"val": 100}, "used": {"val": 40}}}),
                ),
            ),
            (
                "/v1/models".to_string(),
                (
                    StatusCode::OK,
                    json!({"data": [{"id": "grok-4.6"}, {"id": "secret", "hidden": true}]}),
                ),
            ),
        ]))),
        seen: Arc::default(),
    };
    let base = upstream.clone().start().await;
    let info = account_info(&direct_client(), &token, &format!("{base}/")).await;
    assert_eq!(info["revoked"], json!(false));
    assert_eq!(
        info["identity"],
        json!({"email": "me@x.ai", "user_id": "u-1", "tier": "supergrok"})
    );
    assert_eq!(info["subscription"]["subscriptionTier"], json!(1));
    assert_eq!(info["billing"]["used"], json!(40.0));
    assert_eq!(info["billing"]["monthly_limit"], json!(100.0));
    assert_eq!(info["billing"]["usage_percent"], json!(40.0));
    assert_eq!(info["billing"]["raw"]["config"]["used"]["val"], json!(40));
    assert_eq!(info["models"], json!(["grok-4.6"]));
    for key in [
        "identity_error",
        "subscription_error",
        "billing_error",
        "models_error",
    ] {
        assert!(info.get(key).is_none(), "{key}");
    }
    let seen = upstream.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 3);
    for (path, headers) in &seen {
        assert_eq!(
            headers["authorization"],
            format!("Bearer {token}"),
            "{path}"
        );
        assert_eq!(headers["x-grok-client-version"], CLIENT_VERSION, "{path}");
        assert_eq!(headers["x-xai-token-auth"], "xai-grok-cli", "{path}");
    }
    assert!(
        seen.iter()
            .any(|(p, _)| p == "/v1/user?include=subscription")
    );
    assert!(seen.iter().any(|(p, _)| p == "/v1/billing?format=credits"));
}

/// 某一节失败只影响自己:billing 500 → billing_error 带上游状态与文案;
/// 三节全失败也不互相传染。
#[tokio::test]
async fn account_info_section_errors_are_isolated() {
    let upstream = Upstream {
        routes: Arc::new(Mutex::new(HashMap::from([
            (
                "/v1/user".to_string(),
                (StatusCode::OK, json!({"userId": "u-1"})),
            ),
            (
                "/v1/billing".to_string(),
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({"error": {"message": "boom"}}),
                ),
            ),
            (
                "/v1/models".to_string(),
                (StatusCode::OK, json!({"data": []})),
            ),
        ]))),
        seen: Arc::default(),
    };
    let base = upstream.start().await;
    let info = account_info(&direct_client(), "acc", &base).await;
    assert!(info.get("identity").is_some());
    assert_eq!(info["billing_error"], json!("上游返回 HTTP 500: boom"));
    assert_eq!(info["models_error"], json!("上游模型目录为空"));
    assert_eq!(info["revoked"], json!(false));

    // 连不上:三节各自报「请求失败」
    let info = account_info(&direct_client(), "acc", "http://127.0.0.1:9/v1").await;
    for key in [
        "identity_error",
        "subscription_error",
        "billing_error",
        "models_error",
    ] {
        assert!(info[key].as_str().unwrap().starts_with("请求失败"), "{key}");
    }
    // fetch_models:错误透传
    assert!(fetch_models(&direct_client(), "acc", &base).await.is_err());
    assert!(
        fetch_models(&direct_client(), "acc", "http://127.0.0.1:9")
            .await
            .is_err()
    );
}

// ---------- 手写 handler:设备码登录 / 账号信息 ----------

/// 登录流用完 / 测试结束把 issuer 还原成默认值。
struct RestoreIssuer;

impl Drop for RestoreIssuer {
    fn drop(&mut self) {
        super::init(DEFAULT_ISSUER.to_string());
    }
}

/// 把 `cli-chat-proxy.grok.com` 解析到本机关闭端口:登录成功后的首拉模型
/// 打的是渠道地址(适配器常量 BASE),测试不得触达真实上游——连接被拒即
/// 回落兜底目录。client 缓存键 = `"{proxy}|{timeout}|{connect}"`(空代理、
/// 登录客户端 30s、默认连接超时 15s)。
fn hermetic_login_client(state: &AppState) {
    let client = reqwest::Client::builder()
        .no_proxy()
        .resolve(
            "cli-chat-proxy.grok.com",
            "127.0.0.1:9".parse::<std::net::SocketAddr>().unwrap(),
        )
        .build()
        .unwrap();
    let connect = state.config.connect_timeout_secs;
    state
        .clients
        .lock()
        .unwrap()
        .insert(format!("|30|{connect}"), client);
}

/// 设备码登录:init 返回授权链接与用户码;poll 先 pending、再 ready 并建好
/// 渠道(kind / key = refresh token / 协议与地址 / 名称取 id_token 邮箱);
/// 建渠道前不换发;登录流用完即删。
#[test]
fn device_login_init_poll_ready_creates_channel() {
    // issuer 锁在外层同步持有:std 守卫跨 await 会让 future 变非 Send。
    let _issuer = crate::channel::test_support::lock_issuer();
    run_big_stack(async {
        let issuer = MockServer::start().await;
        super::init(issuer.base.clone());
        let _restore = RestoreIssuer;
        issuer.on(
            "/oauth2/device/code",
            vec![Reply::ok(json!({
                "device_code": "dc-1", "user_code": "ABCD-EFGH",
                "verification_uri": "https://accounts.x.ai/device",
                "expires_in": 900, "interval": 4
            }))],
        );
        issuer.on(
            "/oauth2/token",
            vec![
                Reply::json(400, json!({"error": "authorization_pending"})),
                Reply::ok(json!({
                    "access_token": jwt(json!({"sub": "u-1", "email": "zoe@x.ai"})),
                    "refresh_token": "refresh-new", "expires_in": 3600,
                    "id_token": jwt(json!({"sub": "u-1", "email": "zoe@x.ai"}))
                })),
            ],
        );
        let store = test_store().await;
        let state = crate::channel::test_support::app_state(&store);
        hermetic_login_client(&state);

        let Json(init) = login_init(State(state.clone()), Json(json!({"proxy_url": "  "})))
            .await
            .unwrap();
        let flow_id = init["flow_id"].as_str().unwrap().to_string();
        assert_eq!(
            init["authorize_url"], "https://accounts.x.ai/device?user_code=ABCD-EFGH",
            "上游没给 complete 链接时把 user_code 拼进去"
        );
        assert_eq!(init["user_code"], "ABCD-EFGH");
        assert_eq!(init["expires_in"], 900);
        assert_eq!(init["interval"], 4);
        let device = issuer.requests_to("/oauth2/device/code");
        assert_eq!(device[0].method, "POST");
        assert_eq!(device[0].form_field("client_id"), CLIENT_ID);
        assert!(device[0].form_field("scope").contains("offline_access"));
        assert_eq!(device[0].form_field("referrer"), "grok-build");
        assert_eq!(
            device[0].header("x-grok-client-version").as_deref(),
            Some(CLIENT_VERSION)
        );
        assert_eq!(
            device[0].header("x-grok-client-surface").as_deref(),
            Some("ui")
        );

        // 第一次轮询:上游 pending
        let Json(pending) = login_poll(State(state.clone()), Json(json!({"flow_id": flow_id})))
            .await
            .unwrap();
        assert_eq!(pending, json!({"status": "pending", "interval": 4}));
        let poll = issuer.requests_to("/oauth2/token");
        assert_eq!(
            poll[0].form_field("grant_type"),
            "urn:ietf:params:oauth:grant-type:device_code"
        );
        assert_eq!(poll[0].form_field("device_code"), "dc-1");
        assert_eq!(poll[0].form_field("client_id"), CLIENT_ID);
        assert_eq!(
            poll[0].header("x-grok-client-surface").as_deref(),
            Some("ui")
        );

        // 第二次轮询:授权完成 → 建渠道
        let Json(ready) = login_poll(State(state.clone()), Json(json!({"flow_id": flow_id})))
            .await
            .unwrap();
        assert_eq!(ready["status"], "ready");
        assert_eq!(ready["name"], "grok-zoe", "名称取 id_token 的邮箱前缀");
        let id = ready["provider_id"].as_str().unwrap().to_string();
        let row = store.channels.get_provider(&id).await.unwrap().unwrap();
        assert_eq!(row.channel_kind, KIND);
        assert_eq!(
            row_key(&store, &id).await,
            "refresh-new",
            "api_key 存 refresh token"
        );
        assert_eq!(row.proxy_url, "", "代理取自 init 请求(空白按直连)");
        assert_eq!(row.openai_base_url, BASE);
        assert_eq!(row.anthropic_base_url, BASE);
        assert_eq!(row.protocols, r#"["openai","anthropic","responses"]"#);
        assert_eq!(row.default_protocol, "openai");
        assert_eq!(row.website_url, "https://grok.com");
        assert!(row.note.is_empty());
        assert_eq!(
            row.models,
            serde_json::to_string(&default_models()).unwrap(),
            "首拉模型不可达(测试不碰真实上游)→ 兜底目录写回"
        );
        // 换发端点只被打过两次设备码轮询,没有拿 refresh token 去刷新过
        // (建渠道前换发会把还没落库的 refresh token 轮换掉)
        let token_hits = issuer.requests_to("/oauth2/token");
        assert_eq!(token_hits.len(), 2);
        assert!(
            token_hits.iter().all(|r| {
                r.form_field("grant_type") == "urn:ietf:params:oauth:grant-type:device_code"
            }),
            "全是设备码授权,没有 refresh_token 授权"
        );
        // 登录流已删除:再轮询 404
        let err = login_poll(State(state), Json(json!({"flow_id": flow_id})))
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::NOT_FOUND);
        assert_eq!(err.1["code"], "not_found");
    });
}

/// 登录流量走 init 指定的代理:代理不可达 → 502 problem,且 client 缓存里
/// 确实按该代理建了客户端(没有静默直连)。
#[test]
fn device_login_honors_proxy() {
    let _issuer = crate::channel::test_support::lock_issuer();
    run_big_stack(async {
        let issuer = MockServer::start().await;
        super::init(issuer.base.clone());
        let _restore = RestoreIssuer;
        issuer.on(
            "/oauth2/device/code",
            vec![Reply::ok(
                json!({"device_code": "dc", "user_code": "A", "verification_uri": "https://a.b"}),
            )],
        );
        let store = test_store().await;
        let state = crate::channel::test_support::app_state(&store);
        let err = login_init(
            State(state.clone()),
            Json(json!({"proxy_url": "http://127.0.0.1:9"})),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_GATEWAY);
        assert_eq!(err.1["code"], "device_code_failed");
        assert!(err.1["detail"].as_str().unwrap().contains("设备码端点"));
        let keys: Vec<String> = state.clients.lock().unwrap().keys().cloned().collect();
        assert!(
            keys.iter().any(|k| k.starts_with("http://127.0.0.1:9|")),
            "按代理建了客户端:{keys:?}"
        );
        assert!(
            issuer.requests_to("/oauth2/device/code").is_empty(),
            "请求确实没有绕过代理直达"
        );
    });
}

/// 轮询的其它结局:slow_down 仍是 pending 但间隔拉长;access_denied → 400 且
/// 登录流删除;expired_token → 410;其它 OAuth 错误码 → 400 带原码;上游 429 →
/// 502 且登录流保留,下一拍照常 pending。
#[test]
fn device_poll_terminal_outcomes() {
    let _issuer = crate::channel::test_support::lock_issuer();
    run_big_stack(async {
        let issuer = MockServer::start().await;
        super::init(issuer.base.clone());
        let _restore = RestoreIssuer;
        let store = test_store().await;
        let state = crate::channel::test_support::app_state(&store);

        // 四条登录流各轮询一次,按发起顺序出队;第 5 个响应留给第 4 条流的重试
        let outcomes = [
            Reply::json(400, json!({"error": "slow_down"})),
            Reply::json(400, json!({"error": "access_denied"})),
            Reply::json(400, json!({"error": "expired_token"})),
            Reply::json(400, json!({"error": "unauthorized_client"})),
        ];
        issuer.on(
            "/oauth2/device/code",
            outcomes
                .iter()
                .map(|_| {
                    Reply::ok(json!({
                        "device_code": "dc", "user_code": "AAAA-1111",
                        "verification_uri_complete": "https://accounts.x.ai/device?user_code=AAAA-1111",
                        "verification_uri": "https://accounts.x.ai/device", "interval": 5, "expires_in": 600
                    }))
                })
                .collect(),
        );
        issuer.on("/oauth2/token", outcomes.to_vec());
        let mut flows = Vec::new();
        for _ in 0..4 {
            let Json(init) = login_init(State(state.clone()), Json(json!({"proxy_url": ""})))
                .await
                .unwrap();
            assert_eq!(
                init["authorize_url"], "https://accounts.x.ai/device?user_code=AAAA-1111",
                "上游给了 complete 链接就用它"
            );
            flows.push(init["flow_id"].as_str().unwrap().to_string());
        }
        let poll = |flow: String| {
            let state = state.clone();
            async move { login_poll(State(state), Json(json!({"flow_id": flow}))).await }
        };
        // slow_down:pending,间隔 5 → 10
        let Json(pending) = poll(flows[0].clone()).await.unwrap();
        assert_eq!(pending, json!({"status": "pending", "interval": 10}));
        // access_denied:400,code 原样带回,登录流删除
        let err = poll(flows[1].clone()).await.unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert_eq!(err.1["code"], "access_denied");
        assert_eq!(err.1["detail"], "授权被拒绝,请重新发起登录并同意授权");
        assert_eq!(
            poll(flows[1].clone()).await.unwrap_err().0,
            StatusCode::NOT_FOUND
        );
        // expired_token:410
        let err = poll(flows[2].clone()).await.unwrap_err();
        assert_eq!(err.0, StatusCode::GONE);
        assert_eq!(err.1["code"], "expired_token");
        // 其它错误码:终止(400),带上游原码与描述
        let err = poll(flows[3].clone()).await.unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert_eq!(err.1["code"], "unauthorized_client");
        assert_eq!(err.1["status"], 400);
    });
}

/// token 端点 5xx / 429(含代理回的非 JSON 错误页)是暂时不可用:回 502
/// `device_poll_failed`,登录流保留——前端对 502 自动重试,下一拍照常轮询。
/// 修复前这些都被当成终止(登录流删除、回 400),授权到一半只能重新发起。
#[test]
fn device_poll_transient_outcomes_keep_login_flow() {
    let _issuer = crate::channel::test_support::lock_issuer();
    run_big_stack(async {
        let issuer = MockServer::start().await;
        super::init(issuer.base.clone());
        let _restore = RestoreIssuer;
        let store = test_store().await;
        let state = crate::channel::test_support::app_state(&store);

        // 两条登录流:一条遇代理 502 错误页(非 JSON),一条遇上游 429
        let failures = [
            Reply {
                status: 502,
                body: "<html>bad gateway</html>".to_string(),
                content_type: "text/html",
                delay: std::time::Duration::ZERO,
            },
            Reply::json(429, json!({"error": "temporarily_unavailable"})),
        ];
        let pending = || Reply::json(400, json!({"error": "authorization_pending"}));
        issuer.on(
            "/oauth2/device/code",
            failures
                .iter()
                .map(|_| {
                    Reply::ok(json!({
                        "device_code": "dc", "user_code": "BBBB-2222",
                        "verification_uri": "https://accounts.x.ai/device", "interval": 5, "expires_in": 600
                    }))
                })
                .collect(),
        );
        issuer.on(
            "/oauth2/token",
            vec![
                failures[0].clone(),
                pending(),
                failures[1].clone(),
                pending(),
            ],
        );
        let mut flows = Vec::new();
        for _ in 0..2 {
            let Json(init) = login_init(State(state.clone()), Json(json!({"proxy_url": ""})))
                .await
                .unwrap();
            flows.push(init["flow_id"].as_str().unwrap().to_string());
        }
        let poll = |flow: String| {
            let state = state.clone();
            async move { login_poll(State(state), Json(json!({"flow_id": flow}))).await }
        };
        for (flow, status) in [(&flows[0], 502), (&flows[1], 429)] {
            let err = poll(flow.clone()).await.unwrap_err();
            assert_eq!(
                err.0,
                StatusCode::BAD_GATEWAY,
                "502 前端才会自动重试:{:?}",
                err.1
            );
            assert_eq!(err.1["code"], "device_poll_failed");
            assert!(
                err.1["detail"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("HTTP {status}")),
                "{:?}",
                err.1
            );
            // 登录流还在:下一拍继续轮询
            let Json(pending) = poll(flow.clone()).await.unwrap();
            assert_eq!(pending, json!({"status": "pending", "interval": 5}));
        }
    });
}

/// 账号信息:三节齐全、模型目录进缓存但不写回渠道;凭证作废 → 200 + revoked
/// (不是 401);换发暂时失败 → revoked=false 且各节 *_error 写明;非 Grok 渠道 →
/// 400;渠道不存在 → 404。
#[test]
fn account_info_handler_sections_revoked_and_models_untouched() {
    let _issuer = crate::channel::test_support::lock_issuer();
    run_big_stack(async {
        let issuer = MockServer::start().await;
        super::init(issuer.base.clone());
        let _restore = RestoreIssuer;
        let store = test_store().await;
        let state = crate::channel::test_support::app_state(&store);
        let token = jwt(json!({"sub": "u-1", "email": "me@x.ai", "tier": 1}));
        issuer.on(
            "/oauth2/token",
            // 首个 token 只给 300s:阈值 max(300s, 150s) = 300s,之后每次调用都
            // 会重新换发——第二、三次调用才能走到下面两种换发失败。
            vec![
                Reply::ok(json!({"access_token": token, "expires_in": 300})),
                Reply::json(500, json!({"error": "server_error"})),
                Reply::json(400, json!({"error": "invalid_grant"})),
            ],
        );
        let base = format!("{}/v1", issuer.base);
        let p = seed_provider(&store, KIND, "refresh-0", &base, "").await;
        issuer.on(
            "/v1/user",
            vec![Reply::ok(
                json!({"userId": "u-1", "email": "me@x.ai", "subscriptionTier": 1}),
            )],
        );
        issuer.on(
            "/v1/billing",
            vec![Reply::ok(
                json!({"config": {"monthlyLimit": {"val": 100}, "used": {"val": 40}}}),
            )],
        );
        issuer.on(
            "/v1/models",
            vec![Reply::ok(json!({"data": [{"id": "grok-4.6"}]}))],
        );

        let Json(info) = account_info_handler(
            State(state.clone()),
            Path(p.id.clone()),
            axum::http::Method::POST,
        )
        .await
        .unwrap();
        assert_eq!(info["revoked"], false);
        assert_eq!(info["identity"]["tier"], "supergrok");
        assert_eq!(info["billing"]["usage_percent"], 40.0);
        assert_eq!(info["models"], json!(["grok-4.6"]));
        let row = store.channels.get_provider(&p.id).await.unwrap().unwrap();
        assert_eq!(
            row.models, r#"["grok-test"]"#,
            "手动刷新不改渠道模型清单:上游目录只进账号信息缓存"
        );
        // 三节请求都带 access token 与版本门禁头
        for path in ["/v1/user", "/v1/billing", "/v1/models"] {
            let reqs = issuer.requests_to(path);
            assert_eq!(
                reqs[0].header("authorization"),
                Some(format!("Bearer {token}")),
                "{path}"
            );
            assert_eq!(
                reqs[0].header("x-grok-client-version").as_deref(),
                Some(CLIENT_VERSION)
            );
        }
        let user = issuer.requests_to("/v1/user")[0].clone();
        assert!(
            user.query
                .as_deref()
                .unwrap_or("")
                .contains("include=subscription")
        );

        // 换发暂时失败:200,revoked=false,各节 *_error 写明(不是 401)
        let Json(unavailable) = account_info_handler(
            State(state.clone()),
            Path(p.id.clone()),
            axum::http::Method::POST,
        )
        .await
        .unwrap();
        assert_eq!(unavailable["revoked"], false);
        assert!(unavailable.get("identity").is_none());
        assert!(
            unavailable["models_error"]
                .as_str()
                .unwrap()
                .contains("凭证换发暂时失败"),
            "{}",
            unavailable
        );

        // 凭证作废:200 + revoked(不用 401,前端把 401 当会话过期)
        let Json(revoked) = account_info_handler(
            State(state.clone()),
            Path(p.id.clone()),
            axum::http::Method::POST,
        )
        .await
        .unwrap();
        assert_eq!(revoked, revoked_account_info());

        // 非 Grok 渠道 → 400;渠道不存在 → 404
        let other = seed_provider(&store, "generic", "k", &base, "").await;
        let err = account_info_handler(
            State(state.clone()),
            Path(other.id.clone()),
            axum::http::Method::POST,
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert_eq!(err.1["code"], "invalid_channel_kind");
        let err = account_info_handler(State(state), Path("nope".into()), axum::http::Method::POST)
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::NOT_FOUND);
    });
}

/// 后台自动刷新与手动刷新都只更新账号信息缓存里的上游目录,**不改**渠道的模型
/// 清单:用户删掉的模型(这里是 grok-4.7)不该因为刷一下就回来。
#[test]
fn silent_refresh_keeps_channel_models_but_updates_cached_catalog() {
    let _issuer = crate::channel::test_support::lock_issuer();
    run_big_stack(async {
        let issuer = MockServer::start().await;
        super::init(issuer.base.clone());
        let _restore = RestoreIssuer;
        let store = test_store().await;
        let state = crate::channel::test_support::app_state(&store);
        // subject 用别的测试没用过的值:TokenManager 是进程级单例,note_rejected 按
        // token 字符串失效缓存,与并行的用例撞了会被带偏
        let token = jwt(json!({"sub": "u-silent-catalog", "email": "me@x.ai", "tier": 1}));
        issuer.on(
            "/oauth2/token",
            vec![
                Reply::ok(json!({"access_token": token, "expires_in": 3600})),
                Reply::ok(json!({"access_token": token, "expires_in": 3600})),
            ],
        );
        let base = format!("{}/v1", issuer.base);
        let p = seed_provider(&store, KIND, "refresh-0", &base, "").await;
        issuer.on(
            "/v1/user",
            vec![
                Reply::ok(json!({"userId": "u-1", "email": "me@x.ai", "subscriptionTier": 1})),
                Reply::ok(json!({"userId": "u-1", "email": "me@x.ai", "subscriptionTier": 1})),
            ],
        );
        issuer.on(
            "/v1/billing",
            vec![
                Reply::ok(json!({"config": {"monthlyLimit": {"val": 100}, "used": {"val": 40}}})),
                Reply::ok(json!({"config": {"monthlyLimit": {"val": 100}, "used": {"val": 40}}})),
            ],
        );
        let models = json!({"data": [{"id": "grok-4.6"}, {"id": "grok-4.7"}]});
        issuer.on(
            "/v1/models",
            vec![Reply::ok(models.clone()), Reply::ok(models)],
        );

        let Json(info) = fetch_and_save_account_info(&state, &p.id).await.unwrap();
        assert_eq!(info["models"], json!(["grok-4.6", "grok-4.7"]));
        let row = store.channels.get_provider(&p.id).await.unwrap().unwrap();
        assert_eq!(row.models, r#"["grok-test"]"#, "自动刷新不应改渠道模型清单");
        let saved = crate::channel::account_info::saved(&state, &p.id)
            .await
            .expect("账号信息已落库");
        assert_eq!(saved["models"], json!(["grok-4.6", "grok-4.7"]));

        // 用户把清单改成只用 grok-4.6(相当于删掉了 grok-4.7),再手动刷新
        store
            .channels
            .update_provider(
                &p.id,
                ProviderPatch {
                    models_json: Some(r#"["grok-4.6"]"#.into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let Json(info) = account_info_handler(
            State(state.clone()),
            Path(p.id.clone()),
            axum::http::Method::POST,
        )
        .await
        .unwrap();
        assert_eq!(
            info["models"],
            json!(["grok-4.6", "grok-4.7"]),
            "响应里仍带完整上游目录(界面据此提醒)"
        );
        let row = store.channels.get_provider(&p.id).await.unwrap().unwrap();
        assert_eq!(
            row.models, r#"["grok-4.6"]"#,
            "手动刷新不改渠道模型清单:删掉的 grok-4.7 没有回来"
        );
    });
}
