//! AMM 构建模块
//!
//! 从 PoolIndex 构建 amms-rs 的 AMM 实例。

use alloy::primitives::{aliases::I24, aliases::U24, Address, B256, U256};
use amms::amms::aerodrome_slipstream::AerodromeSlipstreamPool;
use amms::amms::aerodrome_v2::AerodromeV2Pool;
use amms::amms::amm::AMM;
use amms::amms::balancer_v2::{BalancerV2Pool, BalancerV2PoolType};
use amms::amms::balancer_v3::{BalancerV3Pool, BalancerV3PoolType};
use amms::amms::curve_legacy::{CurveLegacyPool, CurveLegacyPoolType};
use amms::amms::curve_ng::{CurveNGPool, CurveNGPoolType};
use amms::amms::ekubo::{EkuboPool, EkuboPoolKey};
use amms::amms::erc_4626::ERC4626Vault;
use amms::amms::fluid_dex::FluidDexPool;
use amms::amms::pancake_v3::PancakeV3Pool;
use amms::amms::rocketpool::{addresses as rocketpool_addresses, RocketPoolConverter};
use amms::amms::sky::{SkyConverter, SkyConverterType};
use amms::amms::sushi_v2::SushiV2Pool;
use amms::amms::uniswap_v2::UniswapV2Pool;
use amms::amms::uniswap_v3::UniswapV3Pool;
use amms::amms::uniswap_v4::{IPoolManager, UniswapV4Pool};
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
        Protocol::V2Style => Some(UniswapV2Pool::new(addr).into()),
        Protocol::UniswapV3 => Some(UniswapV3Pool::new(addr).into()),
        Protocol::SushiswapV3 => Some(UniswapV3Pool::new(addr).into()), // Same as UniswapV3
        Protocol::AerodromeV2 => Some(AerodromeV2Pool::new(addr).into()),
        Protocol::AerodromeSlipstream => Some(AerodromeSlipstreamPool::new(addr).into()),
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
        total = amms.len(),
        "AMMs built from PoolIndex"
    );
}
