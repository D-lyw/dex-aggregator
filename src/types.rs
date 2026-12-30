//! 共享类型定义

use alloy::primitives::{Address, U256};
use serde::{Deserialize, Serialize};
use std::hash::{Hash, Hasher};

/// DEX 聚合器错误类型
#[derive(Debug, thiserror::Error)]
pub enum RouteError {
    #[error("insufficient output: {max_output} < {expected} (token_in={token_in}, token_out={token_out}, amount_in={amount_in})")]
    InsufficientOutput {
        max_output: U256,
        expected: U256,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    },
    #[error("no route found for {token_in} -> {token_out}")]
    NoRouteFound {
        token_in: Address,
        token_out: Address,
    },
}

/// 降级重试计算结果
#[derive(Debug, Clone, Copy)]
pub struct DowngradeResult {
    /// 实际降级比例 (例如 0.85 表示最终只用原规模的 85%)
    pub ratio: f64,
    /// 降级后的新输入资产金额
    pub new_input_amount: U256,
    /// 降级后的新目标输出金额
    pub new_target_output_amount: U256,
}

impl RouteError {
    /// 针对流动性不足情况，基于路由器实际最大产出 (max_output) 为锚点计算降级金额
    ///
    /// `discount_factor`: 降级折扣系数，一般填 0.90 / 0.75 / 0.60
    ///
    /// 核心逻辑：
    ///   new_target_output_amount       = max_output × discount_factor  （基于实际产出打折）
    ///   new_input_amount          = input_amount × discount_factor
    ///
    /// 之前的 bug：input_amount 额外乘了 (max_output / expected) 系数，
    /// 而 expected 包含 0.3% 安全边际，导致 input_amount 被过度缩减，
    /// 下一轮路由又会叠加一层 0.3% 安全边际，使得降级永远差 ~0.3% 而反复失败。
    pub fn calculate_downgrade(&self, discount_factor: f64) -> Option<DowngradeResult> {
        if let RouteError::InsufficientOutput {
            max_output,
            expected,
            amount_in,
            ..
        } = self
        {
            if *max_output > U256::ZERO {
                let expected_f64 = expected.to_string().parse::<f64>().unwrap_or(1.0);
                let max_output_f64 = max_output.to_string().parse::<f64>().unwrap_or(0.0);
                let amount_in_f64 = amount_in.to_string().parse::<f64>().unwrap_or(0.0);

                if expected_f64 > 0.0 && max_output_f64 > 0.0 && amount_in_f64 > 0.0 {
                    // 以路由器实际能输出的 max_output 为锚点
                    let new_target_output_amount_f64 = max_output_f64 * discount_factor;
                    // 输入规模等比例缩减（直接用 discount_factor，不额外乘 max_output/expected）
                    let new_input_amount_f64 = amount_in_f64 * discount_factor;
                    // 整体降级比例（用于调用方按需等比例缩放自身的规模指标）
                    let overall_ratio = new_target_output_amount_f64 / expected_f64;

                    if let (Ok(new_col), Ok(new_target_output_amount)) = (
                        U256::from_str_radix(&format!("{:.0}", new_input_amount_f64), 10),
                        U256::from_str_radix(&format!("{:.0}", new_target_output_amount_f64), 10),
                    ) {
                        return Some(DowngradeResult {
                            ratio: overall_ratio,
                            new_input_amount: new_col,
                            new_target_output_amount: new_target_output_amount,
                        });
                    }
                }
            }
        }
        None
    }
}

/// WETH 地址（以太坊主网）
pub const WETH_ADDRESS: Address = Address::new([
    0xc0, 0x2a, 0xaa, 0x39, 0xb2, 0x23, 0xfe, 0x8d, 0x0a, 0x0e, 0x5c, 0x4f, 0x27, 0xea, 0xd9, 0x08,
    0x3c, 0x75, 0x6c, 0xc2,
]);

/// 原生 ETH 地址（零地址）
pub const NATIVE_ETH_ZERO: Address = Address::ZERO;

/// 原生 ETH 地址（0xEeee...）
pub const NATIVE_ETH_EEEE: Address = Address::new([
    0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee, 0xee,
    0xee, 0xee, 0xee, 0xee,
]);

