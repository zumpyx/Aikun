//! BigModel Coding Plan PAT(项目访问令牌)签发与缓存——官方链路炼化自
//! zai-org/ZCode 开源源码(project-access-token-client.ts,2026-11-21;时效与
//! 401 恢复语义对齐其 docs/model-provider-project-access-token.md):
//!
//! 1. `GET {BM_ORIGIN}/api/biz/customer/getCustomerInfo`
//!    (**裸业务 token**,官方注释明确「customerInfo 要求裸业务 token;
//!    Bearer 格式拒绝会被误判为登录失效」)→ organizations/projects,
//!    个人取「默认组织/默认项目」,否则第一个。
//! 2. `GET /api/biz/v1/organization/{org}/projects/{proj}/api_keys`
//!    (个人域:裸 token)→ 找 name=zcode-api-key 的既有 Key,
//!    没有 → POST 创建(name=zcode-api-key,usageScene=CODING_PLAN)。
//! 3. `POST .../api_keys/{apiKeyId}/access_tokens`(Bearer 业务 token)
//!    body `{clientType:"zcode", clientVersion:3.18.2}` → 短期 PAT。
//!
//! 时效(官方同款):
//! * **本地到期 = 发出签发请求的时刻 + 响应里的 `expiresIn`**(与本机时钟
//!   偏差无关;网络耗时不计入有效期)。
//! * 到期前 120s(再加 0–60s 抖动)换新;没到换新点直接用缓存。
//! * 同一业务 token 的签发**单飞**:并发未命中只签一次。
//! * 换新失败(网络 / 上游临时故障)而旧 PAT 本地还没到期:先用着,5s 后再试。
//! * 上游 401:调用方 [`invalidate`] 丢弃**那一枚**(迟到的 401 不会误删已
//!   换新的代次),再 [`ensure_pat`] 重签。
//!
//! 旧实现是「签发完成后固定缓存 30 分钟」,不看 `expiresIn`,也没有 401 恢复:
//! PAT 实际约 30 分钟一过期,每个周期末尾都有一段上游已不认、网关还在用的
//! 死窗口——2026-12-22 实录:两条 ZCode 渠道同一秒 401 被自动禁用,随后十几秒
//! 内 GLM 请求成片 503「no available provider」,等周期模型实测重签才恢复。
//!
//! PAT 是 **X-Coding-Plan-Api-Key 的官方真值**(off-peak/订阅 chat 的
//! 模型请求鉴权头);业务 token 过期时官方也无 refresh 接口,须重新
//! 在线登录。

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

const DEFAULT_BM_ORIGIN: &str = "https://bigmodel.cn";
const CLIENT_VERSION: &str = "3.18.2";
const KEY_NAME: &str = "zcode-api-key";

/// 到期前这么久就换新(官方 REFRESH_LEAD_MS)。
const REFRESH_LEAD: Duration = Duration::from_secs(120);
/// 换新点的抖动上限(官方 REFRESH_JITTER_MS):不同账号各抖一点,不卡在
/// 同一秒去签发。
const REFRESH_JITTER: Duration = Duration::from_secs(60);
/// 两次签发之间的最小间隔:换新失败后沿用旧 PAT 时,至少隔这么久再试
/// (官方 REFRESH_RETRY_BACKOFF_MS)。
const REISSUE_BACKOFF: Duration = Duration::from_secs(5);
/// 签发响应没给 `expiresIn`(或不可解析)时的假定寿命:实测约 30 分钟。
const DEFAULT_EXPIRES_IN: Duration = Duration::from_secs(30 * 60);
/// 本地寿命的上下限:下限防网络耗时把短令牌直接判死,上限防离谱的数值让
/// 一枚死令牌长期不被换新(真到期了还有 401 重签兜底)。
const MIN_LIFETIME: Duration = Duration::from_secs(60);
const MAX_LIFETIME: Duration = Duration::from_secs(24 * 3600);

/// BigModel 业务域源站([`init`] 注入;空 = 官方)。
static ORIGIN: Mutex<String> = Mutex::new(String::new());

