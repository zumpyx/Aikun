//! Kimi 账号模块单测:设备码响应解析、轮询分类、区域判定、/me / /usages / 钱包 /
//! /models 解析,用本地模拟服务(MockServer)跑账号信息三节,以及设备码登录 /
//! 账号信息两个手写 handler(夹具见 `channel::test_support`)。

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde_json::json;

use super::*;
use crate::channel::test_support::{
    MockServer, Reply, app_state, kimi_row, lock_kimi_host, row_key, run_big_stack, seed_provider,
    seed_row, test_store,
};

const DEVICE_AUTH: &str = "/api/oauth/device_authorization";
const TOKEN: &str = "/api/oauth/token";

/// 测试结束把国内站 OAuth host 还原成默认值。
struct RestoreHost;

impl Drop for RestoreHost {
    fn drop(&mut self) {
        super::init(DEFAULT_CN_OAUTH_HOST.to_string());
    }
}

fn direct_client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn device_reply() -> Reply {
    Reply::ok(json!({
        "device_code": "ET_dc", "user_code": "GSGQ-COQ1",
        "verification_uri": "https://www.kimi.com/code/authorize_device",
        "verification_uri_complete": "https://www.kimi.com/code/authorize_device?user_code=GSGQ-COQ1",
        "expires_in": 1800, "interval": 5
    }))
}

/// 登录成功后渠道地址是常量 `https://api.kimi.com/coding/v1`:把 `api.kimi.com` 解析到
/// 本机关闭端口,测试不触达真实上游(昵称 / 首拉模型失败 → 回落兜底)。客户端缓存键 =
/// `no-proxy|30|{connect}`(登录客户端 30s、默认连接超时 15s)。
fn hermetic_login_client(state: &AppState) {
    let client = reqwest::Client::builder()
        .no_proxy()
        .resolve(
            "api.kimi.com",
            "127.0.0.1:9".parse::<std::net::SocketAddr>().unwrap(),
        )
        .build()
        .unwrap();
    let connect = state.config.connect_timeout_secs;
    state
        .clients
        .lock()
        .unwrap()
        .insert(format!("no-proxy|30|{connect}"), client);
}

fn client_keys(state: &AppState) -> Vec<String> {
    state.clients.lock().unwrap().keys().cloned().collect()
}

// ---------- 协议层:纯函数 ----------

/// 设备码响应解析:必填字段、缺省值(含数字串)、授权链接两种形态、恶意输入拒绝。
#[test]
fn parse_device_code_shapes() {
    let full = parse_device_code(&json!({
        "device_code": "ET_2lzzum", "user_code": "GSGQ-COQ1",
        "verification_uri": "https://www.kimi.com/code/authorize_device",
        "verification_uri_complete": "https://www.kimi.com/code/authorize_device?user_code=GSGQ-COQ1",
        "expires_in": 1800, "interval": 5
    }))
    .unwrap();
    assert_eq!(full.device_code, "ET_2lzzum");
    assert_eq!(full.user_code, "GSGQ-COQ1");
    assert_eq!((full.interval, full.expires_in), (5, 1800));
    assert_eq!(
        authorize_url(&full),
        "https://www.kimi.com/code/authorize_device?user_code=GSGQ-COQ1",
        "上游给了 complete 链接就用它"
    );

    // 没给 complete:把 user_code 拼进 verification_uri;interval / expires_in 取缺省
    let bare = parse_device_code(&json!({
        "device_code": "dc", "user_code": "ABCD-EFGH",
        "verification_uri": "https://www.kimi.com/code/authorize_device?x=1"
    }))
    .unwrap();
    assert_eq!(bare.interval, 5);
    assert_eq!(bare.expires_in, 1800);
    assert_eq!(
        authorize_url(&bare),
        "https://www.kimi.com/code/authorize_device?x=1&user_code=ABCD-EFGH"
    );
    // 数字串也认(官方 Number(...) 取值);0 / 负数 / 非数字回落缺省
    let odd = parse_device_code(&json!({
        "device_code": "d", "user_code": "A", "verification_uri": "https://a.b/c",
        "interval": "7", "expires_in": 0
    }))
    .unwrap();
    assert_eq!((odd.interval, odd.expires_in), (7, 1800));
    let odd = parse_device_code(&json!({
        "device_code": "d", "user_code": "A", "verification_uri": "https://a.b/c",
        "interval": -3, "expires_in": "soon"
    }))
    .unwrap();
    assert_eq!((odd.interval, odd.expires_in), (5, 1800));
    // 本机 http(测试 / 自建)也接受
    assert!(
        parse_device_code(&json!({"device_code": "d", "user_code": "A", "verification_uri": "http://127.0.0.1:1/dev"}))
            .is_ok()
    );

    // 缺字段 / 没有可用授权链接 / 非 https 的授权链接 → 报错
    assert!(
        parse_device_code(&json!({"user_code": "A", "verification_uri_complete": "https://a.b"}))
            .is_err()
    );
    assert!(
        parse_device_code(&json!({"device_code": "d", "verification_uri_complete": "https://a.b"}))
            .is_err()
    );
    assert!(parse_device_code(&json!({"device_code": "d", "user_code": "A"})).is_err());
    assert!(parse_device_code(&json!({"device_code": "d", "user_code": "A", "verification_uri": "javascript:alert(1)"})).is_err());
    assert!(parse_device_code(&json!({"device_code": "d", "user_code": "A", "verification_uri": "http://evil.example"})).is_err());
    assert!(
        parse_device_code(
            &json!({"device_code": "d", "user_code": "A", "verification_uri": "https://a.b",
                                   "verification_uri_complete": "http://evil.example"})
        )
        .is_err()
    );
}

