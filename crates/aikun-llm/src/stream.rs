//! 客户端流式：协议事件 → SSE 帧。
//! 三种协议的流式事件统一为 `StreamEvent`，由各自模块产出，
//! 本模块负责编码为可写回客户端的 SSE 字节。

use serde_json::Value;

/// 一条可发给客户端的流式事件。
#[derive(Debug, Clone)]
pub struct StreamEvent {
    /// SSE event 名（Anthropic 需要；OpenAI chat 通常无）。
    pub event: Option<String>,
    /// JSON 数据体。
    pub data: Value,
}

impl StreamEvent {
    pub fn data(data: Value) -> Self {
        Self { event: None, data }
    }

    pub fn named(event: &str, data: Value) -> Self {
        Self {
            event: Some(event.to_string()),
            data,
        }
    }
}

/// 编码为 SSE 帧字节（含结尾空行）。
pub fn encode_sse(ev: &StreamEvent) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    if let Some(name) = &ev.event {
        out.extend_from_slice(b"event: ");
        out.extend_from_slice(name.as_bytes());
        out.push(b'\n');
    }
    out.extend_from_slice(b"data: ");
    out.extend_from_slice(ev.data.to_string().as_bytes());
    out.extend_from_slice(b"\n\n");
    out
}

/// 流结束标记。
pub fn encode_done() -> Vec<u8> {
    b"data: [DONE]\n\n".to_vec()
}

/// 简易 SSE 解析：从字节流中切出完整事件。
/// 返回 (事件列表, 剩余未完成字节)。
pub fn parse_sse(buf: &[u8]) -> (Vec<(Option<String>, String)>, Vec<u8>) {
    let text = String::from_utf8_lossy(buf);
    let mut events = Vec::new();
    let mut rest = String::new();
    for block in text.split("\n\n") {
        if block.trim().is_empty() {
            continue;
        }
        // 最后一个块可能不完整
        if !buf.ends_with(b"\n\n") && block == text.split("\n\n").last().unwrap_or("") {
            rest = block.to_string();
            break;
        }
        let mut event_name = None;
        let mut data = String::new();
        for line in block.lines() {
            if let Some(rest) = line.strip_prefix("event:") {
                event_name = Some(rest.trim().to_string());
            } else if let Some(rest) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(rest.trim_start());
            }
        }
        if !data.is_empty() {
            events.push((event_name, data));
        }
    }
    (events, rest.into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn encode_sse_with_event() {
        let ev = StreamEvent::named(
            "content_block_delta",
            json!({"type": "content_block_delta"}),
        );
        let s = String::from_utf8(encode_sse(&ev)).unwrap();
        assert!(s.starts_with("event: content_block_delta\n"));
        assert!(s.contains("data: "));
        assert!(s.ends_with("\n\n"));
    }

    #[test]
    fn encode_sse_data_only() {
        let ev = StreamEvent::data(json!({"choices": []}));
        let s = String::from_utf8(encode_sse(&ev)).unwrap();
        assert!(!s.contains("event:"));
        assert!(s.starts_with("data: "));
    }

    #[test]
    fn parse_sse_roundtrip() {
        let raw = b"event: message_start\ndata: {\"type\":\"message_start\"}\n\ndata: [DONE]\n\n";
        let (evs, rest) = parse_sse(raw);
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].0.as_deref(), Some("message_start"));
        assert_eq!(evs[1].1, "[DONE]");
        assert!(rest.is_empty());
    }

    #[test]
    fn parse_sse_incomplete() {
        let raw = b"data: {\"partial\":";
        let (evs, rest) = parse_sse(raw);
        assert!(evs.is_empty());
        assert!(!rest.is_empty());
    }
}
