//! PropAMM-only verification route generator.
//!
//! 从 aave-liquidation 项目迁入。只加载 PropAMM 池（Fermi / Stelaxis / Tempest /
//! Kipseli / Goliath / BopAmm / Jolt / TaurusFi / Metric），为每个池双向构造
//! 清算 swap case 生成路由向量，并把目标 pending block 的 **Titan stateOverride**
//! 一并导出（`titanStateDiff` / `titanTargetBlock` / `titanTargetTimestamp`），
//! 供 `tests/fork_route_execution.rs` 在回放时注入。
//!
//! 为什么需要导出 stateOverride：PropAMM 报价来自 Titan 的“下一块” prestate
//! （stateOverride 打在 oracle 合约上），历史 fork/eth_call 只有链上已落块状态，
//! 不注入这份 override 时 provider 会因读数过期/未更新而 revert
//! （如 Metric 的 `PriceProviderFailed(FeedStalled())`）。
//!
//! 与 AAVE 原版一致的保障步骤：
//! 1. 等 chain head == quoter `processed_head` 后再取 `target_block = processed_head + 1`；
//! 2. 导出 Titan stateDiff 覆盖的所有 `(account, slot)`，并强制 `target_timestamp`
//!    为 `1606824023 + 12 * slot`；
//! 3. 把同一份快照重新应用到本地 StateSpace，再按快照对齐 Metric oracle 读数
//!    （快照里缺失的 feed 直接清掉，避免本地能报价但 fork 会 revert）；
//! 4. Tempest 中不在目标快照里的 lane 清空，保证本地与回放一致。

use alloy::network::Ethereum;
use alloy::primitives::{Address, B256, U256};
use alloy::providers::{Provider, ProviderBuilder, WsConnect};
use quoter::dispatch::amm::AMM;
use quoter::propamms::bopamm_prop::titan::apply_titan_snapshot as apply_bopamm_titan_snapshot;
use quoter::propamms::fermi_prop::titan::apply_titan_snapshot as apply_fermi_titan_snapshot;
use quoter::propamms::goliath_prop::titan::apply_titan_snapshot as apply_goliath_titan_snapshot;
use quoter::propamms::jolt_prop::titan::apply_titan_snapshot as apply_jolt_titan_snapshot;
use quoter::propamms::kipseli_prop::titan::apply_titan_snapshot as apply_kipseli_titan_snapshot;
use quoter::propamms::metric_prop::titan::apply_titan_snapshot as apply_metric_titan_snapshot;
use quoter::propamms::metric_prop::types::{
    metric_compressed_oracle_slot, metric_pyth_oracle_data_slot, MetricOracleFamily,
};
use quoter::propamms::metric_prop::MetricPropPool;
use quoter::propamms::stelaxis_prop::titan::apply_titan_snapshot as apply_stelaxis_titan_snapshot;
use quoter::propamms::taurusfi_prop::titan::apply_titan_snapshot as apply_taurusfi_titan_snapshot;
use quoter::propamms::tempest_prop::titan::apply_titan_snapshot as apply_tempest_titan_snapshot;
use quoter::state_space::titan_stream::{
    fetch_overrides_snapshot, TitanOverridesSnapshot, TitanPammStreamConfig,
};
use quoter::state_space::StateSpaceBuilder;
use anyhow::{Context, Result};
use clap::Parser;
use dex_aggregator::amm_builder::build_amms_from_pool_index;
use dex_aggregator::config::{AmmSyncIntervals, DexAggregatorConfig};
use dex_aggregator::interface::{
    RouteCalculationRequest, RouteCalculator, RouteRequest, SwapRoute, SwapStep,
};
use dex_aggregator::pool_index::PoolIndex;
use dex_aggregator::pricing::RoutePricingContext;
use dex_aggregator::types::{AddressNormalizer, Protocol};
use dex_aggregator::{DexAggregator, NoopDexAggregatorNotifier};
use futures_util::StreamExt;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::str::FromStr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

