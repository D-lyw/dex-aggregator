//! DEX Aggregator runtime.
//!
//! Split into initialization/runtime, state snapshot, route pipeline and
//! liquidation orchestration submodules; all share the same `DexAggregator`.

mod api;
mod liquidation;
mod routing;
mod snapshot;

use crate::amm_builder::build_amms_from_pool_index;
use crate::config::DexAggregatorConfig;
use crate::interface::{
    AggregatedSwapRoutes, RouteBatchRequest, RouteCalculationRequest, RouteCalculator,
    RouteOptimizationResult, RouteRequest,
};
use crate::notifier::{DexAggregatorNotifier, NoopDexAggregatorNotifier};
use crate::path_finder::{DirectPoolFinder, SwapPath};
use crate::pool_index::PoolIndex;
use crate::split_optimizer::{SplitOptimizer, SplitResult};
use crate::swap_route_builder::SwapRouteBuilder;
use crate::timing::{RouteTimingSnapshot, RouteTimingStats};
use crate::topology_cache::TopologyCache;
use crate::types::*;
use alloy::network::Network;
use alloy::primitives::{Address, U256};
use alloy::providers::Provider;
use quoter::core::amm::AutomatedMarketMaker;
use quoter::state_space::{StateSpace, StateSpaceBuilder, StateSpaceManager};
use futures_util::{FutureExt, StreamExt};
use rust_decimal::prelude::ToPrimitive;
use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use std::time::Instant;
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
    discovered_paths: Mutex<HashMap<(Address, Address, bool), Arc<[SwapPath]>>>,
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
    /// Instance-level cache of `discover_paths` results.
    ///
    /// Path discovery is a pure function of the immutable `PoolIndex` plus the
    /// instance's bridge-token configuration, so results are valid for the
    /// whole lifetime of this aggregator instance.
    topology_cache: TopologyCache,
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

        Self {
            pool_index,
            path_finder,
            split_optimizer,
            swap_route_builder,
            state_manager,
            token_decimals,
            config,
            notifier,
            topology_cache: TopologyCache::default(),
        }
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

        Ok(Some(aggregator))
    }

    /// 获取池子索引的引用
    pub fn pool_index(&self) -> &PoolIndex {
        &self.pool_index
    }

    /// 获取路径查找器的引用
    pub fn path_finder(&self) -> &DirectPoolFinder {
        &self.path_finder
    }

    /// Split-routing USD threshold configured for this aggregator instance.
    pub(crate) fn split_routing_threshold_usd(&self) -> f64 {
        self.config.split_routing_threshold_usd
    }

    /// Build a `SwapRoute` with a caller-supplied `min_amount_out`.
    pub(crate) fn build_swap_route(
        &self,
        split_result: SplitResult,
        recipient: Address,
        deadline: u64,
        min_amount_out: U256,
    ) -> crate::interface::SwapRoute {
        self.swap_route_builder.build_with_min_out(
            split_result,
            recipient,
            deadline,
            min_amount_out,
        )
    }

    /// 生成交易截止时间（当前时间 + 900 秒）
    fn make_deadline() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            + 900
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