/// 轮询分类:pending / slow_down 继续,denied / expired / 其它错误码终止,有
/// access_token 的 200 即成功,5xx / 429 是暂时故障(登录流保留)。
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
    for code in [
        "access_denied",
        "expired_token",
        "invalid_grant",
        "server_error",
    ] {
        match classify_poll(400, &json!({"error": code, "error_description": "boom"})) {
            PollOutcome::Failed { code: got, message } => {
                assert_eq!(got, code);
                assert!(!message.is_empty());
            }
            other => panic!("{code} 应终止,得到 {other:?}"),
        }
    }
    // 终止文案
    assert_eq!(
        classify_poll(400, &json!({"error": "access_denied"})),
        PollOutcome::Failed {
            code: "access_denied".into(),
            message: "授权被拒绝,请重新发起登录并同意授权".into()
        }
    );
    assert_eq!(
        classify_poll(400, &json!({"error": "expired_token"})),
        PollOutcome::Failed {
            code: "expired_token".into(),
            message: "设备码已过期,请重新发起登录".into()
        }
    );
    // 嵌套错误形态 {error:{code,message}};无错误体的 400 带状态码
    assert_eq!(
        classify_poll(
            400,
            &json!({"error": {"code": "server_error", "message": "boom"}})
        ),
        PollOutcome::Failed {
            code: "server_error".into(),
            message: "Kimi 登录失败:boom".into()
        }
    );
    assert_eq!(
        classify_poll(400, &json!({})),
        PollOutcome::Failed {
            code: "http_400".into(),
            message: "Kimi 登录失败(HTTP 400)".into()
        }
    );
    // 200 但没有 access_token:不算成功
    assert!(matches!(
        classify_poll(200, &json!({})),
        PollOutcome::Failed { code, .. } if code == "http_200"
    ));
    // 5xx / 429:暂时故障(非 JSON 的 503 按空对象分类,同样落这里)
    for status in [500, 502, 503, 429] {
        let out = classify_poll(status, &Value::Null);
        assert!(
            matches!(&out, PollOutcome::Transient(m) if m.contains(&format!("HTTP {status}"))),
            "{status} → {out:?}"
        );
    }
    assert!(matches!(
        classify_poll(503, &json!({"error": "server_error", "message": "busy"})),
        PollOutcome::Transient(m) if m.contains("busy")
    ));
    // 带 error_description 的 5xx:文案带上游描述
    assert!(matches!(
        classify_poll(503, &json!({"error": "server_error", "error_description": "overloaded"})),
        PollOutcome::Transient(m) if m.ends_with("overloaded")
    ));
}

/// 区域:login-init 取值解析、渠道行 → 区域、两个站的端点 / 官网 / 备注。
#[test]
fn region_parse_and_resolution() {
    assert_eq!(Region::parse(None), Some(Region::Cn));
    assert_eq!(Region::parse(Some("")), Some(Region::Cn));
    assert_eq!(Region::parse(Some("cn")), Some(Region::Cn));
    assert_eq!(Region::parse(Some(" global ")), Some(Region::En));
    assert_eq!(Region::parse(Some("en")), Some(Region::En));
    assert_eq!(Region::parse(Some("intl")), Some(Region::En));
    assert_eq!(Region::parse(Some("mars")), None);

    let mut p = bare();
    p.note = "[国内] 手动添加".into();
    assert_eq!(Region::of(&p), Region::Cn);
    // 国际站:任何一处都不含 kimi.com
    let mut intl = bare();
    intl.openai_base_url = INTL_BASE.into();
    intl.anthropic_base_url = INTL_BASE.into();
    assert_eq!(Region::of(&intl), Region::En);
    // 官网含 kimi.com → 国内
    intl.website_url = "https://www.kimi.com/code".into();
    assert_eq!(Region::of(&intl), Region::Cn);
    intl.website_url = "https://www.kimi.ai".into();
    // 只有一路地址落回 kimi.com → 国内
    intl.anthropic_base_url = CN_BASE.into();
    assert_eq!(Region::of(&intl), Region::Cn);

    assert_eq!(Region::Cn.api_base(), "https://api.kimi.com/coding/v1");
    assert_eq!(Region::En.api_base(), "https://api.kimi.ai/coding/v1");
    assert_eq!(Region::Cn.website(), WEBSITE_CN);
    assert_eq!(Region::En.website(), WEBSITE_INTL);
    assert_eq!(Region::Cn.login_note(), "[国内] Kimi Code 在线登录");
    assert_eq!(Region::En.oauth_host(), "https://auth.kimi.ai");
    assert!(!Region::En.login_note().contains("国内"));
}

