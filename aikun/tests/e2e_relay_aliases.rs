//! 代理面路径别名(端到端):客户端 Base URL 带不带 /v1、甚至重复 /v1,
//! 同一个端点都能调通;别名只在已知代理端点上生效,且不绕过鉴权;
//! 浏览器对管理端页面(/models)的导航照常回落到前端。

mod common;

use common::{MockUpstream, ProviderSeed, TestApp};
use serde_json::json;

async fn chat(app: &TestApp, key: &str, path: &str) -> reqwest::Response {
    app.client()
        .post(format!("{}{path}", app.base))
        .bearer_auth(key)
        .json(&json!({
            "model": "gpt-4",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn relay_endpoints_accept_path_aliases() {
    let mock = MockUpstream::start().await;
    let app = TestApp::spawn().await;
    let user = app.seed_user_funded().await;
    app.seed_provider(&ProviderSeed {
        name: "p",
        base_url: &mock.base,
        models: &["gpt-4"],
        ..ProviderSeed::default()
    })
    .await;

    // 标准端点:三种前缀形态都命中同一条路由
    for path in [
        "/chat/completions",
        "/v1/chat/completions",
        "/v1/v1/chat/completions",
        "/v1/chat/completions/",
    ] {
        let resp = chat(&app, &user.api_key, path).await;
        assert_eq!(
            resp.status(),
            200,
            "{path}: {}",
            resp.text().await.unwrap_or_default()
        );
    }
    let hits = mock
        .requests()
        .iter()
        .filter(|r| r.path.ends_with("/chat/completions"))
        .count();
    // 上游路径取决于渠道 Base URL 的拼法,只断言以 /chat/completions 结尾且只打了这 4 次
    assert_eq!(hits, 4, "别名请求都应打到上游的 /chat/completions");
    assert_eq!(
        mock.requests()
            .iter()
            .filter(|r| !r.path.ends_with("/models"))
            .count(),
        4,
        "除健康探针外只有这 4 次对话请求"
    );

    // 透传端点(embeddings)同样支持不带 /v1
    let resp = app
        .client()
        .post(format!("{}/embeddings", app.base))
        .bearer_auth(&user.api_key)
        .json(&json!({"model": "gpt-4", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "{}",
        resp.text().await.unwrap_or_default()
    );

    // SDK 的 GET /models(不带 /v1)列出模型
    let resp = app
        .client()
        .get(format!("{}/models", app.base))
        .bearer_auth(&user.api_key)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.json::<serde_json::Value>().await.unwrap();
    assert_eq!(body["data"][0]["id"], "gpt-4");
    let resp = app
        .client()
        .get(format!("{}/v1/v1/models", app.base))
        .bearer_auth(&user.api_key)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // 别名不绕过鉴权
    let resp = app
        .client()
        .post(format!("{}/chat/completions", app.base))
        .json(&json!({"model": "gpt-4", "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401, "不带 key 的别名请求应 401");

    // 通用归一:除 /api、/static 外,任何协议端点(含 /responses 与尚未实现的
    // 旧端点)带/不带/重复 /v1 都先进代理面鉴权;未带 key → 401。
    for path in [
        "/responses",
        "/v1/responses",
        "/v1/v1/responses",
        "/messages",
        "/v1/messages",
        "/embeddings",
        "/moderations",
        "/images/generations",
        "/rerank",
        "/mcp/fs",
        "/completions",
        "/audio/speech",
        "/files",
        "/batches",
        "/response",
        "/v1/response",
        "/v1/responses/resp_123",
    ] {
        let resp = app
            .client()
            .post(format!("{}{path}", app.base))
            .json(&json!({"model": "gpt-4"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401, "{path} 应进代理鉴权");
    }
    // 带 key 时:未实现的端点照旧 404(归一不等于实现)
    for path in ["/response", "/completions", "/files"] {
        let resp = app
            .client()
            .post(format!("{}{path}", app.base))
            .bearer_auth(&user.api_key)
            .json(&json!({"model": "gpt-4"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404, "{path} 未实现,应 404");
    }
    // 管理面与静态资源不参与归一
    assert_eq!(
        app.client()
            .get(format!("{}/api/providers", app.base))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
}

/// 浏览器导航(GET + Accept: text/html / Sec-Fetch-Mode: navigate)不做别名改写:
/// 网关不是这样被访问的(管理端是 hash 路由),但地址栏手敲 /models、或将来有
/// 页面路由占用同名路径时,请求必须照常落到静态兜底,而不是被吸进代理面。
#[tokio::test]
async fn browser_navigation_is_not_rewritten_into_relay() {
    let app = TestApp::spawn().await;
    let user = app.seed_user_funded().await;

    // SDK 形态(Accept: application/json)照常改写并正常工作
    let sdk = app
        .client()
        .get(format!("{}/models", app.base))
        .header(reqwest::header::ACCEPT, "application/json")
        .bearer_auth(&user.api_key)
        .send()
        .await
        .unwrap();
    assert_eq!(sdk.status(), 200);
    assert!(
        sdk.headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("application/json"))
    );

    // 浏览器导航形态:不改写 → 落到静态兜底(未注册路径 = 404,与改动前一致),
    // 绝不能拿到代理面的 200 / 401
    let nav = app
        .client()
        .get(format!("{}/models", app.base))
        .header(
            reqwest::header::ACCEPT,
            "text/html,application/xhtml+xml,*/*;q=0.8",
        )
        .header("sec-fetch-mode", "navigate")
        .header("sec-fetch-dest", "document")
        .send()
        .await
        .unwrap();
    assert_eq!(nav.status(), 404, "浏览器导航不应被改写进代理面");
    let accept_only = app
        .client()
        .get(format!("{}/models", app.base))
        .header(reqwest::header::ACCEPT, "text/html")
        .send()
        .await
        .unwrap();
    assert_eq!(accept_only.status(), 404);

    // 非代理路径不受影响:管理面 API 仍要鉴权;白名单外的代理路径(不带 /v1)
    // 不会被别名"救活",鉴权通过后仍是 404。
    let resp = app
        .client()
        .get(format!("{}/api/providers", app.base))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    let resp = app
        .client()
        .post(format!("{}/files", app.base))
        .bearer_auth(&user.api_key)
        .json(&json!({"model": "gpt-4", "purpose": "batch"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "非白名单代理路径不因别名获得新语义");
}