/// 地址归一化配置
#[derive(Clone, Debug)]
pub struct AddressNormalizer {
    wrapped_native: Address,
    native_aliases: Vec<Address>,
}

impl Default for AddressNormalizer {
    fn default() -> Self {
        Self {
            wrapped_native: WETH_ADDRESS,
            native_aliases: vec![NATIVE_ETH_ZERO, NATIVE_ETH_EEEE],
        }
    }
}

impl AddressNormalizer {
    pub fn new(wrapped_native: Address, mut native_aliases: Vec<Address>) -> Self {
        // Always support canonical native aliases
        if !native_aliases.contains(&NATIVE_ETH_ZERO) {
            native_aliases.push(NATIVE_ETH_ZERO);
        }
        if !native_aliases.contains(&NATIVE_ETH_EEEE) {
            native_aliases.push(NATIVE_ETH_EEEE);
        }
        Self {
            wrapped_native,
            native_aliases,
        }
    }

    pub fn normalize(&self, addr: Address) -> Address {
        if self.native_aliases.iter().any(|a| *a == addr) {
            self.wrapped_native
        } else {
            addr
        }
    }
}

/// 将原生 ETH 地址标准化为 WETH
#[inline]
pub fn normalize_eth_address(addr: Address) -> Address {
    AddressNormalizer::default().normalize(addr)
}

/// 交易对的唯一标识（排序后的 token 地址对）
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TokenPair {
    /// 较小的地址在前
    pub token0: Address,
    /// 较大的地址在后
    pub token1: Address,
}

impl TokenPair {
    /// 创建新的 TokenPair，自动排序
    pub fn new(token_a: Address, token_b: Address) -> Self {
        if token_a < token_b {
            Self {
                token0: token_a,
                token1: token_b,
            }
        } else {
            Self {
                token0: token_b,
                token1: token_a,
            }
        }
    }

    /// 使用标准化后的地址创建（ETH → WETH）
    pub fn new_normalized(token_a: Address, token_b: Address) -> Self {
        Self::new(
            normalize_eth_address(token_a),
            normalize_eth_address(token_b),
        )
    }

    pub fn new_with_normalizer(
        token_a: Address,
        token_b: Address,
        normalizer: &AddressNormalizer,
    ) -> Self {
        Self::new(normalizer.normalize(token_a), normalizer.normalize(token_b))
    }

    /// 检查是否包含指定 token
    pub fn contains(&self, token: Address) -> bool {
        self.token0 == token || self.token1 == token
    }

    /// 获取另一个 token
    pub fn other(&self, token: Address) -> Option<Address> {
        if self.token0 == token {
            Some(self.token1)
        } else if self.token1 == token {
            Some(self.token0)
        } else {
            None
        }
    }
}

impl Hash for TokenPair {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.token0.hash(state);
        self.token1.hash(state);
    }
}

/// 协议类型
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    UniswapV2,
    UniswapV3,
    UniswapV4,
    SushiswapV2,
    SushiswapV3,
    PancakeV3,
    Ekubo,
    FluidDex,
    BalancerV2,
    BalancerV3,
    Curve,
    ERC4626,
    AerodromeV2,
    AerodromeSlipstream,
    MetadexBasic,
    MetadexSlipstreamV3,
    FermiProp,
    StelaxisProp,
    TempestProp,
    KipseliProp,
    GoliathProp,
    BopAmmProp,
    JoltProp,
    TaurusFiProp,
    MetricProp,
    Sky,
    RocketPool,
    V2Style,
}

