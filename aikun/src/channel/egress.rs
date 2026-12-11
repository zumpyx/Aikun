//! 出网链路状态(进程内;健康检查循环每轮更新)。
//!
//! 一轮健康检查里**每一个**探测都在传输层失败(连不上 / DNS / 超时——上游
//! 一个 HTTP 响应都没给),而探测的渠道 ≥ 2:几家互不相干的上游同时只在
//! 传输层失败,几乎只能是本机出网断了(代理 / 隧道 / DNS)。
//!
//! 2026-12-11 实录:SSH 反向隧道断了近 3 小时,每 30 秒一轮的探测把所有
//! 渠道判成 unhealthy;30 分钟一轮的模型实测照常打上游、全失败,把连败计数
//! 与 EMA 刷烂(minimax 的 error_rate 0.96、consecutive_failures 60)。
//!
//! 这里只回答一个问题——"现在是不是整条出网都不通"——给两处用:
//! * 日志:状态翻转时明确说"这像本机出网问题,不是各家上游",不用从几百行
//!   同构的 DNS 报错里自己拼;
//! * 后台模型实测:出网中断时跳过这一轮——测了也只是把红叉刷满面板、
//!   刷烂 EMA,恢复后还要等下一轮才变绿。
//!
//! 渠道健康态照常如实记 unhealthy(从网关的视角确实连不上),不伪装成健康;
//! 只有渠道 ≥ 2 才下结论(单渠道时分不清是它挂了还是本机断网)。

use std::sync::Mutex;

/// 一轮探测给出的出网判断。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EgressVerdict {
    /// 这轮一个渠道都没探:不动旧状态。
    Unknown,
    /// 探了 ≥ 2 个且全部在传输层失败。
    Down,
    /// 至少有一个探测拿到了上游的 HTTP 响应(401 / 5xx 也算"连得上")。
    Up,
}

/// `probed` = 本轮探测的渠道数,`transport_failures` = 其中在传输层失败的数。
pub(crate) fn judge(probed: usize, transport_failures: usize) -> EgressVerdict {
    if probed == 0 {
        EgressVerdict::Unknown
    } else if probed >= 2 && transport_failures == probed {
        EgressVerdict::Down
    } else {
        EgressVerdict::Up
    }
}

static DOWN: Mutex<bool> = Mutex::new(false);

/// 记录一轮判断,返回状态是否**翻转成了** `down`(只在翻转的那一轮是
/// `Some`,调用方据此各打一行日志,不刷屏)。
pub(crate) fn record(verdict: EgressVerdict) -> Option<bool> {
    let mut down = DOWN.lock().unwrap_or_else(|e| e.into_inner());
    match verdict {
        EgressVerdict::Unknown => None,
        EgressVerdict::Down if !*down => {
            *down = true;
            Some(true)
        }
        EgressVerdict::Up if *down => {
            *down = false;
            Some(false)
        }
        _ => None,
    }
}

/// 最近一轮健康检查是否判定出网中断。
pub(crate) fn is_down() -> bool {
    *DOWN.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一个都没探不下结论;全部传输层失败且 ≥ 2 个才算出网中断;只要有一个
    /// 渠道拿到了 HTTP 响应就是通的(单渠道全失败也不下结论——分不清)。
    #[test]
    fn judge_needs_every_probe_to_fail_at_transport_level() {
        assert_eq!(judge(0, 0), EgressVerdict::Unknown);
        assert_eq!(judge(1, 1), EgressVerdict::Up, "单渠道分不清");
        assert_eq!(judge(1, 0), EgressVerdict::Up);
        assert_eq!(judge(4, 4), EgressVerdict::Down);
        assert_eq!(judge(4, 3), EgressVerdict::Up, "有一个连得上");
        assert_eq!(judge(4, 0), EgressVerdict::Up);
    }

    /// 只在翻转的那一轮返回:断 → 持续断(静默)→ 恢复 → 持续通(静默)。
    #[test]
    fn record_reports_only_transitions() {
        // 全局单例:先把状态归零
        let _ = record(EgressVerdict::Up);
        assert_eq!(record(EgressVerdict::Up), None);
        assert_eq!(record(EgressVerdict::Unknown), None, "空轮不动状态");
        assert_eq!(record(EgressVerdict::Down), Some(true));
        assert!(is_down());
        assert_eq!(record(EgressVerdict::Down), None, "持续中断不重复报");
        assert_eq!(record(EgressVerdict::Unknown), None);
        assert!(is_down(), "空轮保持上一次的判断");
        assert_eq!(record(EgressVerdict::Up), Some(false));
        assert!(!is_down());
        assert_eq!(record(EgressVerdict::Up), None);
    }
}
