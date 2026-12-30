//! 模型名忽略大小写(端到端):用户按任意大小写请求都能调用;发往上游的
//! 模型名遵循被选中渠道自己的写法(清单 / 映射),响应里的 model 回写为
//! 用户请求时的写法;白名单、价格表、日志不受大小写影响。

mod common;

use common::{MockUpstream, ProviderSeed, TestApp, TestUser, openai_completion};
use reqwest::Response;
use serde_json::{Value, json};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(10);

/// mock usage:5 prompt(2 缓存)+ 3 输出。价格 MiniMax-M3 @ (4, 16, 无缓存价):
/// (3×4 + 2×4 + 3×16) / 1M = 0.000068 元。价格行是全表唯一一行(无 * 兜底),
/// 计价若没忽略大小写会落成 0 元。
const MODEL: &str = "MiniMax-M3";
const EXPECTED_COST: f64 = 0.000068;

async fn setup(
    models: &'static [&'static str],
    mapping: Option<Value>,
    env: &[(&str, &str)],
) -> (MockUpstream, TestApp, TestUser, String) {
    let mock = MockUpstream::start().await;
    let app = TestApp::spawn_with_env(env).await;
    let user = app.seed_user_funded().await;
    let pid = app
        .seed_provider(&ProviderSeed {
            name: "p-case",
            base_url: &mock.base,
            models,
            model_mapping: mapping,
            ..ProviderSeed::default()
        })
        .await;
    app.seed_price(MODEL, 4.0, 16.0, None).await;
    (mock, app, user, pid)
}

