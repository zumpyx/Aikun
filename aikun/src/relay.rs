//! Proxy tag(/v1 生成端点)的装配层:实现 `aikun_openapi` 的 [`ProxyApi`]。
//!
//! 装配契约(与 User tag 同一模式,见 `crates/aikun-admin/src/user.rs`
//! 文件头):生成 trait 方法签名只有已解码的 body/path/query,拿不到请求
//! 上下文;/v1 管线需要的 `Claims` / `AuthContext` / 请求头(Cache-Control
//! 缓存判断)由 main.rs 的中间件链提供——`auth_middleware` 验证并塞
//! extensions → [`relay_scope`] 取出连同请求头克隆放进 task_local,impl 内
//! [`relay_ctx()`] 读取,缺失即 fail-closed(装配错误,不可放行)。
//!
//! 请求体是生成的混合宽松类型(核心字段 optional + `#[serde(flatten)]`
//! 扩展字段),经 `to_body` 序列化回 `Value` 进管线——管线全程以 Value 树
//! 为枢纽(roadmap 决策 3),生成层只负责入口校验与路由。
//! 响应方向:管线产出完整动态 `Response`(SSE 流、`X-Request-Id`、
//! `x-aikun-cache`、厂商格式错误体),生成枚举的 typed 变体装不下,一律走
//! wrapper 注入的 `Raw` 变体透传。