/// OAuth 应用:token 端点 = {oauth_host}/api/oauth/token(国内站取配置、国际站固定)、
/// client_id 与设备头符合官方口径、强制直连;作废 / 暂不可用的账号信息形态。
#[test]
fn oauth_app_and_revoked_shapes() {
    // 进程级 host 可能被别的测试临时指向模拟服务
    let _host = lock_kimi_host();
    super::init(DEFAULT_CN_OAUTH_HOST.to_string());
    let mut p = bare();
    p.note = "[国内] 手动添加".into();
    let app = oauth_app(&p);
    assert_eq!(app.kind, KIND);
    assert_eq!(app.token_url, "https://auth.kimi.com/api/oauth/token");
    assert_eq!(app.client_id, "17e5f671-d194-4dfb-9706-5516cb48c098");
    assert!(app.force_direct, "Kimi 一律直连");
    assert_eq!(app.headers, device_headers(), "与适配器恒定附加头同清单");
    let get = |name: &str| {
        app.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    assert_eq!(
        get("X-Msh-Platform").as_deref(),
        Some("aikun"),
        "不伪装官方客户端"
    );
    assert_eq!(
        get("X-Msh-Version"),
        get("User-Agent").map(|ua| ua["aikun/".len()..].to_string())
    );
    assert_eq!(
        get("X-Msh-Device-Id").as_deref(),
        Some(aikun_channels::adapters::kimi_code::process_device_id()),
        "OAuth 端点用进程级设备标识"
    );
    // 国际站
    p.note = String::new();
    p.openai_base_url = INTL_BASE.into();
    p.anthropic_base_url = INTL_BASE.into();
    assert_eq!(
        oauth_app(&p).token_url,
        "https://auth.kimi.ai/api/oauth/token"
    );

    let revoked = revoked_account_info();
    assert_eq!(revoked["revoked"], json!(true));
    for key in [
        "identity_error",
        "usage_error",
        "wallet_error",
        "models_error",
    ] {
        assert_eq!(revoked[key], json!(RELOGIN_HINT), "{key}");
    }
    for key in ["identity", "usage", "wallet", "models"] {
        assert!(revoked.get(key).is_none(), "{key}");
    }
    let unavailable = unavailable_account_info("稍后重试");
    assert_eq!(unavailable["revoked"], json!(false));
    assert_eq!(unavailable["usage_error"], json!("稍后重试"));
    assert_eq!(unavailable["wallet_error"], json!("稍后重试"));
}

/// 账号接口的根:归一到带 `/v1`(Claude Code 式的 `…/coding` 补上,`coding/v1` 原样)。
#[test]
fn api_root_normalizes_v1() {
    assert_eq!(
        api_root("https://api.kimi.com/coding/v1"),
        "https://api.kimi.com/coding/v1"
    );
    assert_eq!(
        api_root("https://api.kimi.com/coding/v1/"),
        "https://api.kimi.com/coding/v1"
    );
    assert_eq!(
        api_root("https://api.kimi.com/coding"),
        "https://api.kimi.com/coding/v1"
    );
    assert_eq!(
        api_root("https://api.kimi.ai/coding/v1"),
        "https://api.kimi.ai/coding/v1"
    );
    assert_eq!(
        api_root("http://127.0.0.1:1/coding"),
        "http://127.0.0.1:1/coding/v1"
    );
}

/// `/me` → identity:六个字段;region 上游没给时用渠道区域;数字 user_id 转串;phone
/// 对象 / 字符串原样。
#[test]
fn parse_identity_variants() {
    assert_eq!(
        parse_identity(
            &json!({"user_id": "u-1", "nickname": "Zoe", "status": "ok", "region": "cn",
                    "user_level": 3, "user_level_name": "Plus", "email": "zoe@x.io",
                    "phone": {"country_code": "+86", "number": "138****0000"}}),
            Region::Cn
        ),
        json!({
            "user_id": "u-1", "nickname": "Zoe", "region": "cn", "level_name": "Plus",
            "email": "zoe@x.io", "phone": {"country_code": "+86", "number": "138****0000"}
        })
    );
    // 上游没给 region:用渠道所在区域;数字 id / 空字段
    assert_eq!(
        parse_identity(&json!({"user_id": 12345, "nickname": "  "}), Region::En),
        json!({"user_id": "12345", "nickname": null, "region": "global",
               "level_name": null, "email": null, "phone": null})
    );
    assert_eq!(
        parse_identity(&json!({"user_id": "u", "region": "cn"}), Region::En)["region"],
        json!("cn"),
        "上游给了就用上游的"
    );
    assert_eq!(
        parse_identity(&json!({"user_id": "u", "phone": "13800000000"}), Region::Cn)["phone"],
        json!("13800000000")
    );
    assert_eq!(
        parse_identity(&json!({}), Region::Cn)["user_id"],
        json!(null)
    );
    assert_eq!(
        default_models(),
        DEFAULT_MODELS
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
    );
}

/// 新版 usages 形态:四个窗口的 used_ratio(数字或数字串)+ reset_time;没给的窗口缺省。
#[test]
fn parse_usage_new_shape() {
    let body = json!({"usages": {
        "limit_5h":         {"used_ratio": 0.42, "reset_time": "2026-12-02T21:00:00Z"},
        "limit_7d":         {"used_ratio": "0.11", "reset_time": "2026-12-08T21:00:00Z"},
        "limit_month_total":{"used_ratio": 0.05, "reset_time": "2027-01-01T00:00:00Z"},
        "limit_month_code": {"used_ratio": 0.07}
    }});
    assert_eq!(
        parse_usage(&body),
        json!({
            "limit_5h": {"used_ratio": 0.42, "reset_time": "2026-12-02T21:00:00Z"},
            "limit_7d": {"used_ratio": 0.11, "reset_time": "2026-12-08T21:00:00Z"},
            "limit_month_total": {"used_ratio": 0.05, "reset_time": "2027-01-01T00:00:00Z"},
            "limit_month_code": {"used_ratio": 0.07, "reset_time": null}
        })
    );
    // 新计费计划(Go–Ultra)没有周限:对应键缺省
    let no_week = json!({"usages": {"limit_5h": {"used_ratio": 0.2, "reset_time": "t"}}});
    assert_eq!(
        parse_usage(&no_week),
        json!({"limit_5h": {"used_ratio": 0.2, "reset_time": "t"}})
    );
    // 负数 / 非数字的 ratio 不收
    let bad = json!({"usages": {"limit_5h": {"used_ratio": -1}, "limit_7d": {"used_ratio": "abc"}, "limit_month_total": {"used_ratio": 0}}});
    assert_eq!(
        parse_usage(&bad),
        json!({"limit_month_total": {"used_ratio": 0.0, "reset_time": null}})
    );
    assert_eq!(parse_usage(&json!({})), json!({}));
    assert_eq!(parse_usage(&json!({"usages": "oops"})), json!({}));
}

/// 旧版 usages 形态:`limits[].detail { limit, remaining, resetTime }` 落 5 小时窗、
/// 顶层 `usage` 落周窗,比例由 limit / remaining 推算;带时长提示的条目按提示落窗;
/// 新旧并存时旧字段只补缺。
#[test]
fn parse_usage_legacy_shape() {
    let legacy = json!({
        "limits": [{"detail": {"limit": 100, "remaining": 58, "resetTime": "2025-12-23T05:24:18.443Z"}}],
        "usage": {"limit": 500, "remaining": 450, "resetTime": "2025-12-29T00:00:00Z"}
    });
    assert_eq!(
        parse_usage(&legacy),
        json!({
            "limit_5h": {"used_ratio": 0.42, "reset_time": "2025-12-23T05:24:18.443Z"},
            "limit_7d": {"used_ratio": 0.1, "reset_time": "2025-12-29T00:00:00Z"}
        })
    );
    // `used` 直取;条目本身就是 detail(没有 detail 包装);remaining 超 limit 按 0 记
    let used = json!({"limits": [
        {"limit": 200, "used": 60},
        {"detail": {"limit": 10, "used": 3, "reset_at": "1765000000"}},
        {"detail": {"limit": 10, "remaining": 15}}
    ]});
    assert_eq!(
        parse_usage(&used),
        json!({"limit_5h": {"used_ratio": 0.3, "reset_time": null}}),
        "第一条落 5 小时窗,其余没有时长提示的条目丢弃"
    );
    // 时长提示 → 落窗:300 分钟 / 5 小时 → 5h;7 天 / 168 小时 → 7d;30 天 → 月总额
    let hinted = json!({"limits": [
        {"window": {"duration": 300, "timeUnit": "MINUTE"}, "detail": {"limit": 10, "remaining": 5}},
        {"window": {"duration": 7, "timeUnit": "DAY"}, "detail": {"limit": 10, "remaining": 9}},
        {"window": {"duration": 30, "timeUnit": "DAY"}, "detail": {"limit": 10, "remaining": 10}},
        {"window": {"duration": 168, "timeUnit": "HOUR"}, "detail": {"limit": 20, "remaining": 10}}
    ]});
    let out = parse_usage(&hinted);
    assert_eq!(out["limit_5h"]["used_ratio"], json!(0.5));
    assert_eq!(
        out["limit_7d"]["used_ratio"],
        json!(0.1),
        "7 天与 168 小时都落周窗,先到者保留"
    );
    assert_eq!(out["limit_month_total"]["used_ratio"], json!(0.0));
    assert!(
        out.get("limit_month_code").is_none(),
        "月窗口分不出总额与编程,记在总额:{out}"
    );
    // limit 缺失 / 非正:条目丢弃
    let broken =
        json!({"limits": [{"detail": {"remaining": 5}}, {"detail": {"limit": 0, "used": 1}}]});
    assert_eq!(parse_usage(&broken), json!({}));
    // 新旧并存:旧字段只补新版没给的窗口
    let mixed = json!({
        "usages": {"limit_5h": {"used_ratio": 0.9, "reset_time": "new"}},
        "limits": [{"detail": {"limit": 100, "remaining": 10, "resetTime": "old-5h"}}],
        "usage": {"limit": 100, "remaining": 50, "resetTime": "old-7d"}
    });
    assert_eq!(
        parse_usage(&mixed),
        json!({
            "limit_5h": {"used_ratio": 0.9, "reset_time": "new"},
            "limit_7d": {"used_ratio": 0.5, "reset_time": "old-7d"}
        })
    );
}

/// 钱包:定点金额 / 1_000_000 得美分、再换算成主币种金额;月限额 / 月已用本来就是
/// 美分;不足 1 美分的正值记 1 美分;没有钱包 → None;原文放 raw。
#[test]
fn parse_wallet_fixed_point() {
    let wallet = parse_wallet(&json!({"boosterWallet": {
        "balance": {"type": "BOOSTER", "amount": 10000000, "amountLeft": 8000000},
        "monthlyChargeLimit": {"priceInCents": 5000, "currency": "USD"},
        "monthlyUsed": {"priceInCents": 1200, "currency": "USD"},
        "monthlyChargeLimitEnabled": true
    }}))
    .unwrap();
    assert_eq!(wallet["balance"], json!(0.08));
    assert_eq!(wallet["monthly_used"], json!(12.0));
    assert_eq!(wallet["monthly_limit"], json!(50.0));
    assert_eq!(wallet["currency"], json!("USD"));
    assert_eq!(wallet["monthly_limit_enabled"], json!(true));
    assert_eq!(wallet["raw"]["balance_cents"], json!(8.0));
    assert_eq!(wallet["raw"]["total_cents"], json!(10.0));
    assert_eq!(
        wallet["raw"]["booster_wallet"]["balance"]["amount"],
        json!(10000000)
    );

    // 不足 1 美分记 1 美分;amountLeft 缺省按 0;数字串的 priceInCents;币种取月已用的
    let tiny = parse_wallet(&json!({"boosterWallet": {
        "balance": {"type": "BOOSTER", "amount": 500000, "amountLeft": 300000},
        "monthlyUsed": {"priceInCents": "1200", "currency": "CNY"}
    }}))
    .unwrap();
    assert_eq!(tiny["balance"], json!(0.01));
    assert_eq!(tiny["monthly_used"], json!(12.0));
    assert_eq!(tiny["monthly_limit"], json!(null));
    assert_eq!(tiny["currency"], json!("CNY"));
    assert_eq!(tiny["monthly_limit_enabled"], json!(false));

    let no_left = parse_wallet(
        &json!({"boosterWallet": {"balance": {"type": "BOOSTER", "amount": 2000000}}}),
    )
    .unwrap();
    assert_eq!(no_left["balance"], json!(0.0));
    assert_eq!(no_left["currency"], json!("USD"), "没有币种信息时缺省 USD");

    // 没有钱包 / 类型不对 / amount 非正 / 形态不对 → None
    assert!(parse_wallet(&json!({})).is_none());
    assert!(parse_wallet(&json!({"boosterWallet": null})).is_none());
    assert!(
        parse_wallet(&json!({"boosterWallet": {"balance": {"type": "CASH", "amount": 1}}}))
            .is_none()
    );
    assert!(
        parse_wallet(&json!({"boosterWallet": {"balance": {"type": "BOOSTER", "amount": 0}}}))
            .is_none()
    );
    assert!(parse_wallet(&json!({"boosterWallet": {"balance": "oops"}})).is_none());
    assert!(parse_wallet(&json!({"boosterWallet": "oops"})).is_none());
}

/// 模型目录:`data[].id`,去重保序;空 id / 非字符串跳过。
#[test]
fn parse_model_ids_shapes() {
    let body = json!({"data": [
        {"id": "k3.1-pro", "display_name": "K3.1 Pro", "limit": {"context": 262144}, "protocol": "anthropic"},
        {"id": "kimi-for-coding"},
        {"id": "k3.1-pro"},
        {"id": " "},
        {"display_name": "no id"},
        {"id": 7},
        "free-form"
    ]});
    assert_eq!(parse_model_ids(&body), vec!["k3.1-pro", "kimi-for-coding"]);
    assert!(parse_model_ids(&json!({"data": "oops"})).is_empty());
    assert!(parse_model_ids(&json!({})).is_empty());
    assert!(parse_model_ids(&json!({"data": []})).is_empty());
}

/// 渠道名后缀:昵称保留字母数字(含中文)与 `._-`、最多 32 字符;取不到 / 滤完为空
/// 用 6 位随机后缀。
#[test]
fn channel_name_suffix_variants() {
    assert_eq!(channel_name_suffix(Some("Zoe Smith")), "ZoeSmith");
    assert_eq!(channel_name_suffix(Some(" 小明·Zoe ")), "小明Zoe");
    assert_eq!(channel_name_suffix(Some("a_b-c.d/\\e")), "a_b-c.de");
    assert_eq!(channel_name_suffix(Some("!!!")).len(), 6);
    assert_eq!(channel_name_suffix(Some("")).len(), 6);
    let fallback = channel_name_suffix(None);
    assert_eq!(fallback.len(), 6);
    assert_ne!(fallback, channel_name_suffix(None));
    assert_eq!(
        channel_name_suffix(Some(&"昵".repeat(40))).chars().count(),
        32
    );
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
        provider_type: "anthropic".into(),
        openai_base_url: CN_BASE.into(),
        anthropic_base_url: CN_BASE.into(),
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
        protocols: "[\"anthropic\",\"openai\"]".into(),
        default_protocol: "anthropic".into(),
        note: String::new(),
        website_url: String::new(),
        channel_kind: KIND.into(),
        balance_url: String::new(),
        created_at: String::new(),
        updated_at: String::new(),
    }
}

