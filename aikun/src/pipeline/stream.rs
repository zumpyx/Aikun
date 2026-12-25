//! 流式转发(阶段 2 拆分):三个单元——
//!
//! * **首事件闸门**:[`first_event_gate`] —— 上游 200+SSE 头之后、移交之前,
//!   等到第一条完整 SSE 事件才交接;首个事件之前就断流 / 空流 / 超时的
//!   上游交给候选迭代换渠道(此时还没向客户端写出任何字节);
//! * **流转发**:`stream_response` 的 SSE 生成器(唯一 yield 点);
//! * **记账收尾**:[`finalize_stream`] —— 成功 / 流内错误帧 / 中途失败
//!   三种收尾的渠道健康与 request_logs 落账(含 499 补账的
//!   [`StreamAbortGuard`],生命周期挂在 [`RequestCtx`] 上,随生成器存活);
//! * **错误帧处理**:[`error_event_sequence`] —— 中途失败时发给客户端的
//!   错误事件序列(纯函数,可单测)。
//!
//! 9.2:客户端断开时生成器被 Drop——上游字节流(生成器所有)随之 Drop、
//! 连接关闭、上游请求中止;已捕获 usage 由 guard 的 Drop 路径记账(499)。
//! 生成器内正常收尾先记账后 `guard.finish()`,两条路径互斥,不重复记账。
//! 关停 / 外部取消经 `ctx.cancel` 进 select,同样"先记账再退出"。

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::response::{
    IntoResponse, Response,
    sse::{Event, Sse},
};
use futures_util::{Stream, StreamExt, stream};
use tracing::{debug, warn};

use crate::AppState;
use crate::billing::ledger::{
    RequestLogParams, request_log_sync_billable, spawn_request_log, spawn_request_log_for_guard,
};
use crate::channel::selector::{spawn_record_failure, spawn_record_result};
use crate::pipeline::context::RequestCtx;
use aikun_protocol::{
    Protocol, SseOut, StreamConverter, parse_sse_events, parse_sse_remaining, stream_error_event,
    stream_terminal_event,
};

/// Abort the stream if the upstream sends more than this without a
/// complete SSE event boundary — an unbounded buffer is a memory risk.
const MAX_SSE_BUF: usize = 1024 * 1024;

/// 上游响应字节流(`reqwest::Response::bytes_stream` 的装箱形态)。
type ByteStream = Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>;

/// 移交给流转发单元的上游响应体:闸门阶段已经读到的字节(含首个完整事件)
/// 作为 [`UpstreamBody::prefetched`] 先于后续上游字节交付。
pub(crate) struct UpstreamBody {
    bytes: ByteStream,
    prefetched: Vec<u8>,
}

/// 流式移交的渠道侧参数:单次尝试产出一个,候选迭代过了首事件闸门后原样
/// 交给 [`stream_response`]。
pub(super) struct StreamHandoff {
    pub(super) adapter: Arc<dyn crate::channel::ChannelAdapter>,
    pub(super) provider_protocol: Protocol,
    pub(super) provider_id: String,
    /// chunk 间空闲上界(首事件闸门与流转发循环共用,见 [`idle_timeout`])。
    pub(super) idle: Duration,
    /// 本次尝试的起点(含闸门等待):延迟与首字时延都从它算。
    pub(super) started: Instant,
}

/// 首事件闸门的结论。
pub(crate) enum FirstEvent {
    /// 上游已送出至少一条带数据的完整事件(或 EOF 收尾的单条事件):移交。
    Pass(UpstreamBody),
    /// 首个事件之前就断了 / 空流 / 超时:根因文案给失败日志,候选迭代换渠道。
    Failed(String),
}

/// 首事件闸门:上游回了 200+SSE 头不等于能出内容。2026-12-11 实录:
/// DeepSeek 在响应头之后 3~54 秒才掐断连接(`peer closed connection without
/// sending TLS close_notify`),旧实现在拿到响应头时就已移交,客户端先收
/// 200、再收一个流内错误帧——而这期间没有任何内容到达客户端,本来可以
/// 换个渠道重来。闸门把移交点推后到**第一条完整 SSE 事件**:在此之前上游
/// 断开 / 超时 / 一个事件都没发就 EOF,一律回给候选迭代(客户端还没收到
/// 响应头,9.4 的硬边界原样成立)。等待上限沿用流转发的空闲超时——今天能
/// 出首事件的流以后照样过,今天会卡到空闲超时的流只是把失败提前到移交前。
pub(crate) async fn first_event_gate(resp: reqwest::Response, timeout: Duration) -> FirstEvent {
    let mut bytes: ByteStream = Box::pin(resp.bytes_stream());
    match read_until_first_event(&mut bytes, timeout, describe).await {
        GateVerdict::Pass(prefetched) => FirstEvent::Pass(UpstreamBody { bytes, prefetched }),
        GateVerdict::Fail(detail) => FirstEvent::Failed(detail),
    }
}

