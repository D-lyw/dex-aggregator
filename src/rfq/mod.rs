//! RFQ (request-for-quote) execution candidate support.
//!
//! RFQ quotes are signed, taker-bound, short-lived one-shot orders. They are
//! **not** pools: nothing here touches `StateSpace`, the AMM pool index or the
//! path graph.
//!
//! This module provides:
//! - [`RfqProvider`] / [`RfqQuoteRequest`] / [`RfqQuote`] — venue-agnostic quote types;
//! - [`PendingRfqQuote`] — spawned quote task with caller deadline, abort-on-drop;
//! - pure scoring helpers sharing one accounting convention with the local route
//!   (`local_economics`, `rfq_economics`, `gas_cost_usd`, `select_plan`).

pub mod bebop;

pub use bebop::{BebopRfqPlan, BebopRfqProvider};

use alloy::primitives::{Address, Bytes, U256};
use async_trait::async_trait;
use std::sync::Arc;
use std::time::Instant;

use crate::interface::{AggregatedSwapRoutes, ExecutionPlan, LocalCandidate};

/// Per-opportunity RFQ context supplied by the caller.
///
/// Only carries data that is not already in [`crate::interface::RouteRequest`]:
/// - `deadline`: absolute wall-clock deadline for the RFQ round-trip;
/// - `target_block_ts`: expected block timestamp (unix seconds) of the block the
///   liquidation will land in, used for the quote expiry check.
#[derive(Debug, Clone, Copy)]
pub struct RfqContext {
    pub deadline: Instant,
    pub target_block_ts: u64,
}

impl RfqContext {
    pub fn new(deadline: Instant, target_block_ts: u64) -> Self {
        Self {
            deadline,
            target_block_ts,
        }
    }

    /// Convenience constructor: `deadline = Instant::now() + timeout`.
    pub fn from_timeout(timeout: std::time::Duration, target_block_ts: u64) -> Self {
        Self {
            deadline: Instant::now() + timeout,
            target_block_ts,
        }
    }
}

/// Quote request passed to an [`RfqProvider`].
#[derive(Debug, Clone)]
pub struct RfqQuoteRequest {
    pub chain_id: u64,
    /// Contract that calls the settlement (`msg.sender`) — `RfqConfig.taker` (DexRouter).
    pub taker: Address,
    /// Recipient of the bought tokens — `RouteRequest.recipient`.
    pub receiver: Address,
    pub token_in: Address,
    pub amount_in: U256,
    /// Debt asset. Must be covered by the quote.
    pub output_asset: Address,
    /// Wrapped native token used for profit accounting.
    pub wrapped_native: Address,
    /// Minimum acceptable amount of `output_asset` (repay requirement).
    pub target_output_amount: U256,
    pub target_block_ts: u64,
}

impl RfqQuoteRequest {
    /// Distinct output tokens to ask for, in a stable order (deduplicated when
    /// `output_asset == wrapped_native`).
    pub fn outputs(&self) -> Vec<Address> {
        let mut v = vec![self.output_asset];
        if self.wrapped_native != self.output_asset {
            v.push(self.wrapped_native);
        }
        v
    }
}

/// A validated, executable RFQ quote (venue-agnostic).
#[derive(Debug, Clone)]
pub struct RfqQuote {
    pub provider_id: String,
    pub quote_id: String,
    pub chain_id: u64,
    pub taker: Address,
    pub receiver: Address,
    pub token_in: Address,
    pub amount_in: U256,
    /// Aggregated buy outputs (e.g. `[debt asset, WETH]`), sorted by token address.
    pub buy: Vec<(Address, U256)>,
    /// Unix seconds. On-chain settlement requires `block.timestamp < expiry`.
    pub expiry: U256,
    /// Target contract of the settlement call (`tx.to`); whitelisted.
    pub exec_to: Address,
    /// Original calldata returned by the provider. Never rebuilt from decoded fields.
    pub exec_calldata: Bytes,
    /// Spender of the input-token allowance for this quote; whitelisted.
    pub approval_target: Address,
    /// Raw provider gas estimate (may include intrinsic tx cost; normalized via
    /// `RfqConfig.gas_intrinsic_deduction` before comparison).
    pub gas_estimate: u64,
}

