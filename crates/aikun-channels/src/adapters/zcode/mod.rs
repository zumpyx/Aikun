//! ZCode 渠道适配器(GLM Coding Plan:个人订阅 + 官方闲时免费额度)。
//!
//! 协议细节炼化自社区实现 D3-vin/Zcode2Api(MIT 级公开仓库,Go)与
//! zcode.z.ai 官方文档(2026-11-18 调研),并对照 zai-org/ZCode 开源源码
//! (official-coding-plan-gateway.ts)完善订阅档路径:
//! * 上游为 **Anthropic Messages 形态**;
//! * **国内账号(BigModel)**:优先 `POST {base}/api/v1/ultra/anthropic/v1/messages`
//!   (官方 Coding Plan gateway 转发 ultra 路径);有业务 token 时用 PAT 鉴权打同一 ultra 路径;
//! * **国际账号**:`POST {base}/api/v1/ultra-zai/anthropic/v1/messages`;
//! * 旧 `zcode-plan` 对话路径不再使用(只剩 billing 余额查询还挂在它下面);
//! * 鉴权:**JWT(ZCode 客户端登录态,渠道的 api_key 字段)同时放
//!   `x-api-key` 与 `Authorization: Bearer`**——与 generic 的 Anthropic
//!   默认鉴权头一致,无需覆写;
//! * 客户端伪装头(`anthropic-beta` / `HTTP-Referer` / `User-Agent` /
//!   `X-ZCode-*` 等)经 [`ChannelAdapter::extra_headers`] 注入(炼化自
//!   Zcode2Api chatheaders.go,自 ZCode 3.16.3 抓包);
//! * 健康探测:GET `{base}/api/v1/client/configs`（2xx 即健康）。
//!   billing/balance 需要完整 billing 头，缺一项就 400，不用于探测。
//! * 模型:GLM-5.4 / GLM-5.3(以渠道配置为准,可从 ZCode 客户端
//!   或账单页抄)。GLM-5.3-Flash 闲时活动已结束。
//!
//! **周末额度**(2026-12 官方口径):周五 23:00 连续至周一 09:00
//! (含周六/周日全天)GLM-5.4 **1 亿** tokens。工作日夜间不再有
//! 免费档。非高峰/高峰消耗系数只影响上游套餐额度,不改变网关对
//! 下游的计费口径。网关侧由 [`upstream_free`] 判定:周末窗口内的
//! GLM-5.4 请求**对下游用户 0 元记账**(tokens 照记、日志照落;
//! pipeline 在选中渠道时写入 RequestCtx,见 attempt.rs)。
//!
//! 已知裁剪:上游风控验证码(Zcode2Api 的 3007 + Aliyun captcha 流程)
//! 不做——触发时按上游失败处理,由既有故障转移接管。

pub mod billing;
pub mod mcp;

pub use billing::{
    BIGMODEL_HOST, BILLING_CLIENT_VERSION, BILLING_OS_VERSION, BM_QUOTA_PATH, BM_SUBSCRIPTION_PATH,
    CLAIM_PATH, EVENT_REPORT_PATH, PREVIEW_PATH, RESET_STATUS_PATH, RESET_USE_PATH,
    TOUCH_ACTION_PATH, TOUCH_PATH, ZAI_HOST, billing_request_headers, device_mid_for, jwt_sub,
    reset_extra_headers,
};
pub use mcp::{MCP_FORWARDED_HEADERS, MCP_SERVER_PATH_PREFIX, MCP_SERVERS};

use aikun_protocol::Protocol;
use serde_json::Value;

use crate::provider::Provider;

use crate::ChannelAdapter;

pub struct ZcodeAdapter;

pub const KIND: &str = "zcode";

/// 国内 BigModel 账号官方 Coding Plan gateway 转发路径(ultra)。
pub const ULTRA_MESSAGES_PATH: &str = "/api/v1/ultra/anthropic/v1/messages";

