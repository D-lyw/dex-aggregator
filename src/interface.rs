//! DEX Aggregator 公共接口定义
//!
//! 包含路由计算 Trait 和相关数据结构，供外部模块（如 Liquidation Executor）使用。

use alloy::primitives::{Address, Bytes, U256};
use async_trait::async_trait;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::pricing::{RoutePricingContext, RoutePricingSnapshot};

// ==================== 路由数据结构 ====================

/// 交易对标识键 - 用于缓存索引
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct TokenPairKey {
    pub token_in: Address,
    pub token_out: Address,
}

impl Hash for TokenPairKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.token_in.hash(state);
        self.token_out.hash(state);
    }
}

impl TokenPairKey {
    pub fn new(token_in: Address, token_out: Address) -> Self {
        Self {
            token_in,
            token_out,
        }
    }

    /// 生成 Redis 缓存键
    pub fn cache_key(&self) -> String {
        format!("swap_route:{}:{}", self.token_in, self.token_out)
    }
}

/// 链上 SwapRoute 所需的 SwapStep 结构
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SwapStep {
    pub protocol_id: u8,
    pub pool: Address,
    pub token_in: Address,
    pub token_out: Address,
    pub amount_in: U256,
    pub extra_data: Bytes,
}

/// 链上 SwapRoute 结构
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SwapRoute {
    pub steps: Vec<SwapStep>,
    pub min_amount_out: U256,
    pub recipient: Address,
    pub deadline: U256,
    pub split_count: usize,
}

impl SwapRoute {
    /// 创建空路由
    pub fn empty() -> Self {
        Self::default()
    }

    /// 检查是否为空路由
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }
}

/// 聚合路由结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AggregatedSwapRoutes {
    /// 输入资产到目标偿还资产的 Swap 路由
    pub input_to_output: SwapRoute,
    /// 剩余利润到 wrapped native 的 Swap 路由
    pub profit_to_native: SwapRoute,
    /// 预估的完整清算 Gas 使用量（input→output + profit→native）
    pub estimated_gas: u64,
    /// input→output 这一条 SwapRoute 的预估 Gas
    pub input_to_output_gas: u64,
    /// profit→native 这一条 SwapRoute 的预估 Gas
    pub profit_to_native_gas: u64,
    /// 预估的 WETH 输出
    pub estimated_output: U256,
    /// 预估的 wrapped native 输出对应的 USD 价值
    pub estimated_output_usd: f64,
    /// 测算出的真实目标输出资产数量
    pub simulated_amount_out: U256,
}

impl Default for AggregatedSwapRoutes {
    fn default() -> Self {
        Self {
            input_to_output: SwapRoute::empty(),
            profit_to_native: SwapRoute::empty(),
            estimated_gas: 0,
            input_to_output_gas: 0,
            profit_to_native_gas: 0,
            estimated_output: U256::ZERO,
            estimated_output_usd: 0.0,
            simulated_amount_out: U256::ZERO,
        }
    }
}

/// 降级/优化后的输出信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputDowngradeInfo {
    pub is_downgraded: bool,
    pub new_input_amount: U256,
    pub new_target_output_amount: U256,
    pub new_target_output_usd: f64,
}

impl Default for OutputDowngradeInfo {
    fn default() -> Self {
        Self {
            is_downgraded: false,
            new_input_amount: U256::ZERO,
            new_target_output_amount: U256::ZERO,
            new_target_output_usd: 0.0,
        }
    }
}

/// 包含最优路由与降级状态的返回结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteOptimizationResult {
    /// 最优路由履约单
    pub routes: AggregatedSwapRoutes,
    /// 是否经过了降级试探，以及降级后的新规模
    pub downgrade_info: OutputDowngradeInfo,
}

