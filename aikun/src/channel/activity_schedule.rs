//! 管理员保存的活动排程优先于启动配置。轮次使用北京时间，执行前在数据库认领。

use std::{collections::HashMap, future::Future, sync::Arc, time::Duration};

use axum::{Json, http::StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::store::AppStore;
use aikun_store::StoreError;

pub const DEFAULT_HOUR: u32 = 10;
pub const DEFAULT_JITTER: u64 = 300;
const MAX_JITTER: u64 = 3_600;
const DAY: i64 = 86_400;
const UTC_OFFSET: i64 = 8 * 3_600;
const POLL_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct Schedule {
    pub enabled: bool,
    pub hour: u32,
    pub minute: u32,
    pub jitter_secs: u64,
}

impl Schedule {
    pub const DEFAULT: Self = Self {
        enabled: true,
        hour: DEFAULT_HOUR,
        minute: 0,
        jitter_secs: DEFAULT_JITTER,
    };
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct SchedulePatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hour: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minute: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    jitter_secs: Option<u64>,
}

impl SchedulePatch {
    fn normalized(self) -> Self {
        Self {
            hour: self.hour.map(|v| v.min(23)),
            minute: self.minute.map(|v| v.min(59)),
            jitter_secs: self.jitter_secs.map(|v| v.min(MAX_JITTER)),
            ..self
        }
    }

    fn apply(self, defaults: Schedule) -> Schedule {
        Schedule {
            enabled: self.enabled.unwrap_or(defaults.enabled),
            hour: self.hour.unwrap_or(defaults.hour).min(23),
            minute: self.minute.unwrap_or(defaults.minute).min(59),
            jitter_secs: self
                .jitter_secs
                .unwrap_or(defaults.jitter_secs)
                .min(MAX_JITTER),
        }
    }
}

type ApiError = (StatusCode, Json<Value>);

fn api_error(error: StoreError) -> ApiError {
    tracing::warn!("自动活动排程存储不可用: {error}");
    super::problem(
        StatusCode::SERVICE_UNAVAILABLE,
        "activity_schedule_unavailable",
        "暂时无法读取或保存自动签到设置",
    )
}

async fn load(store: &AppStore, key: &str, defaults: Schedule) -> Result<Schedule, StoreError> {
    let patch = match store.channels.get_setting(key).await? {
        Some(value) => serde_json::from_value::<SchedulePatch>(value)
            .map_err(|e| StoreError::Failed(format!("无效排程 {key}: {e}")))?,
        None => SchedulePatch::default(),
    };
    Ok(patch.apply(defaults))
}

pub(crate) async fn get(
    store: &AppStore,
    key: &str,
    defaults: Schedule,
) -> Result<Json<Schedule>, ApiError> {
    load(store, key, defaults)
        .await
        .map(Json)
        .map_err(api_error)
}

pub(crate) async fn save(
    store: &AppStore,
    key: &str,
    patch: SchedulePatch,
    defaults: Schedule,
) -> Result<Json<Schedule>, ApiError> {
    let value = store
        .channels
        .merge_setting(key, &json!(patch.normalized()))
        .await
        .map_err(api_error)?;
    let saved = serde_json::from_value::<SchedulePatch>(value)
        .map_err(|e| api_error(StoreError::Failed(e.to_string())))?;
    Ok(Json(saved.apply(defaults)))
}

/// 每轮的 ID 仍以任务名和秒偏移记录，兼容已有的 WorkBuddy 运行记录。
pub(crate) type Plan = &'static [(&'static str, i64)];

pub(crate) async fn last_runs(store: &AppStore, key: &str, plan: Plan) -> Result<Value, ApiError> {
    let runs = store
        .channels
        .get_setting(key)
        .await
        .map_err(api_error)?
        .unwrap_or_default();
    let mut latest = serde_json::Map::new();
    for &(job, offset) in plan {
        let slot = &runs[format!("{job}@{offset}")];
        let at = slot["at"].as_i64().or_else(|| slot.as_i64());
        let latest_at = latest.get(job).and_then(Value::as_i64);
        latest.insert(job.into(), json!(at.max(latest_at)));
    }
    Ok(Value::Object(latest))
}

pub(crate) fn rand_secs(max: u64) -> u64 {
    use rand::Rng;
    rand::rng().random_range(0..=max)
}

