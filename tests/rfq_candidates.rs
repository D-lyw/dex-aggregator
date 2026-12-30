//! Tests for the RFQ candidate path (no live network calls).
//!
//! Covers:
//! - Bebop payload decode/validation using a synthetic fixture;
//! - RFQ profit/gas scoring (hard gate, no double subtraction, WETH dedupe);
//! - AMM Router vs RFQ selection (rfq wins / amm_router wins / only one / none);
//! - spawned quote task: success, provider error, timeout.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use alloy::primitives::{address, Address, Bytes, I256, U256};
use alloy::sol_types::SolCall;

use dex_aggregator::rfq::bebop::api::BebopApiClient;
use dex_aggregator::rfq::bebop::types::{
    swapAggregateCall, swapCall, BebopAggregateOrder, BebopHook, BebopMakerSignature,
    BebopQuoteResponse, BebopRouterOrder, BebopTokenAmount, BebopTxData,
};
use dex_aggregator::rfq::bebop::validate::{validate_quote_response, BebopValidationConfig};
use dex_aggregator::rfq::{
    amm_router_economics, compute_buy_ratios, rfq_economics, select_plan, PendingRfqQuote,
    RfqProvider, RfqQuote, RfqQuoteRequest,
};
use dex_aggregator::{
    AggregatedSwapRoutes, AmmRouterCandidate, BebopRfqPlan, ExecutionPlan, OutputDowngradeInfo,
    RfqConfig, RfqError, RfqMode,
};

const WBTC: Address = address!("2260fac5e5542a773aa44fbcfedf7c193bc2c599");
const USDT: Address = address!("dac17f958d2ee523a2206206994597c13d831ec7");
const WETH: Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
const DEX_ROUTER: Address = address!("1111111111111111111111111111111111111111");
const LIQUIDATION: Address = address!("2222222222222222222222222222222222222222");
const SETTLEMENT: Address = address!("bbbbbbb520d69a9775e85b458c58c648259fad5f");
const BEBOP_ROUTER: Address = address!("beb0009aca35087ce7ccf11637e24dd1aad3bf2a");
const APPROVAL: Address = address!("3333333333333333333333333333333333333333");
const MAKER_1: Address = address!("51c72848c68a965f66fa7a88855f9f7784502a7f");
const MAKER_2: Address = address!("4444444444444444444444444444444444444444");

const TARGET_BLOCK_TS: u64 = 1_798_430_000;
const EXPIRY: u64 = 1_798_431_485;

const SETTLEMENT_WHITELIST: [Address; 2] = [SETTLEMENT, BEBOP_ROUTER];
const APPROVAL_WHITELIST: [Address; 4] = [
    APPROVAL,
    address!("beb0009aca35087ce7ccf11637e24dd1aad3bf2a"),
    address!("000000000022d473030f116ddee9f6b43ac78ba3"),
    address!("0000000000000000000000000000000000000abc"),
];

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn sample_request() -> RfqQuoteRequest {
    RfqQuoteRequest {
        chain_id: 1,
        taker: DEX_ROUTER,
        receiver: LIQUIDATION,
        token_in: WBTC,
        amount_in: U256::from(92_991_326u64),
        output_asset: USDT,
        wrapped_native: WETH,
        target_output_amount: U256::from(43_387_688_705u64),
        target_block_ts: TARGET_BLOCK_TS,
        buy_ratios: vec![0.9655, 0.0345],
    }
}

/// Encode a one-maker `swapAggregate` call.
fn encode_swap_aggregate(
    taker: Address,
    receiver: Address,
    sell_token: Address,
    sell_amount: U256,
    buys: &[(Address, U256)],
    expiry: u64,
    filled_taker_amount: U256,
) -> Bytes {
    encode_swap_aggregate_multi(
        taker,
        receiver,
        &[(MAKER_1, vec![(sell_token, sell_amount)], buys.to_vec())],
        expiry,
        filled_taker_amount,
    )
}

