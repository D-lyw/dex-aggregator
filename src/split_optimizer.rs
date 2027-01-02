//! Split Optimizer Module
//!
//! Determines how to distribute input amount across multiple paths to maximize net output (Output - GasCost).
//! Supports "Large Amount" splitting by using partial simulation for candidate selection and
//! iterative allocation for final distribution.

use super::path_finder::SwapPath;
use crate::timing::RouteTimingStats;
use alloy::primitives::U256;
use quoter::core::amm::AutomatedMarketMaker;
use quoter::state_space::StateSpace;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use tracing::{debug, warn};

type PoolAllocationKey = (
    alloy::primitives::Address,
    alloy::primitives::Address,
    alloy::primitives::Address,
);

/// Split Optimization Result
#[derive(Clone, Debug)]
pub struct SplitResult {
    /// Allocations for each path
    pub splits: Vec<SplitAllocation>,
    /// Total input amount
    pub total_amount_in: U256,
    /// Total expected output amount
    pub total_amount_out: U256,
}

impl SplitResult {
    /// Create empty result
    pub fn empty() -> Self {
        Self {
            splits: Vec::new(),
            total_amount_in: U256::ZERO,
            total_amount_out: U256::ZERO,
        }
    }

    /// Create single-path result
    pub fn single(path: SwapPath, amount_in: U256, amount_out: U256, gas_estimate: u64) -> Self {
        Self {
            splits: vec![SplitAllocation {
                path,
                amount_in,
                expected_amount_out: amount_out,
                gas_estimate,
            }],
            total_amount_in: amount_in,
            total_amount_out: amount_out,
        }
    }

    /// Create identity result (same asset, no swap needed)
    pub fn identity(amount: U256) -> Self {
        Self {
            splits: Vec::new(),
            total_amount_in: amount,
            total_amount_out: amount,
        }
    }

    /// Check if result is empty
    pub fn is_empty(&self) -> bool {
        self.splits.is_empty()
    }

    /// Get split count
    pub fn split_count(&self) -> usize {
        self.splits.len()
    }
}

/// Allocation for a single path
#[derive(Clone, Debug)]
pub struct SplitAllocation {
    /// The path
    pub path: SwapPath,
    /// Input amount allocated
    pub amount_in: U256,
    /// Expected output amount
    pub expected_amount_out: U256,
    /// Estimated gas usage
    pub gas_estimate: u64,
}

/// Split Optimizer（shared-marginal 实现）
///
/// 设计概要：
/// 1) 候选去重 + 候选上限截断；
/// 2) 共享边际贪心分配（考虑共享池边际衰减）；
/// 3) 早停后显式归集尾差，保证输入分配守恒；
/// 4) 最终按执行顺序回放，确保模拟语义与链上执行一致。
pub struct SplitOptimizer {
    /// Shared marginal 分配参数
    pub shared_params: SharedMarginalParams,
}

#[derive(Clone, Debug)]
pub struct SharedMarginalParams {
    /// 共享边际模式下进入分配阶段的候选路径上限
    pub candidate_limit: usize,
    /// 最大激活拆分路径数
    pub max_splits: usize,
    /// 最小 chunk，单位 bps（10 = 0.1%）
    pub min_chunk_bps: u64,
}

impl Default for SharedMarginalParams {
    fn default() -> Self {
        Self {
            candidate_limit: 12,
            max_splits: 8,
            min_chunk_bps: 500,
        }
    }
}

impl Default for SplitOptimizer {
    fn default() -> Self {
        Self {
            shared_params: SharedMarginalParams::default(),
        }
    }
}

impl SplitOptimizer {
    /// Create new SplitOptimizer
    pub fn new() -> Self {
        Self::default()
    }

    fn dedupe_paths(paths: Vec<SwapPath>) -> Vec<SwapPath> {
        let mut unique_paths = Vec::new();
        let mut seen_keys = HashSet::new();
        for path in paths {
            let key: Vec<_> = path.hops.iter().map(|h| h.pool.address).collect();
            if seen_keys.insert(key) {
                unique_paths.push(path);
            }
        }
        unique_paths
    }

    fn estimate_entry_cost_token(
        path: &SwapPath,
        amount_in: U256,
        gas_to_token_multiplier: f64,
        token_in_decimals: u8,
        token_in_price_usd: f64,
    ) -> U256 {
        if gas_to_token_multiplier <= 0.0 {
            return U256::ZERO;
        }
        let gas_token =
            path.estimate_gas_with_amount(amount_in, token_in_decimals, token_in_price_usd) as f64
                * gas_to_token_multiplier;
        U256::from(gas_token.max(0.0) as u128)
    }

