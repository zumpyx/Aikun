//! MiniMax Code 渠道适配器（官方 managed-login 反代）。
//!
//! 对照 MiniMax-AI/minimax-code：
//! * 国内：`https://agent.minimax.cn/mavis/api/v1/llm/v1`
//! * 国际：`https://agent.minimax.io/mavis/api/v1/llm/v1`
//! * 协议 Anthropic Messages，鉴权 `Authorization: Bearer`（登录后的 access token）
//! * 凭证托管：渠道行 `api_key` 存 refresh token，access token 由网关在发送前
//!   换、过期前续（只存 access token 的渠道过一阵就 401）
//! * 模型以官方 catalog 为准：MiniMax-M3 / M3.1-Flash / M2.7 / M2.7-highspeed

use aikun_protocol::Protocol;
use serde_json::Value;

use crate::ChannelAdapter;
use crate::provider::Provider;

pub struct MiniMaxCodeAdapter;

pub const KIND: &str = "minimax-code";

pub const CN_BASE: &str = "https://agent.minimax.cn/mavis/api/v1/llm/v1";
pub const INTL_BASE: &str = "https://agent.minimax.io/mavis/api/v1/llm/v1";

pub const DEFAULT_MODELS: &[&str] = &[
    "MiniMax-M3",
    "MiniMax-M3.1-Flash",
    "MiniMax-M2.7",
    "MiniMax-M2.7-highspeed",
];

/// 国内账号判定:备注带「国内」、官网或地址含 minimax.cn。账号网关 / 额度接口
/// 的域名按它选(二进制侧 minimax_code::region_of)。
pub fn is_cn(provider: &Provider) -> bool {
    let note = provider.note.to_lowercase();
    let website = provider.website_url.to_lowercase();
    let base = format!(
        "{} {}",
        provider.openai_base_url, provider.anthropic_base_url
    )
    .to_lowercase();
    note.contains("国内") || website.contains("minimax.cn") || base.contains("minimax.cn")
}

impl ChannelAdapter for MiniMaxCodeAdapter {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn label(&self) -> &'static str {
        "MiniMax Code"
    }

    fn is_proxy_app(&self) -> bool {
        true
    }

    /// 行内 api_key 是 refresh token（在线登录自动写入）；access token 发送前换。
    fn oauth_managed(&self) -> bool {
        true
    }

    fn description(&self) -> &'static str {
        "MiniMax Code 订阅反代。推荐在线登录；手填时 API Key 填 OAuth refresh token，\
         只勾选 Anthropic。国内 Base 填 https://agent.minimax.cn/mavis/api/v1/llm/v1"
    }

    fn chat_url(&self, provider: &Provider, protocol: Protocol) -> String {
        let configured = crate::provider::base_url_for(provider, protocol);
        let base = if configured.trim().is_empty() {
            if is_cn(provider) { CN_BASE } else { INTL_BASE }
        } else {
            configured
        };
        crate::url::build_api_url(base, "/messages")
    }

    fn models_url(&self, base_url: &str, _protocol: Protocol) -> String {
        crate::url::build_api_url(base_url, "/models")
    }

    fn prepare_request(&self, _provider: &Provider, _protocol: Protocol, body: &mut Value) {
        // 官方默认模型。请求没带 model 时补上，避免上游 400。
        if body
            .get("model")
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .is_empty()
        {
            body["model"] = Value::String("MiniMax-M3.1-Flash".into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 注册表:类型合法、归入反代应用;凭证托管(行内 api_key 是 refresh token,
    /// 管理面据此禁复制、不在表单里换发),但不是「一律直连」——走渠道代理。
    #[test]
    fn registry_kind_is_oauth_managed() {
        let reg = crate::registry();
        assert!(reg.is_valid_kind(KIND));
        assert_eq!(reg.resolve(KIND).kind(), KIND);
        assert!(reg.proxy_kinds().contains(&KIND));
        assert!(reg.resolve(KIND).oauth_managed(), "凭证托管渠道");
        assert!(
            !reg.resolve("generic").oauth_managed(),
            "其余类型默认不托管"
        );
        assert!(!reg.resolve(KIND).force_direct(), "走渠道代理");
        assert!(!DEFAULT_MODELS.is_empty());
    }
}
