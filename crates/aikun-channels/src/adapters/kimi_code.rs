//! Kimi Code 渠道适配器(官方订阅通道:国内 `https://api.kimi.com/coding/v1`、
//! 国际 `https://api.kimi.ai/coding/v1`)。
//!
//! 对照 MoonshotAI/kimi-code(HEAD 262d0ce)与 router-for-me/CLIProxyAPI(52532d8):
//! * 对话:主路径是 Anthropic Messages `{base}/messages?beta=true`——官方 CLI 的
//!   anthropic 协议模型标 `betaApi: true`(core/src/llm/builtin/provider/kimi/index.ts:31),
//!   base 先剥掉尾部 v1 再由 SDK 拼回 `/v1/messages`
//!   (agent-core-v2/src/provider-catalog/providerCatalogService.ts:574-578);
//!   CLIProxyAPI 直接打 `%s/v1/messages?beta=true`(claude_executor_execute.go:35)。
//!   另有 OpenAI 兼容的 `{base}/chat/completions`。base 已含版本段 `coding/v1`,走默认
//!   端点路径,`build_api_url` 不会再补 `/v1`;手填成不带 v1 的 `…/coding` 时它会补上。
//! * 鉴权**只发 `Authorization: Bearer <access token>`**(官方 CLI 把 SDK 的 apiKey 作
//!   Bearer 发出;不发 `x-api-key`)。Anthropic 协议另带 `anthropic-version`(Anthropic
//!   SDK 的默认头,Claude Code 类下游也发)。
//! * 附加头是**网关自己的诚实身份**:官方文档明文「第三方客户端伪装官方 User-Agent 属
//!   违规、可能导致会员权益被封」,所以 UA 是 `aikun/<版本>`、`X-Msh-Platform: aikun`,
//!   不伪装 `kimi-code-cli/<官方版本>`。设备标识 `X-Msh-Device-Id`(identity.ts:25-54 官方
//!   持久化在 `~/.kimi-code/device_id`):有渠道行时由渠道 id 稳定派生(同一渠道恒定,
//!   利于风控归因),没有渠道行的调用点(健康探测 / 拉模型 / OAuth 端点)用进程级 UUID。
//!   `X-Msh-Session-Id` / `X-Msh-Trace-Id` / `X-Msh-Agent-Mode` 在官方与全部参考实现里
//!   都不存在,不发。
//! * 请求体修补:Kimi 的 thinking 形态是 `{type: enabled|disabled}` + `output_config.effort`,
//!   没有 `budget_tokens`(kimi/protocol.ts:177-192);工具 schema 要归一化(内联 `$ref`、
//!   根节点显式 `type: object`),未归一化的 Codex 类工具 schema 会被上游 400
//!   (CLIProxyAPI kimi_executor.go:1595-1739、issue #6578)。
//! * 渠道的 `api_key` 存 OAuth refresh token;access token 由二进制侧的凭证管理器在
//!   发送前换好(channel/oauth.rs),本适配器只认 Bearer 值。
//! * 出网**一律直连**:本类型声明 [`ChannelAdapter::force_direct`],发送层的客户端忽略
//!   渠道代理与环境变量代理(用户指定;reqwest 默认会继承 HTTP_PROXY / HTTPS_PROXY)。

use std::cell::Cell;
use std::sync::{LazyLock, Mutex, OnceLock};

use aikun_protocol::Protocol;
use serde_json::{Map, Value};

use crate::ChannelAdapter;
use crate::provider::Provider;
use crate::uuid::{derived_uuid, random_uuid};

pub struct KimiCodeAdapter;

pub const KIND: &str = "kimi-code";

/// 国内站(kimi.com)与国际站(kimi.ai)的 API base;两套账号体系互不鉴权。
pub const CN_BASE: &str = "https://api.kimi.com/coding/v1";
pub const INTL_BASE: &str = "https://api.kimi.ai/coding/v1";

/// OAuth 设备码登录的公开 client_id(官方 CLI 硬编码:packages/oauth/src/constants.ts:16;
/// CLIProxyAPI、cc-switch 一致)。公开客户端,无 secret。
pub const OAUTH_CLIENT_ID: &str = "17e5f671-d194-4dfb-9706-5516cb48c098";

/// 目录拉取失败时的兜底模型(官方文档列出的当前模型 id,按档位从低到高)。
pub const DEFAULT_MODELS: &[&str] = &[
    "kimi-for-coding",
    "k3",
    "k3-256k",
    "k3.1-pro",
    "kimi-for-coding-highspeed",
    "k3.1-pro-highspeed",
];

/// Anthropic Messages 主路径的 query(官方 CLI 的 `betaApi` / CLIProxyAPI 同款)。
const MESSAGES_QUERY: &str = "beta=true";

/// `X-Msh-Platform`:网关自己的平台标识(官方 CLI 是 `kimi_code_cli`,CLIProxyAPI 用自己
/// 的名字——三家实现取值不同都能工作)。
const PLATFORM: &str = "aikun";

/// 内联 `$ref` 时允许访问的节点总数上限:共享定义被多处引用会成倍展开(很小的输入
/// 可以膨胀成很大的输出),超限后剩下的 `$ref` 原样保留(CLIProxyAPI 同样有展开预算)。
const INLINE_NODE_BUDGET: usize = 20_000;

/// 内联 `$ref` 的最大嵌套展开层数(官方 kimi-code schema.ts 的 `MAX_REF_DEPTH = 8`):
/// 超过的引用原样保留。没有它,一条几十万字节、层层互相引用的 schema 就能让
/// 递归内联撑爆 tokio 工作线程栈,整个网关进程中止。
const MAX_REF_DEPTH: usize = 8;

/// 这些关键字下面是数据不是 schema(`enum` / `const` / `default` / `examples` 里出现的
/// `$ref` 键是用户数据),遍历时不下钻。只在 schema 关键字的位置生效:
/// [`SUBSCHEMA_MAP_KEYWORDS`] 里同名的条目是属性 / 定义的名字,照常下钻。
const DATA_KEYWORDS: [&str; 4] = ["enum", "const", "default", "examples"];

