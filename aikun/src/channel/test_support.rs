//! 二进制 crate 内单测共用的夹具(仅测试构建):独立 schema 的测试库、
//! 可脚本化的模拟上游、OAuth token 端点。
//!
//! 每个测试在自己的线程 + current_thread 运行时里跑(panic 原样上抛),
//! 同时驱动模拟服务、reqwest 与被测代码。测试库的连接地址来自
//! `AIKUN_TEST_DATABASE_URL`,见 `aikun-store` 的 `test_support`。

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde_json::{Value, json};

use aikun_store::postgres::billing_store::PgBilling;
use aikun_store::postgres::channels_store::{NewProvider, PgChannels};
use aikun_store::postgres::identity::PgIdentity;
use aikun_store::postgres::test_support::TestDb;

use crate::store::AppStore;
use aikun_channels::Provider;

/// 在独立线程的 current_thread 运行时里跑测试体;panic 原样上抛。
pub(crate) fn run_big_stack<F>(fut: F)
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let handle = std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("test runtime");
            rt.block_on(fut);
        })
        .expect("spawn big-stack thread")
        .join();
    if let Err(payload) = handle {
        std::panic::resume_unwind(payload);
    }
}

static STORE_SEQ: AtomicU64 = AtomicU64::new(1_000_000);

/// 独立 schema 的测试库(不播种 admin / 价格;id 每次唯一,凭证缓存按它
/// 分桶)。schema 由返回的 store 持有,store 释放时删除。
pub(crate) async fn test_store() -> Arc<AppStore> {
    let db = TestDb::new("app").await;
    let cipher = aikun_store::crypto::KeyCipher::from_secret("test-secret");
    Arc::new(AppStore {
        identity: Arc::new(PgIdentity::new(db.pool().clone())),
        channels: Arc::new(PgChannels::new(db.pool().clone(), cipher.clone())),
        billing: Arc::new(PgBilling::new(db.pool().clone())),
        cipher,
        pool: db.pool().clone(),
        id: STORE_SEQ.fetch_add(1, Ordering::Relaxed),
        test_db: Some(db),
    })
}

/// 建一条渠道(`kind` / `refresh` / `base` / `proxy` 由调用方给),返回的渠道
/// 副本 api_key 已解密——与选路层交给调用方的形态一致。
pub(crate) async fn seed_provider(
    store: &AppStore,
    kind: &str,
    key: &str,
    base: &str,
    proxy: &str,
) -> Provider {
    let created = store
        .channels
        .create_provider(NewProvider {
            id: None,
            name: format!("{kind}-test"),
            provider_type: "openai".into(),
            channel_kind: kind.into(),
            openai_base_url: base.into(),
            anthropic_base_url: base.into(),
            api_key_plain: key.into(),
            models_json: r#"["grok-test"]"#.into(),
            model_mapping_json: "{}".into(),
            protocols_json: r#"["openai"]"#.into(),
            default_protocol: "openai".into(),
            priority: 0,
            weight: 1.0,
            max_retries: 3,
            timeout_secs: 120,
            proxy_url: proxy.into(),
            note: String::new(),
            website_url: String::new(),
            balance_url: String::new(),
        })
        .await
        .unwrap();
    Provider {
        api_key: key.to_string(),
        ..created
    }
}

/// 库内渠道行的 key(解密后)。
pub(crate) async fn row_key(store: &AppStore, id: &str) -> String {
    let row = store.channels.get_provider(id).await.unwrap().unwrap();
    aikun_store::crypto::decrypt_or_plain(&store.cipher, &row.api_key)
}

/// 按调用方给的整行建渠道,返回解密后的副本(协议 / 默认协议 / 备注等需要定制的
/// 测试用;`seed_provider` 是它的常用形态)。
pub(crate) async fn seed_row(store: &AppStore, row: NewProvider) -> Provider {
    let key = row.api_key_plain.clone();
    let created = store.channels.create_provider(row).await.unwrap();
    Provider {
        api_key: key,
        ..created
    }
}

/// 「Kimi Code 在线登录产物」形态的渠道行:协议 Anthropic + OpenAI、默认 Anthropic、
/// 备注带 `[国内]`(区域判定的依据)。
pub(crate) fn kimi_row(key: &str, base: &str, proxy: &str) -> NewProvider {
    NewProvider {
        id: None,
        name: "kimi-code-test".into(),
        provider_type: "anthropic".into(),
        channel_kind: aikun_channels::adapters::kimi_code::KIND.into(),
        openai_base_url: base.into(),
        anthropic_base_url: base.into(),
        api_key_plain: key.into(),
        models_json: r#"["k3"]"#.into(),
        model_mapping_json: "{}".into(),
        protocols_json: r#"["anthropic","openai"]"#.into(),
        default_protocol: "anthropic".into(),
        priority: 0,
        weight: 1.0,
        max_retries: 3,
        timeout_secs: 120,
        proxy_url: proxy.into(),
        note: "[国内] 手动添加".into(),
        website_url: String::new(),
        balance_url: String::new(),
    }
}

/// 最小可用的 `AppState`(测试库 + 默认配置;不带后台循环),供直接调用
/// 吃 `State<AppState>` 的管线 / handler 的测试用。
pub(crate) fn app_state(store: &Arc<AppStore>) -> crate::AppState {
    let config = Arc::new(crate::config::AppConfig::default());
    crate::AppState {
        store: Arc::clone(store),
        cache: Arc::new(crate::cache::GatewayCache::from_config(&config)),
        model_groups: Default::default(),
        account_refresh: Default::default(),
        config,
        clients: Arc::new(Mutex::new(std::collections::HashMap::new())),
        limiters: aikun_store::limiter::Limiters::new(),
        shutdown: tokio_util::sync::CancellationToken::new(),
    }
}