/// 国际账号官方路径(ultra-zai)。
pub const ULTRA_ZAI_MESSAGES_PATH: &str = "/api/v1/ultra-zai/anthropic/v1/messages";

/// 默认路径(静态 endpoint_path 用;实际 chat_url 动态选择)。
pub const MESSAGES_PATH: &str = ULTRA_MESSAGES_PATH;

/// Coding Plan 已知模型基线（官方 builtin + 常见扩展）。
/// 实际可用以账号套餐为准；fetch-models 会合并 balance 中的 show_name。
pub const DEFAULT_MODELS: &[&str] = &[
    "GLM-5.4",
    "GLM-5.3",
    "GLM-5.1",
    "GLM-5.1-Highspeed",
    "GLM-5",
    "GLM-5-Turbo",
    "GLM-4.7",
    "GLM-4.7-Flash",
];

/// 健康探测走 client/configs。billing/balance 需要完整 billing 头，
/// 缺一项就 400，不适合做周期性探测。configs 是官方客户端配置接口，2xx 即健康。
pub const HEALTH_PATH: &str = "/api/v1/client/configs";

/// 零消耗额度端点（账号信息用，不用于健康探测）。
pub const BALANCE_PATH: &str = "/api/v1/zcode-plan/billing/balance";

/// 伪装客户端版本(上游按此校验 User-Agent / X-ZCode-App-Version;
/// **2026-11-20 实测收紧了版本下限**:3.16.3 → 405+3012,3.18.2 过——
/// 与 billing 家族统一为一个版本常量,客户端再升版时两处同步)。
pub const CLIENT_VERSION: &str = "3.18.2";

/// 周末额度窗口的小时边界(北京时间):周五 23:00 起、周一 09:00 止。
const OFF_PEAK_START_HOUR: u32 = 23;
const OFF_PEAK_END_HOUR: u32 = 9;

/// 根据账号信息判断是否国内 BigModel 账号。
/// 检测 note 含「国内」、website_url / base_url 含 bigmodel。
fn is_cn_account(provider: &Provider) -> bool {
    let note = provider.note.to_lowercase();
    let website = provider.website_url.to_lowercase();
    let base = provider.openai_base_url.to_lowercase();
    let anth = provider.anthropic_base_url.to_lowercase();
    note.contains("国内")
        || website.contains("bigmodel")
        || base.contains("bigmodel")
        || anth.contains("bigmodel")
}

