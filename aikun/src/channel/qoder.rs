//! Qoder 国内版：COSY 签名对话、设备登录、可领活动。
//!
//! 只连 `qoder.com.cn`。活动只对已经是 CLAIMABLE 的项发领取，不代做桌面任务。
//! 国际站和 VPC 域名不在这里。

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aes::Aes128;
use aikun_store::postgres::channels_store::NewProvider;
use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use cbc::Encryptor;
use cipher::{BlockEncryptMut, KeyIvInit};
use md5::{Digest as Md5Digest, Md5};
use rsa::pkcs8::DecodePublicKey;
use rsa::rand_core::{OsRng, RngCore};
use rsa::{Pkcs1v15Encrypt, RsaPublicKey};
use serde_json::{Map, Value, json};
use sha2::Sha256;
use uuid::Uuid;

use crate::AppState;
use crate::channel::health::ProbeOutcome;
use crate::channel::oauth::{OAuthApp, TokenGrant, TokenManager};
use crate::channel::problem;
use crate::channel::transport::SendFailure;
use aikun_channels::adapters::qoder::{CN_GATEWAY, CN_OPENAPI, CN_SITE, gateway_for};

const KIND: &str = aikun_channels::adapters::qoder::KIND;
const CLIENT_ID: &str = "1c5e33e1-364d-4ce6-b02c-acaa81274a5c";
const SETTING_KEY: &str = "qoder_activities";
/// 登录流的有效期；过期的流在下一次 init / poll 时清掉。
const FLOW_TTL: Duration = Duration::from_secs(600);
const ALPHABET: &str = "_doRTgHZBKcGVjlvpC,@aFSx#DPuNJme&i*MzLOEn)sUrthbf%Y^w.(kIQyXqWA!";
const STD_ALPHABET: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const SERVER_PUB_PEM: &str = "-----BEGIN PUBLIC KEY-----\n\
MIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQDA8iMH5c02LilrsERw9t6Pv5Nc\n\
4k6Pz1EaDicBMpdpxKduSZu5OANqUq8er4GM95omAGIOPOh+Nx0spthYA2BqGz+l\n\
6HRkPJ7S236FZz73In/KVuLnwI8JJ2CbuJap8kvheCCZpmAWpb/cPx/3Vr/J6I17\n\
XcW+ML9FoCI6AOvOzwIDAQAB\n\
-----END PUBLIC KEY-----";

/// (key, display, vl, reasoning, max_input)
const CATALOG: &[(&str, &str, bool, bool, u64)] = &[
    ("auto", "Auto", true, true, 200_000),
    ("qmodel_38max", "Qwen3.8-Max", true, true, 180_000),
    ("qfmodel", "Qwen3.8-Flash", true, true, 180_000),
    ("qmodel_latest", "Qwen3.7-Max", true, true, 180_000),
    ("qmodel", "Qwen3.7-Plus", true, true, 180_000),
    ("q37fmodel", "Qwen3.7-Flash", true, true, 180_000),
    ("dmodel", "DeepSeek-V4-Pro", true, true, 96_000),
    ("dfmodel", "DeepSeek-Flash", true, false, 180_000),
    ("gmodel", "GLM-5.3", true, true, 180_000),
    ("gfmodel", "GLM-5.3-Flash", true, true, 1_000_000),
    ("gm51model", "GLM-5.2", true, true, 180_000),
    ("kmodel_latest", "Kimi-K3", true, false, 180_000),
    ("kmodel", "Kimi-K2.8-Preview", true, true, 180_000),
    ("mmodel", "MiniMax-M2.7", false, false, 180_000),
    ("lmodel", "QoDuck", true, true, 180_000),
];

// ---------- 上游根 ----------

/// 网关根的覆盖值（对话、模型目录）：空 = 官方 `gateway.qoder.com.cn`。
fn gateway_override_cell() -> &'static Mutex<String> {
    static CELL: LazyLock<Mutex<String>> = LazyLock::new(|| Mutex::new(String::new()));
    &CELL
}

/// openapi 根的覆盖值（登录、token 刷新、账号、活动）：空 = 官方 `openapi.qoder.com.cn`。
fn openapi_override_cell() -> &'static Mutex<String> {
    static CELL: LazyLock<Mutex<String>> = LazyLock::new(|| Mutex::new(String::new()));
    &CELL
}

/// 站点根的覆盖值（授权页链接、Origin / Referer）：空 = 官方 `qoder.com.cn`。
fn site_override_cell() -> &'static Mutex<String> {
    static CELL: LazyLock<Mutex<String>> = LazyLock::new(|| Mutex::new(String::new()));
    &CELL
}

fn overridden(cell: &Mutex<String>) -> String {
    cell.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn openapi() -> String {
    let overridden = overridden(openapi_override_cell());
    if overridden.is_empty() {
        CN_OPENAPI.to_string()
    } else {
        overridden
    }
}

fn site() -> String {
    let overridden = overridden(site_override_cell());
    if overridden.is_empty() {
        CN_SITE.to_string()
    } else {
        overridden
    }
}

/// 启动时调用（main.rs）：注入三个根的覆盖值（空 = 官方），把本应用登记进凭证
/// 管理器。配置在启动时一次性注入（与 `kimi_code::init` 同一做法）；端到端测试
/// 靠它把全部上游流量指向模拟服务。
pub fn init(gateway: String, openapi: String, site: String) {
    for (cell, value) in [
        (gateway_override_cell(), gateway),
        (openapi_override_cell(), openapi),
        (site_override_cell(), site),
    ] {
        *cell.lock().unwrap_or_else(|e| e.into_inner()) =
            value.trim().trim_end_matches('/').to_string();
    }
    TokenManager::shared().register_app(KIND, oauth_app);
}

/// 对话 / 模型目录用的网关根：配置的覆盖值优先，否则按渠道行地址判定（填了
/// `qoder.com.cn` 下的地址就用它）。
pub fn chat_gateway(provider: &aikun_channels::Provider) -> String {
    let overridden = overridden(gateway_override_cell());
    if !overridden.is_empty() {
        overridden
    } else {
        gateway_for(&provider.openai_base_url).to_string()
    }
}

pub fn oauth_app(_provider: &aikun_channels::Provider) -> OAuthApp {
    OAuthApp {
        kind: KIND,
        token_url: format!("{}/api/v1/deviceToken/refresh", openapi()),
        client_id: CLIENT_ID,
        headers: Vec::new(),
        force_direct: false,
        extra_form: Vec::new(),
        grant: TokenGrant::Qoder,
    }
}

/// 内置模型目录(展示名),单一来源是适配器里的 `DEFAULT_MODELS`。
pub fn default_models() -> Vec<String> {
    aikun_channels::adapters::qoder::DEFAULT_MODELS
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

fn resolve_model(name: &str) -> (&'static str, &'static str, bool, bool, u64) {
    let n = name.trim();
    CATALOG
        .iter()
        .find(|(k, d, ..)| n.eq_ignore_ascii_case(k) || n.eq_ignore_ascii_case(d))
        .copied()
        .unwrap_or(CATALOG[0])
}

pub fn note_uid(note: &str) -> String {
    note.split_whitespace()
        .find_map(|p| p.strip_prefix("uid="))
        .unwrap_or("")
        .to_string()
}

// ---------- 编码与签名 ----------

pub fn qoder_encode(plain: &[u8]) -> String {
    let std = base64::engine::general_purpose::STANDARD.encode(plain);
    let n = std.len();
    let a = n / 3;
    let rotated = format!("{}{}{}", &std[n - a..], &std[a..n - a], &std[..a]);
    rotated
        .chars()
        .map(|c| {
            if c == '=' {
                '$'
            } else {
                STD_ALPHABET
                    .find(c)
                    .map(|i| ALPHABET.chars().nth(i).unwrap_or(c))
                    .unwrap_or(c)
            }
        })
        .collect()
}

fn json_sorted(pairs: &[(&str, &str)]) -> Vec<u8> {
    let mut keys: Vec<&&str> = pairs.iter().map(|(k, _)| k).collect();
    keys.sort();
    let mut out = String::from("{");
    for (i, k) in keys.iter().enumerate() {
        let v = pairs
            .iter()
            .find(|(kk, _)| kk == *k)
            .map(|(_, v)| *v)
            .unwrap_or("");
        if i > 0 {
            out.push(',');
        }
        out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into()));
        out.push(':');
        out.push_str(&serde_json::to_string(v).unwrap_or_else(|_| "\"\"".into()));
    }
    out.push('}');
    out.into_bytes()
}

