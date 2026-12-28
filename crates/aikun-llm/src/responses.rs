//! OpenAI Responses 协议（`/v1/responses`）。
//!
//! 覆盖：input（string / items）、instructions、tools（function / built-in）、
//! reasoning、previous_response_id、stream、max_output_tokens。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{LlmError, Result};
use crate::stream::StreamEvent;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponsesRequest {
    pub model: String,
    /// string 或 item 数组。
    pub input: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default)]
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_response_id: Option<String>,
    #[serde(flatten)]
    pub extra: Value,
}

impl ResponsesRequest {
    pub fn to_body(&self) -> Result<Value> {
        serde_json::to_value(self).map_err(|e| LlmError::Parse(e.to_string()))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponsesResponse {
    pub id: String,
    pub model: String,
    #[serde(default)]
    pub output: Vec<Value>,
    #[serde(default)]
    pub usage: Option<Value>,
    #[serde(flatten)]
    pub extra: Value,
}

impl ResponsesResponse {
    pub fn from_value(v: Value) -> Result<Self> {
        serde_json::from_value(v).map_err(|e| LlmError::Parse(e.to_string()))
    }
}

/// Responses 流式事件（response.output_text.delta 等）→ 客户端事件。
pub fn event_to_client(ev: &Value) -> StreamEvent {
    let name = ev["type"].as_str().unwrap_or("response");
    StreamEvent::named(name, ev.clone())
}

pub fn extract_usage(body: &Value) -> Option<(i32, i32, i32, i32)> {
    let u = body.get("usage")?;
    let input = u["input_tokens"].as_i64().unwrap_or(0) as i32;
    let output = u["output_tokens"].as_i64().unwrap_or(0) as i32;
    let total = u["total_tokens"]
        .as_i64()
        .unwrap_or((input + output) as i64) as i32;
    let cached = u["input_tokens_details"]["cached_tokens"]
        .as_i64()
        .unwrap_or(0) as i32;
    Some((input.saturating_sub(cached), output, total, cached))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn responses_request_roundtrip() {
        let req = ResponsesRequest {
            model: "gpt-4o".into(),
            input: json!("hello"),
            instructions: Some("be brief".into()),
            stream: true,
            max_output_tokens: Some(100),
            temperature: None,
            tools: None,
            reasoning: Some(json!({"effort": "medium"})),
            previous_response_id: None,
            extra: json!({}),
        };
        let body = req.to_body().unwrap();
        assert_eq!(body["model"], "gpt-4o");
        assert_eq!(body["stream"], true);
        assert_eq!(body["reasoning"]["effort"], "medium");
    }

    #[test]
    fn extract_usage() {
        let body = json!({
            "usage": {
                "input_tokens": 50,
                "output_tokens": 10,
                "total_tokens": 60,
                "input_tokens_details": {"cached_tokens": 20}
            }
        });
        let (i, o, t, c) = super::extract_usage(&body).unwrap();
        assert_eq!(i, 30);
        assert_eq!(o, 10);
        assert_eq!(t, 60);
        assert_eq!(c, 20);
    }
}
