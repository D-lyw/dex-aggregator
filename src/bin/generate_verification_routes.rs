use alloy::network::Ethereum;
use alloy::primitives::{address, Address, Bytes, U256};
use alloy::providers::{Provider, ProviderBuilder, WsConnect};
use anyhow::{bail, Context, Result};
use clap::Parser;
use dex_aggregator::{
    AmmSyncIntervals, DexAggregator, DexAggregatorConfig, RouteCalculationRequest, RouteCalculator,
    RouteError, RoutePricingContext, RouteRequest, RouteTimingSnapshot, SwapBatchRequest,
    SwapCalculationRequest, SwapCalculator, SwapRequest, SwapRoute, SwapStep,
};
use rust_decimal::Decimal;
use serde::Serialize;
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::field::{Field, Visit};
use tracing::{info, Event, Subscriber};
use tracing_subscriber::layer::{Context as LayerContext, Layer, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;

const USDC: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
const USDT: Address = address!("dAC17F958D2ee523a2206206994597C13D831ec7");
const USDS: Address = address!("dC035D45d973E3EC169d2276DDab16f1e407384F");
const WBTC: Address = address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
const DAI: Address = address!("6B175474E89094C44Da98b954EedeAC495271d0F");
const AAVE: Address = address!("7Fc66500c84A76Ad7e9c93437bFc5Ac33E2DDaE9");
const LINK: Address = address!("514910771AF9Ca656af840dff83E8264EcF986CA");
const CBBTC: Address = address!("cbB7C0000aB88B473b1f5aFd9ef808440eed33Bf");
const WSTETH: Address = address!("7f39C581F595B53c5cb19bD0b3f8dA6c935E2Ca0");
const OSETH: Address = address!("f1C9acDc66974dFB6dEcB12aA385b9cD01190E38");
const WAETHWETH: Address = address!("0bFc9d54fc184518a81162F8fB99c2EAcA081202");
const S_DAI: Address = address!("83F20F44975D03b1b09e64809B757c47f942BeEA");
const USDE: Address = address!("4c9EDD5852cd905f086C759E8383e09bff1E68B3");
const SUSDE: Address = address!("9D39A5DE30E57443BfF2A8307A4256c8797A3497");
const EZETH: Address = address!("bf5495Efe5DB9ce00f80364C8B423567e58d2110");
const RSETH: Address = address!("A1290d69c65A6Fe4DF752f95823fae25cB99e5A7");
const RETH: Address = address!("ae78736Cd615f374D3085123A210448E74Fc6393");
const EUSDE: Address = address!("90d2af7d622ca3141efa4d8f1f24d86e5974cc8f");
const USDTB: Address = address!("c139190f447e929f090edeb554d95abb8b18ac1c");
const GHO: Address = address!("40d16fc0246ad3160ccc09b8d0d3a2cd28ae6c2f");
const RLUSD: Address = address!("8292Bb45bf1Ee4d140127049757C2E0fF06317eD");
const WEETH: Address = address!("Cd5fE23C85820F7B72D0926FC9b05b43E359b7ee");
const WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const CRVUSD: Address = address!("f939E0A03FB07F59A73314E73794Be0E57ac1b4E");

#[derive(Parser, Debug)]
#[command(name = "generate_verification_routes")]
#[command(about = "Generate mainnet-fork executable DEX route vectors")]
struct Args {
    #[arg(long, default_value = "tests/fixtures/pool_index_1.json")]
    pool_index_path: PathBuf,

    #[arg(long, default_value = "tests/fixtures/verification_routes.json")]
    output: PathBuf,

    #[arg(long, env = "ETHEREUM_RPC_URL")]
    rpc_url: Option<String>,

    #[arg(long, default_value_t = 8)]
    split_max_splits: usize,

    /// 计时报告输出路径（默认写到 --output 同目录的 timing_report.json）
    #[arg(long)]
    timing_report: Option<PathBuf>,

    /// 计时前先对全部场景交易对执行一次 discover_paths，预热拓扑缓存
    #[arg(long, default_value_t = false)]
    warmup_cache: bool,

    /// 运行通用 swap 入口的冒烟校验（SwapCalculator 单笔/批量、minAmountOut、与清算 Step1 对照）
    #[arg(long, default_value_t = false)]
    swap_smoke: bool,

    /// 额外对同一批场景运行通用 swap 入口（SwapCalculator）并计入耗时报告
    #[arg(long, default_value_t = false)]
    swap_bench: bool,

    /// 导出通用 swap 的本地报价 JSON，供外部聚合器对比脚本使用（需同时开启 --swap-bench）
    #[arg(long)]
    swap_quotes: Option<PathBuf>,

    /// 初始化后等待 quoter 实时同步（含 Titan pAMM 报价流）预热的秒数
    #[arg(long, default_value_t = 10)]
    startup_wait_secs: u64,
}

/// Captures the latest `dex_aggregator::timing` event for the current case.
///
/// The library emits one structured event per route/swap request on the
/// `dex_aggregator::timing` target with a JSON `timing` field; this layer turns
/// that event back into a `RouteTimingSnapshot` without a special
/// `*_with_timing` public API.
#[derive(Clone, Default)]
struct TimingCapture {
    latest: Arc<Mutex<Option<RouteTimingSnapshot>>>,
}

impl TimingCapture {
    fn take_latest(&self) -> Option<RouteTimingSnapshot> {
        match self.latest.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        }
    }
}

struct TimingFieldVisitor {
    timing: Option<String>,
}

