//! WorkBuddy 国内版：设备登录、账号信息、个人号活动。
//!
//! 对话本身走适配器（`/v2/chat/completions` + 客户端头）。这里负责登录、
//! 把 refresh token 登记进凭证管理器，以及签到 / 连登 / 猫猫旅行 / 已完成任务领奖。
//! 企业号和静态 Key（`ck_` / `pt_`）没有个人成长体系，活动直接跳过。

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aikun_store::postgres::channels_store::NewProvider;
use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::channel::health::ProbeOutcome;
use crate::channel::oauth::{OAuthApp, TokenGrant, TokenManager};
use crate::channel::problem;

const KIND: &str = aikun_channels::adapters::workbuddy::KIND;
const SETTING_KEY: &str = "workbuddy_activities";
/// 登录流的有效期；过期的流在下一次 init / poll 时清掉。
const FLOW_TTL: Duration = Duration::from_secs(600);

// ---------- 上游根 ----------

/// API 根的覆盖值（对话、活动、模型目录、token 刷新）：空 = 官方 `www.workbuddy.cn`。
fn api_override_cell() -> &'static Mutex<String> {
    static CELL: LazyLock<Mutex<String>> = LazyLock::new(|| Mutex::new(String::new()));
    &CELL
}

/// 登录授权服务根的覆盖值：空 = 官方 `copilot.tencent.com`。
fn auth_override_cell() -> &'static Mutex<String> {
    static CELL: LazyLock<Mutex<String>> = LazyLock::new(|| Mutex::new(String::new()));
    &CELL
}

/// 配置的 API 根。
fn api_base() -> String {
    let overridden = api_override_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if overridden.is_empty() {
        aikun_channels::adapters::workbuddy::CN_BASE.to_string()
    } else {
        overridden
    }
}

fn auth_base() -> String {
    let overridden = auth_override_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if overridden.is_empty() {
        aikun_channels::adapters::workbuddy::CN_AUTH.to_string()
    } else {
        overridden
    }
}

/// 启动时调用（main.rs）：注入两个根的覆盖值（空 = 官方），把本应用登记进凭证
/// 管理器。配置在启动时一次性注入（与 `kimi_code::init` 同一做法）；端到端测试
/// 靠它把全部上游流量指向模拟服务。
pub fn init(api_base: String, auth_base: String) {
    for (cell, value) in [
        (api_override_cell(), api_base),
        (auth_override_cell(), auth_base),
    ] {
        *cell.lock().unwrap_or_else(|e| e.into_inner()) =
            value.trim().trim_end_matches('/').to_string();
    }
    TokenManager::shared().register_app(KIND, oauth_app);
}

/// `{api_base}{path}`。
fn url(path: &str) -> String {
    format!("{}{path}", api_base())
}

/// 渠道行填了地址就用它，否则配置的 API 根。
fn root(configured: &str) -> String {
    let configured = configured.trim().trim_end_matches('/');
    if configured.is_empty() {
        api_base()
    } else {
        configured.to_string()
    }
}

pub fn oauth_app(_provider: &aikun_channels::Provider) -> OAuthApp {
    OAuthApp {
        kind: KIND,
        token_url: url("/v2/plugin/auth/token/refresh"),
        client_id: "workbuddy",
        headers: Vec::new(),
        force_direct: false,
        extra_form: Vec::new(),
        grant: TokenGrant::WorkBuddy,
    }
}

pub fn default_models() -> Vec<String> {
    aikun_channels::adapters::workbuddy::DEFAULT_MODELS
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

pub fn note_uid(note: &str) -> String {
    aikun_channels::adapters::workbuddy::note_uid(note)
        .unwrap_or("")
        .to_string()
}

/// 备注里的企业标记（在线登录写入）。
fn is_enterprise(note: &str) -> bool {
    note.contains("enterprise=1")
}

/// 个人号才有成长体系：企业号和静态 Key（`ck_` / `pt_`）没有。
fn is_personal(enterprise: bool, access: &str) -> bool {
    !enterprise && !access.starts_with("ck_") && !access.starts_with("pt_")
}

// ---------- HTTP ----------

async fn send(
    client: &reqwest::Client,
    method: &str,
    url: &str,
    token: &str,
    uid: &str,
    body: Option<&str>,
    billing: bool,
) -> Result<(u16, Value, String), String> {
    let mut req = client.request(method.parse().unwrap_or(reqwest::Method::GET), url);
    req = req
        .header("Accept", "application/json, text/plain, */*")
        .header("X-Product", "SaaS")
        .header("X-Domain", "www.workbuddy.cn")
        .header("X-Request-ID", Uuid::new_v4().simple().to_string())
        .header("Authorization", format!("Bearer {token}"));
    if !uid.is_empty() {
        req = req.header("X-User-Id", uid);
    }
    if billing {
        req = req
            .header("Content-Type", "application/json")
            .header("User-Agent", "axios/1.16.1")
            .header("X-Client-Version", "5.11.3")
            .header("X-Client-Platform", "windows")
            .header("X-Client-Product", "WorkBuddy");
    } else {
        req = req
            .header("User-Agent", aikun_channels::adapters::workbuddy::chat_ua())
            .header("X-Client-Version", "5.11.3")
            .header("X-Client-Platform", "windows")
            .header("X-Client-Product", "WorkBuddy");
    }
    if let Some(b) = body {
        req = req
            .header("Content-Type", "application/json")
            .body(b.to_string());
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if status == 401 || crate::channel::oauth::session_dead(&value) {
        // access token 被上游提前吊销(本地缓存还没到期):标成已失效,下次取
        // token 先换发。
        TokenManager::shared().note_rejected(token);
    }
    Ok((status, value, text))
}

fn biz_msg(v: &Value, text: &str) -> String {
    v.get("msg")
        .and_then(|m| m.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| text.chars().take(160).collect())
}

fn ok_code(v: &Value) -> bool {
    match v.get("code").and_then(|c| c.as_i64()) {
        None => true,
        Some(0) => true,
        Some(_) => false,
    }
}

/// 一次活动请求是否被上游接受：HTTP 2xx 且业务码为 0（或没带业务码）。
fn accepted(r: &Result<(u16, Value, String), String>) -> bool {
    matches!(r, Ok((status, v, _)) if (200..300).contains(status) && ok_code(v))
}

/// 上游对一次活动请求的一句话答复（业务消息；传输失败时是错误描述）。
fn detail_of(r: &Result<(u16, Value, String), String>) -> String {
    match r {
        Ok((_, v, t)) => biz_msg(v, t),
        Err(e) => e.clone(),
    }
}

fn already_checkin(text: &str) -> bool {
    text.contains("已签到") || text.to_ascii_lowercase().contains("already")
}

// ---------- 活动 ----------

/// 账号概况：额度、签到活动状态、连登，外加几项**只读**的活动状态（抽奖次数、
/// 猫猫旅行、礼包、成长任务）。活动本身由 [`run_benefits`] / [`claim_ready_tasks`]
/// 去做；这里不改账号状态，详情页打开时直接读落库的快照。
pub async fn account_snapshot(
    client: &reqwest::Client,
    token: &str,
    uid: &str,
    enterprise: bool,
) -> Value {
    let mut out = json!({ "uid": uid, "personal": is_personal(enterprise, token) });
    // (快照里的键, 方法, 路径, 请求体)
    const SECTIONS: &[(&str, &str, &str, Option<&str>)] = &[
        (
            "quota",
            "POST",
            "/v2/billing/meter/get-user-resource",
            Some("{}"),
        ),
        (
            "checkin",
            "POST",
            "/v2/billing/meter/checkin-activity-status",
            Some("{}"),
        ),
        ("streak", "GET", "/activity/growth/streak", None),
        ("lottery", "GET", "/activity/growth/lottery/summary", None),
        (
            "travel",
            "GET",
            "/activity/growth/buddy/travel/status",
            None,
        ),
        (
            "gift",
            "POST",
            "/billing/meter/check-gift-claimed",
            Some("{}"),
        ),
    ];
    for (key, method, path, body) in SECTIONS {
        match send(client, method, &url(path), token, uid, *body, true).await {
            Ok((status, v, _)) if section_ok(status, &v) => {
                out[*key] = v.get("data").cloned().unwrap_or(v);
            }
            Ok((status, v, t)) => {
                out[format!("{key}_error")] = json!(section_error(status, &v, &t));
            }
            Err(e) => out[format!("{key}_error")] = json!(e),
        }
    }
    // 成长任务：原始列表很长，落库前先归成「按状态计数 + 每项进度」。
    match send(
        client,
        "GET",
        &url("/v2/activity/growth/tasks"),
        token,
        uid,
        None,
        true,
    )
    .await
    {
        Ok((status, v, _)) if section_ok(status, &v) => {
            out["tasks"] = task_summary(v.get("data").unwrap_or(&v));
        }
        Ok((status, v, t)) => out["tasks_error"] = json!(section_error(status, &v, &t)),
        Err(e) => out["tasks_error"] = json!(e),
    }
    out
}

/// 账号接口的一节成功:HTTP 2xx 且业务码为 0(或没带)。
fn section_ok(status: u16, v: &Value) -> bool {
    (200..300).contains(&status) && ok_code(v)
}

/// 账号接口的一节失败时的一句话。业务码非 0 取上游的业务消息;HTTP 非 2xx 而业务码
/// 没说明时写状态码并带上正文开头——`send` 解析不出 JSON 时给的是 Null,`ok_code`
/// 视它为成功,不看状态码的话这一节只会是空的,面板上看不出是上游报了错。
fn section_error(status: u16, v: &Value, text: &str) -> String {
    if !ok_code(v) {
        return biz_msg(v, text);
    }
    let head: String = text.trim().chars().take(160).collect();
    if head.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status} {head}")
    }
}

