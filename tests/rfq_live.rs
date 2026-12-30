//! 真实 Bebop Spot RFQ 联调测试（需要 API key；默认全部 `#[ignore]`）。
//!
//! 放到仓库 `tests/rfq_live.rs` 后，在本地运行：
//!
//! ```bash
//! export BEBOP_API_KEY=...
//! export RFQ_TAKER=0x...      # 你的 DexRouter / 任意合约或 EOA，用作 taker_address
//! export RFQ_RECEIVER=0x...   # 与 taker 不同的接收地址（建议 LiquidationV9）
//! cargo test --test rfq_live -- --ignored --nocapture --test-threads=1
//! ```
//!
//! 可选环境变量：
//! - `RFQ_SAVE_FIXTURES=1`  把每次响应写入 `tests/fixtures/rfq/<name>.json`（供 `rfq_fixtures.rs` 离线回归）
//! - `RFQ_NETWORK=ethereum` 网络名（默认 ethereum）
//! - `RFQ_AMOUNT_WBTC=92991326` 卖出的 WBTC 最小单位（默认 0.92991326 WBTC）
//! - `RFQ_LATENCY_SAMPLES=15`
//! - `RFQ_TIMEOUT_MS=5000`
//!
//! 这些测试只读：不发交易、不签名、不写链。每个 test 都会打印
//! 「请求 query → 响应摘要 → 解码后的 1→N 明细 → 本地 validate 结果」，便于逐条研判。

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use alloy::primitives::{address, Address, U256};
use dex_aggregator::rfq::bebop::api::BebopApiClient;
use dex_aggregator::rfq::bebop::types::{decode_exec_calldata, BebopQuoteResponse};
use dex_aggregator::rfq::bebop::validate::{validate_quote_response, BebopValidationConfig};
use dex_aggregator::rfq::bebop::BebopRfqProvider;
use dex_aggregator::rfq::{PendingRfqQuote, RfqProvider, RfqQuote, RfqQuoteRequest};
use dex_aggregator::RfqConfig;

const WETH: Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
const WBTC: Address = address!("2260fac5e5542a773aa44fbcfedf7c193bc2c599");
const USDT: Address = address!("dac17f958d2ee523a2206206994597c13d831ec7");

// ---------------------------------------------------------------------------
// env / helpers
// ---------------------------------------------------------------------------

fn now_ts() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn env_addr(key: &str) -> Address {
    let v = std::env::var(key).unwrap_or_else(|_| panic!("env {key} not set"));
    v.trim()
        .parse::<Address>()
        .unwrap_or_else(|e| panic!("invalid {key}: {e}"))
}

fn api_key() -> String {
    std::env::var("BEBOP_API_KEY")
        .expect("BEBOP_API_KEY not set")
        .trim()
        .to_string()
}

fn network() -> String {
    std::env::var("RFQ_NETWORK").unwrap_or_else(|_| "ethereum".to_string())
}