impl Protocol {
    /// 从 dex_type 字符串解析
    pub fn from_dex_type(dex_type: &str) -> Option<Self> {
        match dex_type {
            "uniswap_v2" => Some(Self::UniswapV2),
            "pancake_v2" | "ring_v2" => Some(Self::V2Style),
            "potatoswap_v2" | "lfg_swap_v2" | "dfsfun_v2" => Some(Self::V2Style),
            "uniswap_v3" => Some(Self::UniswapV3),
            "lista_v3" => Some(Self::UniswapV3),
            "potatoswap_v3" | "dfsfun_v3" => Some(Self::UniswapV3),
            "uniswap_v4" => Some(Self::UniswapV4),
            "sushiswap_v2" => Some(Self::SushiswapV2),
            "sushiswap_v3" => Some(Self::SushiswapV3),
            "pancake_v3" => Some(Self::PancakeV3),
            "ekubo" => Some(Self::Ekubo),
            "fluid_dex" => Some(Self::FluidDex),
            "erc4626" => Some(Self::ERC4626),
            "aerodrome_v2" => Some(Self::AerodromeV2),
            "aerodrome_slipstream" => Some(Self::AerodromeSlipstream),
            "metadex_basic" | "MetadexBasic" => Some(Self::MetadexBasic),
            "metadex_slipstream_v3" | "MetadexSlipstreamV3" => Some(Self::MetadexSlipstreamV3),
            "fermi_prop" | "FermiProp" => Some(Self::FermiProp),
            "stelaxis_prop" | "StelaxisProp" => Some(Self::StelaxisProp),
            "tempest_prop" | "TempestProp" => Some(Self::TempestProp),
            "kipseli_prop" | "KipseliProp" => Some(Self::KipseliProp),
            "goliath_prop" | "GoliathProp" => Some(Self::GoliathProp),
            "bop_amm_prop" | "bopamm_prop" | "BopAmmProp" => Some(Self::BopAmmProp),
            "jolt_prop" | "JoltProp" => Some(Self::JoltProp),
            "taurusfi_prop" | "TaurusFiProp" => Some(Self::TaurusFiProp),
            "metric_prop" | "MetricProp" => Some(Self::MetricProp),
            "sky" => Some(Self::Sky),
            "rocketpool" => Some(Self::RocketPool),
            "v2_style" => Some(Self::V2Style),
            _ => None,
        }
    }

    /// 获取协议的预估 Gas 消耗
    pub fn estimate_gas(&self) -> u64 {
        match self {
            Self::UniswapV2 => 150_000,
            Self::UniswapV3 => 250_000,
            Self::SushiswapV3 => 250_000,
            Self::PancakeV3 => 250_000,
            Self::UniswapV4 => 250_000,
            Self::SushiswapV2 => 150_000,
            Self::V2Style => 150_000,
            Self::Curve => 300_000, // Average/Base for Curve Stable
            Self::BalancerV2 => 250_000,
            Self::BalancerV3 => 300_000,
            Self::FluidDex => 250_000,
            Self::Ekubo => 300_000,
            Self::ERC4626 => 220_000,
            Self::AerodromeV2 => 250_000,
            Self::AerodromeSlipstream => 250_000,
            Self::MetadexBasic => 150_000,
            Self::MetadexSlipstreamV3 => 250_000,
            Self::FermiProp => 150_000,
            // 2026-12-26 fork measurements (stateOverride-aligned, $1k notional):
            // Stelaxis USDC->USDT ~185.6k, Tempest 5 single steps avg ~209.6k,
            // Kipseli 3 single-step pairs avg ~510.5k, Goliath 4 pairs avg ~179.4k.
            Self::StelaxisProp => 182_000,
            Self::TempestProp => 206_000,
            Self::KipseliProp => 500_000,
            Self::GoliathProp => 176_000,
            // New PropAMM venues: provisional flat base gas (stateOverride fork
            // calibration pending; they execute through the same PropAMMRouter).
            Self::BopAmmProp => 250_000,
            Self::JoltProp => 250_000,
            Self::TaurusFiProp => 250_000,
            // Measured over 5 real Metric route replays (Protocol 23) on 2026-12-29:
            // avg 250,216 gas (range 210,690..318,614).
            Self::MetricProp => 250_000,
            Self::Sky => 150_000,        // SKY PSM: 固定汇率，低 gas
            Self::RocketPool => 180_000, // RocketPool burn + wrap WETH
        }
    }

    /// 基于金额规模的动态 Gas 估算（方案 A）
    pub fn estimate_gas_with_amount_usd(&self, amount_usd: f64) -> u64 {
        let base = self.estimate_gas() as f64;
        let mult = self.gas_multiplier(amount_usd);
        (base * mult).round() as u64
    }

