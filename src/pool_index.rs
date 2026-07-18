//! 池子索引模块
//!
//! 提供按交易对快速查找池子的能力。

use super::types::AddressNormalizer;
use super::types::*;
use alloy::primitives::{aliases::I24, aliases::U24, keccak256, Address, U256};
use alloy::sol_types::SolValue;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::str::FromStr;
use std::sync::Arc;
use tracing::warn;

/// 池子信息
#[derive(Clone, Debug)]
pub struct PoolInfo {
    /// 池子地址
    pub address: Address,
    /// 协议类型
    pub protocol: Protocol,
    /// 代币列表（保留原始地址）
    pub tokens: Vec<TokenInfo>,
    /// 手续费（基点 * 100，如 3000 = 0.3%）
    pub fee_tier: Option<u32>,
    /// Curve 池子类型
    pub curve_pool_type: Option<CurvePoolType>,
    /// Balancer 池子类型
    pub balancer_pool_type: Option<BalancerPoolType>,
    /// Balancer 协议版本
    pub balancer_version: Option<u8>,
    /// Balancer Vault 地址
    pub vault_address: Option<Address>,
    /// Balancer Pool ID
    pub pool_id: Option<[u8; 32]>,
    /// UniV4 hooks 地址
    pub hooks: Option<Address>,
    /// UniV4 tick spacing
    pub tick_spacing: Option<i32>,
    /// 流动性（USD 估值）
    pub liquidity_usd: Option<f64>,
    /// Factory 地址 (FluidDex resolver 等)
    pub factory: Option<Address>,
    /// Curve/Balancer factory_address（zap 地址等）
    pub factory_address: Option<Address>,
    /// 池子子类型 (Ekubo config 等)
    pub pool_subtype: Option<String>,
}

/// 代币信息
#[derive(Clone, Debug)]
pub struct TokenInfo {
    /// 原始地址（协议要求的格式）
    pub address: Address,
    /// 标准化地址（ETH → WETH）
    pub normalized: Address,
    /// 在池子中的索引
    pub index: u8,
}

impl PoolInfo {
    /// 获取协议优先级（数值越小优先级越高）
    /// 用于在有限的搜索空间中优先选择高质量/高流动性的协议
    pub fn protocol_priority(&self) -> u8 {
        match self.protocol {
            // Tier 1: 集中流动性 / 主流协议 (通常价格最优)
            Protocol::UniswapV3 => 0,
            Protocol::SushiswapV3 => 0, // Same as UniswapV3
            Protocol::UniswapV4 => 1,
            Protocol::AerodromeSlipstream => 1,
            Protocol::AerodromeV2 => 1,
            // Tier 2: 稳定币/特定资产优势协议
            Protocol::Curve => 2,

            // Tier 3: 经典协议 & 加权池
            Protocol::UniswapV2 => 3, // 尽管不如 V3 高效，但流动性覆盖极广
            Protocol::BalancerV2 | Protocol::BalancerV3 => 4,

            // Tier 4: 新一代高效协议 (潜力大，视具体流动性深度而定)
            Protocol::Ekubo => 5,
            Protocol::FluidDex => 6,

            // Tier 5: 其他
            Protocol::PancakeV3 => 7,
            Protocol::SushiswapV2 => 8, // UniV2 Clone
            Protocol::V2Style => 8,     // UniV2 Clone, 动态 fee
            Protocol::ERC4626 => 9,
            Protocol::Sky => 10,       // 固定汇率转换器
            Protocol::RocketPool => 2, // 协议赎回边，零滑点但受容量限制
        }
    }

    /// 获取标准化后的交易对
    pub fn get_pairs(&self) -> Vec<TokenPair> {
        let mut pairs = Vec::new();
        for i in 0..self.tokens.len() {
            for j in (i + 1)..self.tokens.len() {
                pairs.push(TokenPair::new(
                    self.tokens[i].normalized,
                    self.tokens[j].normalized,
                ));
            }
        }
        pairs
    }

    /// 检查是否支持从 token_in 到 token_out 的交易
    pub fn supports_swap(&self, token_in: Address, token_out: Address) -> bool {
        let in_normalized = self
            .tokens
            .iter()
            .find(|t| t.address == token_in || t.normalized == token_in)
            .map(|t| t.normalized)
            .unwrap_or(token_in);
        let out_normalized = self
            .tokens
            .iter()
            .find(|t| t.address == token_out || t.normalized == token_out)
            .map(|t| t.normalized)
            .unwrap_or(token_out);

        let has_in = self.tokens.iter().any(|t| t.normalized == in_normalized);
        let has_out = self.tokens.iter().any(|t| t.normalized == out_normalized);

        has_in && has_out && in_normalized != out_normalized
    }