/// 个人号一轮：签到、连登兑换、抽奖、礼包、猫猫旅行。企业号跳过。
pub async fn run_benefits(
    client: &reqwest::Client,
    token: &str,
    uid: &str,
    enterprise: bool,
) -> Value {
    if !is_personal(enterprise, token) {
        return json!({ "skipped": "企业号或静态 Key 没有个人活动" });
    }
    let mut steps = Vec::new();
    steps.push(checkin(client, token, uid).await);
    steps.push(streak_and_lottery(client, token, uid).await);
    steps.push(gift(client, token, uid).await);
    steps.push(travel(client, token, uid).await);
    json!({ "steps": steps })
}

async fn checkin(client: &reqwest::Client, token: &str, uid: &str) -> Value {
    match send(
        client,
        "POST",
        &url("/v2/billing/meter/daily-checkin"),
        token,
        uid,
        Some("{}"),
        true,
    )
    .await
    {
        Ok((status, v, _text)) if status == 200 && (ok_code(&v) || v.get("credit").is_some()) => {
            json!({ "step": "checkin", "ok": true, "detail": v })
        }
        Ok((_status, v, text))
            if already_checkin(&text) || already_checkin(&biz_msg(&v, &text)) =>
        {
            json!({ "step": "checkin", "ok": true, "detail": "今天已经签过" })
        }
        Ok((_, v, text)) => json!({ "step": "checkin", "ok": false, "detail": biz_msg(&v, &text) }),
        Err(e) => json!({ "step": "checkin", "ok": false, "detail": e }),
    }
}

async fn streak_and_lottery(client: &reqwest::Client, token: &str, uid: &str) -> Value {
    let Ok((status, v, text)) = send(
        client,
        "GET",
        &url("/activity/growth/streak"),
        token,
        uid,
        None,
        true,
    )
    .await
    else {
        return json!({ "step": "streak", "ok": false, "detail": "连登状态读取失败" });
    };
    if !(200..300).contains(&status) || !ok_code(&v) {
        return json!({ "step": "streak", "ok": false, "detail": biz_msg(&v, &text) });
    }
    let data = v.get("data").unwrap_or(&v);
    let mut redeemed = Vec::new();
    if let Some(tiers) = data
        .pointer("/redemption_status/tiers")
        .and_then(|t| t.as_array())
    {
        for tier in tiers {
            let name = tier.get("tier").and_then(|t| t.as_str()).unwrap_or("");
            let status = data
                .pointer(&format!("/redemption_status/tier_{name}_status"))
                .and_then(|s| s.as_str())
                .unwrap_or("");
            if name.is_empty() || status == "locked" || status == "claimed" {
                continue;
            }
            let token_id = Uuid::new_v4().to_string();
            let body = json!({ "tier": name, "client_token": token_id }).to_string();
            let r = send(
                client,
                "POST",
                &url("/activity/growth/redeem"),
                token,
                uid,
                Some(&body),
                true,
            )
            .await;
            redeemed.push(json!({ "tier": name, "ok": accepted(&r), "detail": detail_of(&r) }));
        }
    }
    let mut draws = 0;
    if let Ok((status, sum, _)) = send(
        client,
        "GET",
        &url("/activity/growth/lottery/summary"),
        token,
        uid,
        None,
        true,
    )
    .await
        && (200..300).contains(&status)
        && ok_code(&sum)
    {
        let chances = sum
            .pointer("/data/chances")
            .or_else(|| sum.get("chances"))
            .and_then(|c| c.as_i64())
            .unwrap_or(0);
        for _ in 0..chances.min(5) {
            let body = json!({ "client_token": Uuid::new_v4().to_string() }).to_string();
            if accepted(
                &send(
                    client,
                    "POST",
                    &url("/activity/growth/lottery/draw"),
                    token,
                    uid,
                    Some(&body),
                    true,
                )
                .await,
            ) {
                draws += 1;
            }
        }
    }
    json!({ "step": "streak", "ok": true, "redeemed": redeemed, "draws": draws })
}

async fn gift(client: &reqwest::Client, token: &str, uid: &str) -> Value {
    let Ok((status, v, text)) = send(
        client,
        "POST",
        &url("/billing/meter/check-gift-claimed"),
        token,
        uid,
        Some("{}"),
        true,
    )
    .await
    else {
        return json!({ "step": "gift", "ok": false, "detail": "礼包状态失败" });
    };
    if !(200..300).contains(&status) || !ok_code(&v) {
        return json!({ "step": "gift", "ok": false, "detail": biz_msg(&v, &text) });
    }
    let data = v.get("data").unwrap_or(&v);
    let pending = data
        .get("active")
        .and_then(|a| a.as_bool())
        .unwrap_or(false)
        && !data
            .get("claimed")
            .and_then(|c| c.as_bool())
            .unwrap_or(true)
        && data.get("credit_num").and_then(|n| n.as_i64()).unwrap_or(0) > 0;
    if !pending {
        return json!({ "step": "gift", "ok": true, "detail": "没有可领礼包" });
    }
    let r = send(
        client,
        "POST",
        &url("/billing/meter/claim-gift"),
        token,
        uid,
        Some("{}"),
        true,
    )
    .await;
    let (ok, detail) = match &r {
        Ok((status, v, _)) if (200..300).contains(status) && ok_code(v) => {
            (true, v.get("data").cloned().unwrap_or_else(|| v.clone()))
        }
        Ok((_, v, t)) => (false, json!(biz_msg(v, t))),
        Err(e) => (false, json!(e)),
    };
    json!({ "step": "gift", "ok": ok, "detail": detail })
}

async fn travel(client: &reqwest::Client, token: &str, uid: &str) -> Value {
    let Ok((status, v, text)) = send(
        client,
        "GET",
        &url("/activity/growth/buddy/travel/status"),
        token,
        uid,
        None,
        true,
    )
    .await
    else {
        return json!({ "step": "travel", "ok": false, "detail": "旅行状态失败" });
    };
    if !(200..300).contains(&status) || !ok_code(&v) {
        return json!({ "step": "travel", "ok": false, "detail": biz_msg(&v, &text) });
    }
    let data = v.get("data").cloned().unwrap_or(v);
    let state = data.get("state").and_then(|s| s.as_str()).unwrap_or("");
    if state == "arrived" {
        let id = data.get("record_id").and_then(|n| n.as_i64()).unwrap_or(0);
        let body = json!({ "record_id": id }).to_string();
        let r = send(
            client,
            "POST",
            &url("/activity/growth/buddy/travel/claim"),
            token,
            uid,
            Some(&body),
            true,
        )
        .await;
        let ok = accepted(&r);
        return json!({
            "step": "travel",
            "ok": ok,
            "detail": if ok { "领取到站奖励".to_string() } else { format!("领取到站奖励失败: {}", detail_of(&r)) },
        });
    }
    if state == "idle"
        && !data
            .get("daily_limit_reached")
            .and_then(|b| b.as_bool())
            .unwrap_or(false)
    {
        let body = json!({ "location_id": 4 }).to_string();
        let r = send(
            client,
            "POST",
            &url("/activity/growth/buddy/travel/depart"),
            token,
            uid,
            Some(&body),
            true,
        )
        .await;
        let ok = accepted(&r);
        return json!({
            "step": "travel",
            "ok": ok,
            "detail": if ok { "已派出".to_string() } else { format!("派出失败: {}", detail_of(&r)) },
        });
    }
    json!({ "step": "travel", "ok": true, "detail": if state.is_empty() { "无旅行状态".to_string() } else { state.to_string() } })
}

