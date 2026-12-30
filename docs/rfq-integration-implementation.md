# Bebop RFQ 接入实现说明（对应基线 `docs/rfq-integration.md`）

本文档说明 `feat/rfq-integration` 上按 `docs/rfq-integration.md` 落地的代码：改了什么、怎么接、怎么验、
配置怎么开关、以及哪些点必须在真实环境里再核对一次。

## 0. 命名约定（AMM Router vs RFQ）

原有的「本地 AMM 路由计算」在代码里统一叫 **AMM Router**（即 `amms-rs` 池子 `simulate_swap` 算出来的
多池/多跳/拆分路由，旧 `calculate_routes` 的结果）；RFQ 是并列的另一个候选。两者是**互斥的两个完整方案**：

| 概念 | 类型 / 字段 |
|---|---|
| AMM Router 候选 | `AmmRouterCandidate { routes, downgrade_info, gross_profit_usd, gas_cost_usd, net_profit_usd }` |
| RFQ 候选 | `BebopRfqPlan { ... }` |
| 互斥执行方案 | `ExecutionPlan::AmmRouter { routes, downgrade_info }` \| `ExecutionPlan::Rfq(BebopRfqPlan)` |
| 决策结果 | `RouteDecision { amm_router_original, rfq, selected, fallback_amm_router, comparison }` |
| 比较明细 | `CandidateComparison { amm_router_gross_usd, amm_router_gas_cost_usd, amm_router_net_usd, amm_router_gas, rfq_*, ... }` |
| 选择标签 `selected` | `"amm_router"` / `"rfq"` / `"amm_router_fallback"` / `"amm_router_shadow_rfq"` |
| 经济指标函数 | `amm_router_economics()`（原 `local_economics`）、`rfq_economics()` |

> 设计基线 `docs/rfq-integration.md` 里写的 `Local` / `LocalCandidate` / `local_original` / `local_*` 就是这里的
> `AmmRouter` / `AmmRouterCandidate` / `amm_router_original` / `amm_router_*`，语义未变，仅改名。

## 1. 变更文件清单

| 文件 | 类型 | 内容 |
|---|---|---|
| `Cargo.toml` | 修改 | 新增 `reqwest = { version = "0.12", default-features = false, features = ["json", "rustls-tls"] }` |
| `src/lib.rs` | 修改 | 新增 `pub mod rfq;`；导出 `RfqContext / RfqQuoteRequest / RfqQuote / RfqProvider / RfqError / PendingRfqQuote / BebopRfqPlan / BebopRfqProvider / AmmRouterCandidate / ExecutionPlan / CandidateComparison / RouteDecision / RfqConfig / RfqMode / RfqProviderKind` |
| `src/config.rs` | 修改 | `DexAggregatorConfig` 新增 `pub rfq: Option<RfqConfig>`；新增 `RfqProviderKind`、**`RfqMode { Off, Shadow, Live }`**、`RfqConfig`（`validate` / `from_env` / `bebop_ethereum`、`Debug` 脱敏 api_key） |
| `src/interface.rs` | 修改 | 新增 `AmmRouterCandidate / ExecutionPlan / CandidateComparison / RouteDecision`；`RouteCalculator` 新增默认方法 `calculate_execution_candidates(&self, RouteCalculationRequest, RfqContext) -> anyhow::Result<RouteDecision>`；**不改 `RouteRequest`** |
| `src/aggregator.rs` | 修改 | `DexAggregator` 新增 `rfq_provider / rfq_config` 字段、`with_rfq_provider()`、`from_config_with_notifier` 按 `mode` 构建 provider、`calculate_execution_candidates`（并行、超时、1→N 比例、Shadow、择优、回退） |
| `src/rfq/mod.rs` | 新增 | venue 无关类型（`RfqQuoteRequest` 带 `buy_ratios`）+ 评分/择优/比例纯函数（`compute_buy_ratios`、`amm_router_economics`、`rfq_economics`、`select_plan`）+ `PendingRfqQuote` |
| `src/rfq/bebop/mod.rs` | 新增 | `BebopRfqPlan`、`BebopRfqProvider`、官方合约常量（`BEBOP_SETTLEMENT_V2 / BEBOP_ROUTER / PERMIT2`）、`network_for_chain` |
| `src/rfq/bebop/types.rs` | 新增 | `sol!` ABI：`swapAggregate`（selector `0xa2f74893`）+ `BebopRouter.swap`（selector `0x9586d0e8`，已用 keccak 核对）+ `BebopRouterOrder` + `BebopHook`；`decode_exec_calldata` / `decode_swap_aggregate`；响应 DTO；解析 helper |
| `src/rfq/bebop/api.rs` | 新增 | `GET /pmm/{network}/v3/quote` 客户端：`buy_tokens` 逗号分隔、`buy_tokens_ratios`、`approval_type`、`origin_address`、`user-region`、`limit_amount`、Bearer key（`Debug` 脱敏）、`fetch_quote_raw` |
| `src/rfq/bebop/validate.rs` | 新增 | 响应对请求/配置的校验（10+ 条），输出可执行 `RfqQuote`（含 `approval_type`、`gas_estimate` 回退） |
| `tests/rfq_candidates.rs` | 新增 | 28 个离线测试：校验（直接/路由包装/approvalType/hooks/gas 回退）、评分、比例、择优、`RfqConfig` 校验与脱敏、query 组装、并发/超时/错误 |
| `src/bin/rfq_quote_probe.rs` | 新增 | 用真实 API key 打一发 `/v3/quote` 并打印请求 / 原始响应 / 解码后的 1→N 输出 / 校验结果（只读，不发交易） |
| `src/bin/generate_verification_routes.rs` | 修改 | `DexAggregatorConfig` struct literal 补 `rfq: None` |
| `src/bin/verify_ethereum_routes.rs` | 修改 | 同上 |
| `docs/rfq-integration-implementation.md` | 新增 | 本文件 |

