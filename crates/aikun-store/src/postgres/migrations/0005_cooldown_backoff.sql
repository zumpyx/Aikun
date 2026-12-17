-- 0005_cooldown_backoff:限流/额度冷却的连续失败计数(指数退避)。
--
-- 每次「失败驱动」的冷却(429 / 额度不足 / 排队)计数 +1;第 6 次起等待
-- 时长逐次翻倍,仍由 MAX_COOLDOWN_SECS(24 小时)封顶。成功请求、手动启用、
-- 解除冷却、重置状态会清零;冷却到期自动恢复时不计数、也不清零,这样
-- 客户端持续重试时能逐步拉长等待。

ALTER TABLE providers
    ADD COLUMN cooldown_failures integer NOT NULL DEFAULT 0;
