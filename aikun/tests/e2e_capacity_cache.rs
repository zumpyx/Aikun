//! 容量感知调度 + 响应缓存(端到端):
//! 1. 上游 rate-limit 头 remaining=0 → 冷却到 reset 时间、后续请求直接换渠道;
//!    全部渠道耗尽 → 429 + Retry-After;
//! 2. 错误体里的重置时间(ZCode「限额将按 ... 重置」)→ 冷却到重置时间;
//! 3. 每渠道 Token 预算用尽 → 容量 API 显示耗尽、调度跳过该渠道并换渠道;
//! 4. 响应缓存管理 API:运行时切换 mode / TTL、命中统计、过期失效。

mod common;

use std::time::Duration;

use chrono::{DateTime, FixedOffset, Utc};
use common::{MockUpstream, ProviderSeed, TestApp, TestUser};
use serde_json::{Value, json};

const MODEL: &str = "gpt-4";

async fn chat_body(app: &TestApp, key: &str, body: Value) -> reqwest::Response {
    app.client()
        .post(format!("{}/v1/chat/completions", app.base))
        .bearer_auth(key)
        .json(&body)
        .send()
        .await
        .unwrap()
}

async fn chat(app: &TestApp, key: &str) -> reqwest::Response {
    chat_body(
        app,
        key,
        json!({"model": MODEL, "messages": [{"role": "user", "content": "hi"}]}),
    )
    .await
}

async fn patch_json(app: &TestApp, path: &str, body: Value) -> (reqwest::StatusCode, Value) {
    let resp = app
        .client()
        .patch(format!("{}{path}", app.base))
        .bearer_auth(app.admin_token().await)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let value = resp.json::<Value>().await.unwrap_or(Value::Null);
    (status, value)
}

fn chat_hits(mock: &MockUpstream) -> usize {
    mock.requests()
        .iter()
        .filter(|r| r.path.ends_with("/chat/completions"))
        .count()
}

fn secs_until(ts: &Value) -> i64 {
    let until = ts.as_str().expect("时间戳应为字符串");
    let parsed = DateTime::parse_from_rfc3339(until).expect("RFC3339");
    (parsed.with_timezone(&Utc) - Utc::now()).num_seconds()
}

fn capacity_item<'a>(list: &'a Value, provider_id: &str) -> &'a Value {
    list["items"]
        .as_array()
        .expect("items 数组")
        .iter()
        .find(|i| i["provider_id"] == provider_id)
        .unwrap_or_else(|| panic!("容量列表里没有渠道 {provider_id}"))
}

async fn seed(app: &TestApp, mock: &MockUpstream, name: &str) -> String {
    app.seed_provider(&ProviderSeed {
        name,
        base_url: &mock.base,
        models: &[MODEL],
        ..ProviderSeed::default()
    })
    .await
}

async fn seed_user(app: &TestApp) -> TestUser {
    app.seed_user_funded().await
}

#[tokio::test]
async fn rate_limit_headers_cool_until_reset_and_switch_channels() {
    let mock1 = MockUpstream::start().await;
    let mock2 = MockUpstream::start().await;
    let app = TestApp::spawn_with_env(&[("AIKUN_MAX_RETRIES", "1")]).await;
    let user = seed_user(&app).await;

    let p1 = seed(&app, &mock1, "cap-p1").await;
    // 成功响应同时把请求余量打到 0,reset 60s 后:渠道应冷却到 reset,
    // 下一请求直接换渠道。
    mock1.push_json_with_headers(
        200,
        &[
            ("x-ratelimit-remaining-requests", "0"),
            ("x-ratelimit-limit-requests", "100"),
            ("x-ratelimit-reset-requests", "60s"),
        ],
        common::openai_completion("OK"),
    );
    let resp = chat(&app, &user.api_key).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(chat_hits(&mock1), 1, "首个请求应走 p1");

    let p1_state = app
        .wait_admin(
            &format!("/api/providers/{p1}"),
            Duration::from_secs(5),
            |p| p["cooldown_kind"] == "rate_limit",
        )
        .await;
    assert!(
        (50..=60).contains(&secs_until(&p1_state["cooldown_until"])),
        "冷却应到 reset 时间(约 60s): {p1_state}"
    );

    // 容量 API 也应看到 rate-limit 余量与耗尽时间。
    let cap = app.admin_get("/api/channels/capacity").await;
    let item = capacity_item(&cap, &p1);
    assert_eq!(item["rate_limit"]["requests"]["remaining"], 0);
    assert_eq!(item["rate_limit"]["requests"]["limit"], 100);
    assert!(item["exhausted_until"].is_string(), "{item}");
    assert!(
        item["exhausted_reason"]
            .as_str()
            .unwrap_or("")
            .contains("rate-limit"),
        "{item}"
    );

    // 第二个渠道就绪后,请求应切换过去而不再碰 p1。
    let p2 = seed(&app, &mock2, "cap-p2").await;
    mock2.push_json_with_headers(
        200,
        &[
            ("x-ratelimit-remaining-requests", "0"),
            ("x-ratelimit-limit-requests", "100"),
            ("x-ratelimit-reset-requests", "60s"),
        ],
        common::openai_completion("OK"),
    );
    let resp = chat(&app, &user.api_key).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(chat_hits(&mock2), 1, "第二个请求应切换到 p2");
    assert_eq!(chat_hits(&mock1), 1, "p1 在冷却中,不应再被请求");
    app.wait_admin(
        &format!("/api/providers/{p2}"),
        Duration::from_secs(5),
        |p| p["cooldown_kind"] == "rate_limit",
    )
    .await;

    // 两个渠道都耗尽:返回 429 + Retry-After(最近恢复时间)。
    let resp = chat(&app, &user.api_key).await;
    assert_eq!(resp.status(), 429, "全部渠道耗尽应回 429");
    let retry_after: u64 = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .expect("429 应带 Retry-After 头");
    assert!(
        (50..=60).contains(&retry_after),
        "Retry-After 应接近重置时间: {retry_after}"
    );
    let body: Value = resp.json().await.unwrap();
    assert!(
        body.to_string().contains("cooling down"),
        "错误体应说明全部渠道冷却中: {body}"
    );
    assert_eq!(chat_hits(&mock1), 1);
    assert_eq!(chat_hits(&mock2), 1);

    // 容量 API 两个渠道都显示耗尽。
    let cap = app.admin_get("/api/channels/capacity").await;
    assert!(capacity_item(&cap, &p1)["exhausted_until"].is_string());
    assert!(capacity_item(&cap, &p2)["exhausted_until"].is_string());
}

