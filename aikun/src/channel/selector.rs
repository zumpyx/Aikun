use std::collections::HashSet;
use std::sync::Arc;

use rand::Rng;

use aikun_store::postgres::channels_store::{AttemptRecorded, AttemptResult, ChannelStore};

use std::sync::atomic::{AtomicBool, Ordering};

/// 免费额度优先策略：开启后对高剩余积分的订阅渠道给予更强评分加成。
/// 由 /api/settings/routing 读写，进程内即时生效。
static PREFER_FREE_QUOTA: AtomicBool = AtomicBool::new(false);

pub fn set_prefer_free_quota(v: bool) {
    PREFER_FREE_QUOTA.store(v, Ordering::Relaxed);
}

pub fn prefer_free_quota() -> bool {
    PREFER_FREE_QUOTA.load(Ordering::Relaxed)
}

/// 亲和模式：soft 容量过低时降级；hard 永不降级；none 不钉。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AffinityMode {
    #[default]
    Soft,
    Hard,
    None,
}

static AFFINITY_MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

pub fn set_affinity_mode(m: AffinityMode) {
    let v = match m {
        AffinityMode::Soft => 0,
        AffinityMode::Hard => 1,
        AffinityMode::None => 2,
    };
    AFFINITY_MODE.store(v, Ordering::Relaxed);
}

pub fn affinity_mode() -> AffinityMode {
    match AFFINITY_MODE.load(Ordering::Relaxed) {
        1 => AffinityMode::Hard,
        2 => AffinityMode::None,
        _ => AffinityMode::Soft,
    }
}

/// 相对成本系数：订阅渠道有剩余积分时视为低成本，给予评分加成。
/// 仅在 prefer_free_quota 开启时生效，与 credit_boost 叠加。
fn cost_factor(p: &Provider) -> f64 {
    if !prefer_free_quota() {
        return 1.0;
    }
    const SUBSCRIPTION_KINDS: &[&str] = &[
        "workbuddy",
        "qoder",
        "zcode",
        "kimi-code",
        "minimax-code",
        "bigmodel-plan",
        "zai-plan",
        "grok-build",
    ];
    let is_sub = SUBSCRIPTION_KINDS.contains(&p.channel_kind.trim());
    match p.credit_balance {
        Some(c) if is_sub && c >= 500.0 => 1.25,
        Some(c) if is_sub && c >= 200.0 => 1.1,
        Some(c) if is_sub && c > 0.0 => 1.0,
        _ => 1.0,
    }
}

use crate::channel::registry::{self, ChannelEntry};
use crate::channel::{breaker, cooldown};
use crate::crypto::KeyCipher;
use crate::models::Provider;
use crate::store::AppStore;

// 模型支持判定(models 精确 + model_mapping 非空 key 前缀)已随快照
// 预解析移入 registry::ChannelEntry::supports_model(建快照时一次,
// 选路零重复 JSON parse);口径对拍见 registry.rs 测试。

/// 非有限值防御：持久化数据或计算结果中的 inf/NaN 一律回退安全值，
/// 避免 random_range(0.0..inf) panic。
fn finite_or(v: f64, fallback: f64) -> f64 {
    if v.is_finite() { v } else { fallback }
}

/// Score a candidate provider: lower latency, higher priority/weight, better
/// health and lower error rate all increase the score.
fn score_provider(p: &Provider, max_latency: f64) -> f64 {
    let latency = finite_or(p.latency_ms, 0.0);
    let latency_factor = if latency > 0.0 {
        // 比值 clamp：避免极端延迟差把评分拉爆
        (max_latency / latency).min(10.0)
    } else {
        1.0
    };
    let priority_factor = (p.priority.clamp(0, 100) + 10) as f64; // priority 0-100, shift to avoid zero
    let weight_factor = finite_or(p.weight, 0.1).clamp(0.1, 1000.0);
    let health_factor = if p.health_status == "healthy" {
        1.0
    } else if p.health_status == "degraded" {
        0.5
    } else {
        0.2
    };
    let error_factor = (1.0 - finite_or(p.error_rate, 1.0)).clamp(0.0, 1.0);
    // 容量降权:剩余量低 / 预计很快耗尽时降低权重,让其它渠道优先(提前切换)。
    // 明确的耗尽在 select_provider 里直接过滤,不走这里。
    let capacity_factor = crate::channel::capacity::evaluate(p, chrono::Utc::now()).factor;
    // 订阅渠道高剩余积分轻微加成：让还有大量免费额度的渠道优先被选中，
    // 避免把请求打到即将见底的账号上。仅对明确抓到积分且高于门槛的渠道生效。
    let free_first = PREFER_FREE_QUOTA.load(Ordering::Relaxed);
    let (hi, mid) = if free_first { (1.4, 1.2) } else { (1.15, 1.05) };
    // 订阅/套餐类渠道（有积分余额概念）给予剩余额度加成。
    const SUBSCRIPTION_KINDS: &[&str] = &[
        "workbuddy",
        "qoder",
        "zcode",
        "kimi-code",
        "minimax-code",
        "bigmodel-plan",
        "zai-plan",
        "grok-build",
    ];
    let is_sub = SUBSCRIPTION_KINDS.contains(&p.channel_kind.trim());
    let credit_boost = match p.credit_balance {
        Some(c) if is_sub && c >= 500.0 => hi,
        Some(c) if is_sub && c >= 200.0 => mid,
        _ => 1.0,
    };
    latency_factor
        * priority_factor
        * weight_factor
        * health_factor
        * error_factor
        * finite_or(capacity_factor, 1.0).clamp(0.01, 1.0)
        * credit_boost
        * cost_factor(p)
}

