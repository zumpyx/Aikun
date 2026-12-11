//! 系统时钟巡检:拿上游 HTTP 响应的 `Date` 头当时钟参照。
//!
//! 为什么值得查:ZCode 闲时免费窗口、OAuth 凭证有效期、TLS 证书有效期都按
//! 本机时钟算。2026-12-12 实录:正式机是跟宿主一起睡眠的虚拟机,睡眠期间
//! 时钟停走,NTP(UDP)又过不了纯 TCP 的代理隧道——时钟悄悄落后 6 小时
//! 48 分,闲时免单的判定跟着错位,而没有任何一行日志提到这件事。
//!
//! 做法:健康检查本来就要打上游,2xx 响应的 `Date` 头精确到秒、端到端 TLS
//! 下由上游生成;与本地时间相差超过 [`SKEW_WARN_SECS`] 就在状态翻转时告警
//! 一次(恢复时提一句),零额外请求。

use chrono::{DateTime, NaiveDateTime, Utc};

/// 超过这个偏差就告警。`Date` 只精确到秒,再加上探测本身的网络延迟,
/// 2 分钟以内的差都是正常噪声。
pub(crate) const SKEW_WARN_SECS: i64 = 120;

/// 解析 HTTP 日期(RFC 9110 的 IMF-fixdate:`Sun, 06 Nov 1994 08:49:37 GMT`;
/// 少数实现把日字段用空格补齐而不是 0,一并接受)。其余obsolete 格式与
/// 看不懂的值返回 `None`——参照拿不到就不下结论。
pub(crate) fn parse_http_date(value: &str) -> Option<DateTime<Utc>> {
    let value = value.trim();
    let body = value.strip_suffix("GMT")?.trim_end();
    let parts: Vec<&str> = body.split(' ').filter(|p| !p.is_empty()).collect();
    // weekday, day, month, year, time
    if parts.len() != 5 {
        return None;
    }
    let is_weekday = parts[0]
        .strip_suffix(',')
        .is_some_and(|w| w.len() == 3 && w.bytes().all(|b| b.is_ascii_alphabetic()));
    if !is_weekday {
        return None;
    }
    let weekday = parts[0].strip_suffix(',').unwrap_or(parts[0]);
    // "Nov  6 1994" → "Nov 06 1994"
    let day = if parts[1].len() == 1 {
        format!("0{}", parts[1])
    } else {
        parts[1].to_string()
    };
    let normalized = format!("{weekday}, {day} {} {} {}", parts[2], parts[3], parts[4]);
    let naive = NaiveDateTime::parse_from_str(&normalized, "%a, %d %b %Y %H:%M:%S").ok()?;
    Some(naive.and_utc())
}

/// 上游时钟 − 本地时钟(秒)。正数 = 本地落后。
pub(crate) fn skew_seconds(upstream: DateTime<Utc>, local: DateTime<Utc>) -> i64 {
    (upstream - local).num_seconds()
}

/// `6h 47m 49s behind` / `35s ahead of`(主语由调用方补)。
pub(crate) fn describe_skew(secs: i64) -> String {
    let behind = secs >= 0;
    let a = secs.unsigned_abs();
    let (h, m, s) = (a / 3600, a % 3600 / 60, a % 60);
    let mut parts: Vec<String> = Vec::new();
    if h > 0 {
        parts.push(format!("{h}h"));
    }
    if h > 0 || m > 0 {
        parts.push(format!("{m}m"));
    }
    parts.push(format!("{s}s"));
    format!(
        "{} {}",
        parts.join(" "),
        if behind { "behind" } else { "ahead of" }
    )
}

/// 一次巡检要打的那行日志。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ClockNotice {
    /// 本地时钟落后 / 超前上游这么多秒。
    Skewed(i64),
    /// 之前告警过,现在对上了。
    Recovered,
}

