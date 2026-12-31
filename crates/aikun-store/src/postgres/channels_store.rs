//! # PostgreSQL 渠道域实现
//!
//! 负责的表:`providers`(渠道 + 健康 / EMA 字段)、`model_health`、
//! `proxies`、`proxy_tasks`、`settings`(各渠道的活动计划等运行参数)、
//! `zcode_oauth`、`zcode_accounts`。设计与取舍见
//! `docs/postgres-migration.md`,写 SQL 的约定见 `postgres/mod.rs` 文件头。
//!
//! ## 契约要点(调用方依赖的行为)
//!
//! * 返回的 [`Provider`] 的 `api_key` 保持**库内
//!   密文形态**(`enc:v1:…`),由选中后的调用方解密一次(快照与解密职责
//!   分离);`models` / `model_mapping` / `protocols` 是紧凑 JSON 字符串
//!   (registry 契约),库里存 jsonb,行映射时转换一次。
//! * 写 JSON 字符串时:`models` / `protocols` 不是字符串数组(含解析不出)
//!   ⇒ 按空集落库,`model_mapping` 解析不出 ⇒ `{}`(与域侧读取的
//!   `unwrap_or_default` 同口径);`model_mapping` 是合法 JSON 但不是对象
//!   ⇒ 拒绝(旧库靠列类型挡下,这里在落库前判)。
//! * `provider_type` 列**保留**(openapi.yaml 冻结契约 required 字段),
//!   不因"看起来被 protocols 取代"而删。
//! * EMA / 健康字段(latency_ms / error_rate / health_status /
//!   consecutive_failures / disabled_reason / last_health_check)保留在渠道
//!   行上——拓扑快照单次读取 + 令牌聚合单表完成。
//! * 拓扑缓存令牌 `topology_token` = `行数 | 最大 updated_at | unhealthy
//!   行数`。**EMA 热路径写(不带禁用的 `record_channel_result`、
//!   `record_health_ping`、`record_attempt`)不 bump updated_at**,避免每条
//!   请求触发全量重载;自动禁用写与管理端 CRUD 写都 bump(令牌立即可见)。
//! * `record_attempt` 是一条在库内算 EMA 与连败计数的原子 UPDATE:读-改-写
//!   会丢并发更新。
//! * 加密 / 哈希沿用 [`KeyCipher`] 与
//!   [`hash_api_key`](crate::password::hash_api_key)(key_hash = sha256(明文)
//!   十六进制);密文与 KeyCipher 派生一致,迁移免重加密。空 key 的密文照
//!   落库,key_hash 为空串、不参与查重。
//! * 渠道侧表(`model_health` / `proxy_tasks` / `zcode_oauth` /
//!   `zcode_accounts`)对渠道行有外键:删渠道时由数据库级联清理,给不存在
//!   的渠道写侧表会被拒。`channel_affinity` 的残留行由选路时自然失效,
//!   不在此清理。

use aikun_channels::Provider;
use chrono::{DateTime, Utc};
use serde_json::Value as Json;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

use super::{PgPool, ts};
use crate::crypto::KeyCipher;
use crate::{CacheToken, StoreError};

/// 代理池新建行(id 由实现生成)。
#[derive(Debug, Clone)]
pub struct NewProxyRow {
    pub name: String,
    pub url: String,
    pub note: String,
}

/// 代理池部分更新。`None` 表示该列不改。
#[derive(Debug, Clone, Default)]
pub struct ProxyUpdate {
    pub name: Option<String>,
    pub url: Option<String>,
    pub note: Option<String>,
}

/// 代理池行(渠道 proxy_url 引用其 URL 值,不外键)。
#[derive(Debug, Clone)]
pub struct ProxyRow {
    pub id: String,
    pub name: String,
    /// socks5:// socks5h:// http:// https://(schema 校验在 admin 层)。
    pub url: String,
    pub note: String,
}

/// 反代应用任务快照(覆盖式,每渠道每任务一行)。
#[derive(Debug, Clone)]
pub struct ProxyTaskRow {
    pub provider_id: String,
    pub task_type: String,
    /// RFC3339。由存储盖写入时刻,入参值不落库。
    pub last_run_at: String,
    /// manual / oauth / auto。
    pub source: String,
    pub claimed: Vec<String>,
    pub skipped: Vec<String>,
    pub problems: Vec<String>,
}

/// zcode 渠道的账号信息缓存快照(每渠道一行;POST 获取即覆盖,
/// GET 读——详情窗口先显缓存再按需拉新)。info 为序列化 JSON。
#[derive(Debug, Clone)]
pub struct ZcodeAccountRow {
    pub provider_id: String,
    /// ZcodeAccountInfo 的 JSON 序列化(原样透传)。
    pub info: String,
    /// RFC3339。由存储盖写入时刻,入参值不落库。
    pub fetched_at: String,
}

/// zcode 渠道的 OAuth 家族业务 token(每渠道一行;monitor 域订阅与
/// 5h/周额度查询的凭证。token 为库内密文——admin 层 KeyCipher 加密,
/// store 只存不解)。
#[derive(Debug, Clone)]
pub struct ZcodeOauthRow {
    pub provider_id: String,
    /// enc:v1: 密文。
    pub business_token: String,
    /// RFC3339。由存储盖写入时刻,入参值不落库。
    pub refreshed_at: String,
}

/// 渠道域能力:async trait(实现以 `Arc<dyn ChannelStore>` 装配)。
#[async_trait::async_trait]
pub trait ChannelStore: Send + Sync {
    /// 全部启用渠道(is_active = true),含健康度/EMA 字段库内现值;
    /// `Provider.api_key` 为密文形态(见文件头)。
    async fn active_channels(&self) -> Result<Vec<Provider>, StoreError>;

    /// 渠道拓扑缓存令牌(见文件头令牌口径)。
    async fn topology_token(&self) -> Result<CacheToken, StoreError>;

    /// 单渠道读取(管理面 PATCH 回读/探测路径)。
    async fn get_provider(&self, id: &str) -> Result<Option<Provider>, StoreError>;

    /// 渠道列表(is_active 过滤,q 名字模糊;ORDER BY created_at DESC),
    /// 返回 (total, 页)。
    async fn list_providers(
        &self,
        q: &str,
        active_only: Option<bool>,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<Provider>), StoreError>;

    /// 创建渠道(api_key 落库前经 KeyCipher 加密、key_hash = sha256 明文)。
    async fn create_provider(&self, row: NewProvider) -> Result<Provider, StoreError>;

    /// 部分更新(管理面 PATCH;updated_at 必须 bump)。返回更新后的行。
    async fn update_provider(
        &self,
        id: &str,
        patch: ProviderPatch,
    ) -> Result<Option<Provider>, StoreError>;

    /// 删除渠道;model_health 与按渠道挂的侧表(proxy_tasks / zcode_oauth /
    /// zcode_accounts)由外键级联清理。channel_affinity 的残留行由选路时
    /// 自然失效,不在此清理。
    async fn delete_provider(&self, id: &str) -> Result<bool, StoreError>;

    /// 批量创建(逐条结果,成败全在返回值;重复检测 = key_hash 点查,
    /// `idx_providers_key_hash` 索引)。
    async fn create_providers_batch(
        &self,
        rows: Vec<NewProvider>,
    ) -> Vec<Result<Provider, StoreError>>;

    /// 按 key_hash 查已存在的渠道(跨批次重复检测)。
    async fn find_by_key_hash(&self, key_hash: &str) -> Result<Vec<Provider>, StoreError>;

    /// 健康检查/请求结果回写(EMA 字段;consecutive_failures 达阈值时
    /// 自动禁用 + disabled_reason,阈值判定在调用方,这里只落值)。
    async fn record_channel_result(
        &self,
        id: &str,
        latency_ms: f64,
        error_rate: f64,
        health_status: &str,
        consecutive_failures: i32,
        disabled_reason: Option<&str>,
    ) -> Result<(), StoreError>;

    /// 写入渠道冷却(限流 / 额度不足)。只改冷却运行态,不改 is_active;
    /// 恒 bump updated_at,让拓扑快照下一请求重建。到期后选路自动恢复。
    /// `cooldown_failures`: `Some(n)` 同时写入连续失败次数(失败驱动冷却);
    /// `None` 保持现值(容量耗尽等主动冷却不改退避计数)。
    async fn set_provider_cooldown(
        &self,
        id: &str,
        kind: &str,
        until: chrono::DateTime<chrono::Utc>,
        reason: &str,
        cooldown_failures: Option<i32>,
    ) -> Result<(), StoreError>;

    /// 手动解除冷却(管理端);恒 bump updated_at。
    async fn clear_provider_cooldown(&self, id: &str) -> Result<(), StoreError>;

    /// 清掉已到期的冷却(后台健康巡检每轮调用);返回到期清理的渠道数。
    async fn clear_expired_provider_cooldowns(&self, now: &str) -> Result<u64, StoreError>;

    /// 自动禁用的渠道(is_active=false 且 disabled_reason 非空):健康巡检也
    /// 探测它们,恢复健康时自动重新启用。手动禁用(disabled_reason 为空)
    /// 不在此列,不会被自动恢复。
    async fn auto_disabled_channels(&self) -> Result<Vec<Provider>, StoreError>;

    /// 自动恢复:把自动禁用的渠道重新启用并清掉禁用原因 / 连败 / 冷却。
    /// 返回是否真的改了行(并发下已被人工启用 / 删除 / 手动禁用则 false)。
    async fn recover_auto_disabled_channel(&self, id: &str) -> Result<bool, StoreError>;

    /// 模型级健康 UPSERT(主键 (provider_id, model))。
    async fn upsert_model_health(&self, row: ModelHealthRow) -> Result<(), StoreError>;

    /// 清掉渠道下已不在模型清单里的模型的健康记录,返回删除的行数
    /// (模型清单变更时由 [`Self::apply_provider_patch`] 自动调用)。
    async fn prune_model_health(
        &self,
        provider_id: &str,
        keep_models: &[String],
    ) -> Result<u64, StoreError>;

    /// 某渠道的全部模型健康;渠道删除前的清理也用它拿 id 集。
    async fn list_model_health(&self, provider_id: &str)
    -> Result<Vec<ModelHealthRow>, StoreError>;

    /// 模型健康分页(None = 全部渠道;ORDER BY provider, model 稳定序,
    /// 管理面列表口径)。返回 (total, 页)。
    async fn list_model_health_scoped(
        &self,
        provider_id: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<ModelHealthRow>), StoreError>;

    // ---- 请求路径与管理面装配所需的方法 ----

    /// 后台健康循环的 ping 写回:**只**更新 health_status 与
    /// last_health_check——ping 延迟不代表真实请求延迟,不得覆盖选路
    /// EMA 的 latency_ms。不 bump updated_at
    /// (令牌口径同 EMA 写)。
    async fn record_health_ping(&self, id: &str, status: &str) -> Result<(), StoreError>;

    /// 账号信息快照写入(UPSERT),同时把解析出的积分回写 providers.credit_balance
    /// (选路闸门读这一列)。credits 为 None 时不动该列。
    async fn upsert_account_info(
        &self,
        provider_id: &str,
        payload: &serde_json::Value,
        credits: Option<f64>,
    ) -> Result<(), StoreError>;

    /// 读上次落库的账号信息;没抓过返回 None。
    async fn find_account_info(
        &self,
        provider_id: &str,
    ) -> Result<Option<AccountInfoRow>, StoreError>;

    /// EMA 读侧:请求路径回写前读当前 (latency_ms, error_rate,
    /// consecutive_failures),调用侧按旧 SQL 公式算好新值经
    /// [`ChannelStore::record_channel_result`] 落库(读-算-写两往返,
    /// fire-and-forget 路径可接受;并发丢一次更新只影响平滑指标的
    /// 瞬时精度,不影响健康判定与自动禁用的阈值语义)。
    async fn provider_metrics(&self, id: &str) -> Result<Option<ProviderMetrics>, StoreError>;

    /// 请求路径的健康回写:**单条 UPDATE 在库内算 EMA 与连败计数**,返回回写后的
    /// 连败计数与健康态(自动禁用的阈值判定用它,不必再读一次)。取代「provider_metrics
    /// 读 → Rust 算 → record_channel_result 写」的读-算-写:并发失败曾互相覆盖计数,
    /// 连败到了阈值却没禁用;一次失败也只落一次库。口径与旧公式逐值一致:
    /// * `latency_ms`:首次直接取本次,否则 `*0.9 + 本次*0.1`;
    /// * `error_rate`:上游失败 `*0.95 + 0.05`,其余 `*0.95`;
    /// * `consecutive_failures`:成功清零;上游失败且 `counts` 时 +1;其余不动;
    /// * `health_status`:成功 → 启用中的渠道记 healthy(已禁用的不动,在途的成功
    ///   不能把刚禁用的渠道写回健康);上游失败 → degraded,已是 unhealthy 的保持
    ///   unhealthy(失败不会让渠道显得更健康);客户端错误 → 不动(坏请求不说明
    ///   渠道好坏,更不能把探测判死的渠道写回 healthy)。
    ///
    /// 不 bump updated_at(令牌口径同其它 EMA 写)。渠道不存在返回 None。
    async fn record_attempt(
        &self,
        id: &str,
        latency_ms: f64,
        result: AttemptResult,
    ) -> Result<Option<AttemptRecorded>, StoreError>;

    /// 管理面复制/编辑态回读:**密文与 key_hash 原样**(不在此加解密)。
    async fn read_provider_stored(
        &self,
        id: &str,
    ) -> Result<Option<StoredProviderConfig>, StoreError>;

    /// 管理面建行/复制(id 由调用方生成;密文与 key_hash 原样落库)。
    /// id 已存在 ⇒ Err(主键)。
    async fn insert_provider_stored(
        &self,
        id: &str,
        config: &StoredProviderConfig,
    ) -> Result<Provider, StoreError>;

    /// 管理面 PATCH(密文 key 与 key_hash 成对原样更新;Some(true)
    /// 重启用清 disabled_reason/consecutive_failures;恒 bump
    /// updated_at)。返回更新后的行;未命中 None。
    async fn apply_provider_patch(
        &self,
        id: &str,
        patch: StoredProviderPatch,
    ) -> Result<Option<Provider>, StoreError>;

    /// 管理面渠道列表的旧序:`ORDER BY priority DESC, name ASC`
    /// (+ total)。
    async fn list_providers_by_priority(
        &self,
        category: Option<&str>,
        kinds: Option<&[String]>,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<Provider>), StoreError>;

    /// 反代应用任务快照 UPSERT(主键 (provider, task_type);覆盖式,
    /// 签到/领取面板数据源)。
    async fn upsert_proxy_task(&self, row: ProxyTaskRow) -> Result<(), StoreError>;

    /// 全部任务快照(小表全量;按 task_type 过滤,None = 全部)。
    async fn list_proxy_tasks(
        &self,
        task_type: Option<&str>,
    ) -> Result<Vec<ProxyTaskRow>, StoreError>;

    /// zcode 渠道的 OAuth 业务 token UPSERT(每渠道一行;token 为 admin
    /// 层加密后的密文)。
    async fn upsert_zcode_oauth(&self, row: ZcodeOauthRow) -> Result<(), StoreError>;
    async fn update_zcode_oauth_if_current(
        &self,
        provider_id: &str,
        key_hash: &str,
        note: &str,
        token: &str,
    ) -> Result<bool, StoreError>;

    /// zcode 业务 token 读取(无则 None;解密在 admin 层)。
    async fn find_zcode_oauth(
        &self,
        provider_id: &str,
    ) -> Result<Option<ZcodeOauthRow>, StoreError>;

    async fn find_zcode_oauth_for_binding(
        &self,
        provider_id: &str,
        key_hash: &str,
        note: &str,
    ) -> Result<Option<ZcodeOauthRow>, StoreError>;

    /// key_hash → 渠道 id(在线登录重复建渠道时的回填定位;zcode_oauth
    /// 挂渠道行,需要 id 而非名称)。无归属 None。
    async fn find_provider_id_by_key_hash(
        &self,
        key_hash: &str,
    ) -> Result<Option<String>, StoreError>;

    /// zcode 账号信息缓存 UPSERT(POST 获取成功即覆盖刷新)。
    async fn upsert_zcode_account(&self, row: ZcodeAccountRow) -> Result<(), StoreError>;
    async fn update_zcode_account_if_current(
        &self,
        row: ZcodeAccountRow,
        key_hash: &str,
        note: &str,
    ) -> Result<bool, StoreError>;

    /// zcode 账号信息缓存读取(无则 None)。
    async fn find_zcode_account(
        &self,
        provider_id: &str,
    ) -> Result<Option<ZcodeAccountRow>, StoreError>;

    /// 代理池:新增(name/url/note;id 由实现生成)。URL 形态校验在 admin 层。
    async fn create_proxy(&self, row: NewProxyRow) -> Result<ProxyRow, StoreError>;

    /// 代理池:按 id 删除,返回是否存在。
    async fn delete_proxy(&self, id: &str) -> Result<bool, StoreError>;

    /// 代理池:部分更新。`Ok(None)` = 不存在。
    async fn update_proxy(
        &self,
        id: &str,
        patch: &ProxyUpdate,
    ) -> Result<Option<ProxyRow>, StoreError>;

    /// 代理池:按 id 读取。
    async fn find_proxy(&self, id: &str) -> Result<Option<ProxyRow>, StoreError>;

    /// 代理池:全量(小表,名称序)。
    async fn list_proxies(&self) -> Result<Vec<ProxyRow>, StoreError>;

    /// 全部渠道(含禁用)的 models 集合(计费页 price-in-use 判定;
    /// 查询失败由调用方按旧行为静默空集)。
    async fn all_channel_models(&self) -> Result<std::collections::HashSet<String>, StoreError>;

    /// key_hash 归属:已使用该 hash 的**其他**渠道名(exclude_id 排除
    /// 自身;换 key 场景)。无归属 None。
    async fn find_key_owner(
        &self,
        key_hash: &str,
        exclude_id: &str,
    ) -> Result<Option<String>, StoreError>;

