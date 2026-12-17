//! # PostgreSQL 后端:连接池 + 版本化迁移(三个域实现文件的共享底座)
//!
//! 设计与取舍见 `docs/postgres-migration.md`。
//!
//! ## 职责边界
//!
//! * [`parse_config`]:校验 `AIKUN_DATABASE_URL`(只接受 `postgres://` /
//!   `postgresql://`),产出驱动配置。
//! * [`PgPool`]:固定大小的连接池。每条连接建立时通过启动参数 `options`
//!   固定 `search_path` 与超时,之后不需要额外的 `SET` 往返。
//! * [`MIGRATIONS`] + [`PgPool::ensure_schema`]:版本化 SQL 迁移与降级闸门。
//!
//! ## 写 SQL 的约定(三个 impl 文件共同遵守)
//!
//! * 表名不带 schema 前缀:由连接的 `search_path` 决定落在哪个 schema
//!   (生产是配置的 schema,测试是每个用例自建的 `t…` schema)。
//! * 时间全部由应用时钟给出并作为参数绑定;SQL 里不出现 `now()` /
//!   `CURRENT_TIMESTAMP`。
//! * 值一律走 `$n` 参数;拼进 SQL 文本的只能是不含用户数据的常量片段。
//! * 表达式里的参数要显式转型(`$1::bigint`、`$1::timestamptz`、`$1::text`),
//!   否则服务端推断不出类型(`COALESCE($1, 0)`、`VALUES ($1)` 这类位置)。
//! * 排序一律带 id 兜底(`ORDER BY created_at DESC, id`),同值行顺序才稳定。
//! * 事务写法:`let mut c = pool.client().await?; let tx = c.transaction().await?;`
//!   然后把事务体放进 [`tx_run!`],一个事务内的语句共用同一个 `now`。
//! * 错误用 `?` 直接上抛([`StoreError`] 的 `From` 已实现):连不上、连接被
//!   断 → [`StoreError::Unavailable`];服务端拒绝 → [`StoreError::Failed`],
//!   文本里带约束名。
//! * 参数的 Rust 类型要和 SQL 侧的参数类型一致(`i32` ↔ `integer`、
//!   `i64` ↔ `bigint`),不一致时在 SQL 里转型(`$1::bigint`)。
//!
//! ## 纪律:SDK 类型不出本模块的公共能力面
//!
//! 能力 trait(`identity.rs` / `channels_store.rs` / `billing_store.rs`)签名
//! 只出现领域类型与 `&str` 不透明 ID;`Client` / `Row` 等驱动类型只在
//! 本模块与各 impl 文件**内部**流转。

pub mod billing_store;
pub mod channels_store;
pub mod identity;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

use std::error::Error as _;
use std::fmt;
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use deadpool_postgres::{Client, Manager, ManagerConfig, Pool, RecyclingMethod};
use sha2::{Digest, Sha256};
use tokio_postgres::Config as PgConfig;

use crate::StoreError;

/// 事务样板:在 `tx` 上跑一段返回 `Result<T, StoreError>` 的代码,成功就
/// 提交,出错(包括中途 `?` 返回)就**立刻**回滚,再把错误原样返回。
///
/// 驱动在事务被丢弃时只把回滚排进缓冲,要等这条连接下次收发才会发出;那
/// 之前它一直攥着事务里的锁。所以事务体不直接写 `?` 了事,统一走这里:
///
/// ```ignore
/// let mut c = pool.client().await?;
/// let tx = c.transaction().await?;
/// tx_run!(tx, {
///     let row = tx.query_opt("SELECT …", &[&id]).await?;
///     tx.execute("UPDATE …", &[&now]).await?;
///     Ok(outcome)
/// })
/// ```
macro_rules! tx_run {
    ($tx:ident, $body:block) => {{
        let outcome: Result<_, StoreError> = (async $body).await;
        match outcome {
            Ok(value) => {
                $tx.commit().await?;
                Ok(value)
            }
            Err(err) => {
                if let Err(e) = $tx.rollback().await {
                    tracing::debug!("事务回滚失败(连接可能已断): {e}");
                }
                Err(err)
            }
        }
    }};
}

pub(crate) use tx_run;

/// 未配置 schema 时使用的 schema。
pub const DEFAULT_SCHEMA: &str = "public";
/// 未配置连接池大小时的池大小。
pub const DEFAULT_POOL_SIZE: usize = 16;

