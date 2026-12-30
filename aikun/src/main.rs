mod api;
mod auth;
mod billing;
mod cache;
mod channel;
mod config;
mod crypto;
mod logging;
mod mcp;
mod model_groups;
mod models;
mod pipeline;
mod relay;
mod store;
mod usage_mcp;
mod zcode;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::{
    Json, Router, ServiceExt, middleware,
    response::IntoResponse,
    routing::{get, post},
};
use serde_json::{Value, json};
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing::info;

use crate::auth::{auth_middleware, require_admin};
use crate::config::AppConfig;
use crate::store::AppStore;
use crate::zcode::{ZcodeClaimImpl, ZcodeOAuthImpl};

/// Shared application state — all handlers receive this via `State<AppState>`.
#[derive(Clone)]
pub struct AppState {
    /// 存储门面(三域能力 + 渠道 key 解密器)。
    pub store: Arc<AppStore>,
    pub config: Arc<AppConfig>,
    /// Cached reqwest clients keyed by "proxy_url|timeout_secs" — building a
    /// client per request is expensive and defeats connection pooling.
    pub clients: Arc<Mutex<HashMap<String, reqwest::Client>>>,
    /// 进程内限流器聚合(阶段 3 Limiter 合并,取代此前四个散落的
    /// `Arc<Mutex<HashMap>>`):登录失败 / API key RPM / 兑换失败三个
    /// 滑动窗口 + 并发在途计数。内存口径,重启清零(分钟级窗口可接受);
    /// 组件语义(访问时清理 + 删除时清理 + 锁中毒恢复)见
    /// aikun-store/src/limiter.rs。
    pub limiters: aikun_store::limiter::Limiters,
    /// 关停信号:收到 SIGINT/SIGTERM 后取消,流式生成器据此主动收尾——
    /// 已捕获 usage 照常记账,而不是被 30s 强杀跳过 Drop 丢账。
    pub shutdown: tokio_util::sync::CancellationToken,
    /// 响应缓存(默认 off;后端默认进程内内存)。
    pub cache: Arc<cache::GatewayCache>,
    model_groups: model_groups::Groups,
}

#[tokio::main]
async fn main() {
    async_main().await;
}

async fn async_main() {
    dotenvy::dotenv().ok();

    logging::init();

    let config = Arc::new(AppConfig::load());
    info!("Starting Aikun on {}", config.host);

    if config.jwt_secret == AppConfig::default().jwt_secret {
        // 默认 secret 是公开源码里的常量,任何人都能伪造 admin JWT,
        // 只告警等于放行,直接拒绝启动。
        panic!(
            "AIKUN_JWT_SECRET is not set (or still the built-in default). \
             Set the AIKUN_JWT_SECRET environment variable to a long random string before starting."
        );
    }
    if config.jwt_secret.len() < 32 {
        // 弱 secret 可被爆破:它既是 HS256 签名密钥,缺省时又派生渠道 key
        // 的 AES 加密密钥,双重暴露面,拒绝启动。
        panic!(
            "AIKUN_JWT_SECRET is too short ({} chars, need at least 32). \
             Generate one with: openssl rand -hex 32",
            config.jwt_secret.len()
        );
    }

    // PostgreSQL 装配:建连接池 → 版本化迁移
    // (幂等)→ 默认价格/admin 播种 → 计数器重建。任一步失败拒绝启动。
    let store = Arc::new(
        store::init(&config)
            .await
            .expect("Failed to initialize PostgreSQL"),
    );
    info!("Database initialized (PostgreSQL)");

    // 渠道熔断参数(9.5):选路层短周期冷却,进程内全局单例。
    channel::breaker::configure(
        config.breaker_failure_threshold,
        config.breaker_cooldown_secs,
    );
    // Grok Build 的 OAuth 应用:注入 issuer 并登记进凭证管理器(订阅渠道
    // 共用的 access token 换发 / refresh token 轮换落库)。
    channel::grok_build::init(config.grok_oauth_issuer.clone());
    // Kimi Code 同款:注入国内站 OAuth host、把网关版本交给适配器(诚实 UA)、登记应用。
    channel::kimi_code::init(config.kimi_oauth_host.clone());
    // MiniMax Code 同款:渠道行存 refresh token,access token 发送前换(官方客户端
    // 也是靠 refresh token 续期;只存 access token 的渠道过一阵就失效)。
    channel::minimax_code::init(config.minimax_oauth_origin.clone());
    // ZCode 的 PAT 签发链(国内账号的订阅鉴权):源站覆盖值,空 = 官方。
    zcode::pat::init(config.zcode_bm_origin.clone());
    // WorkBuddy / Qoder 国内版同款：注入上游根的覆盖值（空 = 官方），登记应用。
    channel::workbuddy::init(
        config.workbuddy_api_base.clone(),
        config.workbuddy_auth_base.clone(),
    );
    channel::qoder::init(
        config.qoder_gateway.clone(),
        config.qoder_openapi.clone(),
        config.qoder_site.clone(),
    );
    // 在线登录成功后的首拉(昵称 / 模型目录)默认打官方根;端到端测试经配置
    // 改指模拟服务,封住外网。
    channel::oauth::set_login_initial_fetch_base(config.login_initial_fetch_base.clone());

    // 运维逃生口:设置 AIKUN_RESET_ADMIN_PASSWORD 后,启动即重置 admin 密码
    // 并 token_version + 1(旧会话全部失效)。密码本身绝不打印到日志。
    if let Ok(new_password) = std::env::var("AIKUN_RESET_ADMIN_PASSWORD") {
        if new_password.is_empty() {
            tracing::warn!("AIKUN_RESET_ADMIN_PASSWORD 为空,忽略密码重置");
        } else {
            match crate::auth::hash_password(&new_password) {
                Ok(hash) => match store.identity.reset_admin_password(&hash).await {
                    Ok(true) => info!("管理员密码已通过环境变量重置,请尽快修改并移除该变量"),
                    Ok(false) => {
                        tracing::warn!("AIKUN_RESET_ADMIN_PASSWORD 已设置,但库中不存在 admin 用户")
                    }
                    Err(e) => tracing::error!("管理员密码重置失败: {e}"),
                },
                Err(e) => tracing::error!("管理员密码重置失败(哈希计算): {e}"),
            }
        }
    }

    let state = AppState {
        store: store.clone(),
        config: config.clone(),
        clients: Arc::new(Mutex::new(HashMap::new())),
        limiters: aikun_store::limiter::Limiters::new(),
        shutdown: tokio_util::sync::CancellationToken::new(),
        cache: Arc::new(cache::GatewayCache::from_config(&config)),
        model_groups: Default::default(),
    };
    // 响应缓存运行时设置(管理端保存的 mode/ttl 覆盖 env 默认值)。
    cache::load_runtime(&state).await;
    model_groups::load(&state).await;

    // --- Auth tag(spec-first 新装配,crates/aikun-admin):裸挂,无鉴权中间件 ---
    // login 的 IP 维度限流与前端响应头归一在中间件层 —— 生成 trait 方法
    // 签名只有 body,拿不到对端地址,也表达不了自定义头(详见
    // crates/aikun-admin/src/auth.rs 文件头的装配契约)。
    let auth_service = aikun_admin::auth::AuthService::new(
        std::sync::Arc::new(PgAuthStore {
            store: store.clone(),
            config: config.clone(),
        }),
        state.limiters.login_attempts.clone(),
        config.trust_x_forwarded_for,
    );
    let auth_routes = aikun_openapi::openapi::server::router::auth_api_router(auth_service.clone())
        .layer(middleware::from_fn_with_state(
            auth_service.clone(),
            aikun_admin::auth::login_ip_guard,
        ))
        .layer(middleware::from_fn(
            aikun_admin::auth::frontend_header_fixup,
        ));

    // --- User tag(spec-first,crates/aikun-admin::user;鉴权分层见
    // crates/aikun-admin/src/user.rs 文件头的装配契约):auth_middleware 验证
    // JWT → claims_to_user_auth 把二进制 Claims 映射为 user::UserAuth 塞回
    // extensions → user_auth_scope 转入 task-local 供 impl 读取。 ---
    let user_service = aikun_admin::user::UserService::new(
        Arc::new(PgUserStore {
            store: store.clone(),
        }),
        state.limiters.redeem_attempts.clone(),
        state.limiters.api_key_rate.clone(),
        env!("CARGO_PKG_VERSION"),
    );
    let user_routes = aikun_openapi::openapi::server::router::user_api_router(user_service.clone())
        .layer(middleware::from_fn(aikun_admin::user::user_auth_scope))
        .layer(middleware::from_fn(claims_to_user_auth))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    // --- Admin tag(providers / users / billing / stats 四方法组经
    // aikun-admin::AdminService 单一 facade 委托;路由工厂只收一个
    // AdminApi 实现者)。与旧 /api/admin/** 同守护:auth_middleware +
    // require_admin;401/403 错误体已归一 problem+json(auth/mod.rs)。 ---
    let admin_service = aikun_admin::AdminService {
        providers: aikun_admin::admin_providers::AdminProvidersService::new(
            Arc::new(PgProviderStore {
                store: store.clone(),
            }),
            Arc::new(GatewayProbes {
                store: store.clone(),
                clients: state.clients.clone(),
                config: config.clone(),
            }),
            Arc::new(ZcodeOAuthImpl {
                base: config.zcode_oauth_base.clone(),
            }),
            Arc::new(ZcodeClaimImpl),
        ),
        users: aikun_admin::admin_users::AdminUsersService::new(Arc::new(PgAdminUsersStore {
            store: store.clone(),
        })),
        billing: aikun_admin::admin_billing::AdminBillingService::new(Arc::new(PgBillingStore {
            store: store.clone(),
        })),
        stats: aikun_admin::admin_stats::AdminStatsService::new(Arc::new(PgStatsStore {
            store: store.clone(),
        })),
    };

    // 渠道容量:滚动用量聚合、账号额度快照同步、明确耗尽写冷却、定时刷新额度。
    crate::channel::capacity_runtime::spawn(state.clone(), admin_service.clone());
    // zcode 每日自动领取(签到任务;AIKUN_ZCODE_AUTO_CLAIM 可关)
    crate::zcode::scheduler::spawn_auto_claim(store.clone(), admin_service.clone(), &config);
    // MiniMax 每日自动签到(时刻和抖动可在页面改)
    crate::channel::minimax_code::spawn_auto_checkin(store.clone(), (*config).clone());
    crate::channel::workbuddy::spawn_scheduler(store.clone());
    crate::channel::qoder::spawn_scheduler(store.clone());
    let admin_routes =
        aikun_openapi::openapi::server::router::admin_api_router(admin_service.clone())
            .layer(middleware::from_fn(no_store_admin_response))
            .layer(middleware::from_fn(aikun_admin::user::user_auth_scope))
            .layer(middleware::from_fn(claims_to_user_auth))
            .layer(middleware::from_fn(require_admin))
            .layer(middleware::from_fn_with_state(
                state.clone(),
                auth_middleware,
            ));

    // MiniMax Code：账号信息 / 签到（手写路由，不进 OpenAPI 生成）
    let minimax_routes = Router::new()
        .route(
            "/api/providers/{id}/minimax/account-info",
            get(minimax_account_info).post(minimax_account_info),
        )
        .route("/api/providers/{id}/minimax/checkin", post(minimax_checkin))
        .route(
            "/api/settings/minimax-checkin",
            get(minimax_schedule_get).post(minimax_schedule_set),
        )
        .route(
            "/api/settings/routing",
            get(routing_pref_get).post(routing_pref_set),
        )
        .route(
            "/api/settings/price-policy",
            get(price_policy_get).post(price_policy_set),
        )
        .route(
            "/api/providers/minimax/login-init",
            post(minimax_login_init),
        )
        .route(
            "/api/providers/minimax/login-poll",
            post(minimax_login_poll),
        )
        .route("/api/providers/fetch-balance", post(fetch_balance))
        .layer(middleware::from_fn(require_admin))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state.clone());

    // Grok Build:在线登录 / 账号信息(手写路由,两层中间件与上面同款)
    let grok_routes = channel::grok_build::routes()
        .layer(middleware::from_fn(require_admin))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state.clone());

    // Kimi Code:在线登录 / 账号信息(手写路由,两层中间件与上面同款;全程直连)
    let kimi_routes = channel::kimi_code::routes()
        .layer(middleware::from_fn(require_admin))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state.clone());

    let workbuddy_routes = channel::workbuddy::routes()
        .layer(middleware::from_fn(require_admin))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state.clone());

    let qoder_routes = channel::qoder::routes()
        .layer(middleware::from_fn(require_admin))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state.clone());

    // --- Public routes (no auth) ---
    // Auth tag 的 /、/static、/api/auth/login 已迁 crates/aikun-admin,
    // 由上方 auth_routes 承担;管理面(User/Admin tag)同样由生成路由承担。
    // 响应缓存设置 / 渠道容量快照(手写路由,不进 OpenAPI 生成)
    let capacity_routes = Router::new()
        .route(
            "/api/settings/model-groups",
            get(model_groups::get).put(model_groups::update),
        )
        .route(
            "/api/cache",
            get(crate::channel::capacity_api::cache_get)
                .patch(crate::channel::capacity_api::cache_patch),
        )
        .route(
            "/api/channels/capacity",
            get(crate::channel::capacity_api::capacity_list)
                .post(crate::channel::capacity_api::capacity_refresh),
        )
        .layer(middleware::from_fn(require_admin))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state.clone());

    let public_routes = Router::new().route("/api/health", get(health_check));

    // --- Relay routes /v1/**(JWT 或 API key;OpenAI 兼容面,契约冻结) ---
    // Proxy tag 8 个显式端点由 openapi-to-rust 生成(2026-11-18 纳入,
    // 装配层 relay::RelayService 实现生成 trait;/v1/{*path} 通配兜底是
    // OpenAPI 表达不了的形态,保留手写)。中间件链(外→内):
    // auth_middleware 验证并塞 extensions → relay_scope 取出连同请求头
    // 放 task_local → problem_to_vendor_error 把生成校验链的 problem+json
    // 错误体改写为厂商格式(管线自产错误本就是厂商格式,原样放行)。
    let relay_routes = aikun_openapi::openapi::server::router::proxy_api_router(
        relay::RelayService(state.clone()),
    )
    // 白名单外路径 404(白名单见 passthrough.rs;显式路由优先于通配)。
    // 通配 handler 吃 State<AppState>,独立建 Router 后供给 state 再 merge。
    .merge(
        Router::new()
            .route("/v1/{*path}", post(api::proxy::passthrough::passthrough))
            .with_state(state.clone()),
    )
    .layer(middleware::from_fn(relay::problem_to_vendor_error))
    .layer(middleware::from_fn(relay::relay_scope))
    .layer(middleware::from_fn_with_state(
        state.clone(),
        auth_middleware,
    ));

    // Spawn the health check background task under a supervisor: if the loop
    // ever panics or exits, log it and restart after a short backoff so
    // health tracking cannot silently die.
    let health_store = store.clone();
    let health_config = config.clone();
    let health_clients = state.clients.clone();
    tokio::spawn(async move {
        use futures_util::FutureExt;
        loop {
            let result =
                std::panic::AssertUnwindSafe(crate::channel::health::run_health_check_loop(
                    health_store.clone(),
                    health_config.clone(),
                    health_clients.clone(),
                ))
                .catch_unwind()
                .await;
            match result {
                Ok(()) => {
                    tracing::error!("Health check loop exited unexpectedly — restarting in 5s")
                }
                Err(_) => tracing::error!("Health check loop panicked — restarting in 5s"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
    });

    // Same supervision for the 30-minute per-model live test loop.
    let model_test_store = store.clone();
    let model_test_config = config.clone();
    let model_test_clients = state.clients.clone();
    tokio::spawn(async move {
        use futures_util::FutureExt;
        loop {
            let result =
                std::panic::AssertUnwindSafe(crate::channel::model_test::run_model_test_loop(
                    model_test_store.clone(),
                    model_test_config.clone(),
                    model_test_clients.clone(),
                ))
                .catch_unwind()
                .await;
            match result {
                Ok(()) => tracing::error!("Model test loop exited unexpectedly — restarting in 5s"),
                Err(_) => tracing::error!("Model test loop panicked — restarting in 5s"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        }
    });

    // Combine all routes
    let shutdown_token = state.shutdown.clone();
    // 嵌套静态资产(/static/js/*.js)兜底:生成路由 /static/{path} 只匹配
    // 单段路径(matchit 的 {} 参数不含斜杠),多段路径在此分发到内嵌资产
    // 表;其余未匹配路径维持 axum 默认空 404(与迁移前一致)。
    let static_assets = auth_service.clone();
    let mut app = Router::new()
        .merge(public_routes)
        .merge(relay_routes)
        .merge(usage_mcp::routes(state.clone()))
        .merge(admin_routes.with_state(()))
        .merge(minimax_routes)
        .merge(capacity_routes)
        .merge(grok_routes)
        .merge(kimi_routes)
        .merge(workbuddy_routes)
        .merge(qoder_routes)
        .merge(user_routes.with_state(()))
        .merge(auth_routes.with_state(()))
        .fallback(move |req: axum::extract::Request| {
            let svc = static_assets.clone();
            async move { svc.static_fallback(req).await }
        })
        .layer(TraceLayer::new_for_http())
        .with_state(());

    // CORS:默认不加层(仅同源);仅当 CORS_ALLOWED_ORIGINS 设置了白名单时放行。
    if !config.cors_allowed_origins.is_empty() {
        let origins: Vec<axum::http::HeaderValue> = config
            .cors_allowed_origins
            .iter()
            .map(|o| {
                o.parse()
                    .unwrap_or_else(|_| panic!("CORS_ALLOWED_ORIGINS 中 {:?} 不是合法的 Origin", o))
            })
            .collect();
        app = app.layer(
            CorsLayer::new()
                .allow_origin(origins)
                .allow_methods(Any)
                .allow_headers(Any),
        );
        info!("CORS 白名单已启用: {:?}", config.cors_allowed_origins);
    }

    let listener = tokio::net::TcpListener::bind(config.host)
        .await
        .expect("Failed to bind address");

    info!("Server listening on {}", config.host);
    // 路径别名(/x、/v1/v1/x → /v1/x)必须在路由匹配**之前**改写 URI。axum 的
    // `Router::layer` 是逐路由包装,匹配之后才运行,做不到;按 axum 文档的做法
    // 用 ServiceBuilder 把中间件套在整个 Router 外面,再包成 make service
    // (保留 ConnectInfo)。访问日志在 Router 内侧的 TraceLayer,别名请求记录
    // 的是改写后的规范路径(原始路径见 debug 日志 "Relay path alias")。
    let svc = tower::ServiceBuilder::new()
        .layer(middleware::from_fn(relay::relay_path_aliases))
        .service(app);
    axum::serve(
        listener,
        svc.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(shutdown_token))
    .await
    .expect("Server failed");

    // HTTP 排空后关闭连接池:在途事务跑完、连接归还即关;不依赖 Drop。
    store.shutdown();
}

/// Resolve when a shutdown signal arrives: Ctrl-C (SIGINT) or SIGTERM (the
/// default from systemd/docker). Whichever comes first wins.
async fn shutdown_signal(shutdown: tokio_util::sync::CancellationToken) {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                tracing::error!("Failed to install SIGTERM handler: {}", e);
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => info!("Shutdown signal (SIGINT) received — draining open connections"),
        _ = terminate => info!("Shutdown signal (SIGTERM) received — draining open connections"),
    }

    // 先取消在途流:流式生成器收到取消后走正常收尾(已捕获 usage 照常
    // 记账),通常秒级完成;30s 上限只是兜底,正常用不到。
    shutdown.cancel();

    // 排空连接最多等 30s,超时强制退出,避免进程被挂起的长连接拖住。
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        tracing::error!("Graceful shutdown timed out after 30s — forcing exit");
        std::process::exit(1);
    });
}

async fn health_check() -> impl IntoResponse {
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "timestamp": chrono::Utc::now().to_rfc3339()
    }))
}

