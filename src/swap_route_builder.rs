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

    /// 构建带有调用方指定 `min_amount_out` 的 `SwapRoute`。
    ///
    /// 清算入口沿用 `build`（minAmountOut=0，由清算合约校验）；
    /// 通用 swap 入口使用本方法写入调用方的滑点保护值。
    pub fn build_with_min_out(
        &self,
        split_result: SplitResult,
        recipient: Address,
        deadline: u64,
        min_amount_out: U256,
    ) -> SwapRoute {
        let mut route = self.build(split_result, recipient, deadline);
        route.min_amount_out = min_amount_out;
        route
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
                pool: hop.pool.execution_pool_address(),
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
            Protocol::UniswapV3
            | Protocol::SushiswapV3
            | Protocol::PancakeV3
            | Protocol::MetadexSlipstreamV3 => {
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
            Protocol::MetadexBasic => Vec::new(),
            Protocol::FermiProp
            | Protocol::StelaxisProp
            | Protocol::TempestProp
            | Protocol::KipseliProp
            | Protocol::GoliathProp
            | Protocol::BopAmmProp
            | Protocol::JoltProp
            | Protocol::TaurusFiProp => Vec::new(),
            Protocol::RocketPool => Vec::new(),
            Protocol::Sky | Protocol::MetricProp => {
                // Metric: abi.encode(bool zeroForOne), consumed by DexRouter Protocol 23.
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
            .map(|t| t.to_type_id())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path_finder::{SwapHop, SwapPath};
    use crate::pool_index::{
        FermiPoolConfig, GoliathPoolConfig, KipseliPoolConfig, PoolInfo, StelaxisPoolConfig,
        TempestPoolConfig, TokenInfo,
    };
    use alloy::primitives::address;
    use std::sync::Arc;

    #[test]
    fn build_with_min_out_sets_min_amount_out() {
        let builder = SwapRouteBuilder::new(address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"));
        let route = builder.build_with_min_out(
            SplitResult::empty(),
            address!("00000000000000000000000000000000000000aa"),
            1_700_000_000,
            U256::from(12_345u64),
        );
        assert_eq!(route.min_amount_out, U256::from(12_345u64));
    }

    #[test]
    fn fermi_step_uses_router_and_empty_extra_data() {
        let usdc = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
        let weth = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
        let router = address!("f6d5b2fefec7b420d9990b95790adfd3d4c4f977");
        let virtual_addr = address!("ebdec197da91e9316fe0e52df29adb95804b78f2");

        let pool = Arc::new(PoolInfo {
            address: virtual_addr,
            protocol: Protocol::FermiProp,
            tokens: vec![
                TokenInfo {
                    address: usdc,
                    normalized: usdc,
                    index: 0,
                },
                TokenInfo {
                    address: weth,
                    normalized: weth,
                    index: 1,
                },
            ],
            fee_tier: Some(0),
            curve_pool_type: None,
            balancer_pool_type: None,
            balancer_version: None,
            vault_address: None,
            pool_id: None,
            hooks: None,
            tick_spacing: None,
            liquidity_usd: None,
            factory: None,
            factory_address: None,
            pool_subtype: None,
            fermi_config: Some(FermiPoolConfig {
                oracle: Some(address!("10e1a2b624e14ac59426199e520320313a98b0be")),
                router,
                vault: Some(address!("585d44727129b9c69791b10238ca605932938b4f")),
                base_asset: weth,
                quote_asset: usdc,
            }),
            stelaxis_config: None,
            tempest_config: None,
            kipseli_config: None,
            goliath_config: None,
            bopamm_config: None,
            jolt_config: None,
            taurusfi_config: None,
        });
        let hop = SwapHop::new(pool, usdc, weth).expect("fermi hop");
        let path = SwapPath { hops: vec![hop] };
        let split = SplitResult::single(path, U256::from(1_000_000u64), U256::ZERO, 400_000);
        let route = SwapRouteBuilder::new(weth).build(
            split,
            address!("00000000000000000000000000000000000000aa"),
            u64::MAX,
        );

        assert_eq!(route.steps.len(), 1);
        let step = &route.steps[0];
        assert_eq!(step.protocol_id, 21);
        assert_eq!(step.pool, router);
        assert_ne!(step.pool, virtual_addr);
        assert!(step.extra_data.is_empty());
        assert_eq!(step.token_in, usdc);
        assert_eq!(step.token_out, weth);
    }

    #[test]
    fn stelaxis_step_uses_propamm_router_and_venue() {
        let usdc = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
        let weth = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
        let venue = address!("77047af6cd8f7f84d96a020a2833d24916b75fde");
        let virtual_addr = address!("d665e0e479ad3238b6d13d44451e5efa323acb46");

        let pool = Arc::new(PoolInfo {
            address: virtual_addr,
            protocol: Protocol::StelaxisProp,
            tokens: vec![
                TokenInfo {
                    address: usdc,
                    normalized: usdc,
                    index: 0,
                },
                TokenInfo {
                    address: weth,
                    normalized: weth,
                    index: 1,
                },
            ],
            fee_tier: Some(0),
            curve_pool_type: None,
            balancer_pool_type: None,
            balancer_version: None,
            vault_address: None,
            pool_id: None,
            hooks: None,
            tick_spacing: None,
            liquidity_usd: None,
            factory: None,
            factory_address: None,
            pool_subtype: None,
            fermi_config: None,
            stelaxis_config: Some(StelaxisPoolConfig {
                oracle: address!("07f04d0346a8b8584d4c35d88b4af42de34d8e71"),
                router: venue,
                treasury: Some(address!("b5378cf59f35e6e8bf5679ec6c22d1c5ff912433")),
                base_asset: usdc,
                quote_asset: weth,
            }),
            tempest_config: None,
            kipseli_config: None,
            goliath_config: None,
            bopamm_config: None,
            jolt_config: None,
            taurusfi_config: None,
        });
        let hop = SwapHop::new(pool, usdc, weth).expect("stelaxis hop");
        let path = SwapPath { hops: vec![hop] };
        let split = SplitResult::single(path, U256::from(1_000_000u64), U256::ZERO, 400_000);
        let route = SwapRouteBuilder::new(weth).build(
            split,
            address!("00000000000000000000000000000000000000aa"),
            u64::MAX,
        );

        assert_eq!(route.steps.len(), 1);
        let step = &route.steps[0];
        assert_eq!(
            step.protocol_id, 22,
            "Stelaxis must use PropAMMRouter executor"
        );
        assert_eq!(step.pool, venue, "step.pool must be the Stelaxis venue");
        assert_ne!(step.pool, virtual_addr);
        assert!(step.extra_data.is_empty());
        assert_eq!(step.token_in, usdc);
        assert_eq!(step.token_out, weth);
    }

    #[test]
    fn tempest_step_uses_propamm_router_and_venue() {
        let weth = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
        let usdt = address!("dac17f958d2ee523a2206206994597c13d831ec7");
        let venue = address!("00000003f1ec2379e79f58e12ec6c4f51ee92149");
        let virtual_addr = address!("b4913b3ce3c32e2c5686cc627cda9b603172c07f");

        let pool = Arc::new(PoolInfo {
            address: virtual_addr,
            protocol: Protocol::TempestProp,
            tokens: vec![
                TokenInfo {
                    address: weth,
                    normalized: weth,
                    index: 0,
                },
                TokenInfo {
                    address: usdt,
                    normalized: usdt,
                    index: 1,
                },
            ],
            fee_tier: Some(0),
            curve_pool_type: None,
            balancer_pool_type: None,
            balancer_version: None,
            vault_address: None,
            pool_id: None,
            hooks: None,
            tick_spacing: None,
            liquidity_usd: None,
            factory: None,
            factory_address: None,
            pool_subtype: None,
            fermi_config: None,
            stelaxis_config: None,
            tempest_config: Some(TempestPoolConfig {
                venue,
                oracle: address!("da7afeed021eafc1c1af9c362de477dad0396b81"),
                vault: Some(address!("c9d748e601d9984a43da0b80e5b91dc28d31d9fb")),
                base_asset: weth,
                quote_asset: usdt,
                lane_token0_to_token1: None,
                lane_token1_to_token0: None,
            }),
            kipseli_config: None,
            goliath_config: None,
            bopamm_config: None,
            jolt_config: None,
            taurusfi_config: None,
        });
        let hop = SwapHop::new(pool, weth, usdt).expect("tempest hop");
        let path = SwapPath { hops: vec![hop] };
        let split = SplitResult::single(path, U256::from(1_000_000u64), U256::ZERO, 400_000);
        let route = SwapRouteBuilder::new(weth).build(
            split,
            address!("00000000000000000000000000000000000000aa"),
            u64::MAX,
        );

        assert_eq!(route.steps.len(), 1);
        let step = &route.steps[0];
        assert_eq!(
            step.protocol_id, 22,
            "Tempest must use PropAMMRouter executor"
        );
        assert_eq!(step.pool, venue, "step.pool must be the Tempest venue");
        assert_ne!(step.pool, virtual_addr);
        assert!(step.extra_data.is_empty());
        assert_eq!(step.token_in, weth);
        assert_eq!(step.token_out, usdt);
    }

    #[test]
    fn kipseli_and_goliath_steps_use_propamm_router_and_venue() {
        let usdc = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
        let weth = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
        let kipseli_venue = address!("71e790dd841c8a9061487cb3e78c288e75ce0b3d");
        let goliath_venue = address!("4367985a63063fc970b009c6e599e9225181f551");
        let kipseli_virtual = address!("b586718d0b5717378638d6edaef8b40b71b3184b");
        let goliath_virtual = address!("a6c0e4db4a18669cc4f0de48ad5baa8eae809cbb");

        let base = PoolInfo {
            address: kipseli_virtual,
            protocol: Protocol::KipseliProp,
            tokens: vec![
                TokenInfo {
                    address: usdc,
                    normalized: usdc,
                    index: 0,
                },
                TokenInfo {
                    address: weth,
                    normalized: weth,
                    index: 1,
                },
            ],
            fee_tier: Some(0),
            curve_pool_type: None,
            balancer_pool_type: None,
            balancer_version: None,
            vault_address: None,
            pool_id: None,
            hooks: None,
            tick_spacing: None,
            liquidity_usd: None,
            factory: None,
            factory_address: None,
            pool_subtype: None,
            fermi_config: None,
            stelaxis_config: None,
            tempest_config: None,
            kipseli_config: Some(KipseliPoolConfig {
                venue: kipseli_venue,
                base_asset: weth,
                quote_asset: usdc,
            }),
            goliath_config: None,
            bopamm_config: None,
            jolt_config: None,
            taurusfi_config: None,
        };

        let mut kipseli = base.clone();
        kipseli.protocol = Protocol::KipseliProp;
        kipseli.address = kipseli_virtual;

        let mut goliath = base;
        goliath.protocol = Protocol::GoliathProp;
        goliath.address = goliath_virtual;
        goliath.kipseli_config = None;
        goliath.goliath_config = Some(GoliathPoolConfig {
            venue: goliath_venue,
            base_asset: weth,
            quote_asset: usdc,
        });

        for (pool, venue, virtual_addr) in [
            (kipseli, kipseli_venue, kipseli_virtual),
            (goliath, goliath_venue, goliath_virtual),
        ] {
            let hop = SwapHop::new(Arc::new(pool), weth, usdc).expect("propAMM hop");
            let path = SwapPath { hops: vec![hop] };
            let split = SplitResult::single(path, U256::from(1_000_000u64), U256::ZERO, 400_000);
            let route = SwapRouteBuilder::new(weth).build(
                split,
                address!("00000000000000000000000000000000000000aa"),
                u64::MAX,
            );

            assert_eq!(route.steps.len(), 1);
            let step = &route.steps[0];
            assert_eq!(step.protocol_id, 22);
            assert_eq!(step.pool, venue);
            assert_ne!(step.pool, virtual_addr);
            assert!(step.extra_data.is_empty());
            assert_eq!(step.token_in, weth);
            assert_eq!(step.token_out, usdc);
        }
    }

    #[test]
    fn new_propamm_steps_use_propamm_router_and_venue() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/pool_index_1.json"
        );
        let index = super::super::pool_index::PoolIndex::load_from_ndjson(
            path,
            super::super::types::AddressNormalizer::new(
                address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"),
                Vec::new(),
            ),
        )
        .expect("load mainnet pool index");
        for protocol in [
            Protocol::BopAmmProp,
            Protocol::JoltProp,
            Protocol::TaurusFiProp,
            Protocol::MetricProp,
        ] {
            let pool = index
                .get_all_pools()
                .find(|p| p.protocol == protocol)
                .unwrap_or_else(|| panic!("no pool for {protocol:?}"))
                .clone();
            let venue = pool.execution_pool_address();
            let virtual_addr = pool.address;
            let token_in = pool.tokens[0].normalized;
            let token_out = pool.tokens[1].normalized;
            let hop = SwapHop::new(pool, token_in, token_out).expect("propAMM hop");
            let path = SwapPath { hops: vec![hop] };
            let split = SplitResult::single(path, U256::from(1_000_000u64), U256::ZERO, 400_000);
            let route = SwapRouteBuilder::new(address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"))
                .build(
                    split,
                    address!("00000000000000000000000000000000000000aa"),
                    u64::MAX,
                );
            let step = &route.steps[0];
            if protocol == Protocol::MetricProp {
                assert_eq!(
                    step.protocol_id, 23,
                    "Metric must use Protocol 23 SimpleRouter"
                );
                assert_eq!(step.extra_data.len(), 32);
                assert_eq!(
                    step.extra_data[31], 1,
                    "token0->token1 helper route must encode zeroForOne=true"
                );
            } else {
                assert_eq!(step.protocol_id, 22, "{protocol:?} must use PropAMMRouter");
                assert!(step.extra_data.is_empty());
            }
            assert_eq!(step.pool, venue, "{protocol:?} step.pool must be its venue");
            if protocol == Protocol::MetricProp {
                assert_eq!(step.pool, virtual_addr, "Metric pool uses its real address");
            } else {
                assert_ne!(step.pool, virtual_addr);
            }
            assert_eq!(step.token_in, token_in);
            assert_eq!(step.token_out, token_out);
        }
    }
}