> 下游项目若有自己的 `DexAggregatorConfig { .. }` struct literal，需要补一行 `rfq: None,`（或 `rfq: Some(RfqConfig::from_env(chain_id)?)`）。

## 2. 它到底怎么工作（一句话版）

`calculate_execution_candidates(request, RfqContext)` 每次机会：

1. 用当前 `StateSpace` 快照同步算 `amm_router_original = compute_liquidation_route(...)`（原始规模、不降级）；
2. **同时**（先 `tokio::spawn`）对**原始 input_amount** 发**一次** `GET /pmm/{network}/v3/quote`：
   - `sell_tokens = token_in`、`sell_amounts = input_amount`
   - `buy_tokens = output_asset,wrapped_native`（逗号分隔；若 `output_asset == wrapped_native` 则只有一个）
   - `buy_tokens_ratios = 0.9655,0.0345`（1→2 时按 `target_output_amount` 的 USD 占比自动算，带 `debt_ratio_buffer_bps` 缓冲）
   - `taker_address = RfqConfig.taker`、`receiver_address = RouteRequest.recipient`、`approval_type = Standard`、`expiry_type = short`
3. 响应里 `buyTokens` 就是 **1→N 的每个输出及其数量**（如 USDT=43,387.688705 + WETH=1.031119335959）；`tx.data` 是签名订单：
   - 直接 `BebopSettlement.swapAggregate(order, makersSignatures[], filledTakerAmount)`（赢家交易形态），**或**
   - `BebopRouter.swap(exactAmount, order, ..., bebopPmmCalldata, hooks)`，内层 `bebopPmmCalldata` 再解成 `swapAggregate`
   解码后把 order 里跨 maker / 跨 leg 的 `taker_tokens/taker_amounts` 与 `maker_tokens/maker_amounts` 各自求和，
   校验「JSON 数量 == 解码数量」「卖出一侧精确等于请求」「买入 token 集合 == {债务资产, WETH}」等（见 `validate.rs`）；
4. 通过校验 → `rfq_economics`：硬门槛 `buy[output_asset] >= target_output_amount`，`rfq_net_usd = usd(surplus) + usd(WETH) - gas - explicit_fee`；
5. AMM Router `amm_router_net_usd = routes.estimated_output_usd - gas`；`select_plan` 在 Live 模式下只有
   `rfq_net > amm_router_net + comparison_margin_usd` 才选 RFQ；否则 AMM Router；两者都不可行才走现有降级；
6. 返回 `RouteDecision { amm_router_original, rfq, selected, fallback_amm_router, comparison }`——
   对上层来说，`ExecutionPlan::{AmmRouter, Rfq}` 就是和原来 `AggregatedSwapRoutes` 并列的「同级别计算方式与结果」。

## 3. 配置：默认关闭、三种模式、env 一键开关