#[tokio::test]
async fn quota_reset_time_in_error_body_cools_until_reset() {
    let mock = MockUpstream::start().await;
    let app = TestApp::spawn_with_env(&[("AIKUN_MAX_RETRIES", "1")]).await;
    let user = seed_user(&app).await;
    let p = seed(&app, &mock, "reset-p").await;

    // 上游文案用北京时间(UTC+8)写重置时间;应被解析为准确到期时间,
    // 而不是只冷却默认的 10 分钟。
    let target = Utc::now() + chrono::Duration::seconds(7200);
    let beijing = FixedOffset::east_opt(8 * 3600).unwrap();
    let text = target
        .with_timezone(&beijing)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    mock.push_json(
        429,
        json!({
            "error": {
                "message": format!("[1308][已达到 5 小时的使用上限。您的限额将在 {text} 重置。]"),
                "type": "rate_limit_error"
            }
        }),
    );
    let resp = chat(&app, &user.api_key).await;
    assert_eq!(resp.status(), 429);

    let state = app
        .wait_admin(
            &format!("/api/providers/{p}"),
            Duration::from_secs(5),
            |p| p["cooldown_kind"] == "quota",
        )
        .await;
    let until = state["cooldown_until"].as_str().expect("冷却截止时间");
    let until = DateTime::parse_from_rfc3339(until)
        .unwrap()
        .with_timezone(&Utc);
    let diff = (until - target).num_seconds().abs();
    assert!(
        diff <= 5,
        "冷却应到上游重置时间(约 2 小时后),实际差 {diff}s: {state}"
    );
}

#[tokio::test]
async fn daily_token_budget_exhaustion_skips_channel_and_switches() {
    let mock1 = MockUpstream::start().await;
    let mock2 = MockUpstream::start().await;
    let app = TestApp::spawn_with_env(&[
        ("AIKUN_MAX_RETRIES", "1"),
        ("AIKUN_CAPACITY_USAGE_REFRESH_SECS", "1"),
    ])
    .await;
    let user = seed_user(&app).await;
    let p1 = seed(&app, &mock1, "budget-p1").await;
    let (status, updated) = patch_json(
        &app,
        &format!("/api/providers/{p1}"),
        json!({"daily_token_budget": 5}),
    )
    .await;
    assert_eq!(status, 200, "{updated}");
    assert_eq!(updated["daily_token_budget"], 5);

    // mock 默认响应 usage total=8 tokens > 预算 5。
    let resp = chat(&app, &user.api_key).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(chat_hits(&mock1), 1);

    // 等后台滚动用量同步 → 容量 API 显示今日用量与耗尽时间。
    let cap = app
        .wait_admin("/api/channels/capacity", Duration::from_secs(10), |v| {
            v["items"].as_array().is_some_and(|items| {
                items.iter().any(|i| {
                    i["provider_id"] == p1.as_str()
                        && i["exhausted_until"].is_string()
                        && i["used_today"].as_u64().unwrap_or(0) >= 5
                })
            })
        })
        .await;
    let item = capacity_item(&cap, &p1);
    assert_eq!(item["daily_token_budget"], 5);
    assert!(
        item["exhausted_reason"]
            .as_str()
            .unwrap_or("")
            .contains("预算"),
        "{item}"
    );
    // 后台同步同时给渠道写入冷却(直到次日 UTC 零点)。
    let state = app
        .wait_admin(
            &format!("/api/providers/{p1}"),
            Duration::from_secs(5),
            |p| p["cooldown_kind"] == "quota",
        )
        .await;
    assert!(secs_until(&state["cooldown_until"]) > 60, "{state}");

    // 第二个渠道就绪后,预算耗尽的 p1 被跳过,请求切到 p2。
    let _p2 = seed(&app, &mock2, "budget-p2").await;
    let resp = chat(&app, &user.api_key).await;
    assert_eq!(resp.status(), 200, "应切换到未超预算的渠道");
    assert_eq!(chat_hits(&mock2), 1);
    assert_eq!(chat_hits(&mock1), 1);

    // 手动刷新容量接口也可用(POST 返回最新快照)。
    let resp = app
        .client()
        .post(format!("{}/api/channels/capacity", app.base))
        .bearer_auth(app.admin_token().await)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let refreshed: Value = resp.json().await.unwrap();
    assert!(capacity_item(&refreshed, &p1)["exhausted_until"].is_string());
}

