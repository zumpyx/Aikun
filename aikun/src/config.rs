use std::collections::HashMap;
use std::net::SocketAddr;

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub host: SocketAddr,
    pub jwt_secret: String,
    /// 渠道 key 静态加密密钥;缺省时派生自 jwt_secret(见 crypto.rs)。
    pub encryption_key: Option<String>,
    pub jwt_expires_in: i64, // seconds
    /// PostgreSQL 连接地址:`postgres://用户:口令@主机:5432/库名`。
    /// 未设置则拒绝启动;校验见 `aikun_store::postgres::parse_config`。
    pub database_url: String,
    /// 表所在的 schema(默认 `public`)。
    pub db_schema: String,
    /// 连接池大小(默认 16)。
    pub db_pool_size: usize,
    pub health_check_interval: u64, // seconds
    /// 后台模型实测的间隔(秒):每轮把所有启用渠道的每个模型探一遍。
    pub model_test_interval_secs: u64,
    pub max_retries: u32,
    pub auto_disable_threshold: u32, // consecutive failures before auto-disable
    /// 渠道熔断阈值(9.5):连续计入健康的失败达到该次数 → 冷却期内
    /// 选路优先跳过(进程内,不取代自动禁用;429/客户端 4xx 不计入)。
    pub breaker_failure_threshold: u32,
    /// 渠道熔断冷却时长(秒,9.5);到期恢复可选(半开)。
    pub breaker_cooldown_secs: u64,
    /// 渠道被上游限流(429 rate limit)后的默认冷却时长(秒)。
    /// 渠道可用 rate_limit_cooldown_secs 覆盖;上游 Retry-After 优先。
    pub rate_limit_cooldown_secs: u64,
    /// 渠道额度不足(429/402/403 quota)后的默认冷却时长(秒)。
    /// 渠道可用 quota_cooldown_secs 覆盖;上游 Retry-After 优先。
    pub quota_cooldown_secs: u64,
    /// ZCode 每日自动领取免费额度(签到任务;渠道串行,2s 间隔)。
    pub zcode_auto_claim: bool,
    /// 自动领取时刻(北京时间)，默认 10:00。
    pub zcode_claim_hour: u32,
    pub zcode_claim_minute: u32,
    pub zcode_claim_jitter_secs: u64,
    /// MiniMax Code 每日自动签到，默认开启。
    pub minimax_auto_checkin: bool,
    /// 自动签到时刻(北京时间)，默认 10:00。
    pub minimax_checkin_hour: u32,
    pub minimax_checkin_minute: u32,
    /// 到点后的随机抖动秒数。默认 300(5 分钟内随机开跑)。
    pub minimax_checkin_jitter_secs: u64,
    /// ZCode OAuth 在线登录端点(渠道拆分批次):默认官方
    /// https://zcode.z.ai/api/v1;e2e 用 mock 覆盖。
    pub zcode_oauth_base: String,
    /// ZCode PAT 签发链所在的 BigModel 业务域源站(国内账号的订阅鉴权):默认
    /// 官方 https://bigmodel.cn;端到端测试用它把签发链指到模拟服务。
    pub zcode_bm_origin: String,
    /// Grok Build 的 OAuth issuer(设备码登录与 token 刷新都挂在它下面):
    /// 默认官方 https://auth.x.ai;端到端测试用它指向模拟服务。
    pub grok_oauth_issuer: String,
    /// Kimi Code 国内站的 OAuth host(设备码登录与 token 刷新):默认官方
    /// https://auth.kimi.com;冒烟与端到端测试用它封住外网。
    pub kimi_oauth_host: String,
    /// MiniMax Code 的 OAuth 端点根(设备码登录与 token 刷新):默认空 = 官方
    /// (国内 account.minimax.cn / 国际 account.minimax.io);端到端测试指向模拟服务。
    pub minimax_oauth_origin: String,
    /// 订阅渠道(Grok Build / Kimi Code)在线登录成功后首拉昵称 / 模型目录所打的
    /// API 根:默认空 = 各渠道官方根;端到端测试指向模拟服务封住外网(渠道行
    /// 的地址不受影响,仍是官方根)。
    pub login_initial_fetch_base: String,
    /// WorkBuddy 国内站的 API 根（对话、活动、模型目录、token 刷新）：默认空 = 官方
    /// https://www.workbuddy.cn；端到端测试指向模拟服务。
    pub workbuddy_api_base: String,
    /// WorkBuddy 在线登录的授权服务根：默认空 = 官方 https://copilot.tencent.com。
    pub workbuddy_auth_base: String,
    /// Qoder 国内站的对话网关：默认空 = 官方 https://gateway.qoder.com.cn。
    pub qoder_gateway: String,
    /// Qoder 的 openapi 根（登录、token 刷新、账号、活动）：默认空 = 官方
    /// https://openapi.qoder.com.cn。
    pub qoder_openapi: String,
    /// Qoder 的站点根（授权页链接、Origin / Referer）：默认空 = 官方 https://qoder.com.cn。
    pub qoder_site: String,
    pub request_timeout_secs: u64,
    /// TCP/TLS 连接超时(9.2 三类超时之一;原 15s 硬编码改为可配)。
    pub connect_timeout_secs: u64,
    /// 首字节(响应头)超时(9.2):流式请求等上游响应头的上界。
    pub ttfb_timeout_secs: u64,
    /// 流式 chunk 间空闲超时(9.2)。0 = 沿用渠道级 `timeout_secs`
    /// (回退 `request_timeout_secs`)的旧语义;> 0 为全局覆盖。
    pub idle_timeout_secs: u64,
    pub log_retention_days: u32,
    /// CORS 允许的来源白名单;为空表示不加 CORS 层(仅同源)。
    pub cors_allowed_origins: Vec<String>,
    /// 是否信任 X-Forwarded-For 头(仅在反向代理后开启)。
    pub trust_x_forwarded_for: bool,
    // ---- 响应缓存(见 src/cache)----
    pub cache_mode: CacheMode,
    pub cache_ttl_secs: u64,
    pub cache_max_entries: usize,
    pub cache_max_entry_bytes: usize,
    pub cache_scope: CacheScope,
    pub cache_hit_billing: CacheHitBilling,
}