/// Weighted random selection among candidates based on `score_provider`.
fn weighted_pick(candidates: &[&Provider]) -> Option<Provider> {
    if candidates.is_empty() {
        return None;
    }
    let max_latency = candidates
        .iter()
        .map(|p| finite_or(p.latency_ms, 0.0))
        .fold(0.0f64, f64::max)
        .max(1.0);

    let scores: Vec<f64> = candidates
        .iter()
        .map(|p| score_provider(p, max_latency))
        .collect();

    let total_score: f64 = scores.iter().sum();
    if total_score <= 0.0 || !total_score.is_finite() {
        return Some(candidates[0].clone());
    }

    // Weighted random selection
    let mut rng = rand::rng();
    let mut pick = rng.random_range(0.0..total_score);
    for (i, score) in scores.iter().enumerate() {
        pick -= score;
        if pick <= 0.0 {
            return Some(candidates[i].clone());
        }
    }

    Some(candidates[candidates.len() - 1].clone())
}

/// 钉住的渠道还能不能接着用:仍在候选里(快照只含启用渠道)、密钥解得开、
/// 没有被本请求排除、也不是 unhealthy。degraded 仍留下——提示缓存比略差
/// 的健康分更值钱。密钥可解性只对钉住渠道做一次解密判定(旧实现每请求
/// 逐行解密全部渠道;快照持有密文,选中后解一次)。
fn pinned_usable(p: &Provider, exclude: &HashSet<String>, cipher: &KeyCipher) -> bool {
    p.health_status != "unhealthy"
        && !credit_exhausted(p)
        && !cooldown::is_active(p)
        && crate::channel::capacity::evaluate(p, chrono::Utc::now())
            .exhausted_until
            .is_none()
        && !exclude.contains(&p.id)
        && !(p.api_key.starts_with(crate::crypto::ENC_PREFIX)
            && cipher.decrypt(&p.api_key).is_none())
}

/// 订阅型渠道(WorkBuddy / Qoder)的可用积分下限。账号信息抓到的余额低于它
/// 就不再参与选路——余额见底还在跑,平台会按刷号处理封禁。
pub const MIN_CREDITS: f64 = 100.0;

/// 积分是否已经见底。None(还没抓过账号信息)不算见底,否则新加的渠道永远选不上。
pub fn credit_exhausted(p: &Provider) -> bool {
    matches!(p.channel_kind.trim(), "workbuddy" | "qoder")
        && p.credit_balance.is_some_and(|c| c < MIN_CREDITS)
}