/// 启动时调用(main.rs):注入 BigModel 业务域源站;空 = 官方
/// https://bigmodel.cn。端到端测试用它把签发链指到模拟服务。
pub fn init(origin: String) {
    *lock(&ORIGIN) = origin.trim().trim_end_matches('/').to_string();
}

fn origin() -> String {
    match lock(&ORIGIN).trim() {
        "" => DEFAULT_BM_ORIGIN.to_string(),
        o => o.to_string(),
    }
}

/// 锁中毒(临界区内 panic)不传染:条目本身仍是完整的,接着用。
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 一枚已签发的 PAT 与它的本地时效。
#[derive(Clone)]
struct Entry {
    pat: String,
    /// 本地到期时刻 = 发出签发请求的时刻 + `expiresIn`。
    expires_at: Instant,
    /// 到这个时刻就该换新(到期前 REFRESH_LEAD + 抖动)。
    refresh_at: Instant,
}

impl Entry {
    /// 可以直接用(还没到换新点)。
    fn fresh_at(&self, now: Instant) -> bool {
        now < self.refresh_at && now < self.expires_at
    }

    /// 本地还没到期:换新失败时可以拿它兜底。
    fn valid_at(&self, now: Instant) -> bool {
        now < self.expires_at
    }
}

/// 本地时效:到期时刻与该换新的时刻(都相对发出签发请求的 `started`)。
fn schedule(started: Instant, expires_in: Duration, jitter: Duration) -> (Instant, Instant) {
    let expires_at = started + expires_in.clamp(MIN_LIFETIME, MAX_LIFETIME);
    // 寿命短于提前量时发出去就该换,但不早于最小签发间隔。
    let refresh_at = expires_at
        .checked_sub(REFRESH_LEAD + jitter)
        .unwrap_or(started)
        .max(started + REISSUE_BACKOFF)
        .min(expires_at);
    (expires_at, refresh_at)
}

/// 换新提前量的抖动(0–60s):按业务 token 的指纹取——同一账号每次相同,
/// 不同账号各不相同。
fn jitter_for(key: u64) -> Duration {
    let frac = (key % 256) as f64 / 256.0;
    Duration::from_secs_f64(frac * REFRESH_JITTER.as_secs_f64())
}

fn fp(jwt: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    jwt.hash(&mut h);
    h.finish()
}

/// PAT 缓存 + 签发互斥。每个业务 token 一格;同一业务 token 的签发串行。
#[derive(Default)]
struct PatCache {
    entries: Mutex<HashMap<u64, Entry>>,
    locks: Mutex<HashMap<u64, Arc<tokio::sync::Mutex<()>>>>,
}