/// Encode a multi-maker `swapAggregate` call.
/// Each maker is `(address, sell_legs, buy_legs)`.
fn encode_swap_aggregate_multi(
    taker: Address,
    receiver: Address,
    makers: &[(Address, Vec<(Address, U256)>, Vec<(Address, U256)>)],
    expiry: u64,
    filled_taker_amount: U256,
) -> Bytes {
    let maker_addresses: Vec<Address> = makers.iter().map(|(m, _, _)| *m).collect();
    let maker_nonces: Vec<U256> = (0..makers.len())
        .map(|i| U256::from(i as u64 + 1))
        .collect();
    let taker_tokens: Vec<Vec<Address>> = makers
        .iter()
        .map(|(_, legs, _)| legs.iter().map(|(t, _)| *t).collect())
        .collect();
    let taker_amounts: Vec<Vec<U256>> = makers
        .iter()
        .map(|(_, legs, _)| legs.iter().map(|(_, a)| *a).collect())
        .collect();
    let maker_tokens: Vec<Vec<Address>> = makers
        .iter()
        .map(|(_, _, buys)| buys.iter().map(|(t, _)| *t).collect())
        .collect();
    let maker_amounts: Vec<Vec<U256>> = makers
        .iter()
        .map(|(_, _, buys)| buys.iter().map(|(_, a)| *a).collect())
        .collect();

    let order = BebopAggregateOrder {
        expiry: U256::from(expiry),
        taker_address: taker,
        maker_addresses,
        maker_nonces,
        taker_tokens,
        maker_tokens,
        taker_amounts,
        maker_amounts,
        receiver,
        commands: Bytes::from(vec![0u8; 2]),
        flags: U256::ZERO,
    };
    let signatures: Vec<BebopMakerSignature> = makers
        .iter()
        .map(|_| BebopMakerSignature {
            signatureBytes: Bytes::from(vec![0u8; 65]),
            flags: U256::ZERO,
        })
        .collect();

    let call = swapAggregateCall {
        order,
        makersSignatures: signatures,
        filledTakerAmount: filled_taker_amount,
    };
    Bytes::from(call.abi_encode())
}

fn token_amount(amount: U256, decimals: u8) -> BebopTokenAmount {
    BebopTokenAmount {
        amount: amount.to_string(),
        decimals: Some(decimals),
        symbol: None,
    }
}

fn make_response(
    calldata: &Bytes,
    expiry: u64,
    sell: (Address, U256),
    buys: &[(Address, U256)],
    exec_to: Address,
    approval: Address,
    gas: u64,
) -> BebopQuoteResponse {
    let mut sell_tokens = HashMap::new();
    sell_tokens.insert(format!("{}", sell.0), token_amount(sell.1, 8));

    let mut buy_tokens = HashMap::new();
    for (token, amount) in buys {
        buy_tokens.insert(format!("{token}"), token_amount(*amount, 6));
    }

    let data_hex = {
        let bytes: &[u8] = calldata.as_ref();
        format!("0x{}", hex::encode(bytes))
    };

    BebopQuoteResponse {
        quote_id: "test-quote".to_string(),
        expiry,
        chain_id: 1,
        approval_type: Some("Standard".to_string()),
        approval_target: format!("{approval}"),
        sell_tokens,
        buy_tokens,
        tx: BebopTxData {
            to: format!("{exec_to}"),
            data: data_hex,
            from: None,
            gas: Some(gas),
            gas_price: None,
        },
        taker: None,
        receiver: None,
        settlement_address: None,
        onchain_order_type: None,
    }
}

const DEFAULT_GAS_ESTIMATE: u64 = 200_000;

fn validate(resp: &BebopQuoteResponse, req: &RfqQuoteRequest) -> Result<RfqQuote, RfqError> {
    let allowed = vec!["Standard".to_string()];
    let cfg = BebopValidationConfig {
        chain_id: 1,
        taker: DEX_ROUTER,
        settlement_whitelist: &SETTLEMENT_WHITELIST,
        approval_target_whitelist: &APPROVAL_WHITELIST,
        expiry_safety_secs: 2,
        allowed_approval_types: &allowed,
        default_gas_estimate: DEFAULT_GAS_ESTIMATE,
    };
    validate_quote_response(resp, req, &cfg)
}

