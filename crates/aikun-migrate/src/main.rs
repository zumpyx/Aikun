//! # aikun-migrate:把 SurrealDB 里的存量数据搬到 PostgreSQL
//!
//! 源库(SurrealDB)**只读**:只发登录和 `SELECT`。目标库先跑版本化迁移,
//! 再整库替换。对账不是比行数,而是逐行、逐字段的摘要比对(见 `spec.rs`),
//! 全部一致才报成功。
//!
//! ## 用法
//!
//! ```text
//! AIKUN_SURREAL_URL=ws://主机:8000?ns=aikun&db=aikun&user=...&pass=...   # 源
//! AIKUN_DATABASE_URL=postgres://用户:口令@主机:5432/库名                # 目标
//!
//! aikun-migrate check                 # 试跑:读源库、算对账;目标库只建表,不写数据
//! aikun-migrate export --out <目录>   # 源库 → 快照(每表一个 jsonl + manifest.json)
//! aikun-migrate import --in <目录>    # 快照 → 目标库(整库替换)并对账
//! aikun-migrate copy [--out <目录>]   # 导出 + 导入一次完成;--out 顺便留一份快照
//! ```
//!
//! 也可用 `--source <url>` / `--target <url>` / `--schema <名>` 覆盖
//! (环境变量优先)。不带子命令等于 `check`,所以误敲一次不会写任何东西。
//!
//! ## 什么时候跑
//!
//! `import` / `copy` 会**清空目标 schema 里的全部表**再写入,所以必须在连着
//! 这个库的网关停下之后跑:网关还在写的话,那部分新数据会被覆盖。目标
//! schema 里已经有数据时,要显式加 `--replace` 才肯覆盖。
//!
//! 导入在一个事务里完成,中途失败目标库保持原样。

mod spec;
mod surreal;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use aikun_store::StoreError;
use aikun_store::postgres::{DEFAULT_SCHEMA, PgPool, redact_url};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use spec::{Batch, TABLES, Val};
use surreal::Source;

/// 批量插入每批的行数。
const BATCH_ROWS: usize = 2_000;
/// 快照格式的版本号;不一样就拒绝导入。
const SNAPSHOT_FORMAT: u32 = 1;
const MANIFEST_FILE: &str = "manifest.json";

/// 带上下文的错误文本:文件、数据库、JSON 各处的错误都汇到它,`?` 才好用了。
#[derive(Debug)]
struct Fail(String);

impl From<tokio_postgres::Error> for Fail {
    fn from(e: tokio_postgres::Error) -> Self {
        Fail(spec::pg_error(&e))
    }
}
impl From<StoreError> for Fail {
    fn from(e: StoreError) -> Self {
        Fail(e.to_string())
    }
}
impl From<serde_json::Error> for Fail {
    fn from(e: serde_json::Error) -> Self {
        Fail(e.to_string())
    }
}
impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Self {
        Fail(e.to_string())
    }
}
impl From<String> for Fail {
    fn from(e: String) -> Self {
        Fail(e)
    }
}

fn main() {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime")
        .block_on(async {
            if let Err(e) = run().await {
                eprintln!("\n迁移失败: {}", e.0);
                std::process::exit(1);
            }
        });
}

#[derive(Debug, PartialEq)]
enum Command {
    /// 读源库算对账;目标库只建表。
    Check,
    /// 源库 → 快照目录。
    Export(PathBuf),
    /// 快照目录 → 目标库。
    Import(PathBuf),
    /// 导出 + 导入;目录给了就留快照,否则用临时目录。
    Copy(Option<PathBuf>),
}

#[derive(Debug, PartialEq)]
struct Options {
    command: Command,
    source: Option<String>,
    target: Option<String>,
    schema: Option<String>,
    replace: bool,
}

