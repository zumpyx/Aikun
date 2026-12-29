//! # PostgreSQL 计费域实现
//!
//! 覆盖的表:`model_prices`、`request_logs`、`request_ledger_dedup`、
//! `api_key_usage_daily`、`usage_daily`、`billing_transactions`、
//! `redemption_codes`、`channel_affinity`。
//!
//! ## 两条红线(任何时候不许变)
//!
//! 1. **计费扣费事务原子性**:[`BillingStore::record_request`] 的幂等哨兵 +
//!    日志插入 + 日用量计数器累加 + 余额扣减在同一个事务里(统一经
//!    `tx_run!`:出错立即回滚)。价格折算在事务**外**(进程内价格缓存),
//!    `cost_micro` 为 0 不写余额,api_key 为 None 不计计数器。
//! 2. **兑换码核销事务原子性**:[`BillingStore::redeem_code`] 的校验
//!    (unused / 未过期)→ 标记 used → 用户余额入账 → 记 billing_transactions
//!    在同一个事务里;带条件的 UPDATE 只让并发兑换同一个码的事务中的一个
//!    命中,其余落空且不产生任何写入。
//!
//! ## 实现约定
//!
//! * **金额一律 i64 微元**(balance / cost / amount / balance_after /
//!   redemption amount);价格表(prompt / completion / cached,元 / 1M tokens)
//!   保持 f64。
//! * **单一时钟**:时间全部来自应用时钟。每个方法取一次 `Utc::now()` 作为
//!   参数绑定,SQL 里不出现 `now()`——库与应用时钟不一致时,过期判定与
//!   日界不会漂移。
//! * **ID**:trait 面的 id 一律是裸字符串(新建行 = ULID,旧行沿用
//!   历史形态);入参容忍 `表:key` 的完整写法([`record_key`] 归一)。
//! * **热路径不设外键**:记账相关表的关联列直接写入,不做存在性预检;
//!   悬空的关联在读侧(`query_logs` / `get_affinity` 等)降级为 None。
//! * **日界一律 UTC**:明细按 `(created_at AT TIME ZONE 'UTC')::date` 归日,
//!   与计数器、汇总表的 `day` 一致。日期范围在应用侧换算成时刻区间后
//!   作为参数绑定(能走 `created_at` 上的索引)。
//! * `purge_expired_logs`:每批一条语句——先按 (user, 日) 把将被删除的
//!   明细累加进 `usage_daily`(对账依据永久保留),再删明细;幂等(明细删掉
//!   后不再进聚合)。
//! * 价格缓存令牌 `price_table_token`:口径 = 行数 + 最新 `updated_at`;
//!   价格的每次写入都会 bump `updated_at`。
//! * `seed_default_prices_if_empty`:复用 `crate::pricing` 的快照(汇率折算
//!   口径不变);价格表非空返回 0。

use chrono::{DateTime, Duration, NaiveDate, Utc};
use deadpool_postgres::Client;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

use super::{PgPool, ts, tx_run};
use crate::{CacheToken, KeyUsageSnapshot, PriceRule, StoreError};

// ---------- 对外类型(二进制依赖,形态不变) ----------

/// 一笔请求的记账入参(cost 由调用方按进程内价格缓存折算后传入,微元)。
#[derive(Debug, Clone)]
pub struct RequestLedgerEntry {
    /// 请求追踪号(网关入口生成的 UUID v4,9.6;一次多渠道重试的各次
    /// 落账共享同一 id)。迁移旧行等历史数据无此值(库内可空)。
    pub request_id: Option<String>,
    pub user_id: String,
    pub api_key_id: Option<String>,
    pub provider_id: Option<String>,
    pub model: String,
    pub request_type: String,
    pub prompt_tokens: i32,
    pub completion_tokens: i32,
    pub total_tokens: i32,
    pub cached_tokens: i32,
    pub latency_ms: i32,
    pub status_code: i32,
    pub success: bool,
    pub error_message: Option<String>,
    /// 单次请求费用(微元);0 = 不扣(失败路径/缓存 free)。
    pub cost_micro: i64,
}

/// per-provider 滚动用量聚合(容量/预算估算用)。
#[derive(Debug, Clone, Default)]
pub struct ProviderUsageRow {
    pub provider_id: String,
    pub tokens_10m: i64,
    pub tokens_1h: i64,
    pub tokens_today: i64,
    pub tokens_month: i64,
    pub requests_10m: i64,
}

/// 日志行(管理面/用户自助日志列表出参;关联维度已读侧解析为字符串)。
#[derive(Debug, Clone)]
pub struct LogRow {
    pub id: String,
    /// 请求追踪号(9.6;旧行为空)。
    pub request_id: Option<String>,
    pub user_id: Option<String>,
    pub username: Option<String>,
    pub api_key_id: Option<String>,
    /// API Key 的名称(关联已删除时 None)。
    pub api_key_name: Option<String>,
    pub provider_id: Option<String>,
    pub provider_name: Option<String>,
    pub model: String,
    pub request_type: String,
    pub prompt_tokens: i32,
    pub completion_tokens: i32,
    pub total_tokens: i32,
    pub cached_tokens: i32,
    pub latency_ms: i32,
    pub status_code: i32,
    pub success: bool,
    pub error_message: Option<String>,
    pub cost_micro: i64,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// 日志过滤(None = 不过滤)。
#[derive(Debug, Clone, Default)]
pub struct LogFilters {
    pub user_id: Option<String>,
    pub api_key_id: Option<String>,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub success: Option<bool>,
    pub since: Option<chrono::DateTime<chrono::Utc>>,
    pub until: Option<chrono::DateTime<chrono::Utc>>,
    /// 关键词搜索:按空白拆词(最多 8 个词、只取前 200 个字符),每个词都要命中
    /// 模型 / 错误信息 / 请求追踪号 / 渠道名 / 用户名 / API Key 名称或后缀里的
    /// 任一列(大小写不敏感的子串);纯数字的词另按 HTTP 状态码精确匹配;
    /// `%` `_` `\` 按字面匹配。None / 空白 = 不过滤。
    pub q: Option<String>,
}

/// 兑换结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedeemOutcome {
    /// 核销成功,入账面值(微元)与账后余额(微元)。
    Redeemed {
        amount_micro: i64,
        balance_after_micro: i64,
    },
    /// 码不存在 / 已用 / 已禁用 / 已过期(不区分,防枚举)。
    Invalid,
}

/// 计费域能力。
#[async_trait::async_trait]
pub trait BillingStore: Send + Sync {
    // ---- 价格表 ----

    /// 全量价格条目(进程内缓存消费;顺序不限)。
    async fn price_rules(&self) -> Result<Vec<PriceRule>, StoreError>;

    /// 价格表缓存令牌(count + max updated_at)。
    async fn price_table_token(&self) -> Result<CacheToken, StoreError>;

    /// 价格表为空时播种内置默认价(复用 crate::pricing 快照),返回导入
    /// 条数;非空返回 0(不覆盖手工数据)。
    async fn seed_default_prices_if_empty(&self) -> Result<usize, StoreError>;

    /// 创建/按模型 upsert 价格;model 唯一。
    async fn upsert_price(&self, rule: PriceRule) -> Result<PriceRule, StoreError>;

    /// 删除价格;返回是否删除。
    async fn delete_price(&self, model: &str) -> Result<bool, StoreError>;

    /// 价格列表(ORDER BY model 字节序),返回 (total, 页)。
    async fn list_prices(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<PriceRule>), StoreError>;

    // ---- 记账热路径(红线 1) ----

    /// 原子记账:请求日志 + 日用量计数器 + 余额扣减(见文件头红线 1)。
    async fn record_request(&self, entry: RequestLedgerEntry) -> Result<(), StoreError>;

    /// 单 key 限额 + 当日已用(计数器点查;行不存在按 0 返回)。
    async fn key_limits_and_usage(
        &self,
        api_key_id: &str,
        date: chrono::NaiveDate,
    ) -> Result<KeyUsageSnapshot, StoreError>;

    /// 从 request_log 明细重建 date 当日全部计数器(幂等:先清当日再
    /// 聚合);返回重建的 key 数。
    async fn rebuild_usage_counters(&self, date: chrono::NaiveDate) -> Result<usize, StoreError>;

    // ---- 日志 ----

    /// 日志列表(过滤 + ORDER BY created_at DESC LIMIT/OFFSET),
    /// 返回 (total, 页);dangling 关联读侧降级 None(文件头)。
    async fn query_logs(
        &self,
        filters: &LogFilters,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<LogRow>), StoreError>;

    /// 清理保留期外的明细:先聚合到 usage_daily(对账依据)再删。
    /// 返回删除条数。
    async fn purge_expired_logs(&self, retain_days: u32) -> Result<u64, StoreError>;

