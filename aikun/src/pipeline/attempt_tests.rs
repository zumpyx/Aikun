//! `single_attempt` 对 OAuth 凭证托管渠道的集成单测:真实的管线发送路径 +
//! 测试内的模拟上游 / token 端点 + 测试库(夹具见 `channel::test_support`)。
//!
//! 把计划 §3.1 接入点表的前两行锁住:发送前换 token、Permanent 走上游 401
//! 口径、上游 401 强制刷新重发一次、Transient 按传输失败。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::channel::oauth::{CredentialError, RELOGIN_HINT, TokenManager};
use crate::channel::test_support::{
    MockServer, Reply, app_state, kimi_row, row_key, run_big_stack, seed_provider, seed_row,
    test_store,
};
use crate::pipeline::context::{Conversion, RequestCtx};
use aikun_channels::adapters::grok_build::{CLIENT_VERSION, DEFAULT_MODELS, KIND};
use aikun_store::postgres::billing_store::LogFilters;

const CHAT: &str = "/v1/chat/completions";
const TOKEN: &str = "/oauth2/token";

/// 进程级 issuer 指向模拟服务;drop 时还原(panic 也不留脏全局)。
struct IssuerGuard;

impl IssuerGuard {
    fn set(base: &str) -> Self {
        crate::channel::grok_build::init(base.to_string());
        Self
    }
}

impl Drop for IssuerGuard {
    fn drop(&mut self) {
        crate::channel::grok_build::init(crate::channel::grok_build::DEFAULT_ISSUER.to_string());
    }
}

fn ctx(body: Value) -> RequestCtx {
    let model = body["model"].as_str().unwrap_or("grok-test").to_string();
    RequestCtx {
        request_id: "req-1".into(),
        user_id: "u-1".into(),
        api_key_id: None,
        client_protocol: Protocol::OpenAi,
        model: model.clone(),
        requested_model: model,
        conversion: Conversion::Standard,
        body,
        is_stream: false,
        tried_order: Arc::new(Mutex::new(Vec::new())),
        concurrency_guard: None,
        cache_key: None,
        cancel: CancellationToken::new(),
        span: tracing::Span::none(),
        started: Instant::now(),
    }
}

fn attempts() -> AttemptState {
    AttemptState {
        tried: Default::default(),
        per_provider_attempts: Default::default(),
        failure_counted: Default::default(),
        last_error: None,
    }
}

fn chat_ok() -> Reply {
    Reply::ok(json!({
        "id": "chatcmpl-1", "object": "chat.completion",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "OK"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    }))
}

fn token(access: &str, refresh: Option<&str>) -> Reply {
    let mut body = json!({"access_token": access, "expires_in": 3600});
    if let Some(r) = refresh {
        body["refresh_token"] = json!(r);
    }
    Reply::ok(body)
}

