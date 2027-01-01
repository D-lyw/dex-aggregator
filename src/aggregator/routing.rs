//! Path simulation, discovery, evaluation and core route computation.

use super::*;

impl<N, P> DexAggregator<N, P>
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    // 内部模拟 helper
    // 优化: 仅对单跳路径执行 spot_price 校验，多跳路径跳过此检查以提升性能
    pub fn simulate_path_internal(
        &self,
        path: &SwapPath,
        amount: U256,
        state: &StateSpace,
    ) -> U256 {
        self.simulate_path_internal_timed(path, amount, state, None)
    }

    pub(super) fn simulate_path_internal_timed(
        &self,
        path: &SwapPath,
        amount: U256,
        state: &StateSpace,
        timing: Option<&RouteTimingStats>,
    ) -> U256 {
        if let Some(t) = timing {
            RouteTimingStats::inc(&t.simulate_calls);
        }
        let mut current_amount = amount;

        for (hop_idx, hop) in path.hops.iter().enumerate() {
            if let Some(amm) = state.get(&hop.pool.address) {
                if let Some(t) = timing {
                    RouteTimingStats::inc(&t.simulate_hops);
                }
                match amm.simulate_swap(
                    hop.token_in_original,
                    hop.token_out_original,
                    current_amount,
                ) {
                    Ok(out) => {
                        // 如果输出为0，视为路径无效，直接继续下一跳或返回0
                        current_amount = out;
                    }
                    Err(_) => {
                        // 忽略模拟失败（如 Curve 收敛失败等），视为路径无效
                        return U256::ZERO;
                    }
                }
            } else {
                if !self
                    .config
                    .should_suppress_pair_alert(hop.token_in_original, hop.token_out_original)
                {
                    tracing::warn!(
                        "Pool 未找到 - Address={}, TokenIn={}, TokenOut={}, Hop={}/{}",
                        hop.pool.address,
                        hop.token_in_original,
                        hop.token_out_original,
                        hop_idx + 1,
                        path.hops.len()
                    );
                }
                return U256::ZERO;
            }
        }
        current_amount
    }

    // ============================================================
    // Phase 1: 路径发现 (Discovery)
    // ============================================================

    /// 统一路径发现 — 一次调用，返回所有层级的候选路径
    /// 纯结构化图搜索，零模拟开销
    ///
    /// 结果按实例级 `TopologyCache` 缓存；返回拥有所有权的 `Vec` 以保持
    /// 既有公共 API 不变。
    pub fn discover_paths(
        &self,
        token_in: Address,
        token_out: Address,
        include_3hop: bool,
    ) -> Vec<SwapPath> {
        self.discover_paths_arc(token_in, token_out, include_3hop, None)
            .to_vec()
    }

    /// 内部版本：命中缓存时返回共享的 `Arc<[SwapPath]>`，避免复制大量路径。
    ///
    /// 缓存 key 使用标准化后的 token 地址（与 discover 内部使用的地址一致），
    /// 因此 ETH/WETH 别名会共享同一份拓扑结果。
    pub(super) fn discover_paths_arc(
        &self,
        token_in: Address,
        token_out: Address,
        include_3hop: bool,
        timing: Option<&RouteTimingStats>,
    ) -> Arc<[SwapPath]> {
        let key = (
            self.pool_index.normalize_address(token_in),
            self.pool_index.normalize_address(token_out),
            include_3hop,
        );

        if let Some(paths) = self.topology_cache.get(&key) {
            if let Some(t) = timing {
                RouteTimingStats::inc(&t.topology_cache_hits);
            }
            return paths;
        }

        if let Some(t) = timing {
            RouteTimingStats::inc(&t.topology_cache_misses);
        }

        let paths: Arc<[SwapPath]> =
            Arc::from(self.compute_discover_paths(token_in, token_out, include_3hop, timing));
        self.topology_cache.insert(key, paths.clone());
        paths
    }

    fn compute_discover_paths(
        &self,
        token_in: Address,
        token_out: Address,
        include_3hop: bool,
        timing: Option<&RouteTimingStats>,
    ) -> Vec<SwapPath> {
        let started = Instant::now();
        if let Some(t) = timing {
            RouteTimingStats::inc(&t.discover_calls);
            if include_3hop {
                RouteTimingStats::inc(&t.discover_3hop_calls);
            }
        }
        let mut paths = Vec::new();

        // 1-hop: 直接池
        paths.extend(self.path_finder.find_direct_paths(token_in, token_out));

        // 2-hop: 经桥接 Token
        paths.extend(self.path_finder.find_bridge_paths(token_in, token_out));

        // 3-hop: 条件性（仅在需要时才枚举）
        if include_3hop {
            paths.extend(self.path_finder.find_3hop_paths(token_in, token_out));
        }

        // 去重（按池地址序列）
        let mut seen_keys = std::collections::HashSet::new();
        paths.retain(|path| {
            let key: Vec<(Address, Address, Address)> = path
                .hops
                .iter()
                .map(|h| (h.pool.address, h.token_in_original, h.token_out_original))
                .collect();
            seen_keys.insert(key)
        });

        tracing::debug!(
            "discover_paths: {} -> {}, found {} paths (3hop={})",
            token_in,
            token_out,
            paths.len(),
            include_3hop,
        );

        if let Some(t) = timing {
            RouteTimingStats::add_elapsed(&t.discover_nanos, started);
        }

        paths
    }

    // ============================================================
    // Phase 2: 路径评估 (Evaluation) — 双级探针深度评估
    // ============================================================

    /// 双级探针深度评估 + Gas 感知排序
    ///
    /// 1. Probe-S (2%): 过滤死路径 + 测量基础汇率
    /// 2. Probe-L (20%): 度量流动性深度（含 5% 回退）
    /// 3. 复合评分排序
    /// 4. Top-10 Full 层级全额精确模拟
    pub fn evaluate_paths(
        &self,
        paths: &[SwapPath],
        amount_in: U256,
        state: &StateSpace,
        gas_to_token_multiplier: f64,
        token_in_decimals: u8,
        token_in_price_usd: f64,
        skip_full_sim: bool,
    ) -> Vec<EvaluatedPath> {
        self.evaluate_paths_instrumented(
            paths,
            amount_in,
            state,
            gas_to_token_multiplier,
            token_in_decimals,
            token_in_price_usd,
            skip_full_sim,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate_paths_instrumented(
        &self,
        paths: &[SwapPath],
        amount_in: U256,
        state: &StateSpace,
        gas_to_token_multiplier: f64,
        token_in_decimals: u8,
        token_in_price_usd: f64,
        skip_full_sim: bool,
        timing: Option<&RouteTimingStats>,
    ) -> Vec<EvaluatedPath> {
        use rayon::prelude::*;

        if paths.is_empty() || amount_in.is_zero() {
            return Vec::new();
        }
        if let Some(t) = timing {
            RouteTimingStats::inc(&t.evaluate_calls);
            RouteTimingStats::add(&t.evaluate_candidates, paths.len() as u64);
        }

        // 探针金额
        let probe_s = (amount_in / U256::from(50)).max(U256::from(1)); // 2%
        let probe_l = (amount_in / U256::from(5)).max(U256::from(1)); // 20%
        let probe_m = (amount_in / U256::from(20)).max(U256::from(1)); // 5% (回退探针)

        let mut evaluated: Vec<EvaluatedPath> = paths
            .par_iter()
            .filter_map(|path| {
                // Step 1: 小额探针 — 过滤死路径 + 测量基础汇率
                if let Some(t) = timing {
                    RouteTimingStats::inc(&t.eval_probe_sims);
                }
                let out_s = self.simulate_path_internal_timed(path, probe_s, state, timing);
                if out_s.is_zero() {
                    return None;
                }

                // Step 2: 大额探针 — 度量深度（含自适应回退）
                if let Some(t) = timing {
                    RouteTimingStats::inc(&t.eval_probe_sims);
                }
                let out_l = self.simulate_path_internal_timed(path, probe_l, state, timing);

                let (effective_out, effective_probe, depth_tier) = if !out_l.is_zero() {
                    // ✅ 20% 探针成功 — 全能力池
                    (out_l, probe_l, DepthTier::Full)
                } else {
                    // ⚠️ 20% 探针失败 — 尝试 5% 回退探针
                    if let Some(t) = timing {
                        RouteTimingStats::inc(&t.eval_probe_sims);
                    }
                    let out_m = self.simulate_path_internal_timed(path, probe_m, state, timing);
                    if out_m.is_zero() {
                        // ❌ 连 5% 都扛不住 — 真正的浅池，淘汰
                        return None;
                    }
                    // 🔶 扛得住 5% 但扛不住 20% — 中等容量池
                    (out_m, probe_m, DepthTier::Medium)
                };

                // Step 3: 计算深度保持率
                // depth_ratio = (effective_out * probe_s) / (out_s * effective_probe)
                let depth_numerator = effective_out * probe_s;
                let depth_denominator = out_s * effective_probe;

                // Step 4: 复合评分
                // score = effective_out² * probe_s / (out_s * effective_probe)
                let mut score = if depth_denominator > U256::ZERO {
                    let clamped_numerator = core::cmp::min(depth_numerator, depth_denominator);
                    (effective_out * clamped_numerator) / depth_denominator
                } else {
                    U256::ZERO
                };

                // Step 4b: 深度层级降权
                // Medium 层级评分降权（右移 1 位 ≈ ×0.5），排在 Full 之后但保留在候选池中
                if depth_tier == DepthTier::Medium {
                    score = score >> 1;
                }

                // Step 5: 扣除 Gas 成本 (已转为统一乘数)
                let gas_cost = if gas_to_token_multiplier > 0.0 {
                    U256::from(
                        (path.estimate_gas_with_amount(
                            amount_in,
                            token_in_decimals,
                            token_in_price_usd,
                        ) as f64
                            * gas_to_token_multiplier) as u128,
                    )
                } else {
                    U256::ZERO
                };
                let net_score = score.saturating_sub(gas_cost);

                Some(EvaluatedPath {
                    path: path.clone(),
                    depth_tier,
                    net_score,
                    full_output: None,
                    net_output: U256::ZERO,
                })
            })
            .collect();

        // 按 net_score 排序
        evaluated.sort_by(|a, b| b.net_score.cmp(&a.net_score));

        // ── Round 2: 全额精确模拟 Top-N ──
        // 仅对 Full 层级取 Top-10 做全额模拟（有能力扛全额）
        // Medium 层级跳过（已知扛不住全额，留给 SplitOptimizer 分配）
        if !skip_full_sim {
            let max_full_sim = 10;
            let mut simulated = 0;
            for ep in evaluated.iter_mut() {
                if simulated >= max_full_sim {
                    break;
                }
                if ep.depth_tier != DepthTier::Full {
                    continue;
                }

                if let Some(t) = timing {
                    RouteTimingStats::inc(&t.eval_full_sims);
                }
                let full_out =
                    self.simulate_path_internal_timed(&ep.path, amount_in, state, timing);
                let gas_cost = if gas_to_token_multiplier > 0.0 {
                    U256::from(
                        (ep.path.estimate_gas_with_amount(
                            amount_in,
                            token_in_decimals,
                            token_in_price_usd,
                        ) as f64
                            * gas_to_token_multiplier) as u128,
                    )
                } else {
                    U256::ZERO
                };
                ep.full_output = Some(full_out);
                ep.net_output = full_out.saturating_sub(gas_cost);
                simulated += 1;
            }
        }

        // 按精确净收益重排（有 full_output 的优先，其余保持探针排序）
        evaluated.sort_by(|a, b| match (a.full_output, b.full_output) {
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(_), Some(_)) => b.net_output.cmp(&a.net_output),
            (None, None) => b.net_score.cmp(&a.net_score),
        });

        tracing::debug!(
            "evaluate_paths: {} candidates, {} full-simulated, best_net_output={}",
            evaluated.len(),
            evaluated.iter().filter(|e| e.full_output.is_some()).count(),
            evaluated
                .first()
                .and_then(|e| e.full_output)
                .unwrap_or(U256::ZERO),
        );

        evaluated
    }

    // ============================================================
    // Phase 3: 路由优化 (Optimization) — 统一入口
    // ============================================================

    /// 统一路由计算 — 三阶段流水线
    ///
    /// Discovery → Evaluation → Optimization
    /// simple/split 共享前两阶段，仅在 Optimization 阶段分叉
    fn get_or_discover_paths(
        &self,
        token_in: Address,
        token_out: Address,
        with_three_hop: bool,
        route_cache: Option<&PerRequestRouteCache>,
        timing: Option<&RouteTimingStats>,
    ) -> Arc<[SwapPath]> {
        let Some(cache) = route_cache else {
            return self.discover_paths_arc(token_in, token_out, with_three_hop, timing);
        };

        let key = (token_in, token_out, with_three_hop);
        {
            let guard = match cache.discovered_paths.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(paths) = guard.get(&key) {
                if let Some(t) = timing {
                    RouteTimingStats::inc(&t.discover_cache_hits);
                }
                return paths.clone();
            }
        }

        if let Some(t) = timing {
            RouteTimingStats::inc(&t.discover_cache_misses);
        }
        let paths = self.discover_paths_arc(token_in, token_out, with_three_hop, timing);
        let mut guard = match cache.discovered_paths.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(paths) = guard.get(&key) {
            if let Some(t) = timing {
                RouteTimingStats::inc(&t.discover_cache_hits);
            }
            return paths.clone();
        }
        guard.insert(key, paths.clone());
        paths
    }

    pub fn compute_route(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
        target_output_amount: U256,
        state: &StateSpace,
        gas_to_token_multiplier: f64,
        token_in_price_usd: f64,
        use_split: bool,
    ) -> anyhow::Result<SplitResult> {
        self.compute_route_cached(
            token_in,
            token_out,
            amount_in,
            target_output_amount,
            state,
            gas_to_token_multiplier,
            token_in_price_usd,
            use_split,
            None,
            LiquidationComputeMode::Full,
            None,
        )
    }

    /// Full route calculation used by the generic swap entry point.
    ///
    /// Reuses the same discovery / evaluation / split / tolerance pipeline as
    /// liquidation Step 1, with `Full` mode and optional timing collection.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn compute_route_for_swap(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
        min_output_amount: U256,
        state: &StateSpace,
        gas_to_output_multiplier: f64,
        token_in_price_usd: f64,
        use_split: bool,
        timing: Option<&RouteTimingStats>,
    ) -> anyhow::Result<SplitResult> {
        self.compute_route_cached(
            token_in,
            token_out,
            amount_in,
            min_output_amount,
            state,
            gas_to_output_multiplier,
            token_in_price_usd,
            use_split,
            None,
            LiquidationComputeMode::Full,
            timing,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn compute_route_cached(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
        target_output_amount: U256,
        state: &StateSpace,
        gas_to_token_multiplier: f64,
        token_in_price_usd: f64,
        use_split: bool,
        route_cache: Option<&PerRequestRouteCache>,
        mode: LiquidationComputeMode,
        timing: Option<&RouteTimingStats>,
    ) -> anyhow::Result<SplitResult> {
        let token_in_decimals = match self.token_decimals.get(&token_in) {
            Some(&d) if d > 0 => d,
            Some(_) => {
                tracing::error!(
                    "DexAggregator Cache returned 0 for decimals of token_in: {}",
                    token_in
                );
                18
            }
            None => {
                tracing::debug!(
                    "No AMM containing token_in {} found in cache. Defaulting to 18 decimals.",
                    token_in
                );
                18
            }
        };
        // Phase 1: 统一发现（先不含 3-hop）
        let paths = self.get_or_discover_paths(token_in, token_out, false, route_cache, timing);

        // Phase 2: 统一评估
        let skip_full_sim = matches!(mode, LiquidationComputeMode::FastFeasibility);
        let eval_started = Instant::now();
        let mut evaluated = self.evaluate_paths_instrumented(
            paths.as_ref(),
            amount_in,
            state,
            gas_to_token_multiplier,
            token_in_decimals,
            token_in_price_usd,
            skip_full_sim,
            timing,
        );
        if let Some(t) = timing {
            RouteTimingStats::add_elapsed(&t.evaluate_nanos, eval_started);
        }

        // 智能 3-hop 回退逻辑 (Smart 3-hop Fallback)：
        // 我们不再盲目计算 evaluated.len()，因为经常会搜出大量毫无意义的垃圾浅池（扛不住大额冲击）。
        // 改为只计算真正能扛住大额压力的 Full 层级深池数量。
        //
        // FastFeasibility 模式（skip_full_sim=true）跳过了 Top-10 全额模拟，full_output 全为 None，
        // 导致 best_output=0 误触发 3-hop。此模式下路径已在首次 Full 调用中确认可用，跳过。
        let full_tier_count = evaluated
            .iter()
            .filter(|p| p.depth_tier == DepthTier::Full)
            .count();
        let best_output = evaluated
            .first()
            .and_then(|p| p.full_output)
            .unwrap_or(U256::ZERO);
        let need_3hop = !skip_full_sim
            && (full_tier_count < 3
                || (!target_output_amount.is_zero() && best_output < target_output_amount));
        if need_3hop {
            if let Some(t) = timing {
                RouteTimingStats::inc(&t.three_hop_fallbacks);
            }
            tracing::debug!(
                "compute_route: triggering 3-hop fallback for {} -> {} (candidates={}, best_output={}, target_output_amount={})",
                token_in, token_out, evaluated.len(), best_output, target_output_amount
            );
            let paths_3hop =
                self.get_or_discover_paths(token_in, token_out, true, route_cache, timing);
            if paths_3hop.len() > paths.len() {
                let eval_3hop_started = Instant::now();
                evaluated = self.evaluate_paths_instrumented(
                    paths_3hop.as_ref(),
                    amount_in,
                    state,
                    gas_to_token_multiplier,
                    token_in_decimals,
                    token_in_price_usd,
                    skip_full_sim,
                    timing,
                );
                if let Some(t) = timing {
                    RouteTimingStats::add_elapsed(&t.evaluate_nanos, eval_3hop_started);
                }
            }
        }

        if evaluated.is_empty() {
            if !self.config.should_suppress_pair_alert(token_in, token_out) {
                tracing::debug!(
                    "compute_route: no valid path found for {} -> {}",
                    token_in,
                    token_out
                );
            }
            return Err(anyhow::anyhow!(
                "No valid path found from {} to {}",
                token_in,
                token_out
            ));
        }

        // Phase 3: 选择策略（新版 shared-marginal）
        // 概要：
        // 1) 先构建候选集合：全局 Top-K + 首跳多样性补充（8 -> 16）
        // 2) 在 SplitOptimizer 内做共享边际分配（考虑路径间共享池滑点）
        // 3) 做单路径 Sanity Check：拆分结果必须优于最佳单路径才采用
        let mut best_ep = evaluated.first().unwrap().clone();
        let mut best_single_output = best_ep.full_output.unwrap_or_else(|| {
            self.simulate_path_internal_timed(&best_ep.path, amount_in, state, timing)
        });

        // FastFeasibility 模式（skip_full_sim=true）跳过拆分优化
        // 仅用最佳单路径做利润估算用于三分搜索比较路径，无需完整拆分
        //
        // FeasibilityOnly（二分探针）：若最佳单路径输出已覆盖 target，则可行性
        // 判定必为 Ok（split 被采用与否都 ≥ 单路输出），跳过本次 split 仅节省
        // 二分轮次的计算成本；最终路由始终由 Full 轮重新计算。
        let feasibility_single_covers_target =
            matches!(mode, LiquidationComputeMode::FeasibilityOnly)
                && !target_output_amount.is_zero()
                && best_single_output >= target_output_amount;
        if use_split && !skip_full_sim && !feasibility_single_covers_target {
            let top_paths = self.select_candidates_for_shared_marginal(&evaluated);

            if top_paths.is_empty() {
                tracing::warn!("Split optimizer received 0 valid paths. Falling through.");
            } else {
                let split_started = Instant::now();
                let result = self.split_optimizer.optimize_shared_marginal_with_timing(
                    top_paths,
                    amount_in,
                    state,
                    gas_to_token_multiplier,
                    token_in_decimals,
                    token_in_price_usd,
                    timing,
                );
                if let Some(t) = timing {
                    RouteTimingStats::add_elapsed(&t.split_nanos, split_started);
                }

                // 单路径防呆回退 (Sanity Fallback):如果拆分布局后的真实产出不如单纯走最好的一条单线，
                // 直接废弃拆分结果，转而退回单线（不为了拆分而拆分）。
                if !result.is_empty() && result.total_amount_out > best_single_output {
                    tracing::debug!(
                        "  [Sanity Check] Split wins: {} vs Single {}",
                        result.total_amount_out,
                        best_single_output
                    );
                    return Ok(result);
                } else {
                    tracing::debug!(
                        "  [Sanity Check] Split yields {} <= Single {}. Reverting to single path.",
                        result.total_amount_out,
                        best_single_output
                    );
                }
            }
        }

        // --- Execute Single Path Tolerance Logic Below ---
        if best_single_output.is_zero() {
            return Err(anyhow::anyhow!(
                "Best path output is zero for {} -> {}",
                token_in,
                token_out
            ));
        }
        let best_net_output = best_ep.net_output;

        let tolerance_bp = 10; // 10 basis points = 0.1%

        // 【双层梯级容差策略】 (Dual-layered Tolerance Strategy)
        // 优先选择首选协议的 1-hop，其次是任意协议的 1-hop，再其次是多跳。
        let is_best_preferred_1hop =
            best_ep.path.hops.len() == 1 && best_ep.path.hops[0].pool.protocol.is_preferred();

        if !is_best_preferred_1hop {
            let required_min =
                (best_net_output * U256::from(10000 - tolerance_bp)) / U256::from(10000);

            // 预留容差范围内的所有 1-hop 候选对象（保留原先按净利润降序的排列）
            let valid_1hops: Vec<_> = evaluated
                .iter()
                .take(8)
                .skip(1) // Skip the first element which we know is best_ep
                .filter(|ep| ep.path.hops.len() == 1 && ep.net_output >= required_min)
                .collect();

            let alternative_ep =
                // Layer 1: 优先寻找容差内“首选协议的 1-hop”（例如 UniswapV3 / Fluid）
                if let Some(&ep) = valid_1hops.iter().find(|&&ep| ep.path.hops[0].pool.protocol.is_preferred()) {
                    tracing::debug!(
                        "✨ Protocol Preference Triggered! Selected preferred 1-hop '{}' path. (Sacrificed net profit: {})",
                        ep.path.hops[0].pool.protocol.to_protocol_id(),
                        best_net_output.saturating_sub(ep.net_output)
                    );
                    Some(ep)
                }
                // Layer 2: 若无首选单跳，且原最优是多跳，退一步选排名最高的“任意协议 1-hop”
                else if best_ep.path.hops.len() > 1 && !valid_1hops.is_empty() {
                    let ep = valid_1hops[0];
                    tracing::debug!(
                        "⚡ 1-Hop Tolerance Triggered! Selected 1-hop '{}' path over multi-hop original best. (Sacrificed net profit: {})",
                        ep.path.hops[0].pool.protocol.to_protocol_id(),
                        best_net_output.saturating_sub(ep.net_output)
                    );
                    Some(ep)
                } else {
                    None
                };

            // 若触发容差降级，替换最佳路由并确保其具备全额模拟结果
            if let Some(ep) = alternative_ep {
                best_ep = ep.clone();
                best_single_output = best_ep.full_output.unwrap_or_else(|| {
                    self.simulate_path_internal_timed(&best_ep.path, amount_in, state, timing)
                });
            }
        }

        let gas_estimate =
            best_ep
                .path
                .estimate_gas_with_amount(amount_in, token_in_decimals, token_in_price_usd);
        Ok(SplitResult::single(
            best_ep.path.clone(),
            amount_in,
            best_single_output,
            gas_estimate,
        ))
    }

    /// Shared marginal 候选集合构建
    ///
    /// 新版分层规则（兼顾覆盖率与性能）：
    /// 1) 先取全局 Top-K（当前 `SHARED_MARGINAL_TOPK=8`）；
    /// 2) 再按“首跳池多样性”补充候选，最多补到 `SHARED_MARGINAL_MAX_CANDIDATES=16`；
    /// 3) 进入 `SplitOptimizer` 后再统一截断到 `candidate_limit=12`，并执行 `max_splits=8` 的分配。
    ///
    /// 这样做的目标是：在上游保留足够异构路径，给优化器更好的选择空间，
    /// 同时在优化器内用固定上限控制计算开销和执行复杂度。
    fn select_candidates_for_shared_marginal(&self, evaluated: &[EvaluatedPath]) -> Vec<SwapPath> {
        use std::collections::HashSet;

        if evaluated.is_empty() {
            return Vec::new();
        }

        let mut selected_indices: Vec<usize> = Vec::new();
        let mut selected_set: HashSet<usize> = HashSet::new();

        // 第一轮：全局 Top-K
        for i in 0..evaluated.len().min(SHARED_MARGINAL_TOPK) {
            selected_indices.push(i);
            selected_set.insert(i);
        }

        // 第二轮：补每个首跳池最佳 1 条（按照 evaluated 排序，首个即最佳）
        let mut first_hop_seen: HashSet<Address> = HashSet::new();
        for &idx in &selected_indices {
            let first_hop = evaluated[idx]
                .path
                .hops
                .first()
                .map(|h| h.pool.address)
                .unwrap_or(Address::ZERO);
            first_hop_seen.insert(first_hop);
        }

        for (i, ep) in evaluated.iter().enumerate() {
            if selected_indices.len() >= SHARED_MARGINAL_MAX_CANDIDATES {
                break;
            }

            if selected_set.contains(&i) {
                continue;
            }

            let first_hop = ep
                .path
                .hops
                .first()
                .map(|h| h.pool.address)
                .unwrap_or(Address::ZERO);
            if first_hop_seen.insert(first_hop) {
                selected_indices.push(i);
                selected_set.insert(i);
            }
        }

        selected_indices
            .into_iter()
            .map(|i| evaluated[i].path.clone())
            .collect()
    }
}
