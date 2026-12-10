//! 测试夹具:每个用例一个独立的 PostgreSQL schema。
//!
//! `AIKUN_TEST_DATABASE_URL` 指向专门用于测试的库。仓储层自己的用例用
//! [`TestDb::new`];要拉起二进制的 e2e 用 [`TestSchema::create`] 再把
//! [`TestSchema::name`] 与 [`TestSchema::url`] 交给被测进程。夹具析构时
//! schema 被删掉;进程被强杀留下的 schema,下次跑测试时按存在时长清理。
//! 不要把正在使用的业务库填进 `AIKUN_TEST_DATABASE_URL`。

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};

use super::{PgPool, quote_ident};
use crate::StoreError;

const REGISTRY_DDL: &str = "
    CREATE TABLE IF NOT EXISTS public.aikun_test_schemas (
        schema     text        PRIMARY KEY,
        created_at timestamptz NOT NULL DEFAULT now()
    );
";
/// 建注册表的咨询锁:并发的 `CREATE TABLE IF NOT EXISTS` 会撞 pg_type 的唯一索引
const REGISTRY_LOCK: i32 = 4_242;

async fn ensure_registry(admin: &PgPool) -> Result<(), StoreError> {
    let mut client = admin.client().await?;
    let tx = client.transaction().await?;
    tx.execute(
        "SELECT pg_advisory_xact_lock($1)",
        &[&i64::from(REGISTRY_LOCK)],
    )
    .await?;
    tx.batch_execute(REGISTRY_DDL).await?;
    tx.commit().await?;
    Ok(())
}
/// 一轮测试跑不了这么久;留了这么久的 schema 一定是被强杀的进程漏下的
const STALE_AFTER: &str = "interval '6 hours'";
/// 单个用例的连接池上限。全量用例并行,加起来要留在服务端 max_connections 以内
const SCHEMA_POOL_SIZE: usize = 4;

/// 测试库的连接地址。缺变量时给出设置方法(不回显任何地址值)。
pub fn test_database_url() -> String {
    std::env::var("AIKUN_TEST_DATABASE_URL").unwrap_or_else(|_| {
        panic!(
            "测试需要 PostgreSQL。设置 AIKUN_TEST_DATABASE_URL=postgres://用户:口令@主机:5432/测试库名 。每个用例使用独立 schema。"
        )
    })
}

fn fresh_schema_name(label: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let slug: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(24)
        .collect();
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("t{}{slug}{n}", std::process::id())
}

async fn admin_pool(url: &str) -> PgPool {
    PgPool::connect(url, "public", 2)
        .await
        .unwrap_or_else(|e| panic!("连接测试数据库失败(检查 AIKUN_TEST_DATABASE_URL): {e}"))
}

async fn drop_schemas(admin: &PgPool, names: &[String]) -> Result<(), StoreError> {
    if names.is_empty() {
        return Ok(());
    }
    {
        let mut client = admin.client().await?;
        let tx = client.transaction().await?;
        for name in names {
            tx.batch_execute(&format!(
                "DROP SCHEMA IF EXISTS {} CASCADE",
                quote_ident(name)
            ))
            .await?;
        }
        tx.commit().await?;
    }
    // 注册表的登记也删掉;表还没建成(极端情况)时不算失败,schema 已经没了
    if ensure_registry(admin).await.is_err() {
        return Ok(());
    }
    let client = admin.client().await?;
    for name in names {
        client
            .execute(
                "DELETE FROM public.aikun_test_schemas WHERE schema = $1",
                &[name],
            )
            .await?;
    }
    Ok(())
}

async fn sweep_stale_once(admin: &PgPool) {
    static SWEPT: AtomicBool = AtomicBool::new(false);
    if SWEPT.swap(true, Ordering::SeqCst) {
        return;
    }
    let swept = async {
        ensure_registry(admin).await?;
        let rows = admin
            .client()
            .await?
            .query(
                &format!(
                    "SELECT schema FROM public.aikun_test_schemas WHERE created_at < now() - {STALE_AFTER}"
                ),
                &[],
            )
            .await?;
        let names = rows
            .iter()
            .map(|row| row.try_get::<_, String>(0))
            .collect::<Result<Vec<String>, _>>()?;
        drop_schemas(admin, &names).await?;
        Ok::<usize, StoreError>(names.len())
    }
    .await;
    match swept {
        Ok(0) => {}
        Ok(n) => eprintln!("aikun 测试夹具:清理了 {n} 个残留的测试 schema"),
        Err(e) => eprintln!("aikun 测试夹具:清理残留测试 schema 失败: {e}"),
    }
}

