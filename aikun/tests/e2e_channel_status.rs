//! 渠道状态管理(端到端):自动禁用的渠道在健康探测通过后自动重新启用;
//! 手动禁用不会被自动恢复;reset_state 一次清冷却 / 连败 / 错误率 / 延迟;
//! 批量 clear_cooldown / reset_state 生效。

mod common;

use chrono::{DateTime, Utc};
use common::{MockUpstream, ProviderSeed, TestApp, TestUser};
use serde_json::{Value, json};
use std::time::Duration;

const MODEL: &str = "gpt-4";

async fn chat_model(app: &TestApp, key: &str, model: &str) -> reqwest::Response {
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

async fn chat(app: &TestApp, key: &str) -> reqwest::Response {
    chat_model(app, key, MODEL).await
}

async fn patch_provider(app: &TestApp, id: &str, body: Value) -> Value {
    let resp = app
        .client()
        .patch(format!("{}/api/providers/{id}", app.base))
        .bearer_auth(app.admin_token().await)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "PATCH 失败: {:?}",
        resp.text().await.unwrap_or_default()
    );
    resp.json::<Value>().await.unwrap()
}

async fn bulk(app: &TestApp, action: &str, ids: &[String]) -> Value {
    let resp = app
        .client()
        .post(format!("{}/api/providers/bulk", app.base))
        .bearer_auth(app.admin_token().await)
        .json(&json!({ "action": action, "ids": ids }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "bulk 失败: {:?}",
        resp.text().await.unwrap_or_default()
    );
    resp.json::<Value>().await.unwrap()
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

fn secs_until(ts: &Value) -> i64 {
    let until = ts.as_str().expect("时间戳应为字符串");
    let parsed = DateTime::parse_from_rfc3339(until).expect("RFC3339");
    (parsed.with_timezone(&Utc) - Utc::now()).num_seconds()
}

/// 自动禁用(连续失败达阈值)的渠道,健康探测通过后自动重新启用。
#[tokio::test]
async fn auto_disabled_channel_is_re_enabled_after_healthy_probe() {
    let mock = MockUpstream::start().await;
    // 阈值压到 1 次失败;健康巡检 5 秒一轮(下限),让它在一两轮内恢复。
    let app = TestApp::spawn_with_env(&[
        ("AIKUN_AUTO_DISABLE_THRESHOLD", "1"),
        // 只尝试一次:500 不立刻同步禁用渠道,重试会撞上 mock 的默认 200
        ("AIKUN_MAX_RETRIES", "1"),
        ("AIKUN_HEALTH_CHECK_INTERVAL", "5"),
    ])
    .await;
    let user: TestUser = app.seed_user_funded().await;
    let pid = seed(&app, &mock, "p-auto").await;

    mock.push_json(500, json!({"error": {"message": "boom"}}));
    let resp = chat(&app, &user.api_key).await;
    assert_eq!(resp.status(), 500);
    let p = app
        .wait_admin(
            &format!("/api/providers/{pid}"),
            Duration::from_secs(5),
            |p| p["is_active"] == false,
        )
        .await;
    assert!(
        !p["disabled_reason"].as_str().unwrap_or("").is_empty(),
        "自动禁用应带原因: {p}"
    );

    // 健康探测(GET /models 默认 200)通过 → 自动重新启用
    let p = app
        .wait_admin(
            &format!("/api/providers/{pid}"),
            Duration::from_secs(20),
            |p| p["is_active"] == true,
        )
        .await;
    assert_eq!(p["health_status"], "healthy", "{p}");
    assert_eq!(p["disabled_reason"], "", "{p}");
    assert_eq!(p["consecutive_failures"], 0, "{p}");

    // 恢复后立即可用
    let resp = chat(&app, &user.api_key).await;
    assert_eq!(
        resp.status(),
        200,
        "{}",
        resp.text().await.unwrap_or_default()
    );
}

/// 手动禁用(有意的启停)不会被健康巡检自动启用;reset_state 也不启用它。
#[tokio::test]
async fn manual_disable_is_not_auto_recovered() {
    let mock = MockUpstream::start().await;
    let app = TestApp::spawn_with_env(&[("AIKUN_HEALTH_CHECK_INTERVAL", "5")]).await;
    let _user = app.seed_user_funded().await;
    let pid = seed(&app, &mock, "p-manual").await;

    let p = patch_provider(&app, &pid, json!({"is_active": false})).await;
    assert_eq!(p["is_active"], false);
    // 跨过至少一轮健康巡检,仍保持禁用;手动禁用不应留下自动禁用原因
    tokio::time::sleep(Duration::from_millis(6500)).await;
    let p = app.provider(&pid).await;
    assert_eq!(p["is_active"], false, "手动禁用不应被自动恢复: {p}");
    assert_eq!(p["disabled_reason"], "", "{p}");

    let p = patch_provider(&app, &pid, json!({"reset_state": true})).await;
    assert_eq!(
        p["is_active"], false,
        "手动禁用的渠道 reset_state 不自动启用"
    );

    // 手动启用后恢复可选
    let p = patch_provider(&app, &pid, json!({"is_active": true})).await;
    assert_eq!(p["is_active"], true);
}

/// reset_state 清冷却 / 连败 / 错误率 / 延迟,健康回 unknown;批量操作同口径。
#[tokio::test]
async fn reset_state_and_bulk_actions() {
    let mock = MockUpstream::start().await;
    let app = TestApp::spawn_with_env(&[
        ("AIKUN_AUTO_DISABLE_THRESHOLD", "1"),
        ("AIKUN_MAX_RETRIES", "1"),
    ])
    .await;
    let user = app.seed_user_funded().await;
    let pid = seed(&app, &mock, "p-reset").await;
    let ids = vec![pid.clone()];

    // 429 → 限流冷却;批量清除冷却
    mock.push_json(
        429,
        json!({"error": {"message": "rate limit exceeded", "type": "rate_limit_error"}}),
    );
    let resp = chat(&app, &user.api_key).await;
    assert_eq!(resp.status(), 429);
    let p = app
        .wait_admin(
            &format!("/api/providers/{pid}"),
            Duration::from_secs(5),
            |p| p["cooldown_kind"] == "rate_limit",
        )
        .await;
    assert!(
        secs_until(&p["cooldown_until"]) > 60,
        "默认限流冷却应在未来: {p}"
    );
    let r = bulk(&app, "clear_cooldown", &ids).await;
    assert_eq!(r["succeeded"], 1, "{r}");
    let p = app.provider(&pid).await;
    assert!(p["cooldown_until"].is_null(), "{p}");
    assert_eq!(p["cooldown_kind"], "");

    // 500 → 自动禁用(阈值 1);批量 reset_state 重新启用并清运行态
    mock.push_json(500, json!({"error": {"message": "boom"}}));
    let resp = chat(&app, &user.api_key).await;
    assert_eq!(resp.status(), 500);
    let p = app
        .wait_admin(
            &format!("/api/providers/{pid}"),
            Duration::from_secs(5),
            |p| p["is_active"] == false,
        )
        .await;
    assert!(!p["disabled_reason"].as_str().unwrap_or("").is_empty());
    let r = bulk(&app, "reset_state", &ids).await;
    assert_eq!(r["succeeded"], 1, "{r}");
    let p = app.provider(&pid).await;
    assert_eq!(
        p["is_active"], true,
        "自动禁用的渠道 reset_state 应重新启用: {p}"
    );
    assert_eq!(p["health_status"], "unknown", "{p}");
    assert_eq!(p["disabled_reason"], "", "{p}");
    assert_eq!(p["error_rate"], 0.0, "{p}");
    assert_eq!(p["consecutive_failures"], 0, "{p}");
    assert_eq!(p["latency_ms"], 0.0, "{p}");

    // PATCH reset_state:给 p2 制造冷却后重置。p2 用独立模型,避免与 p1 同模型
    // 选路时随机落到 p1(那样 p2 永远等不到冷却)。
    let pid2 = app
        .seed_provider(&ProviderSeed {
            name: "p-reset-2",
            base_url: &mock.base,
            models: &["gpt-4-p2"],
            ..ProviderSeed::default()
        })
        .await;
    mock.push_json(
        429,
        json!({"error": {"message": "rate limit exceeded", "type": "rate_limit_error"}}),
    );
    let resp = chat_model(&app, &user.api_key, "gpt-4-p2").await;
    assert_eq!(resp.status(), 429);
    app.wait_admin(
        &format!("/api/providers/{pid2}"),
        Duration::from_secs(5),
        |p| p["cooldown_kind"] == "rate_limit",
    )
    .await;
    let p = patch_provider(&app, &pid2, json!({"reset_state": true})).await;
    assert!(p["cooldown_until"].is_null(), "{p}");
    assert_eq!(p["health_status"], "unknown", "{p}");

    // 批量启停仍可用
    let r = bulk(&app, "disable", &ids).await;
    assert_eq!(r["succeeded"], 1, "{r}");
    assert_eq!(app.provider(&pid).await["is_active"], false);
    let r = bulk(&app, "enable", &ids).await;
    assert_eq!(r["succeeded"], 1, "{r}");
    assert_eq!(app.provider(&pid).await["is_active"], true);
}
