//! 新旧表的对应关系与行的规范化。
//!
//! 每一行在三个位置之间流动,形态始终是"按固定列序排列的类型化值"
//! ([`Val`]):
//!
//! ```text
//! SurrealDB 的 JSON 行 ──map_row──▶ Val[] ──Column──▶ PostgreSQL
//!                                   │
//!                                   ├─▶ 规范 JSON(写快照文件)
//!                                   └─▶ 规范 JSON(逐行摘要,对账)
//! PostgreSQL 读回 ──────────────────┘
//! ```
//!
//! 规范形态是唯一真相:快照文件里存的是它,源库与目标库的摘要也都按它
//! 计算,所以对账是逐行、逐字段、字节级的,而不只是比行数。
//!
//! 金额一律微元整数直搬,渠道 api_key 密文原样直搬(不乘不除、不重新
//! 加密)。

use chrono::{DateTime, Duration, NaiveDate, SecondsFormat, Utc};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

/// 列的 PostgreSQL 类型。带 `Opt` 前缀的可空。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    OptText,
    Bool,
    I32,
    I64,
    F64,
    OptF64,
    Ts,
    OptTs,
    Date,
    Json,
}

impl Kind {
    fn is_optional(self) -> bool {
        matches!(self, Kind::OptText | Kind::OptF64 | Kind::OptTs)
    }

    fn array_cast(self) -> &'static str {
        match self {
            Kind::Text | Kind::OptText => "text[]",
            Kind::Bool => "boolean[]",
            Kind::I32 => "integer[]",
            Kind::I64 => "bigint[]",
            Kind::F64 | Kind::OptF64 => "double precision[]",
            Kind::Ts | Kind::OptTs => "timestamptz[]",
            Kind::Date => "date[]",
            Kind::Json => "jsonb[]",
        }
    }
}

