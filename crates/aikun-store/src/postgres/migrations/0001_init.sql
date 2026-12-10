-- 0001_init:初始表结构。改动已有表请追加新的迁移文件,不要改本文件
-- (库内记录着每个迁移的校验和,改了会拒绝启动)。
--
-- 约定:
-- * 金额一律 bigint 微元(列名以 _micro 结尾;1 元 = 1e6 微元);
-- * 时间一律 timestamptz,值全部由应用时钟写入,SQL 里不用 now();
-- * 布尔 boolean;i32 计数 integer,i64 计数 bigint;JSON 一律 jsonb;
-- * 记账热路径表(request_logs / usage_daily / api_key_usage_daily /
--   channel_affinity / billing_transactions / redemption_codes.used_by)
--   不设外键:行可以指向已删除的对象,读侧按"悬空即不存在"处理。
--   渠道侧表设外键 + ON DELETE CASCADE,删渠道时由数据库级联清理;
-- * UNIQUE 约束名是契约的一部分(调用方按名字识别"重复"错误)。

-- 用户。username 唯一(unique_user_username)。
CREATE TABLE users (
    id            text        PRIMARY KEY,
    username      text        NOT NULL CONSTRAINT unique_user_username UNIQUE,
    password_hash text        NOT NULL,
    display_name  text        NOT NULL DEFAULT '',
    role          text        NOT NULL DEFAULT 'user',
    is_active     boolean     NOT NULL DEFAULT true,
    token_version integer     NOT NULL DEFAULT 0,
    balance_micro bigint      NOT NULL DEFAULT 0,
    created_at    timestamptz NOT NULL,
    updated_at    timestamptz NOT NULL
);

-- 用户的 API key。key = 明文的 sha256 十六进制;明文只在创建时返回一次。
CREATE TABLE api_keys (
    id                 text        PRIMARY KEY,
    user_id            text        NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    key                text        NOT NULL CONSTRAINT unique_api_key_key UNIQUE,
    key_suffix         text        NOT NULL DEFAULT '',
    name               text        NOT NULL DEFAULT '',
    is_active          boolean     NOT NULL DEFAULT true,
    last_used_at       timestamptz,
    expires_at         timestamptz,
    models             jsonb       NOT NULL DEFAULT '[]',
    rate_limit_rpm     bigint      NOT NULL DEFAULT 0,
    quota_daily_tokens bigint      NOT NULL DEFAULT 0,
    max_concurrent     bigint      NOT NULL DEFAULT 0,
    created_at         timestamptz NOT NULL
);

CREATE INDEX idx_api_keys_user ON api_keys (user_id);

-- 渠道。api_key 是 enc:v1: 密文(字节原样保存);key_hash 是明文 key 的
-- sha256,供跨批次重复检测——密文带随机 nonce,无法直接比对。
-- provider_type 保留:openapi.yaml 冻结契约的必填字段。
CREATE TABLE providers (
    id                   text           PRIMARY KEY,
    name                 text           NOT NULL,
    provider_type        text           NOT NULL DEFAULT 'openai',
    channel_kind         text           NOT NULL DEFAULT '',
    openai_base_url      text           NOT NULL,
    anthropic_base_url   text           NOT NULL DEFAULT '',
    api_key              text           NOT NULL DEFAULT '',
    key_hash             text           NOT NULL DEFAULT '',
    models               jsonb          NOT NULL DEFAULT '[]',
    model_mapping        jsonb          NOT NULL DEFAULT '{}',
    protocols            jsonb          NOT NULL DEFAULT '[]',
    default_protocol     text           NOT NULL DEFAULT '',
    priority             integer        NOT NULL DEFAULT 0,
    weight               double precision NOT NULL DEFAULT 1.0,
    is_active            boolean        NOT NULL DEFAULT true,
    health_status        text           NOT NULL DEFAULT 'unknown',
    latency_ms           double precision NOT NULL DEFAULT 0,
    error_rate           double precision NOT NULL DEFAULT 0,
    last_health_check    timestamptz,
    consecutive_failures integer        NOT NULL DEFAULT 0,
    disabled_reason      text           NOT NULL DEFAULT '',
    max_retries          integer        NOT NULL DEFAULT 3,
    timeout_secs         integer        NOT NULL DEFAULT 120,
    proxy_url            text           NOT NULL DEFAULT '',
    note                 text           NOT NULL DEFAULT '',
    website_url          text           NOT NULL DEFAULT '',
    balance_url          text           NOT NULL DEFAULT '',
    created_at           timestamptz    NOT NULL,
    updated_at           timestamptz    NOT NULL
);