/// 只负责生命周期的一个测试 schema:建好后交给被测进程,析构时删除。
pub struct TestSchema {
    name: String,
    url: String,
}

impl TestSchema {
    /// 在测试库里新建一个空 schema。名称形如 `t<pid><label><序号>`。
    pub async fn create(label: &str) -> Self {
        let url = test_database_url();
        let admin = admin_pool(&url).await;
        let this = Self {
            name: fresh_schema_name(label),
            url,
        };
        sweep_stale_once(&admin).await;
        let created = async {
            ensure_registry(&admin).await?;
            let client = admin.client().await?;
            client
                .batch_execute(&format!("CREATE SCHEMA {}", quote_ident(&this.name)))
                .await?;
            client
                .execute(
                    "INSERT INTO public.aikun_test_schemas (schema) VALUES ($1)",
                    &[&this.name],
                )
                .await?;
            Ok::<(), StoreError>(())
        }
        .await;
        created.unwrap_or_else(|e| panic!("建测试 schema 失败: {e}"));
        this
    }

    /// schema 名(`AIKUN_DB_SCHEMA`)。
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 测试库的连接地址,原样来自 `AIKUN_TEST_DATABASE_URL`。
    pub fn url(&self) -> &str {
        &self.url
    }
}

impl Drop for TestSchema {
    fn drop(&mut self) {
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        if cleaner()
            .send(DropJob {
                schema: self.name.clone(),
                done: done_tx,
            })
            .is_ok()
        {
            // 等清理线程删完再返回:测试进程退出时才不会漏 schema
            let _ = done_rx.recv();
        }
    }
}

/// 建好表结构(跑完迁移)的测试库,仓储层的用例直接用 [`TestDb::pool`]。
pub struct TestDb {
    pool: PgPool,
    schema: TestSchema,
}

impl TestDb {
    pub async fn new(label: &str) -> Self {
        let schema = TestSchema::create(label).await;
        let pool = PgPool::connect(schema.url(), schema.name(), SCHEMA_POOL_SIZE)
            .await
            .unwrap_or_else(|e| panic!("连接测试 schema 失败: {e}"));
        pool.ensure_schema()
            .await
            .unwrap_or_else(|e| panic!("迁移测试 schema 失败: {e}"));
        Self { pool, schema }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub fn schema(&self) -> &str {
        self.schema.name()
    }
}

struct DropJob {
    schema: String,
    done: SyncSender<()>,
}

static CLEANER: OnceLock<SyncSender<DropJob>> = OnceLock::new();

fn cleaner() -> &'static SyncSender<DropJob> {
    CLEANER.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<DropJob>(1024);
        std::thread::Builder::new()
            .name("aikun-test-schema-cleaner".into())
            .spawn(move || run_cleaner(rx))
            .expect("spawn schema cleaner");
        tx
    })
}

/// 析构函数可能跑在任何线程(包括异步运行时的工作线程),所以删除动作
/// 交给这条自带运行时的专用线程,调用方只同步等它完成。
fn run_cleaner(jobs: Receiver<DropJob>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("cleaner runtime");
    let url = test_database_url();
    let mut admin: Option<PgPool> = None;
    while let Ok(first) = jobs.recv() {
        let mut names = vec![first.schema];
        let mut done = vec![first.done];
        while let Ok(next) = jobs.try_recv() {
            names.push(next.schema);
            done.push(next.done);
        }
        if admin.is_none() {
            admin = runtime
                .block_on(PgPool::connect(&url, "public", 1))
                .map_err(|e| eprintln!("aikun 测试夹具:清理线程连不上测试数据库: {e}"))
                .ok();
        }
        if let Some(pool) = admin.as_ref()
            && let Err(e) = runtime.block_on(drop_schemas(pool, &names))
        {
            eprintln!(
                "aikun 测试夹具:删除测试 schema 失败: {e} \
                 (等锁超时 = 有用例的连接还攥着未结束的事务)"
            );
            // 这条连接可能已经坏了,下一批换新的
            admin = None;
        }
        for reply in done {
            let _ = reply.send(());
        }
    }
}