// ============================================================================
// 过渡期端口适配器(aikun-store 就位后整体收编,plan 步骤 8)
// ============================================================================

/// 管理接口可能返回短期授权凭证或敏感配置，禁止代理与浏览器缓存。
async fn no_store_admin_response(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

/// User tag 中间件:auth_middleware 已验证并把 `crate::auth::Claims` 放进
/// request extensions;此处映射为 `aikun_admin::user::UserAuth` 塞回
/// extensions(生成 trait 方法拿不到请求上下文,这是 claims 进入 impl 的
/// 通道,见 crates/aikun-admin/src/user.rs 文件头的装配契约)。
async fn claims_to_user_auth(
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if let Some(c) = req.extensions().get::<crate::auth::Claims>().cloned() {
        req.extensions_mut().insert(aikun_admin::user::UserAuth {
            user_id: c.sub,
            username: c.username,
            role: c.role,
        });
    }
    next.run(req).await
}

// ---------- Auth tag 适配器(PostgreSQL) ----------

/// aikun-admin 的登录端口由身份域实现;哈希/签发复用二进制
/// crate::auth(aikun-store 的 password 模块)。时间出参统一 RFC3339
/// (aikun-admin 的 parse_db_time 助手)。
struct PgAuthStore {
    store: Arc<AppStore>,
    config: Arc<AppConfig>,
}

#[async_trait::async_trait]
impl aikun_admin::auth::AuthStore for PgAuthStore {
    /// 查询错误与"用户不存在"一律 Ok(None)(旧实现 `.ok()` 语义,统一
    /// 401 防枚举)。
    async fn find_login_user(
        &self,
        username: &str,
    ) -> Result<Option<aikun_admin::auth::LoginUserRecord>, ()> {
        Ok(self
            .store
            .identity
            .find_login_user(username)
            .await
            .ok()
            .flatten()
            .map(|u| aikun_admin::auth::LoginUserRecord {
                id: u.id,
                username: u.username,
                password_hash: u.password_hash,
                display_name: u.display_name,
                role: u.role,
                is_active: u.is_active,
                created_at: u.created_at.to_rfc3339(),
                updated_at: u.updated_at.to_rfc3339(),
                token_version: u.token_version,
            }))
    }

    async fn verify_password(&self, password: &str, hash: &str) -> bool {
        // Argon2 CPU 密集:派发 blocking 线程池(语义同旧)。
        let (password, hash) = (password.to_string(), hash.to_string());
        tokio::task::spawn_blocking(move || {
            crate::auth::verify_password(&password, &hash).unwrap_or(false)
        })
        .await
        .unwrap_or(false)
    }

    fn dummy_password_hash(&self) -> &'static str {
        // A valid Argon2 hash used to equalize response timing when the
        // requested username does not exist (prevents account-enumeration
        // via timing)。
        static DUMMY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        DUMMY.get_or_init(|| {
            crate::auth::hash_password("dummy-password").unwrap_or_else(|_| {
                // Valid PHC string for "password"; only used for timing equalization.
                "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHQ$2hV3t0s4rVdXKZ2dKjSZUw".to_string()
            })
        })
    }

    async fn create_token(&self, user: &aikun_admin::auth::LoginUserRecord) -> Result<String, ()> {
        crate::auth::create_token(
            &user.id,
            &user.username,
            &user.role,
            user.token_version,
            &self.config,
        )
        .map_err(|_| ())
    }
}

// ---------- User tag 适配器(PgUserStore;身份域 + 计费域) ----------

use aikun_admin::user as user_port;
use aikun_store::postgres::billing_store as sbilling;
use aikun_store::postgres::identity as sidentity;

struct PgUserStore {
    store: Arc<AppStore>,
}

/// api_keys 行 → 端口记录(models 数组 → JSON 文本)。
fn api_key_record(row: &sidentity::ApiKeyRow) -> user_port::ApiKeyRecord {
    user_port::ApiKeyRecord {
        id: row.id.clone(),
        user_id: row.user_id.clone(),
        key_suffix: row.key_suffix.clone(),
        name: row.name.clone(),
        is_active: row.is_active,
        last_used_at: row.last_used_at.map(|t| t.to_rfc3339()),
        expires_at: row.expires_at.map(|t| t.to_rfc3339()),
        models_json: serde_json::to_string(&row.models).unwrap_or_else(|_| "[]".to_string()),
        rate_limit_rpm: row.rate_limit_rpm,
        quota_daily_tokens: row.quota_daily_tokens,
        max_concurrent: row.max_concurrent,
        created_at: row.created_at.to_rfc3339(),
    }
}

/// 端口日志过滤 → 计费域过滤(success 0/1 → bool;since 原文
/// 宽松解析为 datetime,不可解析忽略该条件)。
fn pg_log_filters(f: &user_port::LogFilters) -> sbilling::LogFilters {
    sbilling::LogFilters {
        user_id: f.user_id.clone(),
        api_key_id: f.api_key_id.clone(),
        provider_id: f.provider_id.clone(),
        model: f.model.clone(),
        success: f.success.map(|s| s == 1),
        since: f.since.as_deref().and_then(crate::auth::parse_expiry),
        until: None,
        q: f.q.clone(),
    }
}

#[async_trait::async_trait]
impl user_port::UserStore for PgUserStore {
    async fn find_user_with_balance(
        &self,
        user_id: &str,
    ) -> Result<Option<user_port::UserBalanceRecord>, ()> {
        Ok(self
            .store
            .identity
            .find_user(user_id)
            .await
            .ok()
            .flatten()
            .map(|u| user_port::UserBalanceRecord {
                id: u.id,
                username: u.username,
                display_name: u.display_name,
                role: u.role,
                is_active: u.is_active,
                created_at: u.created_at.to_rfc3339(),
                updated_at: u.updated_at.to_rfc3339(),
                balance_micro: u.balance_micro,
            }))
    }

