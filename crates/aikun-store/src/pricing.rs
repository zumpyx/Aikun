//! 价格表:默认价格快照 + 内存匹配(迁自二进制 `aikun/src/billing/mod.rs`
//! 的播种部分,plan 步骤 8;计费折算 `compute_cost` 在二进制 billing)。
//!
//! 匹配规则与 SQLite 侧 `billing::find_price` 逐值一致:精确命中优先;
//! 否则取以 `*` 结尾的通配条目中最长前缀;单独的 `*` 是兜底条目。
//!
//! 阶段 S:播种入口在 Surreal 侧(`surreal/billing_store.rs` 的
//! `seed_default_prices_if_empty`),快照与汇率折算统一收口到本文件的
//! [`default_price_rules`],消除双处定义(原 TODO 已结)。

use crate::PriceRule;

/// 内置默认价格快照(src/default_prices.json):源自 LiteLLM 的
/// model_prices_and_context_window.json(官方刊例价),筛选主流 chat
/// 模型,单位为 USD / 1M tokens。属售价基准,非渠道成本价。
const DEFAULT_PRICES_JSON: &str = include_str!("default_prices.json");

/// 快照换算汇率(USD → CNY)。价格表以元计费,seed 时一次性折算;
/// 汇率漂移不会回溯,管理员可在价格表页面手工改价。
const USD_TO_CNY_RATE: f64 = 7.2;

/// 兜底价(元/1M tokens):LiteLLM 快照未收录的模型按此计费,
/// 以 * 通配条目入库,优先级最低,可在「计费」页修改或删除
/// (删除后无匹配模型回到按 0 元记账)。
const FALLBACK_PRICE: (f64, f64) = (3.0, 7.0);

/// 内置默认价格条目(快照折算 + `*` 兜底条目;cached 为 None = 按
/// 输入价计)。播种入口只在**价格表为空**时消费(不覆盖手工数据)。
/// 快照解析失败(构建期问题)返回空集并留痕。
pub fn default_price_rules() -> Vec<PriceRule> {
    let mut rules: Vec<PriceRule> = match serde_json::from_str::<
        std::collections::BTreeMap<String, (f64, f64, Option<f64>)>,
    >(DEFAULT_PRICES_JSON)
    {
        Ok(map) => map
            .into_iter()
            .map(|(model, (p, c, k))| PriceRule {
                model,
                // 保留 4 位小数:低价模型折算后仍有有效精度
                prompt_price: (p * USD_TO_CNY_RATE * 1e4).round() / 1e4,
                completion_price: (c * USD_TO_CNY_RATE * 1e4).round() / 1e4,
                // 缓存读价可空:快照缺省(null)存 NONE,按输入价计费
                cached_price: k.map(|v| (v * USD_TO_CNY_RATE * 1e4).round() / 1e4),
            })
            .collect(),
        Err(e) => {
            // 快照文件随二进制编译内嵌,解析失败是构建期问题,不该在运行期发生
            tracing::error!("default_price_rules: embedded price snapshot is invalid: {e}");
            return Vec::new();
        }
    };
    // 兜底价直接以元入库(不经汇率换算);cached 为 None,缓存按输入价计
    rules.push(PriceRule {
        model: "*".to_string(),
        prompt_price: FALLBACK_PRICE.0,
        completion_price: FALLBACK_PRICE.1,
        cached_price: None,
    });
    rules
}

/// 在内存价格表里查模型价格,返回 (prompt, completion, cached)
/// (每 1M tokens)。cached 为 None 时缓存 token 按 prompt 价计。
/// 口径与 SQLite 侧 `billing::find_price` 一致(有逐值对照测试)。
///
/// 忽略大小写:每一档先按原样比,比不上再忽略大小写比一次——价格表条目
/// 与渠道清单写法不同(管理员配 `minimax-*`,渠道清单是 `MiniMax-M3`)时
/// 不会掉到 `*` 兜底价上。档位:精确 → 最长通配前缀 → 裸 `*` 兜底。
pub fn find_in_rules(rules: &[PriceRule], model: &str) -> Option<(f64, f64, Option<f64>)> {
    let price_of = |r: &PriceRule| (r.prompt_price, r.completion_price, r.cached_price);
    // 精确命中优先
    if let Some(r) = rules.iter().find(|r| r.model == model) {
        return Some(price_of(r));
    }
    if let Some(r) = rules.iter().find(|r| eq_ignore_case(&r.model, model)) {
        return Some(price_of(r));
    }
    // 通配:取最长前缀(最具体)的 * 条目。空前缀(条目为 *)是兜底价,
    // 匹配一切但优先级最低(长度 0)——排在所有具名前缀(含忽略大小写
    // 匹配)之后,否则它会抢先于大小写不同的具名条目。
    for ignore_case in [false, true] {
        if let Some((len, r)) = longest_wildcard(rules, model, ignore_case)
            && len > 0
        {
            return Some(price_of(r));
        }
    }
    longest_wildcard(rules, model, false).map(|(_, r)| price_of(r))
}

