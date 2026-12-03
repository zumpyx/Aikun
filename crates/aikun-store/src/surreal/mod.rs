//! # SurrealDB 后端:连接管理 + schemafull schema(阶段 S 骨架)
//!
//! 设计与决策全量见 `docs/surreal-migration.md`;本文件是三路并行工人的
//! **共享底座**,由设计工人落地,工人**不得修改本文件**(纪律见设计文档
//! §七)——需要新表/新字段/新索引时在设计文档记待办,由集成批统一改。
//!
//! ## 职责边界
//!
//! * [`Endpoint`]:`AIKUN_SURREAL_URL` / `--surreal-url` 的解析结果
//!   (只接受远程 `ws` / `wss` / `http` / `https`)。
//! * [`SurrealHandle`]:Any 引擎连接(地址字符串在运行期决定引擎:
//!   `ws*` / `http*` → 远程),
//!   命名空间/库约定(默认 `aikun`/`aikun`,URL 参数 `?ns=&db=` 覆盖),
//!   远程登录(`?user=&pass=`:root,不行再按命名空间、数据库用户试)。
//! * [`SCHEMA_SURQL`] + [`ensure_schema`]:schemafull 表集与版本闸门
//!   (替代 SQLite `PRAGMA user_version`,降级运行拒绝启动)。
//!
//! ## 选型钉版(证据链见设计文档 §一)
//!
//! `surrealdb = "4.0.1"`,features = 默认面(protocol-ws + rustls)+ `protocol-http`。
//! 不链接内存库或嵌入式 SurrealKV。
//!
//! ## 纪律:SDK 类型不出本模块的公共能力面
//!
//! 与 SQLite 侧同规(`crate::lib` 文件头):能力 trait(`identity.rs` /
//! `channels_store.rs` / `billing_store.rs`)签名只出现领域类型与
//! `&str` 不透明 ID;`Surreal<Any>` / `RecordId` 等 SDK 类型只在
//! 本模块与各 impl 文件**内部**流转。

pub mod billing_store;
pub mod channels_store;
pub mod identity;

use surrealdb::Surreal;
use surrealdb::engine::any::Any;
use surrealdb::opt::auth::{Database, Namespace, Root};
use surrealdb::types::{ErrorDetails, NotAllowedError};

use crate::StoreError;

/// 降级运行的拒绝错误(ensure_schema 闸门两处共用)。
fn newer_schema_error(v: i64) -> StoreError {
    StoreError::Failed(format!(
        "SurrealDB schema 版本 v{v} 比本程序支持的 v{SUPPORTED_SCHEMA_VERSION} 新,请升级 aikun(禁止降级运行)"
    ))
}

/// 默认命名空间与库名(单二进制部署约定;URL `?ns=&db=` 可覆盖)。
pub const DEFAULT_NAMESPACE: &str = "aikun";
pub const DEFAULT_DATABASE: &str = "aikun";

/// Surreal 侧 schema 版本(语义同 SQLite `SCHEMA_VERSION`,schema.rs:
/// "库版本比本程序新即拒绝启动"的降级闸门)。每次不向后兼容的 schema
/// 变更 +1;写入库的唯一位置是 [`ensure_schema`]。
pub const SUPPORTED_SCHEMA_VERSION: i64 = 1;

// ---------- 端点解析 ----------

/// `AIKUN_SURREAL_URL` 的解析结果。地址字符串同时是 Any 引擎的直接
/// 输入(见 `engine/any` 的 connect),二者由 [`Endpoint::parse`] 保证一致。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    /// Any 引擎可消费的连接地址(ns/db/user/pass 已剥离)。
    pub address: String,
    /// 命名空间(默认 [`DEFAULT_NAMESPACE`])。
    pub ns: String,
    /// 库名(默认 [`DEFAULT_DATABASE`])。
    pub db: String,
    /// 远程登录凭据(`?user=&pass=`)。
    pub auth: Option<(String, String)>,
    /// 引擎类别(日志与校验用)。
    pub kind: EndpointKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointKind {
    /// 远程 WebSocket。
    Ws,
    /// 远程 WebSocket over TLS。
    Wss,
    /// 远程 HTTP。
    Http,
    /// 远程 HTTPS。
    Https,
}

impl Endpoint {
    /// 解析连接端点。合法形式:
    ///
    /// * `ws://host:port` / `wss://host:port` / `http://…` / `https://…`
    /// * 可带 `?ns=<ns>&db=<db>[&user=<u>&pass=<p>]`
    ///
    /// `mem://` 与 `surrealkv://` 已移除。非法 scheme、只给 user 不给 pass
    /// 均为 `Err`;调用方据此拒绝启动,不静默回退。
    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        let (base, query) = match raw.split_once('?') {
            Some((b, q)) => (b, q),
            None => (raw, ""),
        };
        if base.is_empty() {
            return Err("SurrealDB 端点为空".to_string());
        }