    fn generate_api_key_material(&self) -> (String, String, String, String) {
        let id = uuid::Uuid::new_v4().to_string();
        let key = format!("sk-{:x}{:x}", uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let key_hash = crate::auth::hash_api_key(&key);
        // 明文后 4 位(掩码展示;库中不落完整明文)
        let key_suffix: String = key.chars().rev().take(4).collect();
        let key_suffix = key_suffix.chars().rev().collect();
        (id, key, key_hash, key_suffix)
    }

    async fn insert_api_key(
        &self,
        row: &user_port::NewApiKey,
    ) -> Result<user_port::ApiKeyRecord, ()> {
        // 建行(模型清单转原生数组)→ 一次性补齐过期时刻与三项限额
        // (桩契约 NewApiKey 只带核心列,补丁走 update_api_key)。
        let models: Vec<String> = serde_json::from_str(&row.models_json).unwrap_or_default();
        let created = self
            .store
            .identity
            .insert_api_key(sidentity::NewApiKey {
                id: Some(row.id.clone()),
                user_id: row.user_id.clone(),
                key_hash: row.key_hash.clone(),
                key_suffix: row.key_suffix.clone(),
                name: row.name.clone(),
                models,
            })
            .await
            .map_err(|e| tracing::error!("PgUserStore::insert_api_key: {e}"))?;
        let expires = row
            .expires_at
            .as_deref()
            .and_then(crate::auth::parse_expiry);
        let patch = sidentity::ApiKeyPatch {
            expires_at: Some(expires),
            rate_limit_rpm: Some(row.rate_limit_rpm),
            quota_daily_tokens: Some(row.quota_daily_tokens),
            max_concurrent: Some(row.max_concurrent),
            ..Default::default()
        };
        let row = self
            .store
            .identity
            .update_api_key(&created.id, None, patch)
            .await
            .map_err(|e| tracing::error!("PgUserStore::insert_api_key(patch): {e}"))?
            .unwrap_or(created);
        Ok(api_key_record(&row))
    }

    async fn list_api_keys(
        &self,
        target_user_id: &str,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<user_port::ApiKeyRecord>), ()> {
        let (total, rows) = self
            .store
            .identity
            .list_api_keys(target_user_id, limit, offset)
            .await
            .map_err(|_| ())?;
        Ok((total, rows.iter().map(api_key_record).collect()))
    }

    async fn update_api_key(
        &self,
        key_id: &str,
        owner: Option<&str>,
        updates: &user_port::ApiKeyUpdates,
    ) -> Result<Option<user_port::ApiKeyRecord>, ()> {
        let patch = sidentity::ApiKeyPatch {
            name: updates.name.clone(),
            is_active: updates.is_active,
            // Some(None) = 清除(永不过期);Some(Some(s)) = 设置
            //(服务层已校验可解析的未来时刻)。
            expires_at: updates
                .expires_at
                .as_ref()
                .map(|e| e.as_deref().and_then(crate::auth::parse_expiry)),
            models: updates
                .models_json
                .as_ref()
                .map(|j| serde_json::from_str(j).unwrap_or_default()),
            rate_limit_rpm: updates.rate_limit_rpm,
            quota_daily_tokens: updates.quota_daily_tokens,
            max_concurrent: updates.max_concurrent,
        };
        Ok(self
            .store
            .identity
            .update_api_key(key_id, owner, patch)
            .await
            .map_err(|e| tracing::error!("PgUserStore::update_api_key: {e}"))?
            .as_ref()
            .map(api_key_record))
    }

    async fn delete_api_key(&self, key_id: &str, owner: Option<&str>) -> Result<i64, ()> {
        let deleted = self
            .store
            .identity
            .delete_api_key(key_id, owner)
            .await
            .map_err(|e| tracing::error!("PgUserStore::delete_api_key: {e}"))?;
        Ok(i64::from(deleted))
    }

    async fn query_logs(
        &self,
        filters: &user_port::LogFilters,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<user_port::LogRecord>), ()> {
        let (total, rows) = self
            .store
            .billing
            .query_logs(&pg_log_filters(filters), limit, offset)
            .await
            .map_err(|e| tracing::error!("PgUserStore::query_logs: {e}"))?;
        Ok((
            total,
            rows.into_iter()
                .map(|r| user_port::LogRecord {
                    id: r.id,
                    request_id: r.request_id,
                    user_id: r.user_id,
                    api_key_id: r.api_key_id,
                    api_key_name: r.api_key_name,
                    provider_id: r.provider_id,
                    username: r.username,
                    provider_name: r.provider_name,
                    model: r.model,
                    request_type: r.request_type,
                    prompt_tokens: i64::from(r.prompt_tokens),
                    completion_tokens: i64::from(r.completion_tokens),
                    total_tokens: i64::from(r.total_tokens),
                    cached_tokens: i64::from(r.cached_tokens),
                    latency_ms: r.latency_ms,
                    status_code: r.status_code,
                    success: r.success,
                    error_message: r.error_message,
                    cost_micro: r.cost_micro,
                    created_at: r.created_at.to_rfc3339(),
                })
                .collect(),
        ))
    }

    async fn query_log_stats(
        &self,
        filters: &user_port::LogFilters,
    ) -> Result<user_port::LogStatsRaw, ()> {
        self.store
            .billing
            .log_stats(&pg_log_filters(filters))
            .await
            .map(|s| user_port::LogStatsRaw {
                total_requests: s.total_requests,
                total_tokens: s.total_tokens,
                avg_latency_ms: s.avg_latency_ms,
                success_rate_pct: s.success_rate_pct,
                total_cost_micro: s.total_cost_micro,
            })
            .map_err(|e| {
                tracing::error!("PgUserStore::query_log_stats: {e}");
            })
    }

    async fn wallet_snapshot(
        &self,
        user_id: &str,
        since_date: &str,
    ) -> Result<user_port::WalletSnapshot, ()> {
        let balance_micro = self
            .store
            .identity
            .find_user(user_id)
            .await
            .map_err(|_| ())?
            .ok_or(())?
            .balance_micro;
        let series = self
            .store
            .billing
            .wallet_series(user_id, since_date)
            .await
            .map_err(|_| ())?;
        Ok(user_port::WalletSnapshot {
            balance_micro,
            daily: series.daily,
            top_models: series.top_models,
        })
    }

    async fn available_prices(&self) -> Result<Vec<(String, Option<user_port::PriceTriple>)>, ()> {
        // 健康渠道提供的全部模型(拓扑快照,已排序)逐个经价格缓存展开;
        // 未定价三价出 null。
        let models = crate::channel::registry::shared()
            .current(&self.store)
            .await
            .available_models();
        let rules = self.store.billing.price_rules().await.map_err(|_| ())?;
        Ok(models
            .into_iter()
            .map(|m| {
                let price = aikun_store::pricing::find_in_rules(&rules, &m);
                (m, price)
            })
            .collect())
    }

    fn hash_code(&self, code: &str) -> String {
        crate::auth::hash_api_key(code)
    }

    async fn redeem(&self, user_id: &str, code_hash: &str) -> Result<Option<(i64, i64)>, ()> {
        // 红线 2:核销事务原子性在计费域实现(单次 BEGIN…COMMIT)。
        match self.store.billing.redeem_code(user_id, code_hash).await {
            Ok(sbilling::RedeemOutcome::Redeemed {
                amount_micro,
                balance_after_micro,
            }) => Ok(Some((amount_micro, balance_after_micro))),
            Ok(sbilling::RedeemOutcome::Invalid) => Ok(None),
            Err(e) => {
                tracing::error!("PgUserStore::redeem: {e}");
                Err(())
            }
        }
    }
}

// ---------- Admin·Users 适配器(PgAdminUsersStore) ----------

use aikun_admin::admin_users as users_port;
use aikun_store::postgres::identity::UserRow;

struct PgAdminUsersStore {
    store: Arc<AppStore>,
}

fn admin_user_record(u: &UserRow) -> users_port::AdminUserRecord {
    users_port::AdminUserRecord {
        id: u.id.clone(),
        username: u.username.clone(),
        display_name: u.display_name.clone(),
        role: u.role.clone(),
        is_active: u.is_active,
        created_at: u.created_at.to_rfc3339(),
        updated_at: u.updated_at.to_rfc3339(),
        balance_micro: u.balance_micro,
    }
}

/// 是否为唯一活跃 admin(last_admin 409 守卫;旧 SQL 在同一把写锁内
/// 判定,存储侧读-判定两查,窗口内并发的降级/禁用可能同时通过——
/// 管理端 PATCH 已被服务级 patch_lock 串行化,残余竞态仅剩绕过本服务
/// 的直写,语义可接受)。
async fn last_active_admin(store: &AppStore, user_id: &str) -> bool {
    match store.identity.find_user(user_id).await {
        Ok(Some(u)) if u.role == "admin" && u.is_active => matches!(
            store.identity.count_active_admins().await,
            Ok(n) if n <= 1
        ),
        _ => false,
    }
}

#[async_trait::async_trait]
impl users_port::AdminUsersStore for PgAdminUsersStore {
    async fn list_users(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<users_port::AdminUserRecord>, i64), users_port::UsersStoreError> {
        let (total, rows) = self
            .store
            .identity
            .list_users("", limit, offset)
            .await
            .map_err(|_| users_port::UsersStoreError::Unavailable)?;
        Ok((rows.iter().map(admin_user_record).collect(), total))
    }

    async fn find_user(
        &self,
        id: &str,
    ) -> Result<Option<users_port::AdminUserRecord>, users_port::UsersStoreError> {
        Ok(self
            .store
            .identity
            .find_user(id)
            .await
            .map_err(|_| users_port::UsersStoreError::Unavailable)?
            .as_ref()
            .map(admin_user_record))
    }

    async fn insert_user(
        &self,
        user: &users_port::NewUser,
    ) -> Result<users_port::InsertOutcome, users_port::UsersStoreError> {
        match self
            .store
            .identity
            .create_user(sidentity::NewUser {
                id: None,
                username: user.username.clone(),
                password_hash: user.password_hash.clone(),
                display_name: user.display_name.clone(),
                role: user.role.clone(),
            })
            .await
        {
            Ok(u) => Ok(users_port::InsertOutcome::Created(u.id)),
            Err(e) if e.to_string().contains("unique_user_username") => {
                Ok(users_port::InsertOutcome::UsernameExists)
            }
            Err(e) => {
                tracing::error!("PgAdminUsersStore::insert_user: {e}");
                Err(users_port::UsersStoreError::Failed)
            }
        }
    }

    async fn insert_users_batch(
        &self,
        users: &[users_port::PreparedUser],
    ) -> Result<Vec<users_port::BatchInsertItem>, users_port::UsersStoreError> {
        // 逐条插入(单项失败不影响其余,旧相位 2 语义;每条一次往返)。
        let mut out = Vec::with_capacity(users.len());
        for p in users {
            let outcome = match self
                .store
                .identity
                .create_user(sidentity::NewUser {
                    id: None,
                    username: p.username.clone(),
                    password_hash: p.password_hash.clone(),
                    display_name: p.display_name.clone(),
                    role: p.role.clone(),
                })
                .await
            {
                Ok(u) => users_port::BatchInsertItem::Created(u.id),
                Err(e) if e.to_string().contains("unique_user_username") => {
                    users_port::BatchInsertItem::UsernameExists
                }
                Err(e) => {
                    tracing::error!("PgAdminUsersStore::insert_users_batch {}: {e}", p.username);
                    users_port::BatchInsertItem::Failed
                }
            };
            out.push(outcome);
        }
        Ok(out)
    }

    async fn update_user(
        &self,
        id: &str,
        patch: &users_port::UserPatch,
    ) -> Result<users_port::UpdateOutcome, users_port::UsersStoreError> {
        // last_admin 保护:降级或禁用唯一活跃 admin 前置拦截。
        if patch.demotes_or_disables && last_active_admin(&self.store, id).await {
            return Ok(users_port::UpdateOutcome::LastAdmin);
        }
        match self
            .store
            .identity
            .update_user(
                id,
                patch.display_name.clone(),
                patch.role.clone(),
                patch.is_active,
                patch.password_hash.clone(),
            )
            .await
        {
            Ok(Some(u)) => Ok(users_port::UpdateOutcome::Updated(Box::new(
                admin_user_record(&u),
            ))),
            Ok(None) => Ok(users_port::UpdateOutcome::NotFound),
            Err(e) => {
                tracing::error!("PgAdminUsersStore::update_user: {e}");
                Err(users_port::UsersStoreError::Failed)
            }
        }
    }

    async fn disable_user(
        &self,
        id: &str,
    ) -> Result<users_port::DisableOutcome, users_port::UsersStoreError> {
        if last_active_admin(&self.store, id).await {
            return Ok(users_port::DisableOutcome::LastAdmin);
        }
        match self
            .store
            .identity
            .update_user(id, None, None, Some(false), None)
            .await
        {
            Ok(Some(_)) => Ok(users_port::DisableOutcome::Disabled),
            Ok(None) => Ok(users_port::DisableOutcome::NotFound),
            Err(e) => {
                tracing::error!("PgAdminUsersStore::disable_user: {e}");
                Err(users_port::UsersStoreError::Failed)
            }
        }
    }

    async fn hash_password(&self, password: &str) -> Result<String, ()> {
        let password = password.to_string();
        tokio::task::spawn_blocking(move || crate::auth::hash_password(&password))
            .await
            .map_err(|_| ())?
            .map_err(|_| ())
    }

    fn random_password(&self) -> String {
        crate::auth::generate_random_password()
    }
}

// ---------- Admin·Billing 适配器(PgBillingStore) ----------

use aikun_admin::admin_billing as billing_port;

struct PgBillingStore {
    store: Arc<AppStore>,
}

/// 兑换码码字符集:去除易混淆的 0/O/1/I(迁自旧 api/redemption.rs)。
const CODE_CHARSET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// 价格行错误映射:唯一索引冲突 → Constraint(调用方 409/500 code_collision)。
fn price_err(e: aikun_store::StoreError) -> billing_port::BillingStoreError {
    if e.to_string().contains("unique_model_price_model") {
        billing_port::BillingStoreError::Constraint
    } else {
        tracing::error!("PgBillingStore price op failed: {e}");
        billing_port::BillingStoreError::Failed(e.to_string())
    }
}

fn price_record(r: &sbilling::PriceRecordRow) -> billing_port::PriceRecord {
    billing_port::PriceRecord {
        id: r.id.clone(),
        model: r.model.clone(),
        prompt_price: r.prompt_price,
        completion_price: r.completion_price,
        cached_price: r.cached_price,
        created_at: r.created_at.to_rfc3339(),
        updated_at: r.updated_at.to_rfc3339(),
    }
}

#[async_trait::async_trait]
impl billing_port::BillingStore for PgBillingStore {
    async fn prices(
        &self,
        only_used: bool,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<billing_port::PriceRecord>), billing_port::BillingStoreError> {
        let models = if only_used {
            Some(
                self.store
                    .channels
                    .all_channel_models()
                    .await
                    .map_err(price_err)?,
            )
        } else {
            None
        };
        self.store
            .billing
            .list_price_records(models.as_ref(), limit, offset)
            .await
            .map(|(total, rows)| (total, rows.iter().map(price_record).collect()))
            .map_err(price_err)
    }

    async fn insert_price(
        &self,
        model: &str,
        prompt_price: f64,
        completion_price: f64,
        cached_price: Option<f64>,
    ) -> Result<billing_port::PriceRecord, billing_port::BillingStoreError> {
        self.store
            .billing
            .insert_price_record(model, prompt_price, completion_price, cached_price)
            .await
            .map(|r| price_record(&r))
            .map_err(price_err)
    }

    async fn update_price(
        &self,
        id: &str,
        model: Option<&str>,
        prompt_price: Option<f64>,
        completion_price: Option<f64>,
        cached_price: Option<Option<f64>>,
    ) -> Result<Option<billing_port::PriceRecord>, billing_port::BillingStoreError> {
        self.store
            .billing
            .update_price_record(id, model, prompt_price, completion_price, cached_price)
            .await
            .map(|r| r.as_ref().map(price_record))
            .map_err(price_err)
    }

    async fn delete_price(&self, id: &str) -> Result<bool, billing_port::BillingStoreError> {
        self.store
            .billing
            .delete_price_record(id)
            .await
            .map_err(price_err)
    }

