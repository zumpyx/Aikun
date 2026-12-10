//! PostgreSQL 存储装配:连接、迁移、三域能力句柄与首启播种
//! (docs/postgres-migration.md)。从旧库搬数据的工具是独立 crate
//! `aikun-migrate`,本二进制不含任何旧库驱动。

use std::sync::Arc;

use aikun_store::crypto::KeyCipher;
use aikun_store::postgres::PgPool;
use aikun_store::postgres::billing_store::{BillingStore, PgBilling};
use aikun_store::postgres::channels_store::{ChannelStore, PgChannels};
use aikun_store::postgres::identity::{IdentityStore, PgIdentity};

use crate::config::AppConfig;

/// 进程唯一的存储门面:三域能力(身份 / 渠道 / 计费)各持一份
/// `Arc<dyn …>`(连接池 Clone 廉价,内部共享),外加渠道 key 解密器
/// (selector 选中渠道后解一次,快照持有密文)。
pub struct AppStore {
    pub identity: Arc<dyn IdentityStore>,
    pub channels: Arc<dyn ChannelStore>,
    pub billing: Arc<dyn BillingStore>,
    pub cipher: KeyCipher,
    /// 连接池(优雅关闭用;三域能力共享同一池)。
    pub pool: PgPool,
    /// 本实例序号(缓存一致性比对的 owner 维;单实例部署恒定,
    /// 测试多实例时不共享命中)。
    pub id: u64,
    /// 单测用的独立 schema:store 活着它就在,store 释放时一并删除。
    #[cfg(test)]
    pub test_db: Option<aikun_store::postgres::test_support::TestDb>,
}

static STORE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 按配置建立 PostgreSQL 连接池并完成启动期工作:
///
/// 1. `PgPool::connect`:校验地址 → 建池 → 验证第一条连接,
///    **任一步失败即拒绝启动**(不静默回退);
/// 2. `ensure_schema`:缺 schema 先建 → 版本闸门(降级拒绝)→
///    应用未执行的迁移;
/// 3. 价格表为空时播种内置默认价;
/// 4. 无 admin 用户时播种默认 admin(随机密码打印一次);
/// 5. 当日日用量计数器重建(明细是唯一真相,重启归零对齐)。
pub async fn init(config: &AppConfig) -> Result<AppStore, String> {
    let pool = PgPool::connect(&config.database_url, &config.db_schema, config.db_pool_size)
        .await
        .map_err(|e| e.to_string())?;
    pool.ensure_schema()
        .await
        .map_err(|e| format!("PostgreSQL schema 初始化失败: {e}"))?;
    tracing::info!(
        "PostgreSQL 已连接: {} (schema={}, pool={})",
        pool.target(),
        pool.schema(),
        config.db_pool_size
    );

    let identity = Arc::new(PgIdentity::new(pool.clone()));
    let cipher = crate::crypto::cipher_from_config(config);
    let channels = Arc::new(PgChannels::new(pool.clone(), cipher.clone()));
    let billing = Arc::new(PgBilling::new(pool.clone()));

    // 价格表为空时播种内置默认价(空表→非空之间的中断留给下次启动)。
    match billing.seed_default_prices_if_empty().await {
        Ok(n) if n > 0 => tracing::info!("已播种内置默认价格 {n} 条"),
        Ok(_) => {}
        Err(e) => tracing::warn!("默认价格播种失败(下次启动重试): {e}"),
    }

    // 首启种子 admin:无任何 admin 用户时创建(username=admin,随机密码
    // 打印一次)。
    seed_default_admin(&*identity).await;

    // 日用量计数器从明细重建(幂等;重启归零对齐)。
    match billing
        .rebuild_usage_counters(chrono::Utc::now().date_naive())
        .await
    {
        Ok(n) if n > 0 => tracing::debug!("已从明细重建 {n} 把 key 的当日用量计数器"),
        Ok(_) => {}
        Err(e) => tracing::warn!("当日用量计数器重建失败: {e}"),
    }

    Ok(AppStore {
        identity,
        channels,
        billing,
        cipher,
        pool,
        id: STORE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        #[cfg(test)]
        test_db: None,
    })
}

impl AppStore {
    /// 关闭连接池。main 在 HTTP 排空后调用;在途事务照常跑完,连接
    /// 归还后即关闭,之后取连接一律报存储不可用。
    pub fn shutdown(&self) {
        self.pool.close();
        tracing::info!("PostgreSQL 连接池已关闭");
    }
}

/// 库中没有 role='admin' 的用户时播种默认 admin(密码只打印一次)。
async fn seed_default_admin(identity: &dyn IdentityStore) {
    match identity.count_active_admins().await {
        Ok(0) => {}
        Ok(_) => return,
        Err(e) => {
            tracing::warn!("admin 存量检查失败,跳过默认 admin 播种: {e}");
            return;
        }
    }
    let password = crate::auth::generate_random_password();
    let hash = match crate::auth::hash_password(&password) {
        Ok(h) => h,
        Err(e) => {
            // 绝不播种带不可用占位哈希的 admin。
            tracing::error!("默认 admin 密码哈希失败,跳过播种: {e}");
            return;
        }
    };
    match identity
        .create_user(aikun_store::postgres::identity::NewUser {
            id: None,
            username: "admin".to_string(),
            password_hash: hash,
            display_name: "Admin".to_string(),
            role: "admin".to_string(),
        })
        .await
    {
        Ok(_) => {
            tracing::warn!("============================================================");
            tracing::warn!("Default admin created — username: admin  password: {password}");
            tracing::warn!("============================================================");
        }
        Err(e) => tracing::error!("默认 admin 播种失败: {e}"),
    }
}
