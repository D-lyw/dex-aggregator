use alloy::primitives::{Address, U256};
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct DexAggregatorConfig {
    pub chain_id: u64,
    pub enabled: bool,
    pub pool_index_path: PathBuf,
    pub wrapped_native: Address,
    pub native_aliases: Vec<Address>,
    pub bridge_tokens: Vec<Address>,
    pub ignored_tokens: HashSet<Address>,
    pub split_max_splits: usize,
    pub split_routing_threshold_usd: f64,
    pub realtime_ws_endpoints: Vec<String>,
    pub sync_intervals: AmmSyncIntervals,
    /// Optional RFQ candidate configuration. `None` (or `enabled == false`)
    /// keeps the legacy local-only behaviour of `calculate_execution_candidates`.
    pub rfq: Option<RfqConfig>,
}

impl DexAggregatorConfig {
    pub fn is_ignored_token(&self, token: Address) -> bool {
        self.ignored_tokens.contains(&token)
    }

    pub fn should_suppress_pair_alert(&self, token_in: Address, token_out: Address) -> bool {
        self.is_ignored_token(token_in) || self.is_ignored_token(token_out)
    }
}

#[derive(Debug, Clone)]
pub struct AmmSyncIntervals {
    pub non_event_sync: Duration,
    pub curve_sync: Duration,
    pub drift_probe: Duration,
    pub slipstream_fee_sync: Duration,
    pub maintenance: Duration,
}

impl Default for AmmSyncIntervals {
    fn default() -> Self {
        Self {
            non_event_sync: Duration::from_secs(370),
            curve_sync: Duration::from_secs(190),
            drift_probe: Duration::from_secs(210),
            slipstream_fee_sync: Duration::from_secs(295),
            maintenance: Duration::from_secs(470),
        }
    }
}

/// RFQ provider kind (only Bebop is wired up initially).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RfqProviderKind {
    Bebop,
}

/// RFQ candidate configuration.
///
/// `enabled == false` (or `DexAggregatorConfig::rfq == None`) keeps the legacy
/// local-only behavior. API credentials are read from deployment configuration
/// (environment variable is recommended) and must never be logged.
#[derive(Debug, Clone)]
pub struct RfqConfig {
    pub enabled: bool,
    pub provider: RfqProviderKind,
    /// Base URL, e.g. `https://api.bebop.xyz`.
    pub api_base_url: String,
    /// Network path segment, e.g. `ethereum`.
    pub api_network: String,
    /// Bearer API key. Without one Bebop returns widened demo-mode quotes.
    pub api_key: Option<String>,
    /// Address that calls the settlement (`msg.sender`): the DexRouter contract.
    pub taker: Address,
    /// Whitelisted settlement/router targets (`tx.to`).
    pub settlement_whitelist: Vec<Address>,
    /// Whitelisted approval targets (`approvalTarget`).
    pub approval_target_whitelist: Vec<Address>,
    /// Minimum remaining seconds between `target_block_ts` and quote expiry.
    pub expiry_safety_secs: u64,
    /// HTTP timeout for a single quote request.
    pub request_timeout: Duration,
    /// RFQ must beat local net profit by at least this many USD to be selected.
    pub comparison_margin_usd: f64,
    /// Subtract this from the provider `tx.gas` to match the local gas basis
    /// (local `estimated_gas` does not include the 21,000 intrinsic cost).
    pub gas_intrinsic_deduction: u64,
    /// Extra explicit fee (USD) to subtract from the RFQ candidate if it is not
    /// already netted out of the quoted buy amounts.
    pub explicit_fee_usd: f64,
    /// Optional `limit_amount` sent on the quote request. Semantics for
    /// multi-buy quotes are provider-specific (see docs §12); `None` = not sent.
    pub limit_amount: Option<U256>,
    /// Bebop `expiry_type`: `short` or `standard`.
    pub expiry_type: String,
}

impl Default for RfqConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: RfqProviderKind::Bebop,
            api_base_url: "https://api.bebop.xyz".to_string(),
            api_network: "ethereum".to_string(),
            api_key: None,
            taker: Address::ZERO,
            settlement_whitelist: Vec::new(),
            approval_target_whitelist: Vec::new(),
            expiry_safety_secs: 2,
            request_timeout: Duration::from_secs(2),
            comparison_margin_usd: 0.0,
            gas_intrinsic_deduction: 21_000,
            explicit_fee_usd: 0.0,
            limit_amount: None,
            expiry_type: "short".to_string(),
        }
    }
}