/// 价格条目(精确名,或末尾带 `*` 的通配)是否命中某个模型名,忽略大小写。
/// [`find_in_rules`] 与管理面「在售价目」过滤共用这一口径。
pub fn rule_covers_model(rule_model: &str, model: &str) -> bool {
    match wildcard_prefix(rule_model) {
        Some(prefix) => prefix.is_empty() || starts_with_ignore_case(model, prefix),
        None => eq_ignore_case(rule_model, model),
    }
}

/// 通配条目去掉末尾全部 `*` 后的前缀;非通配条目返回 None。
fn wildcard_prefix(rule_model: &str) -> Option<&str> {
    rule_model
        .ends_with('*')
        .then(|| rule_model.trim_end_matches('*'))
}

/// 最长(最具体)通配前缀命中的条目,连同前缀长度;裸 `*` 长度记 0。
/// 同样长度的前缀原样命中优先于忽略大小写命中。
fn longest_wildcard<'a>(
    rules: &'a [PriceRule],
    model: &str,
    ignore_case: bool,
) -> Option<(usize, &'a PriceRule)> {
    rules
        .iter()
        .filter_map(|r| {
            let prefix = wildcard_prefix(&r.model)?;
            let exact_case = prefix.is_empty() || model.starts_with(prefix);
            let hit = exact_case || (ignore_case && starts_with_ignore_case(model, prefix));
            hit.then_some(((prefix.len(), exact_case), r))
        })
        .max_by_key(|(key, _)| *key)
        .map(|((len, _), r)| (len, r))
}

/// 两个名字忽略大小写是否相同。模型 id 实际都是 ASCII,`eq_ignore_ascii_case`
/// 零分配;含非 ASCII 时退回 Unicode 小写比较。
fn eq_ignore_case(a: &str, b: &str) -> bool {
    a == b || a.to_lowercase() == b.to_lowercase()
}

