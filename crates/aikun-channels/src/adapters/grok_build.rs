//! Grok Build 渠道适配器(官方订阅通道 `https://cli-chat-proxy.grok.com/v1`)。
//!
//! 对照 xai-org/grok-build(HEAD 2bdd1d6a)与 chenyme/grok2api(8535932):
//! * 三种形态同一 base:`/chat/completions`、`/messages`、`/responses`
//!   (xai-grok-sampler/src/client.rs:1-12);base 已含版本段 `v1`,走默认
//!   的端点路径,`build_api_url` 不会再补 `/v1`。
//! * 鉴权**只发 `Authorization: Bearer <access token>`**:官方 sampler 的
//!   `AuthScheme` 默认 Bearer(client.rs:20-24、528-540),shell 对代理
//!   一律取默认值;官方对 `/messages` 也不带 `anthropic-version`、不带
//!   `x-api-key`。
//! * 代理必需头(xai-grok-shell/src/agent/proxy_headers.rs:1-33):
//!   `X-XAI-Token-Auth: xai-grok-cli`、`x-authenticateresponse`、
//!   `x-grok-client-version`(**缺 → 426 版本门禁**)、
//!   `x-grok-client-identifier`、`x-grok-client-mode`(官方 headless 值)。
//! * 每请求头族(sampler/client.rs:54-89):`x-grok-req-id`(新 UUID)、
//!   `x-grok-model-override`(请求体 model)、`x-grok-agent-id`(进程级稳定);
//!   会话族 `x-grok-session-id` / `x-grok-conv-id` 由请求体**稳定派生**
//!   (见 [`GrokBuildAdapter::extra_headers_for`])。
//! * 渠道的 `api_key` 存 OAuth refresh token;access token 由二进制侧的
//!   凭证管理器在发送前换好(channel/oauth.rs),本适配器只认 Bearer 值。

use std::sync::OnceLock;

use aikun_protocol::Protocol;
use serde_json::Value;

use crate::ChannelAdapter;
use crate::provider::Provider;
use crate::uuid::{derived_uuid, random_uuid};

pub struct GrokBuildAdapter;

pub const KIND: &str = "grok-build";

pub const BASE: &str = "https://cli-chat-proxy.grok.com/v1";

/// 代理的版本门禁(缺头 → 426)。跟随第三方实现里生产验证过的当前版本线
/// (chenyme/grok2api `RecommendedBuildClientVersion`);官方开源仓库的
/// Cargo 版本是发布管线注入前的占位值,不作依据。门禁抬高时改这里。
pub const CLIENT_VERSION: &str = "1.0.60";

/// `x-grok-client-identifier`(官方 sampler 的进程级回退值,client.rs:47-48)。
pub const CLIENT_IDENTIFIER: &str = "grok-shell";

/// 目录拉取失败时的兜底模型(参考实现当前目录的对话模型;视频模型不算)。
pub const DEFAULT_MODELS: &[&str] = &[
    "grok-4.6",
    "grok-4.5",
    "grok-4",
    "grok-4.3",
    "grok-3",
    "grok-composer-2.5-fast",
];

/// 会话派生只取首条 user 消息的前多少个字符。
const SESSION_SEED_CHARS: usize = 512;

/// 进程级稳定 agent 标识:每请求随机会让上游的 agent 归因失稳。
fn agent_id() -> &'static str {
    static AGENT_ID: OnceLock<String> = OnceLock::new();
    AGENT_ID.get_or_init(random_uuid)
}