/// 一个值从源行的哪里来。
#[derive(Clone, Copy)]
pub enum Src {
    /// 记录 id 的第 n 段(这一段本身是记录链接时,取它的 key)。
    Id(usize),
    /// 同名字段。
    Field(&'static str),
    /// 同名字段,值是记录链接(或空),取它的 key。
    LinkField(&'static str),
    /// `zcode_accounts.info`:旧库存的是 JSON 文本,没有这个字段就是没有账号。
    Info,
    /// 整行去掉 `id` 之后的对象。
    Rest,
    /// 导入时刻(由调用方给)。
    Stamp,
}

pub struct Col {
    pub pg: &'static str,
    pub kind: Kind,
    pub src: Src,
}

/// 源表记录 id 的形状。
#[derive(Clone, Copy)]
pub enum IdShape {
    /// `表:key`。
    Simple,
    /// `表:[a, b]`。
    Pair,
    /// `表:[表:key]`(只有一段的数组,里面是记录链接)。
    ProviderLink,
}

pub struct Table {
    pub name: &'static str,
    pub source: &'static str,
    pub id: IdShape,
    pub cols: &'static [Col],
}

const fn c(pg: &'static str, kind: Kind, src: Src) -> Col {
    Col { pg, kind, src }
}
const fn f(pg: &'static str, kind: Kind) -> Col {
    c(pg, kind, Src::Field(pg))
}

/// 全部表。父表(`users`、`api_keys`、`providers`)排在引用它们的前面:
/// 导入时外键逐条语句检查,读源库时也靠这个顺序判断外键残留行。
pub const TABLES: &[Table] = &[
    Table {
        name: "users",
        source: "user",
        id: IdShape::Simple,
        cols: &[
            c("id", Kind::Text, Src::Id(0)),
            f("username", Kind::Text),
            f("password_hash", Kind::Text),
            f("display_name", Kind::Text),
            f("role", Kind::Text),
            f("is_active", Kind::Bool),
            f("token_version", Kind::I32),
            c("balance_micro", Kind::I64, Src::Field("balance")),
            f("created_at", Kind::Ts),
            f("updated_at", Kind::Ts),
        ],
    },
    Table {
        name: "api_keys",
        source: "api_key",
        id: IdShape::Simple,
        cols: &[
            c("id", Kind::Text, Src::Id(0)),
            c("user_id", Kind::Text, Src::LinkField("user")),
            f("key", Kind::Text),
            f("key_suffix", Kind::Text),
            f("name", Kind::Text),
            f("is_active", Kind::Bool),
            f("last_used_at", Kind::OptTs),
            f("expires_at", Kind::OptTs),
            f("models", Kind::Json),
            f("rate_limit_rpm", Kind::I64),
            f("quota_daily_tokens", Kind::I64),
            f("max_concurrent", Kind::I64),
            f("created_at", Kind::Ts),
        ],
    },
    Table {
        name: "providers",
        source: "provider",
        id: IdShape::Simple,
        cols: &[
            c("id", Kind::Text, Src::Id(0)),
            f("name", Kind::Text),
            f("provider_type", Kind::Text),
            f("channel_kind", Kind::Text),
            f("openai_base_url", Kind::Text),
            f("anthropic_base_url", Kind::Text),
            f("api_key", Kind::Text),
            f("key_hash", Kind::Text),
            f("models", Kind::Json),
            f("model_mapping", Kind::Json),
            f("protocols", Kind::Json),
            f("default_protocol", Kind::Text),
            f("priority", Kind::I32),
            f("weight", Kind::F64),
            f("is_active", Kind::Bool),
            f("health_status", Kind::Text),
            f("latency_ms", Kind::F64),
            f("error_rate", Kind::F64),
            f("last_health_check", Kind::OptTs),
            f("consecutive_failures", Kind::I32),
            f("disabled_reason", Kind::Text),
            f("max_retries", Kind::I32),
            f("timeout_secs", Kind::I32),
            f("proxy_url", Kind::Text),
            f("note", Kind::Text),
            f("website_url", Kind::Text),
            f("balance_url", Kind::Text),
            f("created_at", Kind::Ts),
            f("updated_at", Kind::Ts),
        ],
    },
    Table {
        name: "request_logs",
        source: "request_log",
        id: IdShape::Simple,
        cols: &[
            f("request_id", Kind::OptText),
            c("user_id", Kind::OptText, Src::LinkField("user")),
            c("api_key_id", Kind::OptText, Src::LinkField("api_key")),
            c("provider_id", Kind::OptText, Src::LinkField("provider")),
            f("model", Kind::Text),
            f("request_type", Kind::Text),
            f("prompt_tokens", Kind::I32),
            f("completion_tokens", Kind::I32),
            f("total_tokens", Kind::I32),
            f("cached_tokens", Kind::I32),
            f("latency_ms", Kind::I32),
            f("status_code", Kind::I32),
            f("success", Kind::Bool),
            f("error_message", Kind::OptText),
            c("cost_micro", Kind::I64, Src::Field("cost")),
            f("created_at", Kind::Ts),
        ],
    },
    Table {
        name: "request_ledger_dedup",
        source: "request_ledger_dedup",
        id: IdShape::Simple,
        cols: &[
            c("request_id", Kind::Text, Src::Id(0)),
            f("created_at", Kind::Ts),
        ],
    },
    Table {
        name: "model_prices",
        source: "model_price",
        id: IdShape::Simple,
        cols: &[
            c("id", Kind::Text, Src::Id(0)),
            f("model", Kind::Text),
            f("prompt_price", Kind::F64),
            f("completion_price", Kind::F64),
            f("cached_price", Kind::OptF64),
            f("created_at", Kind::Ts),
            f("updated_at", Kind::Ts),
        ],
    },
    Table {
        name: "api_key_usage_daily",
        source: "api_key_usage_daily",
        id: IdShape::Pair,
        cols: &[
            c("api_key_id", Kind::Text, Src::Id(0)),
            c("day", Kind::Date, Src::Id(1)),
            f("tokens_spent", Kind::I64),
        ],
    },
    Table {
        name: "usage_daily",
        source: "usage_daily",
        id: IdShape::Pair,
        cols: &[
            c("user_id", Kind::Text, Src::Id(0)),
            c("day", Kind::Date, Src::Id(1)),
            f("requests", Kind::I64),
            f("tokens", Kind::I64),
            c("cost_micro", Kind::I64, Src::Field("cost")),
        ],
    },
    Table {
        name: "channel_affinity",
        source: "channel_affinity",
        id: IdShape::Pair,
        cols: &[
            c("api_key_id", Kind::Text, Src::Id(0)),
            c("model", Kind::Text, Src::Id(1)),
            c("provider_id", Kind::Text, Src::LinkField("provider")),
            f("updated_at", Kind::Ts),
        ],
    },
    Table {
        name: "proxies",
        source: "proxy",
        id: IdShape::Simple,
        cols: &[
            c("id", Kind::Text, Src::Id(0)),
            f("name", Kind::Text),
            f("url", Kind::Text),
            f("note", Kind::Text),
            f("created_at", Kind::Ts),
        ],
    },
    Table {
        name: "proxy_tasks",
        source: "proxy_task",
        id: IdShape::Pair,
        cols: &[
            c("provider_id", Kind::Text, Src::Id(0)),
            c("task_type", Kind::Text, Src::Id(1)),
            f("last_run_at", Kind::Ts),
            f("source", Kind::Text),
            f("claimed", Kind::Json),
            f("skipped", Kind::Json),
            f("problems", Kind::Json),
        ],
    },
    Table {
        name: "billing_transactions",
        source: "billing_transaction",
        id: IdShape::Simple,
        cols: &[
            c("id", Kind::Text, Src::Id(0)),
            c("user_id", Kind::Text, Src::LinkField("user")),
            c("amount_micro", Kind::I64, Src::Field("amount")),
            c(
                "balance_after_micro",
                Kind::I64,
                Src::Field("balance_after"),
            ),
            f("kind", Kind::Text),
            f("note", Kind::Text),
            f("created_at", Kind::Ts),
        ],
    },
    Table {
        name: "redemption_codes",
        source: "redemption_code",
        id: IdShape::Simple,
        cols: &[
            c("id", Kind::Text, Src::Id(0)),
            f("code_hash", Kind::Text),
            f("code_suffix", Kind::Text),
            c("amount_micro", Kind::I64, Src::Field("amount")),
            f("batch", Kind::Text),
            f("status", Kind::Text),
            c("used_by", Kind::OptText, Src::LinkField("used_by")),
            f("used_at", Kind::OptTs),
            f("expires_at", Kind::OptTs),
            f("note", Kind::Text),
            f("created_at", Kind::Ts),
        ],
    },
    Table {
        name: "model_health",
        source: "model_health",
        id: IdShape::Pair,
        cols: &[
            c("provider_id", Kind::Text, Src::Id(0)),
            c("model", Kind::Text, Src::Id(1)),
            f("status", Kind::Text),
            f("latency_ms", Kind::F64),
            f("error", Kind::Text),
            f("checked_at", Kind::OptTs),
        ],
    },
    Table {
        name: "settings",
        source: "setting",
        id: IdShape::Simple,
        cols: &[
            c("key", Kind::Text, Src::Id(0)),
            c("value", Kind::Json, Src::Rest),
            c("updated_at", Kind::Ts, Src::Stamp),
        ],
    },
    Table {
        name: "zcode_oauth",
        source: "zcode_oauth",
        id: IdShape::ProviderLink,
        cols: &[
            c("provider_id", Kind::Text, Src::Id(0)),
            f("business_token", Kind::Text),
            f("refreshed_at", Kind::Ts),
        ],
    },
    Table {
        name: "zcode_accounts",
        source: "zcode_account",
        id: IdShape::ProviderLink,
        cols: &[
            c("provider_id", Kind::Text, Src::Id(0)),
            c("info", Kind::Json, Src::Info),
            f("fetched_at", Kind::Ts),
        ],
    },
];

/// 目标库里带外键的列:(表, 列, 父表)。旧库没有外键,删掉父行后子行会留在
/// 库里;目标库删父行时是级联删除的,所以父行已经不在的子行不搬。
pub const FOREIGN_KEYS: &[(&str, &str, &str)] = &[
    ("api_keys", "user_id", "users"),
    ("proxy_tasks", "provider_id", "providers"),
    ("model_health", "provider_id", "providers"),
    ("zcode_oauth", "provider_id", "providers"),
    ("zcode_accounts", "provider_id", "providers"),
];

/// 这张表是否被外键引用(是别人的父表)。
pub fn is_parent(table: &Table) -> bool {
    FOREIGN_KEYS
        .iter()
        .any(|(_, _, parent)| *parent == table.name)
}

pub fn table(name: &str) -> &'static Table {
    TABLES
        .iter()
        .find(|t| t.name == name)
        .unwrap_or_else(|| panic!("未知的表 {name}"))
}

pub fn col_index(table: &Table, pg: &str) -> usize {
    table
        .cols
        .iter()
        .position(|c| c.pg == pg)
        .unwrap_or_else(|| panic!("表 {} 没有列 {pg}", table.name))
}

// ---------- 值 ----------

/// 一个类型化的列值。规范形态由 [`Val::canonical`] 给出。
#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Null,
    Text(String),
    Bool(bool),
    I32(i32),
    I64(i64),
    F64(f64),
    Ts(DateTime<Utc>),
    Date(NaiveDate),
    Json(Value),
}

