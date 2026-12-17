//! 渠道账号信息的落库与积分解析。
//!
//! 账号概况(账号、额度、活动状态)以前每次打开详情页都实时拉上游,慢且容易
//! 被上游限流。现在拉一次就落库,详情页直接读;`credit_balance` 回写到渠道行,
//! 选路时按它做积分闸门(余额见底继续用会被平台封号,见 channel::selector)。

use serde_json::Value;

use crate::AppState;

/// 各渠道账号信息里「可用积分」的取法;解析不出返回 None(不参与闸门)。
pub fn credits_of(kind: &str, payload: &Value) -> Option<f64> {
    match kind {
        // 个人额度:userQuota.remaining(credits)
        "qoder" => payload
            .pointer("/quota/userQuota/remaining")
            .and_then(Value::as_f64),
        // 计费账号列表:按「本周期剩余额度」求和(上游用字符串给精确值)
        "workbuddy" => {
            let accounts = payload
                .pointer("/quota/Response/Data/Accounts")
                .and_then(Value::as_array)?;
            let mut sum = 0.0;
            let mut any = false;
            for a in accounts {
                let precise = a
                    .get("CycleCapacityRemainPrecise")
                    .or_else(|| a.get("CapacityRemainPrecise"));
                let value = precise
                    .and_then(|v| match v {
                        Value::String(s) => s.trim().parse::<f64>().ok(),
                        other => other.as_f64(),
                    })
                    .or_else(|| a.get("CycleCapacityRemain").and_then(Value::as_f64));
                if let Some(v) = value {
                    sum += v;
                    any = true;
                }
            }
            any.then_some(sum)
        }
        _ => None,
    }
}

/// 把一次账号信息抓取结果落库(含积分回写)。尽力而为,失败只留痕。
pub async fn save(state: &AppState, provider_id: &str, kind: &str, payload: &Value) {
    // 额度快照进进程内容量状态:选路据此估算剩余量,管理端展示。
    crate::channel::capacity::observe_account_info(provider_id, kind, payload);
    let credits = credits_of(kind, payload);
    if let Err(e) = state
        .store
        .channels
        .upsert_account_info(provider_id, payload, credits)
        .await
    {
        tracing::warn!("账号信息落库失败 provider={provider_id}: {e}");
    }
}

/// 上次落库的账号信息(带 fetched_at);没抓过返回 None。
pub async fn saved(state: &AppState, provider_id: &str) -> Option<Value> {
    match state.store.channels.find_account_info(provider_id).await {
        Ok(Some(row)) => {
            let mut v = row.payload;
            if let Some(obj) = v.as_object_mut() {
                obj.insert("fetched_at".into(), Value::String(row.fetched_at));
                if let Some(c) = row.credits {
                    obj.insert("credits".into(), Value::from(c));
                }
            }
            Some(v)
        }
        Ok(None) => None,
        Err(e) => {
            tracing::warn!("账号信息读取失败 provider={provider_id}: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn qoder_credits_come_from_user_quota() {
        let payload = json!({"quota": {"userQuota": {"remaining": 42.5, "total": 500.0}}});
        assert_eq!(credits_of("qoder", &payload), Some(42.5));
        assert_eq!(credits_of("qoder", &json!({})), None);
    }

    #[test]
    fn workbuddy_credits_are_the_sum_of_cycle_remainders() {
        // 上游用字符串给精确值;缺精确值时回退整数列
        let payload = json!({"quota": {"Response": {"Data": {"Accounts": [
            {"CycleCapacityRemainPrecise": "0.68"},
            {"CycleCapacityRemainPrecise": "1.5", "CapacityRemainPrecise": "9"},
            {"CycleCapacityRemain": 3}
        ]}}}});
        assert_eq!(credits_of("workbuddy", &payload), Some(0.68 + 1.5 + 3.0));
        assert_eq!(
            credits_of("workbuddy", &json!({"quota": {"Response": {}}})),
            None
        );
    }

    #[test]
    fn other_channels_have_no_credit_gate() {
        assert_eq!(credits_of("deepseek", &json!({"credits": 1})), None);
        assert_eq!(credits_of("kimi-code", &json!({})), None);
    }
}