async fn client_body(resp: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// 等待 fire-and-forget 的健康回写落库(自动禁用是 spawn 出去的)。
async fn wait_for_disabled(store: &crate::store::AppStore, id: &str) -> aikun_channels::Provider {
    for _ in 0..200 {
        let row = store.channels.get_provider(id).await.unwrap().unwrap();
        if !row.disabled_reason.is_empty() {
            return row;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    store.channels.get_provider(id).await.unwrap().unwrap()
}

async fn recent_logs(
    store: &crate::store::AppStore,
    provider_id: &str,
) -> Vec<aikun_store::postgres::billing_store::LogRow> {
    for _ in 0..200 {
        let (_, rows) = store
            .billing
            .query_logs(
                &LogFilters {
                    user_id: None,
                    api_key_id: None,
                    provider_id: Some(provider_id.to_string()),
                    model: None,
                    success: None,
                    since: None,
                    until: None,
                },
                10,
                0,
            )
            .await
            .unwrap_or_default();
        if !rows.is_empty() {
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Vec::new()
}

/// G1 口径:发送前换 token——上游收到的是 access token 与全部必需头,任何头
/// 与请求体里都不出现 refresh token;轮换出的新 refresh token 已落库。
#[test]
fn managed_channel_sends_access_token_and_persists_rotation() {
    // issuer 锁在外层同步持有:std 守卫跨 await 会让 future 变非 Send。
    let _issuer = crate::channel::test_support::lock_issuer();
    run_big_stack(async {
        let upstream = MockServer::start().await;
        let _guard = IssuerGuard::set(&upstream.base);
        upstream.on(TOKEN, vec![token("access-1", Some("refresh-1"))]);
        upstream.on(CHAT, vec![chat_ok()]);
        let store = test_store().await;
        let p = seed_provider(&store, KIND, "refresh-0", &upstream.base, "").await;
        let state = app_state(&store);
        assert!(TokenManager::shared().is_managed(&p));

        let outcome = single_attempt(
            &state,
            &ctx(json!({"model": "grok-test", "messages": [{"role": "user", "content": "hi"}]})),
            &p,
            &mut attempts(),
        )
        .await;

        let AttemptOutcome::Done(resp) = outcome else {
            match outcome {
                AttemptOutcome::Failed(err) => panic!(
                    "应成功返回,却失败:{err:?} log={:?} body={:?}",
                    err.log_message(),
                    upstream.requests()
                ),
                _ => panic!("应是非流式成功"),
            }
        };
        assert_eq!(resp.status(), 200);
        assert_eq!(
            client_body(resp).await["choices"][0]["message"]["content"],
            "OK"
        );

        let sent = upstream.requests_to(CHAT);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].method, "POST");
        assert_eq!(
            sent[0].header("authorization").as_deref(),
            Some("Bearer access-1"),
            "上游只拿得到 access token"
        );
        assert_eq!(
            sent[0].header("x-grok-client-version").as_deref(),
            Some(CLIENT_VERSION),
            "版本门禁头(缺 → 426)"
        );
        assert_eq!(
            sent[0].header("x-grok-model-override").as_deref(),
            Some("grok-test")
        );
        assert!(sent[0].header("x-grok-session-id").is_some(), "会话头");
        assert!(sent[0].header("x-api-key").is_none(), "不发 x-api-key");
        // 任何请求(含换发)的头里都不出现 refresh token
        for r in upstream.requests() {
            for (k, v) in &r.headers {
                assert!(
                    !v.to_str().unwrap_or("").contains("refresh-0")
                        && !k.as_str().contains("refresh-0"),
                    "refresh token 不得出现在任何上游请求头里"
                );
            }
        }
        // 推理请求体里两种 token 都不出现(换发表单里带 refresh token 是协议本身)
        let chat_body = String::from_utf8_lossy(&sent[0].body).into_owned();
        assert!(
            !chat_body.contains("refresh-0") && !chat_body.contains("access-1"),
            "refresh / access token 不得出现在推理请求体里:{chat_body}"
        );
        // 换发表单用的是行内 refresh token;轮换值已落库
        let exchanges = upstream.requests_to(TOKEN);
        assert_eq!(exchanges.len(), 1);
        assert_eq!(exchanges[0].form_field("refresh_token"), "refresh-0");
        assert_eq!(row_key(&store, &p.id).await, "refresh-1");
    });
}

/// G2 口径:上游首次 401 → 丢弃缓存强制换发并重发一次 → 成功;token 端点
/// 被调用两次,第二次用轮换后的 refresh token。
#[test]
fn upstream_401_forces_refresh_and_retries_once() {
    // issuer 锁在外层同步持有:std 守卫跨 await 会让 future 变非 Send。
    let _issuer = crate::channel::test_support::lock_issuer();
    run_big_stack(async {
        let upstream = MockServer::start().await;
        let _guard = IssuerGuard::set(&upstream.base);
        upstream.on(
            TOKEN,
            vec![
                token("access-1", Some("refresh-1")),
                token("access-2", Some("refresh-2")),
            ],
        );
        upstream.on(
            CHAT,
            vec![
                Reply::json(401, json!({"error": {"message": "token rejected"}})),
                chat_ok(),
            ],
        );
        let store = test_store().await;
        let p = seed_provider(&store, KIND, "refresh-0", &upstream.base, "").await;
        let state = app_state(&store);

        let outcome = single_attempt(
            &state,
            &ctx(json!({"model": "grok-test", "messages": [{"role": "user", "content": "hi"}]})),
            &p,
            &mut attempts(),
        )
        .await;

        let AttemptOutcome::Done(resp) = outcome else {
            panic!("重发后应成功");
        };
        assert_eq!(resp.status(), 200);
        let sent = upstream.requests_to(CHAT);
        assert_eq!(sent.len(), 2, "首次 401 + 重发一次");
        assert_eq!(
            sent[0].header("authorization").as_deref(),
            Some("Bearer access-1")
        );
        assert_eq!(
            sent[1].header("authorization").as_deref(),
            Some("Bearer access-2")
        );
        assert_eq!(
            sent[1].json()["messages"][0]["content"],
            "hi",
            "重发用的是同一份上游体"
        );
        let exchanges = upstream.requests_to(TOKEN);
        assert_eq!(exchanges.len(), 2, "token 端点被调用两次");
        assert_eq!(exchanges[1].form_field("refresh_token"), "refresh-1");
        assert_eq!(row_key(&store, &p.id).await, "refresh-2");
        // 被拦下的首次 401 不计失败:渠道没被禁用,也没有 401 的失败日志
        tokio::time::sleep(Duration::from_millis(100)).await;
        let row = store.channels.get_provider(&p.id).await.unwrap().unwrap();
        assert!(row.disabled_reason.is_empty());
        let logs = recent_logs(&store, &p.id).await;
        assert!(
            logs.iter().all(|l| l.success),
            "只有一条成功日志:{:?}",
            logs.iter()
                .map(|l| (l.status_code, l.success))
                .collect::<Vec<_>>()
        );
    });
}

/// G3 口径:token 端点回 invalid_grant → 客户端收掩码后的 502(不泄露渠道
/// 凭证失败);日志状态 401 且文案含重新登录提示;渠道被自动禁用,
/// disabled_reason 写明重新在线登录。
#[test]
fn invalid_grant_fails_like_upstream_401_and_disables_with_relogin_reason() {
    // issuer 锁在外层同步持有:std 守卫跨 await 会让 future 变非 Send。
    let _issuer = crate::channel::test_support::lock_issuer();
    run_big_stack(async {
        let upstream = MockServer::start().await;
        let _guard = IssuerGuard::set(&upstream.base);
        upstream.on(
            TOKEN,
            vec![Reply::json(
                400,
                json!({"error": "invalid_grant", "error_description": "refresh token refresh-0 was rotated"}),
            )],
        );
        let store = test_store().await;
        let p = seed_provider(&store, KIND, "refresh-0", &upstream.base, "").await;
        let state = app_state(&store);

        let outcome = single_attempt(
            &state,
            &ctx(json!({"model": "grok-test", "messages": [{"role": "user", "content": "hi"}]})),
            &p,
            &mut attempts(),
        )
        .await;

        let AttemptOutcome::Failed(err) = outcome else {
            panic!("应失败");
        };
        // 分类仍是「凭证死亡」(可换渠道),日志状态 401,客户端掩码 502
        assert_eq!(
            err.failure_kind(),
            crate::pipeline::classify::FailureKind::CredentialDead
        );
        assert_eq!(err.log_status(), 401);
        let resp = err.clone().into_response(Protocol::OpenAi);
        assert_eq!(resp.status(), 502, "不向终端用户泄露渠道凭证失败");
        let body = client_body(resp).await;
        assert_eq!(body["error"]["type"], json!("upstream_error"));
        assert!(
            !body.to_string().contains("refresh-0") && !body.to_string().contains(RELOGIN_HINT),
            "客户端响应是通用文案:{body}"
        );
        // 上游没被打到(换发就失败了)
        assert!(upstream.requests_to(CHAT).is_empty());

        let row = wait_for_disabled(&store, &p.id).await;
        assert_eq!(row.health_status, "unhealthy");
        assert_eq!(
            row.disabled_reason, RELOGIN_HINT,
            "禁用原因写明重新在线登录"
        );
        let logs = recent_logs(&store, &p.id).await;
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].status_code, 401);
        assert!(!logs[0].success);
        let message = logs[0].error_message.clone().unwrap_or_default();
        assert!(
            message.contains(RELOGIN_HINT),
            "日志文案含重新登录提示:{message}"
        );
        assert!(!message.contains("refresh-0"), "日志不出现 token:{message}");
        assert_eq!(
            row_key(&store, &p.id).await,
            "refresh-0",
            "失败的换发不改行"
        );
    });
}

/// Transient(token 端点 500 / 连不上):按传输失败——502、可换渠道,不当场
/// 禁用;日志状态 502。
#[test]
fn transient_exchange_failure_is_a_transport_error() {
    // issuer 锁在外层同步持有:std 守卫跨 await 会让 future 变非 Send。
    let _issuer = crate::channel::test_support::lock_issuer();
    run_big_stack(async {
        let upstream = MockServer::start().await;
        let _guard = IssuerGuard::set(&upstream.base);
        upstream.on(
            TOKEN,
            vec![Reply::json(500, json!({"error": "server_error"}))],
        );
        let store = test_store().await;
        let p = seed_provider(&store, KIND, "refresh-0", &upstream.base, "").await;
        let state = app_state(&store);

        let outcome = single_attempt(
            &state,
            &ctx(json!({"model": "grok-test", "messages": [{"role": "user", "content": "hi"}]})),
            &p,
            &mut attempts(),
        )
        .await;

        let AttemptOutcome::Failed(err) = outcome else {
            panic!("应失败");
        };
        assert_eq!(
            err.failure_kind(),
            crate::pipeline::classify::FailureKind::Retryable,
            "可换渠道"
        );
        assert_eq!(err.log_status(), 502);
        let logs = recent_logs(&store, &p.id).await;
        assert_eq!(logs[0].status_code, 502);
        assert!(
            logs[0]
                .error_message
                .clone()
                .unwrap_or_default()
                .contains("token exchange failed")
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
        let row = store.channels.get_provider(&p.id).await.unwrap().unwrap();
        assert!(row.disabled_reason.is_empty(), "临时故障不当场禁用");
        assert!(upstream.requests_to(CHAT).is_empty());
        assert!(matches!(
            TokenManager::shared()
                .access_token(&store, &p, &state.clients)
                .await
                .unwrap_err(),
            CredentialError::Transient(_)
        ));
    });
}

/// 回归护栏:非托管渠道走原路径——上游拿到的就是行内 key,不打 token 端点,
/// 也不带 Grok 的附加头。
#[test]
fn unmanaged_channel_keeps_plain_bearer() {
    run_big_stack(async {
        let upstream = MockServer::start().await;
        upstream.on(CHAT, vec![chat_ok()]);
        let store = test_store().await;
        let p = seed_provider(&store, "generic", "sk-plain", &upstream.base, "").await;
        let state = app_state(&store);
        assert!(!TokenManager::shared().is_managed(&p));

        let outcome = single_attempt(
            &state,
            &ctx(json!({"model": "grok-test", "messages": [{"role": "user", "content": "hi"}]})),
            &p,
            &mut attempts(),
        )
        .await;
        let AttemptOutcome::Done(resp) = outcome else {
            panic!("应成功返回");
        };
        assert_eq!(resp.status(), 200);
        let sent = upstream.requests_to(CHAT);
        assert_eq!(
            sent[0].header("authorization").as_deref(),
            Some("Bearer sk-plain")
        );
        assert!(sent[0].header("x-grok-client-version").is_none());
        assert!(upstream.requests_to(TOKEN).is_empty());
        assert_eq!(row_key(&store, &p.id).await, "sk-plain");
        assert!(!DEFAULT_MODELS.is_empty());
    });
}

/// 换发窗口里到达的请求——渠道行是轮换链中间的一代(轮换落库 → 选路快照重建):
/// 不被误判成「管理面换凭证」,缓存照用,不拿已作废的 refresh token 去换发,
/// 渠道更不会被自动禁用。修复前:行内 refresh-1 ≠ {origin r0, latest r2} → 清缓存
/// → 拿 refresh-1 换发 → invalid_grant → Permanent → 禁用。
#[test]
fn mid_chain_row_request_reuses_cached_token() {
    // issuer 锁在外层同步持有:std 守卫跨 await 会让 future 变非 Send。
    let _issuer = crate::channel::test_support::lock_issuer();
    run_big_stack(async {
        let upstream = MockServer::start().await;
        let _guard = IssuerGuard::set(&upstream.base);
        upstream.on(
            TOKEN,
            vec![
                token("access-1", Some("refresh-1")),
                token("access-2", Some("refresh-2")),
                // 修复后不该有第 3 次换发;万一有,让它是 invalid_grant
                Reply::json(
                    400,
                    json!({"error": "invalid_grant", "error_description": "refresh token was rotated"}),
                ),
            ],
        );
        upstream.on(
            CHAT,
            vec![
                Reply::json(401, json!({"error": {"message": "token rejected"}})),
                chat_ok(),
                chat_ok(),
            ],
        );
        let store = test_store().await;
        let p = seed_provider(&store, KIND, "refresh-0", &upstream.base, "").await;
        let state = app_state(&store);
        let body = json!({"model": "grok-test", "messages": [{"role": "user", "content": "hi"}]});

        // 请求 A:access-1 被上游 401 → 强制刷新(refresh-1 → refresh-2)→ 重发成功
        let outcome = single_attempt(&state, &ctx(body.clone()), &p, &mut attempts()).await;
        assert!(matches!(outcome, AttemptOutcome::Done(ref r) if r.status() == 200));
        assert_eq!(row_key(&store, &p.id).await, "refresh-2");
        assert_eq!(upstream.requests_to(TOKEN).len(), 2);

        // 请求 W:在 A 的第一次落库之后选到渠道,行内是中间一代 refresh-1
        //(另一个请求 id:用量按 request_id 幂等,同 id 只落一条日志)
        let mut mid = p.clone();
        mid.api_key = "refresh-1".into();
        let mut ctx_w = ctx(body);
        ctx_w.request_id = "req-w".into();
        let outcome = single_attempt(&state, &ctx_w, &mid, &mut attempts()).await;
        let AttemptOutcome::Done(resp) = outcome else {
            panic!("W 应成功:{:?}", upstream.requests());
        };
        assert_eq!(resp.status(), 200);
        let exchanges = upstream.requests_to(TOKEN);
        assert_eq!(
            exchanges.len(),
            2,
            "W 没有触发换发:{:?}",
            exchanges
                .iter()
                .map(|r| r.form_field("refresh_token"))
                .collect::<Vec<_>>()
        );
        let sent = upstream.requests_to(CHAT);
        assert_eq!(sent.len(), 3);
        assert_eq!(
            sent[2].header("authorization").as_deref(),
            Some("Bearer access-2"),
            "W 直接用缓存里的新 access token"
        );
        // 渠道没被禁用,两条日志都是成功(日志是 spawn 出去写的,等两条都落库)
        tokio::time::sleep(Duration::from_millis(150)).await;
        let row = store.channels.get_provider(&p.id).await.unwrap().unwrap();
        assert!(row.disabled_reason.is_empty(), "{}", row.disabled_reason);
        let mut logs = Vec::new();
        for _ in 0..200 {
            logs = recent_logs(&store, &p.id).await;
            if logs.len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(logs.len(), 2);
        assert!(logs.iter().all(|l| l.success), "{logs:?}");
    });
}

/// 同一个 access token 的并发 401 只强制换发一次:两个请求都拿 access-1 被拒,
/// token 端点总共只被打两次(首发 + 一次强制刷新),两次重发都用 access-2,
/// refresh token 只轮换一代。
#[test]
fn concurrent_401s_force_a_single_refresh() {
    // issuer 锁在外层同步持有:std 守卫跨 await 会让 future 变非 Send。
    let _issuer = crate::channel::test_support::lock_issuer();
    run_big_stack(async {
        let upstream = MockServer::start().await;
        let _guard = IssuerGuard::set(&upstream.base);
        upstream.on(
            TOKEN,
            vec![
                token("access-1", Some("refresh-1")),
                token("access-2", Some("refresh-2")),
                // 修复后不该有第 3 次换发
                token("access-3", Some("refresh-3")),
            ],
        );
        // 两次首发都回 401;给点延迟,保证两个请求都被拒之后才有人去强制刷新
        upstream.on(
            CHAT,
            vec![
                Reply {
                    delay: Duration::from_millis(150),
                    ..Reply::json(401, json!({"error": {"message": "token rejected"}}))
                },
                Reply {
                    delay: Duration::from_millis(150),
                    ..Reply::json(401, json!({"error": {"message": "token rejected"}}))
                },
                chat_ok(),
                chat_ok(),
            ],
        );
        let store = test_store().await;
        let p = seed_provider(&store, KIND, "refresh-0", &upstream.base, "").await;
        let state = app_state(&store);
        let body = json!({"model": "grok-test", "messages": [{"role": "user", "content": "hi"}]});

        let (a, b) = futures_util::future::join(
            single_attempt(&state, &ctx(body.clone()), &p, &mut attempts()),
            single_attempt(&state, &ctx(body), &p, &mut attempts()),
        )
        .await;
        for (name, outcome) in [("A", a), ("B", b)] {
            assert!(
                matches!(outcome, AttemptOutcome::Done(ref r) if r.status() == 200),
                "{name} 重发后应成功:{:?}",
                upstream.requests()
            );
        }
        let exchanges = upstream.requests_to(TOKEN);
        assert_eq!(
            exchanges.len(),
            2,
            "首发换发一次 + 强制刷新一次:{:?}",
            exchanges
                .iter()
                .map(|r| r.form_field("refresh_token"))
                .collect::<Vec<_>>()
        );
        assert_eq!(row_key(&store, &p.id).await, "refresh-2", "只轮换了一代");
        let sent = upstream.requests_to(CHAT);
        assert_eq!(sent.len(), 4, "两个请求各首发 + 重发一次");
        for r in &sent[2..] {
            assert_eq!(
                r.header("authorization").as_deref(),
                Some("Bearer access-2"),
                "两次重发用的是同一次强制刷新的 token"
            );
        }
    });
}

// ---------- Kimi Code:一律直连 + 诚实身份头 + 请求体归一化 ----------

const KIMI_TOKEN: &str = "/api/oauth/token";
const KIMI_MESSAGES: &str = "/coding/v1/messages";
const KIMI_CHAT: &str = "/coding/v1/chat/completions";

/// 把进程级 Kimi 国内站 OAuth host 还原成默认值。
struct KimiHostGuard;

impl Drop for KimiHostGuard {
    fn drop(&mut self) {
        crate::channel::kimi_code::init(
            crate::channel::kimi_code::DEFAULT_CN_OAUTH_HOST.to_string(),
        );
    }
}

fn anthropic_ok() -> Reply {
    Reply::ok(json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": "k3",
        "content": [{"type": "text", "text": "OK"}], "stop_reason": "end_turn",
        "usage": {"input_tokens": 1, "output_tokens": 1}
    }))
}

/// K1 + K4 口径(Kimi):渠道行里填了不可达代理也直达上游;主路径
/// `/coding/v1/messages?beta=true`;头是诚实身份(Bearer access token、aikun UA、
/// X-Msh-Platform、渠道派生的设备标识、anthropic-version,不发 x-api-key);
/// `thinking.budget_tokens` 被删、工具 schema 的 `$defs` 被内联;轮换后的 refresh
/// token 已落库。
#[test]
fn kimi_channel_sends_direct_with_honest_headers() {
    // host 锁在外层同步持有:std 守卫跨 await 会让 future 变非 Send。
    let _host = crate::channel::test_support::lock_kimi_host();
    run_big_stack(async {
        let upstream = MockServer::start().await;
        crate::channel::kimi_code::init(upstream.base.clone());
        let _guard = KimiHostGuard;
        upstream.on(KIMI_TOKEN, vec![token("access-1", Some("refresh-1"))]);
        upstream.on(KIMI_MESSAGES, vec![anthropic_ok()]);
        let store = test_store().await;
        let p = seed_row(
            &store,
            kimi_row(
                "refresh-0",
                &format!("{}/coding/v1", upstream.base),
                "http://127.0.0.1:9",
            ),
        )
        .await;
        let state = app_state(&store);
        assert!(TokenManager::shared().is_managed(&p));

        let outcome = single_attempt(
            &state,
            &ctx(json!({
                "model": "k3",
                "messages": [{"role": "user", "content": "hi"}],
                "thinking": {"type": "enabled", "budget_tokens": 2048},
                "tools": [{"type": "function", "function": {"name": "shell", "description": "run", "parameters": {
                    "type": "object",
                    "properties": {"cmd": {"$ref": "#/$defs/Command"}},
                    "required": ["cmd"],
                    "$defs": {"Command": {"type": "string"}}
                }}}]
            })),
            &p,
            &mut attempts(),
        )
        .await;
        let AttemptOutcome::Done(resp) = outcome else {
            panic!("应成功返回");
        };
        assert_eq!(resp.status(), 200);
        assert_eq!(
            client_body(resp).await["choices"][0]["message"]["content"],
            "OK"
        );

        let sent = upstream.requests_to(KIMI_MESSAGES);
        assert_eq!(
            sent.len(),
            1,
            "渠道行的代理不可达,请求却直达上游 → 代理被忽略"
        );
        assert_eq!(
            sent[0].query.as_deref(),
            Some("beta=true"),
            "主路径 /messages?beta=true"
        );
        assert_eq!(
            sent[0].header("authorization").as_deref(),
            Some("Bearer access-1"),
            "上游只拿得到 access token"
        );
        assert_eq!(
            sent[0].header("user-agent").as_deref(),
            Some(format!("aikun/{}", env!("CARGO_PKG_VERSION")).as_str()),
            "诚实 UA"
        );
        assert_eq!(sent[0].header("x-msh-platform").as_deref(), Some("aikun"));
        assert_eq!(
            sent[0].header("x-msh-version").as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(
            sent[0].header("x-msh-device-id"),
            Some(aikun_channels::adapters::kimi_code::device_id_for(Some(&p))),
            "设备标识由渠道 id 派生"
        );
        assert_eq!(
            sent[0].header("anthropic-version").as_deref(),
            Some("2023-06-01")
        );
        assert!(sent[0].header("x-api-key").is_none(), "不发 x-api-key");
        let body = sent[0].json();
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled"}),
            "budget_tokens 被删"
        );
        assert_eq!(
            body["tools"][0]["input_schema"]["properties"]["cmd"],
            json!({"type": "string"}),
            "$defs 内联"
        );
        assert!(body["tools"][0]["input_schema"].get("$defs").is_none());
        assert_eq!(body["tools"][0]["name"], "shell");
        // 任何请求(含换发)的头里都不出现 refresh token
        for r in upstream.requests() {
            for (k, v) in &r.headers {
                assert!(
                    !v.to_str().unwrap_or("").contains("refresh-0")
                        && !k.as_str().contains("refresh-0"),
                    "refresh token 不得出现在任何上游请求头里"
                );
            }
        }
        // 换发:打国内站 token 端点,带设备头;轮换值已落库
        let exchanges = upstream.requests_to(KIMI_TOKEN);
        assert_eq!(exchanges.len(), 1);
        assert_eq!(exchanges[0].form_field("grant_type"), "refresh_token");
        assert_eq!(exchanges[0].form_field("refresh_token"), "refresh-0");
        assert_eq!(
            exchanges[0].form_field("client_id"),
            aikun_channels::adapters::kimi_code::OAUTH_CLIENT_ID
        );
        assert_eq!(
            exchanges[0].header("x-msh-platform").as_deref(),
            Some("aikun")
        );
        assert_eq!(row_key(&store, &p.id).await, "refresh-1");
        // 客户端缓存里没有按那个不可达代理建的条目
        let keys: Vec<String> = state.clients.lock().unwrap().keys().cloned().collect();
        assert!(keys.iter().all(|k| k.starts_with("no-proxy|")), "{keys:?}");
    });
}

/// 默认协议为 OpenAI 的 Kimi 渠道走 `{base}/chat/completions`:不带 `?beta=true`、
/// 不带 anthropic-version,其余身份头一致;OpenAI 形态的工具 schema
/// (`function.parameters`)同样被归一化。
#[test]
fn kimi_openai_protocol_path_normalizes_tool_schemas() {
    let _host = crate::channel::test_support::lock_kimi_host();
    run_big_stack(async {
        let upstream = MockServer::start().await;
        crate::channel::kimi_code::init(upstream.base.clone());
        let _guard = KimiHostGuard;
        upstream.on(KIMI_TOKEN, vec![token("access-1", None)]);
        upstream.on(KIMI_CHAT, vec![chat_ok()]);
        let store = test_store().await;
        let mut row = kimi_row("refresh-0", &format!("{}/coding/v1", upstream.base), "");
        row.protocols_json = r#"["openai"]"#.into();
        row.default_protocol = "openai".into();
        let p = seed_row(&store, row).await;
        let state = app_state(&store);

        let outcome = single_attempt(
            &state,
            &ctx(json!({
                "model": "kimi-for-coding",
                "messages": [{"role": "user", "content": "hi"}],
                "thinking": {"type": "enabled", "budget_tokens": 512},
                "tools": [{"type": "function", "function": {"name": "t", "parameters": {
                    "properties": {"q": {"$ref": "#/$defs/Q"}}, "$defs": {"Q": {"type": "string"}}
                }}}]
            })),
            &p,
            &mut attempts(),
        )
        .await;
        let AttemptOutcome::Done(resp) = outcome else {
            panic!("应成功返回");
        };
        assert_eq!(resp.status(), 200);
        let sent = upstream.requests_to(KIMI_CHAT);
        assert_eq!(sent.len(), 1);
        assert!(sent[0].query.is_none(), "OpenAI 形态不带 ?beta=true");
        assert!(sent[0].header("anthropic-version").is_none());
        assert_eq!(sent[0].header("x-msh-platform").as_deref(), Some("aikun"));
        let body = sent[0].json();
        assert_eq!(body["thinking"], json!({"type": "enabled"}));
        assert_eq!(
            body["tools"][0]["function"]["parameters"],
            json!({"type": "object", "properties": {"q": {"type": "string"}}}),
            "OpenAI 形态的 schema 同样内联并补根 type"
        );
    });
}

// ---------- MiniMax Code(同一套凭证托管) ----------

/// 进程级 OAuth 端点根指向模拟服务;drop 时还原为官方端点。
struct MinimaxOriginGuard;

impl MinimaxOriginGuard {
    fn set(base: &str) -> Self {
        crate::channel::minimax_code::init(base.to_string());
        Self
    }
}

impl Drop for MinimaxOriginGuard {
    fn drop(&mut self) {
        crate::channel::minimax_code::init(String::new());
    }
}

const MESSAGES: &str = "/v1/messages";

/// 「MiniMax Code 在线登录产物」形态的渠道行:Anthropic、备注带 `[国内]`、
/// 行内 api_key 是 refresh token。
fn minimax_row(key: &str, base: &str) -> aikun_store::postgres::channels_store::NewProvider {
    aikun_store::postgres::channels_store::NewProvider {
        name: "minimax-code-test".into(),
        channel_kind: aikun_channels::adapters::minimax_code::KIND.into(),
        protocols_json: r#"["anthropic"]"#.into(),
        note: "[国内] MiniMax Code 在线登录".into(),
        website_url: "https://agent.minimax.cn".into(),
        ..kimi_row(key, base, "")
    }
}

/// 根因修复的口径:渠道行存的是 refresh token,发送前换成 access token——
/// 上游 `/messages` 收到 `Bearer access-N`;换发表单与官方客户端一致
/// (grant_type / refresh_token / client_id / scope / audience);轮换出的新
/// refresh token 已落库。只存 access token 的旧做法在这里走不通:拿它当
/// refresh token 去换发会被 token 端点拒绝。
#[test]
fn minimax_channel_swaps_refresh_token_for_access_token() {
    // 端点根锁在外层同步持有:std 守卫跨 await 会让 future 变非 Send。
    let _origin = crate::channel::test_support::lock_minimax_origin();
    run_big_stack(async {
        let upstream = MockServer::start().await;
        let _guard = MinimaxOriginGuard::set(&upstream.base);
        upstream.on(TOKEN, vec![token("access-1", Some("refresh-1"))]);
        upstream.on(MESSAGES, vec![anthropic_ok()]);
        let store = test_store().await;
        let p = seed_row(&store, minimax_row("refresh-0", &upstream.base)).await;
        let state = app_state(&store);
        assert!(
            TokenManager::shared().is_managed(&p),
            "MiniMax 已登记为托管类型"
        );

        let outcome = single_attempt(
            &state,
            &ctx(json!({"model": "k3", "max_tokens": 32, "messages": [{"role": "user", "content": "hi"}]})),
            &p,
            &mut attempts(),
        )
        .await;
        let AttemptOutcome::Done(resp) = outcome else {
            match outcome {
                AttemptOutcome::Failed(err) => panic!(
                    "应成功返回,却失败:{:?} requests={:?}",
                    err.log_message(),
                    upstream.requests()
                ),
                _ => panic!("应是非流式成功"),
            }
        };
        assert_eq!(resp.status(), 200);

        let sent = upstream.requests_to(MESSAGES);
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0].header("authorization").as_deref(),
            Some("Bearer access-1"),
            "上游只拿得到 access token"
        );
        // 官方 oauth-client.ts refreshToken 的表单:五个字段一个不少
        let exchanges = upstream.requests_to(TOKEN);
        assert_eq!(exchanges.len(), 1);
        for (field, want) in [
            ("grant_type", "refresh_token"),
            ("refresh_token", "refresh-0"),
            ("client_id", "mcode-public"),
            ("scope", "agent.default"),
            ("audience", "agent-backend"),
        ] {
            assert_eq!(exchanges[0].form_field(field), want, "表单字段 {field}");
        }
        assert_eq!(row_key(&store, &p.id).await, "refresh-1", "轮换值已落库");
    });
}