/// 时间戳的规范文本:RFC3339、UTC、小数位按需保留。
fn ts_text(time: &DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

/// SurrealDB 的时间戳和系统时钟都可能带纳秒(Linux 的时钟就是),PostgreSQL
/// 只到微秒:先截到微秒,两边的规范文本才一致。
fn parse_ts(text: &str) -> Result<DateTime<Utc>, String> {
    let parsed =
        DateTime::parse_from_rfc3339(text).map_err(|e| format!("时间戳 {text:?} 无法解析: {e}"))?;
    Ok(to_micros(parsed.with_timezone(&Utc)))
}

fn to_micros(time: DateTime<Utc>) -> DateTime<Utc> {
    time - Duration::nanoseconds(i64::from(time.timestamp_subsec_nanos() % 1000))
}

/// 记录 id 字面量里,表名与 key 的分界:不在引号里的第一个冒号。
fn split_table(literal: &str) -> Option<(&str, &str)> {
    let mut quote = None;
    let mut escaped = false;
    for (i, c) in literal.char_indices() {
        if escaped {
            escaped = false;
        } else {
            match (quote, c) {
                (Some('\''), '\\') => escaped = true,
                (Some(q), c) if c == q => quote = None,
                (None, '`' | '\'') => quote = Some(c),
                (None, ':') => return Some((&literal[..i], &literal[i + 1..])),
                _ => {}
            }
        }
    }
    None
}

/// 带引号的段(`` `…` `` 或 `'…'`)→ 里面的文本。
fn unquote(text: &str) -> Option<String> {
    if text.len() < 2 {
        return None;
    }
    let inner = &text[1..text.len() - 1];
    match (text.chars().next()?, text.chars().last()?) {
        ('`', '`') => Some(inner.replace("``", "`")),
        ('\'', '\'') => {
            let mut out = String::with_capacity(inner.len());
            let mut chars = inner.chars();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    match chars.next() {
                        Some(escaped @ ('\\' | '\'')) => out.push(escaped),
                        Some(other) => {
                            out.push('\\');
                            out.push(other);
                        }
                        None => out.push('\\'),
                    }
                } else {
                    out.push(c);
                }
            }
            Some(out)
        }
        _ => None,
    }
}

/// 数组字面量的内容按顶层逗号切开。
fn split_elements(body: &str) -> Result<Vec<&str>, String> {
    let mut elements = Vec::new();
    let mut depth = 0usize;
    let mut quote = None;
    let mut escaped = false;
    let mut start = 0;
    for (i, c) in body.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, c) {
            (Some('\''), '\\') => escaped = true,
            (Some(q), c) if c == q => quote = None,
            (None, '`' | '\'') => quote = Some(c),
            (None, '[') => depth += 1,
            (None, ']') => depth = depth.checked_sub(1).ok_or("数组的括号不配对")?,
            (None, ',') if depth == 0 => {
                elements.push(&body[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if quote.is_some() || depth != 0 {
        return Err("数组字面量没有收尾".to_string());
    }
    if !body[start..].trim().is_empty() || !elements.is_empty() {
        elements.push(&body[start..]);
    }
    Ok(elements)
}

fn element_key(element: &str) -> Result<String, String> {
    let element = element.trim();
    if let Some(inner) = unquote(element) {
        return Ok(inner);
    }
    if element.is_empty() || element.starts_with(['[', '{']) {
        return Err(format!("记录 id 的这一段无法识别: {element}"));
    }
    // 嵌套的记录 id(api_key:`…`)→ 取它的 key
    Ok(match split_table(element) {
        Some((_, key)) => element_key(key)?,
        None => element.to_string(),
    })
}

/// SurrealDB 把记录 id 输出成 SurrealQL 字面量文本,这里取 key 的各段:
///
/// ```text
/// user:01J…                                      → ["01J…"]
/// api_key:`550e8400-…`                           → ["550e8400-…"]
/// api_key_usage_daily:[api_key:`550e8400-…`, '2026-12-02']
///                                                → ["550e8400-…", "2026-12-02"]
/// ```
pub fn record_id_parts(literal: &str) -> Result<Vec<String>, String> {
    let key = split_table(literal).map_or(literal, |(_, key)| key).trim();
    if let Some(body) = key.strip_prefix('[').and_then(|k| k.strip_suffix(']')) {
        split_elements(body)?
            .iter()
            .map(|element| element_key(element))
            .collect()
    } else {
        Ok(vec![element_key(key)?])
    }
}

/// 记录链接字段的值(`表:key` 文本)→ 它的 key;空链接是 None。
fn link_key(value: &Value) -> Result<Option<String>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) => {
            let mut parts = record_id_parts(s)?;
            if parts.len() != 1 {
                return Err(format!("记录链接指向复合 id 的记录,存不成一列: {s}"));
            }
            Ok(Some(parts.remove(0)))
        }
        other => Err(format!("记录链接的值无法识别: {other}")),
    }
}

