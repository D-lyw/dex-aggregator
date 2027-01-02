//! Liquidation two-step route computation and downgrade search.

use super::*;

impl<N, P> DexAggregator<N, P>
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    // ============================================================
    // 清算路由编排
    // ============================================================

    /// 统一清算履约路由计算 - 两阶段编排
    ///
    /// Step 1: input asset -> target output asset（根据金额自动选择 simple/split）
    /// Step 2: surplus output asset -> wrapped native（通常金额较小，不拆分）
    pub fn compute_liquidation_route(
        &self,
        input_asset: Address,
        output_asset: Address,
        input_amount: U256,
        target_output_amount: U256,
        gas_price: U256,
        weth: Address,
        eth_price_usd: f64,
        input_token_price_usd: f64,
        output_token_price_usd: f64,
        state: &StateSpace,
        use_split: bool,
    ) -> anyhow::Result<LiquidationResult> {
        self.compute_liquidation_route_internal(
            input_asset,
            output_asset,
            input_amount,
            target_output_amount,
            gas_price,
            weth,
            eth_price_usd,
            input_token_price_usd,
            output_token_price_usd,
            state,
            use_split,
            LiquidationComputeMode::Full,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn compute_liquidation_route_internal(
        &self,
        input_asset: Address,
        output_asset: Address,
        input_amount: U256,
        target_output_amount: U256,
        gas_price: U256,
        weth: Address,
        eth_price_usd: f64,
        input_token_price_usd: f64,
        output_token_price_usd: f64,
        state: &StateSpace,
        use_split: bool,
        mode: LiquidationComputeMode,
        route_cache: Option<&PerRequestRouteCache>,
        timing: Option<&RouteTimingStats>,
    ) -> anyhow::Result<LiquidationResult> {
        if let Some(t) = timing {
            match mode {
                LiquidationComputeMode::Full => RouteTimingStats::inc(&t.full_mode_calls),
                LiquidationComputeMode::FeasibilityOnly => {
                    RouteTimingStats::inc(&t.feasibility_only_calls)
                }
                LiquidationComputeMode::FastFeasibility => {
                    RouteTimingStats::inc(&t.fast_feasibility_calls)
                }
            }
        }
        let output_decimals = match self.token_decimals.get(&output_asset) {
            Some(&d) if d > 0 => d,
            Some(_) => {
                tracing::error!(
                    "DexAggregator Cache returned 0 for decimals of output_asset: {}",
                    output_asset
                );
                18
            }
            None => {
                tracing::debug!(
                    "No AMM containing output_asset {} found in cache. Defaulting to 18 decimals.",
                    output_asset
                );
                18
            }
        };

        // 计算每单位 Gas 对应的目标代币花费量
        let gas_to_output_multiplier = (gas_price.to::<u128>() as f64 / 1e18)
            * (eth_price_usd / output_token_price_usd)
            * 10f64.powi(output_decimals as i32);

        // === Step 1: input asset -> target output asset ===
        let splits_1 = if input_asset == output_asset {
            tracing::debug!(
                "  [step1] same asset ({} -> {}), skipping route finding",
                input_asset,
                output_asset,
            );
            SplitResult::identity(input_amount)
        } else {
            tracing::debug!(
                "  [step1] computing route for {} -> {}, amount={}, use_split={}",
                input_asset,
                output_asset,
                input_amount,
                use_split,
            );
            self.compute_route_cached(
                input_asset,
                output_asset,
                input_amount,
                target_output_amount,
                state,
                gas_to_output_multiplier,
                input_token_price_usd,
                use_split,
                route_cache,
                mode,
                timing,
            )?
        };

        tracing::debug!(
            "  [step1] done: out={}, splits={}",
            splits_1.total_amount_out,
            splits_1.splits.len(),
        );

        if splits_1.total_amount_out < target_output_amount {
            tracing::debug!(
                input_asset = %input_asset,
                output_asset = %output_asset,
                input_amount = %input_amount,
                out = %splits_1.total_amount_out,
                target_output_amount = %target_output_amount,
                "  [step1] insufficient output"
            );
            return Err(crate::types::RouteError::InsufficientOutput {
                max_output: splits_1.total_amount_out,
                expected: target_output_amount,
                token_in: input_asset,
                token_out: output_asset,
                amount_in: input_amount,
            }
            .into());
        }

        match mode {
            LiquidationComputeMode::FeasibilityOnly => {
                let gas_used: u64 = splits_1.splits.iter().map(|s| s.gas_estimate).sum();
                return Ok(LiquidationResult {
                    input_to_output: splits_1,
                    profit_to_native: SplitResult::empty(),
                    total_profit_native: U256::ZERO,
                    total_gas_used: gas_used,
                    net_profit_usd: 0.0,
                });
            }
            LiquidationComputeMode::FastFeasibility => {
                let gas_used: u64 = splits_1.splits.iter().map(|s| s.gas_estimate).sum();
                // 用价格比估算利润，替代完整的 Step 2 surplus output -> WETH 路由计算
                let surplus = splits_1
                    .total_amount_out
                    .saturating_sub(target_output_amount);
                let net_profit_usd = if surplus.is_zero() {
                    0.0
                } else {
                    let output_decimals = self
                        .token_decimals
                        .get(&output_asset)
                        .copied()
                        .unwrap_or(18) as i32;
                    let surplus_normalized =
                        surplus.to::<u128>() as f64 / 10f64.powi(output_decimals);
                    let weth_equivalent =
                        surplus_normalized * output_token_price_usd / eth_price_usd.max(0.01);
                    let gas_cost_eth = (gas_price.to::<u128>() as f64 / 1e18) * gas_used as f64;
                    (weth_equivalent - gas_cost_eth).max(0.0) * eth_price_usd
                };
                return Ok(LiquidationResult {
                    input_to_output: splits_1,
                    profit_to_native: SplitResult::empty(),
                    total_profit_native: U256::ZERO,
                    total_gas_used: gas_used,
                    net_profit_usd,
                });
            }
            _ => {} // Full: 继续走 Step 2
        }

        // === Step 2: surplus output asset -> WETH ===
        let surplus_output_amount = splits_1.total_amount_out - target_output_amount;
        tracing::debug!("  [step2] surplus_output_amount={}", surplus_output_amount);

        if surplus_output_amount.is_zero() {
            let gas_used: u64 = splits_1.splits.iter().map(|s| s.gas_estimate).sum();
            return Ok(LiquidationResult {
                input_to_output: splits_1,
                profit_to_native: SplitResult::empty(),
                total_profit_native: U256::ZERO,
                total_gas_used: gas_used,
                net_profit_usd: 0.0,
            });
        }

        let (splits_2, weth_out) = if output_asset == weth {
            // 目标输出资产就是 WETH，无需兑换
            (SplitResult::empty(), surplus_output_amount)
        } else {
            let weth_decimals = self.token_decimals.get(&weth).copied().unwrap_or(18);
            // 每单位 gas 的成本，换算成 WETH 最小单位（wei）
            // 在 compute_route 的路径评估里，把“gas 成本”扣到输出收益上，统一到 WETH 计价
            let gas_to_weth_multiplier =
                (gas_price.to::<u128>() as f64 / 1e18) * 10f64.powi(weth_decimals as i32);

            let surplus_value_usd = surplus_output_amount.to::<u128>() as f64
                / 10f64.powi(output_decimals as i32)
                * output_token_price_usd;
            let use_split_for_profit = surplus_value_usd >= self.config.split_routing_threshold_usd;

            // === 优化项: 反向同池复用 (Reverse Same-Pool Reuse) ===
            // 如果输入资产本身是 WETH，且 Step 1 只用了一条 1-hop 的路径
            // 我们在换回 WETH（吃利润）时，优先尝试原路返回，利用刚砸出的滑点坑位和热槽(Warm Slot) Gas 优势。
            let mut reverse_pool_result = None;
            if input_asset == weth
                && !use_split_for_profit
                && splits_1.splits.len() == 1
                && splits_1.splits[0].path.hops.len() == 1
            {
                let hop = &splits_1.splits[0].path.hops[0];
                let reverse_path = crate::path_finder::SwapPath {
                    hops: vec![crate::path_finder::SwapHop::new(
                        hop.pool.clone(),
                        output_asset,
                        weth,
                    )
                    .unwrap()],
                };

                // 在本地快照中模拟反向兑换（注意：本地快照并没有体现出 Step1 砸盘后的优势）
                // 即使这样，只要能接通且产生利润，我们在链上执行时依然会吃到"自吃滑点"的利润。
                let weth_output_simulated = self.simulate_path_internal_timed(
                    &reverse_path,
                    surplus_output_amount,
                    state,
                    timing,
                );

                if weth_output_simulated > U256::ZERO {
                    tracing::debug!(
                        "🔄 Reverse Same-Pool Triggered! Reusing the 1-hop {} pool for profit extraction.",
                        hop.pool.protocol.to_protocol_id()
                    );
                    let gas_estimate = reverse_path.estimate_gas_with_amount(
                        surplus_output_amount,
                        output_decimals,
                        output_token_price_usd,
                    );
                    reverse_pool_result = Some((
                        SplitResult::single(
                            reverse_path,
                            surplus_output_amount,
                            weth_output_simulated,
                            gas_estimate,
                        ),
                        weth_output_simulated,
                    ));
                }
            }

            // Step 2 根据利润的实际价值动态决定是否采用拆分（对超级大额清算留有余地）
            if let Some(res) = reverse_pool_result {
                res
            } else {
                match self.compute_route_cached(
                    output_asset,
                    weth,
                    surplus_output_amount,
                    U256::ZERO, // 不设最低输出要求
                    state,
                    gas_to_weth_multiplier,
                    output_token_price_usd,
                    use_split_for_profit,
                    route_cache,
                    LiquidationComputeMode::Full,
                    timing,
                ) {
                    Ok(result) => {
                        let out = result.total_amount_out;
                        tracing::debug!("  [step2] done: out={}", out);
                        (result, out)
                    }
                    Err(_) => {
                        if !self.config.should_suppress_pair_alert(output_asset, weth) {
                            tracing::warn!(
                                output_asset = %output_asset,
                                surplus_output_amount = %surplus_output_amount,
                                "output asset -> WETH 路径查找失败，利润置零"
                            );
                        }
                        (SplitResult::empty(), U256::ZERO)
                    }
                }
            }
        };

        // === 计算净收益 ===
        let gas_used_1: u64 = splits_1.splits.iter().map(|s| s.gas_estimate).sum();
        let gas_used_2: u64 = splits_2.splits.iter().map(|s| s.gas_estimate).sum();
        let total_gas_used = gas_used_1 + gas_used_2;

        let gas_cost_wei = U256::from(total_gas_used) * gas_price;

        let net_profit_wei = if weth_out > gas_cost_wei {
            weth_out - gas_cost_wei
        } else {
            U256::ZERO
        };

        let net_profit_usd = (net_profit_wei.to::<u128>() as f64 / 1e18) * eth_price_usd;

        Ok(LiquidationResult {
            input_to_output: splits_1,
            profit_to_native: splits_2,
            total_profit_native: weth_out,
            total_gas_used,
            net_profit_usd,
        })
    }

    /// 将 LiquidationResult 转换为链上可执行的聚合 SwapRoute
    fn build_swap_routes(
        &self,
        result: LiquidationResult,
        recipient: Address,
        deadline: u64,
        eth_price_usd: f64,
    ) -> AggregatedSwapRoutes {
        let simulated_amount_out = U256::from(result.input_to_output.total_amount_out);
        let input_to_output_gas: u64 = result
            .input_to_output
            .splits
            .iter()
            .map(|split| split.gas_estimate)
            .sum();
        let profit_to_native_gas: u64 = result
            .profit_to_native
            .splits
            .iter()
            .map(|split| split.gas_estimate)
            .sum();
        let input_to_output =
            self.swap_route_builder
                .build(result.input_to_output, recipient, deadline);
        let profit_to_native =
            self.swap_route_builder
                .build(result.profit_to_native, recipient, deadline);
        let output_native = result.total_profit_native.to::<u128>() as f64 / 1e18;
        let estimated_output_usd = output_native * eth_price_usd;

        AggregatedSwapRoutes {
            input_to_output,
            profit_to_native,
            estimated_gas: result.total_gas_used,
            input_to_output_gas,
            profit_to_native_gas,
            estimated_output: result.total_profit_native,
            estimated_output_usd,
            simulated_amount_out,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate_profit_for_target_output_point(
        &self,
        request: &RouteRequest,
        target_output_amount: U256,
        gas_price: U256,
        weth: Address,
        eth_price_usd: f64,
        input_token_price_usd: f64,
        output_token_price_usd: f64,
        state_guard: &StateSpace,
        original_target_output_amount: U256,
        route_cache: Option<&PerRequestRouteCache>,
        mode: LiquidationComputeMode,
        timing: Option<&RouteTimingStats>,
    ) -> f64 {
        let input_amount =
            request.input_amount * target_output_amount / request.target_output_amount;
        let safe_target_output = core::cmp::min(target_output_amount, U256::from(u128::MAX));
        let target_output_usd = safe_target_output.to::<u128>() as f64
            / 10f64.powi(
                self.token_decimals
                    .get(&request.output_asset)
                    .copied()
                    .unwrap_or(18) as i32,
            )
            * output_token_price_usd;
        let split = target_output_usd >= self.config.split_routing_threshold_usd;

        match self.compute_liquidation_route_internal(
            request.input_asset,
            request.output_asset,
            input_amount,
            target_output_amount,
            gas_price,
            weth,
            eth_price_usd,
            input_token_price_usd,
            output_token_price_usd,
            state_guard,
            split,
            mode,
            route_cache,
            timing,
        ) {
            Ok(res) => {
                let margin = if target_output_usd > 0.0 {
                    res.net_profit_usd / target_output_usd * 100.0
                } else {
                    0.0
                };
                tracing::debug!(
                    "  [eval] target_output={:.1}%, profit=${:.2}, margin={:.2}%",
                    (target_output_amount.to::<u128>() as f64
                        / original_target_output_amount.to::<u128>() as f64
                        * 100.0),
                    res.net_profit_usd,
                    margin
                );
                res.net_profit_usd
            }
            Err(e) => {
                tracing::debug!(
                    "  [eval] target_output={:.1}% FAILED: {:?}",
                    (target_output_amount.to::<u128>() as f64
                        / original_target_output_amount.to::<u128>() as f64
                        * 100.0),
                    e
                );
                -1.0
            }
        }
    }

    /// 自适应寻找最佳清算规模 (内聚寻底与寻顶)
    #[allow(unused_assignments)]
    pub(super) fn calculate_optimal_route(
        &self,
        request: &RouteRequest,
        gas_price: U256,
        weth: Address,
        eth_price_usd: f64,
        input_token_price_usd: f64,
        output_token_price_usd: f64,
        state_guard: &quoter::state_space::StateSpace,
        timing: &RouteTimingStats,
    ) -> anyhow::Result<crate::interface::RouteOptimizationResult> {
        let mut current_req = request.clone();
        let mut is_downgraded = false;
        let route_cache = PerRequestRouteCache::default();

        let mut final_result = None;
        let original_target_output_amount = current_req.target_output_amount;
        let original_input_amount = current_req.input_amount;

        let safe_target_output =
            core::cmp::min(current_req.target_output_amount, U256::from(u128::MAX));
        let target_output_value_usd = safe_target_output.to::<u128>() as f64
            / 10f64.powi(
                self.token_decimals
                    .get(&current_req.output_asset)
                    .copied()
                    .unwrap_or(18) as i32,
            )
            * output_token_price_usd;
        let use_split = target_output_value_usd >= self.config.split_routing_threshold_usd;

        let initial_full_started = Instant::now();
        let initial_full_result = self.compute_liquidation_route_internal(
            current_req.input_asset,
            current_req.output_asset,
            current_req.input_amount,
            current_req.target_output_amount,
            gas_price,
            weth,
            eth_price_usd,
            input_token_price_usd,
            output_token_price_usd,
            state_guard,
            use_split,
            LiquidationComputeMode::Full,
            Some(&route_cache),
            Some(timing),
        );
        RouteTimingStats::add_elapsed(&timing.initial_full_nanos, initial_full_started);
        match initial_full_result {
            Ok(res) => {
                final_result = Some(res);
            }
            Err(e) => {
                if let Some(route_err) = e.downcast_ref::<crate::types::RouteError>() {
                    if let crate::types::RouteError::InsufficientOutput { max_output, .. } =
                        route_err
                    {
                        tracing::debug!(
                            "🔄 [场景1二分查找] 原始规模流动性不足 (最大产出: {})，开始二分查找可行规模...",
                            max_output
                        );
                        let binary_started = Instant::now();

                        // 数学极值推导：
                        // 因为 Output(S) <= max_output（AMM单调性），且我们需要 Output(S) >= S * original_target_output_amount
                        // 所以可行的最大比例 S <= max_output / original_target_output_amount
                        // 因此这为我们提供了一个极其精确的右上界，避免了在注定失败的大区间内盲目二分。
                        let max_possible_target_output =
                            core::cmp::min(*max_output, original_target_output_amount);
                        let mut right = max_possible_target_output;
                        // 下界放宽至 0.1%，捕捉极端缺乏流动性的市场中的微小清算机会
                        let min_scale = original_target_output_amount / U256::from(1000);
                        let mut left = core::cmp::min(min_scale, right / U256::from(2));
                        let mut feasible_target_output: Option<U256> = None;

                        if right.is_zero() {
                            RouteTimingStats::add_elapsed(&timing.binary_nanos, binary_started);
                            tracing::warn!("❌ 流动性为0，无法找到任何可行规模");
                            return Err(e);
                        }

                        // 8次迭代精度达到 1/256 (0.4%)，对清算规模足够
                        for iter in 0..8 {
                            RouteTimingStats::inc(&timing.binary_rounds);
                            let mid = (left + right) / U256::from(2);
                            let mid_input_amount =
                                original_input_amount * mid / original_target_output_amount;

                            let safe_mid = core::cmp::min(mid, U256::from(u128::MAX));
                            let mid_output_usd = safe_mid.to::<u128>() as f64
                                / 10f64.powi(
                                    self.token_decimals
                                        .get(&current_req.output_asset)
                                        .copied()
                                        .unwrap_or(18) as i32,
                                )
                                * output_token_price_usd;
                            let split = mid_output_usd >= self.config.split_routing_threshold_usd;

                            RouteTimingStats::inc(&timing.binary_points);
                            match self.compute_liquidation_route_internal(
                                current_req.input_asset,
                                current_req.output_asset,
                                mid_input_amount,
                                mid,
                                gas_price,
                                weth,
                                eth_price_usd,
                                input_token_price_usd,
                                output_token_price_usd,
                                state_guard,
                                split,
                                LiquidationComputeMode::FeasibilityOnly,
                                Some(&route_cache),
                                Some(timing),
                            ) {
                                Ok(_) => {
                                    tracing::debug!(
                                        "  [二分{}] {:.1}% 规模可行 ✓",
                                        iter + 1,
                                        (mid.to::<u128>() as f64
                                            / original_target_output_amount.to::<u128>() as f64
                                            * 100.0),
                                    );
                                    feasible_target_output = Some(mid);
                                    left = mid;
                                }
                                Err(_) => {
                                    tracing::debug!(
                                        "  [二分{}] {:.1}% 规模不可行 ✗",
                                        iter + 1,
                                        (mid.to::<u128>() as f64
                                            / original_target_output_amount.to::<u128>() as f64
                                            * 100.0)
                                    );
                                    right = mid;
                                }
                            }
                        }
                        RouteTimingStats::add_elapsed(&timing.binary_nanos, binary_started);

                        if feasible_target_output.is_some() {
                            current_req.target_output_amount = left;
                            current_req.input_amount =
                                original_input_amount * left / original_target_output_amount;
                            is_downgraded = true;
                            tracing::debug!(
                                "✅ [场景1二分查找完成] 找到可行规模: {:.1}%",
                                (left.to::<u128>() as f64
                                    / original_target_output_amount.to::<u128>() as f64
                                    * 100.0)
                            );
                            let safe_left = core::cmp::min(left, U256::from(u128::MAX));
                            let left_output_usd = safe_left.to::<u128>() as f64
                                / 10f64.powi(
                                    self.token_decimals
                                        .get(&current_req.output_asset)
                                        .copied()
                                        .unwrap_or(18) as i32,
                                )
                                * output_token_price_usd;
                            let split = left_output_usd >= self.config.split_routing_threshold_usd;
                            RouteTimingStats::inc(&timing.binary_points);
                            final_result = Some(self.compute_liquidation_route_internal(
                                current_req.input_asset,
                                current_req.output_asset,
                                current_req.input_amount,
                                current_req.target_output_amount,
                                gas_price,
                                weth,
                                eth_price_usd,
                                input_token_price_usd,
                                output_token_price_usd,
                                state_guard,
                                split,
                                LiquidationComputeMode::Full,
                                Some(&route_cache),
                                Some(timing),
                            )?);
                        } else {
                            tracing::warn!(
                                "❌ [场景1二分查找失败] 即使 {:.1}% 规模也无法完成兑换",
                                (left.to::<u128>() as f64
                                    / original_target_output_amount.to::<u128>() as f64
                                    * 100.0)
                            );
                            return Err(e);
                        }
                    } else {
                        return Err(e);
                    }
                } else {
                    return Err(e);
                }
            }
        }

        let mut final_result = final_result.unwrap();

        // --- 场景 2：虽然找到了路由，但发现利润被滑点吞噬殆尽，使用【三分查找】求抛物线顶点最优规模 ---
        let incentive_factor_f64 = request.incentive_factor.to_f64().unwrap_or(1.05);
        let incentive_margin = incentive_factor_f64 - 1.0;
        let current_target_output_value_usd = current_req.target_output_amount.to::<u128>() as f64
            / 10f64.powi(
                self.token_decimals
                    .get(&current_req.output_asset)
                    .copied()
                    .unwrap_or(18) as i32,
            )
            * output_token_price_usd;

        if current_target_output_value_usd > 0.0 {
            let actual_profit_margin =
                final_result.net_profit_usd / current_target_output_value_usd;
            // 及格线：协议清算 incentive 收益空间的 75%
            let threshold_margin = incentive_margin * 0.75;

            if actual_profit_margin < threshold_margin
                && current_req.target_output_amount > U256::ZERO
            {
                tracing::debug!(
                    "📉 [场景2寻找顶点] 准备进入低利润内卷寻顶机制! 当前实际利润率: {:.2}%, 及格线应大于: {:.2}%",
                    actual_profit_margin * 100.0, threshold_margin * 100.0
                );

                let original_target_output_amount = current_req.target_output_amount;
                // 下界放宽至 1%，因为巨鲸仓位极大时，利润最高点比例可能很低
                let mut left = original_target_output_amount / U256::from(100);
                let mut right = original_target_output_amount;

                let original_profit = final_result.net_profit_usd;
                tracing::debug!(
                    "🔍 [三分查找开始] 原始利润: ${:.2}, 搜索范围: {:.1}% - 100%",
                    original_profit,
                    (left.to::<u128>() as f64 / original_target_output_amount.to::<u128>() as f64
                        * 100.0)
                );
                let mut eval_cache: HashMap<U256, f64> = HashMap::new();
                let max_ternary_iters = 10usize;
                let stop_width_bps = 20.0; // 0.20% 区间宽度直接提前收敛
                let ternary_start = std::time::Instant::now();
                let ternary_profile_started = Instant::now();
                let mut best_seen_profit = final_result.net_profit_usd;
                let mut no_improve_rounds = 0usize;

                // 10次迭代 + 提前收敛，减少重复路由计算
                for iter in 0..max_ternary_iters {
                    if ternary_start.elapsed()
                        >= std::time::Duration::from_millis(TERNARY_MAX_DURATION_MS)
                    {
                        tracing::debug!(
                            "  [迭代{}] 达到三分时间预算({}ms)，提前停止",
                            iter + 1,
                            TERNARY_MAX_DURATION_MS
                        );
                        break;
                    }
                    RouteTimingStats::inc(&timing.ternary_rounds);

                    let diff = (right - left) / U256::from(3);
                    let m1 = left + diff;
                    let m2 = right - diff;
                    let mut p1 = eval_cache.get(&m1).copied();
                    let mut p2 = eval_cache.get(&m2).copied();

                    if p1.is_none() {
                        RouteTimingStats::inc(&timing.ternary_points);
                        p1 = Some(self.evaluate_profit_for_target_output_point(
                            request,
                            m1,
                            gas_price,
                            weth,
                            eth_price_usd,
                            input_token_price_usd,
                            output_token_price_usd,
                            state_guard,
                            original_target_output_amount,
                            Some(&route_cache),
                            LiquidationComputeMode::FastFeasibility,
                            Some(timing),
                        ));
                    }
                    if p2.is_none() {
                        RouteTimingStats::inc(&timing.ternary_points);
                        p2 = Some(self.evaluate_profit_for_target_output_point(
                            request,
                            m2,
                            gas_price,
                            weth,
                            eth_price_usd,
                            input_token_price_usd,
                            output_token_price_usd,
                            state_guard,
                            original_target_output_amount,
                            Some(&route_cache),
                            LiquidationComputeMode::FastFeasibility,
                            Some(timing),
                        ));
                    }

                    let p1 = p1.unwrap_or(-1.0);
                    let p2 = p2.unwrap_or(-1.0);
                    eval_cache.insert(m1, p1);
                    eval_cache.insert(m2, p2);

                    tracing::debug!(
                        "  [迭代{}] m1={:.1}%(p=${:.2}) vs m2={:.1}%(p=${:.2}) → {}",
                        iter + 1,
                        (m1.to::<u128>() as f64
                            / original_target_output_amount.to::<u128>() as f64
                            * 100.0),
                        p1,
                        (m2.to::<u128>() as f64
                            / original_target_output_amount.to::<u128>() as f64
                            * 100.0),
                        p2,
                        if p1 < p2 { "右移→" } else { "←左移" }
                    );

                    if p1 < p2 {
                        left = m1;
                    } else {
                        right = m2;
                    }

                    let round_best = p1.max(p2);
                    let improve_epsilon = best_seen_profit.abs().max(1.0) * 0.001;
                    if round_best > best_seen_profit + improve_epsilon {
                        best_seen_profit = round_best;
                        no_improve_rounds = 0;
                    } else {
                        no_improve_rounds += 1;
                    }

                    if is_downgraded && p1 < 0.0 && p2 < 0.0 && iter >= 2 {
                        tracing::debug!("  [迭代{}] 降级后仍持续负利润，提前停止三分", iter + 1);
                        break;
                    }

                    if no_improve_rounds >= TERNARY_MAX_NO_IMPROVE_ROUNDS {
                        tracing::debug!(
                            "  [迭代{}] 连续{}轮无有效提升，提前停止",
                            iter + 1,
                            TERNARY_MAX_NO_IMPROVE_ROUNDS
                        );
                        break;
                    }

                    // 收敛提前停止：搜索区间已经非常小，继续迭代收益有限
                    let width_bps = (right.to::<u128>().saturating_sub(left.to::<u128>()) as f64
                        / original_target_output_amount.to::<u128>() as f64)
                        * 10_000.0;
                    if width_bps <= stop_width_bps {
                        tracing::debug!(
                            "  [迭代{}] 区间已收敛到 {:.2} bps，提前停止",
                            iter + 1,
                            width_bps
                        );
                        break;
                    }
                }

                let optimal_target_output_amount = (left + right) / U256::from(2);
                let optimal_input_amount = request.input_amount * optimal_target_output_amount
                    / request.target_output_amount;

                let safe_target_output =
                    core::cmp::min(optimal_target_output_amount, U256::from(u128::MAX));
                let target_output_usd = safe_target_output.to::<u128>() as f64
                    / 10f64.powi(
                        self.token_decimals
                            .get(&current_req.output_asset)
                            .copied()
                            .unwrap_or(18) as i32,
                    )
                    * output_token_price_usd;
                let split = target_output_usd >= self.config.split_routing_threshold_usd;

                RouteTimingStats::inc(&timing.ternary_final_full_points);
                if let Ok(top_res) = self.compute_liquidation_route_internal(
                    request.input_asset,
                    request.output_asset,
                    optimal_input_amount,
                    optimal_target_output_amount,
                    gas_price,
                    weth,
                    eth_price_usd,
                    input_token_price_usd,
                    output_token_price_usd,
                    state_guard,
                    split,
                    LiquidationComputeMode::Full,
                    Some(&route_cache),
                    Some(timing),
                ) {
                    let optimal_margin = if target_output_usd > 0.0 {
                        top_res.net_profit_usd / target_output_usd * 100.0
                    } else {
                        0.0
                    };
                    tracing::debug!(
                        "🎯 [三分查找完成] 最优点: {:.1}% 规模, 利润: ${:.2}, 利润率: {:.2}%",
                        (optimal_target_output_amount.to::<u128>() as f64
                            / original_target_output_amount.to::<u128>() as f64
                            * 100.0),
                        top_res.net_profit_usd,
                        optimal_margin
                    );

                    if top_res.net_profit_usd > final_result.net_profit_usd {
                        tracing::debug!(
                            "💥 [寻优成功] 巅峰时刻！原利润: ${:.2} -> 最佳利润: ${:.2}! 规模缩小至: {:.2}%",
                            final_result.net_profit_usd, top_res.net_profit_usd, (optimal_target_output_amount.to::<u128>() as f64 / original_target_output_amount.to::<u128>() as f64 * 100.0)
                        );
                        final_result = top_res;
                        current_req.target_output_amount = optimal_target_output_amount;
                        current_req.input_amount = optimal_input_amount;
                        is_downgraded = true;
                    } else {
                        tracing::debug!(
                            "⚠️ [寻优失败] 三分查找未能提升利润！原利润: ${:.2} >= 最佳利润: ${:.2}",
                            final_result.net_profit_usd, top_res.net_profit_usd
                        );
                    }
                } else {
                    tracing::warn!("⚠️ [寻优失败] 最终最优点计算路由失败！");
                }
                RouteTimingStats::add_elapsed(&timing.ternary_nanos, ternary_profile_started);
            }
        }

        let new_target_output_usd = current_req.target_output_amount.to::<u128>() as f64
            / 10f64.powi(
                self.token_decimals
                    .get(&current_req.output_asset)
                    .copied()
                    .unwrap_or(18) as i32,
            )
            * output_token_price_usd;

        let deadline = Self::make_deadline();
        Ok(crate::interface::RouteOptimizationResult {
            routes: self.build_swap_routes(
                final_result,
                request.recipient,
                deadline,
                eth_price_usd,
            ),
            downgrade_info: crate::interface::OutputDowngradeInfo {
                is_downgraded,
                new_input_amount: current_req.input_amount,
                new_target_output_amount: current_req.target_output_amount,
                new_target_output_usd,
            },
        })
    }
}