impl ChannelAdapter for ZcodeAdapter {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn label(&self) -> &'static str {
        "ZCode(GLM Coding Plan)"
    }

    fn is_proxy_app(&self) -> bool {
        true
    }

    fn description(&self) -> &'static str {
        "智谱 ZCode 订阅渠道:API Key 填 ZCode 客户端 JWT(登录后从客户端复制),\
         只勾选 Anthropic 协议,Base URL 填 https://zcode.z.ai。国内账号自动走\
         ultra 路径,国际走 ultra-zai;有业务 token 时用 PAT 鉴权打同一 ultra 路径。\
         凭证互不通用,周末窗口 GLM-5.4 零计费"
    }

    fn endpoint_path(&self, _protocol: Protocol) -> &'static str {
        // 静态默认;实际请求用 chat_url 动态选择。
        MESSAGES_PATH
    }

    /// 端点路径是完整绝对路径(/api/v1/...),不经 `build_api_url` 的
    /// `/v1` 追加逻辑(base 无版本段时会被补 /v1 打坏路径)。
    /// 根据账号信息自动选择 ultra(国内) / ultra-zai(国际)。
    fn chat_url(&self, provider: &crate::provider::Provider, _protocol: Protocol) -> String {
        let path = if is_cn_account(provider) {
            ULTRA_MESSAGES_PATH
        } else {
            ULTRA_ZAI_MESSAGES_PATH
        };
        join_absolute(crate::provider::base_url_for(provider, _protocol), path)
    }

    /// 订阅额度路由需要 `x-coding-plan-api-key`（与 x-api-key / Bearer 同时带）。
    /// 纯 JWT 缺此头时，上游常把请求算到免费桶，免费桶空了就报「额度已用尽」。
    fn auth_headers(&self, api_key: &str, protocol: Protocol) -> Vec<(&'static str, String)> {
        let mut headers = crate::default_auth_headers(api_key, protocol);
        if protocol == Protocol::Anthropic {
            headers.push(("x-coding-plan-api-key", api_key.to_string()));
        }
        headers
    }

    fn models_url(&self, base_url: &str, _protocol: Protocol) -> String {
        join_absolute(
            base_url,
            &format!("{HEALTH_PATH}?app_version={CLIENT_VERSION}&platform=linux-x86_64"),
        )
    }

    /// 请求体伪装(3012 内容检查的破解;**2026-11-20 上游收紧**:旧
    /// 3.18.2 HAR 抓的身份文本当日被拒 → 405+3012,换 3.17.1 系身份
    /// 文本实测即过。文本与 3 块 wire 形状炼化自 TriDefender/zcode-api
    /// 的 bundle 逆向 + probe matrix):cliPrefix(无 cache_control,3.15.1
    /// 起)+ stable 身份块(byte-exact,ephemeral)+ dynamic 块(客户端
    /// system 文本作 `\n\n` 前缀整体内容,ephemeral;无客户端 system 时
    /// 为空——块 3 网关不查)+ metadata.user_id 设备 JSON + string
    /// content 转 text block + 末块 cache_control ephemeral。
    fn prepare_request(&self, _provider: &Provider, _protocol: Protocol, body: &mut Value) {
        normalize_body(body);
    }

    fn extra_headers(&self, protocol: Protocol) -> Vec<(&'static str, String)> {
        if protocol != Protocol::Anthropic {
            return Vec::new();
        }
        // 炼化自 Zcode2Api chatheaders.go(静态部分;anthropic-version 由
        // 默认鉴权头携带,不重复)。per-request 的 UUID 头(query/trace/
        // request/session id)不注入——上游非硬性要求,网关自身已有
        // request_id 贯穿(9.6)。
        vec![
            (
                "anthropic-beta",
                "mid-conversation-system-2026-04-07".to_string(),
            ),
            ("HTTP-Referer", "https://zcode.z.ai".to_string()),
            ("User-Agent", format!("ZCode/{CLIENT_VERSION} electron")),
            ("X-Title", "Z Code@electron".to_string()),
            ("X-ZCode-Agent", "glm".to_string()),
            ("X-ZCode-App-Version", CLIENT_VERSION.to_string()),
            ("X-Platform", "darwin".to_string()),
            ("X-Release-Channel", "production".to_string()),
            ("X-Client-Language", "en-US".to_string()),
            ("X-Client-Timezone", "Asia/Shanghai".to_string()),
            ("X-Os-Category", "Mac".to_string()),
            // 会话族头(2026-11-19 国内账号实测必需:缺失 → 405):
            // query-source/session-type 静态;query-id/request-id 进程级
            // 随机(session-id 由上游按 device 聚合,同进程稳定即可)。
            ("x-zcode-query-source", "main_turn".to_string()),
            ("x-zcode-session-type", "main".to_string()),
            // trace-id:官方 bundle 头族的一员(x-request-id,
            // x-zcode-session-type, x-zcode-trace-id, [x-query-id],
            // [x-session-id]);实测非硬性,带上降低与真实客户端的
            // 差异度(风控连坐口径,2026-11-20)。
            ("x-zcode-trace-id", mint_hex_uuid(0x7ac_e000)),
            ("x-query-id", mint_hex_uuid(0x51ed_270b)),
            ("x-request-id", mint_hex_uuid(0x0fc1_ce77)),
        ]
    }
}