- 默认：`DexAggregatorConfig.rfq = None`（或 `RfqConfig::default()`，`mode = RfqMode::Off`）
  → `calculate_execution_candidates` 直接走旧的 `calculate_routes`，行为与引入 RFQ 前完全一致。
- `RfqMode::Shadow`（影子）：照常请求/校验/打分并写进 `comparison` 与 `RouteDecision.rfq`，但
  `selected` **永远只用 AMM Router**（`comparison.selected = "amm_router_shadow_rfq"`）。建议先用它跑真实流量观察 RFQ 价格/通过率/延迟。
- `RfqMode::Live`：满足 `rfq_net > amm_router_net + comparison_margin_usd` 才选 RFQ。

主要字段（`RfqConfig`）：

| 字段 | 默认 | 说明 |
|---|---|---|
| `mode` | `Off` | `Off / Shadow / Live` |
| `api_base_url` / `api_network` | `https://api.bebop.xyz` / `ethereum` | `network_for_chain(chain_id)` 可推断 |
| `api_key` | `None` | Bearer key；`Debug` 会脱敏；建议只从 `BEBOP_API_KEY` 注入 |
| `taker` | `0x0` | DexRouter（`msg.sender`），非 Off 时必填 |
| `settlement_whitelist` | 空 | `tx.to` 白名单，非 Off 时必填 |
| `approval_target_whitelist` | 空 | `approvalTarget` 白名单，非 Off 时必填 |
| `allowed_approval_types` | `["Standard"]` | 响应 `approvalType` 白名单；Permit2 默认拒绝 |
| `expiry_safety_secs` / `request_timeout` | `2` / `2s` | 过期余量 / 单次 HTTP 超时 |
| `comparison_margin_usd` | `0.0` | 选用 RFQ 所需的最小净利领先 |
| `gas_intrinsic_deduction` / `default_gas_estimate` | `21000` / `250000` | 与本地 gas 口径对齐 / `tx.gas` 缺失时的保守估计 |
| `explicit_fee_usd` | `0.0` | 额外显式费用（USD） |
| `limit_amount` / `expiry_type` | `None` / `short` | 透传 Bebop 参数 |
| `approval_type` | `Standard` | 请求的 `approval_type` |
| `origin_address` / `user_region` | `None` | 可选透传（风控/归因用） |
| `buy_tokens_ratios` | `None` | 1→2 覆盖比例；`None` = 自动按 USD 目标算 |
| `debt_ratio_buffer_bps` | `50` | 自动比例的债务缓冲（0.5%） |

非 Off 模式在 `from_config_with_notifier` 里会先跑 `RfqConfig::validate(chain_id)`（taker 非零、白名单非空、
超时非零、margin/fee 合法、ratios 长度/求和），失败则打 `warn` 并退回「仅本地」。

环境变量（`RfqConfig::from_env(chain_id)`）：`RFQ_MODE=off|shadow|live`、`BEBOP_API_KEY`、
`BEBOP_API_BASE_URL`、`BEBOP_API_NETWORK`、`RFQ_TAKER`、`RFQ_SETTLEMENT_WHITELIST`、`RFQ_APPROVAL_TARGET_WHITELIST`、
`RFQ_APPROVAL_TYPE`、`RFQ_ALLOWED_APPROVAL_TYPES`、`RFQ_EXPIRY_TYPE`、`RFQ_EXPIRY_SAFETY_SECS`、
`RFQ_REQUEST_TIMEOUT_MS`、`RFQ_COMPARISON_MARGIN_USD`、`RFQ_GAS_INTRINSIC_DEDUCTION`、`RFQ_DEFAULT_GAS_ESTIMATE`、
`RFQ_DEBT_RATIO_BUFFER_BPS`、`RFQ_BUY_RATIOS`、`RFQ_ORIGIN_ADDRESS`、`RFQ_USER_REGION`、`RFQ_LIMIT_AMOUNT`。

最省事的联调方式：

```bash
export BEBOP_API_KEY=...
export RFQ_MODE=shadow            # 先影子；确认无误再 live
export RFQ_TAKER=0xYourDexRouter
export RFQ_SETTLEMENT_WHITELIST=0xBeb0009ACa35087ce7cCF11637E24dd1Aad3bf2A,0xbbbbbBB520d69a9775E85b458C58c648259FAD5F
export RFQ_APPROVAL_TARGET_WHITELIST=0xBeb0009ACa35087ce7cCF11637E24dd1Aad3bf2A,0xbbbbbBB520d69a9775E85b458C58c648259FAD5F,0x000000000022D473030F116dDEE9F6B43aC78BA3
# 代码里：config.rfq = Some(RfqConfig::from_env(chain_id)?);
```