/// `zcode_accounts.info` 在旧库是 JSON 文本、在新库是 jsonb,换算口径与存储层
/// 一致:对象 / 数组按文档存,其余文本原样包成 JSON 字符串。
fn info_document(row: &Value) -> Value {
    let text = row.get("info").and_then(Value::as_str).unwrap_or("");
    match serde_json::from_str::<Value>(text) {
        Ok(value @ (Value::Object(_) | Value::Array(_))) => sort_json(&value),
        _ => Value::String(text.to_string()),
    }
}

/// 整行去掉 `id`,对象键递归排序。
fn rest_of_row(row: &Value) -> Result<Value, String> {
    let mut rest = row.as_object().cloned().ok_or("源行不是对象")?;
    rest.remove("id");
    let mut items: Vec<(String, Value)> =
        rest.into_iter().map(|(k, v)| (k, sort_json(&v))).collect();
    items.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(Value::Object(Map::from_iter(items)))
}

/// 对象键递归排序:jsonb 会重排键序,两边要先统一再比。
pub fn sort_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: Vec<(String, Value)> =
                map.iter().map(|(k, v)| (k.clone(), sort_json(v))).collect();
            Value::Object(Map::from_iter(sorted))
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_json).collect()),
        other => other.clone(),
    }
}

impl Val {
    pub fn canonical(&self) -> Value {
        match self {
            Val::Null => Value::Null,
            Val::Text(s) => Value::String(s.clone()),
            Val::Bool(b) => Value::Bool(*b),
            Val::I32(n) => Value::Number((*n as i64).into()),
            Val::I64(n) => Value::Number((*n).into()),
            Val::F64(x) => {
                Value::Number(serde_json::Number::from_f64(*x).unwrap_or_else(|| 0.into()))
            }
            Val::Ts(t) => Value::String(ts_text(t)),
            Val::Date(d) => Value::String(d.to_string()),
            Val::Json(v) => v.clone(),
        }
    }

    /// 从规范 JSON(快照文件)还原。
    pub fn from_json(kind: Kind, value: &Value) -> Result<Val, String> {
        if value.is_null() {
            return if kind.is_optional() {
                Ok(Val::Null)
            } else {
                Err(format!("{kind:?} 列不能为空"))
            };
        }
        let bad = || format!("{kind:?} 列的值不合理: {value}");
        Ok(match (kind, value) {
            (Kind::Text | Kind::OptText, Value::String(s)) => Val::Text(s.clone()),
            (Kind::Bool, Value::Bool(b)) => Val::Bool(*b),
            (Kind::I32, Value::Number(n)) => Val::I32(n.as_i64().ok_or_else(bad)? as i32),
            (Kind::I64, Value::Number(n)) => Val::I64(n.as_i64().ok_or_else(bad)?),
            (Kind::F64 | Kind::OptF64, Value::Number(n)) => Val::F64(n.as_f64().ok_or_else(bad)?),
            (Kind::Ts | Kind::OptTs, Value::String(s)) => Val::Ts(parse_ts(s)?),
            (Kind::Date, Value::String(s)) => {
                Val::Date(NaiveDate::parse_from_str(s, "%Y-%m-%d").map_err(|_| bad())?)
            }
            (Kind::Json, _) => Val::Json(sort_json(value)),
            _ => return Err(bad()),
        })
    }

    /// 从 SurrealDB 的行转换。`raw` 为 None 表示该字段缺失。
    pub fn from_surreal(kind: Kind, raw: Option<&Value>) -> Result<Val, String> {
        let Some(raw) = raw.filter(|v| !v.is_null()) else {
            return if kind.is_optional() {
                Ok(Val::Null)
            } else {
                Err(format!("{kind:?} 列在源行里缺失"))
            };
        };
        let bad = || format!("{kind:?} 列遇到无法识别的值: {raw}");
        Ok(match kind {
            Kind::Text | Kind::OptText => Val::Text(raw.as_str().ok_or_else(bad)?.to_string()),
            Kind::Bool => Val::Bool(raw.as_bool().ok_or_else(bad)?),
            Kind::I32 | Kind::I64 => {
                let n = raw
                    .as_i64()
                    .or_else(|| raw.as_f64().filter(|x| x.fract() == 0.0).map(|x| x as i64))
                    .ok_or_else(bad)?;
                if kind == Kind::I32 {
                    Val::I32(i32::try_from(n).map_err(|_| bad())?)
                } else {
                    Val::I64(n)
                }
            }
            Kind::F64 | Kind::OptF64 => Val::F64(raw.as_f64().ok_or_else(bad)?),
            Kind::Ts | Kind::OptTs => Val::Ts(parse_ts(raw.as_str().ok_or_else(bad)?)?),
            Kind::Date => Val::Date(
                NaiveDate::parse_from_str(raw.as_str().ok_or_else(bad)?, "%Y-%m-%d")
                    .map_err(|_| bad())?,
            ),
            Kind::Json => Val::Json(sort_json(raw)),
        })
    }

    /// 从 PostgreSQL 读回。
    pub fn from_pg(kind: Kind, row: &Row, index: usize) -> Result<Val, tokio_postgres::Error> {
        Ok(match kind {
            Kind::Text => Val::Text(row.try_get(index)?),
            Kind::OptText => row
                .try_get::<_, Option<String>>(index)?
                .map_or(Val::Null, Val::Text),
            Kind::Bool => Val::Bool(row.try_get(index)?),
            Kind::I32 => Val::I32(row.try_get(index)?),
            Kind::I64 => Val::I64(row.try_get(index)?),
            Kind::F64 => Val::F64(row.try_get(index)?),
            Kind::OptF64 => row
                .try_get::<_, Option<f64>>(index)?
                .map_or(Val::Null, Val::F64),
            Kind::Ts => Val::Ts(row.try_get(index)?),
            Kind::OptTs => row
                .try_get::<_, Option<DateTime<Utc>>>(index)?
                .map_or(Val::Null, Val::Ts),
            Kind::Date => Val::Date(row.try_get(index)?),
            Kind::Json => Val::Json(sort_json(&row.try_get::<_, Value>(index)?)),
        })
    }
}

// ---------- 行 ----------