const APPLICATION_NAME: &str = "aikun";
const STATEMENT_TIMEOUT_MS: i64 = 60_000;
const LOCK_TIMEOUT_MS: i64 = 10_000;
const IDLE_IN_TRANSACTION_TIMEOUT_MS: i64 = 30_000;
const CREATE_TIMEOUT: Duration = Duration::from_secs(10);
const WAIT_TIMEOUT: Duration = Duration::from_secs(30);
/// 迁移咨询锁的命名空间;第二个键是 schema 名的散列,各 schema 互不阻塞。
const MIGRATION_LOCK_CLASS: i32 = 4_242;

// ---------- 迁移 ----------

/// 版本化迁移:(版本, 文件名, SQL)。只能追加;已发布的文件不能改,
/// 库内记录着每个迁移的校验和。
pub const MIGRATIONS: &[(i32, &str, &str)] = &[
    (1, "0001_init", include_str!("migrations/0001_init.sql")),
    (
        2,
        "0002_account_info",
        include_str!("migrations/0002_account_info.sql"),
    ),
    (
        3,
        "0003_channel_cooldown",
        include_str!("migrations/0003_channel_cooldown.sql"),
    ),
    (
        4,
        "0004_provider_budgets",
        include_str!("migrations/0004_provider_budgets.sql"),
    ),
    (
        5,
        "0005_cooldown_backoff",
        include_str!("migrations/0005_cooldown_backoff.sql"),
    ),
];

/// 本程序支持的最高 schema 版本(最后一个迁移的版本号)。
pub const LATEST_SCHEMA_VERSION: i32 = MIGRATIONS[MIGRATIONS.len() - 1].0;

const MIGRATIONS_TABLE_DDL: &str = "
    CREATE TABLE IF NOT EXISTS schema_migrations (
        version     integer     PRIMARY KEY,
        checksum    text        NOT NULL,
        installed_on timestamptz NOT NULL
    );
";