/// 值是「名字 → 子 schema」表的关键字:表里的键是用户起的名字(`default`、`enum` …
/// 都可能是属性名),不是关键字。
const SUBSCHEMA_MAP_KEYWORDS: [&str; 5] = [
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
];

// ---------- 诚实身份:版本、UA、设备标识 ----------

fn version_cell() -> &'static Mutex<String> {
    static VERSION: LazyLock<Mutex<String>> =
        LazyLock::new(|| Mutex::new(env!("CARGO_PKG_VERSION").to_string()));
    &VERSION
}

/// 注入网关版本串(UA 与 `X-Msh-Version` 同源)。二进制启动时用自己的
/// `CARGO_PKG_VERSION` 调一次(同 `breaker::configure` 的启动注入做法);没注入时是本
/// crate 的版本号。空串忽略。
pub fn set_gateway_version(version: &str) {
    let v = version.trim();
    if v.is_empty() {
        return;
    }
    *version_cell().lock().unwrap_or_else(|e| e.into_inner()) = v.to_string();
}

/// 网关版本串。
pub fn gateway_version() -> String {
    version_cell()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// 进程级设备标识:健康探测 / 拉模型 / OAuth 端点这类没有渠道行的调用点用。
pub fn process_device_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(random_uuid)
}

/// `X-Msh-Device-Id`:有渠道行 → 由渠道 id 稳定派生(同一渠道恒定,风控归因稳定);
/// 没有(或 id 为空)→ 进程级 UUID。
pub fn device_id_for(provider: Option<&Provider>) -> String {
    match provider.map(|p| p.id.trim()).filter(|id| !id.is_empty()) {
        Some(id) => derived_uuid(&format!("kimi-code/device/{id}")),
        None => process_device_id().to_string(),
    }
}

/// 网关的诚实身份头:`User-Agent: aikun/<版本>`、平台、版本、设备标识。
fn identity_headers(device_id: String) -> Vec<(&'static str, String)> {
    let version = gateway_version();
    vec![
        ("User-Agent", format!("aikun/{version}")),
        ("X-Msh-Platform", PLATFORM.to_string()),
        ("X-Msh-Version", version),
        ("X-Msh-Device-Id", device_id),
    ]
}

/// 国内账号判定:备注带「国内」、官网或地址含 `kimi.com`(与 MiniMax 的 `is_cn` 同构;
/// 国际站是 `kimi.ai`,不会误中)。否则按国际。OAuth host、额度接口的域名按它选
/// (二进制侧 kimi_code::Region)。
pub fn is_cn(provider: &Provider) -> bool {
    let note = provider.note.to_lowercase();
    let website = provider.website_url.to_lowercase();
    let base = format!(
        "{} {}",
        provider.openai_base_url, provider.anthropic_base_url
    )
    .to_lowercase();
    note.contains("国内") || website.contains("kimi.com") || base.contains("kimi.com")
}

/// 渠道行没填地址时的默认 base(国内站 / 国际站)。
pub fn default_base(provider: &Provider) -> &'static str {
    if is_cn(provider) { CN_BASE } else { INTL_BASE }
}

// ---------- 请求体修补 ----------

/// 删掉 `thinking.budget_tokens`:Kimi 的 thinking 形态是 `{type: enabled|disabled}`,
/// 推理档位走 `output_config.effort`(一期不替客户端填)。`thinking` 不是对象时不动。
pub fn strip_budget_tokens(body: &mut Value) {
    if let Some(thinking) = body.get_mut("thinking")
        && let Some(obj) = thinking.as_object_mut()
    {
        obj.remove("budget_tokens");
    }
}

/// 逐个工具归一化 schema。两种形态都认:Anthropic 的 `tools[].input_schema` 与 OpenAI
/// chat 的 `tools[].function.parameters`——协议转换会把前者原样搬进后者(Codex 类
/// 客户端的 `$defs` 正是从这条路进到 `/messages` 的)。
fn normalize_tool_schemas(body: &mut Value) {
    let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) else {
        return;
    };
    for tool in tools {
        for path in [
            ["function", "parameters"].as_slice(),
            ["input_schema"].as_slice(),
        ] {
            if value_at(tool, path).is_some_and(Value::is_object)
                && let Some(schema) = value_at_mut(tool, path)
            {
                *schema = normalize_tool_schema(schema);
            }
        }
    }
}

/// 按路径取嵌套值;任一层缺失即 None。
fn value_at<'a>(mut node: &'a Value, path: &[&str]) -> Option<&'a Value> {
    for key in path {
        node = node.get(*key)?;
    }
    Some(node)
}

fn value_at_mut<'a>(mut node: &'a mut Value, path: &[&str]) -> Option<&'a mut Value> {
    for key in path {
        node = node.get_mut(*key)?;
    }
    Some(node)
}

/// 把工具 schema 归一化成上游认的形态:
/// * 根节点缺 `type` 时补 `"object"`(Anthropic 工具 schema 的硬性要求);
/// * 内联指向**本 schema 内**的 `$ref`(`#/$defs/X`、`#/definitions/X` 等 JSON Pointer),
///   目标里的引用继续内联;`$ref` 的兄弟键(描述、约束)并入,同名键以兄弟为准;
/// * 引用全部内联干净后删掉 `$defs` / `definitions`;
/// * 解析不了的一律原样保留:外部 URI、指针找不到、循环引用、超出展开预算、嵌套
///   超过 [`MAX_REF_DEPTH`]——此时定义表也留着,文档保持自洽。
///
/// 非对象的 schema(布尔 schema等)原样返回。
pub fn normalize_tool_schema(schema: &Value) -> Value {
    if !schema.is_object() {
        return schema.clone();
    }
    let budget = Cell::new(INLINE_NODE_BUDGET);
    let mut out = inline_refs(schema, schema, &mut Vec::new(), &budget, 0, true);
    let all_inlined = !contains_ref(&out, true);
    if let Some(obj) = out.as_object_mut() {
        obj.entry("type")
            .or_insert_with(|| Value::String("object".into()));
        if all_inlined {
            obj.remove("$defs");
            obj.remove("definitions");
        }
    }
    out
}