    async fn adjust_balance(
        &self,
        user_id: &str,
        amount_micro: i64,
        kind: &str,
        note: &str,
    ) -> Result<Option<i64>, billing_port::BillingStoreError> {
        // 先确认用户存在(端口 None → 404);余额写 + 流水同事务在计费域。
        match self.store.identity.find_user(user_id).await {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(None),
            Err(e) => {
                tracing::error!("PgBillingStore::adjust_balance lookup: {e}");
                return Err(billing_port::BillingStoreError::Failed(e.to_string()));
            }
        }
        self.store
            .billing
            .adjust_balance(user_id, amount_micro, kind, note)
            .await
            .map(Some)
            .map_err(|e| {
                tracing::error!("PgBillingStore::adjust_balance: {e}");
                billing_port::BillingStoreError::Failed(e.to_string())
            })
    }

    async fn list_transactions(
        &self,
        user_id: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<billing_port::TxRecord>), billing_port::BillingStoreError> {
        let (total, rows) = self
            .store
            .billing
            .list_transactions_scoped(user_id, limit, offset)
            .await
            .map_err(|e| billing_port::BillingStoreError::Failed(e.to_string()))?;
        Ok((
            total,
            rows.into_iter()
                .map(|r| billing_port::TxRecord {
                    id: r.id,
                    user_id: r.user_id,
                    username: r.username,
                    amount_micro: r.amount_micro,
                    balance_after_micro: r.balance_after_micro,
                    kind: r.kind,
                    note: r.note,
                    created_at: r.created_at.to_rfc3339(),
                })
                .collect(),
        ))
    }

    async fn list_redemption_codes(
        &self,
        batch: Option<&str>,
        status: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<billing_port::RedemptionCodeRecord>), billing_port::BillingStoreError>
    {
        let (total, rows) = self
            .store
            .billing
            .list_redemption_codes(batch.unwrap_or(""), status, limit, offset)
            .await
            .map_err(|e| billing_port::BillingStoreError::Failed(e.to_string()))?;
        let now = chrono::Utc::now();
        Ok((
            total,
            rows.into_iter()
                .map(|r| {
                    let expired = r.status == "unused" && r.expires_at.is_some_and(|t| t <= now);
                    billing_port::RedemptionCodeRecord {
                        id: r.id,
                        code_suffix: r.code_suffix,
                        amount_micro: r.amount_micro,
                        batch: r.batch,
                        status: r.status,
                        used_by_username: r.used_by,
                        used_at: r.used_at.map(|t| t.to_rfc3339()),
                        expires_at: r.expires_at.map(|t| t.to_rfc3339()),
                        note: r.note,
                        created_at: r.created_at.to_rfc3339(),
                        expired,
                    }
                })
                .collect(),
        ))
    }

    async fn insert_redemption_codes(
        &self,
        rows: &[billing_port::NewRedemptionCode],
    ) -> Result<(), billing_port::BillingStoreError> {
        // expires_at 原文宽松解析(服务层已限定格式);整批一个事务
        //(计费域 create_redemption_codes,中途失败整体回滚)。
        let new: Vec<sbilling::NewRedemptionCode> = rows
            .iter()
            .map(|r| sbilling::NewRedemptionCode {
                code_hash: r.code_hash.clone(),
                code_suffix: r.code_suffix.clone(),
                amount_micro: r.amount_micro,
                batch: r.batch.clone(),
                expires_at: r.expires_at.as_deref().and_then(crate::auth::parse_expiry),
                note: r.note.clone(),
            })
            .collect();
        self.store
            .billing
            .create_redemption_codes(new)
            .await
            .map(|_| ())
            .map_err(|e| {
                if e.to_string().contains("unique_redemption_code_hash") {
                    billing_port::BillingStoreError::Constraint
                } else {
                    tracing::error!("PgBillingStore::insert_redemption_codes: {e}");
                    billing_port::BillingStoreError::Failed(e.to_string())
                }
            })
    }

    async fn disable_redemption_code(
        &self,
        id: &str,
    ) -> Result<billing_port::DisableOutcome, billing_port::BillingStoreError> {
        match self
            .store
            .billing
            .disable_redemption_code(id)
            .await
            .map_err(|e| billing_port::BillingStoreError::Failed(e.to_string()))?
        {
            true => Ok(billing_port::DisableOutcome::Disabled),
            // 影响行数 0:回查存在性区分"非 unused"与"不存在"。
            false => match self
                .store
                .billing
                .get_redemption_code(id)
                .await
                .map_err(|e| billing_port::BillingStoreError::Failed(e.to_string()))?
            {
                Some(_) => Ok(billing_port::DisableOutcome::NotUnused),
                None => Ok(billing_port::DisableOutcome::NotFound),
            },
        }
    }

    fn generate_code(&self) -> String {
        use rand::Rng;
        let mut rng = rand::rng();
        let pick = |rng: &mut rand::rngs::ThreadRng| {
            CODE_CHARSET[rng.random_range(0..CODE_CHARSET.len())] as char
        };
        let seg = |rng: &mut rand::rngs::ThreadRng| (0..4).map(|_| pick(rng)).collect::<String>();
        format!(
            "AK-{}-{}-{}-{}",
            seg(&mut rng),
            seg(&mut rng),
            seg(&mut rng),
            seg(&mut rng)
        )
    }

    fn hash_code(&self, code: &str) -> String {
        crate::auth::hash_api_key(code)
    }
}

// ---------- Admin·Providers 适配器(PgProviderStore + GatewayProbes;
// 渠道域经 aikun-store 的 ChannelStore) ----------

use aikun_admin::admin_providers as providers_port;
use aikun_store::postgres::channels_store as schannels;

struct PgProviderStore {
    store: Arc<AppStore>,
}

struct GatewayProbes {
    store: Arc<AppStore>,
    clients: Arc<Mutex<HashMap<String, reqwest::Client>>>,
    /// 9.2 三类超时取值(连接/首字节),探测路径与请求管线同源。
    config: Arc<AppConfig>,
}

impl GatewayProbes {
    /// 渠道的 BigModel 业务 token(zcode_oauth 解密;手动测试签 PAT 用)。
    async fn bm_token_for_test(&self, provider: &aikun_channels::Provider) -> Option<String> {
        if provider.channel_kind.trim() != aikun_channels::adapters::zcode::KIND {
            return None;
        }
        let enc = self
            .store
            .channels
            .find_zcode_oauth(&provider.id)
            .await
            .ok()??;
        let plain = crate::crypto::decrypt_or_plain(&self.store.cipher, &enc.business_token);
        (!plain.trim().is_empty()).then_some(plain)
    }

    /// OAuth 凭证托管渠道(Grok Build / Kimi Code / MiniMax Code):把行内的 refresh token 换成
    /// access token 的渠道副本(轮换落库);非托管类型原样克隆。传入渠道的
    /// api_key 密文 / 明文都行(先按需解密——凭证管理器要的是明文 refresh token)。
    async fn with_access_token(
        &self,
        provider: &aikun_channels::Provider,
    ) -> Result<aikun_channels::Provider, crate::channel::oauth::CredentialError> {
        let tm = crate::channel::oauth::TokenManager::shared();
        let mut row = provider.clone();
        row.api_key = crate::crypto::decrypt_or_plain(&self.store.cipher, &row.api_key);
        if tm.is_managed(&row) {
            tm.provider_with_token(&self.store, &row, &self.clients)
                .await
        } else {
            Ok(row)
        }
    }

    /// 手动实测的一发探针(非流式;首测与 401 后的重测共用)。
    #[allow(clippy::too_many_arguments)]
    async fn probe_once(
        &self,
        provider: &aikun_channels::Provider,
        protocol: aikun_protocol::Protocol,
        model: &str,
        messages: Vec<Value>,
        max_tokens: u32,
        bm_token: Option<&str>,
    ) -> crate::channel::model_test::ModelProbe {
        crate::channel::model_test::probe_model(
            &self.clients,
            provider,
            protocol,
            model,
            messages,
            max_tokens,
            false,
            self.config.connect_timeout_secs,
            self.config.ttfb_timeout_secs,
            true, // 手动测试允许 off-peak 取号(用户主动验证,值得花限额)
            bm_token,
        )
        .await
    }

    /// 管理面拉模型:OAuth 凭证托管类型的分流。
    /// * key 就是库里的当前值且带 provider_id(编辑态没改 key / 详情窗):按渠道
    ///   换 access token(轮换落库),真打上游目录;
    /// * 其余(新建态粘贴的 refresh token、编辑态新填的 key):**不换发**。换发会
    ///   在渠道落库之前把粘贴的 token 轮换掉——旧值作废、新值被丢弃,随后表单
    ///   仍拿原 token 建渠道,渠道一建好就是死凭证。新建态不预填模型,
    ///   token 端点零调用;建好后在详情窗走带 provider_id 的路径拉真实目录。
    async fn fetch_models_oauth(
        &self,
        probe: providers_port::FetchModelsProbe,
    ) -> Result<Vec<String>, providers_port::FetchModelsError> {
        use crate::channel::oauth::{CredentialError, RELOGIN_HINT, TokenManager, UpstreamError};
        let kind = probe.channel_kind.trim();
        let live = match probe.provider_id.as_deref() {
            Some(pid) if probe.key_from_store => self
                .store
                .channels
                .get_provider(pid)
                .await
                .ok()
                .flatten()
                .filter(|row| TokenManager::shared().is_managed(row)),
            _ => None,
        };
        let Some(row) = live else {
            if kind == aikun_channels::adapters::grok_build::KIND {
                return Ok(crate::channel::grok_build::default_models());
            }
            if kind == aikun_channels::adapters::kimi_code::KIND {
                return Ok(crate::channel::kimi_code::default_models());
            }
            if kind == aikun_channels::adapters::minimax_code::KIND {
                return Ok(crate::channel::minimax_code::fallback_models());
            }
            if kind == aikun_channels::adapters::workbuddy::KIND {
                return Ok(crate::channel::workbuddy::default_models());
            }
            if kind == aikun_channels::adapters::qoder::KIND {
                return Ok(crate::channel::qoder::default_models());
            }
            return Err(providers_port::FetchModelsError::NoModels);
        };
        let token = match self.with_access_token(&row).await {
            Ok(p) => p.api_key,
            Err(CredentialError::Permanent(_)) => {
                return Err(providers_port::FetchModelsError::UpstreamStatus {
                    status: 401,
                    message: format!("{RELOGIN_HINT}(请在渠道详情里重新登录)"),
                });
            }
            Err(CredentialError::Transient(m)) => {
                return Err(providers_port::FetchModelsError::Connect {
                    message: format!("凭证换发暂时失败:{m}"),
                });
            }
        };
        // 客户端按渠道类型选:Kimi Code 一律直连,Grok Build 走渠道代理。
        let client = crate::channel::transport::cached_client_for(
            &self.clients,
            &row,
            "fetch-models",
            15,
            self.config.connect_timeout_secs,
        );
        let map_err = |e: UpstreamError| match e {
            UpstreamError::Transport(m) | UpstreamError::Read(m) => {
                providers_port::FetchModelsError::Connect { message: m }
            }
            UpstreamError::Status(status, message) => {
                providers_port::FetchModelsError::UpstreamStatus { status, message }
            }
        };
        if kind == aikun_channels::adapters::grok_build::KIND {
            return crate::channel::grok_build::fetch_models(&client, &token, &probe.base_url)
                .await
                .map_err(map_err);
        }
        if kind == aikun_channels::adapters::kimi_code::KIND {
            // 地址留空时按渠道行的国内 / 国际判定取默认站;账号接口的根须带 /v1。
            let base = if probe.base_url.trim().is_empty() {
                aikun_channels::adapters::kimi_code::default_base(&row).to_string()
            } else {
                probe.base_url.clone()
            };
            return crate::channel::kimi_code::fetch_models(
                &client,
                &token,
                &crate::channel::kimi_code::api_root(&base),
            )
            .await
            .map_err(map_err);
        }
        if kind == aikun_channels::adapters::minimax_code::KIND {
            // 账号网关的模型目录描述符 → catalog;拉不到时模块内回退官方目录。
            return crate::channel::minimax_code::fetch_models(
                &client,
                &token,
                crate::channel::minimax_code::region_of(&row),
            )
            .await
            .map_err(|m| providers_port::FetchModelsError::Connect { message: m });
        }
        if kind == aikun_channels::adapters::workbuddy::KIND {
            // 地址留空时按配置的 API 根。
            return crate::channel::workbuddy::fetch_models(
                &client,
                &probe.base_url,
                &token,
                &crate::channel::workbuddy::note_uid(&row.note),
            )
            .await
            .map_err(|m| providers_port::FetchModelsError::Connect { message: m });
        }
        if kind == aikun_channels::adapters::qoder::KIND {
            return crate::channel::qoder::fetch_models(&client, &row, &token)
                .await
                .map_err(|m| providers_port::FetchModelsError::Connect { message: m });
        }
        Err(providers_port::FetchModelsError::NoModels)
    }
}

#[async_trait::async_trait]
impl providers_port::ProviderStore for PgProviderStore {
    fn new_provider_id(&self) -> String {
        // 新建记录用 ULID(时间可排序;迁移旧行沿用旧 uuid,设计文档 §三)。
        ulid::Ulid::new().to_string()
    }

    fn encrypt_key(&self, plaintext: &str) -> String {
        self.store.cipher.encrypt(plaintext)
    }

    fn decrypt_key(&self, stored: &str) -> String {
        crate::crypto::decrypt_or_plain(&self.store.cipher, stored)
    }

    fn hash_key(&self, key: &str) -> String {
        crate::auth::hash_api_key(key)
    }

    async fn list_providers(
        &self,
        category: Option<&str>,
        kinds: Option<&[String]>,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<aikun_channels::Provider>, i64), ()> {
        let (total, rows) = self
            .store
            .channels
            .list_providers_by_priority(category, kinds, limit, offset)
            .await
            .map_err(|e| tracing::error!("PgProviderStore::list_providers: {e}"))?;
        Ok((rows, total))
    }

    async fn upsert_proxy_task(
        &self,
        row: aikun_store::postgres::channels_store::ProxyTaskRow,
    ) -> Result<(), ()> {
        self.store
            .channels
            .upsert_proxy_task(row)
            .await
            .map_err(|e| tracing::error!("PgProviderStore::upsert_proxy_task: {e}"))
    }

