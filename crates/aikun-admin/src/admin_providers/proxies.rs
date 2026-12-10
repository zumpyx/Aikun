//! 代理池业务(渠道出网代理目录:socks5/http)。
//!
//! 渠道的 proxy_url 是**拷贝值**——从池里选用时把 URL 抄进渠道配置,
//! 删除池条目不影响存量渠道。传输层(reqwest socks feature)天然支持
//! socks5:// / socks5h:// / http:// / https://。

use aikun_openapi::openapi::server::errors::{
    AdminCreateProxyResponse, AdminDeleteProxyResponse, AdminListProxiesResponse,
    AdminTestProxyResponse, AdminUpdateProxyResponse,
};
use aikun_openapi::openapi::types::{
    CreateProxyRequest, ProxyPoolItem, ProxyPoolPage, ProxyTestResult, UpdateProxyRequest,
};
use aikun_store::postgres::channels_store::{NewProxyRow, ProxyUpdate};

use super::AdminProvidersService;
use crate::problem;

/// 合法代理 scheme(socks5h = 远端解析域名)。
const ALLOWED_SCHEMES: [&str; 4] = ["socks5://", "socks5h://", "http://", "https://"];

/// 经代理访问一个固定公网地址。失败也返回结果,不抛错。
async fn probe_proxy(url: &str) -> (bool, i64, Option<String>) {
    let started = std::time::Instant::now();
    let proxy = match reqwest::Proxy::all(url) {
        Ok(p) => p,
        Err(e) => return (false, 0, Some(format!("代理地址无效: {e}"))),
    };
    let client = match reqwest::Client::builder()
        .proxy(proxy)
        .timeout(std::time::Duration::from_secs(12))
        .build()
    {
        Ok(c) => c,
        Err(e) => return (false, 0, Some(e.to_string())),
    };
    let elapsed = || started.elapsed().as_millis() as i64;
    match client
        .get("https://www.cloudflare.com/cdn-cgi/trace")
        .send()
        .await
    {
        Ok(resp) => {
            let ms = elapsed();
            let status = resp.status().as_u16();
            if resp.status().is_success() {
                (true, ms, None)
            } else {
                (false, ms, Some(format!("经代理得到 HTTP {status}")))
            }
        }
        Err(e) => (false, elapsed(), Some(e.to_string())),
    }
}

impl AdminProvidersService {
    /// `GET /api/proxies`——池全量(名称序)。
    pub async fn admin_list_proxies(&self) -> AdminListProxiesResponse {
        match self.store.list_proxies().await {
            Ok(rows) => AdminListProxiesResponse::Ok(ProxyPoolPage {
                items: rows
                    .into_iter()
                    .map(|r| ProxyPoolItem {
                        id: r.id,
                        name: r.name,
                        url: r.url,
                        note: r.note,
                    })
                    .collect(),
            }),
            Err(()) => {
                tracing::error!("list proxies: query failed");
                AdminListProxiesResponse::InternalServerError(problem(
                    500,
                    "query_failed",
                    "查询代理列表失败",
                ))
            }
        }
    }

    /// `POST /api/proxies`——新增(scheme 白名单校验)。
    pub async fn admin_create_proxy(&self, body: CreateProxyRequest) -> AdminCreateProxyResponse {
        let name = body.name.trim().to_string();
        let url = body.url.trim().to_string();
        if name.is_empty() || url.is_empty() {
            return AdminCreateProxyResponse::BadRequest(problem(
                400,
                "invalid_request",
                "name 与 url 必填",
            ));
        }
        if !ALLOWED_SCHEMES.iter().any(|s| url.starts_with(s)) {
            return AdminCreateProxyResponse::BadRequest(problem(
                400,
                "invalid_scheme",
                "url 必须以 socks5:// socks5h:// http:// https:// 开头",
            ));
        }
        match self
            .store
            .create_proxy(NewProxyRow {
                name,
                url,
                note: body.note.unwrap_or_default(),
            })
            .await
        {
            Ok(r) => AdminCreateProxyResponse::Created(ProxyPoolItem {
                id: r.id,
                name: r.name,
                url: r.url,
                note: r.note,
            }),
            Err(()) => {
                AdminCreateProxyResponse::BadRequest(problem(502, "store_error", "代理写入失败"))
            }
        }
    }

    /// `PATCH /api/proxies/{id}`。只改池内条目,渠道上已拷贝的地址不动。
    pub async fn admin_update_proxy(
        &self,
        id: String,
        body: UpdateProxyRequest,
    ) -> AdminUpdateProxyResponse {
        let name = body
            .name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let url = body
            .url
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let note = body.note.map(|s| s.trim().to_string());
        if name.is_none() && url.is_none() && note.is_none() {
            return AdminUpdateProxyResponse::BadRequest(problem(
                400,
                "no_fields_to_update",
                "没有可更新的字段",
            ));
        }
        if let Some(url) = &url
            && !ALLOWED_SCHEMES.iter().any(|s| url.starts_with(s))
        {
            return AdminUpdateProxyResponse::BadRequest(problem(
                400,
                "invalid_scheme",
                "url 必须以 socks5:// socks5h:// http:// https:// 开头",
            ));
        }
        match self
            .store
            .update_proxy(&id, &ProxyUpdate { name, url, note })
            .await
        {
            Ok(Some(r)) => AdminUpdateProxyResponse::Ok(ProxyPoolItem {
                id: r.id,
                name: r.name,
                url: r.url,
                note: r.note,
            }),
            Ok(None) => AdminUpdateProxyResponse::NotFound(problem(404, "not_found", "代理不存在")),
            Err(()) => {
                AdminUpdateProxyResponse::BadRequest(problem(400, "store_error", "代理更新失败"))
            }
        }
    }

    /// `POST /api/proxies/{id}`——经该代理访问公网,返回是否连通。
    pub async fn admin_test_proxy(&self, id: String) -> AdminTestProxyResponse {
        let url = match self.store.list_proxies().await {
            Ok(rows) => rows.into_iter().find(|r| r.id == id).map(|r| r.url),
            Err(()) => {
                return AdminTestProxyResponse::NotFound(problem(404, "not_found", "代理不存在"));
            }
        };
        let Some(url) = url else {
            return AdminTestProxyResponse::NotFound(problem(404, "not_found", "代理不存在"));
        };
        let (ok, latency_ms, error) = probe_proxy(&url).await;
        AdminTestProxyResponse::Ok(ProxyTestResult {
            ok,
            latency_ms,
            error: Some(error),
        })
    }

    /// `DELETE /api/proxies/{id}`。
    pub async fn admin_delete_proxy(&self, id: String) -> AdminDeleteProxyResponse {
        match self.store.delete_proxy(&id).await {
            Ok(true) => AdminDeleteProxyResponse::NoContent,
            Ok(false) => {
                AdminDeleteProxyResponse::NotFound(problem(404, "not_found", "代理不存在"))
            }
            Err(()) => {
                AdminDeleteProxyResponse::NotFound(problem(502, "store_error", "代理删除失败"))
            }
        }
    }
}