    fn min_chunk(&self, amount_in: U256) -> U256 {
        let bps = U256::from(self.shared_params.min_chunk_bps.max(1));
        let chunk = amount_in * bps / U256::from(10_000u64);
        chunk.max(U256::from(1u64))
    }

    fn compute_mu(delta_out: U256, entry_cost: U256) -> U256 {
        delta_out.saturating_sub(entry_cost)
    }

    fn simulate_shared_marginal(
        path: &SwapPath,
        amount: U256,
        state: &StateSpace,
        pool_allocations: &HashMap<PoolAllocationKey, U256>,
        timing: Option<&RouteTimingStats>,
    ) -> U256 {
        if let Some(t) = timing {
            RouteTimingStats::inc(&t.split_marginal_evals);
        }
        let mut current_amount = amount;
        let mut local_deltas: HashMap<PoolAllocationKey, U256> = HashMap::new();

        for hop in &path.hops {
            if current_amount.is_zero() {
                return U256::ZERO;
            }
            let key = (
                hop.pool.address,
                hop.token_in_original,
                hop.token_out_original,
            );
            let historical_in = pool_allocations.get(&key).copied().unwrap_or(U256::ZERO)
                + local_deltas.get(&key).copied().unwrap_or(U256::ZERO);

            let Some(amm) = state.get(&hop.pool.address) else {
                return U256::ZERO;
            };

            if let Some(t) = timing {
                RouteTimingStats::inc(&t.split_eval_sims);
            }
            let out_with = match amm.simulate_swap(
                hop.token_in_original,
                hop.token_out_original,
                historical_in + current_amount,
            ) {
                Ok(out) => out,
                Err(_) => return U256::ZERO,
            };

            let out_without = if historical_in.is_zero() {
                U256::ZERO
            } else {
                if let Some(t) = timing {
                    RouteTimingStats::inc(&t.split_eval_sims);
                }
                match amm.simulate_swap(
                    hop.token_in_original,
                    hop.token_out_original,
                    historical_in,
                ) {
                    Ok(out) => out,
                    Err(_) => return U256::ZERO,
                }
            };

            let marginal = out_with.saturating_sub(out_without);
            *local_deltas.entry(key).or_insert(U256::ZERO) += current_amount;
            current_amount = marginal;
        }
        current_amount
    }

    fn apply_shared_allocation(
        path: &SwapPath,
        amount: U256,
        state: &StateSpace,
        pool_allocations: &mut HashMap<PoolAllocationKey, U256>,
        timing: Option<&RouteTimingStats>,
    ) -> U256 {
        if let Some(t) = timing {
            RouteTimingStats::inc(&t.split_apply_calls);
        }
        let mut current_amount = amount;
        for hop in &path.hops {
            if current_amount.is_zero() {
                return U256::ZERO;
            }
            let key = (
                hop.pool.address,
                hop.token_in_original,
                hop.token_out_original,
            );
            let historical_in = pool_allocations.get(&key).copied().unwrap_or(U256::ZERO);

            let Some(amm) = state.get(&hop.pool.address) else {
                return U256::ZERO;
            };

            if let Some(t) = timing {
                RouteTimingStats::inc(&t.split_apply_sims);
            }
            let out_with = match amm.simulate_swap(
                hop.token_in_original,
                hop.token_out_original,
                historical_in + current_amount,
            ) {
                Ok(out) => out,
                Err(_) => return U256::ZERO,
            };

            let out_without = if historical_in.is_zero() {
                U256::ZERO
            } else {
                if let Some(t) = timing {
                    RouteTimingStats::inc(&t.split_apply_sims);
                }
                match amm.simulate_swap(
                    hop.token_in_original,
                    hop.token_out_original,
                    historical_in,
                ) {
                    Ok(out) => out,
                    Err(_) => return U256::ZERO,
                }
            };

            let marginal = out_with.saturating_sub(out_without);
            *pool_allocations.entry(key).or_insert(U256::ZERO) += current_amount;
            current_amount = marginal;
        }
        current_amount
    }