    fn gas_multiplier(&self, amount_usd: f64) -> f64 {
        if !amount_usd.is_finite() || amount_usd <= 0.0 {
            return 1.0;
        }

        let sqrt_ratio = |amount: f64, base: f64| -> f64 {
            if base <= 0.0 {
                return 0.0;
            }
            (amount / base).max(0.0).sqrt()
        };

        match self {
            // V3 / V4 / PancakeV3 / SushiV3 / AerodromeV2 / AerodromeSlipstream
            Self::UniswapV3
            | Self::SushiswapV3
            | Self::UniswapV4
            | Self::PancakeV3
            | Self::AerodromeV2
            | Self::AerodromeSlipstream
            | Self::MetadexSlipstreamV3 => {
                let base = 1.0 + 0.35 * sqrt_ratio(amount_usd, 100_000.0);
                if amount_usd <= 2_000_000.0 {
                    base.min(6.0)
                } else if amount_usd <= 20_000_000.0 {
                    (base + 2.0).min(9.0)
                } else if amount_usd <= 100_000_000.0 {
                    (base + 4.0).min(12.0)
                } else {
                    (base + 6.0).min(15.0)
                }
            }
            // ERC4626 (base gas保持更高)
            Self::ERC4626 => {
                let mult = 1.0 + 0.5 * sqrt_ratio(amount_usd, 50_000.0);
                mult.min(3.0)
            }
            // Curve / Balancer / Fluid / Ekubo
            Self::Curve | Self::BalancerV2 | Self::BalancerV3 | Self::FluidDex | Self::Ekubo => {
                let mult = 1.0 + 0.25 * sqrt_ratio(amount_usd, 200_000.0);
                mult.min(3.0)
            }
            // PropAMM taker swaps use a fixed lane/state path; measured gas was
            // flat from $1k through $600k notional (10x/100x stress routes).
            // Do not apply the amount-scaled sqrt multiplier to these venues.
            Self::FermiProp
            | Self::StelaxisProp
            | Self::TempestProp
            | Self::KipseliProp
            | Self::GoliathProp
            | Self::BopAmmProp
            | Self::JoltProp
            | Self::TaurusFiProp
            | Self::MetricProp => 1.0,
            // V2 / Sushi V2 / V2Style
            Self::UniswapV2 | Self::SushiswapV2 | Self::V2Style | Self::MetadexBasic => {
                let mult = 1.0 + 0.15 * sqrt_ratio(amount_usd, 200_000.0);
                mult.min(2.2)
            }
            // SKY (固定汇率，无滑点)
            Self::Sky => 1.0,
            Self::RocketPool => 1.0,
        }
    }

    /// 转换为 DexRouter 协议 ID
    pub fn to_protocol_id(&self) -> u8 {
        let id = match self {
            Self::UniswapV2 => 1,
            Self::UniswapV3 => 2,
            Self::SushiswapV2 => 1, // Same interface as UniswapV2
            Self::SushiswapV3 => 2, // Same interface as UniswapV3
            Self::PancakeV3 => 3,   // PancakeV3 has different callback name
            Self::UniswapV4 => 4,
            Self::Curve => 5,
            Self::BalancerV2 => 6,
            Self::BalancerV3 => 7,
            Self::FluidDex => 8,
            Self::Ekubo => 9,
            Self::ERC4626 => 10,
            Self::AerodromeV2 => 11,
            Self::AerodromeSlipstream => 12,
            Self::MetadexSlipstreamV3 => 12,
            Self::MetadexBasic => 20,
            Self::FermiProp => 21,
            // Stelaxis (and other Ethereum propAMMs) execute through the generic
            // LambdaClass PropAMMRouter lane (protocol 22).
            Self::StelaxisProp => 22,
            Self::TempestProp => 22,
            Self::KipseliProp => 22,
            Self::GoliathProp => 22,
            Self::BopAmmProp => 22,
            Self::JoltProp => 22,
            Self::TaurusFiProp => 22,
            // Metric pools are not PropAMMRouter-whitelisted and use a non-standard
            // swap() ABI; execute them via MetricOmmSimpleRouter.exactInputSingle.
            Self::MetricProp => 23,
            Self::Sky => 13,
            Self::V2Style => 16,
            Self::RocketPool => 15,
        };
        // tracing::info!("Protocol {:?} -> ID {}", self, id);
        id
    }