async fn chat(app: &TestApp, key: &str, model: &str) -> Response {
    app.client()
        .post(format!("{}/v1/chat/completions", app.base))
        .bearer_auth(key)
        .json(&json!({
            "model": model,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap()
}

/// 最近一次打到 mock 的 chat 请求体。
fn upstream_body(mock: &MockUpstream) -> Value {
    let reqs = mock.requests();
    let req = reqs
        .iter()
        .rev()
        .find(|r| r.path.ends_with("/chat/completions"))
        .expect("upstream should have received the chat request");
    serde_json::from_str(&req.body).unwrap()
}

/// 等到指定模型名的那条成功日志并返回。
async fn success_log(app: &TestApp, user: &TestUser, model: &str) -> Value {
    let page = app
        .wait_admin(
            &format!("/api/logs?user_id={}&limit=200", user.id),
            WAIT,
            |page| {
                page["items"].as_array().is_some_and(|items| {
                    items
                        .iter()
                        .any(|l| l["success"] == json!(true) && l["model"] == json!(model))
                })
            },
        )
        .await;
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|l| l["success"] == json!(true) && l["model"] == json!(model))
        .cloned()
        .expect("success log for the model")
}

/// key 能在 /v1/models 看到的模型 id 列表。
async fn listed_models(app: &TestApp, key: &str) -> Vec<String> {
    let body = app
        .client()
        .get(format!("{}/v1/models", app.base))
        .bearer_auth(key)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn lowercase_request_reaches_upstream_in_channel_spelling() {
    let (mock, app, user, _pid) = setup(&[MODEL], None, &[]).await;
    mock.push_json(200, openai_completion("ok"));

    let resp = chat(&app, &user.api_key, "minimax-m3").await;
    assert_eq!(
        resp.status(),
        200,
        "{}",
        resp.text().await.unwrap_or_default()
    );
    let body: Value = resp.json().await.unwrap();

    // 渠道的规矩:上游收到清单里的写法
    assert_eq!(upstream_body(&mock)["model"], MODEL);
    // 用户看到的是自己请求时的写法(不是上游回的 mock-model,也不是清单写法)
    assert_eq!(body["model"], "minimax-m3");

    // 日志按规范写法记,价格按 MiniMax-M3 那行计
    let log = success_log(&app, &user, MODEL).await;
    assert_eq!(log["request_type"], "openai");
    assert!(
        (log["cost"].as_f64().unwrap_or(0.0) - EXPECTED_COST).abs() < 1e-12,
        "{log}"
    );
}

/// 渠道清单写的是小写:请求全大写,上游收到的仍是清单写法。
#[tokio::test]
async fn upstream_follows_the_selected_channels_own_spelling() {
    let (mock, app, user, _pid) = setup(&["minimax-m3"], None, &[]).await;
    mock.push_json(200, openai_completion("ok"));

    let resp = chat(&app, &user.api_key, "MINIMAX-M3").await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["model"], "MINIMAX-M3");
    assert_eq!(upstream_body(&mock)["model"], "minimax-m3");
    // 网关只认识一种写法时,规范形就是它:日志记渠道写法,计价照样命中
    let log = success_log(&app, &user, "minimax-m3").await;
    assert!(
        (log["cost"].as_f64().unwrap_or(0.0) - EXPECTED_COST).abs() < 1e-12,
        "{log}"
    );
}

/// 清单写法先于映射:请求先改成清单写法,再按映射 key 换成上游名。
#[tokio::test]
async fn mapping_key_matches_channel_spelling_not_request_spelling() {
    let (mock, app, user, _pid) = setup(&[MODEL], Some(json!({MODEL: "upstream-m3"})), &[]).await;
    mock.push_json(200, openai_completion("ok"));

    let resp = chat(&app, &user.api_key, "minimax-m3").await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["model"], "minimax-m3");
    assert_eq!(upstream_body(&mock)["model"], "upstream-m3");
    success_log(&app, &user, MODEL).await;
}

/// 流式:每个 chunk 的 model 是用户请求的写法。
#[tokio::test]
async fn stream_echoes_requested_spelling() {
    let (mock, app, user, _pid) = setup(&[MODEL], None, &[]).await;
    mock.push_sse(concat!(
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"upstream-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hel\"}}]}\n\n",
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"upstream-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"upstream-model\",\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":3,\"total_tokens\":8,\"prompt_tokens_details\":{\"cached_tokens\":2}}}\n\n",
        "data: [DONE]\n\n",
    ));

    let resp = app
        .client()
        .post(format!("{}/v1/chat/completions", app.base))
        .bearer_auth(&user.api_key)
        .json(&json!({
            "model": "minimax-m3",
            "stream": true,
            "stream_options": {"include_usage": true},
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    assert!(text.contains("[DONE]"), "{text}");
    assert_eq!(
        text.matches("\"model\":\"minimax-m3\"").count(),
        3,
        "{text}"
    );
    assert!(!text.contains("upstream-model"), "{text}");
    assert!(!text.contains(MODEL), "{text}");

    assert_eq!(upstream_body(&mock)["model"], MODEL);
    let log = success_log(&app, &user, MODEL).await;
    assert!(
        (log["cost"].as_f64().unwrap_or(0.0) - EXPECTED_COST).abs() < 1e-12,
        "{log}"
    );
}

/// Anthropic 客户端(/v1/messages)同样:上游 OpenAI 协议收清单写法,响应
/// 的 model 是请求写法。
#[tokio::test]
async fn anthropic_client_gets_requested_spelling_back() {
    let (mock, app, user, _pid) = setup(&[MODEL], None, &[]).await;
    mock.push_json(200, openai_completion("ok"));

    let resp = app
        .client()
        .post(format!("{}/v1/messages", app.base))
        .bearer_auth(&user.api_key)
        .json(&json!({
            "model": "minimax-m3",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "{}",
        resp.text().await.unwrap_or_default()
    );
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["model"], "minimax-m3");
    assert_eq!(upstream_body(&mock)["model"], MODEL);
    let log = success_log(&app, &user, MODEL).await;
    assert_eq!(log["request_type"], "anthropic");
}

/// 透传端点(embeddings):发往上游的是清单写法;响应体字节级原样回传
/// (里面的 model 是上游回什么就是什么,网关不改写)。
#[tokio::test]
async fn passthrough_sends_channel_spelling_upstream() {
    let (mock, app, user, _pid) = setup(&[MODEL], None, &[]).await;
    let emb = json!({
        "object": "list",
        "data": [{"object": "embedding", "index": 0, "embedding": [0.1, 0.2]}],
        "model": "whatever-upstream-says",
        "usage": {"prompt_tokens": 1000, "total_tokens": 1000}
    });
    mock.push_json(200, emb.clone());

    let resp = app
        .client()
        .post(format!("{}/v1/embeddings", app.base))
        .bearer_auth(&user.api_key)
        .json(&json!({"model": "MINIMAX-M3", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.json::<Value>().await.unwrap(), emb);

    let reqs = mock.requests();
    let fwd = reqs
        .iter()
        .find(|r| r.path.ends_with("/embeddings"))
        .unwrap();
    let fwd_body: Value = serde_json::from_str(&fwd.body).unwrap();
    assert_eq!(fwd_body["model"], MODEL);

    // 1000 输入 @4 元/1M = 0.004 元
    let log = success_log(&app, &user, MODEL).await;
    assert_eq!(log["request_type"], "embeddings");
    assert!(
        (log["cost"].as_f64().unwrap_or(0.0) - 0.004).abs() < 1e-12,
        "{log}"
    );
}

/// 大小写变体共用一条响应缓存;命中时 model 仍回写成本次请求的写法。
#[tokio::test]
async fn cache_is_shared_across_case_variants() {
    let (mock, app, user, _pid) = setup(&[MODEL], None, &[("AIKUN_CACHE_MODE", "always")]).await;
    mock.push_json(200, openai_completion("ok"));

    let first = chat(&app, &user.api_key, "minimax-m3").await;
    assert_eq!(first.status(), 200);
    assert_eq!(
        first
            .headers()
            .get("x-aikun-cache")
            .and_then(|v| v.to_str().ok()),
        Some("MISS")
    );
    assert_eq!(first.json::<Value>().await.unwrap()["model"], "minimax-m3");

    let second = chat(&app, &user.api_key, "MINIMAX-M3").await;
    assert_eq!(second.status(), 200);
    assert_eq!(
        second
            .headers()
            .get("x-aikun-cache")
            .and_then(|v| v.to_str().ok()),
        Some("HIT"),
        "大小写变体应命中同一条缓存"
    );
    assert_eq!(
        second.json::<Value>().await.unwrap()["model"],
        "MINIMAX-M3",
        "缓存命中也要回写成本次请求的写法"
    );
    // 上游只被打了一次
    assert_eq!(
        mock.requests()
            .iter()
            .filter(|r| r.path.ends_with("/chat/completions"))
            .count(),
        1
    );
}

/// /v1/models 对外一律小写(库内保留渠道写法);key 的模型白名单过滤同样忽略大小写。
#[tokio::test]
async fn model_list_is_lowercase_and_whitelist_ignores_case() {
    let (mock, app, user, _pid) = setup(&[MODEL], None, &[]).await;
    let lower = MODEL.to_lowercase();

    let all = listed_models(&app, &user.api_key).await;
    assert_eq!(all, vec![lower.clone()], "对外统一小写");

    // 白名单条目写成小写:放行任意大小写的 MiniMax-M3,/v1/models 也能列出它
    let restricted = app
        .client()
        .post(format!("{}/api/api-keys", app.base))
        .bearer_auth(&user.token)
        .json(&json!({
            "name": "restricted",
            "rate_limit_rpm": 0,
            "quota_daily_tokens": 0,
            "max_concurrent": 0,
            "models": ["minimax-*"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(restricted.status(), 201);
    let restricted_key = restricted.json::<Value>().await.unwrap()["key"]
        .as_str()
        .unwrap()
        .to_string();

    assert_eq!(
        listed_models(&app, &restricted_key).await,
        vec![lower.clone()]
    );
    mock.push_json(200, openai_completion("ok"));
    let resp = chat(&app, &restricted_key, "MINIMAX-M3").await;
    assert_eq!(
        resp.status(),
        200,
        "{}",
        resp.text().await.unwrap_or_default()
    );

    // 清单外的模型:即便有渠道提供也被白名单挡下
    let mock2 = MockUpstream::start().await;
    app.seed_provider(&ProviderSeed {
        name: "p-other",
        base_url: &mock2.base,
        models: &["gpt-4o"],
        ..ProviderSeed::default()
    })
    .await;
    let resp = chat(&app, &restricted_key, "GPT-4O").await;
    assert_eq!(
        resp.status(),
        403,
        "{}",
        resp.text().await.unwrap_or_default()
    );
    assert_eq!(
        listed_models(&app, &restricted_key).await,
        vec![lower.clone()]
    );
    assert!(
        mock2.requests().is_empty(),
        "被白名单拒绝的请求不应触达上游"
    );
}

/// 各渠道对同一模型的写法不同(大小写各异)时,对外只列一个小写条目;
/// 按小写请求照常能调通(发往上游的写法由被选中渠道的清单决定)。
#[tokio::test]
async fn model_list_dedupes_case_variants_in_lowercase() {
    let (_mock, app, user, _pid) = setup(&[MODEL], None, &[]).await;
    let mock2 = MockUpstream::start().await;
    app.seed_provider(&ProviderSeed {
        name: "p-lower",
        base_url: &mock2.base,
        models: &["minimax-m3", "GPT-4o"],
        ..ProviderSeed::default()
    })
    .await;

    let all = listed_models(&app, &user.api_key).await;
    assert_eq!(all, vec!["gpt-4o".to_string(), "minimax-m3".to_string()]);

    // 两个渠道任选其一都能接住小写请求
    let resp = chat(&app, &user.api_key, "minimax-m3").await;
    assert_eq!(
        resp.status(),
        200,
        "{}",
        resp.text().await.unwrap_or_default()
    );
    let resp = chat(&app, &user.api_key, "gpt-4o").await;
    assert_eq!(
        resp.status(),
        200,
        "{}",
        resp.text().await.unwrap_or_default()
    );
}

#[tokio::test]
async fn model_group_selects_first_available_authorized_member_and_persists() {
    let (mock, mut app, user, first) = setup(&["reasoning-model"], None, &[]).await;
    app.seed_provider(&ProviderSeed {
        name: "flash",
        base_url: &mock.base,
        models: &["kimi-k3.2-flash"],
        model_mapping: Some(json!({"flash-alias": "kimi-k3.2-flash"})),
        ..ProviderSeed::default()
    })
    .await;
    let groups = json!([{"id": "group/code", "models": ["reasoning-model", "flash-alias"]}]);
    let response = app
        .client()
        .put(format!("{}/api/settings/model-groups", app.base))
        .bearer_auth(app.admin_token().await)
        .json(&groups)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{:?}", response.text().await);
    assert!(
        listed_models(&app, &user.api_key)
            .await
            .contains(&"group/code".into())
    );

    let response = chat(&app, &user.api_key, "GROUP/code").await;
    assert_eq!(response.status(), 200, "{:?}", response.text().await);
    assert_eq!(
        response.json::<Value>().await.unwrap()["model"],
        "GROUP/code"
    );
    assert_eq!(upstream_body(&mock)["model"], "reasoning-model");

    let response = app
        .client()
        .patch(format!("{}/api/providers/{first}", app.base))
        .bearer_auth(app.admin_token().await)
        .json(&json!({"is_active": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    app.restart().await;
    let response = chat(&app, &user.api_key, "group/code").await;
    assert_eq!(response.status(), 200, "{:?}", response.text().await);
    assert_eq!(upstream_body(&mock)["model"], "kimi-k3.2-flash");

    let response = app
        .client()
        .post(format!("{}/api/api-keys", app.base))
        .bearer_auth(app.admin_token().await)
        .json(&json!({"name": "group-only", "models": ["group/code"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201, "{:?}", response.text().await);
    let key = response.json::<Value>().await.unwrap();
    let key = key["key"].as_str().unwrap();
    assert!(listed_models(&app, key).await.is_empty());
    assert_eq!(chat(&app, key, "group/code").await.status(), 403);
}

async fn mcp_rpc(app: &TestApp, token: &str, method: &str, params: Value) -> Value {
    let response = app
        .client()
        .post(format!("{}/mcp", app.base))
        .bearer_auth(token)
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{:?}", response.text().await);
    let body = response.json::<Value>().await.unwrap();
    assert_eq!(body["id"], 7);
    body
}

#[tokio::test]
async fn mcp_enforces_token_scope_and_uses_recorded_model_usage() {
    let (mock, app, user, _pid) = setup(&[MODEL], None, &[]).await;
    mock.push_json(200, openai_completion("ok"));
    assert_eq!(chat(&app, &user.api_key, MODEL).await.status(), 200);
    let log = success_log(&app, &user, MODEL).await;
    let mcp_url = format!("{}/mcp", app.base);

    let response = app.client().post(&mcp_url).send().await.unwrap();
    assert_eq!(response.status(), 401);
    let response = app
        .client()
        .post(&mcp_url)
        .bearer_auth(&user.api_key)
        .header("Origin", "https://untrusted.invalid")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    let hello = mcp_rpc(
        &app,
        &user.api_key,
        "initialize",
        json!({"protocolVersion": "2025-11-25"}),
    )
    .await;
    assert_eq!(hello["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(hello["result"]["serverInfo"]["name"], "Aikun");
    let response = app
        .client()
        .post(&mcp_url)
        .bearer_auth(&user.api_key)
        .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    let list = mcp_rpc(&app, &user.api_key, "tools/list", json!({})).await;
    let tools = list["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool["name"] == "get_key_quota"));
    assert!(!tools.iter().any(|tool| tool["name"] == "get_quota"));
    let usage_args =
        json!({"name": "get_model_usage", "arguments": {"model": MODEL.to_lowercase()}});
    let usage = mcp_rpc(&app, &user.api_key, "tools/call", usage_args.clone()).await;
    assert_eq!(
        usage["result"]["structuredContent"]["requests"], 1,
        "{usage}"
    );
    assert_eq!(
        usage["result"]["structuredContent"]["tokens"],
        log["total_tokens"]
    );

    let other = app
        .create_user_with_key("other", "user", Default::default())
        .await;
    let other_usage = mcp_rpc(&app, &other.api_key, "tools/call", usage_args).await;
    assert_eq!(other_usage["result"]["structuredContent"]["tokens"], 0);
    let quota_args = json!({"name": "get_quota", "arguments": {"model": MODEL}});
    let denied = mcp_rpc(&app, &user.api_key, "tools/call", quota_args.clone()).await;
    assert_eq!(denied["error"]["code"], -32602);
    let quota = mcp_rpc(&app, &app.admin_token().await, "tools/call", quota_args).await;
    assert_eq!(
        quota["result"]["structuredContent"]["items"][0]["quota_scope"],
        "channel"
    );
    assert!(
        quota["result"]["structuredContent"]["items"][0]
            .get("api_key")
            .is_none()
    );
}