/// 上游 401(access token 被提前作废)→ 强制换发并重发一次 → 成功。
#[test]
fn minimax_upstream_401_forces_refresh_and_retries_once() {
    let _origin = crate::channel::test_support::lock_minimax_origin();
    run_big_stack(async {
        let upstream = MockServer::start().await;
        let _guard = MinimaxOriginGuard::set(&upstream.base);
        upstream.on(
            TOKEN,
            vec![
                token("access-1", Some("refresh-1")),
                token("access-2", Some("refresh-2")),
            ],
        );
        upstream.on(
            MESSAGES,
            vec![
                Reply::json(401, json!({"base_resp": {"status_code": 1000048}})),
                anthropic_ok(),
            ],
        );
        let store = test_store().await;
        let p = seed_row(&store, minimax_row("refresh-0", &upstream.base)).await;
        let state = app_state(&store);

        let outcome = single_attempt(
            &state,
            &ctx(json!({"model": "k3", "max_tokens": 32, "messages": [{"role": "user", "content": "hi"}]})),
            &p,
            &mut attempts(),
        )
        .await;
        let AttemptOutcome::Done(resp) = outcome else {
            match outcome {
                AttemptOutcome::Failed(err) => {
                    panic!("重发后应成功,却失败:{:?}", err.log_message())
                }
                _ => panic!("应是非流式成功"),
            }
        };
        assert_eq!(resp.status(), 200);
        let sent = upstream.requests_to(MESSAGES);
        assert_eq!(sent.len(), 2, "首次 401 + 重发一次");
        assert_eq!(
            sent[0].header("authorization").as_deref(),
            Some("Bearer access-1")
        );
        assert_eq!(
            sent[1].header("authorization").as_deref(),
            Some("Bearer access-2")
        );
        let exchanges = upstream.requests_to(TOKEN);
        assert_eq!(exchanges.len(), 2);
        assert_eq!(exchanges[1].form_field("refresh_token"), "refresh-1");
        assert_eq!(row_key(&store, &p.id).await, "refresh-2");
        // 被拦下的首次 401 不计失败
        tokio::time::sleep(Duration::from_millis(100)).await;
        let row = store.channels.get_provider(&p.id).await.unwrap().unwrap();
        assert!(row.disabled_reason.is_empty());
    });
}