/// Select the best provider for a given model, excluding already-tried ones.
///
/// 吃渠道拓扑快照(`channel/registry`),选路路径零全表扫描、零逐行解密、
/// 零重复 JSON 解析:快照持有启用渠道(密文密钥 + 预解析模型清单),
/// 命中渠道后解一次密。每请求仅剩两次点查:快照失效检测的表令牌
/// (注册表内部)与渠道亲和点查(事实走 DB,roadmap 决策 4),两者都是
/// async 数据库查询。
///
/// 有 API Key 时先看渠道亲和:同一把密钥、同一个模型尽量一直走上次成功
/// 的渠道(上游提示缓存按渠道分开,中途换渠道等于缓存作废)。钉住的渠道
/// 不健康、解不开密钥、不再提供该模型,或已经在本请求的排除集里,才退回
/// 加权随机。没有 API Key(管理端试请求)不钉。
pub async fn select_provider(
    store: &AppStore,
    model: &str,
    exclude: &HashSet<String>,
    api_key_id: Option<&str>,
) -> Option<Provider> {
    // 亲和点查先行(悬空亲和——渠道已删——读侧自然降级 None):快照的
    // 读锁守卫非 Send,不得跨 await 持有,故先取钉住 id 再进守卫。
    let pinned_id = if affinity_mode() == AffinityMode::None {
        None
    } else {
        match api_key_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(key_id) => store
                .billing
                .get_affinity(key_id, model)
                .await
                .ok()
                .flatten(),
            None => None,
        }
    };
    let snap = registry::shared().current(store).await;
    let entries = snap.entries();
    let cipher = &store.cipher;

    // 钉住渠道必须仍支持该模型(旧语义:亲和查找发生在模型过滤后的
    // 候选集内),且健康可钉、未被本请求排除、未被熔断(9.5:熔断中的
    // 亲和渠道降级走正常选路)、密钥解得开。
    if let Some(pinned_id) = pinned_id
        && let Some(e) = entries.iter().find(|e| {
            e.provider.id == pinned_id
                && e.supports_model(model)
                && pinned_usable(&e.provider, exclude, cipher)
                && !breaker::is_skipped(&e.provider.id)
        })
    {
        // 亲和模式：hard 永不降级；soft 容量极低时放弃（阈值与 capacity 强降权对齐）；
        // none 在外层已跳过。继续钉住即将耗尽的渠道会把剩余额度快速打光。
        match affinity_mode() {
            AffinityMode::Hard => {
                return Some(decrypt_provider(&e.provider, cipher));
            }
            AffinityMode::Soft => {
                let cap = crate::channel::capacity::evaluate(&e.provider, chrono::Utc::now());
                if cap.factor >= 0.35 && !credit_exhausted(&e.provider) {
                    return Some(decrypt_provider(&e.provider, cipher));
                }
            }
            AffinityMode::None => {}
        }
    }

    let supports: Vec<&ChannelEntry> = entries.iter().filter(|e| e.supports_model(model)).collect();
    let mut candidates: Vec<&ChannelEntry> = supports
        .iter()
        .copied()
        .filter(|e| !exclude.contains(&e.provider.id))
        .collect();
    if candidates.is_empty() {
        // All matching providers were tried — allow retrying any of them.
        candidates = supports;
    }
    if candidates.is_empty() {
        return None;
    }

    // 限流 / 额度不足冷却:冷却窗口内的渠道直接退出选路,到期自动恢复。
    // 与熔断不同,这里不回退「全部冷却时忽略」——冷却就是上游明确让
    // 我们暂时别打,硬打只会继续吃 429/额度错误。
    let now = chrono::Utc::now();
    let ready: Vec<&ChannelEntry> = candidates
        .iter()
        .copied()
        .filter(|e| {
            !cooldown::is_active(&e.provider)
                && crate::channel::capacity::evaluate(&e.provider, now)
                    .exhausted_until
                    .is_none()
        })
        .collect();
    if ready.is_empty() {
        return None;
    }
    candidates = ready;

    // 熔断过滤(9.5):冷却中的渠道优先跳过;全部被熔断时回退为忽略
    // 熔断(加权照常)——熔断是短周期"优先跳过",不是硬墙,不能因它
    // 把请求打成 503。回退选中并成功会立即清零(record_success)。
    let cooled: Vec<&ChannelEntry> = candidates
        .iter()
        .copied()
        .filter(|e| !breaker::is_skipped(&e.provider.id))
        .collect();
    if !cooled.is_empty() {
        candidates = cooled;
    }

    // Filter to only healthy providers(快照只含 is_active=1 的渠道)。
    let healthy: Vec<&Provider> = candidates
        .iter()
        .copied()
        .map(|e| &e.provider)
        .filter(|p| p.health_status != "unhealthy")
        // 积分见底的订阅渠道直接跳过(见 credit_exhausted)。
        .filter(|p| !credit_exhausted(p))
        .collect();

    if healthy.is_empty() {
        // Fall back to any active provider even if unhealthy — still using
        // weighted scoring instead of always picking the first one.
        // 积分见底的渠道不参与兜底:兜底是「健康态不好也先用着」,不是
        // 「余额见底也继续刷」——后者会被平台封号。
        let active: Vec<&Provider> = candidates
            .iter()
            .copied()
            .map(|e| &e.provider)
            .filter(|p| !credit_exhausted(p))
            .collect();
        return weighted_pick(&active).map(|p| decrypt_provider(&p, cipher));
    }

    // 选中后解一次密;解不开打 key_decrypt_failed 标记,由 attempt_loop
    // 跳过该渠道——空凭证打到上游会吃 401,触发立即禁用并连锁打挂全部渠道。
    weighted_pick(&healthy).map(|p| decrypt_provider(&p, cipher))
}

/// 选中渠道后解密密钥:明文原样兼容;enc:v1: 密文解密失败置
/// `key_decrypt_failed`(与旧 find_providers_for_model 的逐行解密口径
/// 一致,只是从"每渠道每请求"收敛到"选中渠道一次")。
fn decrypt_provider(p: &Provider, cipher: &KeyCipher) -> Provider {
    let mut out = p.clone();
    if out.api_key.starts_with(crate::crypto::ENC_PREFIX) && cipher.decrypt(&out.api_key).is_none()
    {
        out.key_decrypt_failed = true;
    }
    out.api_key = crate::crypto::decrypt_or_plain(cipher, &out.api_key);
    out
}