fn parse_args(args: Vec<String>) -> Result<Options, String> {
    let mut it = args.into_iter();
    let (command, dir): (Command, Option<PathBuf>) = match it.next().as_deref() {
        None | Some("check") => (Command::Check, None),
        Some("export") => (Command::Export(PathBuf::new()), None),
        Some("import") => (Command::Import(PathBuf::new()), None),
        Some("copy") => (Command::Copy(None), None),
        Some("help" | "--help" | "-h") => {
            print_usage();
            std::process::exit(0);
        }
        Some(other) => {
            return Err(format!(
                "未知子命令 {other:?}(可用:check / export / import / copy;--help 查看用法)"
            ));
        }
    };
    let mut options = Options {
        command: Command::Check,
        source: None,
        target: None,
        schema: None,
        replace: false,
    };
    let mut dir = dir;
    while let Some(arg) = it.next() {
        let (key, inline) = match arg.split_once('=') {
            Some((k, v)) => (k, Some(v.to_string())),
            None => (arg.as_str(), None),
        };
        let mut value = || -> Result<String, String> {
            inline
                .clone()
                .or_else(|| it.next())
                .ok_or_else(|| format!("参数 {key} 缺少值"))
        };
        match key {
            "--source" => options.source = Some(value()?),
            "--target" => options.target = Some(value()?),
            "--schema" => options.schema = Some(value()?),
            "--replace" => options.replace = true,
            "--out" | "--in" => {
                if dir.is_some() {
                    return Err("快照目录只能给一个(--out 或 --in)".to_string());
                }
                dir = Some(PathBuf::from(value()?));
            }
            other => return Err(format!("未知参数 {other}(--help 查看用法)")),
        }
    }
    options.command = match (command, dir) {
        (Command::Check, None) => Command::Check,
        (Command::Check, Some(_)) => {
            return Err("check 不写快照,不接受 --out / --in".to_string());
        }
        (Command::Export(_), dir @ Some(_)) => Command::Export(dir.unwrap()),
        (Command::Import(_), dir @ Some(_)) => Command::Import(dir.unwrap()),
        (Command::Export(_), None) => return Err("export 需要快照目录:--out <目录>".to_string()),
        (Command::Import(_), None) => return Err("import 需要快照目录:--in <目录>".to_string()),
        (Command::Copy(_), dir) => Command::Copy(dir),
    };
    Ok(options)
}

fn print_usage() {
    eprintln!(
        "aikun-migrate — 把 SurrealDB 里的存量数据搬到 PostgreSQL(源库只读)

用法:aikun-migrate <check | export | import | copy> [选项]

  check                 试跑:读源库并算对账;目标库只建表,不写数据
  export --out <目录>   源库 → 快照(每表一个 jsonl + manifest.json)
  import --in <目录>    快照 → 目标库(清空后整库写入),随后逐行对账
  copy [--out <目录>]   导出 + 导入一次完成

选项:
  --source <url>    源库,ws://主机:8000?ns=&db=&user=&pass=    (环境变量 AIKUN_SURREAL_URL 优先)
  --target <url>    目标库,postgres://用户:口令@主机:5432/库名 (环境变量 AIKUN_DATABASE_URL 优先)
  --schema <名>     目标 schema(默认 public;环境变量 AIKUN_DB_SCHEMA 优先)
  --replace         目标 schema 里已有数据时也覆盖(导入会清空目标 schema 的全部表)

import / copy 必须在连着目标库的网关停下之后跑。"
    );
}

async fn run() -> Result<(), Fail> {
    let options = parse_args(std::env::args().skip(1).collect())?;
    let source = std::env::var("AIKUN_SURREAL_URL")
        .ok()
        .or(options.source)
        .ok_or_else(|| {
            "未配置源库。设置 AIKUN_SURREAL_URL=ws://主机:8000?ns=aikun&db=aikun&user=...&pass=...(或 --source)"
                .to_string()
        })?;
    let target = std::env::var("AIKUN_DATABASE_URL")
        .ok()
        .or(options.target)
        .ok_or_else(|| {
            "未配置目标库。设置 AIKUN_DATABASE_URL=postgres://用户:口令@主机:5432/库名(或 --target)"
                .to_string()
        })?;
    let schema = std::env::var("AIKUN_DB_SCHEMA")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or(options.schema)
        .unwrap_or_else(|| DEFAULT_SCHEMA.to_string());

    println!(
        "源(SurrealDB,只读): {}",
        surreal::parse_url(&source)?.describe()
    );
    println!(
        "目标(PostgreSQL)   : {} (schema={schema})",
        redact_url(&target)
    );

    match options.command {
        Command::Check => check(&source, &target, &schema).await,
        Command::Export(dir) => {
            let snapshot = export(&source, &dir).await?;
            println!("\n快照已写入 {}", dir.display());
            report_source(&snapshot)
        }
        Command::Import(dir) => {
            let snapshot = read_snapshot(&dir)?;
            import(&snapshot, &target, &schema, options.replace).await
        }
        Command::Copy(dir) => copy(&source, dir, &target, &schema, options.replace).await,
    }
}