/// `model` 是否以 `prefix` 开头(忽略大小写)。
fn starts_with_ignore_case(model: &str, prefix: &str) -> bool {
    match model.get(..prefix.len()) {
        Some(head) => eq_ignore_case(head, prefix),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn rules() -> Vec<PriceRule> {
        [
            ("gpt-4", 10.0, 30.0, None),
            ("gpt-*", 1.0, 2.0, Some(0.5)),
            ("gpt-4o-*", 3.0, 6.0, None),
            ("claude-*", 15.0, 75.0, None),
            ("*", 3.0, 7.0, None),
        ]
        .into_iter()
        .map(|(m, p, c, k)| PriceRule {
            model: m.to_string(),
            prompt_price: p,
            completion_price: c,
            cached_price: k,
        })
        .collect()
    }

    #[test]
    fn in_memory_matching_matches_sql_semantics() {
        let rs = rules();
        // 精确命中优先
        assert_eq!(find_in_rules(&rs, "gpt-4"), Some((10.0, 30.0, None)));
        // 最长通配前缀
        assert_eq!(find_in_rules(&rs, "gpt-4o-mini"), Some((3.0, 6.0, None)));
        assert_eq!(
            find_in_rules(&rs, "gpt-3.5-turbo"),
            Some((1.0, 2.0, Some(0.5)))
        );
        assert_eq!(
            find_in_rules(&rs, "claude-opus-4"),
            Some((15.0, 75.0, None))
        );
        // 兜底与边界输入
        assert_eq!(find_in_rules(&rs, "gp"), Some((3.0, 7.0, None)));
        assert_eq!(find_in_rules(&rs, ""), Some((3.0, 7.0, None)));
        assert_eq!(find_in_rules(&rs, "llama-3"), Some((3.0, 7.0, None)));
        // 无任何匹配(只有具体条目时)
        assert_eq!(
            find_in_rules(
                &[PriceRule {
                    model: "gpt-4".into(),
                    prompt_price: 1.0,
                    completion_price: 2.0,
                    cached_price: None,
                }],
                "other"
            ),
            None
        );
    }

    /// 忽略大小写:价格表与渠道清单写法不同时仍按具名条目计价,不掉到
    /// `*` 兜底;档位仍是精确 → 最长通配 → 兜底。
    #[test]
    fn in_memory_matching_ignores_case() {
        let mut rs = rules();
        rs.push(PriceRule {
            model: "MiniMax-M3".into(),
            prompt_price: 4.0,
            completion_price: 16.0,
            cached_price: None,
        });
        rs.push(PriceRule {
            model: "Claude-*".into(),
            prompt_price: 20.0,
            completion_price: 100.0,
            cached_price: None,
        });
        // 精确条目大小写不同
        assert_eq!(find_in_rules(&rs, "minimax-m3"), Some((4.0, 16.0, None)));
        assert_eq!(find_in_rules(&rs, "MINIMAX-M3"), Some((4.0, 16.0, None)));
        // 通配条目大小写不同:取具名前缀,而不是裸 * 兜底 3/7
        assert_eq!(
            find_in_rules(&rs, "claude-opus-4"),
            Some((15.0, 75.0, None)),
            "原样命中的通配优先于列表后面忽略大小写才命中的通配"
        );
        assert_eq!(
            find_in_rules(&rs, "Claude-opus-4"),
            Some((20.0, 100.0, None)),
            "忽略大小写的具名通配应优先于大小写敏感的裸 * 兜底"
        );
        // 最长前缀在忽略大小写时同样成立
        assert_eq!(find_in_rules(&rs, "GPT-4O-mini"), Some((3.0, 6.0, None)));
        // 只有兜底 * 时大小写不影响
        assert_eq!(
            find_in_rules(&rules(), "GPT-3.5-TURBO"),
            Some((1.0, 2.0, Some(0.5)))
        );
        // 没有任何条目能命中
        assert_eq!(
            find_in_rules(
                &[PriceRule {
                    model: "gpt-4".into(),
                    prompt_price: 1.0,
                    completion_price: 2.0,
                    cached_price: None,
                }],
                "other"
            ),
            None
        );
    }

    #[test]
    fn rule_covers_model_matches_find_price_semantics() {
        let models: HashSet<String> = ["MiniMax-M3", "gpt-4o-mini", "claude-3"]
            .into_iter()
            .map(String::from)
            .collect();
        let any = |entry: &str| models.iter().any(|m| rule_covers_model(entry, m));
        // 精确 / 通配 / 兜底,大小写不同也算命中
        assert!(any("minimax-m3"));
        assert!(any("MiniMax-*"));
        assert!(any("*"));
        assert!(any("gpt-4o-*"));
        // 不命中
        assert!(!any("gpt-4"));
        assert!(!any("gemini-*"));
    }

    /// 默认快照的折算口径:gpt-4o 刊例价 $2.5/$10 × 7.2 = 18/72 元,
    /// 缓存读价 $1.25 × 7.2 = 9 元;`*` 兜底 3/7、cached 为 None。
    #[test]
    fn default_rules_conversion_and_fallback() {
        let rules = default_price_rules();
        assert!(
            rules.len() > 100,
            "expected a substantial default price set, got {}",
            rules.len()
        );
        let gpt4o = rules.iter().find(|r| r.model == "gpt-4o").unwrap();
        assert_eq!(
            (
                gpt4o.prompt_price,
                gpt4o.completion_price,
                gpt4o.cached_price
            ),
            (18.0, 72.0, Some(9.0))
        );
        let fallback = rules.iter().find(|r| r.model == "*").unwrap();
        assert_eq!(fallback.prompt_price, 3.0);
        assert_eq!(fallback.completion_price, 7.0);
        assert_eq!(fallback.cached_price, None);
    }
}