    /// 运行参数读取(`settings` 表;无则 None)。各渠道的活动计划
    /// (qoder / workbuddy 的 `enabled`、minimax 的签到时刻等)存在这里。
    async fn get_setting(&self, key: &str) -> Result<Option<serde_json::Value>, StoreError>;

    /// 运行参数写入:按 key **整值覆盖**(不是逐字段合并)。
    async fn set_setting(&self, key: &str, value: &serde_json::Value) -> Result<(), StoreError>;

    /// 仅覆盖 patch 里的字段，兼容只提交部分设置的客户端。
    async fn merge_setting(
        &self,
        key: &str,
        patch: &serde_json::Value,
    ) -> Result<serde_json::Value, StoreError>;

    /// 同一个北京时间日期的同一轮活动只由一个实例执行。
    async fn try_start_activity(
        &self,
        key: &str,
        slot: &str,
        day: i64,
        at: i64,
    ) -> Result<bool, StoreError>;
}

/// EMA 读侧快照(`provider_metrics` 出参)。
#[derive(Debug, Clone, Copy, Default)]
pub struct ProviderMetrics {
    pub latency_ms: f64,
    pub error_rate: f64,
    pub consecutive_failures: i32,
}

/// 一次上游尝试对渠道健康的影响([`ChannelStore::record_attempt`] 的入参)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptResult {
    /// 请求成功。
    Success,
    /// 上游侧失败(传输错误 / 408 / 429 / 5xx)。`counts` 为真时连败计数 +1
    /// (同一请求内重试的后续尝试不重复累加;429 永不计)。
    UpstreamFailure { counts: bool },
    /// 客户端请求的错(400 / 404 / 422 等):与渠道健康无关。
    ClientError,
}

/// [`ChannelStore::record_attempt`] 的出参:库内回写后的现值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptRecorded {
    pub consecutive_failures: i32,
    pub health_status: String,
}

/// 管理面建行/复制的配置列(**密文原样**;与 aikun-admin 的
/// ProviderConfig 一一对应,id 另传)。models/mapping/protocols 是
/// JSON 字符串(域侧契约),落库转 jsonb。
#[derive(Debug, Clone, Default)]
pub struct StoredProviderConfig {
    pub name: String,
    pub provider_type: String,
    pub openai_base_url: String,
    pub anthropic_base_url: String,
    /// enc:v1: 密文(或历史明文)原样。
    pub api_key_stored: String,
    /// sha256(明文) hex;空 key 为空串。
    pub key_hash: String,
    pub models_json: String,
    pub priority: i64,
    pub weight: f64,
    pub max_retries: i64,
    pub timeout_secs: i64,
    pub proxy_url: String,
    pub model_mapping_json: String,
    pub protocols_json: String,
    pub default_protocol: String,
    pub note: String,
    pub website_url: String,
    pub channel_kind: String,
    pub balance_url: String,
    /// 每渠道限流冷却时长(秒);0 = 全局默认。
    pub rate_limit_cooldown_secs: i64,
    /// 每渠道额度不足冷却时长(秒);0 = 全局默认。
    pub quota_cooldown_secs: i64,
    /// 每渠道每日 Token 预算;0 = 不限制。
    pub daily_token_budget: i64,
    /// 每渠道每月 Token 预算;0 = 不限制。
    pub monthly_token_budget: i64,
}

/// 管理面 PATCH(Some 才进 SET;`api_key_stored`/`key_hash` 成对)。
#[derive(Debug, Clone, Default)]
pub struct StoredProviderPatch {
    pub name: Option<String>,
    pub provider_type: Option<String>,
    pub openai_base_url: Option<String>,
    pub anthropic_base_url: Option<String>,
    pub note: Option<String>,
    pub website_url: Option<String>,
    pub channel_kind: Option<String>,
    pub balance_url: Option<String>,
    pub api_key_stored: Option<String>,
    pub key_hash: Option<String>,
    pub models_json: Option<String>,
    pub priority: Option<i64>,
    pub weight: Option<f64>,
    /// Some(true) 重启用:同时清 disabled_reason / consecutive_failures。
    pub is_active: Option<bool>,
    pub max_retries: Option<i64>,
    pub timeout_secs: Option<i64>,
    pub proxy_url: Option<String>,
    pub model_mapping_json: Option<String>,
    pub protocols_json: Option<String>,
    pub default_protocol: Option<String>,
    pub rate_limit_cooldown_secs: Option<i64>,
    pub quota_cooldown_secs: Option<i64>,
    pub daily_token_budget: Option<i64>,
    pub monthly_token_budget: Option<i64>,
    /// 手动解除冷却(限流/额度不足的临时状态)。
    pub clear_cooldown: bool,
    /// 重置运行态状态(同 ProviderPatch::reset_state)。
    pub reset_state: bool,
}

/// 新建渠道(与管理面入参对齐;models/mapping/protocols 已是
/// JSON 字符串,落库前转 jsonb)。
#[derive(Debug, Clone)]
pub struct NewProvider {
    pub id: Option<String>,
    pub name: String,
    pub provider_type: String,
    pub channel_kind: String,
    pub openai_base_url: String,
    pub anthropic_base_url: String,
    /// 明文 key;落库前 KeyCipher::encrypt。
    pub api_key_plain: String,
    pub models_json: String,
    pub model_mapping_json: String,
    pub protocols_json: String,
    pub default_protocol: String,
    pub priority: i32,
    pub weight: f64,
    pub max_retries: i32,
    pub timeout_secs: i32,
    pub proxy_url: String,
    pub note: String,
    pub website_url: String,
    pub balance_url: String,
}

/// 渠道部分更新(None = 不动)。base_url 三态(None=不动/Some(Some(v)=设)/
/// Some(None)=清空)对齐管理面 PATCH 语义。
#[derive(Debug, Clone, Default)]
pub struct ProviderPatch {
    pub name: Option<String>,
    pub provider_type: Option<String>,
    pub channel_kind: Option<String>,
    pub anthropic_base_url: Option<Option<String>>,
    pub api_key_plain: Option<String>,
    pub models_json: Option<String>,
    pub model_mapping_json: Option<String>,
    pub protocols_json: Option<String>,
    pub default_protocol: Option<String>,
    pub priority: Option<i32>,
    pub weight: Option<f64>,
    pub is_active: Option<bool>,
    pub max_retries: Option<i32>,
    pub timeout_secs: Option<i32>,
    pub proxy_url: Option<String>,
    pub note: Option<String>,
    pub website_url: Option<String>,
    pub balance_url: Option<String>,
    pub rate_limit_cooldown_secs: Option<i32>,
    pub quota_cooldown_secs: Option<i32>,
    pub daily_token_budget: Option<i64>,
    pub monthly_token_budget: Option<i64>,
    /// 手动解除冷却(限流/额度不足的临时状态)。
    pub clear_cooldown: bool,
    /// 重置运行态状态:清冷却 / 连败 / 错误率 / 延迟,健康回 unknown;
    /// 自动禁用的渠道重新启用,手动禁用的保持禁用。
    pub reset_state: bool,
}

/// 渠道账号信息快照(点「刷新」时写入,详情页直接读)。
#[derive(Debug, Clone)]
pub struct AccountInfoRow {
    pub payload: serde_json::Value,
    /// 解析出的可用积分;解析不出为 None
    pub credits: Option<f64>,
    pub fetched_at: String,
}

/// 模型级健康行。
#[derive(Debug, Clone)]
pub struct ModelHealthRow {
    pub provider_id: String,
    pub model: String,
    pub status: String,
    pub latency_ms: f64,
    pub error: String,
    pub checked_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// 渠道域的 PostgreSQL 实现。
#[derive(Clone)]
pub struct PgChannels {
    pool: PgPool,
    cipher: KeyCipher,
}

impl PgChannels {
    /// cipher 与二进制的密钥同源(`AIKUN_ENCRYPTION_KEY` 派生,见 crypto.rs),
    /// 保证密文形态一致、迁移免重加密。
    pub fn new(pool: PgPool, cipher: KeyCipher) -> Self {
        Self { pool, cipher }
    }

    /// 新行 id:显式 id(迁移/复制)优先,否则 ULID(时间可排序)。
    fn new_key(explicit: &Option<String>) -> String {
        explicit
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| ulid::Ulid::new().to_string())
    }

    async fn query_providers(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Provider>, StoreError> {
        self.pool
            .client()
            .await?
            .query(sql, params)
            .await?
            .iter()
            .map(provider_from_row)
            .collect::<Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    async fn insert_values(&self, v: &ProviderValues<'_>) -> Result<Provider, StoreError> {
        let now = Utc::now();
        let row = self
            .pool
            .client()
            .await?
            .query_opt(
                INSERT_PROVIDER_SQL,
                &[
                    &v.id,
                    &v.name,
                    &v.provider_type,
                    &v.channel_kind,
                    &v.openai_base_url,
                    &v.anthropic_base_url,
                    &v.api_key,
                    &v.key_hash,
                    &v.models,
                    &v.model_mapping,
                    &v.protocols,
                    &v.default_protocol,
                    &v.priority,
                    &v.weight,
                    &v.max_retries,
                    &v.timeout_secs,
                    &v.proxy_url,
                    &v.note,
                    &v.website_url,
                    &v.balance_url,
                    &v.rate_limit_cooldown_secs,
                    &v.quota_cooldown_secs,
                    &v.daily_token_budget,
                    &v.monthly_token_budget,
                    &now,
                    &now,
                ],
            )
            .await?;
        row.as_ref()
            .map(provider_from_row)
            .transpose()?
            .ok_or_else(|| StoreError::Failed(format!("{}: 库未返回新行", v.what)))
    }

    /// 手动重启用:清自动禁用状态。
    fn clear_disable_state_on_reenable(sets: &mut SetClause, active: bool) {
        if active {
            sets.set_literal("disabled_reason = ''");
            sets.set_literal("consecutive_failures = 0");
            sets.set_literal("cooldown_until = NULL");
            sets.set_literal("cooldown_kind = ''");
            sets.set_literal("cooldown_reason = ''");
            sets.set_literal("cooldown_failures = 0");
        }
    }

    /// 重置运行态状态(管理端「重置状态」)的 SET 片段:清冷却 / 连败 /
    /// 错误率 / 延迟,健康回 unknown;自动禁用的渠道顺带重新启用,
    /// 手动禁用(is_active=false 且 disabled_reason 为空)保持禁用。
    /// 注意 SQL 的 SET 表达式都按旧行取值,所以 is_active 的 CASE 能看到
    /// 同一句里被清空前的 disabled_reason。
    fn apply_reset_state(sets: &mut SetClause) {
        sets.set_literal("cooldown_until = NULL");
        sets.set_literal("cooldown_kind = ''");
        sets.set_literal("cooldown_reason = ''");
        sets.set_literal("cooldown_failures = 0");
        sets.set_literal("disabled_reason = ''");
        sets.set_literal("consecutive_failures = 0");
        sets.set_literal("error_rate = 0");
        sets.set_literal("latency_ms = 0");
        sets.set_literal("health_status = 'unknown'");
        sets.set_literal(
            "is_active = CASE WHEN is_active = false AND disabled_reason <> '' THEN true ELSE is_active END",
        );
    }

    /// 动态 PATCH 的收尾:恒 bump updated_at,按 id 更新并回读;未命中 None。
    async fn apply_sets(
        &self,
        id: &str,
        mut sets: SetClause,
        binding_may_change: bool,
    ) -> Result<Option<Provider>, StoreError> {
        sets.set("updated_at", "timestamptz", Utc::now());
        let id_param = sets.bindings.push(id.to_string());
        let sql = format!(
            "UPDATE providers SET {} WHERE id = ${id_param} RETURNING *",
            sets.assignments.join(", ")
        );
        let bindings = sets.bindings.refs();
        let mut client = self.pool.client().await?;
        let row =
            if binding_may_change {
                let tx = client.transaction().await?;
                let before = tx.query_opt(
                "SELECT channel_kind, key_hash, note FROM providers WHERE id = $1 FOR UPDATE",
                &[&id],
            ).await?;
                let after = tx.query_opt(&sql, &bindings).await?;
                if let (Some(before), Some(after)) = (&before, &after)
                    && zcode_binding_changed(before, after)?
                {
                    tx.execute("DELETE FROM zcode_oauth WHERE provider_id = $1", &[&id])
                        .await?;
                    tx.execute("DELETE FROM zcode_accounts WHERE provider_id = $1", &[&id])
                        .await?;
                }
                tx.commit().await?;
                after
            } else {
                client.query_opt(&sql, &bindings).await?
            };
        Ok(row.as_ref().map(provider_from_row).transpose()?)
    }
}

fn zcode_binding_changed(before: &Row, after: &Row) -> Result<bool, tokio_postgres::Error> {
    let previous_kind: &str = before.try_get("channel_kind")?;
    let current_kind: &str = after.try_get("channel_kind")?;
    let zcode = aikun_channels::adapters::zcode::KIND;
    if previous_kind != zcode && current_kind != zcode {
        return Ok(false);
    }
    let domestic = |note: &str| note.trim().starts_with("[国内]");
    Ok(previous_kind != current_kind
        || before.try_get::<_, &str>("key_hash")? != after.try_get::<_, &str>("key_hash")?
        || domestic(before.try_get("note")?) != domestic(after.try_get("note")?))
}

// ---------- 内部:行映射(读侧) ----------

const INSERT_PROVIDER_SQL: &str = "
    INSERT INTO providers (
        id, name, provider_type, channel_kind, openai_base_url, anthropic_base_url,
        api_key, key_hash, models, model_mapping, protocols, default_protocol,
        priority, weight, max_retries, timeout_secs, proxy_url, note, website_url,
        balance_url, rate_limit_cooldown_secs, quota_cooldown_secs, daily_token_budget,
        monthly_token_budget, created_at, updated_at
    )
    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26)
    RETURNING *";

const MODEL_HEALTH_COLUMNS: &str = "provider_id, model, status, latency_ms, error, checked_at";

const PROXY_COLUMNS: &str = "id, name, url, note";

const PROXY_TASK_COLUMNS: &str =
    "provider_id, task_type, last_run_at, source, claimed, skipped, problems";

fn stamp(row: &Row, column: &str) -> Result<String, tokio_postgres::Error> {
    row.try_get::<_, DateTime<Utc>>(column).map(|t| ts(&t))
}

fn opt_stamp(row: &Row, column: &str) -> Result<Option<String>, tokio_postgres::Error> {
    row.try_get::<_, Option<DateTime<Utc>>>(column)
        .map(|t| t.map(|t| ts(&t)))
}

/// jsonb → 域侧 JSON 字符串(紧凑序列化)。不是数组 / 对象的值按空串
/// (域侧 parse 失败与空串语义等价)。
fn json_text(row: &Row, column: &str) -> Result<String, tokio_postgres::Error> {
    row.try_get::<_, Json>(column).map(|value| match value {
        Json::Array(_) | Json::Object(_) => value.to_string(),
        _ => String::new(),
    })
}

/// 行 → 域类型。api_key 保持库内密文形态,key_decrypt_failed 由选中后的
/// 解密方设置。
fn provider_from_row(row: &Row) -> Result<Provider, tokio_postgres::Error> {
    Ok(Provider {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        provider_type: row.try_get("provider_type")?,
        openai_base_url: row.try_get("openai_base_url")?,
        anthropic_base_url: row.try_get("anthropic_base_url")?,
        api_key: row.try_get("api_key")?,
        key_decrypt_failed: false,
        models: json_text(row, "models")?,
        priority: row.try_get("priority")?,
        weight: row.try_get("weight")?,
        is_active: row.try_get("is_active")?,
        health_status: row.try_get("health_status")?,
        latency_ms: row.try_get("latency_ms")?,
        error_rate: row.try_get("error_rate")?,
        last_health_check: opt_stamp(row, "last_health_check")?,
        max_retries: row.try_get("max_retries")?,
        timeout_secs: row.try_get("timeout_secs")?,
        proxy_url: row.try_get("proxy_url")?,
        model_mapping: json_text(row, "model_mapping")?,
        consecutive_failures: row.try_get("consecutive_failures")?,
        disabled_reason: row.try_get("disabled_reason")?,
        protocols: json_text(row, "protocols")?,
        default_protocol: row.try_get("default_protocol")?,
        note: row.try_get("note")?,
        website_url: row.try_get("website_url")?,
        channel_kind: row.try_get("channel_kind")?,
        balance_url: row.try_get("balance_url")?,
        credit_balance: row.try_get("credit_balance")?,
        cooldown_until: opt_stamp(row, "cooldown_until")?,
        cooldown_kind: row.try_get("cooldown_kind")?,
        cooldown_reason: row.try_get("cooldown_reason")?,
        cooldown_failures: row.try_get("cooldown_failures")?,
        rate_limit_cooldown_secs: row.try_get("rate_limit_cooldown_secs")?,
        quota_cooldown_secs: row.try_get("quota_cooldown_secs")?,
        daily_token_budget: row.try_get("daily_token_budget")?,
        monthly_token_budget: row.try_get("monthly_token_budget")?,
        created_at: stamp(row, "created_at")?,
        updated_at: stamp(row, "updated_at")?,
    })
}

fn model_health_from_row(row: &Row) -> Result<ModelHealthRow, tokio_postgres::Error> {
    Ok(ModelHealthRow {
        provider_id: row.try_get("provider_id")?,
        model: row.try_get("model")?,
        status: row.try_get("status")?,
        latency_ms: row.try_get("latency_ms")?,
        error: row.try_get("error")?,
        checked_at: row.try_get("checked_at")?,
    })
}

fn proxy_from_row(row: &Row) -> Result<ProxyRow, tokio_postgres::Error> {
    Ok(ProxyRow {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        url: row.try_get("url")?,
        note: row.try_get("note")?,
    })
}

fn proxy_task_from_row(row: &Row) -> Result<ProxyTaskRow, tokio_postgres::Error> {
    let strings = |column: &str| -> Result<Vec<String>, tokio_postgres::Error> {
        Ok(row
            .try_get::<_, Json>(column)?
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default())
    };
    Ok(ProxyTaskRow {
        provider_id: row.try_get("provider_id")?,
        task_type: row.try_get("task_type")?,
        last_run_at: stamp(row, "last_run_at")?,
        source: row.try_get("source")?,
        claimed: strings("claimed")?,
        skipped: strings("skipped")?,
        problems: strings("problems")?,
    })
}

fn zcode_oauth_from_row(row: &Row) -> Result<ZcodeOauthRow, tokio_postgres::Error> {
    Ok(ZcodeOauthRow {
        provider_id: row.try_get("provider_id")?,
        business_token: row.try_get("business_token")?,
        refreshed_at: stamp(row, "refreshed_at")?,
    })
}

fn zcode_account_from_row(row: &Row) -> Result<ZcodeAccountRow, tokio_postgres::Error> {
    Ok(ZcodeAccountRow {
        provider_id: row.try_get("provider_id")?,
        info: info_from_db(row.try_get("info")?),
        fetched_at: stamp(row, "fetched_at")?,
    })
}

// ---------- 内部:写侧辅助 ----------

/// JSON 文本 → 字符串数组的 jsonb 值。坏 JSON、或不是字符串数组 ⇒ 空集
/// (与域侧读取的 `unwrap_or_default` 同口径)。
fn string_array(text: &str) -> Json {
    let items: Vec<String> = serde_json::from_str(text).unwrap_or_default();
    string_json(&items)
}

fn string_json(items: &[String]) -> Json {
    Json::Array(items.iter().cloned().map(Json::String).collect())
}

/// JSON 文本 → 对象的 jsonb 值。坏 JSON ⇒ `{}`;合法 JSON 但不是对象 ⇒
/// 拒绝(列的口径是对象)。
fn object(text: &str) -> Result<Json, StoreError> {
    match serde_json::from_str(text) {
        Ok(value @ Json::Object(_)) => Ok(value),
        Ok(_) => Err(StoreError::Failed(format!(
            "model_mapping 必须是 JSON 对象: {text}"
        ))),
        Err(_) => Ok(Json::Object(Default::default())),
    }
}

/// `zcode_accounts.info`:库里是 jsonb,行类型里是 JSON 文本。对象 / 数组按
/// 文档存;其余(不是合法 JSON 的文本、标量、字符串字面量)原样包成 JSON
/// 字符串——读回时逐字还原,往返结果与旧库(原样存文本)一致。
fn info_to_db(text: &str) -> Json {
    match serde_json::from_str::<Json>(text) {
        Ok(value @ (Json::Object(_) | Json::Array(_))) => value,
        _ => Json::String(text.to_string()),
    }
}

fn info_from_db(value: Json) -> String {
    match value {
        Json::String(text) => text,
        other => other.to_string(),
    }
}

/// 管理面给的整数列以 i64 进参,列是 32 位:越界时拒绝,不截断落库。
fn narrow(column: &str, value: i64) -> Result<i32, StoreError> {
    i32::try_from(value)
        .map_err(|_| StoreError::Failed(format!("{column} 超出 32 位整数范围: {value}")))
}

/// 动态语句的绑定值:序号即 `$n`,拼 SQL 时按 [`Bindings::push`] 返回的序号引用。
#[derive(Default)]
struct Bindings {
    values: Vec<Box<dyn ToSql + Sync + Send>>,
}

impl Bindings {
    fn push(&mut self, value: impl ToSql + Sync + Send + 'static) -> usize {
        self.values.push(Box::new(value));
        self.values.len()
    }