/// 旧渠道(行内只有 access token、没有 refresh token)升级后的表现:token 端点
/// 回 invalid_grant → 按「登录已失效」处理:日志 401 + 重新登录提示,渠道自动
/// 禁用,禁用原因写明重新在线登录;客户端拿到的是掩码后的 502。
#[test]
fn minimax_access_token_only_row_is_flagged_for_relogin() {
    let _origin = crate::channel::test_support::lock_minimax_origin();
    run_big_stack(async {
        let upstream = MockServer::start().await;
        let _guard = MinimaxOriginGuard::set(&upstream.base);
        upstream.on(
            TOKEN,
            vec![Reply::json(
                400,
                json!({"error": "invalid_grant", "error_description": "expired"}),
            )],
        );
        let store = test_store().await;
        let p = seed_row(&store, minimax_row("legacy-access-token", &upstream.base)).await;
        let state = app_state(&store);

        let outcome = single_attempt(
            &state,
            &ctx(json!({"model": "k3", "max_tokens": 32, "messages": [{"role": "user", "content": "hi"}]})),
            &p,
            &mut attempts(),
        )
        .await;
        let AttemptOutcome::Failed(err) = outcome else {
            panic!("应失败");
        };
        assert_eq!(err.log_status(), 401);
        let resp = err.clone().into_response(Protocol::OpenAi);
        assert_eq!(resp.status(), 502, "不向终端用户泄露渠道凭证失败");
        assert!(
            upstream.requests_to(MESSAGES).is_empty(),
            "换发失败,上游没被打到"
        );

        let row = wait_for_disabled(&store, &p.id).await;
        assert_eq!(row.health_status, "unhealthy");
        assert_eq!(row.disabled_reason, RELOGIN_HINT);
        let logs = recent_logs(&store, &p.id).await;
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].status_code, 401);
        let message = logs[0].error_message.clone().unwrap_or_default();
        assert!(message.contains(RELOGIN_HINT), "{message}");
        assert!(
            !message.contains("legacy-access-token"),
            "日志不出现 token:{message}"
        );
    });
}

