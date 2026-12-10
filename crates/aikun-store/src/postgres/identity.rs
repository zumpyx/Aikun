//! # PostgreSQL 身份域实现(users / api_keys + 认证路径)
//!
//! ## 负责的域
//!
//! `users` 与 `api_keys` 两张表的全部读写,以及围绕它们的认证路径:
//!
//! * 登录查用户(`find_login_user` / `find_login_user_by_id`:管理面
//!   `AuthStore` 端口与 JWT 复核的数据源);
//! * /v1 热路径的 API key 认证(`find_api_key_by_hash`:sha256 hex 点查,
//!   走 `unique_api_key_key` 唯一约束;`find_api_key_auth`:key + 属主
//!   用户一次取齐。行不存在 / 失活 / 过期的判定在调用方);
//! * 用户 CRUD(管理面 users 组 + 用户自助 me/wallet 的数据源);
//! * 余额的**写入不在本文件**(原子性归 billing_store.rs 的
//!   `redeem_code` / `adjust_balance`,这里只读取,或做不含余额的更新)。
//!
//! ## 约定
//!
//! * SQL 写法见 `postgres/mod.rs` 文件头(时间由应用时钟绑定、值走参数、
//!   出错用 `?` 上抛);表结构见 `migrations/0001_init.sql`。
//! * ID 对外是不透明字符串:新行是 ULID(可排序),迁移进来的旧行
//!   沿用旧 uuid。本文件对外一律收发**裸 key**,`表:<key>` 全形也兼容
//!   (取 key 部分定位)。
//! * `balance_micro` 一律 **i64 微元**(1 元 = 1e6 微元)——红线,出参
//!   不经任何浮点换算。
//! * `token_version` 语义不变:改密 / 重置密码 +1,旧 JWT 全失效。
//! * 认证哈希沿用 `crate::password::{hash_password, hash_api_key}`
//!   (Argon2id PHC / sha256 hex);哈希的**生成**在调用方,本实现只存取。
//! * 用户名 / key 哈希重复 → `Err`(文本带约束名
//!   `unique_user_username` / `unique_api_key_key`,调用方按名字识别)。
//! * `api_keys.user_id` 带外键(删用户时级联删 key):属主悬空的 key 行
//!   不可能存在,给不存在的用户建 key 会被数据库拒绝。
//! * `token_version` 是 `integer`(对外仍是 i64);限额三列
//!   (`rate_limit_rpm` / `quota_daily_tokens` / `max_concurrent`)是 `bigint`,
//!   与接口的 i64 同宽,多大的值都原样存取。

use chrono::Utc;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

use super::PgPool;
use crate::StoreError;

/// 登录所需用户行(password_hash/token_version 之外即 User 出参字段;
/// 与 aikun-admin `LoginUserRecord` 对齐,时间已是 UTC datetime)。
#[derive(Debug, Clone)]
pub struct LoginUser {
    pub id: String,
    pub username: String,
    pub password_hash: String,
    pub display_name: String,
    pub role: String,
    pub is_active: bool,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub token_version: i64,
}

/// 用户行(含余额,微元);me/wallet 与管理面 users 组的数据源。
#[derive(Debug, Clone)]
pub struct UserRow {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub role: String,
    pub is_active: bool,
    pub balance_micro: i64,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// 新建用户(管理面创建/首启种子 admin);id 为空 = 自动生成 ULID key。
#[derive(Debug, Clone)]
pub struct NewUser {
    pub id: Option<String>,
    pub username: String,
    pub password_hash: String,
    pub display_name: String,
    pub role: String,
}

/// /v1 认证热路径回读的 key 行(哈希点查命中后所需的最小字段集)。
#[derive(Debug, Clone)]
pub struct ApiKeyAuthRow {
    pub id: String,
    pub user_id: String,
    pub is_active: bool,
    /// 过期时刻;None = 永不过期。
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
    pub token_version: i64,
}

/// 身份域能力。
#[async_trait::async_trait]
pub trait IdentityStore: Send + Sync {
    /// 按用户名查登录行;不存在返回 None(调用方统一 401 防枚举)。
    async fn find_login_user(&self, username: &str) -> Result<Option<LoginUser>, StoreError>;

    /// 按 id 查用户行(含余额);不存在返回 None。
    async fn find_user(&self, id: &str) -> Result<Option<UserRow>, StoreError>;

    /// 创建用户并回读;用户名冲突按调用方需要报错(唯一约束)。
    async fn create_user(&self, row: NewUser) -> Result<UserRow, StoreError>;

    /// 部分更新(display_name/role/is_active/password_hash;含属主/角色
    /// 守卫语义由调用方注入条件)。返回更新后的行;未命中 None。
    async fn update_user(
        &self,
        id: &str,
        display_name: Option<String>,
        role: Option<String>,
        is_active: Option<bool>,
        password_hash: Option<String>,
    ) -> Result<Option<UserRow>, StoreError>;

    /// 用户列表(q 为用户名/显示名模糊过滤,空串 = 全量),
    /// ORDER BY created_at DESC;返回 (total, 页)。
    async fn list_users(
        &self,
        q: &str,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<UserRow>), StoreError>;

    /// 活跃管理员数(last_admin 409 守卫的数据源)。
    async fn count_active_admins(&self) -> Result<i64, StoreError>;

    /// 运维逃生口(AIKUN_RESET_ADMIN_PASSWORD):优先 username='admin',
    /// 否则最早创建的 role='admin' 用户;重置哈希 + token_version+1。
    /// 返回 false = 库中没有 admin。
    async fn reset_admin_password(&self, password_hash: &str) -> Result<bool, StoreError>;

    /// /v1 认证热路径:sha256(明文 key) 的 hex 点查。
    async fn find_api_key_by_hash(
        &self,
        key_hash: &str,
    ) -> Result<Option<ApiKeyAuthRow>, StoreError>;

    /// 认证命中后刷新 last_used_at(尽力而为,失败仅日志)。
    async fn touch_api_key_used(&self, id: &str) -> Result<(), StoreError>;

    /// 创建 API key(id 为空 = 自动生成 ULID;key 存哈希)并回读。
    async fn insert_api_key(&self, row: NewApiKey) -> Result<ApiKeyRow, StoreError>;

    /// 属主(非 admin 跨用户 404 防存在性)与限额/模型清单的部分更新;
    /// 返回更新后的行;未命中 None。
    async fn update_api_key(
        &self,
        id: &str,
        owner: Option<&str>,
        patch: ApiKeyPatch,
    ) -> Result<Option<ApiKeyRow>, StoreError>;