/// 进程级伪 UUID(时间熵 xorshift;本 crate 无 rand 依赖,上游对这两个
/// 头只要求非空 UUID 形态,进程内稳定即可——session 语义由 device 维聚)。
fn mint_hex_uuid(salt: u64) -> String {
    use std::sync::OnceLock;
    static CACHE: OnceLock<std::collections::HashMap<u64, String>> = OnceLock::new();
    let cache = CACHE.get_or_init(std::collections::HashMap::new);
    if let Some(v) = cache.get(&salt) {
        return v.clone();
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64 ^ d.as_secs().wrapping_mul(salt))
        .unwrap_or(0x9e37_79b9 ^ salt);
    let mut x = nanos.rotate_left(32) ^ salt;
    let hex: String = (0..32)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            format!("{:x}", x & 0xf)
        })
        .collect();
    format!(
        "{}-{}-4{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[13..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// 官方 system 身份文本(3.17.1 系口径;2026-11-20 起上游 3012 内容
/// 检查只认此版身份文本——3.18.2 HAR 抓的旧文本当日被拒,实测换此
/// 即过。3 块 wire 形状由 [`ZcodeSystem::wire_blocks`] 构造)。
const ZCODE_SYSTEM: &str = include_str!("system.json");

/// 会话/设备标识的确定性派生(FNV-1a;上游按 device 聚合 session,
/// 稳定即可,与参考 SessionIDFor 同语义)。
fn derived_hex(seed: &str, salt: u64) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ salt;
    for b in seed.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    format!("{h:016x}{h:016x}")
}

fn normalize_body(body: &mut Value) {
    use serde_json::json;

    // 1) messages:string content → text block
    if let Some(msgs) = body["messages"].as_array_mut() {
        for m in msgs.iter_mut() {
            if let Some(text) = m["content"].as_str().map(str::to_string) {
                m["content"] = json!([{ "type": "text", "text": text }]);
            }
        }
    }

    // 2) system:官方 3 块 wire 形状(2026-11-20 口径,见
    //    ZcodeSystem::wire_blocks):客户端 system 文本整体作为块 3
    //    内容(`\n\n` 前缀替换官方 dynamic 二连——块 3 网关不查,
    //    客户端文本骑在最宽松的块上;无客户端 system 为空块)。
    body["system"] = Value::Array(zcode_system().wire_blocks(client_system_text(&body["system"])));

    // 3) cache_control ephemeral:最后一条非 system 消息的最后一个
    //    content block
    if let Some(msgs) = body["messages"].as_array_mut()
        && let Some(last) = msgs.last_mut()
        && let Some(blocks) = last["content"].as_array_mut()
        && let Some(cb) = blocks.last_mut()
    {
        cb["cache_control"] = json!({ "type": "ephemeral" });
    }

    // 4) metadata.user_id = 设备 JSON(参考 23mac.har:字符串而非 sub)
    // 设备 ID 在此层拿不到 JWT(发送层才有);用进程级稳定派生
    let mid = mint_hex_uuid(0x6d69_6400);
    let sid = derived_hex(&mid, 0x7369_6400);
    body["metadata"] = json!({
        "user_id": format!(
            "{{\"device_id\":\"{mid}\",\"account_uuid\":\"\",\"session_id\":\"{sid}\"}}"
        )
    });
}

/// 官方 system 身份文本(2026-11-20 起的 3012 检查口径,3.17.1 系;
/// 见 system.json 文件头注释)。解析失败(future 文件形状变化)按空
/// 客户端 system 兜底——身份块发不出去上游会 3012,那是显式可见的
/// 故障,好过在这里 panic。
fn zcode_system() -> &'static ZcodeSystem {
    use std::sync::OnceLock;
    static SYS: OnceLock<ZcodeSystem> = OnceLock::new();
    SYS.get_or_init(|| {
        serde_json::from_str(ZCODE_SYSTEM).unwrap_or_else(|e| {
            tracing::error!("zcode system.json 解析失败(3012 将复现): {e}");
            ZcodeSystem::default()
        })
    })
}

/// system.json 形状(cliPrefix / stableSections / dynamic 备查文本)。
#[derive(Debug, Default, serde::Deserialize)]
struct ZcodeSystem {
    #[serde(default, rename = "cliPrefix")]
    cli_prefix: String,
    #[serde(default, rename = "stableSections")]
    stable_sections: Vec<String>,
}

