# Bebop RFQ 接入实现说明（对应基线 `docs/rfq-integration.md`）

本文档说明 `feat/rfq-integration` 上按 `docs/rfq-integration.md` 落地的代码：改了什么、怎么接、怎么验、
以及哪些点必须在真实环境里再核对一次。

## 1. 变更文件清单

| 文件 | 类型 | 内容 |
|---|---|---|
| `Cargo.toml` | 修改 | 新增 `reqwest = { version = "0.12", default-features = false, features = ["json", "rustls-tls"] }` |
| `src/lib.rs` | 修改 | 新增 `pub mod rfq;`；导出 `RfqContext / RfqQuoteRequest / RfqQuote / RfqProvider / RfqError / PendingRfqQuote / BebopRfqPlan / BebopRfqProvider` 及 `LocalCandidate / ExecutionPlan / CandidateComparison / RouteDecision / RfqConfig / RfqProviderKind` |
| `src/config.rs` | 修改 | `DexAggregatorConfig` 新增 `pub rfq: Option<RfqConfig>`；新增 `RfqProviderKind`、`RfqConfig`（含 `Default`） |
| `src/interface.rs` | 修改 | 新增 `LocalCandidate / ExecutionPlan / CandidateComparison / RouteDecision`；`RouteCalculator` 新增默认方法 `calculate_execution_candidates(&self, RouteCalculationRequest, RfqContext) -> anyhow::Result<RouteDecision>`；**不改 `RouteRequest`** |
| `src/aggregator.rs` | 修改 | `DexAggregator` 新增 `rfq_provider / rfq_config` 字段、`with_rfq_provider()`、`from_config_with_notifier` 内按配置构建 Bebop provider、`calculate_execution_candidates` 覆写（并行、超时、择优、回退） |
| `src/rfq/mod.rs` | 新增 | venue 无关类型 + 评分/择优纯函数 + `PendingRfqQuote` |
| `src/rfq/bebop/mod.rs` | 新增 | `BebopRfqPlan`、`BebopRfqProvider`（`impl RfqProvider`） |
| `src/rfq/bebop/types.rs` | 新增 | `sol!` ABI（`swapAggregate`）+ `decode_swap_aggregate` + 响应 DTO + 解析 helper |
| `src/rfq/bebop/api.rs` | 新增 | `GET /pmm/{network}/v3/quote` 客户端（query 组装、Bearer key、状态码/JSON 错误） |
| `src/rfq/bebop/validate.rs` | 新增 | 响应对请求/配置的 10 条校验，输出可执行 `RfqQuote` |
| `tests/rfq_candidates.rs` | 新增 | 19 个离线测试：校验/解码 11 个、评分 4 个、择优 1 个、并发/超时/错误 3 个 |
| `src/bin/generate_verification_routes.rs` | 修改 | `DexAggregatorConfig` struct literal 补 `rfq: None` |
| `src/bin/verify_ethereum_routes.rs` | 修改 | 同上 |

> 下游项目若有自己的 `DexAggregatorConfig { .. }` struct literal，需要补一行 `rfq: None,`（或直接给 `Some(RfqConfig { .. })`）。

## 2. 与设计文档逐条对应