use axum::{
    Json,
    extract::Request,
    http::{HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use serde_json::{Value, json};
use tracing::debug;

use aikun_openapi::openapi::server::api::ProxyApi;
use aikun_openapi::openapi::server::errors::{
    CallMcpServerResponse, CreateChatCompletionResponse, CreateEmbeddingResponse,
    CreateImageResponse, CreateMessageResponse, CreateModerationResponse, CreateRerankResponse,
    CreateResponseResponse, ListMcpServersResponse, ListModelsResponse,
};
use aikun_openapi::openapi::types::{
    ChatCompletionRequest, EmbeddingsRequest, ImagesRequest, ListMcpServersResult, McpRequest,
    McpServerInfo, MessagesRequest, ModelList, ModelListDataItem, ModelListDataItemObject,
    ModelListObject, ModerationsRequest, RerankRequest, ResponsesRequest,
};
use aikun_protocol::Protocol;

use crate::AppState;
use crate::auth::{AuthContext, Claims};
use crate::pipeline::{passthrough_completion, proxy_completion};

/// 一次 /v1 请求的装配层上下文。
#[derive(Clone)]
pub struct RelayCtx {
    pub claims: Claims,
    pub auth_ctx: AuthContext,
    pub headers: axum::http::HeaderMap,
}

tokio::task_local! {
    static RELAY_CTX: RelayCtx;
}

/// 鉴权上下文 task-local 注入中间件(main.rs 挂在生成 proxy 路由上,
/// 位于 auth_middleware 之后):读取 extensions 里的 `Claims` /
/// `AuthContext` 放进 task-local 再执行下游;缺失(装配错误)fail-closed
/// 401(网关扁平体,与 /v1 鉴权失败口径一致)。
pub async fn relay_scope(req: Request, next: Next) -> Response {
    let (Some(claims), Some(auth_ctx)) = (
        req.extensions().get::<Claims>().cloned(),
        req.extensions().get::<AuthContext>().cloned(),
    ) else {
        return unauthorized();
    };
    let headers = req.headers().clone();
    RELAY_CTX
        .scope(
            RelayCtx {
                claims,
                auth_ctx,
                headers,
            },
            next.run(req),
        )
        .await
}

/// impl 内取当前请求上下文;task-local 缺失(`Err(())`,未走 `relay_scope`,
/// 装配错误)时调用方以 [`unauthorized`] fail-closed 401。错误分支用 `()`
/// 而非 `Response`(clippy result_large_err:Response 体积大,不该当错误值
/// 携带)。
fn relay_ctx() -> Result<RelayCtx, ()> {
    RELAY_CTX.try_with(|ctx| ctx.clone()).map_err(|_| ())
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": "unauthorized", "message": "Not authenticated"})),
    )
        .into_response()
}

// ---- 路径别名:带不带 /v1 都能调 ------------------------------------------
//
// 客户端配置 Base URL 时最容易出错的就是路径前缀:有的填 `https://gw/v1`,
// 有的填 `https://gw`,SDK 再各自拼上 `/chat/completions` 或 `/v1/chat/…`,
// 于是同一个端点会以 `/v1/x`、`/x`、`/v1/v1/x` 三种形态打进来。之前只有
// 精确的 `/v1/x` 能命中,其余两种直接 404。这里在路由之前把路径规范化:
// 去掉全部前导 `/v1/` 段,再补回恰好一个 `/v1`。带 `/v1` 的路径(含重复
// `/v1`)一律归一;不带 `/v1` 的路径按 AI 接口命名空间识别(`/responses`、
// `/messages`、`/models`、`/embeddings`、`/images/generations`、`/rerank`、
// `/mcp/...`、`/completions`、`/audio/*`、`/files`、`/batches` …),非 AI
// 路径(如前端页面兜底 `/definitely-not-a-route`)维持原 404,不吸进代理面;
// 是否真的支持由代理路由与白名单决定(未知协议端点照旧 404)。
//
// GET 的改写额外避开浏览器导航:管理端是 hash 路由,页面入口只有 `/`,但
// 地址栏手敲路径时浏览器发的是 `GET /x` + `Accept: text/html` /
// `Sec-Fetch-Mode: navigate`,这种请求照常回落到前端兜底;SDK 的 GET
// 没有这些特征,才会被改写。

/// 不属于代理面的顶层路径(管理面 API、前端静态资源)。
const NON_RELAY_PREFIXES: &[&str] = &["/api/", "/static/"];

/// 把请求路径规范化为代理面的规范形态;不属于代理面返回 None。
/// 没带 `/v1` 的新路径只在这些 AI 接口命名空间下才归一到代理面。带了 `/v1`
/// 的路径(含重复 `/v1`)不在此限——显式写给网关的代理路径一律归一。
const RELAY_NAMESPACES: &[&str] = &[
    "chat",
    "completions",
    "complete",
    "responses",
    "response",
    "messages",
    "models",
    "embeddings",
    "moderations",
    "images",
    "audio",
    "rerank",
    "files",
    "batches",
    "fine_tuning",
    "fine-tunings",
    "assistants",
    "threads",
    "uploads",
    "vector_stores",
    "containers",
    "evals",
    "realtime",
    "conversations",
    "mcp",
];

/// 把请求路径规范化为代理面的规范形态;不属于代理面返回 None。
pub(crate) fn normalize_relay_path(path: &str) -> Option<String> {
    let mut rest = path;
    let mut had_v1 = false;
    // 去掉前导 "/v1"(保留其后的斜杠),所以 "/v1/models" 变成 "/models",
    // "/v1/v1/models" 同样变成 "/models"。
    while rest.starts_with("/v1/") {
        rest = &rest[3..];
        had_v1 = true;
    }
    if rest == "/v1" {
        rest = "";
    }
    // 末尾斜杠:axum 不匹配 `/v1/models/`,顺手去掉(根路径除外)。
    if rest.len() > 1 {
        rest = rest.trim_end_matches('/');
    }
    if rest.is_empty() || rest == "/" {
        return None;
    }
    if NON_RELAY_PREFIXES.iter().any(|p| rest.starts_with(p)) {
        return None;
    }
    // 带扩展名的静态文件请求(favicon.ico / robots.txt / …)不是代理端点
    if rest
        .rsplit('/')
        .next()
        .is_some_and(|last| last.contains('.'))
    {
        return None;
    }
    // 没带 /v1 的路径:只认 AI 接口命名空间;其它未知路径维持原 404,不吸进代理面。
    if !had_v1 {
        let first = rest.trim_start_matches('/').split('/').next().unwrap_or("");
        if !RELAY_NAMESPACES.contains(&first) {
            return None;
        }
    }
    Some(format!("/v1{rest}"))
}

/// 浏览器导航(GET + 导航特征):要回落到前端页面,不做代理面改写。
fn is_browser_navigation(req: &Request) -> bool {
    if req.method() != Method::GET {
        return false;
    }
    let headers = req.headers();
    let navigate = headers
        .get("sec-fetch-mode")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("navigate"));
    let wants_html = headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim_start().starts_with("text/html"));
    navigate || wants_html
}