    async fn list_proxy_tasks(
        &self,
        task_type: Option<&str>,
    ) -> Result<Vec<aikun_store::postgres::channels_store::ProxyTaskRow>, ()> {
        self.store
            .channels
            .list_proxy_tasks(task_type)
            .await
            .map_err(|e| tracing::error!("PgProviderStore::list_proxy_tasks: {e}"))
    }

    async fn create_proxy(
        &self,
        row: aikun_store::postgres::channels_store::NewProxyRow,
    ) -> Result<aikun_store::postgres::channels_store::ProxyRow, ()> {
        self.store
            .channels
            .create_proxy(row)
            .await
            .map_err(|e| tracing::error!("PgProviderStore::create_proxy: {e}"))
    }

    async fn delete_proxy(&self, id: &str) -> Result<bool, ()> {
        self.store
            .channels
            .delete_proxy(id)
            .await
            .map_err(|e| tracing::error!("PgProviderStore::delete_proxy: {e}"))
    }

    async fn update_proxy(
        &self,
        id: &str,
        patch: &aikun_store::postgres::channels_store::ProxyUpdate,
    ) -> Result<Option<aikun_store::postgres::channels_store::ProxyRow>, ()> {
        self.store
            .channels
            .update_proxy(id, patch)
            .await
            .map_err(|e| tracing::error!("PgProviderStore::update_proxy: {e}"))
    }

    async fn list_proxies(
        &self,
    ) -> Result<Vec<aikun_store::postgres::channels_store::ProxyRow>, ()> {
        self.store
            .channels
            .list_proxies()
            .await
            .map_err(|e| tracing::error!("PgProviderStore::list_proxies: {e}"))
    }

    async fn find_provider(&self, id: &str) -> Result<Option<aikun_channels::Provider>, ()> {
        self.store
            .channels
            .get_provider(id)
            .await
            .map_err(|e| tracing::error!("PgProviderStore::find_provider: {e}"))
    }

    async fn read_provider_config(
        &self,
        id: &str,
    ) -> Result<Option<providers_port::ProviderConfig>, ()> {
        Ok(self
            .store
            .channels
            .read_provider_stored(id)
            .await
            .map_err(|e| tracing::error!("PgProviderStore::read_provider_config: {e}"))?
            .map(|c| providers_port::ProviderConfig {
                name: c.name,
                provider_type: c.provider_type,
                openai_base_url: c.openai_base_url,
                anthropic_base_url: c.anthropic_base_url,
                api_key_stored: c.api_key_stored,
                key_hash: c.key_hash,
                models_json: c.models_json,
                priority: c.priority,
                weight: c.weight,
                max_retries: c.max_retries,
                timeout_secs: c.timeout_secs,
                proxy_url: c.proxy_url,
                model_mapping_json: c.model_mapping_json,
                protocols_json: c.protocols_json,
                default_protocol: c.default_protocol,
                note: c.note,
                website_url: c.website_url,
                channel_kind: c.channel_kind,
                balance_url: c.balance_url,
                rate_limit_cooldown_secs: c.rate_limit_cooldown_secs,
                quota_cooldown_secs: c.quota_cooldown_secs,
                daily_token_budget: c.daily_token_budget,
                monthly_token_budget: c.monthly_token_budget,
            }))
    }

    async fn insert_provider(
        &self,
        id: &str,
        config: &providers_port::ProviderConfig,
    ) -> Result<(), ()> {
        // 密文与 key_hash 由服务层算好原样落库(管理面已加密)。
        self.store
            .channels
            .insert_provider_stored(
                id,
                &schannels::StoredProviderConfig {
                    name: config.name.clone(),
                    provider_type: config.provider_type.clone(),
                    openai_base_url: config.openai_base_url.clone(),
                    anthropic_base_url: config.anthropic_base_url.clone(),
                    api_key_stored: config.api_key_stored.clone(),
                    key_hash: config.key_hash.clone(),
                    models_json: config.models_json.clone(),
                    priority: config.priority,
                    weight: config.weight,
                    max_retries: config.max_retries,
                    timeout_secs: config.timeout_secs,
                    proxy_url: config.proxy_url.clone(),
                    model_mapping_json: config.model_mapping_json.clone(),
                    protocols_json: config.protocols_json.clone(),
                    default_protocol: config.default_protocol.clone(),
                    note: config.note.clone(),
                    website_url: config.website_url.clone(),
                    channel_kind: config.channel_kind.clone(),
                    balance_url: config.balance_url.clone(),
                    rate_limit_cooldown_secs: config.rate_limit_cooldown_secs,
                    quota_cooldown_secs: config.quota_cooldown_secs,
                    daily_token_budget: config.daily_token_budget,
                    monthly_token_budget: config.monthly_token_budget,
                },
            )
            .await
            .map(|_| ())
            .map_err(|e| tracing::error!("PgProviderStore::insert_provider: {e}"))
    }

    async fn find_key_owner(&self, key_hash: &str, exclude_id: &str) -> Result<Option<String>, ()> {
        self.store
            .channels
            .find_key_owner(key_hash, exclude_id)
            .await
            .map_err(|e| tracing::error!("PgProviderStore::find_key_owner: {e}"))
    }

    async fn update_provider(
        &self,
        id: &str,
        patch: &providers_port::ProviderPatch,
    ) -> Result<u64, ()> {
        let stored = schannels::StoredProviderPatch {
            name: patch.name.clone(),
            provider_type: patch.provider_type.clone(),
            openai_base_url: patch.openai_base_url.clone(),
            anthropic_base_url: patch.anthropic_base_url.clone(),
            note: patch.note.clone(),
            website_url: patch.website_url.clone(),
            channel_kind: patch.channel_kind.clone(),
            balance_url: patch.balance_url.clone(),
            api_key_stored: patch.api_key_stored.clone(),
            key_hash: patch.key_hash.clone(),
            models_json: patch.models_json.clone(),
            priority: patch.priority,
            weight: patch.weight,
            is_active: patch.is_active,
            max_retries: patch.max_retries,
            timeout_secs: patch.timeout_secs,
            proxy_url: patch.proxy_url.clone(),
            model_mapping_json: patch.model_mapping_json.clone(),
            protocols_json: patch.protocols_json.clone(),
            default_protocol: patch.default_protocol.clone(),
            rate_limit_cooldown_secs: patch.rate_limit_cooldown_secs,
            quota_cooldown_secs: patch.quota_cooldown_secs,
            daily_token_budget: patch.daily_token_budget,
            monthly_token_budget: patch.monthly_token_budget,
            clear_cooldown: patch.clear_cooldown,
            reset_state: patch.reset_state,
        };
        if patch.reset_state {
            crate::channel::capacity::clear(id);
        }
        match self.store.channels.apply_provider_patch(id, stored).await {
            Ok(Some(_)) => Ok(1),
            Ok(None) => Ok(0),
            Err(e) => {
                tracing::error!("PgProviderStore::update_provider: {e}");
                Err(())
            }
        }
    }

    async fn delete_provider(&self, id: &str) -> Result<u64, ()> {
        let deleted = self
            .store
            .channels
            .delete_provider(id)
            .await
            .map_err(|e| tracing::error!("PgProviderStore::delete_provider: {e}"))?;
        if deleted {
            crate::channel::capacity::clear(id);
        }
        Ok(u64::from(deleted))
    }

    async fn update_health(&self, id: &str, status: &str, _checked_at: &str) -> Result<(), ()> {
        // 只写 health_status + last_health_check(实现侧 time::now();
        // 刻意不更新 latency_ms——ping 延迟不代表真实请求延迟)。
        self.store
            .channels
            .record_health_ping(id, status)
            .await
            .map_err(|e| tracing::error!("PgProviderStore::update_health: {e}"))
    }

    async fn record_model_health(
        &self,
        provider_id: &str,
        model: &str,
        ok: bool,
        latency_ms: f64,
        error: Option<&str>,
        queued: bool,
    ) {
        // model_health upsert + 渠道 EMA 记账(与代理转发路径同口径);
        // 尽力而为,失败只留痕。
        let _ = crate::channel::model_test::record_model_health(
            &self.store,
            provider_id,
            model,
            ok,
            latency_ms,
            error,
            queued,
        )
        .await;
    }

    async fn list_model_health(
        &self,
        provider_id: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<providers_port::ModelHealthRow>, i64), ()> {
        let (total, rows) = self
            .store
            .channels
            .list_model_health_scoped(provider_id, limit, offset)
            .await
            .map_err(|e| tracing::error!("PgProviderStore::list_model_health: {e}"))?;
        Ok((
            rows.into_iter()
                .map(|r| providers_port::ModelHealthRow {
                    provider_id: r.provider_id,
                    model: r.model,
                    status: r.status,
                    latency_ms: r.latency_ms,
                    error: r.error,
                    checked_at: r.checked_at.map(|t| t.to_rfc3339()),
                })
                .collect(),
            total,
        ))
    }

    async fn find_provider_credentials(&self, id: &str) -> Result<Option<(String, String)>, ()> {
        // 编辑态回退用:库存 (api_key 原文, proxy_url)。
        Ok(self
            .store
            .channels
            .read_provider_stored(id)
            .await
            .map_err(|e| tracing::error!("PgProviderStore::find_provider_credentials: {e}"))?
            .map(|c| {
                (
                    crate::crypto::decrypt_or_plain(&self.store.cipher, &c.api_key_stored),
                    c.proxy_url,
                )
            }))
    }

    async fn update_zcode_oauth_if_current(
        &self,
        provider_id: &str,
        key_hash: &str,
        note: &str,
        token_enc: &str,
    ) -> Result<bool, ()> {
        self.store
            .channels
            .update_zcode_oauth_if_current(provider_id, key_hash, note, token_enc)
            .await
            .map_err(|e| tracing::error!("保存 ZCode 订阅查询凭证失败: {e}"))
    }

    async fn find_zcode_oauth(
        &self,
        provider_id: &str,
        key_hash: &str,
        note: &str,
    ) -> Result<Option<String>, ()> {
        Ok(self
            .store
            .channels
            .find_zcode_oauth_for_binding(provider_id, key_hash, note)
            .await
            .map_err(|e| tracing::error!("PgProviderStore::find_zcode_oauth: {e}"))?
            .map(|r| r.business_token))
    }

    async fn find_provider_id_by_key_hash(&self, key_hash: &str) -> Result<Option<String>, ()> {
        self.store
            .channels
            .find_provider_id_by_key_hash(key_hash)
            .await
            .map_err(|e| tracing::error!("PgProviderStore::find_provider_id_by_key_hash: {e}"))
    }

    async fn update_zcode_account_if_current(
        &self,
        provider_id: &str,
        key_hash: &str,
        note: &str,
        info_json: &str,
    ) -> Result<bool, ()> {
        let updated = self
            .store
            .channels
            .update_zcode_account_if_current(
                aikun_store::postgres::channels_store::ZcodeAccountRow {
                    provider_id: provider_id.to_string(),
                    info: info_json.to_string(),
                    fetched_at: String::new(),
                },
                key_hash,
                note,
            )
            .await
            .map_err(|e| {
                tracing::error!("PgProviderStore::update_zcode_account_if_current: {e}")
            })?;
        if updated && let Ok(v) = serde_json::from_str::<serde_json::Value>(info_json) {
            crate::channel::capacity::observe_account_info(provider_id, "zcode", &v);
        }
        Ok(updated)
    }

    async fn find_zcode_account(&self, provider_id: &str) -> Result<Option<(String, String)>, ()> {
        Ok(self
            .store
            .channels
            .find_zcode_account(provider_id)
            .await
            .map_err(|e| tracing::error!("PgProviderStore::find_zcode_account: {e}"))?
            .map(|r| (r.info, r.fetched_at)))
    }
}

/// 从单条上游 SSE 事件 data 提取增量文本(口径同
/// channel::model_test 的 extract_delta;私有函数,适配器侧复制)。
fn sse_delta_text(protocol: aikun_protocol::Protocol, data: &str) -> String {
    let v: Value = match serde_json::from_str(data) {
        Ok(v) => v,
        Err(_) => return String::new(),
    };
    match protocol {
        aikun_protocol::Protocol::Anthropic => {
            if v["type"].as_str() == Some("content_block_delta") {
                return v["delta"]["text"].as_str().unwrap_or("").to_string();
            }
            String::new()
        }
        aikun_protocol::Protocol::OpenAi | aikun_protocol::Protocol::Responses => {
            v["choices"][0]["delta"]["content"]
                .as_str()
                .unwrap_or("")
                .to_string()
        }
    }
}

#[async_trait::async_trait]
impl providers_port::ProviderProbes for GatewayProbes {
    async fn check_health(&self, probe: providers_port::HealthProbe) -> (String, f64) {
        let protocol = aikun_protocol::Protocol::parse(&probe.protocol)
            .unwrap_or_else(|| aikun_protocol::Protocol::for_provider_type(&probe.protocol));
        let started = std::time::Instant::now();
        // OAuth 凭证托管渠道:行内 api_key 是 refresh token,先换 access token
        // (轮换落库)。凭证作废直接判 unhealthy(与请求路径「401 立即禁用」
        // 口径一致);换发暂时失败只是这次没探成,判 degraded。
        let (api_key, proxy_url) = match probe.provider_id.as_deref() {
            Some(pid) => match self.store.channels.get_provider(pid).await {
                Ok(Some(row)) if crate::channel::oauth::TokenManager::shared().is_managed(&row) => {
                    match self.with_access_token(&row).await {
                        Ok(p) => (p.api_key, p.proxy_url),
                        Err(crate::channel::oauth::CredentialError::Permanent(_)) => {
                            tracing::warn!("Health check [{}]: OAuth 凭证作废,请重新在线登录", pid);
                            return (
                                "unhealthy".to_string(),
                                started.elapsed().as_millis() as f64,
                            );
                        }
                        Err(crate::channel::oauth::CredentialError::Transient(_)) => {
                            return ("degraded".to_string(), started.elapsed().as_millis() as f64);
                        }
                    }
                }
                _ => (probe.api_key, probe.proxy_url),
            },
            None => (probe.api_key, probe.proxy_url),
        };
        let out = crate::channel::health::check_provider_health(
            &self.clients,
            &probe.base_url,
            &api_key,
            protocol,
            probe.timeout_secs,
            &proxy_url,
            &probe.channel_kind,
            self.config.connect_timeout_secs,
        )
        .await;
        (out.status.to_string(), out.latency_ms)
    }

