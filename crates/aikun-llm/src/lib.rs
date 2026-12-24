//! Aikun LLM 协议层。
//!
//! 三种线协议各自实现，支持最新特性（reasoning / tools / cache_control /
//! stream options 等）。**只有传输层使用 reqwest** 做 HTTP 与流式字节传输；
//! 协议类型、请求构建、响应解析、SSE 事件编解码均在本 crate 内完成。
//!
//! 对客户端同样支持流式：`StreamEvent` 可编码为 SSE 帧写回客户端。

pub mod completions;
pub mod error;
pub mod messages;
pub mod responses;
pub mod stream;
pub mod transport;

pub use error::LlmError;
pub use stream::{StreamEvent, encode_sse};
pub use transport::{StreamTransport, TransportConfig};