impl ChannelAdapter for GrokBuildAdapter {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn label(&self) -> &'static str {
        "Grok Build"
    }

    fn is_proxy_app(&self) -> bool {
        true
    }

    /// 渠道行 api_key 存 OAuth refresh token,access token 由凭证管理器换发。
    fn oauth_managed(&self) -> bool {
        true
    }

    fn description(&self) -> &'static str {
        "Grok Build 订阅反代(需 SuperGrok 或 X Premium+ 订阅)。API Key 填 OAuth \
         refresh token 或用在线登录,不要与官方 Grok CLI 共用同一份凭证(refresh \
         token 每次刷新都轮换,会互踢)。默认经代理出网,三种协议全开"
    }

    fn models_url(&self, base_url: &str, _protocol: Protocol) -> String {
        crate::url::build_api_url(base_url, "/models")
    }

    /// 三种协议都只发 Bearer;**不发 `x-api-key`**(官方 AuthScheme 默认)。
    fn auth_headers(&self, api_key: &str, _protocol: Protocol) -> Vec<(&'static str, String)> {
        vec![("Authorization", format!("Bearer {api_key}"))]
    }

    /// 无上下文形态:恒定头 + 每请求的 req-id。有渠道行与请求体时发送层
    /// 走 [`Self::extra_headers_for`](多出 model-override 与会话族)。
    fn extra_headers(&self, _protocol: Protocol) -> Vec<(&'static str, String)> {
        vec![
            ("X-XAI-Token-Auth", "xai-grok-cli".to_string()),
            (
                "x-authenticateresponse",
                "authenticate-response".to_string(),
            ),
            ("x-grok-client-version", CLIENT_VERSION.to_string()),
            ("x-grok-client-identifier", CLIENT_IDENTIFIER.to_string()),
            ("x-grok-client-mode", "headless".to_string()),
            (
                "User-Agent",
                format!("grok-shell/{CLIENT_VERSION} (linux; x86_64)"),
            ),
            ("x-grok-agent-id", agent_id().to_string()),
            ("x-grok-req-id", random_uuid()),
        ]
    }

    /// 一期不改请求体(标准协议直通)。
    fn prepare_request(&self, _provider: &Provider, _protocol: Protocol, _body: &mut Value) {}

    fn extra_headers_for(
        &self,
        provider: Option<&Provider>,
        protocol: Protocol,
        body: Option<&Value>,
    ) -> Vec<(&'static str, String)> {
        let mut headers = self.extra_headers(protocol);
        let Some(body) = body else {
            return headers;
        };
        // 模型覆盖头:有 model 才发(映射后的上游模型名,官方每请求都带)。
        if let Some(model) = body["model"]
            .as_str()
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            headers.push(("x-grok-model-override", model.to_string()));
        }
        // 会话族:**同一会话恒定、绝不每请求随机**——随机会话 id 会让上游
        // 按 session 聚合的 prompt cache 失效(cached_tokens 归零)。由首条
        // user 消息稳定派生:多轮对话追加消息时首条不变,整段会话同 id。
        // 掺入渠道 id:不同渠道的相同开场白不共用一个会话(渠道 id 在健康
        // 探测 / 拉模型等调用点缺席,但那时也没有请求体,不会走到这里)。
        if let Some(text) = first_user_text(body) {
            let seed = format!(
                "{}\n{text}",
                provider.map(|p| p.id.as_str()).unwrap_or_default()
            );
            let session = derived_uuid(&seed);
            headers.push(("x-grok-session-id", session.clone()));
            headers.push(("x-grok-conv-id", session));
        }
        headers
    }
}

