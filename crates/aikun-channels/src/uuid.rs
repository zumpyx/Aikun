//! 无依赖的 UUID 生成(本 crate 刻意不引 rand / uuid:纯描述层,零网络
//! I/O,依赖面越小越好)。
//!
//! * 随机 UUID 见 [`random_uuid`]:每次调用都是新值——`x-grok-req-id` 这类
//!   「每请求一个 UUID」的头用它。与 zcode 的 `mint_hex_uuid`(按 salt 进程级
//!   缓存,同 salt 恒返回同值)不同,**不缓存**。
//! * 派生 UUID 见 [`derived_uuid`]:由种子稳定派生,同输入同值——「同一会话
//!   恒定、绝不每请求随机」的会话族头,以及由渠道 id 派生的设备标识用它。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// 单调序号:同一纳秒内的连续两次调用也不会拿到同一份熵。
static COUNTER: AtomicU64 = AtomicU64::new(0);

/// 时间熵 × 序号。取不到系统时间时退回固定种子(只剩序号在变,仍不重复)。
fn entropy() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e37_79b9_7f4a_7c15);
    nanos
        ^ COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// SplitMix64:把一个 64 位种子展开成一串分布均匀的 64 位输出。
fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// 把 128 位拼成 `8-4-4-4-12` 的 UUID 文本。高 64 位是 time_low(32) +
/// time_mid(16) + 版本(4) + time_hi(12):版本号落在高 64 位的第 12..16 位;
/// 低 64 位的最高 2 位是变体,恒写 `10`(RFC 9562)。
fn format_uuid(hi: u64, lo: u64, version: u8) -> String {
    let hi = (hi & 0xffff_ffff_ffff_0fff) | (u64::from(version) << 12);
    let lo = (lo & 0x3fff_ffff_ffff_ffff) | 0x8000_0000_0000_0000;
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:04x}{:08x}",
        hi >> 32,
        (hi >> 16) & 0xffff,
        hi & 0xffff,
        lo >> 48,
        (lo >> 32) & 0xffff,
        lo & 0xffff_ffff
    )
}

/// RFC 9562 v4 形态的随机 UUID(版本位 4、变体位 10)。每次调用都是新值。
pub fn random_uuid() -> String {
    let mut state = entropy();
    let hi = splitmix64(&mut state);
    let lo = splitmix64(&mut state);
    format_uuid(hi, lo, 4)
}

/// FNV-1a 64 位。
fn fnv1a(offset: u64, bytes: impl IntoIterator<Item = u8>) -> u64 {
    bytes.into_iter().fold(offset, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    })
}

/// 由种子稳定派生的 UUID(v8 形态:版本位 8 = RFC 9562 自定义;变体位 10)。
///
/// 128 位来自两遍 FNV-1a:一遍正序、一遍倒序,偏移基底与掺入的长度都不同
/// ——两个 64 位值同时撞车才算碰撞,对会话首句这类非对抗性输入足够。
pub fn derived_uuid(seed: &str) -> String {
    let bytes = seed.as_bytes();
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let hi = fnv1a(
        0xcbf2_9ce4_8422_2325 ^ len.rotate_left(17),
        bytes.iter().copied(),
    );
    let lo = fnv1a(0x9e37_79b9_7f4a_7c15 ^ len, bytes.iter().rev().copied());
    format_uuid(hi, lo, 8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_uuid_shape(s: &str) -> bool {
        let parts: Vec<&str> = s.split('-').collect();
        parts.len() == 5
            && [8usize, 4, 4, 4, 12]
                .iter()
                .zip(&parts)
                .all(|(n, p)| p.len() == *n && p.chars().all(|c| c.is_ascii_hexdigit()))
    }

    #[test]
    fn random_uuid_is_fresh_and_v4_shaped() {
        let seen: Vec<String> = (0..10_000).map(|_| random_uuid()).collect();
        let unique: std::collections::HashSet<&String> = seen.iter().collect();
        assert_eq!(unique.len(), seen.len(), "每次调用都应是新值");
        for u in &seen {
            assert!(is_uuid_shape(u), "{u}");
            assert!(u.starts_with(|c: char| c.is_ascii_hexdigit()));
            // 版本位 4、变体位 8/9/a/b
            assert_eq!(&u[14..15], "4", "{u}");
            assert!(matches!(&u[19..20], "8" | "9" | "a" | "b"), "变体位 {u}");
        }
    }

    #[test]
    fn derived_uuid_is_stable_distinct_and_v8_shaped() {
        let a1 = derived_uuid("hello");
        let a2 = derived_uuid("hello");
        let b = derived_uuid("hellp");
        assert_eq!(a1, a2, "同输入同值");
        assert_ne!(a1, b, "不同输入不同值");
        assert_ne!(derived_uuid(""), derived_uuid("x"));
        assert!(is_uuid_shape(&a1), "{a1}");
        assert_eq!(&a1[14..15], "8", "v8 自定义版本");
        assert!(matches!(&a1[19..20], "8" | "9" | "a" | "b"));
    }
}