## 4. 接入方式

```rust
// 1) 配置：主网预置（白名单 = BebopRouter + BebopSettlement + Permit2，mode = Live）
let mut cfg = DexAggregatorConfig { /* 既有字段 */ rfq: Some(RfqConfig::bebop_ethereum(
    dex_router,
    std::env::var("BEBOP_API_KEY").ok(),
)) };
// 或按环境变量：cfg.rfq = Some(RfqConfig::from_env(1)?);
// from_config / from_config_with_notifier 会自动构建 BebopRfqProvider

// 2) 每次清算机会（保持与现有 calculate_routes 相同的阻塞语义）
let decision = calculator
    .calculate_execution_candidates(
        RouteCalculationRequest { route, pricing },
        RfqContext::new(deadline, target_block_ts),
    )
    .await?;

match decision.selected {
    Some(ExecutionPlan::AmmRouter { routes, downgrade_info }) => { /* 现有执行路径 */ }
    Some(ExecutionPlan::Rfq(plan)) => { /* DexRouter.swapRfq(plan) 新入口；approve 给 plan.approval_target */ }
    None => { /* 两边都无方案 */ }
}
```

也可以不用 `DexAggregatorConfig`，构造后注入 mock/自研 provider（单测推荐）：

```rust
let aggregator = DexAggregator::new(index, state, cfg, notifier)
    .await
    .with_rfq_provider(rfq_config, Arc::new(my_provider));
```

## 5. 用真实 API key 验证（`rfq_quote_probe`）

```bash
export BEBOP_API_KEY=...
cargo run --release --bin rfq_quote_probe -- \
  --sell-token 0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599 \
  --sell-amount 92991326 \
  --buy-tokens 0xdAC17F958D2ee523a2206206994597C13D831ec7,0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2 \
  --buy-ratios 0.9655,0.0345 \
  --taker 0xYourDexRouter \
  --receiver 0xYourLiquidationContract \
  --target-output-amount 43387688705 \
  --print-raw
```

输出依次是：实际请求 URL+query（key 打码）→ HTTP 状态 → 响应摘要（quoteId / approvalType / approvalTarget /
settlementAddress / onchainOrderType / tx.to / tx.gas / buyTokens）→ **解码 `tx.data` 后的 1→N 输出明细**
（entry / expiry / taker / receiver / makers / taker_totals / maker_totals / router.*）→ 本地 `validate_quote_response` 结果。
它只读，不签名不发交易，一次调用即可确认下面 §8 的几个细节。

## 6. 本地验证命令

```bash
cargo check --all-targets
cargo test --test rfq_candidates
cargo test
```

本分支已通过上述全部验证：

- `cargo check --all-targets`
- `cargo test --test rfq_candidates`（28/28）
- `cargo test`（69/69）

## 7. 本地编译验证与兼容性修正

本轮在当前工具链（Rust 1.88.0、`alloy-sol-types` 1.4.0、Tokio 1.47）下已完整编译并通过测试。
接入 v3 时做了以下兼容性修正：

1. 当前 alloy 的 `SolCall::abi_decode` 只有一个参数，`swapAggregate` 与 `BebopRouter.swap`
   均改为 `abi_decode(calldata)`。
2. `BebopRouterOrder` / `BebopHook` / `swap` 的 `sol!` 标识符统一为 snake_case，与文档及测试一致；
   ABI 字段顺序/类型不变，`swap` selector 仍为 `0x9586d0e8`。
3. `src/aggregator.rs` 显式导入 `RfqMode`，并清理 `validate.rs` 中未使用的 import。
4. 测试侧将 `BebopRouter` 加入结算白名单、为部分成交样本补齐两个买入输出，并移除未使用的 `mut`。

## 8. 上线前必须核对的协议事实（= 设计文档 §12 六个待确认问题）

1. **multi-buy 参数形式**：已按官方「one-to-many」示例改成 `buy_tokens=A,B` + `buy_tokens_ratios=r1,r2`
   （逗号分隔，已不再用重复 `buy_tokens=` 参数）。**需用 probe 实测确认**；`limit_amount` 对 multi-buy 的语义
   仍是 provider-specific，只在配置给出时原样发送（默认不发）。