fn timeout() -> Duration {
    Duration::from_millis(
        std::env::var("RFQ_TIMEOUT_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(5000),
    )
}

fn amount_wbtc() -> u64 {
    std::env::var("RFQ_AMOUNT_WBTC")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(92_991_326)
}

fn taker() -> Address {
    env_addr("RFQ_TAKER")
}

fn receiver() -> Address {
    env_addr("RFQ_RECEIVER")
}

fn config(approval_type: &str) -> RfqConfig {
    let mut cfg = RfqConfig::bebop_ethereum(taker(), Some(api_key()));
    cfg.api_network = network();
    cfg.request_timeout = timeout();
    cfg.approval_type = approval_type.to_string();
    cfg
}

fn client(approval_type: &str, limit_amount: Option<U256>) -> BebopApiClient {
    BebopApiClient::new(
        "https://api.bebop.xyz",
        network(),
        Some(api_key()),
        timeout(),
        "short",
        approval_type,
        None,
        None,
        limit_amount,
    )
    .expect("http client")
}

fn provider(approval_type: &str) -> BebopRfqProvider {
    BebopRfqProvider::from_config(&config(approval_type), 1).expect("bebop provider")
}

fn req(
    amount_in: U256,
    output_asset: Address,
    wrapped_native: Address,
    target_output_amount: U256,
    buy_ratios: Vec<f64>,
) -> RfqQuoteRequest {
    RfqQuoteRequest {
        chain_id: 1,
        taker: taker(),
        receiver: receiver(),
        token_in: WBTC,
        amount_in,
        output_asset,
        wrapped_native,
        target_output_amount,
        target_block_ts: now_ts(),
        buy_ratios,
    }
}

fn trunc(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn buy_amount(resp: &BebopQuoteResponse, token: Address) -> Option<U256> {
    let t = format!("{token}");
    resp.buy_tokens
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(&t))
        .and_then(|(_, v)| v.amount.parse::<U256>().ok())
}

/// 把校验错误归类成一个短标签，写进 fixture 的 expected 字段。
fn classify(msg: &str) -> String {
    for t in [
        "approvalType",
        "multi-output",
        "selector",
        "expiry",
        "buy token set",
        "taker",
        "receiver",
        "sell side",
        "JSON",
        "partial fill",
        "whitelist",
        "hooks",
        "tokensOwner",
        "exactAmount",
        "onchainOrderType",
        "inner bebopPmmCalldata",
    ] {
        if msg.contains(t) {
            return t.to_string();
        }
    }
    "validation".to_string()
}

fn save_fixture(name: &str, request: &RfqQuoteRequest, raw: &str, expected: &str) {
    let dir = std::path::Path::new("tests/fixtures/rfq");
    std::fs::create_dir_all(dir).expect("create fixtures dir");
    let doc = serde_json::json!({
        "name": name,
        "request": {
            "chain_id": request.chain_id,
            "taker": request.taker.to_string(),
            "receiver": request.receiver.to_string(),
            "token_in": request.token_in.to_string(),
            "amount_in": request.amount_in.to_string(),
            "output_asset": request.output_asset.to_string(),
            "wrapped_native": request.wrapped_native.to_string(),
            "target_output_amount": request.target_output_amount.to_string(),
            "target_block_ts": request.target_block_ts,
            "buy_ratios": request.buy_ratios,
        },
        "expected": expected,
        "raw_response": serde_json::from_str::<serde_json::Value>(raw)
            .unwrap_or(serde_json::Value::Null),
    });
    let path = dir.join(format!("{name}.json"));
    std::fs::write(&path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
    println!("[fixture] saved {}", path.display());
}

/// 打一次真实 `/quote`，打印请求 / 响应摘要 / 解码结果 / 本地校验结果。
/// 返回 `(response, validate_result)`；HTTP/解析失败返回 `Err(String)`。
async fn dump(
    name: &str,
    request: &RfqQuoteRequest,
    approval_type: &str,
) -> Result<(BebopQuoteResponse, Result<RfqQuote, String>), String> {
    println!("\n===== {name} =====");
    let c = client(approval_type, None);
    println!("GET {}", c.quote_url());
    for (k, v) in c.build_query(request) {
        println!("  {k}={v}");
    }

    let raw = match c.fetch_quote_raw(request).await {
        Ok(b) => b,
        Err(e) => {
            println!("HTTP ERROR: {e}");
            return Err(e.to_string());
        }
    };
    let resp: BebopQuoteResponse = match serde_json::from_str(&raw) {
        Ok(r) => r,
        Err(e) => {
            println!("PARSE ERROR: {e}\nraw(512)={}", trunc(&raw, 512));
            return Err(e.to_string());
        }
    };

    println!(
        "quoteId={} chainId={} expiry={} (in {}s) approvalType={:?}",
        resp.quote_id,
        resp.chain_id,
        resp.expiry,
        resp.expiry as i64 - now_ts() as i64,
        resp.approval_type
    );
    println!(
        "tx.to={} tx.gas={:?} approvalTarget={} settlementAddress={:?} onchainOrderType={:?}",
        resp.tx.to,
        resp.tx.gas,
        resp.approval_target,
        resp.settlement_address,
        resp.onchain_order_type
    );
    println!(
        "response echo: taker={:?} receiver={:?}",
        resp.taker, resp.receiver
    );
    for (t, v) in &resp.sell_tokens {
        println!("  sell {t} = {}", v.amount);
    }
    for (t, v) in &resp.buy_tokens {
        println!("  buy  {t} = {}", v.amount);
    }

    match hex::decode(resp.tx.data.trim().trim_start_matches("0x")) {
        Ok(bytes) => match decode_exec_calldata(&bytes) {
            Ok(exec) => {
                println!(
                    "decode: entry={:?} makers={} filledTakerAmount={} expiry={}",
                    exec.entry,
                    exec.aggregate.maker_count,
                    exec.aggregate.filled_taker_amount,
                    exec.aggregate.expiry
                );
                println!(
                    "        taker={} receiver={}",
                    exec.aggregate.taker_address, exec.aggregate.receiver
                );
                println!("        taker_totals={:?}", exec.aggregate.taker_totals);
                println!("        maker_totals={:?}", exec.aggregate.maker_totals);
                if let Some(r) = &exec.router {
                    println!(
                        "        router: exactAmount={} from={} to={} owner={} receiver={} hooks={}",
                        r.exact_amount, r.from_token, r.to_token, r.tokens_owner, r.receiver, r.hook_count
                    );
                }
            }
            Err(e) => println!("decode ERROR: {e}"),
        },
        Err(e) => println!("hex decode error: {e}"),
    }

    let cfg = config(approval_type);
    let settlements = cfg.settlement_whitelist.clone();
    let approvals = cfg.approval_target_whitelist.clone();
    let vcfg = BebopValidationConfig {
        chain_id: request.chain_id,
        taker: request.taker,
        settlement_whitelist: &settlements,
        approval_target_whitelist: &approvals,
        expiry_safety_secs: cfg.expiry_safety_secs,
        allowed_approval_types: &cfg.allowed_approval_types,
        default_gas_estimate: cfg.default_gas_estimate,
    };
    let outcome = validate_quote_response(&resp, request, &vcfg);
    match &outcome {
        Ok(q) => println!(
            "VALIDATE OK: exec_to={} approval_target={} approval_type={} expiry={} gas={} buy={:?}",
            q.exec_to, q.approval_target, q.approval_type, q.expiry, q.gas_estimate, q.buy
        ),
        Err(e) => println!("VALIDATE ERR: {e}"),
    }

    if std::env::var("RFQ_SAVE_FIXTURES").ok().as_deref() == Some("1") {
        let expected = match &outcome {
            Ok(_) => "ok".to_string(),
            Err(e) => format!("err:{}", classify(&e.to_string())),
        };
        save_fixture(name, request, &raw, &expected);
    }

    Ok((resp, outcome.map_err(|e| e.to_string())))
}

// ---------------------------------------------------------------------------
// live tests（按编号顺序单独跑、逐条看输出）
// ---------------------------------------------------------------------------

/// L1：单输出 1→1（WBTC→WETH），最基础的 sanity：
/// 响应可解析、tx.data 可解码、validate 通过、taker/receiver 绑定正确。
#[tokio::test]
#[ignore = "live: needs BEBOP_API_KEY / RFQ_TAKER / RFQ_RECEIVER"]
async fn live_01_single_output_wbtc_to_weth() {
    let request = req(
        U256::from(amount_wbtc()),
        WETH,
        WETH,
        U256::ZERO,
        Vec::new(),
    );
    let (_resp, outcome) = dump("live_01_wbtc_weth", &request, "Standard")
        .await
        .expect("http/parse should succeed");
    let q = outcome.expect("1->1 quote should pass validation");
    assert_eq!(q.taker, taker(), "decoded taker == requested taker");
    assert_eq!(
        q.receiver,
        receiver(),
        "decoded receiver == requested receiver"
    );
    assert_eq!(
        q.buy.len(),
        1,
        "single output must have exactly 1 buy token"
    );
    assert!(
        q.gas_estimate > 0,
        "gas estimate should be present/fallback"
    );
}

/// L2（核心）：1→2（WBTC→USDT+WETH）带 `buy_tokens_ratios`。
/// 关注 dump 里的 `entry` / `onchainOrderType` / `tx.to` / `maker_totals` / VALIDATE 结果：
/// - 若 `entry=SettlementSwapAggregate` 且 VALIDATE OK → 1→N 闭环打通；
/// - 若 `entry=RouterSwap` 且 VALIDATE ERR 含 "multi-output" → 1→N 只能走直接结算契约（能力缺口，见方案文档）。
#[tokio::test]
#[ignore = "live: needs BEBOP_API_KEY / RFQ_TAKER / RFQ_RECEIVER"]
async fn live_02_one_to_two_debt_plus_weth_with_ratios() {
    let request = req(
        U256::from(amount_wbtc()),
        USDT,
        WETH,
        U256::from(43_387_688_705u64),
        vec![0.9655, 0.0345],
    );
    let (resp, outcome) = dump("live_02_wbtc_usdt_weth", &request, "Standard")
        .await
        .expect("http/parse should succeed");

    // 不管 validate 结果，先确认响应里确实有两个 buy token
    let usdt = buy_amount(&resp, USDT);
    let weth = buy_amount(&resp, WETH);
    println!("buy USDT={usdt:?} WETH={weth:?}");
    assert!(
        usdt.is_some() && weth.is_some(),
        "1->2 响应必须含 USDT 与 WETH 两个 buy token"
    );

    let q = outcome.expect("1->2 quote should pass validation (see dump if not)");
    let q_usdt = q
        .buy
        .iter()
        .find(|(t, _)| *t == USDT)
        .map(|(_, a)| *a)
        .unwrap();
    let q_weth = q
        .buy
        .iter()
        .find(|(t, _)| *t == WETH)
        .map(|(_, a)| *a)
        .unwrap();
    assert_eq!(Some(q_usdt), usdt, "decoded USDT == buyTokens JSON");
    assert_eq!(Some(q_weth), weth, "decoded WETH == buyTokens JSON");
    assert!(
        q_usdt >= U256::from(43_387_688_705u64),
        "债务硬门槛：USDT 输出应 >= target_output_amount"
    );
}

/// L3：`buy_tokens_ratios` 语义探测（按价值还是按数量？）。
/// 同一笔卖出，分别用 [0.5,0.5] 与 [0.9,0.1]，比较 USDT/WETH 的绝对数量与比值。
/// 预期：ratio 提高 → 对应 token 数量提高；若 `usdt(0.9)/usdt(0.5) ≈ 1.8` 而不是 1.0，
/// 说明 ratio 是"输出价值占比"而不是"数量占比"（与我们的 `compute_buy_ratios` 假设一致）。
#[tokio::test]
#[ignore = "live: needs BEBOP_API_KEY / RFQ_TAKER / RFQ_RECEIVER"]
async fn live_03_ratio_semantics() {
    let amount = U256::from(amount_wbtc());

    let req_a = req(amount, USDT, WETH, U256::ZERO, vec![0.5, 0.5]);
    let req_b = req(amount, USDT, WETH, U256::ZERO, vec![0.9, 0.1]);

    let (resp_a, _) = dump("live_03_ratio_50_50", &req_a, "Standard")
        .await
        .expect("http/parse A");
    let (resp_b, _) = dump("live_03_ratio_90_10", &req_b, "Standard")
        .await
        .expect("http/parse B");

    let usdt_a = buy_amount(&resp_a, USDT).expect("USDT in A");
    let usdt_b = buy_amount(&resp_b, USDT).expect("USDT in B");
    let weth_a = buy_amount(&resp_a, WETH).expect("WETH in A");
    let weth_b = buy_amount(&resp_b, WETH).expect("WETH in B");

    println!("ratio 0.5/0.5 -> USDT={usdt_a} WETH={weth_a}");
    println!("ratio 0.9/0.1 -> USDT={usdt_b} WETH={weth_b}");

    assert!(usdt_b > usdt_a, "USDT ratio 升到 0.9 后 USDT 数量应增加");
    assert!(weth_b < weth_a, "WETH ratio 降到 0.1 后 WETH 数量应减少");

    // 打印绝对值比，便于人工判断是"价值比例"还是"数量比例"
    let ru = usdt_b.to_string().parse::<f64>().unwrap_or(0.0)
        / usdt_a.to_string().parse::<f64>().unwrap_or(1.0);
    let rw = weth_b.to_string().parse::<f64>().unwrap_or(0.0)
        / weth_a.to_string().parse::<f64>().unwrap_or(1.0);
    println!("usdt ratio(0.9/0.5)={ru:.4}  weth ratio(0.1/0.5)={rw:.4}");
}

/// L4：`approval_type=Permit2` 响应应被默认白名单拒绝（`allowed_approval_types=["Standard"]`），
/// 同时确认响应里 `approvalType=Permit2`、`approvalTarget=Permit2`（或 Router）。
#[tokio::test]
#[ignore = "live: needs BEBOP_API_KEY / RFQ_TAKER / RFQ_RECEIVER"]
async fn live_04_permit2_is_rejected_by_default() {
    let request = req(
        U256::from(amount_wbtc()),
        WETH,
        WETH,
        U256::ZERO,
        Vec::new(),
    );
    let (resp, outcome) = dump("live_04_permit2", &request, "Permit2")
        .await
        .expect("http/parse should succeed");
    println!(
        "approvalType={:?} approvalTarget={}",
        resp.approval_type, resp.approval_target
    );
    let err = outcome.expect_err("Permit2 response must be rejected by default whitelist");
    assert!(err.contains("approvalType"), "unexpected err: {err}");
}

/// L5：`limit_amount` 语义：给一个不可能满足的下限 → Bebop 应返回错误（无 tx）；
/// 给一个极小的下限 → 正常返回。验证 `api.rs` 的 `limit_amount` 透传与错误透出。
#[tokio::test]
#[ignore = "live: needs BEBOP_API_KEY / RFQ_TAKER / RFQ_RECEIVER"]
async fn live_05_limit_amount_too_high_errors_and_tiny_passes() {
    let request = req(
        U256::from(amount_wbtc()),
        WETH,
        WETH,
        U256::ZERO,
        Vec::new(),
    );

    let huge = U256::from(1u8) << 100usize; // 远超任何 WBTC→WETH 输出
    let c_huge = client("Standard", Some(huge));
    let r_huge = c_huge.fetch_quote_raw(&request).await;
    println!(
        "limit=2^100 -> {:?}",
        r_huge
            .as_ref()
            .map(|s| trunc(s, 200))
            .map_err(|e| e.to_string())
    );
    assert!(
        r_huge.is_err(),
        "不合理的 limit_amount 应返回错误（预期 error 102）"
    );

    let c_tiny = client("Standard", Some(U256::from(1u64)));
    let r_tiny = c_tiny.fetch_quote_raw(&request).await;
    assert!(
        r_tiny.is_ok(),
        "极小 limit_amount 应正常返回: {:?}",
        r_tiny.err().map(|e| e.to_string())
    );
}

/// L6：延迟与 expiry 预算：连打 N 次（默认 15），输出 p50/p95 与 `expiry - now`。
/// 用来判断 `request_timeout` / `deadline` / `expiry_safety_secs` 的默认值是否合理。
#[tokio::test]
#[ignore = "live: needs BEBOP_API_KEY / RFQ_TAKER / RFQ_RECEIVER"]
async fn live_06_latency_and_expiry_budget() {
    let n: usize = std::env::var("RFQ_LATENCY_SAMPLES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(15);
    let p = provider("Standard");

    let mut durs: Vec<u128> = Vec::new();
    let mut leads: Vec<i64> = Vec::new();
    let mut ok = 0usize;
    for i in 0..n {
        let request = req(
            U256::from(amount_wbtc()),
            WETH,
            WETH,
            U256::ZERO,
            Vec::new(),
        );
        let t0 = Instant::now();
        let r = p.quote(request).await;
        let d = t0.elapsed().as_millis();
        durs.push(d);
        match r {
            Ok(q) => {
                ok += 1;
                let exp: u64 = if q.expiry > U256::from(u64::MAX) {
                    u64::MAX
                } else {
                    q.expiry.to::<u64>()
                };
                leads.push(exp as i64 - now_ts() as i64);
            }
            Err(e) => println!("call #{i} err: {e}"),
        }
    }
    durs.sort_unstable();
    leads.sort_unstable();
    let pct = |v: &Vec<u128>, p: f64| -> u128 {
        if v.is_empty() {
            return 0;
        }
        let idx = ((v.len() - 1) as f64 * p).round() as usize;
        v[idx.min(v.len() - 1)]
    };
    println!(
        "latency(ms): n={} ok={} min={} p50={} p95={} max={}",
        n,
        ok,
        durs.first().copied().unwrap_or(0),
        pct(&durs, 0.5),
        pct(&durs, 0.95),
        durs.last().copied().unwrap_or(0)
    );
    println!("expiry lead(s): {:?}", leads);
    assert!(ok * 2 >= n, "多数请求应成功：{ok}/{n}");
    assert!(
        pct(&durs, 0.95) < 3000,
        "p95 延迟超过 3s，请调整 RfqConfig.request_timeout / RfqContext.deadline"
    );
}

/// L7：并发 5 个真实报价走 `PendingRfqQuote`（验证 spawn + deadline 在真实网络下的行为）。
#[tokio::test]
#[ignore = "live: needs BEBOP_API_KEY / RFQ_TAKER / RFQ_RECEIVER"]
async fn live_07_concurrent_pending_quotes() {
    let p: Arc<dyn RfqProvider> = Arc::new(provider("Standard"));
    let mut pendings = Vec::new();
    for _ in 0..5 {
        let request = req(
            U256::from(amount_wbtc()),
            WETH,
            WETH,
            U256::ZERO,
            Vec::new(),
        );
        pendings.push(PendingRfqQuote::spawn(p.clone(), request));
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut ok = 0usize;
    for (i, pending) in pendings.into_iter().enumerate() {
        match pending.wait_until(deadline).await {
            Ok(q) => {
                ok += 1;
                println!("#{i} ok quote_id={} buy={:?}", q.quote_id, q.buy);
            }
            Err(e) => println!("#{i} err: {e}"),
        }
    }
    assert!(ok >= 1, "并发请求至少应有 1 个成功");
}

/// L8：真实网络下的超时路径：deadline=1ms 应立即返回 timed out（且内部 abort），不挂死。
#[tokio::test]
#[ignore = "live: needs BEBOP_API_KEY / RFQ_TAKER / RFQ_RECEIVER"]
async fn live_08_real_timeout_is_enforced() {
    let p: Arc<dyn RfqProvider> = Arc::new(provider("Standard"));
    let request = req(
        U256::from(amount_wbtc()),
        WETH,
        WETH,
        U256::ZERO,
        Vec::new(),
    );
    let pending = PendingRfqQuote::spawn(p, request);
    let t0 = Instant::now();
    let r = pending
        .wait_until(Instant::now() + Duration::from_millis(1))
        .await;
    let elapsed = t0.elapsed();
    println!(
        "outcome={:?} elapsed={:?}",
        r.as_ref().map(|q| &q.quote_id).map_err(|e| e),
        elapsed
    );
    // 1ms 的 deadline 几乎必然超时（如果本地网络恰好 <1ms 返回，也接受 Ok）
    if let Err(e) = r {
        assert!(e.contains("timed out"), "unexpected err: {e}");
    }
    assert!(
        elapsed < Duration::from_secs(2),
        "timeout 必须很快返回，实际 {elapsed:?}"
    );
}