fn aes_cbc(plain: &[u8], key: &[u8]) -> Vec<u8> {
    let enc = Encryptor::<Aes128>::new_from_slices(key, key).expect("aes-128 key");
    enc.encrypt_padded_vec_mut::<cipher::block_padding::Pkcs7>(plain)
}

fn rsa_wrap(temp_key: &[u8]) -> String {
    let pub_key = RsaPublicKey::from_public_key_pem(SERVER_PUB_PEM).expect("qoder rsa pem");
    let mut rng = rsa::rand_core::OsRng;
    let ct = pub_key
        .encrypt(&mut rng, Pkcs1v15Encrypt, temp_key)
        .expect("rsa encrypt");
    base64::engine::general_purpose::STANDARD.encode(ct)
}

#[derive(Clone)]
struct Cosy {
    uid: String,
    cosy_key: String,
    info: String,
    machine_id: String,
    machine_token: String,
    machine_type: String,
    hostname: String,
}

fn derive_uuid(uid: &str, salt: &str) -> String {
    let h = format!("{:x}", Md5::digest(format!("{salt}:{uid}").as_bytes()));
    let mut c: Vec<char> = h.chars().collect();
    if c.len() >= 13 {
        c[12] = '4';
    }
    if c.len() >= 17 {
        c[16] = 'a';
    }
    let s: String = c.into_iter().collect();
    format!(
        "{}-{}-{}-{}-{}",
        &s[0..8],
        &s[8..12],
        &s[12..16],
        &s[16..20],
        &s[20..32]
    )
}

fn cosy_for(uid: &str, access: &str, refresh: &str) -> Cosy {
    let temp: String = Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(16)
        .collect();
    let identity = json_sorted(&[
        ("name", ""),
        ("aid", uid),
        ("uid", uid),
        ("yx_uid", ""),
        ("organization_id", ""),
        ("organization_name", ""),
        ("user_type", "personal_professional_trial"),
        ("security_oauth_token", access),
        ("refresh_token", refresh),
    ]);
    let key = temp.as_bytes();
    let info = base64::engine::general_purpose::STANDARD.encode(aes_cbc(&identity, key));
    let host_hash = format!("{:x}", Md5::digest(format!("hostname:{uid}").as_bytes()));
    Cosy {
        uid: uid.to_string(),
        cosy_key: rsa_wrap(key),
        info,
        machine_id: derive_uuid(uid, "machine"),
        machine_token: {
            let raw = <Sha256 as sha2::Digest>::digest(format!("machinetoken:{uid}").as_bytes());
            let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
            enc.chars().take(43).collect()
        },
        machine_type: derive_uuid(uid, "machinetype").replace('-', "")[..18].to_string(),
        hostname: format!("DESKTOP-{}", host_hash[..7].to_ascii_uppercase()),
    }
}

fn bearer(cosy: &Cosy, body: &str, sign_path: &str) -> (String, String) {
    let request_id = Uuid::new_v4().to_string();
    let payload = json_sorted(&[
        ("cosyVersion", "1.1.75"),
        ("ideVersion", ""),
        ("info", cosy.info.as_str()),
        ("requestId", request_id.as_str()),
        ("version", "v1"),
    ]);
    let payload_b64 = base64::engine::general_purpose::STANDARD.encode(payload);
    let date = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|_| "0".into());
    let raw = format!(
        "{payload_b64}\n{}\n{date}\n{body}\n{sign_path}",
        cosy.cosy_key
    );
    let sig = format!("{:x}", Md5::digest(raw.as_bytes()));
    (date, format!("Bearer COSY.{payload_b64}.{sig}"))
}

fn sessions() -> &'static Mutex<HashMap<String, (String, Cosy)>> {
    static CELL: OnceLock<Mutex<HashMap<String, (String, Cosy)>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 同一渠道、同一 access token 复用身份体（`cosy-key` 里裹的临时密钥不变）。
fn session_for(provider_id: &str, uid: &str, access: &str, refresh: &str) -> Cosy {
    let mut map = sessions().lock().unwrap_or_else(|e| e.into_inner());
    if let Some((tok, cosy)) = map.get(provider_id)
        && tok == access
    {
        return cosy.clone();
    }
    let cosy = cosy_for(uid, access, refresh);
    map.insert(provider_id.to_string(), (access.to_string(), cosy.clone()));
    cosy
}

fn cosy_headers(
    cosy: &Cosy,
    body: &str,
    sign_path: &str,
    model_key: &str,
    sse: bool,
) -> Vec<(String, String)> {
    let (date, auth) = bearer(cosy, body, sign_path);
    let mut h = vec![
        ("authorization".into(), auth),
        ("cosy-key".into(), cosy.cosy_key.clone()),
        ("cosy-date".into(), date),
        ("cosy-version".into(), "1.1.75".into()),
        ("cosy-clienttype".into(), "5".into()),
        ("cosy-user".into(), cosy.uid.clone()),
        ("cosy-machineid".into(), cosy.machine_id.clone()),
        ("cosy-machinetoken".into(), cosy.machine_token.clone()),
        ("cosy-machinetype".into(), cosy.machine_type.clone()),
        ("cosy-machineos".into(), "x86_64_linux".into()),
        ("cosy-clientip".into(), "169.254.198.161".into()),
        ("cosy-data-policy".into(), "agree".into()),
        ("cosy-business-product".into(), "cli".into()),
        ("cosy-business-type".into(), "agent".into()),
        ("cosy-scene".into(), "assistant".into()),
        ("login-version".into(), "v2".into()),
        ("content-type".into(), "application/json".into()),
        ("accept-encoding".into(), "identity".into()),
        ("user-agent".into(), "undici".into()),
        (
            "accept".into(),
            if sse {
                "text/event-stream"
            } else {
                "application/json"
            }
            .into(),
        ),
    ];
    if sse {
        h.push(("cache-control".into(), "no-cache".into()));
        h.push(("cosy-machinehostname".into(), cosy.hostname.clone()));
        if !model_key.is_empty() {
            h.push(("x-model-key".into(), model_key.to_string()));
            h.push(("x-model-source".into(), "system".into()));
        }
    }
    h
}

