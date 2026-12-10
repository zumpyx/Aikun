//! 把上游 SSE 折成一条 OpenAI chat.completion。
//! Qoder 的每一帧先脱掉 `statusCodeValue` 信封。

use std::collections::BTreeMap;

use serde_json::{Value, json};

/// 把 `text`（上游的 SSE 正文）折成一条 completion。
///
/// 一帧数据都没解析出来时返回 `{"error": …}`：上游 200 但回的不是 SSE（限流 /
/// 鉴权失败的 JSON 信封、网关错误页）——调用方按坏体处理，不把空补全当成功。
pub fn fold(text: &str, qoder_envelope: bool) -> Value {
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut model = String::new();
    let mut id = String::new();
    let mut finish = "stop".to_string();
    let mut usage = Value::Null;
    // 流式帧里的 tool_calls 是分片（按 index 归并，arguments 逐段追加）。
    let mut tools: BTreeMap<u64, Value> = BTreeMap::new();
    let mut frames = 0usize;
    for data in sse_data(text) {
        let mut data = data;
        if qoder_envelope {
            aikun_channels::adapters::qoder::unwrap_envelope(&mut data);
        }
        if data.trim() == "[DONE]" {
            break;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        if chunk.get("error").is_some() {
            return chunk;
        }
        frames += 1;
        if let Some(s) = chunk.get("id").and_then(|v| v.as_str()) {
            id = s.to_string();
        }
        if let Some(s) = chunk.get("model").and_then(|v| v.as_str()) {
            model = s.to_string();
        }
        if let Some(u) = chunk.get("usage").filter(|u| u.is_object()) {
            usage = u.clone();
        }
        let choice = &chunk["choices"][0];
        if let Some(s) = choice["finish_reason"].as_str() {
            finish = s.to_string();
        }
        // 流式帧的内容在 delta 里；上游整条消息一帧给出时在 message 里。
        let delta = if choice["delta"].is_object() {
            &choice["delta"]
        } else {
            &choice["message"]
        };
        if let Some(s) = delta["content"].as_str() {
            content.push_str(s);
        }
        if let Some(s) = delta["reasoning_content"].as_str() {
            reasoning.push_str(s);
        }
        for part in delta["tool_calls"].as_array().into_iter().flatten() {
            let index = part["index"].as_u64().unwrap_or(0);
            let entry = tools.entry(index).or_insert_with(
                || json!({"id": "", "type": "function", "function": {"name": "", "arguments": ""}}),
            );
            if let Some(s) = part["id"].as_str().filter(|s| !s.is_empty()) {
                entry["id"] = json!(s);
            }
            if let Some(s) = part["type"].as_str().filter(|s| !s.is_empty()) {
                entry["type"] = json!(s);
            }
            for field in ["name", "arguments"] {
                if let Some(s) = part["function"][field].as_str() {
                    let joined =
                        format!("{}{}", entry["function"][field].as_str().unwrap_or(""), s);
                    entry["function"][field] = json!(joined);
                }
            }
        }
    }
    if frames == 0 {
        let snippet: String = text.chars().take(200).collect();
        return json!({
            "error": {
                "message": format!("上游没有返回可解析的数据帧: {snippet}"),
                "type": "upstream_error"
            }
        });
    }
    let mut message = json!({"role": "assistant", "content": content});
    if !reasoning.is_empty() {
        message["reasoning_content"] = json!(reasoning);
    }
    if !tools.is_empty() {
        message["tool_calls"] = Value::Array(tools.into_values().collect());
    }
    json!({
        "id": if id.is_empty() { "chatcmpl-folded".to_string() } else { id },
        "object": "chat.completion",
        "model": model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish
        }],
        "usage": usage
    })
}

