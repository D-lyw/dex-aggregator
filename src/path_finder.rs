//! 直接路径查找模块
//!
//! 查找 token_in → token_out 的所有可用路径（最多 2 跳）。

use super::pool_index::{PoolIndex, PoolInfo};
use super::types::*;
use alloy::primitives::{Address, U256};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{info, warn};

/// Maximum number of pools to consider for direct paths (sorted by liquidity)
const MAX_DIRECT_POOLS: usize = 128;

/// Maximum number of pools to consider for each leg of a bridge path
/// Limits combinatorial explosion: 6 * 6 = 36 paths per bridge token
const MAX_BRIDGE_LEG_POOLS: usize = 10;
/// Hard cap for hop count to avoid combinatorial path explosion
const MAX_PATH_HOPS: usize = 6;

/// 一条可执行的 Swap 路径
#[derive(Clone, Debug, Default)]
pub struct SwapPath {
    /// 路径中的各跳
    pub hops: Vec<SwapHop>,
}

impl SwapPath {
    /// 获取输入 token
    pub fn input_token(&self) -> Option<Address> {
        self.hops.first().map(|h| h.token_in)
    }

    /// 获取输出 token
    pub fn output_token(&self) -> Option<Address> {
        self.hops.last().map(|h| h.token_out)
    }

    /// 获取跳数
    pub fn hop_count(&self) -> usize {
        self.hops.len()
    }

    /// 路径是否为空
    pub fn is_empty(&self) -> bool {
        self.hops.is_empty()
    }

    /// 估算路径的 Gas 消耗
    pub fn estimate_gas(&self) -> u64 {
        self.hops
            .iter()
            .map(|h| h.pool.protocol.estimate_gas())
            .sum()
    }

    /// 基于输入金额规模的动态 Gas 估算（方案 A）
    pub fn estimate_gas_with_amount(
        &self,
        amount_in: U256,
        token_in_decimals: u8,
        token_in_price_usd: f64,
    ) -> u64 {
        let amount_usd = amount_to_usd(amount_in, token_in_decimals, token_in_price_usd);
        self.hops
            .iter()
            .map(|h| h.pool.protocol.estimate_gas_with_amount_usd(amount_usd))
            .sum()
    }
}

/// Swap 路径中的一跳
#[derive(Clone, Debug)]
pub struct SwapHop {
    /// 池子信息
    pub pool: Arc<PoolInfo>,
    /// 输入 token（标准化后）
    pub token_in: Address,
    /// 输出 token（标准化后）
    pub token_out: Address,
    /// 是否为 zero_for_one（token0 → token1）
    pub zero_for_one: bool,
    /// 输入 token 在池子中的原始地址
    pub token_in_original: Address,
    /// 输出 token 在池子中的原始地址
    pub token_out_original: Address,
}

impl SwapHop {
    /// 从池子和 token 创建 SwapHop
    pub fn new(pool: Arc<PoolInfo>, token_in: Address, token_out: Address) -> Option<Self> {
        // 查找原始地址（先提取所需值，避免借用冲突）
        let in_info = pool
            .tokens
            .iter()
            .find(|t| t.address == token_in || t.normalized == token_in)?;
        let out_info = pool
            .tokens
            .iter()
            .find(|t| t.address == token_out || t.normalized == token_out)?;
        let token_in_normalized = in_info.normalized;
        let token_out_normalized = out_info.normalized;

        // Use token index ordering (token0 -> token1) to determine zero_for_one.
        // This is protocol-agnostic and avoids address-ordering pitfalls for pools
        // that require semantic token order (e.g. SKY LitePsmWrapper USDS -> USDC).
        let zero_for_one = in_info.index < out_info.index;
        let token_in_original = in_info.address;
        let token_out_original = out_info.address;

        Some(Self {
            pool,
            token_in: token_in_normalized,
            token_out: token_out_normalized,
            zero_for_one,
            token_in_original,
            token_out_original,
        })
    }
}