| 设计文档 | 代码位置 | 说明 |
|---|---|---|
| §2 `ExecutionPlan { Local, Rfq(BebopRfqPlan) }` | `interface.rs::ExecutionPlan`、`bebop/mod.rs::BebopRfqPlan` | 字段：`provider_id, quote_id, taker, receiver, token_in, amount_in, buy, exec_to, exec_calldata, approval_target, expiry, gas_estimate` |
| §3 不改 `RouteRequest`，新增 `RouteCalculator` 默认方法 | `interface.rs` | 默认实现=旧本地路径，`DexAggregator` 覆写；`RfqContext { deadline, target_block_ts }` |
| §3 字段映射 `taker=RfqConfig.taker`, `receiver=request.recipient`, `token_in=input_asset`, `amount_in=input_amount`, `outputs=output_asset ∪ wrapped_native` | `rfq/mod.rs::RfqQuoteRequest::outputs`、`aggregator.rs` | 去重（`output_asset == wrapped_native` 只请求一次） |
| §4 local_original 用 `compute_liquidation_route` | `aggregator.rs::compute_local_original_candidate` | 同步、原始规模、不降级、不三分；失败 → `None` |
| §4 并行一次 RFQ | `aggregator.rs::calculate_execution_candidates` | 先快照 → 释放读锁 → `PendingRfqQuote::spawn` → 本地计算 → `wait_until(deadline)` |
| §4 硬门槛 `buy[output_asset] >= target_output_amount` | `rfq/mod.rs::rfq_economics` | 不满足返回 `Err("debt shortfall ...")`，记入 `comparison.rfq_reason` |
| §4 两者都不可行才降级；RFQ 不在降级规模重试 | `aggregator.rs` step 6 | `select_plan` 返回 `None` 才调 `calculate_optimal_route`，结果写 `fallback_local` |
| §5 并发/超时/取消 | `rfq/mod.rs::PendingRfqQuote` | `timeout_at(deadline)`；超时与 Drop 都 `abort()`；任何失败只记 `rfq_reason`，不影响本地 |
| §6 统一口径 | `rfq/mod.rs::{local_economics, rfq_economics, gas_cost_usd}` | `local_net = estimated_output_usd - gas`；`rfq_gross = usd(surplus) + usd(WETH)`，`target` 只减一次；`rfq_net = gross - gas - explicit_fee_usd` |
| §7 校验 10 条 | `rfq/bebop/validate.rs` | expiry>ts+safety、解码 `tx.data`、taker、receiver、sell 精确、buy 集合、JSON 数量对齐解码结果、`tx.to`/`approvalTarget` 白名单、chainId、`filledTakerAmount ∈ {0, amount_in}`；另外拒绝零地址/重复 token/长度不一致 |
| §7 原样保留签名订单 | `RfqQuote.exec_calldata` | 只解码校验，不重编码；`makersSignatures / flags / nonces` 不做任何改写 |
| §8 配置 | `config.rs::RfqConfig` | `enabled, provider, api_base_url, api_network, api_key, taker, settlement_whitelist, approval_target_whitelist, expiry_safety_secs, request_timeout, comparison_margin_usd, gas_intrinsic_deduction, explicit_fee_usd, limit_amount, expiry_type` |
| §8 `Option<Arc<dyn RfqProvider>>` 构造期注入 | `aggregator.rs::{with_rfq_provider, from_config_with_notifier}` | `rfq == None` 或 `enabled == false` 时行为与旧路径完全一致（直接走 `calculate_routes`） |
| §8 不做长寿命 quote 缓存 | `BebopRfqProvider::quote` | 每次机会真实请求一次 |
| §9 Bebop 细节 | `bebop/types.rs`、`bebop/api.rs` | 仅支持 `BebopSettlement.swapAggregate`；`filledTakerAmount = 0` 视为整单；跨 maker/leg 求和校验 |
| §10 下游边界 | `interface.rs::ExecutionPlan` | 注释明确 RFQ 需要独立执行入口；本仓库不碰 DexRouter/LiquidationV9 |
| §11 测试 | `tests/rfq_candidates.rs` | 全离线，不访问网络 |

## 3. 接入方式

```rust
// 1) 配置（建议 api_key 来自环境变量，勿落日志）
let mut cfg = DexAggregatorConfig { /* 既有字段 */ rfq: Some(RfqConfig {
    enabled: true,
    provider: RfqProviderKind::Bebop,
    api_base_url: "https://api.bebop.xyz".into(),
    api_network: "ethereum".into(),
    api_key: std::env::var("BEBOP_API_KEY").ok(),
    taker: dex_router,                  // msg.sender，必须是 DexRouter
    settlement_whitelist: vec![BEBOP_SETTLEMENT],
    approval_target_whitelist: vec![BEBOP_SETTLEMENT, PERMIT2, BEBOP_ROUTER],
    ..RfqConfig::default()
})};
// from_config / from_config_with_notifier 会自动构建 BebopRfqProvider

// 2) 每次清算机会（保持与现有 calculate_routes 相同的阻塞语义）
let decision = calculator
    .calculate_execution_candidates(
        RouteCalculationRequest { route, pricing },
        RfqContext::new(deadline, target_block_ts),
    )
    .await?;

match decision.selected {
    Some(ExecutionPlan::Local { routes, downgrade_info }) => { /* 现有执行路径 */ }
    Some(ExecutionPlan::Rfq(plan)) => { /* DexRouter.swapRfq(plan) 新入口 */ }
    None => { /* 两边都无方案 */ }
}
```

