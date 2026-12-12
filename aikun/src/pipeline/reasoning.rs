//! 思考模式工具调用的 `reasoning_content` 回填。
//!
//! DeepSeek 的思考模式 + 工具调用有一条硬规矩:每一轮里模型输出的
//! `reasoning_content` 必须连同 `tool_calls` 一起传回来,缺了直接 400
//! (`The reasoning_content in the thinking mode must be passed back to the
//! API.`)。很多客户端做不到——它们按 Anthropic / Responses 协议对话,不认识
//! 这个字段:网关把上游的推理转成了 thinking 块,客户端未必原样带回来。2026-12-10
//! ~ 12-11 实录:Anthropic 协议的客户端走 DeepSeek,同一个工具循环连续 7 次
//! 400,整个对话卡死。
//!
//! 做法:上游(OpenAI 形状)的响应里同时出现了 `reasoning_content` 和工具调用,
//! 就按 `tool_call.id` 把这段推理记在内存里(有时限、有条数上限、按渠道隔离);
//! 之后的请求发给同一个上游时,带 `tool_calls` 却没有 `reasoning_content` 的
//! assistant 消息按 id 补回去。客户端自己带回来的照旧优先,网关只补缺的。
//!
//! 只对"明确要这个字段"的上游生效:DeepSeek 官方域名,或者已经被上游用那句
//! 400 教育过的渠道——不给不认识这个字段的上游凭空塞参数。

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use aikun_channels::Provider;
use aikun_protocol::{Protocol, SseEvent};
use serde_json::Value;

/// 记住的推理保留多久:工具循环一轮通常几秒到几分钟,留足余量。
const TTL: Duration = Duration::from_secs(30 * 60);
/// 最多记多少个工具调用(每个都带着完整的推理文本,不能没有上限)。
const MAX_ENTRIES: usize = 4096;
/// 上游拒绝请求时的字样(各家中转的写法略有出入,只认关键字)。
const REQUIRED_HINT: &str = "reasoning_content";

#[derive(Debug, Clone)]
struct Entry {
    /// 产生这次工具调用的渠道:tool_call id 只在同一个上游内有意义,换渠道不认。
    provider_id: String,
    reasoning: String,
    expires: Instant,
}

#[derive(Debug, Default)]
struct State {
    entries: HashMap<String, Entry>,
    /// 被上游用 `reasoning_content` 的 400 拒绝过的渠道(域名规则之外的补充)。
    learned: HashSet<String>,
}

/// 进程内的推理记忆。重启即清空:清空之后的第一轮补不回来,会像修复前一样
/// 收到上游的 400,再往后就正常了。
#[derive(Debug, Default)]
pub(crate) struct ReasoningStore {
    state: Mutex<State>,
}

impl ReasoningStore {
    /// 全局实例(网关只有一个进程,各请求之间要共享)。
    pub(crate) fn shared() -> &'static Self {
        static SHARED: OnceLock<ReasoningStore> = OnceLock::new();
        SHARED.get_or_init(Self::default)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn remember(&self, provider_id: &str, ids: &[String], reasoning: &str) {
        if reasoning.trim().is_empty() || ids.is_empty() {
            return;
        }
        let mut state = self.lock();
        let now = Instant::now();
        if state.entries.len() + ids.len() > MAX_ENTRIES {
            // 先清过期的;还满就淘汰最早到期的一半。
            state.entries.retain(|_, e| e.expires > now);
            if state.entries.len() + ids.len() > MAX_ENTRIES {
                let mut by_expiry: Vec<(String, Instant)> = state
                    .entries
                    .iter()
                    .map(|(k, e)| (k.clone(), e.expires))
                    .collect();
                by_expiry.sort_by_key(|(_, t)| *t);
                for (k, _) in by_expiry.into_iter().take(MAX_ENTRIES / 2) {
                    state.entries.remove(&k);
                }
            }
        }
        for id in ids {
            state.entries.insert(
                id.clone(),
                Entry {
                    provider_id: provider_id.to_string(),
                    reasoning: reasoning.to_string(),
                    expires: now + TTL,
                },
            );
        }
    }