fn checksum(sql: &str) -> String {
    Sha256::digest(sql.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn newer_schema_error(stored: i32, supported: i32) -> StoreError {
    StoreError::Failed(format!(
        "PostgreSQL schema 版本 v{stored} 比本程序支持的 v{supported} 新,请升级 aikun(禁止降级运行)"
    ))
}

/// 比对库内已应用的迁移与程序内置的迁移,返回待执行迁移的下标。
///
/// 库内版本比程序新 → 拒绝(降级运行);库内记录与内置迁移对不上(文件被
/// 改过、版本跳号)→ 拒绝。库内没有记录时全部待执行。
fn pending_migrations(
    applied: &[(i32, String)],
    embedded: &[(i32, &str, &str)],
) -> Result<Vec<usize>, StoreError> {
    let supported = embedded.last().map_or(0, |m| m.0);
    if let Some(&(newest, _)) = applied.last()
        && newest > supported
    {
        return Err(newer_schema_error(newest, supported));
    }
    for (index, &(version, ref stored)) in applied.iter().enumerate() {
        let Some(&(builtin, name, sql)) = embedded.get(index) else {
            return Err(newer_schema_error(version, supported));
        };
        if builtin != version {
            return Err(StoreError::Failed(format!(
                "PostgreSQL schema 迁移记录异常:库内第 {} 个迁移是 v{version},程序内置的是 v{builtin}(库与程序不匹配)",
                index + 1
            )));
        }
        if *stored != checksum(sql) {
            return Err(StoreError::Failed(format!(
                "PostgreSQL schema 迁移 {name}(v{version})的校验和与库内记录不一致(迁移文件被改动?)"
            )));
        }
    }
    Ok((applied.len()..embedded.len()).collect())
}

// ---------- 地址校验 ----------

const PG_URL_HINT: &str = "postgres://用户:口令@主机:5432/库名";

/// 校验连接地址并产出驱动配置。旧数据库的地址给出明确的改法。
pub fn parse_config(url: &str) -> Result<PgConfig, String> {
    let url = url.trim();
    let lower = url.to_ascii_lowercase();
    for scheme in ["ws://", "wss://", "http://", "https://"] {
        if lower.starts_with(scheme) {
            return Err(format!(
                "{scheme} 是 SurrealDB 端点,网关已改用 PostgreSQL。请把地址换成 {PG_URL_HINT}"
            ));
        }
    }
    if lower.starts_with("sqlite:") || lower == "memory" {
        return Err(format!(
            "SQLite 地址已不受支持(网关的数据库现在是 PostgreSQL)。请把地址换成 {PG_URL_HINT}"
        ));
    }
    if !lower.starts_with("postgres://") && !lower.starts_with("postgresql://") {
        return Err(format!(
            "数据库地址非法(只接受 {PG_URL_HINT}):{}",
            redact_url(url)
        ));
    }
    let config: PgConfig = url
        .parse()
        .map_err(|e| format!("数据库地址非法({e}):{}", redact_url(url)))?;
    for (missing, ok) in [
        ("库名", config.get_dbname().is_some()),
        ("主机", !config.get_hosts().is_empty()),
    ] {
        if !ok {
            return Err(format!(
                "数据库地址缺少{missing}(应写成 {PG_URL_HINT}):{}",
                redact_url(url)
            ));
        }
    }
    Ok(config)
}

/// 去掉口令的连接地址(日志与报错用)。
pub fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.trim().split_once("://") else {
        return "<非法地址>".to_string();
    };
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = match rest[..end].rsplit_once('@') {
        Some((user_info, host)) => match user_info.split_once(':') {
            Some((user, _)) => format!("{user}:***@{host}"),
            None => format!("{user_info}@{host}"),
        },
        None => rest[..end].to_string(),
    };
    let mut tail = rest[end..].to_string();
    if let Some(at) = tail.find("password=") {
        let value_start = at + "password=".len();
        let value_end = tail[value_start..]
            .find('&')
            .map_or(tail.len(), |i| value_start + i);
        tail.replace_range(value_start..value_end, "***");
    }
    format!("{scheme}://{authority}{tail}")
}

fn validate_schema(schema: &str) -> Result<(), String> {
    let valid = !schema.is_empty()
        && schema.len() <= 63
        && !schema.starts_with("pg_")
        && schema
            .bytes()
            .enumerate()
            .all(|(i, b)| b.is_ascii_lowercase() || b == b'_' || (i > 0 && b.is_ascii_digit()));
    if valid {
        Ok(())
    } else {
        Err(format!(
            "数据库 schema 名非法:{schema:?}(只接受小写字母、数字、下划线,不以数字开头)"
        ))
    }
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// 时间戳的对外文本形态:RFC3339、UTC、小数位按需保留(整秒不带小数)。
pub(crate) fn ts(time: &DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

// ---------- 错误映射 ----------

/// 错误及其成因链的文本(启动期报错用,不区分类别)。
fn full_text(err: &dyn std::error::Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

/// 驱动错误的完整说明:服务端消息 + 明细 + SQLSTATE / 约束 / 表。
fn describe(err: &tokio_postgres::Error) -> String {
    let Some(db) = err.as_db_error() else {
        return err.to_string();
    };
    let mut text = db.message().to_string();
    if let Some(detail) = db.detail() {
        text.push_str(": ");
        text.push_str(detail);
    }
    text.push_str(&format!(" (SQLSTATE {}", db.code().code()));
    if let Some(constraint) = db.constraint() {
        text.push_str(&format!(", 约束 {constraint}"));
    }
    if let Some(table) = db.table() {
        text.push_str(&format!(", 表 {table}"));
    }
    text.push(')');
    text
}

fn db_error(err: &tokio_postgres::Error) -> StoreError {
    if let Some(db) = err.as_db_error() {
        // 服务端主动断开 / 暂时不可用属于"存储不可用",不是语句被拒绝
        let code = db.code().code();
        let dropped = code.starts_with("08") || matches!(code, "57P01" | "57P02" | "57P03");
        return if dropped {
            StoreError::Unavailable
        } else {
            StoreError::Failed(describe(err))
        };
    }
    let transport = err.is_closed() || err.source().is_some_and(|s| s.is::<std::io::Error>());
    if transport {
        StoreError::Unavailable
    } else {
        StoreError::Failed(err.to_string())
    }
}

impl From<tokio_postgres::Error> for StoreError {
    fn from(err: tokio_postgres::Error) -> Self {
        db_error(&err)
    }
}

impl From<deadpool_postgres::PoolError> for StoreError {
    fn from(err: deadpool_postgres::PoolError) -> Self {
        match err {
            // 建连时出的问题不是"池"的问题,按驱动错误分类
            deadpool_postgres::PoolError::Backend(e) => e.into(),
            _ => StoreError::Unavailable,
        }
    }
}

// ---------- 连接池 ----------

/// 进程唯一的数据库句柄。`Clone` 廉价(内部是 `Arc`);三个能力实现
/// (identity / channels / billing)各持一份克隆,互不共享可变状态。
#[derive(Clone)]
pub struct PgPool {
    pool: Pool,
    schema: String,
    /// 去掉口令的连接地址(日志用)
    target: String,
}

impl fmt::Debug for PgPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PgPool")
            .field("target", &self.target)
            .field("schema", &self.schema)
            .finish_non_exhaustive()
    }
}

impl PgPool {
    /// 建池并验证第一条连接可用。地址或 schema 名非法、连不上、认证失败
    /// 都在这里返回错误,调用方(启动路径)据此拒绝启动。
    pub async fn connect(url: &str, schema: &str, pool_size: usize) -> Result<Self, StoreError> {
        let mut config = parse_config(url).map_err(StoreError::Failed)?;
        validate_schema(schema).map_err(StoreError::Failed)?;
        config.connect_timeout(CREATE_TIMEOUT);
        config.options(format!(
            "-c search_path={schema} \
             -c statement_timeout={STATEMENT_TIMEOUT_MS} \
             -c lock_timeout={LOCK_TIMEOUT_MS} \
             -c idle_in_transaction_session_timeout={IDLE_IN_TRANSACTION_TIMEOUT_MS} \
             -c application_name={APPLICATION_NAME}"
        ));
        // Verified:连接归还时跑一条空语句。驱动在事务被丢弃时只把回滚排进
        // 缓冲,要等这条连接下次收发才会真正发出;归还时的这条语句正好把它
        // 发出去,连接不会带着未结束的事务(和它攥着的锁)留在池里。
        let manager = Manager::from_config(
            config,
            tokio_postgres::NoTls,
            ManagerConfig {
                recycling_method: RecyclingMethod::Verified,
            },
        );
        let pool = Pool::builder(manager)
            .max_size(pool_size.max(1))
            .runtime(deadpool_postgres::Runtime::Tokio1)
            .wait_timeout(Some(WAIT_TIMEOUT))
            .create_timeout(Some(CREATE_TIMEOUT))
            .build()
            .map_err(|e| StoreError::Failed(format!("创建 PostgreSQL 连接池失败: {e}")))?;
        let this = Self {
            pool,
            schema: schema.to_string(),
            target: redact_url(url),
        };
        if let Err(e) = this.round_trip().await {
            return Err(StoreError::Failed(format!(
                "PostgreSQL 连接失败({}): {e}",
                this.target
            )));
        }
        Ok(this)
    }

    /// 取一条连接。业务代码走能力 trait,不直接用它;只有实现文件和
    /// 迁移工具(`aikun-migrate`)需要执行自己的 SQL。
    pub async fn client(&self) -> Result<Client, StoreError> {
        Ok(self.pool.get().await?)
    }

    /// 配置的 schema。
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// 去掉口令的连接地址。
    pub fn target(&self) -> &str {
        &self.target
    }

    /// 往返一条最简单的语句,失败时带回驱动的原始说明(启动期诊断用)。
    async fn round_trip(&self) -> Result<(), String> {
        let client = self.pool.get().await.map_err(|e| full_text(&e))?;
        client
            .simple_query("SELECT 1")
            .await
            .map(|_| ())
            .map_err(|e| full_text(&e))
    }

    /// 启动期的 schema 工作:缺 schema 先建 → 按版本应用未执行的迁移 →
    /// 降级闸门。幂等,可多进程同时启动。
    ///
    /// 闸门语义:库内版本比本程序新即拒绝(例如金额口径再变后,旧二进制
    /// 继续跑会读错)。全部迁移在一个事务里执行,中途失败整体回滚,
    /// 下次启动重试。
    pub async fn ensure_schema(&self) -> Result<(), StoreError> {
        let schema = &self.schema;
        let exists = self
            .client()
            .await?
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)",
                &[schema],
            )
            .await?
            .try_get::<_, bool>(0)?;
        if !exists {
            self.client()
                .await?
                .batch_execute(&format!(
                    "CREATE SCHEMA IF NOT EXISTS {}",
                    quote_ident(schema)
                ))
                .await?;
            tracing::info!(schema = %schema, "PostgreSQL schema 已创建");
        }
        self.migrate().await
    }

    async fn migrate(&self) -> Result<(), StoreError> {
        let mut client = self.client().await?;
        let tx = client.transaction().await?;
        tx_run!(tx, {
            tx.execute(
                "SELECT pg_advisory_xact_lock($1, hashtext($2::text))",
                &[&MIGRATION_LOCK_CLASS, &self.schema],
            )
            .await?;
            tx.batch_execute(MIGRATIONS_TABLE_DDL).await?;
            let applied = read_applied(&*tx).await?;
            for index in pending_migrations(&applied, MIGRATIONS)? {
                let &(version, name, sql) = &MIGRATIONS[index];
                let started = Instant::now();
                tx.batch_execute(sql).await.map_err(|e| {
                    StoreError::Failed(format!(
                        "PostgreSQL schema 迁移 {name}(v{version})失败: {}",
                        describe(&e)
                    ))
                })?;
                tx.execute(
                    "INSERT INTO schema_migrations (version, checksum, installed_on) VALUES ($1, $2, $3)",
                    &[&version, &checksum(sql), &Utc::now()],
                )
                .await?;
                tracing::info!(
                    version,
                    name,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "PostgreSQL schema 迁移已应用"
                );
            }
            tracing::info!(
                schema = %self.schema,
                version = LATEST_SCHEMA_VERSION,
                "PostgreSQL schema 就绪"
            );
            Ok(())
        })
    }

    /// 库内已应用的迁移:(版本, 校验和),按版本升序。
    pub async fn applied_migrations(&self) -> Result<Vec<(i32, String)>, StoreError> {
        let client = self.client().await?;
        read_applied(&**client).await
    }

    /// 关闭连接池:在途事务照常跑完,连接归还后即关闭。
    pub fn close(&self) {
        self.pool.close();
    }
}

