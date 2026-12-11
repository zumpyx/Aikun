//! 出网中断识别(端到端):所有渠道的探测都在传输层失败 → 判定本机出网断了,
//! 后台模型实测整轮跳过;恢复后照常。
//!
//! 2026-12-11 实录的复现:SSH 反向隧道断了近 3 小时,每 30 秒一轮的健康探测
//! 把所有渠道判成 unhealthy,30 分钟一轮的模型实测照常打上游、全失败——
//! 把连败计数垫到远超自动禁用阈值、把 EMA 刷烂,恢复后还要等下一轮才变绿。

mod common;

use common::{MockUpstream, ProviderSeed, TestApp};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// 两个渠道都连不上(传输层失败)的地址。
const UNREACHABLE: &str = "http://127.0.0.1:1";

/// 等被测进程的日志里出现 `needle`;超时把已有日志一并打出来。
async fn wait_log(app: &TestApp, needle: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        let text = app.log_text();
        if text.contains(needle) {
            return text;
        }
        assert!(
            Instant::now() < deadline,
            "日志里没有等到 {needle:?}:\n{text}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// `needle` 之后的日志(没有则整段为空)。
fn after<'a>(text: &'a str, needle: &str) -> &'a str {
    text.split_once(needle).map(|(_, rest)| rest).unwrap_or("")
}