/// 跨午夜的抖动仍归到开始时的北京时间日期。
fn slot_start(schedule: Schedule, offset: i64, now: i64) -> i64 {
    let local_day = (now + UTC_OFFSET).div_euclid(DAY) * DAY - UTC_OFFSET;
    let time = i64::from(schedule.hour) * 3_600 + i64::from(schedule.minute) * 60 + offset;
    let today = local_day + time.rem_euclid(DAY);
    let yesterday = today - DAY;
    if now < today
        && now <= yesterday + schedule.jitter_secs as i64 + POLL_INTERVAL.as_secs() as i64
    {
        yesterday
    } else {
        today
    }
}

pub(crate) fn spawn<F, Fut>(
    store: Arc<AppStore>,
    schedule_key: &'static str,
    runs_key: &'static str,
    defaults: Schedule,
    plan: Plan,
    run: F,
) where
    F: Fn(Arc<AppStore>, &'static str, u64) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let booted_at = chrono::Utc::now().timestamp();
    tokio::spawn(async move {
        let mut previous = None;
        let mut effective_since = booted_at;
        let mut planned = HashMap::new();
        let mut completed = HashMap::new();
        loop {
            let now = chrono::Utc::now().timestamp();
            let schedule = match load(&store, schedule_key, defaults).await {
                Ok(schedule) => schedule,
                Err(error) => {
                    tracing::warn!("无法读取 {schedule_key}，本轮跳过: {error}");
                    tokio::time::sleep(POLL_INTERVAL).await;
                    continue;
                }
            };
            if previous != Some(schedule) {
                if previous.is_some() {
                    effective_since = now;
                }
                planned.clear();
                previous = Some(schedule);
            }
            if schedule.enabled {
                for &(job, offset) in plan {
                    let slot = format!("{job}@{offset}");
                    let start = slot_start(schedule, offset, now);
                    let day = (start + UTC_OFFSET).div_euclid(DAY);
                    let deadline = start + schedule.jitter_secs as i64;
                    if completed.get(&slot) == Some(&day)
                        || now < start
                        || deadline + (POLL_INTERVAL.as_secs() as i64) < effective_since
                    {
                        continue;
                    }
                    let (day_planned, unix_at) = planned
                        .entry(slot.clone())
                        .or_insert_with(|| (day, start + rand_secs(schedule.jitter_secs) as i64));
                    if *day_planned != day {
                        (*day_planned, *unix_at) =
                            (day, start + rand_secs(schedule.jitter_secs) as i64);
                    }
                    if now < *unix_at {
                        continue;
                    }
                    match store
                        .channels
                        .try_start_activity(runs_key, &slot, day, now)
                        .await
                    {
                        Ok(claimed) => {
                            completed.insert(slot, day);
                            if claimed {
                                run(store.clone(), job, schedule.jitter_secs).await;
                            }
                        }
                        Err(error) => tracing::warn!("无法认领 {runs_key}/{slot}: {error}"),
                    }
                }
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bj(value: &str) -> i64 {
        chrono::DateTime::parse_from_rfc3339(value)
            .unwrap()
            .timestamp()
    }

    #[test]
    fn partial_settings_inherit_defaults() {
        let saved: SchedulePatch = serde_json::from_value(json!({"enabled": false})).unwrap();
        assert_eq!(
            saved.apply(Schedule::DEFAULT),
            Schedule {
                enabled: false,
                hour: 10,
                minute: 0,
                jitter_secs: 300,
            }
        );
    }

    #[test]
    fn daily_slots_keep_offsets_and_cross_midnight_jitter() {
        let now = bj("2026-12-23T21:00:00+08:00");
        assert_eq!(
            slot_start(Schedule::DEFAULT, 0, now),
            bj("2026-12-23T10:00:00+08:00")
        );
        assert_eq!(
            slot_start(Schedule::DEFAULT, 43_200, now),
            bj("2026-12-23T22:00:00+08:00")
        );
        let schedule = Schedule {
            hour: 23,
            minute: 59,
            ..Schedule::DEFAULT
        };
        assert_eq!(
            slot_start(schedule, 0, bj("2026-12-24T00:02:00+08:00")),
            bj("2026-12-23T23:59:00+08:00")
        );
        assert_eq!(
            slot_start(schedule, 0, bj("2026-12-24T00:10:00+08:00")),
            bj("2026-12-24T23:59:00+08:00")
        );
    }
}
