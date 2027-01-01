//! Public trait implementations (`RouteCalculator`) and replay helpers.

use super::*;

impl<N, P> DexAggregator<N, P>
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    fn simulate_cached_swap_route(
        &self,
        route: &crate::interface::SwapRoute,
        initial_token: Address,
        initial_amount: U256,
        state: &StateSpace,
    ) -> anyhow::Result<U256> {
        if route.steps.is_empty() {
            return Ok(initial_amount);
        }

        let final_token = route
            .steps
            .last()
            .map(|step| step.token_out)
            .unwrap_or(initial_token);
        let mut balances: HashMap<Address, U256> = HashMap::new();
        balances.insert(initial_token, initial_amount);

        for step in &route.steps {
            let available = balances.get(&step.token_in).copied().unwrap_or(U256::ZERO);
            let amount_in = if step.amount_in.is_zero() {
                available
            } else {
                step.amount_in
            };

            if amount_in.is_zero() {
                continue;
            }
            if available < amount_in {
                return Err(anyhow::anyhow!(
                    "cached route insufficient balance for token {}: available={}, required={}",
                    step.token_in,
                    available,
                    amount_in
                ));
            }

            // SwapStep.pool 是链上 DexRouter 实际调用的地址：多数协议与
            // pool_index.address 一致；Fermi 则是真实 Router，而 StateSpace key 是
            // 虚拟子池地址，需要反查回池索引中的地址后再查 AMM 状态。
            let state_pool_address = if state.get(&step.pool).is_some() {
                step.pool
            } else {
                self.pool_index
                    .resolve_pool_address_for_execution(step.token_in, step.token_out, step.pool)
                    .ok_or_else(|| anyhow::anyhow!("cached route pool missing: {}", step.pool))?
            };
            let amm = state.get(&state_pool_address).ok_or_else(|| {
                anyhow::anyhow!(
                    "cached route pool state missing: execution_pool={}, state_pool={}",
                    step.pool,
                    state_pool_address
                )
            })?;
            let amount_out = amm
                .simulate_swap(step.token_in, step.token_out, amount_in)
                .map_err(|e| anyhow::anyhow!("cached route step simulation failed: {}", e))?;
            if amount_out.is_zero() {
                return Err(anyhow::anyhow!(
                    "cached route step output is zero for {} -> {} via {}",
                    step.token_in,
                    step.token_out,
                    step.pool
                ));
            }

            balances.insert(step.token_in, available - amount_in);
            let out_balance = balances.get(&step.token_out).copied().unwrap_or(U256::ZERO);
            balances.insert(step.token_out, out_balance + amount_out);
        }

        Ok(balances.get(&final_token).copied().unwrap_or(U256::ZERO))
    }

    fn normalize_cached_single_route_for_replay(route: &mut crate::interface::SwapRoute) {
        if route.split_count <= 1 {
            if let Some(first_step) = route.steps.first_mut() {
                first_step.amount_in = U256::ZERO;
            }
        }
    }
}

impl<N, P> DexAggregator<N, P>
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    /// 计算单个路由并返回本次请求的只读计时快照。
    ///
    /// 计时逻辑只写入原子计数器与纳秒累加器，不改变任何路由决策、阈值、
    /// 候选排序或模拟结果；返回的 SwapRoute 与未埋点版本一致。
    pub async fn calculate_routes_with_timing(
        &self,
        request: RouteCalculationRequest,
    ) -> (anyhow::Result<RouteOptimizationResult>, RouteTimingSnapshot) {
        let total_started = Instant::now();
        let timing = RouteTimingStats::new();
        let pricing = request.pricing;
        let request = request.route;
        let weth = self.swap_route_builder.weth;

        let snapshot_started = Instant::now();
        let state_snapshot = {
            let state_guard = self.state_manager.state.read().await;
            let pairs = [
                (request.input_asset, request.output_asset),
                (request.output_asset, weth),
            ];
            self.build_state_snapshot_for_pairs(&state_guard, &pairs, Some(&timing))
        };
        RouteTimingStats::add_elapsed(&timing.snapshot_nanos, snapshot_started);

        let result = self.calculate_optimal_route(
            &request,
            pricing.gas_price_wei,
            weth,
            pricing.native_token_price_usd,
            pricing.input_token_price_usd,
            pricing.output_token_price_usd,
            &state_snapshot,
            &timing,
        );

        if let Ok(ref optimization_result) = result {
            // 空结果告警 (针对原始请求的资产)
            if optimization_result.routes.input_to_output.is_empty()
                && request.input_asset != request.output_asset
                && !self
                    .config
                    .should_suppress_pair_alert(request.input_asset, request.output_asset)
            {
                tracing::warn!(
                    input_asset = %request.input_asset,
                    output_asset = %request.output_asset,
                    amount = %request.input_amount,
                    target_output_amount = %request.target_output_amount,
                    "清算路由计算失败，input_to_output 为空"
                );

                let body = format!(
                    "代币对: {} -> {}\n输入数量: {}\n目标输出数量: {}",
                    request.input_asset,
                    request.output_asset,
                    request.input_amount,
                    request.target_output_amount
                );
                let notifier = self.notifier.clone();
                tokio::spawn(async move {
                    notifier.notify("🚨 清算路由计算失败", &body).await;
                });
            }
        }

        timing.record_total(total_started);
        let snapshot = timing.snapshot();
        tracing::info!(
            target: "dex_aggregator::timing",
            "route_timing ok={} {}",
            result.is_ok(),
            snapshot.to_log_fields()
        );
        (result, snapshot)
    }
}