        let mut ns = DEFAULT_NAMESPACE.to_string();
        let mut db = DEFAULT_DATABASE.to_string();
        let mut user: Option<String> = None;
        let mut pass: Option<String> = None;
        for pair in query.split('&').filter(|s| !s.is_empty()) {
            let (k, v) = pair
                .split_once('=')
                .ok_or_else(|| format!("SurrealDB 端点 query 参数非法(应为 k=v):{pair:?}"))?;
            match k {
                "ns" => ns = v.to_string(),
                "db" => db = v.to_string(),
                "user" => user = Some(v.to_string()),
                "pass" => pass = Some(v.to_string()),
                "sync" => {
                    return Err(
                        "sync 参数随嵌入式 SurrealKV 一并移除。落盘由远程 SurrealDB 负责。"
                            .to_string(),
                    );
                }
                other => {
                    return Err(format!(
                        "SurrealDB 端点不支持 query 参数 {other:?}(可用:ns/db/user/pass)"
                    ));
                }
            }
        }
        let auth = match (user, pass) {
            (Some(u), Some(p)) => Some((u, p)),
            (None, None) => None,
            _ => {
                return Err("SurrealDB 端点的 user/pass 必须成对出现(只给其一无法登录)".to_string());
            }
        };

        let lower = base.to_ascii_lowercase();
        let (kind, address) = if lower == "memory"
            || lower == "mem://"
            || lower.starts_with("mem://")
        {
            return Err(
                "内存库 mem:// 已移除。数据库只接受 ws://、wss://、http://、https://。".to_string(),
            );
        } else if lower.starts_with("surrealkv://") {
            return Err(
                "嵌入式 surrealkv:// 已移除。数据库只接受 ws://、wss://、http://、https://。"
                    .to_string(),
            );
        } else if lower.starts_with("ws://") {
            (EndpointKind::Ws, base.to_string())
        } else if lower.starts_with("wss://") {
            (EndpointKind::Wss, base.to_string())
        } else if lower.starts_with("http://") {
            (EndpointKind::Http, base.to_string())
        } else if lower.starts_with("https://") {
            (EndpointKind::Https, base.to_string())
        } else {
            return Err(format!(
                "SurrealDB 端点 scheme 非法:{base:?}(只接受 ws:// | wss:// | http:// | https://)"
            ));
        };
        Ok(Self {
            address,
            ns,
            db,
            auth,
            kind,
        })
    }
}

/// 测试夹具。`AIKUN_TEST_DATABASE_URL` 必须是 `ws://` 或 `http://`
/// (也可带 tls 与 `user`/`pass`)。每次调用换一个独立命名空间,避免并行用例串数据。
/// 不要把正在使用的生产库填进去。
pub fn endpoint_for_tests(label: &str) -> Endpoint {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let raw = std::env::var("AIKUN_TEST_DATABASE_URL").unwrap_or_else(|_| {
        panic!(
            "测试需要远程 SurrealDB。设置 AIKUN_TEST_DATABASE_URL=ws://127.0.0.1:8000?user=root&pass=root 。每个用例使用独立命名空间。"
        );
    });
    let base =
        Endpoint::parse(&raw).unwrap_or_else(|e| panic!("AIKUN_TEST_DATABASE_URL 非法: {e}"));
    let slug: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(24)
        .collect();
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    Endpoint {
        ns: format!("t{}{slug}{n}", std::process::id()),
        db: "aikun".into(),
        ..base
    }
}

/// 远程登录。同一条连接上换级:root 认证失败再试命名空间,再试数据库。
async fn signin_remote(db: &Surreal<Any>, endpoint: &Endpoint) -> Result<(), surrealdb::Error> {
    let (username, password) = endpoint
        .auth
        .clone()
        .expect("signin_remote 只在带了 user/pass 时调用");
    let levels: [(&str, SigninLevel); 3] = [
        ("root", SigninLevel::Root),
        ("namespace", SigninLevel::Namespace),
        ("database", SigninLevel::Database),
    ];
    let mut last_auth = None;
    for (name, level) in levels {
        match level.signin(db, endpoint, &username, &password).await {
            Ok(()) => {
                tracing::info!(
                    user = %username,
                    ns = %endpoint.ns,
                    db = %endpoint.db,
                    level = name,
                    "SurrealDB 远程登录成功"
                );
                return Ok(());
            }
            Err(e) if is_auth_failure(&e) => {
                tracing::debug!("SurrealDB {name} 登录未通过,换下一级");
                last_auth = Some(e);
            }
            Err(e) => return Err(e),
        }
    }
    Err(last_auth.expect("三级登录都因认证失败返回"))
}

enum SigninLevel {
    Root,
    Namespace,
    Database,
}

impl SigninLevel {
    async fn signin(
        self,
        db: &Surreal<Any>,
        endpoint: &Endpoint,
        username: &str,
        password: &str,
    ) -> Result<(), surrealdb::Error> {
        match self {
            SigninLevel::Root => {
                db.signin(Root {
                    username: username.to_string(),
                    password: password.to_string(),
                })
                .await?;
            }
            SigninLevel::Namespace => {
                db.signin(Namespace {
                    namespace: endpoint.ns.clone(),
                    username: username.to_string(),
                    password: password.to_string(),
                })
                .await?;
            }
            SigninLevel::Database => {
                db.signin(Database {
                    namespace: endpoint.ns.clone(),
                    database: endpoint.db.clone(),
                    username: username.to_string(),
                    password: password.to_string(),
                })
                .await?;
            }
        }
        Ok(())
    }
}