/// 递归内联本文档内的 `$ref`。`active` 是正在展开的引用栈(同一个引用再次出现 =
/// 循环,原样保留);`budget` 是剩余的可访问节点数;`depth` 是当前嵌套展开的层数
/// (达到 [`MAX_REF_DEPTH`] 的引用原样保留);`keywords` 为真表示当前对象的键是
/// schema 关键字,为假表示是「名字 → 子 schema」表里的名字(此时 `$ref`、
/// [`DATA_KEYWORDS`] 都不当关键字看)。
fn inline_refs(
    node: &Value,
    root: &Value,
    active: &mut Vec<String>,
    budget: &Cell<usize>,
    depth: usize,
    keywords: bool,
) -> Value {
    let Value::Object(map) = node else {
        // 数组(allOf / anyOf / items 的元组形态 …)逐元素下钻;标量原样
        return match node {
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| inline_refs(item, root, active, budget, depth, keywords))
                    .collect(),
            ),
            _ => node.clone(),
        };
    };
    let reference = match map.get("$ref") {
        Some(Value::String(r)) if keywords && !active.iter().any(|a| a == r) => Some(r.clone()),
        _ => None,
    };
    if let Some(reference) = reference
        && depth < MAX_REF_DEPTH
        && let Some(target) = resolve_pointer(root, &reference)
        && budget.get() > 0
    {
        budget.set(budget.get() - 1);
        active.push(reference);
        let mut merged = inline_refs(target, root, active, budget, depth + 1, true);
        active.pop();
        if let Some(merged) = merged.as_object_mut() {
            for (key, value) in map {
                if key == "$ref" {
                    continue;
                }
                merged.insert(
                    key.clone(),
                    inline_refs(value, root, active, budget, depth + 1, true),
                );
            }
        }
        return merged;
    }
    let mut out = Map::with_capacity(map.len());
    for (key, value) in map {
        let is_data = keywords && DATA_KEYWORDS.contains(&key.as_str());
        // 名字表里的键不是关键字:它的值是子 schema,按关键字位置下钻
        let child_keywords = !(keywords && SUBSCHEMA_MAP_KEYWORDS.contains(&key.as_str()));
        let value = if is_data {
            value.clone()
        } else {
            inline_refs(value, root, active, budget, depth, child_keywords)
        };
        out.insert(key.clone(), value);
    }
    Value::Object(out)
}