/// token 端点按渠道的国内 / 国际判定选(未覆盖时是官方端点);换发走渠道代理;
/// 表单的额外字段就是官方的 scope / audience。
#[test]
fn minimax_token_endpoint_follows_region() {
    let _origin = crate::channel::test_support::lock_minimax_origin();
    run_big_stack(async {
        let store = test_store().await;
        let mut intl = minimax_row("r", "https://agent.minimax.io/x");
        intl.note = "国际 MiniMax Code 在线登录".into();
        intl.website_url = "https://agent.minimax.io".into();
        let cn = seed_row(&store, minimax_row("r", "http://cn.example")).await;
        let intl = seed_row(&store, intl).await;
        let tm = TokenManager::shared();

        {
            let _guard = MinimaxOriginGuard::set("http://127.0.0.1:1");
            let app = tm.app_for(&cn).unwrap();
            assert_eq!(
                app.token_url, "http://127.0.0.1:1/oauth2/token",
                "配置覆盖优先"
            );
            assert_eq!(app.client_id, "mcode-public");
            assert_eq!(
                app.extra_form,
                vec![
                    ("scope", "agent.default".to_string()),
                    ("audience", "agent-backend".to_string())
                ]
            );
            assert!(!app.force_direct, "走渠道代理");
            assert!(app.headers.is_empty(), "官方打 token 端点不带额外标识头");
        }
        assert_eq!(
            tm.app_for(&cn).unwrap().token_url,
            "https://account.minimax.cn/oauth2/token"
        );
        assert_eq!(
            tm.app_for(&intl).unwrap().token_url,
            "https://account.minimax.io/oauth2/token"
        );
    });
}