// ---------- 账号信息:本地模拟 api.kimi.com/coding ----------

/// 三节齐全:identity / usage / wallet / models;每个请求带 Bearer、设备头与进程级
/// 设备标识;地址已带 `/coding/v1` 时不会再补。
#[tokio::test]
async fn account_info_three_sections() {
    let server = MockServer::start().await;
    server.on(
        "/coding/v1/me",
        vec![Reply::ok(
            json!({"user_id": "u-1", "nickname": "Zoe", "region": "cn", "user_level_name": "Plus", "email": "zoe@x.io"}),
        )],
    );
    server.on(
        "/coding/v1/usages",
        vec![Reply::ok(json!({
            "usages": {"limit_5h": {"used_ratio": 0.42, "reset_time": "2026-12-02T21:00:00Z"}},
            "boosterWallet": {"balance": {"type": "BOOSTER", "amount": 10000000, "amountLeft": 8000000},
                              "monthlyChargeLimit": {"priceInCents": 5000, "currency": "USD"},
                              "monthlyUsed": {"priceInCents": 1200, "currency": "USD"}}
        }))],
    );
    server.on(
        "/coding/v1/models",
        vec![Reply::ok(
            json!({"data": [{"id": "k3"}, {"id": "k3.1-pro"}]}),
        )],
    );
    let info = account_info(
        &direct_client(),
        "access-1",
        &format!("{}/coding/v1", server.base),
        Region::Cn,
    )
    .await;
    assert_eq!(info["revoked"], json!(false));
    assert_eq!(
        info["identity"],
        json!({"user_id": "u-1", "nickname": "Zoe", "region": "cn", "level_name": "Plus",
               "email": "zoe@x.io", "phone": null})
    );
    assert_eq!(
        info["usage"],
        json!({"limit_5h": {"used_ratio": 0.42, "reset_time": "2026-12-02T21:00:00Z"}})
    );
    assert_eq!(info["wallet"]["balance"], json!(0.08));
    assert_eq!(info["wallet"]["monthly_limit"], json!(50.0));
    assert_eq!(info["wallet"]["currency"], json!("USD"));
    assert_eq!(info["models"], json!(["k3", "k3.1-pro"]));
    for key in [
        "identity_error",
        "usage_error",
        "wallet_error",
        "models_error",
    ] {
        assert!(info.get(key).is_none(), "{key}");
    }
    let seen = server.requests();
    assert_eq!(seen.len(), 3);
    let paths: Vec<&str> = seen.iter().map(|r| r.path.as_str()).collect();
    assert!(paths.contains(&"/coding/v1/me"));
    assert!(paths.contains(&"/coding/v1/usages"));
    assert!(paths.contains(&"/coding/v1/models"));
    let device = aikun_channels::adapters::kimi_code::process_device_id();
    for r in &seen {
        assert_eq!(r.method, "GET");
        assert_eq!(
            r.header("authorization").as_deref(),
            Some("Bearer access-1"),
            "{}",
            r.path
        );
        assert_eq!(
            r.header("x-msh-platform").as_deref(),
            Some("aikun"),
            "{}",
            r.path
        );
        assert_eq!(
            r.header("x-msh-device-id").as_deref(),
            Some(device),
            "{}",
            r.path
        );
        assert!(
            r.header("user-agent")
                .as_deref()
                .is_some_and(|ua| ua.starts_with("aikun/")),
            "{}",
            r.path
        );
        assert!(r.header("x-api-key").is_none(), "不发 x-api-key");
    }

    // 没有钱包(不是 Extra Usage 用户):wallet 为 null,不算失败
    server.on("/coding/v1/usages", vec![Reply::ok(json!({"usages": {}}))]);
    let info = account_info(
        &direct_client(),
        "access-1",
        &format!("{}/coding/v1", server.base),
        Region::Cn,
    )
    .await;
    assert_eq!(info["wallet"], json!(null));
    assert!(info.get("wallet_error").is_none());
    assert_eq!(info["usage"], json!({}));
}

