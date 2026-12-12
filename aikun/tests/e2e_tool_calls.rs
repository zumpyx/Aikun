//! 工具调用的协议兼容(端到端):
//! * 思考模式上游的 `reasoning_content` 回填——客户端按别的协议对话、没把推理
//!   带回来时,网关按 tool_call id 补上;
//! * 工具调用序列归一化——调用没有结果时上游不会因为结构不合法拒掉整个对话。
//!
//! 2026-12-10 ~ 12-11 正式机实录:Anthropic 客户端走 DeepSeek 思考模式,同一个
//! 工具循环连续 7 次 `The reasoning_content in the thinking mode must be passed
//! back to the API.`;Responses 客户端连续 4 次 `An assistant message with
//! 'tool_calls' must be followed by tool messages …`。

mod common;

use common::{MockUpstream, ProviderSeed, TestApp};
use serde_json::{Value, json};

const MODEL: &str = "deepseek-flash";

/// 上游(OpenAI 形状)一次"思考后调用工具"的流。
const THINKING_TOOL_CALL_SSE: &str = concat!(
    r#"data: {"id":"chatcmpl-1","object":"chat.completion.chunk","model":"deepseek-flash","choices":[{"index":0,"delta":{"role":"assistant","content":"","reasoning_content":"The user asks about the weather; call the tool."},"finish_reason":null}]}"#,
    "\n\n",
    r#"data: {"id":"chatcmpl-1","object":"chat.completion.chunk","model":"deepseek-flash","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_weather_1","type":"function","function":{"name":"get_weather","arguments":"{\"city\":\"Paris\"}"}}]},"finish_reason":null}]}"#,
    "\n\n",
    r#"data: {"id":"chatcmpl-1","object":"chat.completion.chunk","model":"deepseek-flash","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
    "\n\n",
    r#"data: {"id":"chatcmpl-1","object":"chat.completion.chunk","model":"deepseek-flash","choices":[],"usage":{"prompt_tokens":12,"completion_tokens":9,"total_tokens":21}}"#,
    "\n\n",
    "data: [DONE]\n\n",
);

/// 上游嫌没把推理传回来时的拒绝(DeepSeek 的原话)。
fn reasoning_required_error() -> Value {
    json!({"error": {
        "type": "invalid_request_error",
        "message": "The `reasoning_content` in the thinking mode must be passed back to the API."
    }})
}

fn weather_tools() -> Value {
    json!([{
        "name": "get_weather",
        "description": "Get the weather of a city",
        "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}}
    }])
}

/// 客户端(Anthropic 协议)发回的工具结果——没有 thinking 块,这正是问题所在。
fn tool_result_turn(stream: bool) -> Value {
    json!({
        "model": MODEL,
        "max_tokens": 256,
        "stream": stream,
        "tools": weather_tools(),
        "messages": [
            {"role": "user", "content": "weather in Paris?"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "call_weather_1", "name": "get_weather", "input": {"city": "Paris"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_weather_1", "content": "sunny"}
            ]}
        ]
    })
}

/// mock 上游收到的 chat/completions 请求体(按到达顺序)。
fn chat_requests(mock: &MockUpstream) -> Vec<Value> {
    mock.requests()
        .iter()
        .filter(|r| r.path.ends_with("/chat/completions"))
        .map(|r| serde_json::from_str(&r.body).unwrap())
        .collect()
}

async fn post_messages(app: &TestApp, key: &str, body: &Value) -> (u16, String) {
    let resp = app
        .client()
        .post(format!("{}/v1/messages", app.base))
        .header("anthropic-version", "2023-06-01")
        .json(body)
        .bearer_auth(key)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    (status, resp.text().await.unwrap())
}