    /// per-provider 用量窗口聚合(总量,不要求成功):容量估算/Token 预算用。
    async fn provider_usage_windows(
        &self,
        ten_min_ago: chrono::DateTime<chrono::Utc>,
        hour_ago: chrono::DateTime<chrono::Utc>,
        day_start: chrono::DateTime<chrono::Utc>,
        month_start: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<ProviderUsageRow>, StoreError>;

    // ---- 调账(红线 1 同级:余额写 + 流水同事务) ----

    /// 管理员调账(recharge/adjust):余额变更 + billing_transaction
    /// 同一事务;amount 为微元(正/负)。返回账后余额(微元)。
    async fn adjust_balance(
        &self,
        user_id: &str,
        amount_micro: i64,
        kind: &str,
        note: &str,
    ) -> Result<i64, StoreError>;

    /// 用户调账流水(ORDER BY created_at DESC),返回 (total, 页)。
    async fn list_transactions(
        &self,
        user_id: &str,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<TransactionRow>), StoreError>;

    // ---- 兑换码(红线 2) ----

    /// 批量生成兑换码(code_hash=sha256(code),明文由调用方生成并
    /// 一次性返回);amount 面值微元。返回生成的行。
    async fn create_redemption_codes(
        &self,
        codes: Vec<NewRedemptionCode>,
    ) -> Result<Vec<RedemptionCodeRow>, StoreError>;

    /// 兑换码列表(batch/status 过滤),返回 (total, 页)。
    async fn list_redemption_codes(
        &self,
        batch: &str,
        status: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<RedemptionCodeRow>), StoreError>;

    /// 禁用兑换码(DELETE 语义:unused → disabled;已用不可禁)。
    /// 返回是否生效。
    async fn disable_redemption_code(&self, id: &str) -> Result<bool, StoreError>;

    /// 原子核销(红线 2)。
    async fn redeem_code(
        &self,
        user_id: &str,
        code_hash: &str,
    ) -> Result<RedeemOutcome, StoreError>;

    // ---- 渠道亲和(请求路径状态;归本域因其为 /v1 热路径写) ----

    /// 读 (api_key, model) 的亲和渠道;无/悬空返回 None。
    async fn get_affinity(
        &self,
        api_key_id: &str,
        model: &str,
    ) -> Result<Option<String>, StoreError>;

    /// 写亲和(主键 (api_key_id, model) 上的 UPSERT)。
    async fn set_affinity(
        &self,
        api_key_id: &str,
        model: &str,
        provider_id: &str,
    ) -> Result<(), StoreError>;

    // ---- 统计 ----

    /// 用户/全站用量汇总(usage_daily 聚合口径)。返回 (total_requests,
    /// total_tokens, total_cost_micro)。
    async fn usage_summary(
        &self,
        user_id: Option<&str>,
        since: Option<chrono::NaiveDate>,
        until: Option<chrono::NaiveDate>,
    ) -> Result<(i64, i64, i64), StoreError>;

    /// 系统概况(users/keys/providers/活跃渠道计数等)。
    async fn system_stats(&self) -> Result<SystemStats, StoreError>;

    // ---- 统计与钱包 ----

    /// 日志统计聚合(user tag get-log-stats):过滤同 [`LogFilters`],
    /// 单查询出 (total, tokens, avg_latency, success_pct, cost 微元)。
    async fn log_stats(&self, filters: &LogFilters) -> Result<LogStatsRaw, StoreError>;

    /// 钱包序列(user tag get-wallet-stats):daily 是明细(request_log)
    /// 与聚合(usage_daily)按日**合并**的两表之和(purge 同事务聚合+删除,
    /// 相加不重复计数);top_models 只看明细,按费用降序 LIMIT 8。
    /// `since_date` 形如 `YYYY-MM-DD`。
    async fn wallet_series(
        &self,
        user_id: &str,
        since_date: &str,
    ) -> Result<WalletSeries, StoreError>;

    /// 仪表盘用量聚合(admin usage-stats):近 30 天窗口的
    /// today/week/month 三组计数 + 日序列 + top 模型。
    ///
    /// 请求数与 token 是 `request_log` 明细与 `usage_daily` 聚合按日相加
    /// (清理先聚合再删,两表不重叠)。延迟与成功率只来自尚未清理的明细;
    /// 某日只剩聚合时这两项为 None。top 模型仍只统计明细。
    async fn usage_snapshot(&self) -> Result<UsageSnapshotRaw, StoreError>;

    /// 面板运营总览(明细口径):今日(UTC 日)与昨日同一时刻之前、近 24 小时三个
    /// 窗口的合计,今日分时与每分钟峰值,近 24 小时各渠道 / 各模型 / 失败分布。
    /// 只读 `request_logs`(保留期内的明细),不并 `usage_daily`;空集各项为 0。
    async fn usage_overview(&self) -> Result<UsageOverviewRaw, StoreError>;

    /// 今日请求数(admin global-stats 的第四项)。
    async fn requests_today(&self) -> Result<i64, StoreError>;

    /// 价格表分页记录(admin 计费页:含 id 与时间戳,ORDER BY model 字节序)。
    async fn list_price_records(
        &self,
        models: Option<&std::collections::HashSet<String>>,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<PriceRecordRow>), StoreError>;

    /// 插入价格行(model 撞 unique 索引 → Err,消息含
    /// `unique_model_price_model`,调用方据此映射 Constraint)。
    async fn insert_price_record(
        &self,
        model: &str,
        prompt_price: f64,
        completion_price: f64,
        cached_price: Option<f64>,
    ) -> Result<PriceRecordRow, StoreError>;

    /// 按 id 部分更新价格(None = 不动;cached_price 双层三态);
    /// updated_at 必 bump(价格缓存令牌)。未命中 None。
    async fn update_price_record(
        &self,
        id: &str,
        model: Option<&str>,
        prompt_price: Option<f64>,
        completion_price: Option<f64>,
        cached_price: Option<Option<f64>>,
    ) -> Result<Option<PriceRecordRow>, StoreError>;

    /// 按 id 删除价格;返回是否删除。
    async fn delete_price_record(&self, id: &str) -> Result<bool, StoreError>;

    /// 调账流水分页(admin 视角:user_id None/空 = 全部;带兑换者用户名,
    /// dangling 降级 None)。ORDER BY created_at DESC, id DESC。
    async fn list_transactions_scoped(
        &self,
        user_id: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<TxRecordFull>), StoreError>;

    /// 按 id 读单个兑换码(disable 三态判定的存在性回查)。
    async fn get_redemption_code(&self, id: &str) -> Result<Option<RedemptionCodeRow>, StoreError>;
}

/// 日志统计聚合原文(修约与换算在调用方)。
#[derive(Debug, Clone, Copy, Default)]
pub struct LogStatsRaw {
    pub total_requests: i64,
    pub total_tokens: i64,
    pub avg_latency_ms: f64,
    /// 百分数(0..100)
    pub success_rate_pct: f64,
    pub total_cost_micro: i64,
}

/// 钱包序列(daily 已合并明细 + 聚合两表)。
#[derive(Debug, Clone, Default)]
pub struct WalletSeries {
    /// (date "YYYY-MM-DD", cost_micro, tokens, requests) 按日升序。
    pub daily: Vec<(String, i64, i64, i64)>,
    /// (model, cost_micro, requests) 按费用降序 LIMIT 8(明细口径)。
    pub top_models: Vec<(String, i64, i64)>,
}

/// 仪表盘一日用量。延迟与成功率只在该日仍有请求明细时为 Some;
/// 只剩 `usage_daily` 聚合时为 None(聚合表不记这两项)。
#[derive(Debug, Clone)]
pub struct UsageDayRaw {
    pub date: String,
    pub requests: i64,
    pub tokens: i64,
    pub avg_latency_ms: Option<f64>,
    pub success_rate_pct: Option<f64>,
}

/// 仪表盘用量聚合原文(近 30 天窗口)。
#[derive(Debug, Clone, Default)]
pub struct UsageSnapshotRaw {
    pub today: (i64, i64),
    pub week: (i64, i64),
    pub month: (i64, i64),
    /// 按日期升序。
    pub daily: Vec<UsageDayRaw>,
    /// (model, requests, tokens) 按请求数降序 LIMIT 8。
    pub top_models: Vec<(String, i64, i64)>,
}

/// 面板运营总览里一个时间窗口的合计(明细口径)。
#[derive(Debug, Clone, Copy, Default)]
pub struct UsageTotalsRaw {
    pub requests: i64,
    pub tokens: i64,
    /// success 为假的请求数
    pub failures: i64,
    /// 用户侧消费(micro 元)
    pub cost_micro: i64,
    pub prompt_tokens: i64,
    pub cached_tokens: i64,
    /// 有请求的用户数
    pub active_users: i64,
    /// 成功请求的平均延迟;没有成功请求时 None
    pub avg_latency_ms: Option<f64>,
}

/// 面板运营总览的原始聚合。
#[derive(Debug, Clone, Default)]
pub struct UsageOverviewRaw {
    /// 今日(UTC 日)00:00 至今
    pub today: UsageTotalsRaw,
    /// 昨日 00:00 至与现在同一时刻(同时段对比)
    pub yesterday: UsageTotalsRaw,
    /// 近 24 小时
    pub day: UsageTotalsRaw,
    /// 今日分时:(小时 0..24, 请求数, tokens, 失败数),只含有请求的小时,按小时升序
    pub hourly: Vec<(i32, i64, i64, i64)>,
    /// 今日每分钟请求数的峰值(今日没有请求时 0)
    pub peak_rpm: i64,
    /// 近 24 小时各渠道:(provider_id, 请求数, tokens, 失败数, 消费 micro 元,
    /// 成功请求平均延迟),按请求数降序。缓存命中的请求没有渠道,不计入
    pub channels: Vec<(String, i64, i64, i64, i64, Option<f64>)>,
    /// 近 24 小时各模型:(model, 请求数, tokens, 消费 micro 元, cached tokens),
    /// 按 tokens 降序
    pub models: Vec<(String, i64, i64, i64, i64)>,
    /// 近 24 小时失败按状态码:(status_code, 次数),按次数降序
    pub errors: Vec<(i32, i64)>,
    /// 近 24 小时失败原因:(错误信息前 120 字, 次数),按次数降序
    pub top_errors: Vec<(String, i64)>,
}

/// 价格表完整行(管理面出参口径)。
#[derive(Debug, Clone)]
pub struct PriceRecordRow {
    pub id: String,
    pub model: String,
    pub prompt_price: f64,
    pub completion_price: f64,
    pub cached_price: Option<f64>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

/// 调账流水行(admin 视角,带兑换者用户名)。
#[derive(Debug, Clone)]
pub struct TxRecordFull {
    pub id: String,
    pub user_id: String,
    pub username: Option<String>,
    pub amount_micro: i64,
    pub balance_after_micro: i64,
    pub kind: String,
    pub note: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// 新兑换码(明文 code 已由调用方销毁,只带哈希与掩码)。
#[derive(Debug, Clone)]
pub struct NewRedemptionCode {
    pub code_hash: String,
    pub code_suffix: String,
    pub amount_micro: i64,
    pub batch: String,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
    pub note: String,
}

/// 兑换码行。
#[derive(Debug, Clone)]
pub struct RedemptionCodeRow {
    pub id: String,
    pub code_suffix: String,
    pub amount_micro: i64,
    pub batch: String,
    pub status: String,
    pub used_by: Option<String>,
    pub used_at: Option<chrono::DateTime<chrono::Utc>>,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
    pub note: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// 调账流水行。
#[derive(Debug, Clone)]
pub struct TransactionRow {
    pub id: String,
    pub user_id: String,
    pub amount_micro: i64,
    pub balance_after_micro: i64,
    pub kind: String,
    pub note: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// 系统概况(管理面 system-stats 出参)。
#[derive(Debug, Clone, Default)]
pub struct SystemStats {
    pub users: i64,
    pub active_users: i64,
    pub api_keys: i64,
    pub active_api_keys: i64,
    pub providers: i64,
    pub active_providers: i64,
    pub unused_redemption_codes: i64,
}

/// 计费域的 PostgreSQL 实现(实现约定见文件头;红线两条见上)。
#[derive(Clone)]
pub struct PgBilling {
    pool: PgPool,
}

// ---------- 内部小工具(参数 / id / 行映射 / 分页) ----------

/// 一条语句的参数列表:每个值擦成驱动的参数 trait 对象。
type Params<'a> = Vec<&'a (dyn ToSql + Sync)>;

/// 语句实参:直接是驱动要的参数切片(每个值取引用后擦成
/// `&(dyn ToSql + Sync)`)。
macro_rules! args {
    ($($value:expr),* $(,)?) => {
        [$(&$value as &(dyn ToSql + Sync)),*]
    };
}

/// 外部 id → 库内 id:去掉首尾空白与 `表:` 前缀(容忍 `表:key` 的完整
/// 写法,幂等归一)。
fn record_key(table: &str, id: &str) -> String {
    let id = id.trim();
    id.strip_prefix(table)
        .filter(|rest| rest.starts_with(':'))
        .map(|rest| &rest[1..])
        .unwrap_or(id)
        .to_string()
}

/// 新行的 id:ULID(可排序、不透明)。
fn new_id() -> String {
    ulid::Ulid::new().to_string()
}

/// 某个 UTC 日的起点时刻。
fn day_start(day: NaiveDate) -> DateTime<Utc> {
    day.and_hms_opt(0, 0, 0)
        .expect("midnight is a valid time")
        .and_utc()
}

/// 一个时间窗口 [from, until) 内的请求日志合计(面板运营总览用)。空集各项为 0,
/// 平均延迟为 None(不把「没有成功请求」写成 0ms)。
async fn usage_totals(
    client: &Client,
    from: DateTime<Utc>,
    until: DateTime<Utc>,
) -> Result<UsageTotalsRaw, StoreError> {
    let row = client
        .query_one(
            "SELECT count(*), coalesce(sum(total_tokens), 0)::bigint, \
                    count(*) FILTER (WHERE NOT success)::bigint, \
                    coalesce(sum(cost_micro), 0)::bigint, \
                    coalesce(sum(prompt_tokens), 0)::bigint, \
                    coalesce(sum(cached_tokens), 0)::bigint, \
                    count(DISTINCT user_id)::bigint, \
                    (avg(latency_ms) FILTER (WHERE success))::double precision \
             FROM request_logs WHERE created_at >= $1::timestamptz AND created_at < $2::timestamptz",
            &args![from, until],
        )
        .await?;
    Ok(UsageTotalsRaw {
        requests: row.try_get(0)?,
        tokens: row.try_get(1)?,
        failures: row.try_get(2)?,
        cost_micro: row.try_get(3)?,
        prompt_tokens: row.try_get(4)?,
        cached_tokens: row.try_get(5)?,
        active_users: row.try_get(6)?,
        avg_latency_ms: row.try_get(7)?,
    })
}

const PRICE_COLS: &str = "model, prompt_price, completion_price, cached_price";
const PRICE_RECORD_COLS: &str =
    "id, model, prompt_price, completion_price, cached_price, created_at, updated_at";
const REDEMPTION_COLS: &str = "r.id, r.code_suffix, r.amount_micro, r.batch, r.status, \
     u.username AS used_by, r.used_at, r.expires_at, r.note, r.created_at";
const REDEMPTION_FROM: &str = "FROM redemption_codes r LEFT JOIN users u ON u.id = r.used_by";

/// model_prices 行 → PriceRule(cached 为 null = 按输入价计,保持 None)。
fn price_rule(row: &Row) -> Result<PriceRule, StoreError> {
    Ok(PriceRule {
        model: row.try_get("model")?,
        prompt_price: row.try_get("prompt_price")?,
        completion_price: row.try_get("completion_price")?,
        cached_price: row.try_get("cached_price")?,
    })
}

fn price_record(row: &Row) -> Result<PriceRecordRow, StoreError> {
    Ok(PriceRecordRow {
        id: row.try_get("id")?,
        model: row.try_get("model")?,
        prompt_price: row.try_get("prompt_price")?,
        completion_price: row.try_get("completion_price")?,
        cached_price: row.try_get("cached_price")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn redemption_row(row: &Row) -> Result<RedemptionCodeRow, StoreError> {
    Ok(RedemptionCodeRow {
        id: row.try_get("id")?,
        code_suffix: row.try_get("code_suffix")?,
        amount_micro: row.try_get("amount_micro")?,
        batch: row.try_get("batch")?,
        status: row.try_get("status")?,
        used_by: row.try_get("used_by")?,
        used_at: row.try_get("used_at")?,
        expires_at: row.try_get("expires_at")?,
        note: row.try_get("note")?,
        created_at: row.try_get("created_at")?,
    })
}

fn transaction_row(row: &Row) -> Result<TransactionRow, StoreError> {
    Ok(TransactionRow {
        id: row.try_get("id")?,
        user_id: row.try_get("user_id")?,
        amount_micro: row.try_get("amount_micro")?,
        balance_after_micro: row.try_get("balance_after_micro")?,
        kind: row.try_get("kind")?,
        note: row.try_get("note")?,
        created_at: row.try_get("created_at")?,
    })
}

fn tx_record_full(row: &Row) -> Result<TxRecordFull, StoreError> {
    Ok(TxRecordFull {
        id: row.try_get("id")?,
        user_id: row.try_get("user_id")?,
        username: row.try_get("username")?,
        amount_micro: row.try_get("amount_micro")?,
        balance_after_micro: row.try_get("balance_after_micro")?,
        kind: row.try_get("kind")?,
        note: row.try_get("note")?,
        created_at: row.try_get("created_at")?,
    })
}

const LOG_SELECT: &str = "l.id, l.request_id, u.id AS user_id, u.username, k.id AS api_key_id, \
     k.key_suffix, k.name AS api_key_name, p.id AS provider_id, p.name AS provider_name, \
     l.model, l.request_type, l.prompt_tokens, l.completion_tokens, l.total_tokens, \
     l.cached_tokens, l.latency_ms, l.status_code, l.success, l.error_message, l.cost_micro, \
     l.created_at";
const LOG_FROM: &str = "FROM request_logs l \
     LEFT JOIN users u ON u.id = l.user_id \
     LEFT JOIN api_keys k ON k.id = l.api_key_id \
     LEFT JOIN providers p ON p.id = l.provider_id";
const LOG_ORDER: &str = "ORDER BY l.created_at DESC, l.id DESC";

/// request_logs 查询行 → LogRow。dangling 关联读侧降级:目标行已删时
/// LEFT JOIN 出来的 `username` / `key_suffix` / `provider_name` 为 null,
/// 对应的 id 一并置 None——等价旧 `ON DELETE SET NULL` 的可观测语义。
/// 探测列都是目标行的必填列:活行非 null、死行(null)可区分。
fn log_row(row: &Row) -> Result<LogRow, StoreError> {
    let username: Option<String> = row.try_get("username")?;
    let has_key: bool = row.try_get::<_, Option<String>>("key_suffix")?.is_some();
    let provider_name: Option<String> = row.try_get("provider_name")?;
    Ok(LogRow {
        id: row.try_get::<_, i64>("id")?.to_string(),
        request_id: row.try_get("request_id")?,
        user_id: if username.is_some() {
            Some(row.try_get("user_id")?)
        } else {
            None
        },
        username,
        api_key_id: if has_key {
            Some(row.try_get("api_key_id")?)
        } else {
            None
        },
        api_key_name: if has_key {
            Some(row.try_get("api_key_name")?)
        } else {
            None
        },
        provider_id: if provider_name.is_some() {
            Some(row.try_get("provider_id")?)
        } else {
            None
        },
        provider_name,
        model: row.try_get("model")?,
        request_type: row.try_get("request_type")?,
        prompt_tokens: row.try_get("prompt_tokens")?,
        completion_tokens: row.try_get("completion_tokens")?,
        total_tokens: row.try_get("total_tokens")?,
        cached_tokens: row.try_get("cached_tokens")?,
        latency_ms: row.try_get("latency_ms")?,
        status_code: row.try_get("status_code")?,
        success: row.try_get("success")?,
        error_message: row.try_get("error_message")?,
        cost_micro: row.try_get("cost_micro")?,
        created_at: row.try_get("created_at")?,
    })
}

/// 追加一个 `列 = $n` 条件;调用方紧跟着压入对应的参数值。
fn eq_clause(clauses: &mut Vec<String>, params: &mut Params<'_>, column: &str) {
    clauses.push(format!("{column} = ${}", params.len() + 1));
}

/// 归一后的日志过滤,外加由 `q` 预先拆好的搜索词。`log_where` 的参数借用这里的
/// id 与搜索词的 LIKE 模式,所以整份都由调用方持有。
struct PreparedLogs {
    filters: LogFilters,
    words: Vec<SearchWord>,
}

/// 一个搜索词:LIKE 模式,以及它作为 HTTP 状态码时的数值(纯数字的词才有)。
struct SearchWord {
    pattern: String,
    status: Option<i32>,
}

/// 搜索串最多取多少个字符。
const MAX_SEARCH_CHARS: usize = 200;

/// LogFilters 的归一副本:id 去掉首尾空白与 `表:` 前缀,搜索串截到
/// [`MAX_SEARCH_CHARS`] 个字符并拆成词(全是空白等于没搜),其余条件原样。
fn normalized(f: &LogFilters) -> PreparedLogs {
    let q: Option<String> =
        f.q.as_deref()
            .map(|q| q.chars().take(MAX_SEARCH_CHARS).collect())
            .filter(|q: &String| !q.trim().is_empty());
    let words = q
        .iter()
        .flat_map(|q| q.split_whitespace())
        .take(MAX_SEARCH_WORDS)
        .map(|word| SearchWord {
            pattern: search_pattern(word),
            status: word.parse().ok(),
        })
        .collect();
    PreparedLogs {
        filters: LogFilters {
            user_id: f.user_id.as_deref().map(|u| record_key("user", u)),
            api_key_id: f.api_key_id.as_deref().map(|k| record_key("api_key", k)),
            provider_id: f.provider_id.as_deref().map(|p| record_key("provider", p)),
            model: f.model.clone(),
            success: f.success,
            since: f.since,
            until: f.until,
            q,
        },
        words,
    }
}

/// 关键词搜索匹配的列(与 [`log_where`] 里每个词的 OR 组一一对应)。
const SEARCH_COLUMNS: &[&str] = &[
    "l.model",
    "l.error_message",
    "l.request_id",
    "p.name",
    "u.username",
    "k.name",
    "k.key_suffix",
];

/// 关键词搜索最多拆出多少个词(再多的忽略,免得一个请求拼出上百个 OR 组)。
const MAX_SEARCH_WORDS: usize = 8;

/// 一个搜索词的 LIKE 模式:`%词%`,`%` `_` `\` 转义成字面量(配 `ESCAPE '\'`)。
fn search_pattern(word: &str) -> String {
    let mut out = String::with_capacity(word.len() + 2);
    out.push('%');
    for c in word.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

/// LogFilters(已归一)→(WHERE 子句,不含 WHERE 关键字;参数)。since / until
/// 是闭区间(>= / <=)。搜索词之间是 AND,每个词在 [`SEARCH_COLUMNS`] 里任一列
/// 命中即可;纯数字的词另按状态码精确匹配(搜 `401` = 所有 401 的请求)。
fn log_where(p: &PreparedLogs) -> (String, Params<'_>) {
    let f = &p.filters;
    let mut clauses = Vec::new();
    let mut params: Params = Vec::new();
    if let Some(u) = &f.user_id {
        eq_clause(&mut clauses, &mut params, "l.user_id");
        params.push(u);
    }
    if let Some(k) = &f.api_key_id {
        eq_clause(&mut clauses, &mut params, "l.api_key_id");
        params.push(k);
    }
    if let Some(p) = &f.provider_id {
        eq_clause(&mut clauses, &mut params, "l.provider_id");
        params.push(p);
    }
    if let Some(m) = &f.model {
        eq_clause(&mut clauses, &mut params, "l.model");
        params.push(m);
    }
    if let Some(s) = &f.success {
        eq_clause(&mut clauses, &mut params, "l.success");
        params.push(s);
    }
    if let Some(s) = &f.since {
        clauses.push(format!("l.created_at >= ${}", params.len() + 1));
        params.push(s);
    }
    if let Some(u) = &f.until {
        clauses.push(format!("l.created_at <= ${}", params.len() + 1));
        params.push(u);
    }
    for word in &p.words {
        // 同一个模式参数在每一列上各比一次;纯数字的词多一个状态码的等值条件。
        let pattern_at = params.len() + 1;
        let mut ors: Vec<String> = SEARCH_COLUMNS
            .iter()
            .map(|c| format!("{c} ILIKE ${pattern_at} ESCAPE '\\'"))
            .collect();
        params.push(&word.pattern);
        if let Some(code) = &word.status {
            ors.push(format!("l.status_code = ${}", params.len() + 1));
            params.push(code);
        }
        clauses.push(format!("({})", ors.join(" OR ")));
    }
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    (where_sql, params)
}

/// 分页查询,返回 (总数, 页)。页行自带 `total`(窗口计数:与页同一条查询、
/// 同一个快照);页为空(LIMIT 0 / OFFSET 越界)时窗口计数没有承载行,
/// 补一次 COUNT。
async fn paginate<T>(
    client: &Client,
    select: &str,
    from_where: &str,
    order: &str,
    params: &[&(dyn ToSql + Sync)],
    page: (i64, i64),
    map: impl Fn(&Row) -> Result<T, StoreError>,
) -> Result<(i64, Vec<T>), StoreError> {
    let (limit, offset) = page;
    let (at_limit, at_offset) = (params.len() + 1, params.len() + 2);
    let sql = format!(
        "SELECT {select}, count(*) OVER () AS total {from_where} {order} \
         LIMIT ${at_limit} OFFSET ${at_offset}"
    );
    let mut all: Params = params.to_vec();
    all.push(&limit);
    all.push(&offset);
    let rows = client.query(&sql, &all).await?;
    if rows.is_empty() {
        let total = client
            .query_one(&format!("SELECT count(*) {from_where}"), params)
            .await?
            .try_get(0)?;
        return Ok((total, Vec::new()));
    }
    let total = rows[0].try_get("total")?;
    let page = rows
        .iter()
        .map(map)
        .collect::<Result<Vec<T>, StoreError>>()?;
    Ok((total, page))
}

/// 一条语句清掉一批保留期外的明细,并把它们按 (user, 日) 累加进
/// usage_daily。`$1` = 截止时刻,`$2` = 批大小;返回本批删除条数。
///
/// 三个 CTE 看同一个快照:`batch` 挑出最旧的一批并加行锁(SKIP LOCKED:
/// 并发的清理直接跳过对方正在处理的行,不会重复聚合);`deleted` 删掉
/// 这一批并交出被删行;`agg` 把其中带 user 的行累加进汇总。聚合与删除
/// 同生共死,不存在"聚合了没删 / 删了没聚合"的中间态。
const PURGE_SQL: &str = "WITH batch AS ( \
     SELECT l.id FROM request_logs l \
     WHERE l.created_at < $1::timestamptz \
     ORDER BY l.created_at, l.id \
     LIMIT $2::bigint \
     FOR UPDATE SKIP LOCKED \
), deleted AS ( \
     DELETE FROM request_logs l USING batch b \
     WHERE l.id = b.id \
     RETURNING l.user_id, (l.created_at AT TIME ZONE 'UTC')::date AS day, \
               l.total_tokens, l.cost_micro \
), agg AS ( \
     INSERT INTO usage_daily (user_id, day, requests, tokens, cost_micro) \
     SELECT d.user_id, d.day, count(*), sum(d.total_tokens), sum(d.cost_micro)::bigint \
     FROM deleted d \
     WHERE d.user_id IS NOT NULL \
     GROUP BY d.user_id, d.day \
     ON CONFLICT (user_id, day) DO UPDATE SET \
         requests = usage_daily.requests + EXCLUDED.requests, \
         tokens = usage_daily.tokens + EXCLUDED.tokens, \
         cost_micro = usage_daily.cost_micro + EXCLUDED.cost_micro \
) \
SELECT count(*) FROM deleted";

const PURGE_BATCH: i64 = 5000;

impl PgBilling {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait::async_trait]
impl BillingStore for PgBilling {
    // ---- 价格表 ----

    async fn price_rules(&self) -> Result<Vec<PriceRule>, StoreError> {
        // 全量拉回,匹配(精确 > 最长 `*` 前缀 > `*` 兜底)在进程内经
        // `crate::pricing::find_in_rules` 做——通配语义零分叉
        // (见本文件测试 price_seed_upsert_list_delete_token)。
        let rows = self
            .pool
            .client()
            .await?
            .query(&format!("SELECT {PRICE_COLS} FROM model_prices"), &[])
            .await?;
        rows.iter().map(price_rule).collect()
    }

    async fn price_table_token(&self) -> Result<CacheToken, StoreError> {
        // 口径 = 行数 + 最新 updated_at:改价必 bump updated_at,增删必改行数。
        let row = self
            .pool
            .client()
            .await?
            .query_one("SELECT count(*), max(updated_at) FROM model_prices", &[])
            .await?;
        let count: i64 = row.try_get(0)?;
        let newest: Option<DateTime<Utc>> = row.try_get(1)?;
        Ok(CacheToken::new(format!(
            "{count}|{}",
            newest.as_ref().map(ts).unwrap_or_default()
        )))
    }

    async fn seed_default_prices_if_empty(&self) -> Result<usize, StoreError> {
        // 空表才播种;快照 / 汇率 / 兜底价统一收口在 crate::pricing。
        let rules = crate::pricing::default_price_rules();
        if rules.is_empty() {
            // 快照随二进制内嵌,解析失败是构建期问题(pricing.rs 已留痕)
            return Ok(0);
        }
        let now = Utc::now();
        let ids: Vec<String> = rules.iter().map(|_| new_id()).collect();
        let models: Vec<String> = rules.iter().map(|r| r.model.clone()).collect();
        let prompts: Vec<f64> = rules.iter().map(|r| r.prompt_price).collect();
        let completions: Vec<f64> = rules.iter().map(|r| r.completion_price).collect();
        let cached: Vec<Option<f64>> = rules.iter().map(|r| r.cached_price).collect();
        // 一条语句整批落库(天然原子)。NOT EXISTS 与 ON CONFLICT DO NOTHING
        // 一起挡住两个进程同时启动的竞态:谁先播种成功,另一个一行不插、返回 0。
        let inserted = self
            .pool
            .client()
            .await?
            .execute(
                "INSERT INTO model_prices (id, model, prompt_price, completion_price, \
                     cached_price, created_at, updated_at) \
                 SELECT d.id, d.model, d.prompt_price, d.completion_price, d.cached_price, \
                        $6::timestamptz, $6::timestamptz \
                 FROM unnest($1::text[], $2::text[], $3::float8[], $4::float8[], $5::float8[]) \
                      AS d(id, model, prompt_price, completion_price, cached_price) \
                 WHERE NOT EXISTS (SELECT 1 FROM model_prices) \
                 ON CONFLICT (model) DO NOTHING",
                &args![ids, models, prompts, completions, cached, now],
            )
            .await?;
        Ok(inserted as usize)
    }

    async fn upsert_price(&self, rule: PriceRule) -> Result<PriceRule, StoreError> {
        // model 上的唯一约束决定插入还是覆盖;updated_at 必 bump(价格缓存
        // 令牌的输入),created_at 只在新建时写。
        let now = Utc::now();
        let id = new_id();
        let PriceRule {
            model,
            prompt_price,
            completion_price,
            cached_price,
        } = rule;
        let row = self
            .pool
            .client()
            .await?
            .query_one(
                "INSERT INTO model_prices (id, model, prompt_price, completion_price, \
                     cached_price, created_at, updated_at) \
                 VALUES ($1, $2, $3, $4, $5, $6::timestamptz, $6::timestamptz) \
                 ON CONFLICT (model) DO UPDATE SET \
                     prompt_price = EXCLUDED.prompt_price, \
                     completion_price = EXCLUDED.completion_price, \
                     cached_price = EXCLUDED.cached_price, \
                     updated_at = EXCLUDED.updated_at \
                 RETURNING model, prompt_price, completion_price, cached_price",
                &args![id, model, prompt_price, completion_price, cached_price, now],
            )
            .await?;
        price_rule(&row)
    }

    async fn delete_price(&self, model: &str) -> Result<bool, StoreError> {
        let deleted = self
            .pool
            .client()
            .await?
            .execute(
                "DELETE FROM model_prices WHERE model = $1",
                &[&model as &(dyn ToSql + Sync)],
            )
            .await?;
        Ok(deleted > 0)
    }

    async fn list_prices(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<PriceRule>), StoreError> {
        let client = self.pool.client().await?;
        paginate(
            &client,
            PRICE_COLS,
            "FROM model_prices",
            "ORDER BY model COLLATE \"C\", id",
            &[],
            (limit, offset),
            price_rule,
        )
        .await
    }

    // ---- 记账热路径 ----

    async fn record_request(&self, entry: RequestLedgerEntry) -> Result<(), StoreError> {
        // 红线 1:幂等哨兵 + 日志插入 + 日用量计数器累加 + 余额扣减在同一个
        // 事务里,任何一句失败整体回滚。与 ledger.rs 的口径逐条对齐:
        // * 价格折算在事务外(调用方折算好 cost_micro 传入);
        // * cost = 0(失败路径 / 缓存 free / 无价格配置)不写余额;
        // * api_key 为 None(JWT / 被降级)不计计数器;
        // * 关联列直接写入,不做存在性预检(无外键,dangling 由 query_logs
        //   读侧降级,见文件头)。
        //
        // 计费幂等:用量行(total_tokens > 0 且带 request_id)以 request_id 为
        // 键**只落一次**——重复落账(StreamAbortGuard 与正常收尾赛跑、崩溃
        // 恢复重放、重试链重复投递)不产生第二行用量、不重复扣费 / 累加计数
        // 器。实现:事务首句往哨兵表插 request_id,主键冲突即"已落账",
        // 什么也不写就结束;唯一约束把并发重复落账也挡在同一个点上。零用量
        // 失败行不占键:同请求多次 attempt 的失败日志各留一行(幂等的是
        // "用量记录",不是失败审计)。
        let user_id = record_key("user", &entry.user_id);
        let api_key_id = entry
            .api_key_id
            .as_deref()
            .map(|k| record_key("api_key", k));
        let provider_id = entry
            .provider_id
            .as_deref()
            .map(|p| record_key("provider", p));
        let dedup = if entry.total_tokens > 0 {
            entry.request_id.as_deref()
        } else {
            None
        };
        let now = Utc::now();
        let day = now.date_naive();
        let mut client = self.pool.client().await?;
        let tx = client.transaction().await?;
        tx_run!(tx, {
            if let Some(request_id) = dedup {
                let first = tx
                    .execute(
                        "INSERT INTO request_ledger_dedup (request_id, created_at) VALUES ($1, $2) \
                         ON CONFLICT (request_id) DO NOTHING",
                        &args![request_id, now],
                    )
                    .await?;
                if first == 0 {
                    return Ok(()); // 幂等命中:该 request_id 的用量已落账
                }
            }
            tx.execute(
                "INSERT INTO request_logs (request_id, user_id, api_key_id, provider_id, model, \
                     request_type, prompt_tokens, completion_tokens, total_tokens, cached_tokens, \
                     latency_ms, status_code, success, error_message, cost_micro, created_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16::timestamptz)",
                &args![
                    entry.request_id,
                    user_id,
                    api_key_id,
                    provider_id,
                    entry.model,
                    entry.request_type,
                    entry.prompt_tokens,
                    entry.completion_tokens,
                    entry.total_tokens,
                    entry.cached_tokens,
                    entry.latency_ms,
                    entry.status_code,
                    entry.success,
                    entry.error_message,
                    entry.cost_micro,
                    now,
                ],
            )
            .await?;
            if let Some(key) = &api_key_id {
                // 与记账同事务的日额度计数器累加(主键上的 UPSERT)。
                tx.execute(
                    "INSERT INTO api_key_usage_daily (api_key_id, day, tokens_spent) \
                     VALUES ($1, $2, $3) \
                     ON CONFLICT (api_key_id, day) DO UPDATE SET \
                         tokens_spent = api_key_usage_daily.tokens_spent + EXCLUDED.tokens_spent",
                    &args![key, day, i64::from(entry.total_tokens)],
                )
                .await?;
            }
            if entry.cost_micro > 0 {
                // 允许扣成负数(余额预检在入口,用量先发生费用后结算);
                // 整数微元,无浮点漂移。这里不动 users.updated_at(与旧实现一致)。
                tx.execute(
                    "UPDATE users SET balance_micro = balance_micro - $1 WHERE id = $2",
                    &args![entry.cost_micro, user_id],
                )
                .await?;
            }
            Ok(())
        })
    }

    async fn key_limits_and_usage(
        &self,
        api_key_id: &str,
        date: chrono::NaiveDate,
    ) -> Result<KeyUsageSnapshot, StoreError> {
        // 限额来自 api_keys 行;日用量来自计数器点查。行不存在时限额按
        // 0 / 用量按 0 返回(能力 trait 的文档口径)。
        let api_key_id = record_key("api_key", api_key_id);
        let row = self
            .pool
            .client()
            .await?
            .query_one(
                "SELECT \
                     COALESCE((SELECT rate_limit_rpm FROM api_keys WHERE id = $1 LIMIT 1), 0)::bigint, \
                     COALESCE((SELECT quota_daily_tokens FROM api_keys WHERE id = $1 LIMIT 1), 0), \
                     COALESCE((SELECT max_concurrent FROM api_keys WHERE id = $1 LIMIT 1), 0)::bigint, \
                     COALESCE((SELECT tokens_spent FROM api_key_usage_daily \
                               WHERE api_key_id = $1 AND day = $2), 0)",
                &args![api_key_id, date],
            )
            .await?;
        Ok(KeyUsageSnapshot {
            rate_limit_rpm: row.try_get(0)?,
            quota_daily_tokens: row.try_get(1)?,
            max_concurrent: row.try_get(2)?,
            tokens_spent: row.try_get(3)?,
        })
    }

    async fn rebuild_usage_counters(&self, date: chrono::NaiveDate) -> Result<usize, StoreError> {
        // 幂等:先清当日全部计数器,再按明细 GROUP BY api_key 回填,同一事务。
        // 日界按 UTC(当日 00:00 ≤ created_at < 次日 00:00),与记账时写进
        // 计数器的 day 一致。
        let (start, end) = (day_start(date), day_start(date) + Duration::days(1));
        let mut client = self.pool.client().await?;
        let tx = client.transaction().await?;
        tx_run!(tx, {
            tx.execute(
                "DELETE FROM api_key_usage_daily WHERE day = $1",
                &args![date],
            )
            .await?;
            // 影响行数 = 有明细的 key 数(INSERT … SELECT … GROUP BY 每组一行)
            let rebuilt = tx
                .execute(
                    "INSERT INTO api_key_usage_daily (api_key_id, day, tokens_spent) \
                     SELECT api_key_id, $1::date, sum(total_tokens) \
                     FROM request_logs \
                     WHERE api_key_id IS NOT NULL \
                       AND created_at >= $2::timestamptz AND created_at < $3::timestamptz \
                     GROUP BY api_key_id",
                    &args![date, start, end],
                )
                .await?;
            Ok(rebuilt as usize)
        })
    }

    // ---- 日志 ----

    async fn query_logs(
        &self,
        filters: &LogFilters,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<LogRow>), StoreError> {
        let f = normalized(filters);
        let (where_sql, params) = log_where(&f);
        let from_where = if where_sql.is_empty() {
            LOG_FROM.to_string()
        } else {
            format!("{LOG_FROM} {where_sql}")
        };
        let client = self.pool.client().await?;
        paginate(
            &client,
            LOG_SELECT,
            &from_where,
            LOG_ORDER,
            &params,
            (limit, offset),
            log_row,
        )
        .await
    }

    async fn provider_usage_windows(
        &self,
        ten_min_ago: chrono::DateTime<chrono::Utc>,
        hour_ago: chrono::DateTime<chrono::Utc>,
        day_start: chrono::DateTime<chrono::Utc>,
        month_start: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<ProviderUsageRow>, StoreError> {
        let client = self.pool.client().await?;
        let rows = client
            .query(
                "SELECT provider_id, \
                    COALESCE(SUM(total_tokens) FILTER (WHERE created_at >= $1), 0)::bigint AS tokens_10m, \
                    COALESCE(SUM(total_tokens) FILTER (WHERE created_at >= $2), 0)::bigint AS tokens_1h, \
                    COALESCE(SUM(total_tokens) FILTER (WHERE created_at >= $3), 0)::bigint AS tokens_today, \
                    COALESCE(SUM(total_tokens) FILTER (WHERE created_at >= $4), 0)::bigint AS tokens_month, \
                    COUNT(*) FILTER (WHERE created_at >= $1)::bigint AS requests_10m \
                 FROM request_logs \
                 WHERE provider_id IS NOT NULL AND created_at >= $4 \
                 GROUP BY provider_id",
                &args![ten_min_ago, hour_ago, day_start, month_start],
            )
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(ProviderUsageRow {
                provider_id: r.try_get("provider_id")?,
                tokens_10m: r.try_get("tokens_10m")?,
                tokens_1h: r.try_get("tokens_1h")?,
                tokens_today: r.try_get("tokens_today")?,
                tokens_month: r.try_get("tokens_month")?,
                requests_10m: r.try_get("requests_10m")?,
            });
        }
        Ok(out)
    }

    async fn purge_expired_logs(&self, retain_days: u32) -> Result<u64, StoreError> {
        // 截止时间只算一次(分批期间 now 前移不扩大清理范围);分批是为了
        // 限制单条语句锁住的行数,一批一个事务,批间让出给其它写入。
        let cutoff = Utc::now() - Duration::days(i64::from(retain_days));
        let client = self.pool.client().await?;
        let mut total = 0u64;
        loop {
            let deleted: i64 = client
                .query_one(PURGE_SQL, &args![cutoff, PURGE_BATCH])
                .await?
                .try_get(0)?;
            total += u64::try_from(deleted).unwrap_or(u64::MAX);
            if deleted < PURGE_BATCH {
                return Ok(total);
            }
        }
    }

    // ---- 调账 ----

    async fn adjust_balance(
        &self,
        user_id: &str,
        amount_micro: i64,
        kind: &str,
        note: &str,
    ) -> Result<i64, StoreError> {
        // 余额变更 + billing_transactions 同一事务(不留"余额变了没流水"
        // 的中间态)。用户不存在:UPDATE 命中 0 行 → 不写流水 → 报错(端口
        // 契约里用户缺失是调用方的 404 分支;trait 出参只有 i64,以 Failed
        // 表达,装配时映射)。
        let user_id = record_key("user", user_id);
        let txid = new_id();
        let now = Utc::now();
        let mut client = self.pool.client().await?;
        let tx = client.transaction().await?;
        tx_run!(tx, {
            let credited = tx
                .query_opt(
                    "UPDATE users SET balance_micro = balance_micro + $1, updated_at = $2 \
                     WHERE id = $3 RETURNING balance_micro",
                    &args![amount_micro, now, user_id],
                )
                .await?;
            let Some(credited) = credited else {
                return Err(StoreError::Failed(format!(
                    "adjust_balance:用户不存在(id={user_id:?})"
                )));
            };
            let balance_after: i64 = credited.try_get(0)?;
            tx.execute(
                "INSERT INTO billing_transactions (id, user_id, amount_micro, balance_after_micro, \
                     kind, note, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7::timestamptz)",
                &args![txid, user_id, amount_micro, balance_after, kind, note, now],
            )
            .await?;
            Ok(balance_after)
        })
    }

    async fn list_transactions(
        &self,
        user_id: &str,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<TransactionRow>), StoreError> {
        let user_id = record_key("user", user_id);
        let client = self.pool.client().await?;
        paginate(
            &client,
            "t.id, t.user_id, t.amount_micro, t.balance_after_micro, t.kind, t.note, t.created_at",
            "FROM billing_transactions t WHERE t.user_id = $1",
            "ORDER BY t.created_at DESC, t.id DESC",
            &args![user_id],
            (limit, offset),
            transaction_row,
        )
        .await
    }

    // ---- 兑换码 ----

    async fn create_redemption_codes(
        &self,
        codes: Vec<NewRedemptionCode>,
    ) -> Result<Vec<RedemptionCodeRow>, StoreError> {
        // 整批一条语句:中途失败整体回滚,避免哈希落库而明文从未送达。
        // code_hash 撞唯一约束(unique_redemption_code_hash)→ 整批失败 →
        // Failed(端口层的 Constraint 区分由调用方按约束名映射)。
        if codes.is_empty() {
            return Ok(Vec::new());
        }
        let now = Utc::now();
        let mut ids = Vec::with_capacity(codes.len());
        let mut hashes = Vec::with_capacity(codes.len());
        let mut suffixes = Vec::with_capacity(codes.len());
        let mut amounts = Vec::with_capacity(codes.len());
        let mut batches = Vec::with_capacity(codes.len());
        let mut expiries = Vec::with_capacity(codes.len());
        let mut notes = Vec::with_capacity(codes.len());
        let mut out = Vec::with_capacity(codes.len());
        for c in &codes {
            let id = new_id();
            ids.push(id.clone());
            hashes.push(c.code_hash.clone());
            suffixes.push(c.code_suffix.clone());
            amounts.push(c.amount_micro);
            batches.push(c.batch.clone());
            expiries.push(c.expires_at);
            notes.push(c.note.clone());
            out.push(RedemptionCodeRow {
                id,
                code_suffix: c.code_suffix.clone(),
                amount_micro: c.amount_micro,
                batch: c.batch.clone(),
                status: "unused".to_string(),
                used_by: None,
                used_at: None,
                expires_at: c.expires_at,
                note: c.note.clone(),
                created_at: now,
            });
        }
        self.pool
            .client()
            .await?
            .execute(
                "INSERT INTO redemption_codes (id, code_hash, code_suffix, amount_micro, batch, \
                     status, used_by, used_at, expires_at, note, created_at) \
                 SELECT c.id, c.code_hash, c.code_suffix, c.amount_micro, c.batch, 'unused', \
                        NULL, NULL, c.expires_at, c.note, $8::timestamptz \
                 FROM unnest($1::text[], $2::text[], $3::text[], $4::bigint[], $5::text[], \
                             $6::timestamptz[], $7::text[]) \
                      AS c(id, code_hash, code_suffix, amount_micro, batch, expires_at, note)",
                &args![
                    ids, hashes, suffixes, amounts, batches, expiries, notes, now
                ],
            )
            .await?;
        Ok(out)
    }

    async fn list_redemption_codes(
        &self,
        batch: &str,
        status: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<RedemptionCodeRow>), StoreError> {
        // expired 是显示态:库中 status 仍为 unused,按过期时刻判定(应用
        // 时钟);生成层已枚举校验,未知 status 不追加条件(防御直调)。
        let now = Utc::now();
        let mut clauses = Vec::new();
        let mut params: Params = Vec::new();
        if !batch.is_empty() {
            eq_clause(&mut clauses, &mut params, "r.batch");
            params.push(&batch);
        }
        let status = status.unwrap_or("");
        match status {
            "" => {}
            "expired" => {
                clauses.push(format!(
                    "r.status = 'unused' AND r.expires_at IS NOT NULL AND r.expires_at <= ${}",
                    params.len() + 1
                ));
                params.push(&now);
            }
            "unused" | "used" | "disabled" => {
                eq_clause(&mut clauses, &mut params, "r.status");
                params.push(&status);
            }
            _ => {}
        }
        let from_where = if clauses.is_empty() {
            REDEMPTION_FROM.to_string()
        } else {
            format!("{REDEMPTION_FROM} WHERE {}", clauses.join(" AND "))
        };
        let client = self.pool.client().await?;
        paginate(
            &client,
            REDEMPTION_COLS,
            &from_where,
            "ORDER BY r.created_at DESC, r.id DESC",
            &params,
            (limit, offset),
            redemption_row,
        )
        .await
    }

    async fn disable_redemption_code(&self, id: &str) -> Result<bool, StoreError> {
        // DELETE 语义:unused → disabled;已用 / 不存在都不可禁(WHERE 覆盖,
        // 以影响行数为准)。
        let id = record_key("redemption_code", id);
        let updated = self
            .pool
            .client()
            .await?
            .execute(
                "UPDATE redemption_codes SET status = 'disabled' WHERE id = $1 AND status = 'unused'",
                &args![id],
            )
            .await?;
        Ok(updated > 0)
    }

    async fn redeem_code(
        &self,
        user_id: &str,
        code_hash: &str,
    ) -> Result<RedeemOutcome, StoreError> {
        // 红线 2:校验(unused / 未过期)→ 标记 used → 余额入账 → 记
        // billing_transactions 在同一个事务里。并发兑换同一个码:带条件的
        // UPDATE 只有一个事务能拿到那一行,另一个等它提交后重算条件、命中
        // 0 行,直接以 Invalid 结束,不产生任何写入。
        let user_id = record_key("user", user_id);
        let txid = new_id();
        let now = Utc::now();
        let mut client = self.pool.client().await?;
        let tx = client.transaction().await?;
        tx_run!(tx, {
            let hit = tx
                .query_opt(
                    "UPDATE redemption_codes SET status = 'used', used_by = $1, used_at = $2 \
                     WHERE code_hash = $3 AND status = 'unused' \
                       AND (expires_at IS NULL OR expires_at > $2) \
                     RETURNING amount_micro",
                    &args![user_id, now, code_hash],
                )
                .await?;
            // 无效 / 已用 / 已禁用 / 已过期不区分(防枚举)
            let Some(hit) = hit else {
                return Ok(RedeemOutcome::Invalid);
            };
            let amount_micro: i64 = hit.try_get(0)?;
            let credited = tx
                .query_opt(
                    "UPDATE users SET balance_micro = balance_micro + $1, updated_at = $2 \
                     WHERE id = $3 RETURNING balance_micro",
                    &args![amount_micro, now, user_id],
                )
                .await?;
            let Some(credited) = credited else {
                return Err(StoreError::Failed(format!(
                    "redeem_code:用户不存在(id={user_id:?}),兑换码保持未核销"
                )));
            };
            let balance_after_micro: i64 = credited.try_get(0)?;
            tx.execute(
                "INSERT INTO billing_transactions (id, user_id, amount_micro, balance_after_micro, \
                     kind, note, created_at) VALUES ($1, $2, $3, $4, 'recharge', '兑换码充值', $5::timestamptz)",
                &args![txid, user_id, amount_micro, balance_after_micro, now],
            )
            .await?;
            Ok(RedeemOutcome::Redeemed {
                amount_micro,
                balance_after_micro,
            })
        })
    }

    // ---- 亲和 ----

    async fn get_affinity(
        &self,
        api_key_id: &str,
        model: &str,
    ) -> Result<Option<String>, StoreError> {
        // 行不存在或渠道已删(内连接不上)都返回 None——悬空亲和对选路自然
        // 失效,等价旧"残留行选路对不上候选"。
        let api_key_id = record_key("api_key", api_key_id);
        let row = self
            .pool
            .client()
            .await?
            .query_opt(
                "SELECT a.provider_id FROM channel_affinity a \
                 JOIN providers p ON p.id = a.provider_id \
                 WHERE a.api_key_id = $1 AND a.model = $2",
                &args![api_key_id, model],
            )
            .await?;
        row.map(|r| r.try_get::<_, String>(0).map_err(StoreError::from))
            .transpose()
    }

    async fn set_affinity(
        &self,
        api_key_id: &str,
        model: &str,
        provider_id: &str,
    ) -> Result<(), StoreError> {
        // 主键 (api_key_id, model) 上的 UPSERT。
        let api_key_id = record_key("api_key", api_key_id);
        let provider_id = record_key("provider", provider_id);
        let now = Utc::now();
        self.pool
            .client()
            .await?
            .execute(
                "INSERT INTO channel_affinity (api_key_id, model, provider_id, updated_at) \
                 VALUES ($1, $2, $3, $4::timestamptz) \
                 ON CONFLICT (api_key_id, model) DO UPDATE SET \
                     provider_id = EXCLUDED.provider_id, updated_at = EXCLUDED.updated_at",
                &args![api_key_id, model, provider_id, now],
            )
            .await?;
        Ok(())
    }

    // ---- 统计 ----

    async fn usage_summary(
        &self,
        user_id: Option<&str>,
        since: Option<chrono::NaiveDate>,
        until: Option<chrono::NaiveDate>,
    ) -> Result<(i64, i64, i64), StoreError> {
        // usage_daily 聚合(requests / tokens / cost;cost 微元)。注:usage_daily
        // 只含已过保留期被清理的日期(明细仍在保留期内时以 request_logs
        // 为准)——本口径沿用既有实现,与读明细的 stats 适配器的差异记录在案。
        let user = user_id.map(|u| record_key("user", u));
        let mut clauses = Vec::new();
        let mut params: Params = Vec::new();
        if let Some(u) = &user {
            eq_clause(&mut clauses, &mut params, "d.user_id");
            params.push(u);
        }
        if let Some(s) = &since {
            clauses.push(format!("d.day >= ${}", params.len() + 1));
            params.push(s);
        }
        if let Some(t) = &until {
            clauses.push(format!("d.day <= ${}", params.len() + 1));
            params.push(t);
        }
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let row = self
            .pool
            .client()
            .await?
            .query_one(
                &format!(
                    "SELECT COALESCE(sum(d.requests), 0)::bigint, COALESCE(sum(d.tokens), 0)::bigint, \
                     COALESCE(sum(d.cost_micro), 0)::bigint FROM usage_daily d {where_sql}"
                ),
                &params,
            )
            .await?;
        Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?))
    }

    async fn system_stats(&self) -> Result<SystemStats, StoreError> {
        // 七个计数一次往返,与字段一一对应。
        let row = self
            .pool
            .client()
            .await?
            .query_one(
                "SELECT \
                     (SELECT count(*) FROM users), \
                     (SELECT count(*) FROM users WHERE is_active), \
                     (SELECT count(*) FROM api_keys), \
                     (SELECT count(*) FROM api_keys WHERE is_active), \
                     (SELECT count(*) FROM providers), \
                     (SELECT count(*) FROM providers WHERE is_active), \
                     (SELECT count(*) FROM redemption_codes WHERE status = 'unused')",
                &[],
            )
            .await?;
        Ok(SystemStats {
            users: row.try_get(0)?,
            active_users: row.try_get(1)?,
            api_keys: row.try_get(2)?,
            active_api_keys: row.try_get(3)?,
            providers: row.try_get(4)?,
            active_providers: row.try_get(5)?,
            unused_redemption_codes: row.try_get(6)?,
        })
    }

    // ---- 统计聚合 / 钱包序列 / 快照 ----

    async fn log_stats(&self, filters: &LogFilters) -> Result<LogStatsRaw, StoreError> {
        let f = normalized(filters);
        let (where_sql, params) = log_where(&f);
        let where_sql = if where_sql.is_empty() {
            String::new()
        } else {
            format!("{where_sql} ")
        };
        let row = self
            .pool
            .client()
            .await?
            .query_one(
                &format!(
                    "SELECT count(*), COALESCE(sum(l.total_tokens), 0), \
                     COALESCE(avg(l.latency_ms)::double precision, 0), \
                     count(*) FILTER (WHERE l.success), COALESCE(sum(l.cost_micro), 0)::bigint \
                     {LOG_FROM} {where_sql}"
                ),
                &params,
            )
            .await?;
        let total: i64 = row.try_get(0)?;
        let successes: i64 = row.try_get(3)?;
        Ok(LogStatsRaw {
            total_requests: total,
            total_tokens: row.try_get(1)?,
            avg_latency_ms: row.try_get(2)?,
            success_rate_pct: if total > 0 {
                successes as f64 * 100.0 / total as f64
            } else {
                0.0
            },
            total_cost_micro: row.try_get(4)?,
        })
    }

    async fn wallet_series(
        &self,
        user_id: &str,
        since_date: &str,
    ) -> Result<WalletSeries, StoreError> {
        // 两表按日合并(BTreeMap 累加;purge 同语句聚合 + 删除 ⇒ 相加不重复)。
        let user_id = record_key("user", user_id);
        let since = NaiveDate::parse_from_str(since_date.trim(), "%Y-%m-%d").map_err(|e| {
            StoreError::Failed(format!(
                "wallet_series:since_date {since_date:?} 非法(应为 YYYY-MM-DD):{e}"
            ))
        })?;
        let since_start = day_start(since);
        let client = self.pool.client().await?;
        let detail = client
            .query(
                "SELECT (l.created_at AT TIME ZONE 'UTC')::date AS day, \
                        sum(l.cost_micro)::bigint, sum(l.total_tokens), count(*) \
                 FROM request_logs l WHERE l.user_id = $1 AND l.created_at >= $2::timestamptz \
                 GROUP BY day",
                &args![user_id, since_start],
            )
            .await?;
        let aggregated = client
            .query(
                "SELECT d.day, d.requests, d.tokens, d.cost_micro \
                 FROM usage_daily d WHERE d.user_id = $1 AND d.day >= $2 \
                 ORDER BY d.day",
                &args![user_id, since],
            )
            .await?;
        let models = client
            .query(
                "SELECT l.model, sum(l.cost_micro)::bigint, count(*) \
                 FROM request_logs l WHERE l.user_id = $1 AND l.created_at >= $2::timestamptz \
                 GROUP BY l.model ORDER BY sum(l.cost_micro) DESC, l.model LIMIT 8",
                &args![user_id, since_start],
            )
            .await?;
        let mut daily: std::collections::BTreeMap<NaiveDate, (i64, i64, i64)> =
            std::collections::BTreeMap::new();
        for row in &detail {
            let day: NaiveDate = row.try_get(0)?;
            let e = daily.entry(day).or_insert((0, 0, 0));
            e.0 += row.try_get::<_, i64>(1)?;
            e.1 += row.try_get::<_, i64>(2)?;
            e.2 += row.try_get::<_, i64>(3)?;
        }
        for row in &aggregated {
            let day: NaiveDate = row.try_get(0)?;
            let e = daily.entry(day).or_insert((0, 0, 0));
            e.0 += row.try_get::<_, i64>(3)?;
            e.1 += row.try_get::<_, i64>(2)?;
            e.2 += row.try_get::<_, i64>(1)?;
        }
        let mut top_models = Vec::with_capacity(models.len());
        for row in &models {
            top_models.push((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?));
        }
        Ok(WalletSeries {
            daily: daily
                .into_iter()
                .map(|(day, (cost, tokens, requests))| {
                    (day.format("%Y-%m-%d").to_string(), cost, tokens, requests)
                })
                .collect(),
            top_models,
        })
    }

    async fn usage_snapshot(&self) -> Result<UsageSnapshotRaw, StoreError> {
        // 近 30 天日序列;today / week / month 三组计数从日序列推导(窗口分别
        // 是 day == today / day >= today-6 / 全序列)。
        let today = Utc::now().date_naive();
        let month_start = day_start(today - Duration::days(29));
        let week_start = today - Duration::days(6);
        let client = self.pool.client().await?;
        let detail = client
            .query(
                "SELECT (l.created_at AT TIME ZONE 'UTC')::date AS day, count(*), \
                        sum(l.total_tokens), avg(l.latency_ms)::double precision, \
                        count(*) FILTER (WHERE l.success) \
                 FROM request_logs l WHERE l.created_at >= $1::timestamptz \
                 GROUP BY day ORDER BY day",
                &args![month_start],
            )
            .await?;
        let models = client
            .query(
                "SELECT l.model, count(*), sum(l.total_tokens) \
                 FROM request_logs l WHERE l.created_at >= $1::timestamptz \
                 GROUP BY l.model ORDER BY count(*) DESC, l.model LIMIT 8",
                &args![month_start],
            )
            .await?;
        let aggregated = client
            .query(
                "SELECT d.day, sum(d.requests)::bigint, sum(d.tokens)::bigint \
                 FROM usage_daily d WHERE d.day >= $1 GROUP BY d.day",
                &args![today - Duration::days(29)],
            )
            .await?;

        // 明细先行(带延迟 / 成功率);聚合只累加请求数与 token。同一日两表
        // 不重叠:purge 把将删的明细加进 usage_daily 后才删明细。
        struct DayAcc {
            requests: i64,
            tokens: i64,
            avg_latency_ms: Option<f64>,
            success_rate_pct: Option<f64>,
        }
        let mut by_day: std::collections::BTreeMap<NaiveDate, DayAcc> =
            std::collections::BTreeMap::new();
        for row in &detail {
            let requests: i64 = row.try_get(1)?;
            let successes: i64 = row.try_get(4)?;
            by_day.insert(
                row.try_get(0)?,
                DayAcc {
                    requests,
                    tokens: row.try_get(2)?,
                    avg_latency_ms: Some(row.try_get(3)?),
                    success_rate_pct: Some(if requests > 0 {
                        successes as f64 * 100.0 / requests as f64
                    } else {
                        0.0
                    }),
                },
            );
        }
        for row in &aggregated {
            let entry = by_day.entry(row.try_get(0)?).or_insert(DayAcc {
                requests: 0,
                tokens: 0,
                avg_latency_ms: None,
                success_rate_pct: None,
            });
            entry.requests += row.try_get::<_, i64>(1)?;
            entry.tokens += row.try_get::<_, i64>(2)?;
        }

        let mut daily = Vec::with_capacity(by_day.len());
        let (mut today_acc, mut week_acc, mut month_acc) =
            ((0i64, 0i64), (0i64, 0i64), (0i64, 0i64));
        for (date, day) in by_day {
            month_acc.0 += day.requests;
            month_acc.1 += day.tokens;
            if date >= week_start {
                week_acc.0 += day.requests;
                week_acc.1 += day.tokens;
            }
            if date == today {
                today_acc.0 += day.requests;
                today_acc.1 += day.tokens;
            }
            daily.push(UsageDayRaw {
                date: date.format("%Y-%m-%d").to_string(),
                requests: day.requests,
                tokens: day.tokens,
                avg_latency_ms: day.avg_latency_ms,
                success_rate_pct: day.success_rate_pct,
            });
        }
        let mut top_models = Vec::with_capacity(models.len());
        for row in &models {
            top_models.push((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?));
        }
        Ok(UsageSnapshotRaw {
            today: today_acc,
            week: week_acc,
            month: month_acc,
            daily,
            top_models,
        })
    }

    async fn usage_overview(&self) -> Result<UsageOverviewRaw, StoreError> {
        // 三个窗口:今日 00:00 起、昨日 00:00 到同一时刻、近 24 小时。都用应用时钟。
        let now = Utc::now();
        let today_start = day_start(now.date_naive());
        let day_ago = now - Duration::hours(24);
        let client = self.pool.client().await?;
        let today = usage_totals(&client, today_start, now).await?;
        let yesterday = usage_totals(&client, today_start - Duration::days(1), day_ago).await?;
        let day = usage_totals(&client, day_ago, now).await?;

        // 分时按 UTC 小时(与日界同口径);每分钟峰值与分钟边界无关
        let hourly = client
            .query(
                "SELECT extract(hour FROM created_at AT TIME ZONE 'UTC')::int, count(*), \
                        coalesce(sum(total_tokens), 0)::bigint, \
                        count(*) FILTER (WHERE NOT success)::bigint \
                 FROM request_logs WHERE created_at >= $1::timestamptz GROUP BY 1 ORDER BY 1",
                &args![today_start],
            )
            .await?
            .iter()
            .map(|row| {
                Ok((
                    row.try_get(0)?,
                    row.try_get(1)?,
                    row.try_get(2)?,
                    row.try_get(3)?,
                ))
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        let peak_rpm = client
            .query_one(
                "SELECT coalesce(max(per_minute), 0)::bigint FROM ( \
                     SELECT count(*) AS per_minute FROM request_logs \
                     WHERE created_at >= $1::timestamptz GROUP BY date_trunc('minute', created_at)) t",
                &args![today_start],
            )
            .await?
            .try_get(0)?;

        let channels = client
            .query(
                "SELECT provider_id, count(*), coalesce(sum(total_tokens), 0)::bigint, \
                        count(*) FILTER (WHERE NOT success)::bigint, \
                        coalesce(sum(cost_micro), 0)::bigint, \
                        (avg(latency_ms) FILTER (WHERE success))::double precision \
                 FROM request_logs WHERE created_at >= $1::timestamptz AND provider_id IS NOT NULL \
                 GROUP BY provider_id ORDER BY count(*) DESC, provider_id LIMIT 20",
                &args![day_ago],
            )
            .await?
            .iter()
            .map(|row| {
                Ok((
                    row.try_get(0)?,
                    row.try_get(1)?,
                    row.try_get(2)?,
                    row.try_get(3)?,
                    row.try_get(4)?,
                    row.try_get(5)?,
                ))
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        let models = client
            .query(
                "SELECT model, count(*), coalesce(sum(total_tokens), 0)::bigint, \
                        coalesce(sum(cost_micro), 0)::bigint, \
                        coalesce(sum(cached_tokens), 0)::bigint \
                 FROM request_logs WHERE created_at >= $1::timestamptz \
                 GROUP BY model ORDER BY sum(total_tokens) DESC, model LIMIT 8",
                &args![day_ago],
            )
            .await?
            .iter()
            .map(|row| {
                Ok((
                    row.try_get(0)?,
                    row.try_get(1)?,
                    row.try_get(2)?,
                    row.try_get(3)?,
                    row.try_get(4)?,
                ))
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        let errors = client
            .query(
                "SELECT coalesce(status_code, 0), count(*)::bigint FROM request_logs \
                 WHERE created_at >= $1::timestamptz AND NOT success \
                 GROUP BY 1 ORDER BY count(*) DESC, 1",
                &args![day_ago],
            )
            .await?
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect::<Result<Vec<_>, StoreError>>()?;
        let top_errors = client
            .query(
                "SELECT left(error_message, 120), count(*)::bigint FROM request_logs \
                 WHERE created_at >= $1::timestamptz AND NOT success AND error_message IS NOT NULL \
                 GROUP BY 1 ORDER BY count(*) DESC, 1 LIMIT 5",
                &args![day_ago],
            )
            .await?
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect::<Result<Vec<_>, StoreError>>()?;

        Ok(UsageOverviewRaw {
            today,
            yesterday,
            day,
            hourly,
            peak_rpm,
            channels,
            models,
            errors,
            top_errors,
        })
    }

    async fn requests_today(&self) -> Result<i64, StoreError> {
        let today = Utc::now().date_naive();
        let start = day_start(today);
        let end = start + Duration::days(1);
        let count = self
            .pool
            .client()
            .await?
            .query_one(
                "SELECT count(*) FROM request_logs WHERE created_at >= $1::timestamptz \
                 AND created_at < $2::timestamptz",
                &args![start, end],
            )
            .await?
            .try_get(0)?;
        Ok(count)
    }

    async fn list_price_records(
        &self,
        models: Option<&std::collections::HashSet<String>>,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<PriceRecordRow>), StoreError> {
        let client = self.pool.client().await?;
        // 精确规则使用小写集合查找。通配规则沿用计费匹配语义，避免数据库
        // 排序规则改变 Unicode 大小写行为。只取规则名，完整价格记录在 SQL 分页。
        let matched;
        let mut params: Params = Vec::new();
        let source = if let Some(models) = models {
            if models.is_empty() {
                return Ok((0, Vec::new()));
            }
            let names: std::collections::HashSet<_> =
                models.iter().map(|m| m.to_lowercase()).collect();
            let mut keys = Vec::new();
            for row in client.query("SELECT model FROM model_prices", &[]).await? {
                let rule: String = row.try_get(0)?;
                let used = if rule.ends_with('*') {
                    models
                        .iter()
                        .any(|m| crate::pricing::rule_covers_model(&rule, m))
                } else {
                    names.contains(&rule.to_lowercase())
                };
                if used {
                    keys.push(rule)
                }
            }
            matched = keys;
            params.push(&matched);
            "FROM model_prices WHERE model = ANY($1::text[])"
        } else {
            "FROM model_prices"
        };
        paginate(
            &client,
            PRICE_RECORD_COLS,
            source,
            r#"ORDER BY model COLLATE "C", id"#,
            &params,
            (limit, offset),
            price_record,
        )
        .await
    }

    async fn insert_price_record(
        &self,
        model: &str,
        prompt_price: f64,
        completion_price: f64,
        cached_price: Option<f64>,
    ) -> Result<PriceRecordRow, StoreError> {
        // model 撞 unique_model_price_model → 原样上抛(文本带约束名)。
        let id = new_id();
        let now = Utc::now();
        let row = self
            .pool
            .client()
            .await?
            .query_one(
                &format!(
                    "INSERT INTO model_prices (id, model, prompt_price, completion_price, \
                     cached_price, created_at, updated_at) \
                     VALUES ($1, $2, $3, $4, $5, $6::timestamptz, $6::timestamptz) \
                     RETURNING {PRICE_RECORD_COLS}"
                ),
                &args![id, model, prompt_price, completion_price, cached_price, now],
            )
            .await?;
        price_record(&row)
    }

    async fn update_price_record(
        &self,
        id: &str,
        model: Option<&str>,
        prompt_price: Option<f64>,
        completion_price: Option<f64>,
        cached_price: Option<Option<f64>>,
    ) -> Result<Option<PriceRecordRow>, StoreError> {
        // 动态 SET(列名静态、值绑定);updated_at 必 bump(缓存令牌)。
        let id = record_key("model_price", id);
        let model = model.map(str::to_string);
        let now = Utc::now();
        let mut sets = Vec::new();
        let mut params: Params = Vec::new();
        if let Some(m) = &model {
            eq_clause(&mut sets, &mut params, "model");
            params.push(m);
        }
        if let Some(p) = &prompt_price {
            eq_clause(&mut sets, &mut params, "prompt_price");
            params.push(p);
        }
        if let Some(c) = &completion_price {
            eq_clause(&mut sets, &mut params, "completion_price");
            params.push(c);
        }
        if let Some(k) = &cached_price {
            eq_clause(&mut sets, &mut params, "cached_price");
            params.push(k);
        }
        eq_clause(&mut sets, &mut params, "updated_at");
        params.push(&now);
        sets.push(format!("WHERE id = ${}", params.len() + 1));
        params.push(&id);
        let row = self
            .pool
            .client()
            .await?
            .query_opt(
                &format!(
                    "UPDATE model_prices SET {} {} RETURNING {PRICE_RECORD_COLS}",
                    sets[..sets.len() - 1].join(", "),
                    sets[sets.len() - 1]
                ),
                &params,
            )
            .await?;
        row.as_ref().map(price_record).transpose()
    }

    async fn delete_price_record(&self, id: &str) -> Result<bool, StoreError> {
        let id = record_key("model_price", id);
        let deleted = self
            .pool
            .client()
            .await?
            .execute("DELETE FROM model_prices WHERE id = $1", &args![id])
            .await?;
        Ok(deleted > 0)
    }

    async fn list_transactions_scoped(
        &self,
        user_id: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<(i64, Vec<TxRecordFull>), StoreError> {
        // user_id None / 空 / 全空白 = 全部用户
        let uid = record_key("user", user_id.unwrap_or(""));
        let scoped = !uid.is_empty();
        let mut from_where =
            "FROM billing_transactions t LEFT JOIN users u ON u.id = t.user_id".to_string();
        let mut params: Params = Vec::new();
        if scoped {
            from_where.push_str(" WHERE t.user_id = $1");
            params.push(&uid);
        }
        let client = self.pool.client().await?;
        paginate(
            &client,
            "t.id, t.user_id, u.username, t.amount_micro, t.balance_after_micro, t.kind, t.note, \
             t.created_at",
            &from_where,
            "ORDER BY t.created_at DESC, t.id DESC",
            &params,
            (limit, offset),
            tx_record_full,
        )
        .await
    }

    async fn get_redemption_code(&self, id: &str) -> Result<Option<RedemptionCodeRow>, StoreError> {
        let id = record_key("redemption_code", id);
        let row = self
            .pool
            .client()
            .await?
            .query_opt(
                &format!("SELECT {REDEMPTION_COLS} {REDEMPTION_FROM} WHERE r.id = $1"),
                &args![id],
            )
            .await?;
        row.as_ref().map(redemption_row).transpose()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::super::test_support::TestDb;
    use super::*;

    /// 每个用例独享一个 schema(TestDb 析构时删除),互不串数据。
    async fn setup(label: &str) -> (TestDb, PgBilling) {
        let db = TestDb::new(label).await;
        let store = PgBilling::new(db.pool().clone());
        (db, store)
    }

    // ---- 种子行(直接写库) ----

    async fn mk_user(pool: &PgPool, id: &str, balance_micro: i64) {
        let username = format!("u-{id}");
        pool.client()
            .await
            .expect("client")
            .execute(
                "INSERT INTO users (id, username, password_hash, balance_micro, created_at, updated_at) \
                 VALUES ($1, $2, 'x', $3, now(), now())",
                &args![id, username, balance_micro],
            )
            .await
            .expect("mk_user");
    }

    async fn mk_api_key(pool: &PgPool, id: &str, user: &str) {
        let (key, suffix) = (format!("hash-{id}"), format!("…{id}"));
        pool.client()
            .await
            .expect("client")
            .execute(
                "INSERT INTO api_keys (id, user_id, key, key_suffix, created_at) \
                 VALUES ($1, $2, $3, $4, now())",
                &args![id, user, key, suffix],
            )
            .await
            .expect("mk_api_key");
    }

    async fn mk_provider(pool: &PgPool, id: &str, name: &str) {
        pool.client()
            .await
            .expect("client")
            .execute(
                "INSERT INTO providers (id, name, openai_base_url, created_at, updated_at) \
                 VALUES ($1, $2, 'http://x', now(), now())",
                &args![id, name],
            )
            .await
            .expect("mk_provider");
    }

    /// 直接写一条明细(时刻可指定),用来造"保留期外 / 窗口外"的历史行。
    async fn insert_log(
        pool: &PgPool,
        user: &str,
        key: Option<&str>,
        created_at: DateTime<Utc>,
        total_tokens: i32,
        cost_micro: i64,
    ) {
        pool.client()
            .await
            .expect("client")
            .execute(
                "INSERT INTO request_logs (user_id, api_key_id, model, request_type, prompt_tokens, \
                     completion_tokens, total_tokens, cached_tokens, latency_ms, status_code, success, \
                     cost_micro, created_at) \
                 VALUES ($1, $2, 'm', 'chat', 0, 0, $3, 0, 1, 200, true, $4, $5)",
                &args![user, key, total_tokens, cost_micro, created_at],
            )
            .await
            .expect("insert_log");
    }

    async fn insert_usage_daily(
        pool: &PgPool,
        user: &str,
        day: NaiveDate,
        reqs: i64,
        tokens: i64,
        cost: i64,
    ) {
        pool.client()
            .await
            .expect("client")
            .execute(
                "INSERT INTO usage_daily (user_id, day, requests, tokens, cost_micro) VALUES ($1, $2, $3, $4, $5)",
                &args![user, day, reqs, tokens, cost],
            )
            .await
            .expect("insert_usage_daily");
    }

    async fn user_balance(pool: &PgPool, id: &str) -> i64 {
        pool.client()
            .await
            .expect("client")
            .query_one("SELECT balance_micro FROM users WHERE id = $1", &args![id])
            .await
            .expect("read balance")
            .try_get(0)
            .expect("user row")
    }

    /// 表名只来自本文件的字面量。
    async fn count_rows(pool: &PgPool, table: &str) -> i64 {
        pool.client()
            .await
            .expect("client")
            .query_one(&format!("SELECT count(*) FROM {table}"), &[])
            .await
            .expect("count")
            .try_get(0)
            .expect("count")
    }

    fn entry(user: &str, key: Option<&str>, prov: Option<&str>, cost: i64) -> RequestLedgerEntry {
        RequestLedgerEntry {
            request_id: None,
            user_id: user.to_string(),
            api_key_id: key.map(str::to_string),
            provider_id: prov.map(str::to_string),
            model: "gpt-test".to_string(),
            request_type: "chat".to_string(),
            prompt_tokens: 100,
            completion_tokens: 50,
            total_tokens: 150,
            cached_tokens: 10,
            latency_ms: 12,
            status_code: 200,
            success: true,
            error_message: None,
            cost_micro: cost,
        }
    }

    fn today() -> NaiveDate {
        Utc::now().date_naive()
    }

    fn fmt(d: NaiveDate) -> String {
        d.format("%Y-%m-%d").to_string()
    }

    /// 计费幂等:同一 request_id 的用量行只落一次、只扣一次费、计数器只累加
    /// 一次;零用量失败行不占键(可多行);不同 request_id 互不影响。
    #[tokio::test]
    async fn record_request_idempotent_by_request_id() {
        let (db, s) = setup("idem").await;
        mk_user(db.pool(), "u1", 10_000_000).await;
        mk_api_key(db.pool(), "k1", "u1").await;

        let usage = |reqid: &str, cost: i64| {
            let mut e = entry("u1", Some("k1"), None, cost);
            e.request_id = Some(reqid.to_string());
            e
        };
        let failure = |reqid: &str| {
            let mut e = entry("u1", Some("k1"), None, 0);
            e.request_id = Some(reqid.to_string());
            e.total_tokens = 0;
            e.success = false;
            e.status_code = 502;
            e
        };

        // 首次落账:扣 500,计数器 150。
        s.record_request(usage("idem-req-1", 500)).await.unwrap();
        assert_eq!(user_balance(db.pool(), "u1").await, 10_000_000 - 500);
        assert_eq!(
            s.key_limits_and_usage("k1", today())
                .await
                .unwrap()
                .tokens_spent,
            150
        );

        // 重复落账(同 request_id):幂等命中——不双扣、不双计、不加行。
        s.record_request(usage("idem-req-1", 500)).await.unwrap();
        s.record_request(usage("idem-req-1", 999)).await.unwrap();
        assert_eq!(user_balance(db.pool(), "u1").await, 10_000_000 - 500);
        assert_eq!(
            s.key_limits_and_usage("k1", today())
                .await
                .unwrap()
                .tokens_spent,
            150
        );
        assert_eq!(count_rows(db.pool(), "request_logs").await, 1);

        // 零用量失败行:不占幂等键,同 request_id 也可多行(审计语义)。
        s.record_request(failure("idem-req-1")).await.unwrap();
        s.record_request(failure("idem-req-1")).await.unwrap();
        assert_eq!(count_rows(db.pool(), "request_logs").await, 3);
        assert_eq!(user_balance(db.pool(), "u1").await, 10_000_000 - 500);

        // 失败行没建哨兵:同 id 的用量行仍被挡。
        s.record_request(usage("idem-req-1", 1)).await.unwrap();
        assert_eq!(count_rows(db.pool(), "request_logs").await, 3);
        assert_eq!(user_balance(db.pool(), "u1").await, 10_000_000 - 500);

        // 不同 request_id:正常第二笔。
        s.record_request(usage("idem-req-2", 300)).await.unwrap();
        assert_eq!(user_balance(db.pool(), "u1").await, 10_000_000 - 800);
        assert_eq!(
            s.key_limits_and_usage("k1", today())
                .await
                .unwrap()
                .tokens_spent,
            300
        );
        assert_eq!(count_rows(db.pool(), "request_logs").await, 4);
    }

    /// 并发落同一笔请求(不同连接、各自事务):唯一约束保证只有一笔入账。
    #[tokio::test]
    async fn record_request_concurrent_same_request_id_counts_once() {
        let (db, s) = setup("idemrace").await;
        mk_user(db.pool(), "u1", 10_000_000).await;
        mk_api_key(db.pool(), "k1", "u1").await;
        let usage = || {
            let mut e = entry("u1", Some("k1"), None, 500);
            e.request_id = Some("race-1".to_string());
            e
        };

        let outcomes = tokio::join!(
            s.record_request(usage()),
            s.record_request(usage()),
            s.record_request(usage()),
            s.record_request(usage()),
        );
        for outcome in [outcomes.0, outcomes.1, outcomes.2, outcomes.3] {
            outcome.unwrap();
        }
        assert_eq!(user_balance(db.pool(), "u1").await, 10_000_000 - 500);
        assert_eq!(
            s.key_limits_and_usage("k1", today())
                .await
                .unwrap()
                .tokens_spent,
            150
        );
        assert_eq!(count_rows(db.pool(), "request_logs").await, 1);
        assert_eq!(count_rows(db.pool(), "request_ledger_dedup").await, 1);
    }

    /// 记账事务中途失败(这里让余额溢出 bigint):先执行的哨兵、日志、计数器
    /// 全部回滚,余额不动;修好之后同一笔请求可以重放。
    #[tokio::test]
    async fn record_request_failure_mid_transaction_changes_nothing() {
        let (db, s) = setup("txfail").await;
        mk_user(db.pool(), "u1", i64::MIN).await;
        mk_api_key(db.pool(), "k1", "u1").await;
        let mut e = entry("u1", Some("k1"), None, 1);
        e.request_id = Some("boom-1".to_string());

        let err = s.record_request(e.clone()).await.unwrap_err();
        assert!(matches!(err, StoreError::Failed(_)), "{err:?}");
        for table in [
            "request_ledger_dedup",
            "request_logs",
            "api_key_usage_daily",
        ] {
            assert_eq!(
                count_rows(db.pool(), table).await,
                0,
                "{table} 不应留下任何行"
            );
        }
        assert_eq!(user_balance(db.pool(), "u1").await, i64::MIN);

        db.pool()
            .client()
            .await
            .unwrap()
            .execute("UPDATE users SET balance_micro = 1000 WHERE id = 'u1'", &[])
            .await
            .unwrap();
        s.record_request(e).await.unwrap();
        assert_eq!(user_balance(db.pool(), "u1").await, 999);
        assert_eq!(count_rows(db.pool(), "request_logs").await, 1);
    }

    /// 热路径不做存在性预检:关联的用户 / key / 渠道不存在也照常落日志,
    /// 读侧把悬空关联降级为 None。
    #[tokio::test]
    async fn record_request_tolerates_dangling_links() {
        let (_db, s) = setup("dangling").await;
        let mut e = entry("ghost-user", Some("ghost-key"), Some("ghost-prov"), 5);
        e.request_id = Some("dangling-1".to_string());
        s.record_request(e).await.unwrap();

        let (total, rows) = s.query_logs(&LogFilters::default(), 10, 0).await.unwrap();
        assert_eq!(total, 1);
        let r = &rows[0];
        assert_eq!(r.request_id.as_deref(), Some("dangling-1"));
        assert!(r.user_id.is_none() && r.username.is_none());
        assert!(r.api_key_id.is_none());
        assert!(r.provider_id.is_none() && r.provider_name.is_none());
        // 按悬空 id 过滤仍能按存下来的值筛到这一行
        let f = LogFilters {
            provider_id: Some("ghost-prov".into()),
            ..Default::default()
        };
        assert_eq!(s.query_logs(&f, 10, 0).await.unwrap().0, 1);
    }

    /// 9.6:request_id 落 request_logs 并经 query_logs 读回(同一请求多渠道
    /// 重试链按它拼出);未带 id 的写入读回 None(option 语义)。
    #[tokio::test]
    async fn request_id_round_trip() {
        let (db, s) = setup("reqid").await;
        mk_user(db.pool(), "u1", 1_000).await;
        mk_provider(db.pool(), "p1", "prov-one").await;

        let mut e = entry("u1", None, Some("p1"), 0);
        e.request_id = Some("11111111-2222-3333-4444-555555555555".to_string());
        s.record_request(e).await.unwrap();
        let e2 = entry("u1", None, Some("p1"), 0);
        s.record_request(e2).await.unwrap(); // 无 request_id(历史形态)

        let (_, rows) = s.query_logs(&LogFilters::default(), 10, 0).await.unwrap();
        assert_eq!(rows.len(), 2);
        let with_id = rows
            .iter()
            .find(|r| r.request_id.as_deref() == Some("11111111-2222-3333-4444-555555555555"))
            .expect("row with request_id");
        assert_eq!(with_id.provider_name.as_deref(), Some("prov-one"));
        assert!(
            rows.iter().any(|r| r.request_id.is_none()),
            "无 id 的写入读回 None"
        );
    }

    /// 入参容忍 `表:key` 的完整写法与首尾空白:归一后指向同一行。
    #[tokio::test]
    async fn id_inputs_accept_table_prefixed_form() {
        let (db, s) = setup("idform").await;
        mk_user(db.pool(), "u1", 1_000).await;
        mk_api_key(db.pool(), "k1", "u1").await;

        assert_eq!(
            s.adjust_balance(" user:u1 ", 5, "recharge", "r")
                .await
                .unwrap(),
            1_005
        );
        let mut e = entry(" user:u1 ", Some("api_key:k1"), None, 0);
        e.total_tokens = 0;
        s.record_request(e).await.unwrap();
        let f = LogFilters {
            user_id: Some("user:u1".into()),
            ..Default::default()
        };
        assert_eq!(s.query_logs(&f, 10, 0).await.unwrap().0, 1);
        let (t, txs) = s.list_transactions(" user:u1 ", 10, 0).await.unwrap();
        assert_eq!((t, txs[0].user_id.as_str()), (1, "u1"));

        let code = s
            .create_redemption_codes(vec![NewRedemptionCode {
                code_hash: "h-form".into(),
                code_suffix: "…form".into(),
                amount_micro: 1,
                batch: String::new(),
                expires_at: None,
                note: String::new(),
            }])
            .await
            .unwrap()
            .remove(0);
        let prefixed = format!("redemption_code:{}", code.id);
        assert!(s.get_redemption_code(&prefixed).await.unwrap().is_some());
        assert!(s.disable_redemption_code(&prefixed).await.unwrap());
    }

    // ---- 价格表:CRUD + 令牌 + 播种 + 通配语义 ----

    #[tokio::test]
    async fn price_seed_upsert_list_delete_token() {
        let (_db, s) = setup("price").await;
        // 空表播种:gpt-4o 刊例价 $2.5/$10 × 7.2 = 18/72,缓存 $1.25×7.2=9;
        // 兜底 * → 3/7,cached 为 NONE(与 pricing.rs 测试逐值同款)。
        let n = s.seed_default_prices_if_empty().await.unwrap();
        assert!(n > 100, "expected substantial seed, got {n}");
        let (_, rules) = s.list_prices(1000, 0).await.unwrap();
        let gpt4o = rules.iter().find(|r| r.model == "gpt-4o").unwrap();
        assert_eq!(
            (
                gpt4o.prompt_price,
                gpt4o.completion_price,
                gpt4o.cached_price
            ),
            (18.0, 72.0, Some(9.0))
        );
        let fallback = rules.iter().find(|r| r.model == "*").unwrap();
        assert_eq!(fallback.cached_price, None);
        assert_eq!(
            s.seed_default_prices_if_empty().await.unwrap(),
            0,
            "已非空:不重复播种"
        );

        // 非空表:跳过,不覆盖手工数据
        s.upsert_price(PriceRule {
            model: "manual".into(),
            prompt_price: 1.5,
            completion_price: 2.5,
            cached_price: Some(0.5),
        })
        .await
        .unwrap();
        assert_eq!(s.seed_default_prices_if_empty().await.unwrap(), 0);

        // upsert:同 model 覆盖(不新增行),新 model 插入
        let total0 = s.list_prices(0, 0).await.unwrap().0;
        s.upsert_price(PriceRule {
            model: "manual".into(),
            prompt_price: 9.0,
            completion_price: 9.0,
            cached_price: None,
        })
        .await
        .unwrap();
        let (total1, page) = s.list_prices(1000, 0).await.unwrap();
        assert_eq!(total1, total0, "同 model upsert 不增行");
        let m = page.iter().find(|r| r.model == "manual").unwrap();
        assert_eq!((m.prompt_price, m.cached_price), (9.0, None));
        // 分页:ORDER BY model + LIMIT/OFFSET;空页(LIMIT 0 / OFFSET 越界)也带回真实总数
        let (t, first) = s.list_prices(2, 0).await.unwrap();
        let (_, second) = s.list_prices(2, 2).await.unwrap();
        assert_eq!(t, total1);
        assert_ne!(first[0].model, second[0].model);
        assert!(first[0].model < second[0].model);
        assert_eq!(s.list_prices(10, 10_000).await.unwrap(), (total1, vec![]));
        let (_, ordered) = s.list_prices(1000, 0).await.unwrap();
        let models: Vec<&str> = ordered.iter().map(|r| r.model.as_str()).collect();
        let mut sorted = models.clone();
        sorted.sort();
        assert_eq!(models, sorted, "ORDER BY model = 字节序");

        // 令牌:行内容变化 ⇒ 变化;同内容稳定;删除也变化
        let t0 = s.price_table_token().await.unwrap();
        assert_eq!(t0, s.price_table_token().await.unwrap());
        s.upsert_price(PriceRule {
            model: "manual".into(),
            prompt_price: 9.5,
            completion_price: 9.0,
            cached_price: None,
        })
        .await
        .unwrap();
        assert_ne!(t0, s.price_table_token().await.unwrap());
        assert!(s.delete_price("manual").await.unwrap());
        assert!(!s.delete_price("manual").await.unwrap(), "重复删除");

        // 通配查询语义对齐现行为:price_rules() 输出喂 find_in_rules
        let rules = s.price_rules().await.unwrap();
        assert_eq!(
            crate::pricing::find_in_rules(&rules, "gpt-4o"),
            Some((18.0, 72.0, Some(9.0))),
            "精确命中优先"
        );
        assert_eq!(
            crate::pricing::find_in_rules(&rules, "totally-unknown-model").map(|(p, c, _)| (p, c)),
            Some((3.0, 7.0)),
            "* 兜底"
        );
    }

    // ---- 记账热路径(红线 1) ----

    #[tokio::test]
    async fn record_request_micro_and_counters() {
        let (db, s) = setup("record").await;
        mk_user(db.pool(), "u1", 10_000_000).await; // 10 元 = 1e7 微元
        mk_api_key(db.pool(), "k1", "u1").await;
        mk_provider(db.pool(), "p1", "prov-one").await;

        // cost>0 + 有 key:扣余额 + 计数器累加 + 日志落库,同一事务
        s.record_request(entry("u1", Some("k1"), Some("p1"), 123_456))
            .await
            .unwrap();
        assert_eq!(user_balance(db.pool(), "u1").await, 10_000_000 - 123_456);
        let snap = s.key_limits_and_usage("k1", today()).await.unwrap();
        assert_eq!(snap.tokens_spent, 150);
        // 计数器累加(不是覆盖)
        s.record_request(entry("u1", Some("k1"), Some("p1"), 1))
            .await
            .unwrap();
        assert_eq!(
            s.key_limits_and_usage("k1", today())
                .await
                .unwrap()
                .tokens_spent,
            300
        );
        assert_eq!(user_balance(db.pool(), "u1").await, 10_000_000 - 123_457);

        // cost = 0:只记日志,不动余额
        s.record_request(entry("u1", Some("k1"), None, 0))
            .await
            .unwrap();
        assert_eq!(user_balance(db.pool(), "u1").await, 10_000_000 - 123_457);

        // api_key = None:不计计数器
        let before = count_rows(db.pool(), "api_key_usage_daily").await;
        s.record_request(entry("u1", None, None, 500))
            .await
            .unwrap();
        assert_eq!(count_rows(db.pool(), "api_key_usage_daily").await, before);
        assert_eq!(user_balance(db.pool(), "u1").await, 10_000_000 - 123_957);

        // 行不存在的 key:限额 0/用量 0(能力 trait 文档口径)
        let miss = s.key_limits_and_usage("nope", today()).await.unwrap();
        assert_eq!(
            (
                miss.rate_limit_rpm,
                miss.quota_daily_tokens,
                miss.max_concurrent,
                miss.tokens_spent
            ),
            (0, 0, 0, 0)
        );

        // 重建:幂等,值 = 明细 SUM
        let n = s.rebuild_usage_counters(today()).await.unwrap();
        assert_eq!(n, 1, "只重建有明细的 key(k1)");
        assert_eq!(
            s.key_limits_and_usage("k1", today())
                .await
                .unwrap()
                .tokens_spent,
            450 // 3 条带 key 的明细 × 150
        );
        s.rebuild_usage_counters(today()).await.unwrap();
        assert_eq!(
            s.key_limits_and_usage("k1", today())
                .await
                .unwrap()
                .tokens_spent,
            450,
            "重建幂等"
        );

        assert_eq!(count_rows(db.pool(), "request_logs").await, 4);

        // 限额读自 api_keys 行;重建只动指定那一天
        db.pool()
            .client()
            .await
            .unwrap()
            .execute(
                "INSERT INTO api_keys (id, user_id, key, key_suffix, rate_limit_rpm, \
                 quota_daily_tokens, max_concurrent, created_at) \
                 VALUES ('k2', 'u1', 'hash-k2', '…k2', 60, 1000, 2, now())",
                &[],
            )
            .await
            .unwrap();
        let other_day = today() - Duration::days(3);
        insert_log(
            db.pool(),
            "u1",
            Some("k2"),
            day_start(other_day) + Duration::hours(5),
            70,
            0,
        )
        .await;
        s.record_request(entry("u1", Some("k2"), None, 0))
            .await
            .unwrap();
        let snap = s.key_limits_and_usage("k2", today()).await.unwrap();
        assert_eq!(
            (
                snap.rate_limit_rpm,
                snap.quota_daily_tokens,
                snap.max_concurrent,
                snap.tokens_spent
            ),
            (60, 1000, 2, 150)
        );
        assert_eq!(
            s.rebuild_usage_counters(other_day).await.unwrap(),
            1,
            "另一天只有 k2 有明细"
        );
        assert_eq!(
            s.key_limits_and_usage("k2", other_day)
                .await
                .unwrap()
                .tokens_spent,
            70
        );
    }

    /// 事务中途语句失败,先执行的语句不落库(红线 1 的机制前提:tx_run!)。
    #[tokio::test]
    async fn transaction_rolls_back_on_statement_failure() {
        let (db, _s) = setup("rollback").await;
        mk_user(db.pool(), "u1", 1_000).await;
        let id = "u1";
        let now = Utc::now();
        let mut client = db.pool().client().await.unwrap();
        let tx = client.transaction().await.unwrap();
        let outcome: Result<(), StoreError> = async { tx_run!(tx, {
            tx.execute(
                "UPDATE users SET balance_micro = 999 WHERE id = $1",
                &args![id],
            )
            .await?;
            tx.execute(
                "INSERT INTO model_prices (id, model, prompt_price, completion_price, created_at, updated_at) \
                 VALUES ('same', 'dup', 0, 0, $1, $1)",
                &args![now],
            )
            .await?;
            tx.execute(
                "INSERT INTO model_prices (id, model, prompt_price, completion_price, created_at, updated_at) \
                 VALUES ('same', 'other', 0, 0, $1, $1)",
                &args![now],
            )
            .await?;
            Ok(())
                }) }.await;
        assert!(outcome.is_err(), "主键冲突必须让整个事务失败");
        assert_eq!(
            user_balance(db.pool(), "u1").await,
            1_000,
            "先执行的 UPDATE 已回滚"
        );
        assert_eq!(count_rows(db.pool(), "model_prices").await, 0);
    }

    // ---- 日志查询 + dangling 降级 ----

    #[tokio::test]
    async fn query_logs_filters_and_dangling() {
        let (db, s) = setup("logs").await;
        mk_user(db.pool(), "u1", 0).await;
        mk_user(db.pool(), "u2", 0).await;
        mk_api_key(db.pool(), "k1", "u1").await;
        mk_provider(db.pool(), "p1", "prov-one").await;
        s.record_request(entry("u1", Some("k1"), Some("p1"), 10))
            .await
            .unwrap();
        let mut fail = entry("u1", None, None, 0);
        fail.success = false;
        fail.status_code = 500;
        fail.error_message = Some("boom".into());
        fail.model = "other-model".into();
        s.record_request(fail).await.unwrap();
        s.record_request(entry("u2", None, None, 5)).await.unwrap();

        let (total, rows) = s.query_logs(&LogFilters::default(), 10, 0).await.unwrap();
        assert_eq!(total, 3);
        let r0 = &rows[0]; // ORDER BY created_at DESC:同刻内按 id DESC
        assert!(r0.created_at <= Utc::now());
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert!(
            ids.iter().all(|id| !id.is_empty()) && ids.iter().collect::<HashSet<_>>().len() == 3,
            "每行一个不重复的非空 id: {ids:?}"
        );
        // 倒序:最后写的在前
        assert_eq!(rows[0].cost_micro, 5);
        assert_eq!(rows[2].cost_micro, 10);

        // 过滤:user / model / success
        let f = LogFilters {
            user_id: Some("u1".into()),
            ..Default::default()
        };
        assert_eq!(s.query_logs(&f, 10, 0).await.unwrap().0, 2);
        let f = LogFilters {
            model: Some("other-model".into()),
            ..Default::default()
        };
        let (_, rows) = s.query_logs(&f, 10, 0).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].success);
        assert_eq!(rows[0].error_message.as_deref(), Some("boom"));
        assert_eq!(rows[0].status_code, 500);
        let f = LogFilters {
            success: Some(true),
            ..Default::default()
        };
        assert_eq!(s.query_logs(&f, 10, 0).await.unwrap().0, 2);
        // since/until 闭区间:未来时刻 → 空
        let f = LogFilters {
            since: Some(Utc::now() + Duration::hours(1)),
            ..Default::default()
        };
        assert_eq!(s.query_logs(&f, 10, 0).await.unwrap().0, 0);
        // until 取过去时刻 → 空;取未来时刻 → 全部
        let f = LogFilters {
            until: Some(Utc::now() - Duration::hours(1)),
            ..Default::default()
        };
        assert_eq!(s.query_logs(&f, 10, 0).await.unwrap().0, 0);
        let f = LogFilters {
            until: Some(Utc::now() + Duration::hours(1)),
            ..Default::default()
        };
        assert_eq!(s.query_logs(&f, 10, 0).await.unwrap().0, 3);
        // 分页:总数与页分离
        let (t, page) = s.query_logs(&LogFilters::default(), 2, 1).await.unwrap();
        assert_eq!((t, page.len()), (3, 2));
        let f = LogFilters {
            api_key_id: Some("k1".into()),
            ..Default::default()
        };
        assert_eq!(s.query_logs(&f, 10, 0).await.unwrap().0, 1);

        // 关联解析:u1+p1 的行带 username/provider_name;id 均为裸 key
        let f = LogFilters {
            provider_id: Some("p1".into()),
            ..Default::default()
        };
        let (_, rows) = s.query_logs(&f, 10, 0).await.unwrap();
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(r.username.as_deref(), Some("u-u1"));
        assert_eq!(r.user_id.as_deref(), Some("u1"));
        assert_eq!(r.provider_name.as_deref(), Some("prov-one"));
        assert_eq!(r.provider_id.as_deref(), Some("p1"));
        assert_eq!(r.api_key_id.as_deref(), Some("k1"));
        assert_eq!(
            r.api_key_name.as_deref(),
            Some(""),
            "没起过名字的 key 是空串"
        );
        assert_eq!(r.cost_micro, 10);
        assert_eq!((r.prompt_tokens, r.total_tokens), (100, 150));

        // dangling:删 provider 后,provider_name 与 provider_id 都降级 None
        db.pool()
            .client()
            .await
            .unwrap()
            .execute("DELETE FROM providers", &[])
            .await
            .unwrap();
        let (_, rows) = s.query_logs(&f, 10, 0).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].provider_name.is_none());
        assert!(
            rows[0].provider_id.is_none(),
            "id 一并降级(等价 ON DELETE SET NULL)"
        );
        // 删 api_key 同理
        db.pool()
            .client()
            .await
            .unwrap()
            .execute("DELETE FROM api_keys", &[])
            .await
            .unwrap();
        let f = LogFilters {
            user_id: Some("u1".into()),
            success: Some(true),
            ..Default::default()
        };
        let (_, rows) = s.query_logs(&f, 10, 0).await.unwrap();
        assert!(rows[0].api_key_id.is_none());
        assert!(rows[0].api_key_name.is_none());
    }

    /// 关键词搜索:模型 / 错误信息 / 渠道名 / 用户名 / key 后缀 / 请求追踪号各命中一列;
    /// 多个词是 AND;纯数字的词按状态码精确匹配;`%` `_` `\` 是字面量;统计口径一致。
    #[tokio::test]
    async fn query_logs_search() {
        let (db, s) = setup("logsearch").await;
        mk_user(db.pool(), "u1", 0).await;
        mk_user(db.pool(), "u2", 0).await;
        mk_api_key(db.pool(), "k1", "u1").await;
        mk_provider(db.pool(), "p1", "prov-one").await;
        let mut ok = entry("u1", Some("k1"), Some("p1"), 10);
        ok.request_id = Some("req-alpha".into());
        s.record_request(ok).await.unwrap();
        let mut fail = entry("u1", None, None, 0);
        fail.success = false;
        fail.status_code = 500;
        fail.error_message = Some("boom: upstream timeout".into());
        fail.model = "other-model".into();
        s.record_request(fail).await.unwrap();
        s.record_request(entry("u2", None, None, 5)).await.unwrap();
        let mut weird = entry("u2", None, None, 1);
        weird.model = "a_b%c".into();
        s.record_request(weird).await.unwrap();

        let s = &s;
        let count = |q: &str| {
            let f = LogFilters {
                q: Some(q.to_string()),
                ..Default::default()
            };
            async move { s.query_logs(&f, 10, 0).await.unwrap().0 }
        };
        assert_eq!(count("   ").await, 4, "空白搜索串等于不过滤");
        assert_eq!(count("GPT").await, 2, "模型名,大小写不敏感");
        assert_eq!(count("timeout").await, 1, "错误信息");
        assert_eq!(count("prov-one").await, 1, "渠道名");
        assert_eq!(count("u-u2").await, 2, "用户名");
        assert_eq!(count("k1").await, 1, "key 后缀");
        assert_eq!(count("alpha").await, 1, "请求追踪号");
        assert_eq!(count("gpt timeout").await, 0, "多个词是 AND");
        assert_eq!(count("gpt 200").await, 2, "纯数字的词按状态码匹配");
        assert_eq!(count("500").await, 1, "搜状态码");
        assert_eq!(count("404").await, 0);
        assert_eq!(count("%").await, 1, "% 是字面量,不是通配");
        assert_eq!(count("_").await, 1, "_ 是字面量,不是单字通配");
        assert_eq!(count("a_b%c").await, 1);
        assert_eq!(count("A_B").await, 1);
        assert_eq!(count("\\").await, 0, "反斜杠是字面量");
        // 与其它条件叠加;超出上限的词被忽略
        let f = LogFilters {
            q: Some("gpt 200 200 200 200 200 200 200 200 404".into()),
            ..Default::default()
        };
        assert_eq!(s.query_logs(&f, 10, 0).await.unwrap().0, 2);
        let f = LogFilters {
            q: Some("gpt".into()),
            provider_id: Some("p1".into()),
            ..Default::default()
        };
        assert_eq!(s.query_logs(&f, 10, 0).await.unwrap().0, 1);
        // 统计与列表同一口径
        let f = LogFilters {
            q: Some("500".into()),
            ..Default::default()
        };
        let stats = s.log_stats(&f).await.unwrap();
        assert_eq!(stats.total_requests, 1);
    }

    // ---- 清理:聚合进 usage_daily 再删(对账依据) ----

    #[tokio::test]
    async fn purge_aggregates_then_deletes() {
        let (db, s) = setup("purge").await;
        mk_user(db.pool(), "u1", 0).await;
        mk_api_key(db.pool(), "k1", "u1").await;

        // 手写两条旧日志(跨两天)+ 一条保留期内的(记账路径总是 now)
        let now = Utc::now();
        insert_log(db.pool(), "u1", None, now - Duration::days(40), 100, 10_000).await;
        insert_log(db.pool(), "u1", None, now - Duration::days(39), 200, 20_000).await;
        s.record_request(entry("u1", Some("k1"), None, 7))
            .await
            .unwrap();

        let deleted = s.purge_expired_logs(30).await.unwrap();
        assert_eq!(deleted, 2);
        assert_eq!(
            count_rows(db.pool(), "request_logs").await,
            1,
            "保留期内明细保留"
        );

        // 对账依据:(user, 日) 聚合,微元直搬;日 = UTC 日期
        let rows = db
            .pool()
            .client()
            .await
            .unwrap()
            .query(
                "SELECT day, requests, tokens, cost_micro FROM usage_daily \
                 WHERE user_id = 'u1' ORDER BY day",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 2, "两天各一行");
        let (r0, r1) = (
            rows[0].try_get::<_, i64>("requests").unwrap(),
            rows[1].try_get::<_, i64>("requests").unwrap(),
        );
        assert_eq!((r0, r1), (1, 1));
        assert_eq!(
            rows[0].try_get::<_, NaiveDate>("day").unwrap(),
            (now - Duration::days(40)).date_naive()
        );
        let total_cost: i64 = rows
            .iter()
            .map(|r| r.try_get::<_, i64>("cost_micro").unwrap())
            .sum();
        assert_eq!(total_cost, 30_000, "微元直搬不乘不除");

        // 幂等:明细已删,重跑不重复累加
        assert_eq!(s.purge_expired_logs(30).await.unwrap(), 0);
        assert_eq!(
            count_rows(db.pool(), "request_logs").await,
            1,
            "保留期内的不动"
        );
        let (r, t, c) = s.usage_summary(None, None, None).await.unwrap();
        assert_eq!((r, t, c), (2, 300, 30_000));
        let (r, _, _) = s
            .usage_summary(Some("u1"), Some(today()), None)
            .await
            .unwrap();
        assert_eq!(r, 0, "旧日期不在今日之后");
    }

    /// 清理跨批(批大小 5000):每批一批一聚合,总数与累加都不丢不重。
    #[tokio::test]
    async fn purge_spans_batches_without_losing_or_double_counting() {
        let (db, s) = setup("purgebatch").await;
        mk_user(db.pool(), "u1", 0).await;
        mk_user(db.pool(), "u2", 0).await;
        let pool = db.pool();
        let old = Utc::now() - Duration::days(40);
        // u1:5001 条同一天的旧明细(跨一批);u2:2 条;没有 user 的 3 条(只删不聚合)
        pool.client()
            .await
            .unwrap()
            .execute(
                "INSERT INTO request_logs (user_id, model, total_tokens, cost_micro, created_at) \
             SELECT 'u1', 'm', 1, 1, $1 FROM generate_series(1, 5001)",
                &args![old],
            )
            .await
            .unwrap();
        pool.client()
            .await
            .unwrap()
            .execute(
                "INSERT INTO request_logs (user_id, model, total_tokens, cost_micro, created_at) \
             SELECT 'u2', 'm', 10, 2, $1 FROM generate_series(1, 2)",
                &args![old],
            )
            .await
            .unwrap();
        pool.client()
            .await
            .unwrap()
            .execute(
                "INSERT INTO request_logs (user_id, model, total_tokens, cost_micro, created_at) \
             SELECT NULL, 'm', 1, 1, $1 FROM generate_series(1, 3)",
                &args![old],
            )
            .await
            .unwrap();

        assert_eq!(s.purge_expired_logs(30).await.unwrap(), 5006);
        assert_eq!(count_rows(pool, "request_logs").await, 0);
        let rows = pool
            .client()
            .await
            .unwrap()
            .query(
                "SELECT user_id, requests, tokens, cost_micro FROM usage_daily ORDER BY user_id",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 2, "没有 user 的明细不进聚合");
        let (user, reqs, tokens, cost) = (
            rows[0].try_get::<_, String>("user_id").unwrap(),
            rows[0].try_get::<_, i64>("requests").unwrap(),
            rows[0].try_get::<_, i64>("tokens").unwrap(),
            rows[0].try_get::<_, i64>("cost_micro").unwrap(),
        );
        assert_eq!(
            (user.as_str(), reqs, tokens, cost),
            ("u1", 5001, 5001, 5001)
        );
        assert_eq!(rows[1].try_get::<_, i64>("requests").unwrap(), 2);
        assert_eq!(s.purge_expired_logs(30).await.unwrap(), 0);
        let (r, t, c) = s.usage_summary(None, None, None).await.unwrap();
        assert_eq!((r, t, c), (5003, 5021, 5005));
    }

    // ---- 调账 + 流水 ----

    #[tokio::test]
    async fn adjust_balance_and_transactions() {
        let (db, s) = setup("adjust").await;
        mk_user(db.pool(), "u1", 5_000).await;

        assert_eq!(
            s.adjust_balance("u1", 1_234_567, "recharge", "充值10元")
                .await
                .unwrap(),
            1_239_567
        );
        assert_eq!(
            s.adjust_balance("u1", -39_567, "adjust", "纠错")
                .await
                .unwrap(),
            1_200_000
        );
        assert_eq!(user_balance(db.pool(), "u1").await, 1_200_000);

        // 不存在的用户:报错(文本点名用户不存在),且不产生流水
        let err = s
            .adjust_balance("ghost", 1, "recharge", "")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("用户不存在"), "{err}");
        assert_eq!(count_rows(db.pool(), "billing_transactions").await, 2);

        let (total, rows) = s.list_transactions("u1", 10, 0).await.unwrap();
        assert_eq!(total, 2);
        assert_eq!(
            rows[0].amount_micro, -39_567,
            "ORDER BY created_at DESC(最新在前)"
        );
        assert_eq!(rows[0].balance_after_micro, 1_200_000);
        assert_eq!(rows[0].user_id, "u1");
        assert_eq!(rows[0].kind, "adjust");
        assert_eq!(rows[1].note, "充值10元");
    }

    // ---- 兑换码(红线 2) ----

    #[tokio::test]
    async fn redemption_create_list_disable_redeem() {
        let (db, s) = setup("redeem").await;
        mk_user(db.pool(), "u1", 1_000).await;

        let codes = vec![
            NewRedemptionCode {
                code_hash: "h-AAA".into(),
                code_suffix: "…AAA".into(),
                amount_micro: 5_000_000,
                batch: "b1".into(),
                expires_at: None,
                note: String::new(),
            },
            NewRedemptionCode {
                code_hash: "h-EXP".into(),
                code_suffix: "…EXP".into(),
                amount_micro: 7_000_000,
                batch: "b1".into(),
                expires_at: Some(Utc::now() - Duration::hours(1)),
                note: "已过期".into(),
            },
            NewRedemptionCode {
                code_hash: "h-BBB".into(),
                code_suffix: "…BBB".into(),
                amount_micro: 9_000_000,
                batch: "b2".into(),
                expires_at: Some(Utc::now() + Duration::hours(1)),
                note: String::new(),
            },
        ];
        let rows = s.create_redemption_codes(codes).await.unwrap();
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|r| r.status == "unused"));
        assert_eq!(
            rows.iter()
                .map(|r| r.id.as_str())
                .collect::<HashSet<_>>()
                .len(),
            3,
            "每行一个不重复的 id"
        );

        // 列表:batch 过滤 + status 过滤(expired 是显示态)
        let (t, _) = s.list_redemption_codes("", None, 10, 0).await.unwrap();
        assert_eq!(t, 3);
        let (t, _) = s.list_redemption_codes("b1", None, 10, 0).await.unwrap();
        assert_eq!(t, 2);
        let (t, expired) = s
            .list_redemption_codes("", Some("expired"), 10, 0)
            .await
            .unwrap();
        assert_eq!(t, 1);
        assert_eq!(expired[0].code_suffix, "…EXP");
        let (t, unused) = s
            .list_redemption_codes("b2", Some("unused"), 10, 0)
            .await
            .unwrap();
        assert_eq!((t, unused[0].code_suffix.as_str()), (1, "…BBB"));

        // 核销成功:余额入账 + 流水 + 状态 used,同一事务
        let out = s.redeem_code("u1", "h-AAA").await.unwrap();
        assert_eq!(
            out,
            RedeemOutcome::Redeemed {
                amount_micro: 5_000_000,
                balance_after_micro: 5_001_000
            }
        );
        assert_eq!(user_balance(db.pool(), "u1").await, 5_001_000);
        let (t, rows) = s.list_transactions("u1", 10, 0).await.unwrap();
        assert_eq!(t, 1);
        assert_eq!(rows[0].kind, "recharge");
        assert_eq!(rows[0].note, "兑换码充值");
        assert_eq!(
            (rows[0].amount_micro, rows[0].balance_after_micro),
            (5_000_000, 5_001_000)
        );
        let (_, rows) = s
            .list_redemption_codes("b1", Some("used"), 10, 0)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].used_by.as_deref(),
            Some("u-u1"),
            "used_by 显示用户名"
        );
        assert!(rows[0].used_at.is_some());

        // 同码二次兑换:Invalid,余额与流水都不动
        assert_eq!(
            s.redeem_code("u1", "h-AAA").await.unwrap(),
            RedeemOutcome::Invalid
        );
        assert_eq!(user_balance(db.pool(), "u1").await, 5_001_000);
        assert_eq!(count_rows(db.pool(), "billing_transactions").await, 1);

        // 过期 / 不存在 / 已禁用:同为 Invalid(防枚举)
        assert_eq!(
            s.redeem_code("u1", "h-EXP").await.unwrap(),
            RedeemOutcome::Invalid
        );
        assert_eq!(
            s.redeem_code("u1", "h-NOPE").await.unwrap(),
            RedeemOutcome::Invalid
        );
        let (_, b2) = s.list_redemption_codes("b2", None, 10, 0).await.unwrap();
        assert!(s.disable_redemption_code(&b2[0].id).await.unwrap());
        // 已禁用的码不再算作 unused,也就不出现在 expired 列表里
        assert_eq!(
            s.list_redemption_codes("", Some("disabled"), 10, 0)
                .await
                .unwrap()
                .0,
            1
        );
        assert_eq!(
            s.redeem_code("u1", "h-BBB").await.unwrap(),
            RedeemOutcome::Invalid
        );
        assert_eq!(user_balance(db.pool(), "u1").await, 5_001_000);
        assert_eq!(
            count_rows(db.pool(), "billing_transactions").await,
            1,
            "失败核销不产生流水"
        );

        // 已用码不可禁
        let (_, used) = s
            .list_redemption_codes("b1", Some("used"), 10, 0)
            .await
            .unwrap();
        assert!(!s.disable_redemption_code(&used[0].id).await.unwrap());
    }

    /// 并发兑换同一个码:恰好一个成功,余额只入账一次,只留一条流水。
    #[tokio::test]
    async fn redeem_code_concurrent_single_winner() {
        let (db, s) = setup("redeemrace").await;
        mk_user(db.pool(), "u1", 0).await;
        mk_user(db.pool(), "u2", 0).await;
        s.create_redemption_codes(vec![NewRedemptionCode {
            code_hash: "h-race".into(),
            code_suffix: "…race".into(),
            amount_micro: 1_000,
            batch: String::new(),
            expires_at: None,
            note: String::new(),
        }])
        .await
        .unwrap();

        let outcomes = tokio::join!(
            s.redeem_code("u1", "h-race"),
            s.redeem_code("u1", "h-race"),
            s.redeem_code("u2", "h-race"),
            s.redeem_code("u2", "h-race"),
        );
        let redeemed = [outcomes.0, outcomes.1, outcomes.2, outcomes.3]
            .into_iter()
            .map(|r| r.unwrap())
            .filter(|o| matches!(o, RedeemOutcome::Redeemed { .. }))
            .count();
        assert_eq!(redeemed, 1, "只有一个事务能把码置为 used");
        let total: i64 = user_balance(db.pool(), "u1").await + user_balance(db.pool(), "u2").await;
        assert_eq!(total, 1_000, "面值只入账一次");
        assert_eq!(count_rows(db.pool(), "billing_transactions").await, 1);
    }

    /// 核销时用户不存在:报错并整体回滚,兑换码保持未核销。
    #[tokio::test]
    async fn redeem_code_for_missing_user_leaves_the_code_unused() {
        let (db, s) = setup("redeemghost").await;
        s.create_redemption_codes(vec![NewRedemptionCode {
            code_hash: "h-ghost".into(),
            code_suffix: "…ghost".into(),
            amount_micro: 1_000,
            batch: String::new(),
            expires_at: None,
            note: String::new(),
        }])
        .await
        .unwrap();
        let err = s.redeem_code("ghost", "h-ghost").await.unwrap_err();
        assert!(err.to_string().contains("用户不存在"), "{err}");
        assert_eq!(count_rows(db.pool(), "billing_transactions").await, 0);
        let (_, unused) = s
            .list_redemption_codes("", Some("unused"), 10, 0)
            .await
            .unwrap();
        assert_eq!(unused.len(), 1);
    }

    /// 批量建码是一个整体:码哈希撞唯一约束时整批不落库,错误文本带约束名。
    #[tokio::test]
    async fn redemption_batch_is_atomic_on_duplicate_hash() {
        let (db, s) = setup("redeemdup").await;
        let code = |hash: &str| NewRedemptionCode {
            code_hash: hash.into(),
            code_suffix: format!("…{hash}"),
            amount_micro: 1,
            batch: String::new(),
            expires_at: None,
            note: String::new(),
        };
        s.create_redemption_codes(vec![code("h-dup")])
            .await
            .unwrap();
        let err = s
            .create_redemption_codes(vec![code("h-new"), code("h-dup")])
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("unique_redemption_code_hash"),
            "{err}"
        );
        assert_eq!(
            count_rows(db.pool(), "redemption_codes").await,
            1,
            "整批回滚"
        );
        assert!(
            s.create_redemption_codes(Vec::new())
                .await
                .unwrap()
                .is_empty()
        );
    }

    // ---- 渠道亲和 ----

    #[tokio::test]
    async fn affinity_upsert_and_dangling() {
        let (db, s) = setup("affinity").await;
        // api_keys.user_id 有外键:先建用户
        mk_user(db.pool(), "u1", 0).await;
        mk_api_key(db.pool(), "k1", "u1").await;
        mk_provider(db.pool(), "p1", "prov-one").await;
        mk_provider(db.pool(), "p2", "prov-two").await;

        assert_eq!(s.get_affinity("k1", "m1").await.unwrap(), None);
        s.set_affinity("k1", "m1", "p1").await.unwrap();
        assert_eq!(
            s.get_affinity("k1", "m1").await.unwrap().as_deref(),
            Some("p1")
        );
        // UPSERT:同 (key, model) 换渠道不增行
        s.set_affinity("k1", "m1", "p2").await.unwrap();
        assert_eq!(
            s.get_affinity("k1", "m1").await.unwrap().as_deref(),
            Some("p2")
        );
        assert_eq!(count_rows(db.pool(), "channel_affinity").await, 1);
        // 不同 model 独立
        s.set_affinity("k1", "m2", "p1").await.unwrap();
        assert_eq!(
            s.get_affinity("k1", "m2").await.unwrap().as_deref(),
            Some("p1")
        );
        assert_eq!(count_rows(db.pool(), "channel_affinity").await, 2);

        // 悬空:渠道删除后亲和失效(读侧 None)
        db.pool()
            .client()
            .await
            .unwrap()
            .execute("DELETE FROM providers", &[])
            .await
            .unwrap();
        assert_eq!(s.get_affinity("k1", "m1").await.unwrap(), None);
    }

    // ---- SQL 惯用法回归闸 ----

    /// 本实现依赖的 PostgreSQL 形态逐个钉死(换驱动 / 换大版本时这里是
    /// 第一道破坏面检测):多数组 `unnest` 插入(含 NULL 元素)、
    /// `ON CONFLICT … EXCLUDED` 累加、带条件的 `UPDATE … RETURNING`、
    /// 数据修改型 CTE 的行数。
    #[tokio::test]
    async fn sql_idioms_regression() {
        let (db, _s) = setup("probe").await;
        mk_user(db.pool(), "pu", 0).await;
        mk_api_key(db.pool(), "pk", "pu").await;
        let client = db.pool().client().await.unwrap();

        // 多数组 unnest 插入:逐列对位,NULL 元素落成 NULL
        let ids = vec!["pa".to_string(), "pb".to_string()];
        let models = vec!["m1".to_string(), "m2".to_string()];
        let cached: Vec<Option<f64>> = vec![Some(1.5), None];
        client
            .execute(
                "INSERT INTO model_prices (id, model, prompt_price, completion_price, cached_price, \
                 created_at, updated_at) \
                 SELECT d.id, d.model, 0, 0, d.cached, now(), now() \
                 FROM unnest($1::text[], $2::text[], $3::float8[]) AS d(id, model, cached)",
                &args![ids, models, cached],
            )
            .await
            .unwrap();
        assert_eq!(count_rows(db.pool(), "model_prices").await, 2);
        let cached: Vec<Option<f64>> = client
            .query("SELECT cached_price FROM model_prices ORDER BY id", &[])
            .await
            .unwrap()
            .iter()
            .map(|r| r.try_get(0).unwrap())
            .collect();
        assert_eq!(cached, vec![Some(1.5), None]);

        // ON CONFLICT DO UPDATE:EXCLUDED 是本行待插入值,累加而非覆盖
        let (key, day) = ("pk", NaiveDate::from_ymd_opt(2020, 1, 1).unwrap());
        for add in [5i64, 7] {
            client
                .execute(
                    "INSERT INTO api_key_usage_daily (api_key_id, day, tokens_spent) VALUES ($1, $2, $3) \
                     ON CONFLICT (api_key_id, day) DO UPDATE SET \
                         tokens_spent = api_key_usage_daily.tokens_spent + EXCLUDED.tokens_spent",
                    &args![key, day, add],
                )
                .await
                .unwrap();
        }
        let spent: i64 = client
            .query_one("SELECT tokens_spent FROM api_key_usage_daily", &[])
            .await
            .unwrap()
            .try_get(0)
            .unwrap();
        assert_eq!(spent, 12, "5 + 7(累加非覆盖)");

        // 带条件的 UPDATE … RETURNING:只回命中的行
        let id = "pa";
        let miss = client
            .query(
                "UPDATE model_prices SET prompt_price = 9 WHERE id = $1 AND model = 'nope' RETURNING id",
                &args![id],
            )
            .await
            .unwrap();
        assert!(miss.is_empty());
        let hit = client
            .query(
                "UPDATE model_prices SET prompt_price = 9 WHERE id = $1 AND model = 'm1' RETURNING id",
                &args![id],
            )
            .await
            .unwrap();
        assert_eq!(hit.len(), 1);

        // 批删:数据修改型 CTE 的输出行数 = 被删行数
        let deleted: i64 = client
            .query_one(
                "WITH batch AS ( \
                     SELECT id FROM model_prices WHERE model IN ('m1', 'm2') ORDER BY model LIMIT 1 \
                 ), deleted AS ( \
                     DELETE FROM model_prices l USING batch b WHERE l.id = b.id RETURNING l.id \
                 ) \
                 SELECT count(*) FROM deleted",
                &[],
            )
            .await
            .unwrap()
            .try_get(0)
            .unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(count_rows(db.pool(), "model_prices").await, 1);
    }

    #[tokio::test]
    async fn system_stats_counts() {
        let (db, s) = setup("stats").await;
        mk_user(db.pool(), "u1", 0).await;
        mk_user(db.pool(), "u2", 0).await;
        db.pool()
            .client()
            .await
            .unwrap()
            .execute("UPDATE users SET is_active = false WHERE id = 'u2'", &[])
            .await
            .unwrap();
        mk_api_key(db.pool(), "k1", "u1").await;
        mk_provider(db.pool(), "p1", "prov").await;
        s.create_redemption_codes(vec![NewRedemptionCode {
            code_hash: "h-X".into(),
            code_suffix: "…X".into(),
            amount_micro: 1,
            batch: String::new(),
            expires_at: None,
            note: String::new(),
        }])
        .await
        .unwrap();
        let st = s.system_stats().await.unwrap();
        assert_eq!(st.users, 2);
        assert_eq!(st.active_users, 1);
        assert_eq!(st.api_keys, 1);
        assert_eq!(st.active_api_keys, 1);
        assert_eq!(st.providers, 1);
        assert_eq!(st.active_providers, 1);
        assert_eq!(st.unused_redemption_codes, 1);
    }

    // ---- 统计 / 钱包 / 价格记录的库内行为 ----

    /// 面板运营总览:今日 / 昨日同一时刻之前 / 近 24 小时三个窗口的合计,今日分时
    /// 与每分钟峰值,近 24 小时各渠道 / 模型 / 失败分布;窗口边界(昨日同一时刻之后
    /// 的那条不进昨日)与空库不返回 NULL。
    #[tokio::test]
    async fn integration_usage_overview() {
        use chrono::Timelike;
        let (db, s) = setup("ovw").await;
        let pool = db.pool();
        mk_user(pool, "u1", 5_000).await;
        mk_user(pool, "u2", 5_000).await;
        let now = Utc::now();
        // 昨日同一时刻之前 10 分钟的一条(进「昨日」);之后 10 分钟的一条(不进今日与
        // 昨日,但在近 24 小时内)
        for (ago, cost) in [
            (Duration::minutes(24 * 60 + 10), 7_i64),
            (Duration::minutes(24 * 60 - 10), 99_i64),
        ] {
            pool.client()
                .await
                .expect("client")
                .execute(
                    "INSERT INTO request_logs (user_id, provider_id, model, total_tokens, latency_ms, \
                         status_code, success, cost_micro, created_at) \
                     VALUES ('u1', 'p1', 'big', 150, 12, 200, true, $1, $2)",
                    &args![cost, now - ago],
                )
                .await
                .expect("insert old row");
        }

        let empty = s.usage_overview().await.unwrap();
        assert_eq!(empty.today.requests, 0);
        assert_eq!(empty.today.avg_latency_ms, None, "没有成功请求不编造延迟");
        assert_eq!(empty.yesterday.requests, 1, "只有昨日同一时刻之前的那条");
        assert_eq!(
            empty.day.requests, 1,
            "只有 24 小时前 10 分钟的那条在近 24 小时内"
        );
        assert_eq!(empty.peak_rpm, 0);
        assert!(empty.hourly.is_empty(), "今日没有请求就没有分时");
        assert_eq!(
            (empty.channels, empty.models, empty.errors.clone()),
            (
                vec![("p1".to_string(), 1, 150, 0, 99, Some(12.0))],
                vec![("big".to_string(), 1, 150, 99, 0)],
                Vec::new(),
            ),
            "近 24 小时的分布只有那一条"
        );

        // 今日:u1 走 p1 成功两次;u2 走 p2 失败一次(429);u2 缓存命中一次(没有渠道)
        let mut a = entry("u1", None, Some("p1"), 10);
        a.model = "big".into();
        s.record_request(a.clone()).await.unwrap();
        s.record_request(a).await.unwrap();
        let mut fail = entry("u2", None, Some("p2"), 0);
        fail.model = "big".into();
        fail.prompt_tokens = 0;
        fail.completion_tokens = 0;
        fail.total_tokens = 0;
        fail.cached_tokens = 0;
        fail.status_code = 429;
        fail.success = false;
        fail.error_message = Some("upstream rate limited".into());
        s.record_request(fail).await.unwrap();
        s.record_request(entry("u2", None, None, 3)).await.unwrap();

        let ov = s.usage_overview().await.unwrap();
        let t = ov.today;
        assert_eq!(
            (t.requests, t.failures, t.tokens, t.cost_micro),
            (4, 1, 450, 23)
        );
        assert_eq!((t.active_users, t.cached_tokens), (2, 30));
        assert_eq!(t.avg_latency_ms, Some(12.0));
        assert_eq!(ov.yesterday.requests, 1, "今日的不进昨日");
        assert_eq!(
            ov.day.requests, 5,
            "近 24 小时 = 今日 4 条 + 24 小时前 10 分钟的那条"
        );
        assert_eq!(
            ov.hourly,
            vec![(now.hour() as i32, 4, 450, 1)],
            "都在当前 UTC 小时"
        );
        assert!(ov.peak_rpm >= 2, "同一分钟内至少有几次:{ }", ov.peak_rpm);
        assert_eq!(
            ov.channels,
            vec![
                ("p1".to_string(), 3, 450, 0, 119, Some(12.0)),
                ("p2".to_string(), 1, 0, 1, 0, None),
            ],
            "近 24 小时窗口按请求数降序;缓存命中没有渠道"
        );
        assert_eq!(
            ov.models,
            vec![
                ("big".to_string(), 4, 450, 119, 20),
                ("gpt-test".to_string(), 1, 150, 3, 10)
            ],
            "按 tokens 降序"
        );
        assert_eq!(ov.errors, vec![(429, 1)]);
        assert_eq!(
            ov.top_errors,
            vec![("upstream rate limited".to_string(), 1)]
        );
    }

    /// 统计聚合 / 钱包序列 / 仪表盘快照 / 价格记录 CRUD / 流水分页 /
    /// 兑换码点查:按日分组(UTC)、成功率与延迟只取明细、日期窗口的边界。
    #[tokio::test]
    async fn integration_aggregates_and_price_records() {
        let (db, s) = setup("integ").await;
        let pool = db.pool();
        mk_user(pool, "u1", 5_000).await;
        mk_api_key(pool, "k1", "u1").await;

        // 两笔成功 + 一笔失败(今日),不同模型
        s.record_request(entry("u1", Some("k1"), None, 10))
            .await
            .unwrap();
        let mut m2 = entry("u1", Some("k1"), None, 20);
        m2.model = "other".into();
        s.record_request(m2).await.unwrap();
        let mut fail = entry("u1", None, None, 0);
        fail.success = false;
        s.record_request(fail).await.unwrap();

        // log_stats:全量口径;过滤口径
        let st = s.log_stats(&LogFilters::default()).await.unwrap();
        assert_eq!(st.total_requests, 3);
        assert_eq!(st.total_tokens, 450);
        assert_eq!(st.total_cost_micro, 30);
        assert_eq!(st.success_rate_pct, 200.0 / 3.0);
        assert!(st.avg_latency_ms >= 0.0);
        let empty = s
            .log_stats(&LogFilters {
                model: Some("no-such-model".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            (
                empty.total_requests,
                empty.total_tokens,
                empty.avg_latency_ms,
                empty.success_rate_pct,
                empty.total_cost_micro
            ),
            (0, 0, 0.0, 0.0, 0),
            "空集不返回 NULL"
        );

        // usage_snapshot:today/week/month 三组从日序列推导
        let snap = s.usage_snapshot().await.unwrap();
        assert_eq!(snap.today, (3, 450));
        assert_eq!(snap.week, (3, 450));
        assert_eq!(snap.month, (3, 450));
        assert_eq!(snap.daily.len(), 1);
        assert_eq!(snap.daily[0].requests, 3);
        assert!((snap.daily[0].success_rate_pct.unwrap() - 200.0 / 3.0).abs() < 1e-9);
        assert_eq!(snap.top_models.len(), 2);
        assert_eq!(
            snap.top_models[0].0, "gpt-test",
            "按请求数降序,并列时按模型名"
        );
        assert_eq!(BillingStore::requests_today(&s).await.unwrap(), 3);

        // 清理后的日聚合要加回仪表盘,且不把成功率写成 0。10 天前只在
        // usage_daily 里(超出近 7 天,仍在近 30 天)。
        let ago = today() - Duration::days(10);
        let today_s = fmt(today());
        insert_usage_daily(pool, "u1", ago, 4, 40, 8).await;
        let snap = s.usage_snapshot().await.unwrap();
        assert_eq!(snap.today, (3, 450), "10 天前不进今日");
        assert_eq!(snap.week, (3, 450), "10 天前不进近 7 天");
        assert_eq!(snap.month, (7, 490), "近 30 天含已清理的那一天");
        let old = snap.daily.iter().find(|d| d.date == fmt(ago)).unwrap();
        assert_eq!((old.requests, old.tokens), (4, 40));
        assert!(
            old.avg_latency_ms.is_none() && old.success_rate_pct.is_none(),
            "没有明细就不编造成功率"
        );
        assert_eq!(snap.daily.len(), 2, "按日升序,两个日子");

        // wallet_series:今日窗口含明细;top_models 按费用降序
        let w = s.wallet_series("u1", &today_s).await.unwrap();
        assert_eq!(w.daily.len(), 1);
        assert_eq!(w.daily[0], (today_s.clone(), 30, 450, 3));
        assert_eq!(w.top_models.len(), 2);
        // 费用降序:other(20)> gpt-test(10)
        assert_eq!(w.top_models[0].0, "other");

        // 同一天明细与聚合相加,成功率仍取明细(不因叠了聚合变成 None)。
        insert_usage_daily(pool, "u1", today(), 2, 20, 4).await;
        let snap = s.usage_snapshot().await.unwrap();
        assert_eq!(snap.today, (5, 470), "今日明细 3/450 + 聚合 2/20");
        let today_row = snap.daily.iter().find(|d| d.date == today_s).unwrap();
        assert_eq!(today_row.requests, 5);
        assert!(
            today_row.success_rate_pct.is_some(),
            "当天仍有明细,成功率保留"
        );

        // 价格记录 CRUD:插入 → 列表 → 按 id 更新 → 删除
        let rec = s
            .insert_price_record("m1", 1.5, 2.5, Some(0.5))
            .await
            .unwrap();
        assert_eq!(rec.model, "m1");
        assert!(!rec.id.is_empty());
        let err = s
            .insert_price_record("m1", 1.0, 1.0, None)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("unique_model_price_model"),
            "unique violation surfaced: {err}"
        );
        let updated = s
            .update_price_record(&rec.id, Some("m1x"), Some(9.0), None, Some(None))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.model, "m1x");
        assert_eq!(updated.prompt_price, 9.0);
        assert_eq!(updated.cached_price, None, "Some(None) 清回 NULL");
        let (total, list) = s.list_price_records(None, i64::MAX, 0).await.unwrap();
        let (count, empty) = s.list_price_records(None, 1, total).await.unwrap();
        assert_eq!(total, list.len() as i64);
        assert_eq!(count, total);
        assert!(empty.is_empty());
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].model, "m1x");
        let models = std::collections::HashSet::from(["M1X".to_owned()]);
        assert_eq!(
            s.list_price_records(Some(&models), 1, 0).await.unwrap().0,
            1
        );
        assert_eq!(
            s.list_price_records(Some(&models), 1, 1)
                .await
                .unwrap()
                .1
                .len(),
            0
        );
        assert!(s.delete_price_record(&rec.id).await.unwrap());
        assert!(!s.delete_price_record(&rec.id).await.unwrap());
        assert!(
            s.update_price_record(&rec.id, Some("zz"), None, None, None)
                .await
                .unwrap()
                .is_none(),
            "未命中 → None"
        );