impl PatCache {
    fn lock_for(&self, key: u64) -> Arc<tokio::sync::Mutex<()>> {
        lock(&self.locks)
            .entry(key)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn fresh(&self, key: u64, now: Instant) -> Option<String> {
        lock(&self.entries)
            .get(&key)
            .filter(|e| e.fresh_at(now))
            .map(|e| e.pat.clone())
    }

    /// 上游 401 时丢弃**这一枚** PAT(官方「拒绝指纹」语义):缓存里已是
    /// 别的代次就不动——迟到的 401 不能把刚换新的 PAT 清掉。
    fn invalidate(&self, key: u64, rejected: &str) {
        let mut entries = lock(&self.entries);
        if entries.get(&key).is_some_and(|e| e.pat == rejected) {
            entries.remove(&key);
        }
    }

    /// 取一枚可用的 PAT:缓存没到换新点直接给;否则签发(单飞)。
    /// `issue` 是签发链,由调用方注入(生产走 [`issue`],测试记账)。
    async fn ensure<F, Fut>(&self, bm_token: &str, issue: F) -> Result<String, String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Issued, String>>,
    {
        let key = fp(bm_token);
        if let Some(pat) = self.fresh(key, Instant::now()) {
            return Ok(pat);
        }
        let serial = self.lock_for(key);
        let _guard = serial.lock().await;
        // 排队期间先到的那次可能已经签好 / 换新失败后把旧 PAT 的换新点推后了。
        let now = Instant::now();
        if let Some(pat) = self.fresh(key, now) {
            return Ok(pat);
        }

        match issue().await {
            Ok(issued) => {
                let (expires_at, refresh_at) =
                    schedule(issued.issued_at, issued.expires_in, jitter_for(key));
                lock(&self.entries).insert(
                    key,
                    Entry {
                        pat: issued.pat.clone(),
                        expires_at,
                        refresh_at,
                    },
                );
                tracing::info!(
                    "ZCode PAT 已签发:有效期 {}s,约 {}s 后换新",
                    issued.expires_in.as_secs(),
                    refresh_at.saturating_duration_since(now).as_secs()
                );
                Ok(issued.pat)
            }
            Err(e) => {
                let now = Instant::now();
                let mut entries = lock(&self.entries);
                match entries.get_mut(&key) {
                    // 旧 PAT 本地还没到期(被上游拒绝过的已由 invalidate 丢弃):
                    // 先用它把这次请求带过去,退避期内不再重试签发。
                    Some(old) if old.valid_at(now) => {
                        old.refresh_at = (now + REISSUE_BACKOFF).min(old.expires_at);
                        let pat = old.pat.clone();
                        drop(entries);
                        tracing::warn!(
                            "ZCode PAT 换新失败,先沿用未到期的旧 PAT({}s 后再试):{e}",
                            REISSUE_BACKOFF.as_secs()
                        );
                        Ok(pat)
                    }
                    _ => {
                        entries.remove(&key);
                        Err(e)
                    }
                }
            }
        }
    }
}

static SHARED: LazyLock<PatCache> = LazyLock::new(PatCache::default);

/// 取/签发 PAT(全链;失败 Err 带可读原因)。
pub async fn ensure_pat(bm_token: &str) -> Result<String, String> {
    SHARED.ensure(bm_token, || issue(bm_token)).await
}

/// 上游对 PAT 回 401 时调用:丢弃刚被拒的那一枚,下次 [`ensure_pat`] 重签。
/// 缓存里已经是别的代次(并发请求先换新过了)就不动。
pub fn invalidate(bm_token: &str, rejected_pat: &str) {
    SHARED.invalidate(fp(bm_token), rejected_pat);
}

async fn bm_json(
    method: reqwest::Method,
    url: &str,
    auth_value: &str,
    body: Option<&Value>,
) -> Result<(u16, Value), String> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| format!("构建 HTTP 客户端失败: {e}"))?;
    let mut req = client
        .request(method, url)
        .header("authorization", auth_value);
    if body.is_some() {
        req = req.header("content-type", "application/json");
    }
    if let Some(b) = body {
        req = req.json(b);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("请求失败: {}", e.without_url()))?;
    let status = resp.status().as_u16();
    let parsed: Value = resp.json().await.unwrap_or(Value::Null);
    Ok((status, parsed))
}

/// 一次签发的结果。
struct Issued {
    pat: String,
    /// 发出签发请求的时刻:有效期从这里起算。
    issued_at: Instant,
    expires_in: Duration,
}

/// 签发响应 `data.expiresIn`(秒;数字或数字串,也认 `expires_in`)。缺失 /
/// 非正数 / 不可解析 → 默认寿命;离谱的大数先截到上限。
fn expires_in_of(data: &Value) -> Duration {
    let secs = ["expiresIn", "expires_in"].iter().find_map(|field| {
        data[*field]
            .as_f64()
            .or_else(|| {
                data[*field]
                    .as_str()
                    .and_then(|s| s.trim().parse::<f64>().ok())
            })
            .filter(|v| v.is_finite() && *v > 0.0)
    });
    match secs {
        Some(v) => Duration::from_secs_f64(v.min(MAX_LIFETIME.as_secs_f64())),
        None => DEFAULT_EXPIRES_IN,
    }
}

