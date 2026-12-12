//! chat 消息序列的工具调用结构归一化(作用于 OpenAI 枢纽格式的 `messages`)。
//!
//! OpenAI / DeepSeek / Anthropic 这些严格校验的上游对对话结构都有硬约束:
//! 1. 带 `tool_calls` 的 assistant 消息后面必须紧跟**每个** `id` 的 tool 消息
//!    (DeepSeek 的原话:`An assistant message with 'tool_calls' must be followed
//!    by tool messages responding to each 'tool_call_id'`);
//! 2. tool 消息必须是前面某个 tool_call 的回应。
//!
//! 客户端按别的协议(Anthropic / Responses)发来的对话不一定满足:用户中断了
//! 某次工具调用(只有调用、没有结果)、历史被裁剪过(结果还在、调用没了)、
//! 文本夹在调用与结果之间。协议转换是网关做的,产出的序列就得由网关保证
//! 合法——否则上游一个 400,整个对话卡死(2026-12-11 实录:Responses 客户端 →
//! DeepSeek,同一对话连续 4 次)。
//!
//! 规则(合法序列原样输出,一个字节不动):
//! * **调用没有结果**:后面来了新一轮调用、或者到了结尾,就补一条内容为
//!   [`MISSING_TOOL_OUTPUT`] 的 tool 消息;
//! * **结果找不到调用**:丢弃;
//! * **调用还没收齐结果就来了别的消息**:先压住,结果收齐(或判定悬空)后
//!   再按原顺序放出来。

use serde_json::{Value, json};

/// 给"没有结果的工具调用"补的 tool 消息内容。
pub const MISSING_TOOL_OUTPUT: &str = "[The tool call was interrupted before it returned a result]";

/// 把一组 chat 消息按上面的规则整理成合法序列。
pub fn normalize_tool_sequences(messages: Vec<Value>) -> Vec<Value> {
    let mut seq = ToolSequence::new();
    for msg in messages {
        seq.push(msg);
    }
    seq.finish()
}

/// 逐条喂入、最后 [`Self::finish`] 的构建器:协议转换边转边喂,不必先攒一个
/// `Vec` 再整理。
#[derive(Debug, Default)]
pub struct ToolSequence {
    messages: Vec<Value>,
    /// 已发出、还没收到结果的 tool_call id(保持发出顺序)。
    outstanding: Vec<String>,
    /// 调用没收齐结果时压住的消息。
    held: Vec<Value>,
}