/// 某一节失败只影响自己:usages 500 → usage_error 与 wallet_error 带上游状态与文案;
/// 连不上时各节各自报「请求失败」;fetch_models 的三类错误。
#[tokio::test]
async fn account_info_section_errors_are_isolated() {
    let server = MockServer::start().await;
    server.on("/coding/v1/me", vec![Reply::ok(json!({"user_id": "u-1"}))]);
    server.on(
        "/coding/v1/usages",
        vec![
            Reply::json(500, json!({"error": {"message": "boom"}})),
            Reply::json(404, json!({"message": "no usage"})),
        ],
    );
    server.on("/coding/v1/models", vec![Reply::ok(json!({"data": []}))]);
    let root = format!("{}/coding/v1", server.base);
    let info = account_info(&direct_client(), "access-1", &root, Region::Cn).await;
    assert!(info.get("identity").is_some());
    assert_eq!(info["usage_error"], json!("上游返回 HTTP 500: boom"));
    assert_eq!(info["wallet_error"], json!("上游返回 HTTP 500: boom"));
    assert!(info.get("usage").is_none());
    assert!(info.get("wallet").is_none());
    assert_eq!(info["models_error"], json!("上游模型目录为空"));
    assert_eq!(info["revoked"], json!(false));
    // 404 的文案(官方:该账号可能不是订阅)
    let info = account_info(&direct_client(), "access-1", &root, Region::Cn).await;
    assert_eq!(info["usage_error"], json!("上游返回 HTTP 404: no usage"));

    // 连不上:三节各自报「请求失败」
    let info = account_info(
        &direct_client(),
        "acc",
        "http://127.0.0.1:9/coding/v1",
        Region::Cn,
    )
    .await;
    for key in [
        "identity_error",
        "usage_error",
        "wallet_error",
        "models_error",
    ] {
        assert!(info[key].as_str().unwrap().starts_with("请求失败"), "{key}");
    }
    // fetch_models:三类错误(空目录 → Read;连不上 → Transport;非 2xx → Status)
    server.on(
        "/coding/v1/models",
        vec![
            Reply::ok(json!({"data": []})),
            Reply::json(401, json!({"error": {"message": "Invalid Authentication"}})),
        ],
    );
    assert!(matches!(
        fetch_models(&direct_client(), "acc", &root).await,
        Err(UpstreamError::Read(_))
    ));
    assert!(matches!(
        fetch_models(&direct_client(), "acc", "http://127.0.0.1:9/coding/v1").await,
        Err(UpstreamError::Transport(_))
    ));
    assert_eq!(
        fetch_models(&direct_client(), "acc", &root).await,
        Err(UpstreamError::Status(
            401,
            ": Invalid Authentication".to_string()
        ))
    );
    assert_eq!(
        fetch_models(&direct_client(), "acc", &format!("{root}/")).await,
        Err(UpstreamError::Status(500, ": no_script".to_string())),
        "尾斜杠归一;脚本用完后的 500 no_script 也按上游状态报"
    );
}