fn valid_quote_parts() -> (RfqQuoteRequest, Bytes, BebopQuoteResponse) {
    let req = sample_request();
    let buys = vec![
        (USDT, U256::from(43_387_688_705u64)),
        (WETH, U256::from(1_031_119_335_959_000_000u64)),
    ];
    let calldata = encode_swap_aggregate(
        DEX_ROUTER,
        LIQUIDATION,
        WBTC,
        req.amount_in,
        &buys,
        EXPIRY,
        U256::ZERO,
    );
    let resp = make_response(
        &calldata,
        EXPIRY,
        (WBTC, req.amount_in),
        &buys,
        SETTLEMENT,
        APPROVAL,
        300_000,
    );
    (req, calldata, resp)
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

#[test]
fn accept_valid_quote_and_preserve_calldata() {
    let (req, calldata, resp) = valid_quote_parts();
    let quote = validate(&resp, &req).expect("valid quote should pass");

    assert_eq!(quote.quote_id, "test-quote");
    assert_eq!(quote.taker, DEX_ROUTER);
    assert_eq!(quote.receiver, LIQUIDATION);
    assert_eq!(quote.exec_to, SETTLEMENT);
    assert_eq!(quote.approval_target, APPROVAL);
    assert_eq!(quote.expiry, U256::from(EXPIRY));
    assert_eq!(quote.gas_estimate, 300_000);
    // Original calldata must be preserved verbatim.
    assert_eq!(quote.exec_calldata, calldata);
    // Aggregated buy outputs.
    assert_eq!(quote.buy.len(), 2);
    let usdt = quote.buy.iter().find(|(t, _)| *t == USDT).unwrap().1;
    let weth = quote.buy.iter().find(|(t, _)| *t == WETH).unwrap().1;
    assert_eq!(usdt, U256::from(43_387_688_705u64));
    assert_eq!(weth, U256::from(1_031_119_335_959_000_000u64));
}

#[test]
fn aggregate_sums_across_makers_and_legs() {
    let req = sample_request();
    let usdt_total = U256::from(43_387_688_705u64);
    let usdt_1 = U256::from(20_000_000_000u64);
    let usdt_2 = usdt_total - usdt_1;
    let weth_out = U256::from(1_031_119_335_959_000_000u64);

    let calldata = encode_swap_aggregate_multi(
        DEX_ROUTER,
        LIQUIDATION,
        &[
            (
                MAKER_1,
                vec![(WBTC, req.amount_in / U256::from(2u64))],
                vec![(USDT, usdt_1), (WETH, weth_out)],
            ),
            (
                MAKER_2,
                vec![(WBTC, req.amount_in - req.amount_in / U256::from(2u64))],
                vec![(USDT, usdt_2)],
            ),
        ],
        EXPIRY,
        U256::ZERO,
    );
    let resp = make_response(
        &calldata,
        EXPIRY,
        (WBTC, req.amount_in),
        &[(USDT, usdt_total), (WETH, weth_out)],
        SETTLEMENT,
        APPROVAL,
        300_000,
    );

    let quote = validate(&resp, &req).expect("multi-maker quote should pass");
    assert_eq!(quote.buy.len(), 2);
    assert_eq!(
        quote.buy.iter().find(|(t, _)| *t == USDT).unwrap().1,
        usdt_total
    );
    assert_eq!(
        quote.buy.iter().find(|(t, _)| *t == WETH).unwrap().1,
        weth_out
    );
}

#[test]
fn reject_expired_quote() {
    let req = sample_request();
    let buys = vec![(USDT, U256::from(43_387_688_705u64))];
    let expiry = req.target_block_ts + 1; // <= target + safety(2)
    let calldata = encode_swap_aggregate(
        DEX_ROUTER,
        LIQUIDATION,
        WBTC,
        req.amount_in,
        &buys,
        expiry,
        U256::ZERO,
    );
    let resp = make_response(
        &calldata,
        expiry,
        (WBTC, req.amount_in),
        &buys,
        SETTLEMENT,
        APPROVAL,
        300_000,
    );
    let err = validate(&resp, &req).unwrap_err().to_string();
    assert!(err.contains("expires too early"), "unexpected: {err}");
}

#[test]
fn reject_wrong_taker() {
    let req = sample_request();
    let buys = vec![(USDT, U256::from(43_387_688_705u64))];
    let calldata = encode_swap_aggregate(
        LIQUIDATION, // wrong taker
        LIQUIDATION,
        WBTC,
        req.amount_in,
        &buys,
        EXPIRY,
        U256::ZERO,
    );
    let resp = make_response(
        &calldata,
        EXPIRY,
        (WBTC, req.amount_in),
        &buys,
        SETTLEMENT,
        APPROVAL,
        300_000,
    );
    let err = validate(&resp, &req).unwrap_err().to_string();
    assert!(err.contains("taker mismatch"), "unexpected: {err}");
}

#[test]
fn reject_wrong_receiver() {
    let req = sample_request();
    let buys = vec![(USDT, U256::from(43_387_688_705u64))];
    let calldata = encode_swap_aggregate(
        DEX_ROUTER,
        DEX_ROUTER, // wrong receiver
        WBTC,
        req.amount_in,
        &buys,
        EXPIRY,
        U256::ZERO,
    );
    let resp = make_response(
        &calldata,
        EXPIRY,
        (WBTC, req.amount_in),
        &buys,
        SETTLEMENT,
        APPROVAL,
        300_000,
    );
    let err = validate(&resp, &req).unwrap_err().to_string();
    assert!(err.contains("receiver mismatch"), "unexpected: {err}");
}

#[test]
fn reject_sell_amount_mismatch() {
    let req = sample_request();
    let buys = vec![(USDT, U256::from(43_387_688_705u64))];
    let calldata = encode_swap_aggregate(
        DEX_ROUTER,
        LIQUIDATION,
        WBTC,
        req.amount_in - U256::from(1u64), // short sell
        &buys,
        EXPIRY,
        U256::ZERO,
    );
    let resp = make_response(
        &calldata,
        EXPIRY,
        (WBTC, req.amount_in),
        &buys,
        SETTLEMENT,
        APPROVAL,
        300_000,
    );
    let err = validate(&resp, &req).unwrap_err().to_string();
    assert!(err.contains("sell side mismatch"), "unexpected: {err}");
}

#[test]
fn reject_buy_token_set_mismatch() {
    let req = sample_request();
    let buys = vec![(USDT, U256::from(43_387_688_705u64))]; // missing WETH output
    let calldata = encode_swap_aggregate(
        DEX_ROUTER,
        LIQUIDATION,
        WBTC,
        req.amount_in,
        &buys,
        EXPIRY,
        U256::ZERO,
    );
    let resp = make_response(
        &calldata,
        EXPIRY,
        (WBTC, req.amount_in),
        &buys,
        SETTLEMENT,
        APPROVAL,
        300_000,
    );
    let err = validate(&resp, &req).unwrap_err().to_string();
    assert!(err.contains("buy token set mismatch"), "unexpected: {err}");
}

#[test]
fn reject_non_whitelisted_target_and_approval_target() {
    let (req, _calldata, resp) = valid_quote_parts();

    let mut bad_to = resp.clone();
    bad_to.tx.to = format!("{}", MAKER_1);
    let err = validate(&bad_to, &req).unwrap_err().to_string();
    assert!(err.contains("settlement whitelist"), "unexpected: {err}");

    let mut bad_approval = resp;
    bad_approval.approval_target = format!("{}", MAKER_1);
    let err = validate(&bad_approval, &req).unwrap_err().to_string();
    assert!(
        err.contains("approval target whitelist"),
        "unexpected: {err}"
    );
}

#[test]
fn reject_partial_fill() {
    let req = sample_request();
    let buys = vec![
        (USDT, U256::from(43_387_688_705u64)),
        (WETH, U256::from(1_031_119_335_959_000_000u64)),
    ];
    let calldata = encode_swap_aggregate(
        DEX_ROUTER,
        LIQUIDATION,
        WBTC,
        req.amount_in,
        &buys,
        EXPIRY,
        req.amount_in / U256::from(2u64), // unintended partial fill
    );
    let resp = make_response(
        &calldata,
        EXPIRY,
        (WBTC, req.amount_in),
        &buys,
        SETTLEMENT,
        APPROVAL,
        300_000,
    );
    let err = validate(&resp, &req).unwrap_err().to_string();
    assert!(err.contains("partial fill"), "unexpected: {err}");
}

#[test]
fn reject_json_amount_mismatch_with_decoded_order() {
    let (req, _calldata, mut resp) = valid_quote_parts();
    // Tamper the response JSON buy amount so it no longer matches the decoded order.
    let key = format!("{}", USDT);
    resp.buy_tokens.get_mut(&key).unwrap().amount = "1".to_string();
    let err = validate(&resp, &req).unwrap_err().to_string();
    assert!(err.contains("buyTokens JSON mismatch"), "unexpected: {err}");
}

#[test]
fn reject_unknown_calldata_selector() {
    let err = dex_aggregator::rfq::bebop::types::decode_swap_aggregate(&[0xde, 0xad, 0xbe, 0xef])
        .unwrap_err()
        .to_string();
    assert!(err.contains("unsupported selector"), "unexpected: {err}");
}

// ---------------------------------------------------------------------------
// Scoring
// ---------------------------------------------------------------------------

#[test]
fn rfq_economics_hard_gate_rejects_debt_shortfall() {
    let target = U256::from(43_387_688_705u64);
    let buy = vec![
        (USDT, target - U256::from(1u64)), // short by 1 unit of USDT
        (WETH, U256::from(5_000_000_000_000_000_000u64)), // huge WETH profit must not cover it
    ];
    let err = rfq_economics(
        &buy,
        USDT,
        WETH,
        target,
        1.0,
        2000.0,
        6,
        18,
        300_000,
        21_000,
        U256::from(10_000_000_000u64),
        0.0,
    )
    .unwrap_err();
    assert!(err.contains("debt shortfall"), "unexpected: {err}");
}

#[test]
fn rfq_economics_counts_surplus_and_weth_without_double_subtraction() {
    let target = U256::from(43_000_000_000u64); // 43,000 USDT
    let debt_out = U256::from(44_000_000_000u64); // 44,000 USDT → 1000 surplus
    let weth_out = U256::from(1_000_000_000_000_000_000u64); // 1 WETH
    let buy = vec![(USDT, debt_out), (WETH, weth_out)];

    let econ = rfq_economics(
        &buy,
        USDT,
        WETH,
        target,
        1.0,                           // USDT price
        2000.0,                        // ETH price
        6,                             // USDT decimals
        18,                            // WETH decimals
        321_000,                       // raw provider gas
        21_000,                        // intrinsic deduction
        U256::from(10_000_000_000u64), // 10 gwei
        0.0,                           // explicit fee
    )
    .expect("should pass hard gate");

    assert_eq!(econ.debt_surplus, U256::from(1_000_000_000u64));
    assert!(
        (econ.gross_usd - 3000.0).abs() < 1e-9,
        "gross={}",
        econ.gross_usd
    );
    // 300,000 gas * 10 gwei = 0.003 ETH → $6
    assert!(
        (econ.gas_cost_usd - 6.0).abs() < 1e-9,
        "gas={}",
        econ.gas_cost_usd
    );
    assert!((econ.net_usd - 2994.0).abs() < 1e-9, "net={}", econ.net_usd);
    assert_eq!(econ.gas_units, 300_000);
}

#[test]
fn rfq_economics_dedups_when_output_asset_is_wrapped_native() {
    let target = U256::from(1_500_000_000_000_000_000u64); // 1.5 WETH
    let out = U256::from(2_000_000_000_000_000_000u64); // 2 WETH
    let buy = vec![(WETH, out)];

    let econ = rfq_economics(
        &buy,
        WETH,
        WETH,
        target,
        2000.0,
        2000.0,
        18,
        18,
        21_000, // raw == deduction → zero gas units
        21_000,
        U256::from(10_000_000_000u64),
        0.0,
    )
    .expect("should pass hard gate");

    assert_eq!(econ.debt_surplus, U256::from(500_000_000_000_000_000u64));
    // 0.5 WETH * $2000 = $1000 (counted once, not twice)
    assert!(
        (econ.gross_usd - 1000.0).abs() < 1e-9,
        "gross={}",
        econ.gross_usd
    );
    assert!((econ.gas_cost_usd - 0.0).abs() < 1e-9);
    assert!((econ.net_usd - 1000.0).abs() < 1e-9);
}

#[test]
fn amm_router_economics_subtracts_gas_once() {
    let routes = AggregatedSwapRoutes {
        estimated_output_usd: 1553.33,
        estimated_gas: 120_000,
        ..Default::default()
    };
    let gas_price = U256::from(10_000_000_000u64); // 10 gwei
    let native_price = 1556.42;

    let e = amm_router_economics(&routes, gas_price, native_price);
    let expected_gas = 120_000.0 * 10e-9 * 1556.42;
    assert!((e.gas_cost_usd - expected_gas).abs() < 1e-6);
    assert!((e.net_usd - (1553.33 - expected_gas)).abs() < 1e-6);
    assert_eq!(e.gross_usd, 1553.33);
}

// ---------------------------------------------------------------------------
// Selection
// ---------------------------------------------------------------------------

fn sample_amm_router(net: f64) -> AmmRouterCandidate {
    AmmRouterCandidate {
        routes: AggregatedSwapRoutes::default(),
        downgrade_info: OutputDowngradeInfo::default(),
        gross_profit_usd: net + 1.0,
        gas_cost_usd: 1.0,
        net_profit_usd: net,
    }
}

fn sample_plan() -> BebopRfqPlan {
    BebopRfqPlan {
        provider_id: "bebop".to_string(),
        quote_id: "q".to_string(),
        taker: DEX_ROUTER,
        receiver: LIQUIDATION,
        token_in: WBTC,
        amount_in: U256::from(92_991_326u64),
        buy: vec![
            (USDT, U256::from(43_387_688_705u64)),
            (WETH, U256::from(1_031_119_335_959_000_000u64)),
        ],
        exec_to: SETTLEMENT,
        exec_calldata: Bytes::from(vec![0u8; 4]),
        approval_target: APPROVAL,
        approval_type: "Standard".to_string(),
        expiry: U256::from(EXPIRY),
        gas_estimate: 300_000,
    }
}

#[test]
fn select_plan_cases() {
    let amm_router = sample_amm_router(1553.33);
    let plan = sample_plan();

    // RFQ wins when strictly better than the AMM Router candidate + margin.
    let (p, label) = select_plan(Some(&amm_router), Some((&plan, 1804.85)), 0.0).unwrap();
    assert_eq!(label, "rfq");
    assert!(matches!(p, ExecutionPlan::Rfq(_)));

    // AMM Router wins when RFQ net is lower.
    let (p, label) = select_plan(Some(&amm_router), Some((&plan, 1000.0)), 0.0).unwrap();
    assert_eq!(label, "amm_router");
    assert!(matches!(p, ExecutionPlan::AmmRouter { .. }));

    // Margin can flip the winner.
    let (_, label) = select_plan(Some(&amm_router), Some((&plan, 1554.0)), 5.0).unwrap();
    assert_eq!(label, "amm_router");

    // Only AMM Router available.
    let (_, label) = select_plan(Some(&amm_router), None, 0.0).unwrap();
    assert_eq!(label, "amm_router");

    // Only RFQ available.
    let (p, label) = select_plan(None, Some((&plan, 10.0)), 0.0).unwrap();
    assert_eq!(label, "rfq");
    assert!(matches!(p, ExecutionPlan::Rfq(_)));

    // Neither available.
    assert!(select_plan(None, None, 0.0).is_none());
}

// ---------------------------------------------------------------------------
// Async quote task handle
// ---------------------------------------------------------------------------

struct MockProvider {
    quote: Option<RfqQuote>,
    delay: Duration,
    error: Option<String>,
}

#[async_trait::async_trait]
impl RfqProvider for MockProvider {
    fn provider_id(&self) -> &'static str {
        "mock"
    }

    async fn quote(&self, _request: RfqQuoteRequest) -> anyhow::Result<RfqQuote> {
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        if let Some(err) = &self.error {
            return Err(anyhow::anyhow!("{err}"));
        }
        Ok(self
            .quote
            .clone()
            .expect("mock provider without error must set quote"))
    }
}