fn build_chat_json(
    openai: &Value,
    model_key: &str,
    display: &str,
    vl: bool,
    reasoning: bool,
    max_in: u64,
) -> Value {
    let messages = openai.get("messages").cloned().unwrap_or(json!([]));
    let prompt = latest_user(&messages);
    let id = Uuid::new_v4().to_string();
    let max_tokens = openai
        .get("max_tokens")
        .or_else(|| openai.get("max_completion_tokens"))
        .and_then(|n| n.as_u64())
        .unwrap_or(4096);
    let mut params = Map::new();
    params.insert("max_tokens".into(), json!(max_tokens));
    if let Some(effort) = openai.get("reasoning_effort").and_then(|e| e.as_str()) {
        params.insert("reasoning_effort".into(), json!(effort));
    }
    let mc = json!({
        "key": model_key,
        "display_name": display,
        "model": "",
        "format": "openai",
        "is_vl": vl,
        "is_reasoning": reasoning,
        "api_key": "",
        "url": "",
        "source": "system",
        "max_input_tokens": max_in,
    });
    json!({
        "request_id": id,
        "request_set_id": Uuid::new_v4().to_string(),
        "chat_record_id": id,
        "stream": true,
        "chat_task": "FREE_INPUT",
        "is_reply": true,
        "is_retry": false,
        "session_id": Uuid::new_v4().to_string(),
        "code_language": "",
        "source": 1,
        "version": "3",
        "chat_prompt": "",
        "session_type": "qodercli",
        "agent_id": "agent_common",
        "task_id": "common",
        "aliyun_user_type": "personal_professional_trial",
        "image_urls": Value::Null,
        "messages": messages,
        "tools": openai.get("tools").cloned().unwrap_or(json!([])),
        "parameters": params,
        "model_config": mc,
        "chat_context": {
            "text": { "type": "text", "text": prompt },
            "extra": { "originalContent": { "text": prompt }, "modelConfig": mc },
            "imageUrls": Value::Null,
            "features": []
        },
        "business": {
            "product": "cli",
            "type": "agent",
            "stage": "start",
            "id": Uuid::new_v4().to_string(),
            "begin_at": SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0),
            "name": prompt.chars().take(30).collect::<String>(),
            "model_key": model_key,
            "version": "1.1.75"
        }
    })
}

fn latest_user(messages: &Value) -> String {
    let Some(arr) = messages.as_array() else {
        return String::new();
    };
    for m in arr.iter().rev() {
        if m.get("role").and_then(|r| r.as_str()) == Some("user") {
            return match m.get("content") {
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => String::new(),
            };
        }
    }
    String::new()
}

/// 对话签名要用的 uid：备注里没有（手填渠道）就现查一次 userinfo。
async fn uid_for(
    client: &reqwest::Client,
    provider: &aikun_channels::Provider,
    access: &str,
) -> String {
    let from_note = note_uid(&provider.note);
    if from_note.is_empty() {
        fetch_uid(client, access).await.unwrap_or_default()
    } else {
        from_note
    }
}

/// 把已经换成 access token 的渠道请求发到国内网关。上游恒为 SSE，所以等响应头的
/// 时间一律由 `ttfb_secs` 约束（与其它渠道的流式请求同一口径）。
pub async fn send_chat(
    client: &reqwest::Client,
    provider: &aikun_channels::Provider,
    openai_body: &Value,
    ttfb_secs: u64,
) -> Result<(reqwest::Response, f64), SendFailure> {
    let start = Instant::now();
    let access = provider.api_key.as_str();
    let uid = uid_for(client, provider, access).await;
    if uid.is_empty() {
        return Err(SendFailure {
            body: json!({"error":{"message":"Qoder 渠道缺少 uid，请重新在线登录","type":"upstream_error"}}),
            status: 502,
            latency_ms: start.elapsed().as_millis() as f64,
            detail: "qoder channel has no uid (re-login required)".to_string(),
            retry_after_secs: None,
        });
    }
    let model_name = openai_body
        .get("model")
        .and_then(|m| m.as_str())
        .unwrap_or("Auto");
    let (key, display, vl, reasoning, max_in) = resolve_model(model_name);
    let chat = build_chat_json(openai_body, key, display, vl, reasoning, max_in);
    let raw = serde_json::to_vec(&chat).unwrap_or_else(|_| b"{}".to_vec());
    let encoded = qoder_encode(&raw);

    // 上游平台按订阅档位排队时会回 200 + 排队信封(isQueued / code 10605),
    // 不是对话流。这里**不再等待/重试同一渠道**:把建议等待秒数交给管线,
    // 由管线给渠道做一次冷却并立刻换其它渠道(见 pipeline::attempt 的
    // SendFailure 处理);没有其它渠道时客户端收到 429 + Retry-After。
    // 被限流说明渠道本身没坏,不能记成渠道故障。
    let resp = match send_signed(client, provider, &uid, &encoded, key, ttfb_secs).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("qoder chat failed: {e}");
            return Err(SendFailure::upstream_failed(
                start.elapsed().as_millis() as f64,
                e,
            ));
        }
    };
    let ok = resp.status().is_success();
    let is_sse = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("event-stream"));
    if !ok || is_sse {
        return Ok((resp, start.elapsed().as_millis() as f64));
    }

    // 200 但不是流:要么是排队信封,要么是别的不合规体。两种情况都得把
    // 响应体读出来,读完就没法再当响应返回,直接给客户端一个明确的错。
    let text = resp.text().await.unwrap_or_default();
    if let Some(wait) = queue_wait(&text) {
        return Err(SendFailure {
            body: json!({"error":{
                "message": format!("Qoder 正在排队(平台资源限制,前面 {} 个),约 {wait} 秒后切换渠道", queue_len(&text)),
                "type": "upstream_error"
            }}),
            status: 429,
            latency_ms: start.elapsed().as_millis() as f64,
            detail: format!("qoder upstream queued the request (retry after {wait}s)"),
            retry_after_secs: Some(wait),
        });
    }
    let detail = text.chars().take(300).collect::<String>();
    tracing::warn!("qoder 上游回了非流式体: {detail}");
    Err(SendFailure {
        body: json!({"error":{"message": format!("Qoder 上游返回了非对话响应:{detail}"),"type":"upstream_error"}}),
        status: 502,
        latency_ms: start.elapsed().as_millis() as f64,
        detail: format!("qoder upstream returned a non-SSE body: {detail}"),
        retry_after_secs: None,
    })
}