/// 缓存模式:off(默认,与重构前一致)/ deterministic(仅 temperature == 0)/ always。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheMode {
    Off,
    Deterministic,
    Always,
}

impl CacheMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Deterministic => "deterministic",
            Self::Always => "always",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "" => Some(Self::Off),
            "deterministic" => Some(Self::Deterministic),
            "always" => Some(Self::Always),
            _ => None,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Off,
            1 => Self::Deterministic,
            _ => Self::Always,
        }
    }

    pub fn as_u8(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Deterministic => 1,
            Self::Always => 2,
        }
    }
}

/// 缓存作用域:user(默认,按用户隔离)/ global(全站共享,仅单租户建议)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheScope {
    User,
    Global,
}

/// 命中缓存的计费口径:full(默认,按缓存的用量照常计费)/ free(不扣费,只记日志)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheHitBilling {
    Full,
    Free,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            host: SocketAddr::from(([127, 0, 0, 1], 3000)),
            jwt_secret: "aikun-secret-change-me".to_string(),
            encryption_key: None,
            jwt_expires_in: 86400 * 7, // 7 days
            // load() 在没有显式配置时拒绝启动;这里的占位不会被连上。
            database_url: String::new(),
            db_schema: aikun_store::postgres::DEFAULT_SCHEMA.to_string(),
            db_pool_size: aikun_store::postgres::DEFAULT_POOL_SIZE,
            health_check_interval: 30,
            model_test_interval_secs: 1800,
            max_retries: 3,
            auto_disable_threshold: 5,
            breaker_failure_threshold: 3,
            breaker_cooldown_secs: 30,
            rate_limit_cooldown_secs: 300,
            quota_cooldown_secs: 600,
            zcode_auto_claim: true,
            zcode_claim_hour: crate::channel::activity_schedule::DEFAULT_HOUR,
            zcode_claim_minute: 0,
            zcode_claim_jitter_secs: crate::channel::activity_schedule::DEFAULT_JITTER,
            minimax_auto_checkin: true,
            minimax_checkin_hour: crate::channel::activity_schedule::DEFAULT_HOUR,
            minimax_checkin_minute: 0,
            minimax_checkin_jitter_secs: crate::channel::activity_schedule::DEFAULT_JITTER,
            zcode_oauth_base: "https://zcode.z.ai/api/v1".to_string(),
            zcode_bm_origin: String::new(),
            grok_oauth_issuer: "https://auth.x.ai".to_string(),
            kimi_oauth_host: "https://auth.kimi.com".to_string(),
            minimax_oauth_origin: String::new(),
            login_initial_fetch_base: String::new(),
            workbuddy_api_base: String::new(),
            workbuddy_auth_base: String::new(),
            qoder_gateway: String::new(),
            qoder_openapi: String::new(),
            qoder_site: String::new(),
            request_timeout_secs: 120,
            connect_timeout_secs: 15,
            ttfb_timeout_secs: 60,
            idle_timeout_secs: 0,
            log_retention_days: 30,
            cors_allowed_origins: Vec::new(),
            trust_x_forwarded_for: false,
            cache_mode: CacheMode::Off,
            cache_ttl_secs: 300,
            cache_max_entries: 10_000,
            cache_max_entry_bytes: 1024 * 1024,
            cache_scope: CacheScope::User,
            cache_hit_billing: CacheHitBilling::Full,
        }
    }
}