#[async_trait::async_trait]
impl<N, P> RouteCalculator for DexAggregator<N, P>
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    async fn calculate_routes(
        &self,
        request: RouteCalculationRequest,
    ) -> anyhow::Result<RouteOptimizationResult> {
        let (result, _timing) = self.calculate_routes_with_timing(request).await;
        result
    }

    async fn batch_calculate_routes(
        &self,
        request: RouteBatchRequest,
    ) -> Vec<anyhow::Result<RouteOptimizationResult>> {
        let requests = request.routes;
        let pricing = request.pricing;
        if requests.is_empty() {
            return Vec::new();
        }

        let weth = self.swap_route_builder.weth;

        // 获取状态快照
        let state_snapshot = {
            let state_guard = self.state_manager.state.read().await;
            let mut pairs: Vec<(Address, Address)> = Vec::with_capacity(requests.len() * 2);
            for req in &requests {
                pairs.push((req.input_asset, req.output_asset));
                pairs.push((req.output_asset, weth));
            }
            self.build_state_snapshot_for_pairs(&state_guard, &pairs, None)
        };

        use rayon::prelude::*;

        let results: Vec<anyhow::Result<RouteOptimizationResult>> = requests
            .par_iter()
            .map(|req| {
                let output_token_price = pricing.token_price_usd(req.output_asset).unwrap_or(1.0);
                let input_token_price = pricing.token_price_usd(req.input_asset).unwrap_or(1.0);

                let timing = RouteTimingStats::new();
                let started = Instant::now();
                let result = self.calculate_optimal_route(
                    req,
                    pricing.gas_price_wei,
                    weth,
                    pricing.native_token_price_usd,
                    input_token_price,
                    output_token_price,
                    &state_snapshot,
                    &timing,
                );
                timing.record_total(started);
                let snapshot = timing.snapshot();
                tracing::info!(
                    target: "dex_aggregator::timing",
                    "route_timing ok={} batch=true {}",
                    result.is_ok(),
                    snapshot.to_log_fields()
                );
                result
            })
            .collect();

        // 直接返回优化结果，无需二次构造
        results
    }

    async fn replay_cached_routes(
        &self,
        request: RouteCalculationRequest,
        cached_routes: &AggregatedSwapRoutes,
    ) -> anyhow::Result<RouteOptimizationResult> {
        let pricing = request.pricing;
        let request = request.route;
        let weth = self.swap_route_builder.weth;
        let state_snapshot = {
            let state_guard = self.state_manager.state.read().await;
            let pairs = [
                (request.input_asset, request.output_asset),
                (request.output_asset, weth),
            ];
            self.build_state_snapshot_for_pairs(&state_guard, &pairs, None)
        };
        let mut routes = cached_routes.clone();
        Self::normalize_cached_single_route_for_replay(&mut routes.input_to_output);
        Self::normalize_cached_single_route_for_replay(&mut routes.profit_to_native);

        let output_received = if request.input_asset == request.output_asset {
            request.input_amount
        } else {
            if routes.input_to_output.is_empty() {
                return Err(crate::types::RouteError::NoRouteFound {
                    token_in: request.input_asset,
                    token_out: request.output_asset,
                }
                .into());
            }
            self.simulate_cached_swap_route(
                &routes.input_to_output,
                request.input_asset,
                request.input_amount,
                &state_snapshot,
            )?
        };

        if output_received < request.target_output_amount {
            return Err(crate::types::RouteError::InsufficientOutput {
                max_output: output_received,
                expected: request.target_output_amount,
                token_in: request.input_asset,
                token_out: request.output_asset,
                amount_in: request.input_amount,
            }
            .into());
        }

        let surplus_output_amount = output_received - request.target_output_amount;
        let estimated_output = if surplus_output_amount.is_zero() {
            U256::ZERO
        } else if request.output_asset == weth {
            surplus_output_amount
        } else if routes.profit_to_native.is_empty() {
            U256::ZERO
        } else {
            self.simulate_cached_swap_route(
                &routes.profit_to_native,
                request.output_asset,
                surplus_output_amount,
                &state_snapshot,
            )?
        };

        let estimated_output_usd =
            (estimated_output.to::<u128>() as f64 / 1e18) * pricing.native_token_price_usd;

        let deadline = U256::from(Self::make_deadline());
        routes.input_to_output.deadline = deadline;
        routes.profit_to_native.deadline = deadline;
        routes.input_to_output.recipient = request.recipient;
        routes.profit_to_native.recipient = request.recipient;
        routes.simulated_amount_out = output_received;
        routes.estimated_output = estimated_output;
        routes.estimated_output_usd = estimated_output_usd;

        Ok(RouteOptimizationResult {
            routes,
            downgrade_info: crate::interface::OutputDowngradeInfo::default(),
        })
    }
}