/// 该模型的全部候选渠道(排除本请求已试过的)是否都在限流/额度冷却中;
/// 是则返回最近的恢复时间(秒,向上取整,至少 1)。候选为空返回 None
/// (那是「没有渠道」,由调用方按 503 处理)。
pub async fn cooldown_wait(
    store: &AppStore,
    model: &str,
    exclude: &HashSet<String>,
) -> Option<u64> {
    let snap = registry::shared().current(store).await;
    let now = chrono::Utc::now();
    let mut soonest: Option<chrono::DateTime<chrono::Utc>> = None;
    let mut candidates = 0usize;
    for e in snap.entries().iter() {
        if !e.supports_model(model) || exclude.contains(&e.provider.id) {
            continue;
        }
        candidates += 1;
        let cooldown_at = e
            .provider
            .cooldown_until
            .as_deref()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.with_timezone(&chrono::Utc))
            .filter(|t| *t > now);
        let capacity_at = crate::channel::capacity::evaluate(&e.provider, now)
            .exhausted_until
            .filter(|t| *t > now);
        let until = cooldown_at.into_iter().chain(capacity_at).max()?;
        soonest = Some(match soonest {
            Some(prev) if prev < until => prev,
            _ => until,
        });
    }
    // unhealthy / 积分见底的渠道本就不会被选中,这里只回答「冷却」:
    // 全部候选都在冷却才算。
    soonest
        .map(|until| {
            let secs = (until - now).num_milliseconds();
            ((secs + 999) / 1000).max(1) as u64
        })
        .filter(|_| candidates > 0)
}

/// List all unique models available across all active providers.
/// 除 models 列表外,model_mapping 的 key(请求侧模型名)也并入——仅靠
/// 映射路由的模型调得通却看不到,客户端无法发现。走拓扑快照,与
/// health 循环的健康态回写同源。
pub async fn list_available_models(store: &AppStore) -> Vec<String> {
    registry::shared().current(store).await.available_models()
}

// ---- EMA 事实写(库内单条原子 UPDATE;公式与旧 SQL 逐句对齐) ----
//
// EMA 与连败计数由存储层在同一条 UPDATE 里算(`ChannelStore::record_attempt`,
// RETURN AFTER 回传写后的计数):此前的「读现值 → Rust 算 → 整行写回」在并发
// 失败时互相覆盖,连败到了阈值却没禁用;一次失败也落两次库。健康态只被证据
// 推动:客户端 4xx 不改健康态(坏请求不说明渠道好坏,曾把探测判死的渠道写回
// healthy),上游失败不会把 unhealthy 变好,在途的成功不能把已禁用的渠道写回
// 健康。快照镜像公式照旧(实时性)。

/// 一次请求结果的库内回写 + 快照镜像;返回库内写后的连败计数与健康态
/// (渠道不存在 / 存储失败为 None)。
async fn record_outcome(
    channels: &dyn ChannelStore,
    provider_id: &str,
    latency_ms: f64,
    result: AttemptResult,
) -> Option<AttemptRecorded> {
    let recorded = channels
        .record_attempt(provider_id, latency_ms, result)
        .await
        .ok()
        .flatten();
    // EMA 事实镜像到拓扑快照(同公式)。
    let snap = registry::shared().cached();
    match result {
        AttemptResult::Success => {
            snap.mirror_request_result(provider_id, latency_ms, true);
            // 成功即清零连续限流/额度冷却失败计数(库内 record_attempt 同口径)。
            snap.reset_cooldown_failures(provider_id);
        }
        AttemptResult::UpstreamFailure { .. } => {
            snap.mirror_request_result(provider_id, latency_ms, false)
        }
        AttemptResult::ClientError => snap.mirror_failure(provider_id, latency_ms, false),
    }
    recorded
}

/// Record a successful request: update latency/error-rate EMAs and reset the
/// consecutive failure counter. DB 是事实(roadmap 决策 4);拓扑快照用
/// 同一公式镜像 EMA,保持选路评分的实时性。
pub async fn record_request_result(
    store: &AppStore,
    provider_id: &str,
    latency_ms: f64,
    success: bool,
) {
    record_outcome(
        store.channels.as_ref(),
        provider_id,
        latency_ms,
        if success {
            AttemptResult::Success
        } else {
            AttemptResult::UpstreamFailure { counts: true }
        },
    )
    .await;
    // 熔断清零(9.5):成功即恢复(含冷却中被回退选中并成功的半开路径)。
    breaker::record_success(provider_id);
}

/// 模型实测(后台巡检 / 管理端测试)的结果回写。EMA 与健康态照常更新,
/// 成功照常清零连败与熔断;**失败不计 consecutive_failures、不进熔断**。
///
/// 实测是诊断信号,不是用户流量:它失败时既不该当场禁用渠道(文档一直这么
/// 写),也不该把连败计数垫高——垫高了等于给下一次真实请求的偶发失败上膛:
/// `record_failure_with_reason` 只看「写后的连败数 ≥ 阈值」,一次失败就够。
/// 2026-12-11 实录:出网中断期间 6 轮巡检把 minimax 垫到 60 / DeepSeek 到 12
/// (阈值 5),中间没有任何一次真实请求失败。
pub async fn record_probe_result(store: &AppStore, provider_id: &str, latency_ms: f64, ok: bool) {
    record_outcome(
        store.channels.as_ref(),
        provider_id,
        latency_ms,
        if ok {
            AttemptResult::Success
        } else {
            AttemptResult::UpstreamFailure { counts: false }
        },
    )
    .await;
    if ok {
        breaker::record_success(provider_id);
    }
}