// ---------- 快照 ----------

/// 一份数据:每表每行的规范 JSON 文本。源库读出来、快照文件读出来、
/// 目标库读回来,都是这个形态,所以三方可以直接比。
struct Snapshot {
    /// 导出时刻(`settings.updated_at` 用它)。
    stamp: DateTime<Utc>,
    /// 源库描述(不含口令)。
    source: String,
    tables: BTreeMap<&'static str, Vec<String>>,
    /// 因指向已删除的父行而没有搬的行数(表 → 行数),见 `spec::FOREIGN_KEYS`。
    skipped: BTreeMap<String, usize>,
}

impl Snapshot {
    fn empty(stamp: DateTime<Utc>) -> Snapshot {
        Snapshot {
            stamp,
            source: String::new(),
            tables: TABLES.iter().map(|t| (t.name, Vec::new())).collect(),
            skipped: BTreeMap::new(),
        }
    }

    fn rows(&self) -> usize {
        self.tables.values().map(Vec::len).sum()
    }

    fn digest(&self, table: &str) -> String {
        spec::digest(&self.tables[table])
    }

    /// 各表行数、合计,以及没有搬的残留行。
    fn print_summary(&self, elapsed: std::time::Duration) {
        for table in TABLES {
            println!(
                "  {:<24} {:>9} 行",
                table.name,
                self.tables[table.name].len()
            );
        }
        println!("  共 {} 行,用时 {:.1}s", self.rows(), elapsed.as_secs_f64());
        if self.skipped.is_empty() {
            return;
        }
        let total: usize = self.skipped.values().sum();
        let parts: Vec<String> = TABLES
            .iter()
            .filter_map(|t| {
                self.skipped
                    .get(t.name)
                    .map(|n| format!("{} {n} 行", t.name))
            })
            .collect();
        println!(
            "  另有 {total} 行指向已经删除的父行(旧库没有外键,删父行时留下的;\
             目标库是级联删除的),没有搬:{}",
            parts.join(", ")
        );
    }
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    format: u32,
    exported_at: DateTime<Utc>,
    source: String,
    tables: BTreeMap<String, TableManifest>,
    skipped: BTreeMap<String, usize>,
}

#[derive(Serialize, Deserialize)]
struct TableManifest {
    rows: usize,
    digest: String,
    columns: Vec<String>,
}

fn table_file(dir: &Path, table: &str) -> PathBuf {
    dir.join(format!("{table}.jsonl"))
}

/// 读源库(只发 `SELECT`)。逐表读,不是一个时刻的快照:正式迁移要等连着
/// 源库的网关停下之后再跑。
async fn read_source(source: &mut Source) -> Result<Snapshot, Fail> {
    let stamp = Utc::now();
    let mut snapshot = Snapshot::empty(stamp);
    snapshot.source = source.describe();
    let mut parents = BTreeMap::new();
    for table in TABLES {
        let rows = source
            .select(&format!("SELECT * FROM {}", table.source))
            .await?;
        let (lines, keys) = convert_table(table, &rows, stamp, &parents, &mut snapshot.skipped)?;
        if let Some(keys) = keys {
            parents.insert(table.name, keys);
        }
        snapshot.tables.insert(table.name, lines);
    }
    Ok(snapshot)
}

/// 一张表的源行 → 规范行。哪一行转不动就报出它的记录 id,不静默跳过;唯一的
/// 例外是指向已删除父行的残留行(见 `spec::FOREIGN_KEYS`),它们只计数。
/// 这张表若是别人的父表,同时交出它作为父行的 key 集合。
fn convert_table(
    table: &spec::Table,
    rows: &[Value],
    stamp: DateTime<Utc>,
    parents: &BTreeMap<&'static str, BTreeSet<String>>,
    skipped: &mut BTreeMap<String, usize>,
) -> Result<(Vec<String>, Option<BTreeSet<String>>), Fail> {
    let fk = spec::FOREIGN_KEYS
        .iter()
        .find(|(name, ..)| *name == table.name);
    let mut lines = Vec::with_capacity(rows.len());
    let mut keys = BTreeSet::new();
    for (index, row) in rows.iter().enumerate() {
        let id = row
            .get("id")
            .map_or_else(|| format!("#{}", index + 1), record_label);
        let values = spec::map_row(table, row, stamp)
            .map_err(|e| format!("{}(记录 {id}):{e}", table.source))?;
        if let Some((_, column, parent)) = fk {
            let known = parents
                .get(parent)
                .ok_or_else(|| format!("{} 引用的父表 {parent} 还没读到", table.name))?;
            let key = text_key(&values[spec::col_index(table, column)]);
            if !known.contains(&key) {
                *skipped.entry(table.name.to_string()).or_insert(0) += 1;
                continue;
            }
        }
        if spec::is_parent(table) {
            keys.insert(text_key(&values[spec::col_index(table, "id")]));
        }
        lines.push(spec::line(&values)?);
    }
    Ok((lines, spec::is_parent(table).then_some(keys)))
}

