//! 渠道限流/额度不足的自动冷却(端到端):上游回 429(限流)、402 或额度类
//! 403 时渠道进入临时冷却——选路跳过、不计连败、不禁用;到期自动恢复,
//! 也可在管理端手动解除;冷却时长取 Retry-After → 渠道覆盖 → 全局默认。
//! 全部候选都在冷却时客户端拿到 429 + Retry-After,而不是 503。

mod common;

use chrono::{DateTime, Utc};
use common::{MockUpstream, ProviderSeed, TestApp};
use serde_json::{Value, json};
use std::time::Duration;

const MODEL: &str = "gpt-4";

/// 一次标准补全请求。
async fn chat(app: &TestApp, key: &str) -> reqwest::Response {
    app.client()
        .post(format!("{}/v1/chat/completions", app.base))
        .bearer_auth(key)
        .json(&json!({
            "model": MODEL,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap()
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

fn chat_hits(mock: &MockUpstream) -> usize {
    mock.requests()
        .iter()
        .filter(|r| r.path.ends_with("/chat/completions"))
        .count()
}

fn cooldown_secs_left(p: &Value) -> i64 {
    let until = p["cooldown_until"].as_str().expect("cooldown_until");
    let until = DateTime::parse_from_rfc3339(until)
        .expect("cooldown_until 是 RFC3339")
        .with_timezone(&Utc);
    (until - Utc::now()).num_seconds()
}

fn cooldown_secs_left_f(p: &Value) -> f64 {
    let until = p["cooldown_until"].as_str().expect("cooldown_until");
    let until = DateTime::parse_from_rfc3339(until)
        .expect("cooldown_until 是 RFC3339")
        .with_timezone(&Utc);
    (until - Utc::now()).num_milliseconds() as f64 / 1000.0
}

async fn setup(env: &[(&str, &str)]) -> (MockUpstream, TestApp, common::TestUser, String) {
    let mock = MockUpstream::start().await;
    let app = TestApp::spawn_with_env(env).await;
    let user = app.seed_user_funded().await;
    let pid = app
        .seed_provider(&ProviderSeed {
            name: "p-cooldown",
            base_url: &mock.base,
            models: &[MODEL],
            ..ProviderSeed::default()
        })
        .await;
    (mock, app, user, pid)
}

/// 限流(429):冷却期内不再打上游、回 429 + Retry-After;渠道仍启用、无禁用
/// 原因;到期自动恢复。
#[tokio::test]
async fn rate_limit_cools_channel_down_and_recovers_automatically() {
    // 冷却时长压到 1 秒,验证到期自动恢复(默认 300 秒等不起)。
    let (mock, app, user, pid) = setup(&[("AIKUN_RATE_LIMIT_COOLDOWN_SECS", "1")]).await;

    mock.push_json(
        429,
        json!({"error": {"message": "rate limit exceeded", "type": "rate_limit_error"}}),
    );
    let resp = chat(&app, &user.api_key).await;
    assert_eq!(resp.status(), 429, "第一次请求拿到上游的 429");
    assert_eq!(chat_hits(&mock), 1);

    // 渠道进入冷却:管理面可见,但仍是启用状态、没有自动禁用。
    let p = app
        .wait_admin(
            &format!("/api/providers/{pid}"),
            Duration::from_secs(5),
            |p| !p["cooldown_kind"].as_str().unwrap_or("").is_empty(),
        )
        .await;
    assert_eq!(p["cooldown_kind"], "rate_limit");
    assert!(p["cooldown_until"].is_string(), "{p}");
    assert!(
        p["cooldown_reason"]
            .as_str()
            .unwrap_or("")
            .contains("rate limit exceeded")
    );
    assert_eq!(p["is_active"], true, "冷却不禁用渠道: {p}");
    assert_eq!(p["disabled_reason"], "", "{p}");

    // 冷却期内的请求:选路跳过该渠道(不再打上游),客户端收 429 + Retry-After。
    let resp = chat(&app, &user.api_key).await;
    assert_eq!(resp.status(), 429);
    let retry_after: u64 = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .expect("冷却中的 429 应带 Retry-After")
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        (1..=2).contains(&retry_after),
        "Retry-After 应约等于剩余冷却时间,实际 {retry_after}"
    );
    let body = resp.json::<Value>().await.unwrap();
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("cooling down")
    );
    assert_eq!(chat_hits(&mock), 1, "冷却期内不应再打上游");

    // 到期自动恢复:不需要人工启用。
    tokio::time::sleep(Duration::from_millis(1300)).await;
    let resp = chat(&app, &user.api_key).await;
    assert_eq!(
        resp.status(),
        200,
        "{}",
        resp.text().await.unwrap_or_default()
    );
    assert_eq!(chat_hits(&mock), 2);
}

/// 连续限流失败:前 5 次保持基础冷却;第 6 次起等待翻倍(基 1 秒 → 2 秒),
/// 手动解除冷却会清零连续失败计数,下一次失败回到 1 秒。
#[tokio::test]
async fn consecutive_rate_limit_failures_back_off_and_manual_clear_resets() {
    let (mock, app, user, pid) = setup(&[("AIKUN_RATE_LIMIT_COOLDOWN_SECS", "1")]).await;
    let mut prev_until: Option<String> = None;

    for i in 1..=5 {
        let hits_before = chat_hits(&mock);
        mock.push_json(
            429,
            json!({"error": {"message": "rate limit exceeded", "type": "rate_limit_error"}}),
        );
        let resp = chat(&app, &user.api_key).await;
        assert_eq!(resp.status(), 429, "第 {i} 次应拿到上游 429");
        assert_eq!(chat_hits(&mock), hits_before + 1, "第 {i} 次应实际打到上游");
        let prev = prev_until.clone();
        let p = app
            .wait_admin(
                &format!("/api/providers/{pid}"),
                Duration::from_secs(5),
                |p| {
                    p["cooldown_kind"] == "rate_limit"
                        && p["cooldown_until"]
                            .as_str()
                            .is_some_and(|u| Some(u) != prev.as_deref())
                },
            )
            .await;
        prev_until = p["cooldown_until"].as_str().map(str::to_string);
        let left = cooldown_secs_left_f(&p);
        assert!(
            left <= 1.5,
            "连续第 {i} 次(未超过 5 次)应保持基础 1 秒,实际剩余 {left:.2}s"
        );
        tokio::time::sleep(Duration::from_millis(1200)).await;
    }

    // 第 6 次:1s 基础等待翻倍为 2s
    let hits_before = chat_hits(&mock);
    mock.push_json(
        429,
        json!({"error": {"message": "rate limit exceeded", "type": "rate_limit_error"}}),
    );
    let resp = chat(&app, &user.api_key).await;
    assert_eq!(resp.status(), 429);
    assert_eq!(chat_hits(&mock), hits_before + 1);
    let prev = prev_until.clone();
    let p = app
        .wait_admin(
            &format!("/api/providers/{pid}"),
            Duration::from_secs(5),
            |p| {
                p["cooldown_kind"] == "rate_limit"
                    && p["cooldown_until"]
                        .as_str()
                        .is_some_and(|u| Some(u) != prev.as_deref())
            },
        )
        .await;
    prev_until = p["cooldown_until"].as_str().map(str::to_string);
    let left = cooldown_secs_left_f(&p);
    assert!(
        left > 1.5 && left <= 2.5,
        "第 6 次失败应把基础 1 秒翻倍到 2 秒,实际剩余 {left:.2}s"
    );

    // 手动解除冷却 = 重新计时:下一次失败回到基础 1 秒(否则按第 7 次为 4 秒)
    let cleared = patch_provider(&app, &pid, json!({"clear_cooldown": true})).await;
    assert!(cleared["cooldown_until"].is_null(), "{cleared}");
    let hits_before = chat_hits(&mock);
    mock.push_json(
        429,
        json!({"error": {"message": "rate limit exceeded", "type": "rate_limit_error"}}),
    );
    let resp = chat(&app, &user.api_key).await;
    assert_eq!(resp.status(), 429);
    assert_eq!(chat_hits(&mock), hits_before + 1);
    let prev = prev_until.clone();
    let p = app
        .wait_admin(
            &format!("/api/providers/{pid}"),
            Duration::from_secs(5),
            |p| {
                p["cooldown_kind"] == "rate_limit"
                    && p["cooldown_until"]
                        .as_str()
                        .is_some_and(|u| Some(u) != prev.as_deref())
            },
        )
        .await;
    let left = cooldown_secs_left_f(&p);
    assert!(
        left < 1.6,
        "手动解除冷却后计数应清零,下一次回到 1 秒,实际剩余 {left:.2}s"
    );
}

/// 上游给了 Retry-After 就按它冷却(优先于渠道覆盖与全局默认)。
#[tokio::test]
async fn retry_after_header_wins_over_configured_durations() {
    let (mock, app, user, pid) = setup(&[("AIKUN_RATE_LIMIT_COOLDOWN_SECS", "500")]).await;
    patch_provider(&app, &pid, json!({"rate_limit_cooldown_secs": 400})).await;

    mock.push_json_with_headers(
        429,
        &[("retry-after", "120")],
        json!({"error": {"message": "slow down", "type": "rate_limit_error"}}),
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
    let left = cooldown_secs_left(&p);
    assert!(
        (110..=121).contains(&left),
        "应按 Retry-After=120 冷却,实际剩余 {left}s"
    );
}

/// 额度不足(402):按渠道覆盖时长冷却;管理端可手动解除,解除后立刻恢复可选。
#[tokio::test]
async fn quota_exhaustion_uses_channel_override_and_can_be_cleared() {
    let (mock, app, user, pid) = setup(&[("AIKUN_QUOTA_COOLDOWN_SECS", "900")]).await;
    let patched = patch_provider(&app, &pid, json!({"quota_cooldown_secs": 30})).await;
    assert_eq!(patched["quota_cooldown_secs"], 30);
    assert_eq!(
        patched["rate_limit_cooldown_secs"], 0,
        "未覆盖的保持全局默认"
    );

    mock.push_json(
        402,
        json!({"error": {"message": "insufficient balance", "type": "insufficient_quota"}}),
    );
    let resp = chat(&app, &user.api_key).await;
    assert_eq!(resp.status(), 402);

    let p = app
        .wait_admin(
            &format!("/api/providers/{pid}"),
            Duration::from_secs(5),
            |p| p["cooldown_kind"] == "quota",
        )
        .await;
    let left = cooldown_secs_left(&p);
    assert!(
        (20..=31).contains(&left),
        "应按渠道覆盖的 30 秒冷却,实际剩余 {left}s"
    );
    assert_eq!(p["is_active"], true, "额度不足不禁用渠道: {p}");

    // 冷却期内:429 + Retry-After
    let resp = chat(&app, &user.api_key).await;
    assert_eq!(resp.status(), 429);
    assert!(resp.headers().get(reqwest::header::RETRY_AFTER).is_some());

    // 手动解除:冷却状态清空,下一次请求立刻恢复。
    let cleared = patch_provider(&app, &pid, json!({"clear_cooldown": true})).await;
    assert!(cleared["cooldown_until"].is_null(), "{cleared}");
    assert_eq!(cleared["cooldown_kind"], "");
    let resp = chat(&app, &user.api_key).await;
    assert_eq!(
        resp.status(),
        200,
        "{}",
        resp.text().await.unwrap_or_default()
    );
    assert_eq!(chat_hits(&mock), 2);
}

/// 额度类 403(错误体写明余额/额度不足)不是凭证失效:只冷却,不触发
/// 「401/403 立即自动禁用」。
#[tokio::test]
async fn quota_style_403_cools_down_instead_of_disabling() {
    let (mock, app, user, pid) = setup(&[("AIKUN_QUOTA_COOLDOWN_SECS", "45")]).await;
    mock.push_json(
        403,
        json!({"error": {"message": "余额不足,请充值", "type": "insufficient_quota"}}),
    );
    let resp = chat(&app, &user.api_key).await;
    // 上游 403 对客户端掩码为 502(不泄露渠道凭证失败细节);换渠道时唯一
    // 渠道已进入冷却,无渠道可换。
    assert_eq!(resp.status(), 502, "403 掩码 + 无可换渠道");

    let p = app
        .wait_admin(
            &format!("/api/providers/{pid}"),
            Duration::from_secs(5),
            |p| p["cooldown_kind"] == "quota" && p["health_status"] == "degraded",
        )
        .await;
    assert_eq!(p["is_active"], true, "额度类 403 不应自动禁用: {p}");
    assert_eq!(p["disabled_reason"], "", "{p}");
    assert_eq!(p["health_status"], "degraded", "{p}");
}

/// 多渠道:一个渠道限流进入冷却后,请求落到另一个渠道,客户端无感。
///
/// 铺排必须确定(同 e2e.rs 的 channel_affinity_sticks_then_repins_after_failure):
/// 先只建会被限流的渠道并成功一次,这把 key 的请求就钉在它上面;再建备用渠道。
/// 两个渠道一开始就都在的话,选路是按「优先级 × 权重」加权的随机:首个请求有
/// 小概率直接落到备用渠道并钉住,限流渠道一次都不会被打到,冷却也就不会发生
/// (2026-12-17 CI 上这样失败过)。
#[tokio::test]
async fn cooled_channel_is_skipped_in_favour_of_healthy_one() {
    let limited = MockUpstream::start().await;
    let healthy = MockUpstream::start().await;
    let app = TestApp::spawn_with_env(&[("AIKUN_RATE_LIMIT_COOLDOWN_SECS", "600")]).await;
    let user = app.seed_user_funded().await;
    let limited_id = app
        .seed_provider(&ProviderSeed {
            name: "p-limited",
            base_url: &limited.base,
            models: &[MODEL],
            priority: 100,
            ..ProviderSeed::default()
        })
        .await;

    // 唯一渠道成功一次 → (api_key, gpt-4) 钉到 p-limited;钉住写库是
    // fire-and-forget,留 500ms 收敛。
    let resp = chat(&app, &user.api_key).await;
    assert_eq!(resp.status(), 200);
    assert_eq!(chat_hits(&limited), 1, "只有 p-limited 时这次请求必然经它");
    tokio::time::sleep(Duration::from_millis(500)).await;

    // 备用渠道加入。之后 p-limited 限流一次 → 冷却;这次请求由 p-healthy 接手
    // (客户端无感),之后的请求不再选它。
    app.seed_provider(&ProviderSeed {
        name: "p-healthy",
        base_url: &healthy.base,
        models: &[MODEL],
        priority: 0,
        ..ProviderSeed::default()
    })
    .await;
    limited.push_json(
        429,
        json!({"error": {"message": "rate limit exceeded", "type": "rate_limit_error"}}),
    );
    let before = chat_hits(&limited);
    for _ in 0..6 {
        let resp = chat(&app, &user.api_key).await;
        assert_eq!(resp.status(), 200);
    }
    let limited_after = chat_hits(&limited) - before;
    let healthy_hits = chat_hits(&healthy);
    assert!(
        limited_after >= 1,
        "钉住的 p-limited 应先吃到这次限流,实际额外命中 {limited_after}"
    );
    assert!(
        limited_after <= 2,
        "冷却中的渠道至多再被打一次(冷却落库前的在途请求),实际 {limited_after}"
    );
    assert!(
        healthy_hits >= 6 - limited_after,
        "没落到 p-limited 的请求都应由 p-healthy 承接:healthy {healthy_hits} / limited {limited_after}"
    );

    // 失败记录(冷却)是 fire-and-forget 写库:轮询到为止。
    let mut p = app.provider(&limited_id).await;
    for _ in 0..50 {
        if p["cooldown_kind"] == "rate_limit" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        p = app.provider(&limited_id).await;
    }
    assert_eq!(p["cooldown_kind"], "rate_limit", "{p}");
}

/// 时长覆盖的边界:越界返回 400,不静默夹取。
#[tokio::test]
async fn cooldown_override_range_is_validated() {
    let (_mock, app, _user, pid) = setup(&[]).await;
    let resp = app
        .client()
        .patch(format!("{}/api/providers/{pid}", app.base))
        .bearer_auth(app.admin_token().await)
        .json(&json!({"rate_limit_cooldown_secs": 100_000}))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status() == 400 || resp.status() == 422,
        "越界应被拒绝,实际 {}",
        resp.status()
    );
    let resp = app
        .client()
        .patch(format!("{}/api/providers/{pid}", app.base))
        .bearer_auth(app.admin_token().await)
        .json(&json!({"quota_cooldown_secs": -1}))
        .send()
        .await
        .unwrap();
    assert!(
        resp.status() == 400 || resp.status() == 422,
        "负数应被拒绝,实际 {}",
        resp.status()
    );
    // 合法上限(一天)与 0(全局默认)都能保存
    let p = patch_provider(&app, &pid, json!({"quota_cooldown_secs": 86_400})).await;
    assert_eq!(p["quota_cooldown_secs"], 86_400);
    let p = patch_provider(&app, &pid, json!({"quota_cooldown_secs": 0})).await;
    assert_eq!(p["quota_cooldown_secs"], 0);
}