    async fn fetch_upstream_models(
        &self,
        probe: providers_port::FetchModelsProbe,
    ) -> Result<Vec<String>, providers_port::FetchModelsError> {
        use aikun_protocol::Protocol;
        // URL 与鉴权头由渠道适配器决定(与对话/健康检查同口径)。
        let protocol = match Protocol::parse(&probe.protocol) {
            Some(p) => p,
            None => {
                return Err(providers_port::FetchModelsError::Connect {
                    message: "invalid protocol".to_string(),
                });
            }
        };
        // OAuth 凭证托管类型:api_key 是 refresh token,不能直接当 Bearer;
        // 分流规则见 fetch_models_oauth(新建态不换发,给兜底目录)。
        let kind_for_adapter = if probe.channel_kind.trim().is_empty()
            && probe.base_url.to_lowercase().contains("api.deepseek.com")
        {
            aikun_channels::adapters::deepseek::KIND
        } else {
            probe.channel_kind.trim()
        };
        if aikun_channels::registry()
            .resolve(kind_for_adapter)
            .oauth_managed()
        {
            return self.fetch_models_oauth(probe).await;
        };
        let client = crate::channel::transport::cached_client(
            &self.clients,
            &probe.proxy_url,
            "fetch-models",
            15,
            self.config.connect_timeout_secs,
        );
        let adapter = aikun_channels::registry().resolve(kind_for_adapter);
        let url = adapter.models_url(&probe.base_url, protocol);
        let mut upstream_req = client.get(&url);
        for (k, v) in adapter.auth_headers(&probe.api_key, protocol) {
            upstream_req = upstream_req.header(k, v);
        }
        // 附加头的恒定部分(与对话 / 健康探测同口径;没有渠道行与请求体)。
        for (k, v) in adapter.extra_headers_for(None, protocol, None) {
            upstream_req = upstream_req.header(k, v);
        }
        // zcode 无独立 /models 端点。按官方：client/configs → builtin 配置 → builtinModelIds。
        if probe.channel_kind.trim() == aikun_channels::adapters::zcode::KIND {
            let domestic = probe.base_url.to_lowercase().contains("bigmodel");
            let cfg_url = format!(
                "{}/api/v1/client/configs?app_version=4.0.0&platform=linux-x86_64",
                probe.base_url.trim_end_matches('/')
            );
            let mut cfg_req = client.get(&cfg_url);
            for (k, v) in adapter.auth_headers(&probe.api_key, protocol) {
                cfg_req = cfg_req.header(k, v);
            }
            let cfg_resp = match cfg_req.send().await {
                Ok(r) => r,
                Err(e) => {
                    return Err(providers_port::FetchModelsError::Connect {
                        message: e.without_url().to_string(),
                    });
                }
            };
            if !cfg_resp.status().is_success() {
                return Err(providers_port::FetchModelsError::UpstreamStatus {
                    status: cfg_resp.status().as_u16(),
                    message: "client/configs 失败".into(),
                });
            }
            let cfg: Value = crate::channel::transport::read_json_limited(
                cfg_resp,
                crate::channel::transport::MAX_RESP_BODY,
            )
            .await
            .unwrap_or(Value::Null);
            let Some(url) = cfg["data"]["configs"]["builtin_provider_config_json"].as_str() else {
                return Err(providers_port::FetchModelsError::Connect {
                    message: "configs 无 builtin_provider_config_json".into(),
                });
            };
            let release_resp = match client.get(url).send().await {
                Ok(r) => r,
                Err(e) => {
                    return Err(providers_port::FetchModelsError::Connect {
                        message: e.without_url().to_string(),
                    });
                }
            };
            let release: Value = crate::channel::transport::read_json_limited(
                release_resp,
                crate::channel::transport::MAX_RESP_BODY,
            )
            .await
            .unwrap_or(Value::Null);
            let want = if domestic { "bigmodel-api" } else { "zai-api" };
            let mut models: Vec<String> = Vec::new();
            if let Some(rules) =
                release["config"]["providerConfigRules"]["templateRules"].as_array()
            {
                for rule in rules {
                    if rule["templateId"].as_str() != Some(want) {
                        continue;
                    }
                    if let Some(arr) = rule["config"]["builtinModelIds"].as_array() {
                        for id in arr {
                            if let Some(s) = id.as_str() {
                                let s = s.trim();
                                if !s.is_empty() && !models.iter().any(|m| m == s) {
                                    models.push(s.to_string());
                                }
                            }
                        }
                    }
                }
            }
            return Ok(models);
        }
        // MiniMax Code 是凭证托管类型,上面已分流到 fetch_models_oauth(行内 api_key
        // 是 refresh token,不能直接当 Bearer 打模型目录)。
        let resp = match upstream_req.send().await {
            Ok(r) => r,
            Err(e) => {
                // 只留错误描述:传输层错误对象含完整 URL(可能带敏感路径)。
                return Err(providers_port::FetchModelsError::Connect {
                    message: e.without_url().to_string(),
                });
            }
        };
        let status = resp.status().as_u16();
        // 8MB 响应上限(与对话/直通/实测同口径)。
        let body: Value = match crate::channel::transport::read_json_limited(
            resp,
            crate::channel::transport::MAX_RESP_BODY,
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                return Err(providers_port::FetchModelsError::ReadFailed(e.zh()));
            }
        };
        if status != 200 {
            let message = body["error"]["message"]
                .as_str()
                .unwrap_or("upstream rejected the request")
                .to_string();
            return Err(providers_port::FetchModelsError::UpstreamStatus { status, message });
        }
        // OpenAI 与 Anthropic 均为 {"data":[{"id":...}]}。
        let models: Vec<String> = body["data"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m["id"].as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        if models.is_empty() {
            return Err(providers_port::FetchModelsError::NoModels);
        }
        Ok(models)
    }

    async fn probe_model(
        &self,
        provider: aikun_channels::Provider,
        protocol: String,
        model: String,
        messages: Vec<Value>,
        max_tokens: u32,
    ) -> providers_port::ModelProbeOutcome {
        let protocol = aikun_protocol::Protocol::parse(&protocol)
            .unwrap_or_else(|| aikun_protocol::Protocol::for_provider_type(&protocol));
        // OAuth 凭证托管渠道(Grok Build / Kimi Code):行内 api_key 是 refresh
        // token,先换 access token;换发失败按探针失败回报(凭证作废 → 401,
        // 文案含重新登录),由管理面照常落 model_health。
        let row = provider;
        let provider = match self.with_access_token(&row).await {
            Ok(p) => p,
            Err(e) => {
                return providers_port::ModelProbeOutcome {
                    ok: false,
                    latency_ms: 0.0,
                    status: if e.is_permanent() { 401 } else { 0 },
                    error: Some(e.message().to_string()),
                    snippet: None,
                    response: None,
                };
            }
        };
        let bm_token = self.bm_token_for_test(&provider).await;
        let mut probe = self
            .probe_once(
                &provider,
                protocol,
                &model,
                messages.clone(),
                max_tokens,
                bm_token.as_deref(),
            )
            .await;
        // 托管渠道的 access token 被上游 401 拒绝(提前吊销,本地缓存还没到期):
        // 当场换发一次重测,别让用户对着「401」再点一次。
        let tm = crate::channel::oauth::TokenManager::shared();
        if !probe.ok && probe.status == 401 && tm.is_managed(&row) {
            let mut plain = row.clone();
            plain.api_key = crate::crypto::decrypt_or_plain(&self.store.cipher, &plain.api_key);
            match tm
                .force_refresh(&self.store, &plain, &self.clients, &provider.api_key)
                .await
            {
                Ok(token) => {
                    let mut again = provider.clone();
                    again.api_key = token;
                    probe = self
                        .probe_once(
                            &again,
                            protocol,
                            &model,
                            messages,
                            max_tokens,
                            bm_token.as_deref(),
                        )
                        .await;
                }
                Err(e) => tracing::warn!(
                    "Model test [{}/{}]: 上游 401 后换发 access token 失败:{}",
                    row.name,
                    model,
                    e.message()
                ),
            }
        }
        providers_port::ModelProbeOutcome {
            ok: probe.ok,
            latency_ms: probe.latency_ms,
            status: probe.status,
            error: probe.error,
            snippet: probe.snippet,
            response: probe.response,
        }
    }

