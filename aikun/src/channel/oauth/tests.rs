//! 凭证管理器单测:测试内起本地 axum 当 token 端点,库用独立 schema 的测试库
//! (夹具见 `channel::test_support`)。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use super::*;
use crate::channel::test_support::{
    MockServer, Recorded, Reply, TokenServer, row_key, run_big_stack, seed_provider, test_store,
};

/// 测试专用渠道类型:token 端点从渠道行的 openai_base_url 取(每个测试起
/// 自己的模拟服务,端口不同),不碰进程级单例。
const TEST_KIND: &str = "test-oauth";
const TEST_KIND_PROXY: &str = "test-oauth-proxy";
const CLIENT_ID: &str = "test-client";

/// 模拟端点收到的换发请求里的 refresh_token。
fn refresh_token_of(r: &Recorded) -> String {
    r.form_field("refresh_token")
}

fn test_app(p: &Provider) -> OAuthApp {
    OAuthApp {
        kind: TEST_KIND,
        token_url: format!("{}/oauth2/token", p.openai_base_url),
        client_id: CLIENT_ID,
        headers: vec![("x-test-surface", "ui".to_string())],
        force_direct: true,
        extra_form: Vec::new(),
        grant: super::TokenGrant::Form,
    }
}

fn proxy_app(p: &Provider) -> OAuthApp {
    OAuthApp {
        force_direct: false,
        ..test_app(p)
    }
}

fn manager() -> Arc<TokenManager> {
    let tm = Arc::new(TokenManager::new());
    tm.register_app(TEST_KIND, test_app);
    tm.register_app(TEST_KIND_PROXY, proxy_app);
    tm
}

async fn seed(
    store: &AppStore,
    server: &TokenServer,
    kind: &'static str,
    refresh: &str,
) -> Provider {
    seed_provider(store, kind, refresh, &server.0.base, "").await
}

fn no_clients() -> Mutex<HashMap<String, reqwest::Client>> {
    Mutex::new(HashMap::new())
}

fn ok(access: &str, expires_in: u64) -> Reply {
    Reply::ok(json!({"access_token": access, "expires_in": expires_in}))
}

/// 缓存命中不发请求;换发表单与应用头符合规则 4。
#[test]
fn cache_hit_sends_no_request() {
    run_big_stack(async {
        let server = TokenServer::start().await;
        server.script(vec![ok("access-1", 3600)]);
        let store = test_store().await;
        let p = seed(&store, &server, TEST_KIND, "refresh-0").await;
        let tm = manager();
        let clients = no_clients();

        let t1 = tm.access_token(&store, &p, &clients).await.unwrap();
        let t2 = tm.access_token(&store, &p, &clients).await.unwrap();
        assert_eq!(t1, "access-1");
        assert_eq!(t2, "access-1", "缓存命中返回同一个 access token");
        let hits = server.hits();
        assert_eq!(hits.len(), 1, "缓存命中不再打 token 端点");
        assert_eq!(hits[0].form_field("grant_type"), "refresh_token");
        assert_eq!(hits[0].form_field("client_id"), CLIENT_ID);
        assert_eq!(refresh_token_of(&hits[0]), "refresh-0");
        assert_eq!(
            hits[0].header("x-test-surface").as_deref(),
            Some("ui"),
            "应用头随请求发出"
        );
        assert_eq!(
            hits[0].header("content-type").as_deref(),
            Some("application/x-www-form-urlencoded")
        );
        // provider_with_token:只换 api_key,其余字段原样
        let swapped = tm.provider_with_token(&store, &p, &clients).await.unwrap();
        assert_eq!(swapped.api_key, "access-1");
        assert_eq!(swapped.id, p.id);
        assert_eq!(swapped.openai_base_url, p.openai_base_url);
        assert_eq!(server.hits().len(), 1);
    });
}

