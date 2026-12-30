use alloy::network::Ethereum;
use alloy::primitives::{address, Address, U256};
use alloy::providers::{Provider, ProviderBuilder, WsConnect};
use anyhow::{Context, Result};
use clap::Parser;
use dex_aggregator::{
    AddressNormalizer, AmmSyncIntervals, DexAggregator, DexAggregatorConfig, PoolIndex, Protocol,
    RouteCalculationRequest, RouteCalculator, RoutePricingContext, RouteRequest,
};
use rust_decimal::Decimal;
use std::collections::HashSet;
use std::path::PathBuf;
use std::str::FromStr;

const WETH: Address = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");

const DAI: Address = address!("6b175474e89094c44da98b954eedeac495271d0f");
const USDC: Address = address!("a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48");
const USDS: Address = address!("dc035d45d973e3ec169d2276ddab16f1e407384f");

const ETHX: Address = address!("a35b1b31ce002fbf2058d22f30f95d405200a15b");
const OSETH: Address = address!("f1c9acdc66974dfb6decb12aa385b9cd01190e38");
const RETH: Address = address!("ae78736cd615f374d3085123a210448e74fc6393");
const USDT: Address = address!("dac17f958d2ee523a2206206994597c13d831ec7");
const WBTC: Address = address!("2260fac5e5542a773aa44fbcfedf7c193bc2c599");
const WSTETH: Address = address!("7f39c581f595b53c5cb19bD0b3f8dA6c935E2Ca0");
const USDE: Address = address!("4c9EDD5852cd905f086C759E8383e09bff1E68B3");
const WAETHWETH: Address = address!("0bFc9d54fc184518a81162F8fB99c2EAcA081202");
const GHO: Address = address!("40d16fc0246ad3160ccc09b8d0d3a2cd28ae6c2f");
const CRVUSD: Address = address!("f939E0A03FB07F59A73314E73794Be0E57ac1b4E");

const DAI_USDS: Address = address!("3225737a9bbb6473cb4a45b7244aca2befdb276a");
const LITE_PSM: Address = address!("f6e72db5454dd049d0788e411b06cfaf16853042");
const LITE_PSM_WRAPPER: Address = address!("a188eec8f81263234da3622a406892f3d630f98c");
const ETHX_ETH_POOL: Address = address!("59ab5a5b5d617e478a2479b0cad80da7e2831492");

#[derive(Parser, Debug)]
#[command(name = "verify_ethereum_routes")]
#[command(about = "Verify Ethereum liquidation-route selection against a real PoolIndex")]
struct Args {
    #[arg(long, default_value = "test-data/pool_index_1.json")]
    pool_index_path: PathBuf,

    #[arg(long, env = "ETHEREUM_RPC_URL")]
    rpc_url: Option<String>,

    #[arg(long, default_value_t = 8)]
    split_max_splits: usize,
}

#[derive(Clone, Copy)]
struct Scenario {
    name: &'static str,
    input_asset: Address,
    output_asset: Address,
    input_amount: U256,
    target_output_amount: U256,
    expected_pool: Address,
}

fn parse_u256_decimals(units: &str, decimals: u32) -> Result<U256> {
    let mut parts = units.split('.');
    let int_part = parts.next().unwrap_or("0");
    let frac_part = parts.next().unwrap_or("");
    let frac_len = frac_part.len() as u32;
    if frac_len > decimals {
        anyhow::bail!("too many decimal places: {} (max {})", frac_len, decimals);
    }

    let mut combined = String::from(int_part);
    combined.push_str(frac_part);
    for _ in frac_len..decimals {
        combined.push('0');
    }

    let normalized = combined.trim_start_matches('0');
    Ok(U256::from_str(if normalized.is_empty() {
        "0"
    } else {
        normalized
    })?)
}

fn has_expected_pool_step(route: &dex_aggregator::SwapRoute, expected_pool: Address) -> bool {
    route.steps.iter().any(|s| s.pool == expected_pool)
}

fn token_price_usd(token: Address) -> f64 {
    match token {
        WETH => 2124.83,
        ETHX => 2313.48,
        _ => 1.0,
    }
}

