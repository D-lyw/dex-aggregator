//! Bebop RFQ provider: Spot RFQ API client + signed-order calldata validation.
//!
//! The provider is responsible for:
//! - calling `GET /pmm/{network}/v3/quote` once per opportunity (never cached);
//! - decoding and validating the returned signed-order calldata;
//! - returning the original calldata (never rebuilt) plus its metadata.
//!
//! It does NOT compare candidates or touch `StateSpace` / the AMM path graph.

pub mod api;
pub mod types;
pub mod validate;

use alloy::primitives::{address, Address, Bytes, U256};
use async_trait::async_trait;

use crate::config::RfqConfig;
use crate::rfq::bebop::api::BebopApiClient;
use crate::rfq::bebop::validate::{validate_quote_response, BebopValidationConfig};
use crate::rfq::{RfqProvider, RfqQuote, RfqQuoteRequest};

/// 老版直接结算合约 `BebopSettlement`（赢家交易调用的 `swapAggregate`）。
pub const BEBOP_SETTLEMENT_V2: Address = address!("bbbbbBB520d69a9775E85b458C58c648259FAD5F");
/// 新版 `BebopRouter`（v3 quote 在 Standard approval 下的默认 `tx.to`；内部
/// 包 `BebopRouter.swap` → `bebopPmmCalldata` 再调 `BebopSettlement`）。
pub const BEBOP_ROUTER: Address = address!("Beb0009ACa35087ce7cCF11637E24dd1Aad3bf2A");
/// Uniswap `Permit2`（Permit2 模式下的 `approvalTarget`；默认不接受 Permit2 报价）。
pub const PERMIT2: Address = address!("000000000022D473030F116dDEE9F6B43aC78BA3");

/// Bebop API 的 `{network}` 路径段（来源：`GET /pmm/chains` 文档）。
pub fn network_for_chain(chain_id: u64) -> Option<&'static str> {
    match chain_id {
        1 => Some("ethereum"),
        10 => Some("optimism"),
        56 => Some("bsc"),
        137 => Some("polygon"),
        8453 => Some("base"),
        42161 => Some("arbitrum"),
        999 => Some("hyperevm"),
        4663 => Some("robinhood"),
        _ => None,
    }
}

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
    /// `approvalType` (`Standard`): how the input token must be approved.
    pub approval_type: String,
    /// Unix seconds; on-chain settlement requires `block.timestamp < expiry`.
    pub expiry: U256,
    /// Normalized gas estimate (`gas_intrinsic_deduction` applied), same basis
    /// as the AMM Router `AggregatedSwapRoutes.estimated_gas`.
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
    allowed_approval_types: Vec<String>,
    default_gas_estimate: u64,
}

impl BebopRfqProvider {
    /// Build a provider from `RfqConfig` and the aggregator `chain_id`.
    ///
    /// Fail-fast: `RfqConfig::validate` runs first, so a half-configured RFQ
    /// (zero taker, empty whitelists, ...) fails at construction instead of
    /// silently rejecting every quote.
    pub fn from_config(cfg: &RfqConfig, chain_id: u64) -> anyhow::Result<Self> {
        cfg.validate(chain_id)?;
        if cfg
            .api_key
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            tracing::warn!(
                "BEBOP_API_KEY 未配置：将以 demo 模式请求报价（价差被放大 + 严格限流），仅适合联调"
            );
        }
        let client = BebopApiClient::new(
            cfg.api_base_url.clone(),
            cfg.api_network.clone(),
            cfg.api_key.clone(),
            cfg.request_timeout,
            cfg.expiry_type.clone(),
            cfg.approval_type.clone(),
            cfg.origin_address,
            cfg.user_region.clone(),
            cfg.limit_amount,
        )?;
        Ok(Self {
            client,
            chain_id,
            taker: cfg.taker,
            settlement_whitelist: cfg.settlement_whitelist.clone(),
            approval_target_whitelist: cfg.approval_target_whitelist.clone(),
            expiry_safety_secs: cfg.expiry_safety_secs,
            allowed_approval_types: cfg.allowed_approval_types.clone(),
            default_gas_estimate: cfg.default_gas_estimate,
        })
    }

    fn validation_config(&self) -> BebopValidationConfig<'_> {
        BebopValidationConfig {
            chain_id: self.chain_id,
            taker: self.taker,
            settlement_whitelist: &self.settlement_whitelist,
            approval_target_whitelist: &self.approval_target_whitelist,
            expiry_safety_secs: self.expiry_safety_secs,
            allowed_approval_types: &self.allowed_approval_types,
            default_gas_estimate: self.default_gas_estimate,
        }
    }

    /// 当前 provider 使用的 API client（用于 probe 工具 / 调试）。
    pub fn client(&self) -> &BebopApiClient {
        &self.client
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
