//! 价格策略：时段倍率与简单条件表达式。
//!
//! 策略存 `settings` 表 `billing:price_policy`，不改 model_prices 表结构。
//! 表达式支持：`offpeak`、`hour>=N` / `hour<N` / `hour==N`、`&&` / `||`。
//! 匹配到的规则倍率与全局闲时倍率取最小值后应用到基础价格。

use chrono::{Datelike, Timelike, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PricePolicy {
    /// 北京时间闲时（23:00–次日 09:00 或周末）全局倍率。None = 不启用。
    #[serde(default)]
    pub off_peak_multiplier: Option<f64>,
    /// 按模型前缀 + 表达式的额外规则。
    #[serde(default)]
    pub rules: Vec<PriceRuleExpr>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PriceRuleExpr {
    /// 模型前缀（空 = 匹配全部）。
    #[serde(default)]
    pub model_prefix: String,
    /// 条件表达式。空 = 始终匹配。
    #[serde(default)]
    pub expression: String,
    /// 倍率（0.0–10.0）。
    pub multiplier: f64,
}


use std::sync::{OnceLock, RwLock};

static POLICY: OnceLock<RwLock<PricePolicy>> = OnceLock::new();

fn policy_store() -> &'static RwLock<PricePolicy> {
    POLICY.get_or_init(|| RwLock::new(PricePolicy::default()))
}

/// 读取当前策略（进程内缓存）。
pub fn load_cached() -> PricePolicy {
    policy_store()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// 更新策略缓存（API 写入后调用）。
pub fn set_cached(p: PricePolicy) {
    *policy_store().write().unwrap_or_else(|e| e.into_inner()) = p;
}

/// 北京时间是否处于闲时窗口。
pub fn is_beijing_offpeak(now: chrono::DateTime<Utc>) -> bool {
    let bj = now + chrono::Duration::hours(8);
    let day = bj.weekday().num_days_from_sunday(); // 0=周日
    let h = bj.hour();
    day == 0 || day == 6 || h >= 23 || h < 9
}

/// 求值简单表达式。不支持括号嵌套，按 `||` 再 `&&` 分割。
pub fn eval_expr(expr: &str, now: chrono::DateTime<Utc>) -> bool {
    let expr = expr.trim();
    if expr.is_empty() {
        return true;
    }
    if expr.eq_ignore_ascii_case("offpeak") {
        return is_beijing_offpeak(now);
    }
    // OR 优先分割
    if expr.contains("||") {
        return expr.split("||").any(|p| eval_expr(p, now));
    }
    if expr.contains("&&") {
        return expr.split("&&").all(|p| eval_expr(p, now));
    }
    eval_atom(expr, now)
}

fn eval_atom(atom: &str, now: chrono::DateTime<Utc>) -> bool {
    let a = atom.trim();
    if a.eq_ignore_ascii_case("offpeak") {
        return is_beijing_offpeak(now);
    }
    let bj = now + chrono::Duration::hours(8);
    let h = bj.hour() as i32;
    if let Some(rest) = a.strip_prefix("hour>=") {
        return h >= rest.trim().parse().unwrap_or(i32::MAX);
    }
    if let Some(rest) = a.strip_prefix("hour>") {
        return h > rest.trim().parse().unwrap_or(i32::MAX);
    }
    if let Some(rest) = a.strip_prefix("hour<=") {
        return h <= rest.trim().parse().unwrap_or(i32::MIN);
    }
    if let Some(rest) = a.strip_prefix("hour<") {
        return h < rest.trim().parse().unwrap_or(i32::MIN);
    }
    if let Some(rest) = a.strip_prefix("hour==") {
        return h == rest.trim().parse().unwrap_or(i32::MIN);
    }
    false
}

/// 计算最终倍率：全局闲时倍率与匹配规则倍率取最小。
pub fn effective_multiplier(policy: &PricePolicy, model: &str, now: chrono::DateTime<Utc>) -> f64 {
    let mut m = 1.0_f64;
    if is_beijing_offpeak(now) {
        if let Some(om) = policy.off_peak_multiplier {
            if om.is_finite() && om > 0.0 && om <= 10.0 {
                m = m.min(om);
            }
        }
    }
    for rule in &policy.rules {
        if rule.multiplier.is_finite()
            && rule.multiplier > 0.0
            && rule.multiplier <= 10.0
            && (rule.model_prefix.is_empty() || model.starts_with(&rule.model_prefix))
            && eval_expr(&rule.expression, now)
        {
            m = m.min(rule.multiplier);
        }
    }
    m
}

/// 把倍率应用到价格三元组。
pub fn apply_multiplier(prices: (f64, f64, Option<f64>), m: f64) -> (f64, f64, Option<f64>) {
    if (m - 1.0).abs() < f64::EPSILON {
        return prices;
    }
    (
        prices.0 * m,
        prices.1 * m,
        prices.2.map(|c| c * m),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn offpeak_window() {
        // 北京时间 02:00 = UTC 18:00 前一天
        let t = Utc.with_ymd_and_hms(2026, 12, 24, 18, 0, 0).unwrap();
        assert!(is_beijing_offpeak(t));
        // 北京时间 14:00 = UTC 06:00
        let t2 = Utc.with_ymd_and_hms(2026, 12, 24, 6, 0, 0).unwrap();
        assert!(!is_beijing_offpeak(t2));
    }

    #[test]
    fn expr_hour_and_or() {
        let t = Utc.with_ymd_and_hms(2026, 12, 24, 6, 0, 0).unwrap(); // BJ 14:00
        assert!(eval_expr("hour>=14", t));
        assert!(!eval_expr("hour<9", t));
        assert!(eval_expr("hour>=14||hour<9", t));
        assert!(!eval_expr("hour>=20&&offpeak", t));
    }

    #[test]
    fn multiplier_picks_min() {
        let p = PricePolicy {
            off_peak_multiplier: Some(0.8),
            rules: vec![PriceRuleExpr {
                model_prefix: "claude-".into(),
                expression: "offpeak".into(),
                multiplier: 0.6,
            }],
        };
        let t = Utc.with_ymd_and_hms(2026, 12, 24, 18, 0, 0).unwrap(); // offpeak
        assert!((effective_multiplier(&p, "claude-sonnet", t) - 0.6).abs() < 1e-9);
        assert!((effective_multiplier(&p, "gpt-4", t) - 0.8).abs() < 1e-9);
    }
}