// ---- 失败分类守卫(单测锁定)----
/// 0(传输)/408/429/5xx 属上游侧;其余 4xx 是客户端请求的错,不伤渠道健康。
pub(crate) fn is_upstream_failure(status: u16) -> bool {
    status == 0 || status == 408 || status == 429 || status >= 500
}

/// consecutive_failures 累加守卫:**429 永不计失败**(渠道本身可能健康);
/// 同请求重试的后续尝试(count_consecutive=false)不重复累加,防误禁用。
pub(crate) fn counts_toward_disable(status: u16, count_consecutive: bool) -> bool {
    count_consecutive && is_upstream_failure(status) && status != 429
}

/// Record a failed upstream attempt. Auto-disables the provider when:
/// - the upstream returned 401/403 (bad credentials — always dead), or
/// - consecutive failures reach `threshold`.
///
/// 健康口径(与旧 SQL 逐句对齐):
/// - 传输错误(0)、408、429、5xx 视为上游失败,推高 error_rate;
/// - 其中除 429(上游限流,渠道本身可能健康)外累计 consecutive_failures;
/// - 其余 4xx(400/404/422)是客户端请求的错,与渠道健康无关——只更新
///   延迟、按成功方向衰减 error_rate,不计 consecutive_failures,避免
///   恶意/乱配客户端的坏请求把健康渠道打到自动禁用。
///
/// `count_consecutive`:同一请求内因重试反复打到同一渠道时,后续尝试传
/// false——latency/error_rate 照记,consecutive_failures 不重复累加,
/// 防止失败计数被重试放大导致误禁用。
///
/// `reason_override`:自动禁用时替换 `disabled_reason` 的文案(凭证托管渠道
/// 的凭证作废要写明「重新在线登录」);None 用默认文案。只替换文案,本不会
/// 禁用的情形不会因为传了文案就被禁用。
pub async fn record_failure_with_reason(
    store: &AppStore,
    provider_id: &str,
    latency_ms: f64,
    status: u16,
    threshold: u32,
    count_consecutive: bool,
    reason_override: Option<&str>,
) {
    let upstream_failure = is_upstream_failure(status);
    let counts_as_failure = counts_toward_disable(status, count_consecutive);
    // 一次库内回写:客户端 4xx 只动延迟与错误率(健康态、连败都不动);上游失败
    // 推高错误率,计失败的再 +1 连败。回传的计数就是写后的现值,阈值判定不必
    // 再读一次库。
    let result = if !upstream_failure {
        AttemptResult::ClientError
    } else {
        AttemptResult::UpstreamFailure {
            counts: counts_as_failure,
        }
    };
    let recorded = record_outcome(store.channels.as_ref(), provider_id, latency_ms, result).await;
    // 熔断计数(9.5):与 consecutive_failures 同口径(429/客户端 4xx 不进;
    // 同请求重试的后续尝试 count_consecutive=false 不重复累加)。
    if counts_as_failure {
        breaker::record_failure(provider_id);
    }

    let default_reason = if status == 401 || status == 403 {
        Some(format!("上游返回 {} 认证失败,自动禁用", status))
    } else if counts_as_failure {
        match recorded {
            Some(AttemptRecorded {
                consecutive_failures,
                ..
            }) if consecutive_failures >= threshold as i32 => {
                Some(format!("连续失败 {} 次,自动禁用", consecutive_failures))
            }
            _ => None,
        }
    } else {
        None
    };
    // 覆盖文案只在本会禁用时生效(保持「不该禁用的不禁用」)。
    let reason = match reason_override.filter(|r| !r.trim().is_empty()) {
        Some(r) => default_reason.map(|_| r.to_string()),
        None => default_reason,
    };

    if let Some(reason) = reason {
        tracing::warn!("Auto-disabling provider {provider_id}: {reason}");
        // 自动禁用:bump updated_at(令牌/选路面立即可见)。
        let _ = store
            .channels
            .record_channel_result(provider_id, 0.0, 0.0, "unhealthy", 0, Some(&reason))
            .await;
        // 快照同步移除(镜像让"下一请求"立即看不到该渠道,不等点查)。
        registry::shared().cached().deactivate(provider_id);
    }
}

/// 把 (API Key, 模型) 钉到这次成功的渠道。下一次同密钥同模型优先走它。
pub async fn pin_channel(store: &AppStore, api_key_id: &str, model: &str, provider_id: &str) {
    if api_key_id.is_empty() || model.is_empty() || provider_id.is_empty() {
        return;
    }
    if let Err(e) = store
        .billing
        .set_affinity(api_key_id, model, provider_id)
        .await
    {
        tracing::warn!("pin_channel failed: {e}");
    }
}

// ---- 异步包装:fire-and-forget 写投递为独立任务(不阻塞响应路径) ----

/// 成功后改钉渠道。没有 API Key 时什么都不做。
pub fn spawn_pin_channel(
    store: Arc<AppStore>,
    api_key_id: Option<String>,
    model: String,
    provider_id: String,
) {
    let Some(key_id) = api_key_id.filter(|s| !s.is_empty()) else {
        return;
    };
    tokio::spawn(async move {
        pin_channel(&store, &key_id, &model, &provider_id).await;
    });
}