CREATE INDEX idx_providers_key_hash ON providers (key_hash);
CREATE INDEX idx_providers_health   ON providers (health_status);

-- 请求日志(高频追加)。request_id 是网关入口生成的追踪号,一次请求的
-- 多渠道重试链按它拼出;迁移进来的旧行与少数无管线写路径为空。
CREATE TABLE request_logs (
    id                bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    request_id        text,
    user_id           text,
    api_key_id        text,
    provider_id       text,
    model             text        NOT NULL,
    request_type      text        NOT NULL DEFAULT 'chat',
    prompt_tokens     integer     NOT NULL DEFAULT 0,
    completion_tokens integer     NOT NULL DEFAULT 0,
    total_tokens      integer     NOT NULL DEFAULT 0,
    cached_tokens     integer     NOT NULL DEFAULT 0,
    latency_ms        integer     NOT NULL DEFAULT 0,
    status_code       integer     NOT NULL DEFAULT 0,
    success           boolean     NOT NULL DEFAULT true,
    error_message     text,
    cost_micro        bigint      NOT NULL DEFAULT 0,
    created_at        timestamptz NOT NULL
);

CREATE INDEX idx_request_logs_user       ON request_logs (user_id, created_at);
CREATE INDEX idx_request_logs_provider   ON request_logs (provider_id, created_at);
CREATE INDEX idx_request_logs_created    ON request_logs (created_at);
CREATE INDEX idx_request_logs_key_created ON request_logs (api_key_id, created_at);

-- 记账幂等哨兵:request_id 已入账即占位,用量行只落一次。
CREATE TABLE request_ledger_dedup (
    request_id text        PRIMARY KEY,
    created_at timestamptz NOT NULL
);

-- 模型价格(每 1M tokens 的价格,元;cached_price 为空 = 按输入价计)。
-- id 是 ULID,不是模型名;模型名靠 unique_model_price_model 唯一。
CREATE TABLE model_prices (
    id               text           PRIMARY KEY,
    model            text           NOT NULL CONSTRAINT unique_model_price_model UNIQUE,
    prompt_price     double precision NOT NULL DEFAULT 0,
    completion_price double precision NOT NULL DEFAULT 0,
    cached_price     double precision,
    created_at       timestamptz    NOT NULL,
    updated_at       timestamptz    NOT NULL
);

-- 按 key 按天计数(明细 request_logs 是唯一真相,可重建)。
CREATE TABLE api_key_usage_daily (
    api_key_id   text    NOT NULL,
    day          date    NOT NULL,
    tokens_spent bigint  NOT NULL DEFAULT 0,
    PRIMARY KEY (api_key_id, day)
);

CREATE INDEX idx_api_key_usage_daily_day ON api_key_usage_daily (day);

-- 按用户按天汇总(日志清理前聚合,余额对账的永久依据)。
CREATE TABLE usage_daily (
    user_id    text        NOT NULL,
    day        date        NOT NULL,
    requests   bigint      NOT NULL DEFAULT 0,
    tokens     bigint      NOT NULL DEFAULT 0,
    cost_micro bigint      NOT NULL DEFAULT 0,
    PRIMARY KEY (user_id, day)
);

CREATE INDEX idx_usage_daily_user_day ON usage_daily (user_id, day);
CREATE INDEX idx_usage_daily_day      ON usage_daily (day);

