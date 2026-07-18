use alloy::primitives::Address;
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