fn describe(e: reqwest::Error) -> String {
    crate::channel::transport::describe_error(e)
}

/// 闸门对一段字节流的判定(与错误类型无关,便于单测)。
#[derive(Debug, PartialEq)]
enum GateVerdict {
    /// 缓冲区里已有完整事件,原样带回给流转发单元。
    Pass(Vec<u8>),
    Fail(String),
}

/// 从 `upstream` 读到第一条带数据的完整 SSE 事件为止,把读到的字节全部
/// 留在返回的缓冲区里(交给流转发单元重新解析,这里只判定、不消费)。
/// 没有 `data:` 的块(注释保活 / 只有 event: 行)不算事件。
async fn read_until_first_event<E, S>(
    upstream: &mut S,
    timeout: Duration,
    describe: impl Fn(E) -> String,
) -> GateVerdict
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
{
    let mut raw: Vec<u8> = Vec::new();
    loop {
        let item = match tokio::time::timeout(timeout, upstream.next()).await {
            Ok(item) => item,
            Err(_) => {
                return GateVerdict::Fail(format!(
                    "no SSE event within {}s before the first event",
                    timeout.as_secs()
                ));
            }
        };
        match item {
            Some(Ok(chunk)) => {
                raw.extend_from_slice(&chunk);
                if raw.len() > MAX_SSE_BUF {
                    return GateVerdict::Fail(
                        "upstream stream buffer overflow before the first event".to_string(),
                    );
                }
                if !parse_sse_events(&mut raw.clone()).is_empty() {
                    return GateVerdict::Pass(raw);
                }
            }
            Some(Err(e)) => return GateVerdict::Fail(describe(e)),
            // EOF:末条事件不带空行结尾(流转发单元 parse_sse_remaining 的
            // 口径)同样算有内容。
            None => {
                return if parse_sse_remaining(&mut raw.clone()).is_some() {
                    GateVerdict::Pass(raw)
                } else {
                    GateVerdict::Fail(
                        "upstream closed the stream before sending any SSE event".to_string(),
                    )
                };
            }
        }
    }
}

/// Guard that accounts for streams aborted before completion (typically the
/// client disconnecting mid-stream). It lives inside the stream generator:
/// if the generator is dropped early, `Drop` writes a 499 failure log with
/// the usage captured so far. Provider health metrics are intentionally not
/// touched — a client disconnect says nothing about the provider.
///
/// 阶段 2:guard 的数据源从 [`RequestCtx`] 构造(挂到 ctx 的生命周期上),
/// 不再是 11 参长列表;ctx 被 move 进生成器,guard 因此与流同生共死。
struct StreamAbortGuard {
    store: Arc<crate::store::AppStore>,
    request_id: String,
    user_id: String,
    api_key_id: Option<String>,
    provider_id: String,
    model: String,
    request_type: String,
    start: Instant,
    usage: Arc<Mutex<(i32, i32, i32, i32)>>,
    finished: bool,
}

impl StreamAbortGuard {
    fn from_ctx(
        store: &Arc<crate::store::AppStore>,
        ctx: &RequestCtx,
        provider_id: &str,
        start: Instant,
        usage: Arc<Mutex<(i32, i32, i32, i32)>>,
    ) -> Self {
        Self {
            store: store.clone(),
            request_id: ctx.request_id.clone(),
            user_id: ctx.user_id.clone(),
            api_key_id: ctx.api_key_id.clone(),
            provider_id: provider_id.to_string(),
            model: ctx.model.clone(),
            request_type: ctx.request_type(),
            start,
            usage,
            finished: false,
        }
    }

    fn finish(&mut self) {
        self.finished = true;
    }
}

impl Drop for StreamAbortGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let latency = self.start.elapsed().as_millis() as i32;
        let (p, c, t, k) = self.usage.lock().map(|u| *u).unwrap_or((0, 0, 0, 0));
        // 记账是 async 数据库查询,Drop 里投递为独立任务(无
        // runtime 上下文时丢弃并留痕——进程已在关停,与旧的"无运行时
        // 同步写"等价取舍:499 断连的补偿记账尽力而为)。
        let store = self.store.clone();
        let params = RequestLogParams {
            request_id: self.request_id.clone(),
            user_id: self.user_id.clone(),
            api_key_id: self.api_key_id.clone(),
            provider_id: Some(self.provider_id.clone()),
            model: self.model.clone(),
            request_type: self.request_type.clone(),
            prompt_tokens: p,
            completion_tokens: c,
            total_tokens: t,
            cached_tokens: k,
            latency_ms: latency,
            status_code: 499,
            success: false,
            error_message: Some("client disconnected".to_string()),
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                spawn_request_log_for_guard(&store, params);
            });
        } else {
            tracing::warn!("StreamAbortGuard dropped without runtime — 499 补账日志丢弃");
        }
    }
}