fn sample_rfq_quote() -> RfqQuote {
    RfqQuote {
        provider_id: "mock".to_string(),
        quote_id: "q-1".to_string(),
        chain_id: 1,
        taker: DEX_ROUTER,
        receiver: LIQUIDATION,
        token_in: WBTC,
        amount_in: U256::from(92_991_326u64),
        buy: vec![
            (USDT, U256::from(43_387_688_705u64)),
            (WETH, U256::from(1_031_119_335_959_000_000u64)),
        ],
        expiry: U256::from(EXPIRY),
        exec_to: SETTLEMENT,
        exec_calldata: Bytes::from(vec![0u8; 4]),
        approval_target: APPROVAL,
        approval_type: "Standard".to_string(),
        gas_estimate: 300_000,
    }
}

#[tokio::test]
async fn pending_rfq_quote_returns_quote_on_success() {
    let provider: Arc<dyn RfqProvider> = Arc::new(MockProvider {
        quote: Some(sample_rfq_quote()),
        delay: Duration::from_millis(1),
        error: None,
    });
    let pending = PendingRfqQuote::spawn(provider, sample_request());
    let quote = pending
        .wait_until(Instant::now() + Duration::from_secs(1))
        .await
        .expect("quote should arrive");
    assert_eq!(quote.quote_id, "q-1");
}