/// record_request_result 的 fire-and-forget 包装。
pub fn spawn_record_result(
    store: Arc<AppStore>,
    provider_id: String,
    latency_ms: f64,
    success: bool,
) {
    tokio::spawn(async move {
        record_request_result(&store, &provider_id, latency_ms, success).await;
    });
}

/// [`record_failure_with_reason`] 的 fire-and-forget 包装(默认禁用文案)。
pub fn spawn_record_failure(
    store: Arc<AppStore>,
    provider_id: String,
    latency_ms: f64,
    status: u16,
    threshold: u32,
    count_consecutive: bool,
) {
    spawn_record_failure_with_reason(
        store,
        provider_id,
        latency_ms,
        status,
        threshold,
        count_consecutive,
        None,
    );
}

/// 同 [`spawn_record_failure`],但自动禁用时用 `reason` 覆盖默认文案
/// (凭证托管渠道的凭证作废要写明「重新在线登录」,默认的「上游返回 401
/// 认证失败」会让人以为是 key 填错了)。只替换文案,不禁用本不禁用的渠道。
pub fn spawn_record_failure_with_reason(
    store: Arc<AppStore>,
    provider_id: String,
    latency_ms: f64,
    status: u16,
    threshold: u32,
    count_consecutive: bool,
    reason: Option<&str>,
) {
    let reason = reason.map(str::to_string);
    tokio::spawn(async move {
        record_failure_with_reason(
            &store,
            &provider_id,
            latency_ms,
            status,
            threshold,
            count_consecutive,
            reason.as_deref(),
        )
        .await;
    });
}

/// list_available_models 的等待型包装(/v1/models)。
pub async fn list_available_models_async(store: Arc<AppStore>) -> Vec<String> {
    list_available_models(&store).await
}

