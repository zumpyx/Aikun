//! 流式响应的出参头与 responses 默认协议渠道的协商(端到端)。
//!
//! * SSE 响应带 `X-Accel-Buffering: no`(反代默认攒批,不带它流式会退化成伪流式)
//!   与 `text/event-stream`;快速小流里不出现保活注释帧。
//! * 默认协议配成 responses 的渠道:Responses 客户端原生直通;chat 客户端走渠道
//!   勾选的 openai(此前 chat 请求体被原样打到 /responses 端点,必然失败)。

mod common;

use common::{MockUpstream, TestApp, openai_completion};
use serde_json::{Value, json};

/// 建默认协议为 responses 的渠道(同时勾选 openai),返回 id。
async fn seed_responses_default(app: &TestApp, mock: &MockUpstream) -> String {
    let resp = app
        .client()
        .post(format!("{}/api/providers", app.base))
        .bearer_auth(app.admin_token().await)
        .json(&json!({
            "name": "resp-default",
            "api_key": "k",
            "models": ["gpt-4"],
            "protocols": ["responses", "openai"],
            "default_protocol": "responses",
            "openai_base_url": mock.base,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "建渠道失败: {:?}", resp.text().await);
    resp.json::<Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn chat_client_on_responses_default_channel_uses_chat_completions() {
    let mock = MockUpstream::start().await;
    let app = TestApp::spawn().await;
    let user = app.seed_user_funded().await;
    seed_responses_default(&app, &mock).await;
    mock.push_json(200, openai_completion("ok"));

    let resp = app
        .client()
        .post(format!("{}/v1/chat/completions", app.base))
        .bearer_auth(&user.api_key)
        .json(&json!({"model": "gpt-4", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "{}",
        resp.text().await.unwrap_or_default()
    );

    let reqs = mock.requests();
    let fwd = reqs
        .iter()
        .find(|r| r.path.ends_with("/chat/completions"))
        .expect("chat 客户端应打到 /chat/completions");
    let body: Value = serde_json::from_str(&fwd.body).unwrap();
    assert!(
        body["messages"].is_array(),
        "chat 请求体保持 chat 形状:{body}"
    );
    assert!(body.get("input").is_none(), "不是 Responses 请求体:{body}");
    assert!(
        !reqs.iter().any(|r| r.path.ends_with("/responses")),
        "chat 请求体不得被打到 /responses 端点:{reqs:?}"
    );
}

#[tokio::test]
async fn responses_client_still_passthrough_on_responses_default_channel() {
    let mock = MockUpstream::start().await;
    let app = TestApp::spawn().await;
    let user = app.seed_user_funded().await;
    seed_responses_default(&app, &mock).await;
    mock.push_json(
        200,
        json!({
            "id": "resp_1", "object": "response", "model": "gpt-4", "status": "completed",
            "output": [{"type": "message", "id": "m1", "role": "assistant", "status": "completed",
                "content": [{"type": "output_text", "text": "OK", "annotations": []}]}],
            "usage": {"input_tokens": 5, "output_tokens": 3, "total_tokens": 8}
        }),
    );

    let resp = app
        .client()
        .post(format!("{}/v1/responses", app.base))
        .bearer_auth(&user.api_key)
        .json(&json!({"model": "gpt-4", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "{}",
        resp.text().await.unwrap_or_default()
    );
    let reqs = mock.requests();
    assert!(
        reqs.iter().any(|r| r.path.ends_with("/responses")),
        "Responses 客户端原生直通 /responses:{reqs:?}"
    );
}

#[tokio::test]
async fn sse_response_disables_proxy_buffering() {
    let mock = MockUpstream::start().await;
    let app = TestApp::spawn().await;
    let user = app.seed_user_funded().await;
    app.seed_provider(&common::ProviderSeed {
        name: "p-sse",
        base_url: &mock.base,
        ..common::ProviderSeed::default()
    })
    .await;
    mock.push_sse(concat!(
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"mock-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hel\"}}]}\n\n",
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"mock-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"mock-model\",\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":3,\"total_tokens\":8}}\n\n",
        "data: [DONE]\n\n",
    ));

    let resp = app
        .client()
        .post(format!("{}/v1/chat/completions", app.base))
        .bearer_auth(&user.api_key)
        .json(&json!({
            "model": "gpt-4",
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let headers = resp.headers().clone();
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    assert!(
        content_type.starts_with("text/event-stream"),
        "SSE 响应的 content-type:{content_type}"
    );
    assert_eq!(
        headers
            .get("x-accel-buffering")
            .and_then(|v| v.to_str().ok()),
        Some("no"),
        "反代不得攒批 SSE"
    );
    assert_eq!(
        headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );
    assert!(
        headers.get("content-encoding").is_none(),
        "流式响应不压缩:{headers:?}"
    );
    let text = resp.text().await.unwrap();
    assert!(text.contains("[DONE]"), "{text}");
    // 两个增量分属两个 data 事件(逐帧下发,没有被攒成一批)
    assert!(
        text.contains("\"Hel\"") && text.contains("\"lo\""),
        "{text}"
    );
    assert_eq!(text.matches("chat.completion.chunk").count(), 2, "{text}");
    assert_eq!(text.matches("[DONE]").count(), 1, "终止帧恰好一次:{text}");
    assert!(
        !text.contains("keep-alive"),
        "快速小流里不应出现保活注释帧:{text}"
    );
}
