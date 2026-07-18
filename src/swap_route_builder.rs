//! SwapRoute 构建模块
//!
//! 将 SplitResult 转换为链上 DexRouter 可执行的 SwapRoute 结构。

use super::path_finder::SwapHop;
use super::split_optimizer::{SplitAllocation, SplitResult};
use super::types::*;
use crate::interface::{SwapRoute, SwapStep};
use alloy::primitives::{
    aliases::{I24, U24},
    Address, Bytes, U256,
};
use alloy::sol_types::SolValue;

/// SwapRoute 构建器
pub struct SwapRouteBuilder {
    /// WETH 地址
    pub weth: Address,
}

impl SwapRouteBuilder {
    /// 创建新的 SwapRouteBuilder
    pub fn new(weth: Address) -> Self {
        Self { weth }
    }

    /// 从 SplitResult 构建 SwapRoute
    ///
    /// minAmountOut 硬编码为 0：
    /// - collateral→debt 的最低输出保护由 LiquidationV9 合约的
    ///   `require(debtReceived >= totalRepayAmount)` 负责
    /// - profit→WETH 无需最低输出要求，拿到多少利润就是多少
    /// - 交易通过 MEV Share bundle 原子执行，不存在被三明治攻击的风险
    pub fn build(&self, split_result: SplitResult, recipient: Address, deadline: u64) -> SwapRoute {
        if split_result.is_empty() {
            return SwapRoute::empty();
        }

        let mut steps = Vec::new();

        let mut sorted_splits = split_result.splits;
        sorted_splits.sort_by(|a, b| a.amount_in.cmp(&b.amount_in));

        let splits_len = sorted_splits.len();
        for (i, allocation) in sorted_splits.into_iter().enumerate() {
            // 最后一个拆分路径使用余额模式 (amountIn = 0)，避免精度误差
            let use_balance = i == splits_len - 1;
            let allocation_steps = self.build_allocation_steps(&allocation, use_balance);
            steps.extend(allocation_steps);
        }

        SwapRoute {
            steps,
            min_amount_out: U256::ZERO,
            recipient,
            deadline: U256::from(deadline),
            split_count: splits_len,
        }
    }

    /// 为单个分配构建 SwapStep 列表
    fn build_allocation_steps(
        &self,
        allocation: &SplitAllocation,
        use_balance: bool,
    ) -> Vec<SwapStep> {
        let mut steps = Vec::new();

        for (i, hop) in allocation.path.hops.iter().enumerate() {
            let amount_in = if i == 0 {
                if use_balance {
                    U256::ZERO // 第一跳且为最后一个拆分：使用余额
                } else {
                    allocation.amount_in
                }
            } else {
                U256::ZERO // 后续 hop 使用上一步的输出
            };

            let step = SwapStep {
                protocol_id: hop.pool.protocol.to_protocol_id(),
                pool: hop.pool.address,
                token_in: if hop.token_in_original.is_zero()
                    || hop.token_in_original == NATIVE_ETH_EEEE
                {
                    self.weth
                } else {
                    hop.token_in_original
                }, // 使用原始地址 (mapped 0/E...E -> WETH)
                token_out: if hop.token_out_original.is_zero()
                    || hop.token_out_original == NATIVE_ETH_EEEE
                {
                    self.weth
                } else {
                    hop.token_out_original
                }, // 使用原始地址 (mapped 0/E...E -> WETH)
                amount_in,
                extra_data: self.build_extra_data(hop),
            };

            steps.push(step);
        }

        steps
    }

    /// 构建协议特定的 extra_data
    fn build_extra_data(&self, hop: &SwapHop) -> Bytes {
        let encoded = match hop.pool.protocol {
            Protocol::UniswapV2 | Protocol::SushiswapV2 => {
                // abi.encode(zeroForOne)
                hop.zero_for_one.abi_encode()
            }
            Protocol::UniswapV3 | Protocol::SushiswapV3 | Protocol::PancakeV3 => {
                // abi.encode(zeroForOne)
                hop.zero_for_one.abi_encode()
            }
            Protocol::AerodromeSlipstream => {
                // Slipstream is V3-style: abi.encode(zeroForOne)
                hop.zero_for_one.abi_encode()
            }
            Protocol::UniswapV4 => {
                // Determine true V4 addresses (mapping native ETH to Address::ZERO)
                let in_addr = if hop.token_in_original == NATIVE_ETH_EEEE {
                    Address::ZERO
                } else {
                    hop.token_in_original
                };
                let out_addr = if hop.token_out_original == NATIVE_ETH_EEEE {
                    Address::ZERO
                } else {
                    hop.token_out_original
                };

                // UniswapV4 strictly requires currency0 < currency1
                let v4_zero_for_one = in_addr < out_addr;
                let (c0, c1) = if v4_zero_for_one {
                    (in_addr, out_addr)
                } else {
                    (out_addr, in_addr)
                };

                let fee = U24::try_from(hop.pool.fee_tier.unwrap_or(3000)).unwrap_or(U24::ZERO);
                let ts = I24::try_from(hop.pool.tick_spacing.unwrap_or(60)).unwrap_or(I24::ZERO);
                let hooks = hop.pool.hooks.unwrap_or_default();

                let hook_data = Bytes::new();

                // 编码为 (V4SwapData) = ((PoolKey, bytes, bool))，
                // 对应 DexRouter 中 abi.decode(extraData, (V4SwapData)) 的期望格式。
                // 注意：alloy 的 .abi_encode() 对包含动态类型 (bytes) 的 tuple
                // 会自动生成带 offset 的动态类型布局，无需额外嵌套。
                ((c0, c1, fee, ts, hooks), hook_data, v4_zero_for_one).abi_encode()
            }
            Protocol::Curve => self.build_curve_extra_data(hop),
            Protocol::BalancerV2 => self.build_balancer_v2_extra_data(hop),
            Protocol::BalancerV3 => self.build_balancer_v3_extra_data(hop),
            Protocol::Ekubo => self.build_ekubo_extra_data(hop),
            Protocol::FluidDex => {
                // abi.encode(zeroForOne, isNativeEthInput)
                let is_native_eth_input = hop.token_in_original == NATIVE_ETH_EEEE;
                (hop.zero_for_one, is_native_eth_input).abi_encode()
            }
            Protocol::ERC4626 => Vec::new(),
            Protocol::V2Style => {
                // abi.encode(zeroForOne, fee)
                // fee 来自池索引数据 fee_tier，单位 1/100000（250=0.25%, 300=0.30%）
                let fee: u32 = hop.pool.fee_tier.unwrap_or(300);
                (hop.zero_for_one, fee).abi_encode()
            }
            Protocol::AerodromeV2 => Vec::new(),
            Protocol::RocketPool => Vec::new(),
            Protocol::Sky => {
                // SKY 使用 zeroForOne 标志
                hop.zero_for_one.abi_encode()
            }
        };
        Bytes::from(encoded)
    }