/// 上游把内容层层包成 JSON 字符串,字段可能带任意层转义(`\"isQueued\"`),
/// 这里去掉空白与反斜杠后再做子串匹配。
fn flatten(text: &str) -> String {
    text.chars()
        .filter(|c| *c != '\\' && !c.is_whitespace())
        .collect()
}

/// 从排队信封里取建议等待秒数;不是排队信封返回 None。
fn queue_wait(text: &str) -> Option<u64> {
    let compact = flatten(text);
    if !(compact.contains("isQueued\":true") || compact.contains("code\":\"10605\"")) {
        return None;
    }
    let wait = compact
        .find("retryAfterSeconds\":")
        .map(|i| &compact[i + "retryAfterSeconds\":".len()..])
        .and_then(|rest| {
            rest.chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse()
                .ok()
        })
        .unwrap_or(30);
    Some(wait.clamp(1, 300))
}

/// 排队信封 → (建议等待秒数, 队列长度)。管线在折叠响应体时用它判断
/// 「这是平台限流排队,不是响应体坏了」。
pub fn queue_state(text: &str) -> Option<(u64, u64)> {
    queue_wait(text).map(|wait| (wait, queue_len(text)))
}

/// 排队长度(信封里的 queueCount),取不到按 0 显示。
fn queue_len(text: &str) -> u64 {
    let compact = flatten(text);
    compact
        .find("queueCount\":")
        .and_then(|i| {
            let rest = &compact[i + "queueCount\":".len()..];
            rest.chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse()
                .ok()
        })
        .unwrap_or(0)
}

/// 按当前会话的 COSY 签名发一次请求(签名带时间戳,重试要重新签)。
async fn send_signed(
    client: &reqwest::Client,
    provider: &aikun_channels::Provider,
    uid: &str,
    encoded: &str,
    model_key: &str,
    ttfb_secs: u64,
) -> Result<reqwest::Response, String> {
    let access = provider.api_key.as_str();
    let url = format!(
        "{}{}",
        chat_gateway(provider),
        aikun_channels::adapters::qoder::CHAT_QUERY
    );
    let refresh = TokenManager::shared()
        .remembered_refresh(&provider.id)
        .unwrap_or_default();
    let cosy = session_for(&provider.id, uid, access, &refresh);
    let headers = cosy_headers(
        &cosy,
        encoded,
        aikun_channels::adapters::qoder::CHAT_SIGN_PATH,
        model_key,
        true,
    );
    let mut req = client.post(&url).body(encoded.to_string());
    for (k, v) in headers {
        req = req.header(k, v);
    }
    match tokio::time::timeout(Duration::from_secs(ttfb_secs.max(1)), req.send()).await {
        Ok(Ok(resp)) => Ok(resp),
        Ok(Err(e)) => Err(e.without_url().to_string()),
        Err(_) => Err(format!("等待响应头超时({ttfb_secs}s)")),
    }
}

async fn fetch_uid(client: &reqwest::Client, access: &str) -> Option<String> {
    let resp = client
        .get(format!("{}/api/v1/userinfo", openapi()))
        .header("Authorization", format!("Bearer {access}"))
        .header("Accept", "application/json")
        .header("User-Agent", "QoderWork/1.1.75")
        .send()
        .await
        .ok()?;
    let v: Value = resp.json().await.ok()?;
    v.get("id").and_then(|s| s.as_str()).map(str::to_string)
}

/// 模型目录。拉不到（非 2xx / 读不出）如实报错，不拿内置目录冒充上游结果。
pub async fn fetch_models(
    client: &reqwest::Client,
    provider: &aikun_channels::Provider,
    access: &str,
) -> Result<Vec<String>, String> {
    let encoded = qoder_encode(b"{}");
    let url = format!("{}/algo/api/v2/model/list?Encode=1", chat_gateway(provider));
    let refresh = TokenManager::shared()
        .remembered_refresh(&provider.id)
        .unwrap_or_default();
    let uid = uid_for(client, provider, access).await;
    let cosy = session_for(&provider.id, &uid, access, &refresh);
    let headers = cosy_headers(
        &cosy,
        &encoded,
        aikun_channels::adapters::qoder::MODELS_SIGN_PATH,
        "",
        false,
    );
    let mut req = client.get(&url).body(encoded);
    for (k, v) in headers {
        req = req.header(k, v);
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "模型目录 HTTP {status}: {}",
            v["msg"]
                .as_str()
                .or_else(|| v["message"].as_str())
                .unwrap_or("")
        ));
    }
    let mut names = Vec::new();
    collect_keys(&v, &mut names);
    if names.is_empty() {
        return Ok(default_models());
    }
    Ok(names)
}

fn collect_keys(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Array(a) => a.iter().for_each(|i| collect_keys(i, out)),
        Value::Object(m) => {
            if let Some(key) = m.get("key").and_then(|s| s.as_str()) {
                let (_, display, ..) = resolve_model(key);
                // 目录里有嵌套结构会让同一个 key 出现很多次,按名字去重(保序)
                if !out.iter().any(|n| n == display) {
                    out.push(display.to_string());
                }
            }
            for val in m.values() {
                if val.is_array() || val.is_object() {
                    collect_keys(val, out);
                }
            }
        }
        _ => {}
    }
}

pub async fn probe_health(
    clients: &Mutex<HashMap<String, reqwest::Client>>,
    _base: &str,
    api_key: &str,
    timeout_secs: u64,
    proxy_url: &str,
    connect_timeout_secs: u64,
) -> ProbeOutcome {
    let start = Instant::now();
    let client = crate::channel::transport::cached_client(
        clients,
        proxy_url,
        "qoder-health",
        timeout_secs,
        connect_timeout_secs,
    );
    let resp = client
        .get(format!("{}/api/v1/userinfo", openapi()))
        .header("Authorization", format!("Bearer {api_key}"))
        .header("User-Agent", "QoderWork/1.1.75")
        .send()
        .await;
    let ms = start.elapsed().as_millis() as f64;
    match resp {
        Ok(r) if r.status().is_success() => ProbeOutcome::http("healthy", ms),
        Ok(r) if r.status().as_u16() == 401 || r.status().as_u16() == 403 => {
            ProbeOutcome::http("unhealthy", ms)
        }
        // 传输层失败(连不上 / 超时)与其余 HTTP 状态(限流 / 5xx)都是 degraded,
        // 但只有前者是"上游一个响应都没给"——出网中断的判断要分清。
        Err(_) => ProbeOutcome::transport("degraded", ms),
        Ok(_) => ProbeOutcome::http("degraded", ms),
    }
}

// ---------- 活动（只领取） ----------

