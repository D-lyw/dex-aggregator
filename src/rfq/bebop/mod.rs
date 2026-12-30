//! Bebop RFQ provider: Spot RFQ API client + signed-order calldata validation.
//!
//! The provider is responsible for:
//! - calling `GET /pmm/{network}/v3/quote` once per opportunity;
//! - decoding and validating the returned signed-order calldata;
//! - returning the original calldata (never rebuilt) plus its metadata.
//!
//! It does NOT compare candidates or touch `StateSpace` / the AMM path graph.

pub mod api;
pub mod types;
pub mod validate;

use alloy::primitives::{Address, Bytes, U256};
use async_trait::async_trait;

use crate::config::RfqConfig;
use crate::rfq::bebop::api::BebopApiClient;
use crate::rfq::bebop::validate::{validate_quote_response, BebopValidationConfig};
use crate::rfq::{RfqProvider, RfqQuote, RfqQuoteRequest};

/// Execution plan for a Bebop RFQ winner (`ExecutionPlan::Rfq`).
///
/// Handed to the execution layer as an RFQ execution request. The execution
/// layer needs a dedicated entry (e.g. `DexRouter.swapRfq(...)`); it must not
/// assume the single-output `swap(SwapRoute)` can execute this plan.
#[derive(Debug, Clone)]
pub struct BebopRfqPlan {
    pub provider_id: String,
    pub quote_id: String,
    /// Must equal `RfqConfig.taker` (DexRouter) — the `msg.sender` to settlement.
    pub taker: Address,
    /// Must equal `RouteRequest.recipient`.
    pub receiver: Address,
    pub token_in: Address,
    pub amount_in: U256,
    /// Aggregated buy outputs (e.g. debt asset + WETH), sorted by token address.
    pub buy: Vec<(Address, U256)>,
    /// Whitelisted settlement / router target (`tx.to`).
    pub exec_to: Address,
    /// Original signed-order calldata returned by the provider. Never rebuilt.
    pub exec_calldata: Bytes,
    /// Whitelisted spender for the input-token allowance (`approvalTarget`).
    pub approval_target: Address,
    /// Unix seconds; on-chain settlement requires `block.timestamp < expiry`.
    pub expiry: U256,
    /// Normalized gas estimate (`gas_intrinsic_deduction` applied), same basis
    /// as the local `AggregatedSwapRoutes.estimated_gas`.
    pub gas_estimate: u64,
}

/// Bebop Spot RFQ provider.
#[derive(Debug, Clone)]
pub struct BebopRfqProvider {
    client: BebopApiClient,
    chain_id: u64,
    taker: Address,
    settlement_whitelist: Vec<Address>,
    approval_target_whitelist: Vec<Address>,
    expiry_safety_secs: u64,
}

impl BebopRfqProvider {
    /// Build a provider from `RfqConfig` and the aggregator `chain_id`.
    pub fn from_config(cfg: &RfqConfig, chain_id: u64) -> anyhow::Result<Self> {
        let client = BebopApiClient::new(
            cfg.api_base_url.clone(),
            cfg.api_network.clone(),
            cfg.api_key.clone(),
            cfg.request_timeout,
            cfg.expiry_type.clone(),
            cfg.limit_amount,
        )?;
        Ok(Self {
            client,
            chain_id,
            taker: cfg.taker,
            settlement_whitelist: cfg.settlement_whitelist.clone(),
            approval_target_whitelist: cfg.approval_target_whitelist.clone(),
            expiry_safety_secs: cfg.expiry_safety_secs,
        })
    }

    fn validation_config(&self) -> BebopValidationConfig<'_> {
        BebopValidationConfig {
            chain_id: self.chain_id,
            taker: self.taker,
            settlement_whitelist: &self.settlement_whitelist,
            approval_target_whitelist: &self.approval_target_whitelist,
            expiry_safety_secs: self.expiry_safety_secs,
        }
    }
}

#[async_trait]
impl RfqProvider for BebopRfqProvider {
    fn provider_id(&self) -> &'static str {
        "bebop"
    }

    async fn quote(&self, request: RfqQuoteRequest) -> anyhow::Result<RfqQuote> {
        if request.chain_id != self.chain_id {
            return Err(crate::rfq::RfqError::Validation(format!(
                "provider chain id mismatch: request={} provider={}",
                request.chain_id, self.chain_id
            ))
            .into());
        }
        let response = self.client.fetch_quote(&request).await?;
        let cfg = self.validation_config();
        let quote = validate_quote_response(&response, &request, &cfg)?;
        Ok(quote)
    }
}
