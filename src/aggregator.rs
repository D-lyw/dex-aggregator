//! DEX Aggregator runtime.

use crate::amm_builder::build_amms_from_pool_index;
use crate::config::{DexAggregatorConfig, RfqConfig, RfqMode};
use crate::interface::{
    AggregatedSwapRoutes, AmmRouterCandidate, CandidateComparison, ExecutionPlan,
    OutputDowngradeInfo, RouteBatchRequest, RouteCalculationRequest, RouteCalculator,
    RouteDecision, RouteOptimizationResult, RouteRequest,
};
use crate::notifier::{DexAggregatorNotifier, NoopDexAggregatorNotifier};
use crate::path_finder::{DirectPoolFinder, SwapPath};
use crate::pool_index::PoolIndex;
use crate::pricing::RoutePricingContext;
use crate::rfq::{BebopRfqPlan, PendingRfqQuote, RfqContext, RfqProvider, RfqQuoteRequest};
use crate::split_optimizer::{SplitOptimizer, SplitResult};
use crate::swap_route_builder::SwapRouteBuilder;
use crate::types::*;
use alloy::network::Network;
use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use amms::amms::amm::AutomatedMarketMaker;
use amms::state_space::{StateSpace, StateSpaceBuilder, StateSpaceManager};
use futures_util::{FutureExt, StreamExt};
use rust_decimal::prelude::ToPrimitive;
use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use tokio::time::{sleep, Duration};
use tracing::{error, info, warn};

/// 拆分路由阈值：兑换价值 >= 此阈值时使用 split_optimizer，否则使用简单单路径
pub const SPLIT_ROUTING_THRESHOLD_USD: f64 = 200_000.0;
const SHARED_MARGINAL_TOPK: usize = 8;
const SHARED_MARGINAL_MAX_CANDIDATES: usize = 16;
const TERNARY_MAX_DURATION_MS: u64 = 180;
const TERNARY_MAX_NO_IMPROVE_ROUNDS: usize = 3;

#[derive(Default)]
struct PerRequestRouteCache {
    discovered_paths: Mutex<HashMap<(Address, Address, bool), Vec<SwapPath>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiquidationComputeMode {
    /// 完整计算：Step1 Top-10全额模拟 + Step2 Surplus→WETH
    Full,
    /// 可行性模式：完整 Step1，跳过 Step2，仅判断 Ok/Err（给二分搜索用）
    FeasibilityOnly,
    /// 快速利润估算：Step1跳过Top-10全额模拟，跳过Step2，价格比估算利润（给三分搜索用）
    FastFeasibility,
}

/// DEX Aggregator 主入口
pub struct DexAggregator<N, P> {
    pool_index: Arc<PoolIndex>,
    path_finder: DirectPoolFinder,
    split_optimizer: SplitOptimizer,
    swap_route_builder: SwapRouteBuilder,
    pub state_manager: Arc<StateSpaceManager<N, P>>,
    pub token_decimals: std::collections::HashMap<Address, u8>,
    config: DexAggregatorConfig,
    notifier: Arc<dyn DexAggregatorNotifier>,
    /// RFQ 报价提供者（`None` → 仅本地路径）。构造期注入，见 `with_rfq_provider`。
    rfq_provider: Option<Arc<dyn RfqProvider>>,
    /// RFQ 配置快照（来自 `DexAggregatorConfig.rfq` 或 `with_rfq_provider`）。
    rfq_config: Option<RfqConfig>,
}

/// 从已初始化的 StateSpace 中提取并缓存所有 Token 的精度信息。
/// 如果发现任何 AMM 返回精度为 0 的 Token，将通过系统 notify 推送告警。
pub async fn extract_token_decimals<N, P>(
    state_manager: &StateSpaceManager<N, P>,
    notifier: Arc<dyn DexAggregatorNotifier>,
) -> std::collections::HashMap<Address, u8>
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    let mut token_decimals = std::collections::HashMap::new();
    let state_guard = state_manager.state.read().await;
    for amm in state_guard.state.values() {
        for token in amm.tokens() {
            let d = amm.decimals(token);
            if d > 0 {
                token_decimals.insert(token, d);
            } else if !token_decimals.contains_key(&token) {
                token_decimals.insert(token, 0); // Placeholder
            }
        }
    }
    drop(state_guard);

    let invalid_tokens: Vec<Address> = token_decimals
        .iter()
        .filter(|(_, &d)| d == 0)
        .map(|(addr, _)| *addr)
        .collect();

    if !invalid_tokens.is_empty() {
        let body = format!(
            "以下 {} 个 Token 的精度在 AMM 初始化后仍为 0，请检查对应 AMM 协议的 init 逻辑：\n{}",
            invalid_tokens.len(),
            invalid_tokens
                .iter()
                .map(|t| format!("  - {}", t))
                .collect::<Vec<_>>()
                .join("\n")
        );
        tracing::warn!("{}", body);
        tokio::spawn(async move {
            notifier.notify("⚠️ Token Decimals 异常", &body).await;
        });
    }

