//! Offline request-schema validators and normalized public rejections.
#![allow(dead_code)]
use super::errors::{InvalidParameter, ProblemDetails, RequestValidationRejection};
const VALIDATION_SCHEMA: &str = "{\"$defs\":{\"components\":{\"component_AdjustBalanceRequest\":{\"properties\":{\"amount\":{\"description\":\"正=充值,负=扣减(元);必须非零有限且 ≥1 微元\",\"format\":\"double\",\"type\":\"number\"},\"note\":{\"type\":\"string\"}},\"required\":[\"amount\"],\"type\":\"object\"},\"component_BatchCreateUserItem\":{\"properties\":{\"display_name\":{\"type\":\"string\"},\"password\":{\"description\":\"可省略;随机生成且仅在 per-item 结果返回一次\",\"type\":\"string\"},\"role\":{\"enum\":[\"admin\",\"user\"],\"type\":\"string\"},\"username\":{\"type\":\"string\"}},\"required\":[\"username\"],\"type\":\"object\"},\"component_BatchCreateUsersRequest\":{\"properties\":{\"users\":{\"items\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_BatchCreateUserItem\"},\"maxItems\":100,\"type\":\"array\"}},\"required\":[\"users\"],\"type\":\"object\"},\"component_ChatCompletionRequest\":{\"additionalProperties\":true,\"description\":\"OpenAI chat/completions 请求(混合宽松;字段全 optional, 缺 model 等校验留在网关管线以保持厂商格式错误体)。\",\"properties\":{\"messages\":{\"description\":\"元素形态开放(role/content 双态与厂商扩展字段),不类型化。\",\"items\":{},\"type\":\"array\"},\"model\":{\"type\":\"string\"},\"stream\":{\"type\":\"boolean\"}},\"type\":\"object\"},\"component_CreateApiKeyRequest\":{\"properties\":{\"expires_at\":{\"description\":\"过期时间;**空串/缺省 = 永不过期**。非空值必须可解析且在未来,\\n否则 400 invalid_expires_at。解析口径宽松(parse_expiry):\\nRFC3339,或 YYYY-MM-DD[ HH:MM[:SS]]、YYYY-MM-DDTHH:MM。\\n\",\"type\":\"string\"},\"max_concurrent\":{\"format\":\"int64\",\"minimum\":0,\"type\":\"integer\"},\"models\":{\"items\":{\"type\":\"string\"},\"type\":\"array\"},\"name\":{\"type\":\"string\"},\"quota_daily_tokens\":{\"format\":\"int64\",\"minimum\":0,\"type\":\"integer\"},\"rate_limit_rpm\":{\"format\":\"int64\",\"minimum\":0,\"type\":\"integer\"}},\"type\":\"object\"},\"component_CreateProviderRequest\":{\"description\":\"跨字段约束见 POST /api/providers 的 description(协议/base_url 联动、\\nprovider_type 白名单、channel_kind 注册表校验)。\\n\",\"properties\":{\"anthropic_base_url\":{\"type\":\"string\"},\"api_key\":{\"description\":\"入库静态加密(enc:v1:);key_hash 用于重复检测\",\"type\":\"string\"},\"balance_url\":{\"description\":\"余额查询地址。空或不传 = 不支持查余额。\",\"type\":\"string\"},\"channel_kind\":{\"type\":\"string\"},\"daily_token_budget\":{\"description\":\"每渠道每日 Token 预算;0 = 不限制\",\"minimum\":0,\"type\":\"integer\"},\"default_protocol\":{\"enum\":[\"openai\",\"anthropic\",\"responses\"],\"type\":\"string\"},\"max_retries\":{\"maximum\":10,\"minimum\":0,\"type\":\"integer\"},\"model_mapping\":{\"additionalProperties\":{\"type\":\"string\"},\"type\":\"object\"},\"models\":{\"items\":{\"type\":\"string\"},\"type\":\"array\"},\"monthly_token_budget\":{\"description\":\"每渠道每月 Token 预算;0 = 不限制\",\"minimum\":0,\"type\":\"integer\"},\"name\":{\"type\":\"string\"},\"note\":{\"type\":\"string\"},\"openai_base_url\":{\"type\":\"string\"},\"priority\":{\"maximum\":100,\"minimum\":0,\"type\":\"integer\"},\"protocols\":{\"items\":{\"enum\":[\"openai\",\"anthropic\",\"responses\"],\"type\":\"string\"},\"type\":\"array\"},\"provider_type\":{\"enum\":[\"openai\",\"anthropic\",\"custom\"],\"type\":\"string\"},\"proxy_url\":{\"type\":\"string\"},\"quota_cooldown_secs\":{\"description\":\"每渠道额度不足冷却时长(秒);0 = 全局默认\",\"maximum\":86400,\"minimum\":0,\"type\":\"integer\"},\"rate_limit_cooldown_secs\":{\"description\":\"每渠道限流冷却时长(秒);0 = 全局默认\",\"maximum\":86400,\"minimum\":0,\"type\":\"integer\"},\"timeout_secs\":{\"maximum\":600,\"minimum\":1,\"type\":\"integer\"},\"website_url\":{\"type\":\"string\"},\"weight\":{\"format\":\"double\",\"type\":\"number\"}},\"required\":[\"name\",\"api_key\",\"models\"],\"type\":\"object\"},\"component_CreateProvidersBatchRequest\":{\"description\":\"shared 为单个创建请求的扁平展开(name 为基础名,自动编号 -01..-N;\\nshared.api_key 被忽略,逐 key 覆盖)+ api_keys。\\n\",\"properties\":{\"anthropic_base_url\":{\"type\":\"string\"},\"api_keys\":{\"description\":\"1..=100 个非空 key;批内重复归入失败组\",\"items\":{\"minLength\":1,\"type\":\"string\"},\"maxItems\":100,\"minItems\":1,\"type\":\"array\"},\"balance_url\":{\"type\":\"string\"},\"channel_kind\":{\"type\":\"string\"},\"daily_token_budget\":{\"description\":\"每渠道每日 Token 预算;0 = 不限制\",\"minimum\":0,\"type\":\"integer\"},\"default_protocol\":{\"enum\":[\"openai\",\"anthropic\",\"responses\"],\"type\":\"string\"},\"max_retries\":{\"maximum\":10,\"minimum\":0,\"type\":\"integer\"},\"model_mapping\":{\"additionalProperties\":{\"type\":\"string\"},\"type\":\"object\"},\"models\":{\"items\":{\"type\":\"string\"},\"type\":\"array\"},\"monthly_token_budget\":{\"description\":\"每渠道每月 Token 预算;0 = 不限制\",\"minimum\":0,\"type\":\"integer\"},\"name\":{\"type\":\"string\"},\"note\":{\"type\":\"string\"},\"openai_base_url\":{\"type\":\"string\"},\"priority\":{\"maximum\":100,\"minimum\":0,\"type\":\"integer\"},\"protocols\":{\"items\":{\"enum\":[\"openai\",\"anthropic\",\"responses\"],\"type\":\"string\"},\"type\":\"array\"},\"provider_type\":{\"enum\":[\"openai\",\"anthropic\",\"custom\"],\"type\":\"string\"},\"proxy_url\":{\"type\":\"string\"},\"quota_cooldown_secs\":{\"description\":\"每渠道额度不足冷却时长(秒);0 = 全局默认\",\"maximum\":86400,\"minimum\":0,\"type\":\"integer\"},\"rate_limit_cooldown_secs\":{\"description\":\"每渠道限流冷却时长(秒);0 = 全局默认\",\"maximum\":86400,\"minimum\":0,\"type\":\"integer\"},\"timeout_secs\":{\"maximum\":600,\"minimum\":1,\"type\":\"integer\"},\"website_url\":{\"type\":\"string\"},\"weight\":{\"format\":\"double\",\"type\":\"number\"}},\"required\":[\"name\",\"models\",\"api_keys\"],\"type\":\"object\"},\"component_CreateProxyRequest\":{\"additionalProperties\":false,\"properties\":{\"name\":{\"type\":\"string\"},\"note\":{\"type\":\"string\"},\"url\":{\"type\":\"string\"}},\"required\":[\"name\",\"url\"],\"type\":\"object\"},\"component_CreateRedemptionCodesRequest\":{\"properties\":{\"amount\":{\"description\":\"单张面值(元),≤1,000,000 且 ≥1 微元\",\"format\":\"double\",\"type\":\"number\"},\"batch\":{\"description\":\"批次名(必填,trim 后非空)\",\"maxLength\":64,\"type\":\"string\"},\"count\":{\"maximum\":500,\"minimum\":1,\"type\":\"integer\"},\"expires_at\":{\"description\":\"只接受 'YYYY-MM-DD'(补 23:59:59)或 'YYYY-MM-DD HH:MM:SS'(UTC);\\n拒绝 RFC3339 'T' 格式(与 SQLite datetime 字符串比较语义有关)。\\n空/缺省 = 永不过期。\\n\",\"type\":\"string\"},\"note\":{\"type\":\"string\"}},\"required\":[\"count\",\"amount\",\"batch\"],\"type\":\"object\"},\"component_CreateUserRequest\":{\"properties\":{\"display_name\":{\"maxLength\":64,\"type\":\"string\"},\"password\":{\"description\":\"8-256 字节,非全空白\",\"type\":\"string\"},\"role\":{\"default\":\"user\",\"enum\":[\"admin\",\"user\"],\"type\":\"string\"},\"username\":{\"description\":\"trim 后 1-64 字符\",\"maxLength\":64,\"minLength\":1,\"type\":\"string\"}},\"required\":[\"username\",\"password\"],\"type\":\"object\"},\"component_EmbeddingsRequest\":{\"additionalProperties\":true,\"description\":\"embeddings 请求(混合宽松;input 为 string|array 双态, 经 flatten 透传)。\",\"properties\":{\"model\":{\"type\":\"string\"}},\"type\":\"object\"},\"component_FetchModelsRequest\":{\"description\":\"编辑态回退:api_key / proxy_url 留空且带 provider_id 时取库存值\",\"properties\":{\"api_key\":{\"type\":\"string\"},\"base_url\":{\"type\":\"string\"},\"channel_kind\":{\"type\":\"string\"},\"protocol\":{\"enum\":[\"openai\",\"anthropic\",\"responses\"],\"type\":\"string\"},\"provider_id\":{\"description\":\"编辑已有渠道时传入,用于回退库存密钥/代理\",\"type\":\"string\"},\"provider_type\":{\"description\":\"旧客户端回退字段,protocol 缺省时使用\",\"type\":\"string\"},\"proxy_url\":{\"type\":\"string\"}},\"required\":[\"base_url\"],\"type\":\"object\"},\"component_ImagesRequest\":{\"additionalProperties\":true,\"description\":\"images/generations 请求(混合宽松)。\",\"properties\":{\"model\":{\"type\":\"string\"},\"n\":{\"type\":\"integer\"},\"prompt\":{\"type\":\"string\"},\"size\":{\"type\":\"string\"}},\"type\":\"object\"},\"component_LoginRequest\":{\"properties\":{\"password\":{\"type\":\"string\"},\"username\":{\"type\":\"string\"}},\"required\":[\"username\",\"password\"],\"type\":\"object\"},\"component_McpRequest\":{\"additionalProperties\":true,\"description\":\"MCP JSON-RPC 2.0 消息(混合宽松:jsonrpc/method 轻量类型化,id/\\nparams/result 等经 flatten 原样透传——id 可为 string/number,\\nparams 结构随 method 变化,不适合钉死 schema)。\\n\",\"properties\":{\"jsonrpc\":{\"type\":\"string\"},\"method\":{\"type\":\"string\"}},\"type\":\"object\"},\"component_MessagesRequest\":{\"additionalProperties\":true,\"description\":\"Anthropic Messages 请求(混合宽松;字段全 optional)。\",\"properties\":{\"max_tokens\":{\"type\":\"integer\"},\"messages\":{\"description\":\"元素形态开放(content block 数组含厂商扩展),不类型化。\",\"items\":{},\"type\":\"array\"},\"model\":{\"type\":\"string\"},\"stream\":{\"type\":\"boolean\"}},\"type\":\"object\"},\"component_ModelTestRequest\":{\"properties\":{\"message\":{\"description\":\"单条用户消息(缺省 'Say OK');messages 提供时被覆盖\",\"type\":\"string\"},\"messages\":{\"items\":{\"properties\":{\"content\":{\"type\":\"string\"},\"role\":{\"type\":\"string\"}},\"required\":[\"role\",\"content\"],\"type\":\"object\"},\"type\":\"array\"},\"model\":{\"type\":\"string\"},\"protocol\":{\"description\":\"必须是渠道已声明协议,否则 400 unsupported_protocol;缺省用渠道默认\",\"enum\":[\"openai\",\"anthropic\",\"responses\"],\"type\":\"string\"},\"stream\":{\"default\":false,\"description\":\"true 走 SSE 路径(text/event-stream)\",\"type\":\"boolean\"}},\"required\":[\"model\"],\"type\":\"object\"},\"component_ModerationsRequest\":{\"additionalProperties\":true,\"description\":\"moderations 请求(混合宽松;input 双态,经 flatten 透传)。\",\"properties\":{\"model\":{\"type\":\"string\"}},\"type\":\"object\"},\"component_ProviderExportItem\":{\"description\":\"导出/导入的渠道项:创建面的全部配置字段 + api_key(明文)+\\nproxy_url(明文)。id/健康态等运行时字段导入时忽略。\\n\",\"properties\":{\"anthropic_base_url\":{\"type\":\"string\"},\"api_key\":{\"type\":\"string\"},\"balance_url\":{\"type\":\"string\"},\"channel_kind\":{\"type\":\"string\"},\"daily_token_budget\":{\"description\":\"每渠道每日 Token 预算;0 / 缺省 = 不限制\",\"format\":\"int64\",\"type\":\"integer\"},\"default_protocol\":{\"type\":\"string\"},\"max_retries\":{\"type\":\"integer\"},\"model_mapping\":{\"additionalProperties\":{\"type\":\"string\"},\"type\":\"object\"},\"models\":{\"items\":{\"type\":\"string\"},\"type\":\"array\"},\"monthly_token_budget\":{\"description\":\"每渠道每月 Token 预算;0 / 缺省 = 不限制\",\"format\":\"int64\",\"type\":\"integer\"},\"name\":{\"type\":\"string\"},\"note\":{\"type\":\"string\"},\"openai_base_url\":{\"type\":\"string\"},\"priority\":{\"type\":\"integer\"},\"protocols\":{\"items\":{\"type\":\"string\"},\"type\":\"array\"},\"provider_type\":{\"type\":\"string\"},\"proxy_url\":{\"type\":\"string\"},\"quota_cooldown_secs\":{\"description\":\"每渠道额度不足冷却时长(秒);0 / 缺省 = 全局默认\",\"type\":\"integer\"},\"rate_limit_cooldown_secs\":{\"description\":\"每渠道限流冷却时长(秒);0 / 缺省 = 全局默认\",\"type\":\"integer\"},\"timeout_secs\":{\"type\":\"integer\"},\"website_url\":{\"type\":\"string\"},\"weight\":{\"type\":\"number\"}},\"required\":[\"name\",\"models\",\"api_key\"],\"type\":\"object\"},\"component_ProvidersBulkRequest\":{\"description\":\"批量状态操作请求(逐项执行,部分失败不回滚)。clear_cooldown / reset_state 语义同 PATCH 渠道的同名字段。\",\"properties\":{\"action\":{\"enum\":[\"enable\",\"disable\",\"delete\",\"clear_cooldown\",\"reset_state\"],\"type\":\"string\"},\"ids\":{\"items\":{\"type\":\"string\"},\"maxItems\":200,\"minItems\":1,\"type\":\"array\"}},\"required\":[\"action\",\"ids\"],\"type\":\"object\"},\"component_ProvidersImportFile\":{\"description\":\"导出文件的整包形态(与裸数组二选一)。\",\"properties\":{\"exported_at\":{\"type\":\"string\"},\"providers\":{\"items\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_ProviderExportItem\"},\"type\":\"array\"},\"version\":{\"type\":\"integer\"}},\"type\":\"object\"},\"component_RedeemRequest\":{\"properties\":{\"code\":{\"description\":\"输入允许小写/多空格;服务端去空白 + 转大写\",\"type\":\"string\"}},\"required\":[\"code\"],\"type\":\"object\"},\"component_RerankRequest\":{\"additionalProperties\":true,\"description\":\"rerank 请求(混合宽松)。\",\"properties\":{\"documents\":{\"items\":{},\"type\":\"array\"},\"model\":{\"type\":\"string\"},\"query\":{\"type\":\"string\"}},\"type\":\"object\"},\"component_ResponsesRequest\":{\"additionalProperties\":true,\"description\":\"OpenAI Responses 请求(混合宽松;input 为 string|array 双态,刻意经 flatten 透传,不类型化)。\",\"properties\":{\"instructions\":{\"type\":\"string\"},\"model\":{\"type\":\"string\"},\"stream\":{\"type\":\"boolean\"}},\"type\":\"object\"},\"component_UpdateApiKeyRequest\":{\"description\":\"部分更新;expires_at 传空串 = 清除过期时间;无字段 400\",\"minProperties\":1,\"properties\":{\"expires_at\":{\"description\":\"未来时间(解析口径同创建:RFC3339 或宽松格式);**空串 = 清除**\\n(永不过期)。不加 format: date-time 的理由见创建请求同字段。\\n\",\"type\":\"string\"},\"is_active\":{\"type\":\"boolean\"},\"max_concurrent\":{\"format\":\"int64\",\"minimum\":0,\"type\":\"integer\"},\"models\":{\"items\":{\"type\":\"string\"},\"type\":\"array\"},\"name\":{\"type\":\"string\"},\"quota_daily_tokens\":{\"format\":\"int64\",\"minimum\":0,\"type\":\"integer\"},\"rate_limit_rpm\":{\"format\":\"int64\",\"minimum\":0,\"type\":\"integer\"}},\"type\":\"object\"},\"component_UpdateProviderRequest\":{\"description\":\"部分更新;跨字段约束按\\\"库存值 + 本次改动\\\"的最终状态校验\\n(防止造出必失败渠道)。proxy_url 传空串 = 清除代理。\\n无任何字段 → 400 no_fields_to_update。\\n\",\"minProperties\":1,\"properties\":{\"anthropic_base_url\":{\"type\":\"string\"},\"api_key\":{\"description\":\"换 key 时排除自身做重复检测,冲突 409\",\"type\":\"string\"},\"balance_url\":{\"type\":\"string\"},\"channel_kind\":{\"type\":\"string\"},\"clear_cooldown\":{\"description\":\"true = 手动解除限流/额度冷却(到期本来也会自动恢复)\",\"type\":\"boolean\"},\"daily_token_budget\":{\"description\":\"每渠道每日 Token 预算;0 = 不限制\",\"minimum\":0,\"type\":\"integer\"},\"default_protocol\":{\"enum\":[\"openai\",\"anthropic\",\"responses\"],\"type\":\"string\"},\"is_active\":{\"description\":\"true 顺带清自动禁用状态(disabled_reason、consecutive_failures)\",\"type\":\"boolean\"},\"max_retries\":{\"maximum\":10,\"minimum\":0,\"type\":\"integer\"},\"model_mapping\":{\"additionalProperties\":{\"type\":\"string\"},\"type\":\"object\"},\"models\":{\"items\":{\"type\":\"string\"},\"type\":\"array\"},\"monthly_token_budget\":{\"description\":\"每渠道每月 Token 预算;0 = 不限制\",\"minimum\":0,\"type\":\"integer\"},\"name\":{\"type\":\"string\"},\"note\":{\"type\":\"string\"},\"openai_base_url\":{\"type\":\"string\"},\"priority\":{\"maximum\":100,\"minimum\":0,\"type\":\"integer\"},\"protocols\":{\"items\":{\"enum\":[\"openai\",\"anthropic\",\"responses\"],\"type\":\"string\"},\"type\":\"array\"},\"provider_type\":{\"enum\":[\"openai\",\"anthropic\",\"custom\"],\"type\":\"string\"},\"proxy_url\":{\"description\":\"空串 = 清除代理\",\"type\":\"string\"},\"quota_cooldown_secs\":{\"description\":\"每渠道额度不足冷却时长(秒);0 = 全局默认\",\"maximum\":86400,\"minimum\":0,\"type\":\"integer\"},\"rate_limit_cooldown_secs\":{\"description\":\"每渠道限流冷却时长(秒);0 = 全局默认\",\"maximum\":86400,\"minimum\":0,\"type\":\"integer\"},\"reset_state\":{\"description\":\"true = 重置运行态状态:清冷却、连败计数、错误率、延迟,健康状态回到\\nunknown;被自动禁用的渠道顺带重新启用,手动禁用的保持禁用。\\n\",\"type\":\"boolean\"},\"timeout_secs\":{\"maximum\":600,\"minimum\":1,\"type\":\"integer\"},\"website_url\":{\"type\":\"string\"},\"weight\":{\"format\":\"double\",\"type\":\"number\"}},\"type\":\"object\"},\"component_UpdateProxyRequest\":{\"additionalProperties\":false,\"properties\":{\"name\":{\"type\":\"string\"},\"note\":{\"type\":\"string\"},\"url\":{\"type\":\"string\"}},\"type\":\"object\"},\"component_UpdateUserRequest\":{\"description\":\"部分更新;空对象(无任何字段)→ 400 no_fields_to_update\",\"minProperties\":1,\"properties\":{\"display_name\":{\"maxLength\":64,\"type\":\"string\"},\"is_active\":{\"type\":\"boolean\"},\"password\":{\"description\":\"改密后 token_version+1,该用户已签发 JWT 全部失效\",\"type\":\"string\"},\"role\":{\"enum\":[\"admin\",\"user\"],\"type\":\"string\"}},\"type\":\"object\"},\"component_UpsertPriceRequest\":{\"description\":\"创建:model 必填;价格缺省为 0。\\n更新:部分语义;cached_price 三态 —— 字段缺省 = 不改动,\\n显式 null = 清回 NULL,数值 = 更新(optional + nullable 双层表达)。\\n\",\"properties\":{\"cached_price\":{\"description\":\"三态字段(缺省/显式 null/数值),见 schema 描述\",\"format\":\"double\",\"minimum\":0,\"type\":[\"number\",\"null\"]},\"completion_price\":{\"format\":\"double\",\"minimum\":0,\"type\":\"number\"},\"model\":{\"type\":\"string\"},\"prompt_price\":{\"format\":\"double\",\"minimum\":0,\"type\":\"number\"}},\"type\":\"object\"},\"component_ZcodeLoginInitRequest\":{\"additionalProperties\":false,\"description\":\"在线登录环境(账号体系);缺省 intl。\",\"properties\":{\"env\":{\"enum\":[\"intl\",\"cn\"],\"type\":\"string\"},\"provider_id\":{\"description\":\"重新授权时传入已有 ZCode 渠道 ID。\",\"type\":\"string\"}},\"type\":\"object\"},\"component_ZcodeLoginPollRequest\":{\"properties\":{\"env\":{\"enum\":[\"intl\",\"cn\"],\"type\":\"string\"},\"flow_id\":{\"type\":\"string\"},\"name\":{\"type\":\"string\"},\"poll_token\":{\"type\":\"string\"},\"priority\":{\"type\":\"integer\"},\"provider_id\":{\"description\":\"要补齐订阅凭证的现有 ZCode 渠道 ID，省略时按新增渠道处理。\",\"type\":\"string\"},\"weight\":{\"type\":\"number\"}},\"required\":[\"flow_id\",\"poll_token\"],\"type\":\"object\"},\"component_ZcodeResetRequest\":{\"additionalProperties\":false,\"description\":\"使用一次额度重置(**消耗性**:扣一次重置机会)。\",\"properties\":{\"reset_type\":{\"description\":\"FIVE_HOUR = 重置 5 小时提示词池;WEEK = 重置每周配额\",\"enum\":[\"FIVE_HOUR\",\"WEEK\"],\"type\":\"string\"}},\"required\":[\"reset_type\"],\"type\":\"object\"}},\"targets\":{\"v0\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_ChatCompletionRequest\"},\"v1\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_MessagesRequest\"},\"v10\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_LoginRequest\"},\"v11\":{\"default\":50,\"type\":\"integer\"},\"v12\":{\"default\":0,\"minimum\":0,\"type\":\"integer\"},\"v13\":{\"type\":\"string\"},\"v14\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_CreateApiKeyRequest\"},\"v15\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_UpdateApiKeyRequest\"},\"v16\":{\"type\":\"string\"},\"v17\":{\"type\":\"string\"},\"v18\":{\"default\":50,\"type\":\"integer\"},\"v19\":{\"default\":0,\"minimum\":0,\"type\":\"integer\"},\"v2\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_ResponsesRequest\"},\"v20\":{\"type\":\"string\"},\"v21\":{\"type\":\"string\"},\"v22\":{\"type\":\"string\"},\"v23\":{\"enum\":[\"0\",\"1\"],\"type\":\"string\"},\"v24\":{\"type\":\"string\"},\"v25\":{\"type\":\"string\"},\"v26\":{\"type\":\"string\"},\"v27\":{\"type\":\"string\"},\"v28\":{\"type\":\"string\"},\"v29\":{\"type\":\"string\"},\"v3\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_EmbeddingsRequest\"},\"v30\":{\"enum\":[\"0\",\"1\"],\"type\":\"string\"},\"v31\":{\"type\":\"string\"},\"v32\":{\"type\":\"string\"},\"v33\":{\"type\":\"string\"},\"v34\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_RedeemRequest\"},\"v35\":{\"default\":50,\"type\":\"integer\"},\"v36\":{\"default\":0,\"minimum\":0,\"type\":\"integer\"},\"v37\":{\"default\":50,\"type\":\"integer\"},\"v38\":{\"default\":0,\"minimum\":0,\"type\":\"integer\"},\"v39\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_CreateUserRequest\"},\"v4\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_ModerationsRequest\"},\"v40\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_BatchCreateUsersRequest\"},\"v41\":{\"type\":\"string\"},\"v42\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_UpdateUserRequest\"},\"v43\":{\"type\":\"string\"},\"v44\":{\"type\":\"string\"},\"v45\":{\"default\":50,\"type\":\"integer\"},\"v46\":{\"default\":0,\"minimum\":0,\"type\":\"integer\"},\"v47\":{\"type\":\"string\"},\"v48\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_AdjustBalanceRequest\"},\"v49\":{\"type\":\"string\"},\"v5\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_ImagesRequest\"},\"v50\":{\"default\":50,\"type\":\"integer\"},\"v51\":{\"default\":0,\"minimum\":0,\"type\":\"integer\"},\"v52\":{\"enum\":[\"standard\",\"proxy\"],\"type\":\"string\"},\"v53\":{\"type\":\"string\"},\"v54\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_CreateProviderRequest\"},\"v55\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_CreateProvidersBatchRequest\"},\"v56\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_ProvidersBulkRequest\"},\"v57\":{\"enum\":[\"standard\",\"proxy\"],\"type\":\"string\"},\"v58\":{\"type\":\"string\"},\"v59\":{\"oneOf\":[{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_ProvidersImportFile\"},{\"items\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_ProviderExportItem\"},\"type\":\"array\"}]},\"v6\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_RerankRequest\"},\"v60\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_ZcodeLoginInitRequest\"},\"v61\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_ZcodeLoginPollRequest\"},\"v62\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_CreateProxyRequest\"},\"v63\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_UpdateProxyRequest\"},\"v64\":{\"type\":\"string\"},\"v65\":{\"type\":\"string\"},\"v66\":{\"type\":\"string\"},\"v67\":{\"type\":\"string\"},\"v68\":{\"type\":\"string\"},\"v69\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_ZcodeResetRequest\"},\"v7\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_McpRequest\"},\"v70\":{\"type\":\"string\"},\"v71\":{\"type\":\"string\"},\"v72\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_FetchModelsRequest\"},\"v73\":{\"type\":\"string\"},\"v74\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_UpdateProviderRequest\"},\"v75\":{\"type\":\"string\"},\"v76\":{\"type\":\"string\"},\"v77\":{\"type\":\"string\"},\"v78\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_ModelTestRequest\"},\"v79\":{\"type\":\"string\"},\"v8\":{\"pattern\":\"^[a-zA-Z0-9_-]{1,64}$\",\"type\":\"string\"},\"v80\":{\"type\":\"string\"},\"v81\":{\"default\":50,\"type\":\"integer\"},\"v82\":{\"default\":0,\"minimum\":0,\"type\":\"integer\"},\"v83\":{\"type\":\"string\"},\"v84\":{\"default\":50,\"type\":\"integer\"},\"v85\":{\"default\":0,\"minimum\":0,\"type\":\"integer\"},\"v86\":{\"type\":\"string\"},\"v87\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_UpsertPriceRequest\"},\"v88\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_UpsertPriceRequest\"},\"v89\":{\"type\":\"string\"},\"v9\":{\"type\":\"string\"},\"v90\":{\"type\":\"string\"},\"v91\":{\"default\":50,\"type\":\"integer\"},\"v92\":{\"default\":0,\"minimum\":0,\"type\":\"integer\"},\"v93\":{\"type\":\"string\"},\"v94\":{\"enum\":[\"unused\",\"used\",\"disabled\",\"expired\"],\"type\":\"string\"},\"v95\":{\"$ref\":\"urn:openapi-to-rust:request-validation#/$defs/components/component_CreateRedemptionCodesRequest\"},\"v96\":{\"type\":\"string\"}}},\"$id\":\"urn:openapi-to-rust:request-validation\",\"$schema\":\"https://json-schema.org/draft/2020-12/schema\"}";
const MAX_VALIDATION_ERRORS: usize = 16usize;
pub(crate) const VALIDATION_TARGET_0_BODY: &str = "#/$defs/targets/v0";
pub(crate) const VALIDATION_TARGET_1_BODY: &str = "#/$defs/targets/v1";
pub(crate) const VALIDATION_TARGET_2_BODY: &str = "#/$defs/targets/v2";
pub(crate) const VALIDATION_TARGET_3_BODY: &str = "#/$defs/targets/v3";
pub(crate) const VALIDATION_TARGET_4_BODY: &str = "#/$defs/targets/v4";
pub(crate) const VALIDATION_TARGET_5_BODY: &str = "#/$defs/targets/v5";
pub(crate) const VALIDATION_TARGET_6_BODY: &str = "#/$defs/targets/v6";
pub(crate) const VALIDATION_TARGET_7_BODY: &str = "#/$defs/targets/v7";
pub(crate) const VALIDATION_TARGET_8_PATH_0: &str = "#/$defs/targets/v8";
pub(crate) const VALIDATION_TARGET_9_PATH_0: &str = "#/$defs/targets/v9";
pub(crate) const VALIDATION_TARGET_10_BODY: &str = "#/$defs/targets/v10";
pub(crate) const VALIDATION_TARGET_11_QUERY_0: &str = "#/$defs/targets/v11";
pub(crate) const VALIDATION_TARGET_12_QUERY_1: &str = "#/$defs/targets/v12";
pub(crate) const VALIDATION_TARGET_13_QUERY_2: &str = "#/$defs/targets/v13";
pub(crate) const VALIDATION_TARGET_14_BODY: &str = "#/$defs/targets/v14";
pub(crate) const VALIDATION_TARGET_15_BODY: &str = "#/$defs/targets/v15";
pub(crate) const VALIDATION_TARGET_16_PATH_0: &str = "#/$defs/targets/v16";
pub(crate) const VALIDATION_TARGET_17_PATH_0: &str = "#/$defs/targets/v17";
pub(crate) const VALIDATION_TARGET_18_QUERY_0: &str = "#/$defs/targets/v18";
pub(crate) const VALIDATION_TARGET_19_QUERY_1: &str = "#/$defs/targets/v19";
pub(crate) const VALIDATION_TARGET_20_QUERY_2: &str = "#/$defs/targets/v20";
pub(crate) const VALIDATION_TARGET_21_QUERY_3: &str = "#/$defs/targets/v21";
pub(crate) const VALIDATION_TARGET_22_QUERY_4: &str = "#/$defs/targets/v22";
pub(crate) const VALIDATION_TARGET_23_QUERY_5: &str = "#/$defs/targets/v23";
pub(crate) const VALIDATION_TARGET_24_QUERY_6: &str = "#/$defs/targets/v24";
pub(crate) const VALIDATION_TARGET_25_QUERY_7: &str = "#/$defs/targets/v25";
pub(crate) const VALIDATION_TARGET_26_QUERY_8: &str = "#/$defs/targets/v26";
pub(crate) const VALIDATION_TARGET_27_QUERY_0: &str = "#/$defs/targets/v27";
pub(crate) const VALIDATION_TARGET_28_QUERY_1: &str = "#/$defs/targets/v28";
pub(crate) const VALIDATION_TARGET_29_QUERY_2: &str = "#/$defs/targets/v29";
pub(crate) const VALIDATION_TARGET_30_QUERY_3: &str = "#/$defs/targets/v30";
pub(crate) const VALIDATION_TARGET_31_QUERY_4: &str = "#/$defs/targets/v31";
pub(crate) const VALIDATION_TARGET_32_QUERY_5: &str = "#/$defs/targets/v32";
pub(crate) const VALIDATION_TARGET_33_QUERY_6: &str = "#/$defs/targets/v33";
pub(crate) const VALIDATION_TARGET_34_BODY: &str = "#/$defs/targets/v34";
pub(crate) const VALIDATION_TARGET_35_QUERY_0: &str = "#/$defs/targets/v35";
pub(crate) const VALIDATION_TARGET_36_QUERY_1: &str = "#/$defs/targets/v36";
pub(crate) const VALIDATION_TARGET_37_QUERY_0: &str = "#/$defs/targets/v37";
pub(crate) const VALIDATION_TARGET_38_QUERY_1: &str = "#/$defs/targets/v38";
pub(crate) const VALIDATION_TARGET_39_BODY: &str = "#/$defs/targets/v39";
pub(crate) const VALIDATION_TARGET_40_BODY: &str = "#/$defs/targets/v40";
pub(crate) const VALIDATION_TARGET_41_PATH_0: &str = "#/$defs/targets/v41";
pub(crate) const VALIDATION_TARGET_42_BODY: &str = "#/$defs/targets/v42";
pub(crate) const VALIDATION_TARGET_43_PATH_0: &str = "#/$defs/targets/v43";
pub(crate) const VALIDATION_TARGET_44_PATH_0: &str = "#/$defs/targets/v44";
pub(crate) const VALIDATION_TARGET_45_QUERY_0: &str = "#/$defs/targets/v45";
pub(crate) const VALIDATION_TARGET_46_QUERY_1: &str = "#/$defs/targets/v46";
pub(crate) const VALIDATION_TARGET_47_QUERY_2: &str = "#/$defs/targets/v47";
pub(crate) const VALIDATION_TARGET_48_BODY: &str = "#/$defs/targets/v48";
pub(crate) const VALIDATION_TARGET_49_PATH_0: &str = "#/$defs/targets/v49";
pub(crate) const VALIDATION_TARGET_50_QUERY_0: &str = "#/$defs/targets/v50";
pub(crate) const VALIDATION_TARGET_51_QUERY_1: &str = "#/$defs/targets/v51";
pub(crate) const VALIDATION_TARGET_52_QUERY_2: &str = "#/$defs/targets/v52";
pub(crate) const VALIDATION_TARGET_53_QUERY_3: &str = "#/$defs/targets/v53";
pub(crate) const VALIDATION_TARGET_54_BODY: &str = "#/$defs/targets/v54";
pub(crate) const VALIDATION_TARGET_55_BODY: &str = "#/$defs/targets/v55";
pub(crate) const VALIDATION_TARGET_56_BODY: &str = "#/$defs/targets/v56";
pub(crate) const VALIDATION_TARGET_57_QUERY_0: &str = "#/$defs/targets/v57";
pub(crate) const VALIDATION_TARGET_58_QUERY_1: &str = "#/$defs/targets/v58";
pub(crate) const VALIDATION_TARGET_59_BODY: &str = "#/$defs/targets/v59";
pub(crate) const VALIDATION_TARGET_60_BODY: &str = "#/$defs/targets/v60";
pub(crate) const VALIDATION_TARGET_61_BODY: &str = "#/$defs/targets/v61";
pub(crate) const VALIDATION_TARGET_62_BODY: &str = "#/$defs/targets/v62";
pub(crate) const VALIDATION_TARGET_63_BODY: &str = "#/$defs/targets/v63";
pub(crate) const VALIDATION_TARGET_64_PATH_0: &str = "#/$defs/targets/v64";
pub(crate) const VALIDATION_TARGET_65_PATH_0: &str = "#/$defs/targets/v65";
pub(crate) const VALIDATION_TARGET_66_PATH_0: &str = "#/$defs/targets/v66";
pub(crate) const VALIDATION_TARGET_67_PATH_0: &str = "#/$defs/targets/v67";
pub(crate) const VALIDATION_TARGET_68_PATH_0: &str = "#/$defs/targets/v68";
pub(crate) const VALIDATION_TARGET_69_BODY: &str = "#/$defs/targets/v69";
pub(crate) const VALIDATION_TARGET_70_PATH_0: &str = "#/$defs/targets/v70";
pub(crate) const VALIDATION_TARGET_71_PATH_0: &str = "#/$defs/targets/v71";
pub(crate) const VALIDATION_TARGET_72_BODY: &str = "#/$defs/targets/v72";
pub(crate) const VALIDATION_TARGET_73_PATH_0: &str = "#/$defs/targets/v73";
pub(crate) const VALIDATION_TARGET_74_BODY: &str = "#/$defs/targets/v74";
pub(crate) const VALIDATION_TARGET_75_PATH_0: &str = "#/$defs/targets/v75";
pub(crate) const VALIDATION_TARGET_76_PATH_0: &str = "#/$defs/targets/v76";
pub(crate) const VALIDATION_TARGET_77_PATH_0: &str = "#/$defs/targets/v77";
pub(crate) const VALIDATION_TARGET_78_BODY: &str = "#/$defs/targets/v78";
pub(crate) const VALIDATION_TARGET_79_PATH_0: &str = "#/$defs/targets/v79";
pub(crate) const VALIDATION_TARGET_80_PATH_0: &str = "#/$defs/targets/v80";
pub(crate) const VALIDATION_TARGET_81_QUERY_0: &str = "#/$defs/targets/v81";
pub(crate) const VALIDATION_TARGET_82_QUERY_1: &str = "#/$defs/targets/v82";
pub(crate) const VALIDATION_TARGET_83_QUERY_2: &str = "#/$defs/targets/v83";
pub(crate) const VALIDATION_TARGET_84_QUERY_0: &str = "#/$defs/targets/v84";
pub(crate) const VALIDATION_TARGET_85_QUERY_1: &str = "#/$defs/targets/v85";
pub(crate) const VALIDATION_TARGET_86_QUERY_2: &str = "#/$defs/targets/v86";
pub(crate) const VALIDATION_TARGET_87_BODY: &str = "#/$defs/targets/v87";
pub(crate) const VALIDATION_TARGET_88_BODY: &str = "#/$defs/targets/v88";
pub(crate) const VALIDATION_TARGET_89_PATH_0: &str = "#/$defs/targets/v89";
pub(crate) const VALIDATION_TARGET_90_PATH_0: &str = "#/$defs/targets/v90";
pub(crate) const VALIDATION_TARGET_91_QUERY_0: &str = "#/$defs/targets/v91";
pub(crate) const VALIDATION_TARGET_92_QUERY_1: &str = "#/$defs/targets/v92";
pub(crate) const VALIDATION_TARGET_93_QUERY_2: &str = "#/$defs/targets/v93";
pub(crate) const VALIDATION_TARGET_94_QUERY_3: &str = "#/$defs/targets/v94";
pub(crate) const VALIDATION_TARGET_95_BODY: &str = "#/$defs/targets/v95";
pub(crate) const VALIDATION_TARGET_96_PATH_0: &str = "#/$defs/targets/v96";
static VALIDATORS: ::std::sync::LazyLock<::std::result::Result<::jsonschema::ValidatorMap, ()>> =
    ::std::sync::LazyLock::new(|| {
        let schema: ::serde_json::Value =
            ::serde_json::from_str(VALIDATION_SCHEMA).map_err(|_| ())?;
        ::jsonschema::options()
            .with_draft(::jsonschema::Draft::Draft202012)
            .should_validate_formats(true)
            .with_pattern_options(::jsonschema::PatternOptions::regex())
            .build_map(&schema)
            .map_err(|_| ())
    });