-- 渠道亲和:api_key_id + model → provider_id。渠道删除后残留行选路时
-- 自然失效,所以不设外键。
CREATE TABLE channel_affinity (
    api_key_id text        NOT NULL,
    model      text        NOT NULL,
    provider_id text       NOT NULL,
    updated_at timestamptz NOT NULL,
    PRIMARY KEY (api_key_id, model)
);

-- 代理池(渠道出网代理目录:socks5 / http;渠道的 proxy_url 引用其 URL)。
CREATE TABLE proxies (
    id         text        PRIMARY KEY,
    name       text        NOT NULL,
    url        text        NOT NULL,
    note       text        NOT NULL DEFAULT '',
    created_at timestamptz NOT NULL
);

-- 反代应用任务记录:每渠道每任务一行,覆盖式快照(签到 / 领取面板数据源)。
CREATE TABLE proxy_tasks (
    provider_id text        NOT NULL REFERENCES providers (id) ON DELETE CASCADE,
    task_type   text        NOT NULL,
    last_run_at timestamptz NOT NULL,
    source      text        NOT NULL,
    claimed     jsonb       NOT NULL DEFAULT '[]',
    skipped     jsonb       NOT NULL DEFAULT '[]',
    problems    jsonb       NOT NULL DEFAULT '[]',
    PRIMARY KEY (provider_id, task_type)
);

CREATE INDEX idx_proxy_tasks_type ON proxy_tasks (task_type);

-- 管理员调账与充值流水。
CREATE TABLE billing_transactions (
    id                  text        PRIMARY KEY,
    user_id             text        NOT NULL,
    amount_micro        bigint      NOT NULL,
    balance_after_micro bigint      NOT NULL,
    kind                text        NOT NULL,
    note                text        NOT NULL DEFAULT '',
    created_at          timestamptz NOT NULL
);

CREATE INDEX idx_billing_transactions_user ON billing_transactions (user_id, created_at);

-- 兑换码:库存 sha256(code) 与掩码后缀;核销的原子性见 billing_store.rs。
CREATE TABLE redemption_codes (
    id          text        PRIMARY KEY,
    code_hash   text        NOT NULL CONSTRAINT unique_redemption_code_hash UNIQUE,
    code_suffix text        NOT NULL DEFAULT '',
    amount_micro bigint     NOT NULL,
    batch       text        NOT NULL DEFAULT '',
    status      text        NOT NULL DEFAULT 'unused',
    used_by     text,
    used_at     timestamptz,
    expires_at  timestamptz,
    note        text        NOT NULL DEFAULT '',
    created_at  timestamptz NOT NULL
);

CREATE INDEX idx_redemption_codes_batch ON redemption_codes (batch);

-- 模型级健康。
CREATE TABLE model_health (
    provider_id text           NOT NULL REFERENCES providers (id) ON DELETE CASCADE,
    model       text           NOT NULL,
    status      text           NOT NULL DEFAULT 'unknown',
    latency_ms  double precision NOT NULL DEFAULT 0,
    error       text           NOT NULL DEFAULT '',
    checked_at  timestamptz,
    PRIMARY KEY (provider_id, model)
);

-- 运行参数(各渠道的活动计划等;value 是自由结构的 JSON)。
CREATE TABLE settings (
    key        text        PRIMARY KEY,
    value      jsonb       NOT NULL,
    updated_at timestamptz NOT NULL
);

-- ZCode(国内 BigModel 账号)渠道的 OAuth 与账号快照。
CREATE TABLE zcode_oauth (
    provider_id    text        PRIMARY KEY REFERENCES providers (id) ON DELETE CASCADE,
    business_token text        NOT NULL,
    refreshed_at   timestamptz NOT NULL
);

CREATE TABLE zcode_accounts (
    provider_id text        PRIMARY KEY REFERENCES providers (id) ON DELETE CASCADE,
    info        jsonb       NOT NULL,
    fetched_at  timestamptz NOT NULL
);