async fn read_applied(
    client: &impl tokio_postgres::GenericClient,
) -> Result<Vec<(i32, String)>, StoreError> {
    let rows = client
        .query(
            "SELECT version, checksum FROM schema_migrations ORDER BY version",
            &[],
        )
        .await?;
    rows.iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::test_support::TestDb;
    use super::*;

    #[test]
    fn parse_config_accepts_postgres_and_explains_old_schemes() {
        let config = parse_config("postgres://aikun:pw@db.internal:5432/aikun").unwrap();
        assert_eq!(config.get_dbname(), Some("aikun"));
        assert_eq!(config.get_user(), Some("aikun"));
        assert!(parse_config("postgresql://aikun@127.0.0.1/aikun").is_ok());

        let surreal =
            parse_config("ws://192.168.252.2:8000?ns=aikun&db=aikun&user=root&pass=secret")
                .unwrap_err();
        assert!(surreal.contains("SurrealDB"), "{surreal}");
        assert!(
            !surreal.contains("secret"),
            "口令不能出现在报错里: {surreal}"
        );
        assert!(
            parse_config("sqlite://aikun.db?mode=rwc")
                .unwrap_err()
                .contains("SQLite")
        );
        assert!(parse_config("postgres://u@h").unwrap_err().contains("库名"));
        assert!(
            parse_config("postgres://u:p@h/db?ns=aikun")
                .unwrap_err()
                .contains("非法")
        );
        assert!(parse_config("").unwrap_err().contains("非法"));
    }

    #[test]
    fn redact_url_hides_secrets() {
        assert_eq!(
            redact_url("postgres://aikun:s3cret@192.168.252.2:5432/aikun?sslmode=disable"),
            "postgres://aikun:***@192.168.252.2:5432/aikun?sslmode=disable"
        );
        assert_eq!(
            redact_url("postgres://aikun@host/db"),
            "postgres://aikun@host/db"
        );
        assert_eq!(
            redact_url("postgresql://h/db?user=aikun&password=s3cret&sslmode=require"),
            "postgresql://h/db?user=aikun&password=***&sslmode=require"
        );
        assert_eq!(redact_url("not a url"), "<非法地址>");
    }

    #[test]
    fn schema_names_are_restricted_to_safe_identifiers() {
        for ok in ["public", "aikun", "t123e2e0", "_x"] {
            assert_eq!(validate_schema(ok), Ok(()), "{ok}");
        }
        for bad in ["", "Public", "1a", "pg_catalog", "a b", "a\"b", "模式"] {
            assert!(validate_schema(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn migration_gate_rejects_newer_and_tampered_databases() {
        // 用一份三步的迁移列表把各个分支都走到;列表内容是任意的 SQL 文本
        let embedded: &[(i32, &str, &str)] = &[
            (1, "0001_a", "CREATE TABLE a (id int);"),
            (2, "0002_b", "CREATE TABLE b (id int);"),
            (3, "0003_c", "CREATE TABLE c (id int);"),
        ];
        let sums: Vec<String> = embedded.iter().map(|m| checksum(m.2)).collect();
        let applied = |versions: &[usize]| -> Vec<(i32, String)> {
            versions
                .iter()
                .map(|&i| (embedded[i].0, sums[i].clone()))
                .collect()
        };

        assert_eq!(pending_migrations(&[], embedded).unwrap(), vec![0, 1, 2]);
        assert_eq!(
            pending_migrations(&applied(&[0]), embedded).unwrap(),
            vec![1, 2]
        );
        assert!(
            pending_migrations(&applied(&[0, 1, 2]), embedded)
                .unwrap()
                .is_empty()
        );

        let mut future = applied(&[0, 1, 2]);
        future.push((4, "x".into()));
        let newer = pending_migrations(&future, embedded).unwrap_err();
        assert!(newer.to_string().contains("禁止降级运行"), "{newer}");

        let mut tampered = applied(&[0, 1]);
        tampered[1].1 = "0".repeat(64);
        let tampered = pending_migrations(&tampered, embedded).unwrap_err();
        assert!(tampered.to_string().contains("0002_b"), "{tampered}");
        assert!(tampered.to_string().contains("校验和"), "{tampered}");

        let skipped = pending_migrations(&applied(&[0, 2]), embedded).unwrap_err();
        assert!(skipped.to_string().contains("不匹配"), "{skipped}");
    }

    #[tokio::test]
    async fn migrate_is_idempotent_and_gates_a_live_database() {
        let db = TestDb::new("migrate").await;
        let pool = db.pool();

        pool.ensure_schema().await.expect("second run is a no-op");
        let applied = pool.applied_migrations().await.unwrap();
        assert_eq!(applied.len(), MIGRATIONS.len());
        assert_eq!(applied[0].0, 1);
        assert_eq!(applied[0].1, checksum(MIGRATIONS[0].2));

        let client = pool.client().await.unwrap();
        client
            .execute(
                "UPDATE schema_migrations SET checksum = 'edited' WHERE version = 1",
                &[],
            )
            .await
            .unwrap();
        let err = pool.ensure_schema().await.unwrap_err();
        assert!(err.to_string().contains("校验和"), "{err}");
        // 闸门拒绝 = 事务体提前返回:锁必须已经放开,而不是等连接下次被用
        let held = client
            .query_one(
                // 只看本 schema 的迁移表:别的用例的会话各有各的锁
                "SELECT count(*) FROM pg_locks
                 WHERE pid <> pg_backend_pid()
                   AND relation = 'schema_migrations'::regclass",
                &[],
            )
            .await
            .unwrap()
            .try_get::<_, i64>(0)
            .unwrap();
        assert_eq!(held, 0, "被拒绝的迁移事务回滚后不应再持锁");

        client
            .execute(
                "UPDATE schema_migrations SET checksum = $1 WHERE version = 1",
                &[&applied[0].1],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO schema_migrations (version, checksum, installed_on) VALUES (99, 'x', now())",
                &[],
            )
            .await
            .unwrap();
        let err = pool.ensure_schema().await.unwrap_err();
        assert!(err.to_string().contains("禁止降级运行"), "{err}");
    }

    #[tokio::test]
    async fn failed_migration_leaves_no_trace_and_retries() {
        let db = TestDb::new("migratefail").await;
        let pool = db.pool();
        let client = pool.client().await.unwrap();
        // 清掉迁移记录再跑:建表语句撞上已存在的表而失败,记录必须保持为空
        client
            .execute("DELETE FROM schema_migrations", &[])
            .await
            .unwrap();
        let err = pool.ensure_schema().await.unwrap_err();
        assert!(err.to_string().contains("0001_init"), "{err}");
        assert!(pool.applied_migrations().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn schemas_are_isolated_and_session_settings_apply() {
        let a = TestDb::new("iso").await;
        let b = TestDb::new("iso").await;
        assert_ne!(a.schema(), b.schema());

        let ca = a.pool().client().await.unwrap();
        let cb = b.pool().client().await.unwrap();
        let row = ca
            .query_one(
                "INSERT INTO settings (key, value, updated_at) VALUES ('k', '{\"a\":1}', now()) RETURNING key",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(row.try_get::<_, String>("key").unwrap(), "k");
        assert_eq!(
            cb.query_one("SELECT count(*) FROM settings", &[])
                .await
                .unwrap()
                .try_get::<_, i64>(0)
                .unwrap(),
            0
        );

        for (setting, expected) in [
            ("search_path", a.schema().to_string()),
            ("statement_timeout", "1min".to_string()),
            ("lock_timeout", "10s".to_string()),
            ("idle_in_transaction_session_timeout", "30s".to_string()),
            ("application_name", APPLICATION_NAME.to_string()),
        ] {
            let sql = format!("SHOW {setting}");
            let got = ca
                .query_one(&sql, &[])
                .await
                .unwrap()
                .try_get::<_, String>(0)
                .unwrap();
            assert_eq!(got, expected, "{setting}");
        }
    }

    #[tokio::test]
    async fn abandoned_transactions_release_locks_when_the_connection_is_returned() {
        let db = TestDb::new("abandon").await;
        let pool = db.pool();
        let mut held = pool.client().await.unwrap();
        let tx = held.transaction().await.unwrap();
        tx.execute("LOCK TABLE settings IN ACCESS EXCLUSIVE MODE", &[])
            .await
            .unwrap();
        drop(tx);
        drop(held);
        // 归还后由回收把回滚发出去:本 schema 的 settings 表上不应再有锁
        let mut locks = -1;
        for _ in 0..50 {
            locks = pool
                .client()
                .await
                .unwrap()
                .query_one(
                    "SELECT count(*) FROM pg_locks WHERE relation = 'settings'::regclass",
                    &[],
                )
                .await
                .unwrap()
                .try_get::<_, i64>(0)
                .unwrap();
            if locks == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(locks, 0, "被丢弃的事务必须已回滚,不能把锁留在池里的连接上");
    }

    #[tokio::test]
    async fn server_errors_carry_constraint_names_and_lost_connections_are_unavailable() {
        let db = TestDb::new("errors").await;
        let client = db.pool().client().await.unwrap();

        client
            .execute(
                "INSERT INTO users (id, username, password_hash, created_at, updated_at) VALUES ('u1', 'alice', 'x', now(), now())",
                &[],
            )
            .await
            .unwrap();
        let dup = client
            .execute(
                "INSERT INTO users (id, username, password_hash, created_at, updated_at) VALUES ('u2', 'alice', 'x', now(), now())",
                &[],
            )
            .await
            .unwrap_err();
        let StoreError::Failed(text) = db_error(&dup) else {
            panic!("唯一约束冲突应是 Failed,得到 {}", db_error(&dup));
        };
        assert!(text.contains("unique_user_username"), "{text}");
        assert!(text.contains("23505"), "{text}");

        let fk = client
            .execute(
                "INSERT INTO model_health (provider_id, model) VALUES ('missing', 'm')",
                &[],
            )
            .await
            .unwrap_err();
        assert!(
            db_error(&fk)
                .to_string()
                .contains("model_health_provider_id_fkey"),
            "{fk}"
        );

        // 语句超时是服务端取消(57014):语句被拒,不是存储不可用
        client
            .batch_execute("SET statement_timeout = 100")
            .await
            .unwrap();
        let timeout = client.simple_query("SELECT pg_sleep(3)").await.unwrap_err();
        let err = db_error(&timeout);
        assert!(err.to_string().contains("57014"), "{err}");

        // 服务端掐掉本连接:之后的语句报"连接已断",归 Unavailable
        let _ = client
            .query("SELECT pg_terminate_backend(pg_backend_pid())", &[])
            .await;
        let closed = client
            .simple_query("SELECT 1")
            .await
            .map_err(|e| db_error(&e));
        assert!(matches!(closed, Err(StoreError::Unavailable)), "{closed:?}");
    }
}
