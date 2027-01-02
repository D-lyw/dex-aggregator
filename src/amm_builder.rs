//! AMM 构建模块
//!
//! 从 PoolIndex 构建 quoter-rs 的 AMM 实例。

use alloy::primitives::{aliases::I24, aliases::U24, Address, B256, U256};
use quoter::amms::aerodrome_slipstream::AerodromeSlipstreamPool;
use quoter::amms::aerodrome_v2::AerodromeV2Pool;
use quoter::dispatch::amm::AMM;
use quoter::amms::balancer_v2::{BalancerV2Pool, BalancerV2PoolType};
use quoter::amms::balancer_v3::{BalancerV3Pool, BalancerV3PoolType};
use quoter::propamms::bopamm_prop::BopAmmPropPool;
use quoter::amms::curve_legacy::{CurveLegacyPool, CurveLegacyPoolType};
use quoter::amms::curve_ng::{CurveNGPool, CurveNGPoolType};
use quoter::amms::ekubo::{EkuboPool, EkuboPoolKey};
use quoter::amms::erc_4626::ERC4626Vault;
use quoter::propamms::fermi_prop::FermiPropPool;
use quoter::amms::fluid_dex::FluidDexPool;
use quoter::propamms::goliath_prop::GoliathPropPool;
use quoter::propamms::jolt_prop::JoltPropPool;
use quoter::propamms::kipseli_prop::KipseliPropPool;
use quoter::amms::metadex_basic::MetadexBasicPool;
use quoter::amms::metadex_slipstream_v3::MetadexSlipstreamV3Pool;
use quoter::propamms::metric_prop::MetricPropPool;
use quoter::amms::pancake_v3::PancakeV3Pool;
use quoter::amms::rocketpool::{addresses as rocketpool_addresses, RocketPoolConverter};
use quoter::amms::sky::{SkyConverter, SkyConverterType};
use quoter::propamms::stelaxis_prop::StelaxisPropPool;
use quoter::amms::sushi_v2::SushiV2Pool;
use quoter::propamms::taurusfi_prop::TaurusFiPropPool;
use quoter::propamms::tempest_prop::TempestPropPool;
use quoter::amms::uniswap_v2::UniswapV2Pool;
use quoter::amms::uniswap_v3::UniswapV3Pool;
use quoter::amms::uniswap_v4::{IPoolManager, UniswapV4Pool};
use std::str::FromStr;
use tracing::{info, warn};

use super::pool_index::{PoolIndex, PoolInfo};
use super::types::{BalancerPoolType, CurvePoolType, Protocol};

/// 从 PoolIndex 构建 AMM 对象列表
pub fn build_amms_from_pool_index(pool_index: &PoolIndex) -> Vec<AMM> {
    let mut amms: Vec<AMM> = Vec::new();

    // 遍历所有已索引的 token 对应的池子
    let mut seen_addresses = std::collections::HashSet::new();

    for token in pool_index.get_all_tokens() {
        for pool_arc in pool_index.get_pools_for_token(*token) {
            // 避免重复添加
            if seen_addresses.contains(&pool_arc.address) {
                continue;
            }
            seen_addresses.insert(pool_arc.address);

            if let Some(amm) = build_amm_from_pool_info(pool_arc) {
                amms.push(amm);
            }
        }
    }

    log_amm_stats(&amms);
    amms
}

