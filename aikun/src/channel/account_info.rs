//! 渠道账号信息的落库与积分解析。
//!
//! 账号概况(账号、额度、活动状态)以前每次打开详情页都实时拉上游,慢且容易
//! 被上游限流。现在拉一次就落库,详情页直接读;`credit_balance` 回写到渠道行,
//! 选路时按它做积分闸门(余额见底继续用会被平台封号,见 channel::selector)。

use serde_json::Value;

use crate::AppState;
use crate::models::Provider;

const DEEPSEEK_BALANCE: &str = "https://api.deepseek.com/user/balance";

pub(crate) fn is_official_deepseek(p: &Provider) -> bool {
    reqwest::Url::parse(&p.openai_base_url)
        .is_ok_and(|url| url.scheme() == "https" && url.host_str() == Some("api.deepseek.com"))
}

pub(crate) async fn refresh_balance(state: &AppState, p: &Provider) -> bool {
    let _refresh = state.account_refresh.lock(&p.id).await;
    if crate::channel::oauth::TokenManager::shared().is_managed(p) {
        return false;
    }
    let url = match p.balance_url.trim() {
        "" if is_official_deepseek(p) => DEEPSEEK_BALANCE,
        url => url,
    };
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return false;
    }
    let key = crate::crypto::decrypt_or_plain(&state.store.cipher, &p.api_key);
    if key.trim().is_empty() {
        return false;
    }
    let client = super::transport::cached_client(
        &state.clients,
        &p.proxy_url,
        "balance",
        15,
        state.config.connect_timeout_secs,
    );
    let Ok(mut response) = client.get(url).bearer_auth(key).send().await else {
        return false;
    };
    if !response.status().is_success() {
        return false;
    }
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if body.len() + chunk.len() <= 65_536 => body.extend_from_slice(&chunk),
            Ok(None) => break,
            _ => return false,
        }
    }
    let Ok(payload) = serde_json::from_slice(&body) else {
        return false;
    };
    let Some(quota) = balance_snapshot(&payload) else {
        return false;
    };
    let Ok(Some(current)) = state.store.channels.get_provider(&p.id).await else {
        return false;
    };
    if current.api_key != p.api_key
        || current.balance_url != p.balance_url
        || current.openai_base_url != p.openai_base_url
        || current.channel_kind != p.channel_kind
        || current.proxy_url != p.proxy_url
    {
        return false;
    }
    save(state, &p.id, "api-balance", &quota).await
}

fn balance_snapshot(payload: &Value) -> Option<Value> {
    let number = |v: &Value| {
        v.as_f64()
            .or_else(|| v.as_str()?.trim().parse().ok())
            .filter(|n| n.is_finite())
    };
    if let Some(infos) = payload["balance_infos"].as_array() {
        let (currency, remaining) = infos
            .iter()
            .filter_map(|item| {
                let currency = item["currency"].as_str()?;
                matches!(currency, "CNY" | "USD")
                    .then_some((currency, number(&item["total_balance"])?))
            })
            .max_by_key(|(currency, remaining)| (*remaining > 0.0, *currency == "CNY"))?;
        return Some(serde_json::json!({
            "remaining": remaining,
            "unit": currency,
            "exhausted": payload["is_available"] == false || remaining <= 0.0,
        }));
    }
    let object = payload
        .get("data")
        .filter(|v| v.is_object())
        .unwrap_or(payload);
    let remaining = number(&object["remaining"]).or_else(|| number(&object["balance"]))?;
    let unit = object
        .get("unit")
        .or_else(|| object.get("currency"))
        .and_then(Value::as_str)
        .filter(|s| s.chars().count() <= 16)
        .unwrap_or("额度");
    Some(serde_json::json!({
        "remaining": remaining,
        "total": number(&object["total"]).filter(|n| *n > 0.0),
        "unit": unit,
        "reset_at": object["reset_at"],
    }))
}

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
pub async fn save(state: &AppState, provider_id: &str, kind: &str, payload: &Value) -> bool {
    let credits = credits_of(kind, payload);
    if let Err(e) = state
        .store
        .channels
        .upsert_account_info(provider_id, payload, credits)
        .await
    {
        tracing::warn!("账号信息落库失败 provider={provider_id}: {e}");
        return false;
    }
    crate::channel::capacity::observe_account_info(provider_id, kind, payload);
    true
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