/// 直接路径查找器
pub struct DirectPoolFinder {
    /// 池子索引
    pool_index: Arc<PoolIndex>,
    /// 常用桥接 token（用于 2 跳路径）
    bridge_tokens: Vec<Address>,
    /// ERC4626: asset -> vaults
    erc4626_asset_to_vaults: HashMap<Address, Vec<Address>>,
    /// ERC4626: vault -> asset
    erc4626_vault_to_asset: HashMap<Address, Address>,
}

impl DirectPoolFinder {
    /// 创建新的 DirectPoolFinder
    pub fn new(pool_index: Arc<PoolIndex>, _weth: Address, bridge_tokens: Vec<Address>) -> Self {
        let mut erc4626_asset_to_vaults: HashMap<Address, Vec<Address>> = HashMap::new();
        let mut erc4626_vault_to_asset = HashMap::new();

        // Build ERC4626 bridge index from pool index (generated as asset<->vault pools)
        for pool in pool_index.get_all_pools() {
            if pool.protocol != Protocol::ERC4626 || pool.tokens.len() < 2 {
                continue;
            }
            let asset = pool.tokens[0].normalized;
            let vault = pool.tokens[1].normalized;
            erc4626_asset_to_vaults
                .entry(asset)
                .or_default()
                .push(vault);
            erc4626_vault_to_asset.insert(vault, asset);
        }

        let asset_count = erc4626_asset_to_vaults.len();
        let vault_count: usize = erc4626_asset_to_vaults.values().map(|v| v.len()).sum();
        info!(
            "ERC4626 vault coverage: assets={}, vaults={}",
            asset_count, vault_count
        );
        for (asset, vaults) in erc4626_asset_to_vaults.iter() {
            if vaults.len() > 1 {
                warn!(
                    "ERC4626 asset has multiple vaults: asset={}, vaults={:?}",
                    asset, vaults
                );
            }
        }

        Self {
            pool_index,
            bridge_tokens,
            erc4626_asset_to_vaults,
            erc4626_vault_to_asset,
        }
    }

    /// Set bridge tokens
    pub fn with_bridge_tokens(mut self, tokens: Vec<Address>) -> Self {
        self.bridge_tokens = tokens;
        self
    }

    /// Find all direct paths (1 hop + 2 hops) without arbitrary liquidity filtering
    pub fn find_all_paths(&self, token_in: Address, token_out: Address) -> Vec<SwapPath> {
        let mut paths = Vec::new();

        // 1. Find direct pools (1 hop)
        paths.extend(self.find_direct_paths(token_in, token_out));

        // 2. Find bridge paths (2 hops)
        paths.extend(self.find_bridge_paths(token_in, token_out));

        paths
    }

    /// Find direct pool paths (1 hop)
    pub fn find_direct_paths(&self, token_in: Address, token_out: Address) -> Vec<SwapPath> {
        self.find_leg_paths(token_in, token_out, MAX_DIRECT_POOLS)
            .into_iter()
            .map(|hops| SwapPath { hops })
            .collect()
    }

    /// Find bridge paths (2 hops)
    /// Generates combinations of (token_in -> bridge) and (bridge -> token_out) pools.
    /// Does NOT filter by liquidity_usd to ensure we don't miss opportunities.
    pub fn find_bridge_paths(&self, token_in: Address, token_out: Address) -> Vec<SwapPath> {
        let token_in_normalized = self.pool_index.normalize_address(token_in);
        let token_out_normalized = self.pool_index.normalize_address(token_out);

        let mut paths = Vec::new();

        for bridge in &self.bridge_tokens {
            let bridge = self.pool_index.normalize_address(*bridge);

            // Skip if bridge is token_in or token_out
            if bridge == token_in_normalized || bridge == token_out_normalized {
                continue;
            }

            // Find pools for token_in -> bridge
            let first_leg = self.find_leg_paths(token_in, bridge, MAX_BRIDGE_LEG_POOLS);
            if first_leg.is_empty() {
                continue;
            }

            // Find pools for bridge -> token_out
            let second_leg = self.find_leg_paths(bridge, token_out, MAX_BRIDGE_LEG_POOLS);
            if second_leg.is_empty() {
                continue;
            }

            // Combinatorial generation: try ALL pool combinations
            for hops1 in first_leg.iter().take(MAX_BRIDGE_LEG_POOLS) {
                for hops2 in second_leg.iter().take(MAX_BRIDGE_LEG_POOLS) {
                    let mut hops = Vec::with_capacity(hops1.len() + hops2.len());
                    hops.extend_from_slice(hops1);
                    hops.extend_from_slice(hops2);
                    if hops.len() <= MAX_PATH_HOPS {
                        paths.push(SwapPath { hops });
                    }
                }
            }
        }

        paths
    }