fn text_key(value: &Val) -> String {
    value.canonical().as_str().unwrap_or_default().to_string()
}

/// 报错时定位行用的记录 id 原文。
fn record_label(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// 源库 → 快照目录(目录必须不存在或为空)。
async fn export(source_url: &str, dir: &Path) -> Result<Snapshot, Fail> {
    if dir.exists() && std::fs::read_dir(dir)?.next().is_some() {
        return Err(format!("快照目录不是空的:{}", dir.display()).into());
    }
    println!("\n==== 读取源库 ====");
    let started = Instant::now();
    let mut source = Source::connect(surreal::parse_url(source_url)?).await?;
    let snapshot = read_source(&mut source).await?;
    snapshot.print_summary(started.elapsed());

    std::fs::create_dir_all(dir)?;
    let mut tables = BTreeMap::new();
    for table in TABLES {
        let lines = &snapshot.tables[table.name];
        let mut text = String::new();
        for line in lines {
            text.push_str(line);
            text.push('\n');
        }
        std::fs::write(table_file(dir, table.name), text)?;
        tables.insert(
            table.name.to_string(),
            TableManifest {
                rows: lines.len(),
                digest: snapshot.digest(table.name),
                columns: table.cols.iter().map(|c| c.pg.to_string()).collect(),
            },
        );
    }
    let manifest = Manifest {
        format: SNAPSHOT_FORMAT,
        exported_at: snapshot.stamp,
        source: snapshot.source.clone(),
        tables,
        skipped: snapshot.skipped.clone(),
    };
    let mut text = serde_json::to_string_pretty(&manifest)?;
    text.push('\n');
    std::fs::write(dir.join(MANIFEST_FILE), text)?;
    Ok(snapshot)
}

/// 快照目录 → 内存;顺手核对文件与 manifest 的记录一致(文件损坏、被改动
/// 或来自别的程序版本都会被拒绝)。
fn read_snapshot(dir: &Path) -> Result<Snapshot, Fail> {
    let manifest_path = dir.join(MANIFEST_FILE);
    let text = std::fs::read_to_string(&manifest_path)
        .map_err(|e| format!("读不到 {}: {e}", manifest_path.display()))?;
    let manifest: Manifest = serde_json::from_str(&text)
        .map_err(|e| format!("{} 无法解析: {e}", manifest_path.display()))?;
    if manifest.format != SNAPSHOT_FORMAT {
        return Err(format!(
            "快照格式版本是 {},本程序认 {}",
            manifest.format, SNAPSHOT_FORMAT
        )
        .into());
    }
    let mut snapshot = Snapshot::empty(manifest.exported_at);
    snapshot.source = manifest.source.clone();
    snapshot.skipped = manifest.skipped;
    for table in TABLES {
        let meta = manifest
            .tables
            .get(table.name)
            .ok_or_else(|| format!("快照里没有表 {}", table.name))?;
        let columns: Vec<&str> = table.cols.iter().map(|c| c.pg).collect();
        if meta.columns.iter().map(String::as_str).collect::<Vec<_>>() != columns {
            return Err(format!(
                "快照里 {} 的列与当前程序不一致(快照来自别的版本)",
                table.name
            )
            .into());
        }
        let path = table_file(dir, table.name);
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("读不到 {}: {e}", path.display()))?;
        let lines: Vec<String> = text
            .split('\n')
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        if lines.len() != meta.rows || spec::digest(&lines) != meta.digest {
            return Err(format!(
                "{} 与 manifest 的记录不一致(文件损坏或被改动)",
                path.display()
            )
            .into());
        }
        snapshot.tables.insert(table.name, lines);
    }
    Ok(snapshot)
}