/// 到阈值才刷新:expires_in=3600 的 token 前半小时都命中;expires_in=300 的
/// token 剩余寿命恒不超过阈值 max(300s, 150s),每次调用都换发。
#[test]
fn refreshes_only_when_threshold_reached() {
    run_big_stack(async {
        let server = TokenServer::start().await;
        server.script(vec![
            ok("access-1", 3600),
            ok("access-short", 300),
            ok("access-short-2", 300),
        ]);
        let store = test_store().await;
        let p = seed(&store, &server, TEST_KIND, "refresh-0").await;
        let tm = manager();
        let clients = no_clients();

        assert_eq!(
            tm.access_token(&store, &p, &clients).await.unwrap(),
            "access-1"
        );
        assert_eq!(
            tm.access_token(&store, &p, &clients).await.unwrap(),
            "access-1"
        );
        assert_eq!(server.hits().len(), 1, "一小时寿命:第二次命中缓存");

        // 换发一个短寿命 token:阈值 = max(300s, 150s) = 300s,剩余恒 ≤ 300s
        let _ = tm
            .force_refresh(&store, &p, &clients, "access-1")
            .await
            .unwrap();
        assert_eq!(server.hits().len(), 2);
        let t3 = tm.access_token(&store, &p, &clients).await.unwrap();
        assert_eq!(t3, "access-short-2", "短寿命 token 到阈值,再次调用即换发");
        assert_eq!(server.hits().len(), 3);
    });
}

#[test]
fn threshold_math() {
    assert_eq!(refresh_threshold(3600), Duration::from_secs(1800));
    assert_eq!(refresh_threshold(900), Duration::from_secs(450));
    assert_eq!(refresh_threshold(300), Duration::from_secs(300));
    assert_eq!(refresh_threshold(60), Duration::from_secs(300), "下限 300s");
    let now = Instant::now();
    let entry = |expires_in: u64, remaining: Duration| CacheEntry {
        access_token: "a".into(),
        latest_refresh: None,
        origin_row_token: "r".into(),
        expires_at: now + remaining,
        expires_in,
    };
    assert!(cache_is_fresh(&entry(3600, Duration::from_secs(1801)), now));
    assert!(
        !cache_is_fresh(&entry(3600, Duration::from_secs(1800)), now),
        "恰好等于阈值就刷新"
    );
    assert!(!cache_is_fresh(&entry(3600, Duration::ZERO), now));
}

/// 并发 10 个请求只换发一次(同渠道串行 + 锁内二次检查缓存)。
#[test]
fn concurrent_calls_exchange_once() {
    run_big_stack(async {
        let server = TokenServer::start().await;
        // 首次换发慢一点,保证 10 个调用都在它完成前排到锁上
        server.script(vec![Reply {
            delay: Duration::from_millis(300),
            ..ok("access-1", 3600)
        }]);
        let store = test_store().await;
        let p = seed(&store, &server, TEST_KIND, "refresh-0").await;
        let tm = manager();
        let clients = Arc::new(no_clients());

        let mut tasks = Vec::new();
        for _ in 0..10 {
            let (tm, store, p, clients) = (tm.clone(), store.clone(), p.clone(), clients.clone());
            tasks.push(tokio::spawn(async move {
                tm.access_token(&store, &p, &clients).await.unwrap()
            }));
        }
        let tokens = futures_util::future::join_all(tasks).await;
        assert!(tokens.iter().all(|t| t.as_ref().unwrap() == "access-1"));
        assert_eq!(
            server.hits().len(),
            1,
            "10 个并发只换发一次,refresh token 不会互踢"
        );
    });
}

/// 上游返回新 refresh token 时立刻落库;后续刷新用新值。
#[test]
fn rotated_refresh_token_is_persisted() {
    run_big_stack(async {
        let server = TokenServer::start().await;
        server.script(vec![
            Reply::ok(json!({"access_token": "access-1", "refresh_token": "refresh-1", "expires_in": 3600})),
            Reply::ok(json!({"access_token": "access-2", "refresh_token": "refresh-2", "expires_in": 3600})),
        ]);
        let store = test_store().await;
        let p = seed(&store, &server, TEST_KIND, "refresh-0").await;
        let tm = manager();
        let clients = no_clients();

        assert_eq!(
            tm.access_token(&store, &p, &clients).await.unwrap(),
            "access-1"
        );
        assert_eq!(
            row_key(&store, &p.id).await,
            "refresh-1",
            "轮换后的 refresh token 已落库"
        );
        // 传入的渠道副本还是旧行(refresh-0):与条目来源一致,不算外部换凭证,
        // 刷新时用缓存的最新值 refresh-1
        assert_eq!(
            tm.force_refresh(&store, &p, &clients, "access-1")
                .await
                .unwrap(),
            "access-2"
        );
        let hits = server.hits();
        assert_eq!(refresh_token_of(&hits[0]), "refresh-0");
        assert_eq!(
            refresh_token_of(&hits[1]),
            "refresh-1",
            "用进程内已知的最新 refresh token"
        );
        assert_eq!(row_key(&store, &p.id).await, "refresh-2");
    });
}

