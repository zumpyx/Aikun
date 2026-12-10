//! Qoder 国内版（`qoder.com.cn` / `gateway.qoder.com.cn`）。
//!
//! 上游对话不是裸 OpenAI：请求体要按官方字母表编码，并带 COSY 签名，响应是
//! 包了一层 `statusCodeValue` 的 SSE。编码和签名在二进制侧完成；这里只决定
//! 地址，并把信封拆回标准 chunk。国际站 `qoder.com` 不在这里。

use aikun_protocol::{Protocol, SseEvent};
use serde_json::Value;

use crate::ChannelAdapter;
use crate::provider::Provider;

pub struct QoderAdapter;

pub const KIND: &str = "qoder";

pub const CN_GATEWAY: &str = "https://gateway.qoder.com.cn";
pub const CN_OPENAPI: &str = "https://openapi.qoder.com.cn";
pub const CN_SITE: &str = "https://qoder.com.cn";

pub const CHAT_QUERY: &str = "/algo/api/v2/service/pro/sse/agent_chat_generation?FetchKeys=llm_model_result&AgentId=agent_common&Encode=1";

/// 签名覆盖的 path（去掉 `/algo` 前缀，不含查询串）。
pub const CHAT_SIGN_PATH: &str = "/api/v2/service/pro/sse/agent_chat_generation";
pub const MODELS_SIGN_PATH: &str = "/api/v2/model/list";

/// 登录建出的渠道 / 新建态拉模型给的内置目录(展示名)。二进制侧的模型目录
/// (`aikun::channel::qoder::CATALOG`)靠展示名解析,那边新增模型时这里要跟上。
pub const DEFAULT_MODELS: &[&str] = &[
    "Qwen3.8-Max",
    "Qwen3.8-Flash",
    "Qwen3.7-Max",
    "Qwen3.7-Plus",
    "Qwen3.7-Flash",
    "DeepSeek-V4-Pro",
    "DeepSeek-Flash",
    "GLM-5.3",
    "GLM-5.3-Flash",
    "GLM-5.2",
    "Kimi-K3",
    "Kimi-K2.8-Preview",
    "MiniMax-M2.7",
    "QoDuck",
    "Auto",
];

impl ChannelAdapter for QoderAdapter {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn label(&self) -> &'static str {
        "Qoder（国内）"
    }

    fn is_proxy_app(&self) -> bool {
        true
    }

    fn oauth_managed(&self) -> bool {
        true
    }

    fn description(&self) -> &'static str {
        "Qoder 国内订阅。在线登录，或粘贴 drt- refresh token / pt- 个人令牌。\
         对话经 gateway.qoder.com.cn 的 COSY 签名通道。\
         活动只领取已经可领的积分、兑换码和 Pro 包，不代做桌面任务。"
    }

    fn chat_url(&self, provider: &Provider, _protocol: Protocol) -> String {
        format!("{}{CHAT_QUERY}", gateway_for(&provider.openai_base_url))
    }

    fn models_url(&self, base_url: &str, _protocol: Protocol) -> String {
        format!("{}/algo/api/v2/model/list?Encode=1", gateway_for(base_url))
    }

    /// 鉴权头由 COSY 签名整组替换，不用渠道行里的 refresh token 当 Bearer。
    fn auth_headers(&self, _api_key: &str, _protocol: Protocol) -> Vec<(&'static str, String)> {
        Vec::new()
    }

    fn normalize_stream_event(&self, _protocol: Protocol, event: &mut SseEvent) {
        unwrap_envelope(&mut event.data);
    }

    fn normalize_response(&self, _protocol: Protocol, body: &mut Value) {
        // 非流式路径在二进制侧先把 SSE 折成标准 completion。这里只处理
        // 上游直接回了单帧信封 JSON 的情况。
        if let Some(inner) = envelope_inner(body) {
            *body = inner;
        }
    }
}

/// 对话 / 模型目录用的网关根：渠道行填了 `qoder.com.cn` 下的地址就用它，否则官方
/// 网关（本适配器只接国内站，别的域名按未填处理）。
pub fn gateway_for(configured_base: &str) -> &str {
    let configured = configured_base.trim().trim_end_matches('/');
    if configured.is_empty() || !configured.contains("qoder.com.cn") {
        CN_GATEWAY
    } else {
        configured
    }
}

