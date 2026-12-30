# DexAggregator RFQ 真实联调测试方案（自带 API key 本地跑）

只针对 **DexAggregator 本仓库**的 RFQ 实现（`src/rfq/**` + `src/aggregator.rs` 的 `calculate_execution_candidates`），
不涉及任何合约/执行侧。目标：用真实 Bebop `/v3/quote` 把「本地实现的能力与边界」测清楚，并沉淀成可离线重放的回归。

配套文件（拷进仓库 `tests/` 即可编译）：

- `rfq_live.rs` → `tests/rfq_live.rs`（真实联调，8 条，全部 `#[ignore]`，不影响 `cargo test`）
- `rfq_fixtures.rs` → `tests/rfq_fixtures.rs`（离线重放采集到的真实响应，无 fixture 自动跳过）

---

## 1. 运行方式

```bash
export BEBOP_API_KEY=...          # key 只走 env
export RFQ_TAKER=0x...            # taker_address（DexRouter 或任意合约/EOA）
export RFQ_RECEIVER=0x...         # 与 taker 不同的地址（建议 LiquidationV9）
# 可选：RFQ_SAVE_FIXTURES=1 RFQ_NETWORK=ethereum RFQ_AMOUNT_WBTC=92991326 RFQ_LATENCY_SAMPLES=15 RFQ_TIMEOUT_MS=5000

cargo test --test rfq_live -- --ignored --nocapture --test-threads=1
```

每条都会打印：

```
GET https://api.bebop.xyz/pmm/ethereum/v3/quote
  sell_tokens=... sell_amounts=... buy_tokens=A,B buy_tokens_ratios=... taker_address=... receiver_address=... approval_type=Standard expiry_type=short
quoteId=... chainId=1 expiry=... (in 57s) approvalType=Some("Standard")
tx.to=... tx.gas=Some(505054) approvalTarget=... settlementAddress=... onchainOrderType=...
response echo: taker=... receiver=...
  sell 0x..WBTC = 92991326
  buy  0x..USDT = 43387688705
  buy  0x..WETH = 1031119335959000000
decode: entry=... makers=.. filledTakerAmount=0 expiry=...
        taker=... receiver=...
        taker_totals=[...]  maker_totals=[...]
        router: exactAmount=... from=... to=... owner=... receiver=... hooks=0
VALIDATE OK / ERR: ...
```

---

## 2. 测试矩阵（每条回答哪个「能力是否成立」的问题）

| # | 用例 | 回答什么问题 | 判定 | 不符时看哪 |
|---|---|---|---|---|
| L1 | `live_01_single_output_wbtc_to_weth` | 单输出 1→1 端到端：响应可解析、`tx.data` 可解码、validate 通过、taker/receiver 绑定、gas 有值 | `Ok`，`buy.len()==1`、`taker/receiver` 等于请求 | 若 `decode ERROR: unsupported selector` → 看是否又出新入口；若 `VALIDATE ERR` 看具体条 |
| **L2（核心）** | `live_02_one_to_two_debt_plus_weth_with_ratios` | **我们真正要的 1→2（债务资产 + WETH）能否闭环**：`buy_tokens=A,B` 逗号 + `buy_tokens_ratios` 是否被接受；返回的 `entry` 是 `SettlementSwapAggregate` 还是 `RouterSwap`；`maker_totals == buyTokens`；`USDT ≥ target` 硬门槛 | `Ok` + 两个 buy token + 硬门槛过 | 见下面 §3 决策表 |
| L3 | `live_03_ratio_semantics` | `buy_tokens_ratios` 是**按价值**还是**按数量**分配；我们 `compute_buy_ratios()` 的假设是否成立 | ratio 0.9/0.5 后 USDT 数量上升、WETH 下降；看打印的 `usdt ratio(0.9/0.5)`（≈1.8 表示按价值） | 若按数量 → 改 `compute_buy_ratios` 的入参（用数量比而不是 USD 比） |
| L4 | `live_04_permit2_is_rejected_by_default` | `approval_type=Permit2` 的真实响应长什么样、我们的 `allowed_approval_types=["Standard"]` 是否按预期拒绝 | 响应 `approvalType`/`approvalTarget`；validate `Err` 含 `approvalType` | 若 `approvalTarget` 不是 Permit2/Router → 更新 `approval_target_whitelist` 常量 |
| L5 | `live_05_limit_amount_too_high_errors_and_tiny_passes` | `limit_amount` 确实作为「输出下限」生效；HTTP 错误能否被 `RfqError::Http` 透出（而不是 panic/parse err） | 2^100 → `Err`（大概率 status 400 + error 102）；1 → `Ok` | 若 2^100 也返回 200 → 说明 multi 语义/参数名不对；看响应 JSON 的 errorCode |
| L6 | `live_06_latency_and_expiry_budget` | 真实延迟 p50/p95 与 `expiry - now` 分布 → 校核 `request_timeout`/`deadline`/`expiry_safety_secs` | 打印数值；断言多数成功、p95<3s | p95 高 → 调大 `request_timeout`，并在调用方 `RfqContext.deadline` 留足；`expiry lead` 只有 3–5s 时 `expiry_safety_secs=2` 可能太紧 |
| L7 | `live_07_concurrent_pending_quotes` | 真实网络下 5 并发 `PendingRfqQuote`（spawn+deadline）是否稳定、有无 429 限流 | ≥1 成功，打印失败原因 | 若多个 429 → 需要限流/串行化（生产运维项） |
| L8 | `live_08_real_timeout_is_enforced` | 真实慢请求下 1ms deadline 是否立刻 `timed out` 且不挂起 | `Err` 含 `timed out`，耗时 < 2s | 若挂 > 2s → 查 `timeout_at` / reqwest timeout 层级 |