        // 更新时把模型名改成已存在的:同样以约束名上抛;updated_at 必 bump(缓存令牌)
        let a = s.insert_price_record("m-a", 1.0, 1.0, None).await.unwrap();
        s.insert_price_record("m-b", 1.0, 1.0, None).await.unwrap();
        let err = s
            .update_price_record(&a.id, Some("m-b"), None, None, None)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("unique_model_price_model"),
            "{err}"
        );
        let token = s.price_table_token().await.unwrap();
        let bumped = s
            .update_price_record(&a.id, None, None, Some(2.0), None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bumped.completion_price, 2.0);
        assert_ne!(s.price_table_token().await.unwrap(), token);

        // 流水分页(带用户名)+ 兑换码点查
        s.adjust_balance("u1", 100, "recharge", "r").await.unwrap();
        let (t, txs) = s.list_transactions_scoped(None, 10, 0).await.unwrap();
        assert_eq!(t, 1);
        assert_eq!(txs[0].username.as_deref(), Some("u-u1"));
        assert_eq!(txs[0].amount_micro, 100);
        let (t, _) = s.list_transactions_scoped(Some("u1"), 10, 0).await.unwrap();
        assert_eq!(t, 1);
        assert_eq!(
            s.list_transactions_scoped(Some("  "), 10, 0)
                .await
                .unwrap()
                .0,
            1,
            "空白 user_id = 全部"
        );
        let (t, page) = s
            .list_transactions_scoped(Some("nope"), 10, 0)
            .await
            .unwrap();
        assert_eq!((t, page.len()), (0, 0));
        let codes = s
            .create_redemption_codes(vec![NewRedemptionCode {
                code_hash: "h-1".into(),
                code_suffix: "…1".into(),
                amount_micro: 7,
                batch: "b".into(),
                expires_at: None,
                note: String::new(),
            }])
            .await
            .unwrap();
        let got = s.get_redemption_code(&codes[0].id).await.unwrap().unwrap();
        assert_eq!(got.amount_micro, 7);
        assert_eq!(got.status, "unused");
        assert!(s.get_redemption_code("nope").await.unwrap().is_none());

        // 日期窗口(应用侧换算成时刻区间):窗口之外的历史明细与聚合都不计入
        let now = Utc::now();
        insert_log(pool, "u1", None, now - Duration::days(40), 11, 5).await;
        insert_usage_daily(pool, "u1", today() - Duration::days(35), 3, 30, 6).await;
        let snap = s.usage_snapshot().await.unwrap();
        assert_eq!(snap.today, (5, 470));
        assert_eq!(snap.month, (9, 510), "近 30 天:今日 3/450 + 聚合 6/60");
        let month_s = fmt(today() - Duration::days(29));
        let w = s.wallet_series("u1", &month_s).await.unwrap();
        assert_eq!(w.daily.len(), 2, "只有今天与 10 天前");
        assert!(w.daily.contains(&(fmt(ago), 8, 40, 4)));
        assert!(w.daily.contains(&(today_s.clone(), 34, 470, 5)));
        let w = s.wallet_series("u1", &today_s).await.unwrap();
        assert_eq!(w.daily, vec![(today_s, 34, 470, 5)]);
        assert!(
            s.wallet_series("u1", "not-a-date")
                .await
                .unwrap_err()
                .to_string()
                .contains("非法")
        );
    }
}
