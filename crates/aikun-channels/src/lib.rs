//! 渠道适配层(Channel adapters)。
//!
//! 注意:这不是运行时插件系统(roadmap-v0.5「明确不做:插件系统」)——适配器
//! 在编译期静态注册,只是把"厂商与标准协议的差异"收敛到一个 trait 里。
//!
//! 每一种上游"渠道类型"(channel kind)实现一个 [`ChannelAdapter`]:它决定
//! 请求发到哪个 URL、带什么鉴权头、发送前后要不要对请求体 / 响应体 / SSE
//! 事件做厂商特有的修补。HTTP 发送、超时、代理、故障转移与协议转换仍由
//! 公共层负责,适配器只描述"这个厂商和标准协议有什么不同"。
//!
//! ## 新增一个渠道类型(三步)
//!
//! 1. 在 `src/adapters/` 下新建 `xxx.rs`,实现 [`ChannelAdapter`]
//!    (通常只需覆写 `kind` / `label` 和少数几个钩子,其余用默认实现);
//! 2. 在 `src/adapters/mod.rs` 加一行 `pub mod xxx;`,并在
//!    [`registry::ChannelRegistry::builtin`]
//!    里加一行 `reg.register(Arc::new(xxx::XxxAdapter))`;
//! 3. 管理端添加渠道时在「渠道类型」下拉中选择它(值写入 providers.channel_kind)。
//!
//! 上游本身就兼容 OpenAI / Anthropic 协议时不需要写代码:用默认的
//! `generic` 类型、填好 Base URL 即可。

use serde_json::Value;

use aikun_protocol::{Protocol, SseEvent};

pub mod adapters;
pub mod provider;
pub mod url;
pub mod uuid;

pub use adapters::{adapter_for, registry};
pub use provider::*;
pub use url::build_api_url;

/// 渠道适配器接口。所有方法都有与现网行为一致的默认实现,
/// 适配器只覆写和标准协议不同的部分。
///
/// 方法均为同步:网络 I/O 统一在二进制侧的 `transport::send_request` 里完成,
/// 适配器只做请求 / 响应的"形状修补",便于单测、也不引入 async-trait 依赖。
pub trait ChannelAdapter: Send + Sync + 'static {
    /// 渠道类型标识,写入 providers.channel_kind(小写、稳定、不可改名)。
    fn kind(&self) -> &'static str;

    /// 管理端展示名。
    fn label(&self) -> &'static str;

    /// 管理端展示的说明文字。
    fn description(&self) -> &'static str {
        ""
    }

    /// 是否为占位 / 实验性实现(真实协议尚未接入),管理端会加提示。
    fn experimental(&self) -> bool {
        false
    }

    /// 是否为「反代应用」渠道(ZCode / MiniMax Code / Grok Build / Kimi Code /
    /// WorkBuddy / Qoder 这类自带账号体系的反代应用)。管理面据此给渠道分类别
    /// (`category` = proxy / standard,渠道列表按它筛选);默认 false。类别表由
    /// `ChannelRegistry::proxy_kinds` 从这里推导,新增渠道类型不需要再改分类 SQL。
    fn is_proxy_app(&self) -> bool {
        false
    }

    /// 是否为「OAuth 凭证托管」渠道:渠道行 `api_key` 存的是 refresh token,
    /// access token 由二进制侧的凭证管理器在发送前换好。管理面据此拦下会把
    /// 轮换 refresh token 复制成两份的操作(复制渠道),并决定拉模型走哪条
    /// 路径。默认 false;运行时是否真的托管以凭证管理器的登记为准。
    fn oauth_managed(&self) -> bool {
        false
    }

    /// 是否「一律直连」的渠道:出网不走渠道代理,也不读环境变量代理
    /// (HTTP_PROXY / HTTPS_PROXY / ALL_PROXY——reqwest 默认会继承它们,`proxy_url`
    /// 留空并不等于直连)。Kimi Code 用:用户要求它一律直连,即便渠道行里填了代理
    /// 也忽略。发送、健康探测、实测、拉模型各处据此选客户端(二进制侧
    /// transport::cached_client_for)。默认 false。
    fn force_direct(&self) -> bool {
        false
    }

    /// 给定上游协议的端点路径(相对 Base URL)。
    fn endpoint_path(&self, protocol: Protocol) -> &'static str {
        default_endpoint_path(protocol)
    }

    /// 对话请求的完整上游 URL。
    fn chat_url(&self, provider: &Provider, protocol: Protocol) -> String {
        crate::url::build_api_url(
            crate::provider::base_url_for(provider, protocol),
            self.endpoint_path(protocol),
        )
    }

    /// 模型列表 / 健康探测 URL。只拿 base_url:管理端「获取模型」在渠道
    /// 落库之前就会调用,没有完整的 Provider。
    fn models_url(&self, base_url: &str, _protocol: Protocol) -> String {
        crate::url::build_api_url(base_url, "/models")
    }

    /// 返回鉴权头(纯数据,不碰 RequestBuilder——crate 纯净度要求零 reqwest)。
    /// 默认:anthropic 协议同时带 x-api-key 与 Bearer(部分兼容上游只认
    /// Authorization)加 anthropic-version,其余协议带 Bearer。
    fn auth_headers(&self, api_key: &str, protocol: Protocol) -> Vec<(&'static str, String)> {
        default_auth_headers(api_key, protocol)
    }

    /// 鉴权之外的附加上游请求头(客户端伪装 / beta 头等;纯数据,
    /// 每次请求调用一次,可生成 per-request 值)。默认空。
    fn extra_headers(&self, _protocol: Protocol) -> Vec<(&'static str, String)> {
        Vec::new()
    }

    /// 带完整上下文的附加上游请求头:需要渠道行(设备 / 会话标识)或请求体
    /// (模型名、首条 user 消息)时覆写。默认退回 [`Self::extra_headers`]。
    /// 发送层在有渠道行与请求体时调用它(`provider` / `body` 在健康探测、
    /// 拉模型等没有上下文的调用点为 `None`,覆写方必须容忍 None)。
    fn extra_headers_for(
        &self,
        _provider: Option<&Provider>,
        protocol: Protocol,
        _body: Option<&Value>,
    ) -> Vec<(&'static str, String)> {
        self.extra_headers(protocol)
    }

    /// 发送前修补上游请求体(已完成协议转换与模型映射)。
    fn prepare_request(&self, _provider: &Provider, _protocol: Protocol, _body: &mut Value) {}

    /// 非流式 200 响应体在校验 / 转换前的修补(例如把厂商私有信封
    /// 拆成标准协议形状)。
    fn normalize_response(&self, _protocol: Protocol, _body: &mut Value) {}

    /// 流式响应中每个 SSE 事件在协议转换前的修补。
    fn normalize_stream_event(&self, _protocol: Protocol, _event: &mut SseEvent) {}
}

/// 各协议的标准端点路径。
pub fn default_endpoint_path(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::OpenAi => "/chat/completions",
        Protocol::Anthropic => "/messages",
        Protocol::Responses => "/responses",
    }
}

/// 默认鉴权头,与重构前 proxy/client.rs 的 apply_auth 完全一致。
pub fn default_auth_headers(api_key: &str, protocol: Protocol) -> Vec<(&'static str, String)> {
    match protocol {
        Protocol::Anthropic => vec![
            ("x-api-key", api_key.to_string()),
            ("Authorization", format!("Bearer {api_key}")),
            ("anthropic-version", "2023-06-01".to_string()),
        ],
        Protocol::OpenAi | Protocol::Responses => {
            vec![("Authorization", format!("Bearer {api_key}"))]
        }
    }
}