    /// 判断是否为首选协议（Gas消耗低、滑点小、链上执行稳定）
    pub fn is_preferred(&self) -> bool {
        matches!(
            self,
            Self::UniswapV2
                | Self::UniswapV3
                | Self::UniswapV4
                | Self::SushiswapV2
                | Self::SushiswapV3
                | Self::PancakeV3
                | Self::BalancerV2
                | Self::BalancerV3
                | Self::FluidDex
                | Self::AerodromeV2
                | Self::AerodromeSlipstream
                | Self::MetadexBasic
                | Self::MetadexSlipstreamV3
                | Self::FermiProp
                | Self::StelaxisProp
                | Self::TempestProp
                | Self::KipseliProp
                | Self::GoliathProp
                | Self::BopAmmProp
                | Self::JoltProp
                | Self::TaurusFiProp
                | Self::MetricProp
                | Self::Sky
                | Self::RocketPool // 固定汇率，零滑点，优先使用
                | Self::V2Style
        )
    }
}

/// 将输入金额转换为 USD（用于 Gas 动态估算）
pub fn amount_to_usd(amount_in: U256, decimals: u8, price_usd: f64) -> f64 {
    if !price_usd.is_finite() || price_usd <= 0.0 {
        return 0.0;
    }
    let max_u128 = U256::from(u128::MAX);
    let amount_u128 = if amount_in > max_u128 {
        u128::MAX
    } else {
        amount_in.to::<u128>()
    };
    let denom = 10f64.powi(decimals as i32);
    (amount_u128 as f64) / denom * price_usd
}

/// Curve 池子类型
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum CurvePoolType {
    /// StableSwap (原始 Curve 池)
    StableSwap,
    /// StableSwap NG (新一代)
    StableSwapNG,
    /// CryptoSwap (支持非稳定币)
    CryptoSwap,
    /// CryptoSwap NG
    CryptoSwapNG,
    /// TriCrypto
    TriCrypto,
    /// TriCrypto NG
    TriCryptoNG,
    /// TwoCrypto NG
    TwoCryptoNG,
    /// Legacy Stable Meta Pool (exchange_underlying int128)
    LegacyStableMeta,
    /// Legacy Crypto Meta Pool (exchange_underlying uint256 via zap)
    LegacyCryptoMeta,
}

impl CurvePoolType {
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            // Legacy types (不带 NG 后缀)
            "StableSwap" | "LegacyStable" => Some(Self::StableSwap),
            "CryptoSwap" | "LegacyCrypto" => Some(Self::CryptoSwap),
            "TriCrypto" => Some(Self::TriCrypto),
            // Meta types
            "LegacyStableMeta" => Some(Self::LegacyStableMeta),
            "LegacyCryptoMeta" => Some(Self::LegacyCryptoMeta),
            // NG types (新一代)
            "StableSwapNG" => Some(Self::StableSwapNG),
            "CryptoSwapNG" => Some(Self::CryptoSwapNG),
            "TriCryptoNG" => Some(Self::TriCryptoNG),
            "TwoCryptoNG" => Some(Self::TwoCryptoNG),
            _ => None,
        }
    }

    pub fn to_type_id(&self) -> u8 {
        match self {
            Self::StableSwap => 0,                   // LEGACY_STABLE
            Self::CryptoSwap | Self::TriCrypto => 1, // LEGACY_CRYPTO
            Self::StableSwapNG => 2,                 // NG_STABLE
            Self::CryptoSwapNG | Self::TriCryptoNG | Self::TwoCryptoNG => 3, // NG_CRYPTO
            Self::LegacyStableMeta => 4,             // LEGACY_STABLE_META
            Self::LegacyCryptoMeta => 5,             // LEGACY_CRYPTO_META
        }
    }
}

/// Balancer 池子类型
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum BalancerPoolType {
    Weighted,
    Stable,
    ComposableStable,
    MetaStable,
    Linear,
}