    fn refs(&self) -> Vec<&(dyn ToSql + Sync)> {
        self.values
            .iter()
            .map(|value| value.as_ref() as &(dyn ToSql + Sync))
            .collect()
    }
}

/// 动态 UPDATE 的 SET 子句:列名是代码里的常量,值全部走绑定参数。
#[derive(Default)]
struct SetClause {
    assignments: Vec<String>,
    bindings: Bindings,
}

impl SetClause {
    fn set(
        &mut self,
        column: &str,
        sql_type: &'static str,
        value: impl ToSql + Sync + Send + 'static,
    ) {
        let n = self.bindings.push(value);
        self.assignments
            .push(format!("{column} = ${n}::{sql_type}"));
    }

    /// 不带参数的常量赋值。
    fn set_literal(&mut self, assignment: &str) {
        self.assignments.push(assignment.to_string());
    }
}

/// 建行参数(两条建行路径共用:一条先加密,一条密文由调用方给)。
struct ProviderValues<'a> {
    /// 报错时标明是哪条路径。
    what: &'static str,
    id: &'a str,
    name: &'a str,
    provider_type: &'a str,
    channel_kind: &'a str,
    openai_base_url: &'a str,
    anthropic_base_url: &'a str,
    api_key: &'a str,
    key_hash: &'a str,
    models: Json,
    model_mapping: Json,
    protocols: Json,
    default_protocol: &'a str,
    priority: i32,
    weight: f64,
    max_retries: i32,
    timeout_secs: i32,
    proxy_url: &'a str,
    note: &'a str,
    website_url: &'a str,
    balance_url: &'a str,
    rate_limit_cooldown_secs: i32,
    quota_cooldown_secs: i32,
    daily_token_budget: i64,
    monthly_token_budget: i64,
}

#[async_trait::async_trait]
impl ChannelStore for PgChannels {
    async fn active_channels(&self) -> Result<Vec<Provider>, StoreError> {
        self.query_providers(
            "SELECT * FROM providers WHERE is_active = true ORDER BY created_at, id",
            &[],
        )
        .await
    }

    async fn topology_token(&self) -> Result<CacheToken, StoreError> {
        let row = self
            .pool
            .client()
            .await?
            .query_one(
                "SELECT count(*),
                        max(updated_at),
                        count(*) FILTER (WHERE health_status = 'unhealthy')
                 FROM providers",
                &[],
            )
            .await?;
        let count: i64 = row.try_get(0)?;
        let latest: Option<DateTime<Utc>> = row.try_get(1)?;
        let unhealthy: i64 = row.try_get(2)?;
        let latest = latest.map(|t| ts(&t)).unwrap_or_default();
        Ok(CacheToken::new(format!("{count}|{latest}|{unhealthy}")))
    }

    async fn get_provider(&self, id: &str) -> Result<Option<Provider>, StoreError> {
        let row = self
            .pool
            .client()
            .await?
            .query_opt("SELECT * FROM providers WHERE id = $1", &[&id])
            .await?;
        Ok(row.as_ref().map(provider_from_row).transpose()?)
    }

    async fn list_providers(
        &self,
        q: &str,
        active_only: Option<bool>,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<Provider>), StoreError> {
        let mut filters: Vec<String> = Vec::new();
        let mut bindings = Bindings::default();
        if !q.is_empty() {
            // 两侧 lowercase 后做子串匹配(大小写不敏感)。
            let n = bindings.push(q.to_ascii_lowercase());
            filters.push(format!("strpos(lower(name), ${n}::text) > 0"));
        }
        if let Some(active) = active_only {
            let n = bindings.push(active);
            filters.push(format!("is_active = ${n}::boolean"));
        }
        let limit_param = bindings.push(limit);
        let offset_param = bindings.push(offset);
        let where_clause = if filters.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", filters.join(" AND "))
        };
        let sql = format!(
            "SELECT *, count(*) OVER () AS total FROM providers {where_clause}
             ORDER BY created_at DESC, id LIMIT ${limit_param} OFFSET ${offset_param}"
        );
        let rows = self
            .pool
            .client()
            .await?
            .query(&sql, &bindings.refs())
            .await?;
        let total = match rows.first() {
            Some(row) => row.try_get::<_, i64>("total")?,
            None => 0,
        };
        let page = rows
            .iter()
            .map(provider_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((total, page))
    }

    async fn create_provider(&self, row: NewProvider) -> Result<Provider, StoreError> {
        // 无条件加密(含空 key;与 admin insert_checked 一致)。key_hash:空 key
        // 为空串不参与查重。
        let key_hash = if row.api_key_plain.is_empty() {
            String::new()
        } else {
            crate::password::hash_api_key(&row.api_key_plain)
        };
        self.insert_values(&ProviderValues {
            what: "create provider",
            id: &Self::new_key(&row.id),
            name: &row.name,
            provider_type: &row.provider_type,
            channel_kind: &row.channel_kind,
            openai_base_url: &row.openai_base_url,
            anthropic_base_url: &row.anthropic_base_url,
            api_key: &self.cipher.encrypt(&row.api_key_plain),
            key_hash: &key_hash,
            models: string_array(&row.models_json),
            model_mapping: object(&row.model_mapping_json)?,
            protocols: string_array(&row.protocols_json),
            default_protocol: &row.default_protocol,
            priority: row.priority,
            weight: row.weight,
            max_retries: row.max_retries,
            timeout_secs: row.timeout_secs,
            proxy_url: &row.proxy_url,
            note: &row.note,
            website_url: &row.website_url,
            balance_url: &row.balance_url,
            // 渠道适配器 / 夹具建行不带冷却时长覆盖:0 = 全局默认
            // (管理面建行走 insert_provider_stored,可带覆盖值)。
            rate_limit_cooldown_secs: 0,
            quota_cooldown_secs: 0,
            daily_token_budget: 0,
            monthly_token_budget: 0,
        })
        .await
    }

    async fn update_provider(
        &self,
        id: &str,
        patch: ProviderPatch,
    ) -> Result<Option<Provider>, StoreError> {
        let binding_may_change =
            patch.api_key_plain.is_some() || patch.channel_kind.is_some() || patch.note.is_some();
        let mut sets = SetClause::default();
        if let Some(v) = patch.name {
            sets.set("name", "text", v);
        }
        if let Some(v) = patch.provider_type {
            sets.set("provider_type", "text", v);
        }
        if let Some(v) = patch.channel_kind {
            sets.set("channel_kind", "text", v);
        }
        // 三态:Some(None) = 清空,Some(Some(v)) = 设值(None = 不动)。
        if let Some(v) = patch.anthropic_base_url {
            sets.set("anthropic_base_url", "text", v.unwrap_or_default());
        }
        if let Some(plain) = patch.api_key_plain {
            // 换 key:密文与 key_hash 成对更新(同 admin PATCH)。
            let hash = if plain.is_empty() {
                String::new()
            } else {
                crate::password::hash_api_key(&plain)
            };
            sets.set("api_key", "text", self.cipher.encrypt(&plain));
            sets.set("key_hash", "text", hash);
        }
        if let Some(v) = patch.models_json {
            sets.set("models", "jsonb", string_array(&v));
        }
        if let Some(v) = patch.model_mapping_json {
            sets.set("model_mapping", "jsonb", object(&v)?);
        }
        if let Some(v) = patch.protocols_json {
            sets.set("protocols", "jsonb", string_array(&v));
        }
        if let Some(v) = patch.default_protocol {
            sets.set("default_protocol", "text", v);
        }
        if let Some(v) = patch.priority {
            sets.set("priority", "int4", v);
        }
        if let Some(v) = patch.weight {
            sets.set("weight", "float8", v);
        }
        if let Some(v) = patch.max_retries {
            sets.set("max_retries", "int4", v);
        }
        if let Some(v) = patch.timeout_secs {
            sets.set("timeout_secs", "int4", v);
        }
        if let Some(v) = patch.proxy_url {
            sets.set("proxy_url", "text", v);
        }
        if let Some(v) = patch.note {
            sets.set("note", "text", v);
        }
        if let Some(v) = patch.website_url {
            sets.set("website_url", "text", v);
        }
        if let Some(active) = patch.is_active {
            sets.set("is_active", "boolean", active);
            Self::clear_disable_state_on_reenable(&mut sets, active);
            if !active {
                // 手动禁用:清掉自动禁用原因。自动恢复只认「禁用且原因非空」,
                // 手动禁用的渠道不会被健康巡检悄悄启用。
                sets.set_literal("disabled_reason = ''");
            }
        }
        if let Some(v) = patch.rate_limit_cooldown_secs {
            sets.set("rate_limit_cooldown_secs", "int4", v);
        }
        if let Some(v) = patch.quota_cooldown_secs {
            sets.set("quota_cooldown_secs", "int4", v);
        }
        if let Some(v) = patch.daily_token_budget {
            sets.set("daily_token_budget", "int8", v);
        }
        if let Some(v) = patch.monthly_token_budget {
            sets.set("monthly_token_budget", "int8", v);
        }
        if patch.clear_cooldown {
            sets.set_literal("cooldown_until = NULL");
            sets.set_literal("cooldown_kind = ''");
            sets.set_literal("cooldown_reason = ''");
            sets.set_literal("cooldown_failures = 0");
        }
        if patch.reset_state {
            Self::apply_reset_state(&mut sets);
        }
        self.apply_sets(id, sets, binding_may_change).await
    }

    async fn delete_provider(&self, id: &str) -> Result<bool, StoreError> {
        let removed = self
            .pool
            .client()
            .await?
            .execute("DELETE FROM providers WHERE id = $1", &[&id])
            .await?;
        Ok(removed > 0)
    }