/// select_provider 的等待型包装(存储句柄克隆,热路径调用形态)。
pub async fn select_provider_async(
    store: Arc<AppStore>,
    model: String,
    exclude: HashSet<String>,
    api_key_id: Option<String>,
) -> Option<Provider> {
    select_provider(&store, &model, &exclude, api_key_id.as_deref()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Provider;

    fn provider(models: &str, mapping: &str) -> Provider {
        Provider {
            credit_balance: None,
            cooldown_until: None,
            cooldown_kind: String::new(),
            cooldown_reason: String::new(),
            cooldown_failures: 0,
            rate_limit_cooldown_secs: 0,
            quota_cooldown_secs: 0,
            daily_token_budget: 0,
            monthly_token_budget: 0,
            id: "p".into(),
            name: "p".into(),
            provider_type: "openai".into(),
            openai_base_url: "http://x".into(),
            anthropic_base_url: "http://x".into(),
            api_key: "k".into(),
            key_decrypt_failed: false,
            models: models.into(),
            priority: 0,
            weight: 1.0,
            is_active: true,
            health_status: "healthy".into(),
            latency_ms: 0.0,
            error_rate: 0.0,
            last_health_check: None,
            max_retries: 3,
            timeout_secs: 120,
            proxy_url: String::new(),
            model_mapping: mapping.into(),
            consecutive_failures: 0,
            disabled_reason: String::new(),
            protocols: "[\"openai\"]".into(),
            default_protocol: "openai".into(),
            note: String::new(),
            website_url: String::new(),
            channel_kind: String::new(),
            balance_url: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    // ---- 失败记账落库(真实测试库;行为见 record_outcome 的模块注释) ----

    async fn fresh_channel(store: &crate::store::AppStore) -> Provider {
        crate::channel::test_support::seed_provider(store, "generic", "k", "http://127.0.0.1:1", "")
            .await
    }

    /// 客户端 4xx(400 / 404 / 422)只是延迟与错误率的更新:健康态与连败都不动。
    /// 探测判死(unhealthy 但仍启用)的渠道不会被一条坏请求写回 healthy——此前
    /// 「按成功方向衰减」顺带写了 health_status = healthy,判死的渠道被复活。
    #[test]
    fn client_4xx_does_not_resurrect_unhealthy_channel() {
        crate::channel::test_support::run_big_stack(async {
            let store = crate::channel::test_support::test_store().await;
            let p = fresh_channel(&store).await;
            store
                .channels
                .record_health_ping(&p.id, "unhealthy")
                .await
                .unwrap();

            for status in [400u16, 404, 422] {
                record_failure_with_reason(&store, &p.id, 5.0, status, 3, true, None).await;
                let row = store.channels.get_provider(&p.id).await.unwrap().unwrap();
                assert_eq!(row.health_status, "unhealthy", "status={status}");
                assert_eq!(row.consecutive_failures, 0, "status={status}");
                assert!(row.is_active, "status={status}");
                assert!(row.disabled_reason.is_empty(), "status={status}");
            }
            // 新建渠道是 unknown:坏请求不构成「健康」的证据,保持 unknown
            let fresh = fresh_channel(&store).await;
            record_failure_with_reason(&store, &fresh.id, 42.0, 400, 3, true, None).await;
            let row = store
                .channels
                .get_provider(&fresh.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.health_status, "unknown", "坏请求不把新渠道写成 healthy");
            assert_eq!(row.latency_ms, 42.0, "延迟照记");
            assert_eq!(row.consecutive_failures, 0);

            // 真实成功过(healthy)的渠道吃到坏请求:仍是 healthy
            record_request_result(&store, &fresh.id, 20.0, true).await;
            record_failure_with_reason(&store, &fresh.id, 30.0, 404, 3, true, None).await;
            let row = store
                .channels
                .get_provider(&fresh.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.health_status, "healthy");
            assert_eq!(row.consecutive_failures, 0);
        });
    }

    /// 连败到阈值才禁用;429 与同请求重试的后续尝试不累加;禁用原因写明次数。
    #[test]
    fn consecutive_failures_disable_at_threshold_only_when_counted() {
        crate::channel::test_support::run_big_stack(async {
            let store = crate::channel::test_support::test_store().await;
            let p = fresh_channel(&store).await;
            record_failure_with_reason(&store, &p.id, 1.0, 500, 3, true, None).await;
            // 429 不计;重试的后续尝试(count=false)不计
            record_failure_with_reason(&store, &p.id, 1.0, 429, 3, true, None).await;
            record_failure_with_reason(&store, &p.id, 1.0, 500, 3, false, None).await;
            let row = store.channels.get_provider(&p.id).await.unwrap().unwrap();
            assert!(row.is_active, "只记了 1 次:{row:?}");
            assert_eq!(row.consecutive_failures, 1);
            assert_eq!(row.health_status, "degraded");

            record_failure_with_reason(&store, &p.id, 1.0, 500, 3, true, None).await;
            let row = store.channels.get_provider(&p.id).await.unwrap().unwrap();
            assert!(row.is_active, "2 次,未到阈值:{row:?}");
            record_failure_with_reason(&store, &p.id, 1.0, 502, 3, true, None).await;
            let row = store.channels.get_provider(&p.id).await.unwrap().unwrap();
            assert!(!row.is_active, "3 次到阈值:{row:?}");
            assert_eq!(row.health_status, "unhealthy");
            assert!(row.disabled_reason.contains("连续失败 3 次"), "{row:?}");
        });
    }

    /// 模型实测失败不计连败、不进熔断:断网期间巡检每轮每个失败组合都回写一次,
    /// 连败数必须原地不动(垫高了,恢复后一次真实失败就把渠道自动禁用);随后
    /// 一次真实失败只 +1,远不到阈值。成功照常清零。
    #[test]
    fn probe_failures_do_not_inflate_consecutive_failures() {
        crate::channel::test_support::run_big_stack(async {
            let store = crate::channel::test_support::test_store().await;
            let p = fresh_channel(&store).await;
            for _ in 0..60 {
                record_probe_result(&store, &p.id, 100.0, false).await;
            }
            let row = store.channels.get_provider(&p.id).await.unwrap().unwrap();
            assert_eq!(row.consecutive_failures, 0, "实测失败不计连败:{row:?}");
            assert!(row.is_active, "实测失败不禁用:{row:?}");
            assert!(
                row.error_rate > 0.9,
                "error_rate 照常推高:{}",
                row.error_rate
            );
            assert!(!breaker::is_skipped(&p.id), "实测失败不进熔断");

            // 真实请求失败照旧 +1:离阈值 5 还远
            record_failure_with_reason(&store, &p.id, 1.0, 0, 5, true, None).await;
            let row = store.channels.get_provider(&p.id).await.unwrap().unwrap();
            assert_eq!(row.consecutive_failures, 1);
            assert!(row.is_active);

            // 实测成功清零
            record_probe_result(&store, &p.id, 50.0, true).await;
            let row = store.channels.get_provider(&p.id).await.unwrap().unwrap();
            assert_eq!(row.consecutive_failures, 0);
        });
    }

    /// 并发失败不丢计数:阈值 6、6 个并发失败后渠道一定被禁用(读-算-写时它们
    /// 读到同一个旧值再整行写回,常常一个都到不了阈值)。
    #[test]
    fn concurrent_failures_reach_threshold_and_disable() {
        crate::channel::test_support::run_big_stack(async {
            let store = std::sync::Arc::new(crate::channel::test_support::test_store().await);
            let p = fresh_channel(&store).await;
            let mut tasks = Vec::new();
            for _ in 0..6 {
                let store = store.clone();
                let id = p.id.clone();
                tasks.push(tokio::spawn(async move {
                    record_failure_with_reason(&store, &id, 10.0, 500, 6, true, None).await;
                }));
            }
            for t in tasks {
                t.await.unwrap();
            }
            let row = store.channels.get_provider(&p.id).await.unwrap().unwrap();
            assert!(!row.is_active, "6 个并发失败后应禁用:{row:?}");
            assert_eq!(row.health_status, "unhealthy");
            assert!(row.disabled_reason.contains("连续失败"), "{row:?}");
        });
    }

    #[test]
    fn failure_classification_guards() {
        // 客户端 4xx 不伤渠道健康(不计失败,EMA 按成功方向衰减)
        for s in [400u16, 402, 403, 404, 422] {
            assert!(!is_upstream_failure(s), "{s} 应属客户端错误");
            assert!(
                !counts_toward_disable(s, true),
                "{s} 不得计 consecutive_failures"
            );
        }
        // 上游侧失败:0(传输)/408/5xx
        for s in [0u16, 408, 500, 502, 503] {
            assert!(is_upstream_failure(s), "{s} 应属上游失败");
            assert!(counts_toward_disable(s, true), "{s} 首次尝试应计失败");
        }
        // 429:渠道可能健康,永不计 consecutive_failures
        assert!(is_upstream_failure(429));
        assert!(!counts_toward_disable(429, true), "429 永不计失败");
        // 同请求重试的后续尝试:不重复累加(防重试放大导致误禁用)
        for s in [0u16, 408, 500] {
            assert!(!counts_toward_disable(s, false), "{s} 重试重复尝试不得累加");
        }
    }

    #[test]
    fn score_clamps_non_finite_and_extreme_values() {
        // inf/NaN 权重按 0.1 处理，评分必须保持有限
        let mut p = provider(r#"["gpt-4"]"#, "");
        p.weight = f64::INFINITY;
        let s = score_provider(&p, 100.0);
        assert!(s.is_finite());
        p.weight = f64::NAN;
        assert!(score_provider(&p, 100.0).is_finite());

        // NaN 错误率按最差处理（error_factor = 0）
        let mut p = provider(r#"["gpt-4"]"#, "");
        p.error_rate = f64::NAN;
        assert_eq!(score_provider(&p, 100.0), 0.0);

        // 极端延迟差时 latency_factor 比值 clamp 到 10
        let mut p = provider(r#"["gpt-4"]"#, "");
        p.latency_ms = 1.0;
        assert_eq!(score_provider(&p, 10_000.0), 10.0 * 10.0 * 1.0 * 1.0 * 1.0);
    }

    #[test]
    fn weighted_pick_survives_poisoned_fields() {
        // latency/weight 为 inf/NaN 时选路不得 panic
        let mut p = provider(r#"["gpt-4"]"#, "");
        p.latency_ms = f64::INFINITY;
        p.weight = f64::NAN;
        let picked = weighted_pick(&[&p]);
        assert!(picked.is_some());
    }

    #[test]
    fn pinned_usable_rejects_bad_pin() {
        let cipher = crate::crypto::KeyCipher::from_secret("test-cipher");
        let mut p = provider(r#"["gpt-4"]"#, "");
        let exclude = HashSet::new();
        // 明文密钥:可解,健康即可用
        assert!(pinned_usable(&p, &exclude, &cipher));
        p.health_status = "degraded".into();
        assert!(pinned_usable(&p, &exclude, &cipher));
        p.health_status = "unhealthy".into();
        assert!(!pinned_usable(&p, &exclude, &cipher));
        // 密文解不开(enc 前缀但非本密钥加密)⇒ 钉不可用
        p.health_status = "healthy".into();
        p.api_key = "enc:v1:bm90LXZhbGlk".into();
        assert!(!pinned_usable(&p, &exclude, &cipher));
        p.api_key = "k".into();
        let mut exclude = HashSet::new();
        exclude.insert("p".into());
        assert!(!pinned_usable(&p, &exclude, &cipher));
    }

    // DB 行为断言(EMA 写库、亲和钉住、快照失效)在 aikun-store 的单测里;
    // 本文件保留纯函数测试,端到端行为由 e2e 覆盖。

    #[test]
    fn affinity_mode_roundtrip() {
        set_affinity_mode(AffinityMode::Hard);
        assert_eq!(affinity_mode(), AffinityMode::Hard);
        set_affinity_mode(AffinityMode::None);
        assert_eq!(affinity_mode(), AffinityMode::None);
        set_affinity_mode(AffinityMode::Soft);
        assert_eq!(affinity_mode(), AffinityMode::Soft);
    }

    #[test]
    fn cost_factor_prefers_high_credit_subscription() {
        set_prefer_free_quota(true);
        let mut p = provider(r#"["gpt-4"]"#, "");
        p.channel_kind = "workbuddy".into();
        p.credit_balance = Some(800.0);
        assert!(cost_factor(&p) > 1.0);
        p.credit_balance = Some(50.0);
        assert_eq!(cost_factor(&p), 1.0);
        set_prefer_free_quota(false);
        p.credit_balance = Some(800.0);
        assert_eq!(cost_factor(&p), 1.0);
    }

    #[test]
    fn cost_factor_ignores_non_subscription() {
        set_prefer_free_quota(true);
        let mut p = provider(r#"["gpt-4"]"#, "");
        p.channel_kind = "openai".into();
        p.credit_balance = Some(1000.0);
        assert_eq!(cost_factor(&p), 1.0);
    }
}
