-- 0004_provider_budgets:每渠道 Token 预算(用于没有上游额度接口的渠道估算剩余量)。
--
-- 0 = 不限制。日预算按 UTC 零点重置,月预算按 UTC 月初重置;用量从
-- request_logs 按 provider_id 聚合(后台定时刷新),选路时据此提前切换渠道。

ALTER TABLE providers
    ADD COLUMN daily_token_budget   bigint NOT NULL DEFAULT 0,
    ADD COLUMN monthly_token_budget bigint NOT NULL DEFAULT 0;