#[tokio::test]
async fn pending_rfq_quote_maps_provider_error() {
    let provider: Arc<dyn RfqProvider> = Arc::new(MockProvider {
        quote: None,
        delay: Duration::from_millis(1),
        error: Some("boom".to_string()),
    });
    let pending = PendingRfqQuote::spawn(provider, sample_request());
    let err = pending
        .wait_until(Instant::now() + Duration::from_secs(1))
        .await
        .unwrap_err();
    assert!(err.contains("boom"), "unexpected: {err}");
}

#[tokio::test]
async fn pending_rfq_quote_times_out_and_aborts() {
    let provider: Arc<dyn RfqProvider> = Arc::new(MockProvider {
        quote: Some(sample_rfq_quote()),
        delay: Duration::from_millis(500),
        error: None,
    });
    let pending = PendingRfqQuote::spawn(provider, sample_request());
    let err = pending
        .wait_until(Instant::now() + Duration::from_millis(20))
        .await
        .unwrap_err();
    assert!(err.contains("timed out"), "unexpected: {err}");
}

// ---------------------------------------------------------------------------
// BebopRouter-wrapped calldata, approval type, config & query (v2 additions)
// ---------------------------------------------------------------------------

/// Encode a `BebopRouter.swap(...)` call wrapping `inner` (a `swapAggregate` call).
fn encode_router_swap(
    inner: &Bytes,
    exact_amount: i128,
    from_token: Address,
    to_token: Address,
    tokens_owner: Address,
    receiver: Address,
    hooks: usize,
) -> Bytes {
    let hooks: Vec<BebopHook> = (0..hooks)
        .map(|_| BebopHook {
            target_contract: Address::ZERO,
            data: Bytes::new(),
            hook_signature: Bytes::new(),
            flags: U256::ZERO,
        })
        .collect();
    let call = swapCall {
        exact_amount: I256::try_from(exact_amount).unwrap(),
        order: BebopRouterOrder {
            from_amount: U256::ZERO,
            to_amount: U256::ZERO,
            limit_amount: I256::ZERO,
            from_token,
            to_token,
            pmm_from_token: from_token,
            pmm_to_token: to_token,
            tokens_owner,
            receiver,
            origin_address: Address::ZERO,
            oracle: Address::ZERO,
            checker: Address::ZERO,
            info: U256::ZERO,
            router_nonce: U256::from(1u64),
            unsigned_flags: U256::ZERO,
        },
        extra_info: Bytes::new(),
        router_signature: Bytes::from(vec![0u8; 65]),
        bebop_pmm_calldata: inner.clone(),
        hooks,
    };
    Bytes::from(call.abi_encode())
}