/// 凭据被拒(用户不存在、密码错、级别不对)。其它错误是连接或协议问题。
fn is_auth_failure(err: &surrealdb::Error) -> bool {
    matches!(
        err.details(),
        ErrorDetails::NotAllowed(Some(NotAllowedError::Auth(_)))
    )
}

// ---------- 连接管理 ----------

/// 进程唯一的 SurrealDB 句柄。`Clone` 廉价(SDK 内部 Arc);三个能力
/// 实现(identity / channels / billing)各持一份克隆,互不共享可变状态。
#[derive(Clone)]
pub struct SurrealHandle {
    db: Surreal<Any>,
    endpoint: Endpoint,
}

impl std::fmt::Debug for SurrealHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SurrealHandle")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

impl SurrealHandle {
    /// 连接端点并完成:引擎握手 → (远程)登录 → 选定 ns/db。
    /// 任何一步失败即返回错误;调用方(启动路径)据此拒绝启动。
    ///
    /// 远程 `user`/`pass` 先按 root 登录。认证失败再用同一套凭据按
    /// 命名空间用户试(范围是 URL 里的 `ns`),仍失败再按数据库用户试
    /// (`ns` + `db`)。网络或协议错误不换级重试。
    pub async fn connect(endpoint: &Endpoint) -> Result<Self, surrealdb::Error> {
        let db: Surreal<Any> = surrealdb::engine::any::connect(&endpoint.address).await?;
        if endpoint.auth.is_some() {
            signin_remote(&db, endpoint).await?;
        }
        db.use_ns(&endpoint.ns).use_db(&endpoint.db).await?;
        Ok(Self {
            db,
            endpoint: endpoint.clone(),
        })
    }

    /// 已选定 ns/db 的 SDK 句柄(impl 文件内部使用;不进能力 trait 签名)。
    pub fn db(&self) -> &Surreal<Any> {
        &self.db
    }

    /// 解析出的端点(日志/校验用)。
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// 显式关闭连接。远程库的落盘由服务端负责;不调用则依赖 Drop,
    /// 进程退出路径上不可靠。关闭后的句柄不可再用。
    pub async fn shutdown(&self) -> Result<(), surrealdb::Error> {
        self.db.shutdown().await
    }

    /// 启动期 schema 工作:版本闸门(降级拒绝)→ 幂等 DDL → 首启写版本。
    ///
    /// 闸门语义与 SQLite 侧 `pool.rs` 的 `SCHEMA_VERSION` 检查一致:
    /// 库内版本 > [`SUPPORTED_SCHEMA_VERSION`] 即拒绝(例如金额口径再变
    /// 后,旧二进制继续跑会读错),只防"比本程序新"的库。版本记录在
    /// `store_meta:schema`(user_version 的替代,阶段 S 验收项)。
    ///
    /// 全新库上 schemafull 模式对未定义表的 SELECT 本身报错,无法先读
    /// 版本——因此首读容错(读错视为"表未建"),DDL 建表后**复核**:
    /// 复核失败才是真错误。已初始化的库(表存在)仍先闸门后 DDL,
    /// 不会对未来版本的库执行任何定义语句。
    pub async fn ensure_schema(&self) -> Result<(), StoreError> {
        // 闸门先行:表已存在且版本更新 → 拒绝,DDL 未动库。
        if let Ok(Some(v)) = self.schema_version().await
            && v > SUPPORTED_SCHEMA_VERSION
        {
            return Err(newer_schema_error(v));
        }

        // DDL 全量幂等执行(IF NOT EXISTS:嵌入式引擎的 DEFINE 对已存在
        // 对象报错——集成批实测二次启动"table already exists"后落的修)。
        // 语句级错误经 check() 带出。
        self.db
            .query(SCHEMA_SURQL)
            .await
            .map_err(|e| StoreError::Failed(e.to_string()))?
            .check()
            .map_err(|e| StoreError::Failed(e.to_string()))?;

        // 复核(此刻表必然存在,错误即真错误),再走一次闸门——
        // 覆盖首读因"表未建"被容错吞掉的未来版本库极端情形。
        let stored = self.schema_version().await?;
        if let Some(v) = stored.filter(|v| *v > SUPPORTED_SCHEMA_VERSION) {
            return Err(newer_schema_error(v));
        }
        if stored.is_none() {
            self.db
                .query("CREATE store_meta:schema SET version = $version, applied_at = time::now()")
                .bind(("version", SUPPORTED_SCHEMA_VERSION))
                .await
                .map_err(|e| StoreError::Failed(e.to_string()))?
                .check()
                .map_err(|e| StoreError::Failed(e.to_string()))?;
        }
        Ok(())
    }

