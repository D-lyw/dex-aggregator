//! Validation of a Bebop quote response against the request and config.
//!
//! Treat the provider response as untrusted input. `tx.data` is decoded only to
//! validate; the quote's original bytes are returned untouched (`exec_calldata`).
//!
//! Supported `tx.data` entries (see [`ExecEntry`]):
//! - `BebopSettlement.swapAggregate` (direct, the form used by the observed
//!   winner transaction);
//! - `BebopRouter.swap(...)` whose inner `bebopPmmCalldata` is `swapAggregate`
//!   (current v3 quote default for Standard approvals; only accepted when the
//!   order has a single output token because the router only forwards
//!   `order.toToken` to `order.receiver`).

use std::collections::{BTreeMap, HashMap};

use alloy::primitives::{Address, U256};

use crate::rfq::bebop::types::{
    decode_exec_calldata, parse_address, parse_hex_bytes, parse_u256, BebopQuoteResponse,
    BebopTokenAmount,
};
use crate::rfq::{RfqError, RfqQuote, RfqQuoteRequest};

/// Static validation config for Bebop quote responses.
pub struct BebopValidationConfig<'a> {
    pub chain_id: u64,
    /// `RfqConfig.taker` (DexRouter) — the only address allowed as order taker.
    pub taker: Address,
    /// Whitelisted settlement / router targets (`tx.to`).
    pub settlement_whitelist: &'a [Address],
    /// Whitelisted approval targets.
    pub approval_target_whitelist: &'a [Address],
    /// Minimum remaining seconds between `target_block_ts` and quote expiry.
    pub expiry_safety_secs: u64,
    /// Allowed `approvalType` values (case-insensitive; default `["Standard"]`).
    pub allowed_approval_types: &'a [String],
    /// Conservative gas estimate used when the response omits `tx.gas`.
    pub default_gas_estimate: u64,
}