/// 记录 id 的各段 key。
fn id_parts(row: &Value, shape: IdShape) -> Result<Vec<String>, String> {
    let id = row
        .get("id")
        .ok_or_else(|| "源行缺少 id 字段".to_string())?;
    let Value::String(literal) = id else {
        return Err(format!("记录 id 不是字面量文本: {id}"));
    };
    let parts = record_id_parts(literal)?;
    let expected = match shape {
        IdShape::Simple => 1,
        IdShape::Pair => 2,
        IdShape::ProviderLink => 1,
    };
    if parts.len() != expected {
        return Err(format!(
            "记录 id 应为 {expected} 段,实际 {}: {id}",
            parts.len()
        ));
    }
    Ok(parts)
}

/// 把 SurrealDB 的一行转成按 [`Table::cols`] 排列的值。`stamp` 供 [`Src::Stamp`]。
pub fn map_row(table: &Table, row: &Value, stamp: DateTime<Utc>) -> Result<Vec<Val>, String> {
    let parts = id_parts(row, table.id)?;
    table
        .cols
        .iter()
        .map(|col| {
            let raw = match col.src {
                Src::Id(i) => Some(Value::String(parts[i].clone())),
                Src::Field(name) => row.get(name).cloned(),
                Src::LinkField(name) => {
                    link_key(row.get(name).unwrap_or(&Value::Null))?.map(Value::String)
                }
                Src::Info => return Ok(Val::Json(info_document(row))),
                Src::Rest => return Ok(Val::Json(rest_of_row(row)?)),
                Src::Stamp => return Ok(Val::Ts(to_micros(stamp))),
            };
            Val::from_surreal(col.kind, raw.as_ref())
        })
        .collect()
}

/// 一行(或整表)的规范 JSON 文本;逐行摘要按它算。
pub fn line(values: &[Val]) -> Result<String, String> {
    let canonical: Vec<Value> = values.iter().map(Val::canonical).collect();
    serde_json::to_string(&canonical).map_err(|e| e.to_string())
}