#[async_trait]
pub trait RfqProvider: Send + Sync {
    fn provider_id(&self) -> &'static str;

    /// Request one quote at the exact original amount.
    ///
    /// Providers must not cache quotes (signed + maker-nonce-bound + short-lived)
    /// and must not mutate the returned calldata.
    async fn quote(&self, request: RfqQuoteRequest) -> anyhow::Result<RfqQuote>;
}

/// Error type for the Bebop RFQ adapter and the shared validation helpers.
#[derive(Debug, thiserror::Error)]
pub enum RfqError {
    #[error("http request failed: {0}")]
    Http(String),
    #[error("response parse failed: {0}")]
    Parse(String),
    #[error("calldata decode failed: {0}")]
    Decode(String),
    #[error("quote validation failed: {0}")]
    Validation(String),
}

// ---------------------------------------------------------------------------
// Scoring helpers (pure; unit-testable without a live provider)
// ---------------------------------------------------------------------------

/// Convert a raw token amount to a human float without panicking on large U256.
pub fn raw_amount_to_f64(amount: U256, decimals: u8) -> f64 {
    let v = amount.to_string().parse::<f64>().unwrap_or(0.0);
    v / 10f64.powi(decimals as i32)
}

/// Gas cost in USD for `gas_units` at `gas_price_wei` with native token price.
pub fn gas_cost_usd(gas_units: u64, gas_price_wei: U256, native_price_usd: f64) -> f64 {
    let gas_price_eth = gas_price_wei.to_string().parse::<f64>().unwrap_or(0.0) / 1e18;
    (gas_units as f64) * gas_price_eth * native_price_usd
}

/// Local candidate economics in the shared comparison convention:
///
/// ```text
/// local_gross_usd = routes.estimated_output_usd   (WETH profit before gas)
/// local_net_usd   = local_gross_usd - local_gas_cost_usd
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalEconomics {
    pub gross_usd: f64,
    pub gas_cost_usd: f64,
    pub net_usd: f64,
}

pub fn local_economics(
    routes: &AggregatedSwapRoutes,
    gas_price_wei: U256,
    native_price_usd: f64,
) -> LocalEconomics {
    let gross_usd = routes.estimated_output_usd;
    let gas = gas_cost_usd(routes.estimated_gas, gas_price_wei, native_price_usd);
    LocalEconomics {
        gross_usd,
        gas_cost_usd: gas,
        net_usd: gross_usd - gas,
    }
}

/// RFQ candidate economics after the hard debt-coverage gate.
#[derive(Debug, Clone, Copy)]
pub struct RfqEconomics {
    /// `buy[output_asset] - target_output_amount`.
    pub debt_surplus: U256,
    pub gross_usd: f64,
    pub gas_cost_usd: f64,
    pub net_usd: f64,
    /// Provider gas after `gas_intrinsic_deduction` (same basis as local estimate).
    pub gas_units: u64,
}

/// Evaluate an RFQ quote with the common profit/gas formula.
///
/// - Hard gate: `buy[output_asset] >= target_output_amount`; a WETH profit cannot
///   cover a debt-asset shortfall.
/// - `target_output_amount` is subtracted once (not twice).
/// - When `output_asset == wrapped_native`, the output set is deduplicated.
#[allow(clippy::too_many_arguments)]
pub fn rfq_economics(
    buy: &[(Address, U256)],
    output_asset: Address,
    wrapped_native: Address,
    target_output_amount: U256,
    output_price_usd: f64,
    native_price_usd: f64,
    output_decimals: u8,
    native_decimals: u8,
    gas_estimate_raw: u64,
    gas_intrinsic_deduction: u64,
    gas_price_wei: U256,
    explicit_fee_usd: f64,
) -> Result<RfqEconomics, String> {
    let debt_out = buy
        .iter()
        .find(|(t, _)| *t == output_asset)
        .map(|(_, a)| *a)
        .ok_or_else(|| format!("missing output_asset {output_asset} in buy set"))?;

    if debt_out < target_output_amount {
        return Err(format!(
            "debt shortfall: buy[{output_asset}]={debt_out} < target_output_amount={target_output_amount}"
        ));
    }

    let debt_surplus = debt_out - target_output_amount;

    let gross_usd = if output_asset == wrapped_native {
        // Deduplicated output: the only token is the wrapped native token.
        raw_amount_to_f64(debt_surplus, output_decimals) * output_price_usd
    } else {
        let weth_out = buy
            .iter()
            .find(|(t, _)| *t == wrapped_native)
            .map(|(_, a)| *a)
            .unwrap_or(U256::ZERO);
        raw_amount_to_f64(debt_surplus, output_decimals) * output_price_usd
            + raw_amount_to_f64(weth_out, native_decimals) * native_price_usd
    };

    let gas_units = gas_estimate_raw.saturating_sub(gas_intrinsic_deduction);
    let gas_cost = gas_cost_usd(gas_units, gas_price_wei, native_price_usd);
    let net_usd = gross_usd - gas_cost - explicit_fee_usd;

    Ok(RfqEconomics {
        debt_surplus,
        gross_usd,
        gas_cost_usd: gas_cost,
        net_usd,
        gas_units,
    })
}