    /// 读 `store_meta:schema.version`;记录不存在返回 None;
    /// 表未定义(全新库)等查询错误原样返回(`ensure_schema` 首读容错)。
    pub(crate) async fn schema_version(&self) -> Result<Option<i64>, StoreError> {
        let mut res = self
            .db
            .query("SELECT version FROM store_meta:schema")
            .await
            .map_err(|e| StoreError::Failed(e.to_string()))?;
        let row: Option<serde_json::Value> =
            res.take(0).map_err(|e| StoreError::Failed(e.to_string()))?;
        Ok(row.and_then(|v| v.get("version").and_then(serde_json::Value::as_i64)))
    }
}

// ---------- schema(schemafull;工人只读不改,变更走集成批) ----------
//
// 设计原则(docs/surreal-migration.md §四):
// * 金额一律 `int` 微元(1 元 = 1e6 微元)——计费红线,类型即文档;
// * 时间一律原生 `datetime` / `option<datetime>`(消灭 SQLite 的混合
//   TEXT 时间戳);
// * 布尔一律 `bool`(替代 INTEGER 0/1);
// * 数组/对象用原生 `array<string>` / `object`(替代 JSON TEXT 列);
// * 关联用 `record<表>` 链接(request_logs 软外键语义保留:dangling
//   链接读侧降级为 none,SurrealDB 无强制 FK,记账热路径不再需要
//   EXISTS 预检——见设计文档 §四.request_log);
// * 复合主键表(usage_daily / api_key_usage_daily / channel_affinity /
//   model_health)用数组 record id(`表:[key, sub]`),UPSERT 直接
//   定位记录,等价 SQLite 的 ON CONFLICT DO UPDATE;user/date 等查询
//   维度另存字段并建索引(数组 id 不做字段展开查询);
// * 表名单数小写(user / api_key / …),对齐 SDK 文档惯例。

