//! OpenAI Chat Completions 协议（`/v1/chat/completions`）。
//!
//! 覆盖最新特性：reasoning_effort / reasoning_content、tools / tool_choice、
//! stream_options.include_usage、cache_control（透传）、多模态 content parts。

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{LlmError, Result};
use crate::stream::StreamEvent;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Value>,
    #[serde(default)]
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// 透传其余字段（response_format / parallel_tool_calls 等）。
    #[serde(flatten)]
    pub extra: Value,
}

impl ChatRequest {
    /// 强制上游在流结束时上报 usage。
    pub fn ensure_stream_usage(&mut self) {
        if self.stream {
            self.stream_options = Some(json!({"include_usage": true}));
        }
    }

    pub fn to_body(&self) -> Result<Value> {
        serde_json::to_value(self).map_err(|e| LlmError::Parse(e.to_string()))
    }
}

/// 非流式响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatResponse {
    pub id: String,
    pub model: String,
    pub choices: Vec<Value>,
    #[serde(default)]
    pub usage: Option<Value>,
    #[serde(flatten)]
    pub extra: Value,
}

impl ChatResponse {
    pub fn from_value(v: Value) -> Result<Self> {
        serde_json::from_value(v).map_err(|e| LlmError::Parse(e.to_string()))
    }
}

/// 流式 chunk → 客户端事件。
pub fn chunk_to_event(chunk: &Value) -> StreamEvent {
    StreamEvent::data(chunk.clone())
}

/// 从 chunk 提取 usage（含 cache）。
pub fn extract_usage(chunk: &Value) -> Option<(i32, i32, i32, i32)> {
    let u = chunk.get("usage")?;
    let prompt = u["prompt_tokens"].as_i64().unwrap_or(0) as i32;
    let completion = u["completion_tokens"].as_i64().unwrap_or(0) as i32;
    let total = u["total_tokens"]
        .as_i64()
        .unwrap_or((prompt + completion) as i64) as i32;
    let cached = u["prompt_tokens_details"]["cached_tokens"]
        .as_i64()
        .unwrap_or(0) as i32;
    Some((prompt.saturating_sub(cached), completion, total, cached))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ensure_stream_usage() {
        let mut req = ChatRequest {
            model: "gpt-4o".into(),
            messages: vec![json!({"role": "user", "content": "hi"})],
            stream: true,
            stream_options: None,
            max_tokens: None,
            max_completion_tokens: None,
            temperature: None,
            tools: None,
            tool_choice: None,
            reasoning_effort: Some("high".into()),
            extra: json!({}),
        };
        req.ensure_stream_usage();
        let body = req.to_body().unwrap();
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert_eq!(body["reasoning_effort"], "high");
    }

    #[test]
    fn extract_usage_with_cache() {
        let chunk = json!({
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 20,
                "total_tokens": 120,
                "prompt_tokens_details": {"cached_tokens": 40}
            }
        });
        let (prompt, completion, total, cached) = extract_usage(&chunk).unwrap();
        assert_eq!(prompt, 60);
        assert_eq!(completion, 20);
        assert_eq!(total, 120);
        assert_eq!(cached, 40);
    }
}