fn desktop(token: &str) -> Vec<(&'static str, String)> {
    vec![
        ("Accept", "application/json".into()),
        ("User-Agent", "Qoder".into()),
        ("Authorization", format!("Bearer {token}")),
        ("cosy-clienttype", "10".into()),
        ("cosy-version", "0.4.8".into()),
    ]
}

fn skip_until() -> &'static Mutex<HashMap<String, Instant>> {
    static CELL: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 领取可领的活动。`mode`：`daily` 只领积分，`pro` 只试 Pro 包，其余全领。
/// 只对 CLAIMABLE 且达标的活动发请求；被上游拒绝的逐条进 `failed`，不计入 `claimed`。
pub async fn claim(client: &reqwest::Client, provider_id: &str, token: &str, mode: &str) -> Value {
    if let Some(until) = skip_until()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(provider_id)
        && *until > Instant::now()
    {
        return json!({ "ok": true, "skipped": "SAME_PERSON_ALREADY_CLAIMED，6 小时内不再领" });
    }
    let mut req = client.get(format!("{}/sash/api/v1/me/campaigns", openapi()));
    for (k, v) in desktop(token) {
        req = req.header(k, v);
    }
    let list: Value = match req.send().await {
        Ok(r) if r.status().is_success() => r.json().await.unwrap_or(Value::Null),
        Ok(r) => {
            return json!({ "ok": false, "error": format!("活动列表 HTTP {}", r.status().as_u16()) });
        }
        Err(e) => return json!({ "ok": false, "error": e.to_string() }),
    };
    let mut claimed = Vec::new();
    let mut failed = Vec::new();
    let mut blocked = false;
    if let Some(items) = list.get("campaigns").and_then(|c| c.as_array()) {
        for c in items {
            let status = c.get("claimStatus").and_then(|s| s.as_str()).unwrap_or("");
            if status != "CLAIMABLE" {
                continue;
            }
            if c.get("requiredAchievementKey")
                .and_then(|s| s.as_str())
                .is_some_and(|s| !s.is_empty())
                && !c
                    .get("achievementCompleted")
                    .and_then(|b| b.as_bool())
                    .unwrap_or(false)
            {
                continue;
            }
            let kind = c
                .pointer("/benefit/kind")
                .and_then(|k| k.as_str())
                .unwrap_or("")
                .to_ascii_uppercase();
            if mode == "daily" && kind != "CREDITS" && !kind.is_empty() {
                continue;
            }
            if mode == "pro" {
                continue;
            }
            let id = c.get("campaignId").and_then(|s| s.as_str()).unwrap_or("");
            if id.is_empty() {
                continue;
            }
            let mut post = client
                .post(format!("{}/sash/api/v1/me/campaigns/{id}/claim", openapi()))
                .header("Content-Type", "application/json")
                .body("{}");
            for (k, v) in desktop(token) {
                post = post.header(k, v);
            }
            match post.send().await {
                Ok(r) => {
                    let status = r.status().as_u16();
                    let body: Value = r.json().await.unwrap_or(Value::Null);
                    let failure = body
                        .get("failureCode")
                        .and_then(|s| s.as_str())
                        .unwrap_or("");
                    if failure == "SAME_PERSON_ALREADY_CLAIMED" {
                        blocked = true;
                    } else if (200..300).contains(&status) {
                        claimed.push(id.to_string());
                    } else {
                        failed.push(json!({ "id": id, "status": status, "failure": failure }));
                    }
                }
                Err(e) => failed.push(json!({ "id": id, "error": e.to_string() })),
            }
        }
    }
    if blocked {
        skip_until()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                provider_id.to_string(),
                Instant::now() + Duration::from_secs(6 * 3600),
            );
    }
    let mut pro = Value::Null;
    if mode != "daily" {
        pro = claim_pro(client, token).await;
    }
    json!({ "ok": failed.is_empty(), "claimed": claimed, "blocked": blocked, "failed": failed, "pro": pro })
}

async fn claim_pro(client: &reqwest::Client, token: &str) -> Value {
    let mut req = client.get(format!(
        "{}/sash/api/v1/me/pro-upgrade/eligibility",
        openapi()
    ));
    for (k, v) in openapi_headers(token) {
        req = req.header(k, v);
    }
    let elig: Value = match req.send().await {
        Ok(r) if r.status().is_success() => r.json().await.unwrap_or(Value::Null),
        Ok(r) => {
            return json!({ "ok": false, "error": format!("Pro 包资格查询 HTTP {}", r.status().as_u16()) });
        }
        Err(e) => return json!({ "ok": false, "error": e.to_string() }),
    };
    let eligible = elig
        .get("eligible")
        .and_then(|b| b.as_bool())
        .unwrap_or(false)
        || elig.get("status").and_then(|s| s.as_str()) == Some("ELIGIBLE");
    if !eligible {
        return json!({ "ok": true, "detail": "当前不可领 Pro 包" });
    }
    let mut post = client
        .post(format!("{}/sash/api/v1/me/pro-upgrade/claim", openapi()))
        .header("Content-Type", "application/json")
        .body("{}");
    for (k, v) in openapi_headers(token) {
        post = post.header(k, v);
    }
    match post.send().await {
        Ok(r) => {
            let status = r.status().as_u16();
            let v: Value = r.json().await.unwrap_or(Value::Null);
            json!({ "ok": (200..300).contains(&status), "status": status, "result": v })
        }
        Err(e) => json!({ "ok": false, "error": e.to_string() }),
    }
}

fn openapi_headers(token: &str) -> Vec<(&'static str, String)> {
    vec![
        ("Accept", "application/json, text/plain, */*".into()),
        ("User-Agent", "QoderWork/1.1.75".into()),
        ("Authorization", format!("Bearer {token}")),
        ("Origin", site()),
        ("Referer", format!("{}/", site())),
    ]
}

pub async fn account_snapshot(client: &reqwest::Client, token: &str) -> Value {
    let mut out = json!({});
    for (key, path) in [
        ("user", "/api/v1/userinfo"),
        ("quota", "/api/v2/quota/usage"),
        ("plan", "/api/v2/user/plan"),
    ] {
        let mut req = client.get(format!("{}{path}", openapi()));
        for (k, v) in openapi_headers(token) {
            req = req.header(k, v);
        }
        match req.send().await {
            Ok(r) if r.status().is_success() => out[key] = r.json().await.unwrap_or(Value::Null),
            Ok(r) => {
                let status = r.status().as_u16();
                if status == 401 {
                    // access token 被上游提前吊销(本地缓存还没到期):标成已失效,
                    // 下次取 token 先换发。
                    TokenManager::shared().note_rejected(token);
                }
                out[format!("{key}_error")] = json!(format!("HTTP {status}"));
            }
            Err(e) => out[format!("{key}_error")] = json!(e.to_string()),
        }
    }
    out
}

// ---------- 登录 ----------

struct Flow {
    nonce: String,
    verifier: String,
    created: Instant,
}