fn single_weth_request() -> RfqQuoteRequest {
    RfqQuoteRequest {
        chain_id: 1,
        taker: DEX_ROUTER,
        receiver: LIQUIDATION,
        token_in: WBTC,
        amount_in: U256::from(92_991_326u64),
        output_asset: WETH,
        wrapped_native: WETH,
        target_output_amount: U256::from(1_000_000_000_000_000_000u64),
        target_block_ts: TARGET_BLOCK_TS,
        buy_ratios: Vec::new(),
    }
}

#[test]
fn router_wrapped_single_output_quote_is_accepted() {
    let req = single_weth_request();
    let buys = vec![(WETH, U256::from(1_031_119_335_959_000_000u64))];
    let inner = encode_swap_aggregate(
        DEX_ROUTER,
        LIQUIDATION,
        WBTC,
        req.amount_in,
        &buys,
        EXPIRY,
        U256::ZERO,
    );
    let wrapped = encode_router_swap(&inner, 92_991_326, WBTC, WETH, DEX_ROUTER, LIQUIDATION, 0);
    let resp = make_response(
        &wrapped,
        EXPIRY,
        (WBTC, req.amount_in),
        &buys,
        BEBOP_ROUTER,
        BEBOP_ROUTER,
        300_000,
    );
    let quote = validate(&resp, &req).expect("router-wrapped quote should pass");
    assert_eq!(quote.exec_to, BEBOP_ROUTER);
    assert_eq!(quote.exec_calldata, wrapped, "original calldata preserved");
    assert_eq!(
        quote.buy,
        vec![(WETH, U256::from(1_031_119_335_959_000_000u64))]
    );
}

