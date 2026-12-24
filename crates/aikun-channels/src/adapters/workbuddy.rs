//! WorkBuddy 国内版（腾讯 CodeBuddy，`www.workbuddy.cn`）。
//!
//! 对话是 OpenAI Chat Completions，打在 `/v2/chat/completions`。鉴权是登录后的
//! access token；渠道行存的是 refresh token，由二进制侧在发送前换发。
//! 国际站 `www.workbuddy.ai` 不在这里。
//!
//! 出站请求体在发送前要过上游的几道校验（提示词指纹门、`tool_choice` 形态、
//! 工具 schema 写法），见 `sanitize` 与 `schema` 两个子模块。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aikun_protocol::Protocol;
use serde_json::Value;

use crate::ChannelAdapter;
use crate::provider::Provider;

mod sanitize;
mod schema;

pub struct WorkBuddyAdapter;

pub const KIND: &str = "workbuddy";

pub const CN_BASE: &str = "https://www.workbuddy.cn";
/// 在线登录的授权服务(设备授权 state / token / 账号信息)。
pub const CN_AUTH: &str = "https://copilot.tencent.com";
pub const CHAT_PATH: &str = "/v2/chat/completions";

pub const CLIENT_VERSION: &str = "5.11.3";
pub const CLI_VERSION: &str = "2.176.0";

pub const DEFAULT_MODELS: &[&str] = &[
    "deepseek-v4.1-flash",
    "glm-5.3",
    "glm-5.2",
    "kimi-k3",
    "hy4-preview",
    "minimax-m3",
];

pub fn chat_ua() -> String {
    let v = CLIENT_VERSION;
    format!("WorkBuddy/{v} WorkBuddy/{v} CLI/{CLI_VERSION}")
}

/// 备注里的 `uid=`。在线登录写入；手填渠道可以不带，对话头就省略 X-User-Id。
pub fn note_uid(note: &str) -> Option<&str> {
    note.split_whitespace()
        .find_map(|p| p.strip_prefix("uid="))
        .filter(|s| !s.is_empty())
}

impl ChannelAdapter for WorkBuddyAdapter {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn label(&self) -> &'static str {
        "WorkBuddy（国内）"
    }

    fn is_proxy_app(&self) -> bool {
        true
    }

    fn oauth_managed(&self) -> bool {
        true
    }

    fn description(&self) -> &'static str {
        "腾讯 WorkBuddy / CodeBuddy 国内订阅。在线登录或粘贴 refresh token。\
         对话走 https://www.workbuddy.cn/v2/chat/completions（OpenAI）。\
         个人号可签到、连登兑换、猫猫旅行和已完成的成长任务领奖。"
    }

    fn endpoint_path(&self, _protocol: Protocol) -> &'static str {
        CHAT_PATH
    }

    fn chat_url(&self, provider: &Provider, _protocol: Protocol) -> String {
        let configured = provider.openai_base_url.trim().trim_end_matches('/');
        let base = if configured.is_empty() {
            CN_BASE
        } else {
            configured
        };
        format!("{base}{CHAT_PATH}")
    }

    fn models_url(&self, base_url: &str, _protocol: Protocol) -> String {
        let base = base_url.trim().trim_end_matches('/');
        let base = if base.is_empty() { CN_BASE } else { base };
        format!("{base}/v3/config")
    }

    /// 发送前的修补:角色归一(developer 上游不收)、输出上限、恒为流式,然后是上游的
    /// 几道校验(提示词指纹、`tool_choice` 形态、工具 schema 写法,见 `sanitize` 模块)。
    fn prepare_request(&self, _provider: &Provider, _protocol: Protocol, body: &mut Value) {
        if let Some(msgs) = body.get_mut("messages").and_then(|m| m.as_array_mut()) {
            for msg in msgs {
                let developer = msg
                    .get("role")
                    .and_then(|r| r.as_str())
                    .is_some_and(|r| r.trim().eq_ignore_ascii_case("developer"));
                if developer {
                    msg["role"] = Value::String("system".into());
                }
            }
        }
        if body.get("max_tokens").is_none()
            && let Some(v) = body.get("max_completion_tokens").cloned()
        {
            body["max_tokens"] = v;
            body.as_object_mut()
                .map(|o| o.remove("max_completion_tokens"));
        }
        let model = body.get("model").and_then(|m| m.as_str()).unwrap_or("");
        if model.starts_with("gpt")
            && body
                .get("max_tokens")
                .and_then(|v| v.as_u64())
                .is_some_and(|n| n < 16)
        {
            body["max_tokens"] = Value::from(16);
        }
        body["stream"] = Value::Bool(true);
        if body.get("stream_options").is_none() {
            body["stream_options"] = serde_json::json!({ "include_usage": true });
        }
        sanitize::prepare(body);
    }

    fn extra_headers_for(
        &self,
        provider: Option<&Provider>,
        _protocol: Protocol,
        body: Option<&Value>,
    ) -> Vec<(&'static str, String)> {
        // 没有请求体的探测不带对话头族。健康检查走 /v2/chat/busy，不经过这里。
        if body.is_none() {
            return Vec::new();
        }
        let uid = provider.and_then(|p| note_uid(&p.note)).unwrap_or("");
        chat_headers(uid)
    }
}