/// 健康探测(管理面 / 后台轮询共用的 `check_provider_health`):Kimi 类型无视 proxy_url,
/// 直达上游的 `/coding/v1/models`,带 Bearer 与设备头;客户端缓存里只有直连键。
#[test]
fn health_probe_ignores_proxy_for_kimi() {
    run_big_stack(async {
        let server = MockServer::start().await;
        server.on(
            "/coding/v1/models",
            vec![Reply::ok(json!({"data": [{"id": "k3"}]}))],
        );
        let clients: std::collections::HashMap<String, reqwest::Client> =
            std::collections::HashMap::new();
        let clients = std::sync::Mutex::new(clients);
        let outcome = crate::channel::health::check_provider_health(
            &clients,
            &format!("{}/coding/v1", server.base),
            "access-1",
            aikun_protocol::Protocol::Anthropic,
            10,
            "http://127.0.0.1:9",
            KIND,
            15,
        )
        .await;
        assert_eq!(
            outcome.status, "healthy",
            "代理不可达却探活成功 → 代理被忽略"
        );
        let hits = server.requests_to("/coding/v1/models");
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].header("authorization").as_deref(),
            Some("Bearer access-1")
        );
        assert_eq!(hits[0].header("x-msh-platform").as_deref(), Some("aikun"));
        assert!(hits[0].header("x-api-key").is_none());
        let keys: Vec<String> = clients.lock().unwrap().keys().cloned().collect();
        assert!(keys.iter().all(|k| k.starts_with("no-proxy|")), "{keys:?}");
    });
}

// ---------- 手写 handler:设备码登录 / 账号信息 ----------