/// 路由计算请求
#[derive(Debug, Clone)]
pub struct RouteRequest {
    /// Asset sold by the liquidation route.
    pub input_asset: Address,
    /// Asset that must be received by the liquidation route.
    pub output_asset: Address,
    /// Amount of `input_asset` available for route calculation.
    pub input_amount: U256,
    /// Target amount of `output_asset` that the route should produce.
    pub target_output_amount: U256,
    /// On-chain recipient for generated swap routes.
    pub recipient: Address,
    /// Liquidation incentive as a multiplier, not bps, percent, or raw WAD.
    ///
    /// Examples:
    /// - `1.05` means a 5% liquidation incentive.
    /// - `1.00` means no liquidation incentive.
    ///
    /// Calling projects must convert protocol-native values before building
    /// this request. For example, Aave bps values such as `10500` become
    /// `1.05`, and Morpho WAD-style values such as `1050000000000000000`
    /// also become `1.05`.
    pub incentive_factor: Decimal,
}

impl RouteRequest {
    /// 应用降级计算结果，更新请求金额
    pub fn apply_downgrade(&mut self, downgrade: &crate::types::DowngradeResult) {
        self.input_amount = downgrade.new_input_amount;
        self.target_output_amount = downgrade.new_target_output_amount;
    }
}

#[derive(Debug, Clone)]
pub struct RouteCalculationRequest {
    pub route: RouteRequest,
    pub pricing: RoutePricingContext,
}

#[derive(Debug, Clone)]
pub struct RouteBatchRequest {
    pub routes: Vec<RouteRequest>,
    pub pricing: Arc<RoutePricingSnapshot>,
}

// ==================== 通用 Swap 接口 ====================

/// 通用 exact-in swap 请求（与清算语义解耦）。
///
/// - `input_amount` 为输入资产数量（最小单位）。
/// - `min_output_amount` 写入 `SwapRoute.min_amount_out`，并在计算后校验；
///   低于该值时返回 `RouteError::InsufficientOutput`。
/// - `deadline` 为 Unix 时间戳（秒），直接写入 `SwapRoute.deadline`。
/// - `use_split = None` 时按输入金额 USD 价值与实例 `split_routing_threshold_usd` 判断。
#[derive(Debug, Clone)]
pub struct SwapRequest {
    pub input_asset: Address,
    pub output_asset: Address,
    pub input_amount: U256,
    pub min_output_amount: U256,
    pub recipient: Address,
    pub deadline: u64,
    pub use_split: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct SwapCalculationRequest {
    pub swap: SwapRequest,
    pub pricing: RoutePricingContext,
}

#[derive(Debug, Clone)]
pub struct SwapBatchRequest {
    pub swaps: Vec<SwapRequest>,
    pub pricing: Arc<RoutePricingSnapshot>,
}

/// 通用 swap 结果（单条路由，不含 profit_to_native / downgrade 字段）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwapResult {
    pub route: SwapRoute,
    /// 模拟得到的输出资产数量（最小单位）
    pub amount_out: U256,
    /// 路由预估 gas（各 split 步骤 gas 之和）
    pub estimated_gas: u64,
}

/// 通用 swap 计算器 trait。
#[async_trait]
pub trait SwapCalculator: Send + Sync {
    /// 计算单条 exact-in swap 路由。
    async fn calculate_swap(&self, request: SwapCalculationRequest) -> anyhow::Result<SwapResult>;

    /// 批量计算 swap 路由（共享同一状态快照与定价快照）。
    async fn batch_calculate_swaps(
        &self,
        request: SwapBatchRequest,
    ) -> Vec<anyhow::Result<SwapResult>>;
}

/// 路由计算器 trait
///
/// 用于抽象 DexAggregator 的路由计算功能，支持 trait object。
/// 内部自动根据金额阈值选择 simple/split 策略。
#[async_trait]
pub trait RouteCalculator: Send + Sync {
    /// 计算单个清算路由（内部自动判断是否拆分）
    async fn calculate_routes(
        &self,
        request: RouteCalculationRequest,
    ) -> anyhow::Result<RouteOptimizationResult>;

    /// 批量计算清算路由
    async fn batch_calculate_routes(
        &self,
        request: RouteBatchRequest,
    ) -> Vec<anyhow::Result<RouteOptimizationResult>>;

    /// 使用缓存的 SwapRoute 骨架，在当前 AMM 状态下做轻量 replay 校验。
    async fn replay_cached_routes(
        &self,
        request: RouteCalculationRequest,
        cached_routes: &AggregatedSwapRoutes,
    ) -> anyhow::Result<RouteOptimizationResult>;
}