/// 路径别名中间件。
///
/// **必须套在整个 Router 的外面**(main.rs 用 `tower::ServiceBuilder` 包好后
/// 再 `into_make_service_with_connect_info`):axum 的 `Router::layer` 是逐路由
/// 包装,匹配之后才运行,在那里改写路径救不回已经判定的 404——2026-12-16
/// 实录:e2e 里 `/chat/completions` 一直 404,就是因为它落到了 fallback,
/// fallback 里的改写没人再路由。
pub async fn relay_path_aliases(req: Request, next: Next) -> Response {
    if is_browser_navigation(&req) {
        return next.run(req).await;
    }
    let original = req.uri().path().to_string();
    // POST /mcp 是本站的 Streamable HTTP。保留旧 GET /mcp JSON 列表和
    // /mcp/{server_key} 上游转发。SSE GET 由本站返回 405（无主动推送）。
    if matches!(original.as_str(), "/mcp" | "/mcp/")
        && (matches!(*req.method(), Method::POST | Method::OPTIONS)
            || (req.method() == Method::GET
                && req
                    .headers()
                    .get_all(axum::http::header::ACCEPT)
                    .iter()
                    .any(|value| {
                        value
                            .to_str()
                            .is_ok_and(|value| value.contains("text/event-stream"))
                    })))
    {
        return next.run(req).await;
    }
    let Some(normalized) = normalize_relay_path(&original) else {
        return next.run(req).await;
    };
    if normalized == original {
        return next.run(req).await;
    }
    let mut req = req;
    let mut parts = req.uri().clone().into_parts();
    let target = match parts.path_and_query.as_ref() {
        Some(pq) => match pq.query() {
            Some(q) => format!("{normalized}?{q}"),
            None => normalized.clone(),
        },
        None => normalized.clone(),
    };
    match target.parse::<axum::http::uri::PathAndQuery>() {
        Ok(pq) => parts.path_and_query = Some(pq),
        Err(_) => return next.run(req).await,
    }
    match axum::http::Uri::from_parts(parts) {
        Ok(uri) => *req.uri_mut() = uri,
        Err(_) => return next.run(req).await,
    }
    debug!("Relay path alias: {original} → {normalized}");
    next.run(req).await
}

/// 生成校验链的 problem+json 错误体 → OpenAI 厂商格式改写中间件。
///
/// 生成 handler 对非法 JSON(400)/schema 校验失败(422,混合宽松 schema 下
/// 仅真畸形触发)/media-type 不符(415)/body 超 2 MiB(413)输出 RFC 9457
/// problem+json;`/v1` 客户端是厂商 SDK,错误体须为
/// `{"error":{message,type,param,code}}` 形状。管线自产错误(厂商格式)与
/// auth_middleware 401(扁平体)的 Content-Type 均非 problem+json,原样放行。
/// 422 归一为 400(厂商 invalid_request_error 语义;手写时代无 422 路径)。
pub async fn problem_to_vendor_error(req: Request, next: Next) -> Response {
    let resp = next.run(req).await;
    let is_problem = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/problem+json"));
    if !is_problem {
        return resp;
    }
    let status = resp.status();
    let status = if status == StatusCode::UNPROCESSABLE_ENTITY {
        StatusCode::BAD_REQUEST
    } else {
        status
    };
    // 错误体很小;上限只是防御异常路径的内存放大。
    let bytes = match axum::body::to_bytes(resp.into_body(), 64 * 1024).await {
        Ok(b) => b,
        Err(_) => {
            return vendor_error(status, "invalid_request_error", None);
        }
    };
    let problem: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let code = problem["code"].as_str().unwrap_or("invalid_request");
    let message = problem["errors"][0]["message"]
        .as_str()
        .or_else(|| problem["title"].as_str())
        .unwrap_or("Invalid request");
    vendor_error(status, "invalid_request_error", Some((code, message)))
}

pub(crate) fn vendor_error(
    status: StatusCode,
    err_type: &str,
    code_msg: Option<(&str, &str)>,
) -> Response {
    let (code, message) = code_msg
        .map(|(c, m)| (c.to_string(), m.to_string()))
        .unwrap_or_else(|| (err_type.to_string(), "Invalid request".to_string()));
    let mut resp = (
        status,
        Json(json!({
            "error": {"message": message, "type": err_type, "param": null, "code": code}
        })),
    )
        .into_response();
    // IntoResponse 的 Json 已带 application/json;显式覆写以防未来变化。
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    resp
}

/// 生成的混合宽松请求类型 → 管线枢纽的 `Value`(flatten 摊回扩展字段)。
/// 类型只含可序列化成员,失败仅理论可能;兜底 Null 会被管线按缺 model
/// 拒绝(400 invalid_request_error),不静默放行。
fn to_body<T: Serialize>(body: T) -> Value {
    serde_json::to_value(body).unwrap_or(Value::Null)
}