    /// Find bridge-to-bridge paths (3 hops)
    /// Strict constraint: TokenA -> Bridge1 -> Bridge2 -> TokenB
    /// Both Bridge1 and Bridge2 MUST be in the bridge_tokens list.
    pub fn find_3hop_paths(&self, token_in: Address, token_out: Address) -> Vec<SwapPath> {
        let token_in_normalized = self.pool_index.normalize_address(token_in);
        let token_out_normalized = self.pool_index.normalize_address(token_out);

        let mut paths = Vec::new();

        // Iterate over all permutations of 2 bridge tokens
        for bridge1 in &self.bridge_tokens {
            let bridge1_norm = self.pool_index.normalize_address(*bridge1);
            if bridge1_norm == token_in_normalized || bridge1_norm == token_out_normalized {
                continue;
            }

            for bridge2 in &self.bridge_tokens {
                let bridge2_norm = self.pool_index.normalize_address(*bridge2);
                if bridge2_norm == token_in_normalized || bridge2_norm == token_out_normalized {
                    continue;
                }
                if bridge1_norm == bridge2_norm {
                    continue;
                }

                // 1. Find pools for TokenIn -> Bridge1
                let leg1 = self.find_leg_paths(token_in, bridge1_norm, MAX_BRIDGE_LEG_POOLS);
                if leg1.is_empty() {
                    continue;
                }

                // 2. Find pools for Bridge1 -> Bridge2
                let leg2 = self.find_leg_paths(bridge1_norm, bridge2_norm, MAX_BRIDGE_LEG_POOLS);
                if leg2.is_empty() {
                    continue;
                }

                // 3. Find pools for Bridge2 -> TokenOut
                let leg3 = self.find_leg_paths(bridge2_norm, token_out, MAX_BRIDGE_LEG_POOLS);
                if leg3.is_empty() {
                    continue;
                }

                // Combinatorial generation: try ALL pool combinations (limit per leg)
                for hops1 in leg1.iter().take(MAX_BRIDGE_LEG_POOLS) {
                    for hops2 in leg2.iter().take(MAX_BRIDGE_LEG_POOLS) {
                        for hops3 in leg3.iter().take(MAX_BRIDGE_LEG_POOLS) {
                            let mut hops =
                                Vec::with_capacity(hops1.len() + hops2.len() + hops3.len());
                            hops.extend_from_slice(hops1);
                            hops.extend_from_slice(hops2);
                            hops.extend_from_slice(hops3);
                            if hops.len() <= MAX_PATH_HOPS {
                                paths.push(SwapPath { hops });
                            }
                        }
                    }
                }
            }
        }

        paths
    }