/// 上游没轮换(响应缺 refresh_token / 回同值):行不动,下次仍用原值。
#[test]
fn unrotated_response_keeps_row() {
    run_big_stack(async {
        let server = TokenServer::start().await;
        server.script(vec![
            ok("access-1", 3600),
            Reply::ok(json!({"access_token": "access-2", "refresh_token": "refresh-0", "expires_in": 3600})),
        ]);
        let store = test_store().await;
        let p = seed(&store, &server, TEST_KIND, "refresh-0").await;
        let tm = manager();
        let clients = no_clients();

        tm.access_token(&store, &p, &clients).await.unwrap();
        tm.force_refresh(&store, &p, &clients, "access-1")
            .await
            .unwrap();
        assert_eq!(row_key(&store, &p.id).await, "refresh-0", "未轮换不改行");
        assert_eq!(refresh_token_of(&server.hits()[1]), "refresh-0");
    });
}

/// `error=invalid_grant` → Permanent(文案含重新登录),缓存被清;下次调用
/// 重新打端点。
#[test]
fn invalid_grant_is_permanent_and_clears_cache() {
    run_big_stack(async {
        let server = TokenServer::start().await;
        server.script(vec![
            ok("access-1", 3600),
            // 端点在错误描述里回显提交上来的 refresh token(规则 7:不得原样外泄)
            Reply::json(400, json!({"error": "invalid_grant", "error_description": "refresh token refresh-0 was rotated"})),
            Reply::json(401, json!({"error": "invalid_client"})),
        ]);
        let store = test_store().await;
        let p = seed(&store, &server, TEST_KIND, "refresh-0").await;
        let tm = manager();
        let clients = no_clients();

        tm.access_token(&store, &p, &clients).await.unwrap();
        let err = tm
            .force_refresh(&store, &p, &clients, "access-1")
            .await
            .unwrap_err();
        assert!(err.is_permanent(), "{err:?}");
        assert!(err.message().contains(RELOGIN_HINT), "{}", err.message());
        // 错误描述里回显的 refresh token 被脱敏(规则 7)
        assert!(!err.message().contains("refresh-0"), "{}", err.message());
        assert!(
            err.message().contains("refresh token *** was rotated"),
            "{}",
            err.message()
        );
        assert!(err.message().contains("invalid_grant"));
        // 缓存已清:下一次调用重新打端点
        let err2 = tm.access_token(&store, &p, &clients).await.unwrap_err();
        assert!(err2.is_permanent(), "{err2:?}");
        assert_eq!(server.hits().len(), 3);
        // 旧行没被改动
        assert_eq!(row_key(&store, &p.id).await, "refresh-0");
    });
}