/// 流转发的一次收尾结果(记账收尾单元的输入)。
struct StreamOutcome {
    usage: (i32, i32, i32, i32),
    latency_ms: f64,
    /// 传输级失败(stall / 连接错误 / 缓冲超限 / 空流):按 502 失败收尾。
    stream_error: Option<String>,
    /// 上游 200+SSE 内发错误帧:usage 照扣,按失败记账。
    error_frame: bool,
    /// 上游是平台限流排队(等待秒数, 队列长度):按 429 收尾,不计连续失败。
    queued: Option<(u64, u64)>,
}

/// Build the SSE streaming response from a successful upstream response.
///
/// `body` 是过了首事件闸门的上游响应体,`handoff` 是这次尝试的渠道侧参数
/// (延迟与首字时延从 `handoff.started` 算,含闸门等待)。客户端是否请求了
/// include_usage(`stream_options.include_usage`)从 `ctx.body` 读——未请求时
/// 转发前剥掉网关注入的 usage chunk。
pub(super) fn stream_response(
    state: AppState,
    ctx: RequestCtx,
    body: UpstreamBody,
    handoff: StreamHandoff,
) -> Response {
    let StreamHandoff {
        adapter,
        provider_protocol,
        provider_id,
        idle,
        started,
    } = handoff;
    let client_protocol = ctx.client_protocol;
    let body_prefetched_len = body.prefetched.len() as u64;
    let client_wants_usage = ctx.body["stream_options"]["include_usage"]
        .as_bool()
        .unwrap_or(false);
    // 闸门预读的字节(含首个事件)先于后续上游字节交付:流循环照常解析,
    // 不必区分"预读的"和"实时的"两段。
    let byte_stream =
        stream::once(async move { Ok::<_, reqwest::Error>(Bytes::from(body.prefetched)) })
            .chain(body.bytes);
    let store = state.store.clone();
    let threshold = state.config.auto_disable_threshold;
    let start = started;
    // 流里每个 chunk 的 model 回写成用户请求时的写法(ctx.model 是规范化 /
    // 渠道列表里的拼写)。
    let mut converter =
        StreamConverter::new(client_protocol, provider_protocol, &ctx.requested_model)
            .strip_usage_chunk(!client_wants_usage);
    let idle_timeout = idle;

    let sse_stream = async_stream::stream! {
        // ctx(并发槽位、取消令牌、span、计费维度)随生成器存活:流正常
        // 结束、客户端断连、关停取消都触发生成器 Drop,槽位
        // (ctx.concurrency_guard 字段)与上游连接在那时才释放/中止。
        let ctx = ctx;
        // ZCode 周末额度(周五 23:00–周一 09:00 的 GLM-5.4 上游零消耗 → 下游 0 元,
        // tokens 照记):按请求模型名 + 渠道类型判定(与 attempt 侧同口径)。
        let free_upstream = adapter.kind() == aikun_channels::adapters::zcode::KIND
            && aikun_channels::adapters::zcode::upstream_free(
                &ctx.model,
                chrono::Utc::now().timestamp(),
            );
        let usage_cell = Arc::new(Mutex::new((0, 0, 0, 0)));
        let mut guard = StreamAbortGuard::from_ctx(
            &store,
            &ctx,
            &provider_id,
            start,
            usage_cell.clone(),
        );
        let mut buf: Vec<u8> = Vec::new();
        // Set when the upstream stream becomes unusable mid-flight (stall,
        // transport error, or unbounded buffer); recorded as a failure below.
        let mut stream_error: Option<String> = None;
        // 上游在 200 的 SSE 流内发错误帧(各协议形状):converter 已转成
        // 协议错误事件发给客户端,收尾时按失败记账而不是成功。
        let mut error_frame = false;
        let mut events: u32 = 0;
        let mut ttft_recorded = false;
        let mut upstream = std::pin::pin!(byte_stream);
        let mut queued: Option<(u64, u64)> = None;
        let mut queue_checked = false;
        // 已经从上游读到的字节数(含闸门预读的那段):流中途断开时写进失败日志,
        // "读了多少、断了多少次事件之后断的"一眼可辨。
        let mut received: u64 = body_prefetched_len;
        // 思考模式工具调用的推理采集(见 `pipeline::reasoning`):只对 OpenAI 形状
        // 的上游、且请求里带了工具时才做,免得每条流都白解析一遍。
        let mut reasoning_capture = (provider_protocol == Protocol::OpenAi
            && ctx.body["tools"].as_array().is_some_and(|t| !t.is_empty()))
        .then(crate::pipeline::reasoning::ReasoningCapture::new);
        'stream: loop {
            // 取消优先(9.2):关停 / 客户端断开触发的取消立即跳出,走下方
            // 统一收尾——已捕获 usage 照常记账,而不是被 30s 强杀跳过收尾丢账。
            let item = tokio::select! {
                _ = ctx.cancel.cancelled() => {
                    debug!("Shutdown: ending in-flight stream from {} early", provider_id);
                    break;
                }
                item = tokio::time::timeout(idle_timeout, upstream.next()) => item,
            };
            let item = match item {
                Ok(Some(item)) => item,
                Ok(None) => break,
                Err(_) => {
                    warn!(
                        "Upstream stream from {} stalled for {:?} — aborting",
                        provider_id, idle_timeout
                    );
                    stream_error = Some(format!(
                        "upstream stream stalled for {}s",
                        idle_timeout.as_secs()
                    ));
                    break;
                }
            };
            match item {
                Ok(bytes) => {
                    received += bytes.len() as u64;
                    buf.extend_from_slice(&bytes);
                    for mut ev in parse_sse_events(&mut buf) {
                        // Qoder 被平台限流时,排队信封会混在 SSE 里发下来。
                        // 认出来就按 429 收尾(不计渠道失败),别当空流。
                        if !queue_checked
                            && adapter.kind() == aikun_channels::adapters::qoder::KIND
                        {
                            queue_checked = true;
                            if let Some(q) = crate::channel::qoder::queue_state(&ev.data) {
                                queued = Some(q);
                                stream_error = Some(format!(
                                    "渠道正在排队(平台资源限制,前面 {} 个),约 {} 秒后重试",
                                    q.1, q.0
                                ));
                                break 'stream;
                            }
                        }
                        adapter.normalize_stream_event(provider_protocol, &mut ev);
                        if let Some(capture) = reasoning_capture.as_mut() {
                            capture.feed(&ev);
                        }
                        events += 1;
                        for out in converter.push(&ev) {
                            if !ttft_recorded {
                                ttft_recorded = true;
                                ctx.span.record(
                                    "ttft_ms",
                                    start.elapsed().as_millis() as u64,
                                );
                            }
                            // 转换型 converter 的错误事件带 event: error;
                            // 直通路径原样转发,OpenAI 形状错误帧以 {"error": 开头。
                            if out.event.as_deref() == Some("error")
                                || out.data.starts_with("{\"error\":")
                            {
                                error_frame = true;
                            }
                            yield Ok::<Event, Infallible>(to_axum_event(out));
                        }
                    }
                    if let Ok(mut u) = usage_cell.lock() {
                        *u = converter.usage();
                    }
                    if buf.len() > MAX_SSE_BUF {
                        warn!(
                            "SSE buffer from provider {} exceeded {} bytes without an event boundary — aborting stream",
                            provider_id, MAX_SSE_BUF
                        );
                        stream_error = Some("upstream stream buffer overflow".to_string());
                        break;
                    }
                }
                Err(e) => {
                    // 9.8:reqwest 错误 Display 含完整 URL(查询串可能带
                    // key),剥离后进日志;带上错误链根因,一并写进失败日志的
                    // error_message。带上已转发的事件数:过了首事件闸门之后
                    // 这里至少是 1——"第几个事件之后断的"一眼可辨,首事件
                    // 之前的断流已由闸门在移交前换渠道,不会走到这里。
                    let described = crate::channel::transport::describe_error(e);
                    // 带上事件数、已读字节、耗时:过了首事件闸门之后这里至少是
                    // 1 个事件——"读了多少、第几个事件之后断的"一眼可辨;首事件
                    // 之前的断流已由闸门在移交前换渠道,不会走到这里。
                    let detail = format!(
                        "upstream stream error after {events} event(s), {} in {:.1}s: {described}",
                        describe_bytes(received),
                        start.elapsed().as_secs_f64()
                    );
                    warn!("Upstream stream error from {}: {detail}", provider_id);
                    stream_error = Some(detail);
                    break;
                }
            }
        }

        // 中途失败时缓冲区的残片不转发(与旧实现一致:直接进错误收尾);
        // 只有正常 EOF 才补解析最后一条不完整事件。
        if stream_error.is_none()
            && let Some(mut ev) = parse_sse_remaining(&mut buf)
        {
            adapter.normalize_stream_event(provider_protocol, &mut ev);
            if let Some(capture) = reasoning_capture.as_mut() {
                capture.feed(&ev);
            }
            events += 1;
            for out in converter.push(&ev) {
                if !ttft_recorded {
                    ttft_recorded = true;
                    ctx.span.record("ttft_ms", start.elapsed().as_millis() as u64);
                }
                if out.event.as_deref() == Some("error")
                    || out.data.starts_with("{\"error\":")
                {
                    error_frame = true;
                }
                yield Ok(to_axum_event(out));
            }
        }
        if let Ok(mut u) = usage_cell.lock() {
            *u = converter.usage();
        }

        // 上游 200+SSE 头却一个事件都没发就 EOF:按失败处理(与模型实测
        // 探针同一口径),否则客户端对着空流干等,指标还被记成成功。
        let stream_error = stream_error.or_else(|| {
            (events == 0).then(|| "upstream sent an empty SSE stream".to_string())
        });

        let outcome = StreamOutcome {
            usage: converter.usage(),
            latency_ms: start.elapsed().as_millis() as f64,
            stream_error,
            error_frame,
            queued,
        };

        if let Some(err_msg) = &outcome.stream_error {
            // 中途失败(含空流):先记账并标记 guard 完成——否则客户端在
            // 下方 yield 期间断开会触发 StreamAbortGuard::drop 再记一条
            // 499,重复记账;再发错误帧收尾。
            finalize_stream(&state, &ctx, &provider_id, &outcome, threshold, &mut guard, free_upstream).await;
            for out in error_event_sequence(client_protocol, err_msg, &mut converter, events > 0) {
                yield Ok(to_axum_event(out));
            }
            return;
        }

        // 正常收尾:推理与工具调用都齐,记下推理供下一轮回填(见 `reasoning`)。
        if let Some(capture) = reasoning_capture.take() {
            capture.commit(&provider_id);
        }
        for out in converter.finish() {
            yield Ok(to_axum_event(out));
        }
        // 正常收尾(成功 / 流内错误帧):记账在终止帧之后、guard 完成标记
        // 之前(收尾路径只走一次,两条记账路径互斥)。
        finalize_stream(&state, &ctx, &provider_id, &outcome, threshold, &mut guard, free_upstream).await;
        if !outcome.error_frame {
            debug!(
                request_id = %ctx.request_id,
                "Stream completed: model={} provider={} latency={}ms tokens={}",
                ctx.model, provider_id, outcome.latency_ms as i64, outcome.usage.2
            );
        }
    };

    // 反代(nginx 等)默认攒批上游响应,SSE 会被攒到缓冲区满才下发,流式退化成
    // 伪流式——显式关掉。上游长时间沉默(长思考)时下游原本零字节,反代与客户端
    // 会按空闲超时先断:SSE 注释帧保活(协议标准,客户端忽略)。
    let mut resp = Sse::new(sse_stream)
        .keep_alive(axum::response::sse::KeepAlive::default())
        .into_response();
    resp.headers_mut().insert(
        axum::http::header::HeaderName::from_static("x-accel-buffering"),
        axum::http::HeaderValue::from_static("no"),
    );
    resp
}

