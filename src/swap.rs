//! Generic exact-in swap entry point.
//!
//! This module implements [`SwapCalculator`] for [`DexAggregator`]. It reuses
//! the same discovery / evaluation / split / tolerance core as liquidation
//! routing, but drops liquidation-only steps:
//!
//! - no `target_output_amount` ladder (binary downgrade search),
//! - no ternary profit search or `incentive_factor`,
//! - no `profit_to_native` second leg,
//! - no `InsufficientOutput` re-scaling; the caller supplies `min_output_amount`.
//!
//! The public liquidation entry (`RouteCalculator`) is unchanged.

use crate::aggregator::DexAggregator;
use crate::interface::{
    SwapBatchRequest, SwapCalculationRequest, SwapCalculator, SwapRequest, SwapResult, SwapRoute,
};
use crate::timing::RouteTimingStats;
use crate::types::{amount_to_usd, RouteError};
use alloy::network::Network;
use alloy::primitives::U256;
use alloy::providers::Provider;
use amms::state_space::StateSpace;
use async_trait::async_trait;
use std::time::Instant;

impl<N, P> DexAggregator<N, P>
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    #[allow(clippy::too_many_arguments)]
    fn compute_swap_with_snapshot(
        &self,
        swap: &SwapRequest,
        gas_price_wei: U256,
        native_token_price_usd: f64,
        input_token_price_usd: f64,
        output_token_price_usd: f64,
        state_snapshot: &StateSpace,
        timing: &RouteTimingStats,
    ) -> anyhow::Result<SwapResult> {
        // Same-asset swap: no pool interaction; only min-output check applies.
        if swap.input_asset == swap.output_asset {
            if swap.input_amount < swap.min_output_amount {
                return Err(RouteError::InsufficientOutput {
                    max_output: swap.input_amount,
                    expected: swap.min_output_amount,
                    token_in: swap.input_asset,
                    token_out: swap.output_asset,
                    amount_in: swap.input_amount,
                }
                .into());
            }
            let route = SwapRoute {
                steps: Vec::new(),
                min_amount_out: swap.min_output_amount,
                recipient: swap.recipient,
                deadline: U256::from(swap.deadline),
                split_count: 0,
            };
            return Ok(SwapResult {
                route,
                amount_out: swap.input_amount,
                estimated_gas: 0,
            });
        }

        let input_decimals = self
            .token_decimals
            .get(&swap.input_asset)
            .copied()
            .filter(|&d| d > 0)
            .unwrap_or(18);
        let output_decimals = self
            .token_decimals
            .get(&swap.output_asset)
            .copied()
            .filter(|&d| d > 0)
            .unwrap_or(18);

        // Convert gas cost (native) into output-token units, matching the
        // liquidation Step 1 conversion used for path ranking.
        let gas_to_output_multiplier =
            if output_token_price_usd.is_finite() && output_token_price_usd > 0.0 {
                (gas_price_wei.to::<u128>() as f64 / 1e18)
                    * (native_token_price_usd / output_token_price_usd)
                    * 10f64.powi(output_decimals as i32)
            } else {
                0.0
            };

        let use_split = swap.use_split.unwrap_or_else(|| {
            let input_usd = amount_to_usd(swap.input_amount, input_decimals, input_token_price_usd);
            input_usd >= self.split_routing_threshold_usd()
        });

        let split_result = self.compute_route_for_swap(
            swap.input_asset,
            swap.output_asset,
            swap.input_amount,
            swap.min_output_amount,
            state_snapshot,
            gas_to_output_multiplier,
            input_token_price_usd,
            use_split,
            Some(timing),
        )?;

        if split_result.total_amount_out < swap.min_output_amount {
            return Err(RouteError::InsufficientOutput {
                max_output: split_result.total_amount_out,
                expected: swap.min_output_amount,
                token_in: swap.input_asset,
                token_out: swap.output_asset,
                amount_in: swap.input_amount,
            }
            .into());
        }

        let estimated_gas: u64 = split_result.splits.iter().map(|s| s.gas_estimate).sum();
        let amount_out = split_result.total_amount_out;
        let route = self.build_swap_route(
            split_result,
            swap.recipient,
            swap.deadline,
            swap.min_output_amount,
        );

        Ok(SwapResult {
            route,
            amount_out,
            estimated_gas,
        })
    }
}

#[async_trait]
impl<N, P> SwapCalculator for DexAggregator<N, P>
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    async fn calculate_swap(&self, request: SwapCalculationRequest) -> anyhow::Result<SwapResult> {
        let total_started = Instant::now();
        let timing = RouteTimingStats::default();
        let swap = request.swap;
        let pricing = request.pricing;

        let mut state_snapshot = StateSpace::default();
        if swap.input_asset != swap.output_asset {
            let snapshot_started = Instant::now();
            state_snapshot = {
                let state_guard = self.state_manager.state.read().await;
                self.build_state_snapshot_for_pairs(
                    &state_guard,
                    &[(swap.input_asset, swap.output_asset)],
                    Some(&timing),
                )
            };
            RouteTimingStats::add_elapsed(&timing.snapshot_nanos, snapshot_started);
        }

        let result = self.compute_swap_with_snapshot(
            &swap,
            pricing.gas_price_wei,
            pricing.native_token_price_usd,
            pricing.input_token_price_usd,
            pricing.output_token_price_usd,
            &state_snapshot,
            &timing,
        );

        timing.record_total(total_started);
        let snapshot = timing.snapshot();
        tracing::info!(
            target: "dex_aggregator::timing",
            "route_timing ok={} kind=swap {}",
            result.is_ok(),
            snapshot.to_log_fields()
        );
        result
    }

    async fn batch_calculate_swaps(
        &self,
        request: SwapBatchRequest,
    ) -> Vec<anyhow::Result<SwapResult>> {
        let swaps = request.swaps;
        let pricing = request.pricing;
        if swaps.is_empty() {
            return Vec::new();
        }

        let state_snapshot = {
            let state_guard = self.state_manager.state.read().await;
            let pairs: Vec<(alloy::primitives::Address, alloy::primitives::Address)> = swaps
                .iter()
                .filter(|s| s.input_asset != s.output_asset)
                .map(|s| (s.input_asset, s.output_asset))
                .collect();
            self.build_state_snapshot_for_pairs(&state_guard, &pairs, None)
        };

        use rayon::prelude::*;

        swaps
            .par_iter()
            .map(|swap| {
                let timing = RouteTimingStats::default();
                let started = Instant::now();
                let input_price = pricing.token_price_usd(swap.input_asset).unwrap_or(1.0);
                let output_price = pricing.token_price_usd(swap.output_asset).unwrap_or(1.0);

                let result = self.compute_swap_with_snapshot(
                    swap,
                    pricing.gas_price_wei,
                    pricing.native_token_price_usd,
                    input_price,
                    output_price,
                    &state_snapshot,
                    &timing,
                );

                timing.record_total(started);
                let snapshot = timing.snapshot();
                tracing::info!(
                    target: "dex_aggregator::timing",
                    "route_timing ok={} kind=swap batch=true {}",
                    result.is_ok(),
                    snapshot.to_log_fields()
                );
                result
            })
            .collect()
    }
}