const USDC: &str = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48";
const USDT: &str = "0xdac17f958d2ee523a2206206994597c13d831ec7";
const WETH: &str = "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2";
const WBTC: &str = "0x2260fac5e5542a773aa44fbcfedf7c193bc2c599";
const CBBTC: &str = "0xcbb7c0000ab88b473b1f5afd9ef808440eed33bf";
const USDE: &str = "0x4c9edd5852cd905f086c759e8383e09bff1e68b3";
const EURC: &str = "0x1abaea1f7c830bd89acc67ec4af516284b1bc33c";

#[derive(Parser, Debug)]
#[command(name = "generate_propamm_verification_routes")]
#[command(about = "Generate PropAMM-only fork-executable route vectors with Titan stateOverride")]
struct Args {
    #[arg(long, default_value = "tests/fixtures/pool_index_1.json")]
    pool_index_path: std::path::PathBuf,

    #[arg(
        long,
        default_value = "benchmarks/results/propamm_verification_routes.json"
    )]
    output: std::path::PathBuf,

    #[arg(long, env = "ETHEREUM_RPC_URL")]
    rpc_url: Option<String>,

    /// Titan data RPC（titan_getPammVenues），用于导出 fork 回放所需的 stateOverride
    #[arg(
        long,
        env = "TITAN_RPC_URL",
        default_value = "https://eu.data.titanbuilder.xyz/data"
    )]
    titan_rpc_url: String,

    /// 可选：覆盖 Titan pAMM 流 WS 地址
    #[arg(long, env = "TITAN_WS_URL")]
    titan_ws_url: Option<String>,

    /// 等待 StateSpace 订阅与 Titan 快照稳定的秒数
    #[arg(long, env = "PROPAMM_SETTLE_SECS", default_value_t = 20)]
    settle_secs: u64,

    /// 无任何 fresh PropAMM 池时的重试窗口（秒）
    #[arg(long, env = "PROPAMM_FRESH_RETRY_SECS", default_value_t = 30)]
    fresh_retry_secs: u64,

    /// 金额倍数（大额压力测试用）
    #[arg(long, env = "PROPAMM_AMOUNT_MULTIPLIER", default_value_t = 1.0)]
    amount_multiplier: f64,

    /// 只保留指定协议（逗号分隔的 Protocol 调试名，例如 MetricProp,FermiProp）
    #[arg(long, env = "PROPAMM_ONLY_PROTOCOLS")]
    protocols: Option<String>,

    #[arg(long, default_value_t = 8)]
    split_max_splits: usize,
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
    extra_data: alloy::primitives::Bytes,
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

#[derive(Serialize)]
struct TitanStateDiffEntry {
    account: String,
    slot: String,
    value: String,
}

struct TitanForkState {
    target_block: u64,
    target_timestamp: u64,
    diffs: Vec<TitanStateDiffEntry>,
    snapshot: Arc<TitanOverridesSnapshot>,
}

/// Metric 的 oracle feed 对齐：清掉最终 fork 快照无法复现的本地读数。
///
/// Titan WS 可能已经带来比目标块更新的 feed 读数；`apply_titan_snapshot`
/// 只覆盖快照里存在的 feed，不会删除缺席时本地残留的读数。若这些读数不在
/// 导出的 `titanStateDiff` 里，本地可以报价，但 fork 上的 provider 会因
/// feed 过期而 revert（`PriceProviderFailed(FeedStalled())`）。
///
/// 这里要求每个 provider 所需 feed 的 oracle 存储槽都出现在最终快照中，
/// 否则删除该 feed 的本地读数，让 quote 失败并在生成阶段跳过该池。
/// 返回 provider 所需、但 oracle 存储槽不在最终 Titan 快照里的 feed。
fn metric_missing_feeds(
    pool: &MetricPropPool,
    snapshot_slots: &HashSet<(Address, B256)>,
) -> Vec<B256> {
    let mut missing: Vec<B256> = Vec::new();
    for (oracle, feed_id) in pool.provider.model.oracle_inputs() {
        let slot = match MetricOracleFamily::from_address(oracle) {
            MetricOracleFamily::CompressedV1 => Some(metric_compressed_oracle_slot(feed_id)),
            MetricOracleFamily::PythOracle | MetricOracleFamily::ChainlinkOracle => {
                Some(metric_pyth_oracle_data_slot(feed_id))
            }
            MetricOracleFamily::Unknown => None,
        };
        let present = slot.is_some_and(|slot| snapshot_slots.contains(&(oracle, slot)));
        if !present {
            missing.push(feed_id);
        }
    }
    missing
}