/// 活跃上报：每天一条 `chat_request_send`，用来点亮连登，不代替用户做桌面任务。
pub async fn report_activity(
    client: &reqwest::Client,
    token: &str,
    uid: &str,
    enterprise: bool,
) -> Value {
    if uid.is_empty() || !is_personal(enterprise, token) {
        return json!({ "step": "report", "ok": false, "detail": "缺少 uid 或不是个人号" });
    }
    let conv = Uuid::new_v4().to_string();
    let req = Uuid::new_v4().to_string();
    let machine = format!("{:032x}", stable_mix(uid));
    let event = json!({
        "eventCode": "chat_request_send",
        "mode": "craft",
        "conversationId": conv,
        "requestId": req,
        "inputLength": 12,
        "requestModelId": "deepseek-v4.1-flash",
        "requestModelName": "DeepSeek-V4.1-Flash",
        "isPlan": false,
        "isMaxMode": true,
        "source": "work",
        "agentName": "cli",
        "agentType": "main",
        "traceId": Uuid::new_v4().simple().to_string(),
        "rootRequestId": req,
        "userId": uid,
        "ideName": "WorkBuddy",
        "ideType": "WorkBuddy",
        "ideVersion": "5.11.3",
        "product": "SaaS",
        "timezone": "Asia/Shanghai",
        "os": "windows",
        "arch": "x64",
        "machineId": machine,
        "sessionId": machine,
        "codebuddy.session_id": conv,
        "codebuddy.conversation_request_id": req
    });
    let body = serde_json::to_string(&json!([event])).unwrap_or_else(|_| "[]".into());
    match send(
        client,
        "POST",
        &url("/v2/report"),
        token,
        uid,
        Some(&body),
        false,
    )
    .await
    {
        Ok((status, v, _t)) if (200..300).contains(&status) && ok_code(&v) => {
            json!({ "step": "report", "ok": true })
        }
        Ok((_, v, t)) => json!({ "step": "report", "ok": false, "detail": biz_msg(&v, &t) }),
        Err(e) => json!({ "step": "report", "ok": false, "detail": e }),
    }
}

fn stable_mix(uid: &str) -> u128 {
    uid.bytes().fold(0u128, |acc, b| {
        acc.wrapping_mul(131).wrapping_add(b as u128)
    })
}

/// 只领取进度已经达标的成长任务，并接受尚未接受的任务。不代做任务。
pub async fn claim_ready_tasks(
    client: &reqwest::Client,
    token: &str,
    uid: &str,
    enterprise: bool,
) -> Value {
    if !is_personal(enterprise, token) {
        return json!({ "skipped": true });
    }
    let Ok((status, v, text)) = send(
        client,
        "GET",
        &url("/v2/activity/growth/tasks"),
        token,
        uid,
        None,
        true,
    )
    .await
    else {
        return json!({ "step": "tasks", "ok": false, "detail": "任务列表失败" });
    };
    if !(200..300).contains(&status) || !ok_code(&v) {
        return json!({ "step": "tasks", "ok": false, "detail": biz_msg(&v, &text) });
    }
    let data = v.get("data").unwrap_or(&v);
    let tasks = data
        .get("tasks")
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default();
    let mut accept = Vec::new();
    let mut claimed = Vec::new();
    let mut failed = Vec::new();
    for t in &tasks {
        let code = t
            .get("task_code")
            .or_else(|| t.get("code"))
            .and_then(|c| c.as_str())
            .unwrap_or("");
        if code.is_empty() || t.get("locked").and_then(|l| l.as_bool()).unwrap_or(false) {
            continue;
        }
        let status = t
            .get("accept_status")
            .and_then(|s| s.as_str())
            .unwrap_or("");
        if status == "not_accepted" || status.is_empty() {
            accept.push(code.to_string());
        }
        let (cur, target) = progress_of(t);
        if status != "claimed" && target > 0 && cur >= target {
            let r = send(
                client,
                "POST",
                &url(&format!("/activity/growth/tasks/{code}/claim")),
                token,
                uid,
                Some("{}"),
                true,
            )
            .await;
            if accepted(&r) {
                claimed.push(code.to_string());
            } else {
                failed.push(json!({ "task": code, "detail": detail_of(&r) }));
            }
        }
    }
    let mut accepted_tasks = Vec::new();
    if !accept.is_empty() {
        let body = json!({ "task_codes": accept }).to_string();
        let r = send(
            client,
            "POST",
            &url("/v2/activity/growth/tasks/accept"),
            token,
            uid,
            Some(&body),
            true,
        )
        .await;
        if accepted(&r) {
            accepted_tasks = accept;
        } else {
            failed.push(json!({ "task": "accept", "detail": detail_of(&r) }));
        }
    }
    json!({
        "step": "tasks",
        "ok": failed.is_empty(),
        "accepted": accepted_tasks,
        "claimed": claimed,
        "failed": failed,
        "listed": tasks.len(),
    })
}

fn progress_of(t: &Value) -> (i64, i64) {
    if let Some(p) = t.get("progress") {
        let cur = p.get("current").and_then(|n| n.as_i64());
        let tgt = p.get("target").and_then(|n| n.as_i64());
        if let (Some(c), Some(g)) = (cur, tgt) {
            return (c, g);
        }
    }
    (
        t.get("current").and_then(|n| n.as_i64()).unwrap_or(0),
        t.get("target").and_then(|n| n.as_i64()).unwrap_or(0),
    )
}