/// Validate a provider response and turn it into an executable [`RfqQuote`].
///
/// Checks (see `docs/rfq-integration.md` §7):
/// 0. response sanity: non-empty quoteId, zero-address rejection, chain id;
/// 1. `approvalType` is allowed (defence against Permit2 / gasless responses);
/// 2. `tx.to` and `approval_target` are whitelisted;
/// 3. `tx.data` decodes (direct `swapAggregate`, or `BebopRouter.swap` wrapping
///    `swapAggregate`);
/// 4. expiry: `decoded.expiry == response.expiry` and
///    `expiry > target_block_ts + expiry_safety_secs`;
/// 5. taker / receiver (decoded order, plus the response echo fields if present);
/// 6. sell token / amount exactly equal the request;
/// 7. buy token set equals `{output_asset, wrapped_native}` (deduplicated);
/// 8. aggregated buy amounts equal the response JSON numbers exactly;
/// 9. `filledTakerAmount` is either 0 (full fill) or exactly `amount_in`;
/// 10. router-wrapped form: order fields match (`tokensOwner`, `fromToken`,
///     `toToken`, `receiver`, `exactAmount`), no hooks, single output only.
pub fn validate_quote_response(
    resp: &BebopQuoteResponse,
    request: &RfqQuoteRequest,
    cfg: &BebopValidationConfig<'_>,
) -> Result<RfqQuote, RfqError> {
    // --- 0) request / response sanity --------------------------------------
    if resp.quote_id.trim().is_empty() {
        return Err(RfqError::Validation("response quoteId is empty".into()));
    }
    if request.amount_in.is_zero() {
        return Err(RfqError::Validation("request amount_in is zero".into()));
    }
    if request.taker == Address::ZERO || request.receiver == Address::ZERO {
        return Err(RfqError::Validation(
            "request taker/receiver is zero address".into(),
        ));
    }
    if request.token_in == Address::ZERO
        || request.output_asset == Address::ZERO
        || request.wrapped_native == Address::ZERO
    {
        return Err(RfqError::Validation(
            "request token_in/output_asset/wrapped_native is zero address".into(),
        ));
    }
    if cfg.chain_id != request.chain_id || resp.chain_id != request.chain_id {
        return Err(RfqError::Validation(format!(
            "chain id mismatch: response={} request={} config={}",
            resp.chain_id, request.chain_id, cfg.chain_id
        )));
    }

    // --- 1) approval type ---------------------------------------------------
    let approval_type = resp
        .approval_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RfqError::Validation("response approvalType is missing".into()))?;
    if !cfg
        .allowed_approval_types
        .iter()
        .any(|t| t.eq_ignore_ascii_case(approval_type))
    {
        return Err(RfqError::Validation(format!(
            "approvalType `{approval_type}` not in allowed set {:?}",
            cfg.allowed_approval_types
        )));
    }

    // --- 2) whitelists (never trust provider-supplied addresses) -----------
    let exec_to = parse_address(&resp.tx.to)?;
    if !cfg.settlement_whitelist.contains(&exec_to) {
        return Err(RfqError::Validation(format!(
            "tx.to {exec_to} is not in the settlement whitelist"
        )));
    }
    let approval_target = parse_address(&resp.approval_target)?;
    if !cfg.approval_target_whitelist.contains(&approval_target) {
        return Err(RfqError::Validation(format!(
            "approvalTarget {approval_target} is not in the approval target whitelist"
        )));
    }

    // --- 2b) response echo fields (optional, cross-checked when present) ---
    if let Some(t) = &resp.taker {
        let a = parse_address(t)?;
        if a != request.taker {
            return Err(RfqError::Validation(format!(
                "response taker mismatch: response={a} expected={}",
                request.taker
            )));
        }
    }
    if let Some(r) = &resp.receiver {
        let a = parse_address(r)?;
        if a != request.receiver {
            return Err(RfqError::Validation(format!(
                "response receiver mismatch: response={a} expected={}",
                request.receiver
            )));
        }
    }
    if let Some(s) = &resp.settlement_address {
        let a = parse_address(s)?;
        if a != exec_to {
            return Err(RfqError::Validation(format!(
                "response settlementAddress {a} != tx.to {exec_to}"
            )));
        }
    }
    if let Some(t) = &resp.onchain_order_type {
        if !t.trim().eq_ignore_ascii_case("AggregateOrder") {
            return Err(RfqError::Validation(format!(
                "onchainOrderType `{t}` unsupported (only AggregateOrder)"
            )));
        }
    }

    // --- 3) decode calldata ------------------------------------------------
    let calldata = parse_hex_bytes(&resp.tx.data)?;
    let decoded_exec = decode_exec_calldata(calldata.as_ref())?;
    let decoded = &decoded_exec.aggregate;

    // --- 3b) router-wrapped form: outer order checks -----------------------
    if let Some(router) = &decoded_exec.router {
        if router.hook_count > 0 {
            return Err(RfqError::Validation(format!(
                "BebopRouter.swap has {} hook(s); hooks are not supported",
                router.hook_count
            )));
        }
        if request.outputs().len() > 1 {
            // BebopRouter.swap forwards the whole `order.toToken` balance to
            // `order.receiver` only; additional maker tokens would stay in the
            // router. Multi-output has to use direct `swapAggregate`.
            return Err(RfqError::Validation(
                "BebopRouter.swap wraps a multi-output aggregate order; the router only \
                 forwards order.toToken to receiver (need direct BebopSettlement.swapAggregate)"
                    .into(),
            ));
        }
        if router.tokens_owner != request.taker {
            return Err(RfqError::Validation(format!(
                "router order tokensOwner {} != taker {}",
                router.tokens_owner, request.taker
            )));
        }
        if router.receiver != request.receiver {
            return Err(RfqError::Validation(format!(
                "router order receiver {} != request receiver {}",
                router.receiver, request.receiver
            )));
        }
        if router.from_token != request.token_in {
            return Err(RfqError::Validation(format!(
                "router order fromToken {} != token_in {}",
                router.from_token, request.token_in
            )));
        }
        if !request.outputs().contains(&router.to_token) {
            return Err(RfqError::Validation(format!(
                "router order toToken {} is not an expected output token",
                router.to_token
            )));
        }
        if !router.exact_amount.is_positive() {
            return Err(RfqError::Validation(format!(
                "router exactAmount {} is not a positive exact-in amount",
                router.exact_amount
            )));
        }
        let exact: U256 = U256::try_from(router.exact_amount).unwrap_or(U256::MAX);
        if exact != request.amount_in {
            return Err(RfqError::Validation(format!(
                "router exactAmount {exact} != amount_in {}",
                request.amount_in
            )));
        }
    }

    // --- 4) expiry ---------------------------------------------------------
    if decoded.expiry != resp.expiry {
        return Err(RfqError::Validation(format!(
            "expiry mismatch: decoded order expiry={} response expiry={}",
            decoded.expiry, resp.expiry
        )));
    }
    let min_expiry = request
        .target_block_ts
        .saturating_add(cfg.expiry_safety_secs);
    if decoded.expiry <= min_expiry {
        return Err(RfqError::Validation(format!(
            "quote expires too early: expiry={} <= target_block_ts+safety={min_expiry}",
            decoded.expiry
        )));
    }

    // --- 5) taker / receiver ----------------------------------------------
    if decoded.taker_address != request.taker || decoded.taker_address != cfg.taker {
        return Err(RfqError::Validation(format!(
            "taker mismatch: decoded={} request={} config={}",
            decoded.taker_address, request.taker, cfg.taker
        )));
    }
    if decoded.receiver != request.receiver || decoded.receiver == Address::ZERO {
        return Err(RfqError::Validation(format!(
            "receiver mismatch: decoded={} expected={}",
            decoded.receiver, request.receiver
        )));
    }

    // --- 6) sell side exact ------------------------------------------------
    if decoded.taker_totals.len() != 1
        || decoded.taker_totals[0].0 != request.token_in
        || decoded.taker_totals[0].1 != request.amount_in
    {
        return Err(RfqError::Validation(format!(
            "sell side mismatch: decoded={:?} expected=({}, {})",
            decoded.taker_totals, request.token_in, request.amount_in
        )));
    }

    // --- 7) buy token set == expected outputs (deduplicated) ---------------
    let expected_outputs = request.outputs();
    if decoded
        .maker_totals
        .iter()
        .any(|(t, _)| *t == Address::ZERO)
    {
        return Err(RfqError::Validation(
            "zero address in maker output tokens".into(),
        ));
    }
    if decoded.maker_totals.len() != expected_outputs.len()
        || expected_outputs
            .iter()
            .any(|t| !decoded.maker_totals.iter().any(|(dt, _)| dt == t))
    {
        return Err(RfqError::Validation(format!(
            "buy token set mismatch: decoded={:?} expected={:?}",
            decoded
                .maker_totals
                .iter()
                .map(|(t, _)| *t)
                .collect::<Vec<_>>(),
            expected_outputs
        )));
    }

    // --- 8) JSON amounts must match the decoded aggregate exactly ---------
    let json_sell = parse_token_map(&resp.sell_tokens)?;
    let json_buy = parse_token_map(&resp.buy_tokens)?;

    if json_sell.len() != 1 || json_sell.get(&request.token_in).copied() != Some(request.amount_in)
    {
        return Err(RfqError::Validation(format!(
            "sellTokens JSON does not match request: got {:?}",
            json_sell
        )));
    }
    if json_buy.len() != decoded.maker_totals.len() {
        return Err(RfqError::Validation(format!(
            "buyTokens JSON has {} tokens, decoded order has {}",
            json_buy.len(),
            decoded.maker_totals.len()
        )));
    }
    for (token, amount) in &decoded.maker_totals {
        match json_buy.get(token) {
            Some(v) if v == amount => {}
            other => {
                return Err(RfqError::Validation(format!(
                    "buyTokens JSON mismatch for {token}: json={other:?} decoded={amount}"
                )))
            }
        }
    }

    // --- 9) filledTakerAmount: full fill only -----------------------------
    if !(decoded.filled_taker_amount.is_zero() || decoded.filled_taker_amount == request.amount_in)
    {
        return Err(RfqError::Validation(format!(
            "unexpected partial fill: filledTakerAmount={} amount_in={}",
            decoded.filled_taker_amount, request.amount_in
        )));
    }

    // --- 10) build the quote ----------------------------------------------
    Ok(RfqQuote {
        provider_id: "bebop".to_string(),
        quote_id: resp.quote_id.clone(),
        chain_id: resp.chain_id,
        taker: decoded.taker_address,
        receiver: decoded.receiver,
        token_in: request.token_in,
        amount_in: request.amount_in,
        buy: decoded.maker_totals.clone(),
        expiry: U256::from(decoded.expiry),
        exec_to,
        exec_calldata: calldata,
        approval_target,
        approval_type: approval_type.to_string(),
        gas_estimate: resp.tx.gas.unwrap_or(cfg.default_gas_estimate),
    })
}

fn parse_token_map(
    map: &HashMap<String, BebopTokenAmount>,
) -> Result<BTreeMap<Address, U256>, RfqError> {
    let mut out = BTreeMap::new();
    for (addr_str, tok) in map {
        let addr = parse_address(addr_str)?;
        let amount = parse_u256(&tok.amount)?;
        if out.insert(addr, amount).is_some() {
            return Err(RfqError::Validation(format!(
                "duplicate token {addr} in response token map"
            )));
        }
    }
    Ok(out)
}