/// 请求体首条 user 消息的纯文本(取前 [`SESSION_SEED_CHARS`] 个字符):
/// * OpenAI chat / Anthropic messages 的 `messages[]`:`content` 为字符串或
///   `{type:"text", text}` 块数组;
/// * Responses 的 `input`:字符串本身就是用户输入,条目数组的文本块是
///   `{type:"input_text", text}`。
///
/// 取不到(没有 user 消息、内容非文本)返回 None,调用方据此**不发**会话头。
pub(crate) fn first_user_text(body: &Value) -> Option<String> {
    let content_text = |content: &Value| -> Option<String> {
        match content {
            Value::String(s) => Some(s.clone()),
            Value::Array(blocks) => {
                let joined = blocks
                    .iter()
                    .filter(|b| matches!(b["type"].as_str(), Some("text" | "input_text")))
                    .filter_map(|b| b["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                (!joined.is_empty()).then_some(joined)
            }
            _ => None,
        }
    };
    let from_items = |items: &[Value]| -> Option<String> {
        items
            .iter()
            .find(|m| m["role"].as_str() == Some("user"))
            .and_then(|m| content_text(&m["content"]))
    };
    let text = match &body["messages"] {
        Value::Array(items) => from_items(items)?,
        _ => match &body["input"] {
            Value::String(s) => s.clone(),
            Value::Array(items) => from_items(items)?,
            _ => return None,
        },
    };
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.chars().take(SESSION_SEED_CHARS).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn provider() -> Provider {
        let mut p = crate::provider::tests::bare_provider();
        p.id = "chan-1".into();
        p.channel_kind = KIND.into();
        p.openai_base_url = BASE.into();
        p.anthropic_base_url = BASE.into();
        p
    }

    /// 按头名取值(大小写不敏感)。返回拥有所有权的串,便于对临时结果直接取。
    fn get(headers: &[(&'static str, String)], name: &str) -> Option<String> {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    }

    fn uuid_shaped(s: &str) -> bool {
        let parts: Vec<&str> = s.split('-').collect();
        parts.len() == 5
            && [8usize, 4, 4, 4, 12]
                .iter()
                .zip(&parts)
                .all(|(n, p)| p.len() == *n && p.chars().all(|c| c.is_ascii_hexdigit()))
    }

    fn session_of(a: &GrokBuildAdapter, p: &Provider, body: &Value) -> Option<String> {
        get(
            &a.extra_headers_for(Some(p), Protocol::OpenAi, Some(body)),
            "x-grok-session-id",
        )
    }

    /// base 已含版本段:三种协议的端点与模型列表都不再补 `/v1`。
    #[test]
    fn urls_keep_versioned_base() {
        let a = GrokBuildAdapter;
        let p = provider();
        for (proto, path) in [
            (Protocol::OpenAi, "/chat/completions"),
            (Protocol::Anthropic, "/messages"),
            (Protocol::Responses, "/responses"),
        ] {
            assert_eq!(a.endpoint_path(proto), path, "走默认端点路径");
            assert_eq!(a.chat_url(&p, proto), format!("{BASE}{path}"));
        }
        assert_eq!(
            a.models_url(BASE, Protocol::OpenAi),
            format!("{BASE}/models")
        );
        // 尾斜杠归一;自建反代没带版本段时照常补 /v1
        assert_eq!(
            a.models_url("https://proxy.example/v1/", Protocol::Anthropic),
            "https://proxy.example/v1/models"
        );
        assert_eq!(
            a.models_url("https://proxy.example", Protocol::Anthropic),
            "https://proxy.example/v1/models"
        );
        assert!(a.is_proxy_app());
        assert_eq!(a.kind(), "grok-build");
        assert_eq!(a.label(), "Grok Build");
        assert!(a.description().contains("refresh token"));
    }

    /// 鉴权头只有 Bearer:三种协议都不发 x-api-key / anthropic-version。
    #[test]
    fn auth_headers_are_bearer_only() {
        let a = GrokBuildAdapter;
        for proto in [Protocol::OpenAi, Protocol::Anthropic, Protocol::Responses] {
            let h = a.auth_headers("access-1", proto);
            assert_eq!(h.len(), 1, "{proto:?}: {h:?}");
            assert_eq!(h[0].0, "Authorization");
            assert_eq!(h[0].1, "Bearer access-1");
        }
    }

    /// 代理必需头(缺 x-grok-client-version → 426)+ 每请求 req-id + 进程级
    /// agent-id;一期不发的头确实不在清单里。
    #[test]
    fn extra_headers_constant_set() {
        let a = GrokBuildAdapter;
        let h = a.extra_headers_for(None, Protocol::OpenAi, None);
        for (name, want) in [
            ("X-XAI-Token-Auth", "xai-grok-cli"),
            ("x-authenticateresponse", "authenticate-response"),
            ("x-grok-client-version", CLIENT_VERSION),
            ("x-grok-client-identifier", "grok-shell"),
            ("x-grok-client-mode", "headless"),
            ("User-Agent", "grok-shell/1.0.60 (linux; x86_64)"),
        ] {
            assert_eq!(get(&h, name), Some(want.to_string()), "{name}");
        }
        assert_eq!(CLIENT_VERSION, "1.0.60", "版本常量与 UA 同源");
        let agent = get(&h, "x-grok-agent-id").expect("agent-id");
        assert_eq!(agent, agent_id(), "进程级稳定");
        let req = get(&h, "x-grok-req-id").expect("req-id");
        assert!(uuid_shaped(&req), "{req}");
        let again = a.extra_headers_for(None, Protocol::OpenAi, None);
        assert_ne!(
            get(&again, "x-grok-req-id"),
            Some(req),
            "每请求一个新 UUID(不缓存)"
        );
        // 没有请求体:不带 model-override 与会话族
        for absent in [
            "x-grok-model-override",
            "x-grok-session-id",
            "x-grok-conv-id",
        ] {
            assert!(get(&h, absent).is_none(), "{absent}");
        }
        // 旧钩子(无上下文)与带 None 的新钩子等价
        let legacy = a.extra_headers(Protocol::Anthropic);
        assert_eq!(legacy.len(), h.len());
        assert_eq!(
            get(&legacy, "x-grok-client-version"),
            get(&h, "x-grok-client-version")
        );
    }

    /// 一期明确不发的会话族头;model-override 取请求体的 model;会话 id 与
    /// conv-id 同值。
    #[test]
    fn model_override_and_session_headers() {
        let a = GrokBuildAdapter;
        let p = provider();
        let body =
            json!({"model": "grok-4.6", "messages": [{"role": "user", "content": "写一首诗"}]});
        let h = a.extra_headers_for(Some(&p), Protocol::OpenAi, Some(&body));
        assert_eq!(
            get(&h, "x-grok-model-override"),
            Some("grok-4.6".to_string())
        );
        let s = get(&h, "x-grok-session-id").expect("session-id");
        assert!(uuid_shaped(&s), "{s}");
        assert_eq!(
            get(&h, "x-grok-conv-id"),
            Some(s),
            "conv-id 与 session-id 同值"
        );
        for absent in [
            "x-grok-conv-group-id",
            "x-grok-turn-idx",
            "x-grok-user-id",
            "Idempotency-Key",
        ] {
            assert!(get(&h, absent).is_none(), "{absent}");
        }
        // 模型为空 / 缺失 / 非字符串时不发 model-override
        for b in [
            json!({"messages": []}),
            json!({"model": "", "messages": []}),
            json!({"model": 7}),
        ] {
            let h = a.extra_headers_for(Some(&p), Protocol::OpenAi, Some(&b));
            assert!(get(&h, "x-grok-model-override").is_none(), "{b}");
        }
    }

    /// 会话 id:同输入同值、不同输入不同值、格式是 UUID;多轮对话追加消息
    /// 时首条不变 → 整段会话同 id;渠道不同则不同。
    #[test]
    fn session_id_is_stable_per_conversation() {
        let a = GrokBuildAdapter;
        let p = provider();
        let turn1 =
            json!({"model": "grok-4", "messages": [{"role": "user", "content": "讲个笑话"}]});
        let turn2 = json!({"model": "grok-4", "messages": [
            {"role": "user", "content": "讲个笑话"},
            {"role": "assistant", "content": "好"},
            {"role": "user", "content": "再来一个"}
        ]});
        let s1 = session_of(&a, &p, &turn1).expect("有首条 user 消息");
        let s2 = session_of(&a, &p, &turn2).expect("有首条 user 消息");
        assert_eq!(s1, s2, "多轮对话首条不变,会话 id 恒定");
        assert!(uuid_shaped(&s1), "{s1}");
        assert_eq!(Some(s1.clone()), session_of(&a, &p, &turn1), "同输入同值");
        let other =
            json!({"model": "grok-4", "messages": [{"role": "user", "content": "讲个冷笑话"}]});
        let s3 = session_of(&a, &p, &other).unwrap();
        assert_ne!(s1, s3, "不同输入不同值");
        let mut p2 = provider();
        p2.id = "chan-2".into();
        let s4 = session_of(&a, &p2, &turn1).unwrap();
        assert_ne!(s1, s4, "不同渠道的相同开场白不共用会话");

        // 三种协议形态都取得到首条 user 文本(Responses 的 input / 块数组)
        for b in [
            json!({"model": "m", "input": "你好"}),
            json!({"model": "m", "input": [{"role": "user", "content": [{"type": "input_text", "text": "你好"}]}]}),
            json!({"model": "m", "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": [{"type": "text", "text": "你"}, {"type": "text", "text": "好"}]}
            ]}),
        ] {
            assert!(session_of(&a, &p, &b).is_some(), "{b}");
        }
        // 没有 user 文本(图片块 / 只有 assistant / 空白)就不发会话族
        for b in [
            json!({"model": "m", "messages": [{"role": "user", "content": [{"type": "image_url", "image_url": {"url": "x"}}]}]}),
            json!({"model": "m", "messages": [{"role": "assistant", "content": "hi"}]}),
            json!({"model": "m", "messages": [{"role": "user", "content": "   "}]}),
            json!({"model": "m"}),
        ] {
            let h = a.extra_headers_for(Some(&p), Protocol::OpenAi, Some(&b));
            assert!(get(&h, "x-grok-session-id").is_none(), "{b}");
            assert!(get(&h, "x-grok-conv-id").is_none(), "{b}");
        }
    }

    /// 会话派生只取前 512 字符:超长首句在第 512 字符之后的变化不换会话。
    #[test]
    fn session_seed_is_truncated() {
        let long: String = "字".repeat(600);
        let a = GrokBuildAdapter;
        let p = provider();
        let mk = |tail: &str| json!({"model": "m", "messages": [{"role": "user", "content": format!("{long}{tail}")}]});
        let s1 = session_of(&a, &p, &mk("甲")).unwrap();
        let s2 = session_of(&a, &p, &mk("乙")).unwrap();
        assert_eq!(s1, s2);
    }

    #[test]
    fn first_user_text_shapes() {
        assert_eq!(
            first_user_text(&json!({"input": "  hi "})),
            Some("hi".to_string())
        );
        assert_eq!(
            first_user_text(&json!({"messages": [{"role": "user", "content": "a"}]})),
            Some("a".to_string())
        );
        // messages 优先于 input(协议转换后的 chat / anthropic 形态)
        assert_eq!(
            first_user_text(&json!({"input": "x", "messages": [{"role": "user", "content": "a"}]})),
            Some("a".to_string())
        );
        assert_eq!(first_user_text(&json!({})), None);
        assert_eq!(first_user_text(&json!({"messages": "oops"})), None);
        let long: String = "x".repeat(1000);
        assert_eq!(
            first_user_text(&json!({"input": long}))
                .unwrap()
                .chars()
                .count(),
            512
        );
    }

    /// 注册表:类型合法、归入反代应用;兜底模型非空且无重复。
    #[test]
    fn registry_and_default_models() {
        let reg = crate::registry();
        assert!(reg.is_valid_kind(KIND));
        assert_eq!(reg.resolve(KIND).kind(), KIND);
        assert!(reg.proxy_kinds().contains(&KIND));
        assert!(reg.resolve(KIND).oauth_managed(), "凭证托管渠道");
        assert!(
            !reg.resolve("generic").oauth_managed(),
            "其余类型默认不托管"
        );
        assert!(!DEFAULT_MODELS.is_empty());
        let mut dup = DEFAULT_MODELS.to_vec();
        dup.sort();
        dup.dedup();
        assert_eq!(dup.len(), DEFAULT_MODELS.len());
    }
}