    /// 获取 token 在池子中的索引
    pub fn get_token_index(&self, token: Address) -> Option<u8> {
        self.tokens
            .iter()
            .find(|t| t.address == token || t.normalized == token)
            .map(|t| t.index)
    }

    /// 判断是否为 zero_for_one（token_in 的索引 < token_out 的索引）
    pub fn is_zero_for_one(&self, token_in: Address, token_out: Address) -> bool {
        let in_idx = self.get_token_index(token_in).unwrap_or(0);
        let out_idx = self.get_token_index(token_out).unwrap_or(1);
        in_idx < out_idx
    }
}

/// 池子索引
pub struct PoolIndex {
    normalizer: AddressNormalizer,
    /// 按交易对索引的池子列表
    pair_to_pools: HashMap<TokenPair, Vec<Arc<PoolInfo>>>,
    /// 所有池子
    all_pools: HashMap<Address, Arc<PoolInfo>>,
    /// 按 token 索引的相关池子
    token_to_pools: HashMap<Address, Vec<Arc<PoolInfo>>>,
}

impl PoolIndex {
    pub fn normalize_address(&self, address: Address) -> Address {
        self.normalizer.normalize(address)
    }

    /// 从 NDJSON 文件加载池子数据
    pub fn load_from_ndjson(path: &str, normalizer: AddressNormalizer) -> Result<Self> {
        let file =
            File::open(path).with_context(|| format!("Failed to open NDJSON file: {}", path))?;
        let reader = BufReader::new(file);

        let mut pair_to_pools: HashMap<TokenPair, Vec<Arc<PoolInfo>>> = HashMap::new();
        let mut all_pools: HashMap<Address, Arc<PoolInfo>> = HashMap::new();
        let mut token_to_pools: HashMap<Address, Vec<Arc<PoolInfo>>> = HashMap::new();

        for (line_num, line_result) in reader.lines().enumerate() {
            let line =
                line_result.with_context(|| format!("Failed to read line {}", line_num + 1))?;

            if line.trim().is_empty() {
                continue;
            }

            let pool_info = parse_pool_json_with_normalizer(&line, &normalizer)
                .with_context(|| format!("Failed to parse pool at line {}", line_num + 1))?;

            let pool_arc = Arc::new(pool_info);

            // 索引到 all_pools
            all_pools.insert(pool_arc.address, pool_arc.clone());

            // 索引到 pair_to_pools
            for pair in pool_arc.get_pairs() {
                pair_to_pools
                    .entry(pair)
                    .or_default()
                    .push(pool_arc.clone());
            }

            // 索引到 token_to_pools
            for token in &pool_arc.tokens {
                token_to_pools
                    .entry(token.normalized)
                    .or_default()
                    .push(pool_arc.clone());
            }
        }

        // 按协议优先级排序
        // 确保在路径查找限制池子数量时（如 Bridge Path 取前 10），优先保留高质量协议
        for pools in pair_to_pools.values_mut() {
            pools.sort_by_key(|p| p.protocol_priority());
        }

        tracing::info!(
            "Loaded {} pools, {} pairs, {} tokens",
            all_pools.len(),
            pair_to_pools.len(),
            token_to_pools.len()
        );

        Ok(Self {
            normalizer,
            pair_to_pools,
            all_pools,
            token_to_pools,
        })
    }