    /// Find all executable leg candidates between src -> dst.
    /// Returns expanded hop sequences (may include ERC4626 wrap/unwrap hops).
    fn find_leg_paths(
        &self,
        src: Address,
        dst: Address,
        pool_take_limit: usize,
    ) -> Vec<Vec<SwapHop>> {
        let src_norm = self.pool_index.normalize_address(src);
        let dst_norm = self.pool_index.normalize_address(dst);

        if src_norm == dst_norm {
            return Vec::new();
        }

        let mut result: Vec<Vec<SwapHop>> = Vec::new();

        // A) Direct pool: src -> dst
        let direct = self.pool_index.get_pools_for_pair(src_norm, dst_norm);
        for pool in direct.iter().take(pool_take_limit) {
            if let Some(hop) = SwapHop::new(pool.clone(), src_norm, dst_norm) {
                result.push(vec![hop]);
            }
        }

        let src_vaults = self
            .erc4626_asset_to_vaults
            .get(&src_norm)
            .cloned()
            .unwrap_or_default();
        let dst_vaults = self
            .erc4626_asset_to_vaults
            .get(&dst_norm)
            .cloned()
            .unwrap_or_default();

        // B) src(asset) -> src(vault) -> dst
        for src_vault_addr in src_vaults.iter().copied() {
            if let Some(deposit_hop) = self.make_erc4626_hop(src_norm, src_vault_addr) {
                let pools = self.pool_index.get_pools_for_pair(src_vault_addr, dst_norm);
                for pool in pools.iter().take(pool_take_limit) {
                    if let Some(core_hop) = SwapHop::new(pool.clone(), src_vault_addr, dst_norm) {
                        result.push(vec![deposit_hop.clone(), core_hop]);
                    }
                }
            }
        }

        // C) src -> dst(vault) -> dst(asset)
        for dst_vault_addr in dst_vaults.iter().copied() {
            if let Some(redeem_hop) = self.make_erc4626_hop(dst_vault_addr, dst_norm) {
                let pools = self.pool_index.get_pools_for_pair(src_norm, dst_vault_addr);
                for pool in pools.iter().take(pool_take_limit) {
                    if let Some(core_hop) = SwapHop::new(pool.clone(), src_norm, dst_vault_addr) {
                        result.push(vec![core_hop, redeem_hop.clone()]);
                    }
                }
            }
        }

        // D) src(asset) -> src(vault) -> dst(vault) -> dst(asset)
        for src_vault_addr in src_vaults.iter().copied() {
            for dst_vault_addr in dst_vaults.iter().copied() {
                if src_vault_addr == dst_vault_addr {
                    continue;
                }
                if let (Some(deposit_hop), Some(redeem_hop)) = (
                    self.make_erc4626_hop(src_norm, src_vault_addr),
                    self.make_erc4626_hop(dst_vault_addr, dst_norm),
                ) {
                    let pools = self
                        .pool_index
                        .get_pools_for_pair(src_vault_addr, dst_vault_addr);
                    for pool in pools.iter().take(pool_take_limit) {
                        if let Some(core_hop) =
                            SwapHop::new(pool.clone(), src_vault_addr, dst_vault_addr)
                        {
                            result.push(vec![deposit_hop.clone(), core_hop, redeem_hop.clone()]);
                        }
                    }
                }
            }
        }

        self.dedup_hop_sequences(result)
    }

    fn make_erc4626_hop(&self, token_in: Address, token_out: Address) -> Option<SwapHop> {
        let token_in_norm = self.pool_index.normalize_address(token_in);
        let token_out_norm = self.pool_index.normalize_address(token_out);

        // ERC4626 step always targets the vault address as pool address
        let vault = if self
            .erc4626_asset_to_vaults
            .get(&token_in_norm)
            .map(|vaults| vaults.iter().any(|v| *v == token_out_norm))
            .unwrap_or(false)
        {
            token_out_norm
        } else if self
            .erc4626_vault_to_asset
            .get(&token_in_norm)
            .copied()
            .filter(|a| *a == token_out_norm)
            .is_some()
        {
            token_in_norm
        } else {
            return None;
        };

        let pool = self.pool_index.get_pool_by_address(vault)?;
        if pool.protocol != Protocol::ERC4626 {
            return None;
        }
        SwapHop::new(pool, token_in_norm, token_out_norm)
    }

    fn dedup_hop_sequences(&self, sequences: Vec<Vec<SwapHop>>) -> Vec<Vec<SwapHop>> {
        use std::collections::HashSet;

        let mut seen: HashSet<Vec<(Address, Address, Address)>> = HashSet::new();
        let mut out = Vec::new();
        for hops in sequences {
            let key: Vec<(Address, Address, Address)> = hops
                .iter()
                .map(|h| (h.pool.address, h.token_in_original, h.token_out_original))
                .collect();
            if seen.insert(key) {
                out.push(hops);
            }
        }
        out
    }

