-- 0002_account_info:渠道账号信息快照 + 积分余额。
--
-- 背景:账号信息(账号概况、额度、签到/活动状态)此前每次打开详情页都实时拉
-- 上游,既慢又容易把上游打到限流。现在点一次「刷新」落库,详情页直接读库。
--
-- credit_balance:账号信息里解析出的可用积分(workbuddy / qoder 这类订阅渠道)。
-- 选路时低于阈值的渠道直接跳过——余额见底还继续用会被平台判成刷号封禁。
-- NULL = 还没抓过账号信息,不参与闸门(不能因为没数据就把渠道停掉)。

CREATE TABLE provider_account_info (
    provider_id text             PRIMARY KEY REFERENCES providers(id) ON DELETE CASCADE,
    payload     jsonb            NOT NULL,
    -- 解析出的可用积分;解析不出(企业号、上游改版)为 NULL
    credits     double precision,
    fetched_at  timestamptz      NOT NULL
);

ALTER TABLE providers ADD COLUMN credit_balance double precision;