impl ToolSequence {
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入一条 chat 消息。
    pub fn push(&mut self, msg: Value) {
        match msg["role"].as_str() {
            Some("assistant") => {
                let ids: Vec<String> = msg["tool_calls"]
                    .as_array()
                    .map(|tcs| {
                        tcs.iter()
                            .filter_map(|tc| tc["id"].as_str())
                            .filter(|id| !id.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                if ids.is_empty() {
                    self.push_other(msg);
                    return;
                }
                // 上一轮调用还挂着没结果的:到这里判定悬空。
                self.close_dangling();
                self.messages.push(msg);
                self.outstanding = ids;
            }
            Some("tool") => {
                // 没带 id 的 tool 消息上游同样不认,无法关联,丢弃。
                let Some(id) = msg["tool_call_id"].as_str() else {
                    return;
                };
                // 孤儿结果(或同一个 id 的第二份结果):丢弃。
                if let Some(i) = self.outstanding.iter().position(|o| o == id) {
                    self.outstanding.remove(i);
                    self.messages.push(msg);
                    if self.outstanding.is_empty() {
                        self.release_held();
                    }
                }
            }
            _ => self.push_other(msg),
        }
    }

    fn push_other(&mut self, msg: Value) {
        if self.outstanding.is_empty() {
            self.messages.push(msg);
        } else {
            self.held.push(msg);
        }
    }

    /// 把还挂着的调用判为悬空:各补一条结果,再放出压住的消息。
    fn close_dangling(&mut self) {
        for id in std::mem::take(&mut self.outstanding) {
            self.messages.push(json!({
                "role": "tool",
                "tool_call_id": id,
                "content": MISSING_TOOL_OUTPUT,
            }));
        }
        self.release_held();
    }

    fn release_held(&mut self) {
        self.messages.append(&mut self.held);
    }

    /// 收尾:结尾处还挂着的调用同样补结果,返回整理后的序列。
    pub fn finish(mut self) -> Vec<Value> {
        self.close_dangling();
        self.messages
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str) -> Value {
        json!({"role": "assistant", "content": "", "tool_calls": [
            {"id": id, "type": "function", "function": {"name": "f", "arguments": "{}"}}
        ]})
    }
    fn output(id: &str, content: &str) -> Value {
        json!({"role": "tool", "tool_call_id": id, "content": content})
    }

    /// 合法序列原样通过(调用 → 各自的结果 → 下一轮)。
    #[test]
    fn valid_sequence_is_untouched() {
        let messages = vec![
            json!({"role": "user", "content": "hi"}),
            call("a"),
            output("a", "one"),
            json!({"role": "assistant", "content": "done"}),
        ];
        assert_eq!(normalize_tool_sequences(messages.clone()), messages);

        // 并行调用:一条 assistant 带两个 tool_calls,后面各跟一条结果
        let both = json!({"role": "assistant", "content": "", "tool_calls": [
            {"id": "a", "type": "function", "function": {"name": "f", "arguments": "{}"}},
            {"id": "b", "type": "function", "function": {"name": "g", "arguments": "{}"}}
        ]});
        let parallel = vec![both, output("a", "1"), output("b", "2")];
        assert_eq!(normalize_tool_sequences(parallel.clone()), parallel);
    }

    /// 调用没有结果,后面直接是新的用户消息:补一条结果再放行。
    #[test]
    fn dangling_call_gets_a_synthesized_result() {
        let out = normalize_tool_sequences(vec![
            call("a"),
            json!({"role": "user", "content": "stop, do something else"}),
            json!({"role": "assistant", "content": "ok"}),
        ]);
        assert_eq!(
            out,
            vec![
                call("a"),
                output("a", MISSING_TOOL_OUTPUT),
                json!({"role": "user", "content": "stop, do something else"}),
                json!({"role": "assistant", "content": "ok"}),
            ]
        );
    }

    /// 并行调用只回来一部分:缺的那个补结果,回来的照常保留。
    #[test]
    fn partially_answered_calls_get_only_the_missing_ones() {
        let both = json!({"role": "assistant", "content": "", "tool_calls": [
            {"id": "a", "type": "function", "function": {"name": "f", "arguments": "{}"}},
            {"id": "b", "type": "function", "function": {"name": "g", "arguments": "{}"}}
        ]});
        let out = normalize_tool_sequences(vec![both.clone(), output("b", "two")]);
        assert_eq!(
            out,
            vec![both, output("b", "two"), output("a", MISSING_TOOL_OUTPUT)]
        );
    }

    /// 结果找不到调用(历史被裁剪)、或同一个 id 的第二份结果:丢弃。
    #[test]
    fn orphan_and_duplicate_results_are_dropped() {
        let out = normalize_tool_sequences(vec![
            output("x", "orphan"),
            call("a"),
            output("a", "first"),
            output("a", "second"),
            json!({"role": "tool", "content": "no id at all"}),
        ]);
        assert_eq!(out, vec![call("a"), output("a", "first")]);
    }

    /// 调用与结果之间夹了别的消息:压住,结果收齐后按原顺序放出。
    #[test]
    fn messages_between_call_and_result_are_reordered_after_it() {
        let text = json!({"role": "assistant", "content": "meanwhile"});
        let out = normalize_tool_sequences(vec![call("a"), text.clone(), output("a", "one")]);
        assert_eq!(out, vec![call("a"), output("a", "one"), text]);
    }

    /// 对话结尾挂着没结果的调用:同样补上,交给模型接着说。
    #[test]
    fn dangling_call_at_the_end_is_closed() {
        let out =
            normalize_tool_sequences(vec![json!({"role": "user", "content": "go"}), call("a")]);
        assert_eq!(
            out,
            vec![
                json!({"role": "user", "content": "go"}),
                call("a"),
                output("a", MISSING_TOOL_OUTPUT),
            ]
        );
    }

    /// 整理一次之后结果稳定(幂等):组合转换(Responses → chat → Anthropic)会过两遍。
    #[test]
    fn normalization_is_idempotent() {
        let once = normalize_tool_sequences(vec![
            output("x", "orphan"),
            call("a"),
            json!({"role": "user", "content": "hey"}),
            call("b"),
            output("b", "two"),
        ]);
        assert_eq!(normalize_tool_sequences(once.clone()), once);
    }
}