/// 配置项对照表:(CLI 参数名, 环境变量名, 说明)。
/// 环境变量一律带 AIKUN_ 前缀,避免与其他程序的同名变量混淆。
const SETTINGS: &[(&str, &str, &str)] = &[
    ("host", "AIKUN_HOST", "监听地址(IP:端口)"),
    ("jwt-secret", "AIKUN_JWT_SECRET", "JWT 签名密钥"),
    (
        "encryption-key",
        "AIKUN_ENCRYPTION_KEY",
        "渠道 key 静态加密密钥(缺省派生自 JWT secret)",
    ),
    (
        "jwt-expires-in",
        "AIKUN_JWT_EXPIRES_IN",
        "JWT 有效期(秒,1..=31536000)",
    ),
    (
        "database-url",
        "AIKUN_DATABASE_URL",
        "PostgreSQL 连接地址(必填):postgres://用户:口令@主机:5432/库名",
    ),
    (
        "db-schema",
        "AIKUN_DB_SCHEMA",
        "表所在的 schema(默认 public;小写字母、数字、下划线)",
    ),
    (
        "db-pool-size",
        "AIKUN_DB_POOL_SIZE",
        "数据库连接池大小(≥1,默认 16)",
    ),
    (
        "health-check-interval",
        "AIKUN_HEALTH_CHECK_INTERVAL",
        "健康检查间隔(秒,≥5)",
    ),
    (
        "max-retries",
        "AIKUN_MAX_RETRIES",
        "单请求最大渠道尝试次数(≥1)",
    ),
    (
        "auto-disable-threshold",
        "AIKUN_AUTO_DISABLE_THRESHOLD",
        "连续失败多少次后自动禁用渠道(≥1)",
    ),
    (
        "breaker-failure-threshold",
        "AIKUN_BREAKER_FAILURE_THRESHOLD",
        "渠道熔断阈值(≥1,默认 3):连续失败达此次数后冷却期内选路优先跳过",
    ),
    (
        "breaker-cooldown-secs",
        "AIKUN_BREAKER_COOLDOWN_SECS",
        "渠道熔断冷却时长(秒,≥1,默认 30);到期恢复可选(半开)",
    ),
    (
        "rate-limit-cooldown-secs",
        "AIKUN_RATE_LIMIT_COOLDOWN_SECS",
        "渠道被上游限流后的默认冷却时长(秒,默认 300=5 分钟;渠道可覆盖,Retry-After 优先)",
    ),
    (
        "quota-cooldown-secs",
        "AIKUN_QUOTA_COOLDOWN_SECS",
        "渠道额度不足后的默认冷却时长(秒,默认 600=10 分钟;渠道可覆盖,Retry-After 优先)",
    ),
    (
        "zcode-auto-claim",
        "AIKUN_ZCODE_AUTO_CLAIM",
        "ZCode 每日自动领取免费额度(默认 true;false 关闭签到任务)",
    ),
    (
        "zcode-claim-hour",
        "AIKUN_ZCODE_CLAIM_HOUR",
        "ZCode 自动领取小时，北京时间 0..=23（默认 10）",
    ),
    (
        "zcode-claim-minute",
        "AIKUN_ZCODE_CLAIM_MINUTE",
        "ZCode 自动领取分钟 0..=59（默认 0）",
    ),
    (
        "zcode-claim-jitter-secs",
        "AIKUN_ZCODE_CLAIM_JITTER_SECS",
        "ZCode 自动领取的最大抖动秒数 0..=3600（默认 300）",
    ),
    (
        "minimax-auto-checkin",
        "AIKUN_MINIMAX_AUTO_CHECKIN",
        "MiniMax Code 每日自动签到(默认 true)",
    ),
    (
        "minimax-checkin-hour",
        "AIKUN_MINIMAX_CHECKIN_HOUR",
        "MiniMax 自动签到小时，北京时间 0..=23（默认 10）",
    ),
    (
        "minimax-checkin-minute",
        "AIKUN_MINIMAX_CHECKIN_MINUTE",
        "MiniMax 自动签到分钟 0..=59(默认 0)",
    ),
    (
        "minimax-checkin-jitter-secs",
        "AIKUN_MINIMAX_CHECKIN_JITTER_SECS",
        "到点后随机抖动秒数(默认 300)",
    ),
    (
        "zcode-oauth-base",
        "AIKUN_ZCODE_OAUTH_BASE",
        "ZCode OAuth 在线登录端点(默认 https://zcode.z.ai/api/v1;测试可指 mock)",
    ),
    (
        "zcode-bm-origin",
        "AIKUN_ZCODE_BM_ORIGIN",
        "ZCode PAT 签发链的 BigModel 业务域源站(默认空 = 官方 https://bigmodel.cn;测试可指 mock)",
    ),
    (
        "grok-oauth-issuer",
        "AIKUN_GROK_OAUTH_ISSUER",
        "Grok Build OAuth issuer(默认 https://auth.x.ai;设备码登录与 token 刷新端点;测试可指 mock)",
    ),
    (
        "kimi-oauth-host",
        "AIKUN_KIMI_OAUTH_HOST",
        "Kimi Code 国内站 OAuth host(默认 https://auth.kimi.com;测试可指 mock 封住外网)",
    ),
    (
        "minimax-oauth-origin",
        "AIKUN_MINIMAX_OAUTH_ORIGIN",
        "MiniMax Code OAuth 端点根(默认空 = 官方,按国内 / 国际选;设备码登录与 token 刷新;测试可指 mock)",
    ),
    (
        "login-initial-fetch-base",
        "AIKUN_LOGIN_INITIAL_FETCH_BASE",
        "订阅渠道在线登录成功后首拉昵称 / 模型目录的 API 根(默认空 = 官方根;测试可指 mock 封住外网)",
    ),
    (
        "workbuddy-api-base",
        "AIKUN_WORKBUDDY_API_BASE",
        "WorkBuddy 国内站 API 根(对话、活动、模型目录、token 刷新;默认空 = 官方;测试可指 mock)",
    ),
    (
        "workbuddy-auth-base",
        "AIKUN_WORKBUDDY_AUTH_BASE",
        "WorkBuddy 在线登录的授权服务根(默认空 = 官方;测试可指 mock)",
    ),
    (
        "qoder-gateway",
        "AIKUN_QODER_GATEWAY",
        "Qoder 国内站对话网关(默认空 = 官方;测试可指 mock)",
    ),
    (
        "qoder-openapi",
        "AIKUN_QODER_OPENAPI",
        "Qoder 国内站账号 / 活动 / token 端点根(默认空 = 官方;测试可指 mock)",
    ),
    (
        "qoder-site",
        "AIKUN_QODER_SITE",
        "Qoder 国内站站点根(授权页链接与 Origin / Referer;默认空 = 官方;测试可指 mock)",
    ),
    (
        "request-timeout-secs",
        "AIKUN_REQUEST_TIMEOUT_SECS",
        "单次上游请求超时(秒,≥1)",
    ),
    (
        "connect-timeout-secs",
        "AIKUN_CONNECT_TIMEOUT_SECS",
        "上游 TCP/TLS 连接超时(秒,≥1,默认 15)",
    ),
    (
        "ttfb-timeout-secs",
        "AIKUN_TTFB_TIMEOUT_SECS",
        "流式请求等上游响应头的首字节超时(秒,≥1,默认 60)",
    ),
    (
        "idle-timeout-secs",
        "AIKUN_IDLE_TIMEOUT_SECS",
        "流式 chunk 间空闲超时(秒,0=沿用渠道级 timeout_secs,默认 0)",
    ),
    (
        "log-retention-days",
        "AIKUN_LOG_RETENTION_DAYS",
        "请求日志保留天数(≥1)",
    ),
    (
        "cors-allowed-origins",
        "AIKUN_CORS_ALLOWED_ORIGINS",
        "CORS 允许来源,逗号分隔",
    ),
    (
        "trust-x-forwarded-for",
        "AIKUN_TRUST_X_FORWARDED_FOR",
        "置 1 时信任 X-Forwarded-For(仅限反向代理后)",
    ),
    (
        "cache-mode",
        "AIKUN_CACHE_MODE",
        "响应缓存:off(默认)/ deterministic(仅 temperature=0)/ always",
    ),
    (
        "cache-ttl-secs",
        "AIKUN_CACHE_TTL_SECS",
        "缓存有效期(秒,≥1,默认 300)",
    ),
    (
        "cache-max-entries",
        "AIKUN_CACHE_MAX_ENTRIES",
        "内存缓存最大条目数(≥1,默认 10000)",
    ),
    (
        "cache-max-entry-bytes",
        "AIKUN_CACHE_MAX_ENTRY_BYTES",
        "单条缓存响应大小上限(字节,默认 1048576)",
    ),
    (
        "cache-scope",
        "AIKUN_CACHE_SCOPE",
        "缓存作用域:user(默认,按用户隔离)/ global",
    ),
    (
        "cache-hit-billing",
        "AIKUN_CACHE_HIT_BILLING",
        "命中缓存计费:full(默认,照常计费)/ free",
    ),
];