pub(crate) async fn decode_json_body<T>(
    request: ::axum::extract::Request,
    target: &str,
    expected_media_type: &str,
    required: bool,
    max_body_bytes: usize,
) -> ::std::result::Result<::std::option::Option<T>, RequestValidationRejection>
where
    T: ::serde::de::DeserializeOwned,
{
    let (parts, body) = request.into_parts();
    let content_type = parts
        .headers
        .get(::axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    let is_json = content_type.is_some_and(|value| media_type_is(value, expected_media_type));
    if !is_json {
        if content_type.is_none() && !required {
            let bytes = read_body(body, max_body_bytes).await?;
            if bytes.is_empty() {
                return Ok(None);
            }
        }
        return Err(unsupported_media_type());
    }
    let bytes = read_body(body, max_body_bytes).await?;
    if bytes.is_empty() {
        return if required {
            Err(malformed_request())
        } else {
            Ok(None)
        };
    }
    let instance: ::serde_json::Value =
        ::serde_json::from_slice(&bytes).map_err(|_| malformed_request())?;
    validate(target, "/body", &instance)?;
    let typed = ::serde_json::from_value(instance).map_err(|_| generated_contract_error())?;
    Ok(Some(typed))
}
pub(crate) fn decode_parameter<T>(
    raw: &str,
    target: &str,
    location: &str,
    string_wire: bool,
) -> ::std::result::Result<T, RequestValidationRejection>
where
    T: ::serde::de::DeserializeOwned + ::serde::Serialize,
{
    let typed = if string_wire {
        let instance = ::serde_json::Value::String(raw.to_string());
        validate(target, location, &instance)?;
        ::serde_json::from_value(instance).map_err(|_| generated_contract_error())?
    } else {
        ::serde_json::from_value(::serde_json::Value::String(raw.to_string()))
            .or_else(|_| ::serde_json::from_str(raw))
            .map_err(|_| malformed_parameter(location))?
    };
    validate_parameter(target, location, &typed)?;
    Ok(typed)
}
pub(crate) fn validate_string_parameter(
    target: &str,
    location: &str,
    raw: &str,
) -> ::std::result::Result<(), RequestValidationRejection> {
    validate(
        target,
        location,
        &::serde_json::Value::String(raw.to_string()),
    )
}
pub(crate) fn validate_parameter<T>(
    target: &str,
    location: &str,
    value: &T,
) -> ::std::result::Result<(), RequestValidationRejection>
where
    T: ::serde::Serialize + ?Sized,
{
    let instance = ::serde_json::to_value(value).map_err(|_| generated_contract_error())?;
    validate(target, location, &instance)
}
pub(crate) fn parse_cookies(
    headers: &::axum::http::HeaderMap,
) -> ::std::result::Result<::std::collections::BTreeMap<String, String>, RequestValidationRejection>
{
    let mut cookies = ::std::collections::BTreeMap::new();
    for header in headers.get_all(::axum::http::header::COOKIE).iter() {
        let line = header
            .to_str()
            .map_err(|_| malformed_parameter("/cookie"))?;
        for field in line.split(';') {
            let field = field.trim();
            if field.is_empty() {
                continue;
            }
            let (name, value) = field
                .split_once('=')
                .ok_or_else(|| malformed_parameter("/cookie"))?;
            let name = name.trim();
            if name.is_empty()
                || cookies
                    .insert(name.to_string(), value.to_string())
                    .is_some()
            {
                return Err(malformed_parameter("/cookie"));
            }
        }
    }
    Ok(cookies)
}
async fn read_body(
    body: ::axum::body::Body,
    max_body_bytes: usize,
) -> ::std::result::Result<::axum::body::Bytes, RequestValidationRejection> {
    ::axum::body::to_bytes(body, max_body_bytes)
        .await
        .map_err(|error| {
            let source = ::std::error::Error::source(&error);
            if source.is_some_and(|source| source.is::<::http_body_util::LengthLimitError>()) {
                request_body_too_large()
            } else {
                malformed_request()
            }
        })
}
fn media_type_is(content_type: &str, expected: &str) -> bool {
    let Ok(content_type) = content_type.parse::<::mime::Mime>() else {
        return false;
    };
    let Ok(expected) = expected.parse::<::mime::Mime>() else {
        return false;
    };
    content_type.type_() == expected.type_()
        && content_type.subtype() == expected.subtype()
        && content_type.suffix() == expected.suffix()
        && expected.params().all(|(name, value)| {
            content_type
                .get_param(name)
                .is_some_and(|actual| actual == value)
        })
}
pub(crate) fn validate(
    target: &str,
    location: &str,
    instance: &::serde_json::Value,
) -> ::std::result::Result<(), RequestValidationRejection> {
    let validators = VALIDATORS
        .as_ref()
        .map_err(|_| generated_contract_error())?;
    let Some(validator) = validators.get(target) else {
        return Err(generated_contract_error());
    };
    let mut errors: ::std::vec::Vec<InvalidParameter> = ::std::vec::Vec::new();
    for error in validator.iter_errors(instance) {
        let keyword = error.kind().keyword();
        let (code, message) = public_violation(keyword);
        let mut pointer = format!("{location}{}", error.instance_path());
        if let ::jsonschema::error::ValidationErrorKind::Required { property } = error.kind() {
            if let Some(property) = property.as_str() {
                pointer.push('/');
                pointer.push_str(&escape_pointer_token(property));
            }
        }
        let violation = InvalidParameter {
            code: code.to_string(),
            location: pointer,
            message: message.to_string(),
        };
        if !errors.contains(&violation) {
            errors.push(violation);
            if errors.len() == MAX_VALIDATION_ERRORS {
                break;
            }
        }
    }
    errors.sort_by(|left, right| {
        (&left.location, &left.code, &left.message).cmp(&(
            &right.location,
            &right.code,
            &right.message,
        ))
    });
    if errors.is_empty() {
        return Ok(());
    }
    Err(RequestValidationRejection(ProblemDetails {
        r#type: "https://openapi-to-rust.dev/problems/validation".to_string(),
        title: "Request validation failed".to_string(),
        status: 422,
        code: "request_validation_failed".to_string(),
        errors,
    }))
}
pub(crate) fn malformed_request() -> RequestValidationRejection {
    public_problem(
        400,
        "https://openapi-to-rust.dev/problems/malformed-request",
        "Malformed request",
        "malformed_request",
    )
}
pub(crate) fn malformed_parameter(location: &str) -> RequestValidationRejection {
    parameter_problem(
        400,
        "https://openapi-to-rust.dev/problems/malformed-parameter",
        "Malformed request parameter",
        "malformed_parameter",
        "malformed",
        location,
        "is malformed",
    )
}
pub(crate) fn missing_parameter(location: &str) -> RequestValidationRejection {
    parameter_problem(
        422,
        "https://openapi-to-rust.dev/problems/validation",
        "Request validation failed",
        "request_validation_failed",
        "required",
        location,
        "is required",
    )
}
fn schema_parameter_problem(
    location: &str,
    code: &str,
    message: &str,
) -> RequestValidationRejection {
    parameter_problem(
        422,
        "https://openapi-to-rust.dev/problems/validation",
        "Request validation failed",
        "request_validation_failed",
        code,
        location,
        message,
    )
}
fn parameter_problem(
    status: u16,
    problem_type: &str,
    title: &str,
    code: &str,
    error_code: &str,
    location: &str,
    message: &str,
) -> RequestValidationRejection {
    RequestValidationRejection(ProblemDetails {
        r#type: problem_type.to_string(),
        title: title.to_string(),
        status,
        code: code.to_string(),
        errors: vec![InvalidParameter {
            code: error_code.to_string(),
            location: location.to_string(),
            message: message.to_string(),
        }],
    })
}
pub(crate) fn request_body_too_large() -> RequestValidationRejection {
    public_problem(
        413,
        "https://openapi-to-rust.dev/problems/request-body-too-large",
        "Request body too large",
        "request_body_too_large",
    )
}
pub(crate) fn unsupported_media_type() -> RequestValidationRejection {
    public_problem(
        415,
        "https://openapi-to-rust.dev/problems/unsupported-media-type",
        "Unsupported media type",
        "unsupported_media_type",
    )
}
pub(crate) fn generated_contract_error() -> RequestValidationRejection {
    public_problem(
        500,
        "https://openapi-to-rust.dev/problems/generated-contract-error",
        "Internal server error",
        "generated_contract_error",
    )
}
fn public_problem(
    status: u16,
    problem_type: &str,
    title: &str,
    code: &str,
) -> RequestValidationRejection {
    RequestValidationRejection(ProblemDetails {
        r#type: problem_type.to_string(),
        title: title.to_string(),
        status,
        code: code.to_string(),
        errors: Vec::new(),
    })
}
fn public_violation(keyword: &str) -> (&'static str, &'static str) {
    match keyword {
        "required" => ("required", "is required"),
        "type" => ("type", "has an invalid type"),
        "enum" => ("enum", "has an unsupported value"),
        "const" => ("const", "has an unsupported value"),
        "format" => ("format", "has an invalid format"),
        "pattern" => ("pattern", "does not match the required format"),
        "minLength" => ("min_length", "does not meet the length constraint"),
        "maxLength" => ("max_length", "does not meet the length constraint"),
        "minimum" => ("minimum", "is outside the allowed range"),
        "maximum" => ("maximum", "is outside the allowed range"),
        "exclusiveMinimum" => ("exclusive_minimum", "is outside the allowed range"),
        "exclusiveMaximum" => ("exclusive_maximum", "is outside the allowed range"),
        "multipleOf" => ("multiple_of", "is outside the allowed range"),
        "minItems" => ("min_items", "does not meet the item-count constraint"),
        "maxItems" => ("max_items", "does not meet the item-count constraint"),
        "uniqueItems" => ("unique_items", "contains duplicate items"),
        "minProperties" => (
            "min_properties",
            "does not meet the property-count constraint",
        ),
        "maxProperties" => (
            "max_properties",
            "does not meet the property-count constraint",
        ),
        "additionalProperties" => ("additional_properties", "contains unsupported properties"),
        "unevaluatedProperties" => ("unevaluated_properties", "contains unsupported properties"),
        "anyOf" => ("any_of", "does not match the required shape"),
        "oneOf" => ("one_of", "does not match the required shape"),
        "not" => ("not", "does not match the required shape"),
        _ => ("invalid_value", "is invalid"),
    }
}
fn escape_pointer_token(value: &str) -> String {
    value.replace('~', "~0").replace('/', "~1")
}