impl Visit for TimingFieldVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "timing" {
            self.timing = Some(value.to_string());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "timing" && self.timing.is_none() {
            self.timing = Some(format!("{value:?}"));
        }
    }
}

impl<S: Subscriber> Layer<S> for TimingCapture {
    fn on_event(&self, event: &Event<'_>, _ctx: LayerContext<'_, S>) {
        if event.metadata().target() != dex_aggregator::timing::TIMING_LOG_TARGET {
            return;
        }
        let mut visitor = TimingFieldVisitor { timing: None };
        event.record(&mut visitor);
        let Some(json) = visitor.timing else {
            return;
        };
        match serde_json::from_str::<RouteTimingSnapshot>(&json) {
            Ok(snapshot) => match self.latest.lock() {
                Ok(mut guard) => *guard = Some(snapshot),
                Err(poisoned) => *poisoned.into_inner() = Some(snapshot),
            },
            Err(err) => info!("failed to parse route timing event: {err}"),
        }
    }
}

#[derive(Serialize)]
struct VerificationRoute {
    name: String,
    #[serde(rename = "tokenIn")]
    token_in: Address,
    #[serde(rename = "tokenOut")]
    token_out: Address,
    #[serde(rename = "amountIn")]
    amount_in: U256,
    #[serde(rename = "expectedAmountOut")]
    expected_amount_out: U256,
    #[serde(rename = "expectedGas")]
    expected_gas: u64,
    route: JsonSwapRoute,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonSwapStep {
    protocol_id: u8,
    pool: Address,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
    extra_data: Bytes,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonSwapRoute {
    steps: Vec<JsonSwapStep>,
    min_amount_out: U256,
    recipient: Address,
    deadline: U256,
    split_count: usize,
}

impl From<SwapStep> for JsonSwapStep {
    fn from(step: SwapStep) -> Self {
        Self {
            protocol_id: step.protocol_id,
            pool: step.pool,
            token_in: step.token_in,
            token_out: step.token_out,
            amount_in: step.amount_in,
            extra_data: step.extra_data,
        }
    }
}

impl From<SwapRoute> for JsonSwapRoute {
    fn from(route: SwapRoute) -> Self {
        Self {
            steps: route.steps.into_iter().map(JsonSwapStep::from).collect(),
            min_amount_out: route.min_amount_out,
            recipient: route.recipient,
            deadline: route.deadline,
            split_count: route.split_count,
        }
    }
}

#[derive(Clone, Debug)]
struct Scenario {
    name: &'static str,
    input_asset: Address,
    output_asset: Address,
    input_amount_units: f64,
    target_output_amount: Option<U256>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LocalSwapStep {
    protocol_id: u8,
    pool: Address,
    token_in: Address,
    token_out: Address,
    amount_in: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LocalSwapQuote {
    name: String,
    token_in: Address,
    token_out: Address,
    input_decimals: u8,
    output_decimals: u8,
    amount_in: String,
    input_price_usd: f64,
    output_price_usd: f64,
    input_usd: f64,
    is_large: bool,
    use_split: Option<bool>,
    success: bool,
    amount_out: Option<String>,
    estimated_gas: Option<u64>,
    split_count: usize,
    duration_ms: u64,
    steps: Vec<LocalSwapStep>,
    error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
struct RouteTimingMetric {
    kind: &'static str,
    name: String,
    duration_ms: u128,
    input_usd: f64,
    is_large: bool,
    downgraded: bool,
    split_count: usize,
    success: bool,
    timing: RouteTimingSnapshot,
}

fn summarize_duration(label: &str, items: &[RouteTimingMetric]) {
    if items.is_empty() {
        info!("{}: no samples", label);
        return;
    }

    let mut durations: Vec<u128> = items.iter().map(|m| m.duration_ms).collect();
    durations.sort_unstable();
    let len = durations.len();
    let sum: u128 = durations.iter().copied().sum();
    let avg = sum as f64 / len as f64;
    let min = durations[0];
    let max = durations[len - 1];
    let p50 = durations[((len - 1) as f64 * 0.50).round() as usize];
    let p95 = durations[((len - 1) as f64 * 0.95).round() as usize];

    info!(
        "{}: count={}, avg={:.2}ms, p50={}ms, p95={}ms, min={}ms, max={}ms",
        label, len, avg, p50, p95, min, max
    );
}

/// Snapshot-block reference prices (USD) for the verification scenarios.
///
/// Values correspond to Ethereum mainnet block 26749518
/// (2026-12-31 09:58:11 UTC), sourced from DefiLlama historical prices for
/// each token contract. Using snapshot-time prices keeps `target_output_amount`
/// and the `large` classification aligned with real market conditions instead
/// of stale hardcoded assumptions.
fn token_price_usd(token: Address) -> f64 {
    match token {
        WETH => 1_633.84,
        USDC => 0.9999,
        USDT => 0.9988,
        USDS => 0.9999,
        DAI => 1.0001,
        WBTC => 50_894.35,
        CBBTC => 50_856.75,
        AAVE => 96.54,
        LINK => 7.70,
        WSTETH => 2_046.42,
        OSETH => 1_766.19,
        EZETH => 1_770.32,
        RSETH => 1_766.79,
        RETH => 1_878.10,
        WEETH => 1_814.49,
        WAETHWETH => 1_755.51,
        S_DAI => 1.1851,
        SUSDE => 1.2658,
        USDE => 0.9995,
        EUSDE => 0.9996,
        USDTB => 0.9993,
        GHO => 0.9987,
        RLUSD => 0.9999,
        CRVUSD => 0.9990,
        _ => 1.0,
    }
}

fn build_config(args: &Args) -> DexAggregatorConfig {
    DexAggregatorConfig {
        chain_id: 1,
        enabled: true,
        pool_index_path: args.pool_index_path.clone(),
        wrapped_native: WETH,
        native_aliases: Vec::new(),
        bridge_tokens: vec![
            WETH, USDC, USDT, DAI, WBTC, WSTETH, USDE, WAETHWETH, RETH, GHO, CRVUSD,
        ],
        ignored_tokens: HashSet::new(),
        split_max_splits: args.split_max_splits,
        split_routing_threshold_usd: dex_aggregator::aggregator::SPLIT_ROUTING_THRESHOLD_USD,
        realtime_ws_endpoints: Vec::new(),
        sync_intervals: AmmSyncIntervals::default(),
    }
}

fn amount_units_to_u256(units: f64, decimals: u8) -> U256 {
    U256::from((units * 10f64.powi(decimals as i32)) as u128)
}

fn scenarios(weth: Address) -> Vec<Scenario> {
    vec![
        Scenario {
            name: "Real World: Mega AAVE Route (11.1k AAVE -> USDC)",
            input_asset: AAVE,
            output_asset: USDC,
            input_amount_units: 11137.698842233777,
            target_output_amount: Some(U256::from(1_085_741_536_461u64)),
        },
        Scenario {
            name: "WETH -> USDC (Small: 10 WETH)",
            input_asset: weth,
            output_asset: USDC,
            input_amount_units: 10.0,
            target_output_amount: None,
        },
        Scenario {
            name: "WETH -> USDC (Medium: 500 WETH)",
            input_asset: weth,
            output_asset: USDC,
            input_amount_units: 500.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega WETH -> USDC (Large: 5000 WETH)",
            input_asset: weth,
            output_asset: USDC,
            input_amount_units: 5_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "USDC -> USDT (Small: 100k USDC)",
            input_asset: USDC,
            output_asset: USDT,
            input_amount_units: 100_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "USDC -> USDT (Medium: 2M USDC)",
            input_asset: USDC,
            output_asset: USDT,
            input_amount_units: 2_000_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega USDC -> USDT (Large: 15M USDC)",
            input_asset: USDC,
            output_asset: USDT,
            input_amount_units: 15_000_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega SKY DAI -> USDS (1.5M DAI)",
            input_asset: DAI,
            output_asset: USDS,
            input_amount_units: 1_500_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega SKY USDS -> DAI (1.5M USDS)",
            input_asset: USDS,
            output_asset: DAI,
            input_amount_units: 1_500_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega SKY DAI -> USDC (1.5M DAI)",
            input_asset: DAI,
            output_asset: USDC,
            input_amount_units: 1_500_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega SKY USDC -> DAI (1.5M USDC)",
            input_asset: USDC,
            output_asset: DAI,
            input_amount_units: 1_500_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega SKY USDS -> USDC (1.5M USDS)",
            input_asset: USDS,
            output_asset: USDC,
            input_amount_units: 1_500_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega SKY USDC -> USDS (1.5M USDC)",
            input_asset: USDC,
            output_asset: USDS,
            input_amount_units: 1_500_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega SKY+AMM USDS -> USDT (1.5M USDS)",
            input_asset: USDS,
            output_asset: USDT,
            input_amount_units: 1_500_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega SKY+AMM USDT -> USDS (1.5M USDT)",
            input_asset: USDT,
            output_asset: USDS,
            input_amount_units: 1_500_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega SKY+AMM USDS -> WETH (1.5M USDS)",
            input_asset: USDS,
            output_asset: weth,
            input_amount_units: 1_500_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega SKY+AMM WETH -> USDS (~1M USD)",
            input_asset: weth,
            output_asset: USDS,
            input_amount_units: 500.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega WBTC -> WETH (50 WBTC)",
            input_asset: WBTC,
            output_asset: weth,
            input_amount_units: 50.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega DAI -> WETH (2M DAI)",
            input_asset: DAI,
            output_asset: weth,
            input_amount_units: 2_000_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega USDT -> WBTC (5M USDT)",
            input_asset: USDT,
            output_asset: WBTC,
            input_amount_units: 5_000_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega USDT -> WETH (3.5M USDT)",
            input_asset: USDT,
            output_asset: weth,
            input_amount_units: 3_500_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Replay Case: USDT -> WETH @24786118 (2862476.081712 USDT)",
            input_asset: USDT,
            output_asset: weth,
            input_amount_units: 2_862_476.081712,
            target_output_amount: Some(U256::from(1_270_223_151_795_185_344_875u128)),
        },
        Scenario {
            name: "AAVE -> WETH (Medium: 500 AAVE)",
            input_asset: AAVE,
            output_asset: weth,
            input_amount_units: 500.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega AAVE -> WETH (Large: 3000 AAVE)",
            input_asset: AAVE,
            output_asset: weth,
            input_amount_units: 3000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega LINK -> USDC (100k LINK)",
            input_asset: LINK,
            output_asset: USDC,
            input_amount_units: 100_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega cbBTC -> USDC (30 cbBTC)",
            input_asset: CBBTC,
            output_asset: USDC,
            input_amount_units: 30.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega wstETH -> WETH (1500 wstETH)",
            input_asset: WSTETH,
            output_asset: weth,
            input_amount_units: 1_500.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega osETH -> WETH (500 osETH)",
            input_asset: OSETH,
            output_asset: weth,
            input_amount_units: 500.0,
            target_output_amount: None,
        },
        Scenario {
            name: "ezETH -> WETH (Large: 500 ezETH)",
            input_asset: EZETH,
            output_asset: weth,
            input_amount_units: 500.0,
            target_output_amount: None,
        },
        Scenario {
            name: "rsETH -> WETH (Large: 800 rsETH)",
            input_asset: RSETH,
            output_asset: weth,
            input_amount_units: 800.0,
            target_output_amount: None,
        },
        Scenario {
            name: "rETH -> USDC (100 rETH)",
            input_asset: RETH,
            output_asset: USDC,
            input_amount_units: 100.0,
            target_output_amount: None,
        },
        Scenario {
            name: "RocketPool rETH -> WETH (100 rETH)",
            input_asset: RETH,
            output_asset: weth,
            input_amount_units: 100.0,
            target_output_amount: None,
        },
        Scenario {
            name: "RocketPool WETH -> rETH (100 WETH)",
            input_asset: weth,
            output_asset: RETH,
            input_amount_units: 100.0,
            target_output_amount: None,
        },
        Scenario {
            name: "sDAI -> DAI (50k sDAI)",
            input_asset: S_DAI,
            output_asset: DAI,
            input_amount_units: 50_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "USDe -> USDC",
            input_asset: USDE,
            output_asset: USDC,
            input_amount_units: 500_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "sUSDe -> USDT",
            input_asset: SUSDE,
            output_asset: USDT,
            input_amount_units: 500_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "sUSDe -> USDT (extra)",
            input_asset: SUSDE,
            output_asset: USDT,
            input_amount_units: 150_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "eUSDe -> USDC",
            input_asset: EUSDE,
            output_asset: USDC,
            input_amount_units: 50_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "USDe -> WETH",
            input_asset: USDE,
            output_asset: weth,
            input_amount_units: 100_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "cbBTC -> WETH (500k USD)",
            input_asset: CBBTC,
            output_asset: weth,
            input_amount_units: 7.24,
            target_output_amount: None,
        },
        Scenario {
            name: "rsETH -> WETH (500k USD)",
            input_asset: RSETH,
            output_asset: weth,
            input_amount_units: 172.4,
            target_output_amount: None,
        },
        Scenario {
            name: "waEthWETH -> WETH (10 waEthWETH)",
            input_asset: WAETHWETH,
            output_asset: weth,
            input_amount_units: 10.0,
            target_output_amount: None,
        },
        Scenario {
            name: "RLUSD -> USDC",
            input_asset: RLUSD,
            output_asset: USDC,
            input_amount_units: 50_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "USDtb -> WETH",
            input_asset: USDTB,
            output_asset: weth,
            input_amount_units: 50_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "GHO -> USDT",
            input_asset: GHO,
            output_asset: USDT,
            input_amount_units: 50_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Direct Balancer: wstETH -> AAVE (1000 wstETH)",
            input_asset: WSTETH,
            output_asset: AAVE,
            input_amount_units: 1_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Mega Split: USDC -> USDT (5M USDC)",
            input_asset: USDC,
            output_asset: USDT,
            input_amount_units: 5_000_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Extreme Mega osETH -> WETH (10k osETH)",
            input_asset: OSETH,
            output_asset: weth,
            input_amount_units: 10_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Extreme Mega weETH -> WETH (100k weETH)",
            input_asset: WEETH,
            output_asset: weth,
            input_amount_units: 100_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Extreme Mega rsETH -> WETH (80k rsETH)",
            input_asset: RSETH,
            output_asset: weth,
            input_amount_units: 80_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Extreme Mega wstETH -> WETH (100k wstETH)",
            input_asset: WSTETH,
            output_asset: weth,
            input_amount_units: 100_000.0,
            target_output_amount: None,
        },
        Scenario {
            name: "Extreme Mega rsETH -> wstETH (2-hop bridge: 80k rsETH)",
            input_asset: RSETH,
            output_asset: WSTETH,
            input_amount_units: 80_000.0,
            target_output_amount: None,
        },
    ]
}

#[tokio::main]
async fn main() -> Result<()> {
    let timing_capture = TimingCapture::default();
    tracing_subscriber::registry()
        .with(timing_capture.clone())
        .with(
            tracing_subscriber::fmt::layer().with_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
            ),
        )
        .init();

    let args = Args::parse();
    if args.swap_quotes.is_some() && !args.swap_bench {
        bail!("--swap-quotes requires --swap-bench");
    }
    let rpc_url = args
        .rpc_url
        .clone()
        .or_else(|| std::env::var("MAINNET_RPC_URL").ok())
        .context("missing --rpc-url, ETHEREUM_RPC_URL, or MAINNET_RPC_URL")?;

    let provider = if rpc_url.starts_with("ws://") || rpc_url.starts_with("wss://") {
        ProviderBuilder::new()
            .connect_ws(WsConnect::new(rpc_url.clone()))
            .await
            .context("failed to connect ws provider")?
            .erased()
    } else {
        ProviderBuilder::new()
            .connect_http(rpc_url.parse()?)
            .erased()
    };

    let start_block = provider.get_block_number().await?;
    info!("start block number: {}", start_block);

    let config = build_config(&args);
    let dex_aggregator = DexAggregator::<Ethereum, _>::from_config(provider.clone(), config)
        .await?
        .context("dex aggregator disabled")?;

    // DexAggregator::from_config 在后台启动实时订阅，PropAMM 池的报价来自
    // Titan pAMM 流（需要连接并应用首帧快照、且 processed head 推进后才 fresh）。
    // 显式等待一小段时间再开始计算，避免首个 case 落在 stale quote 窗口。
    if args.startup_wait_secs > 0 {
        info!(
            "waiting {}s for quoter realtime subscription (Titan pAMM stream) warm-up...",
            args.startup_wait_secs
        );
        tokio::time::sleep(Duration::from_secs(args.startup_wait_secs)).await;
        info!("startup warm-up wait finished");
    }

    // 回放/执行块取计算时的链头，而不是启动时的链头：普通池状态在同步期间被 pin 在
    // start_block 附近，但 PropAMM(Titan) 报价针对的是计算时的 head(+1)，同步耗时长时
    // 两者会差出几十个块；按计算时 head 记录，路由才能在对应状态上正常执行。
    let snapshot_block = provider.get_block_number().await?;
    info!(
        "calculation block number: {} (start block: {})",
        snapshot_block, start_block
    );

    let pool_index = dex_aggregator.pool_index();
    if args.warmup_cache {
        let mut warmed_pairs = 0usize;
        for scenario in scenarios(WETH) {
            for (token_in, token_out) in [
                (scenario.input_asset, scenario.output_asset),
                (scenario.output_asset, WETH),
            ] {
                if token_in == token_out {
                    continue;
                }
                dex_aggregator.discover_paths(token_in, token_out, false);
                dex_aggregator.discover_paths(token_in, token_out, true);
                warmed_pairs += 1;
            }
        }
        info!(
            "topology cache warmup finished: {} directed pairs (2hop + 3hop)",
            warmed_pairs
        );
    }
    let mut output_routes = Vec::new();
    let mut timing_metrics: Vec<RouteTimingMetric> = Vec::new();
    let mut local_swap_quotes: Vec<LocalSwapQuote> = Vec::new();

    for scenario in scenarios(WETH) {
        info!("calculating route: {}", scenario.name);

        let input_price = token_price_usd(scenario.input_asset);
        let output_price = token_price_usd(scenario.output_asset);
        let input_decimals = dex_aggregator
            .token_decimals
            .get(&scenario.input_asset)
            .copied()
            .unwrap_or(18);
        let output_decimals = dex_aggregator
            .token_decimals
            .get(&scenario.output_asset)
            .copied()
            .unwrap_or(18);

        let input_amount = amount_units_to_u256(scenario.input_amount_units, input_decimals);
        let input_value_usd = scenario.input_amount_units * input_price;
        let (target_output_amount, expected_output_units) =
            if let Some(target) = scenario.target_output_amount {
                let out_units = target.to::<u128>() as f64 / 10f64.powi(output_decimals as i32);
                (target, out_units)
            } else {
                let target_output_value_usd = input_value_usd / 1.06;
                let out_units = target_output_value_usd / output_price;
                (amount_units_to_u256(out_units, output_decimals), out_units)
            };

        info!(
            "  target_output_amount={} ({:.4} units)",
            target_output_amount, expected_output_units
        );

        let request = RouteRequest {
            input_asset: scenario.input_asset,
            output_asset: scenario.output_asset,
            input_amount,
            target_output_amount,
            recipient: Address::ZERO,
            incentive_factor: Decimal::from_str("1.06")?,
        };
        let pricing = RoutePricingContext {
            gas_price_wei: U256::from(1_000_000_000u64),
            native_token_price_usd: token_price_usd(WETH),
            input_token_price_usd: input_price,
            output_token_price_usd: output_price,
        };
        let is_large = input_value_usd >= dex_aggregator::aggregator::SPLIT_ROUTING_THRESHOLD_USD;

        timing_capture.take_latest();
        let route_start = Instant::now();
        let route_result = dex_aggregator
            .calculate_routes(RouteCalculationRequest {
                route: request,
                pricing,
            })
            .await;
        let elapsed_ms = route_start.elapsed().as_millis();
        let route_timing = timing_capture.take_latest().unwrap_or_default();
        info!(
            "  case_timing case=\"{}\" {}",
            scenario.name,
            route_timing.to_log_fields()
        );
        match route_result {
            Ok(optimization_result) => {
                let duration_ms = elapsed_ms;
                let route = optimization_result.routes.input_to_output;

                if route.steps.is_empty() {
                    info!("  no route found (empty steps)");
                    timing_metrics.push(RouteTimingMetric {
                        kind: "liquidation",
                        name: scenario.name.to_string(),
                        duration_ms,
                        input_usd: input_value_usd,
                        is_large,
                        downgraded: optimization_result.downgrade_info.is_downgraded,
                        split_count: route.split_count,
                        success: false,
                        timing: route_timing,
                    });
                    continue;
                }

                let actual_out_units = optimization_result.routes.simulated_amount_out.to::<u128>()
                    as f64
                    / 10f64.powi(output_decimals as i32);
                let profit_margin_pct =
                    ((actual_out_units - expected_output_units) / expected_output_units) * 100.0;

                info!(
                    "  route found: splits={}, steps={}, simulated={:.4}, target={:.4}, margin={:.4}%",
                    route.split_count,
                    route.steps.len(),
                    actual_out_units,
                    expected_output_units,
                    profit_margin_pct
                );
                info!(
                    "  calc_time={}ms, input_usd=${:.2}, large={}, downgraded={}",
                    duration_ms,
                    input_value_usd,
                    is_large,
                    optimization_result.downgrade_info.is_downgraded
                );

                for (idx, step) in route.steps.iter().enumerate() {
                    let protocol = pool_index
                        .get_pool_by_address(step.pool)
                        .map(|p| format!("{:?}", p.protocol))
                        .unwrap_or_else(|| "Unknown".to_string());
                    info!(
                        "    [step {}] protocol={}, pool={}, token_in={}, token_out={}, amount_in={}",
                        idx,
                        protocol,
                        step.pool,
                        step.token_in,
                        step.token_out,
                        step.amount_in
                    );
                }

                let actual_input_amount = if optimization_result.downgrade_info.is_downgraded {
                    optimization_result.downgrade_info.new_input_amount
                } else {
                    input_amount
                };
                output_routes.push(VerificationRoute {
                    name: scenario.name.to_string(),
                    token_in: scenario.input_asset,
                    token_out: scenario.output_asset,
                    amount_in: actual_input_amount,
                    expected_amount_out: optimization_result.routes.simulated_amount_out,
                    expected_gas: optimization_result.routes.estimated_gas,
                    route: JsonSwapRoute::from(route),
                });
                timing_metrics.push(RouteTimingMetric {
                    kind: "liquidation",
                    name: scenario.name.to_string(),
                    duration_ms,
                    input_usd: input_value_usd,
                    is_large,
                    downgraded: optimization_result.downgrade_info.is_downgraded,
                    split_count: output_routes
                        .last()
                        .map(|r| r.route.split_count)
                        .unwrap_or_default(),
                    success: true,
                    timing: route_timing,
                });
            }
            Err(err) => {
                let duration_ms = elapsed_ms;
                info!("  failed to calculate route: {err:#}");
                timing_metrics.push(RouteTimingMetric {
                    kind: "liquidation",
                    name: scenario.name.to_string(),
                    duration_ms,
                    input_usd: input_value_usd,
                    is_large,
                    downgraded: false,
                    split_count: 0,
                    success: false,
                    timing: route_timing,
                });
            }
        }
    }

    if args.swap_bench {
        info!("running generic swap timing suite...");
        let swap_deadline = 2_000_000_000u64;
        for scenario in scenarios(WETH) {
            info!("calculating swap route: {}", scenario.name);
            let input_price = token_price_usd(scenario.input_asset);
            let output_price = token_price_usd(scenario.output_asset);
            let input_decimals = dex_aggregator
                .token_decimals
                .get(&scenario.input_asset)
                .copied()
                .unwrap_or(18);
            let output_decimals = dex_aggregator
                .token_decimals
                .get(&scenario.output_asset)
                .copied()
                .unwrap_or(18);

            let input_amount = amount_units_to_u256(scenario.input_amount_units, input_decimals);
            let input_value_usd = scenario.input_amount_units * input_price;
            let is_large =
                input_value_usd >= dex_aggregator::aggregator::SPLIT_ROUTING_THRESHOLD_USD;
            let pricing = RoutePricingContext {
                gas_price_wei: U256::from(1_000_000_000u64),
                native_token_price_usd: token_price_usd(WETH),
                input_token_price_usd: input_price,
                output_token_price_usd: output_price,
            };
            let request = SwapRequest {
                input_asset: scenario.input_asset,
                output_asset: scenario.output_asset,
                input_amount,
                min_output_amount: U256::ZERO,
                recipient: Address::ZERO,
                deadline: swap_deadline,
                use_split: None,
            };

            timing_capture.take_latest();
            let swap_start = Instant::now();
            let swap_result = dex_aggregator
                .calculate_swap(SwapCalculationRequest {
                    swap: request,
                    pricing,
                })
                .await;
            let elapsed_ms = swap_start.elapsed().as_millis();
            let swap_timing = timing_capture.take_latest().unwrap_or_default();
            info!(
                "  case_timing kind=swap case=\"{}\" {}",
                scenario.name,
                swap_timing.to_log_fields()
            );

            match swap_result {
                Ok(result) => {
                    let split_count = result.route.split_count;
                    let success = !result.route.steps.is_empty();
                    info!(
                        "  swap calc_time={}ms, input_usd=${:.2}, large={}, splits={}, out={}, gas={}",
                        elapsed_ms,
                        input_value_usd,
                        is_large,
                        split_count,
                        result.amount_out,
                        result.estimated_gas
                    );
                    local_swap_quotes.push(LocalSwapQuote {
                        name: scenario.name.to_string(),
                        token_in: scenario.input_asset,
                        token_out: scenario.output_asset,
                        input_decimals,
                        output_decimals,
                        amount_in: input_amount.to_string(),
                        input_price_usd: input_price,
                        output_price_usd: output_price,
                        input_usd: input_value_usd,
                        is_large,
                        use_split: None,
                        success,
                        amount_out: Some(result.amount_out.to_string()),
                        estimated_gas: Some(result.estimated_gas),
                        split_count,
                        duration_ms: elapsed_ms as u64,
                        steps: result
                            .route
                            .steps
                            .iter()
                            .map(|step| LocalSwapStep {
                                protocol_id: step.protocol_id,
                                pool: step.pool,
                                token_in: step.token_in,
                                token_out: step.token_out,
                                amount_in: step.amount_in.to_string(),
                            })
                            .collect(),
                        error: None,
                    });
                    timing_metrics.push(RouteTimingMetric {
                        kind: "swap",
                        name: scenario.name.to_string(),
                        duration_ms: elapsed_ms,
                        input_usd: input_value_usd,
                        is_large,
                        downgraded: false,
                        split_count,
                        success,
                        timing: swap_timing,
                    });
                }
                Err(err) => {
                    info!("  swap failed: {err:#}");
                    local_swap_quotes.push(LocalSwapQuote {
                        name: scenario.name.to_string(),
                        token_in: scenario.input_asset,
                        token_out: scenario.output_asset,
                        input_decimals,
                        output_decimals,
                        amount_in: input_amount.to_string(),
                        input_price_usd: input_price,
                        output_price_usd: output_price,
                        input_usd: input_value_usd,
                        is_large,
                        use_split: None,
                        success: false,
                        amount_out: None,
                        estimated_gas: None,
                        split_count: 0,
                        duration_ms: elapsed_ms as u64,
                        steps: Vec::new(),
                        error: Some(format!("{err:#}")),
                    });
                    timing_metrics.push(RouteTimingMetric {
                        kind: "swap",
                        name: scenario.name.to_string(),
                        duration_ms: elapsed_ms,
                        input_usd: input_value_usd,
                        is_large,
                        downgraded: false,
                        split_count: 0,
                        success: false,
                        timing: swap_timing,
                    });
                }
            }
        }
    }

    if args.swap_smoke {
        info!("running generic swap smoke checks...");
        let deadline = 2_000_000_000u64;
        let pricing = RoutePricingContext {
            gas_price_wei: U256::from(1_000_000_000u64),
            native_token_price_usd: token_price_usd(WETH),
            input_token_price_usd: token_price_usd(WETH),
            output_token_price_usd: token_price_usd(USDC),
        };

        // 1) Small WETH -> USDC swap, caller min_output_amount and deadline written to route.
        let weth_in = amount_units_to_u256(10.0, 18);
        let min_out = U256::from(1u64);
        let swap_req = SwapRequest {
            input_asset: WETH,
            output_asset: USDC,
            input_amount: weth_in,
            min_output_amount: min_out,
            recipient: Address::ZERO,
            deadline,
            use_split: None,
        };
        let swap_result = dex_aggregator
            .calculate_swap(SwapCalculationRequest {
                swap: swap_req.clone(),
                pricing,
            })
            .await?;
        if swap_result.route.steps.is_empty() || swap_result.amount_out == U256::ZERO {
            bail!("swap smoke: empty route for WETH -> USDC");
        }
        if swap_result.route.min_amount_out != min_out {
            bail!(
                "swap smoke: min_amount_out mismatch {} != {}",
                swap_result.route.min_amount_out,
                min_out
            );
        }
        if swap_result.route.deadline != U256::from(deadline) {
            bail!(
                "swap smoke: deadline mismatch {} != {}",
                swap_result.route.deadline,
                deadline
            );
        }

        // Cross-check against liquidation Step 1 with the same input and split disabled.
        let liq_result = dex_aggregator
            .calculate_routes(RouteCalculationRequest {
                route: RouteRequest {
                    input_asset: WETH,
                    output_asset: USDC,
                    input_amount: weth_in,
                    target_output_amount: U256::ZERO,
                    recipient: Address::ZERO,
                    incentive_factor: Decimal::from_str("1.0")?,
                },
                pricing,
            })
            .await?;
        let liq_route = &liq_result.routes.input_to_output;
        if liq_route.steps.len() != swap_result.route.steps.len() {
            bail!(
                "swap smoke: step count differs from liquidation Step 1 ({} vs {})",
                swap_result.route.steps.len(),
                liq_route.steps.len()
            );
        }
        for (idx, (a, b)) in swap_result
            .route
            .steps
            .iter()
            .zip(liq_route.steps.iter())
            .enumerate()
        {
            if a.protocol_id != b.protocol_id
                || a.pool != b.pool
                || a.token_in != b.token_in
                || a.token_out != b.token_out
                || a.amount_in != b.amount_in
                || a.extra_data != b.extra_data
            {
                bail!("swap smoke: step {} differs from liquidation Step 1", idx);
            }
        }
        if liq_result.routes.simulated_amount_out != swap_result.amount_out {
            bail!(
                "swap smoke: amount_out differs from liquidation Step 1 ({} vs {})",
                swap_result.amount_out,
                liq_result.routes.simulated_amount_out
            );
        }
        info!(
            "  swap smoke WETH->USDC ok: amount_out={}, steps={}, splits={}, gas={}",
            swap_result.amount_out,
            swap_result.route.steps.len(),
            swap_result.route.split_count,
            swap_result.estimated_gas
        );

        // 2) Unreachable min_output_amount must return InsufficientOutput.
        let mut impossible = swap_req.clone();
        impossible.min_output_amount = U256::from(u128::MAX) * U256::from(1_000_000u64);
        let err = dex_aggregator
            .calculate_swap(SwapCalculationRequest {
                swap: impossible,
                pricing,
            })
            .await
            .expect_err("swap smoke: impossible min_out should fail");
        if !matches!(
            err.downcast_ref::<RouteError>(),
            Some(RouteError::InsufficientOutput { .. })
        ) {
            bail!("swap smoke: expected InsufficientOutput, got: {err:#}");
        }

        // 3) Same-asset swap returns an empty route with amount_out == input_amount.
        let same_amount = amount_units_to_u256(1_000.0, 6);
        let same_result = dex_aggregator
            .calculate_swap(SwapCalculationRequest {
                swap: SwapRequest {
                    input_asset: USDC,
                    output_asset: USDC,
                    input_amount: same_amount,
                    min_output_amount: same_amount,
                    recipient: Address::ZERO,
                    deadline,
                    use_split: Some(false),
                },
                pricing: RoutePricingContext {
                    input_token_price_usd: token_price_usd(USDC),
                    output_token_price_usd: token_price_usd(USDC),
                    ..pricing
                },
            })
            .await?;
        if !same_result.route.steps.is_empty() || same_result.amount_out != same_amount {
            bail!("swap smoke: same-asset route unexpected");
        }

        // 4) Batch entry with one valid swap and one same-asset swap.
        let batch_results = dex_aggregator
            .batch_calculate_swaps(SwapBatchRequest {
                swaps: vec![
                    swap_req.clone(),
                    SwapRequest {
                        input_asset: USDC,
                        output_asset: USDC,
                        input_amount: same_amount,
                        min_output_amount: same_amount,
                        recipient: Address::ZERO,
                        deadline,
                        use_split: Some(false),
                    },
                ],
                pricing: Arc::new(dex_aggregator::RoutePricingSnapshot {
                    gas_price_wei: pricing.gas_price_wei,
                    native_token_price_usd: pricing.native_token_price_usd,
                    token_prices_usd: Arc::new(
                        [
                            (WETH, token_price_usd(WETH)),
                            (USDC, token_price_usd(USDC)),
                            (USDT, token_price_usd(USDT)),
                        ]
                        .into_iter()
                        .collect(),
                    ),
                }),
            })
            .await;
        if batch_results.len() != 2 || batch_results.iter().any(|r| r.is_err()) {
            bail!("swap smoke: batch calculation failed");
        }

        info!("generic swap smoke checks passed");
    }

    let successful: Vec<RouteTimingMetric> = timing_metrics
        .iter()
        .filter(|m| m.success)
        .cloned()
        .collect();
    let successful_liquidation: Vec<RouteTimingMetric> = successful
        .iter()
        .filter(|m| m.kind == "liquidation")
        .cloned()
        .collect();
    let successful_swap: Vec<RouteTimingMetric> = successful
        .iter()
        .filter(|m| m.kind == "swap")
        .cloned()
        .collect();
    let large_successful: Vec<RouteTimingMetric> =
        successful.iter().filter(|m| m.is_large).cloned().collect();
    let downgraded_successful: Vec<RouteTimingMetric> = successful
        .iter()
        .filter(|m| m.downgraded)
        .cloned()
        .collect();
    let large_downgraded_successful: Vec<RouteTimingMetric> = successful
        .iter()
        .filter(|m| m.is_large && m.downgraded)
        .cloned()
        .collect();

    info!("========================================");
    info!("route timing summary");
    info!("========================================");
    summarize_duration("all successful routes", &successful);
    summarize_duration("liquidation successful routes", &successful_liquidation);
    summarize_duration("swap successful routes", &successful_swap);
    summarize_duration("large successful routes", &large_successful);
    summarize_duration("downgraded successful routes", &downgraded_successful);
    summarize_duration(
        "large + downgraded successful routes",
        &large_downgraded_successful,
    );

    let mut top_slowest_large = large_successful.clone();
    top_slowest_large.sort_by(|a, b| b.duration_ms.cmp(&a.duration_ms));
    for metric in top_slowest_large.into_iter().take(5) {
        info!(
            "slow large route: [{}] {} | {}ms | input=${:.2} | downgraded={} | splits={}",
            metric.kind,
            metric.name,
            metric.duration_ms,
            metric.input_usd,
            metric.downgraded,
            metric.split_count
        );
    }

    if let Some(parent) = args.output.parent() {
        fs::create_dir_all(parent)?;
    }
    let json_output = serde_json::json!({
        "snapshotBlock": snapshot_block,
        "routes": output_routes,
        "count": output_routes.len()
    });
    fs::write(&args.output, serde_json::to_string_pretty(&json_output)?)?;
    info!(
        "saved {} routes to {}",
        output_routes.len(),
        args.output.display()
    );

    let timing_report_path = args.timing_report.clone().unwrap_or_else(|| {
        let mut dir = args
            .output
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_default();
        if dir.as_os_str().is_empty() {
            dir.push(".");
        }
        dir.push("timing_report.json");
        dir
    });
    if let Some(parent) = timing_report_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let timing_report = serde_json::json!({
        "snapshotBlock": snapshot_block,
        "count": timing_metrics.len(),
        "cases": &timing_metrics,
    });
    fs::write(
        &timing_report_path,
        serde_json::to_string_pretty(&timing_report)?,
    )?;
    if let Some(swap_quotes_path) = &args.swap_quotes {
        if let Some(parent) = swap_quotes_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let state_head = dex_aggregator
            .state_manager
            .canonical_head
            .load(Ordering::Relaxed);
        let quotes_json = serde_json::json!({
            "snapshotBlock": snapshot_block,
            "stateHead": state_head,
            "generatedAtUnix": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            "pricing": {
                "gasPriceWei": U256::from(1_000_000_000u64).to_string(),
                "nativeTokenPriceUsd": token_price_usd(WETH),
            },
            "count": local_swap_quotes.len(),
            "quotes": &local_swap_quotes,
        });
        fs::write(
            swap_quotes_path,
            serde_json::to_string_pretty(&quotes_json)?,
        )?;
        info!(
            "saved {} local swap quotes to {}",
            local_swap_quotes.len(),
            swap_quotes_path.display()
        );
    }
    info!(
        "saved timing report ({} cases) to {}",
        timing_metrics.len(),
        timing_report_path.display()
    );

    Ok(())
}