/// HTTP 401/403 一律 Permanent;500 / 429 / 非 JSON 的 200 / 缺 access_token
/// 一律 Transient。
#[test]
fn http_status_classification() {
    run_big_stack(async {
        let base_app = OAuthApp {
            kind: TEST_KIND,
            token_url: String::new(),
            client_id: CLIENT_ID,
            headers: vec![],
            force_direct: true,
            extra_form: Vec::new(),
            grant: TokenGrant::Form,
        };
        let tm = TokenManager::new();
        let short = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(500))
            .build()
            .unwrap();

        let cases: Vec<(u16, String, bool)> = vec![
            (401, r#"{"error":"invalid_request"}"#.into(), true),
            (403, r#"{"error":"forbidden"}"#.into(), true),
            (400, r#"{"error":{"code":"invalid_grant"}}"#.into(), true),
            (400, r#"{"error":"invalid_client"}"#.into(), true),
            (400, r#"{"error":"invalid_request"}"#.into(), false),
            (429, r#"{"error":"slow_down"}"#.into(), false),
            (500, r#"{"error":"server_error"}"#.into(), false),
            (502, "<html>bad gateway</html>".into(), false),
            (200, r#"{"refresh_token":"x"}"#.into(), false),
            (200, "not json".into(), false),
        ];
        for (status, body, permanent) in cases {
            let server = MockServer::start().await;
            server.on(
                "/oauth2/token",
                vec![Reply {
                    status,
                    body,
                    content_type: "application/json",
                    delay: Duration::ZERO,
                }],
            );
            let app = OAuthApp {
                token_url: format!("{}/oauth2/token", server.base),
                ..base_app.clone()
            };
            let err = tm
                .exchange(&app, "refresh-0", None, &short)
                .await
                .unwrap_err();
            assert_eq!(err.is_permanent(), permanent, "status={status} → {err:?}");
            if permanent {
                assert!(err.message().contains(RELOGIN_HINT), "{err:?}");
            }
        }
        // 连不上(端口 9 无人监听)也是 Transient
        let dead = OAuthApp {
            token_url: "http://127.0.0.1:9/oauth2/token".to_string(),
            ..base_app.clone()
        };
        let err = tm
            .exchange(&dead, "refresh-0", None, &short)
            .await
            .unwrap_err();
        assert!(!err.is_permanent(), "{err:?}");
    });
}

/// 超时 → Transient。
#[test]
fn timeout_is_transient() {
    run_big_stack(async {
        let server = TokenServer::start().await;
        server.script(vec![Reply {
            delay: Duration::from_secs(2),
            ..ok("late", 3600)
        }]);
        let app = OAuthApp {
            kind: TEST_KIND,
            token_url: format!("{}/oauth2/token", server.0.base),
            client_id: CLIENT_ID,
            headers: vec![],
            force_direct: true,
            extra_form: Vec::new(),
            grant: TokenGrant::Form,
        };
        let short = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(300))
            .build()
            .unwrap();
        let err = TokenManager::new()
            .exchange(&app, "refresh-0", None, &short)
            .await
            .unwrap_err();
        assert!(!err.is_permanent(), "{err:?}");
        assert!(
            err.message().contains("token 端点请求失败"),
            "{}",
            err.message()
        );
    });
}

/// force_refresh 无视缓存里的 access token;刷完后缓存又是新的。
#[test]
fn force_refresh_ignores_cache() {
    run_big_stack(async {
        let server = TokenServer::start().await;
        server.script(vec![ok("access-1", 3600), ok("access-2", 3600)]);
        let store = test_store().await;
        let p = seed(&store, &server, TEST_KIND, "refresh-0").await;
        let tm = manager();
        let clients = no_clients();

        tm.access_token(&store, &p, &clients).await.unwrap();
        assert_eq!(
            tm.force_refresh(&store, &p, &clients, "access-1")
                .await
                .unwrap(),
            "access-2"
        );
        assert_eq!(server.hits().len(), 2);
        assert_eq!(
            tm.access_token(&store, &p, &clients).await.unwrap(),
            "access-2"
        );
        assert_eq!(server.hits().len(), 2, "强制刷新后缓存里是新 token");
    });
}

/// 上游 401(note_rejected):标记只认被拒的那一枚;之后任何一次 access_token
/// (账号面板 / 活动 / 模型目录)都会先换发,不必各自调 force_refresh。
#[test]
fn rejected_token_is_refreshed_on_next_fetch() {
    run_big_stack(async {
        let server = TokenServer::start().await;
        server.script(vec![
            ok("access-1", 3600),
            ok("access-2", 3600),
            ok("access-3", 3600),
        ]);
        let store = test_store().await;
        let p = seed(&store, &server, TEST_KIND, "refresh-0").await;
        let tm = manager();
        let clients = no_clients();

        assert_eq!(
            tm.access_token(&store, &p, &clients).await.unwrap(),
            "access-1"
        );
        assert!(!tm.is_rejected("access-1"), "没被拒过");
        tm.note_rejected("access-0");
        assert!(!tm.is_rejected("access-1"), "别的 token 被拒不影响它");
        // 账号接口拿到 401:面板当场换发重拉
        tm.note_rejected("access-1");
        assert!(tm.is_rejected("access-1"));
        assert_eq!(
            tm.force_refresh(&store, &p, &clients, "access-1")
                .await
                .unwrap(),
            "access-2"
        );
        assert!(!tm.is_rejected("access-1"), "缓存已换新,旧标记随之消失");
        // 另一条路径(活动 / 模型目录)只调 access_token 也会换发
        tm.note_rejected("access-2");
        assert_eq!(
            tm.access_token(&store, &p, &clients).await.unwrap(),
            "access-3"
        );
        assert_eq!(server.hits().len(), 3);
        // 空串 / 缓存里没有的 token:无副作用
        tm.note_rejected("");
        tm.note_rejected("access-9");
        assert_eq!(
            tm.access_token(&store, &p, &clients).await.unwrap(),
            "access-3"
        );
        assert_eq!(server.hits().len(), 3);
    });
}

/// 管理面换了凭证(行内值既不是条目来源、也不是缓存的最新值):丢弃缓存,
/// 改用行内值换发——不会拿旧 token 去刷把刚修好的渠道再判死。
#[test]
fn external_credential_change_drops_cache() {
    run_big_stack(async {
        let server = TokenServer::start().await;
        server.script(vec![
            Reply::ok(json!({"access_token": "access-1", "refresh_token": "refresh-1", "expires_in": 3600})),
            ok("access-manual", 3600),
        ]);
        let store = test_store().await;
        let p = seed(&store, &server, TEST_KIND, "refresh-0").await;
        let tm = manager();
        let clients = no_clients();

        tm.access_token(&store, &p, &clients).await.unwrap();
        assert_eq!(row_key(&store, &p.id).await, "refresh-1");
        // 管理面 PATCH 成新值:先写库,选路重建后读到的渠道副本 api_key = refresh-manual
        store
            .channels
            .update_provider(
                &p.id,
                ProviderPatch {
                    api_key_plain: Some("refresh-manual".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(row_key(&store, &p.id).await, "refresh-manual");
        let mut edited = p.clone();
        edited.api_key = "refresh-manual".into();
        assert_eq!(
            tm.access_token(&store, &edited, &clients).await.unwrap(),
            "access-manual",
            "不命中旧缓存"
        );
        let hits = server.hits();
        assert_eq!(hits.len(), 2);
        assert_eq!(
            refresh_token_of(&hits[1]),
            "refresh-manual",
            "改用行内值换发"
        );
    });
}

/// 非托管类型 / 空 refresh token 都是 Permanent(无法靠重试恢复)。
#[test]
fn unmanaged_or_empty_credentials_are_permanent() {
    run_big_stack(async {
        let server = TokenServer::start().await;
        let store = test_store().await;
        let tm = manager();
        let clients = no_clients();

        let p = seed(&store, &server, "generic", "refresh-0").await;
        assert!(!tm.is_managed(&p));
        assert!(tm.app_for(&p).is_none());
        let err = tm.access_token(&store, &p, &clients).await.unwrap_err();
        assert!(
            err.is_permanent() && err.message().contains("未登记"),
            "{err:?}"
        );

        let p = seed(&store, &server, TEST_KIND, "  ").await;
        assert!(tm.is_managed(&p));
        let err = tm.access_token(&store, &p, &clients).await.unwrap_err();
        assert!(
            err.is_permanent() && err.message().contains(RELOGIN_HINT),
            "{err:?}"
        );
        assert!(server.hits().is_empty(), "空凭证不发请求");
    });
}

/// 走渠道代理的客户端形态(force_direct=false):渠道没配代理时经 client
/// 缓存直连,行为与直连形态一致。
#[test]
fn proxy_client_path_works_without_proxy() {
    run_big_stack(async {
        let server = TokenServer::start().await;
        server.script(vec![ok("access-1", 3600)]);
        let store = test_store().await;
        let p = seed(&store, &server, TEST_KIND_PROXY, "refresh-0").await;
        let tm = manager();
        let clients = no_clients();
        assert!(!tm.app_for(&p).unwrap().force_direct);
        assert_eq!(
            tm.access_token(&store, &p, &clients).await.unwrap(),
            "access-1"
        );
        assert_eq!(server.hits().len(), 1);
    });
}

// ---------- 轮换链中间的渠道行 / 强制刷新单飞 ----------

fn rotated(access: &str, refresh: &str) -> Reply {
    Reply::ok(json!({"access_token": access, "refresh_token": refresh, "expires_in": 3600}))
}

/// 调用方手里的渠道行落后了几代(轮换落库 → 选路快照重建 → 行内是轮换链中间的
/// 值):不算外部换凭证,缓存照用——锁内回读库内 api_key 仍是条目的最新值。
/// 修复前:条目 {origin: r0, latest: r3} 遇到行内 r1 即被判「管理面更换」,缓存
/// 被清,拿已作废的 r1 去换发 → invalid_grant → Permanent。
#[test]
fn stale_mid_chain_row_keeps_cache() {
    run_big_stack(async {
        let server = TokenServer::start().await;
        server.script(vec![
            rotated("access-1", "refresh-1"),
            rotated("access-2", "refresh-2"),
            rotated("access-3", "refresh-3"),
            // 修复后不该有第 4 次换发;万一有,让它是 invalid_grant(暴露拿旧值去换)
            Reply::json(400, json!({"error": "invalid_grant"})),
        ]);
        let store = test_store().await;
        let p = seed(&store, &server, TEST_KIND, "refresh-0").await;
        let tm = manager();
        let clients = no_clients();

        // r0 → r1 → r2 → r3:条目 {origin: r0, latest: r3},库内 r3
        assert_eq!(
            tm.access_token(&store, &p, &clients).await.unwrap(),
            "access-1"
        );
        assert_eq!(
            tm.force_refresh(&store, &p, &clients, "access-1")
                .await
                .unwrap(),
            "access-2"
        );
        assert_eq!(
            tm.force_refresh(&store, &p, &clients, "access-2")
                .await
                .unwrap(),
            "access-3"
        );
        assert_eq!(row_key(&store, &p.id).await, "refresh-3");
        assert_eq!(server.hits().len(), 3);

        // 两次轮换之后才选到的请求:行内是 refresh-1
        let mut mid = p.clone();
        mid.api_key = "refresh-1".into();
        assert_eq!(
            tm.access_token(&store, &mid, &clients).await.unwrap(),
            "access-3",
            "落后两代的行照常命中缓存"
        );
        // 它手里的 access-1 被上游拒了 → 强制刷新:缓存里已不是它,直接给新的
        assert_eq!(
            tm.force_refresh(&store, &mid, &clients, "access-1")
                .await
                .unwrap(),
            "access-3"
        );
        let hits = server.hits();
        assert_eq!(hits.len(), 3, "没有拿任何已作废的值去换发");
        assert_eq!(row_key(&store, &p.id).await, "refresh-3", "行没被动");
    });
}

/// 同上,但缓存已到刷新阈值:换发用的是缓存的最新 refresh token(r3),不是行内
/// 那个已作废的中间值。
#[test]
fn stale_mid_chain_row_refreshes_with_latest() {
    run_big_stack(async {
        let server = TokenServer::start().await;
        // 每个都只给 300s(阈值 max(300s, 150s) = 300s):每次调用都换发
        let short = |access: &str, refresh: &str| {
            Reply::ok(json!({"access_token": access, "refresh_token": refresh, "expires_in": 300}))
        };
        server.script(vec![
            short("access-1", "refresh-1"),
            short("access-2", "refresh-2"),
            short("access-3", "refresh-3"),
            rotated("access-4", "refresh-4"),
        ]);
        let store = test_store().await;
        let p = seed(&store, &server, TEST_KIND, "refresh-0").await;
        let tm = manager();
        let clients = no_clients();

        tm.access_token(&store, &p, &clients).await.unwrap();
        tm.force_refresh(&store, &p, &clients, "access-1")
            .await
            .unwrap();
        tm.force_refresh(&store, &p, &clients, "access-2")
            .await
            .unwrap();
        assert_eq!(row_key(&store, &p.id).await, "refresh-3");

        let mut mid = p.clone();
        mid.api_key = "refresh-1".into();
        assert_eq!(
            tm.access_token(&store, &mid, &clients).await.unwrap(),
            "access-4"
        );
        let hits = server.hits();
        assert_eq!(hits.len(), 4);
        assert_eq!(
            refresh_token_of(&hits[3]),
            "refresh-3",
            "用进程内已知的最新 refresh token"
        );
        assert_eq!(row_key(&store, &p.id).await, "refresh-4");
    });
}

/// 同一个 access token 的并发 401:K 个 `force_refresh` 只换发一次(锁内二次检查
/// 对强制刷新同样生效),refresh token 只轮换一代。修复前 10 个并发换发 10 次。
#[test]
fn concurrent_force_refresh_exchanges_once() {
    run_big_stack(async {
        let server = TokenServer::start().await;
        server.script(vec![
            rotated("access-1", "refresh-1"),
            // 强制刷新慢一点,保证 10 个调用都在它完成前排到锁上
            Reply {
                delay: Duration::from_millis(300),
                ..rotated("access-2", "refresh-2")
            },
        ]);
        let store = test_store().await;
        let p = seed(&store, &server, TEST_KIND, "refresh-0").await;
        let tm = manager();
        let clients = Arc::new(no_clients());
        assert_eq!(
            tm.access_token(&store, &p, &clients).await.unwrap(),
            "access-1"
        );
        assert_eq!(row_key(&store, &p.id).await, "refresh-1");

        let mut tasks = Vec::new();
        for _ in 0..10 {
            let (tm, store, p, clients) = (tm.clone(), store.clone(), p.clone(), clients.clone());
            tasks.push(tokio::spawn(async move {
                tm.force_refresh(&store, &p, &clients, "access-1")
                    .await
                    .unwrap()
            }));
        }
        let tokens = futures_util::future::join_all(tasks).await;
        assert!(tokens.iter().all(|t| t.as_ref().unwrap() == "access-2"));
        assert_eq!(
            server.hits().len(),
            2,
            "10 个并发强制刷新只换发一次:{:?}",
            server
                .hits()
                .iter()
                .map(refresh_token_of)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            row_key(&store, &p.id).await,
            "refresh-2",
            "refresh token 只轮换了一代"
        );
        // 被拒的仍是新的那个 → 照常再换发
        server.script(vec![rotated("access-3", "refresh-3")]);
        assert_eq!(
            tm.force_refresh(&store, &p, &clients, "access-2")
                .await
                .unwrap(),
            "access-3"
        );
        assert_eq!(server.hits().len(), 3);
    });
}

// ---------- 订阅渠道的非表单换发（WorkBuddy / Qoder） ----------

fn workbuddy_app(base: &str) -> OAuthApp {
    OAuthApp {
        kind: "workbuddy",
        token_url: format!("{base}/v2/plugin/auth/token/refresh"),
        client_id: "workbuddy",
        headers: vec![],
        force_direct: true,
        extra_form: Vec::new(),
        grant: TokenGrant::WorkBuddy,
    }
}

fn qoder_app(base: &str) -> OAuthApp {
    OAuthApp {
        kind: "qoder",
        token_url: format!("{base}/api/v1/deviceToken/refresh"),
        client_id: "qoder-test",
        headers: vec![],
        force_direct: true,
        extra_form: Vec::new(),
        grant: TokenGrant::Qoder,
    }
}

fn direct() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap()
}

/// WorkBuddy 换发：refresh 放 `X-Refresh-Token`、体是 `{}`；进程里记得的 access token
/// 作 Bearer 一起带，没有就声明 `X-No-Authorization`；camelCase 字段与包在 `data` 里
/// 的形态都认。业务码 12153（会话作废）是 Permanent，HTTP 500 是 Transient。
#[test]
fn workbuddy_exchange_sends_refresh_header_and_parses_camel() {
    run_big_stack(async {
        let server = MockServer::start().await;
        let path = "/v2/plugin/auth/token/refresh";
        server.on(
            path,
            vec![
                Reply::ok(json!({
                    "accessToken": "access-1", "refreshToken": "refresh-1", "expiresIn": 7200
                })),
                Reply::ok(
                    json!({"code": 0, "data": {"accessToken": "access-2", "expiresIn": 3600}}),
                ),
            ],
        );
        let app = workbuddy_app(&server.base);
        let tm = TokenManager::new();

        let first = tm
            .exchange(&app, "refresh-0", None, &direct())
            .await
            .unwrap();
        assert_eq!(
            first,
            Tokens {
                access_token: "access-1".into(),
                refresh_token: Some("refresh-1".into()),
                expires_in: 7200,
            }
        );
        let second = tm
            .exchange(&app, "refresh-1", Some("access-1"), &direct())
            .await
            .unwrap();
        assert_eq!(second.access_token, "access-2");
        assert_eq!(
            second.refresh_token, None,
            "上游没给新 refresh token = 未轮换"
        );

        let hits = server.requests_to(path);
        assert_eq!(hits.len(), 2);
        for (i, hit) in hits.iter().enumerate() {
            assert_eq!(hit.method, "POST");
            assert_eq!(hit.body, b"{}".as_slice(), "体是空的 JSON 对象");
            assert_eq!(
                hit.header("x-refresh-token").as_deref(),
                Some(if i == 0 { "refresh-0" } else { "refresh-1" })
            );
            assert_eq!(
                hit.header("x-auth-refresh-source").as_deref(),
                Some("plugin")
            );
        }
        assert!(
            hits[0].header("x-no-authorization").is_some(),
            "首次换发没有 access token 可带"
        );
        assert!(hits[0].header("authorization").is_none());
        assert_eq!(
            hits[1].header("authorization").as_deref(),
            Some("Bearer access-1"),
            "刷新时带上旧 access token"
        );

        server.on(
            path,
            vec![
                Reply::json(200, json!({"code": 12153, "msg": "session expired"})),
                Reply::json(500, json!({})),
            ],
        );
        let dead = tm
            .exchange(&app, "refresh-1", None, &direct())
            .await
            .unwrap_err();
        assert!(dead.is_permanent(), "业务码 12153 = 会话作废:{dead:?}");
        let flaky = tm
            .exchange(&app, "refresh-1", None, &direct())
            .await
            .unwrap_err();
        assert!(!flaky.is_permanent(), "{flaky:?}");
    });
}

/// Qoder 换发按 refresh 前缀选端点；`expires_in` 是毫秒，没给时按 30 天算。
#[test]
fn qoder_exchange_routes_by_refresh_prefix() {
    run_big_stack(async {
        let server = MockServer::start().await;
        server.on(
            "/api/v1/deviceToken/refresh",
            vec![Reply::ok(json!({
                "deviceToken": "access-d", "refresh_token": "drt-2", "expires_in": 3_600_000
            }))],
        );
        server.on(
            "/api/v1/jobToken/refresh",
            vec![Reply::ok(
                json!({"token": "access-j", "expires_in": 7_200_000}),
            )],
        );
        server.on(
            "/api/v1/jobToken/exchange",
            vec![Reply::ok(json!({"accessToken": "access-p"}))],
        );
        let app = qoder_app(&server.base);
        let tm = TokenManager::new();

        let device = tm.exchange(&app, "drt-1", None, &direct()).await.unwrap();
        assert_eq!(
            device,
            Tokens {
                access_token: "access-d".into(),
                refresh_token: Some("drt-2".into()),
                expires_in: 3600,
            }
        );
        let job = tm.exchange(&app, "jrt-1", None, &direct()).await.unwrap();
        assert_eq!(
            job,
            Tokens {
                access_token: "access-j".into(),
                refresh_token: None,
                expires_in: 7200,
            }
        );
        let pat = tm
            .exchange(&app, "pt-personal", None, &direct())
            .await
            .unwrap();
        assert_eq!(
            pat.expires_in,
            30 * 24 * 3600,
            "没给 expires_in：个人令牌按 30 天"
        );

        let all = server.requests();
        assert_eq!(all.len(), 3, "各走各的端点:{all:?}");
        assert!(all.iter().all(|r| r.method == "POST"));
        assert_eq!(
            server.requests_to("/api/v1/deviceToken/refresh")[0].json(),
            json!({"refresh_token": "drt-1"})
        );
        assert_eq!(
            server.requests_to("/api/v1/jobToken/refresh")[0].json(),
            json!({"refresh_token": "jrt-1"})
        );
        assert_eq!(
            server.requests_to("/api/v1/jobToken/exchange")[0].json(),
            json!({"personal_token": "pt-personal"})
        );
    });
}

/// 「登录态作废」只认 `code` 字段：响应体别处出现同样的数字（时间戳、请求 id）不算。
#[test]
fn session_dead_reads_code_field_only() {
    assert!(session_dead(&json!({"code": 12153})));
    assert!(session_dead(&json!({"code": "12153"})));
    assert!(session_dead(&json!({"data": {"code": 12153}})));
    assert!(session_dead(&json!({"msg": "TOKEN_EXPIRE"})));
    assert!(session_dead(&json!({"error": "invalid_grant"})));
    assert!(session_dead(
        &json!({"error_description": "Offline user session not found"})
    ));
    assert!(!session_dead(&json!({"code": 500, "msg": "try again"})));
    assert!(!session_dead(&json!({
        "code": 0,
        "request_id": "req-12153-x",
        "ts": 12153,
        "data": {"server_time": "171212153000"}
    })));
    assert!(!session_dead(&Value::Null));
}