/// 整表的摘要:逐行规范文本排序后做 sha256,与行序无关。
pub fn digest(lines: &[String]) -> String {
    let mut sorted = lines.to_vec();
    sorted.sort();
    let mut hasher = Sha256::new();
    for l in sorted {
        hasher.update(l.as_bytes());
        hasher.update(b"\n");
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn pg_error(err: &tokio_postgres::Error) -> String {
    use std::error::Error as _;
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

// ---------- 批量写入用的列 ----------

#[cfg(test)]
trait IntoVal {
    fn into_val(self) -> Val;
}

#[cfg(test)]
macro_rules! impl_into_val {
    ($(($ty:ty, $val:ident)),* $(,)?) => {
        $(impl IntoVal for $ty {
            fn into_val(self) -> Val {
                Val::$val(self)
            }
        })*
    };
}

#[cfg(test)]
impl_into_val!(
    (String, Text),
    (bool, Bool),
    (i32, I32),
    (i64, I64),
    (f64, F64),
    (DateTime<Utc>, Ts),
    (NaiveDate, Date),
    (Value, Json),
);

#[cfg(test)]
impl<T: IntoVal> IntoVal for Option<T> {
    fn into_val(self) -> Val {
        self.map_or(Val::Null, IntoVal::into_val)
    }
}

macro_rules! column {
    ($($column:ident => $val:ident : $ty:ty),* $(,)?) => {
        /// 一列的值。批量插入时整列作为一个数组参数传给 `unnest`。
        pub enum Column {
            $($column(Vec<$ty>),)*
        }

        impl Column {
            pub fn new(kind: Kind) -> Column {
                match kind {
                    $(Kind::$column => Column::$column(Vec::new()),)*
                }
            }

            pub fn kind(&self) -> Kind {
                match self {
                    $(Column::$column(_) => Kind::$column,)*
                }
            }

            pub fn push(&mut self, value: Val) -> Result<(), String> {
                let kind = self.kind();
                Ok(match (self, value) {
                    $((Column::$column(values), Val::$val(v)) => values.push(v.into()),)*
                    (Column::OptText(values), Val::Null) => values.push(None),
                    (Column::OptF64(values), Val::Null) => values.push(None),
                    (Column::OptTs(values), Val::Null) => values.push(None),
                    (_, value) => {
                        return Err(format!("值与列类型不符: {value:?} 放进 {kind:?}"));
                    }
                })
            }

            pub fn len(&self) -> usize {
                match self {
                    $(Column::$column(values) => values.len(),)*
                }
            }

            pub fn param(&self) -> &(dyn ToSql + Sync) {
                match self {
                    $(Column::$column(values) => values,)*
                }
            }

            #[cfg(test)]
            pub fn get(&self, index: usize) -> Val {
                match self {
                    $(Column::$column(values) => values[index].clone().into_val(),)*
                }
            }
        }
    };
}

column! {
    Text => Text: String,
    OptText => Text: Option<String>,
    Bool => Bool: bool,
    I32 => I32: i32,
    I64 => I64: i64,
    F64 => F64: f64,
    OptF64 => F64: Option<f64>,
    Ts => Ts: DateTime<Utc>,
    OptTs => Ts: Option<DateTime<Utc>>,
    Date => Date: NaiveDate,
    Json => Json: Value,
}

/// 一批行按列堆叠。
pub struct Batch {
    pub cols: Vec<Column>,
}

impl Batch {
    pub fn new(table: &Table) -> Batch {
        Batch {
            cols: table.cols.iter().map(|c| Column::new(c.kind)).collect(),
        }
    }

    pub fn push(&mut self, values: Vec<Val>) -> Result<(), String> {
        if values.len() != self.cols.len() {
            return Err(format!(
                "列数不符:得到 {},期望 {}",
                values.len(),
                self.cols.len()
            ));
        }
        for (col, value) in self.cols.iter_mut().zip(values) {
            col.push(value)?;
        }
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.cols.first().map_or(0, Column::len)
    }

    /// `INSERT INTO 表 (列…) SELECT * FROM unnest(…)`。
    pub fn insert_sql(&self, table: &Table) -> String {
        let names: Vec<&str> = table.cols.iter().map(|c| c.pg).collect();
        let casts: Vec<String> = (1..=table.cols.len())
            .zip(table.cols.iter())
            .map(|(n, c)| format!("${n}::{}", c.kind.array_cast()))
            .collect();
        format!(
            "INSERT INTO {} ({}) SELECT * FROM unnest({})",
            table.name,
            names.join(", "),
            casts.join(", ")
        )
    }

    pub fn params(&self) -> Vec<&(dyn ToSql + Sync)> {
        self.cols.iter().map(Column::param).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ts(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn record_id_literals_cover_every_shape_the_source_emits() {
        let parts = |literal: &str| record_id_parts(literal).unwrap();
        const USER: &str = "01J7VXATWV8BS7E47CF73A2C8J";
        const UUID: &str = "423192fe-bbff-4d43-9a3e-5b0d3f2c6a11";
        assert_eq!(parts(&format!("user:{USER}")), [USER]);
        assert_eq!(parts("setting:minimax_checkin"), ["minimax_checkin"]);
        // UUID / 十六进制形状的 key 带反引号
        assert_eq!(parts(&format!("api_key:`{UUID}`")), [UUID]);
        assert_eq!(
            parts("request_ledger_dedup:`00155996d1c0a1f0b2e3d4c5`"),
            ["00155996d1c0a1f0b2e3d4c5"]
        );
        // 复合 id:元素可以是记录链接或单引号字符串
        assert_eq!(
            parts(&format!(
                "api_key_usage_daily:[api_key:`{UUID}`, '2026-12-02']"
            )),
            [UUID, "2026-12-02"]
        );
        assert_eq!(
            parts("channel_affinity:[api_key:`423192fe-…`, 'GLM-5.3-Flash']"),
            ["423192fe-…", "GLM-5.3-Flash"]
        );
        assert_eq!(
            parts("proxy_task:[provider:01J7VXBRKY2P87KJAR7N53RBJ8, 'zcode_claim']"),
            ["01J7VXBRKY2P87KJAR7N53RBJ8", "zcode_claim"]
        );
        assert_eq!(
            parts("zcode_oauth:[provider:01J7VXBRKY2P87KJAR7N53RBJ8]"),
            ["01J7VXBRKY2P87KJAR7N53RBJ8"]
        );
        // 引号里的转义
        assert_eq!(parts(r"t:[provider:p, 'it\'s \\']"), ["p", r"it's \"]);
        assert_eq!(parts("t:`a``b`"), ["a`b"]);
        assert_eq!(parts("t:[]"), Vec::<String>::new());
        assert_eq!(parts("plain"), ["plain"]);

        assert!(record_id_parts("t:[a, 'b").is_err(), "数组没收尾");
        assert!(record_id_parts("t:[a, [b]]").is_err(), "段是嵌套数组");
        assert!(record_id_parts("t:{a: 1}").is_err(), "段是对象");
        assert!(record_id_parts("t:").is_err(), "没有 key");
    }

    #[test]
    fn link_fields_are_literals_and_dangling_links_are_null() {
        let key = |value: &Value| link_key(value).unwrap();
        assert_eq!(
            key(&json!("user:01J7VXATWV8BS7E47CF73A2C8J")).as_deref(),
            Some("01J7VXATWV8BS7E47CF73A2C8J")
        );
        assert_eq!(
            key(&json!("api_key:`423192fe-bbff-4d43-9a3e-5b0d3f2c6a11`")).as_deref(),
            Some("423192fe-bbff-4d43-9a3e-5b0d3f2c6a11")
        );
        assert_eq!(key(&json!(null)), None);
        assert!(link_key(&json!("api_key_usage_daily:[api_key:`x`, 'd']")).is_err());
        assert!(link_key(&json!(42)).is_err());
    }

    /// 源库里真实的一行(只换了标识符),逐列核对。
    #[test]
    fn a_real_usage_row_maps_to_its_primary_key_and_counter() {
        let usage = table("api_key_usage_daily");
        let row = json!({
            "id": "api_key_usage_daily:[api_key:`423192fe-…`, '2026-12-02']",
            "api_key": "api_key:`423192fe-…`", "date": "2026-12-02", "tokens_spent": 22266,
        });
        let values = map_row(usage, &row, ts("2026-01-02T03:04:05Z")).unwrap();
        assert_eq!(
            line(&values).unwrap(),
            r#"["423192fe-…","2026-12-02",22266]"#
        );
        // 模型名只在 id 里,行里的 model 字段是空的
        let health = table("model_health");
        let row = json!({
            "id": "model_health:[provider:01J915, 'k3']", "provider": "provider:01J915",
            "model": null, "status": "ok", "latency_ms": 812.5, "error": "",
            "checked_at": "2026-12-09T08:39:23.785226977Z",
        });
        let values = map_row(health, &row, ts("2026-01-02T03:04:05Z")).unwrap();
        assert_eq!(values[0], Val::Text("01J915".into()));
        assert_eq!(values[1], Val::Text("k3".into()));
        assert_eq!(values[3], Val::F64(812.5));
        assert_eq!(values[5], Val::Ts(ts("2026-12-09T08:39:23.785226Z")));
    }

    #[test]
    fn timestamps_are_cut_to_postgres_precision() {
        let whole = parse_ts("2026-01-02T03:04:05Z").unwrap();
        assert_eq!(ts_text(&whole), "2026-01-02T03:04:05Z");
        let micro = parse_ts("2026-01-02T03:04:05.123456789Z").unwrap();
        assert_eq!(ts_text(&micro), "2026-01-02T03:04:05.123456Z");
        let offset = parse_ts("2026-01-02T11:04:05+08:00").unwrap();
        assert_eq!(ts_text(&offset), "2026-01-02T03:04:05Z");
        assert!(parse_ts("2026-01-02 03:04:05").is_err());
    }

    #[test]
    fn money_is_carried_as_integers_and_links_as_keys() {
        let table = table("billing_transactions");
        let row = json!({
            "id": "billing_transaction:01J7VXATWV8BS7E47CF73A2C8J",
            "user": "user:01J7VXATWV8BS7E47CF73A2C8K",
            "amount": -12_345_678,
            "balance_after": 1,
            "kind": "consumption",
            "note": "",
            "created_at": "2026-01-02T03:04:05.5Z",
        });
        let values = map_row(table, &row, ts("2026-01-02T03:04:05Z")).unwrap();
        assert_eq!(
            values[col_index(table, "amount_micro")],
            Val::I64(-12_345_678)
        );
        assert_eq!(
            values[col_index(table, "user_id")],
            Val::Text("01J7VXATWV8BS7E47CF73A2C8K".into())
        );
        assert_eq!(
            line(&values).unwrap(),
            r#"["01J7VXATWV8BS7E47CF73A2C8J","01J7VXATWV8BS7E47CF73A2C8K",-12345678,1,"consumption","","2026-01-02T03:04:05.500Z"]"#
        );
    }

    #[test]
    fn dangling_links_in_log_rows_stay_dangling() {
        let usage = table("usage_daily");
        let row = json!({
            "id": "usage_daily:[user:u1, '2026-01-02']",
            "user": "user:u1", "date": "2026-01-02",
            "requests": 3, "tokens": 300, "cost": 1500,
        });
        let values = map_row(usage, &row, ts("2026-01-02T03:04:05Z")).unwrap();
        assert_eq!(values[0], Val::Text("u1".into()));
        assert_eq!(
            values[1],
            Val::Date(NaiveDate::from_ymd_opt(2026, 1, 2).unwrap())
        );
        assert_eq!(values[4], Val::I64(1500));

        let logs = table("request_logs");
        let row = json!({
            "id": "request_log:01J7VXATWV8BS7E47CF73A2C8J", "request_id": "r1",
            "user": "user:u1",
            "api_key": "api_key:`423192fe-bbff-4d43-9a3e-5b0d3f2c6a11`",
            "model": "m", "request_type": "chat", "prompt_tokens": 1,
            "completion_tokens": 2, "total_tokens": 3, "cached_tokens": 0,
            "latency_ms": 9, "status_code": 500, "success": false,
            "error_message": "[upstream] boom", "cost": 0, "created_at": "2026-01-02T03:04:05Z",
        });
        let values = map_row(logs, &row, ts("2026-01-02T03:04:05Z")).unwrap();
        // provider 字段整行没有、user 是空链接:都是悬空引用,日志表不设外键,原样保留
        assert_eq!(values[1], Val::Text("u1".into()));
        assert_eq!(
            values[2],
            Val::Text("423192fe-bbff-4d43-9a3e-5b0d3f2c6a11".into())
        );
        assert_eq!(values[3], Val::Null);
        assert_eq!(values[13], Val::Text("[upstream] boom".into()));
    }

    #[test]
    fn settings_keep_everything_but_the_id() {
        let settings = table("settings");
        let row = json!({
            "id": "setting:minimax_checkin",
            "enabled": false, "hour": 9, "jitter_secs": 300, "minute": 30,
        });
        let values = map_row(settings, &row, ts("2026-01-02T03:04:05Z")).unwrap();
        assert_eq!(values[0], Val::Text("minimax_checkin".into()));
        assert_eq!(
            values[1].canonical(),
            json!({"enabled": false, "hour": 9, "jitter_secs": 300, "minute": 30})
        );
        assert_eq!(values[2], Val::Ts(ts("2026-01-02T03:04:05Z")));

        // 导出时刻来自系统时钟,Linux 上带纳秒;不截到微秒,这一行读回来就对不上
        let values = map_row(settings, &row, ts("2026-01-02T03:04:05.123456789Z")).unwrap();
        assert_eq!(values[2], Val::Ts(ts("2026-01-02T03:04:05.123456Z")));
    }

    /// 旧库的 `info` 是 JSON 文本,没有这个字段就是没有账号;新库是 jsonb。
    #[test]
    fn zcode_account_info_follows_the_store_encoding() {
        let accounts = table("zcode_accounts");
        let stamp = ts("2026-01-02T03:04:05Z");
        let row = |info: Option<&str>| {
            let mut row = json!({
                "id": "zcode_account:[provider:01J7VXBRKY2P87KJAR7N53RBJ8]",
                "provider_id": "provider:01J7VXBRKY2P87KJAR7N53RBJ8",
                "fetched_at": "2026-01-02T03:04:05Z",
            });
            if let Some(info) = info {
                row["info"] = json!(info);
            }
            row
        };
        let info = |row: &Value| map_row(accounts, row, stamp).unwrap()[1].canonical();
        assert_eq!(info(&row(None)), json!(""));
        assert_eq!(
            info(&row(Some(r#"{"email":"a@b.c","n":1.5}"#))),
            json!({"email": "a@b.c", "n": 1.5})
        );
        assert_eq!(info(&row(Some(r#"[1, 2]"#))), json!([1, 2]));
        // 不是 JSON 的文本原样保留
        assert_eq!(info(&row(Some("{oops"))), json!("{oops"));
        assert_eq!(
            map_row(accounts, &row(Some(r#"{"email":"a@b.c"}"#)), stamp).unwrap()[0],
            Val::Text("01J7VXBRKY2P87KJAR7N53RBJ8".into())
        );
    }

    #[test]
    fn missing_required_fields_are_an_error_not_a_silent_default() {
        let users = table("users");
        let row = json!({"id": "user:u1", "username": "alice"});
        assert!(map_row(users, &row, ts("2026-01-02T03:04:05Z")).is_err());
        let with_null = json!({"id": "user:u1", "username": "alice", "password_hash": null});
        assert!(map_row(users, &with_null, ts("2026-01-02T03:04:05Z")).is_err());
        assert!(
            map_row(
                table("usage_daily"),
                &json!({"id": "usage_daily:onlyone"}),
                ts("2026-01-02T03:04:05Z")
            )
            .unwrap_err()
            .contains("应为 2 段")
        );
    }

    fn provider_row() -> Value {
        json!({
            "id": "provider:01J7VXATWV8BS7E47CF73A2C8J", "name": "n", "provider_type": "openai",
            "channel_kind": "",
            "openai_base_url": "http://x:8000/v1", "anthropic_base_url": "", "api_key": "enc:v1:AA==",
            "key_hash": "h", "models": ["a", "b"], "model_mapping": {"z": 1, "a": 2},
            "protocols": ["openai"], "default_protocol": "openai", "priority": 1, "weight": 1,
            "is_active": true, "health_status": "unknown", "latency_ms": 0, "error_rate": 0.25,
            "last_health_check": null, "consecutive_failures": 0, "disabled_reason": "",
            "max_retries": 3, "timeout_secs": 120, "proxy_url": "", "note": "", "website_url": "",
            "balance_url": "", "created_at": "2026-01-02T03:04:05Z", "updated_at": "2026-01-02T03:04:05Z",
        })
    }

    #[test]
    fn canonical_rows_round_trip_through_the_snapshot_form() {
        let providers = table("providers");
        let row = provider_row();
        let values = map_row(providers, &row, ts("2026-01-02T03:04:05Z")).unwrap();
        let text = line(&values).unwrap();
        assert!(text.contains(r#""enc:v1:AA==""#), "密文原样: {text}");
        assert!(text.contains(r#"{"a":2,"z":1}"#), "对象键排序: {text}");
        // 普通文本列里有冒号也不会被当成记录 id 改写
        assert!(text.contains(r#""http://x:8000/v1""#), "{text}");

        // 快照里的规范 JSON 还原后,规范文本必须一字不差
        let back: Vec<Value> = serde_json::from_str(&text).unwrap();
        let again: Vec<Val> = providers
            .cols
            .iter()
            .zip(&back)
            .map(|(c, v)| Val::from_json(c.kind, v).unwrap())
            .collect();
        assert_eq!(line(&again).unwrap(), text);

        // 列堆叠与批量插入语句
        let mut batch = Batch::new(providers);
        batch.push(values.clone()).unwrap();
        batch.push(again.clone()).unwrap();
        assert_eq!(batch.len(), 2);
        assert!(batch.push(vec![Val::Null]).is_err());
        let sql = batch.insert_sql(providers);
        assert!(
            sql.starts_with("INSERT INTO providers (id, name, provider_type"),
            "{sql}"
        );
        assert!(sql.contains("unnest($1::text[], $2::text[]"), "{sql}");
        assert!(sql.contains("$14::double precision[]"), "{sql}");
        assert!(sql.contains("$19::timestamptz[]"), "{sql}");
        assert_eq!(batch.params().len(), providers.cols.len());
        assert_eq!(
            batch.cols[0].get(1),
            Val::Text("01J7VXATWV8BS7E47CF73A2C8J".into())
        );
        assert_eq!(batch.cols[0].get(0), batch.cols[0].get(1));
    }

    /// 误差率、延迟这类浮点是网关实时写的,常带 17 位有效数字。源库 JSON → 规范
    /// 文本 → 快照还原,要回到同一个值,否则读回对账会误报不一致。
    #[test]
    fn long_floats_survive_the_trip_through_snapshot_text() {
        let providers = table("providers");
        let stamp = ts("2026-01-02T03:04:05Z");
        for raw in [
            "3.4354129718754892e-34",
            "0.20394855605407738",
            "2.7066449164990255e-11",
            "23459.618747061028",
        ] {
            let mut row = provider_row();
            row["error_rate"] = serde_json::from_str(raw).unwrap();
            row["latency_ms"] = serde_json::from_str(raw).unwrap();
            let text = line(&map_row(providers, &row, stamp).unwrap()).unwrap();
            let back: Vec<Value> = serde_json::from_str(&text).unwrap();
            let again: Vec<Val> = providers
                .cols
                .iter()
                .zip(&back)
                .map(|(c, v)| Val::from_json(c.kind, v).unwrap())
                .collect();
            assert_eq!(line(&again).unwrap(), text, "源库里的 {raw}");
            assert!(text.contains(raw), "规范文本就是源库的写法: {text}");
        }
    }

    #[test]
    fn rate_limits_are_bigints_because_the_api_takes_unbounded_integers() {
        let keys = table("api_keys");
        let row = json!({
            "id": "api_key:`423192fe-…`", "user": "user:01J7VXATWV8BS7E47CF73A2C8J",
            "key": "sk-x", "key_suffix": "-x", "name": "", "is_active": true,
            "last_used_at": "2026-01-02T03:04:05Z", "models": [],
            "rate_limit_rpm": 9_000_000_000_i64, "quota_daily_tokens": 0, "max_concurrent": 4,
            "created_at": "2026-01-02T03:04:05Z",
        });
        let values = map_row(keys, &row, ts("2026-01-02T03:04:05Z")).unwrap();
        let mut batch = Batch::new(keys);
        batch.push(values).unwrap();
        assert!(
            batch.insert_sql(keys).contains("$10::bigint[]"),
            "rate_limit_rpm"
        );
        assert!(
            batch.insert_sql(keys).contains("$12::bigint[]"),
            "max_concurrent"
        );
    }

    #[test]
    fn foreign_keys_name_real_tables_and_columns_and_parents_come_first() {
        let position = |name: &str| TABLES.iter().position(|t| t.name == name).unwrap();
        for (name, column, parent) in FOREIGN_KEYS {
            let child = table(name);
            assert_eq!(child.cols[col_index(child, column)].kind, Kind::Text);
            assert!(is_parent(table(parent)), "{parent} 应当是父表");
            assert!(
                position(parent) < position(name),
                "{parent} 必须排在 {name} 前面"
            );
        }
        assert!(!is_parent(table("request_logs")));
    }

    #[test]
    fn digest_ignores_row_order_and_notices_a_single_digit() {
        let a = vec!["[1]".to_string(), "[2]".to_string()];
        let b = vec!["[2]".to_string(), "[1]".to_string()];
        assert_eq!(digest(&a), digest(&b));
        assert_ne!(
            digest(&a),
            digest(&["[2]".to_string(), "[1]".to_string(), "[1]".to_string()])
        );
        assert_ne!(digest(&a), digest(&["[1]".to_string(), "[3]".to_string()]));
    }
}