async fn point_at(app: &TestApp, id: &str, mock: &MockUpstream) {
    let resp = app
        .client()
        .patch(format!("{}/api/providers/{id}", app.base))
        .bearer_auth(app.admin_token().await)
        .json(&json!({
            "openai_base_url": mock.base,
            "anthropic_base_url": mock.base
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
}

/// 健康探测 5s 一轮(配置下限),模型实测 7s 一轮:两个节拍错开,模型实测
/// 的每一轮都落在"出网状态已由上一轮探测更新之后",断网期间全部跳过。
#[tokio::test]
async fn egress_outage_is_detected_and_model_tests_wait_for_recovery() {
    let mock = MockUpstream::start().await;
    let app = TestApp::spawn_capturing_logs(&[
        ("AIKUN_HEALTH_CHECK_INTERVAL", "5"),
        ("AIKUN_MODEL_TEST_INTERVAL_SECS", "7"),
        ("RUST_LOG", "aikun=info,tower_http=info"),
    ])
    .await;
    let p1 = app
        .seed_provider(&ProviderSeed {
            name: "p1",
            base_url: UNREACHABLE,
            ..ProviderSeed::default()
        })
        .await;
    let p2 = app
        .seed_provider(&ProviderSeed {
            name: "p2",
            base_url: UNREACHABLE,
            ..ProviderSeed::default()
        })
        .await;

    // ---- 出网中断:探测全部在传输层失败 → 明确说出"这像本机出网" ----
    let text = wait_log(&app, "出网链路疑似中断", Duration::from_secs(20)).await;
    assert!(
        text.contains("2/2 个探测都在传输层失败"),
        "告警要带上本轮探测数:{text}"
    );
    // 渠道健康态照常如实记不健康(管理面对外的枚举值是 down;从网关的视角
    // 确实连不上)
    let row = app
        .wait_admin(
            &format!("/api/providers/{p1}"),
            Duration::from_secs(10),
            |p| p["health_status"] == json!("down"),
        )
        .await;
    // 断网期间的基线:这几项不该再被后台任务推动
    let error_rate = row["error_rate"].clone();
    let latency = row["latency_ms"].clone();

    // ---- 中断期间:模型实测(7s 一轮)整轮跳过,不写实测结果、不动 EMA ----
    tokio::time::sleep(Duration::from_secs(8)).await;
    let text = app.log_text();
    let tail = after(&text, "出网链路疑似中断");
    assert!(
        tail.contains("Model test round skipped"),
        "断网期间模型实测应跳过:\n{tail}"
    );
    assert!(
        !tail.contains("Model test round complete"),
        "断网期间不该有跑完的实测轮:\n{tail}"
    );
    let page: Value = app.admin_get("/api/model-health").await;
    assert_eq!(page["total"], json!(0), "没有写任何实测结果: {page}");
    for id in [&p1, &p2] {
        let row = app.provider(id).await;
        assert_eq!(
            row["error_rate"], error_rate,
            "error_rate 不该被断网刷高:{row}"
        );
        assert_eq!(row["latency_ms"], latency, "延迟 EMA 不该被断网推动:{row}");
    }

    // ---- 恢复:渠道重新连得上 → 报一次恢复,下一轮模型实测照常跑完 ----
    point_at(&app, &p1, &mock).await;
    point_at(&app, &p2, &mock).await;
    wait_log(&app, "出网链路恢复", Duration::from_secs(20)).await;
    // 下一个实测节拍(7s)照常跑完——前面已断言过中断期间一条 complete 都没有,
    // 所以这里等到的必然是恢复之后的那一轮
    let text = wait_log(&app, "Model test round complete", Duration::from_secs(20)).await;
    assert!(
        text.find("出网链路恢复") < text.find("Model test round complete"),
        "实测轮必须在恢复之后:{text}"
    );
    // 实测结果写回来了,而且是健康的
    let page = app
        .wait_admin(
            &format!("/api/model-health?provider_id={p1}"),
            Duration::from_secs(10),
            |page| {
                page["total"].as_i64() == Some(1) && page["items"][0]["status"] == json!("healthy")
            },
        )
        .await;
    assert_eq!(page["items"][0]["model"], json!("gpt-4"), "{page}");
}

/// 只有一个渠道时不下"出网中断"的结论(分不清是它挂了还是本机断网):
/// 日志里不出告警,模型实测照常跑——渠道照常被判 unhealthy。
#[tokio::test]
async fn single_unreachable_channel_is_not_called_an_egress_outage() {
    let app = TestApp::spawn_capturing_logs(&[
        ("AIKUN_HEALTH_CHECK_INTERVAL", "5"),
        ("AIKUN_MODEL_TEST_INTERVAL_SECS", "7"),
        ("RUST_LOG", "aikun=info,tower_http=info"),
    ])
    .await;
    let p1 = app
        .seed_provider(&ProviderSeed {
            name: "p1",
            base_url: UNREACHABLE,
            ..ProviderSeed::default()
        })
        .await;

    app.wait_admin(
        &format!("/api/providers/{p1}"),
        Duration::from_secs(15),
        |p| p["health_status"] == json!("down"),
    )
    .await;
    // 等到一轮模型实测的节拍(7s)过去
    let _ = wait_log(&app, "Model test round complete", Duration::from_secs(20)).await;
    let text = app.log_text();
    assert!(
        !text.contains("出网链路疑似中断"),
        "单渠道连不上不能断成本机出网问题:\n{text}"
    );
    assert!(
        !text.contains("Model test round skipped"),
        "没有出网中断的结论就不该跳过:{text}"
    );
}

/// 系统时钟巡检:上游响应的 `Date` 头与本机时间差得太远时告警一次(同一个
/// 偏移不重复),对上之后报一次恢复。2026-12-12 实录:正式机时钟落后 6 小时
/// 48 分,没有任何一行日志提到——闲时免费窗口却按它算。
#[tokio::test]
async fn clock_skew_against_upstream_is_reported_once_until_recovered() {
    let mock = MockUpstream::start().await;
    // 上游时钟比本机快 7 小时 = 本机落后 7 小时
    mock.set_date_offset(Duration::from_secs(7 * 3600));
    let app = TestApp::spawn_capturing_logs(&[
        ("AIKUN_HEALTH_CHECK_INTERVAL", "5"),
        ("RUST_LOG", "aikun=info,tower_http=info"),
    ])
    .await;
    app.seed_provider(&ProviderSeed {
        name: "p1",
        base_url: &mock.base,
        ..ProviderSeed::default()
    })
    .await;

    let text = wait_log(&app, "系统时钟与上游时间对不上", Duration::from_secs(20)).await;
    // Date 头只精确到秒,再算上探测延迟:7 小时上下差一两秒都算对
    let near_seven_hours = text.contains("6h 59m") || text.contains("7h 0m");
    assert!(
        text.contains("behind 上游时间") && near_seven_hours,
        "告警要写明落后约 7 小时:{text}"
    );
    assert!(text.contains("请检查 NTP"), "告警要给出处置方向:{text}");

    // 同一个偏移再探几轮:不重复告警
    tokio::time::sleep(Duration::from_secs(6)).await;
    let text = app.log_text();
    assert_eq!(
        text.matches("系统时钟与上游时间对不上").count(),
        1,
        "持续偏移只报一次:{text}"
    );

    // 上游时间对上了(本机校时之后就是这种效果):报一次恢复
    mock.set_date_offset(Duration::ZERO);
    let text = wait_log(&app, "系统时钟与上游时间重新对上", Duration::from_secs(20)).await;
    assert_eq!(
        text.matches("系统时钟与上游时间重新对上").count(),
        1,
        "恢复只报一次:{text}"
    );
}