2. **多输出 vs `BebopRouter.swap`**：新版 v3 quote 在 Standard approval 下默认返回 `tx.to = BebopRouter`，
   调 `BebopRouter.swap(...)`，而 `BebopRouter.swap` 只把 `order.toToken` 余额转给 `order.receiver`（源码确认）。
   因此 `validate.rs` 对「BebopRouter 包装 + 多输出」**直接拒绝**并给出原因，只接受直接 `BebopSettlement.swapAggregate`
   的 1→N（赢家交易就是这个形态）。若实测发现 API 对 1→N 也返回 router 包装，需要和 Bebop 确认取直接结算 calldata 的参数。
3. **DexRouter 是否能直接执行 RFQ 还是需要新入口 `swapRfq`**；谁 approve 输入 token 给 `approvalTarget`
   （当前设计：`taker = DexRouter`，DexRouter approve 给 `quote.approvalTarget`）。
4. **receiver 最终选谁**：当前取 `RouteRequest.recipient`（建议 LiquidationV9），并在解码订单里强校验一致。
5. **白名单实际地址**：`RfqConfig::{settlement_whitelist, approval_target_whitelist}`；
   `BebopRouter = 0xBeb0009ACa35087ce7cCF11637E24dd1Aad3bf2A`、`BebopSettlement = 0xbbbbbBB520d69a9775E85b458C58c648259FAD5F`、
   `Permit2 = 0x000000000022D473030F116dDEE9F6B43aC78BA3`（均已在 `bebop/mod.rs` 里做成常量）。
6. **API key 与 contract taker 风控**：无 key 为 demo 模式（价差大 + 限流），生产必须配 key；
   合约钱包 taker（EIP-1271）是否被接受需实测；`user-region` 头（部分司法辖区会 451）按需配置。
   `quote expiry` 典型值（standard 60s / short 3–5s）与 `RfqContext.target_block_ts` 的权威来源由调用方提供，
   `expiry_safety_secs` 默认 2 秒。

另外两个实现约定的默认值请复核：
- `gas_intrinsic_deduction = 21_000`（把 provider `tx.gas` 归一到本地 `estimated_gas` 口径）；
- `comparison_margin_usd = 0.0`（严格大于本地净利才选 RFQ；建议给 0.5–1 USD 安全垫）。

## 9. 本轮审计修复/补齐清单

| 项 | 问题 | 修复 |
|---|---|---|
| `api_key` 泄漏 | `RfqConfig` / `BebopApiClient` 的 `Debug` 会打印 key | 手写 `Debug`，输出 `<redacted>` |
| 新入口 `BebopRouter.swap` | v3 quote 默认 `tx.data` 是 `0x9586d0e8 swap(...)`，旧解码器只认 `swapAggregate` → 每条报价都报 unknown selector | `types.rs` 增加 `BebopRouterOrder/BebopHook/swap` sol! 定义 + `decode_exec_calldata` 解外层再解内层 `bebopPmmCalldata`；`validate.rs` 校验 router order 字段、hooks、多输出限制 |
| 1→N 参数 | `buy_tokens` 之前用重复 query 参数；且没发 `buy_tokens_ratios` | 改为逗号分隔 + `buy_tokens_ratios`（按 USD 目标自动算，或 `RfqConfig.buy_tokens_ratios` 覆盖）；预期无正剩余直接跳过请求 |
| `approvalType` | 不校验，Permit2/gasless 响应会被当 Standard 执行 | 新增 `approval_type` 白名单校验（默认仅 `Standard`），并在 `RfqQuote/BebopRfqPlan` 里带出 `approval_type` |
| `tx.gas` 缺失 | 按 0 gas 比较，偏向 RFQ | `default_gas_estimate`（默认 250k）兜底 |
| 响应回显字段 | `taker/receiver/settlementAddress/onchainOrderType` 不校验 | 存在时交叉校验；`onchainOrderType` 只接受 `AggregateOrder` |
| 配置未校验 | taker=0 / 白名单为空时 provider 构建成功但每条报价都失败 | `RfqConfig::validate(chain_id)` fail-fast，失败即退回仅本地并 warn |
| 测试开关 | 只有 `enabled` 布尔 | `RfqMode::{Off, Shadow, Live}` + `from_env` + `bebop_ethereum()`；默认 `Off`（旧本地路径） |
| 可观测性 | 看不到 RFQ 到底拿到了什么 | `comparison` 增加 `selected=amm_router_shadow_rfq` 等；`rfq_quote_probe` 一次打印请求/响应/解码/校验 |