    /// Get reference to pool index
    pub fn pool_index(&self) -> &PoolIndex {
        &self.pool_index
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool_index::TokenInfo;
    use crate::types::AddressNormalizer;
    use alloy::primitives::address;
    use std::fs;
    use tempfile::NamedTempFile;

    const WETH: Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    const USDC: Address = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
    const USDS: Address = address!("dc035d45d973e3ec169d2276ddab16f1e407384f");
    const LITE_PSM_WRAPPER: Address = address!("a188eec8f81263234da3622a406892f3d630f98c");
    const RETH: Address = address!("ae78736cd615f374d3085123a210448e74fc6393");
    const ROCKET_DEPOSIT_POOL: Address = address!("ce15294273cfb9d9b628f4d61636623decdf4fdc");

    #[test]
    fn test_swap_hop_uses_token_index_for_zero_for_one() {
        let pool = Arc::new(PoolInfo {
            address: LITE_PSM_WRAPPER,
            protocol: Protocol::Sky,
            tokens: vec![
                TokenInfo {
                    address: USDS,
                    normalized: USDS,
                    index: 0,
                },
                TokenInfo {
                    address: USDC,
                    normalized: USDC,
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
            pool_subtype: Some("LitePsmWrapper".to_string()),
            fermi_config: None,
            stelaxis_config: None,
            tempest_config: None,
            kipseli_config: None,
            goliath_config: None,
            bopamm_config: None,
            jolt_config: None,
            taurusfi_config: None,
        });

        let hop = SwapHop::new(pool, USDS, USDC).expect("hop should be created");
        assert!(
            hop.zero_for_one,
            "USDS(token0) -> USDC(token1) should be zero_for_one"
        );
    }

    #[test]
    fn test_direct_finder_discovers_sky_wrapper_path() {
        let tmp = NamedTempFile::new().expect("create temp file");
        let ndjson = r#"{"pool_type":"standard","dex_type":"sky","address":"0xA188EEC8F81263234dA3622A406892F3D630f98c","token0":"0xdC035D45d973E3EC169d2276DDab16f1e407384F","token1":"0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48","config":"LitePsmWrapper"}"#;
        fs::write(tmp.path(), format!("{ndjson}\n")).expect("write ndjson");

        let pool_index = Arc::new(
            PoolIndex::load_from_ndjson(
                tmp.path().to_str().expect("path"),
                AddressNormalizer::new(WETH, Vec::new()),
            )
            .expect("load pool index"),
        );
        let finder = DirectPoolFinder::new(pool_index, WETH, vec![WETH]);

        let paths = finder.find_direct_paths(USDS, USDC);
        assert!(!paths.is_empty(), "expected direct path for USDS -> USDC");

        let has_expected = paths.iter().any(|p| {
            p.hops.iter().any(|h| {
                h.pool.protocol == Protocol::Sky
                    && h.pool.address == LITE_PSM_WRAPPER
                    && h.zero_for_one
            })
        });
        assert!(
            has_expected,
            "expected SKY LitePsmWrapper path with correct direction"
        );
    }

    #[test]
    fn test_direct_finder_discovers_rocketpool_path() {
        let tmp = NamedTempFile::new().expect("create temp file");
        let ndjson = r#"{"pool_type":"standard","dex_type":"rocketpool","address":"0xce15294273cfb9d9b628f4d61636623decdf4fdc","token0":"0xae78736cd615f374d3085123a210448e74fc6393","token1":"0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}"#;
        fs::write(tmp.path(), format!("{ndjson}\n")).expect("write ndjson");

        let pool_index = Arc::new(
            PoolIndex::load_from_ndjson(
                tmp.path().to_str().expect("path"),
                AddressNormalizer::new(WETH, Vec::new()),
            )
            .expect("load pool index"),
        );
        let finder = DirectPoolFinder::new(pool_index, WETH, vec![WETH]);

        let paths = finder.find_direct_paths(RETH, WETH);
        assert!(!paths.is_empty(), "expected direct path for rETH -> WETH");

        let has_expected = paths.iter().any(|p| {
            p.hops.iter().any(|h| {
                h.pool.protocol == Protocol::RocketPool
                    && h.pool.address == ROCKET_DEPOSIT_POOL
                    && h.token_in_original == RETH
                    && h.token_out_original == NATIVE_ETH_EEEE
                    && h.zero_for_one
            })
        });
        assert!(
            has_expected,
            "expected RocketPool direct path with rETH -> native ETH direction"
        );
    }
}