/// SurrealDB schemafull DDL(幂等)。字段↔SQLite 列的新旧映射表见
/// `docs/surreal-migration.md` §五——迁移工具按映射搬运,不逐表复制。
pub const SCHEMA_SURQL: &str = r#"
    // ---- 元数据(版本闸门) ----
    DEFINE TABLE IF NOT EXISTS store_meta SCHEMAFULL;
    DEFINE FIELD IF NOT EXISTS version ON TABLE store_meta TYPE int;
    DEFINE FIELD IF NOT EXISTS applied_at ON TABLE store_meta TYPE option<datetime>;

    // ---- 用户(余额:整数微元,红线) ----
    DEFINE TABLE IF NOT EXISTS user SCHEMAFULL;
    DEFINE FIELD IF NOT EXISTS username ON TABLE user TYPE string;
    DEFINE FIELD IF NOT EXISTS password_hash ON TABLE user TYPE string;
    DEFINE FIELD IF NOT EXISTS display_name ON TABLE user TYPE string DEFAULT '';
    DEFINE FIELD IF NOT EXISTS role ON TABLE user TYPE string DEFAULT 'user';
    DEFINE FIELD IF NOT EXISTS is_active ON TABLE user TYPE bool DEFAULT true;
    DEFINE FIELD IF NOT EXISTS token_version ON TABLE user TYPE int DEFAULT 0;
    DEFINE FIELD IF NOT EXISTS balance ON TABLE user TYPE int DEFAULT 0;
    DEFINE FIELD IF NOT EXISTS created_at ON TABLE user TYPE datetime DEFAULT time::now();
    DEFINE FIELD IF NOT EXISTS updated_at ON TABLE user TYPE datetime DEFAULT time::now();
    DEFINE INDEX IF NOT EXISTS unique_user_username ON TABLE user FIELDS username UNIQUE;

    // ---- API key(key = sha256 十六进制;明文仅创建时返回一次) ----
    DEFINE TABLE IF NOT EXISTS api_key SCHEMAFULL;
    DEFINE FIELD IF NOT EXISTS user ON TABLE api_key TYPE record<user>;
    DEFINE FIELD IF NOT EXISTS key ON TABLE api_key TYPE string;
    DEFINE FIELD IF NOT EXISTS key_suffix ON TABLE api_key TYPE string DEFAULT '';
    DEFINE FIELD IF NOT EXISTS name ON TABLE api_key TYPE string DEFAULT '';
    DEFINE FIELD IF NOT EXISTS is_active ON TABLE api_key TYPE bool DEFAULT true;
    DEFINE FIELD IF NOT EXISTS last_used_at ON TABLE api_key TYPE option<datetime>;
    DEFINE FIELD IF NOT EXISTS expires_at ON TABLE api_key TYPE option<datetime>;
    DEFINE FIELD IF NOT EXISTS models ON TABLE api_key TYPE array<string> DEFAULT [];
    DEFINE FIELD IF NOT EXISTS rate_limit_rpm ON TABLE api_key TYPE int DEFAULT 0;
    DEFINE FIELD IF NOT EXISTS quota_daily_tokens ON TABLE api_key TYPE int DEFAULT 0;
    DEFINE FIELD IF NOT EXISTS max_concurrent ON TABLE api_key TYPE int DEFAULT 0;
    DEFINE FIELD IF NOT EXISTS created_at ON TABLE api_key TYPE datetime DEFAULT time::now();
    DEFINE INDEX IF NOT EXISTS unique_api_key_key ON TABLE api_key FIELDS key UNIQUE;
    DEFINE INDEX IF NOT EXISTS idx_api_key_user ON TABLE api_key FIELDS user;

    // ---- 渠道(provider_type 保留:openapi.yaml 冻结契约的必填字段,
    //      openapi.yaml Provider schema required 列表含 provider_type;
    //      api_key 为 enc:v1: 密文,key_hash 为明文 key 的 sha256,
    //      供跨批次重复检测——密文随机 nonce 无法直接比对) ----
    DEFINE TABLE IF NOT EXISTS provider SCHEMAFULL;
    DEFINE FIELD IF NOT EXISTS name ON TABLE provider TYPE string;
    DEFINE FIELD IF NOT EXISTS provider_type ON TABLE provider TYPE string DEFAULT 'openai';
    DEFINE FIELD IF NOT EXISTS channel_kind ON TABLE provider TYPE string DEFAULT '';
    DEFINE FIELD IF NOT EXISTS openai_base_url ON TABLE provider TYPE string;
    DEFINE FIELD IF NOT EXISTS anthropic_base_url ON TABLE provider TYPE string DEFAULT '';
    DEFINE FIELD IF NOT EXISTS api_key ON TABLE provider TYPE string DEFAULT '';
    DEFINE FIELD IF NOT EXISTS key_hash ON TABLE provider TYPE string DEFAULT '';
    DEFINE FIELD IF NOT EXISTS models ON TABLE provider TYPE array<string> DEFAULT [];
    // FLEXIBLE(集成批落定,原桩 TODO):schemafull 非灵活 object 拒绝一切
    // 未定义子键,而映射 key 是任意模型名无法枚举成 DDL;FLEXIBLE 置于
    // 类型之后(4.0.1 实测 `TYPE FLEXIBLE object` 语法错)。
    DEFINE FIELD IF NOT EXISTS model_mapping ON TABLE provider TYPE object FLEXIBLE DEFAULT {};
    DEFINE FIELD IF NOT EXISTS protocols ON TABLE provider TYPE array<string> DEFAULT [];
    DEFINE FIELD IF NOT EXISTS default_protocol ON TABLE provider TYPE string DEFAULT '';
    DEFINE FIELD IF NOT EXISTS priority ON TABLE provider TYPE int DEFAULT 0;
    DEFINE FIELD IF NOT EXISTS weight ON TABLE provider TYPE float DEFAULT 1.0;
    DEFINE FIELD IF NOT EXISTS is_active ON TABLE provider TYPE bool DEFAULT true;
    DEFINE FIELD IF NOT EXISTS health_status ON TABLE provider TYPE string DEFAULT 'unknown';
    DEFINE FIELD IF NOT EXISTS latency_ms ON TABLE provider TYPE float DEFAULT 0.0;
    DEFINE FIELD IF NOT EXISTS error_rate ON TABLE provider TYPE float DEFAULT 0.0;
    DEFINE FIELD IF NOT EXISTS last_health_check ON TABLE provider TYPE option<datetime>;
    DEFINE FIELD IF NOT EXISTS consecutive_failures ON TABLE provider TYPE int DEFAULT 0;
    DEFINE FIELD IF NOT EXISTS disabled_reason ON TABLE provider TYPE string DEFAULT '';
    DEFINE FIELD IF NOT EXISTS max_retries ON TABLE provider TYPE int DEFAULT 3;
    DEFINE FIELD IF NOT EXISTS timeout_secs ON TABLE provider TYPE int DEFAULT 120;
    DEFINE FIELD IF NOT EXISTS proxy_url ON TABLE provider TYPE string DEFAULT '';
    DEFINE FIELD IF NOT EXISTS note ON TABLE provider TYPE string DEFAULT '';
    DEFINE FIELD IF NOT EXISTS website_url ON TABLE provider TYPE string DEFAULT '';
    // 余额地址(可选)。建行 / 改行 SQL 必写这一列,漏定义 = 建任何渠道都失败
    // (fa5aef7 加列时只改了 SQL)。MIGRATE 子句不能省:provider 表已有行时,
    // 引擎拒绝不带迁移的 NOT NULL 字段定义;存量行没有这个字段,回填空串,
    // 与 DEFAULT 一致。变换必须是常量(或另带 FALLBACK):引擎只对"不可能
    // 失败且结果必合定义"的变换免 FALLBACK,`$value ?? ''` 不在其列。
    DEFINE FIELD IF NOT EXISTS balance_url ON TABLE provider TYPE string DEFAULT '' MIGRATE EXISTING ROWS AS balance_url_backfill USING '';
    DEFINE FIELD IF NOT EXISTS created_at ON TABLE provider TYPE datetime DEFAULT time::now();
    DEFINE FIELD IF NOT EXISTS updated_at ON TABLE provider TYPE datetime DEFAULT time::now();
    DEFINE INDEX IF NOT EXISTS idx_provider_key_hash ON TABLE provider FIELDS key_hash;
    DEFINE INDEX IF NOT EXISTS idx_provider_health ON TABLE provider FIELDS health_status;

    // ---- 请求日志(高频追加;关联为 record 链接,软外键语义见文件头) ----
    DEFINE TABLE IF NOT EXISTS request_log SCHEMAFULL;
    // request_id:网关入口生成的请求追踪号(UUID v4,9.6);一次请求的多渠道
    // 重试链按它拼出。option<string>:迁移进来的旧行与少数无管线写路径为空。
    DEFINE FIELD IF NOT EXISTS request_id ON TABLE request_log TYPE option<string>;
    DEFINE FIELD IF NOT EXISTS user ON TABLE request_log TYPE option<record<user>>;
    DEFINE FIELD IF NOT EXISTS api_key ON TABLE request_log TYPE option<record<api_key>>;
    DEFINE FIELD IF NOT EXISTS provider ON TABLE request_log TYPE option<record<provider>>;
    DEFINE FIELD IF NOT EXISTS model ON TABLE request_log TYPE string;
    DEFINE FIELD IF NOT EXISTS request_type ON TABLE request_log TYPE string DEFAULT 'chat';
    DEFINE FIELD IF NOT EXISTS prompt_tokens ON TABLE request_log TYPE int DEFAULT 0;
    DEFINE FIELD IF NOT EXISTS completion_tokens ON TABLE request_log TYPE int DEFAULT 0;
    DEFINE FIELD IF NOT EXISTS total_tokens ON TABLE request_log TYPE int DEFAULT 0;
    DEFINE FIELD IF NOT EXISTS cached_tokens ON TABLE request_log TYPE int DEFAULT 0;
    DEFINE FIELD IF NOT EXISTS latency_ms ON TABLE request_log TYPE int DEFAULT 0;
    DEFINE FIELD IF NOT EXISTS status_code ON TABLE request_log TYPE int DEFAULT 0;
    DEFINE FIELD IF NOT EXISTS success ON TABLE request_log TYPE bool DEFAULT true;
    DEFINE FIELD IF NOT EXISTS error_message ON TABLE request_log TYPE option<string>;
    DEFINE FIELD IF NOT EXISTS cost ON TABLE request_log TYPE int DEFAULT 0;
    DEFINE FIELD IF NOT EXISTS created_at ON TABLE request_log TYPE datetime DEFAULT time::now();
    DEFINE INDEX IF NOT EXISTS idx_request_log_user ON TABLE request_log FIELDS user;
    DEFINE INDEX IF NOT EXISTS idx_request_log_provider ON TABLE request_log FIELDS provider;
    DEFINE INDEX IF NOT EXISTS idx_request_log_created ON TABLE request_log FIELDS created_at;
    DEFINE INDEX IF NOT EXISTS idx_request_log_key_created ON TABLE request_log FIELDS api_key, created_at;

    // ---- 计费幂等哨兵(9.3):record id = request_id;用量行只落一次 ----
    DEFINE TABLE IF NOT EXISTS request_ledger_dedup SCHEMAFULL;
    DEFINE FIELD IF NOT EXISTS created_at ON TABLE request_ledger_dedup TYPE datetime DEFAULT time::now();

    // ---- 模型价格(每 1M tokens 的价格,元;cached 为空 = 按输入价计) ----
    DEFINE TABLE IF NOT EXISTS model_price SCHEMAFULL;
    DEFINE FIELD IF NOT EXISTS model ON TABLE model_price TYPE string;
    DEFINE FIELD IF NOT EXISTS prompt_price ON TABLE model_price TYPE float DEFAULT 0.0;
    DEFINE FIELD IF NOT EXISTS completion_price ON TABLE model_price TYPE float DEFAULT 0.0;
    DEFINE FIELD IF NOT EXISTS cached_price ON TABLE model_price TYPE option<float>;
    DEFINE FIELD IF NOT EXISTS created_at ON TABLE model_price TYPE datetime DEFAULT time::now();
    DEFINE FIELD IF NOT EXISTS updated_at ON TABLE model_price TYPE datetime DEFAULT time::now();
    DEFINE INDEX IF NOT EXISTS unique_model_price_model ON TABLE model_price FIELDS model UNIQUE;

    // ---- 按键字计数器(id = [api_key, date];明细是唯一真相,可重建) ----
    DEFINE TABLE IF NOT EXISTS api_key_usage_daily SCHEMAFULL;
    DEFINE FIELD IF NOT EXISTS api_key ON TABLE api_key_usage_daily TYPE record<api_key>;
    DEFINE FIELD IF NOT EXISTS date ON TABLE api_key_usage_daily TYPE string;
    DEFINE FIELD IF NOT EXISTS tokens_spent ON TABLE api_key_usage_daily TYPE int DEFAULT 0;
    DEFINE INDEX IF NOT EXISTS idx_api_key_usage_daily_date ON TABLE api_key_usage_daily FIELDS date;

    // ---- 按用户日汇总(purge 前聚合,余额对账的永久依据) ----
    DEFINE TABLE IF NOT EXISTS usage_daily SCHEMAFULL;
    DEFINE FIELD IF NOT EXISTS user ON TABLE usage_daily TYPE record<user>;
    DEFINE FIELD IF NOT EXISTS date ON TABLE usage_daily TYPE string;
    DEFINE FIELD IF NOT EXISTS requests ON TABLE usage_daily TYPE int DEFAULT 0;
    DEFINE FIELD IF NOT EXISTS tokens ON TABLE usage_daily TYPE int DEFAULT 0;
    DEFINE FIELD IF NOT EXISTS cost ON TABLE usage_daily TYPE int DEFAULT 0;
    DEFINE INDEX IF NOT EXISTS idx_usage_daily_user_date ON TABLE usage_daily FIELDS user, date;
    DEFINE INDEX IF NOT EXISTS idx_usage_daily_date ON TABLE usage_daily FIELDS date;

    // ---- 渠道亲和(id = [api_key, model];渠道删除后残留行选路时自然失效) ----
    DEFINE TABLE IF NOT EXISTS channel_affinity SCHEMAFULL;
    DEFINE FIELD IF NOT EXISTS provider ON TABLE channel_affinity TYPE record<provider>;
    DEFINE FIELD IF NOT EXISTS updated_at ON TABLE channel_affinity TYPE datetime DEFAULT time::now();

    // ---- 代理池(渠道出网代理目录:socks5/http;渠道侧 proxy_url 引用其 URL) ----
    DEFINE TABLE IF NOT EXISTS proxy SCHEMAFULL;
    DEFINE FIELD IF NOT EXISTS name ON TABLE proxy TYPE string;
    DEFINE FIELD IF NOT EXISTS url ON TABLE proxy TYPE string;
    DEFINE FIELD IF NOT EXISTS note ON TABLE proxy TYPE string DEFAULT '';
    DEFINE FIELD IF NOT EXISTS created_at ON TABLE proxy TYPE datetime DEFAULT time::now();

    // ---- 反代应用任务记录(id = [provider, task_type];覆盖式快照,
    //      每渠道每任务一行,签到/领取面板数据源) ----
    DEFINE TABLE IF NOT EXISTS proxy_task SCHEMAFULL;
    DEFINE FIELD IF NOT EXISTS provider ON TABLE proxy_task TYPE record<provider>;
    DEFINE FIELD IF NOT EXISTS task_type ON TABLE proxy_task TYPE string;
    DEFINE FIELD IF NOT EXISTS last_run_at ON TABLE proxy_task TYPE datetime DEFAULT time::now();
    DEFINE FIELD IF NOT EXISTS source ON TABLE proxy_task TYPE string;
    DEFINE FIELD IF NOT EXISTS claimed ON TABLE proxy_task TYPE array DEFAULT [];
    DEFINE FIELD IF NOT EXISTS skipped ON TABLE proxy_task TYPE array DEFAULT [];
    DEFINE FIELD IF NOT EXISTS problems ON TABLE proxy_task TYPE array DEFAULT [];
    DEFINE INDEX IF NOT EXISTS idx_proxy_task_type ON TABLE proxy_task FIELDS task_type;

    // ---- 管理员调账流水(amount/balance_after:整数微元,红线) ----
    DEFINE TABLE IF NOT EXISTS billing_transaction SCHEMAFULL;
    DEFINE FIELD IF NOT EXISTS user ON TABLE billing_transaction TYPE record<user>;
    DEFINE FIELD IF NOT EXISTS amount ON TABLE billing_transaction TYPE int;
    DEFINE FIELD IF NOT EXISTS balance_after ON TABLE billing_transaction TYPE int;
    DEFINE FIELD IF NOT EXISTS kind ON TABLE billing_transaction TYPE string;
    DEFINE FIELD IF NOT EXISTS note ON TABLE billing_transaction TYPE string DEFAULT '';
    DEFINE FIELD IF NOT EXISTS created_at ON TABLE billing_transaction TYPE datetime DEFAULT time::now();
    DEFINE INDEX IF NOT EXISTS idx_billing_transaction_user ON TABLE billing_transaction FIELDS user, created_at;

    // ---- 兑换码(库存 sha256(code) 与掩码后缀;amount 面值:微元,红线;
    //      核销事务原子性是红线,见 billing_store.rs) ----
    DEFINE TABLE IF NOT EXISTS redemption_code SCHEMAFULL;
    DEFINE FIELD IF NOT EXISTS code_hash ON TABLE redemption_code TYPE string;
    DEFINE FIELD IF NOT EXISTS code_suffix ON TABLE redemption_code TYPE string DEFAULT '';
    DEFINE FIELD IF NOT EXISTS amount ON TABLE redemption_code TYPE int;
    DEFINE FIELD IF NOT EXISTS batch ON TABLE redemption_code TYPE string DEFAULT '';
    DEFINE FIELD IF NOT EXISTS status ON TABLE redemption_code TYPE string DEFAULT 'unused';
    DEFINE FIELD IF NOT EXISTS used_by ON TABLE redemption_code TYPE option<record<user>>;
    DEFINE FIELD IF NOT EXISTS used_at ON TABLE redemption_code TYPE option<datetime>;
    DEFINE FIELD IF NOT EXISTS expires_at ON TABLE redemption_code TYPE option<datetime>;
    DEFINE FIELD IF NOT EXISTS note ON TABLE redemption_code TYPE string DEFAULT '';
    DEFINE FIELD IF NOT EXISTS created_at ON TABLE redemption_code TYPE datetime DEFAULT time::now();
    DEFINE INDEX IF NOT EXISTS unique_redemption_code_hash ON TABLE redemption_code FIELDS code_hash UNIQUE;
    DEFINE INDEX IF NOT EXISTS idx_redemption_code_batch ON TABLE redemption_code FIELDS batch;

    // ---- 模型级健康(id = [provider, model]) ----
    DEFINE TABLE IF NOT EXISTS model_health SCHEMAFULL;
    DEFINE FIELD IF NOT EXISTS provider ON TABLE model_health TYPE record<provider>;
    DEFINE FIELD IF NOT EXISTS status ON TABLE model_health TYPE string DEFAULT 'unknown';
    DEFINE FIELD IF NOT EXISTS latency_ms ON TABLE model_health TYPE float DEFAULT 0.0;
    DEFINE FIELD IF NOT EXISTS error ON TABLE model_health TYPE string DEFAULT '';
    DEFINE FIELD IF NOT EXISTS checked_at ON TABLE model_health TYPE option<datetime>;
    DEFINE INDEX IF NOT EXISTS idx_model_health_provider ON TABLE model_health FIELDS provider;
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_endpoints() {
        let err = Endpoint::parse("surrealkv://./aikun.surreal").unwrap_err();
        assert!(err.contains("已移除"), "{err}");
        assert!(Endpoint::parse("mem://").unwrap_err().contains("已移除"));
        assert!(Endpoint::parse("memory").unwrap_err().contains("已移除"));
        assert!(
            Endpoint::parse("ws://h?sync=60s")
                .unwrap_err()
                .contains("sync")
        );

        // 远程 + ns/db/user/pass
        let ep = Endpoint::parse("wss://db.example.com?ns=prod&db=gw&user=root&pass=pw").unwrap();
        assert_eq!(ep.kind, EndpointKind::Wss);
        assert_eq!(ep.address, "wss://db.example.com");
        assert_eq!((ep.ns.as_str(), ep.db.as_str()), ("prod", "gw"));
        assert_eq!(ep.auth, Some(("root".to_string(), "pw".to_string())));

        assert_eq!(
            Endpoint::parse("http://127.0.0.1:8000").unwrap().kind,
            EndpointKind::Http
        );

        // 非法输入
        assert!(Endpoint::parse("").is_err());
        assert!(
            Endpoint::parse("sqlite://aikun.db").is_err(),
            "旧 scheme 拒绝"
        );
        assert!(
            Endpoint::parse("ws://h?user=root").is_err(),
            "user/pass 必须成对"
        );
        assert!(
            Endpoint::parse("ws://h?shard=1").is_err(),
            "未知 query 参数拒绝"
        );
    }

    /// 骨架级连通性验证:Any 引擎 + mem:// + ensure_schema + 版本闸门。
    /// 证明钉版的 4.0.1 在本 workspace 内可编译可连接(设计文档 §一的
    /// 阻断性验证)。
    ///
    /// 注:SurrealDB 4.0 嵌入式引擎的查询执行在**调用任务栈上内联递归**,
    /// 官方建议 ~10MiB 栈(engine::local 文档);默认 2MiB 测试线程会
    /// 溢出,故用大栈线程跑。生产侧等价要求(tokio 线程栈配置)见设计
    /// 文档 §六"集成批必办"。
    #[test]
    fn mem_connect_schema_and_gate() {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("test runtime");
                rt.block_on(async {
                    let ep = endpoint_for_tests("schema");
                    let handle = SurrealHandle::connect(&ep).await.expect("connect");
                    handle.ensure_schema().await.expect("ensure schema");

                    // 版本闸门:初始化后读到 SUPPORTED;伪造更高版本后
                    // ensure_schema 拒绝
                    let v = handle.schema_version().await.unwrap();
                    assert_eq!(v, Some(SUPPORTED_SCHEMA_VERSION));

                    handle
                        .db()
                        .query("UPDATE store_meta:schema SET version = $v")
                        .bind(("v", SUPPORTED_SCHEMA_VERSION + 1))
                        .await
                        .unwrap();
                    let err = handle.ensure_schema().await.expect_err("gate must reject");
                    assert!(err.to_string().contains("禁止降级运行"), "got: {err}");
                });
            })
            .expect("spawn big-stack thread")
            .join()
            .expect("join test thread");
    }
}
