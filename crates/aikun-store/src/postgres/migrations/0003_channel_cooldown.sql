-- 0003_channel_cooldown:渠道限流/额度不足的自动冷却与每渠道冷却时长覆盖。
--
-- cooldown_until / cooldown_kind / cooldown_reason 是运行态:限流或额度不足时
-- 写入,到期后选路自动恢复(不修改 is_active,避免和手动启停混在一起)。
-- rate_limit_cooldown_secs / quota_cooldown_secs 是渠道级配置,0 = 用全局默认。

ALTER TABLE providers
    ADD COLUMN cooldown_until            timestamptz,
    ADD COLUMN cooldown_kind             text     NOT NULL DEFAULT '',
    ADD COLUMN cooldown_reason           text     NOT NULL DEFAULT '',
    ADD COLUMN rate_limit_cooldown_secs  integer  NOT NULL DEFAULT 0,
    ADD COLUMN quota_cooldown_secs       integer  NOT NULL DEFAULT 0;

CREATE INDEX idx_providers_cooldown_until ON providers (cooldown_until)
    WHERE cooldown_until IS NOT NULL;