    let valid_count = token_decimals.values().filter(|&&d| d > 0).count();
    tracing::info!(
        "Token 精度缓存完成: {} 个有效, {} 个无效 (共 {} 个)",
        valid_count,
        invalid_tokens.len(),
        token_decimals.len()
    );

    token_decimals
}

/// 池子深度层级
/// Full: 通过 20% 大额探针 — 深池
/// Medium: 通过 5% 回退探针但未通过 20% — 中等容量池
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DepthTier {
    Full,
    Medium,
}

/// 路径评估结果
#[derive(Clone, Debug)]
pub struct EvaluatedPath {
    /// 原始路径
    pub path: SwapPath,
    /// 深度层级
    pub depth_tier: DepthTier,
    /// 复合评分（探针 + 深度 + Gas）
    pub net_score: U256,
    /// 全额精确模拟输出（Round 2 填充）
    pub full_output: Option<U256>,
    /// 全额净收益（扣除 Gas）
    pub net_output: U256,
}

impl<N, P> DexAggregator<N, P>
where
    N: Network,
    P: Provider<N> + Clone + 'static,
{
    /// 基于路径发现结果构建“按路径池子快照”，避免全量 clone
    fn build_state_snapshot_for_pairs(
        &self,
        state_guard: &StateSpace,
        pairs: &[(Address, Address)],
    ) -> StateSpace {
        let mut pool_addrs: HashSet<Address> = HashSet::new();

        for (token_in, token_out) in pairs.iter().copied() {
            if token_in == token_out {
                continue;
            }
            // 使用 3-hop 完整路径集合，确保后续 compute_route 不缺池子
            let paths = self.discover_paths(token_in, token_out, true);
            for path in paths {
                for hop in path.hops {
                    pool_addrs.insert(hop.pool.address);
                }
            }
        }

        let mut snapshot = StateSpace::default();
        snapshot.canonical_head = state_guard.canonical_head.clone();
        snapshot.chain_id = state_guard.chain_id;

        let mut missing = false;
        for addr in pool_addrs {
            if let Some(amm) = state_guard.state.get(&addr) {
                snapshot.state.insert(addr, amm.clone());
            } else {
                missing = true;
            }
        }

        if missing {
            // 兜底：若发现路径池子缺失，回退为全量快照，避免遗漏导致模拟失败
            return state_guard.clone();
        }

        snapshot
    }
    /// 创建新的 DexAggregator，自动从 StateSpace 中提取并缓存 Token 精度信息
    pub async fn new(
        pool_index: Arc<PoolIndex>,
        state_manager: Arc<StateSpaceManager<N, P>>,
        config: DexAggregatorConfig,
        notifier: Arc<dyn DexAggregatorNotifier>,
    ) -> Self {
        let weth = config.wrapped_native;
        let bridge_tokens = config.bridge_tokens.clone();
        let path_finder = DirectPoolFinder::new(pool_index.clone(), weth, bridge_tokens);
        let split_optimizer = SplitOptimizer::default();
        let swap_route_builder = SwapRouteBuilder::new(weth);
        let token_decimals = extract_token_decimals(&state_manager, notifier.clone()).await;
        let rfq_config = config.rfq.clone();

        Self {
            pool_index,
            path_finder,
            split_optimizer,
            swap_route_builder,
            state_manager,
            token_decimals,
            config,
            notifier,
            rfq_provider: None,
            rfq_config,
        }
    }

    /// Attach (or replace) the RFQ provider and its config.
    ///
    /// Must be called before the aggregator is wrapped in `Arc`; the provider is
    /// a trait object (neither `Clone` nor `Serialize`), so it is injected at
    /// construction time rather than through `DexAggregatorConfig`.
    pub fn with_rfq_provider(mut self, config: RfqConfig, provider: Arc<dyn RfqProvider>) -> Self {
        self.rfq_config = Some(config);
        self.rfq_provider = Some(provider);
        self
    }

    /// 使用配置创建并初始化 DexAggregator
    /// 包含 Pool Index 加载和 AMM 状态同步
    pub async fn from_config(
        provider: P,
        config: DexAggregatorConfig,
    ) -> anyhow::Result<Option<Self>>
    where
        N: Network<BlockResponse = alloy::rpc::types::Block>,
    {
        Self::from_config_with_notifier(provider, config, Arc::new(NoopDexAggregatorNotifier)).await
    }

    pub async fn from_config_with_notifier(
        provider: P,
        config: DexAggregatorConfig,
        notifier: Arc<dyn DexAggregatorNotifier>,
    ) -> anyhow::Result<Option<Self>>
    where
        N: Network<BlockResponse = alloy::rpc::types::Block>,
    {
        if !config.enabled {
            info!("DexAggregator 已禁用");
            return Ok(None);
        }

        info!("初始化 DexAggregator...");

        // 0. 初始化地址归一化配置（在加载 PoolIndex 之前）
        let wrapped_native = config.wrapped_native;
        // 1. 加载 Pool Index
        if !config.pool_index_path.exists() {
            return Err(anyhow::anyhow!(
                "DexAggregator 启用但未找到 Pool Index 文件 ({})",
                config.pool_index_path.display()
            ));
        }

        let pool_index = match PoolIndex::load_from_ndjson(
            config.pool_index_path.to_string_lossy().as_ref(),
            AddressNormalizer::new(wrapped_native, config.native_aliases.clone()),
        ) {
            Ok(index) => {
                info!("Pool Index 加载成功: {} pools", index.pool_count());
                Arc::new(index)
            }
            Err(e) => {
                return Err(anyhow::anyhow!("加载 Pool Index 失败: {}", e));
            }
        };

        // 2. 初始化 State Space Manager
        info!("开始同步 AMM 状态 (这可能需要几分钟)...");
        let amms = build_amms_from_pool_index(&pool_index);
        let realtime_ws_endpoints = config.realtime_ws_endpoints.clone();

        let sync_result = AssertUnwindSafe(async {
            let mut builder = StateSpaceBuilder::new(provider)
                .with_amms(amms)
                .with_non_event_sync_interval(config.sync_intervals.non_event_sync)
                .with_curve_sync_interval(config.sync_intervals.curve_sync)
                .with_drift_probe_interval(config.sync_intervals.drift_probe)
                .with_slipstream_fee_sync_interval(config.sync_intervals.slipstream_fee_sync)
                .with_maintenance_interval(config.sync_intervals.maintenance);

            if !realtime_ws_endpoints.is_empty() {
                builder = builder.with_realtime_ws_endpoints(realtime_ws_endpoints);
            }

            builder.sync().await
        })
        .catch_unwind()
        .await;

        let state_manager = match sync_result {
            Ok(Ok(manager)) => manager,
            Ok(Err(e)) => {
                error!("AMM 状态同步失败: {}", e);
                return Err(anyhow::anyhow!("AMM 状态同步失败: {}", e));
            }
            Err(panic) => {
                let panic_msg = if let Some(s) = panic.downcast_ref::<&str>() {
                    s.to_string()
                } else if let Some(s) = panic.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "unknown panic".to_string()
                };
                error!("AMM 状态同步 panic: {}", panic_msg);
                return Err(anyhow::anyhow!("AMM 状态同步 panic: {}", panic_msg));
            }
        };

        info!("AMM 状态同步完成");

        // 3. 创建实例
        if config.bridge_tokens.is_empty() {
            return Err(anyhow::anyhow!(
                "DexAggregator bridge_tokens is empty. Please configure it in chain TOML."
            ));
        }

        let raw_pool_count = pool_index.pool_count();
        let (state_pool_count, pruned_pool_index) = {
            let state_guard = state_manager.state.read().await;
            let valid_pool_addresses: std::collections::HashSet<Address> =
                state_guard.state.keys().copied().collect();
            let pruned = pool_index.filtered_by_addresses(&valid_pool_addresses);
            (state_guard.state.len(), Arc::new(pruned))
        };
        let pruned_pool_count = pruned_pool_index.pool_count();
        let removed_pool_count = raw_pool_count.saturating_sub(pruned_pool_count);

        if pruned_pool_count == 0 {
            return Err(anyhow::anyhow!(
                "AMM 状态同步完成后没有任何有效池实例，DexAggregator 无法启动"
            ));
        }

        if removed_pool_count > 0 {
            warn!(
                "PoolIndex 已按有效 AMM 实例裁剪: raw_pools={}, state_pools={}, active_pools={}, removed_pools={}, active_pairs={}",
                raw_pool_count,
                state_pool_count,
                pruned_pool_count,
                removed_pool_count,
                pruned_pool_index.pair_count()
            );
        } else {
            info!(
                "PoolIndex 与有效 AMM 实例完全一致: raw_pools={}, state_pools={}, active_pools={}, active_pairs={}",
                raw_pool_count,
                state_pool_count,
                pruned_pool_count,
                pruned_pool_index.pair_count()
            );
        }

        let state_manager = Arc::new(state_manager);

        // 启动实时订阅任务（持续更新 AMM 状态）
        Self::start_state_subscription(state_manager.clone());

        let mut aggregator =
            Self::new(pruned_pool_index, state_manager, config.clone(), notifier).await;

        // 链级可配置：控制 shared-marginal 最多激活拆分路径数量
        // （例如 Base/Arbitrum 可配置为 4，以降低单笔路由 gas）
        aggregator.split_optimizer.shared_params.max_splits = config.split_max_splits.max(1);

        // 可选 RFQ provider：仅在配置启用（mode != Off）时构建（构造期注入，trait
        // object 不可序列化）。`from_config` 内部先跑 `RfqConfig::validate`，
        // 半配置（taker 为 0 / 白名单为空）在此直接失败并退回"仅本地"。
        if let Some(rfq_cfg) = aggregator.rfq_config.clone() {
            if rfq_cfg.mode.is_enabled() {
                match crate::rfq::BebopRfqProvider::from_config(&rfq_cfg, config.chain_id) {
                    Ok(provider) => {
                        tracing::info!(
                            mode = rfq_cfg.mode.as_str(),
                            network = %rfq_cfg.api_network,
                            taker = %rfq_cfg.taker,
                            "RFQ provider 已启用（Bebop）"
                        );
                        aggregator.rfq_provider = Some(Arc::new(provider));
                    }
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "RFQ provider 初始化失败，RFQ 候选已禁用（仅本地路由）"
                        );
                    }
                }
            }
        }

        Ok(Some(aggregator))
    }

    // 内部模拟 helper
    // 优化: 仅对单跳路径执行 spot_price 校验，多跳路径跳过此检查以提升性能
    pub fn simulate_path_internal(
        &self,
        path: &SwapPath,
        amount: U256,
        state: &StateSpace,
    ) -> U256 {
        let mut current_amount = amount;

        for (hop_idx, hop) in path.hops.iter().enumerate() {
            if let Some(amm) = state.get(&hop.pool.address) {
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

    /// 获取池子索引的引用
    pub fn pool_index(&self) -> &PoolIndex {
        &self.pool_index
    }

    /// 获取路径查找器的引用
    pub fn path_finder(&self) -> &DirectPoolFinder {
        &self.path_finder
    }

    // ============================================================
    // Phase 1: 路径发现 (Discovery)
    // ============================================================

    /// 统一路径发现 — 一次调用，返回所有层级的候选路径
    /// 纯结构化图搜索，零模拟开销
    pub fn discover_paths(
        &self,
        token_in: Address,
        token_out: Address,
        include_3hop: bool,
    ) -> Vec<SwapPath> {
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
        use rayon::prelude::*;

        if paths.is_empty() || amount_in.is_zero() {
            return Vec::new();
        }

        // 探针金额
        let probe_s = (amount_in / U256::from(50)).max(U256::from(1)); // 2%
        let probe_l = (amount_in / U256::from(5)).max(U256::from(1)); // 20%
        let probe_m = (amount_in / U256::from(20)).max(U256::from(1)); // 5% (回退探针)

        let mut evaluated: Vec<EvaluatedPath> = paths
            .par_iter()
            .filter_map(|path| {
                // Step 1: 小额探针 — 过滤死路径 + 测量基础汇率
                let out_s = self.simulate_path_internal(path, probe_s, state);
                if out_s.is_zero() {
                    return None;
                }

                // Step 2: 大额探针 — 度量深度（含自适应回退）
                let out_l = self.simulate_path_internal(path, probe_l, state);

                let (effective_out, effective_probe, depth_tier) = if !out_l.is_zero() {
                    // ✅ 20% 探针成功 — 全能力池
                    (out_l, probe_l, DepthTier::Full)
                } else {
                    // ⚠️ 20% 探针失败 — 尝试 5% 回退探针
                    let out_m = self.simulate_path_internal(path, probe_m, state);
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

                let full_out = self.simulate_path_internal(&ep.path, amount_in, state);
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
    ) -> Vec<SwapPath> {
        let Some(cache) = route_cache else {
            return self.discover_paths(token_in, token_out, with_three_hop);
        };

        let key = (token_in, token_out, with_three_hop);
        {
            let guard = match cache.discovered_paths.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(paths) = guard.get(&key) {
                return paths.clone();
            }
        }

        let paths = self.discover_paths(token_in, token_out, with_three_hop);
        let mut guard = match cache.discovered_paths.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(paths) = guard.get(&key) {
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
        )
    }

    fn compute_route_cached(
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
        let paths = self.get_or_discover_paths(token_in, token_out, false, route_cache);

        // Phase 2: 统一评估
        let skip_full_sim = matches!(mode, LiquidationComputeMode::FastFeasibility);
        let mut evaluated = self.evaluate_paths(
            &paths,
            amount_in,
            state,
            gas_to_token_multiplier,
            token_in_decimals,
            token_in_price_usd,
            skip_full_sim,
        );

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
            tracing::debug!(
                "compute_route: triggering 3-hop fallback for {} -> {} (candidates={}, best_output={}, target_output_amount={})",
                token_in, token_out, evaluated.len(), best_output, target_output_amount
            );
            let paths_3hop = self.get_or_discover_paths(token_in, token_out, true, route_cache);
            if paths_3hop.len() > paths.len() {
                evaluated = self.evaluate_paths(
                    &paths_3hop,
                    amount_in,
                    state,
                    gas_to_token_multiplier,
                    token_in_decimals,
                    token_in_price_usd,
                    skip_full_sim,
                );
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
        let mut best_single_output = best_ep
            .full_output
            .unwrap_or_else(|| self.simulate_path_internal(&best_ep.path, amount_in, state));

        // FastFeasibility 模式（skip_full_sim=true）跳过拆分优化
        // 仅用最佳单路径做利润估算用于三分搜索比较路径，无需完整拆分
        if use_split && !skip_full_sim {
            let top_paths = self.select_candidates_for_shared_marginal(&evaluated);

            if top_paths.is_empty() {
                tracing::warn!("Split optimizer received 0 valid paths. Falling through.");
            } else {
                let result = self.split_optimizer.optimize_shared_marginal(
                    top_paths,
                    amount_in,
                    state,
                    gas_to_token_multiplier,
                    token_in_decimals,
                    token_in_price_usd,
                );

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
                    self.simulate_path_internal(&best_ep.path, amount_in, state)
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
        )
    }

    // ============================================================
    // RFQ 候选（与本地路由并列的完整方案）
    // ============================================================

    /// `use_split` 判定：与 `calculate_optimal_route` 内保持同一算法。
    fn use_split_for_request(&self, request: &RouteRequest, pricing: &RoutePricingContext) -> bool {
        let output_decimals = self
            .token_decimals
            .get(&request.output_asset)
            .copied()
            .unwrap_or(18);
        let target_output_value_usd =
            crate::rfq::raw_amount_to_f64(request.target_output_amount, output_decimals)
                * pricing.output_token_price_usd;
        target_output_value_usd >= self.config.split_routing_threshold_usd
    }

    /// 1→N 报价的 `buy_tokens_ratios`（顺序 `[output_asset, wrapped_native]`）。
    ///
    /// - 单输出（`output_asset == wrapped_native`）：不需要比例，返回 `Some(vec![])`；
    /// - 配置了 `RfqConfig.buy_tokens_ratios`：直接使用（已在 `validate` 里检查过）；
    /// - 否则按 USD 目标自动计算：`债务占比 = target_usd * (1+缓冲) / input_usd`，
    ///   其余给 WETH。返回 `None` 表示预期无正剩余 → 不发起 RFQ 请求。
    fn build_rfq_buy_ratios(
        &self,
        cfg: &RfqConfig,
        route: &RouteRequest,
        pricing: &RoutePricingContext,
        weth: Address,
    ) -> Option<Vec<f64>> {
        let output_count = if weth == route.output_asset { 1 } else { 2 };
        if output_count == 1 {
            return Some(Vec::new());
        }
        if let Some(ratios) = &cfg.buy_tokens_ratios {
            return Some(ratios.clone());
        }
        let output_decimals = self
            .token_decimals
            .get(&route.output_asset)
            .copied()
            .unwrap_or(18);
        let input_decimals = self
            .token_decimals
            .get(&route.input_asset)
            .copied()
            .unwrap_or(18);
        let target_output_value_usd =
            crate::rfq::raw_amount_to_f64(route.target_output_amount, output_decimals)
                * pricing.output_token_price_usd;
        let input_value_usd = crate::rfq::raw_amount_to_f64(route.input_amount, input_decimals)
            * pricing.input_token_price_usd;
        crate::rfq::compute_buy_ratios(
            target_output_value_usd,
            input_value_usd,
            cfg.debt_ratio_buffer_bps,
            output_count,
        )
    }

    /// 本地原始规模（不降级）完整方案 → [`AmmRouterCandidate`]。
    ///
    /// 使用现有 `compute_liquidation_route`（同步、原始 input/target、不降级、
    /// 不三分），失败（如 `InsufficientOutput`）返回 `None`。
    fn compute_amm_router_original_candidate(
        &self,
        request: &RouteRequest,
        pricing: &RoutePricingContext,
        state: &StateSpace,
        weth: Address,
        use_split: bool,
    ) -> Option<AmmRouterCandidate> {
        match self.compute_liquidation_route(
            request.input_asset,
            request.output_asset,
            request.input_amount,
            request.target_output_amount,
            pricing.gas_price_wei,
            weth,
            pricing.native_token_price_usd,
            pricing.input_token_price_usd,
            pricing.output_token_price_usd,
            state,
            use_split,
        ) {
            Ok(result) => Some(self.into_amm_router_candidate(
                result,
                request.recipient,
                request.input_amount,
                request.target_output_amount,
                request.output_asset,
                pricing,
            )),
            Err(err) => {
                tracing::debug!(
                    input_asset = %request.input_asset,
                    output_asset = %request.output_asset,
                    input_amount = %request.input_amount,
                    error = %err,
                    "amm_router original-scale candidate unavailable"
                );
                None
            }
        }
    }

    /// `LiquidationResult` → 可执行的 [`AmmRouterCandidate`]（复用 `build_swap_routes`）。
    fn into_amm_router_candidate(
        &self,
        result: LiquidationResult,
        recipient: Address,
        input_amount: U256,
        target_output_amount: U256,
        output_asset: Address,
        pricing: &RoutePricingContext,
    ) -> AmmRouterCandidate {
        let deadline = Self::make_deadline();
        let routes =
            self.build_swap_routes(result, recipient, deadline, pricing.native_token_price_usd);
        let econ = crate::rfq::amm_router_economics(
            &routes,
            pricing.gas_price_wei,
            pricing.native_token_price_usd,
        );
        let gross_profit_usd = econ.gross_usd;
        let gas_cost_usd = econ.gas_cost_usd;
        let net_profit_usd = econ.net_usd;

        let output_decimals = self
            .token_decimals
            .get(&output_asset)
            .copied()
            .unwrap_or(18);
        let new_target_output_usd =
            crate::rfq::raw_amount_to_f64(target_output_amount, output_decimals)
                * pricing.output_token_price_usd;

        let downgrade_info = OutputDowngradeInfo {
            is_downgraded: false,
            new_input_amount: input_amount,
            new_target_output_amount: target_output_amount,
            new_target_output_usd,
        };

        AmmRouterCandidate {
            routes,
            downgrade_info,
            gross_profit_usd,
            gas_cost_usd,
            net_profit_usd,
        }
    }

    /// 用统一口径评估一条 RFQ 报价（含债务硬门槛；失败返回原因）。
    fn evaluate_rfq_quote(
        &self,
        quote: &crate::rfq::RfqQuote,
        request: &RouteRequest,
        pricing: &RoutePricingContext,
        weth: Address,
    ) -> Result<crate::rfq::RfqEconomics, String> {
        let Some(rfq_cfg) = self.rfq_config.as_ref() else {
            return Err("rfq config missing".to_string());
        };
        let output_decimals = self
            .token_decimals
            .get(&request.output_asset)
            .copied()
            .unwrap_or(18);
        let native_decimals = self.token_decimals.get(&weth).copied().unwrap_or(18);
        crate::rfq::rfq_economics(
            &quote.buy,
            request.output_asset,
            weth,
            request.target_output_amount,
            pricing.output_token_price_usd,
            pricing.native_token_price_usd,
            output_decimals,
            native_decimals,
            quote.gas_estimate,
            rfq_cfg.gas_intrinsic_deduction,
            pricing.gas_price_wei,
            rfq_cfg.explicit_fee_usd,
        )
    }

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
    ) -> anyhow::Result<LiquidationResult> {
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
                let weth_output_simulated =
                    self.simulate_path_internal(&reverse_path, surplus_output_amount, state);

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
    // ============================================================
    // 辅助方法
    // ============================================================

    /// 生成交易截止时间（当前时间 + 900 秒）
    fn make_deadline() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            + 900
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
    fn calculate_optimal_route(
        &self,
        request: &RouteRequest,
        gas_price: U256,
        weth: Address,
        eth_price_usd: f64,
        input_token_price_usd: f64,
        output_token_price_usd: f64,
        state_guard: &amms::state_space::StateSpace,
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

        match self.compute_liquidation_route_internal(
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
        ) {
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
                            tracing::warn!("❌ 流动性为0，无法找到任何可行规模");
                            return Err(e);
                        }

                        // 8次迭代精度达到 1/256 (0.4%)，对清算规模足够
                        for iter in 0..8 {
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

                    let diff = (right - left) / U256::from(3);
                    let m1 = left + diff;
                    let m2 = right - diff;
                    let mut p1 = eval_cache.get(&m1).copied();
                    let mut p2 = eval_cache.get(&m2).copied();

                    if p1.is_none() {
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
                        ));
                    }
                    if p2.is_none() {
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

impl<N, P> DexAggregator<N, P>
where
    N: Network<BlockResponse = alloy::rpc::types::Block>,
    P: Provider<N> + Clone + 'static,
{
    /// 启动 StateSpace 订阅任务，持续拉取区块日志同步池子状态
    fn start_state_subscription(state_manager: Arc<StateSpaceManager<N, P>>) {
        tokio::spawn(async move {
            loop {
                match state_manager.subscribe().await {
                    Ok(mut stream) => {
                        while let Some(res) = stream.next().await {
                            if let Err(e) = res {
                                warn!("StateSpace subscribe error: {}", e);
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        warn!("StateSpace subscribe init error: {}", e);
                    }
                }

                // 简单退避，避免频繁重连
                sleep(Duration::from_secs(2)).await;
            }
        });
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
        let pricing = request.pricing;
        let request = request.route;
        let weth = self.swap_route_builder.weth;

        let state_snapshot = {
            let state_guard = self.state_manager.state.read().await;
            let pairs = [
                (request.input_asset, request.output_asset),
                (request.output_asset, weth),
            ];
            self.build_state_snapshot_for_pairs(&state_guard, &pairs)
        };
        let optimization_result = self.calculate_optimal_route(
            &request,
            pricing.gas_price_wei,
            weth,
            pricing.native_token_price_usd,
            pricing.input_token_price_usd,
            pricing.output_token_price_usd,
            &state_snapshot,
        )?;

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

        Ok(optimization_result)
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
            self.build_state_snapshot_for_pairs(&state_guard, &pairs)
        };

        use rayon::prelude::*;

        let results: Vec<anyhow::Result<RouteOptimizationResult>> = requests
            .par_iter()
            .map(|req| {
                let output_token_price = pricing.token_price_usd(req.output_asset).unwrap_or(1.0);
                let input_token_price = pricing.token_price_usd(req.input_asset).unwrap_or(1.0);

                self.calculate_optimal_route(
                    req,
                    pricing.gas_price_wei,
                    weth,
                    pricing.native_token_price_usd,
                    input_token_price,
                    output_token_price,
                    &state_snapshot,
                )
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
            self.build_state_snapshot_for_pairs(&state_guard, &pairs)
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

    /// 本地原始规模方案 + RFQ 方案 并行计算，按统一口径择优。
    ///
    /// - `amm_router_original`：现有 `compute_liquidation_route` 在原始 input/target
    ///   下的同步结果（不降级）；不可行时为 `None`。
    /// - `rfq`：一次 `/quote` 请求（原始数量，超时/失败不拖累本地）；通过校验与
    ///   债务硬门槛才有值。
    /// - 两者都不可行时才走现有降级路径（`fallback_amm_router`）。
    /// - 无 provider（或 `RfqConfig.mode == RfqMode::Off`）时退化为旧本地路径；
    /// - `RfqMode::Shadow` 时照常请求/比较但 `selected` 只用本地方案。
    async fn calculate_execution_candidates(
        &self,
        request: RouteCalculationRequest,
        ctx: RfqContext,
    ) -> anyhow::Result<RouteDecision> {
        let rfq_ready = matches!(
            (self.rfq_provider.as_ref(), self.rfq_config.as_ref()),
            (Some(_), Some(cfg)) if cfg.mode.is_enabled()
        );

        // 无 RFQ provider / 未启用：与旧 `calculate_routes` 行为一致（本地路径）。
        if !rfq_ready {
            let result = self.calculate_routes(request).await?;
            let routes = result.routes.clone();
            let downgrade_info = result.downgrade_info.clone();
            return Ok(RouteDecision {
                amm_router_original: None,
                rfq: None,
                selected: Some(ExecutionPlan::AmmRouter {
                    routes,
                    downgrade_info,
                }),
                fallback_amm_router: None,
                comparison: None,
            });
        }

        let provider = self
            .rfq_provider
            .clone()
            .expect("rfq provider checked above");
        let rfq_cfg = self.rfq_config.clone().expect("rfq config checked above");

        let RouteCalculationRequest { route, pricing } = request;
        let weth = self.swap_route_builder.weth;

        // 1) 只快照本次请求需要的池子；释放 state 读锁后再 await。
        let state_snapshot = {
            let state_guard = self.state_manager.state.read().await;
            let pairs = [
                (route.input_asset, route.output_asset),
                (route.output_asset, weth),
            ];
            self.build_state_snapshot_for_pairs(&state_guard, &pairs)
        };

        // 2) 在原始数量上只发一次 RFQ 请求（先 spawn，不 await）。
        //    1→2（债务资产 + WETH）需要 `buy_tokens_ratios`；预期无正剩余时直接跳过
        //    RFQ（硬门槛必然失败），不浪费配额。
        let buy_ratios = self.build_rfq_buy_ratios(&rfq_cfg, &route, &pricing, weth);
        let pending_rfq = buy_ratios.map(|ratios| {
            let rfq_request = RfqQuoteRequest {
                chain_id: self.config.chain_id,
                taker: rfq_cfg.taker,
                receiver: route.recipient,
                token_in: route.input_asset,
                amount_in: route.input_amount,
                output_asset: route.output_asset,
                wrapped_native: weth,
                target_output_amount: route.target_output_amount,
                target_block_ts: ctx.target_block_ts,
                buy_ratios: ratios,
            };
            PendingRfqQuote::spawn(provider, rfq_request)
        });

        // 3) 本地原始规模（不降级）完整方案：同步 CPU 计算。
        //    多线程 runtime 上用 block_in_place，让 spawn 的 RFQ 任务可继续推进；
        //    current-thread runtime 直接计算（之后等待 RFQ 仍受 deadline 约束）。
        let use_split = self.use_split_for_request(&route, &pricing);
        let compute_amm_router = || {
            self.compute_amm_router_original_candidate(
                &route,
                &pricing,
                &state_snapshot,
                weth,
                use_split,
            )
        };
        let amm_router_original = if runtime_is_multi_thread() {
            tokio::task::block_in_place(compute_amm_router)
        } else {
            compute_amm_router()
        };

        // 4) 在调用方 deadline 内回收 RFQ 结果（超时/错误 → None，不影响本地）。
        let rfq_result = match pending_rfq {
            Some(pending) => Some(pending.wait_until(ctx.deadline).await),
            None => None,
        };

        // 5) RFQ 候选：统一口径评估（含债务硬门槛）。
        let mut comparison = CandidateComparison::default();
        if let Some(amm_router) = &amm_router_original {
            comparison.amm_router_gross_usd = Some(amm_router.gross_profit_usd);
            comparison.amm_router_gas_cost_usd = Some(amm_router.gas_cost_usd);
            comparison.amm_router_net_usd = Some(amm_router.net_profit_usd);
            comparison.amm_router_gas = Some(amm_router.routes.estimated_gas);
        }

        let mut rfq_plan: Option<BebopRfqPlan> = None;

        match rfq_result {
            None => {
                comparison.rfq_reason = Some(
                    "skipped: no expected surplus for the 1->N split (check prices / target / buy_tokens_ratios)"
                        .to_string(),
                );
            }
            Some(Err(reason)) => {
                comparison.rfq_reason = Some(reason);
            }
            Some(Ok(quote)) => {
                comparison.rfq_quote_id = Some(quote.quote_id.clone());
                match self.evaluate_rfq_quote(&quote, &route, &pricing, weth) {
                    Err(reason) => {
                        comparison.rfq_reason = Some(reason);
                    }
                    Ok(econ) => {
                        comparison.rfq_gross_usd = Some(econ.gross_usd);
                        comparison.rfq_gas_cost_usd = Some(econ.gas_cost_usd);
                        comparison.rfq_net_usd = Some(econ.net_usd);
                        comparison.rfq_gas = Some(econ.gas_units);
                        rfq_plan = Some(BebopRfqPlan {
                            provider_id: quote.provider_id.clone(),
                            quote_id: quote.quote_id.clone(),
                            taker: quote.taker,
                            receiver: quote.receiver,
                            token_in: quote.token_in,
                            amount_in: quote.amount_in,
                            buy: quote.buy.clone(),
                            exec_to: quote.exec_to,
                            exec_calldata: quote.exec_calldata.clone(),
                            approval_target: quote.approval_target,
                            approval_type: quote.approval_type.clone(),
                            expiry: quote.expiry,
                            gas_estimate: econ.gas_units,
                        });
                    }
                }
            }
        }

        // 6) 原始规模择优；两者都不可行 → 现有降级路径（RFQ 不在降级规模重试）。
        //    Shadow（影子模式）：照常请求/评估并记录 comparison 与 `rfq` 候选，但
        //    `selected` 只用本地方案（RFQ 永远不会被选中）。
        let shadow = rfq_cfg.mode == RfqMode::Shadow;
        let mut fallback_amm_router = None;
        let selection = if shadow {
            crate::rfq::select_plan(amm_router_original.as_ref(), None, 0.0)
        } else {
            crate::rfq::select_plan(
                amm_router_original.as_ref(),
                rfq_plan
                    .as_ref()
                    .map(|plan| (plan, comparison.rfq_net_usd.unwrap_or(f64::NEG_INFINITY))),
                rfq_cfg.comparison_margin_usd,
            )
        };
        let selected = match selection {
            Some((plan, label)) => {
                comparison.selected = Some(if shadow && label == "amm_router" {
                    "amm_router_shadow_rfq".to_string()
                } else {
                    label.to_string()
                });
                Some(plan)
            }
            None => {
                let fallback = self.calculate_optimal_route(
                    &route,
                    pricing.gas_price_wei,
                    weth,
                    pricing.native_token_price_usd,
                    pricing.input_token_price_usd,
                    pricing.output_token_price_usd,
                    &state_snapshot,
                )?;
                comparison.selected = Some("amm_router_fallback".to_string());
                let plan = Some(ExecutionPlan::AmmRouter {
                    routes: fallback.routes.clone(),
                    downgrade_info: fallback.downgrade_info.clone(),
                });
                fallback_amm_router = Some(fallback);
                plan
            }
        };

        tracing::debug!(
            input_asset = %route.input_asset,
            output_asset = %route.output_asset,
            amount_in = %route.input_amount,
            amm_router_net_usd = ?comparison.amm_router_net_usd,
            rfq_net_usd = ?comparison.rfq_net_usd,
            rfq_reason = ?comparison.rfq_reason,
            selected = ?comparison.selected,
            "calculate_execution_candidates decided"
        );

        Ok(RouteDecision {
            amm_router_original,
            rfq: rfq_plan,
            selected,
            fallback_amm_router,
            comparison: Some(comparison),
        })
    }
}

/// 当前 Tokio runtime 是否为多线程（`block_in_place` 仅在该 flavor 可用）。
fn runtime_is_multi_thread() -> bool {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => matches!(
            handle.runtime_flavor(),
            tokio::runtime::RuntimeFlavor::MultiThread
        ),
        Err(_) => false,
    }
}