    /// 删除(带属主过滤);返回是否删除。
    async fn delete_api_key(&self, id: &str, owner: Option<&str>) -> Result<bool, StoreError>;

    /// 列指定用户的 key,ORDER BY created_at DESC;返回 (total, 页)。
    async fn list_api_keys(
        &self,
        user_id: &str,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<ApiKeyRow>), StoreError>;

    // ---- JWT 复核与 /v1 认证(后补的两个读取) ----

    /// 按 id 查登录行(JWT 复核:role 覆盖、is_active、token_version 比对
    /// 的数据源;auth 中间件的 authenticate_jwt 口径)。
    async fn find_login_user_by_id(&self, id: &str) -> Result<Option<LoginUser>, StoreError>;

    /// /v1 Bearer/x-api-key 认证热路径的**单往返**完整行:key 自身状态 +
    /// 属主用户状态 + 模型白名单(JOIN users 一次取齐)。
    /// 失活/过期/白名单损坏的判定在调用方。
    async fn find_api_key_auth(&self, key_hash: &str)
    -> Result<Option<ApiKeyAuthFull>, StoreError>;
}

/// /v1 认证热路径所需的完整行(见 [`IdentityStore::find_api_key_auth`])。
#[derive(Debug, Clone)]
pub struct ApiKeyAuthFull {
    pub key_id: String,
    pub user_id: String,
    pub key_active: bool,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
    /// 模型白名单(空集 = 不限制;损坏行由调用方 fail-closed)。
    pub models: Vec<String>,
    pub username: String,
    pub role: String,
    pub user_active: bool,
}

/// 新建 API key(材料生成在调用方;key = sha256 hex)。
#[derive(Debug, Clone)]
pub struct NewApiKey {
    pub id: Option<String>,
    pub user_id: String,
    pub key_hash: String,
    pub key_suffix: String,
    pub name: String,
    pub models: Vec<String>,
}

/// key 行(管理面/用户自助出参口径;不含 key 哈希本体)。
#[derive(Debug, Clone)]
pub struct ApiKeyRow {
    pub id: String,
    pub user_id: String,
    pub key_suffix: String,
    pub name: String,
    pub is_active: bool,
    pub models: Vec<String>,
    pub last_used_at: Option<chrono::DateTime<chrono::Utc>>,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
    pub rate_limit_rpm: i64,
    pub quota_daily_tokens: i64,
    pub max_concurrent: i64,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// key 的部分更新(None = 不动)。
#[derive(Debug, Clone, Default)]
pub struct ApiKeyPatch {
    pub name: Option<String>,
    pub is_active: Option<bool>,
    pub expires_at: Option<Option<chrono::DateTime<chrono::Utc>>>,
    pub models: Option<Vec<String>>,
    pub rate_limit_rpm: Option<i64>,
    pub quota_daily_tokens: Option<i64>,
    pub max_concurrent: Option<i64>,
}

/// 身份域的 PostgreSQL 实现。
#[derive(Clone)]
pub struct PgIdentity {
    pool: PgPool,
}

impl PgIdentity {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

// ---------- 内部辅助(驱动类型不出本文件;见 mod.rs 纪律) ----------

/// `表:<key>` 全形里的 key 反转义。形如 uuid 的字符串 key 在 SurrealDB 的
/// SQL 字面量里会被反引号包裹(`` user:`550e…` ``):迁移前抄下来的这种
/// 写法现在仍能当 ID 用,key 本体不含反引号。
fn unquote_key(k: &str) -> &str {
    k.strip_prefix('`')
        .and_then(|s| s.strip_suffix('`'))
        .unwrap_or(k)
}

/// 外部不透明 ID(裸 key;兼容 `表:<key>` 全形)→ 裸 key。
/// 表名不匹配的全形输入按裸 key 处理(查询自然不命中)。
fn bare_key(table: &str, id: &str) -> String {
    match id.split_once(':') {
        Some((t, k)) if t == table => unquote_key(k).to_string(),
        _ => id.to_string(),
    }
}

/// 新行 ID:ULID(可排序)。
fn new_id() -> String {
    ulid::Ulid::new().to_string()
}

/// `models` 列(jsonb)→ 模型白名单:只保留字符串元素,其余丢弃。
fn models_of(value: serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// 模型白名单 → `models` 列(jsonb)。
fn models_json(models: Vec<String>) -> serde_json::Value {
    serde_json::Value::Array(models.into_iter().map(serde_json::Value::String).collect())
}

/// 动态 SET 子句:值按加入顺序收集,占位符序号与之对齐;SET 之后还能
/// 继续追加 WHERE 用的参数。值带 `Send`:参数要跨 `.await` 活着。
#[derive(Default)]
struct Params {
    sets: Vec<String>,
    values: Vec<Box<dyn ToSql + Sync + Send>>,
}

impl Params {
    /// 追加一个值,返回它的占位符序号。
    fn push(&mut self, value: impl ToSql + Sync + Send + 'static) -> usize {
        self.values.push(Box::new(value));
        self.values.len()
    }

    /// `<列> = $n`。
    fn set(&mut self, column: &str, value: impl ToSql + Sync + Send + 'static) {
        let n = self.push(value);
        self.sets.push(format!("{column} = ${n}"));
    }

    /// 不带值的 SET 片段。
    fn raw(&mut self, fragment: &str) {
        self.sets.push(fragment.to_string());
    }

    fn set_clause(&self) -> String {
        self.sets.join(", ")
    }

    fn refs(&self) -> Vec<&(dyn ToSql + Sync)> {
        self.values
            .iter()
            .map(|value| value.as_ref() as &(dyn ToSql + Sync))
            .collect()
    }
}

/// user 行读取列(两处用户读取共用;余额为微元 bigint)。
const USER_COLS: &str =
    "id, username, display_name, role, is_active, balance_micro, created_at, updated_at";

/// api_key 行读取列(管理面/自助出参口径;不含 key 哈希本体)。
const API_KEY_COLS: &str = "id, user_id, key_suffix, name, is_active, models, last_used_at, \
                            expires_at, rate_limit_rpm, quota_daily_tokens, max_concurrent, \
                            created_at";

fn login_user_of(row: &Row) -> Result<LoginUser, StoreError> {
    Ok(LoginUser {
        id: row.try_get("id")?,
        username: row.try_get("username")?,
        password_hash: row.try_get("password_hash")?,
        display_name: row.try_get("display_name")?,
        role: row.try_get("role")?,
        is_active: row.try_get("is_active")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        token_version: i64::from(row.try_get::<_, i32>("token_version")?),
    })
}

fn user_row_of(row: &Row) -> Result<UserRow, StoreError> {
    Ok(UserRow {
        id: row.try_get("id")?,
        username: row.try_get("username")?,
        display_name: row.try_get("display_name")?,
        role: row.try_get("role")?,
        is_active: row.try_get("is_active")?,
        // 余额:整数微元(红线),出参不经任何浮点换算。
        balance_micro: row.try_get("balance_micro")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn api_key_row_of(row: &Row) -> Result<ApiKeyRow, StoreError> {
    Ok(ApiKeyRow {
        id: row.try_get("id")?,
        user_id: row.try_get("user_id")?,
        key_suffix: row.try_get("key_suffix")?,
        name: row.try_get("name")?,
        is_active: row.try_get("is_active")?,
        models: models_of(row.try_get("models")?),
        last_used_at: row.try_get("last_used_at")?,
        expires_at: row.try_get("expires_at")?,
        rate_limit_rpm: row.try_get("rate_limit_rpm")?,
        quota_daily_tokens: row.try_get("quota_daily_tokens")?,
        max_concurrent: row.try_get("max_concurrent")?,
        created_at: row.try_get("created_at")?,
    })
}

fn api_key_auth_full_of(row: &Row) -> Result<ApiKeyAuthFull, StoreError> {
    Ok(ApiKeyAuthFull {
        key_id: row.try_get("id")?,
        user_id: row.try_get("user_id")?,
        key_active: row.try_get("is_active")?,
        expires_at: row.try_get("expires_at")?,
        models: models_of(row.try_get("models")?),
        username: row.try_get("username")?,
        role: row.try_get("role")?,
        user_active: row.try_get("user_active")?,
    })
}

fn api_key_auth_row_of(row: &Row) -> Result<ApiKeyAuthRow, StoreError> {
    Ok(ApiKeyAuthRow {
        id: row.try_get("id")?,
        user_id: row.try_get("user_id")?,
        is_active: row.try_get("is_active")?,
        expires_at: row.try_get("expires_at")?,
        token_version: i64::from(row.try_get::<_, i32>("token_version")?),
    })
}

#[async_trait::async_trait]
impl IdentityStore for PgIdentity {
    async fn find_login_user(&self, username: &str) -> Result<Option<LoginUser>, StoreError> {
        // unique_user_username 唯一约束点查;空结果 → None(统一 401
        // 防枚举的口径由调用方保留)。
        let row = self
            .pool
            .client()
            .await?
            .query_opt(
                "SELECT id, username, password_hash, display_name, role, is_active, \
                 token_version, created_at, updated_at \
                 FROM users WHERE username = $1",
                &[&username],
            )
            .await?;
        row.as_ref().map(login_user_of).transpose()
    }

    async fn find_user(&self, id: &str) -> Result<Option<UserRow>, StoreError> {
        let id = bare_key("user", id);
        let row = self
            .pool
            .client()
            .await?
            .query_opt(
                &format!("SELECT {USER_COLS} FROM users WHERE id = $1"),
                &[&id],
            )
            .await?;
        row.as_ref().map(user_row_of).transpose()
    }

    async fn create_user(&self, row: NewUser) -> Result<UserRow, StoreError> {
        // 显式 id(迁移/种子)沿用为主键;否则 ULID(可排序)。
        // 冗余字段(username 之外的画像列)走列默认值;用户名撞
        // 唯一约束 → Err(文本带约束名)。
        let id = row.id.unwrap_or_else(new_id);
        let now = Utc::now();
        let created = self
            .pool
            .client()
            .await?
            .query_one(
                &format!(
                    "INSERT INTO users \
                     (id, username, password_hash, display_name, role, created_at, updated_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, $6) \
                     RETURNING {USER_COLS}"
                ),
                &[
                    &id,
                    &row.username,
                    &row.password_hash,
                    &row.display_name,
                    &row.role,
                    &now,
                ],
            )
            .await?;
        user_row_of(&created)
    }

    async fn update_user(
        &self,
        id: &str,
        display_name: Option<String>,
        role: Option<String>,
        is_active: Option<bool>,
        password_hash: Option<String>,
    ) -> Result<Option<UserRow>, StoreError> {
        // SET 片段按 Some 拼接(值一律绑定,不内联);改密联动
        // token_version+1(旧 JWT 全失效);
        let id = bare_key("user", id);
        let now = Utc::now();
        let mut params = Params::default();
        if let Some(value) = display_name {
            params.set("display_name", value);
        }
        if let Some(value) = role {
            params.set("role", value);
        }
        if let Some(value) = is_active {
            params.set("is_active", value);
        }
        if let Some(value) = password_hash {
            params.set("password_hash", value);
            params.raw("token_version = token_version + 1");
        }
        // updated_at 恒刷新(全 None 时也执行 UPDATE)
        params.set("updated_at", now);
        let id_param = params.push(id);
        let row = self
            .pool
            .client()
            .await?
            .query_opt(
                &format!(
                    "UPDATE users SET {} WHERE id = ${id_param} RETURNING {USER_COLS}",
                    params.set_clause()
                ),
                &params.refs(),
            )
            .await?;
        row.as_ref().map(user_row_of).transpose()
    }

    async fn list_users(
        &self,
        q: &str,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<UserRow>), StoreError> {
        // q:用户名/显示名子串过滤,大小写不敏感(查询串在应用侧转小写,
        // 列在库侧 lower();排序规则是 C.UTF-8,大小写折叠覆盖全部
        // Unicode)。total 是过滤后的总数,与 offset 无关。
        let lq = q.trim().to_lowercase();
        let mut params = Params::default();
        let filter = if lq.is_empty() {
            String::new()
        } else {
            let n = params.push(lq);
            format!(
                "WHERE strpos(lower(username), ${n}) > 0 \
                 OR strpos(lower(display_name), ${n}) > 0"
            )
        };
        let (limit_param, offset_param) = (params.push(limit), params.push(offset));
        let count_params = params.refs()[..limit_param - 1].to_vec();
        let client = self.pool.client().await?;
        let total = client
            .query_one(
                &format!("SELECT count(*) FROM users {filter}"),
                &count_params,
            )
            .await?
            .try_get::<_, i64>(0)?;
        let rows = client
            .query(
                &format!(
                    "SELECT {USER_COLS} FROM users {filter} \
                     ORDER BY created_at DESC, id DESC \
                     LIMIT ${limit_param} OFFSET ${offset_param}"
                ),
                &params.refs(),
            )
            .await?;
        let users = rows
            .iter()
            .map(user_row_of)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((total, users))
    }

    async fn count_active_admins(&self) -> Result<i64, StoreError> {
        let count = self
            .pool
            .client()
            .await?
            .query_one(
                "SELECT count(*) FROM users WHERE role = 'admin' AND is_active",
                &[],
            )
            .await?
            .try_get::<_, i64>(0)?;
        Ok(count)
    }

    async fn reset_admin_password(&self, password_hash: &str) -> Result<bool, StoreError> {
        // 目标选择:先 username='admin',没有再取最早创建的 role='admin' 用户。
        // 目标选择与更新在同一条语句里完成;没选中行 = 库中没有 admin。
        let now = Utc::now();
        let updated = self
            .pool
            .client()
            .await?
            .execute(
                "UPDATE users \
                 SET password_hash = $1, token_version = token_version + 1, updated_at = $2 \
                 WHERE id = COALESCE( \
                     (SELECT id FROM users WHERE username = 'admin' LIMIT 1), \
                     (SELECT id FROM users WHERE role = 'admin' \
                      ORDER BY created_at ASC, id ASC LIMIT 1))",
                &[&password_hash, &now],
            )
            .await?;
        Ok(updated > 0)
    }

    async fn find_api_key_by_hash(
        &self,
        key_hash: &str,
    ) -> Result<Option<ApiKeyAuthRow>, StoreError> {
        // /v1 热路径:unique_api_key_key 唯一约束点查;属主的 token_version
        // 一并取回(JWT token_version 校验口径)。行不存在/失活/过期的
        // 判定在调用方。外键保证属主必然存在。
        let row = self
            .pool
            .client()
            .await?
            .query_opt(
                "SELECT k.id, k.user_id, k.is_active, k.expires_at, u.token_version \
                 FROM api_keys k JOIN users u ON u.id = k.user_id \
                 WHERE k.key = $1 LIMIT 1",
                &[&key_hash],
            )
            .await?;
        row.as_ref().map(api_key_auth_row_of).transpose()
    }

    async fn touch_api_key_used(&self, id: &str) -> Result<(), StoreError> {
        // 60s 节流:不足 60s/刚写过不更新,
        // 避免每次请求都写库;未命中静默(尽力而为)。
        let id = bare_key("api_key", id);
        let now = Utc::now();
        self.pool
            .client()
            .await?
            .execute(
                "UPDATE api_keys SET last_used_at = $1 \
                 WHERE id = $2 \
                   AND (last_used_at IS NULL \
                        OR last_used_at <= $1::timestamptz - interval '60 seconds')",
                &[&now, &id],
            )
            .await?;
        Ok(())
    }

    async fn insert_api_key(&self, row: NewApiKey) -> Result<ApiKeyRow, StoreError> {
        // 限额列不在 NewApiKey 里,走列默认值(0),后续
        // update_api_key 可改。
        let id = row.id.unwrap_or_else(new_id);
        let user_id = bare_key("user", &row.user_id);
        let now = Utc::now();
        let created = self
            .pool
            .client()
            .await?
            .query_one(
                &format!(
                    "INSERT INTO api_keys \
                     (id, user_id, key, key_suffix, name, models, created_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7) \
                     RETURNING {API_KEY_COLS}"
                ),
                &[
                    &id,
                    &user_id,
                    &row.key_hash,
                    &row.key_suffix,
                    &row.name,
                    &models_json(row.models),
                    &now,
                ],
            )
            .await?;
        api_key_row_of(&created)
    }

    async fn update_api_key(
        &self,
        id: &str,
        owner: Option<&str>,
        patch: ApiKeyPatch,
    ) -> Result<Option<ApiKeyRow>, StoreError> {
        // 属主过滤:owner=Some 限本人的 key,未命中 → None(非 admin 跨
        // 用户 404 防存在性)。
        // expires_at:Some(None) = 清除(永不过期,写 NULL),Some(Some(t)) = 设置。
        let id = bare_key("api_key", id);
        let mut params = Params::default();
        if let Some(value) = patch.name {
            params.set("name", value);
        }
        if let Some(value) = patch.is_active {
            params.set("is_active", value);
        }
        if let Some(value) = patch.expires_at {
            params.set("expires_at", value);
        }
        if let Some(value) = patch.models {
            params.set("models", models_json(value));
        }
        if let Some(value) = patch.rate_limit_rpm {
            params.set("rate_limit_rpm", value);
        }
        if let Some(value) = patch.quota_daily_tokens {
            params.set("quota_daily_tokens", value);
        }
        if let Some(value) = patch.max_concurrent {
            params.set("max_concurrent", value);
        }
        let id_param = params.push(id);
        let owner_filter = match owner {
            Some(owner) => {
                let n = params.push(bare_key("user", owner));
                format!(" AND user_id = ${n}")
            }
            None => String::new(),
        };
        let sql = if params.sets.is_empty() {
            // 全空 patch:契约是"None = 不动",按属主条件回读现值。
            format!("SELECT {API_KEY_COLS} FROM api_keys WHERE id = ${id_param}{owner_filter}")
        } else {
            format!(
                "UPDATE api_keys SET {} WHERE id = ${id_param}{owner_filter} \
                 RETURNING {API_KEY_COLS}",
                params.set_clause()
            )
        };
        let row = self
            .pool
            .client()
            .await?
            .query_opt(&sql, &params.refs())
            .await?;
        row.as_ref().map(api_key_row_of).transpose()
    }

    async fn delete_api_key(&self, id: &str, owner: Option<&str>) -> Result<bool, StoreError> {
        // 行数即是否删除;属主过滤同 update。
        let id = bare_key("api_key", id);
        let client = self.pool.client().await?;
        let deleted = match owner {
            Some(owner) => {
                client
                    .execute(
                        "DELETE FROM api_keys WHERE id = $1 AND user_id = $2",
                        &[&id, &bare_key("user", owner)],
                    )
                    .await?
            }
            None => {
                client
                    .execute("DELETE FROM api_keys WHERE id = $1", &[&id])
                    .await?
            }
        };
        Ok(deleted > 0)
    }

    async fn list_api_keys(
        &self,
        user_id: &str,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<ApiKeyRow>), StoreError> {
        // idx_api_keys_user 索引覆盖属主等值;ORDER BY created_at DESC
        // 同刻按 id 兜底。
        let user_id = bare_key("user", user_id);
        let client = self.pool.client().await?;
        let total = client
            .query_one(
                "SELECT count(*) FROM api_keys WHERE user_id = $1",
                &[&user_id],
            )
            .await?
            .try_get::<_, i64>(0)?;
        let rows = client
            .query(
                &format!(
                    "SELECT {API_KEY_COLS} FROM api_keys WHERE user_id = $1 \
                     ORDER BY created_at DESC, id DESC LIMIT $2 OFFSET $3"
                ),
                &[&user_id, &limit, &offset],
            )
            .await?;
        let keys = rows
            .iter()
            .map(api_key_row_of)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((total, keys))
    }

    // ---- JWT 复核与 /v1 认证(后补的两个读取) ----

    async fn find_login_user_by_id(&self, id: &str) -> Result<Option<LoginUser>, StoreError> {
        let id = bare_key("user", id);
        let row = self
            .pool
            .client()
            .await?
            .query_opt(
                "SELECT id, username, password_hash, display_name, role, is_active, \
                 token_version, created_at, updated_at \
                 FROM users WHERE id = $1",
                &[&id],
            )
            .await?;
        row.as_ref().map(login_user_of).transpose()
    }

    async fn find_api_key_auth(
        &self,
        key_hash: &str,
    ) -> Result<Option<ApiKeyAuthFull>, StoreError> {
        // JOIN 一次取齐 key + 属主用户。属主不存在的
        // key 行被外键排除;真有悬空行时这里也查不出来(等同无此 key)。
        let row = self
            .pool
            .client()
            .await?
            .query_opt(
                "SELECT k.id, k.user_id, k.is_active, k.expires_at, k.models, \
                        u.username, u.role, u.is_active AS user_active \
                 FROM api_keys k JOIN users u ON u.id = k.user_id \
                 WHERE k.key = $1 LIMIT 1",
                &[&key_hash],
            )
            .await?;
        row.as_ref().map(api_key_auth_full_of).transpose()
    }
}

#[cfg(test)]
mod tests {
    // 库内行为单测:每个用例一个独立的 PostgreSQL schema,断言行映射 /
    // 微元口径 / token_version 联动 / 属主过滤等库内语义,不经服务。
    use chrono::DateTime;

    use super::super::test_support::TestDb;
    use super::*;

    async fn identity_test<F, Fut>(f: F)
    where
        F: FnOnce(PgIdentity) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let db = TestDb::new("identity").await;
        f(PgIdentity::new(db.pool().clone())).await;
    }

    fn new_user(username: &str, role: &str) -> NewUser {
        NewUser {
            id: None,
            username: username.to_string(),
            password_hash: "$argon2id$v=19$m=19456,t=2,p=1$test$test".to_string(),
            display_name: format!("display-{username}"),
            role: role.to_string(),
        }
    }

    /// 该用户第一把 key 的 last_used_at(用例里只有一把)。
    async fn last_used(store: &PgIdentity, user_id: &str) -> Option<DateTime<Utc>> {
        store.list_api_keys(user_id, 10, 0).await.unwrap().1[0].last_used_at
    }

    fn new_key(user_id: &str, plain: &str) -> NewApiKey {
        NewApiKey {
            id: None,
            user_id: user_id.to_string(),
            key_hash: crate::password::hash_api_key(plain),
            key_suffix: plain[plain.len() - 4..].to_string(),
            name: plain.to_string(),
            models: vec![],
        }
    }

    #[tokio::test]
    async fn user_crud_login_and_unique() {
        identity_test(|store| async move {
            // 创建:默认值(balance=0 微元/token_version=0/is_active=true)
            let u = store.create_user(new_user("alice", "user")).await.unwrap();
            assert!(!u.id.is_empty(), "自动 ULID key");
            assert_eq!(u.id.len(), 26);
            assert!(
                u.id.chars()
                    .all(|c| c.is_ascii_digit() || c.is_ascii_uppercase()),
                "ULID 大写:{}",
                u.id
            );
            assert_eq!(u.balance_micro, 0, "余额微元整数口径");
            assert!(u.is_active);
            assert_eq!(u.role, "user");
            assert_eq!(u.display_name, "display-alice");

            // 裸 key 与全形 ID 都能定位
            let by_id = store.find_user(&u.id).await.unwrap().unwrap();
            assert_eq!(by_id.username, "alice");
            let full_form = format!("user:{}", u.id);
            let by_full = store.find_user(&full_form).await.unwrap().unwrap();
            assert_eq!(by_full.id, u.id);

            // 登录行:password_hash/token_version 齐(管理面签发 JWT 口径)
            let login = store.find_login_user("alice").await.unwrap().unwrap();
            assert_eq!(login.id, u.id);
            assert!(login.password_hash.starts_with("$argon2id$"));
            assert_eq!(login.token_version, 0);
            assert!(store.find_login_user("nobody").await.unwrap().is_none());

            // 用户名唯一约束冲突 → Err(文本带约束名)
            let err = store
                .create_user(new_user("alice", "user"))
                .await
                .expect_err("duplicate username must error");
            assert!(
                err.to_string().contains("unique_user_username"),
                "unique index error surfaced: {err}"
            );

            // 显式 id(迁移/种子路径)沿用为主键
            let explicit = store
                .create_user(NewUser {
                    id: Some("550e8400-e29b-41d4-a716-446655440000".to_string()),
                    ..new_user("legacy", "user")
                })
                .await
                .unwrap();
            assert_eq!(explicit.id, "550e8400-e29b-41d4-a716-446655440000");
            assert!(
                store
                    .find_user("550e8400-e29b-41d4-a716-446655440000")
                    .await
                    .unwrap()
                    .is_some(),
                "显式 uuid key 与查询口径一致"
            );
            // 迁移前抄下来的全形(带反引号)也能定位
            assert!(
                store
                    .find_user("user:`550e8400-e29b-41d4-a716-446655440000`")
                    .await
                    .unwrap()
                    .is_some()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn explicit_duplicate_id_is_rejected_and_leaves_the_row() {
        identity_test(|store| async move {
            let id = "550e8400-e29b-41d4-a716-446655440000";
            let first = store
                .create_user(NewUser {
                    id: Some(id.to_string()),
                    ..new_user("legacy", "user")
                })
                .await
                .unwrap();
            let err = store
                .create_user(NewUser {
                    id: Some(id.to_string()),
                    ..new_user("legacy2", "user")
                })
                .await
                .expect_err("duplicate id must error");
            assert!(err.to_string().contains("users_pkey"), "{err}");
            // 冲突的那次不落任何改动:原行原样
            let kept = store.find_user(id).await.unwrap().unwrap();
            assert_eq!(kept.username, "legacy");
            assert_eq!(kept.created_at, first.created_at);
        })
        .await;
    }

    #[tokio::test]
    async fn update_user_semantics_and_token_version() {
        identity_test(|store| async move {
            let u = store.create_user(new_user("bob", "user")).await.unwrap();

            // 普通字段更新:updated_at 刷新,token_version 不动
            let updated = store
                .update_user(&u.id, Some("Bob B".to_string()), None, None, None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(updated.display_name, "Bob B");
            assert!(
                store
                    .find_login_user("bob")
                    .await
                    .unwrap()
                    .unwrap()
                    .token_version
                    == 0,
                "非改密更新不递增 token_version"
            );
            assert!(updated.updated_at >= u.updated_at);

            // 改密联动 token_version+1(旧 JWT 全失效)
            let updated = store
                .update_user(
                    &u.id,
                    None,
                    Some("admin".to_string()),
                    Some(false),
                    Some("$argon2id$v=19$new$new".to_string()),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                store
                    .find_login_user("bob")
                    .await
                    .unwrap()
                    .unwrap()
                    .token_version,
                1,
                "改密后 token_version+1"
            );
            assert_eq!(updated.role, "admin");
            assert!(!updated.is_active);

            // 未命中 → None
            assert!(
                store
                    .update_user("does-not-exist", Some("x".to_string()), None, None, None)
                    .await
                    .unwrap()
                    .is_none()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn list_users_filter_pagination_order() {
        identity_test(|store| async move {
            for name in ["carol", "alan", "alice", "dave"] {
                store.create_user(new_user(name, "user")).await.unwrap();
            }

            // q 过滤:用户名/显示名子串,大小写不敏感
            let (total, page) = store.list_users("AL", 10, 0).await.unwrap();
            assert_eq!(total, 2, "alan + alice(display-*al*)");
            let names: Vec<_> = page.iter().map(|u| u.username.clone()).collect();
            assert!(names.contains(&"alan".to_string()));
            assert!(names.contains(&"alice".to_string()));

            // display_name 命中:display-dave
            let (total, _) = store.list_users("display-dave", 10, 0).await.unwrap();
            assert_eq!(total, 1);

            // 空串 = 全量 + 分页
            let (total, page) = store.list_users("", 2, 0).await.unwrap();
            assert_eq!(total, 4);
            assert_eq!(page.len(), 2);
            let (_, page2) = store.list_users("", 2, 2).await.unwrap();
            assert_eq!(page2.len(), 2);
            // ORDER BY created_at DESC:后创建的在前(创建顺序固定)
            assert_eq!(page[0].username, "dave");
            assert_eq!(page[1].username, "alice");
            // 翻过末页:页为空,total 仍是总数
            let (total, page3) = store.list_users("", 2, 4).await.unwrap();
            assert_eq!(total, 4);
            assert!(page3.is_empty());
            // 查询串两侧空白不算;非 ASCII 的大小写折叠在库侧完成
            let (total, _) = store.list_users("  DAVE  ", 10, 0).await.unwrap();
            assert_eq!(total, 1);
        })
        .await;
    }

    #[tokio::test]
    async fn admin_count_and_reset_paths() {
        identity_test(|store| async move {
            // 无 admin → false(不报错)
            assert_eq!(store.count_active_admins().await.unwrap(), 0);
            assert!(!store.reset_admin_password("h1").await.unwrap());

            // 早创建的 role=admin(无 username=admin)
            let early = store.create_user(new_user("root1", "admin")).await.unwrap();
            let _late = store.create_user(new_user("root2", "admin")).await.unwrap();
            assert_eq!(store.count_active_admins().await.unwrap(), 2);

            // fallback:最早创建的 admin 拿到重置 + token_version+1
            assert!(store.reset_admin_password("h2").await.unwrap());
            let after = store.find_login_user("root1").await.unwrap().unwrap();
            assert_eq!(after.password_hash, "h2");
            assert_eq!(after.token_version, 1);
            let untouched = store.find_login_user("root2").await.unwrap().unwrap();
            assert_eq!(untouched.token_version, 0);

            // username='admin' 优先于更早的 role=admin
            let named = store.create_user(new_user("admin", "admin")).await.unwrap();
            assert!(store.reset_admin_password("h3").await.unwrap());
            let named_after = store.find_login_user("admin").await.unwrap().unwrap();
            assert_eq!(named_after.password_hash, "h3");
            assert_eq!(named_after.token_version, 1);
            assert_ne!(named.id, early.id);

            // 停用不计数(root1/root2 仍活跃,named 已停)
            store
                .update_user(&named.id, None, None, Some(false), None)
                .await
                .unwrap();
            assert_eq!(store.count_active_admins().await.unwrap(), 2);
        })
        .await;
    }

    #[tokio::test]
    async fn api_key_hash_lookup_touch_and_expiry() {
        identity_test(|store| async move {
            let u = store.create_user(new_user("kim", "user")).await.unwrap();
            let hash = crate::password::hash_api_key("sk-plain-secret");
            let k = store
                .insert_api_key(NewApiKey {
                    id: None,
                    user_id: u.id.clone(),
                    key_hash: hash.clone(),
                    key_suffix: "cret".to_string(),
                    name: "k1".to_string(),
                    models: vec!["gpt-4o".to_string(), "claude-*".to_string()],
                })
                .await
                .unwrap();
            assert_eq!(k.user_id, u.id, "属主链接读侧解析为裸 key");
            assert_eq!(k.key_suffix, "cret");
            assert_eq!(k.models, vec!["gpt-4o".to_string(), "claude-*".to_string()]);
            assert!(k.expires_at.is_none());
            assert!(k.last_used_at.is_none());
            assert_eq!(
                (k.rate_limit_rpm, k.quota_daily_tokens, k.max_concurrent),
                (0, 0, 0)
            );

            // 热路径点查:哈希口径不变(sha256 hex),token_version 经属主取回
            let hit = store.find_api_key_by_hash(&hash).await.unwrap().unwrap();
            assert_eq!(hit.id, k.id);
            assert_eq!(hit.user_id, u.id);
            assert!(hit.is_active);
            assert_eq!(hit.token_version, 0);
            assert!(store.find_api_key_by_hash(&hash).await.unwrap().is_some());
            assert!(
                store
                    .find_api_key_by_hash(&crate::password::hash_api_key("sk-other"))
                    .await
                    .unwrap()
                    .is_none()
            );

            // touch:60s 节流内首次落 last_used_at
            store.touch_api_key_used(&k.id).await.unwrap();
            let (total, page) = store.list_api_keys(&u.id, 10, 0).await.unwrap();
            assert_eq!(total, 1);
            assert!(page[0].last_used_at.is_some());

            // expires_at 设置/清除(Some(None) = 永不过期)。时刻取到微秒:
            // PostgreSQL 的时间列就是微秒精度,驱动写入时截掉更细的部分。
            let exp = Utc::now() + chrono::Duration::hours(24);
            let exp =
                exp - chrono::Duration::nanoseconds(i64::from(exp.timestamp_subsec_nanos() % 1000));
            let updated = store
                .update_api_key(
                    &k.id,
                    None,
                    ApiKeyPatch {
                        expires_at: Some(Some(exp)),
                        rate_limit_rpm: Some(600),
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(updated.expires_at, Some(exp));
            assert_eq!(updated.rate_limit_rpm, 600);

            let cleared = store
                .update_api_key(
                    &k.id,
                    None,
                    ApiKeyPatch {
                        expires_at: Some(None),
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
                .unwrap();
            assert!(cleared.expires_at.is_none(), "Some(None) 清除过期时刻");

            // 认证行回读的过期时刻与库内一致
            let hit = store.find_api_key_by_hash(&hash).await.unwrap().unwrap();
            assert!(hit.expires_at.is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn api_key_owner_filter_update_delete_list() {
        identity_test(|store| async move {
            let alice = store.create_user(new_user("alice", "user")).await.unwrap();
            let mallory = store
                .create_user(new_user("mallory", "user"))
                .await
                .unwrap();
            let mk = |user: &str, name: &str| NewApiKey {
                id: None,
                user_id: user.to_string(),
                key_hash: crate::password::hash_api_key(&format!("sk-{name}")),
                key_suffix: name[..2].to_string(),
                name: name.to_string(),
                models: vec![],
            };
            let a1 = store
                .insert_api_key(mk(&alice.id, "alicek1"))
                .await
                .unwrap();
            let a2 = store
                .insert_api_key(mk(&alice.id, "alicek2"))
                .await
                .unwrap();
            let _m1 = store
                .insert_api_key(mk(&mallory.id, "malkey1"))
                .await
                .unwrap();

            // 属主错误 → 未命中 None(404 防存在性)
            assert!(
                store
                    .update_api_key(
                        &a1.id,
                        Some(&mallory.id),
                        ApiKeyPatch {
                            name: Some("hijack".to_string()),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap()
                    .is_none()
            );
            // 无属主(admin 口径)可改
            let ok = store
                .update_api_key(
                    &a1.id,
                    None,
                    ApiKeyPatch {
                        name: Some("renamed".to_string()),
                        is_active: Some(false),
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(ok.name, "renamed");
            assert!(!ok.is_active);

            // 删除:属主错误 false,正确属主 true,admin 口径 true
            assert!(
                !store
                    .delete_api_key(&a2.id, Some(&mallory.id))
                    .await
                    .unwrap()
            );
            assert!(store.delete_api_key(&a2.id, Some(&alice.id)).await.unwrap());
            assert!(store.delete_api_key(&a1.id, None).await.unwrap());
            assert!(
                !store.delete_api_key(&a1.id, None).await.unwrap(),
                "已删再删 false"
            );

            // 列表只看属主,total 与行数一致
            let (total, page) = store.list_api_keys(&alice.id, 10, 0).await.unwrap();
            assert_eq!(total, 0);
            assert!(page.is_empty());
            let (total, page) = store.list_api_keys(&mallory.id, 10, 0).await.unwrap();
            assert_eq!(total, 1);
            assert_eq!(page[0].name, "malkey1");
        })
        .await;
    }

    #[tokio::test]
    async fn api_key_hash_unique_conflict() {
        identity_test(|store| async move {
            let u = store.create_user(new_user("uniq", "user")).await.unwrap();
            let row = new_key(&u.id, "sk-same");
            store.insert_api_key(row.clone()).await.unwrap();
            let err = store
                .insert_api_key(row)
                .await
                .expect_err("duplicate key hash must error");
            assert!(
                err.to_string().contains("unique_api_key_key"),
                "unique index error surfaced: {err}"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn login_by_id_and_full_auth_row() {
        identity_test(|store| async move {
            let u = store.create_user(new_user("ada", "admin")).await.unwrap();
            let hash = crate::password::hash_api_key("sk-ada");
            let k = store
                .insert_api_key(NewApiKey {
                    models: vec!["m1".to_string(), "m2".to_string()],
                    ..new_key(&u.id, "sk-ada")
                })
                .await
                .unwrap();

            let by_id = store.find_login_user_by_id(&u.id).await.unwrap().unwrap();
            assert_eq!(by_id.id, u.id);
            assert_eq!(by_id.username, "ada");
            assert_eq!(by_id.role, "admin");
            assert_eq!(
                store
                    .find_login_user_by_id(&format!("user:{}", u.id))
                    .await
                    .unwrap()
                    .unwrap()
                    .id,
                u.id
            );
            assert!(
                store
                    .find_login_user_by_id("does-not-exist")
                    .await
                    .unwrap()
                    .is_none()
            );

            let auth = store.find_api_key_auth(&hash).await.unwrap().unwrap();
            assert_eq!(auth.key_id, k.id);
            assert_eq!(auth.user_id, u.id);
            assert!(auth.key_active);
            assert!(auth.user_active);
            assert!(auth.expires_at.is_none());
            assert_eq!(auth.models, vec!["m1".to_string(), "m2".to_string()]);
            assert_eq!(auth.username, "ada");
            assert_eq!(auth.role, "admin");
            assert!(
                store
                    .find_api_key_auth(&crate::password::hash_api_key("sk-other"))
                    .await
                    .unwrap()
                    .is_none()
            );

            // 属主停用:行仍在,由调用方按 user_active 拒绝
            store
                .update_user(&u.id, None, None, Some(false), None)
                .await
                .unwrap();
            assert!(
                !store
                    .find_api_key_auth(&hash)
                    .await
                    .unwrap()
                    .unwrap()
                    .user_active
            );

            // 删掉用户行(外键级联删 key):认证面上这把 key 不存在了
            store
                .pool
                .client()
                .await
                .unwrap()
                .execute("DELETE FROM users WHERE id = $1", &[&u.id])
                .await
                .unwrap();
            assert!(store.find_api_key_auth(&hash).await.unwrap().is_none());
            assert!(store.find_api_key_by_hash(&hash).await.unwrap().is_none());
            let (total, page) = store.list_api_keys(&u.id, 10, 0).await.unwrap();
            assert_eq!(total, 0);
            assert!(page.is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn api_key_for_missing_user_is_rejected() {
        identity_test(|store| async move {
            let err = store
                .insert_api_key(new_key("user:ghost", "sk-ghost"))
                .await
                .expect_err("外键必须拒绝给不存在的用户建 key");
            assert!(err.to_string().contains("api_keys_user_id_fkey"), "{err}");
        })
        .await;
    }

    #[tokio::test]
    async fn touch_api_key_used_is_throttled() {
        identity_test(|store| async move {
            let u = store.create_user(new_user("touch", "user")).await.unwrap();
            let k = store
                .insert_api_key(new_key(&u.id, "sk-touch"))
                .await
                .unwrap();

            // 首次:空值落时间
            store.touch_api_key_used(&k.id).await.unwrap();
            let first = last_used(&store, &u.id)
                .await
                .expect("首次 touch 落 last_used_at");

            // 60s 内再 touch:不写(同一个值)
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            store.touch_api_key_used(&k.id).await.unwrap();
            assert_eq!(
                last_used(&store, &u.id).await,
                Some(first),
                "节流窗口内不刷新"
            );

            // 把 last_used_at 拨回 61s 前:再 touch 就刷新
            let stale = Utc::now() - chrono::Duration::seconds(61);
            store
                .pool
                .client()
                .await
                .unwrap()
                .execute(
                    "UPDATE api_keys SET last_used_at = $1 WHERE id = $2",
                    &[&stale, &k.id],
                )
                .await
                .unwrap();
            let before = Utc::now();
            store.touch_api_key_used(&k.id).await.unwrap();
            let refreshed = last_used(&store, &u.id).await.unwrap();
            assert!(
                refreshed >= before && refreshed <= Utc::now(),
                "{refreshed}"
            );

            // 未命中的 id 静默(尽力而为)
            store
                .touch_api_key_used("api_key:does-not-exist")
                .await
                .unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn api_key_patch_limit_columns_and_empty_patch() {
        identity_test(|store| async move {
            let alice = store.create_user(new_user("alice", "user")).await.unwrap();
            let mallory = store
                .create_user(new_user("mallory", "user"))
                .await
                .unwrap();
            // 属主给全形也认
            let k = store
                .insert_api_key(new_key(&format!("user:{}", alice.id), "sk-patch"))
                .await
                .unwrap();
            assert_eq!(k.user_id, alice.id);

            // 限额三列是 bigint:接口给多大的 i64 都原样往返,不截断
            let big = 9_000_000_000_000_i64;
            let updated = store
                .update_api_key(
                    &k.id,
                    Some(&format!("user:{}", alice.id)),
                    ApiKeyPatch {
                        quota_daily_tokens: Some(big),
                        rate_limit_rpm: Some(i64::from(i32::MAX) + 1),
                        max_concurrent: Some(7),
                        models: Some(vec!["only-this".to_string()]),
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(updated.quota_daily_tokens, big);
            assert_eq!(updated.rate_limit_rpm, i64::from(i32::MAX) + 1);
            assert_eq!(updated.max_concurrent, 7);
            assert_eq!(updated.models, vec!["only-this".to_string()]);
            let kept = store.list_api_keys(&alice.id, 10, 0).await.unwrap().1[0].clone();
            assert_eq!(kept.rate_limit_rpm, i64::from(i32::MAX) + 1);
            assert_eq!(kept.quota_daily_tokens, big);

            // 全空 patch:不动任何列,按属主条件回读现值
            assert!(
                store
                    .update_api_key(&k.id, Some(&mallory.id), ApiKeyPatch::default())
                    .await
                    .unwrap()
                    .is_none(),
                "属主不符 → None"
            );
            let same = store
                .update_api_key(
                    &format!("api_key:{}", k.id),
                    Some(&alice.id),
                    ApiKeyPatch::default(),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(same.quota_daily_tokens, big);
            assert!(
                store
                    .update_api_key("does-not-exist", None, ApiKeyPatch::default())
                    .await
                    .unwrap()
                    .is_none()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn concurrent_same_username_creates_one_row() {
        identity_test(|store| async move {
            let mut tasks = Vec::new();
            for _ in 0..8 {
                let store = store.clone();
                tasks.push(tokio::spawn(async move {
                    store
                        .create_user(new_user("same", "user"))
                        .await
                        .map(|u| u.id)
                }));
            }
            let mut created = Vec::new();
            let mut rejected = 0;
            for task in tasks {
                match task.await.unwrap() {
                    Ok(id) => created.push(id),
                    Err(e) => {
                        assert!(e.to_string().contains("unique_user_username"), "{e}");
                        rejected += 1;
                    }
                }
            }
            assert_eq!(created.len(), 1, "并发建同名用户只成功一个");
            assert_eq!(rejected, 7);
            assert_eq!(store.list_users("same", 100, 0).await.unwrap().0, 1);
        })
        .await;
    }

    #[tokio::test]
    async fn concurrent_same_key_hash_creates_one_row() {
        identity_test(|store| async move {
            let u = store.create_user(new_user("uniq", "user")).await.unwrap();
            let mut tasks = Vec::new();
            for _ in 0..8 {
                let store = store.clone();
                let user_id = u.id.clone();
                tasks.push(tokio::spawn(async move {
                    store
                        .insert_api_key(new_key(&user_id, "sk-race"))
                        .await
                        .map(|k| k.id)
                }));
            }
            let mut created = Vec::new();
            let mut rejected = 0;
            for task in tasks {
                match task.await.unwrap() {
                    Ok(id) => created.push(id),
                    Err(e) => {
                        assert!(e.to_string().contains("unique_api_key_key"), "{e}");
                        rejected += 1;
                    }
                }
            }
            assert_eq!(created.len(), 1, "并发建同哈希的 key 只成功一个");
            assert_eq!(rejected, 7);
            assert_eq!(store.list_api_keys(&u.id, 100, 0).await.unwrap().0, 1);
        })
        .await;
    }

    #[tokio::test]
    async fn concurrent_password_changes_each_bump_token_version() {
        identity_test(|store| async move {
            let u = store.create_user(new_user("flip", "user")).await.unwrap();
            let mut tasks = Vec::new();
            for i in 0..6 {
                let store = store.clone();
                let id = u.id.clone();
                tasks.push(tokio::spawn(async move {
                    store
                        .update_user(&id, None, None, None, Some(format!("$argon2id$v=19$h{i}")))
                        .await
                        .unwrap()
                        .unwrap();
                }));
            }
            for task in tasks {
                task.await.unwrap();
            }
            // +1 在 SQL 里原子完成:并发改 6 次密就是 6,不丢更新
            let after = store.find_login_user("flip").await.unwrap().unwrap();
            assert_eq!(after.token_version, 6);
        })
        .await;
    }
}
