//! ZCode 每日自动领取(签到)调度器。
//!
//! 官方免费/体验额度每日发放但不自动到账(见 zcode 渠道文档):本调度器
//! 每天在北京时间 `zcode_claim_hour` 点 10 分(默认 7:工作日早 7 点领取,
//! 错开整点发放竞态)对全部活跃 zcode 渠道串行跑一遍领取序列(渠道间 2s
//! 间隔,降低上游风控/限流压力——Zcode2Api 对 mass claim 的警告),结果
//! 写 proxy_task 快照(source=auto),领取面板与管理日志可见。周末额度
//! 口径(2026-12):周五 23:00–周一 09:00 的 GLM-5.4 为 1 亿;GLM-5.3-Flash
//! 活动已结束。领取仍吃官方 preview/touch 投放,幂等(1003=已领取)。
//! `AIKUN_ZCODE_AUTO_CLAIM=false` 可整体关闭。
//!
//! 只跑 `channel_kind = zcode`(JWT 订阅形态):zai-plan / bigmodel-plan
//! 是 API Key 形态,无领取序列可言。

use std::sync::Arc;

use crate::store::AppStore;
use aikun_openapi::openapi::server::errors::AdminZcodeClaimQuotaResponse;

/// 调度器启动入口(main.rs 装配后调用;内部 spawn,不阻塞)。
pub fn spawn_auto_claim(
    store: Arc<AppStore>,
    admin: aikun_admin::AdminService,
    config: &crate::config::AppConfig,
) {
    if !config.zcode_auto_claim {
        tracing::info!("zcode 每日自动领取已关闭(AIKUN_ZCODE_AUTO_CLAIM=false)");
        return;
    }
    let hour = config.zcode_claim_hour;
    tokio::spawn(async move {
        loop {
            let now = chrono::Utc::now().timestamp();
            let wait = secs_until_next_run(hour, 10, now);
            tracing::info!(
                "zcode 自动领取:下次执行于北京时间 {hour}:10(约 {} 小时后)",
                wait / 3600
            );
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            run_once(&store, &admin).await;
        }
    });
}

/// 一轮领取:活跃 zcode 渠道逐个来,渠道间 2s。
async fn run_once(store: &Arc<AppStore>, admin: &aikun_admin::AdminService) {
    let providers = match store.channels.active_channels().await {
        Ok(v) => v,
        Err(e) => {
            tracing::error!("zcode 自动领取:读渠道失败: {e}");
            return;
        }
    };
    // 领取闲时额度只有国内账号有(用户口径 2026-11-19):note 前缀 [国内]
    // 是登录/批量建渠道时写入的归组标记(账号信息回填保留)。
    let targets: Vec<String> = providers
        .into_iter()
        .filter(|p| {
            p.channel_kind.trim() == aikun_channels::adapters::zcode::KIND
                && p.note.trim().starts_with("[国内]")
        })
        .map(|p| p.id)
        .collect();
    if targets.is_empty() {
        tracing::info!("zcode 自动领取:无活跃 zcode 渠道,跳过");
        return;
    }
    tracing::info!("zcode 自动领取开始:{} 个渠道", targets.len());
    for (i, id) in targets.iter().enumerate() {
        if i > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        match admin
            .providers
            .admin_zcode_claim_quota_sourced(id.clone(), "auto")
            .await
        {
            AdminZcodeClaimQuotaResponse::Ok(r) if r.problems.is_empty() => {
                tracing::info!(
                    "zcode 自动领取({id}):claimed={:?} skipped={:?}",
                    r.claimed,
                    r.skipped
                );
            }
            AdminZcodeClaimQuotaResponse::Ok(r) => {
                tracing::warn!(
                    "zcode 自动领取({id})有问题:claimed={:?} skipped={:?} problems={:?}",
                    r.claimed,
                    r.skipped,
                    r.problems
                );
            }
            _other => {
                tracing::warn!("zcode 自动领取({id})未执行(渠道可能已删除或非 zcode)");
            }
        }
    }
}

/// 距下一次北京时间 `hour:minute` 的秒数(含头不含尾语义:恰好在目标
/// 时刻时顺延到明天)。北京 = UTC+8 无夏令时。
///
/// 目标时刻先对一天取模再比:早于北京 8 点的目标换算成 UTC 是负数,
/// 不归一化的话进程在 UTC 23:10 之后算下一次(正是准点 07:10 跑完一轮
/// 的时刻)会下溢成 u64 最大值,自动领取从此不再触发、直到进程重启。
fn secs_until_next_run(hour: u32, minute: u32, now_unix: i64) -> u64 {
    let target = (i64::from(hour) * 3600 + i64::from(minute) * 60 - 8 * 3600).rem_euclid(86_400);
    let now = now_unix.rem_euclid(86_400);
    let delta = target - now;
    if delta <= 0 {
        (delta + 86_400) as u64
    } else {
        delta as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 北京 09:10 = UTC 01:10;构造已知锚点验证
    #[test]
    fn next_run_math() {
        // 北京 08:00(unix 对齐锚)= UTC 00:00 → 距 09:10 应为 1h10m
        let utc_midnight: i64 = 20_000 * 86_400;
        assert_eq!(secs_until_next_run(9, 10, utc_midnight), 3600 + 600);
        // 恰在北京 09:10(delta=0)→ 顺延一天
        let at_target = utc_midnight + 3600 + 600;
        assert_eq!(secs_until_next_run(9, 10, at_target), 86_400);
        // 北京 23:00(UTC 15:00)→ 跨零点到次日 09:10 = 10h10m
        let late = utc_midnight + 15 * 3600;
        assert_eq!(secs_until_next_run(9, 10, late), 10 * 3600 + 600);
    }

    /// 默认的 7:10 早于北京 8 点,换算成 UTC 是负数(-3000s):必须按一天
    /// 取模后再比。回归锚:准点 07:10 跑完一轮是 UTC 23:10:06,旧算术在这里
    /// 下溢成 u64 最大值,下一轮永远不来。
    #[test]
    fn next_run_for_a_morning_hour_never_underflows() {
        let utc_midnight: i64 = 20_000 * 86_400;
        // 北京 08:00 = UTC 00:00 → 次日 07:10 是 23h10m 之后
        assert_eq!(secs_until_next_run(7, 10, utc_midnight), 23 * 3600 + 600);
        // 北京 03:00 = UTC 19:00 → 4h10m
        assert_eq!(
            secs_until_next_run(7, 10, utc_midnight + 19 * 3600),
            4 * 3600 + 600
        );
        // 准点跑完一轮(UTC 23:10:06 = 北京 07:10:06)→ 次日 07:10,差 6s
        assert_eq!(
            secs_until_next_run(7, 10, utc_midnight + 23 * 3600 + 606),
            86_400 - 6
        );
        // 之后的每一秒都在 24h 以内
        for s in [86_395, 86_400 - 1] {
            let wait = secs_until_next_run(7, 10, utc_midnight + s);
            assert!(wait > 0 && wait <= 86_400, "utc_secs_of_day={s}: {wait}");
        }
        // 恰在北京 07:10 → 顺延一天
        assert_eq!(
            secs_until_next_run(7, 10, utc_midnight + 23 * 3600 + 600),
            86_400
        );
    }
}