#[test]
fn router_wrapped_multi_output_is_rejected() {
    let req = sample_request();
    let buys = vec![
        (USDT, U256::from(43_387_688_705u64)),
        (WETH, U256::from(1_031_119_335_959_000_000u64)),
    ];
    let inner = encode_swap_aggregate(
        DEX_ROUTER,
        LIQUIDATION,
        WBTC,
        req.amount_in,
        &buys,
        EXPIRY,
        U256::ZERO,
    );
    let wrapped = encode_router_swap(&inner, 92_991_326, WBTC, USDT, DEX_ROUTER, LIQUIDATION, 0);
    let resp = make_response(
        &wrapped,
        EXPIRY,
        (WBTC, req.amount_in),
        &buys,
        BEBOP_ROUTER,
        BEBOP_ROUTER,
        300_000,
    );
    let err = validate(&resp, &req).unwrap_err().to_string();
    assert!(err.contains("multi-output"), "unexpected: {err}");
}

#[test]
fn router_hooks_are_rejected() {
    let req = single_weth_request();
    let buys = vec![(WETH, U256::from(1_031_119_335_959_000_000u64))];
    let inner = encode_swap_aggregate(
        DEX_ROUTER,
        LIQUIDATION,
        WBTC,
        req.amount_in,
        &buys,
        EXPIRY,
        U256::ZERO,
    );
    let wrapped = encode_router_swap(&inner, 92_991_326, WBTC, WETH, DEX_ROUTER, LIQUIDATION, 1);
    let resp = make_response(
        &wrapped,
        EXPIRY,
        (WBTC, req.amount_in),
        &buys,
        BEBOP_ROUTER,
        BEBOP_ROUTER,
        300_000,
    );
    let err = validate(&resp, &req).unwrap_err().to_string();
    assert!(err.contains("hook"), "unexpected: {err}");
}