fn ethereum_mainnet_bridge_tokens() -> Vec<Address> {
    vec![
        WETH, USDC, USDT, DAI, WBTC, WSTETH, USDE, WAETHWETH, RETH, GHO, CRVUSD,
    ]
}

fn build_config(args: &Args) -> DexAggregatorConfig {
    DexAggregatorConfig {
        chain_id: 1,
        enabled: true,
        pool_index_path: args.pool_index_path.clone(),
        wrapped_native: WETH,
        native_aliases: Vec::new(),
        bridge_tokens: ethereum_mainnet_bridge_tokens(),
        ignored_tokens: HashSet::new(),
        split_max_splits: args.split_max_splits,
        split_routing_threshold_usd: dex_aggregator::aggregator::SPLIT_ROUTING_THRESHOLD_USD,
        realtime_ws_endpoints: Vec::new(),
        sync_intervals: AmmSyncIntervals::default(),
        rfq: None,
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let rpc_url = args
        .rpc_url
        .clone()
        .or_else(|| std::env::var("MAINNET_RPC_URL").ok())
        .context("missing --rpc-url, ETHEREUM_RPC_URL, or MAINNET_RPC_URL")?;

    tracing::info!("loading pool index: {}", args.pool_index_path.display());
    let pool_index = PoolIndex::load_from_ndjson(
        args.pool_index_path.to_string_lossy().as_ref(),
        AddressNormalizer::new(WETH, Vec::new()),
    )?;

    for required in [DAI_USDS, LITE_PSM, LITE_PSM_WRAPPER] {
        if pool_index.get_pool_by_address(required).is_none() {
            anyhow::bail!(
                "missing SKY pool {} in {}",
                required,
                args.pool_index_path.display()
            );
        }
    }

    let sky_pool_count = pool_index
        .get_all_pools()
        .into_iter()
        .filter(|p| p.protocol == Protocol::Sky)
        .count();
    tracing::info!("sky pools in index: {}", sky_pool_count);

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

    let config = build_config(&args);
    let dex_aggregator = DexAggregator::<Ethereum, _>::from_config(provider, config)
        .await?
        .context("dex aggregator disabled")?;

    let scenarios = vec![
        Scenario {
            name: "ETHx -> WETH (expect Curve)",
            input_asset: ETHX,
            output_asset: WETH,
            input_amount: U256::from(8_223_250_514_864_454_114u64),
            target_output_amount: U256::from(8_843_944_369_123_627_139u64),
            expected_pool: ETHX_ETH_POOL,
        },
        Scenario {
            name: "DAI -> USDS (expect DaiUsds)",
            input_asset: DAI,
            output_asset: USDS,
            input_amount: parse_u256_decimals("500000", 18)?,
            target_output_amount: parse_u256_decimals("495000", 18)?,
            expected_pool: DAI_USDS,
        },
        Scenario {
            name: "USDS -> DAI (expect DaiUsds)",
            input_asset: USDS,
            output_asset: DAI,
            input_amount: parse_u256_decimals("500000", 18)?,
            target_output_amount: parse_u256_decimals("495000", 18)?,
            expected_pool: DAI_USDS,
        },
        Scenario {
            name: "DAI -> USDC (expect LitePsm)",
            input_asset: DAI,
            output_asset: USDC,
            input_amount: parse_u256_decimals("500000", 18)?,
            target_output_amount: parse_u256_decimals("490000", 6)?,
            expected_pool: LITE_PSM,
        },
        Scenario {
            name: "USDC -> DAI (expect LitePsm)",
            input_asset: USDC,
            output_asset: DAI,
            input_amount: parse_u256_decimals("500000", 6)?,
            target_output_amount: parse_u256_decimals("490000", 18)?,
            expected_pool: LITE_PSM,
        },
        Scenario {
            name: "USDS -> USDC (expect LitePsmWrapper)",
            input_asset: USDS,
            output_asset: USDC,
            input_amount: parse_u256_decimals("500000", 18)?,
            target_output_amount: parse_u256_decimals("485000", 6)?,
            expected_pool: LITE_PSM_WRAPPER,
        },
        Scenario {
            name: "USDC -> USDS (expect LitePsmWrapper)",
            input_asset: USDC,
            output_asset: USDS,
            input_amount: parse_u256_decimals("500000", 6)?,
            target_output_amount: parse_u256_decimals("485000", 18)?,
            expected_pool: LITE_PSM_WRAPPER,
        },
        Scenario {
            name: "rETH -> WETH (route existence; RocketPool discovery is covered by unit tests)",
            input_asset: RETH,
            output_asset: WETH,
            input_amount: parse_u256_decimals("10", 18)?,
            target_output_amount: parse_u256_decimals("10", 18)?,
            expected_pool: Address::ZERO,
        },
        Scenario {
            name: "osETH -> WETH (route existence; live best path may avoid RocketPool)",
            input_asset: OSETH,
            output_asset: WETH,
            input_amount: parse_u256_decimals("10", 18)?,
            target_output_amount: parse_u256_decimals("10", 18)?,
            expected_pool: Address::ZERO,
        },
        Scenario {
            name: "osETH -> USDC (route existence)",
            input_asset: OSETH,
            output_asset: USDC,
            input_amount: parse_u256_decimals("10", 18)?,
            target_output_amount: parse_u256_decimals("9500", 6)?,
            expected_pool: Address::ZERO,
        },
        Scenario {
            name: "osETH -> USDC (medium route existence)",
            input_asset: OSETH,
            output_asset: USDC,
            input_amount: parse_u256_decimals("100", 18)?,
            target_output_amount: parse_u256_decimals("95000", 6)?,
            expected_pool: Address::ZERO,
        },
    ];

    let mut passed = 0usize;
    let mut failed = 0usize;

    for scenario in scenarios {
        tracing::info!("========================================");
        tracing::info!("scenario: {}", scenario.name);
        tracing::info!(
            input_asset = %scenario.input_asset,
            output_asset = %scenario.output_asset,
            input_amount = %scenario.input_amount,
            target_output_amount = %scenario.target_output_amount,
            expected_pool = %scenario.expected_pool,
        );

        let request = RouteRequest {
            input_asset: scenario.input_asset,
            output_asset: scenario.output_asset,
            input_amount: scenario.input_amount,
            target_output_amount: scenario.target_output_amount,
            recipient: Address::ZERO,
            incentive_factor: Decimal::from_str("1.00")?,
        };
        let pricing = RoutePricingContext {
            gas_price_wei: U256::from(1_000_000_000u64),
            native_token_price_usd: token_price_usd(WETH),
            input_token_price_usd: token_price_usd(scenario.input_asset),
            output_token_price_usd: token_price_usd(scenario.output_asset),
        };

        match dex_aggregator
            .calculate_routes(RouteCalculationRequest {
                route: request,
                pricing,
            })
            .await
        {
            Ok(result) => {
                let route = result.routes.input_to_output;
                tracing::info!(
                    "route found: steps={}, split_count={}, simulated_out={}, estimated_gas={}",
                    route.steps.len(),
                    route.split_count,
                    result.routes.simulated_amount_out,
                    result.routes.estimated_gas
                );

                for (idx, step) in route.steps.iter().enumerate() {
                    let protocol = pool_index
                        .get_pool_by_address(step.pool)
                        .map(|p| format!("{:?}", p.protocol))
                        .unwrap_or_else(|| "Unknown".to_string());
                    tracing::info!(
                        "  [step {}] protocol={}, pool={}, token_in={}, token_out={}, amount_in={}",
                        idx,
                        protocol,
                        step.pool,
                        step.token_in,
                        step.token_out,
                        step.amount_in
                    );
                }

                let has_expected = scenario.expected_pool == Address::ZERO
                    || has_expected_pool_step(&route, scenario.expected_pool);
                if has_expected {
                    passed += 1;
                    tracing::info!("  [result] PASS");
                } else {
                    failed += 1;
                    tracing::error!(
                        "  [result] FAIL: expected pool {} not found",
                        scenario.expected_pool
                    );
                }
            }
            Err(err) => {
                failed += 1;
                tracing::error!("  [result] FAIL: calculate_routes error: {err:#}");
            }
        }
    }

    tracing::info!(
        "ethereum route verification completed: pass={}, fail={}",
        passed,
        failed
    );
    if failed > 0 {
        anyhow::bail!("verification has {} failed scenarios", failed);
    }

    Ok(())
}