// ---------- 目标库 ----------

async fn open_target(url: &str, schema: &str) -> Result<PgPool, Fail> {
    let pool = PgPool::connect(url, schema, 4).await?;
    pool.ensure_schema()
        .await
        .map_err(|e| format!("目标库 schema 初始化失败: {e}"))?;
    Ok(pool)
}

async fn target_counts(pool: &PgPool) -> Result<BTreeMap<&'static str, i64>, Fail> {
    let client = pool.client().await?;
    let mut counts = BTreeMap::new();
    for table in TABLES {
        let n = client
            .query_one(&format!("SELECT count(*) FROM {}", table.name), &[])
            .await?
            .try_get::<_, i64>(0)?;
        counts.insert(table.name, n);
    }
    Ok(counts)
}

/// 把目标库的全部表读成规范行。
async fn read_target(pool: &PgPool) -> Result<Snapshot, Fail> {
    let client = pool.client().await?;
    let mut snapshot = Snapshot::empty(Utc::now());
    for table in TABLES {
        let columns: Vec<&str> = table.cols.iter().map(|c| c.pg).collect();
        let rows = client
            .query(
                &format!("SELECT {} FROM {}", columns.join(", "), table.name),
                &[],
            )
            .await?;
        let mut lines = Vec::with_capacity(rows.len());
        for row in &rows {
            let values: Result<Vec<Val>, _> = table
                .cols
                .iter()
                .enumerate()
                .map(|(i, col)| Val::from_pg(col.kind, row, i))
                .collect();
            lines.push(spec::line(&values?)?);
        }
        snapshot.tables.insert(table.name, lines);
    }
    Ok(snapshot)
}

/// 快照 → 目标库。清空与写入在一个事务里,随后读回逐行对账。
async fn import(
    snapshot: &Snapshot,
    target: &str,
    schema: &str,
    replace: bool,
) -> Result<(), Fail> {
    println!("\n==== 导入目标库 ====");
    let pool = open_target(target, schema).await?;
    let existing = target_counts(&pool).await?;
    let occupied: i64 = existing.values().sum();
    if occupied > 0 && !replace {
        let with_data: Vec<String> = existing
            .iter()
            .filter(|(_, n)| **n > 0)
            .map(|(name, n)| format!("{name} {n}"))
            .collect();
        return Err(format!(
            "目标 schema 里已经有数据({}),没有 --replace 不覆盖。\
             确认连着它的网关已经停下、这些数据可以丢,再加 --replace 重跑",
            with_data.join(", ")
        )
        .into());
    }
    println!(
        "  目标 schema 原有 {occupied} 行{}",
        if occupied > 0 { ",将被替换" } else { "" }
    );

    let started = Instant::now();
    let mut client = pool.client().await?;
    let tx = client.transaction().await?;
    let outcome: Result<(), Fail> = async {
        let names: Vec<&str> = TABLES.iter().map(|t| t.name).collect();
        tx.batch_execute(&format!(
            "TRUNCATE {} RESTART IDENTITY CASCADE",
            names.join(", ")
        ))
        .await?;
        for table in TABLES {
            let mut batch = Batch::new(table);
            let mut written = 0usize;
            for line in &snapshot.tables[table.name] {
                let values: Vec<Value> = serde_json::from_str(line)?;
                let typed = table
                    .cols
                    .iter()
                    .zip(&values)
                    .map(|(col, value)| Val::from_json(col.kind, value))
                    .collect::<Result<Vec<_>, _>>()?;
                batch.push(typed)?;
                if batch.len() == BATCH_ROWS {
                    tx.execute(&batch.insert_sql(table), &batch.params())
                        .await?;
                    written += batch.len();
                    batch = Batch::new(table);
                }
            }
            if batch.len() > 0 {
                tx.execute(&batch.insert_sql(table), &batch.params())
                    .await?;
                written += batch.len();
            }
            println!("  {:<24} 写入 {written:>9} 行", table.name);
        }
        Ok(())
    }
    .await;
    match outcome {
        Ok(()) => tx.commit().await?,
        Err(e) => {
            // 出错就立刻回滚,目标库保持导入前的样子
            let _ = tx.rollback().await;
            return Err(e);
        }
    }
    println!(
        "  写入完成,用时 {:.1}s;读回对账…",
        started.elapsed().as_secs_f64()
    );

    let actual = read_target(&pool).await?;
    report("源库快照 vs 目标库读回", snapshot, &actual)
}