fn align_metric_oracle_readings(
    pool: &mut MetricPropPool,
    snapshot_slots: &HashSet<(Address, B256)>,
) {
    let missing = metric_missing_feeds(pool, snapshot_slots);
    // 只要有任一所需 feed 的 oracle 存储槽不在最终快照里，这个池的读数就无法在
    // 回放时复现（provider 可能仍会读 source/其它 aux feed，链上必然 revert），
    // 因此整池清空读数，让 quote 失败并在生成阶段跳过该池。
    if !missing.is_empty() {
        pool.oracle_readings.clear();
        warn!(
            pool = %pool.pool_address,
            missing_feeds = missing.len(),
            "cleared Metric oracle readings not backed by the final Titan snapshot"
        );
    }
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

fn token_price(token: Address) -> f64 {
    let token = token.to_string().to_lowercase();
    match token.as_str() {
        WETH => 1633.84,
        WBTC => 50_894.35,
        CBBTC => 50_856.75,
        USDC | USDT | USDE => 1.0,
        EURC => 1.08,
        _ => 1.0,
    }
}

fn is_propamm_protocol(protocol: Protocol) -> bool {
    matches!(
        protocol,
        Protocol::FermiProp
            | Protocol::StelaxisProp
            | Protocol::TempestProp
            | Protocol::KipseliProp
            | Protocol::GoliathProp
            | Protocol::BopAmmProp
            | Protocol::JoltProp
            | Protocol::TaurusFiProp
            | Protocol::MetricProp
    )
}

fn is_fresh(amm: &AMM) -> bool {
    match amm {
        AMM::FermiPropPool(pool) => pool.lane_is_fresh(),
        AMM::StelaxisPropPool(pool) => pool.lane_is_fresh(),
        AMM::TempestPropPool(pool) => pool.lane_is_fresh(),
        AMM::KipseliPropPool(pool) => pool.lane_is_fresh(),
        AMM::GoliathPropPool(pool) => pool.quote_is_fresh(),
        AMM::BopAmmPropPool(pool) => pool.quote_is_fresh(),
        AMM::JoltPropPool(pool) => pool.quote_is_fresh(),
        AMM::TaurusFiPropPool(pool) => pool.lane_is_fresh(),
        AMM::MetricPropPool(pool) => pool.quote_is_fresh(),
        _ => false,
    }
}

fn amount_in_for_decimals(decimals: u8) -> f64 {
    match decimals {
        d if d >= 18 => 1.0,
        8 => 0.1,
        6 => 1_000.0,
        _ => 1.0,
    }
}

fn pad_bytes32(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if hex.is_empty() || hex.len() > 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some(format!("0x{:0>64}", hex.to_ascii_lowercase()))
}

/// 拉取目标 pending block 的 Titan stateOverride，供收放（replay）使用。
///
/// Titan 的 taker state stream 是“下一块”的 prestate；fork/eth_call 只包含链上
/// 已经落块的状态，必须把该 stateOverride 注入，并把区块上下文调到目标
/// block（number / timestamp），Kipseli/Goliath/Metric 等 venue 才会真正接受
/// 报价而不是因读数未落链而 revert。
async fn fetch_titan_fork_state(target_block: u64, rpc_url: &str) -> Result<TitanForkState> {
    let fetched = fetch_overrides_snapshot(rpc_url)
        .await
        .map_err(|e| anyhow::anyhow!("failed to fetch Titan pAMM venues for fork state: {e}"))?;
    let mut snapshot = (*fetched).clone();
    let mut available_blocks: Vec<u64> = snapshot
        .venues
        .iter()
        .filter_map(|venue| venue.block_number)
        .collect();
    available_blocks.sort_unstable();
    available_blocks.dedup();
    snapshot
        .venues
        .retain(|venue| venue.block_number == Some(target_block));
    if snapshot.venues.is_empty() {
        anyhow::bail!(
            "Titan titan_getPammVenues has no venue for target block {}; available blocks={:?}",
            target_block,
            available_blocks
        );
    }

    let slot = snapshot
        .venues
        .iter()
        .filter_map(|venue| venue.slot)
        .max()
        .context("Titan target venue snapshot missing slot")?;
    // Beacon genesis timestamp + 12s * slot。Titan 的 Kipseli/Stelaxis/Goliath
    // 在 quote/getState 时要求 block.timestamp 精确等于目标 block 的时间。
    let target_timestamp = 1_606_824_023u64.saturating_add(slot.saturating_mul(12));
    snapshot.slot = Some(slot);
    snapshot.block_number = Some(target_block);

    let mut diff_map: BTreeMap<(String, String), String> = BTreeMap::new();
    for venue in &snapshot.venues {
        for (account, account_override) in &venue.accounts {
            let account = format!("{account:#x}").to_ascii_lowercase();
            for (slot, value) in account_override
                .state_diff
                .iter()
                .chain(account_override.state.iter())
            {
                let Some(slot) = pad_bytes32(&format!("{slot:#x}")) else {
                    continue;
                };
                let Some(value) = pad_bytes32(&format!("{value:#x}")) else {
                    continue;
                };
                diff_map.insert((account.clone(), slot), value);
            }
        }
    }
    let diffs = diff_map
        .into_iter()
        .map(|((account, slot), value)| TitanStateDiffEntry {
            account,
            slot,
            value,
        })
        .collect();
    Ok(TitanForkState {
        target_block,
        target_timestamp,
        diffs,
        snapshot: Arc::new(snapshot),
    })
}

fn build_config(args: &Args) -> DexAggregatorConfig {
    DexAggregatorConfig {
        chain_id: 1,
        enabled: true,
        pool_index_path: args.pool_index_path.clone(),
        wrapped_native: WETH.parse().expect("valid WETH address"),
        native_aliases: Vec::new(),
        bridge_tokens: vec![
            WETH.parse().unwrap(),
            USDC.parse().unwrap(),
            USDT.parse().unwrap(),
            WBTC.parse().unwrap(),
            WSTETH.parse().unwrap(),
        ],
        ignored_tokens: HashSet::new(),
        split_max_splits: args.split_max_splits,
        split_routing_threshold_usd: dex_aggregator::aggregator::SPLIT_ROUTING_THRESHOLD_USD,
        realtime_ws_endpoints: Vec::new(),
        sync_intervals: AmmSyncIntervals::default(),
    }
}

const WSTETH: &str = "0x7f39c581f595b53c5cb19bd0b3f8da6c935e2ca0";

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let args = Args::parse();
    info!("Initializing propAMM-only verification route generation...");

    let rpc_url = args
        .rpc_url
        .clone()
        .or_else(|| std::env::var("MAINNET_RPC_URL").ok())
        .context("missing --rpc-url / ETHEREUM_RPC_URL / MAINNET_RPC_URL")?;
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

    let weth: Address = WETH.parse().unwrap();
    let full_index = PoolIndex::load_from_ndjson(
        args.pool_index_path.to_string_lossy().as_ref(),
        AddressNormalizer::new(weth, Vec::new()),
    )?;
    let only_protocols: Option<HashSet<String>> = args.protocols.as_ref().map(|raw| {
        raw.split(',')
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty())
            .collect()
    });
    let prop_addresses: HashSet<Address> = full_index
        .get_all_pools()
        .filter(|pool| is_propamm_protocol(pool.protocol))
        .filter(|pool| {
            only_protocols.as_ref().is_none_or(|only| {
                only.contains(&format!("{:?}", pool.protocol).to_ascii_lowercase())
            })
        })
        .map(|pool| pool.address)
        .collect();
    let pool_index = Arc::new(full_index.filtered_by_addresses(&prop_addresses));
    info!(
        "propAMM-only pool index: {} pools / {} pairs",
        pool_index.pool_count(),
        pool_index.pair_count()
    );

    let all_amms = build_amms_from_pool_index(&pool_index);
    info!("Built {} propAMM AMM instances", all_amms.len());

    let mut state_builder = StateSpaceBuilder::new(provider.clone())
        .with_amms(all_amms)
        .with_rate_sync_interval(Duration::from_secs(60));
    if args.titan_ws_url.is_some() {
        let mut titan_cfg = TitanPammStreamConfig::default();
        if let Some(ws_url) = &args.titan_ws_url {
            titan_cfg.ws_url = ws_url.clone();
        }
        titan_cfg.rpc_url = args.titan_rpc_url.clone();
        info!(ws_url = %titan_cfg.ws_url, "using overridden Titan WS URL");
        state_builder = state_builder.with_titan_pamm_stream(Some(titan_cfg));
    }
    let state_manager = Arc::new(state_builder.sync().await?);
    info!(
        "Initial propAMM state sync complete: processed_head={}",
        state_manager.realtime_head.load(Ordering::Relaxed)
    );

    let subscribe_manager = state_manager.clone();
    tokio::spawn(async move {
        loop {
            match subscribe_manager.subscribe().await {
                Ok(mut stream) => {
                    while let Some(res) = stream.next().await {
                        if let Err(e) = res {
                            warn!("StateSpace subscribe error: {}", e);
                            break;
                        }
                    }
                }
                Err(e) => warn!("StateSpace subscribe init error: {}", e),
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });

    // 固定等待订阅/回填和 Titan 快照稳定；之后逐个检查相关池子的 fresh 状态，
    // 不做“任意一个 fresh 就继续”的判断。
    let settle_secs = args.settle_secs;
    info!(
        "Waiting {}s for StateSpace subscription and Titan snapshots...",
        settle_secs
    );
    tokio::time::sleep(Duration::from_secs(settle_secs)).await;

    let mut processed_head = state_manager.realtime_head.load(Ordering::Relaxed);
    let mut snapshot_block = provider.get_block_number().await?;
    info!(
        "After settle: processed_head={}, chain_head={}",
        processed_head, snapshot_block
    );

    // 等 processed_head 追平 chain head 后再选 target；否则 Titan RPC 返回的是
    // 下一个 pending block（processed+2），stateOverride 会找不到 target block。
    let align_deadline = Instant::now() + Duration::from_secs(60);
    while processed_head != snapshot_block && Instant::now() < align_deadline {
        tokio::time::sleep(Duration::from_millis(500)).await;
        processed_head = state_manager.realtime_head.load(Ordering::Relaxed);
        snapshot_block = provider.get_block_number().await?;
    }
    info!(
        "After head alignment: processed_head={}, chain_head={}",
        processed_head, snapshot_block
    );

    let fresh_deadline = Instant::now() + Duration::from_secs(args.fresh_retry_secs);
    let mut total_fresh;
    let mut attempt = 0usize;
    loop {
        let fresh_map: HashMap<Address, bool> = {
            let state_guard = state_manager.state.read().await;
            let mut counts: HashMap<Protocol, (usize, usize)> = HashMap::new();
            let mut map = HashMap::new();
            for pool in pool_index.get_all_pools() {
                let fresh = state_guard
                    .state
                    .get(&pool.address)
                    .map(|amm| is_fresh(amm.as_ref()))
                    .unwrap_or(false);
                map.insert(pool.address, fresh);
                let entry = counts.entry(pool.protocol).or_default();
                entry.0 += 1;
                if fresh {
                    entry.1 += 1;
                }
                if attempt == 0 {
                    info!(
                        protocol = ?pool.protocol,
                        pool = %pool.address,
                        fresh,
                        "propAMM pool freshness"
                    );
                }
            }
            for (protocol, (total, fresh)) in &counts {
                info!(
                    attempt,
                    ?protocol,
                    total,
                    fresh,
                    "propAMM freshness summary"
                );
            }
            map
        };
        total_fresh = fresh_map.values().filter(|v| **v).count();
        info!(
            attempt,
            "Fresh propAMM pools: {}/{}",
            total_fresh,
            fresh_map.len()
        );
        if total_fresh > 0 || Instant::now() >= fresh_deadline {
            break;
        }
        attempt += 1;
        info!("No fresh propAMM pool at this instant; rechecking after 1s...");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    if total_fresh == 0 {
        anyhow::bail!(
            "no propAMM pool is fresh after {}s settle and {}s retry; refusing to write routes",
            settle_secs,
            args.fresh_retry_secs
        );
    }

    // 必须等 processed_head 追平链头再取 target = processed_head + 1（与 AAVE 原版
    // 一致）：本地 StateSpace 的状态 pin 在 processed_head，Titan 报价针对它之后
    // 的 pending 块。HTTP-only 端点不支持 eth_subscribe("newHeads")，processed_head
    // 不会前进，这里直接报错而不是用链头硬凑（否则本地状态会落后十几块、回放出现
    // 几十 bps 偏差）。使用 WebSocket RPC 即可。
    if snapshot_block != processed_head {
        anyhow::bail!(
            "chain head ({snapshot_block}) and quoter processed_head ({processed_head}) did not converge after 60s; \
             the RPC endpoint likely does not support eth_subscribe (HTTP-only?); use a WebSocket RPC (--rpc-url wss://...) \
             so quoter realtime_head can track the chain head"
        );
    }
    let mut target_block = processed_head.saturating_add(1);
    let capture_deadline = Instant::now() + Duration::from_secs(45);
    let titan_fork_state = loop {
        match fetch_titan_fork_state(target_block, &args.titan_rpc_url).await {
            Ok(state) => {
                let head_after_fetch = state_manager.realtime_head.load(Ordering::Relaxed);
                if head_after_fetch == processed_head {
                    break state;
                }
                warn!(
                    processed_head,
                    head_after_fetch,
                    target_block,
                    "realtime_head advanced during Titan snapshot capture; retrying"
                );
                processed_head = head_after_fetch;
                target_block = processed_head.saturating_add(1);
            }
            Err(e) => {
                let head_now = state_manager.realtime_head.load(Ordering::Relaxed);
                if head_now != processed_head {
                    info!(
                        old = processed_head,
                        new = head_now,
                        "processed_head advanced while fetching target block; retrying"
                    );
                    processed_head = head_now;
                    target_block = processed_head.saturating_add(1);
                } else if Instant::now() >= capture_deadline {
                    return Err(e).context(
                        "failed to capture Titan fork state after retrying head-alignment",
                    );
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
        if Instant::now() >= capture_deadline {
            anyhow::bail!(
                "failed to capture Titan fork state for target block {} within 45s",
                target_block
            );
        }
    };

    info!(
        target_block = titan_fork_state.target_block,
        target_timestamp = titan_fork_state.target_timestamp,
        state_diff = titan_fork_state.diffs.len(),
        "captured Titan stateOverride for fork replay"
    );

    // Re-apply the very same RPC snapshot to the local state before routing.
    // The WS stream may have consumed a newer same-block pair snapshot while the
    // HTTP fetch was in flight; using different snapshots for local quotes and
    // for the exported stateDiff made Tempest lanes disappear from the replay.
    let snapshot_slots: HashSet<(Address, B256)> = titan_fork_state
        .diffs
        .iter()
        .filter_map(|entry| {
            Some((
                Address::from_str(&entry.account).ok()?,
                B256::from_str(&entry.slot).ok()?,
            ))
        })
        .collect();
    {
        let snapshot = titan_fork_state.snapshot.clone();
        let mut state = state_manager.state.write().await;
        let addresses: Vec<Address> = state.state.keys().copied().collect();
        for address in addresses {
            let Some(amm) = state.get_mut_cow(&address) else {
                continue;
            };
            match amm {
                AMM::FermiPropPool(pool) => {
                    let _ = apply_fermi_titan_snapshot(pool, snapshot.as_ref());
                }
                AMM::StelaxisPropPool(pool) => {
                    let _ = apply_stelaxis_titan_snapshot(pool, snapshot.as_ref());
                }
                AMM::TempestPropPool(pool) => {
                    let _ = apply_tempest_titan_snapshot(pool, snapshot.as_ref());
                }
                AMM::KipseliPropPool(pool) => {
                    let _ = apply_kipseli_titan_snapshot(pool, snapshot.as_ref());
                }
                AMM::GoliathPropPool(pool) => {
                    let _ = apply_goliath_titan_snapshot(pool, snapshot.as_ref());
                }
                AMM::BopAmmPropPool(pool) => {
                    let _ = apply_bopamm_titan_snapshot(pool, snapshot.as_ref());
                }
                AMM::JoltPropPool(pool) => {
                    let _ = apply_jolt_titan_snapshot(pool, snapshot.as_ref());
                }
                AMM::TaurusFiPropPool(pool) => {
                    let _ = apply_taurusfi_titan_snapshot(pool, snapshot.as_ref());
                }
                AMM::MetricPropPool(pool) => {
                    let _ = apply_metric_titan_snapshot(pool, snapshot.as_ref());
                    align_metric_oracle_readings(pool, &snapshot_slots);
                }
                _ => {}
            }
        }
    }
    info!("applied captured Titan snapshot to local StateSpace before route generation");

    // Tempest's apply only touches pairs present in the snapshot; a dropped
    // pair keeps its previous lane, and lane_is_fresh accepts lane_block >
    // processed_head. Such a lane can be "fresh" locally while its slot is not
    // in the exported stateOverride (and reverts on the fork). Clear Tempest
    // lanes for pairs absent from this target snapshot so local and fork agree.
    {
        let snapshot = titan_fork_state.snapshot.clone();
        let mut state = state_manager.state.write().await;
        let addresses: Vec<Address> = state.state.keys().copied().collect();
        let mut cleared = 0usize;
        for address in addresses {
            let Some(amm) = state.get_mut_cow(&address) else {
                continue;
            };
            if let AMM::TempestPropPool(pool) = amm {
                let active = snapshot.venues.iter().any(|venue| {
                    venue.quote_address == pool.venue
                        && venue.asset_pairs.iter().any(|pair| {
                            (pair.token_1 == pool.token0 && pair.token_2 == pool.token1)
                                || (pair.token_1 == pool.token1 && pair.token_2 == pool.token0)
                        })
                });
                if !active && pool.lane_block.is_some() {
                    pool.lane_block = None;
                    pool.lane_slot = None;
                    cleared += 1;
                }
            }
        }
        if cleared > 0 {
            info!(cleared, "cleared Tempest lanes absent from target snapshot");
        }
    }

    // 有的 Metric 池所需 feed 并不在导出的 stateDiff 里（align 已清掉读数），但
    // 后台 Titan 流在生成期间可能把读数补回来；这里直接从 PoolIndex 移除这些池，
    // 保证本地选路只用“快照可复现”的池，与回放结果一致。
    let blocked_metric_pools: HashSet<Address> = {
        let state_guard = state_manager.state.read().await;
        state_guard
            .state
            .values()
            .filter_map(|amm| match amm.as_ref() {
                AMM::MetricPropPool(pool)
                    if !metric_missing_feeds(pool, &snapshot_slots).is_empty() =>
                {
                    Some(pool.pool_address)
                }
                _ => None,
            })
            .collect()
    };
    let pool_index = if blocked_metric_pools.is_empty() {
        pool_index
    } else {
        warn!(
            count = blocked_metric_pools.len(),
            "excluding Metric pools whose oracle feeds are not backed by the exported Titan stateDiff"
        );
        let allowed: HashSet<Address> = pool_index
            .get_all_pools()
            .map(|pool| pool.address)
            .filter(|address| !blocked_metric_pools.contains(address))
            .collect();
        Arc::new(pool_index.filtered_by_addresses(&allowed))
    };

    let config = build_config(&args);
    let aggregator: DexAggregator<Ethereum, _> = DexAggregator::new(
        pool_index.clone(),
        state_manager.clone(),
        config,
        Arc::new(NoopDexAggregatorNotifier),
    )
    .await;

    // Build one swap case per propAMM pool in both directions.
    let amount_multiplier = args.amount_multiplier;
    let mut cases: Vec<(String, Address, Address, U256, U256)> = Vec::new();
    {
        let mut pool_list: Vec<_> = pool_index.get_all_pools().cloned().collect();
        pool_list.sort_by(|a, b| {
            (format!("{:?}", a.protocol), a.address).cmp(&(format!("{:?}", b.protocol), b.address))
        });
        for pool in pool_list {
            if pool.tokens.len() < 2 {
                continue;
            }
            for (token_in, token_out) in [
                (pool.tokens[0].normalized, pool.tokens[1].normalized),
                (pool.tokens[1].normalized, pool.tokens[0].normalized),
            ] {
                let decimals_in = aggregator
                    .token_decimals
                    .get(&token_in)
                    .copied()
                    .unwrap_or(18);
                let decimals_out = aggregator
                    .token_decimals
                    .get(&token_out)
                    .copied()
                    .unwrap_or(18);
                let amount_units = amount_in_for_decimals(decimals_in) * amount_multiplier;
                let amount_in = U256::from((amount_units * 10f64.powi(decimals_in as i32)) as u128);
                let value_usd = amount_units * token_price(token_in);
                let debt_usd = value_usd / 1.06;
                let debt_units = debt_usd / token_price(token_out);
                let debt_to_cover =
                    U256::from((debt_units * 10f64.powi(decimals_out as i32)) as u128);
                let name = format!(
                    "PropAMM {:?} {} -> {} {:?} x{}",
                    pool.protocol,
                    short_addr(token_in),
                    short_addr(token_out),
                    pool.address,
                    amount_multiplier
                );
                cases.push((name, token_in, token_out, amount_in, debt_to_cover));
            }
        }
    }
    info!("Built {} propAMM-only swap cases", cases.len());

    let mut output_routes = Vec::new();
    let mut protocol_steps: HashMap<u8, usize> = HashMap::new();
    for (name, token_in, token_out, amount_in, debt_to_cover) in cases {
        let request = RouteRequest {
            input_asset: token_in,
            output_asset: token_out,
            input_amount: amount_in,
            target_output_amount: debt_to_cover,
            recipient: Address::ZERO,
            incentive_factor: rust_decimal::Decimal::from_str("1.06").unwrap(),
        };
        let pricing = RoutePricingContext {
            gas_price_wei: U256::from(1_000_000_000u64),
            native_token_price_usd: token_price(WETH.parse().unwrap()),
            input_token_price_usd: token_price(token_in),
            output_token_price_usd: token_price(token_out),
        };
        match aggregator
            .calculate_routes(RouteCalculationRequest {
                route: request,
                pricing,
            })
            .await
        {
            Ok(result) => {
                let route = result.routes.input_to_output;
                if route.steps.is_empty() {
                    warn!(name = %name, "No propAMM route found");
                    continue;
                }
                for step in &route.steps {
                    *protocol_steps.entry(step.protocol_id).or_default() += 1;
                }
                output_routes.push(VerificationRoute {
                    name: name.clone(),
                    token_in,
                    token_out,
                    amount_in,
                    expected_amount_out: result.routes.simulated_amount_out,
                    expected_gas: result.routes.input_to_output_gas,
                    route: JsonSwapRoute::from(route.clone()),
                });
                info!(
                    name = %name,
                    splits = route.split_count,
                    steps = route.steps.len(),
                    out = %result.routes.simulated_amount_out,
                    "PropAMM route found"
                );
            }
            Err(e) => {
                warn!(name = %name, error = %e, "Failed to calculate propAMM route");
            }
        }
    }

    info!(
        routes = output_routes.len(),
        protocol_steps = ?protocol_steps,
        "propAMM route protocol distribution"
    );

    let head_after_routes = state_manager.realtime_head.load(Ordering::Relaxed);
    if head_after_routes != processed_head {
        anyhow::bail!(
            "realtime_head advanced from {} to {} during propAMM route generation; rerun for a single-block snapshot",
            processed_head,
            head_after_routes
        );
    }

    if let Some(parent) = args.output.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json_output = serde_json::json!({
        "snapshotBlock": processed_head,
        "processedHead": processed_head,
        "freshPools": total_fresh,
        "titanTargetBlock": titan_fork_state.target_block,
        "titanTargetTimestamp": titan_fork_state.target_timestamp,
        "titanStateDiffCount": titan_fork_state.diffs.len(),
        "titanStateDiff": titan_fork_state.diffs,
        "routes": output_routes,
        "count": output_routes.len()
    });
    std::fs::write(&args.output, serde_json::to_string_pretty(&json_output)?)?;
    info!(
        "Saved {} routes to {}",
        output_routes.len(),
        args.output.display()
    );

    if output_routes.is_empty() {
        anyhow::bail!("no propAMM routes were generated");
    }

    Ok(())
}

fn short_addr(address: Address) -> String {
    let s = address.to_string();
    format!("{}..{}", &s[..6], &s[s.len() - 4..])
}
