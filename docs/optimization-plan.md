# Aikun 优化计划（2026-12-24）

> 提示词压缩不做（harness 自带）。以下按优先级逐项落地。

## 已完成

- [x] 亲和渠道容量保护（factor < 0.35 或积分见底时降级）
- [x] 免费额度优先开关（`/api/settings/routing`）
- [x] 价格策略：闲时倍率 + 简单表达式（`/api/settings/price-policy`）
- [x] 渠道详情容量迷你趋势
- [x] 渠道表「亲和可能跳过」提示

## 进行中 / 本轮推进

- [x] **aikun-llm 协议层骨架 + 单测**
  - 新建 `crates/aikun-llm`
  - 三种协议各自实现：`completions.rs` / `responses.rs` / `messages.rs`
  - 仅传输层使用 reqwest 做流式（`transport.rs`）
  - 客户端流式：`StreamEvent` → SSE 帧 + 简易 SSE 解析（`stream.rs`）
  - 覆盖最新特性：reasoning / tools / cache_control / stream_options / thinking
  - 单元测试覆盖请求构建、usage 提取、SSE 编解码
- [x] **成本感知选路扩展**
  - 订阅渠道积分加成覆盖 workbuddy / qoder / zcode / kimi-code / minimax-code / bigmodel-plan / zai-plan / grok-build
  - 免费优先开关仍控制加成强度（1.4/1.2 vs 1.15/1.05）

## 已完成（续）

- [x] **成本感知选路**
  - `prefer_free_quota` 开启时，订阅渠道高剩余积分额外获得 cost_factor（1.25 / 1.1）
  - 与 credit_boost 叠加，容量相近时优先还有大量免费额度的渠道
- [x] **亲和模式可配**
  - `soft`（默认，容量 < 0.35 时降级）/ `hard`（永不降级）/ `none`（不钉）
  - `/api/settings/routing` 增加 `affinity_mode` 字段；渠道页下拉即时切换

## 待做（按优先级）

1. **缓存命中率上 Dashboard**
   - 已有 hit/miss 计数，前端展示命中率与按模型分布
   - 日志行标记缓存命中

3. **事件 Webhook**
   - 渠道禁用 / 额度耗尽 / 连续失败时 POST 到配置的 URL
   - 设置页可配 URL 与开关

4. **模型能力矩阵**
   - 标注 tools / vision / prompt-cache / 长上下文支持
   - 选路时按请求特征过滤不支持的渠道

5. **亲和策略可配**
   - soft（当前行为）/ hard（永不切）/ none（不钉）
   - 按 Key 或全局设置

## 不做

- 提示词压缩（harness 自带，网关再做会破坏缓存与精度）