/// 成长任务概况：按状态计数 + 每项的进度。面板据此画「可领 / 进行中 / 已领」，
/// 不必把上游整张任务表原样摆出来。
///
/// 状态：`locked`（上游标记未解锁）、`claimed`（已领取）、`claimable`（进度达标、
/// 还没领）、`not_accepted`（没接受）、`in_progress`。
fn task_summary(data: &Value) -> Value {
    let tasks = data
        .get("tasks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut items = Vec::new();
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for t in &tasks {
        let code = t
            .get("task_code")
            .or_else(|| t.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let locked = code.is_empty() || t.get("locked").and_then(Value::as_bool).unwrap_or(false);
        let accept = t.get("accept_status").and_then(Value::as_str).unwrap_or("");
        let (current, target) = progress_of(t);
        let status = if locked {
            "locked"
        } else if accept == "claimed" {
            "claimed"
        } else if target > 0 && current >= target {
            "claimable"
        } else if accept.is_empty() || accept == "not_accepted" {
            "not_accepted"
        } else {
            "in_progress"
        };
        *counts.entry(status).or_default() += 1;
        // 奖励字段上游叫 reward_credit / reward_energy，早期形态是 credit / energy
        let reward = |a: &str, b: &str| {
            t.get(a)
                .or_else(|| t.get(b))
                .and_then(Value::as_i64)
                .unwrap_or(0)
        };
        items.push(json!({
            "code": code,
            "title": t.get("title").and_then(Value::as_str).unwrap_or(""),
            "desc": t.get("task_desc").and_then(Value::as_str).unwrap_or(""),
            "credit": reward("reward_credit", "credit"),
            "energy": reward("reward_energy", "energy"),
            "status": status,
            "current": current,
            "target": target,
        }));
    }
    let count = |k: &str| counts.get(k).copied().unwrap_or(0);
    json!({
        "total": tasks.len(),
        "claimable": count("claimable"),
        "in_progress": count("in_progress"),
        "claimed": count("claimed"),
        "not_accepted": count("not_accepted"),
        "locked": count("locked"),
        "items": items,
    })
}

/// 模型目录（`/v3/config`）：`base` 是渠道行地址，留空按配置的 API 根。
pub async fn fetch_models(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    uid: &str,
) -> Result<Vec<String>, String> {
    let (status, v, text) = send(
        client,
        "GET",
        &format!("{}/v3/config", root(base)),
        token,
        uid,
        None,
        false,
    )
    .await?;
    if !(200..300).contains(&status) {
        return Err(format!("模型目录 HTTP {status}: {}", biz_msg(&v, &text)));
    }
    let mut names = Vec::new();
    collect_model_names(&v, &mut names);
    if names.is_empty() {
        return Ok(default_models());
    }
    names.sort();
    names.dedup();
    Ok(names)
}

fn collect_model_names(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Array(a) => {
            for item in a {
                collect_model_names(item, out);
            }
        }
        Value::Object(map) => {
            if let Some(id) = map
                .get("id")
                .or_else(|| map.get("model"))
                .or_else(|| map.get("name"))
                .and_then(|s| s.as_str())
            {
                let id = id.trim();
                if !id.is_empty()
                    && id != "auto"
                    && id != "auto-chat"
                    && !id.contains(' ')
                    && id.len() < 80
                    && is_chat_model(id)
                {
                    out.push(id.to_string());
                }
            }
            for val in map.values() {
                if val.is_array() || val.is_object() {
                    collect_model_names(val, out);
                }
            }
        }
        _ => {}
    }
}

/// `/v3/config` 会把 IDE 侧的补全 / NES / 内部模型一起列出来,这些打
/// `/v2/chat/completions` 一律 400(实测 cli、codewise-*)。只留对话模型。
fn is_chat_model(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    !(lower == "cli"
        || lower.starts_with("codewise-")
        || lower.starts_with("completion-")
        || lower.ends_with("-completion")
        || lower.ends_with("-completions")
        || lower.contains("-nes-")
        || lower.starts_with("kling-")
        || lower.contains("-video-"))
}

pub async fn probe_health(
    clients: &Mutex<HashMap<String, reqwest::Client>>,
    base_url: &str,
    api_key: &str,
    timeout_secs: u64,
    proxy_url: &str,
    connect_timeout_secs: u64,
) -> ProbeOutcome {
    let start = std::time::Instant::now();
    let client = crate::channel::transport::cached_client(
        clients,
        proxy_url,
        "workbuddy-health",
        timeout_secs,
        connect_timeout_secs,
    );
    let url = format!("{}/v2/chat/busy", root(base_url));
    let resp = client
        .post(url)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("Content-Type", "application/json")
        .header("X-Product", "SaaS")
        .header("X-Domain", "www.workbuddy.cn")
        .body(r#"{"models":["deepseek-v4.1-flash"]}"#)
        .send()
        .await;
    let ms = start.elapsed().as_millis() as f64;
    match resp {
        Ok(r) if r.status().is_success() => ProbeOutcome::http("healthy", ms),
        Ok(r) if r.status().as_u16() == 401 || r.status().as_u16() == 403 => {
            ProbeOutcome::http("unhealthy", ms)
        }
        // 传输层失败(连不上 / 超时)与其余 HTTP 状态(限流 / 5xx)都是 degraded,
        // 但只有前者是"上游一个响应都没给"——出网中断的判断要分清。
        Err(_) => ProbeOutcome::transport("degraded", ms),
        Ok(_) => ProbeOutcome::http("degraded", ms),
    }
}

// ---------- 登录 ----------

struct LoginFlow {
    state: String,
    created: SystemTime,
}

fn flows() -> &'static Mutex<HashMap<String, LoginFlow>> {
    static CELL: OnceLock<Mutex<HashMap<String, LoginFlow>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 丢掉过期 / 没等到授权就被放弃的登录流。
fn prune_flows(map: &mut HashMap<String, LoginFlow>) {
    map.retain(|_, f| f.created.elapsed().unwrap_or(FLOW_TTL) < FLOW_TTL);
}

fn login_headers(with_domain: bool, bearer: Option<&str>) -> Vec<(&'static str, String)> {
    let mut h = vec![
        ("Accept", "application/json, text/plain, */*".into()),
        (
            "User-Agent",
            "WorkBuddy/5.11.3 WorkBuddy/5.11.3 CLI/2.176.0".to_string(),
        ),
        ("X-Product", "SaaS".into()),
        ("X-Request-ID", Uuid::new_v4().simple().to_string()),
        ("X-No-User-Id", "true".into()),
        ("X-No-Enterprise-Id", "true".into()),
        ("X-No-Department-Info", "true".into()),
    ];
    if bearer.is_none() {
        h.push(("X-No-Authorization", "true".into()));
    }
    if with_domain {
        h.push(("X-Domain", "www.workbuddy.cn".into()));
        h.push(("X-Custom-Channel-Id", "unknown".into()));
        h.push(("Content-Type", "application/json".into()));
    }
    if let Some(t) = bearer {
        h.push(("Authorization", format!("Bearer {t}")));
    }
    h
}

fn decorate_auth_url(url: &str) -> String {
    let mut out = url.to_string();
    let sep = if out.contains('?') { '&' } else { '?' };
    if !out.contains("version=") {
        out.push(sep);
        out.push_str("version=5.11.3");
    }
    if !out.contains("loginSessionId=") {
        out.push('&');
        out.push_str("loginSessionId=");
        out.push_str(&Uuid::new_v4().to_string());
    }
    out
}

async fn login_init() -> Result<Json<Value>, (axum::http::StatusCode, Json<Value>)> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| {
            problem(
                axum::http::StatusCode::BAD_GATEWAY,
                "workbuddy_login",
                e.to_string(),
            )
        })?;
    let url = format!("{}/v2/plugin/auth/state?platform=workbuddy", auth_base());
    let mut req = client.post(url).body("{}");
    for (k, v) in login_headers(true, None) {
        req = req.header(k, v);
    }
    let resp = req.send().await.map_err(|e| {
        problem(
            axum::http::StatusCode::BAD_GATEWAY,
            "workbuddy_login",
            e.to_string(),
        )
    })?;
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    let data = v.get("data").unwrap_or(&v);
    let state = data
        .get("state")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();
    let auth = data
        .get("authUrl")
        .or_else(|| data.get("auth_url"))
        .and_then(|s| s.as_str())
        .unwrap_or("");
    if state.is_empty() || auth.is_empty() {
        return Err(problem(
            axum::http::StatusCode::BAD_GATEWAY,
            "workbuddy_login",
            "授权端点没有返回 state 或 authUrl",
        ));
    }
    let id = Uuid::new_v4().to_string();
    let mut map = flows().lock().unwrap_or_else(|e| e.into_inner());
    prune_flows(&mut map);
    map.insert(
        id.clone(),
        LoginFlow {
            state,
            created: SystemTime::now(),
        },
    );
    Ok(Json(json!({
        "flow_id": id,
        "authorize_url": decorate_auth_url(auth),
        "interval": 3,
        "expires_in": 600,
    })))
}