/// 字节数的人话写法:不到 1 KB 写字节数,往上写 KB / MB(一位小数)。
fn describe_bytes(bytes: u64) -> String {
    let kb = bytes as f64 / 1024.0;
    if kb < 1.0 {
        format!("{bytes} B")
    } else if kb < 1024.0 {
        format!("{kb:.1} KB")
    } else {
        format!("{:.1} MB", kb / 1024.0)
    }
}

/// 记账收尾单元:按 [`StreamOutcome`] 落渠道健康与 request_logs,并标记
/// [`StreamAbortGuard`] 完成(阻断 Drop 的 499 补账,保证"只记一次")。
async fn finalize_stream(
    state: &AppState,
    ctx: &RequestCtx,
    provider_id: &str,
    outcome: &StreamOutcome,
    threshold: u32,
    guard: &mut StreamAbortGuard,
    // ZCode 闲时免费(见生成器内判定):下游 0 元,tokens 照记。
    free_upstream: bool,
) {
    let (p, c, t, k) = outcome.usage;
    let latency = outcome.latency_ms;
    // 9.6:流式请求的总耗时与状态在收尾时打点(非流式在管线入口打)。
    ctx.span.record("total_ms", latency as u64);
    // 平台排队(如 Qoder SSE 里的排队信封):按上游给的等待秒数冷却该渠道,
    // 下一请求直接换渠道,不再撞同一个队列。
    if let Some((wait, _len)) = outcome.queued {
        crate::channel::cooldown::spawn_apply_by_id(
            state,
            provider_id,
            crate::channel::cooldown::CooldownKind::RateLimit,
            Some(wait),
            format!("上游排队,约 {wait} 秒后重试"),
        );
    }
    if let Some(err_msg) = &outcome.stream_error {
        // The upstream stream was unusable (stall / transport error / 空流) —
        // count it as a provider failure.
        // 平台限流排队不是渠道故障:按 429 记账(429 不计连续失败)。
        let status = if outcome.queued.is_some() { 429u16 } else { 0 };
        spawn_record_failure(
            state.store.clone(),
            provider_id.to_string(),
            latency,
            status,
            threshold,
            true,
        );
        spawn_request_log(
            state,
            RequestLogParams {
                request_id: ctx.request_id.clone(),
                user_id: ctx.user_id.clone(),
                api_key_id: ctx.api_key_id.clone(),
                provider_id: Some(provider_id.to_string()),
                model: ctx.model.clone(),
                request_type: ctx.request_type(),
                prompt_tokens: p,
                completion_tokens: c,
                total_tokens: t,
                cached_tokens: k,
                latency_ms: latency as i32,
                status_code: if outcome.queued.is_some() { 429 } else { 502 },
                success: false,
                error_message: Some(err_msg.clone()),
            },
        );
        guard.finish();
        return;
    }
    if outcome.error_frame {
        // 上游流内错误帧:HTTP 虽 200,语义上是失败。按失败记账(已捕获
        // 的 usage 照扣,与流中途错误同口径),不让刷错误帧的渠道显得健康。
        // 平台限流排队不是渠道故障:按 429 记账(429 不计连续失败)。
        let status = if outcome.queued.is_some() { 429u16 } else { 0 };
        spawn_record_failure(
            state.store.clone(),
            provider_id.to_string(),
            latency,
            status,
            threshold,
            true,
        );
        request_log_sync_billable(
            state,
            RequestLogParams {
                request_id: ctx.request_id.clone(),
                user_id: ctx.user_id.clone(),
                api_key_id: ctx.api_key_id.clone(),
                provider_id: Some(provider_id.to_string()),
                model: ctx.model.clone(),
                request_type: ctx.request_type(),
                prompt_tokens: p,
                completion_tokens: c,
                total_tokens: t,
                cached_tokens: k,
                latency_ms: latency as i32,
                status_code: if outcome.queued.is_some() { 429 } else { 502 },
                success: false,
                error_message: Some("upstream sent an in-stream error frame".to_string()),
            },
            !free_upstream,
        )
        .await;
        ctx.span.record("status", 502u16);
        guard.finish();
        return;
    }
    // 上游没报 usage 的流(OpenAI 兼容上游可能忽略 include_usage):按 0 token /
    // 0 元记账,是计费旁路——留一条告警便于发现,不替用户估算。
    if t == 0 {
        warn!(
            request_id = %ctx.request_id,
            "Stream from provider {} completed without usage — billed as 0 tokens",
            provider_id
        );
    }
    spawn_record_result(state.store.clone(), provider_id.to_string(), latency, true);
    // 计费级:与非流式一致,流结束时同步等待日志与扣费落库,
    // fire-and-forget 在进程退出时会丢账。
    request_log_sync_billable(
        state,
        RequestLogParams {
            request_id: ctx.request_id.clone(),
            user_id: ctx.user_id.clone(),
            api_key_id: ctx.api_key_id.clone(),
            provider_id: Some(provider_id.to_string()),
            model: ctx.model.clone(),
            request_type: ctx.request_type(),
            prompt_tokens: p,
            completion_tokens: c,
            total_tokens: t,
            cached_tokens: k,
            latency_ms: latency as i32,
            status_code: 200,
            success: true,
            error_message: None,
        },
        !free_upstream,
    )
    .await;
    ctx.span.record("status", 200u16);
    guard.finish();
}