#[tokio::test]
async fn cache_admin_api_toggles_mode_counts_hits_and_respects_ttl() {
    let mock = MockUpstream::start().await;
    let app = TestApp::spawn_with_env(&[]).await;
    let user = seed_user(&app).await;
    let _p = seed(&app, &mock, "cache-p").await;

    // 默认关闭。
    let initial = app.admin_get("/api/cache").await;
    assert_eq!(initial["mode"], "off");
    assert_eq!(initial["stats"]["hits"], 0);

    // 运行时切到 deterministic + TTL 1 秒,写入 settings 并立即生效。
    let (status, cache) = patch_json(
        &app,
        "/api/cache",
        json!({"mode": "deterministic", "ttl_secs": 3}),
    )
    .await;
    assert_eq!(status, 200, "{cache}");
    assert_eq!(cache["mode"], "deterministic");
    assert_eq!(cache["ttl_secs"], 3);

    let body = json!({
        "model": MODEL,
        "messages": [{"role": "user", "content": "cache me"}],
        "temperature": 0
    });
    let first = chat_body(&app, &user.api_key, body.clone()).await;
    assert_eq!(first.status(), 200);
    assert_eq!(
        first
            .headers()
            .get("x-aikun-cache")
            .and_then(|v| v.to_str().ok()),
        Some("MISS"),
        "可缓存请求未命中应带 MISS"
    );
    assert_eq!(chat_hits(&mock), 1);

    // 相同请求(含 temperature=0)第二次命中缓存,不再触达上游。
    let second = chat_body(&app, &user.api_key, body.clone()).await;
    assert_eq!(second.status(), 200);
    assert_eq!(
        second
            .headers()
            .get("x-aikun-cache")
            .and_then(|v| v.to_str().ok()),
        Some("HIT")
    );
    assert_eq!(chat_hits(&mock), 1, "命中缓存不应再请求上游");

    let stats = app.admin_get("/api/cache").await;
    assert_eq!(stats["stats"]["hits"], 1);
    assert!(stats["stats"]["stores"].as_u64().unwrap_or(0) >= 1);
    assert!(stats["stats"]["entries"].as_u64().unwrap_or(0) >= 1);
    assert!(stats["stats"]["hit_rate"].as_f64().unwrap_or(0.0) > 0.0);

    // 带 temperature>0 的请求在 deterministic 模式不缓存。
    let non_det = json!({
        "model": MODEL,
        "messages": [{"role": "user", "content": "no cache"}],
        "temperature": 0.7
    });
    let a = chat_body(&app, &user.api_key, non_det.clone()).await;
    assert_eq!(a.status(), 200);
    let b = chat_body(&app, &user.api_key, non_det.clone()).await;
    assert_eq!(b.status(), 200);
    assert!(b.headers().get("x-aikun-cache").is_none());
    assert_eq!(chat_hits(&mock), 3);

    // 等 TTL 过期后同一请求重新回源。
    tokio::time::sleep(Duration::from_millis(3300)).await;
    let third = chat_body(&app, &user.api_key, body.clone()).await;
    assert_eq!(third.status(), 200);
    assert_eq!(
        third
            .headers()
            .get("x-aikun-cache")
            .and_then(|v| v.to_str().ok()),
        Some("MISS"),
        "TTL 过期后应重新回源"
    );
    assert_eq!(chat_hits(&mock), 4);

    // 关闭缓存立即生效。
    let (status, off) = patch_json(&app, "/api/cache", json!({"mode": "off"})).await;
    assert_eq!(status, 200);
    assert_eq!(off["mode"], "off");
    let fourth = chat_body(&app, &user.api_key, body.clone()).await;
    assert_eq!(fourth.status(), 200);
    assert_eq!(chat_hits(&mock), 5);

    // 非法参数 400。
    let (status, bad) = patch_json(&app, "/api/cache", json!({"mode": "turbo"})).await;
    assert_eq!(status, 400, "{bad}");
    assert_eq!(bad["code"], "invalid_cache_mode");
    let (status, bad) = patch_json(&app, "/api/cache", json!({"ttl_secs": 0})).await;
    assert_eq!(status, 400, "{bad}");
    assert_eq!(bad["code"], "invalid_cache_ttl");
    let (status, bad) = patch_json(&app, "/api/cache", json!({})).await;
    assert_eq!(status, 400, "{bad}");
    assert_eq!(bad["code"], "no_fields_to_update");
}