fn flows() -> &'static Mutex<HashMap<String, Flow>> {
    static CELL: OnceLock<Mutex<HashMap<String, Flow>>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 丢掉过期 / 没等到授权就被放弃的登录流。
fn prune_flows(map: &mut HashMap<String, Flow>) {
    map.retain(|_, f| f.created.elapsed() < FLOW_TTL);
}

/// PKCE（S256）：verifier 是 32 字节密码学随机数的 base64url——43 个字符，字母表
/// 落在 RFC 7636 的 unreserved 字符集内。
fn pkce() -> (String, String) {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    let verifier = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let digest = <Sha256 as sha2::Digest>::digest(verifier.as_bytes());
    (
        verifier,
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest),
    )
}

async fn login_init() -> Result<Json<Value>, (axum::http::StatusCode, Json<Value>)> {
    let (verifier, challenge) = pkce();
    let nonce = Uuid::new_v4().to_string();
    let machine = Uuid::new_v4().to_string();
    let url = format!(
        "{}/device/selectAccounts?challenge={challenge}&challenge_method=S256&nonce={nonce}&redirect_uri=qoder-work-cn://&client_id={CLIENT_ID}&machine_id={machine}",
        site()
    );
    let id = Uuid::new_v4().to_string();
    let mut map = flows().lock().unwrap_or_else(|e| e.into_inner());
    prune_flows(&mut map);
    map.insert(
        id.clone(),
        Flow {
            nonce,
            verifier,
            created: Instant::now(),
        },
    );
    Ok(Json(json!({
        "flow_id": id,
        "authorize_url": url,
        "interval": 3,
        "expires_in": 600,
    })))
}