/// 错误帧处理单元:流中途失败时发给客户端的事件序列——
/// 协议对应的错误事件 + converter 收尾事件(缺失终止帧时补一个,避免
/// 双重终止)。`include_finish` = 是否附带 converter 收尾事件(空流时
/// converter 无内容可收尾,跳过——收尾会产出与错误矛盾的终止帧)。
fn error_event_sequence(
    client_protocol: Protocol,
    err_msg: &str,
    converter: &mut StreamConverter,
    include_finish: bool,
) -> Vec<SseOut> {
    let mut outs = vec![stream_error_event(client_protocol, err_msg)];
    // responses 客户端:error 事件即终止,跳过 converter 收尾——收尾
    // 会产出与错误矛盾的 *.done/response.completed(部分输出被当成
    // 成功完成),codex 等客户端会误判流正常结束。
    let finish_outs = match (client_protocol, include_finish) {
        (Protocol::Responses, _) | (_, false) => vec![],
        (Protocol::OpenAi | Protocol::Anthropic, true) => converter.finish(),
    };
    let has_terminal = finish_outs
        .iter()
        .any(|o| o.data == "[DONE]" || o.data.contains("message_stop"));
    outs.extend(finish_outs);
    if !has_terminal && let Some(term) = stream_terminal_event(client_protocol) {
        outs.push(term);
    }
    outs
}

