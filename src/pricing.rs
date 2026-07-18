use alloy::primitives::{Address, U256};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, Clone, Copy)]
pub struct RoutePricingContext {
    pub gas_price_wei: U256,
    pub native_token_price_usd: f64,
    pub input_token_price_usd: f64,
    pub output_token_price_usd: f64,
}

#[derive(Debug, Clone)]
pub struct RoutePricingSnapshot {
    pub gas_price_wei: U256,
    pub native_token_price_usd: f64,
    pub token_prices_usd: Arc<HashMap<Address, f64>>,
}

impl RoutePricingSnapshot {
    pub fn token_price_usd(&self, token: Address) -> Option<f64> {
        self.token_prices_usd.get(&token).copied()
    }
}