async fn login_poll(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (axum::http::StatusCode, Json<Value>)> {
    let id = body.get("flow_id").and_then(|v| v.as_str()).unwrap_or("");
    let flow = {
        let mut map = flows().lock().unwrap_or_else(|e| e.into_inner());
        match map.get(id) {
            Some(f) if f.created.elapsed() < FLOW_TTL => {
                Some((f.nonce.clone(), f.verifier.clone()))
            }
            Some(_) => {
                map.remove(id);
                None
            }
            None => None,
        }
    };
    let Some((nonce, verifier)) = flow else {
        return Err(problem(
            axum::http::StatusCode::NOT_FOUND,
            "qoder_login",
            "登录流不存在或已过期",
        ));
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| {
            problem(
                axum::http::StatusCode::BAD_GATEWAY,
                "qoder_login",
                e.to_string(),
            )
        })?;
    let url = format!(
        "{}/api/v1/deviceToken/poll?nonce={nonce}&verifier={verifier}&challenge_method=S256",
        openapi()
    );
    let resp = client
        .get(&url)
        .header("Accept", "application/json")
        .header("User-Agent", "QoderWork")
        .send()
        .await
        .map_err(|e| {
            problem(
                axum::http::StatusCode::BAD_GATEWAY,
                "qoder_login",
                e.to_string(),
            )
        })?;
    let status = resp.status().as_u16();
    if status == 404 || status == 202 {
        return Ok(Json(json!({ "status": "pending" })));
    }
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    let access = v
        .get("token")
        .or_else(|| v.get("device_token"))
        .and_then(|s| s.as_str())
        .unwrap_or("");
    let refresh = v
        .get("refresh_token")
        .and_then(|s| s.as_str())
        .unwrap_or("");
    if access.is_empty() || refresh.is_empty() {
        return Ok(Json(json!({ "status": "pending" })));
    }
    finish_login(&state, id, access, refresh, &v).await
}

async fn finish_login(
    state: &AppState,
    flow_id: &str,
    access: &str,
    refresh: &str,
    token_body: &Value,
) -> Result<Json<Value>, (axum::http::StatusCode, Json<Value>)> {
    let client = reqwest::Client::new();
    let info: Value = match client
        .get(format!("{}/api/v1/userinfo", openapi()))
        .bearer_auth(access)
        .header("User-Agent", "QoderWork/1.1.75")
        .send()
        .await
    {
        Ok(r) => r.json().await.unwrap_or(Value::Null),
        Err(_) => Value::Null,
    };
    let uid = info
        .get("id")
        .and_then(|s| s.as_str())
        .or_else(|| token_body.get("user_id").and_then(|s| s.as_str()))
        .unwrap_or("")
        .to_string();
    let nick = info.get("name").and_then(|s| s.as_str()).unwrap_or("");
    if uid.is_empty() {
        return Ok(Json(json!({ "status": "pending" })));
    }
    flows()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(flow_id);
    let name = if nick.is_empty() {
        format!("qoder-{}", uid.chars().rev().take(6).collect::<String>())
    } else {
        format!("Qoder {nick}")
    };
    let row = NewProvider {
        id: None,
        name,
        provider_type: "openai".into(),
        channel_kind: KIND.into(),
        openai_base_url: CN_GATEWAY.into(),
        anthropic_base_url: String::new(),
        api_key_plain: refresh.to_string(),
        models_json: serde_json::to_string(&default_models()).unwrap_or_else(|_| "[]".into()),
        model_mapping_json: "{}".into(),
        protocols_json: "[\"openai\"]".into(),
        default_protocol: "openai".into(),
        priority: 0,
        weight: 1.0,
        max_retries: 2,
        timeout_secs: 180,
        proxy_url: String::new(),
        note: format!("[国内] uid={uid}"),
        website_url: CN_SITE.into(),
        balance_url: String::new(),
    };
    let created = state
        .store
        .channels
        .create_provider(row)
        .await
        .map_err(|_| {
            problem(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "qoder_login",
                "建渠道失败",
            )
        })?;
    Ok(Json(
        json!({ "status": "ready", "provider_id": created.id, "name": created.name }),
    ))
}

/// 渠道行(api_key 已解密成 refresh token,换发用)、access token、客户端。
async fn with_token(
    state: &AppState,
    id: &str,
) -> Result<
    (aikun_channels::Provider, String, reqwest::Client),
    (axum::http::StatusCode, Json<Value>),
> {
    let Some(mut p) = state.store.channels.get_provider(id).await.ok().flatten() else {
        return Err(problem(
            axum::http::StatusCode::NOT_FOUND,
            "not_found",
            "渠道不存在",
        ));
    };
    if p.channel_kind.trim() != KIND {
        return Err(problem(
            axum::http::StatusCode::BAD_REQUEST,
            "invalid_channel_kind",
            "不是 Qoder 渠道",
        ));
    }
    p.api_key = crate::crypto::decrypt_or_plain(&state.store.cipher, &p.api_key);
    let token = TokenManager::shared()
        .access_token(&state.store, &p, &state.clients)
        .await
        .map_err(|e| {
            problem(
                axum::http::StatusCode::BAD_GATEWAY,
                "qoder_credentials",
                e.message().to_string(),
            )
        })?;
    let client = crate::channel::transport::cached_client(
        &state.clients,
        &p.proxy_url,
        "qoder",
        30,
        state.config.connect_timeout_secs,
    );
    Ok((p, token, client))
}

/// 后台定时刷新账号信息/额度快照(容量估算与界面自动更新用);不含模型变更。
/// 返回是否成功(失败供调度器做退避)。
pub(crate) async fn refresh_account_info(state: &crate::AppState, id: &str) -> bool {
    account_info(
        State(state.clone()),
        Path(id.to_string()),
        axum::http::Method::POST,
    )
    .await
    .is_ok()
}

async fn account_info(
    State(state): State<AppState>,
    Path(id): Path<String>,
    method: axum::http::Method,
) -> Result<Json<Value>, (axum::http::StatusCode, Json<Value>)> {
    // GET = 只读上次落库的结果(零上游调用;没有缓存返回 null);
    // POST = 刷新并落库。详情页打开时若 GET 为空,由前端自动触发一次 POST。
    if method == axum::http::Method::GET {
        return Ok(Json(
            crate::channel::account_info::saved(&state, &id)
                .await
                .unwrap_or(serde_json::Value::Null),
        ));
    }
    let (p, token, client) = with_token(&state, &id).await?;
    let mut info = account_snapshot(&client, &token).await;
    // 账号接口回 401(access token 被上游提前吊销,见 `TokenManager::note_rejected`):
    // 当场换发一次重拉;换发不回来就按首次结果展示(各节带 *_error)。
    if TokenManager::shared().is_rejected(&token) {
        match TokenManager::shared()
            .force_refresh(&state.store, &p, &state.clients, &token)
            .await
        {
            Ok(token) => info = account_snapshot(&client, &token).await,
            Err(e) => tracing::warn!(
                "qoder 账号信息:access token 被上游拒绝,换发失败:{}",
                e.message()
            ),
        }
    }
    crate::channel::account_info::save(&state, &id, "qoder", &info).await;
    Ok(Json(info))
}

async fn claim_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (axum::http::StatusCode, Json<Value>)> {
    let mode = body.get("mode").and_then(|m| m.as_str()).unwrap_or("all");
    let (p, token, client) = with_token(&state, &id).await?;
    Ok(Json(claim(&client, &p.id, &token, mode).await))
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct ActivitySchedule {
    pub enabled: bool,
}

async fn schedule_get(State(state): State<AppState>) -> Json<ActivitySchedule> {
    Json(load_enabled(&state).await)
}

async fn schedule_set(
    State(state): State<AppState>,
    Json(s): Json<ActivitySchedule>,
) -> Result<Json<ActivitySchedule>, (axum::http::StatusCode, Json<Value>)> {
    state
        .store
        .channels
        .set_setting(SETTING_KEY, &serde_json::json!({ "enabled": s.enabled }))
        .await
        .map_err(|e| {
            tracing::error!("qoder 活动计划保存失败: {e}");
            problem(
                axum::http::StatusCode::BAD_GATEWAY,
                "qoder_schedule",
                "保存失败",
            )
        })?;
    Ok(Json(s))
}

/// 活动计划的开关:没存过 = 开;读失败也按开处理。
async fn load_enabled(state: &AppState) -> ActivitySchedule {
    ActivitySchedule {
        enabled: load_flag(&state.store).await,
    }
}

pub fn spawn_scheduler(store: std::sync::Arc<crate::store::AppStore>) {
    tokio::spawn(async move {
        let mut fired: HashMap<String, String> = HashMap::new();
        loop {
            tokio::time::sleep(Duration::from_secs(20)).await;
            let enabled = load_flag(&store).await;
            if !enabled {
                continue;
            }
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0)
                + 8 * 3600;
            let date = secs.div_euclid(86_400).to_string();
            let sod = secs.rem_euclid(86_400);
            let hour = (sod / 3600) as u32;
            let minute = ((sod % 3600) / 60) as u32;
            let job = match (hour, minute) {
                (9, 0) | (21, 0) => Some("claim"),
                (22, 0) => Some("keepalive"),
                _ => None,
            };
            let Some(job) = job else { continue };
            if fired.get(job) == Some(&date) {
                continue;
            }
            fired.insert(job.to_string(), date);
            run_job(&store, job).await;
        }
    });
}

async fn load_flag(store: &crate::store::AppStore) -> bool {
    store
        .channels
        .get_setting(SETTING_KEY)
        .await
        .ok()
        .flatten()
        .and_then(|v| v.get("enabled").and_then(Value::as_bool))
        .unwrap_or(true)
}

async fn run_job(store: &std::sync::Arc<crate::store::AppStore>, job: &str) {
    let Ok(rows) = store.channels.active_channels().await else {
        return;
    };
    for mut row in rows.into_iter().filter(|p| p.channel_kind.trim() == KIND) {
        row.api_key = crate::crypto::decrypt_or_plain(&store.cipher, &row.api_key);
        let clients = Mutex::new(HashMap::new());
        let token = match TokenManager::shared()
            .access_token(store, &row, &clients)
            .await
        {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!("qoder {job} ({}) {}", row.id, e.message());
                continue;
            }
        };
        let client =
            crate::channel::transport::cached_client(&clients, &row.proxy_url, "qoder", 30, 15);
        if job == "keepalive" {
            let _ = TokenManager::shared()
                .force_refresh(store, &row, &clients, &token)
                .await;
        } else {
            let result = claim(&client, &row.id, &token, "all").await;
            tracing::info!("qoder claim ({}): {}", row.id, result);
        }
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/providers/qoder/login-init", post(login_init))
        .route("/api/providers/qoder/login-poll", post(login_poll))
        .route(
            "/api/providers/{id}/qoder/account-info",
            get(account_info).post(account_info),
        )
        .route("/api/providers/{id}/qoder/claim", post(claim_handler))
        .route(
            "/api/settings/qoder-activities",
            get(schedule_get).post(schedule_set),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::test_support::{MockServer, Reply, lock_qoder_roots, run_big_stack};

    /// `qoder_encode` 的逆运算（只在测试里用）。
    fn qoder_decode(encoded: &str) -> Vec<u8> {
        let std: String = encoded
            .chars()
            .map(|c| {
                if c == '$' {
                    '='
                } else {
                    STD_ALPHABET
                        .chars()
                        .nth(ALPHABET.find(c).unwrap_or(usize::MAX))
                        .unwrap_or(c)
                }
            })
            .collect();
        let n = std.len();
        let a = n / 3;
        let restored = format!("{}{}{}", &std[n - a..], &std[a..n - a], &std[..a]);
        base64::engine::general_purpose::STANDARD
            .decode(restored)
            .unwrap()
    }

    fn row(base: &str) -> aikun_channels::Provider {
        serde_json::from_value(json!({
            "id": "qoder-row", "name": "q", "provider_type": "openai",
            "openai_base_url": base, "api_key": "access-1",
            "models": "[]", "priority": 0, "weight": 1.0, "is_active": true,
            "health_status": "unknown", "latency_ms": 0.0, "error_rate": 0.0,
            "last_health_check": null, "max_retries": 2, "timeout_secs": 180,
            "created_at": "", "updated_at": ""
        }))
        .unwrap()
    }

    #[test]
    fn encode_round_shape() {
        let s = qoder_encode(b"{}");
        assert!(!s.is_empty());
        assert!(!s.contains('='));
        assert!(s.contains('$') || s.chars().all(|c| ALPHABET.contains(c) || c == '$'));
    }

    #[test]
    fn encode_round_trips() {
        for plain in [
            "{}".to_string(),
            r#"{"request_id":"abc","messages":[{"role":"user","content":"你好"}]}"#.to_string(),
            "x".repeat(37),
            "y".repeat(301),
        ] {
            let encoded = qoder_encode(plain.as_bytes());
            assert!(encoded.is_ascii() && !encoded.contains('='), "{encoded}");
            assert_eq!(qoder_decode(&encoded), plain.as_bytes(), "{encoded}");
        }
    }

    #[test]
    fn display_name_resolves_to_key() {
        assert_eq!(resolve_model("Qwen3.8-Max").0, "qmodel_38max");
        assert_eq!(resolve_model("qmodel").0, "qmodel");
    }

    /// 平台限流时会回 200 + 排队信封:要认出来并按里面的等待时间处理,
    /// 不能当成"响应体不符合协议";普通错误体不能被误判。
    #[test]
    fn queue_envelope_is_recognised_with_its_wait() {
        // 上游把内容层层包成 JSON 字符串,真实形状等价于下面这层嵌套
        let inner = r#"{"errorCode":0,"isQueued":true,"modelKey":"qmodel_38max","queueCount":1,"queueType":"p4","retryAfterSeconds":60,"subCode":"RESOURCE_LIMIT"}"#;
        let mid = serde_json::json!({"code": "10605", "message": inner}).to_string();
        let real = serde_json::json!({"code": "403", "message": mid}).to_string();
        assert_eq!(queue_wait(&real), Some(60));
        assert_eq!(queue_len(&real), 1);

        // 只有排队标记、没给等待时间:按保守默认值处理,别当成普通错误
        assert_eq!(queue_wait(r#"{"isQueued":true}"#), Some(30));
        // 普通错误体、正常补全体都不是排队
        assert_eq!(queue_wait(r#"{"error":{"message":"boom"}}"#), None);
        assert_eq!(queue_wait(r#"{"choices":[]}"#), None);
    }

    /// 目录里嵌套结构会让同一个模型出现很多次,列表要去重且保序。
    #[test]
    fn catalog_names_are_deduped() {
        let v = serde_json::json!({
            "list": [{"key": "qmodel"}, {"key": "Qwen3.8-Max"}, {"key": "qmodel"}],
            "nested": {"items": [{"key": "qmodel"}]}
        });
        let mut out = Vec::new();
        collect_keys(&v, &mut out);
        assert_eq!(
            out,
            vec![
                resolve_model("qmodel").1.to_string(),
                "Qwen3.8-Max".to_string()
            ]
        );
    }

    /// 内置目录(适配器 DEFAULT_MODELS)与模型目录(CATALOG)是同一批展示名:目录里
    /// 新增模型而忘了更新内置目录时,这里先红。
    #[test]
    fn default_models_and_catalog_name_the_same_models() {
        let defaults: std::collections::BTreeSet<String> = default_models().into_iter().collect();
        let catalog: std::collections::BTreeSet<String> = CATALOG
            .iter()
            .map(|(_, name, ..)| (*name).to_string())
            .collect();
        assert_eq!(defaults, catalog);
        for name in &defaults {
            assert_eq!(
                resolve_model(name).1,
                name.as_str(),
                "内置目录里的名字都要能按展示名解析"
            );
        }
    }

    #[test]
    fn pkce_verifier_is_random_unreserved_and_challenge_is_s256() {
        let (verifier, challenge) = pkce();
        assert_eq!(verifier.len(), 43);
        assert!(
            verifier
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-._~".contains(c)),
            "{verifier}"
        );
        let digest = <Sha256 as sha2::Digest>::digest(verifier.as_bytes());
        assert_eq!(
            challenge,
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
        );
        assert_ne!(pkce().0, verifier, "每次都是新的随机数");
    }

    #[test]
    fn roots_default_to_official_and_follow_override() {
        let _roots = lock_qoder_roots();
        init(String::new(), String::new(), String::new());
        assert_eq!(openapi(), CN_OPENAPI);
        assert_eq!(site(), CN_SITE);
        // 官方根下:渠道行填了国内网关地址就用它,别的域名按未填处理
        assert_eq!(chat_gateway(&row("")), CN_GATEWAY);
        assert_eq!(chat_gateway(&row("https://example.com")), CN_GATEWAY);
        assert_eq!(
            chat_gateway(&row("https://gateway.qoder.com.cn/")),
            "https://gateway.qoder.com.cn"
        );

        // 测试覆盖:全部上游流量改指同一个根,不看渠道行地址
        init(
            "http://127.0.0.1:1/".into(),
            "http://127.0.0.1:1".into(),
            "http://127.0.0.1:1".into(),
        );
        assert_eq!(openapi(), "http://127.0.0.1:1");
        assert_eq!(
            chat_gateway(&row("https://gateway.qoder.com.cn")),
            "http://127.0.0.1:1"
        );
        init(String::new(), String::new(), String::new());
    }

    /// 账号概况:上游回非 2xx 时错误体不冒充账号信息,记成 `<项>_error`。
    #[test]
    fn account_snapshot_records_http_errors_per_section() {
        // 上游根是进程级全局:持锁改指模拟服务,免得这个用例敲真实上游
        let _roots = lock_qoder_roots();
        run_big_stack(async {
            let server = MockServer::start().await;
            init(
                server.base.clone(),
                server.base.clone(),
                server.base.clone(),
            );
            server.on(
                "/api/v1/userinfo",
                vec![Reply::json(
                    401,
                    json!({"code": 401, "msg": "token expired"}),
                )],
            );
            server.on(
                "/api/v2/quota/usage",
                vec![Reply::ok(json!({"credits": {"used": 10, "total": 500}}))],
            );
            server.on(
                "/api/v2/user/plan",
                vec![Reply::json(500, json!({"error": "boom"}))],
            );
            let client = reqwest::Client::builder().no_proxy().build().unwrap();

            let out = account_snapshot(&client, "access-1").await;
            assert_eq!(out["user_error"], "HTTP 401", "{out}");
            assert_eq!(out["plan_error"], "HTTP 500", "{out}");
            assert!(out.get("user").is_none(), "错误体不该当成账号信息: {out}");
            assert!(out.get("plan").is_none(), "{out}");
            assert_eq!(out["quota"]["credits"]["total"], 500, "{out}");
            assert_eq!(
                server.requests_to("/api/v1/userinfo")[0]
                    .header("authorization")
                    .as_deref(),
                Some("Bearer access-1")
            );
        });
    }
}