async fn copy(
    source: &str,
    dir: Option<PathBuf>,
    target: &str,
    schema: &str,
    replace: bool,
) -> Result<(), Fail> {
    let scratch = dir.is_none();
    let dir = dir.unwrap_or_else(|| {
        std::env::temp_dir().join(format!(
            "aikun-migrate-{}-{}",
            std::process::id(),
            Utc::now().timestamp_micros()
        ))
    });
    let snapshot = export(source, &dir).await?;
    if scratch {
        let _ = std::fs::remove_dir_all(&dir);
    } else {
        println!("\n快照已写入 {}", dir.display());
    }
    report_source(&snapshot)?;
    import(&snapshot, target, schema, replace).await
}

// ---------- 试跑 ----------

async fn check(source: &str, target: &str, schema: &str) -> Result<(), Fail> {
    println!("\n==== 读取源库 ====");
    let started = Instant::now();
    let mut src = Source::connect(surreal::parse_url(source)?).await?;
    let snapshot = read_source(&mut src).await?;
    snapshot.print_summary(started.elapsed());
    report_source(&snapshot)?;

    println!("\n==== 目标库现状(只建表,不写数据)====");
    let pool = open_target(target, schema).await?;
    let counts = target_counts(&pool).await?;
    for (name, n) in &counts {
        println!("  {name:<24} {n:>9} 行");
    }
    let occupied: i64 = counts.values().sum();
    if occupied > 0 {
        println!("\n目标 schema 里已有 {occupied} 行:正式导入会清空后重写,需要加 --replace。");
    } else {
        println!("\n目标 schema 是空的,可以直接导入。");
    }
    Ok(())
}

/// 源库数据的全貌:几项关键合计(试跑和导出时打印)。
fn report_source(snapshot: &Snapshot) -> Result<(), Fail> {
    println!("\n==== 源库关键合计 ====");
    for (label, value) in invariants(snapshot)?.lines() {
        println!("  {label:<28} {value}");
    }
    Ok(())
}

// ---------- 对账 ----------

/// 金额等最容易出错的合计。两边各算一遍再比,是逐行摘要之外的第二道保险,
/// 也是给人看的数字。
#[derive(Debug, PartialEq)]
struct Invariants {
    balance_micro: i64,
    log_cost_micro: i64,
    /// 流水里的负数合计(扣费)。
    charged_micro: i64,
    /// 流水里的非负数合计(充值 / 调账)。
    credited_micro: i64,
    /// 兑换码:状态 → (张数, 面值合计)。
    codes: BTreeMap<String, (i64, i64)>,
    encrypted_keys: i64,
    plain_keys: i64,
}

fn invariants(snapshot: &Snapshot) -> Result<Invariants, Fail> {
    fn rows(snapshot: &Snapshot, table: &'static str) -> Result<Vec<Vec<Value>>, Fail> {
        snapshot.tables[table]
            .iter()
            .map(|line| Ok(serde_json::from_str(line)?))
            .collect()
    }
    fn column(table: &'static str, name: &str) -> usize {
        spec::col_index(spec::table(table), name)
    }
    fn sum_of(rows: &[Vec<Value>], column: usize) -> i64 {
        rows.iter()
            .map(|row| row[column].as_i64().unwrap_or(0))
            .sum()
    }

    let users = rows(snapshot, "users")?;
    let logs = rows(snapshot, "request_logs")?;
    let (mut charged, mut credited) = (0i64, 0i64);
    let amount = column("billing_transactions", "amount_micro");
    for row in &rows(snapshot, "billing_transactions")? {
        match row[amount].as_i64().unwrap_or(0) {
            n if n < 0 => charged += n,
            n => credited += n,
        }
    }
    let mut codes: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    let (status_at, face_at) = (
        column("redemption_codes", "status"),
        column("redemption_codes", "amount_micro"),
    );
    for row in &rows(snapshot, "redemption_codes")? {
        let status = row[status_at].as_str().unwrap_or("").to_string();
        let face = row[face_at].as_i64().unwrap_or(0);
        let entry = codes.entry(status).or_insert((0, 0));
        entry.0 += 1;
        entry.1 += face;
    }
    let key_at = column("providers", "api_key");
    let (mut encrypted, mut plain) = (0i64, 0i64);
    for row in &rows(snapshot, "providers")? {
        match row[key_at].as_str().unwrap_or("") {
            key if key.starts_with("enc:v1:") => encrypted += 1,
            key if !key.is_empty() => plain += 1,
            _ => {}
        }
    }
    Ok(Invariants {
        balance_micro: sum_of(&users, column("users", "balance_micro")),
        log_cost_micro: sum_of(&logs, column("request_logs", "cost_micro")),
        charged_micro: charged,
        credited_micro: credited,
        codes,
        encrypted_keys: encrypted,
        plain_keys: plain,
    })
}

