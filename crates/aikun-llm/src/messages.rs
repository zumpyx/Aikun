//! Anthropic Messages 协议（`/v1/messages`）。
//!
//! 覆盖：thinking、cache_control、tools、system（string / blocks）、
//! stream、max_tokens、temperature。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{LlmError, Result};
use crate::stream::StreamEvent;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessagesRequest {
    pub model: String,
    pub messages: Vec<Value>,
    pub max_tokens: i64,
    #[serde(default)]
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Value>,
    #[serde(flatten)]
    pub extra: Value,
}

impl MessagesRequest {
    pub fn to_body(&self) -> Result<Value> {
        serde_json::to_value(self).map_err(|e| LlmError::Parse(e.to_string()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessagesResponse {
    pub id: String,
    pub model: String,
    #[serde(default)]
    pub content: Vec<Value>,
    #[serde(default)]
    pub usage: Option<Value>,
    #[serde(flatten)]
    pub extra: Value,
}

impl MessagesResponse {
    pub fn from_value(v: Value) -> Result<Self> {
        serde_json::from_value(v).map_err(|e| LlmError::Parse(e.to_string()))
    }
}

/// Anthropic SSE 事件 → 客户端事件（保留 event 名）。
pub fn event_to_client(event_name: &str, data: &Value) -> StreamEvent {
    StreamEvent::named(event_name, data.clone())
}

pub fn extract_usage(body: &Value) -> Option<(i32, i32, i32, i32)> {
    let u = body.get("usage")?;
    let input = u["input_tokens"].as_i64().unwrap_or(0) as i32;
    let output = u["output_tokens"].as_i64().unwrap_or(0) as i32;
    let cache_read = u["cache_read_input_tokens"].as_i64().unwrap_or(0) as i32;
    let cache_create = u["cache_creation_input_tokens"].as_i64().unwrap_or(0) as i32;
    let total = input + output + cache_read + cache_create;
    Some((input, output, total, cache_read))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn messages_request_with_thinking() {
        let req = MessagesRequest {
            model: "claude-sonnet-4-5".into(),
            messages: vec![json!({"role": "user", "content": "hi"})],
            max_tokens: 1024,
            stream: true,
            system: Some(json!("you are helpful")),
            temperature: None,
            tools: None,
            thinking: Some(json!({"type": "enabled", "budget_tokens": 2000})),
            extra: json!({}),
        };
        let body = req.to_body().unwrap();
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["max_tokens"], 1024);
    }

    #[test]
    fn extract_usage_anthropic() {
        let body = json!({
            "usage": {
                "input_tokens": 30,
                "output_tokens": 15,
                "cache_read_input_tokens": 10,
                "cache_creation_input_tokens": 5
            }
        });
        let (i, o, t, cr) = super::extract_usage(&body).unwrap();
        assert_eq!(i, 30);
        assert_eq!(o, 15);
        assert_eq!(t, 60);
        assert_eq!(cr, 10);
    }
}