// ---------- 可脚本化的模拟上游 ----------

/// 一次脚本化响应。
#[derive(Clone)]
pub(crate) struct Reply {
    pub status: u16,
    pub body: String,
    pub content_type: &'static str,
    pub delay: Duration,
}

impl Reply {
    pub fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            body: body.to_string(),
            content_type: "application/json",
            delay: Duration::ZERO,
        }
    }
    pub fn ok(body: Value) -> Self {
        Self::json(200, body)
    }
}

/// 模拟上游收到的请求。
#[derive(Clone, Debug)]
pub(crate) struct Recorded {
    pub method: String,
    /// 路径(不含 query)。
    pub path: String,
    /// 原始 query(不含 `?`)。
    pub query: Option<String>,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Recorded {
    pub fn header(&self, name: &str) -> Option<String> {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    }
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    /// 表单体字段(application/x-www-form-urlencoded)。
    pub fn form_field(&self, key: &str) -> String {
        form_field(&String::from_utf8_lossy(&self.body), key)
    }
}

#[derive(Clone, Default)]
struct Script {
    /// path → 响应队列;队列空了回 500 no_script。
    steps: Arc<Mutex<HashMap<String, VecDeque<Reply>>>>,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

/// 模拟上游:任意路径 / 方法都收,按 path 脚本回响应,并记录全部请求。
pub(crate) struct MockServer {
    /// `http://127.0.0.1:port`(无尾斜杠)。
    pub base: String,
    script: Script,
}

impl MockServer {
    pub(crate) async fn start() -> Self {
        let script = Script::default();
        let router = Router::new().fallback(handle).with_state(script.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        Self {
            base: format!("http://{addr}"),
            script,
        }
    }

    /// 设定某路径(不含 query)的响应队列;按请求先后依次出队。
    pub(crate) fn on(&self, path: &str, replies: Vec<Reply>) {
        self.script
            .steps
            .lock()
            .unwrap()
            .insert(path.to_string(), replies.into());
    }

    pub(crate) fn requests(&self) -> Vec<Recorded> {
        self.script.requests.lock().unwrap().clone()
    }

    pub(crate) fn requests_to(&self, path: &str) -> Vec<Recorded> {
        self.requests()
            .into_iter()
            .filter(|r| r.path == path)
            .collect()
    }
}

async fn handle(
    State(script): State<Script>,
    method: axum::http::Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    script.requests.lock().unwrap().push(Recorded {
        method: method.as_str().to_string(),
        path: uri.path().to_string(),
        query: uri.query().map(str::to_string),
        headers,
        body: body.to_vec(),
    });
    let reply = script
        .steps
        .lock()
        .unwrap()
        .get_mut(uri.path())
        .and_then(VecDeque::pop_front)
        .unwrap_or(Reply::json(500, json!({"error": {"message": "no_script"}})));
    tokio::time::sleep(reply.delay).await;
    Response::builder()
        .status(StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        .header("content-type", reply.content_type)
        .body(Body::from(reply.body))
        .unwrap()
}

/// `k=v&k=v` 表单体里取字段(含 application/x-www-form-urlencoded 的百分号解码)。
pub(crate) fn form_field(body: &str, key: &str) -> String {
    let raw = body
        .split('&')
        .find_map(|kv| kv.strip_prefix(key).and_then(|rest| rest.strip_prefix('=')))
        .unwrap_or_default();
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------- OAuth token 端点 ----------

/// 把模拟上游当 token 端点用(`POST {base}/oauth2/token`)。
pub(crate) struct TokenServer(pub(crate) MockServer);

impl TokenServer {
    pub(crate) async fn start() -> Self {
        Self(MockServer::start().await)
    }
    /// 每次换发的响应(含 pending / 错误);第 N 次请求出第 N 个。
    pub(crate) fn script(&self, replies: Vec<Reply>) {
        self.0.on("/oauth2/token", replies);
    }
    pub(crate) fn hits(&self) -> Vec<Recorded> {
        self.0.requests_to("/oauth2/token")
    }
}

/// 进程级 OAuth issuer(grok_build::init 写入的全局)只能在持这把锁时改 / 读:
/// 并行的测试互相排开。
static ISSUER_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn lock_issuer() -> std::sync::MutexGuard<'static, ()> {
    ISSUER_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// 进程级 Kimi 国内站 OAuth host(kimi_code::init 写入的全局)同理,单独一把锁。
static KIMI_HOST_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn lock_kimi_host() -> std::sync::MutexGuard<'static, ()> {
    KIMI_HOST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// 进程级 MiniMax OAuth 端点根(minimax_code::init 写入的全局)同理。
static MINIMAX_ORIGIN_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn lock_minimax_origin() -> std::sync::MutexGuard<'static, ()> {
    MINIMAX_ORIGIN_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// 进程级 WorkBuddy 上游根(workbuddy::init 写入的全局)同理。
static WORKBUDDY_ROOTS_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn lock_workbuddy_roots() -> std::sync::MutexGuard<'static, ()> {
    WORKBUDDY_ROOTS_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// 进程级 Qoder 上游根(qoder::init 写入的全局)同理。
static QODER_ROOTS_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn lock_qoder_roots() -> std::sync::MutexGuard<'static, ()> {
    QODER_ROOTS_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}
