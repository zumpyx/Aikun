//! Z.ai Coding Plan(API Key 形态,国际区)适配器。
//!
//! 通过 Z.ai 官方兼容 API 调用，独立于 ZCode 应用账号。
//! OpenAI Chat 使用 /api/coding/paas/v4，Anthropic 使用 /api/anthropic。
//! 两者沿用标准协议的 URL 拼接与 API Key 鉴权。
//! https://docs.z.ai/devpack/tool/others

use crate::ChannelAdapter;

pub struct ZaiPlanAdapter;

pub const KIND: &str = "zai-plan";

impl ChannelAdapter for ZaiPlanAdapter {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn label(&self) -> &'static str {
        "Z.ai Coding Plan(API Key)"
    }

    fn is_proxy_app(&self) -> bool {
        true
    }

    fn description(&self) -> &'static str {
        "Z.ai 国际站 Coding Plan 专用 API Key，支持 OpenAI Chat 和 Anthropic Messages。国内 BigModel 凭证不通用。"
    }
}