async fn login_poll(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (axum::http::StatusCode, Json<Value>)> {
    let id = body.get("flow_id").and_then(|v| v.as_str()).unwrap_or("");
    let flow = {
        let mut map = flows().lock().unwrap_or_else(|e| e.into_inner());
        match map.get(id) {
            Some(f) if f.created.elapsed().unwrap_or(FLOW_TTL) < FLOW_TTL => Some(f.state.clone()),
            Some(_) => {
                map.remove(id);
                None
            }
            None => None,
        }
    };
    let Some(oauth_state) = flow else {
        return Err(problem(
            axum::http::StatusCode::NOT_FOUND,
            "workbuddy_login",
            "登录流不存在或已过期",
        ));
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| {
            problem(
                axum::http::StatusCode::BAD_GATEWAY,
                "workbuddy_login",
                e.to_string(),
            )
        })?;
    let token_url = format!("{}/v2/plugin/auth/token?state={oauth_state}", auth_base());
    let mut req = client.get(&token_url);
    for (k, v) in login_headers(false, None) {
        req = req.header(k, v);
    }
    let resp = req.send().await.map_err(|e| {
        problem(
            axum::http::StatusCode::BAD_GATEWAY,
            "workbuddy_login",
            e.to_string(),
        )
    })?;
    let status = resp.status().as_u16();
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    let code = v.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
    if code == 11217 || code == 12151 || status == 202 {
        return Ok(Json(json!({ "status": "pending" })));
    }
    if code == 12005 || code == 11212 || code == 11216 {
        flows().lock().unwrap_or_else(|e| e.into_inner()).remove(id);
        return Err(problem(
            axum::http::StatusCode::BAD_REQUEST,
            "workbuddy_login",
            format!("登录被上游拒绝（{code}）"),
        ));
    }
    let data = v.get("data").unwrap_or(&v);
    let access = data
        .get("accessToken")
        .and_then(|s| s.as_str())
        .unwrap_or("");
    let refresh = data
        .get("refreshToken")
        .and_then(|s| s.as_str())
        .unwrap_or("");
    if access.is_empty() || refresh.is_empty() {
        return Ok(Json(json!({ "status": "pending" })));
    }
    let acct_url = format!(
        "{}/v2/plugin/login/account?state={oauth_state}",
        auth_base()
    );
    let mut areq = client.get(&acct_url);
    for (k, v) in login_headers(true, Some(access)) {
        if k == "X-No-Authorization" || k == "Content-Type" || k == "X-Custom-Channel-Id" {
            continue;
        }
        areq = areq.header(k, v);
    }
    let acct: Value = match areq.send().await {
        Ok(r) => r.json().await.unwrap_or(Value::Null),
        Err(_) => Value::Null,
    };
    let acct_data = acct.get("data").unwrap_or(&acct);
    let acct_code = acct.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
    if acct_code == 12151 {
        return Ok(Json(json!({ "status": "pending" })));
    }
    let uid = acct_data
        .get("uid")
        .and_then(|s| s.as_str())
        .unwrap_or("")
        .to_string();
    if uid.is_empty() {
        return Ok(Json(json!({ "status": "pending" })));
    }
    let nick = acct_data
        .get("nickname")
        .and_then(|s| s.as_str())
        .unwrap_or("");
    let enterprise = acct_data
        .get("enterpriseId")
        .and_then(|s| s.as_str())
        .unwrap_or("");
    flows().lock().unwrap_or_else(|e| e.into_inner()).remove(id);
    let mut note = format!("[国内] uid={uid}");
    if !nick.is_empty() && !nick.contains(char::is_whitespace) {
        note.push_str(" nick=");
        note.push_str(nick);
    }
    if !enterprise.is_empty() {
        note.push_str(" enterprise=1");
    }
    let name = if nick.is_empty() {
        format!("workbuddy-{}", &Uuid::new_v4().simple().to_string()[..6])
    } else {
        format!("WorkBuddy {nick}")
    };
    let models = serde_json::to_string(&default_models()).unwrap_or_else(|_| "[]".into());
    let row = NewProvider {
        id: None,
        name,
        provider_type: "openai".into(),
        channel_kind: KIND.into(),
        openai_base_url: api_base(),
        anthropic_base_url: String::new(),
        api_key_plain: refresh.to_string(),
        models_json: models,
        model_mapping_json: "{}".into(),
        protocols_json: "[\"openai\"]".into(),
        default_protocol: "openai".into(),
        priority: 0,
        weight: 1.0,
        max_retries: 3,
        timeout_secs: 180,
        proxy_url: String::new(),
        note,
        website_url: "https://www.workbuddy.cn".into(),
        balance_url: String::new(),
    };
    let created = state
        .store
        .channels
        .create_provider(row)
        .await
        .map_err(|_| {
            problem(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "workbuddy_login",
                "建渠道失败",
            )
        })?;
    Ok(Json(json!({
        "status": "ready",
        "provider_id": created.id,
        "name": created.name,
    })))
}

/// 一条 WorkBuddy 渠道换好 access token 之后的东西:渠道行(api_key 已解密成
/// refresh token,换发用)、客户端、token、备注里的 uid 与企业标记。
struct Loaded {
    row: aikun_channels::Provider,
    client: reqwest::Client,
    token: String,
    uid: String,
    enterprise: bool,
}

async fn load_provider(
    state: &AppState,
    id: &str,
) -> Result<Loaded, (axum::http::StatusCode, Json<Value>)> {
    let Some(mut p) = state.store.channels.get_provider(id).await.ok().flatten() else {
        return Err(problem(
            axum::http::StatusCode::NOT_FOUND,
            "not_found",
            "渠道不存在",
        ));
    };
    if p.channel_kind.trim() != KIND {
        return Err(problem(
            axum::http::StatusCode::BAD_REQUEST,
            "invalid_channel_kind",
            "不是 WorkBuddy 渠道",
        ));
    }
    p.api_key = crate::crypto::decrypt_or_plain(&state.store.cipher, &p.api_key);
    let token = TokenManager::shared()
        .access_token(&state.store, &p, &state.clients)
        .await
        .map_err(|e| {
            problem(
                axum::http::StatusCode::BAD_GATEWAY,
                "workbuddy_credentials",
                e.message().to_string(),
            )
        })?;
    let enterprise = is_enterprise(&p.note);
    let uid = note_uid(&p.note);
    let client = crate::channel::transport::cached_client(
        &state.clients,
        &p.proxy_url,
        "workbuddy",
        30,
        state.config.connect_timeout_secs,
    );
    Ok(Loaded {
        row: p,
        client,
        token,
        uid,
        enterprise,
    })
}

/// 后台定时刷新账号信息/额度快照(容量估算与界面自动更新用);不含模型变更。
/// 返回是否成功(失败供调度器做退避)。
pub(crate) async fn refresh_account_info(state: &crate::AppState, id: &str) -> bool {
    account_info(
        State(state.clone()),
        Path(id.to_string()),
        axum::http::Method::POST,
    )
    .await
    .is_ok()
}

async fn account_info(
    State(state): State<AppState>,
    Path(id): Path<String>,
    method: axum::http::Method,
) -> Result<Json<Value>, (axum::http::StatusCode, Json<Value>)> {
    // GET = 只读上次落库的结果(零上游调用;没有缓存返回 null);
    // POST = 刷新并落库。详情页打开时若 GET 为空,由前端自动触发一次 POST。
    if method == axum::http::Method::GET {
        return Ok(Json(
            crate::channel::account_info::saved(&state, &id)
                .await
                .unwrap_or(serde_json::Value::Null),
        ));
    }
    let l = load_provider(&state, &id).await?;
    if !is_personal(l.enterprise, &l.token) && l.uid.is_empty() {
        return Ok(Json(json!({ "personal": false })));
    }
    let mut info = account_snapshot(&l.client, &l.token, &l.uid, l.enterprise).await;
    // 账号接口回 401(access token 被上游提前吊销,见 `TokenManager::note_rejected`):
    // 当场换发一次重拉;换发不回来就按首次结果展示(各节带 *_error)。
    if TokenManager::shared().is_rejected(&l.token) {
        match TokenManager::shared()
            .force_refresh(&state.store, &l.row, &state.clients, &l.token)
            .await
        {
            Ok(token) => info = account_snapshot(&l.client, &token, &l.uid, l.enterprise).await,
            Err(e) => tracing::warn!(
                "workbuddy 账号信息:access token 被上游拒绝,换发失败:{}",
                e.message()
            ),
        }
    }
    crate::channel::account_info::save(&state, &id, "workbuddy", &info).await;
    Ok(Json(info))
}

async fn benefits(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (axum::http::StatusCode, Json<Value>)> {
    let l = load_provider(&state, &id).await?;
    Ok(Json(
        run_benefits(&l.client, &l.token, &l.uid, l.enterprise).await,
    ))
}

async fn tasks(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, (axum::http::StatusCode, Json<Value>)> {
    let l = load_provider(&state, &id).await?;
    let report = report_activity(&l.client, &l.token, &l.uid, l.enterprise).await;
    let claimed = claim_ready_tasks(&l.client, &l.token, &l.uid, l.enterprise).await;
    Ok(Json(json!({ "report": report, "tasks": claimed })))
}

/// 自动活动的排程:开关 + 每天的起始时刻(北京时间)+ 抖动秒数。库里只存过开关的旧值
/// 也认——时刻与抖动取默认。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ActivitySchedule {
    /// 没存过 = 开(与只有开关的那版一致)
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_hour")]
    pub hour: u32,
    #[serde(default)]
    pub minute: u32,
    #[serde(default = "default_jitter")]
    pub jitter_secs: u64,
}

/// 起始时刻的默认值:北京时间 9:00。此前的几轮写死在 09:00 / 10:00 / 11:00 / 21:00 /
/// 22:00,换成「起始时刻 + 固定间隔」后对不上默认值的那些时刻一一对应。
const DEFAULT_HOUR: u32 = 9;
/// 抖动的默认值与上限(与 MiniMax 自动签到一致)。
const DEFAULT_JITTER_SECS: u64 = 300;
const MAX_JITTER_SECS: u64 = 3_600;

fn default_enabled() -> bool {
    true
}
fn default_hour() -> u32 {
    DEFAULT_HOUR
}
fn default_jitter() -> u64 {
    DEFAULT_JITTER_SECS
}

/// 一天里的几轮自动活动,相对起始时刻的偏移(秒):领奖(签到、连登兑换、抽奖、礼包、
/// 猫猫旅行)在起始时刻与 12 小时后各一轮,上报活跃 +1 小时,领成长任务 +2 小时,
/// 续期 +13 小时。
const PLAN: [(&str, i64); 5] = [
    ("benefits", 0),
    ("report", 3_600),
    ("tasks", 7_200),
    ("benefits", 43_200),
    ("keepalive", 46_800),
];

/// 每一轮最近一次自动执行的开跑时刻(unix 秒),按轮次记:进程重启、错过时刻都
/// 不会让同一轮当天重跑。
const RUNS_KEY: &str = "workbuddy_activity_runs";

/// 过了抖动窗口多久才算「错过」(补跑):轮询每 20 秒一次,抖动为 0 时窗口是空的。
const LATE_SECS: i64 = 60;

impl ActivitySchedule {
    const DEFAULT: Self = Self {
        enabled: true,
        hour: DEFAULT_HOUR,
        minute: 0,
        jitter_secs: DEFAULT_JITTER_SECS,
    };

    /// 时刻与抖动收进合法范围(时刻最晚 23:59,抖动不超过 [`MAX_JITTER_SECS`])。
    fn normalized(self) -> Self {
        Self {
            enabled: self.enabled,
            hour: self.hour.min(23),
            minute: self.minute.min(59),
            jitter_secs: self.jitter_secs.min(MAX_JITTER_SECS),
        }
    }
}

/// GET:排程 + 各任务最近一次自动执行的时刻(`last_runs`,没跑过是 null)。
async fn schedule_get(State(state): State<AppState>) -> Json<Value> {
    let sched = load_schedule(&state.store).await;
    let mut out = serde_json::to_value(sched).unwrap_or_else(|_| json!({}));
    out["last_runs"] = last_runs(&state.store).await;
    Json(out)
}

async fn schedule_set(
    State(state): State<AppState>,
    Json(s): Json<ActivitySchedule>,
) -> Result<Json<ActivitySchedule>, (axum::http::StatusCode, Json<Value>)> {
    let s = s.normalized();
    state
        .store
        .channels
        .set_setting(
            SETTING_KEY,
            &json!({
                "enabled": s.enabled,
                "hour": s.hour,
                "minute": s.minute,
                "jitter_secs": s.jitter_secs,
            }),
        )
        .await
        .map_err(|e| {
            tracing::error!("workbuddy 活动计划保存失败: {e}");
            problem(
                axum::http::StatusCode::BAD_GATEWAY,
                "workbuddy_schedule",
                "保存失败",
            )
        })?;
    Ok(Json(s))
}

/// 排程:没存过、读失败都取默认值(开关默认开)。
async fn load_schedule(store: &crate::store::AppStore) -> ActivitySchedule {
    store
        .channels
        .get_setting(SETTING_KEY)
        .await
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value::<ActivitySchedule>(v).ok())
        .unwrap_or(ActivitySchedule::DEFAULT)
        .normalized()
}

fn slot_id(job: &str, offset: i64) -> String {
    format!("{job}@{offset}")
}

async fn load_runs(store: &crate::store::AppStore) -> HashMap<String, i64> {
    store
        .channels
        .get_setting(RUNS_KEY)
        .await
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

/// 执行记录落库,只留最近两天的。
async fn save_runs(store: &crate::store::AppStore, runs: &HashMap<String, i64>) {
    let cutoff = unix_now() - 2 * 86_400;
    let kept: HashMap<&str, i64> = runs
        .iter()
        .filter(|(_, at)| **at >= cutoff)
        .map(|(slot, at)| (slot.as_str(), *at))
        .collect();
    if let Err(e) = store.channels.set_setting(RUNS_KEY, &json!(kept)).await {
        tracing::warn!("workbuddy 活动执行记录保存失败: {e}");
    }
}

/// 各任务最近一次自动执行的时刻(unix 秒),界面写「上次执行」用。
async fn last_runs(store: &crate::store::AppStore) -> Value {
    let runs = load_runs(store).await;
    let mut out = serde_json::Map::new();
    for job in ["benefits", "report", "tasks", "keepalive"] {
        let latest = runs
            .iter()
            .filter(|(slot, _)| slot.split('@').next() == Some(job))
            .map(|(_, at)| *at)
            .max();
        out.insert(job.to_string(), json!(latest));
    }
    Value::Object(out)
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 0..=max 的随机秒数。
fn rand_secs(max: u64) -> u64 {
    if max == 0 {
        return 0;
    }
    use rand::Rng;
    rand::rng().random_range(0..=max)
}

/// 某一轮最近一次的时刻(unix 秒):今天的起始时刻 + 偏移;落到明天去的(起始时刻
/// 很晚、偏移又长)取昨天起始时刻推出来的那一轮,这样每一轮每天都有一次。
fn slot_start(hour: u32, minute: u32, offset: i64, now: i64) -> i64 {
    let local = now + 8 * 3600;
    let today = local.rem_euclid(86_400);
    let at = i64::from(hour) * 3600 + i64::from(minute) * 60 + offset;
    if at >= 86_400 {
        now - today + at - 86_400
    } else {
        now - today + at
    }
}

/// 一轮自动活动现在的处境。
#[derive(Debug, PartialEq, Eq)]
enum SlotState {
    /// 还没到点
    Pending,
    /// 到点了,还在抖动窗口里
    InWindow,
    /// 抖动窗口已经过了还没跑——进程那会儿不在(睡眠、重启),现在补跑
    CatchUp,
    /// 这一轮今天已经跑过
    Done,
}

fn slot_state(start: i64, now: i64, jitter: u64, last_run: Option<i64>) -> SlotState {
    if last_run.is_some_and(|at| at >= start) {
        return SlotState::Done;
    }
    if now < start {
        SlotState::Pending
    } else if now < start + jitter as i64 {
        SlotState::InWindow
    } else {
        SlotState::CatchUp
    }
}

/// 每天按排程自动跑一轮轮活动:到点后先在抖动窗口里随机等一会儿(整批一次);本进程
/// 运行期间错过的时刻(机器睡了、卡住了)醒来后当天补跑;同一轮当天只跑一次,执行记录
/// 落库,重启也不会重跑。判断用的是墙上时钟,不受 tokio 定时器在系统睡眠时暂停的影响。
pub fn spawn_scheduler(store: std::sync::Arc<crate::store::AppStore>) {
    tokio::spawn(async move {
        let booted_at = unix_now();
        let mut runs = load_runs(&store).await;
        // 抖动窗口里已经排好开跑时刻、还没到点的轮次(只在内存里)
        let mut planned: HashMap<String, i64> = HashMap::new();
        loop {
            tokio::time::sleep(Duration::from_secs(20)).await;
            let sched = load_schedule(&store).await;
            if !sched.enabled {
                planned.clear();
                continue;
            }
            let now = unix_now();
            for &(job, offset) in &PLAN {
                let start = slot_start(sched.hour, sched.minute, offset, now);
                let slot = slot_id(job, offset);
                let planned_at = planned.remove(&slot);
                match decide(
                    start,
                    now,
                    sched.jitter_secs,
                    runs.get(&slot).copied(),
                    planned_at,
                    booted_at,
                    rand_secs,
                ) {
                    Action::Skip => {}
                    Action::Wait(at) => {
                        planned.insert(slot, at);
                    }
                    Action::Run { catch_up } => {
                        runs.insert(slot, now);
                        save_runs(&store, &runs).await;
                        if catch_up {
                            tracing::info!("workbuddy 自动活动:错过了今天的 {job},现在补跑");
                        }
                        run_scheduled(&store, job, sched.jitter_secs).await;
                    }
                }
            }
        }
    });
}

/// 调度器对某一轮现在该做什么。
#[derive(Debug, PartialEq, Eq)]
enum Action {
    /// 不用管:没到点,或今天已经跑过
    Skip,
    /// 等到这个时刻再跑(抖动窗口里排定的开跑时刻)
    Wait(i64),
    /// 现在就跑;catch_up = 是补跑
    Run { catch_up: bool },
}

/// 某一轮现在该做什么。`planned_at` 是抖动窗口里已经排定的开跑时刻,没有就现排一个
/// (在窗口剩下的时间里随机取,随机数由 `pick` 出)。
fn decide(
    start: i64,
    now: i64,
    jitter: u64,
    last_run: Option<i64>,
    planned_at: Option<i64>,
    booted_at: i64,
    pick: impl FnOnce(u64) -> u64,
) -> Action {
    // 抖动窗口在本进程启动前就已经过了的不补:要么是上一个进程的事(它跑没跑过,执行
    // 记录里写着),要么是刚部署、刚重启——不该一启动就对着上游补打一轮
    let window = jitter as i64;
    if start + window < booted_at {
        return Action::Skip;
    }
    match slot_state(start, now, jitter, last_run) {
        SlotState::Done | SlotState::Pending => Action::Skip,
        SlotState::InWindow => {
            let until = start + jitter as i64;
            let at = planned_at.unwrap_or_else(|| now + pick((until - now).max(0) as u64) as i64);
            if now < at {
                Action::Wait(at)
            } else {
                Action::Run { catch_up: false }
            }
        }
        // 抖动窗口关了不到一分钟也算正常到点:轮询有间隔,抖动为 0 时窗口本来就是空的
        SlotState::CatchUp => Action::Run {
            catch_up: now >= start + window + LATE_SECS,
        },
    }
}

async fn run_scheduled(
    store: &std::sync::Arc<crate::store::AppStore>,
    job: &str,
    jitter_secs: u64,
) {
    let Ok(rows) = store.channels.active_channels().await else {
        return;
    };
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|p| p.channel_kind.trim() == KIND)
        .collect();
    if rows.is_empty() {
        tracing::info!("workbuddy 自动活动 {job}:没有启用中的 WorkBuddy 账号");
        return;
    }
    for mut row in rows {
        // 账号之间错开一点,别同一秒一起打上游
        tokio::time::sleep(Duration::from_secs(rand_secs(jitter_secs.min(30)))).await;
        row.api_key = crate::crypto::decrypt_or_plain(&store.cipher, &row.api_key);
        let clients = Mutex::new(HashMap::new());
        let token = match TokenManager::shared()
            .access_token(store, &row, &clients)
            .await
        {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(
                    "workbuddy {job} ({}) 取 token 失败: {}",
                    row.id,
                    e.message()
                );
                continue;
            }
        };
        let enterprise = is_enterprise(&row.note);
        if !is_personal(enterprise, &token) {
            continue;
        }
        let client =
            crate::channel::transport::cached_client(&clients, &row.proxy_url, "workbuddy", 30, 15);
        let uid = note_uid(&row.note);
        let result = match job {
            "benefits" => run_benefits(&client, &token, &uid, enterprise).await,
            "report" => report_activity(&client, &token, &uid, enterprise).await,
            "tasks" => claim_ready_tasks(&client, &token, &uid, enterprise).await,
            "keepalive" => {
                let _ = TokenManager::shared()
                    .force_refresh(store, &row, &clients, &token)
                    .await;
                json!({ "step": "keepalive", "ok": true })
            }
            _ => Value::Null,
        };
        tracing::info!("workbuddy {job} ({}): {}", row.id, result);
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/providers/workbuddy/login-init", post(login_init))
        .route("/api/providers/workbuddy/login-poll", post(login_poll))
        .route(
            "/api/providers/{id}/workbuddy/account-info",
            get(account_info).post(account_info),
        )
        .route("/api/providers/{id}/workbuddy/benefits", post(benefits))
        .route("/api/providers/{id}/workbuddy/tasks", post(tasks))
        .route(
            "/api/settings/workbuddy-activities",
            get(schedule_get).post(schedule_set),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::test_support::{MockServer, Reply, run_big_stack};

    #[test]
    fn already_signed_is_idempotent() {
        assert!(already_checkin("今天已签到，请明天再来"));
        assert!(!already_checkin("签到失败"));
    }

    fn bj(rfc3339: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .timestamp()
    }

    /// 库里只存过开关的旧值:时刻与抖动取默认;越界的值收进合法范围。
    #[test]
    fn activity_schedule_defaults_and_normalizes() {
        let legacy: ActivitySchedule = serde_json::from_value(json!({"enabled": false})).unwrap();
        assert_eq!(
            legacy,
            ActivitySchedule {
                enabled: false,
                ..ActivitySchedule::DEFAULT
            }
        );
        let clamped = ActivitySchedule {
            enabled: true,
            hour: 25,
            minute: 70,
            jitter_secs: 99_999,
        }
        .normalized();
        assert_eq!(
            (clamped.hour, clamped.minute, clamped.jitter_secs),
            (23, 59, MAX_JITTER_SECS)
        );
    }

    /// 每一轮的时刻从起始时刻推:起始 9:00 时与原先写死的几档一一对应;落到明天去的
    /// 那一轮取昨天起始时刻推出来的这一次。
    #[test]
    fn slot_start_follows_anchor_and_wraps() {
        let now = bj("2026-12-23T15:00:00+08:00");
        let at = |offset: i64| slot_start(9, 0, offset, now);
        assert_eq!(at(0), bj("2026-12-23T09:00:00+08:00"));
        assert_eq!(at(3_600), bj("2026-12-23T10:00:00+08:00"));
        assert_eq!(at(7_200), bj("2026-12-23T11:00:00+08:00"));
        assert_eq!(at(43_200), bj("2026-12-23T21:00:00+08:00"));
        assert_eq!(at(46_800), bj("2026-12-23T22:00:00+08:00"));
        // 起始 23:30 的续期(+13h)在次日 12:30:凌晨看还没到,中午看就是今天这一轮
        let keepalive = |now: i64| slot_start(23, 30, 46_800, now);
        assert_eq!(
            keepalive(bj("2026-12-23T08:00:00+08:00")),
            bj("2026-12-23T12:30:00+08:00")
        );
        assert_eq!(
            keepalive(bj("2026-12-23T15:00:00+08:00")),
            bj("2026-12-23T12:30:00+08:00")
        );
    }

    /// 到点前不动;抖动窗口里等排定的时刻;窗口过了还没跑就补跑;跑过的当天不再跑,
    /// 重启后(记录还在)也一样;昨天的记录不算数。
    #[test]
    fn slot_state_catches_up_but_never_twice() {
        let start = bj("2026-12-23T09:00:00+08:00");
        let at = |h: u32, m: u32| bj(&format!("2026-12-23T{h:02}:{m:02}:00+08:00"));
        assert_eq!(slot_state(start, at(8, 59), 300, None), SlotState::Pending);
        assert_eq!(slot_state(start, at(9, 2), 300, None), SlotState::InWindow);
        assert_eq!(slot_state(start, at(11, 0), 300, None), SlotState::CatchUp);
        assert_eq!(
            slot_state(start, at(11, 0), 300, Some(at(9, 3))),
            SlotState::Done
        );
        assert_eq!(
            slot_state(start, at(9, 2), 300, Some(start - 86_400 + 180)),
            SlotState::InWindow
        );
    }

    /// 抖动窗口里排一个随机时刻、到点才跑,窗口里只排一次;本进程启动前就过了窗口的
    /// 轮次不补;窗口过了还没跑(睡了、卡了)现在补跑。
    #[test]
    fn decide_waits_in_window_and_catches_up_after() {
        let start = bj("2026-12-23T09:00:00+08:00");
        let at = |h: u32, m: u32| bj(&format!("2026-12-23T{h:02}:{m:02}:00+08:00"));
        // pick 取上限,便于断言排到的时刻
        let pick = |max: u64| max;
        assert_eq!(
            decide(start, at(8, 59), 300, None, None, 0, pick),
            Action::Skip
        );
        // 09:02 进窗口:排在窗口剩下的 180 秒之后
        assert_eq!(
            decide(start, at(9, 2), 300, None, None, 0, pick),
            Action::Wait(at(9, 5))
        );
        // 已经排过的时刻原样保留
        assert_eq!(
            decide(start, at(9, 3), 300, None, Some(at(9, 4)), 0, pick),
            Action::Wait(at(9, 4))
        );
        assert_eq!(
            decide(start, at(9, 4), 300, None, Some(at(9, 4)), 0, pick),
            Action::Run { catch_up: false }
        );
        // 窗口过了还没跑:补跑
        assert_eq!(
            decide(start, at(11, 0), 300, None, None, at(8, 0), pick),
            Action::Run { catch_up: true }
        );
        // 这一轮的窗口在本进程启动前就过了(比如下午重启):不补
        assert_eq!(
            decide(start, at(15, 0), 300, None, None, at(14, 0), pick),
            Action::Skip
        );
        // 进程在窗口里启动:照常参与
        assert_eq!(
            decide(start, at(9, 2), 300, None, None, at(9, 1), pick),
            Action::Wait(at(9, 5))
        );
        // 抖动为 0:到点后 20 秒触发是正常的(轮询间隔),晚过一分钟才算补跑
        assert_eq!(
            decide(start, start + 20, 0, None, None, 0, pick),
            Action::Run { catch_up: false }
        );
        assert_eq!(
            decide(start, start + 61, 0, None, None, 0, pick),
            Action::Run { catch_up: true }
        );
    }

    #[test]
    fn progress_reads_nested() {
        let t = json!({"progress": {"current": 3, "target": 3}, "current": 0, "target": 9});
        assert_eq!(progress_of(&t), (3, 3));
    }

    /// 任务概况:进度达标且未领 = 可领;已领 / 没接受 / 进行中 / 未解锁各归各位,
    /// 奖励读上游的 reward_* 字段(没有时退回早期写法)。
    #[test]
    fn task_summary_groups_by_status() {
        let data = json!({"tasks": [
            {"task_code": "A", "title": "完成首次对话", "task_desc": "发一条消息", "reward_credit": 10, "accept_status": "accepted", "progress": {"current": 1, "target": 1}},
            {"task_code": "B", "title": "连续 3 天", "credit": 30, "accept_status": "accepted", "progress": {"current": 1, "target": 3}},
            {"task_code": "C", "title": "已领", "accept_status": "claimed", "progress": {"current": 2, "target": 2}},
            {"task_code": "D", "title": "没接受", "accept_status": "not_accepted", "target": 5, "current": 0},
            {"task_code": "E", "title": "锁着", "locked": true},
            {"title": "没有代码的任务"}
        ]});
        let s = task_summary(&data);
        for (k, n) in [
            ("total", 6),
            ("claimable", 1),
            ("in_progress", 1),
            ("claimed", 1),
            ("not_accepted", 1),
            ("locked", 2),
        ] {
            assert_eq!(s[k], json!(n), "{k}: {s}");
        }
        let status = |i: usize| s["items"][i]["status"].clone();
        assert_eq!(status(0), json!("claimable"));
        assert_eq!(s["items"][0]["credit"], json!(10));
        assert_eq!(s["items"][0]["desc"], json!("发一条消息"));
        assert_eq!(status(1), json!("in_progress"));
        assert_eq!(s["items"][1]["credit"], json!(30));
        assert_eq!(status(2), json!("claimed"));
        assert_eq!(status(3), json!("not_accepted"));
        assert_eq!(status(4), json!("locked"));
        assert_eq!(status(5), json!("locked"));
        // 上游没给任务表
        assert_eq!(task_summary(&json!({}))["total"], json!(0));
    }

    #[test]
    fn enterprise_note_or_static_key_is_not_personal() {
        assert!(is_personal(false, "access-1"));
        assert!(!is_personal(true, "access-1"), "企业号没有个人活动");
        assert!(!is_personal(false, "ck_static"));
        assert!(!is_personal(false, "pt_token"));
        assert!(is_enterprise("[国内] uid=u1 enterprise=1"));
        assert!(!is_enterprise("[国内] uid=u1 nick=小雾"));
    }

    /// 账号快照:HTTP 200 且业务码为 0 才是数据;HTTP 非 2xx 即使业务码没说明(或
    /// 响应体根本不是 JSON)也算这一节失败,错误里写状态码——不然那一节只是空的。
    #[test]
    fn account_snapshot_reports_non_2xx_sections() {
        // 上游根是进程级全局:持锁改指模拟服务,和其它改它的用例互相排开
        let _roots = crate::channel::test_support::lock_workbuddy_roots();
        run_big_stack(async {
            let server = MockServer::start().await;
            init(server.base.clone(), server.base.clone());
            let raw = |status: u16, body: &str| Reply {
                status,
                body: body.to_string(),
                content_type: "text/html",
                delay: Duration::ZERO,
            };
            server.on(
                "/v2/billing/meter/get-user-resource",
                vec![Reply::ok(json!({"code": 0, "data": {"credits": 100}}))],
            );
            server.on(
                "/v2/billing/meter/checkin-activity-status",
                vec![raw(502, "<html>bad gateway</html>")],
            );
            server.on(
                "/activity/growth/streak",
                vec![Reply::json(
                    401,
                    json!({"code": 12153, "msg": "session expired"}),
                )],
            );
            server.on("/activity/growth/lottery/summary", vec![raw(503, "")]);
            server.on(
                "/activity/growth/buddy/travel/status",
                vec![Reply::json(200, json!({"code": 500, "msg": "busy"}))],
            );
            server.on(
                "/billing/meter/check-gift-claimed",
                vec![Reply::ok(json!({"code": 0, "data": {"active": true}}))],
            );
            server.on(
                "/v2/activity/growth/tasks",
                vec![Reply::ok(json!({"code": 0, "data": {"tasks": []}}))],
            );
            let client = reqwest::Client::builder().no_proxy().build().unwrap();

            let out = account_snapshot(&client, "access-1", "u1", false).await;
            assert_eq!(out["quota"]["credits"], json!(100), "{out}");
            assert_eq!(
                out["checkin_error"],
                json!("HTTP 502 <html>bad gateway</html>")
            );
            assert!(out.get("checkin").is_none(), "{out}");
            assert_eq!(out["streak_error"], json!("session expired"));
            assert_eq!(out["lottery_error"], json!("HTTP 503"));
            assert_eq!(out["travel_error"], json!("busy"));
            assert_eq!(out["gift"]["active"], json!(true));
            assert_eq!(out["tasks"]["total"], json!(0));
        });
    }

    /// 目录里的补全 / NES / 视频模型打 /v2/chat/completions 一律 400(实测),
    /// 不能出现在对话模型列表里;正常对话模型要留下。
    #[test]
    fn chat_model_filter_drops_completion_and_video_entries() {
        for id in [
            "cli",
            "codewise-completions",
            "codewise-nes-a4-027-aide",
            "completion-gf",
            "deepseek-v3-0324-taco-completion",
            "kling-video-v3",
            "minimax-video-h3",
        ] {
            assert!(!is_chat_model(id), "{id} 不该被当成对话模型");
        }
        for id in [
            "glm-5.4",
            "glm-4.6",
            "deepseek-v4.1-flash",
            "hy4flash",
            "default-1.1",
            "space-bunny",
        ] {
            assert!(is_chat_model(id), "{id} 是对话模型");
        }
    }

    #[test]
    fn accepted_needs_success_status_and_zero_code() {
        let ok = Ok((200, json!({"code": 0}), String::new()));
        let no_code = Ok((200, json!({}), String::new()));
        let biz_fail = Ok((
            200,
            json!({"code": 12153, "msg": "session expired"}),
            String::new(),
        ));
        let http_fail = Ok((503, json!({"code": 0}), String::new()));
        let transport = Err::<(u16, Value, String), _>("connection reset".to_string());
        assert!(accepted(&ok));
        assert!(accepted(&no_code));
        assert!(!accepted(&biz_fail), "业务码非 0 是被拒");
        assert!(!accepted(&http_fail));
        assert!(!accepted(&transport));
        assert_eq!(detail_of(&biz_fail), "session expired");
    }

    #[test]
    fn claim_reports_upstream_rejection_as_failed() {
        // 上游根是进程级全局:持锁改指模拟服务,免得这个用例敲真实上游
        let _roots = crate::channel::test_support::lock_workbuddy_roots();
        run_big_stack(async {
            let server = MockServer::start().await;
            init(server.base.clone(), server.base.clone());
            // 脚本按请求先后出队:两轮各读一次任务列表
            let list = || {
                Reply::ok(json!({"code": 0, "data": {"tasks": [
                    {"task_code": "T_DONE", "accept_status": "accepted", "progress": {"current": 3, "target": 3}},
                    {"task_code": "T_TODO", "accept_status": "accepted", "progress": {"current": 1, "target": 3}}
                ]}}))
            };
            server.on("/v2/activity/growth/tasks", vec![list(), list()]);
            server.on(
                "/activity/growth/tasks/T_DONE/claim",
                vec![
                    Reply::ok(json!({"code": 500, "msg": "claim rejected"})),
                    Reply::ok(json!({"code": 0, "data": {"credit": 5}})),
                ],
            );
            let client = reqwest::Client::builder().no_proxy().build().unwrap();

            // 上游 HTTP 200 但业务码非 0:不算领到
            let rejected = claim_ready_tasks(&client, "access-1", "u1", false).await;
            assert_eq!(rejected["claimed"], json!([]), "{rejected}");
            assert_eq!(rejected["failed"][0]["task"], "T_DONE");
            assert_eq!(rejected["failed"][0]["detail"], "claim rejected");
            assert_eq!(rejected["ok"], false);
            // 进度没到标的任务不领
            assert!(
                server
                    .requests_to("/activity/growth/tasks/T_TODO/claim")
                    .is_empty()
            );

            let done = claim_ready_tasks(&client, "access-1", "u1", false).await;
            assert_eq!(done["claimed"], json!(["T_DONE"]));
            assert_eq!(done["ok"], true);

            // 企业号和静态 Key 不跑活动,上游一次都不打
            let before = server.requests().len();
            assert_eq!(
                claim_ready_tasks(&client, "access-1", "u1", true).await["skipped"],
                true
            );
            assert_eq!(
                claim_ready_tasks(&client, "ck_static", "u1", false).await["skipped"],
                true
            );
            assert_eq!(server.requests().len(), before);
        });
    }
}