/// 上游思考后调用了工具,客户端没把推理带回来:上游第一次拒绝(网关由此记住它要
/// 这个字段),之后同样的请求网关把 `reasoning_content` 补回去,对话得以继续。
#[tokio::test]
async fn thinking_tool_call_reasoning_is_passed_back_for_clients_that_drop_it() {
    let mock = MockUpstream::start().await;
    let app = TestApp::spawn().await;
    let user = app.seed_user_funded().await;
    app.seed_provider(&ProviderSeed {
        name: "p1",
        base_url: &mock.base,
        models: &[MODEL],
        ..ProviderSeed::default()
    })
    .await;
    app.seed_price(MODEL, 0.0, 0.0, None).await;

    // ---- 第一轮:上游思考 + 调用工具(流式),客户端拿到 tool_use ----
    mock.push_sse(THINKING_TOOL_CALL_SSE);
    let (status, stream) = post_messages(
        &app,
        &user.api_key,
        &json!({
            "model": MODEL, "max_tokens": 256, "stream": true,
            "tools": weather_tools(),
            "messages": [{"role": "user", "content": "weather in Paris?"}]
        }),
    )
    .await;
    assert_eq!(status, 200, "{stream}");
    assert!(
        stream.contains(r#""type":"thinking""#),
        "推理应以 thinking 块给到客户端:{stream}"
    );
    assert!(
        stream.contains("call_weather_1"),
        "工具调用要给到客户端:{stream}"
    );

    // ---- 第二轮:客户端没带 thinking 块 → 上游拒绝;网关记住它要 reasoning_content ----
    mock.push_json(400, reasoning_required_error());
    let (status, body) = post_messages(&app, &user.api_key, &tool_result_turn(false)).await;
    assert_eq!(status, 400, "{body}");

    // ---- 第三轮:同样的请求,这次网关把推理补回去了 → 上游接受 ----
    mock.push_json(
        200,
        json!({
            "id": "chatcmpl-2", "object": "chat.completion", "model": MODEL,
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "It is sunny in Paris."}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 20, "completion_tokens": 6, "total_tokens": 26}
        }),
    );
    let (status, body) = post_messages(&app, &user.api_key, &tool_result_turn(false)).await;
    assert_eq!(status, 200, "{body}");
    let resp: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(resp["content"][0]["text"], "It is sunny in Paris.");

    // ---- 上游视角:三次请求里那条 assistant(tool_calls)消息的变化 ----
    let reqs = chat_requests(&mock);
    assert_eq!(reqs.len(), 3, "三次对话各打一次上游:{reqs:?}");
    let tool_call_message = |v: &Value| {
        v["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["tool_calls"].is_array())
            .cloned()
            .unwrap_or_else(|| panic!("上游请求里应有 tool_calls 消息:{v}"))
    };
    assert_eq!(reqs[0]["stream"], true, "第一轮是流式:{reqs:?}");
    assert!(reqs[0]["tools"].is_array(), "工具定义要带到上游:{reqs:?}");
    assert!(
        reqs[0]["messages"].as_array().is_some_and(|m| m.len() == 1),
        "第一轮只有用户的提问:{reqs:?}",
    );
    let second = tool_call_message(&reqs[1]);
    assert!(
        second["reasoning_content"].is_null(),
        "客户端没带,网关(此时还不知道上游要它)也没凭空编:{second}"
    );
    let third = tool_call_message(&reqs[2]);
    assert_eq!(
        third["reasoning_content"], "The user asks about the weather; call the tool.",
        "第三轮按 tool_call id 把第一轮的推理补回去了:{third}"
    );
    assert_eq!(third["tool_calls"][0]["id"], "call_weather_1");
}

/// Responses 客户端的对话里,一次工具调用没有结果(用户中断后直接发了新消息):
/// 发给 chat 上游时补上一条结果,结构合法。
#[tokio::test]
async fn responses_interrupted_tool_call_reaches_chat_upstream_in_valid_shape() {
    let mock = MockUpstream::start().await;
    let app = TestApp::spawn().await;
    let user = app.seed_user_funded().await;
    app.seed_provider(&ProviderSeed {
        name: "p1",
        base_url: &mock.base,
        ..ProviderSeed::default()
    })
    .await;
    app.seed_price("gpt-4", 0.0, 0.0, None).await;

    let resp = app
        .client()
        .post(format!("{}/v1/responses", app.base))
        .json(&json!({
            "model": "gpt-4",
            "input": [
                {"type": "message", "role": "user", "content": [
                    {"type": "input_text", "text": "run it"}
                ]},
                {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}"},
                {"type": "message", "role": "user", "content": [
                    {"type": "input_text", "text": "actually, never mind"}
                ]}
            ]
        }))
        .bearer_auth(&user.api_key)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);

    let reqs = chat_requests(&mock);
    assert_eq!(reqs.len(), 1, "{reqs:?}");
    assert_eq!(
        reqs[0]["messages"],
        json!([
            {"role": "user", "content": "run it"},
            {"role": "assistant", "content": "", "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}}
            ]},
            {"role": "tool", "tool_call_id": "c1",
             "content": "[The tool call was interrupted before it returned a result]"},
            {"role": "user", "content": "actually, never mind"}
        ])
    );
}