    fn lookup(&self, provider_id: &str, id: &str) -> Option<String> {
        let mut state = self.lock();
        let e = state.entries.get(id)?;
        if e.expires <= Instant::now() {
            state.entries.remove(id);
            return None;
        }
        (e.provider_id == provider_id).then(|| e.reasoning.clone())
    }

    /// 记下"这个上游要 `reasoning_content`"。
    fn note_required(&self, provider_id: &str) {
        if self.lock().learned.insert(provider_id.to_string()) {
            tracing::info!(
                "Upstream requires reasoning_content to be passed back with tool calls; \
                 remembering it for this provider (id={provider_id})"
            );
        }
    }

    fn requires(&self, provider_id: &str, base_url: &str) -> bool {
        host_is_deepseek(base_url) || self.lock().learned.contains(provider_id)
    }

    /// 给发给上游的 chat 请求补 `reasoning_content`,返回补了几条消息。
    fn restore_for(&self, provider_id: &str, base_url: &str, body: &mut Value) -> usize {
        if !self.requires(provider_id, base_url) {
            return 0;
        }
        // 明确关了思考的请求不补:上游在非思考模式下用不到它。
        if body["thinking"]["type"].as_str() == Some("disabled") {
            return 0;
        }
        let Some(messages) = body["messages"].as_array_mut() else {
            return 0;
        };
        let mut patched = 0;
        // 只看最后一轮(最后一条 user 消息之后):更早几轮的推理上游本来就不看,
        // 也不必为了它们把请求体撑大。
        for msg in messages.iter_mut().rev() {
            match msg["role"].as_str() {
                Some("user") => break,
                Some("assistant") => {}
                _ => continue,
            }
            let has_calls = msg["tool_calls"]
                .as_array()
                .is_some_and(|tcs| !tcs.is_empty());
            if !has_calls {
                continue;
            }
            // 客户端自己带回来了:原样保留,不覆盖。
            if msg["reasoning_content"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
            {
                continue;
            }
            let found = msg["tool_calls"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|tc| tc["id"].as_str())
                .find_map(|id| self.lookup(provider_id, id));
            let Some(reasoning) = found else {
                continue;
            };
            if let Some(obj) = msg.as_object_mut() {
                obj.insert("reasoning_content".into(), Value::String(reasoning));
                patched += 1;
            }
        }
        patched
    }
}

/// 从地址里取主机名(小写;去掉端口与 userinfo)。
fn host_of(base_url: &str) -> String {
    let rest = base_url.split("://").nth(1).unwrap_or(base_url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = authority.rsplit('@').next().unwrap_or(authority);
    host.split(':')
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn host_is_deepseek(base_url: &str) -> bool {
    let host = host_of(base_url);
    host == "deepseek.com" || host.ends_with(".deepseek.com")
}

/// 给发往上游的 chat 请求体补 `reasoning_content`(见模块文档),返回补了几条。
pub(crate) fn restore(provider: &Provider, body: &mut Value) -> usize {
    ReasoningStore::shared().restore_for(
        &provider.id,
        aikun_channels::base_url_for(provider, Protocol::OpenAi),
        body,
    )
}

/// 上游用 4xx 拒了请求、且话里提到 `reasoning_content`:记住这个渠道要它。
pub(crate) fn note_required_if_rejected(provider_id: &str, status: u16, error_body: &Value) {
    if (400..500).contains(&status) && error_body.to_string().contains(REQUIRED_HINT) {
        ReasoningStore::shared().note_required(provider_id);
    }
}

/// 非流式响应:一条 chat.completion JSON,`choices[].message` 里同时有推理和
/// 工具调用就记下来。
pub(crate) fn capture_message(protocol: Protocol, provider_id: &str, completion: &Value) {
    capture_into(ReasoningStore::shared(), protocol, provider_id, completion);
}

fn capture_into(store: &ReasoningStore, protocol: Protocol, provider_id: &str, completion: &Value) {
    if protocol != Protocol::OpenAi {
        return;
    }
    for choice in completion["choices"].as_array().into_iter().flatten() {
        let mut capture = ReasoningCapture::default();
        capture.feed_message(&choice["message"]);
        capture.commit_to(store, provider_id);
    }
}

/// 一次流式响应的采集器:喂上游的 SSE 事件,结束时 [`Self::commit`]。
#[derive(Debug, Default)]
pub(crate) struct ReasoningCapture {
    reasoning: String,
    ids: Vec<String>,
}

impl ReasoningCapture {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 喂一条上游事件(OpenAI chat 形状;看不懂的形状什么都不记)。
    pub(crate) fn feed(&mut self, ev: &SseEvent) {
        if ev.data.trim() == "[DONE]" {
            return;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(&ev.data) else {
            return;
        };
        for choice in chunk["choices"].as_array().into_iter().flatten() {
            self.feed_message(&choice["delta"]);
        }
    }

    fn feed_message(&mut self, delta: &Value) {
        if let Some(text) = delta["reasoning_content"].as_str()
            && !text.is_empty()
        {
            self.reasoning.push_str(text);
        }
        for tc in delta["tool_calls"].as_array().into_iter().flatten() {
            if let Some(id) = tc["id"].as_str()
                && !id.is_empty()
                && !self.ids.iter().any(|known| known == id)
            {
                self.ids.push(id.to_string());
            }
        }
    }

    /// 流正常结束:推理与工具调用都齐才记(半截的推理不如不记)。
    pub(crate) fn commit(self, provider_id: &str) {
        self.commit_to(ReasoningStore::shared(), provider_id);
    }

    fn commit_to(self, store: &ReasoningStore, provider_id: &str) {
        store.remember(provider_id, &self.ids, &self.reasoning);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sse(data: &str) -> SseEvent {
        SseEvent {
            event: None,
            data: data.to_string(),
        }
    }

    /// 上游一次"思考后调用工具"的流。
    fn thinking_tool_call_stream(id: &str) -> Vec<SseEvent> {
        vec![
            sse(r#"{"choices":[{"delta":{"role":"assistant","content":""}}]}"#),
            sse(r#"{"choices":[{"delta":{"reasoning_content":"need to "}}]}"#),
            sse(r#"{"choices":[{"delta":{"reasoning_content":"look it up"}}]}"#),
            sse(&format!(
                r#"{{"choices":[{{"delta":{{"tool_calls":[{{"index":0,"id":"{id}","type":"function","function":{{"name":"f","arguments":""}}}}]}}}}]}}"#
            )),
            sse(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{}"}}]}}]}"#,
            ),
            sse(r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#),
            sse("[DONE]"),
        ]
    }

    /// 让 `store` 记下 `id` 这次工具调用的推理(走与线上一致的采集路径)。
    fn record(store: &ReasoningStore, provider_id: &str, id: &str) {
        let mut capture = ReasoningCapture::new();
        for ev in thinking_tool_call_stream(id) {
            capture.feed(&ev);
        }
        capture.commit_to(store, provider_id);
    }

    /// 客户端按 Anthropic 协议发回的下一轮(没有 thinking 块),经协议转换后
    /// 发给 OpenAI 形状上游的请求体。
    fn follow_up_without_reasoning(id: &str) -> Value {
        json!({
            "model": "deepseek-flash",
            "stream": true,
            "messages": [
                {"role": "user", "content": "what is the weather"},
                {"role": "assistant", "content": "", "tool_calls": [
                    {"id": id, "type": "function", "function": {"name": "f", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": id, "content": "sunny"}
            ]
        })
    }

    const DEEPSEEK: &str = "https://api.deepseek.com";

    /// 主机名判断:DeepSeek 官方域名才算,端口 / 路径 / 大小写不影响。
    #[test]
    fn detects_deepseek_hosts() {
        for url in [
            "https://api.deepseek.com",
            "https://api.deepseek.com/v1",
            "https://API.DEEPSEEK.COM/",
            "https://api.deepseek.com:443/v1",
            "http://user:pw@beta.deepseek.com/v1",
            "https://deepseek.com",
        ] {
            assert!(host_is_deepseek(url), "{url}");
        }
        for url in [
            "https://api.openai.com/v1",
            "https://notdeepseek.com",
            "https://deepseek.com.evil.example/v1",
            "",
        ] {
            assert!(!host_is_deepseek(url), "{url}");
        }
    }

    /// 核心场景:上游思考后调用了工具,下一轮客户端没把推理带回来——按
    /// tool_call id 补上;其它字段不动。
    #[test]
    fn restores_reasoning_for_tool_call_messages() {
        let store = ReasoningStore::default();
        record(&store, "p-deepseek", "call_1");

        let mut body = follow_up_without_reasoning("call_1");
        let patched = store.restore_for("p-deepseek", DEEPSEEK, &mut body);
        assert_eq!(patched, 1);
        assert_eq!(
            body["messages"][1]["reasoning_content"],
            "need to look it up"
        );
        assert_eq!(body["messages"][1]["tool_calls"][0]["id"], "call_1");
        assert_eq!(body["messages"][1]["content"], "");
        assert_eq!(body["messages"][2]["tool_call_id"], "call_1");
        // 更早的消息与顶层字段不动
        assert!(body["messages"][0]["reasoning_content"].is_null());
        assert_eq!(body["stream"], true);
    }

    /// 客户端自己带回来了:不覆盖。
    #[test]
    fn keeps_client_provided_reasoning() {
        let store = ReasoningStore::default();
        record(&store, "p-deepseek", "call_1");

        let mut body = follow_up_without_reasoning("call_1");
        body["messages"][1]["reasoning_content"] = json!("the client's own copy");
        assert_eq!(store.restore_for("p-deepseek", DEEPSEEK, &mut body), 0);
        assert_eq!(
            body["messages"][1]["reasoning_content"],
            "the client's own copy"
        );
    }

    /// 不认识这个字段的上游不补;被它的 400 教育过之后才补。
    #[test]
    fn only_applies_to_deepseek_or_providers_that_asked_for_it() {
        let store = ReasoningStore::default();
        record(&store, "p-relay", "call_1");

        let mut body = follow_up_without_reasoning("call_1");
        assert_eq!(
            store.restore_for("p-relay", "https://relay.example/v1", &mut body),
            0
        );
        assert!(body["messages"][1]["reasoning_content"].is_null());

        store.note_required("p-relay");
        assert_eq!(
            store.restore_for("p-relay", "https://relay.example/v1", &mut body),
            1
        );
        assert_eq!(
            body["messages"][1]["reasoning_content"],
            "need to look it up"
        );
    }

    /// tool_call id 只在同一个渠道内有效;不认识的 id 补不出来。
    #[test]
    fn entries_are_scoped_to_their_provider() {
        let store = ReasoningStore::default();
        record(&store, "p-deepseek", "call_1");

        let mut body = follow_up_without_reasoning("call_1");
        assert_eq!(
            store.restore_for("p-other", DEEPSEEK, &mut body),
            0,
            "另一个渠道不认这个 id"
        );
        assert!(body["messages"][1]["reasoning_content"].is_null());

        let mut body = follow_up_without_reasoning("call_unknown");
        assert_eq!(store.restore_for("p-deepseek", DEEPSEEK, &mut body), 0);
    }

    /// 明确关掉思考的请求不补;更早几轮(最后一条 user 消息之前)不补。
    #[test]
    fn skips_disabled_thinking_and_earlier_turns() {
        let store = ReasoningStore::default();
        record(&store, "p-deepseek", "call_old");
        record(&store, "p-deepseek", "call_new");

        let mut body = json!({
            "thinking": {"type": "disabled"},
            "messages": [
                {"role": "assistant", "content": "", "tool_calls": [
                    {"id": "call_old", "type": "function", "function": {"name": "f", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_old", "content": "old"},
                {"role": "user", "content": "next question"},
                {"role": "assistant", "content": "", "tool_calls": [
                    {"id": "call_new", "type": "function", "function": {"name": "f", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "call_new", "content": "new"}
            ]
        });
        assert_eq!(store.restore_for("p-deepseek", DEEPSEEK, &mut body), 0);
        assert!(
            body["messages"][3]["reasoning_content"].is_null(),
            "关了思考就不补"
        );

        body.as_object_mut().unwrap().remove("thinking");
        assert_eq!(store.restore_for("p-deepseek", DEEPSEEK, &mut body), 1);
        assert_eq!(
            body["messages"][3]["reasoning_content"],
            "need to look it up"
        );
        assert!(
            body["messages"][0]["reasoning_content"].is_null(),
            "更早的轮次不补"
        );
    }

    /// 非流式响应:推理与工具调用齐全才记;按 Anthropic 形状来的响应不算;
    /// 只有推理没有工具调用(无从归属)、流半截的,都不记。
    #[test]
    fn captures_non_stream_and_ignores_incomplete_responses() {
        let store = ReasoningStore::default();
        capture_into(
            &store,
            Protocol::OpenAi,
            "p-deepseek",
            &json!({"choices": [{"message": {
                "role": "assistant", "reasoning_content": "think",
                "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}}]
            }}]}),
        );
        capture_into(
            &store,
            Protocol::Anthropic,
            "p-deepseek",
            &json!({"choices": [{"message": {
                "reasoning_content": "think", "tool_calls": [{"id": "c2"}]
            }}]}),
        );
        capture_into(
            &store,
            Protocol::OpenAi,
            "p-deepseek",
            &json!({"choices": [{"message": {"reasoning_content": "think", "content": "hi"}}]}),
        );
        let mut partial = ReasoningCapture::new();
        partial.feed(&sse(
            r#"{"choices":[{"delta":{"reasoning_content":"orphan"}}]}"#,
        ));
        partial.commit_to(&store, "p-deepseek");

        assert_eq!(
            store.restore_for(
                "p-deepseek",
                DEEPSEEK,
                &mut follow_up_without_reasoning("c1")
            ),
            1
        );
        assert_eq!(
            store.restore_for(
                "p-deepseek",
                DEEPSEEK,
                &mut follow_up_without_reasoning("c2")
            ),
            0
        );
        assert!(!store.lock().entries.is_empty());
    }

    /// 线上入口:4xx 且话里提到 reasoning_content 才算;5xx / 无关的 4xx 不算。
    #[test]
    fn rejection_hint_is_narrow() {
        let hint = |status: u16, body: &str| {
            (400..500).contains(&status)
                && serde_json::from_str::<Value>(body)
                    .unwrap()
                    .to_string()
                    .contains(REQUIRED_HINT)
        };
        assert!(hint(
            400,
            r#"{"error":{"message":"The `reasoning_content` in the thinking mode must be passed back to the API."}}"#
        ));
        assert!(!hint(
            500,
            r#"{"error":{"message":"reasoning_content blew up"}}"#
        ));
        assert!(!hint(400, r#"{"error":{"message":"bad model"}}"#));
        assert!(!hint(502, r#"{"error":{"message":"reasoning_content"}}"#));
    }

    /// 条数上限:记满之后最早的被淘汰,不会无限长。
    #[test]
    fn evicts_when_full() {
        let store = ReasoningStore::default();
        for i in 0..(MAX_ENTRIES + 100) {
            store.remember("p", &[format!("call{i}")], "r");
        }
        let len = store.lock().entries.len();
        assert!(len <= MAX_ENTRIES, "{len}");
    }
}