> 建议先单独跑 `--exact live_02...` 看核心场景，再全量。

---

## 3. 结果决策表（L2 的几种可能）

| L2 dump 现象 | 含义 | 处理 |
|---|---|---|
| `entry=SettlementSwapAggregate`，`VALIDATE OK` | 1→2 走直接 `BebopSettlement.swapAggregate`，与赢家交易同形态 | ✅ 能力闭环，采 fixture，进离线回归 |
| `entry=RouterSwap`，`VALIDATE ERR: ... multi-output ...` | API 把 1→2 也包成 `BebopRouter.swap`；而 Router 只把 `order.toToken` 余额转给 receiver（源码已确认）→ 多输出会被卡在 Router | ⚠️ 能力缺口：① 查 API 有无参数可指定直接结算（问 Bebop / 查 docs `settlementAddress`）；② 或放弃 1→2，改多次 1→1 报价（失去“一次原子 1→N”的意义） |
| `VALIDATE ERR: ... buy token set mismatch ...` | API 返回的 buy token 集合与我们请求的 `{USDT,WETH}` 不一致（比如多了中间 token） | 看 `maker_totals` 实际是什么，调整 `outputs()` 或集合规则 |
| `VALIDATE ERR: ... JSON ...` | `buyTokens` JSON 与解码后的 maker_totals 不一致 | 抓原始响应给 Bebop；不要随便放宽（安全相关） |
| `HTTP ERROR: status 400 ...` | 参数形式问题（`buy_tokens` 逗号 / `buy_tokens_ratios` 名/个数 / 比例格式） | 看 body 的 `error`；改 `src/rfq/bebop/api.rs::build_query` 一处 |
| `onchainOrderType=SingleOrder`（1→2 时） | API 没按 aggregate 出单 | 同上，看是否要换写法触发 aggregate |
| `VALIDATE ERR: expiry ...` | `short` expiry 太短（< target_block_ts+2） | 调 `expiry_type=standard` 或减 `expiry_safety_secs` |

其他 dump 字段顺手核对（都是代码里的假设）：

- `response echo: taker/receiver` 是否非空且与请求一致（`validate.rs` 里“存在才校验”）；
- `settlementAddress == tx.to`；
- `tx.gas` 是否含 intrinsic（样例 505054；我们默认 `gas_intrinsic_deduction=21000`）；
- `onchainOrderType` 实际取值（1→1 是否 `SingleOrder` → 我们只接受 `AggregateOrder`，若是则 L1 会报 `onchainOrderType ... unsupported`，需决定是否支持 SingleOrder 解码）。

---

## 4. 把真实响应沉淀为离线回归（关键一步）

```bash
RFQ_SAVE_FIXTURES=1 cargo test --test rfq_live -- --ignored --nocapture --test-threads=1
# 写出 tests/fixtures/rfq/live_01_wbtc_weth.json ... live_08_*.json
cargo test --test rfq_fixtures -- --nocapture
```

`rfq_fixtures.rs` 会把每个 fixture 的 `request + raw_response` 重放给
`decode_exec_calldata` + `validate_quote_response`（`target_block_ts` 置 0 防过期），断言与采集时
`expected` 一致（`ok` 或 `err:<标签>`），并断言 `decoded.maker_totals == quote.buy`。

之后**改任何解码/校验/评分代码，不用 key 也能回归**。fixture 里是已过期、不可复用的签名 calldata，无敏感信息；如仍担心可把 `quoteId` 脱敏。

---

## 5. 还建议补的「模块级」离线测试（无需 key，测 DexAggregator 本体）

现有 28 条都是纯函数 + `PendingRfqQuote`；`DexAggregator::calculate_execution_candidates` 本体还没被覆盖。建议 6 条（mock provider，或把选优/降级抽成纯函数、或注入 `&StateSpace`）：

1. `RfqMode::Off` / `rfq: None` → 与 `calculate_routes` 结果一致（旧行为回归）；
2. `Shadow` → `rfq`/`comparison` 有值、`selected` 必是 `ExecutionPlan::AmmRouter`、标签 `amm_router_shadow_rfq`；
3. `Live` + mock 净利更高 → `selected = Rfq`、`buy` 两 token 正确；
4. `Live` + provider 超时/报错/校验失败 → `selected = AmmRouter`，`comparison.rfq_reason` 有内容；
5. 预期无正剩余（`input_usd <= target_usd`）→ 不发请求（`rfq_reason = "skipped: ..."`）；
6. 两边都不可行 → `fallback_amm_router` 有值、`selected = AmmRouter`、provider 只被调用 1 次（不在降级规模重试）。

---

## 6. 设计文档 §12 的待确认项 ↔ 哪个测试给出答案

| 待确认 | 由哪个测试回答 |
|---|---|
| multi-buy 参数形式（逗号/重复） | L2（HTTP 400 就是形式错） |
| `buy_tokens_ratios` 语义 | L3 |
| 1→N 能否拿到直接 `swapAggregate` calldata | L2 的 `entry` / `tx.to` |
| `approvalType` / `approvalTarget` 实际值 | L1 / L4 的 dump |
| 合约 taker / receiver≠taker 是否接受 | 所有（`RFQ_TAKER`/`RFQ_RECEIVER` 用合约地址） |
| `limit_amount` 语义 | L5 |
| quote expiry 典型值与延迟 | L6 的 `expiry lead` 和 `latency` |
| 超时/并发行为 | L7 / L8 |
