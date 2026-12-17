//! 渠道拓扑快照缓存(roadmap 阶段 3,决策 4:拓扑走缓存、事实走 DB)。
//!
//! * **快照内容**:全部启用渠道的 [`Provider`] 行(**api_key 保持库内
//!   密文**,选中后由 selector 解一次)+ 预解析的 models / model_mapping
//!   (建快照时一次,选路路径零重复 JSON parse、零逐行解密)。
//! * **失效检测**(每次取用,一条聚合点查):
//!   1. `aikun_admin::admin_providers::topology_epoch`——管理端写路径
//!      成功后递增的进程内世代,覆盖**不改 updated_at 的写**(健康状态
//!      UPDATE)与同秒内连续 PATCH(updated_at 秒级粒度撞车);
//!   2. `aikun_store::CacheTokens::channel_topology_token`——存储层表
//!      令牌(行数/最大 rowid/最大 updated_at 聚合),覆盖绕过管理端
//!      API 的直写(测试夹具、运维脚本)。
//!
//!   两者任一变化 ⇒ 回源全量重建。
//! * **事实仍落库**(roadmap:计费、EMA 指标、亲和):每请求的 EMA 写、
//!   自动禁用照旧走 DB;快照用**同一公式**镜像 EMA 并同步禁用态
//!   (`mirror_request_result` / `mirror_failure` / `deactivate`),
//!   保证选路评分的实时性与重构前一致(逐值对拍见 selector 测试)。
//!   重建时以 DB 为准,镜像漂移自愈。
//!
//! 已知残余缺口(有意接受,记 plan notes):绕过管理端 API、且既不改变
//! 行数/rowid、也不触及 updated_at 的**同秒内第二次**直写 UPDATE 可能
//! 不触发重建(首笔会被 token 捕获;管理端路径无此洞——有世代计数)。

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

use aikun_channels::Provider;
use tracing::warn;

use aikun_store::CacheToken;

/// 快照内的一条渠道:Provider 原始行(api_key 为库内形态)+ 预解析的
/// 模型清单与映射 key(解析口径与 `provider_supports_model` 一致:
/// 解析失败 ⇒ 空 ⇒ 不支持任何模型)。
pub(crate) struct ChannelEntry {
    pub provider: Provider,
    /// models 列(JSON array)解析结果。
    pub models: Vec<String>,
    /// model_mapping 的**非空** key(空前缀不匹配任何模型,同旧口径)。
    pub mapping_keys: Vec<String>,
    /// `models` / `mapping_keys` 的小写形态(与上两个数组同下标):模型名
    /// 忽略大小写匹配用。建快照时算一次,选路路径只做字符串比较。
    models_lower: Vec<String>,
    mapping_keys_lower: Vec<String>,
}