/// 把一帧 `data:` 从信封换成内层 OpenAI chunk。不是信封就原样留下。
pub fn unwrap_envelope(data: &mut String) {
    let trimmed = data.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return;
    }
    let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
        return;
    };
    if v.get("body").is_none() && v.get("statusCodeValue").is_none() {
        return;
    }
    if !status_ok(&v) {
        *data = serde_json::json!({
            "error": { "message": envelope_message(&v), "type": "api_error" }
        })
        .to_string();
        return;
    }
    if let Some(body) = v.get("body").and_then(|b| b.as_str()) {
        *data = body.to_string();
    }
}

fn envelope_inner(body: &Value) -> Option<Value> {
    if body.get("body").is_none() && body.get("statusCodeValue").is_none() {
        return None;
    }
    if !status_ok(body) {
        return Some(serde_json::json!({
            "error": { "message": envelope_message(body), "type": "api_error" }
        }));
    }
    let inner = body.get("body")?.as_str()?;
    serde_json::from_str(inner).ok()
}

/// 出错信封里给用户看的一句话：`body` 是字符串就是它，是对象就带上它的
/// `code` / `msg` / `message`，都没有再回整段（截断）。
fn envelope_message(v: &Value) -> String {
    let body = &v["body"];
    if let Some(s) = body.as_str() {
        return s.chars().take(300).collect();
    }
    for key in ["msg", "message", "error"] {
        if let Some(s) = body[key].as_str().filter(|s| !s.is_empty()) {
            let code = body["code"].as_i64().unwrap_or(0);
            return if code != 0 {
                format!("上游 {code}: {s}")
            } else {
                s.chars().take(300).collect()
            };
        }
    }
    let raw = v.to_string();
    raw.chars().take(300).collect()
}

fn status_ok(v: &Value) -> bool {
    match v.get("statusCodeValue") {
        None => true,
        Some(Value::Number(n)) => n.as_i64() == Some(200) || n.as_u64() == Some(200),
        Some(Value::String(s)) => s == "200",
        Some(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_is_cn_oauth_not_experimental() {
        let reg = crate::registry();
        let a = reg.resolve(KIND);
        assert!(a.oauth_managed());
        assert!(!a.experimental());
        assert!(reg.proxy_kinds().contains(&KIND));
        let url = a.chat_url(&crate::provider::tests::bare_provider(), Protocol::OpenAi);
        assert!(url.starts_with(CN_GATEWAY));
        assert!(url.contains("Encode=1"));
    }

    #[test]
    fn envelope_becomes_inner_chunk() {
        let mut data =
            r#"{"headers":{},"body":"{\"id\":\"c\",\"choices\":[]}","statusCodeValue":200}"#
                .to_string();
        unwrap_envelope(&mut data);
        assert!(data.contains("\"id\":\"c\""));
        let mut done = r#"{"body":"[DONE]"}"#.to_string();
        unwrap_envelope(&mut done);
        assert_eq!(done, "[DONE]");
        let mut bad = r#"{"statusCodeValue":418,"body":"queued"}"#.to_string();
        unwrap_envelope(&mut bad);
        assert!(bad.contains("queued"));
    }

    #[test]
    fn gateway_follows_cn_rows_only() {
        assert_eq!(gateway_for(""), CN_GATEWAY);
        assert_eq!(gateway_for("https://example.com"), CN_GATEWAY);
        assert_eq!(
            gateway_for("https://gateway.qoder.com.cn/"),
            "https://gateway.qoder.com.cn"
        );
    }

    #[test]
    fn envelope_error_surfaces_object_body() {
        let mut data =
            r#"{"statusCodeValue":429,"body":{"code":1310,"msg":"quota exhausted"}}"#.to_string();
        unwrap_envelope(&mut data);
        assert!(
            data.contains("1310") && data.contains("quota exhausted"),
            "{data}"
        );
    }
}