/// 三步签发链(见模块文档)。失败 Err 带可读原因;成功给出 PAT、有效期与
/// 发出签发请求的时刻。
async fn issue(bm_token: &str) -> Result<Issued, String> {
    let origin = origin();

    // 1) 组织/项目定位(裸 token;Bearer 会被误判)
    let (status, body) = bm_json(
        reqwest::Method::GET,
        &format!("{origin}/api/biz/customer/getCustomerInfo"),
        bm_token,
        None,
    )
    .await?;
    if body["code"].as_i64() == Some(401) {
        return Err(
            "业务 token 已过期(BigModel 无 refresh 接口)——请重新「在线登录」刷新凭证".to_string(),
        );
    }
    // bigmodel.cn 业务域信封:成功码 = 200(非 zcode.z.ai 的 0)
    if status != 200 || body["code"].as_i64().unwrap_or(-1) != 200 {
        return Err(format!(
            "customerInfo 失败(code {} {})",
            body["code"].as_i64().unwrap_or(-1),
            body["msg"].as_str().unwrap_or_default()
        ));
    }
    let orgs = body["data"]["organizations"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    // 个人:优先「默认」组织/项目,否则第一个
    let (org_id, proj_id) = orgs
        .iter()
        .find(|o| {
            o["organizationName"]
                .as_str()
                .is_some_and(|n| n.contains("默认"))
        })
        .or_else(|| orgs.first())
        .and_then(|o| {
            let ps = o["projects"].as_array().cloned().unwrap_or_default();
            let p = ps
                .iter()
                .find(|p| {
                    p["projectName"]
                        .as_str()
                        .is_some_and(|n| n.contains("默认"))
                })
                .or_else(|| ps.first())?;
            Some((
                o["organizationId"].as_str()?.to_string(),
                p["projectId"].as_str()?.to_string(),
            ))
        })
        .ok_or("customerInfo 无可用组织/项目")?;

    // 2) API Key 列表(裸 token;个人域保留旧格式)
    let key_url = format!("{origin}/api/biz/v1/organization/{org_id}/projects/{proj_id}/api_keys");
    let (status, body) = bm_json(reqwest::Method::GET, &key_url, bm_token, None).await?;
    let mut api_key_id = String::new();
    if status == 200 {
        // 实测形状:{code:200, data:{total, data:[{name, apiKey, ...}]}}
        let entries = body["data"]["data"]
            .as_array()
            .or_else(|| body["data"].as_array())
            .cloned()
            .unwrap_or_default();
        for k in &entries {
            if k["name"].as_str() == Some(KEY_NAME) {
                api_key_id = k["apiKey"].as_str().unwrap_or_default().to_string();
                break;
            }
        }
    }
    if api_key_id.is_empty() {
        let (status, body) = bm_json(
            reqwest::Method::POST,
            &key_url,
            bm_token,
            Some(&serde_json::json!({
                "name": KEY_NAME,
                "usageScene": "CODING_PLAN",
            })),
        )
        .await?;
        api_key_id = body["data"]["data"]["apiKey"]
            .as_str()
            .or_else(|| body["data"]["apiKey"].as_str())
            .or_else(|| body["data"]["data"]["id"].as_str())
            .unwrap_or_default()
            .to_string();
        if status != 200 || api_key_id.is_empty() {
            return Err(format!(
                "创建 zcode-api-key 失败(HTTP {status} {})",
                body["msg"].as_str().unwrap_or_default()
            ));
        }
    }

    // 3) 签发 PAT(Bearer 业务 token)。有效期从**发出这个请求**起算。
    let issued_at = Instant::now();
    let (status, body) = bm_json(
        reqwest::Method::POST,
        &format!("{key_url}/{api_key_id}/access_tokens"),
        &format!("Bearer {bm_token}"),
        Some(&serde_json::json!({
            "clientType": "zcode",
            "clientVersion": CLIENT_VERSION,
        })),
    )
    .await?;
    // 实测形状:{code:200, data:{enable:true, accessToken, tokenType:"Bearer", expiresIn}}
    let data = &body["data"];
    if data["enable"] == Value::Bool(false) {
        return Err("BigModel 未对该账号开放 Coding Plan(签发响应 enable=false)".to_string());
    }
    let pat = data["accessToken"]
        .as_str()
        .or_else(|| data["token"].as_str())
        .unwrap_or_default()
        .to_string();
    if (status != 200 || body["code"].as_i64() != Some(200)) || pat.is_empty() {
        return Err(format!(
            "PAT 签发失败(HTTP {status} {})",
            body["msg"].as_str().unwrap_or_default()
        ));
    }
    let expires_in = expires_in_of(data);
    Ok(Issued {
        pat,
        issued_at,
        expires_in,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn issued(pat: &str, expires_in: Duration) -> Issued {
        Issued {
            pat: pat.to_string(),
            issued_at: Instant::now(),
            expires_in,
        }
    }

    #[test]
    fn schedule_uses_expires_in_and_refreshes_ahead_of_expiry() {
        let started = Instant::now();
        let (expires_at, refresh_at) = schedule(started, Duration::from_secs(1800), Duration::ZERO);
        assert_eq!(expires_at - started, Duration::from_secs(1800));
        assert_eq!(expires_at - refresh_at, REFRESH_LEAD);
        let (e2, r2) = schedule(started, Duration::from_secs(1800), Duration::from_secs(45));
        assert_eq!(e2, expires_at, "抖动不影响到期时刻");
        assert_eq!(e2 - r2, REFRESH_LEAD + Duration::from_secs(45));
    }

    #[test]
    fn schedule_clamps_lifetimes() {
        let started = Instant::now();
        // 短于提前量:发出去就该换,但不早于最小签发间隔
        let (e, r) = schedule(started, Duration::from_secs(5), Duration::from_secs(60));
        assert_eq!(e - started, MIN_LIFETIME);
        assert_eq!(r - started, REISSUE_BACKOFF);
        // 离谱的大数:最多按一天算
        let (e, r) = schedule(
            started,
            Duration::from_secs(100 * 24 * 3600),
            Duration::ZERO,
        );
        assert_eq!(e - started, MAX_LIFETIME);
        assert_eq!(e - r, REFRESH_LEAD);
    }

    #[test]
    fn entry_is_fresh_then_due_then_expired() {
        let started = Instant::now();
        let (expires_at, refresh_at) = schedule(started, Duration::from_secs(1800), Duration::ZERO);
        let e = Entry {
            pat: "p".to_string(),
            expires_at,
            refresh_at,
        };
        assert!(e.fresh_at(started + Duration::from_secs(1)));
        assert!(e.fresh_at(refresh_at - Duration::from_millis(1)));
        // 到了换新点:不能再直接用,但本地还没过期(换新失败时可以兜底)
        assert!(!e.fresh_at(refresh_at));
        assert!(e.valid_at(refresh_at));
        assert!(e.valid_at(expires_at - Duration::from_millis(1)));
        assert!(!e.valid_at(expires_at));
        assert!(!e.fresh_at(expires_at));
    }

    #[test]
    fn expires_in_parses_number_string_and_falls_back() {
        let v = |s: &str| serde_json::from_str::<Value>(s).unwrap();
        assert_eq!(
            expires_in_of(&v(r#"{"expiresIn":1800}"#)),
            Duration::from_secs(1800)
        );
        assert_eq!(
            expires_in_of(&v(r#"{"expires_in":"900"}"#)),
            Duration::from_secs(900)
        );
        assert_eq!(
            expires_in_of(&v(r#"{"accessToken":"x"}"#)),
            DEFAULT_EXPIRES_IN
        );
        assert_eq!(expires_in_of(&v(r#"{"expiresIn":0}"#)), DEFAULT_EXPIRES_IN);
        assert_eq!(expires_in_of(&v(r#"{"expiresIn":-3}"#)), DEFAULT_EXPIRES_IN);
        assert_eq!(
            expires_in_of(&v(r#"{"expiresIn":"soon"}"#)),
            DEFAULT_EXPIRES_IN
        );
        assert_eq!(expires_in_of(&v(r#"{"expiresIn":1e30}"#)), MAX_LIFETIME);
    }

    #[test]
    fn jitter_stays_within_bounds() {
        for key in [0u64, 1, 255, 256, u64::MAX, fp("bm-token")] {
            let j = jitter_for(key);
            assert!(j <= REFRESH_JITTER, "{key}: {j:?}");
        }
        assert_eq!(jitter_for(0), Duration::ZERO);
        assert_eq!(jitter_for(fp("a")), jitter_for(fp("a")), "同一账号每次相同");
    }

    #[tokio::test]
    async fn concurrent_misses_issue_once_and_share_the_result() {
        let cache = Arc::new(PatCache::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let (cache, calls) = (Arc::clone(&cache), Arc::clone(&calls));
            tasks.push(tokio::spawn(async move {
                cache
                    .ensure("bm-token", || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        async {
                            tokio::time::sleep(Duration::from_millis(30)).await;
                            Ok(issued("pat-1", Duration::from_secs(1800)))
                        }
                    })
                    .await
            }));
        }
        for t in tasks {
            assert_eq!(t.await.unwrap().unwrap(), "pat-1");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "并发未命中只签一次");
        // 没到换新点:再取直接命中缓存
        assert_eq!(
            cache
                .ensure("bm-token", || async {
                    Err::<Issued, _>("不该签发".to_string())
                })
                .await
                .unwrap(),
            "pat-1"
        );
    }

    #[tokio::test]
    async fn failed_reissue_keeps_valid_pat_and_backs_off() {
        let cache = PatCache::default();
        let first = cache
            .ensure("bm", || async {
                Ok(issued("pat-1", Duration::from_secs(1800)))
            })
            .await;
        assert_eq!(first.unwrap(), "pat-1");
        // 推到换新点之后(本地仍未到期)
        {
            let mut entries = lock(&cache.entries);
            let e = entries.get_mut(&fp("bm")).unwrap();
            e.refresh_at = Instant::now() - Duration::from_secs(1);
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let failing = || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Err::<Issued, String>("网络抖动".to_string()) }
        };
        assert_eq!(
            cache.ensure("bm", failing).await.unwrap(),
            "pat-1",
            "换新失败时沿用未到期的旧 PAT"
        );
        assert_eq!(
            cache.ensure("bm", failing).await.unwrap(),
            "pat-1",
            "退避期内不再签发"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn failed_reissue_without_a_valid_pat_is_an_error() {
        let cache = PatCache::default();
        let err = cache
            .ensure("bm", || async {
                Err::<Issued, _>("业务 token 已过期".to_string())
            })
            .await;
        assert_eq!(err.unwrap_err(), "业务 token 已过期");
        // 旧 PAT 已过期:不能拿来兜底,条目一并丢弃
        lock(&cache.entries).insert(
            fp("bm"),
            Entry {
                pat: "dead".to_string(),
                expires_at: Instant::now() - Duration::from_secs(1),
                refresh_at: Instant::now() - Duration::from_secs(2),
            },
        );
        assert!(
            cache
                .ensure("bm", || async { Err::<Issued, _>("x".to_string()) })
                .await
                .is_err()
        );
        assert!(lock(&cache.entries).is_empty());
    }

    #[tokio::test]
    async fn invalidate_drops_only_the_rejected_generation() {
        let cache = PatCache::default();
        let pat = cache
            .ensure("bm", || async {
                Ok(issued("pat-1", Duration::from_secs(1800)))
            })
            .await
            .unwrap();
        assert_eq!(pat, "pat-1");
        // 缓存里是别的代次:迟到的 401 不清它
        cache.invalidate(fp("bm"), "pat-0");
        assert!(cache.fresh(fp("bm"), Instant::now()).is_some());
        cache.invalidate(fp("bm"), "pat-1");
        assert!(cache.fresh(fp("bm"), Instant::now()).is_none());
        // 丢弃后重签:拿到新的一枚
        let again = cache
            .ensure("bm", || async {
                Ok(issued("pat-2", Duration::from_secs(1800)))
            })
            .await
            .unwrap();
        assert_eq!(again, "pat-2");
    }

    #[test]
    fn origin_defaults_to_official_unless_injected() {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                *lock(&ORIGIN) = String::new();
            }
        }
        let _reset = Reset;
        assert_eq!(origin(), DEFAULT_BM_ORIGIN);
        init("http://127.0.0.1:7899/ ".to_string());
        assert_eq!(origin(), "http://127.0.0.1:7899");
        init("   ".to_string());
        assert_eq!(origin(), DEFAULT_BM_ORIGIN);
    }
}