impl ChannelEntry {
    fn new(provider: Provider) -> Self {
        let models = serde_json::from_str::<Vec<String>>(&provider.models).unwrap_or_default();
        let mapping_keys = serde_json::from_str::<std::collections::HashMap<String, String>>(
            &provider.model_mapping,
        )
        .map(|m| {
            m.keys()
                .filter(|k| !k.is_empty())
                .cloned()
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
        let models_lower = models.iter().map(|m| m.to_lowercase()).collect();
        let mapping_keys_lower = mapping_keys.iter().map(|k| k.to_lowercase()).collect();
        Self {
            provider,
            models,
            mapping_keys,
            models_lower,
            mapping_keys_lower,
        }
    }

    /// 与旧 `provider_supports_model` 同口径:精确模型名,或任一非空
    /// 映射 key 的前缀命中。**忽略大小写**:精确比较未命中时再按小写
    /// 等价比一次(渠道清单写 `MiniMax-M3`,用户请求 `minimax-m3` 也算
    /// 该渠道支持;发往上游的写法另由管线按清单改写)。
    pub(crate) fn supports_model(&self, model: &str) -> bool {
        // 绝大多数请求精确命中:零分配的快路径。
        if self.models.iter().any(|m| m == model)
            || self
                .mapping_keys
                .iter()
                .any(|k| model.starts_with(k.as_str()))
        {
            return true;
        }
        let lower = model.to_lowercase();
        self.models_lower.contains(&lower)
            || self
                .mapping_keys_lower
                .iter()
                .any(|k| lower.starts_with(k.as_str()))
    }
}

/// 一份拓扑快照:条目集可被 EMA 镜像 / 禁用态同步原地修改,快照本体经
/// `Arc` 共享给并发的选路请求。
pub struct TopologySnapshot {
    entries: RwLock<Vec<ChannelEntry>>,
    /// 小写模型名 → 渠道清单 / 映射 key 里的原始写法(去重):管线入口把
    /// 请求的模型名解析成网关已知写法用。建快照时算一次;条目被禁用
    /// 移除后这里可能多留几个名字,只影响写法解析、不影响选路。
    model_index: HashMap<String, Vec<String>>,
}

/// 建模型名索引:遍历全部条目的清单与映射 key。
fn index_models(entries: &[ChannelEntry]) -> HashMap<String, Vec<String>> {
    let mut index: HashMap<String, Vec<String>> = HashMap::new();
    for e in entries {
        for name in e.models.iter().chain(e.mapping_keys.iter()) {
            let spellings = index.entry(name.to_lowercase()).or_default();
            if !spellings.iter().any(|s| s == name) {
                spellings.push(name.clone());
            }
        }
    }
    index
}

impl TopologySnapshot {
    fn from_providers(providers: Vec<Provider>) -> Self {
        let entries: Vec<ChannelEntry> = providers.into_iter().map(ChannelEntry::new).collect();
        let model_index = index_models(&entries);
        Self {
            entries: RwLock::new(entries),
            model_index,
        }
    }

    fn empty() -> Self {
        Self {
            entries: RwLock::new(Vec::new()),
            model_index: HashMap::new(),
        }
    }

    /// 请求的模型名在网关已知模型(启用渠道的清单与映射 key)里的写法:
    /// * 入参本身就是已知写法 → 原样(`Some(入参)`);
    /// * 只有一种写法与它忽略大小写相同 → 那种写法;
    /// * 多种写法只差大小写(渠道之间写法不一致,交不出唯一的规范形)或
    ///   网关不认识这个名字 → `None`,调用方保留原请求名。
    pub fn canonical_model(&self, requested: &str) -> Option<String> {
        let known = self.model_index.get(&requested.to_lowercase())?;
        if known.iter().any(|n| n == requested) {
            return Some(requested.to_string());
        }
        match known.len() {
            1 => Some(known[0].clone()),
            _ => None,
        }
    }

    pub(crate) fn entries(&self) -> RwLockReadGuard<'_, Vec<ChannelEntry>> {
        self.entries.read().unwrap_or_else(|e| e.into_inner())
    }

    fn entries_mut(&self) -> RwLockWriteGuard<'_, Vec<ChannelEntry>> {
        self.entries.write().unwrap_or_else(|e| e.into_inner())
    }

    /// 单渠道尝试超时上界(pipe 编排用;与旧
    /// `SELECT MAX(timeout_secs) FROM providers WHERE is_active=1` 同值)。
    pub fn max_timeout_secs(&self) -> i64 {
        self.entries()
            .iter()
            .map(|e| i64::from(e.provider.timeout_secs))
            .max()
            .unwrap_or(0)
    }

    /// 启用且非 unhealthy 渠道可服务的全部模型名(去重排序;含
    /// model_mapping 的请求侧 key)。**对外统一小写**并忽略大小写去重:
    /// 各渠道写法不一致时,对外只暴露一个稳定的小写模型名。库内仍保留
    /// 渠道原始写法用于向上游转发。
    pub fn available_models(&self) -> Vec<String> {
        let mut models: Vec<String> = Vec::new();
        for e in self.entries().iter() {
            if e.provider.health_status == "unhealthy" {
                continue;
            }
            for m in e.models.iter().chain(e.mapping_keys.iter()) {
                let lower = m.to_lowercase();
                if !models.contains(&lower) {
                    models.push(lower);
                }
            }
        }
        models.sort();
        models
    }