/// 代理面服务(装配层实现生成 trait)。Clone 供生成 router 的
/// `.with_state(api)` per-request 提取(与管理面 facade 同一模式)。
#[derive(Clone)]
pub struct RelayService(pub AppState);

#[async_trait::async_trait]
impl ProxyApi for RelayService {
    async fn create_chat_completion(
        &self,
        body: ChatCompletionRequest,
    ) -> CreateChatCompletionResponse {
        CreateChatCompletionResponse::Raw(self.proxy(Protocol::OpenAi, to_body(body)).await)
    }

    async fn create_message(&self, body: MessagesRequest) -> CreateMessageResponse {
        CreateMessageResponse::Raw(self.proxy(Protocol::Anthropic, to_body(body)).await)
    }

    async fn create_response(&self, body: ResponsesRequest) -> CreateResponseResponse {
        CreateResponseResponse::Raw(self.proxy(Protocol::Responses, to_body(body)).await)
    }

    async fn list_models(&self) -> ListModelsResponse {
        let Ok(ctx) = relay_ctx() else {
            return ListModelsResponse::Raw(unauthorized());
        };
        let (mut models, groups) =
            crate::model_groups::catalog(&self.0, &ctx.auth_ctx.allowed_models).await;
        models.extend(groups.into_iter().map(|group| group.id));
        models.sort();
        models.dedup();
        let data: Vec<ModelListDataItem> = models
            .into_iter()
            .map(|id| ModelListDataItem {
                id,
                object: ModelListDataItemObject::Model,
                created: Some(chrono::Utc::now().timestamp()),
                owned_by: Some("aikun".to_string()),
            })
            .collect();
        ListModelsResponse::Raw(
            (
                StatusCode::OK,
                Json(ModelList {
                    object: ModelListObject::List,
                    data,
                }),
            )
                .into_response(),
        )
    }

    async fn create_embedding(&self, body: EmbeddingsRequest) -> CreateEmbeddingResponse {
        CreateEmbeddingResponse::Raw(self.passthrough("embeddings", to_body(body)).await)
    }

    async fn create_moderation(&self, body: ModerationsRequest) -> CreateModerationResponse {
        CreateModerationResponse::Raw(self.passthrough("moderations", to_body(body)).await)
    }

    async fn create_image(&self, body: ImagesRequest) -> CreateImageResponse {
        CreateImageResponse::Raw(self.passthrough("images/generations", to_body(body)).await)
    }

    async fn create_rerank(&self, body: RerankRequest) -> CreateRerankResponse {
        CreateRerankResponse::Raw(self.passthrough("rerank", to_body(body)).await)
    }

    async fn list_mcp_servers(&self) -> ListMcpServersResponse {
        if relay_ctx().is_err() {
            return ListMcpServersResponse::Raw(unauthorized());
        }
        ListMcpServersResponse::Ok(ListMcpServersResult {
            servers: aikun_channels::adapters::zcode::MCP_SERVERS
                .iter()
                .map(|(key, description)| McpServerInfo {
                    key: (*key).to_string(),
                    description: (*description).to_string(),
                })
                .collect(),
        })
    }

    async fn call_mcp_server(&self, server_key: String, body: McpRequest) -> CallMcpServerResponse {
        match relay_ctx() {
            Ok(ctx) => CallMcpServerResponse::Raw(
                crate::mcp::call_mcp(&self.0, &ctx, &server_key, to_body(body)).await,
            ),
            Err(()) => CallMcpServerResponse::Raw(unauthorized()),
        }
    }
}

impl RelayService {
    async fn proxy(&self, protocol: Protocol, body: Value) -> Response {
        match relay_ctx() {
            Ok(ctx) => {
                proxy_completion(
                    self.0.clone(),
                    ctx.claims,
                    ctx.auth_ctx,
                    protocol,
                    body,
                    &ctx.headers,
                )
                .await
            }
            Err(()) => unauthorized(),
        }
    }