    fn probe_model_stream(
        &self,
        provider: aikun_channels::Provider,
        protocol: String,
        model: String,
        messages: Vec<Value>,
        max_tokens: u32,
    ) -> axum::response::sse::Sse<aikun_openapi::openapi::server::errors::ServerEventStream> {
        use aikun_openapi::openapi::server::errors::sse_response;
        use axum::response::sse::Event;
        use futures_util::StreamExt;
        use std::convert::Infallible;

        let protocol = aikun_protocol::Protocol::parse(&protocol)
            .unwrap_or_else(|| aikun_protocol::Protocol::for_provider_type(&protocol));
        let protocol_str = protocol.as_str().to_string();
        let clients = self.clients.clone();
        let store = self.store.clone();
        let config = self.config.clone();
        // 探针请求体(口径同 channel::model_test 的 build_probe_body)。
        let mut body = json!({
            "model": model,
            "max_tokens": max_tokens,
            "messages": messages,
            "stream": true,
        });
        if protocol != aikun_protocol::Protocol::Anthropic {
            body["max_completion_tokens"] = json!(max_tokens);
        }
        // 被测的可能是渠道模型映射里的别名:与非流式实测、对话路径同一口径换成
        // 发往上游的名字(结果仍由调用方记在别名名下)。
        crate::pipeline::apply_model_mapping(&provider, &mut body);

        let stream = async_stream::stream! {
            // 流式探针的 deadline / SSE 缓冲 / 可见文本上限同
            // channel::model_test 的流式分支。
            const STREAM_DEADLINE_SECS: u64 = 120;
            const STREAM_BUF_CAP: usize = 1024 * 1024;
            const STREAM_TEXT_CAP: usize = 64 * 1024;

            let started = std::time::Instant::now();
            let mut latency = 0.0_f64;
            let mut text = String::new();
            let mut events: u32 = 0;
            // Some((status, message)) = 传输失败 / 非 200;None = 流式正常收尾。
            let mut fatal: Option<(u16, String)> = None;
            let mut stream_error: Option<String> = None;

            // OAuth 凭证托管渠道(Grok Build / Kimi Code):行内 api_key 是 refresh
            // token,先换 access token。本函数同步返回 Sse,换发只能写在 stream!
            // 块内;失败直接以 fatal 收尾(凭证作废 → 401,文案含重新登录)。
            let managed = {
                let tm = crate::channel::oauth::TokenManager::shared();
                tm.is_managed(&provider)
            };
            let credential = {
                let tm = crate::channel::oauth::TokenManager::shared();
                if managed {
                    tm.provider_with_token(&store, &provider, &clients)
                        .await
                        .map(Some)
                } else {
                    Ok(None)
                }
            };
            let provider = match credential {
                Ok(p) => p.unwrap_or(provider),
                Err(e) => {
                    latency = started.elapsed().as_millis() as f64;
                    fatal = Some((
                        if e.is_permanent() { 401 } else { 0 },
                        e.message().to_string(),
                    ));
                    provider
                }
            };
            if fatal.is_none() {
                match crate::channel::transport::send_request(
                    &clients,
                    &provider,
                    protocol,
                    body,
                    true,
                    120,
                    config.connect_timeout_secs,
                    config.ttfb_timeout_secs,
                    false, // 诊断辅助不取新号(off-peak 每日限额留给真实流量)
                    None,  // 不签 PAT(同上)
                )
                .await
                {
                    Err(f) => {
                        latency = f.latency_ms;
                        fatal = Some((
                            f.status,
                            f.body["error"]["message"]
                                .as_str()
                                .unwrap_or("upstream request failed")
                                .to_string(),
                        ));
                    }
                    Ok((resp, lat)) => {
                        latency = lat;
                        let status = resp.status().as_u16();
                        if status == 401 && managed {
                            // 流式探针不重放:access token 被上游拒绝就标成已失效
                            // (见 `TokenManager::note_rejected`),下一次实测 / 面板
                            // 刷新取 token 时自动换发。
                            crate::channel::oauth::TokenManager::shared()
                                .note_rejected(&provider.api_key);
                        }
                        if status != 200 {
                            let v = crate::channel::transport::read_json_limited(
                                resp,
                                crate::channel::transport::MAX_RESP_BODY,
                            )
                            .await
                            .unwrap_or_else(|_| json!({}));
                            fatal = Some((
                                status,
                                v["error"]["message"]
                                    .as_str()
                                    .unwrap_or("upstream error")
                                    .to_string(),
                            ));
                        } else {
                            let idle = std::time::Duration::from_secs(
                                provider.timeout_secs.clamp(1, 600) as u64,
                            );
                            let deadline = tokio::time::Instant::now()
                                + std::time::Duration::from_secs(STREAM_DEADLINE_SECS);
                            let mut upstream = std::pin::pin!(resp.bytes_stream());
                            let mut buf: Vec<u8> = Vec::new();
                            loop {
                                let now = tokio::time::Instant::now();
                                if now >= deadline {
                                    stream_error = Some(format!(
                                        "流式响应超过整体 {STREAM_DEADLINE_SECS}s 上限"
                                    ));
                                    break;
                                }
                                let wait = idle.min(deadline - now);
                                let item = match tokio::time::timeout(wait, upstream.next()).await {
                                    Ok(Some(item)) => item,
                                    Ok(None) => break,
                                    Err(_) => {
                                        stream_error = Some(
                                            if tokio::time::Instant::now() >= deadline {
                                                format!(
                                                    "流式响应超过整体 {STREAM_DEADLINE_SECS}s 上限"
                                                )
                                            } else {
                                                format!("流式响应中断：超过 {}s 无数据", wait.as_secs())
                                            },
                                        );
                                        break;
                                    }
                                };
                                match item {
                                    Ok(bytes) => {
                                        buf.extend_from_slice(&bytes);
                                        for ev in aikun_protocol::parse_sse_events(&mut buf) {
                                            events += 1;
                                            let delta = sse_delta_text(protocol, &ev.data);
                                            if delta.is_empty() {
                                                continue;
                                            }
                                            if text.len() < STREAM_TEXT_CAP {
                                                text.push_str(&delta);
                                                if text.len() > STREAM_TEXT_CAP {
                                                    let mut end = STREAM_TEXT_CAP;
                                                    while !text.is_char_boundary(end) {
                                                        end -= 1;
                                                    }
                                                    text.truncate(end);
                                                }
                                            }
                                            // 事件契约:每个上游增量一个 delta 事件,
                                            // data 为 {"text":"..."}。
                                            yield Ok::<Event, Infallible>(
                                                Event::default()
                                                    .event("delta")
                                                    .data(json!({"text": delta}).to_string()),
                                            );
                                        }
                                        if buf.len() > STREAM_BUF_CAP {
                                            stream_error = Some("流式缓冲超过 1MB 上限".to_string());
                                            break;
                                        }
                                    }
                                    Err(e) => {
                                        stream_error = Some(format!("流式传输出错: {e}"));
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }

            let ok = fatal.is_none() && stream_error.is_none() && events > 0;
            let error_msg = fatal
                .as_ref()
                .map(|(_, m)| m.clone())
                .or(stream_error.clone());
            let mut result = json!({
                "ok": ok,
                "latency_ms": latency,
                "protocol": protocol_str,
                "stream": true,
            });
            let snippet: String = text.chars().take(120).collect();
            if !snippet.is_empty() {
                result["snippet"] = json!(snippet);
            }
            if let Some((status, message)) = &fatal {
                result["status"] = json!(status);
                result["error"] = json!(message);
            } else if let Some(err) = &stream_error {
                result["status"] = json!(0);
                result["error"] = json!(err);
            }
            // 末条 result 事件(data 为 ModelTestResult 形状)。
            yield Ok::<Event, Infallible>(
                Event::default().event("result").data(result.to_string()),
            );

            // 流结束落 model_health + EMA 记账(与非流式路径同口径;
            // 尽力而为,失败只留痕)。
            let pid = provider.id.clone();
            let model_for_record = model.clone();
            let err_for_record = error_msg.clone();
            let queued = provider.channel_kind.trim() == aikun_channels::adapters::qoder::KIND
                && crate::channel::qoder::queue_state(&text).is_some();
            let _ = crate::channel::model_test::record_model_health(
                &store,
                &pid,
                &model_for_record,
                ok,
                latency,
                err_for_record.as_deref(),
                queued,
            )
            .await;
        };
        sse_response(stream)
    }
}

// ---------- Admin·Stats 适配器(PgStatsStore) ----------

use aikun_admin::admin_stats as stats_port;

struct PgStatsStore {
    store: Arc<AppStore>,
}

#[async_trait::async_trait]
impl stats_port::StatsStore for PgStatsStore {
    async fn usage_snapshot(&self) -> Result<stats_port::UsageSnapshot, ()> {
        let s = self
            .store
            .billing
            .usage_snapshot()
            .await
            .map_err(|e| tracing::error!("PgStatsStore::usage_snapshot: {e}"))?;
        Ok(stats_port::UsageSnapshot {
            today: s.today,
            week: s.week,
            month: s.month,
            daily: s
                .daily
                .into_iter()
                .map(|d| stats_port::UsageDay {
                    date: d.date,
                    requests: d.requests,
                    tokens: d.tokens,
                    avg_latency_ms: d.avg_latency_ms,
                    success_rate_pct: d.success_rate_pct,
                })
                .collect(),
            top_models: s.top_models,
        })
    }

    async fn usage_overview(
        &self,
    ) -> Result<aikun_openapi::openapi::types::UsageStatsOverview, ()> {
        use aikun_openapi::openapi::types as t;
        use aikun_store::postgres::billing_store::UsageTotalsRaw;
        let o = self
            .store
            .billing
            .usage_overview()
            .await
            .map_err(|e| tracing::error!("PgStatsStore::usage_overview: {e}"))?;
        // 成功率百分数(两位小数);没有请求时 0
        let success_rate = |requests: i64, failures: i64| {
            if requests <= 0 {
                0.0
            } else {
                ((requests - failures) as f64 * 10_000.0 / requests as f64).round() / 100.0
            }
        };
        let ms = |v: Option<f64>| v.map_or(0, |x| x.round() as i64);
        let yuan = |micro: i64| micro as f64 / 1_000_000.0;
        let totals = |x: UsageTotalsRaw| t::UsageTotals {
            requests: x.requests,
            tokens: x.tokens,
            failures: x.failures,
            success_rate: success_rate(x.requests, x.failures),
            avg_latency_ms: ms(x.avg_latency_ms),
            cost: yuan(x.cost_micro),
            prompt_tokens: x.prompt_tokens,
            cached_tokens: x.cached_tokens,
            active_users: x.active_users,
        };
        Ok(t::UsageStatsOverview {
            today: totals(o.today),
            yesterday: totals(o.yesterday),
            day: totals(o.day),
            hourly: o
                .hourly
                .into_iter()
                .map(
                    |(hour, requests, tokens, failures)| t::UsageStatsOverviewHourlyItem {
                        hour: i64::from(hour),
                        requests,
                        tokens,
                        failures,
                    },
                )
                .collect(),
            peak_rpm: o.peak_rpm,
            channels: o
                .channels
                .into_iter()
                .map(
                    |(provider_id, requests, tokens, failures, cost_micro, avg_latency_ms)| {
                        t::UsageStatsOverviewChannelsItem {
                            provider_id,
                            requests,
                            tokens,
                            failures,
                            cost: yuan(cost_micro),
                            avg_latency_ms: ms(avg_latency_ms),
                        }
                    },
                )
                .collect(),
            models: o
                .models
                .into_iter()
                .map(|(model, requests, tokens, cost_micro, cached_tokens)| {
                    t::UsageStatsOverviewModelsItem {
                        model,
                        requests,
                        tokens,
                        cost: yuan(cost_micro),
                        cached_tokens,
                    }
                })
                .collect(),
            errors: o
                .errors
                .into_iter()
                .map(|(status_code, count)| t::UsageStatsOverviewErrorsItem {
                    status_code: i64::from(status_code),
                    count,
                })
                .collect(),
            top_errors: o
                .top_errors
                .into_iter()
                .map(|(message, count)| t::UsageStatsOverviewTopErrorsItem { message, count })
                .collect(),
        })
    }

    async fn global_counts(&self) -> Result<stats_port::GlobalCounts, ()> {
        let stats = self
            .store
            .billing
            .system_stats()
            .await
            .map_err(|e| tracing::error!("PgStatsStore::global_counts: {e}"))?;
        let requests_today = self.store.billing.requests_today().await.unwrap_or(0);
        Ok(stats_port::GlobalCounts {
            api_keys: stats.api_keys,
            users: stats.users,
            providers: stats.providers,
            requests_today,
        })
    }
}

/// MiniMax 账号接口的失败响应:problem 形态(前端 errMsg 取 detail)。纯文本
/// 响应体前端解析不出字段,界面上只会显示 unknown_error,看不到原因。
fn minimax_error(
    status: axum::http::StatusCode,
    code: &str,
    detail: impl Into<String>,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    (
        status,
        axum::Json(serde_json::json!({
            "error": code,
            "code": code,
            "detail": detail.into(),
            "status": status.as_u16(),
            "title": status.canonical_reason().unwrap_or("Error"),
        })),
    )
}

type MinimaxError = (axum::http::StatusCode, axum::Json<serde_json::Value>);

async fn minimax_provider_token(
    state: &AppState,
    id: &str,
) -> Result<
    (
        aikun_channels::Provider,
        String,
        reqwest::Client,
        crate::channel::minimax_code::Region,
    ),
    MinimaxError,
> {
    let p = state
        .store
        .channels
        .get_provider(id)
        .await
        .map_err(|_| {
            minimax_error(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                "读取渠道失败",
            )
        })?
        .ok_or_else(|| {
            minimax_error(axum::http::StatusCode::NOT_FOUND, "not_found", "渠道不存在")
        })?;
    if p.channel_kind.trim() != "minimax-code" {
        return Err(minimax_error(
            axum::http::StatusCode::BAD_REQUEST,
            "invalid_channel_kind",
            "不是 MiniMax Code 渠道",
        ));
    }
    let region = crate::channel::minimax_code::region_of(&p);
    // 渠道行的 api_key 是 refresh token:换成 access token 再打账号接口(过期前
    // 自动续期、轮换落库)。凭证作废回 non-401 的 problem(api() 会把 401 当管理员
    // 会话过期),code 写明原因;换发暂时失败另给一个 code。
    let mut row = p;
    row.api_key = crate::crypto::decrypt_or_plain(&state.store.cipher, &row.api_key);
    let token = crate::channel::oauth::TokenManager::shared()
        .access_token(&state.store, &row, &state.clients)
        .await
        .map_err(|e| match e {
            crate::channel::oauth::CredentialError::Permanent(_) => minimax_error(
                axum::http::StatusCode::BAD_GATEWAY,
                "credentials_revoked",
                crate::channel::oauth::RELOGIN_HINT,
            ),
            crate::channel::oauth::CredentialError::Transient(m) => minimax_error(
                axum::http::StatusCode::BAD_GATEWAY,
                "credentials_refresh_failed",
                format!("凭证换发暂时失败,请稍后重试:{m}"),
            ),
        })?;
    let client = crate::channel::transport::cached_client(
        &state.clients,
        &row.proxy_url,
        "minimax",
        30,
        state.config.connect_timeout_secs,
    );
    Ok((row, token, client, region))
}

async fn minimax_account_info(
    axum::extract::State(state): axum::extract::State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
    method: axum::http::Method,
) -> Result<axum::Json<serde_json::Value>, MinimaxError> {
    // GET = 只读上次落库的结果(零上游调用;没有缓存返回 null);
    // POST = 刷新并落库。详情页打开时若 GET 为空,由前端自动触发一次 POST。
    if method == axum::http::Method::GET {
        return Ok(axum::Json(
            crate::channel::account_info::saved(&state, &id)
                .await
                .unwrap_or(serde_json::Value::Null),
        ));
    }
    let info = refresh_minimax_account_info(&state, &id).await?;
    Ok(axum::Json(info))
}

/// 抓取 MiniMax 账号信息并落库。**不碰渠道的模型清单**(手动刷新与后台自动刷新
/// 一样):清单只在登录时填一次,之后由用户自己增删——删掉的模型不该刷一下就回来;
/// 上游目录只进账号信息缓存,界面据此提醒,要同步走「获取模型」勾选。
async fn refresh_minimax_account_info(
    state: &AppState,
    id: &str,
) -> Result<serde_json::Value, MinimaxError> {
    let (row, token, client, region) = minimax_provider_token(state, id).await?;
    let mut info = crate::channel::minimax_code::account_info(&client, &token, region).await;
    // 账号接口回 401(access token 被上游提前吊销,见 `TokenManager::note_rejected`):
    // 当场换发一次重拉。换发不回来按凭证作废 / 暂时失败处理(同取 token 时);
    // 签到等写操作不重放,只靠上面的标记在下次取 token 时自愈。
    if crate::channel::oauth::TokenManager::shared().is_rejected(&token) {
        match crate::channel::oauth::TokenManager::shared()
            .force_refresh(&state.store, &row, &state.clients, &token)
            .await
        {
            Ok(token) => {
                info = crate::channel::minimax_code::account_info(&client, &token, region).await
            }
            Err(e) => match e {
                crate::channel::oauth::CredentialError::Permanent(_) => {
                    return Err(minimax_error(
                        axum::http::StatusCode::BAD_GATEWAY,
                        "credentials_revoked",
                        crate::channel::oauth::RELOGIN_HINT,
                    ));
                }
                crate::channel::oauth::CredentialError::Transient(m) => {
                    tracing::warn!("minimax 账号信息:access token 被上游拒绝,换发暂时失败:{m}")
                }
            },
        }
    }
    crate::channel::account_info::save(state, id, "minimax-code", &info).await;
    Ok(info)
}

async fn minimax_checkin(
    axum::extract::State(state): axum::extract::State<AppState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<axum::Json<serde_json::Value>, MinimaxError> {
    let (_row, token, client, region) = minimax_provider_token(&state, &id).await?;
    match crate::channel::minimax_code::claim_signin(&client, &token, region).await {
        Ok(v) => Ok(axum::Json(v)),
        Err(e) => Err(minimax_error(
            axum::http::StatusCode::BAD_GATEWAY,
            "minimax_checkin_failed",
            e,
        )),
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct RoutingPref {
    prefer_free_quota: bool,
    /// "soft" | "hard" | "none"；缺省 soft。
    #[serde(default = "default_affinity")]
    affinity_mode: String,
}

fn default_affinity() -> String {
    "soft".into()
}

fn parse_affinity(s: &str) -> crate::channel::selector::AffinityMode {
    match s.trim() {
        "hard" => crate::channel::selector::AffinityMode::Hard,
        "none" => crate::channel::selector::AffinityMode::None,
        _ => crate::channel::selector::AffinityMode::Soft,
    }
}

fn affinity_str(m: crate::channel::selector::AffinityMode) -> &'static str {
    match m {
        crate::channel::selector::AffinityMode::Hard => "hard",
        crate::channel::selector::AffinityMode::None => "none",
        crate::channel::selector::AffinityMode::Soft => "soft",
    }
}

async fn routing_pref_get(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> axum::Json<RoutingPref> {
    let v = state
        .store
        .channels
        .get_setting("routing:prefer_free_quota")
        .await
        .ok()
        .flatten()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let raw = state
        .store
        .channels
        .get_setting("routing:affinity_mode")
        .await
        .ok()
        .flatten()
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_else(|| "soft".into());
    let mode = affinity_str(parse_affinity(&raw)).to_string();
    crate::channel::selector::set_prefer_free_quota(v);
    crate::channel::selector::set_affinity_mode(parse_affinity(&mode));
    axum::Json(RoutingPref {
        prefer_free_quota: v,
        affinity_mode: mode,
    })
}

async fn routing_pref_set(
    axum::extract::State(state): axum::extract::State<AppState>,
    axum::Json(body): axum::Json<RoutingPref>,
) -> Result<axum::Json<RoutingPref>, (axum::http::StatusCode, String)> {
    state
        .store
        .channels
        .set_setting(
            "routing:prefer_free_quota",
            &serde_json::Value::Bool(body.prefer_free_quota),
        )
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    state
        .store
        .channels
        .set_setting(
            "routing:affinity_mode",
            &serde_json::Value::String(body.affinity_mode.clone()),
        )
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    crate::channel::selector::set_prefer_free_quota(body.prefer_free_quota);
    crate::channel::selector::set_affinity_mode(parse_affinity(&body.affinity_mode));
    Ok(axum::Json(body))
}

async fn price_policy_get(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> axum::Json<crate::billing::policy::PricePolicy> {
    let v = state
        .store
        .channels
        .get_setting("billing:price_policy")
        .await
        .ok()
        .flatten();
    let policy = match v {
        Some(v) => serde_json::from_value(v).unwrap_or_default(),
        None => crate::billing::policy::PricePolicy::default(),
    };
    crate::billing::policy::set_cached(policy.clone());
    axum::Json(policy)
}

async fn price_policy_set(
    axum::extract::State(state): axum::extract::State<AppState>,
    axum::Json(body): axum::Json<crate::billing::policy::PricePolicy>,
) -> Result<axum::Json<crate::billing::policy::PricePolicy>, (axum::http::StatusCode, String)> {
    let val = serde_json::to_value(&body).unwrap_or(serde_json::Value::Null);
    state
        .store
        .channels
        .set_setting("billing:price_policy", &val)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    crate::billing::policy::set_cached(body.clone());
    Ok(axum::Json(body))
}

async fn minimax_schedule_get(
    axum::extract::State(state): axum::extract::State<AppState>,
) -> axum::Json<crate::channel::minimax_code::CheckinSchedule> {
    axum::Json(crate::channel::minimax_code::load_schedule(&state.store, &state.config).await)
}

async fn minimax_schedule_set(
    axum::extract::State(state): axum::extract::State<AppState>,
    axum::Json(mut s): axum::Json<crate::channel::minimax_code::CheckinSchedule>,
) -> Result<
    axum::Json<crate::channel::minimax_code::CheckinSchedule>,
    (axum::http::StatusCode, String),
> {
    s.hour = s.hour.min(23);
    s.minute = s.minute.min(59);
    crate::channel::minimax_code::save_schedule(&state.store, &s)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(axum::Json(s))
}

static MINIMAX_FLOWS: std::sync::LazyLock<
    std::sync::Mutex<
        std::collections::HashMap<String, (crate::channel::minimax_code::DeviceFlow, bool)>,
    >,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

async fn minimax_login_init(
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Result<axum::Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let cn = body.get("env").and_then(|v| v.as_str()) != Some("intl");
    let client = reqwest::Client::new();
    let flow = crate::channel::minimax_code::start_device_flow(&client, cn)
        .await
        .map_err(|e| (axum::http::StatusCode::BAD_GATEWAY, e))?;
    let id = uuid::Uuid::new_v4().to_string();
    let uri = flow.verification_uri_complete.clone();
    let code = flow.user_code.clone();
    MINIMAX_FLOWS.lock().unwrap().insert(id.clone(), (flow, cn));
    Ok(axum::Json(serde_json::json!({
        "flow_id": id,
        "authorize_url": uri,
        "user_code": code,
    })))
}

async fn minimax_login_poll(
    axum::extract::State(state): axum::extract::State<AppState>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Result<axum::Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let id = body.get("flow_id").and_then(|v| v.as_str()).unwrap_or("");
    let Some((flow, cn)) = MINIMAX_FLOWS.lock().unwrap().get(id).cloned() else {
        return Err((
            axum::http::StatusCode::NOT_FOUND,
            "登录流不存在或已过期".into(),
        ));
    };
    let client = reqwest::Client::new();
    let token = crate::channel::minimax_code::poll_device_token(&client, cn, &flow)
        .await
        .map_err(|e| (axum::http::StatusCode::BAD_GATEWAY, e))?;
    let Some(tok) = token else {
        return Ok(axum::Json(serde_json::json!({ "status": "pending" })));
    };
    MINIMAX_FLOWS.lock().unwrap().remove(id);
    let access = tok["access_token"].as_str().unwrap_or("").to_string();
    if access.is_empty() {
        return Err((
            axum::http::StatusCode::BAD_GATEWAY,
            "没有 access_token".into(),
        ));
    }
    // 渠道行存 **refresh token**(长期凭证):access token 寿命有限,只存它的渠道
    // 过一阵就失效(2026-12-03 实录)。access token 由凭证管理器在发送前换、
    // 过期前续。上游没给 refresh token 就不建渠道——官方客户端同样把它当成功
    // 的必要条件(parseTokenGrant)。
    let refresh = tok["refresh_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            (
                axum::http::StatusCode::BAD_GATEWAY,
                "上游没有返回 refresh_token,这样接入的凭据会过期;请重新在线登录".into(),
            )
        })?;
    let base = if cn {
        aikun_channels::adapters::minimax_code::CN_BASE
    } else {
        aikun_channels::adapters::minimax_code::INTL_BASE
    };
    let name = format!(
        "minimax-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..6]
    );
    let note = if cn {
        "[国内] MiniMax Code 在线登录"
    } else {
        "国际 MiniMax Code 在线登录"
    };
    let row = aikun_store::postgres::channels_store::NewProvider {
        id: None,
        name,
        provider_type: "anthropic".into(),
        channel_kind: "minimax-code".into(),
        anthropic_base_url: base.into(),
        openai_base_url: base.into(),
        api_key_plain: refresh,
        models_json: "[]".into(),
        model_mapping_json: "{}".into(),
        protocols_json: "[\"anthropic\"]".into(),
        default_protocol: "anthropic".into(),
        priority: 0,
        weight: 1.0,
        max_retries: 3,
        timeout_secs: 120,
        proxy_url: String::new(),
        note: note.into(),
        website_url: "https://agent.minimax.cn".into(),
        balance_url: String::new(),
    };
    let created = state
        .store
        .channels
        .create_provider(row)
        .await
        .map_err(|_| {
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "建渠道失败".into(),
            )
        })?;
    // 刚建好的渠道先尽力拉一次上游目录填上模型清单:直接用设备码流程给的 access
    // token(不换发),失败用兜底目录(与 Grok / Kimi 登录同款)。之后清单由用户自己
    // 增删——刷新账号信息不再改动它。端到端测试经配置把这一步的目标改指模拟服务
    //(见 oauth::login_initial_fetch_base)。
    let region = if cn {
        crate::channel::minimax_code::Region::Cn
    } else {
        crate::channel::minimax_code::Region::En
    };
    let models = crate::channel::minimax_code::fetch_models_from(
        &client,
        &access,
        &crate::channel::oauth::login_initial_fetch_base(region.gateway()),
    )
    .await
    .unwrap_or_else(|_| crate::channel::minimax_code::fallback_models());
    let patch = aikun_store::postgres::channels_store::ProviderPatch {
        models_json: Some(serde_json::to_string(&models).unwrap_or_default()),
        ..Default::default()
    };
    let _ = state
        .store
        .channels
        .update_provider(&created.id, patch)
        .await;
    Ok(axum::Json(serde_json::json!({
        "status": "ready",
        "provider_id": created.id,
        "name": created.name,
    })))
}

/// 按渠道上存的余额地址查询。地址为空 = 不支持。
async fn fetch_balance(
    axum::extract::State(state): axum::extract::State<AppState>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Result<axum::Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let url = body
        .get("balance_url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let api_key = body
        .get("api_key")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let provider_id = body
        .get("provider_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if url.is_empty() {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            "未配置余额地址，不支持查询".into(),
        ));
    }
    // OAuth 凭证托管的渠道(Grok Build / Kimi Code)不查余额:行里的 api_key 是
    // 长期 refresh token,不能当查询密钥发往任意 balance_url(会外泄长期凭证)。
    if let Ok(Some(p)) = state.store.channels.get_provider(provider_id).await
        && crate::channel::oauth::TokenManager::shared().is_managed(&p)
    {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            "OAuth 凭证托管的渠道不支持查余额(额度请看渠道详情的账号信息)".into(),
        ));
    }
    let mut key = api_key;
    if key.is_empty()
        && let Ok(Some(p)) = state.store.channels.get_provider(provider_id).await
    {
        key = crate::crypto::decrypt_or_plain(&state.store.cipher, &p.api_key);
    }
    if key.is_empty() {
        return Err((axum::http::StatusCode::BAD_REQUEST, "缺少 API Key".into()));
    }
    let client = reqwest::Client::new();
    let resp = client
        .get(&url)
        .bearer_auth(&key)
        .send()
        .await
        .map_err(|e| {
            (
                axum::http::StatusCode::BAD_GATEWAY,
                format!("请求失败: {}", e.without_url()),
            )
        })?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err((
            axum::http::StatusCode::BAD_GATEWAY,
            format!("上游返回 {status}: {text}"),
        ));
    }
    let value: serde_json::Value =
        serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text));
    Ok(axum::Json(value))
}

/// `GatewayProbes::fetch_models_oauth` 对 Kimi Code 的分流单测(夹具见
/// `channel::test_support`):新建态不换发、模型留空;编辑态(key 就是库内值)按
/// 渠道换发并真打上游目录,全程直连;编辑态填了新 key 同样不换发。
#[cfg(test)]
mod kimi_fetch_models_tests {
    use super::*;
    use crate::channel::test_support::{
        MockServer, Reply, kimi_row, lock_kimi_host, run_big_stack, seed_row, test_store,
    };
    use serde_json::json;