impl ZcodeSystem {
    /// 3 块 wire 形状:cliPrefix 裸块(3.15.1 起无 cache_control)+
    /// stable 身份块(byte-exact,ephemeral)+ dynamic 块(客户端文本
    /// 或空,ephemeral;整体 `\n\n` 前缀当且仅当非空)。
    fn wire_blocks(&self, client_system: Option<String>) -> Vec<Value> {
        use serde_json::json;
        let stable = self.stable_sections.join("\n\n");
        let dynamic = client_system.unwrap_or_default();
        vec![
            json!({ "type": "text", "text": self.cli_prefix }),
            json!({ "type": "text", "text": stable, "cache_control": { "type": "ephemeral" } }),
            json!({
                "type": "text",
                "text": if dynamic.is_empty() { String::new() } else { format!("\n\n{dynamic}") },
                "cache_control": { "type": "ephemeral" },
            }),
        ]
    }
}

/// 客户端 system → 单一字符串(None = 无):字符串 trim 后非空即用;
/// 数组取各 text 块 `\n\n` 连接(真实客户端只带一条自定义 prompt,
/// 永远不是块列表;cache_control 丢弃——stable 块独占 ephemeral 断点)。
fn client_system_text(system: &Value) -> Option<String> {
    let parts: Vec<String> = match system {
        Value::String(t) if !t.trim().is_empty() => vec![t.trim().to_string()],
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .map(str::trim)
            .filter(|t| !t.is_empty() && !t.starts_with("x-anthropic-billing-header:"))
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    };
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// 绝对路径拼接:base 去尾斜杠后直接接 path(保留 base 自带 query 的场景
/// 不适用——zcode 的 base 是纯 origin)。
fn join_absolute(base_url: &str, path: &str) -> String {
    format!("{}{}", base_url.trim_end_matches('/'), path)
}

/// 北京时间(UTC+8)的(星期, 小时);星期 1=周一 … 7=周日。
/// 1970-01-01 是周四:day=0 → (0+3)%7+1 = 4 ✓。
fn beijing_weekday_hour(unix_now: i64) -> (u32, u32) {
    let beijing = unix_now + 8 * 3600;
    let day = beijing.div_euclid(86_400);
    let secs_into_day = beijing.rem_euclid(86_400);
    let weekday = (day + 3).rem_euclid(7) + 1;
    (weekday as u32, (secs_into_day / 3600) as u32)
}

/// 是否处于 GLM-5.4 周末额度窗口(2026-12 官方口径,北京时间):
/// 周五 23:00 连续至周一 09:00,含周六/周日全天。工作日夜间不在窗
/// (GLM-5.3-Flash 的 3 亿/5 亿活动已结束)。
pub fn is_off_peak(unix_now: i64) -> bool {
    let (weekday, h) = beijing_weekday_hour(unix_now);
    match weekday {
        6 | 7 => true,
        5 => h >= OFF_PEAK_START_HOUR,
        1 => h < OFF_PEAK_END_HOUR,
        _ => false,
    }
}

/// 模型是否为周末 1 亿额度档(GLM-5.4,大小写与分隔符不敏感)。
/// `GLM-5.40` 这类更长版本号不算。
pub fn is_glm54_model(model: &str) -> bool {
    let norm: String = model
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    match norm.find("glm54") {
        Some(i) => {
            let rest = &norm[i + 5..];
            !rest.starts_with(|c: char| c.is_ascii_digit())
        }
        None => false,
    }
}

/// 该请求的上游消耗是否为零(周末窗口 × GLM-5.4)。
/// pipeline 在选中 zcode 渠道时调用,写入 RequestCtx 决定下游计费口径。
pub fn upstream_free(model: &str, unix_now: i64) -> bool {
    is_glm54_model(model) && is_off_peak(unix_now)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 北京时间指定(星期, 时, 分)的 unix 秒。锚:day 20_000 是周五
    // ((20000+3)%7+1 = 5),按星期偏移取同刻。
    fn unix_at_beijing(weekday: u32, hour: u32, minute: u32) -> i64 {
        assert!((1..=7).contains(&weekday), "weekday 1=周一…7=周日");
        let day: i64 = 20_000 + i64::from((weekday + 7 - 5) % 7);
        day * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60 - 28_800
    }

    #[test]
    fn off_peak_window_truth_table() {
        // ---- 周末窗:周五 23:00 起,到周一 09:00 止(GLM-5.4,1 亿) ----
        assert!(
            is_off_peak(unix_at_beijing(5, 23, 0)),
            "周五 23:00 周末窗口开始"
        );
        assert!(
            !is_off_peak(unix_at_beijing(5, 22, 59)),
            "周五 22:59 未入窗"
        );
        assert!(!is_off_peak(unix_at_beijing(5, 12, 0)), "周五中午");
        assert!(is_off_peak(unix_at_beijing(6, 3, 30)), "周六凌晨");
        assert!(is_off_peak(unix_at_beijing(6, 12, 0)), "周六中午");
        assert!(is_off_peak(unix_at_beijing(6, 18, 0)), "周六傍晚");
        assert!(is_off_peak(unix_at_beijing(7, 12, 0)), "周日中午");
        assert!(
            is_off_peak(unix_at_beijing(7, 23, 30)),
            "周日晚(仍在周末窗)"
        );
        assert!(is_off_peak(unix_at_beijing(1, 0, 0)), "周一凌晨(周末窗尾)");
        assert!(is_off_peak(unix_at_beijing(1, 8, 59)), "周一 08:59 仍在窗");
        assert!(!is_off_peak(unix_at_beijing(1, 9, 0)), "周一 09:00 出窗");
        // ---- 工作日夜间不再在窗(Flash 活动已结束) ----
        assert!(!is_off_peak(unix_at_beijing(1, 23, 0)), "周一晚");
        assert!(!is_off_peak(unix_at_beijing(2, 3, 30)), "周二凌晨");
        assert!(!is_off_peak(unix_at_beijing(3, 18, 0)), "周三傍晚");
        assert!(!is_off_peak(unix_at_beijing(4, 23, 0)), "周四晚");
        assert!(!is_off_peak(unix_at_beijing(1, 12, 0)), "周一中午");
    }

    #[test]
    fn glm54_model_matching() {
        assert!(is_glm54_model("GLM-5.4"));
        assert!(is_glm54_model("glm-5.4"));
        assert!(is_glm54_model("GLM_5.4"));
        assert!(!is_glm54_model("GLM-5.3"));
        assert!(!is_glm54_model("GLM-5.3-Flash"));
        assert!(!is_glm54_model("glm-5.3-flash"));
        assert!(!is_glm54_model("GLM-5.40"));
        assert!(!is_glm54_model(""));
    }

    #[test]
    fn upstream_free_combines_window_and_model() {
        let weekend = unix_at_beijing(6, 12, 0);
        let weekday_night = unix_at_beijing(2, 2, 0);
        let friday_day = unix_at_beijing(5, 14, 0);
        assert!(upstream_free("GLM-5.4", weekend));
        assert!(
            !upstream_free("GLM-5.4", weekday_night),
            "工作日夜间不再免费"
        );
        assert!(!upstream_free("GLM-5.4", friday_day), "周五白天不在窗");
        assert!(
            !upstream_free("GLM-5.3-Flash", weekend),
            "Flash 活动已结束"
        );
        assert!(!upstream_free("GLM-5.3", weekend), "5.3 不走周末额度");
    }

    #[test]
    fn urls_and_headers_shape() {
        let a = ZcodeAdapter;
        assert_eq!(
            a.endpoint_path(Protocol::Anthropic),
            "/api/v1/ultra/anthropic/v1/messages"
        );
        assert_eq!(
            a.models_url("https://zcode.z.ai", Protocol::Anthropic),
            "https://zcode.z.ai/api/v1/client/configs?app_version=3.18.2&platform=linux-x86_64"
        );
        assert_eq!(
            a.models_url("https://zcode.bigmodel.cn", Protocol::Anthropic),
            "https://zcode.bigmodel.cn/api/v1/client/configs?app_version=3.18.2&platform=linux-x86_64"
        );
        let mut p = crate::provider::tests::bare_provider();
        p.openai_base_url = "https://zcode.z.ai".into();
        p.anthropic_base_url = "https://zcode.z.ai".into();
        // 无国内标记 → ultra-zai
        assert_eq!(
            a.chat_url(&p, Protocol::Anthropic),
            "https://zcode.z.ai/api/v1/ultra-zai/anthropic/v1/messages",
            "国际账号走 ultra-zai"
        );
        // 国内标记 → ultra
        p.note = "[国内] 测试账号".into();
        assert_eq!(
            a.chat_url(&p, Protocol::Anthropic),
            "https://zcode.z.ai/api/v1/ultra/anthropic/v1/messages",
            "国内账号走 ultra"
        );
        let headers = a.extra_headers(Protocol::Anthropic);
        let names: Vec<_> = headers.iter().map(|(k, _)| *k).collect();
        assert!(names.contains(&"anthropic-beta"));
        assert!(names.contains(&"X-ZCode-Agent"));
        assert!(
            !names.contains(&"anthropic-version"),
            "由默认鉴权头携带,不重复"
        );
        assert!(a.extra_headers(Protocol::OpenAi).is_empty());
    }

    /// system 3 块 wire 形状(2026-11-20 口径):cliPrefix 裸块 + stable
    /// 身份块(ephemeral)+ dynamic 块(客户端文本 NLNL 前缀/空,ephemeral)。
    /// 上游 3012 只认此版身份文本——形状由测试锚定,防手滑漂移。
    #[test]
    fn normalize_body_wire_shape() {
        use serde_json::json;

        // 无客户端 system:dynamic 为空块
        let mut b = json!({
            "model": "GLM-5.3-Flash", "max_tokens": 8,
            "messages": [{ "role": "user", "content": "hi" }],
        });
        normalize_body(&mut b);
        let sys = b["system"].as_array().unwrap();
        assert_eq!(sys.len(), 3, "恰 3 块 wire 形状");
        assert_eq!(sys[0]["text"], "You are ZCode, an interactive agent");
        assert!(
            sys[0].get("cache_control").is_none(),
            "cliPrefix 裸块(3.15.1 起无 cache_control)"
        );
        let stable = sys[1]["text"].as_str().unwrap();
        assert!(
            stable.starts_with("\nYou are an agent working with the user toward their goals"),
            "stable 块以 3.17.1 系身份文本开头(3012 检查锚): {stable:?}"
        );
        assert_eq!(sys[1]["cache_control"]["type"], "ephemeral");
        assert_eq!(sys[2]["text"], "", "无客户端 system → 空 dynamic 块");
        assert_eq!(sys[2]["cache_control"]["type"], "ephemeral");
        // metadata.user_id 设备 JSON + 末块 cache_control
        assert!(
            b["metadata"]["user_id"]
                .as_str()
                .unwrap()
                .contains("device_id")
        );
        let last = b["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["content"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(
            last["content"][0]["type"], "text",
            "string content 已转 block"
        );

        // 有客户端 system:dynamic = NLNL + 客户端文本(整体替换,不拼接)
        let mut b2 = json!({
            "model": "GLM-5.3", "max_tokens": 8, "system": "  你是网关的助手  ",
            "messages": [{ "role": "user", "content": [{ "type": "text", "text": "q" }] }],
        });
        normalize_body(&mut b2);
        let sys2 = b2["system"].as_array().unwrap();
        assert_eq!(sys2[2]["text"].as_str().unwrap(), "\n\n你是网关的助手");
        assert_eq!(
            sys2[1]["text"], sys[1]["text"],
            "stable 块与客户端 system 无关,恒 byte-exact"
        );
    }
}