fn sse_data(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for line in text.split('\n') {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            if !cur.is_empty() {
                cur.push('\n');
            }
            cur.push_str(rest.trim_start());
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"A\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"B\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

    /// 把一个值包成 Qoder 的信封帧。
    fn envelope(chunk: &Value) -> String {
        format!(
            "data: {}\n\n",
            json!({"headers": {}, "body": chunk.to_string(), "statusCodeValue": 200})
        )
    }

    #[test]
    fn folds_deltas() {
        let v = fold(FRAME, false);
        assert_eq!(v["choices"][0]["message"]["content"], "AB");
        assert_eq!(v["choices"][0]["finish_reason"], "stop");
        assert_eq!(v["object"], "chat.completion");
        assert_eq!(v["usage"], Value::Null, "上游没报 usage 就是 null,不编");
        // 没有 tool_calls / reasoning 时不带这两个键
        assert!(v["choices"][0]["message"].get("tool_calls").is_none());
        assert!(
            v["choices"][0]["message"]
                .get("reasoning_content")
                .is_none()
        );
    }

    #[test]
    fn folds_id_model_usage_and_reasoning() {
        let text = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"id": "chatcmpl-1", "model": "m-1", "choices": [{"delta": {"content": "想", "reasoning_content": "先想一下"}}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8}}),
        );
        let v = fold(&text, false);
        assert_eq!(v["id"], "chatcmpl-1");
        assert_eq!(v["model"], "m-1");
        assert_eq!(v["usage"]["total_tokens"], 8);
        assert_eq!(v["choices"][0]["message"]["content"], "想");
        assert_eq!(v["choices"][0]["message"]["reasoning_content"], "先想一下");
    }

    #[test]
    fn folds_tool_call_fragments_in_index_order() {
        let frame = |index: u64, mut part: Value| {
            part["index"] = json!(index);
            format!(
                "data: {}\n\n",
                json!({"choices": [{"delta": {"tool_calls": [part]}}]})
            )
        };
        let text = format!(
            "{}{}{}{}data: [DONE]\n\n",
            frame(
                0,
                json!({"id": "call_a", "type": "function", "function": {"name": "get_", "arguments": ""}})
            ),
            frame(
                0,
                json!({"function": {"name": "weather", "arguments": "{\"city\":"}})
            ),
            frame(
                1,
                json!({"id": "call_b", "type": "function", "function": {"name": "now", "arguments": "{}"}})
            ),
            frame(0, json!({"function": {"arguments": "\"北京\"}"}})),
        );
        let v = fold(&text, false);
        let tools = v["choices"][0]["message"]["tool_calls"].as_array().unwrap();
        assert_eq!(tools.len(), 2, "{v}");
        assert_eq!(tools[0]["id"], "call_a");
        assert_eq!(tools[0]["function"]["name"], "get_weather");
        assert_eq!(tools[0]["function"]["arguments"], "{\"city\":\"北京\"}");
        assert_eq!(tools[1]["id"], "call_b");
        assert_eq!(tools[1]["function"]["arguments"], "{}");
        assert_eq!(v["choices"][0]["message"]["content"], "");
    }

    #[test]
    fn folds_whole_message_frame() {
        let text = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices": [{"message": {"role": "assistant", "content": "整条"}, "finish_reason": "stop"}]})
        );
        assert_eq!(
            fold(&text, false)["choices"][0]["message"]["content"],
            "整条"
        );
    }

    #[test]
    fn non_sse_body_is_an_error_not_an_empty_completion() {
        let cases = [
            r#"{"code":429,"msg":"too many requests"}"#,
            "<html><body>502 Bad Gateway</body></html>",
            "",
            "data: [DONE]\n\n",
        ];
        for body in cases {
            let v = fold(body, false);
            assert!(v.get("error").is_some(), "{body:?} → {v}");
            assert!(!aikun_protocol::valid_response_shape(
                &v,
                aikun_protocol::Protocol::OpenAi
            ));
        }
        let v = fold(r#"{"code":429,"msg":"too many requests"}"#, false);
        assert!(
            v["error"]["message"].as_str().unwrap().contains("429"),
            "{v}"
        );
    }

    #[test]
    fn error_frame_is_returned_as_is() {
        let text = format!(
            "data: {}\n\ndata: {}\n\n",
            json!({"choices": [{"delta": {"content": "半截"}}]}),
            json!({"error": {"message": "quota exhausted", "type": "api_error"}}),
        );
        let v = fold(&text, false);
        assert_eq!(v["error"]["message"], "quota exhausted");
    }

    #[test]
    fn qoder_envelope_is_unwrapped_and_failure_surfaces() {
        let chunk =
            json!({"id": "c1", "choices": [{"delta": {"content": "OK"}, "finish_reason": "stop"}]});
        let text = format!(
            "{}data: {}\n\n",
            envelope(&chunk),
            json!({"body": "[DONE]", "statusCodeValue": 200})
        );
        // 不拆信封:body 是字符串,折不出内容
        assert_eq!(fold(&text, false)["choices"][0]["message"]["content"], "");
        let v = fold(&text, true);
        assert_eq!(v["id"], "c1");
        assert_eq!(v["choices"][0]["message"]["content"], "OK");

        let failed = format!(
            "data: {}\n\n",
            json!({"body": {"code": 1310, "msg": "quota exhausted"}, "statusCodeValue": 429})
        );
        let v = fold(&failed, true);
        assert_eq!(v["error"]["type"], "api_error");
        assert!(
            v["error"]["message"].as_str().unwrap().contains("1310"),
            "{v}"
        );
    }

    #[test]
    fn crlf_and_multiline_data_are_parsed() {
        let text = "event: message\r\ndata: {\r\ndata: \"choices\":[{\"delta\":{\"content\":\"X\"}}]}\r\n\r\ndata: [DONE]\r\n\r\n";
        assert_eq!(fold(text, false)["choices"][0]["message"]["content"], "X");
    }
}