    async fn create_providers_batch(
        &self,
        rows: Vec<NewProvider>,
    ) -> Vec<Result<Provider, StoreError>> {
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            // 重复检测 = key_hash 点查(空 key 不参与)。查重失败按
            // "无重复"处理并留痕,继续建行(admin insert_checked 的
            // `.ok()` 语义)。
            let plain = row.api_key_plain.clone();
            let duplicated = if plain.is_empty() {
                false
            } else {
                match self
                    .find_by_key_hash(&crate::password::hash_api_key(&plain))
                    .await
                {
                    Ok(owners) => !owners.is_empty(),
                    Err(e) => {
                        tracing::error!("create_providers_batch: key-hash lookup failed: {e}");
                        false
                    }
                }
            };
            if duplicated {
                out.push(Err(StoreError::Failed(
                    "duplicate provider key: 该 key 已用于其他渠道".to_string(),
                )));
                continue;
            }
            out.push(self.create_provider(row).await);
        }
        out
    }

    async fn find_by_key_hash(&self, key_hash: &str) -> Result<Vec<Provider>, StoreError> {
        if key_hash.is_empty() {
            // 空 key 不参与查重(否则命中全部无 key 渠道)。
            return Ok(Vec::new());
        }
        self.query_providers(
            "SELECT * FROM providers WHERE key_hash = $1 ORDER BY created_at, id",
            &[&key_hash],
        )
        .await
    }

    async fn record_channel_result(
        &self,
        id: &str,
        latency_ms: f64,
        error_rate: f64,
        health_status: &str,
        consecutive_failures: i32,
        disabled_reason: Option<&str>,
    ) -> Result<(), StoreError> {
        // EMA/健康字段写不 bump updated_at(文件头令牌口径);自动禁用
        // 写额外置 is_active/disabled_reason 并 bump updated_at(令牌立即可见)。
        let mut sets = SetClause::default();
        sets.set("latency_ms", "float8", latency_ms);
        sets.set("error_rate", "float8", error_rate);
        sets.set("health_status", "text", health_status.to_string());
        sets.set("consecutive_failures", "int4", consecutive_failures);
        let now = Utc::now();
        sets.set("last_health_check", "timestamptz", now);
        if let Some(reason) = disabled_reason {
            sets.set_literal("is_active = false");
            sets.set("disabled_reason", "text", reason.to_string());
            sets.set("updated_at", "timestamptz", now);
        }
        let id_param = sets.bindings.push(id.to_string());
        let sql = format!(
            "UPDATE providers SET {} WHERE id = ${id_param}",
            sets.assignments.join(", ")
        );
        self.pool
            .client()
            .await?
            .execute(&sql, &sets.bindings.refs())
            .await?;
        Ok(())
    }

    async fn set_provider_cooldown(
        &self,
        id: &str,
        kind: &str,
        until: chrono::DateTime<chrono::Utc>,
        reason: &str,
        cooldown_failures: Option<i32>,
    ) -> Result<(), StoreError> {
        let now = Utc::now();
        self.pool
            .client()
            .await?
            .execute(
                "UPDATE providers SET
                     cooldown_until = $2::timestamptz,
                     cooldown_kind = $3,
                     cooldown_reason = $4,
                     cooldown_failures = COALESCE($6::int4, cooldown_failures),
                     updated_at = $5
                 WHERE id = $1",
                &[&id, &until, &kind, &reason, &now, &cooldown_failures],
            )
            .await?;
        Ok(())
    }

    async fn clear_provider_cooldown(&self, id: &str) -> Result<(), StoreError> {
        let now = Utc::now();
        self.pool
            .client()
            .await?
            .execute(
                "UPDATE providers SET
                     cooldown_until = NULL,
                     cooldown_kind = '',
                     cooldown_reason = '',
                     cooldown_failures = 0,
                     updated_at = $2
                 WHERE id = $1",
                &[&id, &now],
            )
            .await?;
        Ok(())
    }

    async fn clear_expired_provider_cooldowns(&self, now: &str) -> Result<u64, StoreError> {
        let now = chrono::DateTime::parse_from_rfc3339(now)
            .map(|t| t.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now());
        let updated = self
            .pool
            .client()
            .await?
            .execute(
                "UPDATE providers SET
                     cooldown_until = NULL,
                     cooldown_kind = '',
                     cooldown_reason = '',
                     updated_at = $1
                 WHERE cooldown_until IS NOT NULL AND cooldown_until <= $1",
                &[&now],
            )
            .await?;
        Ok(updated)
    }

    async fn auto_disabled_channels(&self) -> Result<Vec<Provider>, StoreError> {
        self.query_providers(
            "SELECT * FROM providers
             WHERE is_active = false AND disabled_reason <> ''
             ORDER BY created_at, id",
            &[],
        )
        .await
    }

    async fn recover_auto_disabled_channel(&self, id: &str) -> Result<bool, StoreError> {
        let now = Utc::now();
        let updated = self
            .pool
            .client()
            .await?
            .execute(
                "UPDATE providers SET
                     is_active = true,
                     disabled_reason = '',
                     consecutive_failures = 0,
                     health_status = 'healthy',
                     cooldown_until = NULL,
                     cooldown_kind = '',
                     cooldown_reason = '',
                     cooldown_failures = 0,
                     last_health_check = $2,
                     updated_at = $2
                 WHERE id = $1 AND is_active = false AND disabled_reason <> ''",
                &[&id, &now],
            )
            .await?;
        Ok(updated > 0)
    }

    async fn upsert_model_health(&self, row: ModelHealthRow) -> Result<(), StoreError> {
        self.pool
            .client()
            .await?
            .execute(
                "INSERT INTO model_health (provider_id, model, status, latency_ms, error, checked_at)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (provider_id, model) DO UPDATE SET
                     status = EXCLUDED.status,
                     latency_ms = EXCLUDED.latency_ms,
                     error = EXCLUDED.error,
                     checked_at = EXCLUDED.checked_at",
                &[
                    &row.provider_id,
                    &row.model,
                    &row.status,
                    &row.latency_ms,
                    &row.error,
                    &row.checked_at,
                ],
            )
            .await?;
        Ok(())
    }

    async fn prune_model_health(
        &self,
        provider_id: &str,
        keep_models: &[String],
    ) -> Result<u64, StoreError> {
        let removed = self
            .pool
            .client()
            .await?
            .execute(
                "DELETE FROM model_health
                 WHERE provider_id = $1 AND NOT (model = ANY($2))",
                &[&provider_id, &keep_models],
            )
            .await?;
        Ok(removed)
    }

    async fn list_model_health(
        &self,
        provider_id: &str,
    ) -> Result<Vec<ModelHealthRow>, StoreError> {
        let sql = format!(
            "SELECT {MODEL_HEALTH_COLUMNS} FROM model_health
             WHERE provider_id = $1 ORDER BY model"
        );
        let rows = self
            .pool
            .client()
            .await?
            .query(&sql, &[&provider_id])
            .await?;
        rows.iter()
            .map(model_health_from_row)
            .collect::<Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    async fn list_model_health_scoped(
        &self,
        provider_id: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<ModelHealthRow>), StoreError> {
        let mut bindings = Bindings::default();
        let where_clause = match provider_id.filter(|p| !p.is_empty()) {
            Some(pid) => {
                let n = bindings.push(pid.to_string());
                format!("WHERE provider_id = ${n}")
            }
            None => String::new(),
        };
        let limit_param = bindings.push(limit);
        let offset_param = bindings.push(offset);
        let sql = format!(
            "SELECT {MODEL_HEALTH_COLUMNS}, count(*) OVER () AS total FROM model_health {where_clause}
             ORDER BY provider_id, model COLLATE \"C\" LIMIT ${limit_param} OFFSET ${offset_param}"
        );
        let rows = self
            .pool
            .client()
            .await?
            .query(&sql, &bindings.refs())
            .await?;
        let total = match rows.first() {
            Some(row) => row.try_get::<_, i64>("total")?,
            None => 0,
        };
        let page = rows
            .iter()
            .map(model_health_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((total, page))
    }

    // ---- 请求路径与管理面装配所需的方法 ----

    async fn record_health_ping(&self, id: &str, status: &str) -> Result<(), StoreError> {
        // 只写 health_status + last_health_check(不碰 latency_ms/EMA,
        // 不 bump updated_at)。
        self.pool
            .client()
            .await?
            .execute(
                "UPDATE providers
                 SET health_status = $2, last_health_check = $3
                 WHERE id = $1",
                &[&id, &status, &Utc::now()],
            )
            .await?;
        Ok(())
    }

    async fn upsert_account_info(
        &self,
        provider_id: &str,
        payload: &serde_json::Value,
        credits: Option<f64>,
    ) -> Result<(), StoreError> {
        // 一条语句完成两件事:快照 UPSERT + 积分回写。分两条语句会在中间失败时
        // 留下「快照是新的、积分是旧的」,闸门读到旧值。
        self.pool
            .client()
            .await?
            .execute(
                "WITH up AS (
                     INSERT INTO provider_account_info (provider_id, payload, credits, fetched_at)
                     VALUES ($1, $2, $3, $4)
                     ON CONFLICT (provider_id) DO UPDATE
                       SET payload = EXCLUDED.payload,
                           credits = EXCLUDED.credits,
                           fetched_at = EXCLUDED.fetched_at
                     RETURNING provider_id
                 )
                 UPDATE providers
                    SET credit_balance = COALESCE($3, credit_balance),
                        -- bump updated_at:渠道拓扑快照按 (count, max(updated_at))
                        -- 判失效,不 bump 的话积分闸门要等下一次拓扑变化才生效
                        updated_at = $4
                  WHERE id = $1 AND EXISTS (SELECT 1 FROM up)",
                &[&provider_id, payload, &credits, &Utc::now()],
            )
            .await?;
        Ok(())
    }

    async fn find_account_info(
        &self,
        provider_id: &str,
    ) -> Result<Option<AccountInfoRow>, StoreError> {
        let row = self
            .pool
            .client()
            .await?
            .query_opt(
                "SELECT payload, credits, fetched_at
                   FROM provider_account_info WHERE provider_id = $1",
                &[&provider_id],
            )
            .await?;
        row.map(|r| {
            Ok(AccountInfoRow {
                payload: r.try_get("payload")?,
                credits: r.try_get("credits")?,
                fetched_at: stamp(&r, "fetched_at")?,
            })
        })
        .transpose()
    }

    async fn record_attempt(
        &self,
        id: &str,
        latency_ms: f64,
        result: AttemptResult,
    ) -> Result<Option<AttemptRecorded>, StoreError> {
        let kind = match result {
            AttemptResult::Success => "success",
            AttemptResult::UpstreamFailure { .. } => "upstream_failure",
            AttemptResult::ClientError => "client_error",
        };
        let counts = matches!(result, AttemptResult::UpstreamFailure { counts: true });
        let row = self
            .pool
            .client()
            .await?
            .query_opt(
                "UPDATE providers SET
                     latency_ms = CASE
                         WHEN latency_ms = 0 THEN $2::float8
                         ELSE latency_ms * 0.9 + $2::float8 * 0.1
                     END,
                     error_rate = CASE
                         WHEN $3::text = 'upstream_failure' THEN error_rate * 0.95 + 0.05
                         ELSE error_rate * 0.95
                     END,
                     consecutive_failures = CASE
                         WHEN $3::text = 'success' THEN 0
                         WHEN $3::text = 'upstream_failure' AND $4::boolean THEN consecutive_failures + 1
                         ELSE consecutive_failures
                     END,
                     cooldown_failures = CASE
                         WHEN $3::text = 'success' THEN 0
                         ELSE cooldown_failures
                     END,
                     health_status = CASE
                         WHEN $3::text = 'client_error' THEN health_status
                         WHEN $3::text = 'upstream_failure' THEN
                             (CASE WHEN health_status = 'unhealthy' THEN health_status ELSE 'degraded' END)
                         WHEN is_active THEN 'healthy'
                         ELSE health_status
                     END,
                     last_health_check = $5::timestamptz
                 WHERE id = $1
                 RETURNING consecutive_failures, health_status",
                &[&id, &latency_ms, &kind, &counts, &Utc::now()],
            )
            .await?;
        row.as_ref()
            .map(|row| {
                Ok(AttemptRecorded {
                    consecutive_failures: row.try_get("consecutive_failures")?,
                    health_status: row.try_get("health_status")?,
                })
            })
            .transpose()
    }

    async fn provider_metrics(&self, id: &str) -> Result<Option<ProviderMetrics>, StoreError> {
        let row = self
            .pool
            .client()
            .await?
            .query_opt(
                "SELECT latency_ms, error_rate, consecutive_failures
                 FROM providers WHERE id = $1",
                &[&id],
            )
            .await?;
        row.as_ref()
            .map(|row| {
                Ok(ProviderMetrics {
                    latency_ms: row.try_get("latency_ms")?,
                    error_rate: row.try_get("error_rate")?,
                    consecutive_failures: row.try_get("consecutive_failures")?,
                })
            })
            .transpose()
    }

    async fn read_provider_stored(
        &self,
        id: &str,
    ) -> Result<Option<StoredProviderConfig>, StoreError> {
        let row = self
            .pool
            .client()
            .await?
            .query_opt("SELECT * FROM providers WHERE id = $1", &[&id])
            .await?;
        row.as_ref()
            .map(|row| {
                Ok(StoredProviderConfig {
                    name: row.try_get("name")?,
                    provider_type: row.try_get("provider_type")?,
                    openai_base_url: row.try_get("openai_base_url")?,
                    anthropic_base_url: row.try_get("anthropic_base_url")?,
                    api_key_stored: row.try_get("api_key")?,
                    key_hash: row.try_get("key_hash")?,
                    models_json: json_text(row, "models")?,
                    priority: i64::from(row.try_get::<_, i32>("priority")?),
                    weight: row.try_get("weight")?,
                    max_retries: i64::from(row.try_get::<_, i32>("max_retries")?),
                    timeout_secs: i64::from(row.try_get::<_, i32>("timeout_secs")?),
                    proxy_url: row.try_get("proxy_url")?,
                    model_mapping_json: json_text(row, "model_mapping")?,
                    protocols_json: json_text(row, "protocols")?,
                    default_protocol: row.try_get("default_protocol")?,
                    note: row.try_get("note")?,
                    website_url: row.try_get("website_url")?,
                    channel_kind: row.try_get("channel_kind")?,
                    balance_url: row.try_get("balance_url")?,
                    rate_limit_cooldown_secs: i64::from(
                        row.try_get::<_, i32>("rate_limit_cooldown_secs")?,
                    ),
                    quota_cooldown_secs: i64::from(row.try_get::<_, i32>("quota_cooldown_secs")?),
                    daily_token_budget: row.try_get("daily_token_budget")?,
                    monthly_token_budget: row.try_get("monthly_token_budget")?,
                })
            })
            .transpose()
    }

    async fn insert_provider_stored(
        &self,
        id: &str,
        config: &StoredProviderConfig,
    ) -> Result<Provider, StoreError> {
        self.insert_values(&ProviderValues {
            what: "insert_provider_stored",
            id,
            name: &config.name,
            provider_type: &config.provider_type,
            channel_kind: &config.channel_kind,
            openai_base_url: &config.openai_base_url,
            anthropic_base_url: &config.anthropic_base_url,
            api_key: &config.api_key_stored,
            key_hash: &config.key_hash,
            models: string_array(&config.models_json),
            model_mapping: object(&config.model_mapping_json)?,
            protocols: string_array(&config.protocols_json),
            default_protocol: &config.default_protocol,
            priority: narrow("priority", config.priority)?,
            weight: config.weight,
            max_retries: narrow("max_retries", config.max_retries)?,
            timeout_secs: narrow("timeout_secs", config.timeout_secs)?,
            proxy_url: &config.proxy_url,
            note: &config.note,
            website_url: &config.website_url,
            balance_url: &config.balance_url,
            rate_limit_cooldown_secs: narrow(
                "rate_limit_cooldown_secs",
                config.rate_limit_cooldown_secs,
            )?,
            quota_cooldown_secs: narrow("quota_cooldown_secs", config.quota_cooldown_secs)?,
            daily_token_budget: config.daily_token_budget,
            monthly_token_budget: config.monthly_token_budget,
        })
        .await
    }

    async fn apply_provider_patch(
        &self,
        id: &str,
        patch: StoredProviderPatch,
    ) -> Result<Option<Provider>, StoreError> {
        let binding_may_change =
            patch.key_hash.is_some() || patch.channel_kind.is_some() || patch.note.is_some();
        // 本次若改了模型清单:先记下新清单(下面的 if let 会把字段 move 掉),
        // 更新成功后据此清掉已不在清单里的模型的健康记录。
        let new_models = patch
            .models_json
            .as_deref()
            .and_then(|v| serde_json::from_str::<Vec<String>>(v).ok());
        let mut sets = SetClause::default();
        if let Some(v) = patch.name {
            sets.set("name", "text", v);
        }
        if let Some(v) = patch.provider_type {
            sets.set("provider_type", "text", v);
        }
        if let Some(v) = patch.openai_base_url {
            sets.set("openai_base_url", "text", v);
        }
        if let Some(v) = patch.anthropic_base_url {
            sets.set("anthropic_base_url", "text", v);
        }
        if let Some(v) = patch.note {
            sets.set("note", "text", v);
        }
        if let Some(v) = patch.website_url {
            sets.set("website_url", "text", v);
        }
        if let Some(v) = patch.balance_url {
            sets.set("balance_url", "text", v);
        }
        if let Some(v) = patch.channel_kind {
            sets.set("channel_kind", "text", v);
        }
        if let Some(v) = patch.api_key_stored {
            sets.set("api_key", "text", v);
        }
        if let Some(v) = patch.key_hash {
            sets.set("key_hash", "text", v);
        }
        if let Some(v) = patch.models_json {
            sets.set("models", "jsonb", string_array(&v));
        }
        if let Some(v) = patch.model_mapping_json {
            sets.set("model_mapping", "jsonb", object(&v)?);
        }
        if let Some(v) = patch.protocols_json {
            sets.set("protocols", "jsonb", string_array(&v));
        }
        if let Some(v) = patch.default_protocol {
            sets.set("default_protocol", "text", v);
        }
        if let Some(v) = patch.priority {
            sets.set("priority", "int4", narrow("priority", v)?);
        }
        if let Some(v) = patch.weight {
            sets.set("weight", "float8", v);
        }
        if let Some(v) = patch.max_retries {
            sets.set("max_retries", "int4", narrow("max_retries", v)?);
        }
        if let Some(v) = patch.timeout_secs {
            sets.set("timeout_secs", "int4", narrow("timeout_secs", v)?);
        }
        if let Some(v) = patch.proxy_url {
            sets.set("proxy_url", "text", v);
        }
        if let Some(active) = patch.is_active {
            sets.set("is_active", "boolean", active);
            Self::clear_disable_state_on_reenable(&mut sets, active);
            if !active {
                // 手动禁用:清自动禁用原因(自动恢复只认「禁用且原因非空」)
                sets.set_literal("disabled_reason = ''");
            }
        }
        if let Some(v) = patch.rate_limit_cooldown_secs {
            sets.set(
                "rate_limit_cooldown_secs",
                "int4",
                narrow("rate_limit_cooldown_secs", v)?,
            );
        }
        if let Some(v) = patch.quota_cooldown_secs {
            sets.set(
                "quota_cooldown_secs",
                "int4",
                narrow("quota_cooldown_secs", v)?,
            );
        }
        if let Some(v) = patch.daily_token_budget {
            sets.set("daily_token_budget", "int8", v);
        }
        if let Some(v) = patch.monthly_token_budget {
            sets.set("monthly_token_budget", "int8", v);
        }
        if patch.clear_cooldown {
            sets.set_literal("cooldown_until = NULL");
            sets.set_literal("cooldown_kind = ''");
            sets.set_literal("cooldown_reason = ''");
            sets.set_literal("cooldown_failures = 0");
        }
        if patch.reset_state {
            Self::apply_reset_state(&mut sets);
        }
        let updated = self.apply_sets(id, sets, binding_may_change).await?;
        if let (Some(_), Some(keep)) = (&updated, new_models.as_deref()) {
            // 模型清单变了:已不在清单里的模型,健康记录一并清掉——否则面板上
            // 一直挂着已下架模型的红叉,实测轮次也不会再去更新它。
            let removed = self.prune_model_health(id, keep).await?;
            if removed > 0 {
                tracing::info!(
                    "Removed {removed} model-health row(s) of provider {id} for models no longer listed"
                );
            }
        }
        Ok(updated)
    }

    async fn list_providers_by_priority(
        &self,
        category: Option<&str>,
        kinds: Option<&[String]>,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<Provider>), StoreError> {
        // 管理视图分类(2026-11-18 渠道拆分):按渠道类型的适配器是否为「反代
        // 应用」划分——反代页 = zcode / minimax-code / …(注册表 proxy_kinds),
        // 标准渠道页 = 其余(通用、DeepSeek 等)。空串与未注册类型(更新版本
        // 二进制写入)同归标准页,与 registry().resolve 的 generic 回退同口径。
        // 类型集来自编译期注册表,以参数绑定,不拼进 SQL。
        let category_op = match category {
            Some("standard") => Some("<> ALL"),
            Some("proxy") => Some("= ANY"),
            Some(other) => return Err(StoreError::Failed(format!("未知分类 {other}"))),
            None => None,
        };
        let mut filters: Vec<String> = Vec::new();
        let mut bindings = Bindings::default();
        if let Some(op) = category_op {
            let cats: Vec<String> = aikun_channels::registry()
                .proxy_kinds()
                .into_iter()
                .map(str::to_string)
                .collect();
            let n = bindings.push(cats);
            filters.push(format!("channel_kind {op} (${n}::text[])"));
        }
        // kind 精确过滤(应用中心归组,逗号多值);空集按无过滤处理。
        if let Some(kinds) = kinds.filter(|ks| !ks.is_empty()) {
            let normalized: Vec<String> =
                kinds.iter().map(|k| k.trim().replace('\'', "")).collect();
            let n = bindings.push(normalized);
            filters.push(format!("channel_kind = ANY (${n}::text[])"));
        }
        let limit_param = bindings.push(limit);
        let offset_param = bindings.push(offset);
        let where_clause = if filters.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", filters.join(" AND "))
        };
        let sql = format!(
            "SELECT *, count(*) OVER () AS total FROM providers {where_clause}
             ORDER BY priority DESC, name COLLATE \"C\", id LIMIT ${limit_param} OFFSET ${offset_param}"
        );
        let rows = self
            .pool
            .client()
            .await?
            .query(&sql, &bindings.refs())
            .await?;
        let total = match rows.first() {
            Some(row) => row.try_get::<_, i64>("total")?,
            None => 0,
        };
        let page = rows
            .iter()
            .map(provider_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        Ok((total, page))
    }

    async fn upsert_proxy_task(&self, row: ProxyTaskRow) -> Result<(), StoreError> {
        self.pool
            .client()
            .await?
            .execute(
                "INSERT INTO proxy_tasks (provider_id, task_type, last_run_at, source, claimed, skipped, problems)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)
                 ON CONFLICT (provider_id, task_type) DO UPDATE SET
                     last_run_at = EXCLUDED.last_run_at,
                     source = EXCLUDED.source,
                     claimed = EXCLUDED.claimed,
                     skipped = EXCLUDED.skipped,
                     problems = EXCLUDED.problems",
                &[
                    &row.provider_id,
                    &row.task_type,
                    &Utc::now(),
                    &row.source,
                    &string_json(&row.claimed),
                    &string_json(&row.skipped),
                    &string_json(&row.problems),
                ],
            )
            .await?;
        Ok(())
    }

    async fn list_proxy_tasks(
        &self,
        task_type: Option<&str>,
    ) -> Result<Vec<ProxyTaskRow>, StoreError> {
        let client = self.pool.client().await?;
        let rows = match task_type {
            Some(task_type) => {
                client
                    .query(
                        &format!(
                            "SELECT {PROXY_TASK_COLUMNS} FROM proxy_tasks
                             WHERE task_type = $1 ORDER BY provider_id, task_type"
                        ),
                        &[&task_type],
                    )
                    .await?
            }
            None => {
                client
                    .query(
                        &format!(
                            "SELECT {PROXY_TASK_COLUMNS} FROM proxy_tasks
                             ORDER BY provider_id, task_type"
                        ),
                        &[],
                    )
                    .await?
            }
        };
        rows.iter()
            .map(proxy_task_from_row)
            .collect::<Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    async fn upsert_zcode_oauth(&self, row: ZcodeOauthRow) -> Result<(), StoreError> {
        self.pool
            .client()
            .await?
            .execute(
                "INSERT INTO zcode_oauth (provider_id, business_token, refreshed_at)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (provider_id) DO UPDATE SET
                     business_token = EXCLUDED.business_token,
                     refreshed_at = EXCLUDED.refreshed_at",
                &[&row.provider_id, &row.business_token, &Utc::now()],
            )
            .await?;
        Ok(())
    }

    async fn update_zcode_oauth_if_current(
        &self,
        provider_id: &str,
        key_hash: &str,
        note: &str,
        token: &str,
    ) -> Result<bool, StoreError> {
        // 锁住核验过的渠道行，避免并发编辑在核验与写入之间换掉账号。
        let changed = self
            .pool
            .client()
            .await?
            .execute(
                "INSERT INTO zcode_oauth (provider_id, business_token, refreshed_at)
             SELECT id, $4, $5 FROM providers
             WHERE id = $1 AND key_hash = $2 AND note = $3 AND channel_kind = 'zcode' FOR SHARE
             ON CONFLICT (provider_id) DO UPDATE SET
                 business_token = EXCLUDED.business_token,
                 refreshed_at = EXCLUDED.refreshed_at",
                &[&provider_id, &key_hash, &note, &token, &Utc::now()],
            )
            .await?;
        Ok(changed == 1)
    }

    async fn find_zcode_oauth(
        &self,
        provider_id: &str,
    ) -> Result<Option<ZcodeOauthRow>, StoreError> {
        let row = self
            .pool
            .client()
            .await?
            .query_opt(
                "SELECT provider_id, business_token, refreshed_at
                 FROM zcode_oauth WHERE provider_id = $1",
                &[&provider_id],
            )
            .await?;
        Ok(match row.as_ref().map(zcode_oauth_from_row).transpose()? {
            Some(found) if !found.business_token.is_empty() => Some(found),
            _ => None,
        })
    }

    async fn find_zcode_oauth_for_binding(
        &self,
        provider_id: &str,
        key_hash: &str,
        note: &str,
    ) -> Result<Option<ZcodeOauthRow>, StoreError> {
        let row = self
            .pool
            .client()
            .await?
            .query_opt(
                "SELECT z.provider_id, z.business_token, z.refreshed_at
             FROM zcode_oauth z JOIN providers p ON z.provider_id = p.id
             WHERE z.provider_id = $1 AND p.key_hash = $2
               AND p.note = $3 AND p.channel_kind = 'zcode'",
                &[&provider_id, &key_hash, &note],
            )
            .await?;
        Ok(row
            .as_ref()
            .map(zcode_oauth_from_row)
            .transpose()?
            .filter(|row| !row.business_token.is_empty()))
    }

    async fn find_provider_id_by_key_hash(
        &self,
        key_hash: &str,
    ) -> Result<Option<String>, StoreError> {
        if key_hash.is_empty() {
            return Ok(None);
        }
        let row = self
            .pool
            .client()
            .await?
            .query_opt(
                "SELECT id FROM providers WHERE key_hash = $1 ORDER BY id LIMIT 1",
                &[&key_hash],
            )
            .await?;
        let id = row
            .as_ref()
            .map(|row| row.try_get::<_, String>("id"))
            .transpose()?;
        Ok(id.filter(|id| !id.is_empty()))
    }

    async fn upsert_zcode_account(&self, row: ZcodeAccountRow) -> Result<(), StoreError> {
        self.pool
            .client()
            .await?
            .execute(
                "INSERT INTO zcode_accounts (provider_id, info, fetched_at)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (provider_id) DO UPDATE SET
                     info = EXCLUDED.info,
                     fetched_at = EXCLUDED.fetched_at",
                &[&row.provider_id, &info_to_db(&row.info), &Utc::now()],
            )
            .await?;
        Ok(())
    }

    async fn update_zcode_account_if_current(
        &self,
        row: ZcodeAccountRow,
        key_hash: &str,
        note: &str,
    ) -> Result<bool, StoreError> {
        let changed = self
            .pool
            .client()
            .await?
            .execute(
                "INSERT INTO zcode_accounts (provider_id, info, fetched_at)
             SELECT id, $4, $5 FROM providers
             WHERE id = $1 AND key_hash = $2 AND note = $3 AND channel_kind = 'zcode' FOR SHARE
             ON CONFLICT (provider_id) DO UPDATE SET
                 info = EXCLUDED.info,
                 fetched_at = EXCLUDED.fetched_at",
                &[
                    &row.provider_id,
                    &key_hash,
                    &note,
                    &info_to_db(&row.info),
                    &Utc::now(),
                ],
            )
            .await?;
        Ok(changed == 1)
    }

    async fn find_zcode_account(
        &self,
        provider_id: &str,
    ) -> Result<Option<ZcodeAccountRow>, StoreError> {
        let row = self
            .pool
            .client()
            .await?
            .query_opt(
                "SELECT provider_id, info, fetched_at
                 FROM zcode_accounts WHERE provider_id = $1",
                &[&provider_id],
            )
            .await?;
        Ok(
            match row.as_ref().map(zcode_account_from_row).transpose()? {
                Some(found) if !found.info.is_empty() => Some(found),
                _ => None,
            },
        )
    }

    async fn create_proxy(&self, row: NewProxyRow) -> Result<ProxyRow, StoreError> {
        let id = ulid::Ulid::new().to_string();
        let created = self
            .pool
            .client()
            .await?
            .query_opt(
                "INSERT INTO proxies (id, name, url, note, created_at)
                 VALUES ($1, $2, $3, $4, $5)
                 RETURNING id, name, url, note",
                &[&id, &row.name, &row.url, &row.note, &Utc::now()],
            )
            .await?;
        Ok(match created.as_ref().map(proxy_from_row).transpose()? {
            Some(proxy) => proxy,
            None => ProxyRow {
                id,
                name: row.name,
                url: row.url,
                note: row.note,
            },
        })
    }

    async fn delete_proxy(&self, id: &str) -> Result<bool, StoreError> {
        let removed = self
            .pool
            .client()
            .await?
            .execute("DELETE FROM proxies WHERE id = $1", &[&id])
            .await?;
        Ok(removed > 0)
    }

    async fn update_proxy(
        &self,
        id: &str,
        patch: &ProxyUpdate,
    ) -> Result<Option<ProxyRow>, StoreError> {
        // 一条语句完成"读现状 → 补上没改的列 → 写回":None 的列保持原值。
        let row = self
            .pool
            .client()
            .await?
            .query_opt(
                "UPDATE proxies
                 SET name = COALESCE($2, name),
                     url = COALESCE($3, url),
                     note = COALESCE($4, note)
                 WHERE id = $1
                 RETURNING id, name, url, note",
                &[&id, &patch.name, &patch.url, &patch.note],
            )
            .await?;
        Ok(row.as_ref().map(proxy_from_row).transpose()?)
    }

    async fn find_proxy(&self, id: &str) -> Result<Option<ProxyRow>, StoreError> {
        let sql = format!("SELECT {PROXY_COLUMNS} FROM proxies WHERE id = $1");
        let row = self.pool.client().await?.query_opt(&sql, &[&id]).await?;
        Ok(row.as_ref().map(proxy_from_row).transpose()?)
    }

    async fn list_proxies(&self) -> Result<Vec<ProxyRow>, StoreError> {
        let sql = format!("SELECT {PROXY_COLUMNS} FROM proxies ORDER BY name, id");
        let rows = self.pool.client().await?.query(&sql, &[]).await?;
        rows.iter()
            .map(proxy_from_row)
            .collect::<Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    async fn all_channel_models(&self) -> Result<std::collections::HashSet<String>, StoreError> {
        let rows = self
            .pool
            .client()
            .await?
            .query("SELECT models FROM providers", &[])
            .await?;
        let mut models = std::collections::HashSet::new();
        for row in &rows {
            if let Json::Array(items) = row.try_get::<_, Json>("models")? {
                models.extend(items.iter().filter_map(|m| m.as_str().map(str::to_string)));
            }
        }
        Ok(models)
    }

    async fn find_key_owner(
        &self,
        key_hash: &str,
        exclude_id: &str,
    ) -> Result<Option<String>, StoreError> {
        if key_hash.is_empty() {
            return Ok(None);
        }
        // 排除串为空(创建场景)表示不排除任何渠道。
        let exclude = !exclude_id.is_empty();
        let row = self
            .pool
            .client()
            .await?
            .query_opt(
                "SELECT name FROM providers
                 WHERE key_hash = $1 AND (NOT $2::boolean OR id <> $3)
                 ORDER BY id LIMIT 1",
                &[&key_hash, &exclude, &exclude_id],
            )
            .await?;
        let name = row
            .as_ref()
            .map(|row| row.try_get::<_, String>("name"))
            .transpose()?;
        Ok(name.filter(|name| !name.is_empty()))
    }

    async fn get_setting(&self, key: &str) -> Result<Option<serde_json::Value>, StoreError> {
        let row = self
            .pool
            .client()
            .await?
            .query_opt("SELECT value FROM settings WHERE key = $1", &[&key])
            .await?;
        Ok(row
            .as_ref()
            .map(|row| row.try_get::<_, Json>("value"))
            .transpose()?)
    }

    async fn set_setting(&self, key: &str, value: &serde_json::Value) -> Result<(), StoreError> {
        self.pool
            .client()
            .await?
            .execute(
                "INSERT INTO settings (key, value, updated_at)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (key) DO UPDATE SET
                     value = EXCLUDED.value,
                     updated_at = EXCLUDED.updated_at",
                &[&key, value, &Utc::now()],
            )
            .await?;
        Ok(())
    }

    async fn merge_setting(&self, key: &str, patch: &Json) -> Result<Json, StoreError> {
        let row = self
            .pool
            .client()
            .await?
            .query_one(
                "INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3)
             ON CONFLICT (key) DO UPDATE SET
                 value = settings.value || EXCLUDED.value, updated_at = EXCLUDED.updated_at
             RETURNING value",
                &[&key, patch, &Utc::now()],
            )
            .await?;
        Ok(row.try_get(0)?)
    }

    async fn try_start_activity(
        &self,
        key: &str,
        slot: &str,
        day: i64,
        at: i64,
    ) -> Result<bool, StoreError> {
        let record = serde_json::json!({(slot): {"day": day, "at": at}});
        let count = self
            .pool
            .client()
            .await?
            .execute(
                "INSERT INTO settings (key, value, updated_at) VALUES ($1, $2, $3)
             ON CONFLICT (key) DO UPDATE SET
                 value = settings.value || EXCLUDED.value, updated_at = EXCLUDED.updated_at
             WHERE COALESCE(
                 (settings.value -> $4::text ->> 'day')::bigint,
                 CASE WHEN jsonb_typeof(settings.value -> $4::text) = 'number'
                   THEN ((settings.value ->> $4::text)::bigint + 28800) / 86400 END,
                 -1
             ) < $5",
                &[&key, &record, &Utc::now(), &slot, &day],
            )
            .await?;
        Ok(count == 1)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use serde_json::json;

    use super::super::test_support::TestDb;
    use super::*;

    /// 每个用例一个独立 schema 的库 + 渠道存储。`db` 必须活到用例结束:
    /// 它一析构,schema 就被删。
    async fn fixture() -> (TestDb, PgChannels) {
        let db = TestDb::new("channels").await;
        let store = PgChannels::new(db.pool().clone(), KeyCipher::from_secret("test-secret"));
        (db, store)
    }

    fn proxy_names(rows: &[ProxyRow]) -> Vec<&str> {
        rows.iter().map(|p| p.name.as_str()).collect()
    }

    fn new_provider(name: &str, key: &str) -> NewProvider {
        NewProvider {
            id: None,
            name: name.to_string(),
            provider_type: "openai".to_string(),
            channel_kind: String::new(),
            openai_base_url: "http://upstream".to_string(),
            anthropic_base_url: String::new(),
            api_key_plain: key.to_string(),
            models_json: r#"["gpt-4","gpt-4o"]"#.to_string(),
            model_mapping_json: r#"{"claude-":"gpt-4"}"#.to_string(),
            protocols_json: r#"["openai"]"#.to_string(),
            default_protocol: "openai".to_string(),
            priority: 5,
            weight: 1.5,
            max_retries: 2,
            timeout_secs: 30,
            proxy_url: String::new(),
            note: String::new(),
            website_url: String::new(),
            balance_url: String::new(),
        }
    }

    /// CRUD 全链路:密文形态、key_hash、JSON 字段往返、查重、缺失读。
    #[tokio::test]
    async fn crud_roundtrip_ciphertext_and_json_fields() {
        let (_db, store) = fixture().await;
        let created = store
            .create_provider(new_provider("p1", "sk-plain-1"))
            .await
            .unwrap();

        // 密文形态:enc:v1: 前缀、不含明文、同 cipher 可解回。
        assert!(
            created.api_key.starts_with("enc:v1:"),
            "got {}",
            created.api_key
        );
        assert!(!created.api_key.contains("sk-plain-1"));
        let cipher = KeyCipher::from_secret("test-secret");
        assert_eq!(
            cipher.decrypt(&created.api_key).as_deref(),
            Some("sk-plain-1")
        );

        // key_hash = sha256(明文) 十六进制。
        assert_eq!(
            store
                .find_by_key_hash(&crate::password::hash_api_key("sk-plain-1"))
                .await
                .unwrap()
                .len(),
            1
        );
        // 空 key 不参与查重。
        assert!(store.find_by_key_hash("").await.unwrap().is_empty());

        // JSON 字段往返:jsonb → 域侧 JSON 字符串(紧凑形态)。
        assert_eq!(created.models, r#"["gpt-4","gpt-4o"]"#);
        assert_eq!(created.model_mapping, r#"{"claude-":"gpt-4"}"#);
        assert_eq!(created.protocols, r#"["openai"]"#);
        assert_eq!(created.provider_type, "openai");
        assert_eq!(created.priority, 5);
        assert_eq!(created.weight, 1.5);
        assert_eq!(created.max_retries, 2);
        assert_eq!(created.timeout_secs, 30);
        assert!(created.is_active);
        assert_eq!(created.health_status, "unknown");
        assert_eq!(created.latency_ms, 0.0);
        assert_eq!(created.consecutive_failures, 0);

        // 单读:命中与缺失。
        let got = store.get_provider(&created.id).await.unwrap().unwrap();
        assert_eq!(got.id, created.id);
        assert_eq!(got.api_key, created.api_key);
        assert!(!got.key_decrypt_failed);
        assert!(store.get_provider("no-such-id").await.unwrap().is_none());

        // 删除:存在 ⇒ true + 消失;再删 ⇒ false。
        assert!(store.delete_provider(&created.id).await.unwrap());
        assert!(store.get_provider(&created.id).await.unwrap().is_none());
        assert!(!store.delete_provider(&created.id).await.unwrap());
    }

    /// PATCH 语义:三态 base_url、换 key 成对更新、重启清禁用态。
    #[tokio::test]
    async fn patch_semantics_three_state_and_reenable() {
        let (_db, store) = fixture().await;
        let p = store
            .create_provider(new_provider("p1", "sk-1"))
            .await
            .unwrap();

        // 常规字段 + 三态:设值。
        let updated = store
            .update_provider(
                &p.id,
                ProviderPatch {
                    name: Some("renamed".into()),
                    anthropic_base_url: Some(Some("http://anthro".into())),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.name, "renamed");
        assert_eq!(updated.anthropic_base_url, "http://anthro");

        // 三态:清空。
        let updated = store
            .update_provider(
                &p.id,
                ProviderPatch {
                    anthropic_base_url: Some(None),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.anthropic_base_url, "");

        // 换 key:密文 + key_hash 成对更新。
        store
            .update_provider(
                &p.id,
                ProviderPatch {
                    api_key_plain: Some("sk-2".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            store
                .find_by_key_hash(&crate::password::hash_api_key("sk-1"))
                .await
                .unwrap()
                .len(),
            0,
            "旧 hash 不再命中"
        );
        assert_eq!(
            store
                .find_by_key_hash(&crate::password::hash_api_key("sk-2"))
                .await
                .unwrap()
                .len(),
            1
        );

        // 先打上禁用态,再 Some(true) 重启:清 disabled_reason 与
        // consecutive_failures。
        store
            .record_channel_result(&p.id, 10.0, 0.1, "unhealthy", 5, Some("测试禁用"))
            .await
            .unwrap();
        let disabled = store.get_provider(&p.id).await.unwrap().unwrap();
        assert!(!disabled.is_active);
        assert_eq!(disabled.disabled_reason, "测试禁用");
        assert_eq!(disabled.consecutive_failures, 5);

        let reenabled = store
            .update_provider(
                &p.id,
                ProviderPatch {
                    is_active: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert!(reenabled.is_active);
        assert_eq!(reenabled.disabled_reason, "");
        assert_eq!(reenabled.consecutive_failures, 0);

        // 缺失 id:None。
        assert!(
            store
                .update_provider("no-such", ProviderPatch::default())
                .await
                .unwrap()
                .is_none()
        );

        // updated_at 恒 bump:PATCH 后行内时间戳非空。
        assert!(!reenabled.updated_at.is_empty());
    }

    /// key_hash 归属查重(管理面建渠道的 409 duplicate_key 数据源):
    /// 排除串为空(创建场景)不得让查询报错或漏命中——空 exclude 曾把
    /// 空的 record key 拼进 != 比较,查询失败被上游当 Ok(None) 放行,
    /// 同 key 重复创建漏拦(e2e 锚定)。
    #[tokio::test]
    async fn find_key_owner_dedup_and_exclude() {
        let (_db, store) = fixture().await;
        let p1 = store
            .create_provider(new_provider("dup", "same-key"))
            .await
            .unwrap();

        // 创建场景(exclude 为空):命中已有归属
        let h = crate::password::hash_api_key("same-key");
        assert_eq!(
            store.find_key_owner(&h, "").await.unwrap().as_deref(),
            Some("dup"),
            "空 exclude 的查重必须命中已有渠道"
        );
        // 换 key 场景(排除自身):无其他归属
        assert_eq!(store.find_key_owner(&h, &p1.id).await.unwrap(), None);
        // 空 hash 不参与查重
        assert_eq!(store.find_key_owner("", "").await.unwrap(), None);
    }

    /// 令牌口径:行数/最大 updated_at/unhealthy 计数;EMA 热路径写不
    /// bump updated_at(令牌不变),健康跃迁与 CRUD 写可见。
    #[tokio::test]
    async fn topology_token_tracks_changes_without_ema_bump() {
        let (_db, store) = fixture().await;
        let t0 = store.topology_token().await.unwrap();
        assert_eq!(t0, store.topology_token().await.unwrap(), "空表令牌稳定");

        let p = store
            .create_provider(new_provider("p1", "sk-1"))
            .await
            .unwrap();
        let t1 = store.topology_token().await.unwrap();
        assert_ne!(t0, t1, "建行可见");

        store
            .update_provider(
                &p.id,
                ProviderPatch {
                    name: Some("renamed".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let t2 = store.topology_token().await.unwrap();
        assert_ne!(t1, t2, "管理端写(updated_at bump)可见");

        // EMA 写:不动 updated_at、不动行数、health 不跃迁 ⇒ 令牌不变
        // (每请求一条 EMA 写不能触发全量重载)。
        store
            .record_channel_result(&p.id, 123.0, 0.05, "healthy", 0, None)
            .await
            .unwrap();
        assert_eq!(
            t2,
            store.topology_token().await.unwrap(),
            "EMA 热路径写不进令牌"
        );

        // 健康跃迁(unhealthy 计数)可见。
        store
            .record_channel_result(&p.id, 123.0, 0.05, "unhealthy", 1, None)
            .await
            .unwrap();
        let t3 = store.topology_token().await.unwrap();
        assert_ne!(t2, t3, "健康跃迁可见");

        assert!(store.delete_provider(&p.id).await.unwrap());
        assert_ne!(t3, store.topology_token().await.unwrap(), "删行可见");
    }

    /// 批量创建:逐条结果;key_hash 重复检测(库里已有同 key ⇒ 该项失败)。
    #[tokio::test]
    async fn batch_create_duplicate_detection() {
        let (_db, store) = fixture().await;
        let results = store
            .create_providers_batch(vec![
                new_provider("a", "sk-dup"),
                new_provider("b", "sk-dup"),
                new_provider("c", "sk-uniq"),
            ])
            .await;
        assert_eq!(results.len(), 3);
        assert!(results[0].is_ok());
        assert!(results[1].is_err(), "批内第二个同 key 被点查拦下");
        assert!(results[2].is_ok());
        assert_eq!(
            store
                .find_by_key_hash(&crate::password::hash_api_key("sk-dup"))
                .await
                .unwrap()
                .len(),
            1
        );
        // 空 key 不参与查重:两个无 key 渠道都建得成。
        let results = store
            .create_providers_batch(vec![new_provider("x", ""), new_provider("y", "")])
            .await;
        assert!(results.iter().all(|r| r.is_ok()));
    }

    /// 请求路径的原子回写:EMA 与旧公式逐值一致;健康态只被「证据」推动——
    /// 上游失败不会把 unhealthy 变好、客户端错误什么都不改、在途的成功不能把
    /// 已禁用的渠道写回健康。
    #[tokio::test]
    async fn record_attempt_follows_health_rules() {
        let (_db, store) = fixture().await;
        let p = store
            .create_provider(new_provider("p1", "sk-1"))
            .await
            .unwrap();

        // 首次:延迟直接取本次;成功 → healthy、连败清零
        let r = store
            .record_attempt(&p.id, 100.0, AttemptResult::Success)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            r,
            AttemptRecorded {
                consecutive_failures: 0,
                health_status: "healthy".into()
            }
        );
        // 第二次延迟走 EMA:100*0.9 + 200*0.1 = 110;上游失败:错误率 0.05,连败 +1
        store
            .record_attempt(
                &p.id,
                200.0,
                AttemptResult::UpstreamFailure { counts: true },
            )
            .await
            .unwrap();
        let row = store.get_provider(&p.id).await.unwrap().unwrap();
        assert_eq!(row.latency_ms, 110.0);
        assert_eq!(row.error_rate, 0.05);
        assert_eq!(row.consecutive_failures, 1);
        assert_eq!(row.health_status, "degraded");
        assert!(row.is_active);
        assert!(row.last_health_check.is_some(), "观测时间随写刷新");
        // 429 / 重试的后续尝试:错误率照推高,连败不累加
        store
            .record_attempt(
                &p.id,
                110.0,
                AttemptResult::UpstreamFailure { counts: false },
            )
            .await
            .unwrap();
        let row = store.get_provider(&p.id).await.unwrap().unwrap();
        assert_eq!(row.consecutive_failures, 1);
        assert_eq!(row.error_rate, 0.05 * 0.95 + 0.05);
        assert!(!row.updated_at.is_empty());
        let before = row.updated_at.clone();

        // 探测判死(unhealthy 但仍启用)之后:上游失败保持 unhealthy
        store.record_health_ping(&p.id, "unhealthy").await.unwrap();
        store
            .record_attempt(&p.id, 5.0, AttemptResult::UpstreamFailure { counts: true })
            .await
            .unwrap();
        let row = store.get_provider(&p.id).await.unwrap().unwrap();
        assert_eq!(row.health_status, "unhealthy", "失败不会让渠道显得更健康");
        assert_eq!(row.consecutive_failures, 2);
        // 客户端错误:只动延迟与错误率,健康态与连败都不动
        store
            .record_attempt(&p.id, 7.0, AttemptResult::ClientError)
            .await
            .unwrap();
        let row = store.get_provider(&p.id).await.unwrap().unwrap();
        assert_eq!(
            row.health_status, "unhealthy",
            "坏请求不得把探测判死的渠道写回 healthy"
        );
        assert_eq!(row.consecutive_failures, 2);
        // 延迟照常走 EMA:110 →(失败 5.0)99.5 →(本次 7.0)99.5*0.9 + 0.7
        assert!((row.latency_ms - (99.5 * 0.9 + 0.7)).abs() < 1e-9);
        // 真实成功(启用中):恢复 healthy、连败清零
        store
            .record_attempt(&p.id, 8.0, AttemptResult::Success)
            .await
            .unwrap();
        let row = store.get_provider(&p.id).await.unwrap().unwrap();
        assert_eq!(row.health_status, "healthy");
        assert_eq!(row.consecutive_failures, 0);
        assert_eq!(row.updated_at, before, "EMA 写不 bump updated_at(令牌口径)");

        // 已禁用的渠道:在途请求的成功不得把它写回健康
        store
            .record_channel_result(&p.id, 0.0, 0.0, "unhealthy", 3, Some("连续失败 3 次"))
            .await
            .unwrap();
        store
            .record_attempt(&p.id, 9.0, AttemptResult::Success)
            .await
            .unwrap();
        let row = store.get_provider(&p.id).await.unwrap().unwrap();
        assert!(!row.is_active);
        assert_eq!(
            row.health_status, "unhealthy",
            "禁用的渠道不得被在途的成功写成健康"
        );
        assert_eq!(row.disabled_reason, "连续失败 3 次");

        // 不存在的渠道:None
        assert!(
            store
                .record_attempt("no-such", 1.0, AttemptResult::Success)
                .await
                .unwrap()
                .is_none()
        );
    }

    /// 并发失败不丢计数:阈值 6、6 个并发失败各 +1,至少有一个调用看到计数值
    /// 达到阈值(读-算-写时它们读到同一个旧值,写回互相覆盖,常常一个都看不到)。
    /// 冷却运行态:写入 → 行映射带出截止 / 类型 / 原因;到期清理只动已过期的;
    /// 手动解除与重新启用都会清空;每渠道时长覆盖可写可读。全程不改 is_active、
    /// 不写 disabled_reason(冷却是临时状态,与禁用是两套)。
    #[tokio::test]
    async fn cooldown_set_clear_expire_and_overrides_round_trip() {
        let (_db, store) = fixture().await;
        let p = store
            .create_provider(new_provider("p1", "sk-1"))
            .await
            .unwrap();
        let until = Utc::now() + chrono::Duration::seconds(300);
        store
            .set_provider_cooldown(&p.id, "rate_limit", until, "上游返回 429", None)
            .await
            .unwrap();
        let row = store.get_provider(&p.id).await.unwrap().unwrap();
        assert_eq!(row.cooldown_kind, "rate_limit");
        assert_eq!(row.cooldown_reason, "上游返回 429");
        let got = row
            .cooldown_until
            .as_deref()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .expect("cooldown_until 可解析")
            .with_timezone(&Utc);
        assert!(
            (got - until).num_milliseconds().abs() < 1000,
            "{got} vs {until}"
        );
        assert!(
            row.is_active && row.disabled_reason.is_empty(),
            "冷却不禁用渠道"
        );

        // 到期清理:未到期的不动;已到期的清掉
        let now = Utc::now().to_rfc3339();
        assert_eq!(
            store.clear_expired_provider_cooldowns(&now).await.unwrap(),
            0
        );
        let past = Utc::now() - chrono::Duration::seconds(5);
        store
            .set_provider_cooldown(&p.id, "quota", past, "额度不足", None)
            .await
            .unwrap();
        let later = (Utc::now() + chrono::Duration::seconds(1)).to_rfc3339();
        assert_eq!(
            store
                .clear_expired_provider_cooldowns(&later)
                .await
                .unwrap(),
            1
        );
        let row = store.get_provider(&p.id).await.unwrap().unwrap();
        assert!(row.cooldown_until.is_none());
        assert_eq!(row.cooldown_kind, "");
        assert!(row.is_active);

        // 手动解除(PATCH clear_cooldown)与每渠道时长覆盖
        store
            .set_provider_cooldown(&p.id, "quota", until, "额度不足", None)
            .await
            .unwrap();
        let row = store
            .update_provider(
                &p.id,
                ProviderPatch {
                    clear_cooldown: true,
                    rate_limit_cooldown_secs: Some(90),
                    quota_cooldown_secs: Some(1200),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert!(row.cooldown_until.is_none());
        assert_eq!(row.cooldown_kind, "");
        assert_eq!(
            (row.rate_limit_cooldown_secs, row.quota_cooldown_secs),
            (90, 1200)
        );

        // 重新启用顺带清冷却
        store
            .set_provider_cooldown(&p.id, "rate_limit", until, "上游返回 429", None)
            .await
            .unwrap();
        let row = store
            .update_provider(
                &p.id,
                ProviderPatch {
                    is_active: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert!(row.cooldown_until.is_none());
        assert_eq!(row.cooldown_kind, "");
    }

    /// 冷却连续失败计数:失败驱动态写入、主动冷却(None)不动、成功请求清零;
    /// 手动解除冷却 / 重新启用 / reset_state 清零(到期自动清冷却不清零,
    /// 由 cooldown_set_clear_expire_and_overrides_round_trip 覆盖到期路径)。
    #[tokio::test]
    async fn cooldown_failures_persist_and_reset_rules() {
        let (_db, store) = fixture().await;
        let p = store
            .create_provider(new_provider("cf", "sk-cf"))
            .await
            .unwrap();
        let until = Utc::now() + chrono::Duration::seconds(600);

        store
            .set_provider_cooldown(&p.id, "quota", until, "额度不足", Some(6))
            .await
            .unwrap();
        let row = store.get_provider(&p.id).await.unwrap().unwrap();
        assert_eq!(row.cooldown_failures, 6);

        // 主动冷却(None)保持计数不动
        store
            .set_provider_cooldown(&p.id, "quota", until, "容量耗尽", None)
            .await
            .unwrap();
        assert_eq!(
            store
                .get_provider(&p.id)
                .await
                .unwrap()
                .unwrap()
                .cooldown_failures,
            6
        );

        // 成功请求清零(库内 record_attempt 原子写)
        store
            .record_attempt(&p.id, 10.0, AttemptResult::Success)
            .await
            .unwrap();
        assert_eq!(
            store
                .get_provider(&p.id)
                .await
                .unwrap()
                .unwrap()
                .cooldown_failures,
            0
        );

        // 手动解除冷却清零
        store
            .set_provider_cooldown(&p.id, "rate_limit", until, "429", Some(7))
            .await
            .unwrap();
        let row = store
            .update_provider(
                &p.id,
                ProviderPatch {
                    clear_cooldown: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert!(row.cooldown_until.is_none());
        assert_eq!(row.cooldown_failures, 0);

        // 手动重新启用清零
        store
            .set_provider_cooldown(&p.id, "quota", until, "额度不足", Some(5))
            .await
            .unwrap();
        store
            .update_provider(
                &p.id,
                ProviderPatch {
                    is_active: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        store
            .set_provider_cooldown(&p.id, "quota", until, "额度不足", Some(5))
            .await
            .unwrap();
        let row = store
            .update_provider(
                &p.id,
                ProviderPatch {
                    is_active: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.cooldown_failures, 0);

        // reset_state 清零
        store
            .set_provider_cooldown(&p.id, "quota", until, "额度不足", Some(4))
            .await
            .unwrap();
        let row = store
            .update_provider(
                &p.id,
                ProviderPatch {
                    reset_state: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.cooldown_failures, 0);
    }

    #[tokio::test]
    async fn record_attempt_counts_concurrent_failures() {
        let (_db, store) = fixture().await;
        let p = store
            .create_provider(new_provider("p1", "sk-1"))
            .await
            .unwrap();
        let store = std::sync::Arc::new(store);
        let mut tasks = Vec::new();
        for _ in 0..6 {
            let store = store.clone();
            let id = p.id.clone();
            tasks.push(tokio::spawn(async move {
                store
                    .record_attempt(&id, 10.0, AttemptResult::UpstreamFailure { counts: true })
                    .await
                    .unwrap()
                    .unwrap()
                    .consecutive_failures
            }));
        }
        let mut seen = Vec::new();
        for t in tasks {
            seen.push(t.await.unwrap());
        }
        seen.sort_unstable();
        assert_eq!(
            seen,
            vec![1, 2, 3, 4, 5, 6],
            "6 个并发失败各记一次,回传各自写后的计数:{seen:?}"
        );
        assert_eq!(
            store
                .get_provider(&p.id)
                .await
                .unwrap()
                .unwrap()
                .consecutive_failures,
            6
        );
    }

    /// EMA/健康回写与自动禁用:数值原样落库;禁用写 is_active=false +
    /// disabled_reason + updated_at bump(令牌/选路面立即可见)。
    /// 自动禁用的渠道(禁用且原因非空)单独列出并可在探测健康后自动恢复;
    /// 手动禁用(原因清空)不参与自动恢复;reset_state 一次清冷却 / 连败 /
    /// 错误率 / 延迟,健康回 unknown,自动禁用的重新启用、手动禁用的保持禁用。
    #[tokio::test]
    async fn auto_disabled_list_recover_and_reset_state_semantics() {
        let (_db, store) = fixture().await;
        let p = store
            .create_provider(new_provider("p1", "sk-1"))
            .await
            .unwrap();

        // 自动禁用(带原因):进入自动恢复清单
        store
            .record_channel_result(
                &p.id,
                1.0,
                0.5,
                "unhealthy",
                5,
                Some("连续失败 5 次,自动禁用"),
            )
            .await
            .unwrap();
        let row = store.get_provider(&p.id).await.unwrap().unwrap();
        assert!(!row.is_active && !row.disabled_reason.is_empty());
        let listed = store.auto_disabled_channels().await.unwrap();
        assert_eq!(
            listed.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            vec![p.id.as_str()]
        );

        // 恢复:重新启用、清原因 / 连败 / 冷却;清单清空;重复恢复返回 false
        store
            .set_provider_cooldown(
                &p.id,
                "rate_limit",
                Utc::now() + chrono::Duration::seconds(60),
                "429",
                None,
            )
            .await
            .unwrap();
        assert!(store.recover_auto_disabled_channel(&p.id).await.unwrap());
        let row = store.get_provider(&p.id).await.unwrap().unwrap();
        assert!(row.is_active && row.disabled_reason.is_empty());
        assert_eq!(row.health_status, "healthy");
        assert_eq!(row.consecutive_failures, 0);
        assert!(row.cooldown_until.is_none());
        assert!(store.auto_disabled_channels().await.unwrap().is_empty());
        assert!(!store.recover_auto_disabled_channel(&p.id).await.unwrap());

        // 自动禁用后人工手动禁用:原因清空 → 不再参与自动恢复
        store
            .record_channel_result(&p.id, 1.0, 0.5, "unhealthy", 5, Some("自动禁用"))
            .await
            .unwrap();
        let row = store
            .update_provider(
                &p.id,
                ProviderPatch {
                    is_active: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert!(!row.is_active && row.disabled_reason.is_empty());
        assert!(store.auto_disabled_channels().await.unwrap().is_empty());
        assert!(!store.recover_auto_disabled_channel(&p.id).await.unwrap());

        // reset_state:手动禁用的保持禁用,但运行态清零
        store
            .set_provider_cooldown(
                &p.id,
                "quota",
                Utc::now() + chrono::Duration::seconds(60),
                "额度不足",
                None,
            )
            .await
            .unwrap();
        let row = store
            .update_provider(
                &p.id,
                ProviderPatch {
                    reset_state: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert!(!row.is_active, "手动禁用的渠道 reset_state 不自动启用");
        assert!(row.cooldown_until.is_none());
        assert_eq!(row.cooldown_kind, "");
        assert_eq!(row.health_status, "unknown");
        assert_eq!(row.error_rate, 0.0);
        assert_eq!(row.latency_ms, 0.0);
        assert_eq!(row.consecutive_failures, 0);
        assert!(row.disabled_reason.is_empty());

        // 自动禁用 + reset_state:重新启用、健康回 unknown
        store
            .record_channel_result(&p.id, 1.0, 0.5, "unhealthy", 5, Some("自动禁用"))
            .await
            .unwrap();
        let row = store
            .update_provider(
                &p.id,
                ProviderPatch {
                    reset_state: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert!(row.is_active, "自动禁用的渠道 reset_state 应重新启用");
        assert_eq!(row.health_status, "unknown");
        assert!(row.disabled_reason.is_empty());
        assert_eq!(row.consecutive_failures, 0);
    }

    #[tokio::test]
    async fn record_channel_result_autodisable() {
        let (_db, store) = fixture().await;
        let p = store
            .create_provider(new_provider("p1", "sk-1"))
            .await
            .unwrap();

        store
            .record_channel_result(&p.id, 88.5, 0.05, "degraded", 2, None)
            .await
            .unwrap();
        let row = store.get_provider(&p.id).await.unwrap().unwrap();
        assert_eq!(row.latency_ms, 88.5, "EMA 由调用侧计算,这里只落值");
        assert_eq!(row.error_rate, 0.05);
        assert_eq!(row.health_status, "degraded");
        assert_eq!(row.consecutive_failures, 2);
        assert!(row.last_health_check.is_some(), "观测时间随写刷新");
        assert!(row.is_active, "无禁用原因不禁用");
        assert_eq!(row.disabled_reason, "");

        // 自动禁用(阈值判定在调用方)。
        store
            .record_channel_result(&p.id, 90.0, 0.2, "unhealthy", 5, Some("连续失败 5 次"))
            .await
            .unwrap();
        let row = store.get_provider(&p.id).await.unwrap().unwrap();
        assert!(!row.is_active);
        assert_eq!(row.disabled_reason, "连续失败 5 次");
        assert_eq!(row.latency_ms, 90.0);
        assert!(
            store.active_channels().await.unwrap().is_empty(),
            "禁用渠道不进快照"
        );
    }

    /// 模型健康:UPSERT 幂等覆盖、渠道删除级联清理。
    #[tokio::test]
    async fn model_health_upsert_list_and_delete_cascade() {
        let (_db, store) = fixture().await;
        let p = store
            .create_provider(new_provider("p1", "sk-1"))
            .await
            .unwrap();
        let other = store
            .create_provider(new_provider("p2", "sk-2"))
            .await
            .unwrap();

        let row = ModelHealthRow {
            provider_id: p.id.clone(),
            model: "gpt-4".into(),
            status: "healthy".into(),
            latency_ms: 120.5,
            error: String::new(),
            checked_at: Some(chrono::Utc::now()),
        };
        store.upsert_model_health(row.clone()).await.unwrap();
        store
            .upsert_model_health(ModelHealthRow {
                status: "unhealthy".into(),
                latency_ms: 999.0,
                error: "boom".into(),
                checked_at: None,
                ..row.clone()
            })
            .await
            .unwrap();
        store
            .upsert_model_health(ModelHealthRow {
                model: "gpt-4o".into(),
                status: "healthy".into(),
                latency_ms: 50.0,
                error: String::new(),
                checked_at: None,
                ..row.clone()
            })
            .await
            .unwrap();

        let list = store.list_model_health(&p.id).await.unwrap();
        assert_eq!(list.len(), 2, "同 (provider, model) 覆盖不重复");
        assert!(list.iter().all(|r| r.provider_id == p.id));
        let gpt4 = list.iter().find(|r| r.model == "gpt-4").unwrap();
        assert_eq!(gpt4.status, "unhealthy");
        assert_eq!(gpt4.latency_ms, 999.0);
        assert_eq!(gpt4.error, "boom");
        assert!(gpt4.checked_at.is_none());
        let gpt4o = list.iter().find(|r| r.model == "gpt-4o").unwrap();
        assert_eq!(gpt4o.status, "healthy");
        assert!(store.list_model_health(&other.id).await.unwrap().is_empty());

        // 删除渠道 ⇒ model_health 级联清理。
        assert!(store.delete_provider(&p.id).await.unwrap());
        assert!(store.list_model_health(&p.id).await.unwrap().is_empty());
    }

    /// 渠道的模型清单里删掉某个模型后,它的健康记录跟着清掉;清单里还在的与
    /// 其它渠道的记录不动;没动清单的 PATCH 不触发清理。2026-12-12 实录:MiniMax
    /// 下架了 M2 / M2.1,从清单里拿掉之后面板上仍一直挂着这两个模型的红叉。
    #[tokio::test]
    async fn removing_a_model_from_the_list_prunes_its_health_rows() {
        let (_db, store) = fixture().await;
        let p = store
            .create_provider(new_provider("p1", "sk-1"))
            .await
            .unwrap();
        let other = store
            .create_provider(new_provider("p2", "sk-2"))
            .await
            .unwrap();
        let row = |model: &str, provider_id: &str| ModelHealthRow {
            provider_id: provider_id.into(),
            model: model.into(),
            status: "unhealthy".into(),
            latency_ms: 0.0,
            error: "retired".into(),
            checked_at: None,
        };
        for (provider_id, model) in [
            (&p.id, "MiniMax-M2"),
            (&p.id, "MiniMax-M2.5"),
            (&other.id, "MiniMax-M2"),
        ] {
            store
                .upsert_model_health(row(model, provider_id))
                .await
                .unwrap();
        }

        // 只改备注:清单没动,不清理
        store
            .apply_provider_patch(
                &p.id,
                StoredProviderPatch {
                    note: Some("keep".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(store.list_model_health(&p.id).await.unwrap().len(), 2);

        // 清单里去掉 M2:M2 的记录清掉,别的不动
        let updated = store
            .apply_provider_patch(
                &p.id,
                StoredProviderPatch {
                    models_json: Some(r#"["MiniMax-M2.5"]"#.into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .expect("渠道存在");
        assert_eq!(updated.models, r#"["MiniMax-M2.5"]"#);
        let left = store.list_model_health(&p.id).await.unwrap();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].model, "MiniMax-M2.5");
        assert_eq!(store.list_model_health(&other.id).await.unwrap().len(), 1);

        // 清空清单:该渠道的记录全清
        store
            .apply_provider_patch(
                &p.id,
                StoredProviderPatch {
                    models_json: Some("[]".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(store.list_model_health(&p.id).await.unwrap().is_empty());
    }

    /// 模型健康分页:按渠道过滤(空串 = 不过滤)、稳定序、total 不随分页变。
    #[tokio::test]
    async fn list_model_health_scoped_filters_pages_and_keeps_total() {
        let (_db, store) = fixture().await;
        let a = store
            .create_provider(new_provider("a", "k1"))
            .await
            .unwrap();
        let b = store
            .create_provider(new_provider("b", "k2"))
            .await
            .unwrap();
        let row = |provider_id: &str, model: &str| ModelHealthRow {
            provider_id: provider_id.to_string(),
            model: model.to_string(),
            status: "healthy".into(),
            latency_ms: 1.0,
            error: String::new(),
            checked_at: Some(chrono::Utc::now()),
        };
        for r in [
            row(&a.id, "gpt-4"),
            row(&a.id, "a-model"),
            row(&b.id, "gpt-4"),
        ] {
            store.upsert_model_health(r).await.unwrap();
        }

        let (total, page) = store
            .list_model_health_scoped(Some(&a.id), 10, 0)
            .await
            .unwrap();
        assert_eq!(total, 2);
        assert!(
            page.iter()
                .all(|r| r.provider_id == a.id && r.checked_at.is_some())
        );
        let models = |rows: &[ModelHealthRow]| -> Vec<String> {
            rows.iter().map(|r| r.model.clone()).collect()
        };
        assert_eq!(models(&page), ["a-model", "gpt-4"], "渠道内按 model 稳定序");

        // 空串 = 不过滤;跨渠道按 (provider, model) 稳定序
        let (total, page) = store
            .list_model_health_scoped(Some(""), 10, 0)
            .await
            .unwrap();
        assert_eq!((total, page.len()), (3, 3));
        let keys = |rows: &[ModelHealthRow]| -> Vec<(String, String)> {
            rows.iter()
                .map(|r| (r.provider_id.clone(), r.model.clone()))
                .collect()
        };
        let all = keys(&page);
        let mut sorted = all.clone();
        sorted.sort();
        assert_eq!(all, sorted);

        // 分页:total 是过滤后的总数,不随页变
        let (total, page) = store.list_model_health_scoped(None, 2, 0).await.unwrap();
        assert_eq!((total, page.len()), (3, 2));
        assert_eq!(keys(&page), all[..2]);
        let (total, page) = store.list_model_health_scoped(None, 2, 2).await.unwrap();
        assert_eq!((total, page.len()), (3, 1));
        assert_eq!(keys(&page), all[2..]);
    }

    /// 列表:q 大小写不敏感模糊、is_active 过滤、分页与 total、
    /// created_at DESC 序(最新建的在最前)。
    #[tokio::test]
    async fn list_providers_filter_paging_and_order() {
        let (_db, store) = fixture().await;
        let a = store
            .create_provider(new_provider("Alpha One", "k1"))
            .await
            .unwrap();
        let _b = store
            .create_provider(new_provider("beta two", "k2"))
            .await
            .unwrap();
        let c = store
            .create_provider(new_provider("Gamma Three", "k3"))
            .await
            .unwrap();

        let (total, page) = store.list_providers("", None, 10, 0).await.unwrap();
        assert_eq!(total, 3);
        assert_eq!(page.len(), 3);
        // created_at DESC:最后建的最前(应用时钟写入,微秒级可判)。
        assert_eq!(page[0].id, c.id);
        assert_eq!(page[2].id, a.id);

        // 大小写不敏感模糊。
        let (total, page) = store.list_providers("aLpH", None, 10, 0).await.unwrap();
        assert_eq!(total, 1);
        assert_eq!(page[0].name, "Alpha One");

        // is_active 过滤。
        store
            .update_provider(
                &c.id,
                ProviderPatch {
                    is_active: Some(false),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let (total, page) = store.list_providers("", Some(true), 10, 0).await.unwrap();
        assert_eq!(total, 2);
        assert!(page.iter().all(|p| p.is_active));
        let (total, page) = store.list_providers("", Some(false), 10, 0).await.unwrap();
        assert_eq!(total, 1);
        assert_eq!(page[0].id, c.id);

        // 分页。
        let (total, page) = store.list_providers("", None, 2, 0).await.unwrap();
        assert_eq!((total, page.len()), (3, 2));
        let (total, page) = store.list_providers("", None, 2, 2).await.unwrap();
        assert_eq!((total, page.len()), (3, 1));

        // active_channels 只含启用渠道。
        assert_eq!(store.active_channels().await.unwrap().len(), 2);
    }

    /// 管理面装配所需的方法:密文原样建行/回读、PATCH、priority 序、模型集合、
    /// key_hash 归属、健康 ping 与 EMA 读侧。
    #[tokio::test]
    async fn integration_stored_config_patch_and_helpers() {
        let (_db, store) = fixture().await;
        // 密文原样建行(不经 encrypt;模拟管理面已加密的入库路径)
        let cfg = StoredProviderConfig {
            name: "p1".into(),
            provider_type: "openai".into(),
            openai_base_url: "http://up".into(),
            api_key_stored: "enc:v1:cipher-blob".into(),
            key_hash: "hash-1".into(),
            models_json: r#"["gpt-4"]"#.to_string(),
            model_mapping_json: r#"{"claude-":"gpt-4"}"#.to_string(),
            protocols_json: r#"["openai"]"#.to_string(),
            priority: 7,
            ..Default::default()
        };
        let created = store.insert_provider_stored("prov-a", &cfg).await.unwrap();
        assert_eq!(created.id, "prov-a");
        assert_eq!(created.api_key, "enc:v1:cipher-blob", "密文原样落库");

        // 回读:密文 + key_hash + JSON 字段原样往返
        let stored = store.read_provider_stored("prov-a").await.unwrap().unwrap();
        assert_eq!(stored.api_key_stored, "enc:v1:cipher-blob");
        assert_eq!(stored.key_hash, "hash-1");
        assert_eq!(stored.models_json, r#"["gpt-4"]"#);
        assert_eq!(stored.model_mapping_json, r#"{"claude-":"gpt-4"}"#);
        assert_eq!(stored.priority, 7);
        assert!(
            store
                .read_provider_stored("missing")
                .await
                .unwrap()
                .is_none()
        );

        // PATCH:密文成对换 + 重启用清禁用态
        store
            .record_channel_result("prov-a", 5.0, 0.2, "unhealthy", 3, Some("禁用"))
            .await
            .unwrap();
        let updated = store
            .apply_provider_patch(
                "prov-a",
                StoredProviderPatch {
                    api_key_stored: Some("enc:v2:new".into()),
                    key_hash: Some("hash-2".into()),
                    is_active: Some(true),
                    priority: Some(9),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert!(updated.is_active);
        assert_eq!(updated.disabled_reason, "", "重启用清禁用态");
        assert_eq!(updated.consecutive_failures, 0);
        assert_eq!(
            store
                .read_provider_stored("prov-a")
                .await
                .unwrap()
                .unwrap()
                .key_hash,
            "hash-2"
        );
        assert!(
            store
                .apply_provider_patch("missing", StoredProviderPatch::default())
                .await
                .unwrap()
                .is_none()
        );

        // priority 序:name 并列决胜
        store
            .insert_provider_stored(
                "prov-b",
                &StoredProviderConfig {
                    name: "b".into(),
                    openai_base_url: "http://up".into(),
                    priority: 3,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let (total, page) = store
            .list_providers_by_priority(None, None, 10, 0)
            .await
            .unwrap();
        assert_eq!(total, 2);
        assert_eq!(page[0].id, "prov-a", "priority 9 > 3");

        // 模型集合(含禁用渠道)与 key 归属
        let models = store.all_channel_models().await.unwrap();
        assert!(models.contains("gpt-4"));
        store
            .insert_provider_stored(
                "prov-c",
                &StoredProviderConfig {
                    name: "c".into(),
                    openai_base_url: "http://up".into(),
                    api_key_stored: "enc".into(),
                    key_hash: "hash-1".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            store.find_key_owner("hash-1", "prov-a").await.unwrap(),
            Some("c".into())
        );
        assert_eq!(
            store.find_key_owner("hash-2", "prov-a").await.unwrap(),
            None,
            "排除自身后无归属"
        );

        // 健康 ping:只动 health_status/last_health_check
        store
            .record_health_ping("prov-a", "degraded")
            .await
            .unwrap();
        let m = store.provider_metrics("prov-a").await.unwrap().unwrap();
        assert_eq!(m.latency_ms, 5.0, "ping 不覆盖 EMA");
        let after = store.get_provider("prov-a").await.unwrap().unwrap();
        assert_eq!(after.health_status, "degraded");
        assert!(store.provider_metrics("missing").await.unwrap().is_none());
    }

    /// 加列回归(fa5aef7)的 PostgreSQL 形态:渠道行在建、但没有这一列的值
    /// (旧二进制的建行不写它),再跑新二进制启动时的幂等迁移。存量行读回
    /// 空串(与列默认值一致),建行 / 改行 / 回读照常。
    #[tokio::test]
    async fn ensure_schema_adds_balance_url_to_populated_provider_table() {
        let (db, store) = fixture().await;
        db.pool()
            .client()
            .await
            .unwrap()
            .execute(
                "INSERT INTO providers (id, name, openai_base_url, created_at, updated_at)
                 VALUES ('prov-old', 'old', 'http://up', now(), now())",
                &[],
            )
            .await
            .unwrap();
        let cfg = StoredProviderConfig {
            name: "new".into(),
            openai_base_url: "http://up".into(),
            balance_url: "https://up.example/balance".into(),
            ..Default::default()
        };

        // 升级:新二进制启动时的幂等迁移。
        db.pool().ensure_schema().await.expect("ensure_schema");

        // 存量行:这一列是空串;此刻表里只有这一条。
        let legacy = store
            .read_provider_stored("prov-old")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(legacy.balance_url, "", "存量行回填");
        assert_eq!(store.list_providers("", None, 10, 0).await.unwrap().0, 1);
        // 升级后:建行、回读、改余额地址照常。
        let created = store
            .insert_provider_stored("prov-new", &cfg)
            .await
            .unwrap();
        assert_eq!(created.balance_url, "https://up.example/balance");
        assert_eq!(
            store
                .get_provider("prov-new")
                .await
                .unwrap()
                .unwrap()
                .balance_url,
            "https://up.example/balance"
        );
        store
            .apply_provider_patch(
                "prov-old",
                StoredProviderPatch {
                    balance_url: Some("https://old.example/balance".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            store
                .read_provider_stored("prov-old")
                .await
                .unwrap()
                .unwrap()
                .balance_url,
            "https://old.example/balance"
        );
        // 幂等:下次启动再跑一遍不报错。
        db.pool().ensure_schema().await.expect("幂等");
    }

    /// 管理视图分类:按适配器是否为反代应用划分,而不是"channel_kind 非空
    /// 即反代"。回归——DeepSeek 预设有了自己的 channel_kind 之后被旧谓词划进
    /// 反代页,在标准渠道页建完就"消失"。
    #[tokio::test]
    async fn category_splits_by_adapter_not_by_kind_presence() {
        let (_db, store) = fixture().await;
        for (id, kind) in [
            ("p-generic", ""),
            ("p-deepseek", "deepseek"),
            ("p-zcode", "zcode"),
            // 更新版本二进制写入的未知类型:按 generic 回退归标准页
            ("p-unknown", "from-the-future"),
        ] {
            store
                .insert_provider_stored(
                    id,
                    &StoredProviderConfig {
                        name: id.into(),
                        openai_base_url: "http://up".into(),
                        channel_kind: kind.into(),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        let ids = |rows: Vec<aikun_channels::Provider>| -> Vec<String> {
            rows.into_iter().map(|p| p.id).collect()
        };
        let (total, standard) = store
            .list_providers_by_priority(Some("standard"), None, 100, 0)
            .await
            .unwrap();
        assert_eq!(total, 3);
        assert_eq!(
            ids(standard),
            ["p-deepseek", "p-generic", "p-unknown"],
            "通用 / DeepSeek / 未知类型归标准页"
        );
        let (total, proxy) = store
            .list_providers_by_priority(Some("proxy"), None, 100, 0)
            .await
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(ids(proxy), ["p-zcode"], "只有反代应用归反代页");
        let err = store
            .list_providers_by_priority(Some("bogus"), None, 100, 0)
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("未知分类"), "{err}");
    }

    /// kind 过滤与应用中心归组:按 kind 精确匹配,不依赖分类参数。
    #[tokio::test]
    async fn list_providers_by_priority_filters_by_kind() {
        let (_db, store) = fixture().await;
        for (id, kind, priority) in [
            ("p-generic", "", 1),
            ("p-deepseek", "deepseek", 5),
            ("p-zcode", "zcode", 3),
        ] {
            store
                .insert_provider_stored(
                    id,
                    &StoredProviderConfig {
                        name: id.into(),
                        openai_base_url: "http://up".into(),
                        channel_kind: kind.into(),
                        priority,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        let ids = |rows: Vec<aikun_channels::Provider>| -> Vec<String> {
            rows.into_iter().map(|p| p.id).collect()
        };
        let (total, page) = store
            .list_providers_by_priority(None, Some(&[" deepseek ".to_string()]), 10, 0)
            .await
            .unwrap();
        assert_eq!((total, ids(page)), (1, vec!["p-deepseek".to_string()]));
        // 分类与 kind 叠加:反代页里再按 kind 挑
        let (total, page) = store
            .list_providers_by_priority(Some("proxy"), Some(&["zcode".to_string()]), 10, 0)
            .await
            .unwrap();
        assert_eq!((total, ids(page)), (1, vec!["p-zcode".to_string()]));
        let (total, _) = store
            .list_providers_by_priority(Some("standard"), Some(&["zcode".to_string()]), 10, 0)
            .await
            .unwrap();
        assert_eq!(total, 0, "zcode 不是标准渠道");
        // 空 kind 集与缺省等价;分页不改变 total
        let (total, page) = store
            .list_providers_by_priority(None, Some(&[]), 2, 0)
            .await
            .unwrap();
        assert_eq!((total, page.len()), (3, 2));
        assert_eq!(page[0].id, "p-deepseek", "priority DESC, name ASC");
    }

    /// zcode_oauth 侧表:upsert 覆盖 + 读回 + 未见行 None + key_hash 定位。
    #[tokio::test]
    async fn zcode_oauth_upsert_and_find() {
        let (_db, store) = fixture().await;
        let p = store
            .create_provider(new_provider("z1", "jwt-1"))
            .await
            .unwrap();
        store
            .upsert_zcode_oauth(ZcodeOauthRow {
                provider_id: p.id.clone(),
                business_token: "enc:v1:abc".to_string(),
                refreshed_at: String::new(),
            })
            .await
            .unwrap();
        let row = store.find_zcode_oauth(&p.id).await.unwrap().unwrap();
        assert_eq!(row.business_token, "enc:v1:abc");
        assert_eq!(row.provider_id, p.id);
        assert!(
            chrono::DateTime::parse_from_rfc3339(&row.refreshed_at).is_ok(),
            "刷新时刻由存储盖"
        );
        // 覆盖式更新(重复登录回填)
        store
            .upsert_zcode_oauth(ZcodeOauthRow {
                provider_id: p.id.clone(),
                business_token: "enc:v1:def".to_string(),
                refreshed_at: String::new(),
            })
            .await
            .unwrap();
        let row = store.find_zcode_oauth(&p.id).await.unwrap().unwrap();
        assert_eq!(row.business_token, "enc:v1:def");
        assert!(store.find_zcode_oauth("missing").await.unwrap().is_none());
        // 空 token 读作 None
        store
            .upsert_zcode_oauth(ZcodeOauthRow {
                provider_id: p.id.clone(),
                business_token: String::new(),
                refreshed_at: String::new(),
            })
            .await
            .unwrap();
        assert!(store.find_zcode_oauth(&p.id).await.unwrap().is_none());
        // key_hash → 渠道 id(登录重复时定位既有渠道)
        let hash = crate::password::hash_api_key("jwt-1");
        let id = store
            .find_provider_id_by_key_hash(&hash)
            .await
            .unwrap()
            .expect("按 hash 定位渠道 id");
        assert_eq!(id, p.id);
        assert_eq!(store.find_provider_id_by_key_hash("").await.unwrap(), None);
        assert_eq!(
            store
                .find_provider_id_by_key_hash("no-such-hash")
                .await
                .unwrap(),
            None
        );
    }

    /// 删除渠道级联清理按渠道挂的侧表:zcode_oauth(登录业务 token)、
    /// zcode_account(账号信息缓存)、proxy_task(任务快照)。回归:此前只清
    /// model_health,这三张表的行永久残留——凭据过期删渠道后,过期 token
    /// 与账号快照一直留在库里。
    #[tokio::test]
    async fn delete_provider_cascades_side_tables() {
        let (_db, store) = fixture().await;
        let p = store
            .create_provider(new_provider("z1", "jwt-1"))
            .await
            .unwrap();
        let other = store
            .create_provider(new_provider("z2", "jwt-2"))
            .await
            .unwrap();
        for id in [&p.id, &other.id] {
            store
                .upsert_zcode_oauth(ZcodeOauthRow {
                    provider_id: id.clone(),
                    business_token: "enc:v1:abc".to_string(),
                    refreshed_at: String::new(),
                })
                .await
                .unwrap();
            store
                .upsert_zcode_account(ZcodeAccountRow {
                    provider_id: id.clone(),
                    info: r#"{"account_id":"a1"}"#.to_string(),
                    fetched_at: String::new(),
                })
                .await
                .unwrap();
            store
                .upsert_proxy_task(ProxyTaskRow {
                    provider_id: id.clone(),
                    task_type: "zcode_claim".to_string(),
                    last_run_at: String::new(),
                    source: "auto".to_string(),
                    claimed: vec![],
                    skipped: vec![],
                    problems: vec![],
                })
                .await
                .unwrap();
        }
        assert!(store.delete_provider(&p.id).await.unwrap());
        assert!(store.find_zcode_oauth(&p.id).await.unwrap().is_none());
        assert!(store.find_zcode_account(&p.id).await.unwrap().is_none());
        // 另一个渠道的行原样保留
        assert!(store.find_zcode_oauth(&other.id).await.unwrap().is_some());
        assert!(store.find_zcode_account(&other.id).await.unwrap().is_some());
        let tasks = store.list_proxy_tasks(None).await.unwrap();
        assert_eq!(tasks.len(), 1, "{tasks:?}");
        assert_eq!(tasks[0].provider_id, other.id);
    }

    /// 运行参数:`settings` 表按 key 整值覆盖,读不到为 None。
    #[tokio::test]
    async fn settings_upsert_overwrites_and_reads_back() {
        let (_db, store) = fixture().await;
        assert_eq!(store.get_setting("minimax_checkin").await.unwrap(), None);

        let first = json!({"enabled": true, "hour": 9, "minute": 30, "jitter_secs": 300});
        store.set_setting("minimax_checkin", &first).await.unwrap();
        assert_eq!(
            store.get_setting("minimax_checkin").await.unwrap(),
            Some(first.clone())
        );

        // 整值覆盖(不是逐字段合并):缺省时刻的对象换掉上一次的完整对象
        let second = json!({"enabled": false});
        store.set_setting("minimax_checkin", &second).await.unwrap();
        assert_eq!(
            store.get_setting("minimax_checkin").await.unwrap(),
            Some(second)
        );

        // 各 key 互不影响;嵌套对象与数组原样往返
        let nested = json!({"enabled": false, "days": [1, 2, 3], "ui": {"a": null}});
        store
            .set_setting("workbuddy_activity", &nested)
            .await
            .unwrap();
        assert_eq!(
            store.get_setting("workbuddy_activity").await.unwrap(),
            Some(nested)
        );
        assert_eq!(store.get_setting("qoder_activity").await.unwrap(), None);
    }

    /// 代理池 CRUD、任务快照按类型过滤与稳定序、账号信息缓存的 JSON 往返、
    /// 全部渠道的模型集合,以及侧表的外键:给不存在的渠道写侧表会被拒。
    #[tokio::test]
    async fn proxies_task_snapshots_and_zcode_account_round_trip() {
        let (_db, store) = fixture().await;

        // 代理池:id 由存储生成(ULID),名称序,部分更新保留没改的列
        let second = store
            .create_proxy(NewProxyRow {
                name: "b-prox".into(),
                url: "socks5://127.0.0.1:1080".into(),
                note: String::new(),
            })
            .await
            .unwrap();
        assert!(
            second.id.len() == 26
                && second
                    .id
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()),
            "{}",
            second.id
        );
        store
            .create_proxy(NewProxyRow {
                name: "a-prox".into(),
                url: "http://127.0.0.1:8080".into(),
                note: "n".into(),
            })
            .await
            .unwrap();
        let listed = store.list_proxies().await.unwrap();
        assert_eq!(proxy_names(&listed), ["a-prox", "b-prox"], "名称序");
        assert_eq!(
            store.find_proxy(&second.id).await.unwrap().unwrap().url,
            "socks5://127.0.0.1:1080"
        );
        assert!(store.find_proxy("missing").await.unwrap().is_none());

        let edited = store
            .update_proxy(
                &second.id,
                &ProxyUpdate {
                    note: Some("edited".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                edited.name.as_str(),
                edited.url.as_str(),
                edited.note.as_str()
            ),
            ("b-prox", "socks5://127.0.0.1:1080", "edited")
        );
        assert!(
            store
                .update_proxy("missing", &ProxyUpdate::default())
                .await
                .unwrap()
                .is_none()
        );

        assert!(store.delete_proxy(&second.id).await.unwrap());
        assert!(!store.delete_proxy(&second.id).await.unwrap());
        let listed = store.list_proxies().await.unwrap();
        assert_eq!(proxy_names(&listed), ["a-prox"]);

        // 任务快照:按类型过滤、(provider, task_type) 稳定序、时间由存储盖
        let p1 = store
            .create_provider(new_provider("p1", "k1"))
            .await
            .unwrap();
        let p2 = store
            .create_provider(new_provider("p2", "k2"))
            .await
            .unwrap();
        let task = |provider_id: &str, task_type: &str, claimed: &[&str]| ProxyTaskRow {
            provider_id: provider_id.to_string(),
            task_type: task_type.to_string(),
            last_run_at: String::new(),
            source: "auto".into(),
            claimed: claimed.iter().map(|s| s.to_string()).collect(),
            skipped: Vec::new(),
            problems: vec!["boom".into()],
        };
        store
            .upsert_proxy_task(task(&p1.id, "checkin", &["a"]))
            .await
            .unwrap();
        store
            .upsert_proxy_task(task(&p1.id, "claim", &[]))
            .await
            .unwrap();
        store
            .upsert_proxy_task(task(&p2.id, "checkin", &["b", "c"]))
            .await
            .unwrap();

        let checkins = store.list_proxy_tasks(Some("checkin")).await.unwrap();
        let find = |rows: &[ProxyTaskRow], pid: &str| -> Option<ProxyTaskRow> {
            rows.iter().find(|t| t.provider_id == pid).cloned()
        };
        assert_eq!(checkins.len(), 2);
        let one = find(&checkins, &p1.id).unwrap();
        assert_eq!(one.claimed, ["a"]);
        assert_eq!(one.problems, ["boom"]);
        assert_eq!(one.source, "auto");
        assert!(
            chrono::DateTime::parse_from_rfc3339(&one.last_run_at).is_ok(),
            "时间由存储盖"
        );
        assert_eq!(find(&checkins, &p2.id).unwrap().claimed, ["b", "c"]);
        assert_eq!(store.list_proxy_tasks(None).await.unwrap().len(), 3);
        assert!(
            store
                .list_proxy_tasks(Some("nope"))
                .await
                .unwrap()
                .is_empty()
        );

        // 侧表对渠道行有外键:给不存在的渠道写侧表被拒
        let err = store
            .upsert_proxy_task(task("no-such-provider", "checkin", &[]))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("proxy_tasks_provider_id_fkey"), "{err}");
        let err = store
            .upsert_model_health(ModelHealthRow {
                provider_id: "no-such-provider".into(),
                model: "m".into(),
                status: "healthy".into(),
                latency_ms: 1.0,
                error: String::new(),
                checked_at: None,
            })
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("model_health_provider_id_fkey"), "{err}");

        // 账号信息缓存:对象按文档存(读回紧凑 JSON);不是合法 JSON 的文本逐字往返
        store
            .upsert_zcode_account(ZcodeAccountRow {
                provider_id: p1.id.clone(),
                info: r#" {"account_id":"a1"} "#.into(),
                fetched_at: String::new(),
            })
            .await
            .unwrap();
        let got = store.find_zcode_account(&p1.id).await.unwrap().unwrap();
        assert_eq!(got.info, r#"{"account_id":"a1"}"#);
        assert!(chrono::DateTime::parse_from_rfc3339(&got.fetched_at).is_ok());
        assert!(store.find_zcode_account(&p2.id).await.unwrap().is_none());
        store
            .upsert_zcode_account(ZcodeAccountRow {
                provider_id: p1.id.clone(),
                info: "not json".into(),
                fetched_at: String::new(),
            })
            .await
            .unwrap();
        let raw = store.find_zcode_account(&p1.id).await.unwrap().unwrap();
        assert_eq!(raw.info, "not json");

        // 全部渠道的模型集合(含禁用渠道)
        assert_eq!(
            store.all_channel_models().await.unwrap(),
            HashSet::from(["gpt-4".to_string(), "gpt-4o".to_string()])
        );
    }

    /// 落库前的把关:重复 id(主键)、超出 32 位范围的整数、不是对象的
    /// model_mapping 都被拒且不动库;解析不出的 JSON 按空集 / `{}` 落库。
    #[tokio::test]
    async fn stored_writes_reject_duplicate_ids_bad_numbers_and_non_object_mapping() {
        let (_db, store) = fixture().await;
        let cfg = StoredProviderConfig {
            name: "p1".into(),
            openai_base_url: "http://up".into(),
            ..Default::default()
        };
        store.insert_provider_stored("prov-a", &cfg).await.unwrap();
        let err = store
            .insert_provider_stored("prov-a", &cfg)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("providers_pkey"), "{err}");

        // 整数列越界:建行与 PATCH 都拒绝,行保持原值
        let err = store
            .insert_provider_stored(
                "prov-wide",
                &StoredProviderConfig {
                    priority: i64::from(i32::MAX) + 1,
                    ..cfg.clone()
                },
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("priority"), "{err}");
        assert!(
            store.get_provider("prov-wide").await.unwrap().is_none(),
            "被拒的建行不落库"
        );
        for (patch, expected) in [
            (
                StoredProviderPatch {
                    max_retries: Some(i64::from(i32::MIN) - 1),
                    ..Default::default()
                },
                "max_retries",
            ),
            (
                StoredProviderPatch {
                    timeout_secs: Some(i64::from(i32::MAX) + 1),
                    ..Default::default()
                },
                "timeout_secs",
            ),
        ] {
            let err = store
                .apply_provider_patch("prov-a", patch)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains(expected), "{err}");
        }
        assert_eq!(
            store
                .read_provider_stored("prov-a")
                .await
                .unwrap()
                .unwrap()
                .priority,
            0
        );

        // JSON:解析不出 / 不是字符串数组 ⇒ 空集或 {};model_mapping 不是对象 ⇒ 拒绝
        let lenient = store
            .create_provider(NewProvider {
                models_json: "not json".into(),
                model_mapping_json: "{broken".into(),
                protocols_json: r#"["openai", 5]"#.into(),
                ..new_provider("lenient", "k")
            })
            .await
            .unwrap();
        assert_eq!(lenient.models, "[]");
        assert_eq!(lenient.model_mapping, "{}");
        assert_eq!(lenient.protocols, "[]");
        let err = store
            .create_provider(NewProvider {
                model_mapping_json: "[1,2]".into(),
                ..new_provider("strict", "k")
            })
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("JSON 对象"), "{err}");
        assert!(store.get_provider("nope").await.unwrap().is_none());
        let err = store
            .update_provider(
                &lenient.id,
                ProviderPatch {
                    model_mapping_json: Some("42".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("JSON 对象"), "{err}");
        let err = store
            .apply_provider_patch(
                &lenient.id,
                StoredProviderPatch {
                    model_mapping_json: Some("\"text\"".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("JSON 对象"), "{err}");
        assert_eq!(
            store
                .get_provider(&lenient.id)
                .await
                .unwrap()
                .unwrap()
                .model_mapping,
            "{}",
            "被拒的 PATCH 不落库"
        );
    }
    #[tokio::test]
    async fn activity_claim_is_persisted_per_slot_and_day() {
        let (_db, store) = fixture().await;
        let day = 21_000;
        let at = day * 86_400 - 28_800 + 36_000;
        let key = "activity_runs";
        store
            .set_setting(key, &json!({"claim@0": at}))
            .await
            .unwrap();
        // 上一版 WorkBuddy 保存的纯时间戳同样阻止同日重复跑。
        assert!(
            !store
                .try_start_activity(key, "claim@0", day, at + 60)
                .await
                .unwrap()
        );
        let (first, second) = tokio::join!(
            store.try_start_activity(key, "claim@43200", day, at + 43_200),
            store.try_start_activity(key, "claim@43200", day, at + 43_200),
        );
        assert_ne!(first.unwrap(), second.unwrap());
        assert!(
            store
                .try_start_activity(key, "claim@0", day + 1, at + 86_400)
                .await
                .unwrap()
        );
        assert_eq!(
            store.get_setting(key).await.unwrap().unwrap()["claim@43200"]["at"],
            at + 43_200
        );
    }
}