/// 设备码登录:init 返回授权链接与用户码;poll 先 pending、再 ready 并建好渠道
/// (kind / key = refresh token / 地址 / 协议 / 备注 / 无代理);建渠道前不换发;
/// 登录流用完即删。表单与设备头符合官方口径。
#[test]
fn device_login_init_poll_ready_creates_channel() {
    // host 锁在外层同步持有:std 守卫跨 await 会让 future 变非 Send。
    let _host = lock_kimi_host();
    run_big_stack(async {
        let oauth = MockServer::start().await;
        super::init(oauth.base.clone());
        let _restore = RestoreHost;
        oauth.on("/api/oauth/device_authorization", vec![device_reply()]);
        oauth.on(
            TOKEN,
            vec![
                Reply::json(400, json!({"error": "authorization_pending"})),
                Reply::ok(json!({
                    "access_token": "access-new", "refresh_token": "refresh-new",
                    "expires_in": 900, "token_type": "Bearer"
                })),
            ],
        );
        let store = test_store().await;
        let state = app_state(&store);
        hermetic_login_client(&state);

        let Json(init) = login_init(State(state.clone()), Json(json!({"region": "cn"})))
            .await
            .unwrap();
        let flow_id = init["flow_id"].as_str().unwrap().to_string();
        assert_eq!(
            init["authorize_url"],
            "https://www.kimi.com/code/authorize_device?user_code=GSGQ-COQ1"
        );
        assert_eq!(init["user_code"], "GSGQ-COQ1");
        assert_eq!(init["expires_in"], 1800);
        assert_eq!(init["interval"], 5);
        let device = oauth.requests_to(DEVICE_AUTH);
        assert_eq!(device.len(), 1);
        assert_eq!(device[0].method, "POST");
        assert_eq!(
            device[0].body,
            format!("client_id={}", OAUTH_CLIENT_ID).as_bytes(),
            "设备码请求的表单只有 client_id"
        );
        assert_eq!(device[0].header("x-msh-platform").as_deref(), Some("aikun"));
        assert_eq!(
            device[0].header("x-msh-device-id").as_deref(),
            Some(aikun_channels::adapters::kimi_code::process_device_id())
        );
        assert!(
            device[0]
                .header("user-agent")
                .as_deref()
                .is_some_and(|ua| ua.starts_with("aikun/"))
        );

        // 第一次轮询:上游 pending
        let Json(pending) = login_poll(State(state.clone()), Json(json!({"flow_id": flow_id})))
            .await
            .unwrap();
        assert_eq!(pending, json!({"status": "pending", "interval": 5}));
        let poll = oauth.requests_to(TOKEN);
        assert_eq!(
            poll[0].form_field("grant_type"),
            "urn:ietf:params:oauth:grant-type:device_code"
        );
        assert_eq!(poll[0].form_field("device_code"), "ET_dc");
        assert_eq!(poll[0].form_field("client_id"), OAUTH_CLIENT_ID);
        assert_eq!(poll[0].header("x-msh-platform").as_deref(), Some("aikun"));

        // 第二次轮询:授权完成 → 建渠道
        let Json(ready) = login_poll(State(state.clone()), Json(json!({"flow_id": flow_id})))
            .await
            .unwrap();
        assert_eq!(ready["status"], "ready");
        // 昵称取不到(测试不碰真实上游)→ 随机后缀
        assert_eq!(ready["name"].as_str().unwrap().len(), "kimi-".len() + 6);
        let id = ready["provider_id"].as_str().unwrap().to_string();
        let row = store.channels.get_provider(&id).await.unwrap().unwrap();
        assert_eq!(row.channel_kind, KIND);
        assert_eq!(
            row_key(&store, &id).await,
            "refresh-new",
            "api_key 存 refresh token"
        );
        assert_eq!(row.proxy_url, "", "一律直连:代理留空");
        assert_eq!(row.openai_base_url, CN_BASE);
        assert_eq!(row.anthropic_base_url, CN_BASE);
        assert_eq!(row.protocols, r#"["anthropic","openai"]"#);
        assert_eq!(row.default_protocol, "anthropic");
        assert_eq!(row.note, "[国内] Kimi Code 在线登录");
        assert_eq!(row.website_url, WEBSITE_CN);
        assert_eq!(
            row.models,
            serde_json::to_string(&default_models()).unwrap(),
            "首拉模型不可达(测试不碰真实上游)→ 兜底目录写回"
        );
        // token 端点只被打过两次设备码轮询,没有拿 refresh token 去刷新过
        // (建渠道前换发会把还没落库的 refresh token 轮换掉)
        let token_hits = oauth.requests_to(TOKEN);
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

/// 登录忽略任何代理设置:请求体带 `proxy_url`(不可达)也不理,直达模拟服务;客户端
/// 缓存里只有直连键;非法 region → 400;设备码端点 5xx → 502 problem。
#[test]
fn device_login_ignores_proxy_and_rejects_bad_region() {
    let _host = lock_kimi_host();
    run_big_stack(async {
        let oauth = MockServer::start().await;
        super::init(oauth.base.clone());
        let _restore = RestoreHost;
        oauth.on(DEVICE_AUTH, vec![device_reply(), device_reply()]);
        let store = test_store().await;
        let state = app_state(&store);

        let Json(init) = login_init(
            State(state.clone()),
            Json(json!({"region": "cn", "proxy_url": "http://127.0.0.1:9"})),
        )
        .await
        .unwrap();
        assert!(init["flow_id"].as_str().is_some());
        assert_eq!(
            oauth.requests_to(DEVICE_AUTH).len(),
            1,
            "请求直达,没有被引到代理"
        );
        let keys = client_keys(&state);
        assert!(
            keys.iter().all(|k| k.starts_with("no-proxy|")),
            "只建了直连客户端:{keys:?}"
        );
        // region 缺省 = 国内;非法值 → 400
        let Json(default_region) = login_init(State(state.clone()), Json(json!({})))
            .await
            .unwrap();
        assert!(default_region["flow_id"].as_str().is_some());
        let err = login_init(State(state.clone()), Json(json!({"region": "mars"})))
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert_eq!(err.1["code"], "invalid_region");
        // 设备码端点 5xx → 502 problem,不带任何登录流
        oauth.on(
            DEVICE_AUTH,
            vec![Reply::json(503, json!({"message": "down"}))],
        );
        let err = login_init(State(state.clone()), Json(json!({})))
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_GATEWAY);
        assert_eq!(err.1["code"], "device_code_failed");
        assert!(err.1["detail"].as_str().unwrap().contains("HTTP 503"));
        // 设备码端点连不上(把 host 指到关闭端口)→ 502
        super::init("http://127.0.0.1:9".to_string());
        let err = login_init(State(state), Json(json!({}))).await.unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_GATEWAY);
        assert!(err.1["detail"].as_str().unwrap().contains("设备码端点"));
    });
}

/// 轮询的其它结局:slow_down 仍是 pending 但间隔拉长;access_denied → 400 且登录流
/// 删除;expired_token → 410;其它错误码 → 400 带原码;token 端点 5xx → 502 且登录流
/// 保留(下一次轮询照常)。
#[test]
fn device_poll_terminal_outcomes() {
    let _host = lock_kimi_host();
    run_big_stack(async {
        let oauth = MockServer::start().await;
        super::init(oauth.base.clone());
        let _restore = RestoreHost;
        let store = test_store().await;
        let state = app_state(&store);

        // 五条登录流各轮询一次(第五条轮询两次),按发起顺序出队
        oauth.on(DEVICE_AUTH, vec![device_reply(); 5]);
        oauth.on(
            TOKEN,
            vec![
                Reply::json(400, json!({"error": "slow_down"})),
                Reply::json(400, json!({"error": "access_denied"})),
                Reply::json(400, json!({"error": "expired_token"})),
                Reply::json(
                    400,
                    json!({"error": "invalid_grant", "error_description": "bad code"}),
                ),
                Reply {
                    status: 503,
                    body: "<html>busy</html>".to_string(),
                    content_type: "text/html",
                    ..Reply::ok(json!({}))
                },
                Reply::json(400, json!({"error": "authorization_pending"})),
            ],
        );
        let mut flows = Vec::new();
        for _ in 0..5 {
            let Json(init) = login_init(State(state.clone()), Json(json!({"region": "cn"})))
                .await
                .unwrap();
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
        assert_eq!(err.1["code"], "invalid_grant");
        assert_eq!(err.1["detail"], "Kimi 登录失败:bad code");
        // token 端点 5xx:502,登录流保留,下一次轮询照常
        let err = poll(flows[4].clone()).await.unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_GATEWAY);
        assert_eq!(err.1["code"], "device_poll_failed");
        assert_eq!(err.1["detail"], "Kimi 登录服务暂时不可用(HTTP 503)");
        let Json(pending) = poll(flows[4].clone()).await.unwrap();
        assert_eq!(pending, json!({"status": "pending", "interval": 5}));
    });
}

/// 账号信息 handler:三节齐全、模型目录进缓存但不写回渠道(渠道行里填了不可达代理也不理);凭证
/// 作废 → 200 + revoked(不是 401);换发暂时失败 → revoked=false 且各节 *_error
/// 写明;非 Kimi 渠道 → 400;渠道不存在 → 404。
#[test]
fn account_info_handler_sections_revoked_and_models_untouched() {
    let _host = lock_kimi_host();
    run_big_stack(async {
        let upstream = MockServer::start().await;
        super::init(upstream.base.clone());
        let _restore = RestoreHost;
        let store = test_store().await;
        let state = app_state(&store);
        upstream.on(
            TOKEN,
            // 首个 token 只给 300s:阈值 max(300s, 150s) = 300s,之后每次调用都会
            // 重新换发——第二、三次调用才能走到下面两种换发失败。
            vec![
                Reply::ok(json!({"access_token": "access-1", "refresh_token": "refresh-1", "expires_in": 300})),
                Reply::json(500, json!({"error": "server_error"})),
                Reply::json(400, json!({"error": "invalid_grant"})),
            ],
        );
        let base = format!("{}/coding/v1", upstream.base);
        // 渠道行里填了一个不可达代理:账号信息与换发都必须无视它
        let p = seed_row(&store, kimi_row("refresh-0", &base, "http://127.0.0.1:9")).await;
        upstream.on(
            "/coding/v1/me",
            vec![Reply::ok(
                json!({"user_id": "u-1", "nickname": "Zoe", "user_level_name": "Plus"}),
            )],
        );
        upstream.on(
            "/coding/v1/usages",
            vec![Reply::ok(json!({
                "usages": {"limit_5h": {"used_ratio": 0.2, "reset_time": "2026-12-02T21:00:00Z"}},
                "boosterWallet": {"balance": {"type": "BOOSTER", "amount": 10000000, "amountLeft": 9000000}}
            }))],
        );
        upstream.on(
            "/coding/v1/models",
            vec![Reply::ok(json!({"data": [{"id": "k3"}]}))],
        );

        let Json(info) = account_info_handler(
            State(state.clone()),
            Path(p.id.clone()),
            axum::http::Method::POST,
        )
        .await
        .unwrap();
        assert_eq!(info["revoked"], false);
        assert_eq!(info["identity"]["nickname"], "Zoe");
        assert_eq!(info["identity"]["level_name"], "Plus");
        assert_eq!(info["identity"]["region"], "cn");
        assert_eq!(info["usage"]["limit_5h"]["used_ratio"], 0.2);
        assert_eq!(info["wallet"]["balance"], 0.09);
        assert_eq!(info["models"], json!(["k3"]));
        let row = store.channels.get_provider(&p.id).await.unwrap().unwrap();
        assert_eq!(
            row.models, r#"["k3"]"#,
            "手动刷新不改渠道模型清单:上游目录只进账号信息缓存"
        );
        // 三节请求都带 access token 与设备头;换发用的是国内站 token 端点
        for path in ["/coding/v1/me", "/coding/v1/usages", "/coding/v1/models"] {
            let reqs = upstream.requests_to(path);
            assert_eq!(
                reqs[0].header("authorization"),
                Some("Bearer access-1".to_string()),
                "{path}"
            );
            assert_eq!(
                reqs[0].header("x-msh-platform").as_deref(),
                Some("aikun"),
                "{path}"
            );
        }
        let exchanges = upstream.requests_to(TOKEN);
        assert_eq!(exchanges.len(), 1);
        assert_eq!(exchanges[0].form_field("grant_type"), "refresh_token");
        assert_eq!(exchanges[0].form_field("refresh_token"), "refresh-0");
        assert_eq!(exchanges[0].form_field("client_id"), OAUTH_CLIENT_ID);
        assert_eq!(
            row_key(&store, &p.id).await,
            "refresh-1",
            "轮换后的 refresh token 已落库"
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
            unavailable["usage_error"]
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

        // 非 Kimi 渠道 → 400;渠道不存在 → 404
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
/// 清单:用户删掉的模型(这里是 k4)不该因为刷一下就回来。
#[test]
fn silent_refresh_keeps_channel_models_but_updates_cached_catalog() {
    let _host = lock_kimi_host();
    run_big_stack(async {
        let upstream = MockServer::start().await;
        super::init(upstream.base.clone());
        let _restore = RestoreHost;
        let store = test_store().await;
        let state = app_state(&store);
        upstream.on(
            TOKEN,
            vec![
                // 假 access token 用别的测试没用过的字符串:TokenManager 是进程级单例,
                // note_rejected 按 token 字符串失效缓存,与并行的用例撞了会被带偏
                Reply::ok(json!({"access_token": "access-silent-catalog-1", "refresh_token": "refresh-1", "expires_in": 3600})),
                Reply::ok(json!({"access_token": "access-silent-catalog-2", "refresh_token": "refresh-2", "expires_in": 3600})),
            ],
        );
        let base = format!("{}/coding/v1", upstream.base);
        let p = seed_row(&store, kimi_row("refresh-0", &base, "")).await;
        upstream.on(
            "/coding/v1/me",
            vec![
                Reply::ok(json!({"user_id": "u-1", "nickname": "Zoe"})),
                Reply::ok(json!({"user_id": "u-1", "nickname": "Zoe"})),
            ],
        );
        upstream.on(
            "/coding/v1/usages",
            vec![
                Reply::ok(json!({"usages": {"limit_5h": {"used_ratio": 0.2, "reset_time": "2030-01-01T00:00:00Z"}}})),
                Reply::ok(json!({"usages": {"limit_5h": {"used_ratio": 0.2, "reset_time": "2030-01-01T00:00:00Z"}}})),
            ],
        );
        // 上游目录比渠道清单多一个 k4
        let models = json!({"data": [{"id": "k3"}, {"id": "k4"}]});
        upstream.on(
            "/coding/v1/models",
            vec![Reply::ok(models.clone()), Reply::ok(models)],
        );

        let Json(info) = fetch_and_save_account_info(&state, &p.id).await.unwrap();
        assert_eq!(info["models"], json!(["k3", "k4"]), "账号信息里带上游目录");
        let row = store.channels.get_provider(&p.id).await.unwrap().unwrap();
        assert_eq!(row.models, r#"["k3"]"#, "自动刷新不应改渠道模型清单");
        let saved = crate::channel::account_info::saved(&state, &p.id)
            .await
            .expect("账号信息已落库");
        assert_eq!(saved["models"], json!(["k3", "k4"]));

        // 手动刷新也不动模型清单:响应里仍带完整上游目录(界面据此提醒)
        let Json(info) = account_info_handler(
            State(state.clone()),
            Path(p.id.clone()),
            axum::http::Method::POST,
        )
        .await
        .unwrap();
        let row = store.channels.get_provider(&p.id).await.unwrap().unwrap();
        assert_eq!(info["models"], json!(["k3", "k4"]));
        assert_eq!(
            row.models, r#"["k3"]"#,
            "手动刷新不改渠道模型清单:删掉的 k4 没有回来"
        );
    });
}

/// GET 账号信息只读缓存、零上游调用;没有缓存返回 null(轮询不会触发上游)。
#[test]
fn account_info_get_is_cache_only() {
    let _host = lock_kimi_host();
    run_big_stack(async {
        let upstream = MockServer::start().await;
        super::init(upstream.base.clone());
        let _restore = RestoreHost;
        let store = test_store().await;
        let state = app_state(&store);
        let base = format!("{}/coding/v1", upstream.base);
        let p = seed_row(&store, kimi_row("refresh-0", &base, "")).await;

        let Json(none) = account_info_handler(
            State(state.clone()),
            Path(p.id.clone()),
            axum::http::Method::GET,
        )
        .await
        .unwrap();
        assert!(none.is_null(), "无缓存 GET 应返回 null:{none}");
        assert!(
            upstream.requests().is_empty(),
            "GET 不应触达上游:{:?}",
            upstream.requests()
        );

        // 写入缓存后 GET 直接返回缓存
        crate::channel::account_info::save(
            &state,
            &p.id,
            "kimi-code",
            &json!({"identity": {"nickname": "Zoe"}, "models": ["k3"], "revoked": false}),
        )
        .await;
        let Json(saved) = account_info_handler(
            State(state.clone()),
            Path(p.id.clone()),
            axum::http::Method::GET,
        )
        .await
        .unwrap();
        assert_eq!(saved["identity"]["nickname"], "Zoe");
        assert!(upstream.requests().is_empty(), "GET 命中缓存零上游调用");
    });
}