    /// 获取支持指定交易对的所有池子
    pub fn get_pools_for_pair(&self, token_in: Address, token_out: Address) -> &[Arc<PoolInfo>] {
        let pair = TokenPair::new_with_normalizer(token_in, token_out, &self.normalizer);
        self.pair_to_pools
            .get(&pair)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// 获取包含指定 token 的所有池子
    pub fn get_pools_for_token(&self, token: Address) -> &[Arc<PoolInfo>] {
        let normalized = self.normalizer.normalize(token);
        self.token_to_pools
            .get(&normalized)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// 根据地址获取池子信息
    pub fn get_pool_by_address(&self, address: Address) -> Option<Arc<PoolInfo>> {
        self.all_pools.get(&address).cloned()
    }

    /// 获取所有已索引的 token
    pub fn get_all_tokens(&self) -> impl Iterator<Item = &Address> {
        self.token_to_pools.keys()
    }

    /// 获取所有交易对
    pub fn get_all_pairs(&self) -> impl Iterator<Item = &TokenPair> {
        self.pair_to_pools.keys()
    }

    /// 遍历所有池子（只读）
    pub fn get_all_pools(&self) -> impl Iterator<Item = &Arc<PoolInfo>> {
        self.all_pools.values()
    }

    /// 获取池子总数
    pub fn pool_count(&self) -> usize {
        self.all_pools.len()
    }

    /// 获取交易对总数
    pub fn pair_count(&self) -> usize {
        self.pair_to_pools.len()
    }

    /// 基于“已成功初始化并存在于 StateSpace 的池地址集合”裁剪索引。
    ///
    /// 这用于修复 `PoolIndex` 与真实可用 AMM 集合漂移的问题：
    /// - 路径发现层只应看到 state 中真实存在的池子
    /// - 避免无效池子占据 bridge/direct 候选名额
    pub fn filtered_by_addresses(&self, valid_addresses: &HashSet<Address>) -> Self {
        let mut pair_to_pools: HashMap<TokenPair, Vec<Arc<PoolInfo>>> = HashMap::new();
        let mut all_pools: HashMap<Address, Arc<PoolInfo>> = HashMap::new();
        let mut token_to_pools: HashMap<Address, Vec<Arc<PoolInfo>>> = HashMap::new();

        for pool in self.get_all_pools() {
            if !valid_addresses.contains(&pool.address) {
                continue;
            }

            all_pools.insert(pool.address, pool.clone());

            for pair in pool.get_pairs() {
                pair_to_pools.entry(pair).or_default().push(pool.clone());
            }

            for token in &pool.tokens {
                token_to_pools
                    .entry(token.normalized)
                    .or_default()
                    .push(pool.clone());
            }
        }

        for pools in pair_to_pools.values_mut() {
            pools.sort_by_key(|p| p.protocol_priority());
        }

        Self {
            normalizer: self.normalizer.clone(),
            pair_to_pools,
            all_pools,
            token_to_pools,
        }
    }
}

// ================== NDJSON 解析 ==================

#[derive(Deserialize)]
struct RawPoolJson {
    pool_type: String,
    address: String,
    #[serde(default)]
    dex_type: Option<String>,
    #[serde(default)]
    token0: Option<String>,
    #[serde(default)]
    token1: Option<String>,
    #[serde(default)]
    fee_tier: Option<u32>,
    #[serde(default)]
    hooks: Option<String>,
    #[serde(default)]
    tick_spacing: Option<i32>,
    #[serde(default)]
    tokens: Option<Vec<RawTokenJson>>,
    #[serde(default)]
    curve_pool_type: Option<String>,
    #[serde(default)]
    balancer_pool_type: Option<String>,
    #[serde(default)]
    protocol_version: Option<u8>,
    #[serde(default)]
    vault_address: Option<String>,
    #[serde(default)]
    pool_id: Option<String>,
    #[serde(default)]
    total_liquidity_usd: Option<f64>,
    #[serde(default)]
    factory: Option<String>,
    /// curve_pools 表写入的 factory_address（zap 地址等）
    #[serde(default)]
    factory_address: Option<String>,
    #[serde(default)]
    pool_subtype: Option<String>,
    /// Ekubo config (used as pool_subtype if pool_subtype is None)
    #[serde(default)]
    config: Option<String>,
}

#[derive(Deserialize)]
struct RawTokenJson {
    address: String,
    index: u8,
    #[serde(default)]
    #[allow(dead_code)]
    decimals: Option<u8>,
}

#[cfg(test)]
fn parse_pool_json(json_str: &str) -> Result<PoolInfo> {
    parse_pool_json_with_normalizer(json_str, &AddressNormalizer::default())
}

fn parse_pool_json_with_normalizer(
    json_str: &str,
    normalizer: &AddressNormalizer,
) -> Result<PoolInfo> {
    let raw: RawPoolJson = serde_json::from_str(json_str)?;

    // Handle address parsing with support for various formats:
    // 1. Standard 20-byte address (42 chars: "0x" + 40 hex)
    // 2. 32-byte PoolId/Hash (66 chars: "0x" + 64 hex) - used by Ekubo/UniV4
    // 3. Raw PoolKey bytes (variable length) - e.g. Ekubo might provide raw key bytes
    let address_clean = raw.address.trim();
    let (address, full_id_bytes) = if address_clean.len() == 42 && address_clean.starts_with("0x") {
        // Standard 20-byte address
        (Address::from_str(address_clean)?, None)
    } else {
        // Non-standard hex string
        let bytes = hex::decode(address_clean.trim_start_matches("0x"))
            .with_context(|| format!("Failed to decode hex address: {}", address_clean))?;

        if bytes.len() == 20 {
            // 20 bytes raw
            (Address::from_slice(&bytes), None)
        } else if bytes.len() == 32 {
            // 32-byte Hash/ID
            let mut addr_bytes = [0u8; 20];
            addr_bytes.copy_from_slice(&bytes[0..20]);
            let mut id_bytes = [0u8; 32];
            id_bytes.copy_from_slice(&bytes);
            (Address::from(addr_bytes), Some(id_bytes))
        } else {
            // Other length (e.g. 56 bytes for Ekubo raw key?).
            // Treat as raw data that needs to be hashed to get ID.
            let id_hash = keccak256(&bytes);
            let mut addr_bytes = [0u8; 20];
            addr_bytes.copy_from_slice(&id_hash[0..20]);
            (Address::from(addr_bytes), Some(id_hash.into()))
        }
    };

    let (protocol, tokens) = match raw.pool_type.as_str() {
        "standard" => {
            let dex_type = raw.dex_type.as_deref().unwrap_or("unknown");
            let protocol = Protocol::from_dex_type(dex_type).unwrap_or_else(|| {
                warn!(
                    dex_type,
                    address = %address,
                    "Unknown dex_type in pool index; defaulting to UniswapV2"
                );
                Protocol::UniswapV2
            });

            let token0_addr = Address::from_str(raw.token0.as_ref().unwrap().trim())?;
            let token1_addr = Address::from_str(raw.token1.as_ref().unwrap().trim())?;

            let tokens = vec![
                TokenInfo {
                    address: token0_addr,
                    normalized: normalizer.normalize(token0_addr),
                    index: 0,
                },
                TokenInfo {
                    address: token1_addr,
                    normalized: normalizer.normalize(token1_addr),
                    index: 1,
                },
            ];

            (protocol, tokens)
        }
        "balancer" => {
            let version = raw.protocol_version.unwrap_or(2);
            let protocol = if version >= 3 {
                Protocol::BalancerV3
            } else {
                Protocol::BalancerV2
            };

            let tokens: Vec<TokenInfo> = raw
                .tokens
                .unwrap_or_default()
                .into_iter()
                .map(|t| {
                    let addr = Address::from_str(&t.address).unwrap_or_default();
                    TokenInfo {
                        address: addr,
                        normalized: normalizer.normalize(addr),
                        index: t.index,
                    }
                })
                .collect();

            (protocol, tokens)
        }
        "curve" => {
            let tokens: Vec<TokenInfo> = raw
                .tokens
                .unwrap_or_default()
                .into_iter()
                .map(|t| {
                    let addr = Address::from_str(&t.address).unwrap_or_default();
                    TokenInfo {
                        address: addr,
                        normalized: normalizer.normalize(addr),
                        index: t.index,
                    }
                })
                .collect();

            (Protocol::Curve, tokens)
        }
        _ => {
            anyhow::bail!("Unknown pool type: {}", raw.pool_type);
        }
    };

    let hooks = raw
        .hooks
        .as_ref()
        .and_then(|h| Address::from_str(h.trim()).ok())
        .filter(|a| *a != Address::ZERO);

    let vault_address = raw
        .vault_address
        .as_ref()
        .and_then(|v| Address::from_str(v.trim()).ok());

    let pool_id = if let Some(id) = full_id_bytes {
        Some(id)
    } else {
        raw.pool_id.as_ref().and_then(|id| {
            let bytes = hex::decode(id.trim().trim_start_matches("0x")).ok()?;
            if bytes.len() == 32 {
                let mut arr = [0u8; 32];
                arr.copy_from_slice(&bytes);
                Some(arr)
            } else {
                None
            }
        })
    };

    let mut tokens = tokens;

    // Correctly handle Native Token (0xEEE...) for Uniswap V4 and Ekubo
    // These protocols use Address::ZERO for native ETH, but data source might use 0xEEE...
    // We must convert 0xEEE... to Address::ZERO BEFORE sorting and PoolId calculation
    if protocol == Protocol::UniswapV4 || protocol == Protocol::Ekubo {
        let native_marker = Address::new([
            0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee,
            0xee, 0xee, 0xee, 0xee, 0xee, 0xee,
        ]);

        for token in &mut tokens {
            if token.address == native_marker {
                token.address = Address::ZERO;
            }
        }
    }
    // Note: FluidDex uses 0xeeee... for native ETH, so we DO NOT convert it to ZERO.

    // Ensure tokens are sorted for specific protocols that rely on sorted tokens for PoolId/Address generation
    // or internal logic.
    // - Uniswap V4 / Ekubo: PoolId depends on sorted tokens (with Native=ZERO).
    // - FluidDex: Likely requires sorted tokens (with Native=0xeeee...).
    // - Standard pools (V2/V3): Usually token0 < token1.
    // CRITICAL FIX: Curve and Balancer pools use on-chain defined index values.
    // We MUST NOT reorder them since DexRouter needs the exact i, j indices.
    let needs_sorting = !matches!(
        protocol,
        Protocol::Curve
            | Protocol::BalancerV2
            | Protocol::BalancerV3
            | Protocol::ERC4626
            | Protocol::Sky
            | Protocol::RocketPool
    );

    if needs_sorting && tokens.len() >= 2 {
        // Compare using the protocol-specific address format (e.g. ZERO for V4, 0xeeee for Fluid)
        if tokens[0].address > tokens[1].address {
            tracing::debug!(
                "Reordering tokens for {:?} pool {}: {} <-> {}",
                protocol,
                address,
                tokens[0].address,
                tokens[1].address
            );
            tokens.swap(0, 1);
            // Update indices to match new order
            tokens[0].index = 0;
            tokens[1].index = 1;
        }
    }

    // Compute the final address for StateSpace lookup
    // For UniswapV4 and Ekubo, we need to use pool_id[0..20] as virtual address
    // to match amms-rs address() implementation
    let final_address = match protocol {
        Protocol::UniswapV4 => {
            // UniswapV4: pool_id = keccak256(abi.encode(PoolKey))
            // PoolKey = (currency0, currency1, fee, tickSpacing, hooks)
            if tokens.len() >= 2 {
                let currency0 = tokens[0].address;
                let currency1 = tokens[1].address;
                let fee = U24::from(raw.fee_tier.unwrap_or(3000));
                let tick_spacing = I24::try_from(raw.tick_spacing.unwrap_or(60) as i32)
                    .unwrap_or(I24::try_from(60).unwrap());
                let hooks_addr = hooks.unwrap_or(Address::ZERO);

                // ABI encode PoolKey and compute keccak256
                let encoded = (currency0, currency1, fee, tick_spacing, hooks_addr).abi_encode();
                let pool_id_hash = keccak256(&encoded);

                // Use first 20 bytes as virtual address
                let calculated = Address::from_slice(&pool_id_hash.as_slice()[0..20]);

                // Debug: Compare calculated address vs NDJSON address
                if calculated != address {
                    tracing::warn!(
                        "V4 PoolId MISMATCH! NDJSON: {}, Calculated: {}, PoolKey: ({}, {}, {}, {}, {})",
                        address, calculated, currency0, currency1, fee, tick_spacing.as_i32(), hooks_addr
                    );
                }

                calculated
            } else {
                address
            }
        }
        Protocol::Ekubo => {
            // Ekubo: pool_id = keccak256(abi.encode(token0, token1, config))
            if tokens.len() >= 2 {
                let token0 = tokens[0].address;
                let token1 = tokens[1].address;
                // Config is stored in pool_subtype or config field as hex string
                let config_str = raw.pool_subtype.as_ref().or(raw.config.as_ref());
                if let Some(config_hex) = config_str {
                    let config_hex_clean = config_hex.trim();
                    if let Ok(config) = U256::from_str(config_hex_clean) {
                        // ABI encode and compute keccak256
                        let encoded = (token0, token1, config).abi_encode();
                        let pool_id_hash = keccak256(&encoded);

                        // Use first 20 bytes as virtual address
                        let calculated = Address::from_slice(&pool_id_hash.as_slice()[0..20]);

                        // Debug log for Ekubo calculation
                        if calculated != address {
                            tracing::debug!(
                                "Ekubo PoolId update: Original={}, Calculated={}, Config={}",
                                address,
                                calculated,
                                config_hex_clean
                            );
                        }

                        calculated
                    } else {
                        tracing::warn!("Failed to parse Ekubo config: {}", config_hex);
                        address
                    }
                } else {
                    address
                }
            } else {
                address
            }
        }
        // All other protocols use the standard pool contract address
        _ => address,
    };

    Ok(PoolInfo {
        address: final_address,
        protocol,
        tokens,
        fee_tier: raw.fee_tier,
        curve_pool_type: raw
            .curve_pool_type
            .as_deref()
            .and_then(CurvePoolType::from_str),
        balancer_pool_type: raw
            .balancer_pool_type
            .as_deref()
            .and_then(BalancerPoolType::from_str),
        balancer_version: raw.protocol_version,
        vault_address,
        pool_id,
        hooks,
        tick_spacing: raw.tick_spacing,
        liquidity_usd: raw.total_liquidity_usd,
        factory: raw
            .factory
            .as_ref()
            .and_then(|f| Address::from_str(f.trim()).ok()),
        factory_address: raw
            .factory_address
            .as_ref()
            .and_then(|f| Address::from_str(f.trim()).ok()),
        pool_subtype: raw
            .pool_subtype
            .as_ref()
            .map(|s| s.trim().to_string())
            .or_else(|| raw.config.as_ref().map(|s| s.trim().to_string())),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::Arc;

    #[test]
    fn test_parse_standard_pool() {
        let json = r#"{"pool_type": "standard", "address": "0x9b5699d18dff51fc65fb8ad6f70d93287c36349f", "dex_type": "uniswap_v3", "factory": "0x1F98431c8aD98523631AE4a59f267346ea31F984", "token0": "0x2260fac5e5542a773aa44fbcfedf7c193bc2c599", "token1": "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2", "fee_tier": 3000, "created_at_block": 12376729}"#;

        let pool = parse_pool_json(json).unwrap();
        assert_eq!(pool.protocol, Protocol::UniswapV3);
        assert_eq!(pool.tokens.len(), 2);
        assert_eq!(pool.fee_tier, Some(3000));
    }

    #[test]
    fn test_parse_balancer_pool() {
        let json = r#"{"pool_type": "balancer", "address": "0x61d5dc44849c9c87b0856a2a311536205c96c7fd", "pool_id": "0x61d5dc44849c9c87b0856a2a311536205c96c7fd000100000000000000000001", "vault_address": "0xBA12222222228d8Ba445958a75a0704d566BF2C8", "protocol_version": 2, "balancer_pool_type": "Weighted", "tokens": [{"address": "0x2260fac5e5542a773aa44fbcfedf7c193bc2c599", "index": 0, "decimals": 8}, {"address": "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2", "index": 1, "decimals": 18}]}"#;

        let pool = parse_pool_json(json).unwrap();
        assert_eq!(pool.protocol, Protocol::BalancerV2);
        assert_eq!(pool.tokens.len(), 2);
        assert!(pool.pool_id.is_some());
    }

    #[test]
    fn test_parse_curve_pool() {
        let json = r#"{"pool_type": "curve", "address": "0x5dc1BF6f1e983C0b21EfB003c105133736fA0743", "curve_pool_type": "StableSwapNG", "n_coins": 2, "tokens": [{"address": "0x853d955acef822db058eb8505911ed77f175b99e", "index": 0, "decimals": 18}, {"address": "0x4c9edd5852cd905f086c759e8383e09bff1e68b3", "index": 1, "decimals": 18}]}"#;

        let pool = parse_pool_json(json).unwrap();
        assert_eq!(pool.protocol, Protocol::Curve);
        assert_eq!(pool.curve_pool_type, Some(CurvePoolType::StableSwapNG));
        assert_eq!(pool.tokens.len(), 2);
    }

    #[test]
    fn test_native_eth_normalization() {
        let json = r#"{"pool_type": "standard", "address": "0x72331fcb696b0151904c03584b66dc8365bc63f8", "dex_type": "uniswap_v4", "factory": "0x000000000004444c5dc75cb358380d2e3de08a90", "token0": "0x0000000000000000000000000000000000000000", "token1": "0xdac17f958d2ee523a2206206994597c13d831ec7", "fee_tier": 500}"#;

        let pool = parse_pool_json(json).unwrap();

        // 原始地址应保留
        assert_eq!(pool.tokens[0].address, Address::ZERO);
        // 标准化地址应为 WETH
        assert_eq!(pool.tokens[0].normalized, WETH_ADDRESS);
    }

    #[test]
    fn test_ekubo_config_parsing() {
        // Ekubo pool config is stored in 'config' field in JSON, but mapped to 'pool_subtype' in PoolInfo
        let json_line = r#"{"pool_type": "standard", "address": "0xd7fd372b24b0c8e9ba7f2fd643aca23ae2552f919fce2b31b5fc729a62c3d60c", "dex_type": "ekubo", "factory": "0xe0e0e08A6A4b9Dc7bD67BCB7aadE5cF48157d444", "token0": "0x4c9edd5852cd905f086c759e8383e09bff1e68b3", "token1": "0xdac17f958d2ee523a2206206994597c13d831ec7", "fee_tier": null, "created_at_block": 23041875, "hooks": "0x0000000000000000000000000000000000000000", "tick_spacing": 100, "config": "0x0000000000000000000000000000000000000000000346dc5d63886600000064"}"#;

        // Manual decode to verify raw structure
        let raw: RawPoolJson = serde_json::from_str(json_line).unwrap();
        assert!(
            raw.pool_subtype.is_none(),
            "Raw JSON should not have pool_subtype"
        );
        assert!(raw.config.is_some(), "Raw JSON should have config");

        // Verify full parsing logic correctly maps config -> pool_subtype
        let pool = parse_pool_json(json_line).unwrap();
        assert_eq!(pool.protocol, Protocol::Ekubo);
        assert!(
            pool.pool_subtype.is_some(),
            "PoolInfo should have pool_subtype populated from config"
        );
        assert_eq!(pool.pool_subtype.as_deref(), raw.config.as_deref());

        // Verify address calculation matches
        let expected_addr =
            Address::from_str("0xD7fD372B24b0c8E9Ba7f2FD643AcA23ae2552f91").unwrap();
        assert_eq!(pool.address, expected_addr);
    }

    #[test]
    fn test_curve_tricrypto2_index_preserved() {
        // 关键测试：Tricrypto2 (USDT, WBTC, WETH)
        // USDT 的地址 (0xdac...) 大于 WBTC 的地址 (0x226...)
        // 如果开启了强制排序，它们的 index 会被错误地调换。
        // 我们期望解析后保持链上原始的 index：USDT=0, WBTC=1, WETH=2
        let json = r#"{"pool_type": "curve", "address": "0xd51a44d3fae010294c616388b506acda1bfaae46", "curve_pool_type": "LegacyCrypto", "n_coins": 3, "tokens": [{"address": "0xdac17f958d2ee523a2206206994597c13d831ec7", "index": 0}, {"address": "0x2260fac5e5542a773aa44fbcfedf7c193bc2c599", "index": 1}, {"address": "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2", "index": 2}]}"#;

        let pool = parse_pool_json(json).unwrap();
        assert_eq!(pool.protocol, Protocol::Curve);
        assert_eq!(pool.tokens.len(), 3);

        let usdt = pool
            .tokens
            .iter()
            .find(|t| {
                t.address
                    == Address::from_str("0xdac17f958d2ee523a2206206994597c13d831ec7").unwrap()
            })
            .unwrap();
        let wbtc = pool
            .tokens
            .iter()
            .find(|t| {
                t.address
                    == Address::from_str("0x2260fac5e5542a773aa44fbcfedf7c193bc2c599").unwrap()
            })
            .unwrap();

        // 解析后不应该因 USDT>WBTC 而重置 index，必须保留 JSON 中的原始值为 0 和 1
        assert_eq!(usdt.index, 0);
        assert_eq!(wbtc.index, 1);
    }

    #[test]
    fn test_sky_token_order_preserved() {
        // SKY converters require semantic token order from source data:
        // LitePsmWrapper must stay USDS(token0) -> USDC(token1)
        let json = r#"{"pool_type":"standard","dex_type":"sky","address":"0xA188EEC8F81263234dA3622A406892F3D630f98c","token0":"0xdC035D45d973E3EC169d2276DDab16f1e407384F","token1":"0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48","config":"LitePsmWrapper"}"#;

        let pool = parse_pool_json(json).unwrap();
        assert_eq!(pool.protocol, Protocol::Sky);
        assert_eq!(pool.tokens.len(), 2);

        // Must preserve source order (do not sort by address)
        assert_eq!(
            pool.tokens[0].address,
            Address::from_str("0xdC035D45d973E3EC169d2276DDab16f1e407384F").unwrap()
        );
        assert_eq!(
            pool.tokens[1].address,
            Address::from_str("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48").unwrap()
        );
        assert_eq!(pool.tokens[0].index, 0);
        assert_eq!(pool.tokens[1].index, 1);
    }

    #[test]
    fn test_rocketpool_token_order_preserved() {
        let json = r#"{"pool_type":"standard","dex_type":"rocketpool","address":"0xce15294273cfb9d9b628f4d61636623decdf4fdc","token0":"0xae78736cd615f374d3085123a210448e74fc6393","token1":"0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}"#;

        let pool = parse_pool_json(json).unwrap();
        assert_eq!(pool.protocol, Protocol::RocketPool);
        assert_eq!(pool.tokens.len(), 2);
        assert_eq!(
            pool.tokens[0].address,
            Address::from_str("0xae78736cd615f374d3085123a210448e74fc6393").unwrap()
        );
        assert_eq!(
            pool.tokens[0].normalized,
            Address::from_str("0xae78736cd615f374d3085123a210448e74fc6393").unwrap()
        );
        assert_eq!(
            pool.tokens[1].address,
            Address::from_str("0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee").unwrap()
        );
        assert_eq!(pool.tokens[1].normalized, WETH_ADDRESS);
        assert_eq!(pool.tokens[0].index, 0);
        assert_eq!(pool.tokens[1].index, 1);
        assert_eq!(
            pool.address,
            Address::from_str("0xce15294273cfb9d9b628f4d61636623decdf4fdc").unwrap()
        );
    }

    #[test]
    fn test_v4_pool_id_calculation() {
        // Real V4 pool from NDJSON
        let json = r#"{"pool_type": "standard", "address": "0xdce6394339af00981949f5f3baf27e3610c76326", "dex_type": "uniswap_v4", "factory": "0x000000000004444c5dc75cb358380d2e3de08a90", "token0": "0x0000000000000000000000000000000000000000", "token1": "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48", "fee_tier": 3000, "hooks": "0x0000000000000000000000000000000000000000", "tick_spacing": 60}"#;

        let pool = parse_pool_json(json).unwrap();
        assert_eq!(pool.protocol, Protocol::UniswapV4);

        // Check if calculated address matches NDJSON address
        let ndjson_address =
            Address::from_str("0xdce6394339af00981949f5f3baf27e3610c76326").unwrap();

        // This assertion will tell us if PoolId calculation matches NDJSON
        assert_eq!(pool.address, ndjson_address,
            "Calculated PoolId doesn't match NDJSON address! This causes wrong pool state to be read.");
    }

    #[test]
    fn test_filtered_by_addresses_rebuilds_pair_and_token_indexes() {
        let pool_a = Arc::new(parse_pool_json(r#"{"pool_type": "standard", "address": "0x1111111111111111111111111111111111111111", "dex_type": "uniswap_v3", "token0": "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48", "token1": "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2", "fee_tier": 500}"#).unwrap());
        let pool_b = Arc::new(parse_pool_json(r#"{"pool_type": "curve", "address": "0x2222222222222222222222222222222222222222", "curve_pool_type": "StableSwapNG", "tokens": [{"address": "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48", "index": 0}, {"address": "0xdac17f958d2ee523a2206206994597c13d831ec7", "index": 1}]}"#).unwrap());

        let mut pair_to_pools = HashMap::new();
        let mut all_pools = HashMap::new();
        let mut token_to_pools = HashMap::new();

        for pool in [pool_a.clone(), pool_b.clone()] {
            all_pools.insert(pool.address, pool.clone());
            for pair in pool.get_pairs() {
                pair_to_pools
                    .entry(pair)
                    .or_insert_with(Vec::new)
                    .push(pool.clone());
            }
            for token in &pool.tokens {
                token_to_pools
                    .entry(token.normalized)
                    .or_insert_with(Vec::new)
                    .push(pool.clone());
            }
        }

        let index = PoolIndex {
            normalizer: AddressNormalizer::default(),
            pair_to_pools,
            all_pools,
            token_to_pools,
        };

        let mut valid = HashSet::new();
        valid.insert(pool_a.address);
        let filtered = index.filtered_by_addresses(&valid);

        assert_eq!(filtered.pool_count(), 1);
        assert!(filtered.get_pool_by_address(pool_a.address).is_some());
        assert!(filtered.get_pool_by_address(pool_b.address).is_none());
        assert_eq!(
            filtered
                .get_pools_for_pair(pool_a.tokens[0].normalized, pool_a.tokens[1].normalized)
                .len(),
            1
        );
        assert_eq!(
            filtered
                .get_pools_for_pair(pool_b.tokens[0].normalized, pool_b.tokens[1].normalized)
                .len(),
            0
        );
        assert_eq!(
            filtered
                .get_pools_for_token(pool_a.tokens[0].normalized)
                .len(),
            1
        );
        assert_eq!(
            filtered
                .get_pools_for_token(pool_b.tokens[1].normalized)
                .len(),
            0
        );
    }
}
