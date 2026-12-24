//! 传输层：唯一使用 reqwest 的模块。
//! 负责 HTTP 请求与流式字节读取，不理解任何协议语义。

use std::time::Duration;

use bytes::Bytes;
use futures_util::Stream;
use reqwest::{Client, RequestBuilder, Response};
use serde_json::Value;

use crate::error::{LlmError, Result};

#[derive(Clone, Debug)]
pub struct TransportConfig {
    pub timeout: Duration,
    pub connect_timeout: Duration,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(120),
            connect_timeout: Duration::from_secs(15),
        }
    }
}

/// 纯传输：发请求、读流式字节。协议层负责构建 body 与解析。
pub struct StreamTransport {
    client: Client,
}

impl StreamTransport {
    pub fn new(cfg: TransportConfig) -> Result<Self> {
        let client = Client::builder()
            .timeout(cfg.timeout)
            .connect_timeout(cfg.connect_timeout)
            .build()?;
        Ok(Self { client })
    }

    pub fn from_client(client: Client) -> Self {
        Self { client }
    }

    /// 发送 JSON 请求，返回原始 Response（调用方决定读 JSON 还是 SSE 流）。
    pub async fn send_json(
        &self,
        method: reqwest::Method,
        url: &str,
        headers: &[(&str, &str)],
        body: &Value,
    ) -> Result<Response> {
        let mut req = self.client.request(method, url).json(body);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        Ok(req.send().await?)
    }

    /// 从 Response 取出字节流（SSE 或任意流式 body）。
    pub fn byte_stream(
        resp: Response,
    ) -> impl Stream<Item = std::result::Result<Bytes, reqwest::Error>> {
        resp.bytes_stream()
    }
}

/// 便捷：构建带鉴权的 RequestBuilder（协议层可进一步定制）。
pub fn authed(client: &Client, url: &str, bearer: &str) -> RequestBuilder {
    client
        .post(url)
        .header("Authorization", format!("Bearer {bearer}"))
        .header("Content-Type", "application/json")
}