/// 解析本文档内的 JSON Pointer 引用(`#/a/b`,RFC 6901 的 `~0` / `~1` 转义)。只认 `#/`
/// 开头的本地引用:外部 URI、`#`(指向自身 = 循环)、非字符串一律 None(原样保留)。
fn resolve_pointer<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let pointer = reference.strip_prefix("#/")?;
    let mut current = root;
    for raw in pointer.split('/') {
        let token = raw.replace("~1", "/").replace("~0", "~");
        current = match current {
            Value::Object(map) => map.get(&token)?,
            Value::Array(items) => items.get(token.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

/// 文档里是否还有(字符串值的)`$ref`——数据关键字(`enum` / `default` …)里的不算,
/// 与 [`inline_refs`] 不下钻它们的口径一致(`keywords` 的含义同 [`inline_refs`])。
fn contains_ref(node: &Value, keywords: bool) -> bool {
    match node {
        Value::Object(map) => {
            (keywords && map.get("$ref").is_some_and(Value::is_string))
                || map.iter().any(|(k, v)| {
                    let is_data = keywords && DATA_KEYWORDS.contains(&k.as_str());
                    let child_keywords =
                        !(keywords && SUBSCHEMA_MAP_KEYWORDS.contains(&k.as_str()));
                    !is_data && contains_ref(v, child_keywords)
                })
        }
        Value::Array(items) => items.iter().any(|item| contains_ref(item, keywords)),
        _ => false,
    }
}

impl ChannelAdapter for KimiCodeAdapter {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn label(&self) -> &'static str {
        "Kimi Code"
    }

    fn is_proxy_app(&self) -> bool {
        true
    }

    /// 渠道行 api_key 存 OAuth refresh token,access token 由凭证管理器换发。
    fn oauth_managed(&self) -> bool {
        true
    }

    /// 一律直连:发送、健康探测、实测、拉模型都不走渠道代理与环境变量代理。
    fn force_direct(&self) -> bool {
        true
    }

    fn description(&self) -> &'static str {
        "Kimi Code 订阅反代(国内 / 国际站)。API Key 填 OAuth refresh token 或用在线登录,\
         不要与官方 Kimi Code CLI 共用同一份凭证(refresh token 单次轮换,会互踢)。一律\
         直连,Anthropic / OpenAI 两种协议"
    }

    /// Anthropic → `{base}/messages?beta=true`;OpenAI → `{base}/chat/completions`。
    /// 地址留空时按国内 / 国际判定取默认站。
    fn chat_url(&self, provider: &Provider, protocol: Protocol) -> String {
        let configured = crate::provider::base_url_for(provider, protocol);
        let base = if configured.trim().is_empty() {
            default_base(provider)
        } else {
            configured
        };
        let url = crate::url::build_api_url(base, self.endpoint_path(protocol));
        if protocol != Protocol::Anthropic {
            return url;
        }
        let separator = if url.contains('?') { '&' } else { '?' };
        format!("{url}{separator}{MESSAGES_QUERY}")
    }

    fn models_url(&self, base_url: &str, _protocol: Protocol) -> String {
        crate::url::build_api_url(base_url, "/models")
    }

    /// 只发 Bearer(Anthropic 协议另带 anthropic-version);**不发 `x-api-key`**。
    fn auth_headers(&self, api_key: &str, protocol: Protocol) -> Vec<(&'static str, String)> {
        let mut headers = vec![("Authorization", format!("Bearer {api_key}"))];
        if protocol == Protocol::Anthropic {
            headers.push(("anthropic-version", "2023-06-01".to_string()));
        }
        headers
    }

    /// 无上下文形态(健康探测 / 拉模型 / OAuth 端点):设备标识用进程级 UUID。
    fn extra_headers(&self, _protocol: Protocol) -> Vec<(&'static str, String)> {
        identity_headers(device_id_for(None))
    }

    /// 有渠道行时设备标识由渠道 id 稳定派生。
    fn extra_headers_for(
        &self,
        provider: Option<&Provider>,
        _protocol: Protocol,
        _body: Option<&Value>,
    ) -> Vec<(&'static str, String)> {
        identity_headers(device_id_for(provider))
    }

    /// 删 `thinking.budget_tokens`、归一化工具 schema;其余原样(`cache_control`、
    /// thinking 签名等由下游决定)。
    fn prepare_request(&self, _provider: &Provider, _protocol: Protocol, body: &mut Value) {
        strip_budget_tokens(body);
        normalize_tool_schemas(body);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn provider() -> Provider {
        let mut p = crate::provider::tests::bare_provider();
        p.id = "chan-1".into();
        p.channel_kind = KIND.into();
        p.openai_base_url = CN_BASE.into();
        p.anthropic_base_url = CN_BASE.into();
        p.note = "[国内] 手动添加".into();
        p
    }

    /// 按头名取值(大小写不敏感)。
    fn get(headers: &[(&'static str, String)], name: &str) -> Option<String> {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    }

    fn uuid_shaped(s: &str) -> bool {
        let parts: Vec<&str> = s.split('-').collect();
        parts.len() == 5
            && [8usize, 4, 4, 4, 12]
                .iter()
                .zip(&parts)
                .all(|(n, p)| p.len() == *n && p.chars().all(|c| c.is_ascii_hexdigit()))
    }

    fn cn(base: &str) -> Provider {
        let mut p = provider();
        p.openai_base_url = base.into();
        p.anthropic_base_url = base.into();
        p
    }

    fn intl() -> Provider {
        let mut p = cn(INTL_BASE);
        p.id = "chan-intl".into();
        p.note = String::new();
        p.website_url = "https://www.kimi.ai".into();
        p
    }

    /// URL:Anthropic 带 `?beta=true`、OpenAI 是 `/chat/completions`;base 已含
    /// `coding/v1` 不再补 `/v1`;手填不带 v1 的 `…/coding` 会补上;地址留空按区域取
    /// 默认站。
    #[test]
    fn chat_and_models_urls() {
        let a = KimiCodeAdapter;
        let p = provider();
        assert_eq!(
            a.chat_url(&p, Protocol::Anthropic),
            "https://api.kimi.com/coding/v1/messages?beta=true"
        );
        assert_eq!(
            a.chat_url(&p, Protocol::OpenAi),
            "https://api.kimi.com/coding/v1/chat/completions"
        );
        assert_eq!(
            a.models_url(CN_BASE, Protocol::Anthropic),
            "https://api.kimi.com/coding/v1/models",
            "模型目录同样不再补 /v1"
        );
        // 国际站
        let g = intl();
        assert_eq!(
            a.chat_url(&g, Protocol::Anthropic),
            "https://api.kimi.ai/coding/v1/messages?beta=true"
        );
        // Claude Code 式写法:base 不带 v1
        let bare = cn("https://api.kimi.com/coding/");
        assert_eq!(
            a.chat_url(&bare, Protocol::Anthropic),
            "https://api.kimi.com/coding/v1/messages?beta=true"
        );
        assert_eq!(
            a.models_url("https://api.kimi.com/coding", Protocol::OpenAi),
            "https://api.kimi.com/coding/v1/models"
        );
        // 自建反代没带版本段:照常补 /v1
        assert_eq!(
            a.chat_url(&cn("https://proxy.example"), Protocol::OpenAi),
            "https://proxy.example/v1/chat/completions"
        );
        // 地址留空:国内 → kimi.com,国际 → kimi.ai
        let mut empty = cn("");
        empty.anthropic_base_url = String::new();
        assert_eq!(
            a.chat_url(&empty, Protocol::Anthropic),
            "https://api.kimi.com/coding/v1/messages?beta=true"
        );
        let mut empty_intl = intl();
        empty_intl.openai_base_url = String::new();
        empty_intl.anthropic_base_url = String::new();
        assert_eq!(
            a.chat_url(&empty_intl, Protocol::OpenAi),
            "https://api.kimi.ai/coding/v1/chat/completions"
        );
        assert!(a.is_proxy_app());
        assert_eq!(a.kind(), "kimi-code");
        assert_eq!(a.label(), "Kimi Code");
        assert!(a.description().contains("refresh token"));
    }

    /// 鉴权头:只有 Bearer(Anthropic 协议另带 anthropic-version),三种协议都不发 x-api-key。
    #[test]
    fn auth_headers_are_bearer_only() {
        let a = KimiCodeAdapter;
        let openai = a.auth_headers("access-1", Protocol::OpenAi);
        assert_eq!(openai.len(), 1);
        assert_eq!(openai[0].0, "Authorization");
        assert_eq!(openai[0].1, "Bearer access-1");
        let anthropic = a.auth_headers("access-1", Protocol::Anthropic);
        assert_eq!(anthropic.len(), 2, "{anthropic:?}");
        assert_eq!(anthropic[0].0, "Authorization");
        assert_eq!(anthropic[1].0, "anthropic-version");
        assert_eq!(anthropic[1].1, "2023-06-01");
        assert_eq!(a.auth_headers("access-1", Protocol::Responses).len(), 1);
    }

    /// 附加头清单:诚实 UA / 平台 / 版本 / 设备标识;官方 CLI 的客户端身份串不出现;
    /// 一期明确不发的头确实不在清单里;版本可由二进制注入。
    #[test]
    fn extra_headers_are_honest_identity() {
        let a = KimiCodeAdapter;
        let h = a.extra_headers_for(None, Protocol::Anthropic, None);
        let version = gateway_version();
        assert_eq!(get(&h, "User-Agent"), Some(format!("aikun/{version}")));
        assert_eq!(get(&h, "X-Msh-Platform"), Some("aikun".to_string()));
        assert_eq!(get(&h, "X-Msh-Version"), Some(version));
        assert!(uuid_shaped(&get(&h, "X-Msh-Device-Id").expect("device-id")));
        // 清单里只有这四个头
        let mut names: Vec<&str> = h.iter().map(|(k, _)| *k).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            vec![
                "User-Agent",
                "X-Msh-Device-Id",
                "X-Msh-Platform",
                "X-Msh-Version",
            ]
        );
        for absent in [
            "X-Msh-Session-Id",
            "X-Msh-Trace-Id",
            "X-Msh-Agent-Mode",
            "X-Msh-Device-Name",
            "anthropic-beta",
        ] {
            assert!(get(&h, absent).is_none(), "{absent}");
        }
        assert!(
            !h.iter().any(|(_, v)| v.contains("kimi-code-cli")),
            "不伪装官方客户端"
        );
        // 旧钩子(无上下文)与带 None 的新钩子等价
        assert_eq!(a.extra_headers(Protocol::OpenAi), h);

        // 版本注入:UA 与 X-Msh-Version 同源
        set_gateway_version("9.9.9-test");
        let h = a.extra_headers_for(None, Protocol::OpenAi, None);
        assert_eq!(get(&h, "User-Agent"), Some("aikun/9.9.9-test".to_string()));
        assert_eq!(get(&h, "X-Msh-Version"), Some("9.9.9-test".to_string()));
        set_gateway_version("   ");
        assert_eq!(gateway_version(), "9.9.9-test", "空串忽略");
        set_gateway_version(env!("CARGO_PKG_VERSION"));
    }

    /// 设备标识:没有渠道行 → 进程级稳定;有渠道行 → 由渠道 id 稳定派生,渠道不同则
    /// 不同,格式是 UUID。
    #[test]
    fn device_id_is_stable_per_channel() {
        let a = KimiCodeAdapter;
        let none = get(
            &a.extra_headers_for(None, Protocol::OpenAi, None),
            "X-Msh-Device-Id",
        )
        .unwrap();
        assert_eq!(none, process_device_id(), "无渠道行用进程级标识");
        assert_eq!(
            get(
                &a.extra_headers_for(None, Protocol::OpenAi, None),
                "X-Msh-Device-Id"
            ),
            Some(none.clone()),
            "进程级标识稳定"
        );
        let p = provider();
        let d1 = get(
            &a.extra_headers_for(Some(&p), Protocol::OpenAi, None),
            "X-Msh-Device-Id",
        )
        .unwrap();
        assert!(uuid_shaped(&d1), "{d1}");
        assert_ne!(d1, none, "渠道标识与进程级标识不同");
        assert_eq!(
            get(
                &a.extra_headers_for(Some(&p), Protocol::Anthropic, Some(&json!({}))),
                "X-Msh-Device-Id"
            ),
            Some(d1.clone()),
            "同一渠道恒定(与协议 / 请求体无关)"
        );
        let mut p2 = provider();
        p2.id = "chan-2".into();
        let d2 = get(
            &a.extra_headers_for(Some(&p2), Protocol::OpenAi, None),
            "X-Msh-Device-Id",
        )
        .unwrap();
        assert_ne!(d1, d2, "渠道不同则不同");
        let mut blank = provider();
        blank.id = "  ".into();
        assert_eq!(
            get(
                &a.extra_headers_for(Some(&blank), Protocol::OpenAi, None),
                "X-Msh-Device-Id"
            ),
            Some(none.clone()),
            "渠道 id 为空退回进程级标识"
        );
    }

    /// 国内 / 国际判定:备注含「国内」、官网或地址含 kimi.com → 国内;只有 kimi.ai →
    /// 国际;与前端 isCnKimi 同口径。
    #[test]
    fn is_cn_detection() {
        // 默认夹具:地址 kimi.com + 备注 [国内] → 国内
        assert!(is_cn(&provider()));
        // 只有备注带「国内」
        let mut p = intl();
        p.note = "Kimi Code 国内账号".into();
        assert!(is_cn(&p), "备注含「国内」(大小写无关的中文)");
        // 只有官网含 kimi.com
        let mut p = intl();
        p.website_url = "https://www.kimi.com/code".into();
        assert!(is_cn(&p));
        // 只有一路地址含 kimi.com
        let mut p = intl();
        p.openai_base_url = "https://api.kimi.com/coding/v1".into();
        assert!(is_cn(&p));
        let mut p = intl();
        p.anthropic_base_url = "https://api.kimi.com/coding/v1".into();
        assert!(is_cn(&p));
        // 国际站:任何一处都不含 kimi.com
        let g = intl();
        assert!(!is_cn(&g), "kimi.ai 不匹配 kimi.com");
        let mut p = provider();
        p.note = "国际账号".into();
        p.openai_base_url = INTL_BASE.into();
        p.anthropic_base_url = INTL_BASE.into();
        assert!(!is_cn(&p));
        assert_eq!(default_base(&g), INTL_BASE);
        assert_eq!(default_base(&provider()), CN_BASE);
    }

    /// `thinking.budget_tokens` 被删除,`type` 与其余字段(`output_config`、
    /// `cache_control`、`context_management`)原样;thinking 缺省 / 非对象时不动。
    #[test]
    fn prepare_request_strips_budget_tokens() {
        let a = KimiCodeAdapter;
        let p = provider();
        let mut body = json!({
            "model": "k3",
            "max_tokens": 1024,
            "thinking": {"type": "enabled", "budget_tokens": 4096},
            "output_config": {"effort": "high"},
            "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
            "context_management": {"edits": [{"type": "clear_thinking_20251015", "keep": "all"}]},
            "messages": [{"role": "user", "content": "hi"}]
        });
        a.prepare_request(&p, Protocol::Anthropic, &mut body);
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled"}),
            "Kimi 形态只有 type"
        );
        assert_eq!(
            body["output_config"]["effort"], "high",
            "档位不替客户端填也不删"
        );
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["context_management"]["edits"][0]["keep"], "all");
        assert_eq!(body["max_tokens"], 1024);

        // disabled 也删;三个协议都适用(Anthropic 客户端经 OpenAI 协议转发时,转换层
        // 会把 thinking 对象原样搬过去)
        let mut body = json!({"thinking": {"type": "disabled", "budget_tokens": 0}});
        a.prepare_request(&p, Protocol::OpenAi, &mut body);
        assert_eq!(body["thinking"], json!({"type": "disabled"}));
        let mut body = json!({"thinking": {"type": "enabled", "budget_tokens": 1}});
        a.prepare_request(&p, Protocol::Anthropic, &mut body);
        assert_eq!(body["thinking"], json!({"type": "enabled"}));

        // thinking 缺省 / 非对象:不动
        let mut body = json!({"model": "m", "messages": []});
        a.prepare_request(&p, Protocol::Anthropic, &mut body);
        assert_eq!(body, json!({"model": "m", "messages": []}));
        let mut body = json!({"thinking": "enabled"});
        a.prepare_request(&p, Protocol::Anthropic, &mut body);
        assert_eq!(body["thinking"], "enabled");
    }

    /// 工具 schema 归一化:`$defs` / `definitions` 内联后删除;根节点补 `type: object`;
    /// 嵌套引用、兄弟键并入;没有引用的 schema 只补根 type。
    #[test]
    fn tool_schema_ref_inlining() {
        let mut body = json!({
            "model": "k3",
            "tools": [
                {"name": "shell", "description": "run", "input_schema": {
                    "$schema": "https://json-schema.org/draft/2020-12/schema",
                    "type": "object",
                    "properties": {
                        "cmd": {"$ref": "#/$defs/Command"},
                        "opts": {"$ref": "#/$defs/Options", "description": "选项"},
                        "count": {"type": "integer"}
                    },
                    "required": ["cmd"],
                    "$defs": {
                        "Command": {"type": "array", "items": {"$ref": "#/$defs/Word"}},
                        "Word": {"type": "string", "minLength": 1},
                        "Options": {"type": "object", "properties": {"cwd": {"$ref": "#/$defs/Word"}}}
                    }
                }},
                {"name": "bare", "input_schema": {"properties": {"path": {"type": "string"}}}},
                {"name": "legacy", "input_schema": {"type": "object", "allOf": [{"$ref": "#/definitions/Base"}],
                                                    "definitions": {"Base": {"properties": {"x": {"type": "number"}}}}}}
            ]
        });
        KimiCodeAdapter.prepare_request(&provider(), Protocol::Anthropic, &mut body);
        // cmd:Command → Word 两层引用都内联;opts:目标里的引用继续内联,$ref 的兄弟键
        // (description)并入
        assert_eq!(
            body["tools"][0]["input_schema"],
            json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "properties": {
                    "cmd": {"type": "array", "items": {"type": "string", "minLength": 1}},
                    "opts": {"type": "object", "description": "选项",
                             "properties": {"cwd": {"type": "string", "minLength": 1}}},
                    "count": {"type": "integer"}
                },
                "required": ["cmd"]
            })
        );
        assert!(
            body["tools"][0]["input_schema"].get("$defs").is_none(),
            "定义表已删"
        );
        assert_eq!(
            body["tools"][1]["input_schema"],
            json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            "根节点缺 type 时补 object"
        );
        assert_eq!(
            body["tools"][2]["input_schema"],
            json!({"type": "object", "allOf": [{"properties": {"x": {"type": "number"}}}]}),
            "definitions 同样内联后删除;根 type 已有则不动"
        );
        // 其它字段原样
        assert_eq!(body["tools"][0]["name"], "shell");
        assert_eq!(body["model"], "k3");
    }

    /// 解析不了的 `$ref` 原样保留(外部 URI、指针找不到、循环引用),此时定义表也留着;
    /// 未被引用的定义表直接删;布尔 schema 与非对象不动。
    #[test]
    fn tool_schema_keeps_unresolvable_refs() {
        // 外部 URI
        let external = json!({"type": "object", "properties": {"a": {"$ref": "https://example.com/x.json#/A"}}});
        assert_eq!(normalize_tool_schema(&external), external);
        // 指针找不到:保留 $ref 与定义表
        let dangling = json!({"type": "object", "properties": {"a": {"$ref": "#/$defs/Missing"}}, "$defs": {"Other": {"type": "string"}}});
        assert_eq!(normalize_tool_schema(&dangling), dangling);
        // 循环引用:A → B → A
        let cyclic = json!({
            "properties": {"a": {"$ref": "#/$defs/A"}},
            "$defs": {"A": {"type": "object", "properties": {"b": {"$ref": "#/$defs/B"}}},
                      "B": {"type": "object", "properties": {"a": {"$ref": "#/$defs/A"}}}}
        });
        let out = normalize_tool_schema(&cyclic);
        assert_eq!(out["type"], "object", "根 type 照补");
        assert_eq!(
            out["properties"]["a"]["properties"]["b"]["properties"]["a"]["$ref"], "#/$defs/A",
            "循环处保留引用"
        );
        assert!(out["$defs"].is_object(), "还有引用未解析,定义表留着");
        assert_eq!(out["$defs"]["A"]["type"], "object");
        // `#`(指向自身)不是本地指针,也保留
        let self_ref = json!({"properties": {"a": {"$ref": "#"}}});
        assert_eq!(
            normalize_tool_schema(&self_ref),
            json!({"type": "object", "properties": {"a": {"$ref": "#"}}})
        );
        // 未被引用的定义表:直接删
        let unused = json!({"type": "object", "$defs": {"X": {"type": "string"}}, "definitions": {"Y": {"type": "number"}}});
        assert_eq!(normalize_tool_schema(&unused), json!({"type": "object"}));
        // 布尔 schema / 数组 / 字符串:原样
        assert_eq!(normalize_tool_schema(&json!(true)), json!(true));
        assert_eq!(normalize_tool_schema(&json!("x")), json!("x"));
        // `enum` / `default` 里名为 $ref 的键是数据,不动
        let data = json!({"type": "object", "enum": [{"$ref": "data"}], "default": {"$ref": "#/$defs/A"}, "$defs": {"A": {"type": "string"}}});
        assert_eq!(
            normalize_tool_schema(&data),
            json!({"type": "object", "enum": [{"$ref": "data"}], "default": {"$ref": "#/$defs/A"}}),
            "数据关键字里的 $ref 不算引用"
        );
        // JSON Pointer 转义:定义名里的 `/` 与 `~`
        let escaped = json!({"type": "object", "properties": {"a": {"$ref": "#/$defs/a~1b"}}, "$defs": {"a/b": {"type": "string"}}});
        assert_eq!(
            normalize_tool_schema(&escaped),
            json!({"type": "object", "properties": {"a": {"type": "string"}}})
        );
    }

    /// OpenAI chat 形态(`tools[].function.parameters`)同样归一化——协议转换把
    /// Anthropic 的 input_schema 原样搬进这里;没有 schema 的工具与非数组 tools 不动。
    #[test]
    fn tool_schema_openai_shape_is_normalized_too() {
        let mut body = json!({
            "model": "kimi-for-coding",
            "tools": [
                {"type": "function", "function": {"name": "apply_patch", "parameters": {
                    "type": "object",
                    "properties": {"patch": {"$ref": "#/$defs/Patch"}, "dry": {"type": "boolean"}},
                    "$defs": {"Patch": {"type": "object", "properties": {"hunks": {"type": "array"}}}}
                }}},
                {"type": "web_search"}
            ],
            "tools_bogus": "not-an-array"
        });
        let mut expected_tools = body["tools"].clone();
        expected_tools[0]["function"]["parameters"] = json!({
            "type": "object",
            "properties": {"patch": {"type": "object", "properties": {"hunks": {"type": "array"}}}, "dry": {"type": "boolean"}}
        });
        KimiCodeAdapter.prepare_request(&provider(), Protocol::OpenAi, &mut body);
        assert_eq!(body["tools"], expected_tools);
        // tools 不是数组:不动
        let mut body = json!({"tools": "oops"});
        KimiCodeAdapter.prepare_request(&provider(), Protocol::OpenAi, &mut body);
        assert_eq!(body, json!({"tools": "oops"}));
        // tools 不是对象数组的条目:不动
        let mut body = json!({"tools": ["free-form", 7]});
        KimiCodeAdapter.prepare_request(&provider(), Protocol::OpenAi, &mut body);
        assert_eq!(body, json!({"tools": ["free-form", 7]}));
        // input_schema 不是对象(布尔 schema):原样
        let mut body = json!({"tools": [{"name": "t", "input_schema": true}]});
        KimiCodeAdapter.prepare_request(&provider(), Protocol::Anthropic, &mut body);
        assert_eq!(body["tools"][0]["input_schema"], json!(true));
    }

    /// 展开预算:被多处引用的定义成倍展开时,超过预算的 `$ref` 原样保留、定义表留着,
    /// 不会把一个小 schema 膨胀成无界输出。
    #[test]
    fn tool_schema_inline_budget_bounds_expansion() {
        // 定义 D0 引用两次 D1,D1 引用两次 D2 … 每层翻倍,十几层就超过预算
        let mut defs = Map::new();
        let depth = 16usize;
        for level in 0..depth {
            let next = format!("D{}", level + 1);
            let inner = if level + 1 == depth {
                json!({"type": "string"})
            } else {
                json!({"type": "object", "properties": {"l": {"$ref": format!("#/$defs/{next}")}, "r": {"$ref": format!("#/$defs/{next}")}}})
            };
            defs.insert(format!("D{level}"), inner);
        }
        let schema = json!({
            "type": "object",
            "properties": {"a": {"$ref": "#/$defs/D0"}, "b": {"$ref": "#/$defs/D0"}},
            "$defs": Value::Object(defs)
        });
        let out = normalize_tool_schema(&schema);
        assert!(contains_ref(&out, true), "超过预算后保留引用:{out}");
        assert!(out["$defs"].is_object(), "定义表留着");
        // 对照:同样的结构但只有 3 层,完全展开且定义表被删
        let small = json!({"properties": {"a": {"$ref": "#/$defs/D0"}}, "$defs": {
            "D0": {"type": "object", "properties": {"l": {"$ref": "#/$defs/D1"}, "r": {"$ref": "#/$defs/D1"}}},
            "D1": {"type": "object", "properties": {"l": {"$ref": "#/$defs/D2"}, "r": {"$ref": "#/$defs/D2"}}},
            "D2": {"type": "string"}
        }});
        let out = normalize_tool_schema(&small);
        assert!(!contains_ref(&out, true), "{out}");
        assert!(out.get("$defs").is_none());
        assert_eq!(
            out["properties"]["a"]["properties"]["l"]["properties"]["l"]["type"],
            "string"
        );
    }

    /// 展开深度上限:层层互相引用的定义链只内联 `MAX_REF_DEPTH` 层,更深的引用原样
    /// 保留、定义表留着。没有上限时一万层(约 45 万字节,远在请求体上限之内)的
    /// 递归内联会撑爆工作线程栈,整个网关进程中止。
    #[test]
    fn tool_schema_deep_ref_chain_is_bounded() {
        // D(i) = {p: {p: {$ref: D(i+1)}}},最后一个是 string
        let chain = |depth: usize| {
            let mut defs = Map::new();
            for level in 0..depth {
                let inner = if level + 1 == depth {
                    json!({"type": "string"})
                } else {
                    json!({"p": {"p": {"$ref": format!("#/$defs/D{}", level + 1)}}})
                };
                defs.insert(format!("D{level}"), inner);
            }
            json!({
                "type": "object",
                "properties": {"a": {"$ref": "#/$defs/D0"}},
                "$defs": Value::Object(defs)
            })
        };
        // 沿 p/p 一路走到底:返回走过的层数与最终留下的 `$ref`
        let kept_ref = |mut node: &Value| -> (usize, String) {
            let mut steps = 0;
            while node.get("$ref").is_none() {
                node = &node["p"]["p"];
                steps += 1;
                assert!(steps <= MAX_REF_DEPTH + 1, "展开层数应当有界:{steps}");
            }
            (steps, node["$ref"].as_str().unwrap().to_string())
        };
        // 一万层(评审实测撑爆 10MiB 工作线程栈的那条链):不再无界递归,结果自洽——
        // 留下的引用指向仍在的定义表
        let out = normalize_tool_schema(&chain(10_000));
        assert!(contains_ref(&out, true), "没展开的引用原样保留");
        assert!(out["$defs"].is_object(), "定义表留着");
        assert_eq!(
            kept_ref(&out["$defs"]["D0"]),
            (9, "#/$defs/D9".to_string()),
            "D0 自身展开 8 层(D1 … D8)后停下,不再一路递归到底"
        );
        // 预算够用的短链:恰好内联 MAX_REF_DEPTH 层,再深的引用不再展开
        let out = normalize_tool_schema(&chain(30));
        assert!(contains_ref(&out, true), "超过深度上限的引用原样保留");
        assert!(out["$defs"].is_object(), "定义表留着");
        assert_eq!(
            kept_ref(&out["properties"]["a"]),
            (MAX_REF_DEPTH, format!("#/$defs/D{MAX_REF_DEPTH}")),
            "恰好内联 {MAX_REF_DEPTH} 层"
        );
        // 对照:短链完全展开且定义表被删
        let out = normalize_tool_schema(&chain(3));
        assert!(!contains_ref(&out, true), "{out}");
        assert!(out.get("$defs").is_none());
        assert_eq!(out["properties"]["a"]["p"]["p"]["p"]["p"]["type"], "string");
    }

    /// 数据关键字只看位置:属性 / 定义恰好叫 `default`、`enum`、`const`、`examples`
    /// 时是子 schema,照常内联(修复前被按键名跳过,又被 `contains_ref` 跳过,于是
    /// 判定「全部内联」删掉 `$defs`,留下悬空 `$ref`);真正的关键字位置下面仍是数据。
    #[test]
    fn tool_schema_properties_named_like_data_keywords_are_inlined() {
        let schema = json!({"type": "object", "properties": {"default": {"$ref": "#/$defs/X"}, "other": {"$ref": "#/$defs/X"}}, "$defs": {"X": {"type": "string"}}});
        assert_eq!(
            normalize_tool_schema(&schema),
            json!({"type": "object", "properties": {"default": {"type": "string"}, "other": {"type": "string"}}}),
            "名为 default 的属性照样内联,定义表删掉"
        );
        for name in DATA_KEYWORDS {
            // properties / patternProperties / dependentSchemas / definitions / $defs 里
            // 同名的条目都是子 schema;条目自己的 default 仍是数据
            let entry =
                json!({"type": "string", "default": {"$ref": "data"}, "enum": [{"$ref": "data"}]});
            for table in SUBSCHEMA_MAP_KEYWORDS {
                let mut schema = json!({"type": "object", "properties": {"a": {"$ref": format!("#/{table}/{name}")}}});
                if table == "properties" {
                    schema["properties"][name] = entry.clone();
                } else {
                    schema[table] = json!({name: entry.clone()});
                }
                let out = normalize_tool_schema(&schema);
                assert_eq!(
                    out["properties"]["a"], entry,
                    "{table}.{name} 是子 schema,照常内联;它自己的 default / enum 仍是数据"
                );
            }
        }
        // 名字表里没有引用、只是键名像关键字:不会被误判
        let plain = json!({"type": "object", "properties": {"default": {"type": "string"}}});
        assert_eq!(normalize_tool_schema(&plain), plain);
        // 属性名叫 `$ref`:不是引用
        let dollar = json!({"type": "object", "properties": {"$ref": {"type": "string"}}});
        assert_eq!(normalize_tool_schema(&dollar), dollar);
        // 没解析的引用留在名字表里:定义表也留着,文档自洽
        let dangling = json!({"type": "object", "properties": {"default": {"$ref": "#/$defs/Missing"}}, "$defs": {"X": {"type": "string"}}});
        assert_eq!(normalize_tool_schema(&dangling), dangling);
    }

    /// 注册表:类型合法、归入反代应用、凭证托管、一律直连;兜底模型非空且无重复。
    #[test]
    fn registry_and_default_models() {
        let reg = crate::registry();
        assert!(reg.is_valid_kind(KIND));
        assert_eq!(reg.resolve(KIND).kind(), KIND);
        assert!(reg.proxy_kinds().contains(&KIND));
        assert!(reg.resolve(KIND).oauth_managed(), "凭证托管渠道");
        assert!(reg.resolve(KIND).force_direct(), "一律直连");
        assert!(
            !reg.resolve("grok-build").force_direct(),
            "其余类型默认走渠道代理"
        );
        assert!(!DEFAULT_MODELS.is_empty());
        let mut dup = DEFAULT_MODELS.to_vec();
        dup.sort();
        dup.dedup();
        assert_eq!(dup.len(), DEFAULT_MODELS.len());
        assert_eq!(OAUTH_CLIENT_ID.len(), 36);
    }
}