fn chat_headers(uid: &str) -> Vec<(&'static str, String)> {
    let conv = uuid_v7ish();
    let req = uuid_v7ish();
    let msg = hex32();
    let trace = hex32();
    let span = hex32()[..16].to_string();
    let parent = hex32()[..16].to_string();
    let mut h = vec![
        ("Accept", "application/json".into()),
        ("X-Requested-With", "XMLHttpRequest".into()),
        ("X-Product", "SaaS".into()),
        ("X-Private-Data", "false".into()),
        ("X-CodeBuddy-Request", "1".into()),
        ("X-Agent-Runtime", "local-agent".into()),
        ("X-Agent-Type", "main".into()),
        ("X-Agent-Intent", "craft".into()),
        ("X-Agent-Purpose", "conversation".into()),
        ("X-IDE-Name", "WorkBuddy".into()),
        ("X-IDE-Type", "WorkBuddy".into()),
        ("X-IDE-Version", CLIENT_VERSION.into()),
        ("X-Client-Version", CLIENT_VERSION.into()),
        ("X-Client-Platform", "windows".into()),
        ("X-Client-Product", "WorkBuddy".into()),
        ("X-Domain", "www.workbuddy.cn".into()),
        ("User-Agent", chat_ua()),
        ("X-Stainless-Lang", "js".into()),
        ("X-Stainless-Package-Version", "6.25.0".into()),
        ("X-Stainless-OS", "Windows".into()),
        ("X-Stainless-Arch", "x64".into()),
        ("X-Stainless-Runtime", "node".into()),
        ("X-Stainless-Runtime-Version", "v22.21.1".into()),
        ("X-Stainless-Retry-Count", "0".into()),
        ("X-Conversation-ID", conv.clone()),
        ("X-Conversation-Request-ID", req.clone()),
        ("X-Conversation-Message-ID", msg.clone()),
        ("X-Request-ID", msg),
        ("X-Root-Request-ID", req.clone()),
        ("X-Trace-ID", trace.clone()),
        ("X-B3-TraceId", trace.clone()),
        ("X-B3-SpanId", span.clone()),
        ("X-B3-ParentSpanId", parent.clone()),
        ("X-B3-Sampled", "1".into()),
        ("b3", format!("{trace}-{span}-1-{parent}")),
        ("traceparent", format!("00-{trace}-{span}-01")),
        ("acp-connection-id", uuid_v7ish()),
        (
            "baggage",
            format!(
                "buddyId=,buddyName=,codebuddy.session_id={conv},codebuddy.conversation_request_id={req}"
            ),
        ),
    ];
    if !uid.is_empty() {
        h.push(("X-User-Id", uid.to_string()));
    }
    h
}

fn hex32() -> String {
    static N: AtomicU64 = AtomicU64::new(1);
    let n = N.fetch_add(1, Ordering::Relaxed) as u128;
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{:032x}",
        t ^ (n << 17) ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15)
    )
}

/// 36 字符、版本位为 7 的标识。上游把缺 X-Conversation-ID 当成 400。
fn uuid_v7ish() -> String {
    let h = hex32();
    let mut c: Vec<char> = h.chars().collect();
    if c.len() >= 13 {
        c[12] = '7';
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

#[cfg(test)]
mod tests {
    use super::*;

    fn blank() -> Provider {
        crate::provider::tests::bare_provider()
    }

    #[test]
    fn registry_is_cn_oauth_not_experimental() {
        let reg = crate::registry();
        let a = reg.resolve(KIND);
        assert_eq!(a.kind(), KIND);
        assert!(reg.proxy_kinds().contains(&KIND));
        assert!(a.oauth_managed());
        assert!(!a.experimental());
        assert!(a.chat_url(&blank(), Protocol::OpenAi).ends_with(CHAT_PATH));
    }

    #[test]
    fn prepare_forces_stream_and_rewrites_developer() {
        let mut body = serde_json::json!({
            "model": "gpt-5.4",
            "max_completion_tokens": 4,
            "messages": [{"role": "developer", "content": "hi"}]
        });
        WorkBuddyAdapter.prepare_request(&blank(), Protocol::OpenAi, &mut body);
        assert_eq!(body["stream"], true);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["max_tokens"], 16);
        assert!(body.get("max_completion_tokens").is_none());
    }

    #[test]
    fn chat_headers_include_conversation_trio() {
        let h = chat_headers("u1");
        let keys: Vec<_> = h.iter().map(|(k, _)| *k).collect();
        assert!(keys.contains(&"X-Conversation-ID"));
        assert!(keys.contains(&"X-Conversation-Request-ID"));
        assert!(keys.contains(&"X-CodeBuddy-Request"));
        assert!(h.iter().any(|(k, v)| *k == "X-User-Id" && v == "u1"));
        assert!(!keys.contains(&"X-Refresh-Token"));
    }
}