impl BalancerPoolType {
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "Weighted" => Some(Self::Weighted),
            "Stable" => Some(Self::Stable),
            "ComposableStable" => Some(Self::ComposableStable),
            "MetaStable" => Some(Self::MetaStable),
            "Linear" => Some(Self::Linear),
            _ => None,
        }
    }
}

/// Swap 步骤（对应 DexRouter.SwapStep）
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwapStep {
    pub protocol_id: u8,
    pub pool: Address,
    pub token_in: Address,
    pub token_out: Address,
    pub amount_in: U256,
    pub extra_data: alloy::primitives::Bytes,
}

/// Swap 路由（对应 DexRouter.SwapRoute）
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwapRoute {
    pub steps: Vec<SwapStep>,
    pub min_amount_out: U256,
    pub recipient: Address,
    pub deadline: u64,
}

impl SwapRoute {
    /// 创建空路由
    pub fn empty(recipient: Address) -> Self {
        Self {
            steps: Vec::new(),
            min_amount_out: U256::ZERO,
            recipient,
            deadline: u64::MAX,
        }
    }

    /// 检查路由是否为空
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn test_token_pair_ordering() {
        let addr_a = Address::from_str("0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48").unwrap();
        let addr_b = Address::from_str("0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2").unwrap();

        let pair1 = TokenPair::new(addr_a, addr_b);
        let pair2 = TokenPair::new(addr_b, addr_a);

        assert_eq!(pair1, pair2);
    }

    #[test]
    fn test_normalize_eth() {
        assert_eq!(normalize_eth_address(NATIVE_ETH_ZERO), WETH_ADDRESS);
        assert_eq!(normalize_eth_address(NATIVE_ETH_EEEE), WETH_ADDRESS);
        assert_eq!(normalize_eth_address(WETH_ADDRESS), WETH_ADDRESS);
    }

    #[test]
    fn test_xlayer_dex_type_aliases() {
        assert_eq!(
            Protocol::from_dex_type("potatoswap_v2"),
            Some(Protocol::V2Style)
        );
        assert_eq!(
            Protocol::from_dex_type("lfg_swap_v2"),
            Some(Protocol::V2Style)
        );
        assert_eq!(
            Protocol::from_dex_type("dfsfun_v2"),
            Some(Protocol::V2Style)
        );
        assert_eq!(
            Protocol::from_dex_type("potatoswap_v3"),
            Some(Protocol::UniswapV3)
        );
        assert_eq!(
            Protocol::from_dex_type("dfsfun_v3"),
            Some(Protocol::UniswapV3)
        );
    }