    // ---- 事实镜像(与 selector 的 SQL 同公式,口径见各调用点) ----

    /// 请求结果 EMA 镜像(`record_request_result` 的 UPDATE 同公式):
    /// `latency = latency==0 ? l : latency*0.9 + l*0.1`;
    /// `error_rate = success ? *0.95 : *0.95+0.05`。
    pub(crate) fn mirror_request_result(&self, provider_id: &str, latency_ms: f64, success: bool) {
        self.with_provider_mut(provider_id, |p| {
            if p.latency_ms == 0.0 {
                p.latency_ms = latency_ms;
            } else {
                p.latency_ms = p.latency_ms * 0.9 + latency_ms * 0.1;
            }
            p.error_rate = if success {
                p.error_rate * 0.95
            } else {
                p.error_rate * 0.95 + 0.05
            };
        });
    }

    /// 失败尝试的 EMA 镜像(`record_failure` 的 UPDATE 同公式):
    /// `is_upstream_failure` 推高 error_rate(`*0.95 + 0.05`),否则按
    /// 成功方向衰减(`*0.95`)。
    pub(crate) fn mirror_failure(
        &self,
        provider_id: &str,
        latency_ms: f64,
        is_upstream_failure: bool,
    ) {
        self.with_provider_mut(provider_id, |p| {
            if p.latency_ms == 0.0 {
                p.latency_ms = latency_ms;
            } else {
                p.latency_ms = p.latency_ms * 0.9 + latency_ms * 0.1;
            }
            p.error_rate = if is_upstream_failure {
                p.error_rate * 0.95 + 0.05
            } else {
                p.error_rate * 0.95
            };
        });
    }

    /// 自动禁用 / 管理端禁用:从快照移除(is_active=0 等价;DB 写照旧,
    /// 该写会更新 updated_at,下次令牌比对也会触发重建——双保险)。
    pub(crate) fn deactivate(&self, provider_id: &str) {
        self.entries_mut().retain(|e| e.provider.id != provider_id);
    }

    /// 后台健康检查回写健康态(不进 EMA;与 health.rs 的 UPDATE 同列)。
    pub(crate) fn set_health(&self, provider_id: &str, status: &str) {
        self.with_provider_mut(provider_id, |p| p.health_status = status.to_string());
    }

    /// 冷却状态镜像(与 selector 的落库同字段):限流/额度不足后下一请求
    /// 立即跳过。None 表示清除冷却。
    /// 当前快照里某渠道的副本(流式排队收尾等拿不到 Provider 引用的
    /// 路径用;过期快照最多影响冷却时长覆盖值,无正确性影响)。
    pub(crate) fn provider(&self, provider_id: &str) -> Option<Provider> {
        self.entries()
            .iter()
            .find(|e| e.provider.id == provider_id)
            .map(|e| e.provider.clone())
    }

    pub(crate) fn set_cooldown(
        &self,
        provider_id: &str,
        until: Option<String>,
        kind: &str,
        reason: &str,
        failures: Option<i32>,
    ) {
        self.with_provider_mut(provider_id, |p| {
            p.cooldown_until = until;
            p.cooldown_kind = kind.to_string();
            p.cooldown_reason = reason.to_string();
            if let Some(n) = failures {
                p.cooldown_failures = n;
            }
        });
    }

    /// 成功请求清零连续冷却失败次数(库内 `record_attempt` 同口径)。
    pub(crate) fn reset_cooldown_failures(&self, provider_id: &str) {
        self.with_provider_mut(provider_id, |p| p.cooldown_failures = 0);
    }