#[test]
fn permit2_approval_type_is_rejected_by_default() {
    let (req, _, mut resp) = valid_quote_parts();
    resp.approval_type = Some("Permit2".to_string());
    let err = validate(&resp, &req).unwrap_err().to_string();
    assert!(err.contains("approvalType"), "unexpected: {err}");
}

#[test]
fn missing_gas_falls_back_to_default_estimate() {
    let (req, _, mut resp) = valid_quote_parts();
    resp.tx.gas = None;
    let quote = validate(&resp, &req).expect("quote without gas should still pass");
    assert_eq!(quote.gas_estimate, DEFAULT_GAS_ESTIMATE);
}

#[test]
fn compute_buy_ratios_cases() {
    let r = compute_buy_ratios(90.0, 100.0, 0, 2).unwrap();
    assert!((r[0] - 0.9).abs() < 1e-9 && (r[1] - 0.1).abs() < 1e-9);

    // 50 bps buffer: 90 * 1.005 / 100 = 0.9045
    let r = compute_buy_ratios(90.0, 100.0, 50, 2).unwrap();
    assert!((r[0] - 0.9045).abs() < 1e-9);

    // No expected surplus -> None (skip RFQ request).
    assert!(compute_buy_ratios(100.0, 100.0, 0, 2).is_none());
    assert!(compute_buy_ratios(120.0, 100.0, 0, 2).is_none());

    // Single output needs no ratio; 3 outputs unsupported.
    assert_eq!(compute_buy_ratios(1.0, 2.0, 0, 1), Some(Vec::new()));
    assert!(compute_buy_ratios(1.0, 2.0, 0, 3).is_none());
}

#[test]
fn rfq_config_validate_fails_fast_and_default_is_off() {
    // Default is Off -> validate passes regardless of unset fields.
    let mut cfg = RfqConfig::default();
    assert_eq!(cfg.mode, RfqMode::Off);
    assert!(!cfg.mode.is_enabled());
    cfg.validate(1).unwrap();

    // Live without taker/whitelists -> error.
    cfg.mode = RfqMode::Live;
    assert!(cfg.validate(1).is_err());

    // Fully configured mainnet preset passes.
    let cfg = RfqConfig::bebop_ethereum(DEX_ROUTER, Some("secret-key".to_string()));
    cfg.validate(1).unwrap();
    assert_eq!(cfg.mode, RfqMode::Live);

    // Debug must never leak the API key.
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains("secret-key"), "api key leaked: {dbg}");
    assert!(dbg.contains("<redacted>"));
}

#[test]
fn rfq_mode_parse_cases() {
    assert_eq!(RfqMode::parse("off").unwrap(), RfqMode::Off);
    assert_eq!(RfqMode::parse("SHADOW").unwrap(), RfqMode::Shadow);
    assert_eq!(RfqMode::parse("live").unwrap(), RfqMode::Live);
    assert!(RfqMode::parse("bogus").is_err());
}

#[test]
fn bebop_query_uses_comma_separated_buy_tokens_and_ratios() {
    let client = BebopApiClient::new(
        "https://api.bebop.xyz",
        "ethereum",
        Some("secret-key".to_string()),
        Duration::from_secs(2),
        "short",
        "Standard",
        None,
        None,
        None,
    )
    .unwrap();
    let q = client.build_query(&sample_request());
    let get = |k: &str| {
        q.iter()
            .find(|(kk, _)| kk == k)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    assert_eq!(get("buy_tokens"), format!("{USDT},{WETH}"));
    assert_eq!(get("buy_tokens_ratios"), "0.9655,0.0345");
    assert_eq!(get("sell_tokens"), format!("{WBTC}"));
    assert_eq!(get("approval_type"), "Standard");
    assert_eq!(get("taker_address"), format!("{DEX_ROUTER}"));
    assert_eq!(get("receiver_address"), format!("{LIQUIDATION}"));
    // The key is a header, never a query param.
    assert!(q.iter().all(|(_, v)| !v.contains("secret-key")));

    let dbg = format!("{client:?}");
    assert!(!dbg.contains("secret-key"), "api key leaked: {dbg}");
}