    #[test]
    fn test_metadex_and_new_ethereum_dex_type_aliases() {
        assert_eq!(
            Protocol::from_dex_type("metadex_basic"),
            Some(Protocol::MetadexBasic)
        );
        assert_eq!(
            Protocol::from_dex_type("MetadexBasic"),
            Some(Protocol::MetadexBasic)
        );
        assert_eq!(
            Protocol::from_dex_type("metadex_slipstream_v3"),
            Some(Protocol::MetadexSlipstreamV3)
        );
        assert_eq!(
            Protocol::from_dex_type("MetadexSlipstreamV3"),
            Some(Protocol::MetadexSlipstreamV3)
        );
        assert_eq!(
            Protocol::from_dex_type("pancake_v2"),
            Some(Protocol::V2Style)
        );
        assert_eq!(Protocol::from_dex_type("ring_v2"), Some(Protocol::V2Style));
        assert_eq!(
            Protocol::from_dex_type("lista_v3"),
            Some(Protocol::UniswapV3)
        );

        assert_eq!(Protocol::MetadexBasic.to_protocol_id(), 20);
        assert_eq!(Protocol::MetadexSlipstreamV3.to_protocol_id(), 12);
        assert_eq!(Protocol::V2Style.to_protocol_id(), 16);
        assert_eq!(Protocol::UniswapV3.to_protocol_id(), 2);
        assert_eq!(
            Protocol::from_dex_type("fermi_prop"),
            Some(Protocol::FermiProp)
        );
        assert_eq!(
            Protocol::from_dex_type("FermiProp"),
            Some(Protocol::FermiProp)
        );
        assert_eq!(Protocol::FermiProp.to_protocol_id(), 21);
        assert!(Protocol::FermiProp.is_preferred());
        assert_eq!(
            Protocol::from_dex_type("bop_amm_prop"),
            Some(Protocol::BopAmmProp)
        );
        assert_eq!(
            Protocol::from_dex_type("bopamm_prop"),
            Some(Protocol::BopAmmProp)
        );
        assert_eq!(
            Protocol::from_dex_type("BopAmmProp"),
            Some(Protocol::BopAmmProp)
        );
        assert_eq!(Protocol::BopAmmProp.to_protocol_id(), 22);
        assert!(Protocol::BopAmmProp.is_preferred());
        assert_eq!(
            Protocol::from_dex_type("jolt_prop"),
            Some(Protocol::JoltProp)
        );
        assert_eq!(Protocol::JoltProp.to_protocol_id(), 22);
        assert!(Protocol::JoltProp.is_preferred());
        assert_eq!(
            Protocol::from_dex_type("taurusfi_prop"),
            Some(Protocol::TaurusFiProp)
        );
        assert_eq!(Protocol::TaurusFiProp.to_protocol_id(), 22);
        assert!(Protocol::TaurusFiProp.is_preferred());
        assert_eq!(
            Protocol::from_dex_type("metric_prop"),
            Some(Protocol::MetricProp)
        );
        assert_eq!(Protocol::MetricProp.to_protocol_id(), 23);
        assert!(Protocol::MetricProp.is_preferred());

        assert_eq!(
            Protocol::from_dex_type("stelaxis_prop"),
            Some(Protocol::StelaxisProp)
        );
        assert_eq!(
            Protocol::from_dex_type("StelaxisProp"),
            Some(Protocol::StelaxisProp)
        );
        assert_eq!(Protocol::StelaxisProp.to_protocol_id(), 22);
        assert!(Protocol::StelaxisProp.is_preferred());

        assert_eq!(
            Protocol::from_dex_type("tempest_prop"),
            Some(Protocol::TempestProp)
        );
        assert_eq!(
            Protocol::from_dex_type("TempestProp"),
            Some(Protocol::TempestProp)
        );
        assert_eq!(Protocol::TempestProp.to_protocol_id(), 22);
        assert!(Protocol::TempestProp.is_preferred());

        assert_eq!(
            Protocol::from_dex_type("kipseli_prop"),
            Some(Protocol::KipseliProp)
        );
        assert_eq!(
            Protocol::from_dex_type("KipseliProp"),
            Some(Protocol::KipseliProp)
        );
        assert_eq!(Protocol::KipseliProp.to_protocol_id(), 22);
        assert!(Protocol::KipseliProp.is_preferred());

        assert_eq!(
            Protocol::from_dex_type("goliath_prop"),
            Some(Protocol::GoliathProp)
        );
        assert_eq!(
            Protocol::from_dex_type("GoliathProp"),
            Some(Protocol::GoliathProp)
        );
        assert_eq!(Protocol::GoliathProp.to_protocol_id(), 22);
        assert!(Protocol::GoliathProp.is_preferred());
    }
}

/// 清算路由结果
#[derive(Clone, Debug)]
pub struct LiquidationResult {
    /// 输入资产 -> 目标输出资产 的路由
    pub input_to_output: super::split_optimizer::SplitResult,
    /// 剩余目标输出资产 -> wrapped native 的路由
    pub profit_to_native: super::split_optimizer::SplitResult,
    /// 最终获得的净 wrapped native 收益 (已扣除 Gas 成本)
    pub total_profit_native: U256,
    /// 预估总 Gas 消耗 (Wei)
    pub total_gas_used: u64,
    /// 净利润 (USD) (wrapped native value - Gas Cost)
    pub net_profit_usd: f64,
}

impl LiquidationResult {
    /// 创建空结果
    pub fn empty() -> Self {
        Self {
            input_to_output: super::split_optimizer::SplitResult::empty(),
            profit_to_native: super::split_optimizer::SplitResult::empty(),
            total_profit_native: U256::ZERO,
            total_gas_used: 0,
            net_profit_usd: 0.0,
        }
    }
}