impl AppConfig {
    /// 加载配置,来源与优先级:AIKUN_* 环境变量 > -- 命令行参数 > 默认值。
    pub fn load() -> Self {
        let args = parse_cli_args();
        // 环境变量优先;未设置时回退到同名 CLI 参数。
        let get = |key: &str, env: &str| -> Option<String> {
            std::env::var(env).ok().or_else(|| args.get(key).cloned())
        };

        let mut config = Self::default();
        if let Some(host) = get("host", "AIKUN_HOST") {
            // 解析失败直接报错退出,不静默回退,避免监听在错误的地址上。
            config.host = host
                .parse()
                .unwrap_or_else(|_| panic!("host {:?} 不是合法的监听地址(应为 IP:端口)", host));
        }
        if let Some(secret) = get("jwt-secret", "AIKUN_JWT_SECRET") {
            config.jwt_secret = secret;
        }
        // 空串视为未设置,回退到 JWT secret 派生(见 crypto.rs)。
        config.encryption_key =
            get("encryption-key", "AIKUN_ENCRYPTION_KEY").filter(|s| !s.is_empty());
        if let Some(val) = get("jwt-expires-in", "AIKUN_JWT_EXPIRES_IN") {
            // 要求 1..=1 年:非正值会签发已过期/永不过期的令牌,
            // 过大值则可能在做加法时溢出。
            config.jwt_expires_in = parse_range(
                &val,
                "jwt-expires-in",
                1,
                86400 * 365,
                config.jwt_expires_in,
            );
        }
        config.database_url = resolve_database_url(
            get("database-url", "AIKUN_DATABASE_URL").as_deref(),
            std::env::var("AIKUN_SURREAL_URL").ok().as_deref(),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        // 启动校验:非法地址直接拒绝启动(与 host 解析同口径,不静默回退
        // ——连错库比拒启更难排查)。报错里只出现去掉口令的地址。
        if let Err(e) = aikun_store::postgres::parse_config(&config.database_url) {
            panic!("{e}");
        }
        if let Some(schema) = get("db-schema", "AIKUN_DB_SCHEMA").filter(|s| !s.trim().is_empty()) {
            config.db_schema = schema.trim().to_string();
        }
        if let Some(val) = get("db-pool-size", "AIKUN_DB_POOL_SIZE") {
            config.db_pool_size = parse_min(&val, "db-pool-size", 1, config.db_pool_size);
        }
        if let Some(val) = get("health-check-interval", "AIKUN_HEALTH_CHECK_INTERVAL") {
            config.health_check_interval = parse_min(
                &val,
                "health-check-interval",
                5,
                config.health_check_interval,
            );
        }
        if let Some(val) = get("model-test-interval-secs", "AIKUN_MODEL_TEST_INTERVAL_SECS") {
            config.model_test_interval_secs = parse_min(
                &val,
                "model-test-interval-secs",
                5,
                config.model_test_interval_secs,
            );
        }
        if let Some(val) = get("max-retries", "AIKUN_MAX_RETRIES") {
            config.max_retries = parse_min(&val, "max-retries", 1, config.max_retries);
        }
        if let Some(val) = get("auto-disable-threshold", "AIKUN_AUTO_DISABLE_THRESHOLD") {
            config.auto_disable_threshold = parse_min(
                &val,
                "auto-disable-threshold",
                1,
                config.auto_disable_threshold,
            );
        }
        if let Some(val) = get(
            "breaker-failure-threshold",
            "AIKUN_BREAKER_FAILURE_THRESHOLD",
        ) {
            config.breaker_failure_threshold = parse_min(
                &val,
                "breaker-failure-threshold",
                1,
                config.breaker_failure_threshold,
            );
        }
        if let Some(val) = get("breaker-cooldown-secs", "AIKUN_BREAKER_COOLDOWN_SECS") {
            config.breaker_cooldown_secs = parse_min(
                &val,
                "breaker-cooldown-secs",
                1,
                config.breaker_cooldown_secs,
            );
        }
        if let Some(val) = get("rate-limit-cooldown-secs", "AIKUN_RATE_LIMIT_COOLDOWN_SECS") {
            config.rate_limit_cooldown_secs = parse_min(
                &val,
                "rate-limit-cooldown-secs",
                1,
                config.rate_limit_cooldown_secs,
            )
            .min(86_400);
        }
        if let Some(val) = get("quota-cooldown-secs", "AIKUN_QUOTA_COOLDOWN_SECS") {
            config.quota_cooldown_secs =
                parse_min(&val, "quota-cooldown-secs", 1, config.quota_cooldown_secs).min(86_400);
        }
        if let Some(val) = get("zcode-auto-claim", "AIKUN_ZCODE_AUTO_CLAIM") {
            config.zcode_auto_claim = matches!(
                val.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            );
        }
        if let Some(val) = get("zcode-claim-hour", "AIKUN_ZCODE_CLAIM_HOUR") {
            let h: u32 = val
                .trim()
                .parse()
                .unwrap_or_else(|_| panic!("zcode-claim-hour 必须是 0..=23 的整数,当前值: {val}"));
            assert!(
                (0..=23).contains(&h),
                "zcode-claim-hour 必须是 0..=23,当前值: {h}"
            );
            config.zcode_claim_hour = h;
        }
        if let Some(val) = get("zcode-claim-minute", "AIKUN_ZCODE_CLAIM_MINUTE") {
            config.zcode_claim_minute = val.trim().parse::<u32>().unwrap_or(0).min(59);
        }
        if let Some(val) = get("zcode-claim-jitter-secs", "AIKUN_ZCODE_CLAIM_JITTER_SECS") {
            config.zcode_claim_jitter_secs = val
                .trim()
                .parse::<u64>()
                .unwrap_or(crate::channel::activity_schedule::DEFAULT_JITTER)
                .min(3600);
        }
        if let Some(val) = get("minimax-auto-checkin", "AIKUN_MINIMAX_AUTO_CHECKIN") {
            config.minimax_auto_checkin = matches!(
                val.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            );
        }
        if let Some(val) = get("minimax-checkin-hour", "AIKUN_MINIMAX_CHECKIN_HOUR") {
            let h: u32 = val
                .trim()
                .parse()
                .unwrap_or(crate::channel::activity_schedule::DEFAULT_HOUR);
            config.minimax_checkin_hour = h.min(23);
        }
        if let Some(val) = get("minimax-checkin-minute", "AIKUN_MINIMAX_CHECKIN_MINUTE") {
            let m: u32 = val.trim().parse().unwrap_or(0);
            config.minimax_checkin_minute = m.min(59);
        }
        if let Some(val) = get(
            "minimax-checkin-jitter-secs",
            "AIKUN_MINIMAX_CHECKIN_JITTER_SECS",
        ) {
            config.minimax_checkin_jitter_secs = val
                .trim()
                .parse::<u64>()
                .unwrap_or(crate::channel::activity_schedule::DEFAULT_JITTER)
                .min(3600);
        }
        if let Some(val) = get("zcode-oauth-base", "AIKUN_ZCODE_OAUTH_BASE") {
            let v = val.trim().trim_end_matches('/');
            if v.is_empty() {
                panic!("zcode-oauth-base 不能为空");
            }
            config.zcode_oauth_base = v.to_string();
        }
        // 空白 = 官方 BigModel 业务域。
        if let Some(val) = get("zcode-bm-origin", "AIKUN_ZCODE_BM_ORIGIN") {
            config.zcode_bm_origin = val.trim().trim_end_matches('/').to_string();
        }
        if let Some(val) = get("grok-oauth-issuer", "AIKUN_GROK_OAUTH_ISSUER") {
            let v = val.trim().trim_end_matches('/');
            if v.is_empty() {
                panic!("grok-oauth-issuer 不能为空");
            }
            config.grok_oauth_issuer = v.to_string();
        }
        if let Some(val) = get("kimi-oauth-host", "AIKUN_KIMI_OAUTH_HOST") {
            let v = val.trim().trim_end_matches('/');
            if v.is_empty() {
                panic!("kimi-oauth-host 不能为空");
            }
            config.kimi_oauth_host = v.to_string();
        }
        // 空白 = 官方端点(按渠道的国内 / 国际判定选)。
        if let Some(val) = get("minimax-oauth-origin", "AIKUN_MINIMAX_OAUTH_ORIGIN") {
            config.minimax_oauth_origin = val.trim().trim_end_matches('/').to_string();
        }
        // 空白 = 未覆盖(各渠道官方根)。
        if let Some(val) = get("login-initial-fetch-base", "AIKUN_LOGIN_INITIAL_FETCH_BASE") {
            config.login_initial_fetch_base = val.trim().trim_end_matches('/').to_string();
        }
        // WorkBuddy / Qoder 国内站的上游根:空白 = 官方。
        if let Some(val) = get("workbuddy-api-base", "AIKUN_WORKBUDDY_API_BASE") {
            config.workbuddy_api_base = val.trim().trim_end_matches('/').to_string();
        }
        if let Some(val) = get("workbuddy-auth-base", "AIKUN_WORKBUDDY_AUTH_BASE") {
            config.workbuddy_auth_base = val.trim().trim_end_matches('/').to_string();
        }
        if let Some(val) = get("qoder-gateway", "AIKUN_QODER_GATEWAY") {
            config.qoder_gateway = val.trim().trim_end_matches('/').to_string();
        }
        if let Some(val) = get("qoder-openapi", "AIKUN_QODER_OPENAPI") {
            config.qoder_openapi = val.trim().trim_end_matches('/').to_string();
        }
        if let Some(val) = get("qoder-site", "AIKUN_QODER_SITE") {
            config.qoder_site = val.trim().trim_end_matches('/').to_string();
        }
        if let Some(val) = get("request-timeout-secs", "AIKUN_REQUEST_TIMEOUT_SECS") {
            config.request_timeout_secs =
                parse_min(&val, "request-timeout-secs", 1, config.request_timeout_secs);
        }
        // 9.2 三类独立超时:连接 / 首字节 / 流式空闲。与 9.9 同口径——
        // 非法值拒绝启动,不静默回退(idle 的 0 是合法哨兵,表示沿用
        // 渠道级 timeout_secs 的旧语义)。
        if let Some(val) = get("connect-timeout-secs", "AIKUN_CONNECT_TIMEOUT_SECS") {
            config.connect_timeout_secs =
                parse_min(&val, "connect-timeout-secs", 1, config.connect_timeout_secs);
        }
        if let Some(val) = get("ttfb-timeout-secs", "AIKUN_TTFB_TIMEOUT_SECS") {
            config.ttfb_timeout_secs =
                parse_min(&val, "ttfb-timeout-secs", 1, config.ttfb_timeout_secs);
        }
        if let Some(val) = get("idle-timeout-secs", "AIKUN_IDLE_TIMEOUT_SECS") {
            config.idle_timeout_secs =
                parse_min(&val, "idle-timeout-secs", 0, config.idle_timeout_secs);
        }
        if let Some(val) = get("log-retention-days", "AIKUN_LOG_RETENTION_DAYS") {
            config.log_retention_days =
                parse_min(&val, "log-retention-days", 1, config.log_retention_days);
        }
        if let Some(val) = get("cors-allowed-origins", "AIKUN_CORS_ALLOWED_ORIGINS") {
            config.cors_allowed_origins = val
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        config.trust_x_forwarded_for =
            get("trust-x-forwarded-for", "AIKUN_TRUST_X_FORWARDED_FOR").as_deref() == Some("1");
        if let Some(val) = get("cache-mode", "AIKUN_CACHE_MODE") {
            // 9.9:非法枚举拒绝启动(此前 warn 后回退 off;部署配错时进程
            // 看似在跑、实际用默认行为,问题拖到第一个请求才暴露)。
            config.cache_mode = match val.trim().to_ascii_lowercase().as_str() {
                "off" | "" => CacheMode::Off,
                "deterministic" => CacheMode::Deterministic,
                "always" => CacheMode::Always,
                other => {
                    panic!("cache-mode={other:?} 非法(可选 off / deterministic / always),拒绝启动");
                }
            };
        }
        if let Some(val) = get("cache-ttl-secs", "AIKUN_CACHE_TTL_SECS") {
            config.cache_ttl_secs = parse_min(&val, "cache-ttl-secs", 1, config.cache_ttl_secs);
        }
        if let Some(val) = get("cache-max-entries", "AIKUN_CACHE_MAX_ENTRIES") {
            config.cache_max_entries =
                parse_min(&val, "cache-max-entries", 1, config.cache_max_entries);
        }
        if let Some(val) = get("cache-max-entry-bytes", "AIKUN_CACHE_MAX_ENTRY_BYTES") {
            config.cache_max_entry_bytes = parse_min(
                &val,
                "cache-max-entry-bytes",
                1,
                config.cache_max_entry_bytes,
            );
        }
        if let Some(val) = get("cache-scope", "AIKUN_CACHE_SCOPE") {
            config.cache_scope = match val.trim().to_ascii_lowercase().as_str() {
                "global" => CacheScope::Global,
                "user" | "" => CacheScope::User,
                other => {
                    panic!("cache-scope={other:?} 非法(可选 user / global),拒绝启动");
                }
            };
        }
        if let Some(val) = get("cache-hit-billing", "AIKUN_CACHE_HIT_BILLING") {
            config.cache_hit_billing = match val.trim().to_ascii_lowercase().as_str() {
                "free" => CacheHitBilling::Free,
                "full" | "" => CacheHitBilling::Full,
                other => {
                    panic!("cache-hit-billing={other:?} 非法(可选 full / free),拒绝启动");
                }
            };
        }
        config
    }
}

const DATABASE_URL_HINT: &str = "postgres://用户:口令@主机:5432/库名";

/// 数据库地址只认 `AIKUN_DATABASE_URL`。还留着旧的 `AIKUN_SURREAL_URL` 时
/// 明说它已废弃,免得以为配置了数据库却起不来。
fn resolve_database_url(
    database_env: Option<&str>,
    legacy_surreal_env: Option<&str>,
) -> Result<String, String> {
    // 空白值视同未设置(环境里留个空行不该让网关起不来)
    fn present(value: Option<&str>) -> Option<&str> {
        value.filter(|v| !v.trim().is_empty())
    }
    if let Some(url) = present(database_env) {
        return Ok(url.trim().to_string());
    }
    if present(legacy_surreal_env).is_some() {
        return Err(format!(
            "AIKUN_SURREAL_URL 已废弃:网关的数据库从 SurrealDB 迁到了 PostgreSQL。\
             请删除它并设置 AIKUN_DATABASE_URL={DATABASE_URL_HINT}"
        ));
    }
    Err(format!(
        "未配置数据库地址。请设置 AIKUN_DATABASE_URL={DATABASE_URL_HINT}"
    ))
}

/// 解析 --key value / --key=value 形式的命令行参数。
/// 未知参数或缺值直接报错退出,防止拼写错误被静默忽略。
fn parse_cli_args() -> HashMap<String, String> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.iter().any(|a| a == "--help" || a == "-h") {
        print_usage();
        std::process::exit(0);
    }
    collect_args(argv.into_iter())
}

fn collect_args<I: Iterator<Item = String>>(it: I) -> HashMap<String, String> {
    let known: HashMap<&str, &str> = SETTINGS.iter().map(|(k, _, _)| (*k, *k)).collect();
    let mut map = HashMap::new();
    let mut it = it.peekable();
    while let Some(arg) = it.next() {
        let stripped = arg.strip_prefix("--").unwrap_or_else(|| {
            eprintln!(
                "无法识别的参数 {:?}(应为 --key value 或 --key=value),--help 查看用法",
                arg
            );
            std::process::exit(2);
        });
        let (key, value) = match stripped.split_once('=') {
            Some((k, v)) => (k.to_string(), v.to_string()),
            None => {
                let v = it.next().unwrap_or_else(|| {
                    eprintln!("参数 --{} 缺少值", stripped);
                    std::process::exit(2);
                });
                (stripped.to_string(), v)
            }
        };
        if !known.contains_key(key.as_str()) {
            eprintln!("未知参数 --{},--help 查看支持的配置项", key);
            std::process::exit(2);
        }
        map.insert(key, value);
    }
    map
}

fn print_usage() {
    eprintln!("Aikun — 轻量 AI 网关\n");
    eprintln!("用法: aikun [--key value | --key=value ...]");
    eprintln!("配置优先级: AIKUN_* 环境变量 > 命令行参数 > 默认值\n");
    eprintln!("{:<26} {:<34} 说明", "参数", "环境变量");
    for (key, env, desc) in SETTINGS {
        eprintln!("--{:<24} {:<34} {}", key, env, desc);
    }
}

/// 解析带下限的数值配置(9.9:非法或低于下限直接 panic 拒绝启动;
/// 2026-11 前是 warn 后回退默认值,属行为变化,已单列 CHANGELOG)。
fn parse_min<T>(raw: &str, name: &str, min: T, default: T) -> T
where
    T: std::str::FromStr + PartialOrd + std::fmt::Display,
{
    match raw.parse::<T>() {
        Ok(v) if v >= min => v,
        _ => {
            panic!("{name}={raw:?} 非法(需 ≥ {min};默认值 {default}),拒绝启动");
        }
    }
}

/// 解析带上下限的数值配置(9.9:越界或非法直接 panic 拒绝启动)。
fn parse_range<T>(raw: &str, name: &str, min: T, max: T, default: T) -> T
where
    T: std::str::FromStr + PartialOrd + std::fmt::Display,
{
    match raw.parse::<T>() {
        Ok(v) if v >= min && v <= max => v,
        _ => {
            panic!("{name}={raw:?} 非法(需在 {min}..={max};默认值 {default}),拒绝启动");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_args_supports_both_forms() {
        let map = collect_args(
            vec![
                "--host".to_string(),
                "0.0.0.0:3001".to_string(),
                "--max-retries=5".to_string(),
            ]
            .into_iter(),
        );
        assert_eq!(map.get("host").map(String::as_str), Some("0.0.0.0:3001"));
        assert_eq!(map.get("max-retries").map(String::as_str), Some("5"));
    }

    /// 9.9:数值配置非法时拒绝(panic)而不是回退默认值。
    #[test]
    fn parse_min_rejects_illegal_values() {
        assert_eq!(parse_min("5", "t", 1u64, 9), 5);
        assert_eq!(
            parse_min("0", "t", 0u64, 9),
            0,
            "0 对 min=0 合法(idle 哨兵)"
        );
        assert!(std::panic::catch_unwind(|| parse_min("abc", "t", 1u64, 9)).is_err());
        assert!(std::panic::catch_unwind(|| parse_min("0", "t", 1u64, 9)).is_err());
        assert!(std::panic::catch_unwind(|| parse_min("-3", "t", 1u64, 9)).is_err());
    }

    #[test]
    fn parse_range_rejects_out_of_range() {
        assert_eq!(parse_range("60", "t", 1u64, 100, 9), 60);
        assert!(std::panic::catch_unwind(|| parse_range("0", "t", 1u64, 100, 9)).is_err());
        assert!(std::panic::catch_unwind(|| parse_range("101", "t", 1u64, 100, 9)).is_err());
    }

    /// 数据库地址只认 AIKUN_DATABASE_URL;旧的 SurrealDB 变量给出改法。
    #[test]
    fn database_url_has_one_name_and_explains_the_legacy_variable() {
        let ok = resolve_database_url(Some(" postgres://u@h/aikun "), None).unwrap();
        assert_eq!(ok, "postgres://u@h/aikun");

        // 新变量已设时,旧变量不再过问
        let both = resolve_database_url(Some("postgres://u@h/aikun"), Some("ws://h:8000"));
        assert_eq!(both, Ok("postgres://u@h/aikun".to_string()));

        let legacy = resolve_database_url(None, Some("ws://h:8000")).unwrap_err();
        assert!(
            legacy.contains("AIKUN_SURREAL_URL") && legacy.contains("AIKUN_DATABASE_URL"),
            "{legacy}"
        );
        // 空白视同未设置
        let missing = resolve_database_url(None, Some("  ")).unwrap_err();
        assert!(missing.contains("未配置"), "{missing}");
        assert!(
            resolve_database_url(None, None)
                .unwrap_err()
                .contains("未配置")
        );
    }

    /// 旧数据库的地址报错里写明改法,且不带出口令。
    #[test]
    fn old_database_addresses_are_rejected_with_a_hint() {
        let surreal =
            aikun_store::postgres::parse_config("ws://h:8000?user=root&pass=s3cret").unwrap_err();
        assert!(surreal.contains("PostgreSQL"), "{surreal}");
        assert!(!surreal.contains("s3cret"), "{surreal}");
        assert!(
            aikun_store::postgres::parse_config("sqlite://aikun.db")
                .unwrap_err()
                .contains("PostgreSQL")
        );
        assert!(aikun_store::postgres::parse_config("postgres://u:p@h/aikun").is_ok());
    }
}