    /// 在写锁内定位并修改单条渠道(条目 Vec 独占持有,闭包内可变借用)。
    fn with_provider_mut(&self, provider_id: &str, f: impl FnOnce(&mut Provider)) {
        let mut entries = self.entries_mut();
        if let Some(e) = entries.iter_mut().find(|e| e.provider.id == provider_id) {
            f(&mut e.provider);
        }
    }
}

struct RegistryState {
    /// 快照属主(池实例序号):不同库不得共享缓存命中。
    owner: u64,
    epoch: u64,
    token: Option<CacheToken>,
    snap: Arc<TopologySnapshot>,
}

/// 进程内渠道拓扑注册表(单例;装配不经过 main.rs,首次取用时惰性就位)。
pub struct ChannelRegistry {
    state: RwLock<RegistryState>,
}

static REGISTRY: OnceLock<ChannelRegistry> = OnceLock::new();

/// 进程唯一注册表。
pub fn shared() -> &'static ChannelRegistry {
    REGISTRY.get_or_init(|| ChannelRegistry {
        state: RwLock::new(RegistryState {
            owner: 0,
            epoch: 0,
            token: None,
            snap: Arc::new(TopologySnapshot::empty()),
        }),
    })
}

impl ChannelRegistry {
    /// 取当前快照:世代/表令牌任一变化先回源重建。重建失败时返回旧快照
    /// (可能为空——等价于旧实现"DB 读失败 ⇒ 选路 None ⇒ 503")并留痕,
    /// 不缓存失败的令牌(下一请求重试)。
    ///
    /// 令牌点查与全量拉取都是 async 数据库查询,不需要 blocking 线程。
    pub async fn current(&self, store: &crate::store::AppStore) -> Arc<TopologySnapshot> {
        let epoch = aikun_admin::admin_providers::topology_epoch();
        let token = match store.channels.topology_token().await {
            Ok(t) => Some(t),
            Err(e) => {
                warn!("channel topology token probe failed: {e}");
                None
            }
        };
        if let Some(snap) = self.matching(store.id, epoch, token.as_ref()) {
            return snap;
        }
        let loaded = store.channels.active_channels().await;
        let mut st = self.lock_write();
        // 双检查:竞态下另一任务可能已完成同一 (store, epoch, token) 的重建。
        if let Some(snap) = state_matches(&st, store.id, epoch, token.as_ref()) {
            return snap;
        }
        match loaded {
            Ok(providers) => {
                st.owner = store.id;
                st.epoch = epoch;
                st.token = token;
                st.snap = Arc::new(TopologySnapshot::from_providers(providers));
            }
            Err(e) => {
                warn!("channel topology snapshot rebuild failed: {e}");
                // 不更新缓存世代/令牌:下一请求重试重建。
            }
        }
        Arc::clone(&st.snap)
    }

    /// 已缓存快照(不做失效检测):EMA 镜像 / 禁用态同步用——对陈旧快照
    /// 的镜像无害(重建以 DB 为准),省掉热路径写侧的额外点查。
    pub(crate) fn cached(&self) -> Arc<TopologySnapshot> {
        Arc::clone(&self.lock_read().snap)
    }

    fn matching(
        &self,
        owner: u64,
        epoch: u64,
        token: Option<&CacheToken>,
    ) -> Option<Arc<TopologySnapshot>> {
        state_matches(&self.lock_read(), owner, epoch, token)
    }

    fn lock_read(&self) -> RwLockReadGuard<'_, RegistryState> {
        self.state.read().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_write(&self) -> RwLockWriteGuard<'_, RegistryState> {
        self.state.write().unwrap_or_else(|e| e.into_inner())
    }
}

