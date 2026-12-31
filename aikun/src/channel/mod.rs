//! 渠道层:渠道适配器(adapter)、公共 HTTP 传输(transport)、选路(selector)、
//! 渠道拓扑快照(registry,阶段 3)、渠道熔断(breaker,9.5)、健康检查
//! (health)与模型测试矩阵(model_test);订阅渠道的 OAuth 凭证管理器
//! (oauth)与各订阅渠道的账号模块(grok_build、kimi_code、…)。
//!
//! `registry` 模块是进程内渠道拓扑快照(roadmap 阶段 3);适配器的类型
//! 注册表函数在 `aikun_channels::registry`(直接引用,避免与本模块重名)。

pub mod account_info;
pub(crate) mod activity_schedule;
pub mod breaker;
pub mod capacity;
pub mod capacity_api;
pub mod capacity_runtime;
pub mod clock;
pub mod cooldown;
pub mod egress;
pub mod grok_build;
pub mod health;
pub mod kimi_code;
pub mod minimax_code;
pub mod model_test;
pub mod oauth;
pub mod qoder;
pub mod registry;
pub mod selector;
pub mod sse_fold;
pub mod transport;
pub mod workbuddy;

#[cfg(test)]
pub(crate) mod test_support;

pub use aikun_channels::ChannelAdapter;

use axum::{Json, http::StatusCode};
use serde_json::{Value, json};

/// 手写管理面路由(订阅渠道的登录 / 账号信息)的 problem 形态错误体:与
/// main.rs 的 `minimax_error` 同形,前端 `errMsg` 取 `detail`。管理面约定
/// 业务实现不产 401/403(前端把 401 当会话过期),调用方用 400 / 404 / 502。
pub(crate) fn problem(
    status: StatusCode,
    code: &str,
    detail: impl Into<String>,
) -> (StatusCode, Json<Value>) {
    (
        status,
        Json(json!({
            "error": code,
            "code": code,
            "detail": detail.into(),
            "status": status.as_u16(),
            "title": status.canonical_reason().unwrap_or("Error"),
        })),
    )
}