也可以不用 `DexAggregatorConfig`，构造后注入 mock/自研 provider：

```rust
let aggregator = DexAggregator::new(index, state, cfg, notifier)
    .await
    .with_rfq_provider(rfq_config, Arc::new(my_provider));
```

## 4. 本地验证命令

```bash
cargo check --all-targets
cargo test --test rfq_candidates
cargo test
```

`tests/rfq_candidates.rs` 已全绿；其中 `pending_rfq_quote_times_out_and_aborts` 依赖 tokio 时间驱动（`#[tokio::test]` 已开启）。

## 5. 本地编译验证与兼容性记录

本分支已完成以下本地验证，全部通过：

- `cargo check --all-targets`
- `cargo test --test rfq_candidates`（19/19）
- `cargo test`（60/60）

当前依赖解析到 `alloy-sol-types 1.4.0`，其中 `SolCall::abi_decode` 只接受一个参数，
因此 `decode_swap_aggregate` 使用 `swapAggregateCall::abi_decode(calldata)`。
其余实现按 ABI 原始字段名（`makersSignatures`、`filledTakerAmount`、`signatureBytes` 等）
与原签名顺序使用 `sol!`；`reqwest` 的 `rustls-tls` feature、Tokio runtime flavor 判断
以及 `timeout_at` 调用均已在当前锁文件下编译通过。

## 6. 上线前必须核对的协议事实（= 设计文档 §12 六个待确认问题）

配置/常量里已把地址做成白名单外部注入，不需要改代码，但下列语义必须用真实 API 与真实合约确认：

1. **multi-buy 参数形式与 `limit_amount` 语义**：当前 `api.rs` 发的是重复的 `buy_tokens=` 参数；
   `limit_amount` 只在配置给出时原样发送（`None` 不发）。
2. **DexRouter 是否能直接执行 RFQ 还是需要新入口 `swapRfq`**；谁 approve 输入 token 给 `approvalTarget`
   （当前设计：DexRouter approve 给 `approval_target`，`taker = DexRouter`）。
3. **receiver 最终选谁**：当前取 `RouteRequest.recipient`（建议 LiquidationV9），并在解码订单里强校验一致。
4. **`tx.to` / `approvalTarget` 白名单实际地址**：`RfqConfig::{settlement_whitelist, approval_target_whitelist}`。
   `BebopSettlement = 0xbbbbbBB520d69a9775E85b458C58c648259FAD5F`，`BebopRouter = 0xBeb0009ACa35087ce7cCF11637E24dd1Aad3bf2A`，Permit2 视响应而定。
5. **API key 与 contract taker 风控**：无 key 为 demo 模式（价差大 + 限流），生产必须配 key；
   合约钱包 taker（EIP-1271）是否被接受需实测。
6. **quote expiry 典型值与 `target_block_ts` 权威来源**：`RfqContext.target_block_ts` 由调用方给出；
   `expiry_safety_secs` 默认 2 秒，按实际出块节奏调整。
   另注意 `validate.rs` 要求 `resp.quoteId` 非空、`tx.from` 若存在不参与校验（由 `taker` 字段绑定保证）。

另外两个实现约定的默认值请复核：
- `gas_intrinsic_deduction = 21_000`（把 provider `tx.gas` 归一到本地 `estimated_gas` 口径）；
- `comparison_margin_usd = 0.0`（严格大于本地净利才选 RFQ；建议给 0.5–1 USD 安全垫）。