fn state_matches(
    st: &RegistryState,
    owner: u64,
    epoch: u64,
    token: Option<&CacheToken>,
) -> Option<Arc<TopologySnapshot>> {
    // owner(存储实例序号)参与比对:不同库(单测的多实例)即使
    // 表令牌字符串相同也不是同一份快照。
    (st.owner == owner && st.epoch == epoch && st.token.as_ref() == token && token.is_some())
        .then(|| Arc::clone(&st.snap))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 快照条目的模型支持口径:与旧 provider_supports_model 逐值一致。
    #[test]
    fn entry_supports_model_matches_legacy_semantics() {
        let p = |models: &str, mapping: &str| {
            ChannelEntry::new(Provider {
                credit_balance: None,
                cooldown_until: None,
                cooldown_kind: String::new(),
                cooldown_reason: String::new(),
                cooldown_failures: 0,
                rate_limit_cooldown_secs: 0,
                quota_cooldown_secs: 0,
                daily_token_budget: 0,
                monthly_token_budget: 0,
                id: "p".into(),
                name: "p".into(),
                provider_type: "openai".into(),
                openai_base_url: "http://x".into(),
                anthropic_base_url: String::new(),
                api_key: "k".into(),
                key_decrypt_failed: false,
                models: models.into(),
                priority: 0,
                weight: 1.0,
                is_active: true,
                health_status: "healthy".into(),
                latency_ms: 0.0,
                error_rate: 0.0,
                last_health_check: None,
                max_retries: 3,
                timeout_secs: 120,
                created_at: String::new(),
                updated_at: String::new(),
                proxy_url: String::new(),
                model_mapping: mapping.into(),
                consecutive_failures: 0,
                disabled_reason: String::new(),
                protocols: "[\"openai\"]".into(),
                default_protocol: "openai".into(),
                note: String::new(),
                website_url: String::new(),
                channel_kind: String::new(),
                balance_url: String::new(),
            })
        };

        let e = p(r#"["gpt-4","claude-3"]"#, "");
        assert!(e.supports_model("gpt-4"));
        assert!(!e.supports_model("gpt-4o"));
        // 映射 key 前缀命中
        let e = p("[]", r#"{"claude-": "gpt-4"}"#);
        assert!(e.supports_model("claude-3-opus"));
        assert!(!e.supports_model("gpt-4"));
        // 空映射 key 不匹配任何模型
        let e = p("[]", r#"{"": "gpt-4"}"#);
        assert!(!e.supports_model("anything"));
        // 坏 JSON ⇒ 不支持
        let e = p("not json", "also not json");
        assert!(!e.supports_model("gpt-4"));
    }

    /// 模型名忽略大小写:清单写 `MiniMax-M3`,请求 `minimax-m3` 也算支持;
    /// 映射 key 的前缀命中同样忽略大小写。发往上游的写法另由管线的
    /// `apply_model_mapping` 按被选中渠道的清单改写。
    #[test]
    fn entry_supports_model_ignores_case() {
        let p = |models: &str, mapping: &str| {
            ChannelEntry::new(Provider {
                credit_balance: None,
                cooldown_until: None,
                cooldown_kind: String::new(),
                cooldown_reason: String::new(),
                cooldown_failures: 0,
                rate_limit_cooldown_secs: 0,
                quota_cooldown_secs: 0,
                daily_token_budget: 0,
                monthly_token_budget: 0,
                id: "p".into(),
                name: "p".into(),
                provider_type: "openai".into(),
                openai_base_url: "http://x".into(),
                anthropic_base_url: String::new(),
                api_key: "k".into(),
                key_decrypt_failed: false,
                models: models.into(),
                priority: 0,
                weight: 1.0,
                is_active: true,
                health_status: "healthy".into(),
                latency_ms: 0.0,
                error_rate: 0.0,
                last_health_check: None,
                max_retries: 3,
                timeout_secs: 120,
                created_at: String::new(),
                updated_at: String::new(),
                proxy_url: String::new(),
                model_mapping: mapping.into(),
                consecutive_failures: 0,
                disabled_reason: String::new(),
                protocols: "[\"openai\"]".into(),
                default_protocol: "openai".into(),
                note: String::new(),
                website_url: String::new(),
                channel_kind: String::new(),
                balance_url: String::new(),
            })
        };
        let e = p(r#"["MiniMax-M3","GLM-5.3"]"#, r#"{"Claude-": "x"}"#);
        assert!(e.supports_model("minimax-m3"));
        assert!(e.supports_model("MINIMAX-M3"));
        assert!(e.supports_model("glm-5.3"));
        assert!(e.supports_model("claude-3-opus"));
        assert!(!e.supports_model("minimax-m3-flash"));
        assert!(!e.supports_model("gpt-5.3"));
    }

    /// 快照级规范写法:全网关只有一种写法时解析成它;写法不一致或未知
    /// 模型不解析(调用方保留原请求名)。
    #[test]
    fn canonical_model_resolves_case_variants() {
        let provider = |id: &str, models: &str, mapping: &str| Provider {
            credit_balance: None,
            cooldown_until: None,
            cooldown_kind: String::new(),
            cooldown_reason: String::new(),
            cooldown_failures: 0,
            rate_limit_cooldown_secs: 0,
            quota_cooldown_secs: 0,
            daily_token_budget: 0,
            monthly_token_budget: 0,
            id: id.into(),
            name: id.into(),
            provider_type: "openai".into(),
            openai_base_url: "http://x".into(),
            anthropic_base_url: String::new(),
            api_key: "k".into(),
            key_decrypt_failed: false,
            models: models.into(),
            priority: 0,
            weight: 1.0,
            is_active: true,
            health_status: "healthy".into(),
            latency_ms: 0.0,
            error_rate: 0.0,
            last_health_check: None,
            max_retries: 3,
            timeout_secs: 120,
            created_at: String::new(),
            updated_at: String::new(),
            proxy_url: String::new(),
            model_mapping: mapping.into(),
            consecutive_failures: 0,
            disabled_reason: String::new(),
            protocols: "[\"openai\"]".into(),
            default_protocol: "openai".into(),
            note: String::new(),
            website_url: String::new(),
            channel_kind: String::new(),
            balance_url: String::new(),
        };
        let snap = TopologySnapshot::from_providers(vec![provider(
            "a",
            r#"["MiniMax-M3"]"#,
            r#"{"gpt-": "up"}"#,
        )]);
        // 已知写法原样;大小写变体解析成清单 / 映射 key 的写法
        assert_eq!(
            snap.canonical_model("MiniMax-M3").as_deref(),
            Some("MiniMax-M3")
        );
        assert_eq!(
            snap.canonical_model("minimax-m3").as_deref(),
            Some("MiniMax-M3")
        );
        assert_eq!(
            snap.canonical_model("MINIMAX-M3").as_deref(),
            Some("MiniMax-M3")
        );
        assert_eq!(snap.canonical_model("GPT-").as_deref(), Some("gpt-"));
        // 只靠前缀命中的名字与未知模型:不解析
        assert_eq!(snap.canonical_model("gpt-4o"), None);
        assert_eq!(snap.canonical_model("unknown-model"), None);

        // 两个渠道写法只差大小写:各自的写法原样,第三种写法交不出唯一规范形
        let snap = TopologySnapshot::from_providers(vec![
            provider("a", r#"["MiniMax-M3"]"#, ""),
            provider("b", r#"["minimax-m3"]"#, ""),
        ]);
        assert_eq!(
            snap.canonical_model("MiniMax-M3").as_deref(),
            Some("MiniMax-M3")
        );
        assert_eq!(
            snap.canonical_model("minimax-m3").as_deref(),
            Some("minimax-m3")
        );
        assert_eq!(snap.canonical_model("MINIMAX-M3"), None);
    }

    /// EMA 镜像公式与 SQL 逐值对拍(公式拷贝自 selector 的 UPDATE 语句)。
    #[test]
    fn mirror_ema_matches_sql_formula() {
        let snap = TopologySnapshot::from_providers(vec![Provider {
            credit_balance: None,
            cooldown_until: None,
            cooldown_kind: String::new(),
            cooldown_reason: String::new(),
            cooldown_failures: 0,
            rate_limit_cooldown_secs: 0,
            quota_cooldown_secs: 0,
            daily_token_budget: 0,
            monthly_token_budget: 0,
            id: "p".into(),
            name: "p".into(),
            provider_type: "openai".into(),
            openai_base_url: "http://x".into(),
            anthropic_base_url: String::new(),
            api_key: "k".into(),
            key_decrypt_failed: false,
            models: "[]".into(),
            priority: 0,
            weight: 1.0,
            is_active: true,
            health_status: "healthy".into(),
            latency_ms: 0.0,
            error_rate: 0.0,
            last_health_check: None,
            max_retries: 3,
            timeout_secs: 120,
            created_at: String::new(),
            updated_at: String::new(),
            proxy_url: String::new(),
            model_mapping: String::new(),
            consecutive_failures: 0,
            disabled_reason: String::new(),
            protocols: "[\"openai\"]".into(),
            default_protocol: "openai".into(),
            note: String::new(),
            website_url: String::new(),
            channel_kind: String::new(),
            balance_url: String::new(),
        }]);

        // latency=0 ⇒ 直接取新值(SQL CASE 首支);成功衰减 error_rate
        snap.mirror_request_result("p", 100.0, true);
        assert_eq!(snap.entries()[0].provider.latency_ms, 100.0);
        assert_eq!(snap.entries()[0].provider.error_rate, 0.0);

        // 第二次:100*0.9 + 200*0.1 = 110
        snap.mirror_request_result("p", 200.0, true);
        assert!((snap.entries()[0].provider.latency_ms - 110.0).abs() < 1e-9);

        // 失败(上游 5xx):error_rate = 0*0.95+0.05
        snap.mirror_failure("p", 0.0, true);
        assert!((snap.entries()[0].provider.error_rate - 0.05).abs() < 1e-9);
        // 客户端 4xx:按成功方向衰减 0.05*0.95 = 0.0475
        snap.mirror_failure("p", 0.0, false);
        assert!((snap.entries()[0].provider.error_rate - 0.0475).abs() < 1e-9);

        // 未知渠道 no-op
        snap.mirror_request_result("other", 1.0, true);
        snap.deactivate("other");
        assert_eq!(snap.entries().len(), 1);

        // 禁用移除;健康态更新在位
        snap.set_health("p", "degraded");
        assert_eq!(snap.entries()[0].provider.health_status, "degraded");
        snap.deactivate("p");
        assert!(snap.entries().is_empty());
    }

    #[test]
    fn max_timeout_and_available_models_from_snapshot() {
        let mk = |id: &str, models: &str, health: &str, timeout: i32| {
            ChannelEntry::new(Provider {
                credit_balance: None,
                cooldown_until: None,
                cooldown_kind: String::new(),
                cooldown_reason: String::new(),
                cooldown_failures: 0,
                rate_limit_cooldown_secs: 0,
                quota_cooldown_secs: 0,
                daily_token_budget: 0,
                monthly_token_budget: 0,
                id: id.into(),
                name: id.into(),
                provider_type: "openai".into(),
                openai_base_url: "http://x".into(),
                anthropic_base_url: String::new(),
                api_key: "k".into(),
                key_decrypt_failed: false,
                models: models.into(),
                priority: 0,
                weight: 1.0,
                is_active: true,
                health_status: health.into(),
                latency_ms: 0.0,
                error_rate: 0.0,
                last_health_check: None,
                max_retries: 3,
                timeout_secs: timeout,
                created_at: String::new(),
                updated_at: String::new(),
                proxy_url: String::new(),
                model_mapping: r#"{"emb-": "up"}"#.into(),
                consecutive_failures: 0,
                disabled_reason: String::new(),
                protocols: "[\"openai\"]".into(),
                default_protocol: "openai".into(),
                note: String::new(),
                website_url: String::new(),
                channel_kind: String::new(),
                balance_url: String::new(),
            })
        };
        let entries = vec![
            mk("a", "[\"gpt-4\"]", "healthy", 60),
            mk("b", "[\"gpt-4\",\"claude-3\"]", "unhealthy", 300),
        ];
        let model_index = index_models(&entries);
        let snap = TopologySnapshot {
            entries: RwLock::new(entries),
            model_index,
        };
        assert_eq!(snap.max_timeout_secs(), 300);
        // unhealthy 渠道不计入;映射 key 并入
        assert_eq!(snap.available_models(), vec!["emb-", "gpt-4"]);
    }

    /// 对外模型列表统一小写并按小写去重;渠道写法原样保留在条目里
    /// (发往上游的写法仍按渠道清单);冷却状态镜像后选路可见。
    #[test]
    fn available_models_are_lowercase_and_deduplicated() {
        let p = |id: &str, models: &str| Provider {
            credit_balance: None,
            cooldown_until: None,
            cooldown_kind: String::new(),
            cooldown_reason: String::new(),
            cooldown_failures: 0,
            rate_limit_cooldown_secs: 0,
            quota_cooldown_secs: 0,
            daily_token_budget: 0,
            monthly_token_budget: 0,
            id: id.into(),
            name: id.into(),
            provider_type: "openai".into(),
            openai_base_url: "http://x".into(),
            anthropic_base_url: String::new(),
            api_key: "k".into(),
            key_decrypt_failed: false,
            models: models.into(),
            priority: 0,
            weight: 1.0,
            is_active: true,
            health_status: "healthy".into(),
            latency_ms: 0.0,
            error_rate: 0.0,
            last_health_check: None,
            max_retries: 3,
            timeout_secs: 60,
            created_at: String::new(),
            updated_at: String::new(),
            proxy_url: String::new(),
            model_mapping: String::new(),
            consecutive_failures: 0,
            disabled_reason: String::new(),
            protocols: "[\"openai\"]".into(),
            default_protocol: "openai".into(),
            note: String::new(),
            website_url: String::new(),
            channel_kind: String::new(),
            balance_url: String::new(),
        };
        let snap = TopologySnapshot::from_providers(vec![
            p("a", r#"["MiniMax-M3","gpt-4o"]"#),
            p("b", r#"["minimax-m3","Claude-3"]"#),
        ]);
        assert_eq!(
            snap.available_models(),
            vec!["claude-3", "gpt-4o", "minimax-m3"]
        );
        // 条目里的清单仍是渠道自己的写法
        let entries = snap.entries();
        assert_eq!(entries[0].models, vec!["MiniMax-M3", "gpt-4o"]);
        assert_eq!(entries[1].models, vec!["minimax-m3", "Claude-3"]);
        drop(entries);

        // 冷却镜像:set 后条目带截止时间与原因;清除后恢复
        let until = (chrono::Utc::now() + chrono::Duration::seconds(60)).to_rfc3339();
        snap.set_cooldown("a", Some(until.clone()), "rate_limit", "上游 429", Some(3));
        let entries = snap.entries();
        assert_eq!(
            entries[0].provider.cooldown_until.as_deref(),
            Some(until.as_str())
        );
        assert_eq!(entries[0].provider.cooldown_kind, "rate_limit");
        assert_eq!(entries[0].provider.cooldown_reason, "上游 429");
        assert!(crate::channel::cooldown::is_active(&entries[0].provider));
        drop(entries);
        snap.set_cooldown("a", None, "", "", None);
        let entries = snap.entries();
        assert!(entries[0].provider.cooldown_until.is_none());
        assert!(!crate::channel::cooldown::is_active(&entries[0].provider));
    }
}
