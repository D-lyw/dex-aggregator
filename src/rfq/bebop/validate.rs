//! Validation of a Bebop quote response against the request and config.
//!
//! Treat the provider response as untrusted input. `tx.data` is decoded only to
//! validate; the quote's original bytes are returned untouched (`exec_calldata`).

use std::collections::{BTreeMap, HashMap};

use alloy::primitives::{Address, U256};

use crate::rfq::bebop::types::{
    decode_swap_aggregate, parse_address, parse_hex_bytes, parse_u256, BebopQuoteResponse,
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
}

/// Validate a provider response and turn it into an executable [`RfqQuote`].
///
/// Checks (see `docs/rfq-integration.md` §7):
/// 1. `expiry > target_block_ts + safety`;
/// 2. decodes `tx.data` (only `swapAggregate` is supported for now);
/// 3. `taker == config.taker`;
/// 4. `receiver == request.receiver` (non-zero);
/// 5. sell token/amount exactly equals the request;
/// 6. buy token set equals `{output_asset, wrapped_native}` (deduplicated);
/// 7. aggregated buy amounts match the response JSON numbers exactly;
/// 8. `tx.to` and `approval_target` are whitelisted;
/// 9. chain id matches;
/// 10. `filledTakerAmount` is either 0 (full fill) or exactly `amount_in`.
pub fn validate_quote_response(
    resp: &BebopQuoteResponse,
    request: &RfqQuoteRequest,
    cfg: &BebopValidationConfig<'_>,
) -> Result<RfqQuote, RfqError> {
    // --- 0) request sanity -------------------------------------------------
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

    // --- 1) whitelists (never trust provider-supplied addresses) ----------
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

    // --- 2) decode calldata ------------------------------------------------
    let calldata = parse_hex_bytes(&resp.tx.data)?;
    let decoded = decode_swap_aggregate(calldata.as_ref())?;

    // --- 3) expiry ---------------------------------------------------------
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

    // --- 4) taker / receiver ----------------------------------------------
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

    // --- 5) sell side exact ------------------------------------------------
    if decoded.taker_totals.len() != 1
        || decoded.taker_totals[0].0 != request.token_in
        || decoded.taker_totals[0].1 != request.amount_in
    {
        return Err(RfqError::Validation(format!(
            "sell side mismatch: decoded={:?} expected=({}, {})",
            decoded.taker_totals, request.token_in, request.amount_in
        )));
    }

    // --- 6) buy token set == expected outputs (deduplicated) ---------------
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

    // --- 7) JSON amounts must match the decoded aggregate exactly ---------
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

    // --- 8) filledTakerAmount: full fill only -----------------------------
    if !(decoded.filled_taker_amount.is_zero() || decoded.filled_taker_amount == request.amount_in)
    {
        return Err(RfqError::Validation(format!(
            "unexpected partial fill: filledTakerAmount={} amount_in={}",
            decoded.filled_taker_amount, request.amount_in
        )));
    }

    // --- 9) build the quote ------------------------------------------------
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
        gas_estimate: resp.tx.gas.unwrap_or(0),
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