    /// 测试结束把国内站 OAuth host 还原成默认值。
    struct RestoreHost;

    impl Drop for RestoreHost {
        fn drop(&mut self) {
            channel::kimi_code::init(channel::kimi_code::DEFAULT_CN_OAUTH_HOST.to_string());
        }
    }

    fn probe(
        row: Option<&aikun_channels::Provider>,
        base: &str,
        key_from_store: bool,
    ) -> providers_port::FetchModelsProbe {
        providers_port::FetchModelsProbe {
            base_url: base.into(),
            api_key: String::new(),
            protocol: "anthropic".into(),
            proxy_url: String::new(),
            channel_kind: aikun_channels::adapters::kimi_code::KIND.into(),
            provider_id: row.map(|r| r.id.clone()),
            key_from_store,
        }
    }

    #[test]
    fn kimi_fetch_models_new_state_and_live() {
        // host 锁在外层同步持有:std 守卫跨 await 会让 future 变非 Send。
        let _host = lock_kimi_host();
        run_big_stack(async {
            let upstream = MockServer::start().await;
            channel::kimi_code::init(upstream.base.clone());
            let _restore = RestoreHost;
            upstream.on(
                "/api/oauth/token",
                // 只给 300s:阈值 max(300s, 150s) = 300s,之后每次调用都会重新换发
                vec![
                    Reply::ok(json!({"access_token": "access-1", "expires_in": 300})),
                    Reply::json(400, json!({"error": "invalid_grant"})),
                ],
            );
            upstream.on(
                "/coding/v1/models",
                vec![Reply::ok(
                    json!({"data": [{"id": "k3"}, {"id": "k3.1-pro"}]}),
                )],
            );
            let store = test_store().await;
            let clients = Arc::new(Mutex::new(HashMap::new()));
            let probes = GatewayProbes {
                store: store.clone(),
                clients: clients.clone(),
                config: Arc::new(AppConfig::default()),
            };
            let defaults = channel::kimi_code::default_models();

            // 新建态(没有 provider_id):兜底目录,token 端点零调用
            assert_eq!(
                probes
                    .fetch_models_oauth(probe(None, "", true))
                    .await
                    .ok()
                    .expect("新建态应给兜底目录"),
                defaults
            );
            assert!(upstream.requests().is_empty(), "新建态不换发、不打上游");

            // 编辑态(key 就是库内值):按渠道换发、直连真打上游目录;渠道行里填的
            // 不可达代理被忽略
            let base = format!("{}/coding/v1", upstream.base);
            let row = seed_row(&store, kimi_row("refresh-0", &base, "http://127.0.0.1:9")).await;
            assert_eq!(
                probes
                    .fetch_models_oauth(probe(Some(&row), &base, true))
                    .await
                    .ok()
                    .expect("编辑态应拉到上游目录"),
                vec!["k3".to_string(), "k3.1-pro".to_string()]
            );
            let hits = upstream.requests_to("/coding/v1/models");
            assert_eq!(hits.len(), 1);
            assert_eq!(
                hits[0].header("authorization"),
                Some("Bearer access-1".to_string())
            );
            assert_eq!(hits[0].header("x-msh-platform").as_deref(), Some("aikun"));
            assert_eq!(upstream.requests_to("/api/oauth/token").len(), 1);
            let keys: Vec<String> = clients.lock().unwrap().keys().cloned().collect();
            assert!(keys.iter().all(|k| k.starts_with("no-proxy|")), "{keys:?}");

            // 编辑态填了新 key(key_from_store=false):不换发,仍给兜底目录
            assert_eq!(
                probes
                    .fetch_models_oauth(probe(Some(&row), &base, false))
                    .await
                    .ok()
                    .expect("编辑态填了新 key 也应给兜底目录"),
                defaults
            );
            assert_eq!(upstream.requests_to("/api/oauth/token").len(), 1);
            assert_eq!(upstream.requests_to("/coding/v1/models").len(), 1);

            // 凭证作废:401 形态 + 重新登录提示
            let err = probes
                .fetch_models_oauth(probe(Some(&row), &base, true))
                .await
                .expect_err("凭证作废应报错");
            assert!(matches!(
                err,
                providers_port::FetchModelsError::UpstreamStatus { status: 401, ref message }
                    if message.contains("重新在线登录")
            ));
        });
    }
}