/// 对一轮探测到的 (上游时间, 收到响应时的本地时间) 下结论,并记住告警过
/// 的状态(`last_reported` 由调用方跨轮持有):只在翻转时给出一行日志。
pub(crate) fn observe(
    samples: &[(DateTime<Utc>, DateTime<Utc>)],
    last_reported: &mut Option<i64>,
) -> Option<ClockNotice> {
    if samples.is_empty() {
        return None;
    }
    // 取偏差最大的那个:任何一条路径上有时钟问题的中间人都会在这里露出来。
    let worst = samples
        .iter()
        .map(|(upstream, local)| skew_seconds(*upstream, *local))
        .max_by_key(|s| s.unsigned_abs())?;
    if worst.unsigned_abs() >= SKEW_WARN_SECS as u64 {
        return match *last_reported {
            // 同方向、量级没明显变化:同一个问题,不重复告警
            Some(prev)
                if prev.signum() == worst.signum()
                    && prev.unsigned_abs().abs_diff(worst.unsigned_abs()) < 60 =>
            {
                None
            }
            _ => {
                *last_reported = Some(worst);
                Some(ClockNotice::Skewed(worst))
            }
        };
    }
    if last_reported.take().is_some() {
        return Some(ClockNotice::Recovered);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
            .unwrap()
            .and_utc()
    }

    /// IMF-fixdate 与空格补齐的日字段都认;看不懂的返回 None。
    #[test]
    fn parses_http_date_shapes() {
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(at("1994-11-06 08:49:37"))
        );
        assert_eq!(
            parse_http_date("Fri, 11 Dec 2026 10:07:33 GMT"),
            Some(at("2026-12-11 10:07:33"))
        );
        assert_eq!(
            parse_http_date("Sun,  6 Nov 1994 08:49:37 GMT"),
            Some(at("1994-11-06 08:49:37")),
            "日字段空格补齐"
        );
        assert_eq!(
            parse_http_date("  Mon, 07 Nov 1994 08:49:37 GMT  "),
            Some(at("1994-11-07 08:49:37")),
            "首尾空白"
        );
        // 星期与日期对不上(06 Nov 1994 是周日):参照不可信,宁可不认
        assert_eq!(parse_http_date("Mon, 06 Nov 1994 08:49:37 GMT"), None);
        for bad in [
            "",
            "not a date",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
            "Sun, 06 Nov 1994 08:49:37",
            "Sun, 99 Nov 1994 08:49:37 GMT",
            "Sun, 06 Nov 1994 08:49:37 PST",
        ] {
            assert_eq!(parse_http_date(bad), None, "{bad:?}");
        }
    }

    /// 偏差的正负与可读描述。
    #[test]
    fn skew_sign_and_description() {
        let local = at("2026-12-11 11:19:45");
        // 实录:上游 18:07:33,本地 11:19:45 → 本地落后 6h47m48s
        assert_eq!(skew_seconds(at("2026-12-11 18:07:33"), local), 24_468);
        assert_eq!(describe_skew(24_468), "6h 47m 48s behind");
        assert_eq!(describe_skew(-90), "1m 30s ahead of");
        assert_eq!(describe_skew(45), "45s behind");
        assert_eq!(describe_skew(3_600), "1h 0m 0s behind");
        assert_eq!(describe_skew(0), "0s behind");
    }

    /// 没有样本不下结论;在阈值内静默;超阈值只在翻转时告警,同向小幅
    /// 漂移不重复;回到阈值内报一次恢复。
    #[test]
    fn observe_reports_transitions_only() {
        let local = at("2026-12-11 11:19:45");
        let mut last = None;
        assert_eq!(observe(&[], &mut last), None, "没有样本");

        let fine = [(at("2026-12-11 11:18:30"), local)];
        assert_eq!(observe(&fine, &mut last), None, "75s 在阈值内");
        assert_eq!(last, None);

        let skewed = [(at("2026-12-11 18:07:33"), local)];
        assert_eq!(
            observe(&skewed, &mut last),
            Some(ClockNotice::Skewed(24_468)),
            "落后 6h47m48s"
        );
        assert_eq!(observe(&skewed, &mut last), None, "持续偏移不重复告警");
        // 同向再漂 30 秒:同一个问题
        let drifted = [(at("2026-12-11 18:08:03"), local)];
        assert_eq!(observe(&drifted, &mut last), None);
        // 同向但量级明显变了:再报一次
        let worse = [(at("2026-12-11 20:07:33"), local)];
        assert_eq!(
            observe(&worse, &mut last),
            Some(ClockNotice::Skewed(31_668))
        );
        // 方向反了:再报一次
        let ahead = [(at("2026-12-11 11:14:00"), local)];
        assert_eq!(observe(&ahead, &mut last), Some(ClockNotice::Skewed(-345)));

        assert_eq!(observe(&fine, &mut last), Some(ClockNotice::Recovered));
        assert_eq!(observe(&fine, &mut last), None, "恢复只报一次");
        assert_eq!(last, None);
    }

    /// 多个样本取偏差最大的那个。
    #[test]
    fn observe_uses_the_worst_sample() {
        let local = at("2026-12-11 11:19:45");
        let mut last = None;
        let samples = [
            (at("2026-12-11 11:19:40"), local),
            (at("2026-12-11 11:10:00"), local),
        ];
        // 偏差最大的那个:本地超前上游 585 秒 → 负数
        assert_eq!(
            observe(&samples, &mut last),
            Some(ClockNotice::Skewed(-585))
        );
    }
}