/// Choose between the local original-scale candidate and the RFQ candidate.
///
/// RFQ wins only when it is strictly better than local by more than
/// `comparison_margin_usd` (a small safety margin, e.g. 0.0–1.0 USD). Returns
/// the selected plan and its label (`"local"` / `"rfq"`).
pub fn select_plan(
    local: Option<&LocalCandidate>,
    rfq: Option<(&BebopRfqPlan, f64)>,
    comparison_margin_usd: f64,
) -> Option<(ExecutionPlan, &'static str)> {
    match (local, rfq) {
        (Some(local), Some((rfq_plan, rfq_net_usd))) => {
            if rfq_net_usd > local.net_profit_usd + comparison_margin_usd {
                Some((ExecutionPlan::Rfq(rfq_plan.clone()), "rfq"))
            } else {
                Some((
                    ExecutionPlan::Local {
                        routes: local.routes.clone(),
                        downgrade_info: local.downgrade_info.clone(),
                    },
                    "local",
                ))
            }
        }
        (Some(local), None) => Some((
            ExecutionPlan::Local {
                routes: local.routes.clone(),
                downgrade_info: local.downgrade_info.clone(),
            },
            "local",
        )),
        (None, Some((rfq_plan, _))) => Some((ExecutionPlan::Rfq(rfq_plan.clone()), "rfq")),
        (None, None) => None,
    }
}

// ---------------------------------------------------------------------------
// Async quote task handle (spawn + deadline + abort-on-drop)
// ---------------------------------------------------------------------------

/// A spawned RFQ quote request.
///
/// Dropping it aborts the underlying task, so cancelling the caller future
/// (e.g. a new block superseded the opportunity) cancels the in-flight HTTP call.
pub struct PendingRfqQuote {
    handle: Option<tokio::task::JoinHandle<anyhow::Result<RfqQuote>>>,
}

impl PendingRfqQuote {
    /// Spawn the provider request onto the current Tokio runtime.
    ///
    /// The provider is cloned as `Arc<dyn RfqProvider>` and the request is owned,
    /// so the spawned future is `'static`.
    pub fn spawn(provider: Arc<dyn RfqProvider>, request: RfqQuoteRequest) -> Self {
        let handle = tokio::spawn(async move { provider.quote(request).await });
        Self {
            handle: Some(handle),
        }
    }

    /// Wait for the quote until `deadline`.
    ///
    /// All failure modes (provider error, task panic, timeout) become
    /// `Err(String)`; this never fails the local candidate.
    pub async fn wait_until(mut self, deadline: Instant) -> Result<RfqQuote, String> {
        let Some(mut handle) = self.handle.take() else {
            return Err("rfq task already consumed".to_string());
        };
        match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), &mut handle).await {
            Ok(Ok(Ok(quote))) => Ok(quote),
            Ok(Ok(Err(err))) => Err(format!("rfq provider error: {err}")),
            Ok(Err(join_err)) => Err(format!("rfq task join error: {join_err}")),
            Err(_) => {
                handle.abort();
                Err("rfq quote timed out".to_string())
            }
        }
    }
}

impl Drop for PendingRfqQuote {
    fn drop(&mut self) {
        if let Some(h) = self.handle.take() {
            h.abort();
        }
    }
}