    async fn passthrough(&self, path: &str, body: Value) -> Response {
        match relay_ctx() {
            Ok(ctx) => {
                passthrough_completion(
                    self.0.clone(),
                    ctx.claims,
                    ctx.auth_ctx,
                    path.to_string(),
                    body,
                    &ctx.headers,
                )
                .await
            }
            Err(()) => unauthorized(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 带不带 /v1、重复 /v1、末尾斜杠都归一到恰好一个 /v1 前缀;任何协议端点
    /// (含 /responses、/messages、/completions、/audio/*、/files 等)都覆盖。
    #[test]
    fn relay_path_aliases_normalize_to_single_v1() {
        for (input, expected) in [
            ("/chat/completions", "/v1/chat/completions"),
            ("/v1/chat/completions", "/v1/chat/completions"),
            ("/v1/v1/chat/completions", "/v1/chat/completions"),
            ("/v1/v1/v1/messages", "/v1/messages"),
            ("/models", "/v1/models"),
            ("/models/", "/v1/models"),
            ("/v1/models/", "/v1/models"),
            ("/responses", "/v1/responses"),
            ("/v1/responses", "/v1/responses"),
            ("/v1/v1/responses", "/v1/responses"),
            ("/response", "/v1/response"),
            ("/messages", "/v1/messages"),
            ("/embeddings", "/v1/embeddings"),
            ("/images/generations", "/v1/images/generations"),
            ("/moderations", "/v1/moderations"),
            ("/rerank", "/v1/rerank"),
            ("/mcp", "/v1/mcp"),
            ("/mcp/", "/v1/mcp"),
            ("/mcp/fs", "/v1/mcp/fs"),
            ("/v1/mcp/fs", "/v1/mcp/fs"),
            // 网关暂未实现的 OpenAI 旧端点也归一(由代理白名单决定 404)
            ("/completions", "/v1/completions"),
            ("/audio/speech", "/v1/audio/speech"),
            ("/files", "/v1/files"),
            ("/batches", "/v1/batches"),
            ("/v1/files", "/v1/files"),
            // 路径子资源(如 /v1/responses/{id})同样归一
            ("/responses/resp_123", "/v1/responses/resp_123"),
            ("/v1/responses/resp_123", "/v1/responses/resp_123"),
            ("/models/gpt-4", "/v1/models/gpt-4"),
            ("/messages/count_tokens", "/v1/messages/count_tokens"),
            ("/complete", "/v1/complete"),
            ("/files/file-1", "/v1/files/file-1"),
            ("/v1/v1/v1/files/file-1", "/v1/files/file-1"),
        ] {
            assert_eq!(
                normalize_relay_path(input).as_deref(),
                Some(expected),
                "input={input}"
            );
        }
    }

    /// 不属于代理面的路径不改写:根、管理面 API、前端页面兜底、静态资源/文件;
    /// 空路径与 v1 自身也交回原路由。
    #[test]
    fn relay_path_aliases_leave_other_paths_alone() {
        for path in [
            "/",
            "/v1",
            "/v1/",
            "/api/providers",
            "/api/models/prices",
            "/v1/api/providers",
            "/static/js/app.js",
            "/v1/static/js/app.js",
            "/favicon.ico",
            "/robots.txt",
            "/docs/foo.md",
            // 非 AI 命名空间的未知路径维持 404(不吸进代理面)
            "/definitely-not-a-route",
            "/providers",
            "/wallet",
            "/docs",
            "/v1beta/chat/completions",
        ] {
            assert!(normalize_relay_path(path).is_none(), "path={path}");
        }
    }

    /// 浏览器导航(GET + Accept: text/html / Sec-Fetch-Mode: navigate)不改写;
    /// SDK 的 GET /models 改写。
    #[test]
    fn browser_navigation_is_not_rewritten() {
        let nav = Request::builder()
            .method(Method::GET)
            .uri("/models")
            .header(header::ACCEPT, "text/html,application/xhtml+xml,*/*;q=0.8")
            .header("sec-fetch-mode", "navigate")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(is_browser_navigation(&nav));
        let nav_accept_only = Request::builder()
            .method(Method::GET)
            .uri("/models")
            .header(header::ACCEPT, "text/html")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(is_browser_navigation(&nav_accept_only));

        let sdk = Request::builder()
            .method(Method::GET)
            .uri("/models")
            .header(header::ACCEPT, "application/json")
            .header(header::AUTHORIZATION, "Bearer sk-x")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(!is_browser_navigation(&sdk));
        let sdk_any = Request::builder()
            .method(Method::GET)
            .uri("/models")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(!is_browser_navigation(&sdk_any));

        // POST 没有页面会用到:即便带导航特征也照常改写
        let post = Request::builder()
            .method(Method::POST)
            .uri("/chat/completions")
            .header("sec-fetch-mode", "navigate")
            .header(header::ACCEPT, "text/html")
            .body(axum::body::Body::empty())
            .unwrap();
        assert!(!is_browser_navigation(&post));
    }
}