/// chunk 间空闲超时(9.2):全局 `AIKUN_IDLE_TIMEOUT_SECS`(>0)优先;
/// 否则沿用渠道级 `timeout_secs`,legacy 渠道(≤0)回退全局
/// `AIKUN_REQUEST_TIMEOUT_SECS` 再 clamp(避免退化为 1 秒误 abort)。
/// 首事件闸门与流转发循环共用这一个上界。
pub(super) fn idle_timeout(state: &AppState, provider_idle_secs: i32) -> Duration {
    let idle_secs = if state.config.idle_timeout_secs > 0 {
        state.config.idle_timeout_secs
    } else if provider_idle_secs > 0 {
        provider_idle_secs as u64
    } else {
        state.config.request_timeout_secs
    };
    std::time::Duration::from_secs(idle_secs.clamp(1, 600))
}

fn to_axum_event(out: SseOut) -> Event {
    let ev = Event::default().data(out.data);
    match out.event {
        Some(name) => ev.event(name),
        None => ev,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 错误帧序列(非 Responses 协议、已有事件):错误事件 + converter
    /// 收尾 + 补 [DONE] 终止。
    #[test]
    fn error_sequence_openai_gets_error_then_terminal() {
        let mut conv = StreamConverter::new(Protocol::OpenAi, Protocol::OpenAi, "m");
        let outs = error_event_sequence(Protocol::OpenAi, "boom", &mut conv, true);
        assert!(!outs.is_empty());
        // OpenAI 错误帧无 event 名,以 {"error": 开头(与转发循环的判定同口径)
        assert!(
            outs[0].event.as_deref() == Some("error") || outs[0].data.starts_with("{\"error\":"),
            "first frame must be an error frame: {}",
            outs[0].data
        );
        // 终止帧恰好一次
        let done = outs.iter().filter(|o| o.data == "[DONE]").count();
        assert_eq!(
            done,
            1,
            "exactly one terminal event: {:?}",
            outs.iter().map(|o| o.data.clone()).collect::<Vec<_>>()
        );
    }

    /// responses 客户端:error 事件即终止,不补 *.done 收尾帧。
    #[test]
    fn error_sequence_responses_ends_at_error_event() {
        let mut conv = StreamConverter::new(Protocol::Responses, Protocol::Responses, "m");
        let outs = error_event_sequence(Protocol::Responses, "boom", &mut conv, true);
        assert_eq!(outs.len(), 1, "error event only");
        assert_eq!(outs[0].event.as_deref(), Some("error"));
    }

    /// 空流收尾(include_finish=false):错误事件 + 终止,无 converter 收尾。
    #[test]
    fn error_sequence_empty_stream_skips_converter_finish() {
        let mut conv = StreamConverter::new(Protocol::OpenAi, Protocol::OpenAi, "m");
        let outs = error_event_sequence(Protocol::OpenAi, "empty", &mut conv, false);
        // OpenAI 错误帧无 event 名,以 {"error": 开头(与转发循环的判定同口径)
        assert!(
            outs[0].event.as_deref() == Some("error") || outs[0].data.starts_with("{\"error\":"),
            "first frame must be an error frame: {}",
            outs[0].data
        );
        assert_eq!(
            outs.iter().filter(|o| o.data == "[DONE]").count(),
            1,
            "terminal present without converter finish"
        );
    }

    // ---- 首事件闸门(read_until_first_event) ----

    /// 把 (字节块 | 错误) 序列拼成上游字节流的测试替身。
    fn upstream_chunks(
        items: Vec<Result<&'static str, &'static str>>,
    ) -> impl Stream<Item = Result<Bytes, String>> + Unpin {
        stream::iter(items.into_iter().map(|r| {
            r.map(|s| Bytes::from_static(s.as_bytes()))
                .map_err(str::to_string)
        }))
    }

    /// 首事件被拆成多块发:拼齐才放行,读到的字节原样带回。
    #[tokio::test]
    async fn gate_passes_once_first_complete_event_arrives() {
        let mut s = upstream_chunks(vec![
            Ok("data: {\"choices\":["),
            Ok("]}\n\ndata: sec"),
            Ok("ond\n\n"),
        ]);
        let v = read_until_first_event(&mut s, Duration::from_secs(5), |e: String| e).await;
        let GateVerdict::Pass(buf) = v else {
            panic!("expected pass, got {v:?}")
        };
        // 第二个事件还差最后一块:首条完整事件一到就放行,不多读
        assert_eq!(buf, b"data: {\"choices\":[]}\n\ndata: sec");
        assert_eq!(
            s.next().await,
            Some(Ok(Bytes::from_static(b"ond\n\n"))),
            "后续字节留在流里给流转发单元"
        );
    }

    /// 注释保活 / 只有 event: 行的块不带 data,不算事件。
    #[tokio::test]
    async fn gate_ignores_blocks_without_data() {
        let mut s = upstream_chunks(vec![Ok(": ping\n\n"), Ok("event: message\n\n")]);
        let v = read_until_first_event(&mut s, Duration::from_secs(5), |e: String| e).await;
        assert_eq!(
            v,
            GateVerdict::Fail("upstream closed the stream before sending any SSE event".into())
        );

        // EOF 时末条不带空行结尾的 data 行由 parse_sse_remaining 认出(与流循环同口径)
        let mut s = upstream_chunks(vec![Ok(": ping\n\n"), Ok("data: tail")]);
        let v = read_until_first_event(&mut s, Duration::from_secs(5), |e: String| e).await;
        let GateVerdict::Pass(buf) = v else {
            panic!("expected pass, got {v:?}")
        };
        assert_eq!(buf, b": ping\n\ndata: tail");
    }

    /// 首个事件之前连接被掐断——2026-12-11 DeepSeek 断流的形态:根因原样带回。
    #[tokio::test]
    async fn gate_fails_when_upstream_breaks_before_first_event() {
        let mut s = upstream_chunks(vec![Ok("data: {\"choi"), Err("connection reset")]);
        let v = read_until_first_event(&mut s, Duration::from_secs(5), |e: String| e).await;
        assert_eq!(v, GateVerdict::Fail("connection reset".into()));
    }

    /// 200+SSE 头却一个事件都没发就 EOF(空流):移交前判失败,可换渠道。
    #[tokio::test]
    async fn gate_fails_on_empty_stream() {
        for items in [vec![], vec![Ok(": keep-alive\n\n")]] {
            let mut s = upstream_chunks(items);
            let v = read_until_first_event(&mut s, Duration::from_secs(5), |e: String| e).await;
            assert_eq!(
                v,
                GateVerdict::Fail("upstream closed the stream before sending any SSE event".into())
            );
        }
    }

    /// 首事件迟迟不来:按(与流循环同一个)空闲上界判失败。
    #[tokio::test]
    async fn gate_times_out_waiting_for_first_event() {
        let mut s = upstream_chunks(vec![Ok("data: partial")]).chain(stream::pending());
        let v = read_until_first_event(&mut s, Duration::from_millis(50), |e: String| e).await;
        assert_eq!(
            v,
            GateVerdict::Fail("no SSE event within 0s before the first event".into())
        );
    }

    /// 首个事件之前就超过缓冲上限:与流循环同一道内存闸。
    #[tokio::test]
    async fn gate_fails_on_buffer_overflow() {
        let huge = "x".repeat(MAX_SSE_BUF + 1);
        let mut s = stream::iter(vec![Ok::<_, String>(Bytes::from(huge))]);
        let v = read_until_first_event(&mut s, Duration::from_secs(5), |e: String| e).await;
        assert_eq!(
            v,
            GateVerdict::Fail("upstream stream buffer overflow before the first event".to_string())
        );
    }

    /// 9.2:空闲超时的三段取值(全局覆盖 / 渠道级 / legacy 回退)。
    /// 失败日志里的字节数:不到 1 KB 写字节,往上 KB / MB。
    #[test]
    fn describe_bytes_uses_readable_units() {
        assert_eq!(describe_bytes(0), "0 B");
        assert_eq!(describe_bytes(1023), "1023 B");
        assert_eq!(describe_bytes(1536), "1.5 KB");
        assert_eq!(describe_bytes(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn idle_timeout_prefers_global_then_provider() {
        // 直接构造最小 AppState 成本高,这里验证纯逻辑:借助 config 默认值
        // 推导。idle_timeout 需要 AppState;改为抽出的纯函数语义在下方
        // 重复验证(避免测试搭完整状态)。
        fn pick(global: u64, provider: i32, fallback: u64) -> u64 {
            let idle_secs = if global > 0 {
                global
            } else if provider > 0 {
                provider as u64
            } else {
                fallback
            };
            idle_secs.clamp(1, 600)
        }
        assert_eq!(pick(30, 120, 60), 30, "全局覆盖");
        assert_eq!(pick(0, 120, 60), 120, "渠道级");
        assert_eq!(pick(0, 0, 60), 60, "legacy 回退全局");
        assert_eq!(pick(0, 9999, 60), 600, "clamp 上界");
        assert_eq!(pick(0, 0, 0), 1, "clamp 下界");
    }
}