    /// 构建 Curve extra_data
    /// DexRouter 期望:
    ///   - type 0-4: abi.decode(extraData, (CurvePoolType, uint8, uint8))
    ///   - type 5:   abi.decode(extraData, (CurvePoolType, uint8, uint8, address))
    fn build_curve_extra_data(&self, hop: &SwapHop) -> Vec<u8> {
        let pool_type_id: u8 = hop
            .pool
            .curve_pool_type
            .map(|t| t.to_type_id_v2())
            .unwrap_or(1);

        let i: u8 = hop.pool.get_token_index(hop.token_in_original).unwrap_or(0);
        let j: u8 = hop
            .pool
            .get_token_index(hop.token_out_original)
            .unwrap_or(1);

        if pool_type_id == 5 {
            // LEGACY_CRYPTO_META: abi.encode(5, i, j, zap)
            let zap = hop.pool.factory_address.unwrap_or(Address::ZERO);
            (U256::from(pool_type_id), U256::from(i), U256::from(j), zap).abi_encode()
        } else {
            (U256::from(pool_type_id), U256::from(i), U256::from(j)).abi_encode()
        }
    }

    /// 构建 Balancer V2 extra_data
    fn build_balancer_v2_extra_data(&self, hop: &SwapHop) -> Vec<u8> {
        // abi.encode(poolId) - 使用 FixedBytes<32>
        if let Some(pool_id) = hop.pool.pool_id {
            let pool_id_fixed = alloy::primitives::FixedBytes::<32>::from(pool_id);
            pool_id_fixed.abi_encode()
        } else {
            tracing::warn!(
                pool = %hop.pool.address,
                "Balancer V2 pool missing pool_id, extra_data will be empty — on-chain swap will likely revert"
            );
            Vec::new()
        }
    }

    /// 构建 Balancer V3 extra_data
    fn build_balancer_v3_extra_data(&self, _hop: &SwapHop) -> Vec<u8> {
        // Balancer V3 使用 pool address 而不是 pool_id
        // DexRouter 将 extraData 直接作为 userData 传递给 Balancer V3 Router 的 swapSingleTokenExactIn
        // 对于标准的单跳 Swap，userData 通常为空 (empty bytes)
        Vec::new()
    }

    /// 构建 Ekubo extra_data
    /// DexRouter 期望: abi.decode(extraData, (address token0, address token1, bytes32 config, bool zeroForOne))
    fn build_ekubo_extra_data(&self, hop: &SwapHop) -> Vec<u8> {
        // Determine true Ekubo addresses (mapping native ETH to Address::ZERO)
        let in_addr = if hop.token_in_original == NATIVE_ETH_EEEE {
            Address::ZERO
        } else {
            hop.token_in_original
        };
        let out_addr = if hop.token_out_original == NATIVE_ETH_EEEE {
            Address::ZERO
        } else {
            hop.token_out_original
        };

        // Ekubo strictly requires token0 < token1
        let ekubo_zero_for_one = in_addr < out_addr;
        let (token0, token1) = if ekubo_zero_for_one {
            (in_addr, out_addr)
        } else {
            (out_addr, in_addr)
        };

        // 从 pool_subtype 解析 config (bytes32)
        // 格式: "0x..." 十六进制字符串
        let config: [u8; 32] = hop
            .pool
            .pool_subtype
            .as_ref()
            .and_then(|s| {
                let s = s.trim_start_matches("0x");
                let bytes = hex::decode(s).ok()?;
                if bytes.len() == 32 {
                    let mut arr = [0u8; 32];
                    arr.copy_from_slice(&bytes);
                    Some(arr)
                } else {
                    None
                }
            })
            .unwrap_or([0u8; 32]);

        let config_fixed = alloy::primitives::FixedBytes::<32>::from(config);

        // abi.encode(token0, token1, config, zeroForOne)
        (token0, token1, config_fixed, ekubo_zero_for_one).abi_encode()
    }
}