impl Invariants {
    fn lines(&self) -> Vec<(String, String)> {
        let mut lines = vec![
            (
                "用户余额合计(微元)".to_string(),
                self.balance_micro.to_string(),
            ),
            (
                "日志扣费合计(微元)".to_string(),
                self.log_cost_micro.to_string(),
            ),
            (
                "流水:扣减合计(微元)".to_string(),
                self.charged_micro.to_string(),
            ),
            (
                "流水:入账合计(微元)".to_string(),
                self.credited_micro.to_string(),
            ),
            (
                "渠道密文 / 明文 key".to_string(),
                format!("{} / {}", self.encrypted_keys, self.plain_keys),
            ),
        ];
        for (status, (count, face)) in &self.codes {
            lines.push((
                format!("兑换码 {status}(张 / 面值微元)"),
                format!("{count} / {face}"),
            ));
        }
        lines
    }
}

/// 两份数据的逐表、逐行、逐字段比对;全部一致才返回 Ok。
fn report(what: &str, expected: &Snapshot, actual: &Snapshot) -> Result<(), Fail> {
    println!();
    println!("==== 对账:{what} ====");
    println!("{:<24} {:>9} {:>9}  逐行摘要", "表", "源", "目标");
    let mut all_match = true;
    for table in TABLES {
        let same = expected.digest(table.name) == actual.digest(table.name);
        all_match &= same;
        println!(
            "{:<24} {:>9} {:>9}  {}",
            table.name,
            expected.tables[table.name].len(),
            actual.tables[table.name].len(),
            if same { "一致" } else { "不一致" }
        );
    }
    println!("\n{:<28} {:>18} {:>18}", "关键合计", "源", "目标");
    let facts = invariants(expected)?;
    let actual_facts = invariants(actual)?;
    for ((label, a), (_, b)) in facts.lines().iter().zip(actual_facts.lines()) {
        let same = a == &b;
        all_match &= same;
        println!(
            "{label:<28} {a:>18} {b:>18}{}",
            if same {
                String::new()
            } else {
                "  不一致".to_string()
            }
        );
    }
    if all_match {
        println!("\n对账通过:{} 张表逐行一致。", TABLES.len());
        Ok(())
    } else {
        Err("对账不一致:目标库的数据与源库有差别,请不要切换,先排查"
            .to_string()
            .into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn no_subcommand_is_a_read_only_check() {
        let options = parse_args(args(&[])).unwrap();
        assert_eq!(options.command, Command::Check);
        assert!(!options.replace);
        assert_eq!(
            parse_args(args(&["check"])).unwrap().command,
            Command::Check
        );
    }

    #[test]
    fn snapshot_directories_are_required_exactly_where_they_matter() {
        let export = parse_args(args(&["export", "--out", "snap"])).unwrap();
        assert_eq!(export.command, Command::Export(PathBuf::from("snap")));
        let import = parse_args(args(&["import", "--in=snap", "--replace"])).unwrap();
        assert_eq!(import.command, Command::Import(PathBuf::from("snap")));
        assert!(import.replace);
        let copy = parse_args(args(&["copy", "--out", "snap"])).unwrap();
        assert_eq!(copy.command, Command::Copy(Some(PathBuf::from("snap"))));
        assert_eq!(
            parse_args(args(&["copy"])).unwrap().command,
            Command::Copy(None)
        );

        assert!(parse_args(args(&["export"])).unwrap_err().contains("--out"));
        assert!(parse_args(args(&["import"])).unwrap_err().contains("--in"));
        assert!(parse_args(args(&["check", "--out", "snap"])).is_err());
        assert!(parse_args(args(&["copy", "--out", "a", "--in", "b"])).is_err());
        assert!(
            parse_args(args(&["copy", "--out"]))
                .unwrap_err()
                .contains("缺少值")
        );
        assert!(parse_args(args(&["copy", "--force"])).is_err());
        assert!(
            parse_args(args(&["migrate"]))
                .unwrap_err()
                .contains("未知子命令")
        );
    }

    #[test]
    fn endpoints_can_come_from_the_command_line() {
        let options = parse_args(args(&[
            "copy",
            "--source",
            "ws://a",
            "--target",
            "postgres://b",
            "--schema",
            "s",
            "--replace",
        ]))
        .unwrap();
        assert_eq!(options.source.as_deref(), Some("ws://a"));
        assert_eq!(options.target.as_deref(), Some("postgres://b"));
        assert_eq!(options.schema.as_deref(), Some("s"));
        assert!(options.replace);
    }

    #[test]
    fn record_labels_quote_the_id_verbatim() {
        assert_eq!(
            record_label(&json!("api_key_usage_daily:[api_key:`x`, 'd']")),
            "api_key_usage_daily:[api_key:`x`, 'd']"
        );
        assert_eq!(record_label(&json!(null)), "null");
    }

    #[test]
    fn rows_whose_parent_is_gone_are_left_behind_and_counted() {
        let stamp = Utc::now();
        let mut skipped = BTreeMap::new();
        let oauth = |provider: &str| {
            json!({
                "id": format!("zcode_oauth:[provider:{provider}]"),
                "provider_id": format!("provider:{provider}"),
                "business_token": "t", "refreshed_at": "2026-01-02T03:04:05Z",
            })
        };
        let rows = vec![oauth("01JGONE"), oauth("01JALIVE")];
        let none = BTreeMap::new();
        let unreadable = convert_table(
            spec::table("zcode_oauth"),
            &rows,
            stamp,
            &none,
            &mut skipped,
        )
        .unwrap_err();
        assert!(unreadable.0.contains("还没读到"), "{unreadable:?}");
        assert!(skipped.is_empty(), "父表还没读到不能当成全部悬空");

        let providers = BTreeMap::from([("providers", BTreeSet::from(["01JALIVE".to_string()]))]);
        let (lines, keys) = convert_table(
            spec::table("zcode_oauth"),
            &rows,
            stamp,
            &providers,
            &mut skipped,
        )
        .unwrap();
        assert_eq!(
            lines,
            vec![r#"["01JALIVE","t","2026-01-02T03:04:05Z"]"#.to_string()]
        );
        assert!(keys.is_none(), "zcode_oauth 不是别人的父表");
        assert_eq!(skipped, BTreeMap::from([("zcode_oauth".to_string(), 1)]));

        // 父表:交出自己作为父行的 key 集合
        let user = |id: &str| {
            json!({
                "id": format!("user:{id}"), "username": "u", "password_hash": "h",
                "display_name": "", "role": "user", "is_active": true, "token_version": 0,
                "balance": 0, "created_at": "2026-01-02T03:04:05Z",
                "updated_at": "2026-01-02T03:04:05Z",
            })
        };
        let rows = vec![user("a"), user("b")];
        let (lines, keys) =
            convert_table(spec::table("users"), &rows, stamp, &none, &mut skipped).unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            keys,
            Some(BTreeSet::from(["a".to_string(), "b".to_string()]))
        );
    }

    #[test]
    fn key_totals_split_money_by_sign() {
        let table = spec::table("billing_transactions");
        let row = |id: &str, amount: i64| {
            spec::line(&[
                Val::Text(id.to_string()),
                Val::Text("u1".into()),
                Val::I64(amount),
                Val::I64(0),
                Val::Text("kind".into()),
                Val::Text(String::new()),
                Val::Ts(Utc::now()),
            ])
            .unwrap()
        };
        assert_eq!(table.cols.len(), 7);
        let mut snapshot = Snapshot::empty(Utc::now());
        snapshot.tables.insert(
            "billing_transactions",
            vec![row("a", -30), row("b", 100), row("c", 0)],
        );
        let facts = invariants(&snapshot).unwrap();
        assert_eq!(facts.charged_micro, -30);
        assert_eq!(facts.credited_micro, 100);
        assert!(facts.codes.is_empty());
    }
}