    /// Shared-marginal 拆分优化主流程。
    ///
    /// 关键步骤：
    /// 1) 计算每条路径入场成本并逐轮分配 chunk；
    /// 2) 每轮使用 `simulate_shared_marginal` 比较边际收益；
    /// 3) 早停后显式归集剩余 `remaining`，避免隐式漏分配；
    /// 4) 最终回放并校验 `settled_amount == amount_in`，保证执行一致性。
    pub fn optimize_shared_marginal(
        &self,
        paths: Vec<SwapPath>,
        amount_in: U256,
        state: &StateSpace,
        gas_to_token_multiplier: f64,
        token_in_decimals: u8,
        token_in_price_usd: f64,
    ) -> SplitResult {
        self.optimize_shared_marginal_with_timing(
            paths,
            amount_in,
            state,
            gas_to_token_multiplier,
            token_in_decimals,
            token_in_price_usd,
            None,
        )
    }

    pub(crate) fn optimize_shared_marginal_with_timing(
        &self,
        paths: Vec<SwapPath>,
        amount_in: U256,
        state: &StateSpace,
        gas_to_token_multiplier: f64,
        token_in_decimals: u8,
        token_in_price_usd: f64,
        timing: Option<&RouteTimingStats>,
    ) -> SplitResult {
        if let Some(t) = timing {
            RouteTimingStats::inc(&t.split_calls);
        }
        if paths.is_empty() || amount_in.is_zero() {
            return SplitResult::empty();
        }

        if self.shared_params.max_splits == 0 {
            return SplitResult::empty();
        }

        let mut paths = Self::dedupe_paths(paths);
        if paths.is_empty() {
            return SplitResult::empty();
        }

        if paths.len() > self.shared_params.candidate_limit {
            paths.truncate(self.shared_params.candidate_limit);
        }

        let n = paths.len();
        if let Some(t) = timing {
            RouteTimingStats::add(&t.split_candidates_total, n as u64);
        }
        let entry_costs: Vec<U256> = paths
            .iter()
            .map(|path| {
                Self::estimate_entry_cost_token(
                    path,
                    amount_in,
                    gas_to_token_multiplier,
                    token_in_decimals,
                    token_in_price_usd,
                )
            })
            .collect();

        let mut allocations = vec![U256::ZERO; n];
        let mut active = vec![false; n];
        let mut active_count = 0usize;
        let mut remaining = amount_in;
        let mut round = 0usize;
        let mut pool_usage: HashMap<PoolAllocationKey, U256> = HashMap::new();
        let min_chunk = self.min_chunk(amount_in);
        // 固定分段 chunk（高性能模式）：避免每轮二次重评估，控制总轮数
        // 合并为 10 轮：20%+15%+10%×5+5%×3 = 100%
        let chunk_bps_schedule: &[u64] = &[2000, 1500, 1000, 1000, 1000, 1000, 1000, 500, 500, 500];
        let mut schedule_idx = 0usize;

        while !remaining.is_zero() {
            round += 1;
            if let Some(t) = timing {
                RouteTimingStats::inc(&t.split_rounds);
            }

            // 尾部优化：剩余量低于最小 chunk 时，不再走一整轮全候选扫描，
            // 直接并入当前最大分配路径，减少额外判断与模拟开销。
            if remaining < min_chunk && active_count > 0 {
                if let Some(i) = (0..n)
                    .filter(|&i| active[i])
                    .max_by(|&a, &b| allocations[a].cmp(&allocations[b]))
                {
                    allocations[i] += remaining;
                }
                break;
            }

            let bps = chunk_bps_schedule
                .get(schedule_idx)
                .copied()
                .unwrap_or(self.shared_params.min_chunk_bps.max(1));
            schedule_idx += 1;
            let chunk = ((amount_in * U256::from(bps)) / U256::from(10_000u64))
                .max(min_chunk)
                .min(remaining);
            if chunk.is_zero() {
                break;
            }

            let min_activation_chunk = self.min_chunk(amount_in);
            let max_splits = self.shared_params.max_splits;

            // 并行评估所有候选路径的边际产出
            let eval_results: Vec<(usize, U256, U256, U256)> = (0..n)
                .into_par_iter()
                .filter_map(|i| {
                    if !active[i] && active_count >= max_splits {
                        return None;
                    }
                    if !active[i] && chunk < min_activation_chunk {
                        return None;
                    }
                    let delta_out = Self::simulate_shared_marginal(
                        &paths[i],
                        chunk,
                        state,
                        &pool_usage,
                        timing,
                    );
                    if delta_out.is_zero() {
                        return None;
                    }
                    let entry_cost = if active[i] {
                        U256::ZERO
                    } else {
                        entry_costs[i]
                    };
                    let mu = Self::compute_mu(delta_out, entry_cost);
                    if mu.is_zero() {
                        return None;
                    }
                    Some((i, mu, delta_out, entry_cost))
                })
                .collect();

            // 串行从结果中找最佳和第二佳（数据量小，无需并行）
            let mut best_idx: Option<usize> = None;
            let mut best_mu = U256::ZERO;
            let mut second_mu = U256::ZERO;
            let mut best_delta_out = U256::ZERO;
            let mut best_entry_cost = U256::ZERO;
            for (i, mu, delta_out, entry_cost) in &eval_results {
                if *mu > best_mu {
                    second_mu = best_mu;
                    best_mu = *mu;
                    best_idx = Some(*i);
                    best_delta_out = *delta_out;
                    best_entry_cost = *entry_cost;
                } else if *mu > second_mu {
                    second_mu = *mu;
                }
            }

            if best_idx.is_none() || best_mu.is_zero() {
                debug!(
                    "SharedMarginal round={} stop: no positive MU (remaining={})",
                    round, remaining
                );
                break;
            }

            let i = best_idx.expect("best_idx checked above");
            let committed_out =
                Self::apply_shared_allocation(&paths[i], chunk, state, &mut pool_usage, timing);
            if committed_out.is_zero() {
                debug!(
                    "SharedMarginal round={} stop: committed out is zero (path={}, chunk={}, remaining={})",
                    round, i, chunk, remaining
                );
                break;
            }

            allocations[i] += chunk;
            if !active[i] {
                active[i] = true;
                active_count += 1;
            }
            remaining -= chunk;

            debug!(
                "SharedMarginal round={} path=#{} chunk={} best_mu={} second_mu={} delta_out={} entry_cost={} active_paths={} remaining={}",
                round,
                i,
                chunk,
                best_mu,
                second_mu,
                best_delta_out,
                best_entry_cost,
                active_count,
                remaining
            );
        }

        // 若提前停止导致仍有 remaining，统一并入当前最大分配路径，
        // 避免在优化器中引入额外模拟分支和复杂判断。
        let allocated_sum: U256 = allocations.iter().copied().sum();
        if allocated_sum < amount_in {
            let remaining_tail = amount_in - allocated_sum;
            let idx = if active_count > 0 {
                (0..n)
                    .filter(|&i| active[i])
                    .max_by(|&a, &b| allocations[a].cmp(&allocations[b]))
            } else {
                (0..n).max_by(|&a, &b| allocations[a].cmp(&allocations[b]))
            };
            let Some(i) = idx else {
                return SplitResult::empty();
            };
            allocations[i] += remaining_tail;
            debug!(
                "SharedMarginal reconciliation: merged remaining_tail={} into path=#{}",
                remaining_tail, i
            );
        }

        let mut final_splits = Vec::new();
        let mut total_out = U256::ZERO;
        let mut settled_amount = U256::ZERO;
        let mut final_pool_usage: HashMap<PoolAllocationKey, U256> = HashMap::new();

        let mut ordered_indices: Vec<usize> =
            (0..n).filter(|&i| allocations[i] > U256::ZERO).collect();
        ordered_indices.sort_by(|&a, &b| allocations[a].cmp(&allocations[b]));

        for i in ordered_indices {
            let amount = allocations[i];
            let out = Self::apply_shared_allocation(
                &paths[i],
                amount,
                state,
                &mut final_pool_usage,
                timing,
            );
            if out.is_zero() {
                warn!(
                    "SharedMarginal finalization failed: allocated path produced zero output (path=#{}, amount={})",
                    i, amount
                );
                return SplitResult::empty();
            }

            let gas_est =
                paths[i].estimate_gas_with_amount(amount, token_in_decimals, token_in_price_usd);
            settled_amount += amount;
            total_out += out;
            final_splits.push(SplitAllocation {
                path: paths[i].clone(),
                amount_in: amount,
                expected_amount_out: out,
                gas_estimate: gas_est,
            });
        }

        if total_out.is_zero() {
            return SplitResult::empty();
        }
        if settled_amount != amount_in {
            warn!(
                "SharedMarginal invariant warning: settled_amount={} != amount_in={} (continue with finalized splits)",
                settled_amount, amount_in
            );
        }

        SplitResult {
            splits: final_splits,
            total_amount_in: amount_in,
            total_amount_out: total_out,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compute_mu_non_positive_is_zero() {
        assert_eq!(
            SplitOptimizer::compute_mu(U256::from(100u64), U256::from(120u64)),
            U256::ZERO
        );
        assert_eq!(
            SplitOptimizer::compute_mu(U256::from(150u64), U256::from(120u64)),
            U256::from(30u64)
        );
    }
}