/// 从单个 PoolInfo 构建 AMM
pub fn build_amm_from_pool_info(info: &PoolInfo) -> Option<AMM> {
    let addr = info.address;

    match info.protocol {
        Protocol::UniswapV2 => Some(UniswapV2Pool::new(addr).into()),
        Protocol::SushiswapV2 => Some(SushiV2Pool::new(addr).into()),
        Protocol::V2Style => {
            let mut pool = UniswapV2Pool::new(addr);
            if let Some(fee) = info.fee_tier {
                if fee > 0 {
                    pool.fee = fee as usize;
                }
            }
            Some(pool.into())
        }
        Protocol::UniswapV3 => Some(UniswapV3Pool::new(addr).into()),
        Protocol::SushiswapV3 => Some(UniswapV3Pool::new(addr).into()), // Same as UniswapV3
        Protocol::AerodromeV2 => Some(AerodromeV2Pool::new(addr).into()),
        Protocol::AerodromeSlipstream => Some(AerodromeSlipstreamPool::new(addr).into()),
        Protocol::MetadexBasic => Some(MetadexBasicPool::new(addr).into()),
        Protocol::MetadexSlipstreamV3 => Some(MetadexSlipstreamV3Pool::new(addr).into()),
        Protocol::FermiProp => {
            let Some(cfg) = info.fermi_config.as_ref() else {
                warn!(pool = %addr, "Skipping Fermi pool due to missing config");
                return None;
            };
            let pool = FermiPropPool::new(cfg.router, cfg.base_asset, cfg.quote_asset);
            Some(pool.into())
        }
        Protocol::StelaxisProp => {
            let Some(cfg) = info.stelaxis_config.as_ref() else {
                warn!(pool = %addr, "Skipping Stelaxis pool due to missing config");
                return None;
            };
            let pool = StelaxisPropPool::new(cfg.router, cfg.base_asset, cfg.quote_asset);
            Some(pool.into())
        }
        Protocol::TempestProp => {
            let Some(cfg) = info.tempest_config.as_ref() else {
                warn!(pool = %addr, "Skipping Tempest pool due to missing config");
                return None;
            };
            let pool = TempestPropPool::new(cfg.venue, cfg.base_asset, cfg.quote_asset);
            Some(pool.into())
        }
        Protocol::KipseliProp => {
            let Some(cfg) = info.kipseli_config.as_ref() else {
                warn!(pool = %addr, "Skipping Kipseli pool due to missing config");
                return None;
            };
            let pool = KipseliPropPool::new(cfg.venue, cfg.base_asset, cfg.quote_asset);
            Some(pool.into())
        }
        Protocol::GoliathProp => {
            let Some(cfg) = info.goliath_config.as_ref() else {
                warn!(pool = %addr, "Skipping Goliath pool due to missing config");
                return None;
            };
            let pool =
                GoliathPropPool::new_with_base_quote(cfg.venue, cfg.base_asset, cfg.quote_asset);
            Some(pool.into())
        }
        Protocol::BopAmmProp => {
            let Some(cfg) = info.bopamm_config.as_ref() else {
                warn!(pool = %addr, "Skipping BopAmm pool due to missing config");
                return None;
            };
            let (Some(a), Some(b)) = (
                info.tokens.first().map(|t| t.normalized),
                info.tokens.get(1).map(|t| t.normalized),
            ) else {
                warn!(pool = %addr, "Skipping BopAmm pool due to fewer than 2 tokens");
                return None;
            };
            Some(BopAmmPropPool::new(cfg.venue, a, b).into())
        }
        Protocol::JoltProp => {
            let Some(cfg) = info.jolt_config.as_ref() else {
                warn!(pool = %addr, "Skipping Jolt pool due to missing config");
                return None;
            };
            let (Some(a), Some(b)) = (
                info.tokens.first().map(|t| t.normalized),
                info.tokens.get(1).map(|t| t.normalized),
            ) else {
                warn!(pool = %addr, "Skipping Jolt pool due to fewer than 2 tokens");
                return None;
            };
            Some(JoltPropPool::new(cfg.venue, a, b).into())
        }
        Protocol::TaurusFiProp => {
            let Some(cfg) = info.taurusfi_config.as_ref() else {
                warn!(pool = %addr, "Skipping TaurusFi pool due to missing config");
                return None;
            };
            let (Some(a), Some(b)) = (
                info.tokens.first().map(|t| t.normalized),
                info.tokens.get(1).map(|t| t.normalized),
            ) else {
                warn!(pool = %addr, "Skipping TaurusFi pool due to fewer than 2 tokens");
                return None;
            };
            Some(TaurusFiPropPool::new(cfg.venue, a, b).into())
        }
        Protocol::MetricProp => Some(MetricPropPool::new(info.address).into()),
        Protocol::PancakeV3 => Some(PancakeV3Pool::new(addr).into()),
        Protocol::UniswapV4 => {
            if info.tokens.len() < 2 {
                warn!("Skipping V4 pool {} due to insufficient tokens", addr);
                return None;
            }

            let tick_spacing = info.tick_spacing.unwrap_or(60);
            let fee = info.fee_tier.unwrap_or(3000);
            let hooks = info.hooks.unwrap_or(Address::ZERO);

            let key = IPoolManager::PoolKey {
                currency0: info.tokens[0].address,
                currency1: info.tokens[1].address,
                fee: U24::from(fee),
                tickSpacing: I24::try_from(tick_spacing).unwrap_or(I24::try_from(60).unwrap()),
                hooks,
            };

            // Get V4 PoolManager address from factory
            let pool_manager = info.factory?;
            Some(UniswapV4Pool::new(pool_manager, key).into())
        }
        Protocol::BalancerV2 => {
            let pool_id_arr = info.pool_id?;
            let vault = info.vault_address?;
            let pool_id = B256::from(pool_id_arr);

            let pool_type = match info.balancer_pool_type {
                Some(BalancerPoolType::Stable) | Some(BalancerPoolType::MetaStable) => {
                    BalancerV2PoolType::Stable
                }
                Some(BalancerPoolType::ComposableStable) => BalancerV2PoolType::ComposableStable,
                _ => BalancerV2PoolType::Weighted,
            };
            Some(BalancerV2Pool::new(addr, vault, pool_id, pool_type).into())
        }
        Protocol::BalancerV3 => {
            let vault = info.vault_address?;

            let pool_type = match info.balancer_pool_type {
                Some(BalancerPoolType::Stable) => BalancerV3PoolType::Stable,
                _ => BalancerV3PoolType::Weighted,
            };
            Some(BalancerV3Pool::new(addr, vault, pool_type).into())
        }
        Protocol::Curve => {
            // 根据 curve_pool_type 区分 NG 和 Legacy 类型
            match info.curve_pool_type {
                // NG 类型 (带 NG 后缀)
                Some(CurvePoolType::StableSwapNG) => {
                    Some(CurveNGPool::new(addr, CurveNGPoolType::StableSwap).into())
                }
                Some(CurvePoolType::TwoCryptoNG) | Some(CurvePoolType::CryptoSwapNG) => {
                    Some(CurveNGPool::new(addr, CurveNGPoolType::TwoCrypto).into())
                }
                Some(CurvePoolType::TriCryptoNG) => {
                    Some(CurveNGPool::new(addr, CurveNGPoolType::TriCrypto).into())
                }
                // Legacy 类型 (不带 NG 后缀)
                Some(CurvePoolType::StableSwap) | Some(CurvePoolType::LegacyStableMeta) => {
                    Some(CurveLegacyPool::new(addr, CurveLegacyPoolType::StableSwap).into())
                }
                Some(CurvePoolType::CryptoSwap)
                | Some(CurvePoolType::TriCrypto)
                | Some(CurvePoolType::LegacyCryptoMeta) => {
                    let mut pool = CurveLegacyPool::new(addr, CurveLegacyPoolType::CryptoSwap);
                    // CryptoSwap meta pool 从 ndjson factory_address 字段读 zap 地址
                    pool.zap_address = info.factory_address;
                    Some(pool.into())
                }
                // 默认使用 NG StableSwap
                _ => Some(CurveNGPool::new(addr, CurveNGPoolType::StableSwap).into()),
            }
        }
        Protocol::FluidDex => {
            // FluidDex 需要 resolver 地址，存储在 factory 字段
            let resolver = info.factory.unwrap_or(Address::ZERO);
            Some(FluidDexPool::new(addr, resolver).into())
        }
        Protocol::Ekubo => {
            // Ekubo 需要 pool_subtype 中的 config (hex string)
            if info.tokens.len() < 2 {
                warn!("Skipping Ekubo pool {} due to insufficient tokens", addr);
                return None;
            }

            if let Some(config_hex) = &info.pool_subtype {
                // Config 是 raw bytes32/U256 hex string
                // Trim whitespace to handle potential dirty data from NDJSON
                if let Ok(config) = U256::from_str(config_hex.trim()) {
                    let key = EkuboPoolKey::from_raw(
                        info.tokens[0].address,
                        info.tokens[1].address,
                        config,
                    );
                    Some(EkuboPool::new(addr, key).into())
                } else {
                    warn!(
                        "Skipping Ekubo pool {} due to invalid config hex: {}",
                        addr, config_hex
                    );
                    None
                }
            } else {
                warn!(
                    "Skipping Ekubo pool {} due to missing pool_subtype (config)",
                    addr
                );
                None
            }
        }
        Protocol::ERC4626 => {
            let mut vault = ERC4626Vault::new(addr);
            // In extract script, we set token0 = asset, token1 = vault
            if let Some(asset_token_info) = info.tokens.first() {
                vault.asset_token = asset_token_info.address;
            }
            Some(vault.into())
        }
        Protocol::Sky => {
            // SKY converters are manually registered
            // 从 pool_subtype 解析 converter_type
            let converter_type = match info.pool_subtype.as_deref() {
                Some("DaiUsds") => SkyConverterType::DaiUsds,
                Some("LitePsm") => SkyConverterType::LitePsm,
                Some("LitePsmWrapper") => SkyConverterType::LitePsmWrapper,
                _ => {
                    warn!(
                        "Skipping Sky pool {} due to unknown pool_subtype: {:?}",
                        addr, info.pool_subtype
                    );
                    return None;
                }
            };
            Some(SkyConverter::new(addr, converter_type).into())
        }
        Protocol::RocketPool => {
            if info.tokens.len() < 2 {
                warn!(
                    "Skipping RocketPool converter {} due to insufficient tokens",
                    addr
                );
                return None;
            }

            let reth = info.tokens[0].address;
            Some(
                RocketPoolConverter::new(addr, reth, rocketpool_addresses::ROCKET_NETWORK_BALANCES)
                    .into(),
            )
        }
    }
}

/// 打印 AMM 统计信息
fn log_amm_stats(amms: &[AMM]) {
    let v2_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::UniswapV2Pool(_)))
        .count();
    let sushi_v2_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::SushiV2Pool(_)))
        .count();
    let v3_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::UniswapV3Pool(_)))
        .count();
    let pancake_v3_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::PancakeV3Pool(_)))
        .count();
    let v4_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::UniswapV4Pool(_)))
        .count();
    let bal_v2_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::BalancerV2Pool(_)))
        .count();
    let bal_v3_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::BalancerV3Pool(_)))
        .count();
    let erc4626_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::ERC4626Vault(_)))
        .count();
    let curve_ng_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::CurveNGPool(_)))
        .count();
    let curve_legacy_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::CurveLegacyPool(_)))
        .count();
    let fluid_dex_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::FluidDexPool(_)))
        .count();
    let ekubo_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::EkuboPool(_)))
        .count();
    let sky_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::SkyConverter(_)))
        .count();
    let rocketpool_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::RocketPoolConverter(_)))
        .count();
    let metadex_basic_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::MetadexBasicPool(_)))
        .count();
    let metadex_slipstream_v3_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::MetadexSlipstreamV3Pool(_)))
        .count();
    let fermi_prop_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::FermiPropPool(_)))
        .count();
    let stelaxis_prop_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::StelaxisPropPool(_)))
        .count();
    let tempest_prop_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::TempestPropPool(_)))
        .count();
    let kipseli_prop_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::KipseliPropPool(_)))
        .count();
    let goliath_prop_cnt = amms
        .iter()
        .filter(|a| matches!(a, AMM::GoliathPropPool(_)))
        .count();

    info!(
        v2 = v2_cnt,
        sushi_v2 = sushi_v2_cnt,
        v3 = v3_cnt,
        pancake_v3 = pancake_v3_cnt,
        v4 = v4_cnt,
        bal_v2 = bal_v2_cnt,
        bal_v3 = bal_v3_cnt,
        curve_ng = curve_ng_cnt,
        curve_legacy = curve_legacy_cnt,
        fluid_dex = fluid_dex_cnt,
        ekubo = ekubo_cnt,
        erc4626 = erc4626_cnt,
        sky = sky_cnt,
        rocketpool = rocketpool_cnt,
        metadex_basic = metadex_basic_cnt,
        metadex_slipstream_v3 = metadex_slipstream_v3_cnt,
        fermi_prop = fermi_prop_cnt,
        stelaxis_prop = stelaxis_prop_cnt,
        tempest_prop = tempest_prop_cnt,
        kipseli_prop = kipseli_prop_cnt,
        goliath_prop = goliath_prop_cnt,
        total = amms.len(),
        "AMMs built from PoolIndex"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::AddressNormalizer;
    use alloy::primitives::address;

    fn pool_info(address: Address, protocol: Protocol, fee_tier: Option<u32>) -> PoolInfo {
        let token0 = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
        let token1 = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
        PoolInfo {
            address,
            protocol,
            tokens: vec![
                super::super::pool_index::TokenInfo {
                    address: token0,
                    normalized: token0,
                    index: 0,
                },
                super::super::pool_index::TokenInfo {
                    address: token1,
                    normalized: token1,
                    index: 1,
                },
            ],
            fee_tier,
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
            kipseli_config: None,
            goliath_config: None,
            bopamm_config: None,
            jolt_config: None,
            taurusfi_config: None,
        }
    }

    #[test]
    fn builds_new_ethereum_protocol_amms() {
        let v2 = build_amm_from_pool_info(&pool_info(
            address!("17c1ae82d99379240059940093762c5e4539aba5"),
            Protocol::V2Style,
            Some(250),
        ))
        .expect("v2 style pool");
        match v2 {
            AMM::UniswapV2Pool(pool) => assert_eq!(pool.fee, 250),
            other => panic!("unexpected AMM variant: {other:?}"),
        }

        let basic = build_amm_from_pool_info(&pool_info(
            address!("0eae71e147add28db8533d957817ff4e0857261a"),
            Protocol::MetadexBasic,
            Some(10),
        ))
        .expect("metadex basic pool");
        assert!(matches!(basic, AMM::MetadexBasicPool(_)));

        let slipstream = build_amm_from_pool_info(&pool_info(
            address!("2d90ebffc87bbe29e4d78e7627adfe9d0f3d7978"),
            Protocol::MetadexSlipstreamV3,
            Some(10),
        ))
        .expect("metadex slipstream pool");
        assert!(matches!(slipstream, AMM::MetadexSlipstreamV3Pool(_)));
    }

    #[test]
    fn builds_fermi_prop_amm_from_config() {
        let virtual_addr = address!("ebdec197da91e9316fe0e52df29adb95804b78f2");
        let router = address!("f6d5b2fefec7b420d9990b95790adfd3d4c4f977");
        let oracle = address!("10e1a2b624e14ac59426199e520320313a98b0be");
        let vault = address!("585d44727129b9c69791b10238ca605932938b4f");
        let base_asset = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
        let quote_asset = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");

        let mut info = pool_info(virtual_addr, Protocol::FermiProp, Some(0));
        info.fermi_config = Some(super::super::pool_index::FermiPoolConfig {
            oracle: Some(oracle),
            router,
            vault: Some(vault),
            base_asset,
            quote_asset,
        });

        let amm = build_amm_from_pool_info(&info).expect("fermi prop pool");
        match amm {
            AMM::FermiPropPool(pool) => {
                assert_eq!(pool.router_address, router);
                assert_eq!(pool.token_a, base_asset);
                assert_eq!(pool.token_b, quote_asset);
            }
            other => panic!("unexpected AMM variant: {other:?}"),
        }
    }

    #[test]
    fn builds_stelaxis_prop_amm_from_config() {
        let virtual_addr = address!("d665e0e479ad3238b6d13d44451e5efa323acb46");
        let venue = address!("77047af6cd8f7f84d96a020a2833d24916b75fde");
        let oracle = address!("07f04d0346a8b8584d4c35d88b4af42de34d8e71");
        let treasury = address!("b5378cf59f35e6e8bf5679ec6c22d1c5ff912433");
        let base_asset = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
        let quote_asset = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");

        let mut info = pool_info(virtual_addr, Protocol::StelaxisProp, Some(0));
        info.stelaxis_config = Some(super::super::pool_index::StelaxisPoolConfig {
            oracle,
            router: venue,
            treasury: Some(treasury),
            base_asset,
            quote_asset,
        });

        let amm = build_amm_from_pool_info(&info).expect("stelaxis prop pool");
        match amm {
            AMM::StelaxisPropPool(pool) => {
                assert_eq!(pool.venue, venue);
                assert_eq!(pool.token0, base_asset);
                assert_eq!(pool.token1, quote_asset);
                assert_eq!(pool.virtual_address, virtual_addr);
            }
            other => panic!("unexpected AMM variant: {other:?}"),
        }
    }

    #[test]
    fn loads_all_stelaxis_pools_from_mainnet_pool_index() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/pool_index_1.json"
        );
        let index = PoolIndex::load_from_ndjson(
            path,
            AddressNormalizer::new(
                address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"),
                Vec::new(),
            ),
        )
        .expect("load mainnet pool index");

        let stelaxis_pools: Vec<_> = index
            .get_all_pools()
            .filter(|p| p.protocol == Protocol::StelaxisProp)
            .collect();
        assert_eq!(stelaxis_pools.len(), 5, "expected 5 Stelaxis pools");
        let venue = stelaxis_pools[0].execution_pool_address();
        for pool in &stelaxis_pools {
            assert_eq!(pool.execution_pool_address(), venue);
            assert_eq!(
                index.resolve_pool_address_for_execution(
                    pool.tokens[0].address,
                    pool.tokens[1].address,
                    venue,
                ),
                Some(pool.address),
                "shared venue must resolve back to the right Stelaxis virtual pool"
            );
        }

        let amms = build_amms_from_pool_index(&index);
        let built: Vec<_> = amms
            .iter()
            .filter_map(|amm| match amm {
                AMM::StelaxisPropPool(pool) => Some(pool.virtual_address),
                _ => None,
            })
            .collect();
        assert_eq!(built.len(), 5, "expected 5 Stelaxis AMMs");
        for pool in stelaxis_pools {
            assert!(
                built.contains(&pool.address),
                "Stelaxis AMM virtual address {} not indexed",
                pool.address
            );
        }
    }

    #[test]
    fn builds_tempest_prop_amm_from_config() {
        let virtual_addr = address!("b4913b3ce3c32e2c5686cc627cda9b603172c07f");
        let venue = address!("00000003f1ec2379e79f58e12ec6c4f51ee92149");
        let oracle = address!("da7afeed021eafc1c1af9c362de477dad0396b81");
        let vault = address!("c9d748e601d9984a43da0b80e5b91dc28d31d9fb");
        let base_asset = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
        let quote_asset = address!("dac17f958d2ee523a2206206994597c13d831ec7");

        let mut info = pool_info(virtual_addr, Protocol::TempestProp, Some(0));
        info.tempest_config = Some(super::super::pool_index::TempestPoolConfig {
            venue,
            oracle,
            vault: Some(vault),
            base_asset,
            quote_asset,
            lane_token0_to_token1: None,
            lane_token1_to_token0: None,
        });

        let amm = build_amm_from_pool_info(&info).expect("tempest prop pool");
        match amm {
            AMM::TempestPropPool(pool) => {
                assert_eq!(pool.venue, venue);
                assert_eq!(pool.oracle, oracle);
                assert_eq!(pool.vault, vault);
                assert_eq!(pool.token0, base_asset);
                assert_eq!(pool.token1, quote_asset);
                assert_eq!(pool.virtual_address, virtual_addr);
            }
            other => panic!("unexpected AMM variant: {other:?}"),
        }
    }

    #[test]
    fn loads_all_tempest_pools_from_mainnet_pool_index() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/pool_index_1.json"
        );
        let index = PoolIndex::load_from_ndjson(
            path,
            AddressNormalizer::new(
                address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"),
                Vec::new(),
            ),
        )
        .expect("load mainnet pool index");

        let tempest_pools: Vec<_> = index
            .get_all_pools()
            .filter(|p| p.protocol == Protocol::TempestProp)
            .collect();
        assert_eq!(tempest_pools.len(), 11, "expected 11 Tempest pools");
        let venue = tempest_pools[0].execution_pool_address();
        for pool in &tempest_pools {
            assert_eq!(pool.execution_pool_address(), venue);
            assert_eq!(
                index.resolve_pool_address_for_execution(
                    pool.tokens[0].address,
                    pool.tokens[1].address,
                    venue,
                ),
                Some(pool.address),
                "shared venue must resolve back to the right Tempest virtual pool"
            );
        }

        let amms = build_amms_from_pool_index(&index);
        let built: Vec<_> = amms
            .iter()
            .filter_map(|amm| match amm {
                AMM::TempestPropPool(pool) => Some(pool.virtual_address),
                _ => None,
            })
            .collect();
        assert_eq!(built.len(), 11, "expected 11 Tempest AMMs");
        for pool in tempest_pools {
            assert!(
                built.contains(&pool.address),
                "Tempest AMM virtual address {} not indexed",
                pool.address
            );
        }
    }

    #[test]
    fn builds_kipseli_and_goliath_prop_amms_from_config() {
        let kipseli_virtual = address!("b586718d0b5717378638d6edaef8b40b71b3184b");
        let kipseli_venue = address!("71e790dd841c8a9061487cb3e78c288e75ce0b3d");
        let goliath_virtual = address!("a6c0e4db4a18669cc4f0de48ad5baa8eae809cbb");
        let goliath_venue = address!("4367985a63063fc970b009c6e599e9225181f551");
        let weth = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
        let usdc = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");

        let mut kipseli_info = pool_info(kipseli_virtual, Protocol::KipseliProp, Some(0));
        kipseli_info.kipseli_config = Some(super::super::pool_index::KipseliPoolConfig {
            venue: kipseli_venue,
            base_asset: weth,
            quote_asset: usdc,
        });
        match build_amm_from_pool_info(&kipseli_info).expect("kipseli property pool") {
            AMM::KipseliPropPool(pool) => {
                assert_eq!(pool.venue, kipseli_venue);
                assert_eq!(pool.token0, usdc);
                assert_eq!(pool.token1, weth);
                assert_eq!(pool.virtual_address, kipseli_virtual);
            }
            other => panic!("unexpected AMM variant: {other:?}"),
        }

        let mut goliath_info = pool_info(goliath_virtual, Protocol::GoliathProp, Some(0));
        goliath_info.goliath_config = Some(super::super::pool_index::GoliathPoolConfig {
            venue: goliath_venue,
            base_asset: weth,
            quote_asset: usdc,
        });
        match build_amm_from_pool_info(&goliath_info).expect("goliath property pool") {
            AMM::GoliathPropPool(pool) => {
                assert_eq!(pool.goliath_address, goliath_venue);
                assert_eq!(pool.base_token, weth);
                assert_eq!(pool.quote_token, usdc);
                assert_eq!(pool.virtual_address, goliath_virtual);
            }
            other => panic!("unexpected AMM variant: {other:?}"),
        }
    }

    #[test]
    fn loads_all_kipseli_and_goliath_pools_from_mainnet_pool_index() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/pool_index_1.json"
        );
        let index = PoolIndex::load_from_ndjson(
            path,
            AddressNormalizer::new(
                address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"),
                Vec::new(),
            ),
        )
        .expect("load mainnet pool index");

        for protocol in [Protocol::KipseliProp, Protocol::GoliathProp] {
            let pools: Vec<_> = index
                .get_all_pools()
                .filter(|p| p.protocol == protocol)
                .collect();
            assert_eq!(pools.len(), 4, "unexpected pool count for {protocol:?}");
            let venue = pools[0].execution_pool_address();
            for pool in &pools {
                assert_eq!(pool.execution_pool_address(), venue);
                assert_eq!(
                    index.resolve_pool_address_for_execution(
                        pool.tokens[0].address,
                        pool.tokens[1].address,
                        venue,
                    ),
                    Some(pool.address),
                    "shared venue must resolve back to the right {protocol:?} virtual pool"
                );
            }
        }

        let amms = build_amms_from_pool_index(&index);
        assert_eq!(
            amms.iter()
                .filter(|amm| matches!(amm, AMM::KipseliPropPool(_)))
                .count(),
            4
        );
        assert_eq!(
            amms.iter()
                .filter(|amm| matches!(amm, AMM::GoliathPropPool(_)))
                .count(),
            4
        );
    }

    #[test]
    fn loads_all_new_propamm_pools_from_mainnet_pool_index() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/pool_index_1.json"
        );
        let index = PoolIndex::load_from_ndjson(
            path,
            AddressNormalizer::new(
                address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2"),
                Vec::new(),
            ),
        )
        .expect("load mainnet pool index");

        let expectations = [
            (Protocol::BopAmmProp, 5usize),
            (Protocol::JoltProp, 18),
            (Protocol::TaurusFiProp, 4),
        ];
        for (protocol, expected) in expectations {
            let pools: Vec<_> = index
                .get_all_pools()
                .filter(|p| p.protocol == protocol)
                .collect();
            assert_eq!(
                pools.len(),
                expected,
                "unexpected pool count for {protocol:?}"
            );
            let venue = pools[0].execution_pool_address();
            for pool in &pools {
                assert_eq!(pool.execution_pool_address(), venue);
                assert_eq!(
                    index.resolve_pool_address_for_execution(
                        pool.tokens[0].address,
                        pool.tokens[1].address,
                        venue,
                    ),
                    Some(pool.address),
                    "shared venue must resolve back to the right {protocol:?} virtual pool"
                );
            }
        }

        let amms = build_amms_from_pool_index(&index);
        assert_eq!(
            amms.iter()
                .filter(|amm| matches!(amm, AMM::BopAmmPropPool(_)))
                .count(),
            5
        );
        assert_eq!(
            amms.iter()
                .filter(|amm| matches!(amm, AMM::JoltPropPool(_)))
                .count(),
            18
        );
        assert_eq!(
            amms.iter()
                .filter(|amm| matches!(amm, AMM::TaurusFiPropPool(_)))
                .count(),
            4
        );
    }
}
