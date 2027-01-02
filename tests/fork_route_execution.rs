//! Mainnet execution check for generated `SwapRoute` vectors.
//!
//! This is the Rust replacement for the old Foundry harness: it executes every
//! `SwapRoute` through the real deployed `DexRouter` against historical mainnet
//! state and asserts that it succeeds and returns a positive output.
//!
//! Two execution back-ends are supported:
//!
//! - `direct` (default): a single `eth_call` against an archive RPC node with
//!   `stateDiff` overrides that fund the router with the input token. No local
//!   node, no state writes, one or two RPC requests per route. If the vector
//!   file exports Titan's pending-block stateOverride (`titanStateDiff` /
//!   `titanTargetBlock` / `titanTargetTimestamp`), those overrides are merged
//!   into the same `stateDiff` and the call runs at `snapshotBlock` (state
//!   after N) with `blockOverrides` moving the block context to the target
//!   pending block (number + timestamp), mirroring the Aave Foundry replay.
//! - `anvil`: forks mainnet through `anvil`, funds the router by writing the
//!   balance mapping slot, applies `titanStateDiff` via `anvil_setStorageAt`
//!   and moves the fork to the target block timestamp, executes `eth_call`
//!   and then sends a real transaction (`FORK_MODE=anvil`).
//!
//! Requirements:
//! - `MAINNET_RPC_URL` (or `ETHEREUM_RPC_URL`) pointing at an archive-capable RPC
//!   that supports the `eth_call` state-override argument in `direct` mode
//! - `anvil` binary (Foundry) only for `anvil` mode. When no RPC env var is set,
//!   the test skips itself.
//!
//! Optional environment overrides:
//! - `FORK_MODE`            `direct` (default) or `anvil`
//! - `DEX_ROUTER_ADDRESS`   deployed `DexRouter` (default: latest mainnet deployment)
//! - `ROUTES_JSON_PATH`     route vector file (default: `tests/fixtures/verification_routes.json`)
//! - `FORK_LATEST=true`     execute against latest state instead of `snapshotBlock`
//! - `ROUTE_START` / `ROUTE_LIMIT`  slice of route vectors to execute
//! - `ROUTE_TOLERANCE_BPS`  optional assertion on |executed - expected| / expected
//! - `FORK_WORKERS`         concurrent routes/requests (default 4)
//! - `ANVIL_BIN`            explicit path to the `anvil` executable

#![allow(non_snake_case)]

use alloy::primitives::{address, keccak256, Address, Bytes, B256, U256, U512};
use alloy::providers::{Provider, ProviderBuilder};
use alloy::sol;
use alloy::sol_types::SolCall;
use anyhow::{anyhow, bail, Context, Result};
use futures_util::stream::{self, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::time::sleep;

/// Latest mainnet `DexRouter` deployment (aave-liquidation broadcast, 2026-12-30).
/// Override with `DEX_ROUTER_ADDRESS` when validating older route baselines or a
/// new deployment.
const DEFAULT_DEX_ROUTER: Address = address!("7c11dcf8f72e81d6a0ee44c33800641820c125f0");

/// Anvil's first deterministic dev account (unlocked in the forked node).
const DEFAULT_ACCOUNT: Address = address!("f39Fd6e51aad88F6F4ce6aB8827279cffFb92266");

/// Candidate `balanceOf` mapping slots probed when funding the router.
const MAX_BALANCE_SLOT_SEARCH: u64 = 128;

/// Base value used while probing candidate balance slots. Any value works as
/// long as it is large enough to be distinguishable from a real balance.
const SLOT_PROBE_BASE: U256 = U256::from_limbs([1_000_000_000_000_000_000u64, 0, 0, 0]);

const RPC_ATTEMPTS: u32 = 4;

// Minimal ABI boundary only: the struct layouts and `swap()` signature the
// executor exposes. No router implementation / protocol logic lives here.
sol! {
    struct SwapStep {
        uint8 protocolId;
        address pool;
        address tokenIn;
        address tokenOut;
        uint256 amountIn;
        bytes extraData;
    }

    struct SwapRoute {
        SwapStep[] steps;
        uint256 minAmountOut;
        address recipient;
        uint256 deadline;
    }

    interface IDexRouter {
        function swap(SwapRoute calldata route) external payable returns (uint256 amountOut);
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RouteVectorFile {
    snapshot_block: u64,
    #[allow(dead_code)]
    count: usize,
    /// PropAMM 生成器导出的 Titan pending-block 上下文（见
    /// `generate_propamm_verification_routes`）：目标块号/时间戳与 stateDiff。
    #[serde(default)]
    titan_target_block: Option<u64>,
    #[serde(default)]
    titan_target_timestamp: Option<u64>,
    #[serde(default)]
    titan_state_diff: Vec<TitanStateDiffEntry>,
    routes: Vec<RouteVector>,
}

#[derive(Debug, Clone, Deserialize)]
struct TitanStateDiffEntry {
    account: String,
    slot: String,
    value: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RouteVector {
    name: String,
    token_in: Address,
    token_out: Address,
    amount_in: String,
    expected_amount_out: String,
    route: JsonSwapRoute,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsonSwapRoute {
    steps: Vec<JsonSwapStep>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsonSwapStep {
    protocol_id: u8,
    pool: Address,
    token_in: Address,
    token_out: Address,
    amount_in: String,
    extra_data: String,
}

struct AnvilFork {
    child: Child,
}

impl Drop for AnvilFork {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Debug)]
struct RouteOutcome {
    amount_out: U256,
    expected_amount_out: U256,
    recipient_balance_delta: Option<U256>,
    gas_used: Option<U256>,
}

fn env_truthy(name: &str) -> bool {
    matches!(
        env::var(name).ok().as_deref(),
        Some("1") | Some("true") | Some("TRUE") | Some("yes")
    )
}

fn find_anvil() -> Option<PathBuf> {
    if let Ok(explicit) = env::var("ANVIL_BIN") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Ok(path_var) = env::var("PATH") {
        for dir in path_var.split(':') {
            let candidate = Path::new(dir).join("anvil");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Ok(home) = env::var("HOME") {
        let candidate = Path::new(&home).join(".foundry/bin/anvil");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind local test port");
    listener.local_addr().expect("local addr").port()
}

fn spawn_anvil(
    anvil: &Path,
    rpc_url: &str,
    fork_block: Option<u64>,
    port: u16,
) -> Result<AnvilFork> {
    let mut cmd = Command::new(anvil);
    cmd.arg("--fork-url")
        .arg(rpc_url)
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--no-rate-limit");
    if let Some(block) = fork_block {
        cmd.arg("--fork-block-number").arg(block.to_string());
    }
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    let child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn anvil at {}", anvil.display()))?;
    Ok(AnvilFork { child })
}

fn addr_hex(addr: Address) -> String {
    format!("0x{}", hex::encode(addr.as_slice()))
}

fn bytes_hex(data: &[u8]) -> String {
    format!("0x{}", hex::encode(data))
}

fn b256_hex(value: B256) -> String {
    format!("0x{}", hex::encode(value.as_slice()))
}

fn u256_hex32(value: U256) -> String {
    format!("0x{}", hex::encode(value.to_be_bytes::<32>()))
}

fn hex_decode(s: &str) -> Result<Bytes> {
    let trimmed = s
        .trim()
        .strip_prefix("0x")
        .or_else(|| s.trim().strip_prefix("0X"))
        .unwrap_or(s.trim());
    let bytes = hex::decode(trimmed).map_err(|err| anyhow!("invalid hex '{s}': {err}"))?;
    Ok(Bytes::from(bytes))
}

fn parse_hex_u256(s: &str) -> Result<U256> {
    let trimmed = s.trim().strip_prefix("0x").unwrap_or(s.trim());
    if trimmed.is_empty() {
        return Ok(U256::ZERO);
    }
    U256::from_str_radix(trimmed, 16).map_err(|err| anyhow!("invalid u256 hex '{s}': {err}"))
}

fn mapping_slot(owner: Address, slot: u64) -> B256 {
    let mut buf = [0u8; 64];
    buf[12..32].copy_from_slice(owner.as_slice());
    buf[32..64].copy_from_slice(&U256::from(slot).to_be_bytes::<32>());
    keccak256(buf)
}

fn balance_of_calldata(owner: Address) -> Vec<u8> {
    let mut data = Vec::with_capacity(36);
    data.extend_from_slice(&[0x70, 0xa0, 0x82, 0x31]); // balanceOf(address)
    data.extend_from_slice(&[0u8; 12]);
    data.extend_from_slice(owner.as_slice());
    data
}

fn is_transient_rpc_error(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}").to_lowercase();
    [
        "connection error",
        "error sending request",
        "peer closed",
        "unexpected eof",
        "timed out",
        "too many requests",
        "bad gateway",
        "service unavailable",
        "tls handshake",
        "econnreset",
        "reset by peer",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// `raw_request` with retries: public/paid RPC endpoints drop connections
/// routinely, and a single dropped TLS handshake must not abort a route.
async fn rpc_request(provider: &impl Provider, method: &str, params: Vec<Value>) -> Result<Value> {
    let mut last_err = None;
    for attempt in 1..=RPC_ATTEMPTS {
        let result: Result<Value, _> = provider
            .raw_request::<_, Value>(method.to_string().into(), params.clone())
            .await;
        match result {
            Ok(value) => return Ok(value),
            Err(err) => {
                let err = anyhow!("{method} failed: {err:?}");
                if !is_transient_rpc_error(&err) || attempt == RPC_ATTEMPTS {
                    return Err(err);
                }
                sleep(Duration::from_millis(400 * u64::from(attempt))).await;
                last_err = Some(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("{method} failed")))
}

fn state_override(token: Address, entries: &[(B256, U256)]) -> Value {
    let mut state_diff = serde_json::Map::with_capacity(entries.len());
    for (slot, value) in entries {
        state_diff.insert(b256_hex(*slot), Value::String(u256_hex32(*value)));
    }
    json!({ addr_hex(token): { "stateDiff": Value::Object(state_diff) } })
}

/// 把导出文件里的 `titanStateDiff` 聚合成 `eth_call` 的 stateOverride 对象
/// （account → { stateDiff: { slot: value } }）。
fn titan_state_override(entries: &[TitanStateDiffEntry]) -> Value {
    let mut accounts = serde_json::Map::new();
    for entry in entries {
        let account = entry.account.to_ascii_lowercase();
        let slot_obj = accounts
            .entry(account)
            .or_insert_with(|| json!({ "stateDiff": {} }));
        if let Some(diff) = slot_obj.get_mut("stateDiff").and_then(Value::as_object_mut) {
            diff.insert(entry.slot.clone(), Value::String(entry.value.clone()));
        }
    }
    Value::Object(accounts)
}

/// 把单个账户的余额 `stateDiff` 合并进已有的 Titan stateOverride。
fn merge_state_override(base: &Value, token: Address, entries: &[(B256, U256)]) -> Value {
    let mut merged = base.as_object().cloned().unwrap_or_default();
    let key = addr_hex(token);
    let account = merged
        .entry(key)
        .or_insert_with(|| json!({ "stateDiff": {} }));
    if let Some(diff) = account.get_mut("stateDiff").and_then(Value::as_object_mut) {
        for (slot, value) in entries {
            diff.insert(b256_hex(*slot), Value::String(u256_hex32(*value)));
        }
    }
    Value::Object(merged)
}

async fn eth_call_at(
    provider: &impl Provider,
    from: Address,
    to: Address,
    data: &[u8],
    block_tag: &str,
    overrides: Option<Value>,
    block_overrides: Option<Value>,
) -> Result<Bytes> {
    let tx = json!({
        "from": addr_hex(from),
        "to": addr_hex(to),
        "data": bytes_hex(data),
    });
    let mut params = vec![tx, json!(block_tag)];
    if overrides.is_some() || block_overrides.is_some() {
        params.push(overrides.unwrap_or_else(|| json!({})));
    }
    if let Some(block_overrides) = block_overrides {
        params.push(block_overrides);
    }
    let result = rpc_request(provider, "eth_call", params).await?;
    let text = result
        .as_str()
        .ok_or_else(|| anyhow!("eth_call returned non-string result: {result}"))?;
    hex_decode(text)
}

/// `balanceOf(holder)` on `token`, optionally with a single storage slot
/// overridden on the token contract.
async fn balance_with_override(
    provider: &impl Provider,
    token: Address,
    holder: Address,
    override_entries: Option<&[(B256, U256)]>,
    block_tag: &str,
) -> Result<U256> {
    let data = balance_of_calldata(holder);
    let overrides = override_entries.map(|entries| state_override(token, entries));
    let out = eth_call_at(provider, holder, token, &data, block_tag, overrides, None)
        .await
        .with_context(|| format!("balanceOf failed for token {}", addr_hex(token)))?;
    if out.len() < 32 {
        bail!(
            "short balanceOf return for token {}: {} bytes",
            addr_hex(token),
            out.len()
        );
    }
    Ok(U256::from_be_slice(&out[out.len() - 32..]))
}

/// Locate the raw storage key that backs `balanceOf(holder)` inside `token`
/// without writing state.
///
/// Fast path: every candidate mapping slot 0..MAX is overridden with a
/// distinct value in a single `eth_call`; a plain ERC20 mapping echoes it
/// back. Share-based tokens (ERC4626) are found by bisecting on "did the
/// balance change" instead. Tokens that inherit OZ v5 namespaced storage (or
/// nest mappings) keep their balances at hashed slots outside 0..MAX; those
/// are resolved from the storage keys `eth_createAccessList` reports for
/// `balanceOf`.
async fn discover_balance_slot(
    provider: &impl Provider,
    token: Address,
    holder: Address,
    block_tag: &str,
) -> Result<B256> {
    let mut entries = Vec::with_capacity(MAX_BALANCE_SLOT_SEARCH as usize);
    for slot in 0..MAX_BALANCE_SLOT_SEARCH {
        let spot = SLOT_PROBE_BASE + U256::from(slot + 1);
        entries.push((mapping_slot(holder, slot), spot));
    }
    let probed = balance_with_override(provider, token, holder, Some(&entries), block_tag).await?;
    if probed > SLOT_PROBE_BASE {
        let idx = probed - SLOT_PROBE_BASE - U256::from(1u8);
        if idx < U256::from(MAX_BALANCE_SLOT_SEARCH) {
            return Ok(mapping_slot(holder, idx.to::<u64>()));
        }
    }

    // Non-linear balance (share <=> asset conversion) or unusual storage
    // layout: bisect on whether overriding a subset of slots moves balanceOf.
    let baseline = balance_with_override(provider, token, holder, None, block_tag).await?;
    let (mut lo, mut hi) = (0u64, MAX_BALANCE_SLOT_SEARCH);
    while hi - lo > 1 {
        let mid = (lo + hi) / 2;
        let entries: Vec<(B256, U256)> = (lo..mid)
            .map(|slot| (mapping_slot(holder, slot), SLOT_PROBE_BASE))
            .collect();
        let probed =
            balance_with_override(provider, token, holder, Some(&entries), block_tag).await?;
        if probed != baseline {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    let entries = vec![(mapping_slot(holder, lo), SLOT_PROBE_BASE)];
    let probed = balance_with_override(provider, token, holder, Some(&entries), block_tag).await?;
    if probed != baseline {
        return Ok(mapping_slot(holder, lo));
    }

    // Namespaced / nested storage: ask the node which storage keys
    // `balanceOf(holder)` actually reads, then override the writable one.
    let data = balance_of_calldata(holder);
    let tx = json!({
        "from": addr_hex(holder),
        "to": addr_hex(token),
        "data": bytes_hex(&data),
    });
    let access = rpc_request(provider, "eth_createAccessList", vec![tx, json!(block_tag)])
        .await
        .with_context(|| format!("eth_createAccessList for {}", addr_hex(token)))?;
    let token_hex = addr_hex(token).to_lowercase();
    let empty = Vec::new();
    for entry in access
        .get("accessList")
        .and_then(Value::as_array)
        .unwrap_or(&empty)
    {
        let addr = entry
            .get("address")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_lowercase();
        if addr != token_hex {
            continue;
        }
        let keys = entry
            .get("storageKeys")
            .and_then(Value::as_array)
            .unwrap_or(&empty);
        for key in keys {
            let Some(key_str) = key.as_str() else {
                continue;
            };
            let Ok(bytes) = hex_decode(key_str) else {
                continue;
            };
            if bytes.len() != 32 {
                continue;
            }
            let key = B256::from_slice(&bytes);
            let probe = match balance_with_override(
                provider,
                token,
                holder,
                Some(&[(key, SLOT_PROBE_BASE)]),
                block_tag,
            )
            .await
            {
                Ok(value) => value,
                Err(_) => continue,
            };
            if probe != baseline {
                return Ok(key);
            }
        }
    }
    bail!(
        "could not locate ERC20 balance storage key for token {} (tried slots 0..{}, access list)",
        addr_hex(token),
        MAX_BALANCE_SLOT_SEARCH
    )
}

/// Smallest stored word for `storage_key` that makes `balanceOf(router) >= target`.
/// Plain ERC20s converge in one probe; share-based tokens converge by
/// proportional scaling.
async fn solve_stored_balance(
    provider: &impl Provider,
    token: Address,
    router: Address,
    storage_key: B256,
    target: U256,
    block_tag: &str,
) -> Result<U256> {
    let mut stored = target;
    for _ in 0..12 {
        let balance = balance_with_override(
            provider,
            token,
            router,
            Some(&[(storage_key, stored)]),
            block_tag,
        )
        .await?;
        if balance >= target {
            return Ok(stored);
        }
        if balance.is_zero() {
            stored = stored.saturating_mul(U256::from(1_000u64));
            continue;
        }
        let scaled = U512::from(stored) * U512::from(target) / U512::from(balance);
        let limbs = scaled.as_limbs();
        let next = if limbs[4..].iter().any(|limb| *limb != 0) {
            U256::MAX
        } else {
            U256::from_limbs([limbs[0], limbs[1], limbs[2], limbs[3]])
        };
        if next <= stored {
            bail!(
                "could not scale balance slot for token {}: stored={stored} gives {balance} < {target}",
                addr_hex(token)
            );
        }
        stored = next;
    }
    bail!(
        "balance slot for token {} did not converge to target {}",
        addr_hex(token),
        target
    )
}

fn encode_route_calldata(vector: &RouteVector) -> Result<(U256, U256, Bytes)> {
    let amount_in = parse_hex_u256(&vector.amount_in)?;
    let expected_amount_out = parse_hex_u256(&vector.expected_amount_out)?;
    let mut steps = Vec::with_capacity(vector.route.steps.len());
    for (step_idx, step) in vector.route.steps.iter().enumerate() {
        steps.push(SwapStep {
            protocolId: step.protocol_id,
            pool: step.pool,
            tokenIn: step.token_in,
            tokenOut: step.token_out,
            amountIn: parse_hex_u256(&step.amount_in)
                .with_context(|| format!("step[{step_idx}] amountIn"))?,
            extraData: hex_decode(&step.extra_data)
                .with_context(|| format!("step[{step_idx}] extraData"))?,
        });
    }
    let route = SwapRoute {
        steps,
        minAmountOut: U256::ZERO,
        recipient: DEFAULT_ACCOUNT,
        deadline: U256::MAX,
    };
    let calldata = IDexRouter::swapCall { route }.abi_encode();
    Ok((amount_in, expected_amount_out, Bytes::from(calldata)))
}

fn worker_count() -> usize {
    env::var("FORK_WORKERS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(4)
}

fn route_slice(start: usize, limit: usize, len: usize) -> (usize, usize) {
    let start = start.min(len);
    let end = start.saturating_add(limit).min(len);
    (start, end)
}

fn bps_diff(actual: U256, expected: U256) -> f64 {
    if expected.is_zero() {
        return 0.0;
    }
    let actual_f = actual.to_string().parse::<f64>().unwrap_or(0.0);
    let expected_f = expected.to_string().parse::<f64>().unwrap_or(0.0);
    (actual_f - expected_f) / expected_f * 10_000.0
}

fn report(
    idx: usize,
    vector: &RouteVector,
    outcome: Result<RouteOutcome>,
    tolerance_bps: Option<f64>,
    executed: &mut usize,
    total_gas: &mut U256,
    failures: &mut Vec<String>,
) {
    match outcome {
        Ok(out) => {
            let diff_bps = bps_diff(out.amount_out, out.expected_amount_out);
            let gas_note = out
                .gas_used
                .map(|gas| {
                    *total_gas += gas;
                    format!("{gas}")
                })
                .unwrap_or_else(|| "-".to_string());
            let delta_note = out
                .recipient_balance_delta
                .map(|delta| format!(" delta={delta}"))
                .unwrap_or_default();
            println!(
                "[{idx:02}] ok {}: out={} expected={} diff={:+.2}bps{} gas={}",
                vector.name,
                out.amount_out,
                out.expected_amount_out,
                diff_bps,
                delta_note,
                gas_note
            );
            if out.amount_out.is_zero() {
                failures.push(format!(
                    "[{idx}] {}: swap returned zero output",
                    vector.name
                ));
                return;
            }
            if let Some(delta) = out.recipient_balance_delta {
                if delta < out.amount_out {
                    failures.push(format!(
                        "[{idx}] {}: recipient balance delta {} < swap return {}",
                        vector.name, delta, out.amount_out
                    ));
                    return;
                }
            }
            if let Some(tol) = tolerance_bps {
                if diff_bps.abs() > tol {
                    failures.push(format!(
                        "[{idx}] {}: output differs from expected by {:+.2}bps (tolerance {tol}bps)",
                        vector.name, diff_bps
                    ));
                    return;
                }
            }
            *executed += 1;
        }
        Err(err) => {
            let message = format!("[{idx}] {}: {err:#}", vector.name);
            println!("FAIL {message}");
            failures.push(message);
        }
    }
}

async fn wait_receipt(provider: &impl Provider, tx_hash: &str) -> Result<Value> {
    for _ in 0..300 {
        let receipt: Value = provider
            .raw_request("eth_getTransactionReceipt".into(), (tx_hash.to_string(),))
            .await
            .map_err(|err| anyhow!("eth_getTransactionReceipt failed: {err:?}"))?;
        if !receipt.is_null() {
            return Ok(receipt);
        }
        sleep(Duration::from_millis(100)).await;
    }
    bail!("timed out waiting for receipt of {tx_hash}");
}

// ---------------------------------------------------------------------------
// direct mode: eth_call + stateDiff override against the archive node
// ---------------------------------------------------------------------------

async fn execute_route_direct(
    provider: &impl Provider,
    router: Address,
    vector: &RouteVector,
    block_tag: &str,
    slots: &HashMap<Address, B256>,
    base_overrides: &Value,
    block_overrides: Option<&Value>,
) -> Result<RouteOutcome> {
    let (amount_in, expected_amount_out, calldata) = encode_route_calldata(vector)?;
    let balance_key = *slots.get(&vector.token_in).ok_or_else(|| {
        anyhow!(
            "no balance slot cached for token {}",
            addr_hex(vector.token_in)
        )
    })?;

    let stored = solve_stored_balance(
        provider,
        vector.token_in,
        router,
        balance_key,
        amount_in,
        block_tag,
    )
    .await?;
    let overrides = merge_state_override(base_overrides, vector.token_in, &[(balance_key, stored)]);
    let out = eth_call_at(
        provider,
        DEFAULT_ACCOUNT,
        router,
        &calldata,
        block_tag,
        Some(overrides),
        block_overrides.cloned(),
    )
    .await?;
    if out.len() < 32 {
        bail!(
            "swap() returned {} bytes, expected 32-byte uint256",
            out.len()
        );
    }
    let amount_out = U256::from_be_slice(&out[out.len() - 32..]);
    Ok(RouteOutcome {
        amount_out,
        expected_amount_out,
        recipient_balance_delta: None,
        gas_used: None,
    })
}

async fn run_direct_mode(
    provider: &impl Provider,
    router: Address,
    file: &RouteVectorFile,
    block_tag: &str,
    start: usize,
    end: usize,
    tolerance_bps: Option<f64>,
    base_overrides: &Value,
    block_overrides: Option<&Value>,
) -> Result<()> {
    let code = rpc_request(
        provider,
        "eth_getCode",
        vec![json!(addr_hex(router)), json!(block_tag)],
    )
    .await?;
    let code_hex = code.as_str().unwrap_or("0x");
    if code_hex.len() <= 2 {
        bail!(
            "no DexRouter code at {} at block {block_tag}; regenerate the route vectors at a block \
             where this router exists, pass DEX_ROUTER_ADDRESS for the router of this baseline, \
             or use FORK_LATEST=true for a smoke run",
            addr_hex(router)
        );
    }

    let workers = worker_count();
    let mut tokens: Vec<Address> = file.routes[start..end].iter().map(|v| v.token_in).collect();
    tokens.sort_by_key(|addr| addr.as_slice().to_vec());
    tokens.dedup();

    let probes: Vec<(Address, Result<B256>)> = stream::iter(tokens)
        .map(|token| async move {
            (
                token,
                discover_balance_slot(provider, token, router, block_tag)
                    .await
                    .with_context(|| format!("slot discovery for {}", addr_hex(token))),
            )
        })
        .buffer_unordered(workers)
        .collect()
        .await;

    let mut slots = HashMap::new();
    let mut slot_failures = Vec::new();
    for (token, result) in probes {
        match result {
            Ok(slot) => {
                slots.insert(token, slot);
            }
            Err(err) => slot_failures.push((token, err)),
        }
    }
    if !slot_failures.is_empty() {
        let details = slot_failures
            .iter()
            .map(|(token, err)| format!("{}: {err:#}", addr_hex(*token)))
            .collect::<Vec<_>>()
            .join("\n");
        bail!("could not prepare input-token funding:\n{details}");
    }

    let mut results: Vec<(usize, Result<RouteOutcome>)> = stream::iter(
        file.routes
            .iter()
            .enumerate()
            .skip(start)
            .take(end.saturating_sub(start)),
    )
    .map(|(idx, vector)| {
        let slots = &slots;
        async move {
            (
                idx,
                execute_route_direct(
                    provider,
                    router,
                    vector,
                    block_tag,
                    slots,
                    base_overrides,
                    block_overrides,
                )
                .await,
            )
        }
    })
    .buffer_unordered(workers)
    .collect()
    .await;
    results.sort_by_key(|(idx, _)| *idx);

    let mut failures = Vec::new();
    let mut executed = 0usize;
    let mut total_gas = U256::ZERO;
    for (idx, outcome) in results {
        let vector = &file.routes[idx];
        report(
            idx,
            vector,
            outcome,
            tolerance_bps,
            &mut executed,
            &mut total_gas,
            &mut failures,
        );
    }

    println!(
        "fork_route_execution: executed {executed}/{} vectors (mode=direct, block={block_tag})",
        end.saturating_sub(start)
    );

    if !failures.is_empty() {
        bail!(
            "{} route vector(s) failed:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// anvil mode: local fork, real transaction, receipt + gas
// ---------------------------------------------------------------------------

async fn storage_at(provider: &impl Provider, token: Address, slot: B256) -> Result<U256> {
    let value = rpc_request(
        provider,
        "eth_getStorageAt",
        vec![
            json!(addr_hex(token)),
            json!(b256_hex(slot)),
            json!("latest"),
        ],
    )
    .await?;
    let bytes = hex_decode(value.as_str().unwrap_or("0x"))?;
    if bytes.len() < 32 {
        bail!("short storage word for token {}", addr_hex(token));
    }
    Ok(U256::from_be_slice(&bytes[bytes.len() - 32..]))
}

async fn set_storage(
    provider: &impl Provider,
    token: Address,
    slot: B256,
    value: U256,
) -> Result<()> {
    let _: Value = provider
        .raw_request(
            "anvil_setStorageAt".into(),
            (addr_hex(token), b256_hex(slot), u256_hex32(value)),
        )
        .await
        .map_err(|err| anyhow!("anvil_setStorageAt failed: {err:?}"))?;
    Ok(())
}

async fn evm_snapshot(provider: &impl Provider) -> Result<Value> {
    provider
        .raw_request("evm_snapshot".into(), Vec::<Value>::new())
        .await
        .map_err(|err| anyhow!("evm_snapshot failed: {err:?}"))
}

async fn evm_revert(provider: &impl Provider, snapshot: Value) -> Result<()> {
    let _: Value = provider
        .raw_request("evm_revert".into(), (snapshot,))
        .await
        .map_err(|err| anyhow!("evm_revert failed: {err:?}"))?;
    Ok(())
}

async fn token_balance(provider: &impl Provider, token: Address, owner: Address) -> Result<U256> {
    balance_with_override(provider, token, owner, None, "latest")
        .await
        .with_context(|| format!("balanceOf failed for token {}", addr_hex(token)))
}

async fn solve_scaled_balance(
    provider: &impl Provider,
    token: Address,
    router: Address,
    storage_slot: B256,
    target: U256,
    initial_balance: U256,
) -> Result<bool> {
    if initial_balance.is_zero() {
        return Ok(false);
    }
    let Some(square) = target.checked_mul(target) else {
        return Ok(false);
    };
    let mut stored = square / initial_balance;
    for _ in 0..16 {
        set_storage(provider, token, storage_slot, stored).await?;
        let balance = token_balance(provider, token, router).await?;
        let diff = if balance >= target {
            balance - target
        } else {
            target - balance
        };
        if diff <= U256::from(2u8) {
            return Ok(true);
        }
        if balance.is_zero() {
            return Ok(false);
        }
        let Some(product) = stored.checked_mul(target) else {
            return Ok(false);
        };
        let next = product / balance;
        if next == stored {
            return Ok(false);
        }
        stored = next;
    }
    Ok(false)
}

async fn try_fund_at_slot(
    provider: &impl Provider,
    token: Address,
    router: Address,
    slot_index: u64,
    amount: U256,
    baseline: U256,
) -> Result<bool> {
    let storage_slot = mapping_slot(router, slot_index);
    let original = storage_at(provider, token, storage_slot).await?;
    set_storage(provider, token, storage_slot, amount).await?;
    let balance = token_balance(provider, token, router).await?;
    if balance == amount {
        return Ok(true);
    }
    if balance != baseline
        && solve_scaled_balance(provider, token, router, storage_slot, amount, balance).await?
    {
        return Ok(true);
    }
    set_storage(provider, token, storage_slot, original).await?;
    Ok(false)
}

async fn ensure_router_balance(
    provider: &impl Provider,
    token: Address,
    router: Address,
    amount: U256,
    slot_cache: &mut HashMap<Address, u64>,
) -> Result<()> {
    let baseline = token_balance(provider, token, router).await?;
    if let Some(&slot) = slot_cache.get(&token) {
        if try_fund_at_slot(provider, token, router, slot, amount, baseline).await? {
            return Ok(());
        }
    }
    for slot in 0..MAX_BALANCE_SLOT_SEARCH {
        if try_fund_at_slot(provider, token, router, slot, amount, baseline).await? {
            slot_cache.insert(token, slot);
            return Ok(());
        }
    }
    bail!(
        "could not locate ERC20 balance slot for token {} (tried slots 0..{})",
        addr_hex(token),
        MAX_BALANCE_SLOT_SEARCH
    );
}

async fn run_single_route_anvil(
    provider: &impl Provider,
    router: Address,
    vector: &RouteVector,
    slot_cache: &mut HashMap<Address, u64>,
) -> Result<RouteOutcome> {
    let (amount_in, expected_amount_out, calldata) = encode_route_calldata(vector)?;

    ensure_router_balance(provider, vector.token_in, router, amount_in, slot_cache).await?;
    let funded = token_balance(provider, vector.token_in, router).await?;
    if funded < amount_in {
        bail!("router input balance {funded} below amountIn {amount_in}");
    }

    let call_out = eth_call_at(
        provider,
        DEFAULT_ACCOUNT,
        router,
        &calldata,
        "latest",
        None,
        None,
    )
    .await?;
    if call_out.len() < 32 {
        bail!(
            "swap() returned {} bytes, expected 32-byte uint256",
            call_out.len()
        );
    }
    let amount_out = U256::from_be_slice(&call_out[call_out.len() - 32..]);
    if amount_out.is_zero() {
        bail!("swap() returned zero output");
    }

    let out_before = token_balance(provider, vector.token_out, DEFAULT_ACCOUNT).await?;

    let tx_hash: String = provider
        .raw_request(
            "eth_sendTransaction".into(),
            (json!({
                "from": addr_hex(DEFAULT_ACCOUNT),
                "to": addr_hex(router),
                "data": bytes_hex(&calldata),
                "gas": "0x1312d00",
            }),),
        )
        .await
        .map_err(|err| anyhow!("eth_sendTransaction failed: {err:?}"))?;
    let receipt = wait_receipt(provider, &tx_hash).await?;
    let status = receipt
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("0x0");
    if status != "0x1" {
        bail!("swap transaction reverted (status={status}, tx={tx_hash})");
    }
    let gas_used = receipt
        .get("gasUsed")
        .and_then(Value::as_str)
        .and_then(|s| parse_hex_u256(s).ok());

    let out_after = token_balance(provider, vector.token_out, DEFAULT_ACCOUNT).await?;
    let recipient_balance_delta = out_after.saturating_sub(out_before);
    if recipient_balance_delta.is_zero() {
        bail!("recipient received zero output despite swap() returning {amount_out}");
    }

    Ok(RouteOutcome {
        amount_out,
        expected_amount_out,
        recipient_balance_delta: Some(recipient_balance_delta),
        gas_used,
    })
}

async fn run_anvil_mode(
    rpc_url: &str,
    router: Address,
    file: &RouteVectorFile,
    fork_block: Option<u64>,
    start: usize,
    end: usize,
    tolerance_bps: Option<f64>,
) -> Result<()> {
    let anvil = find_anvil().ok_or_else(|| {
        anyhow!("anvil not found; install Foundry or set ANVIL_BIN to the anvil executable")
    })?;
    let port = free_port();
    let mut fork = spawn_anvil(&anvil, rpc_url, fork_block, port)?;

    let url = format!("http://127.0.0.1:{port}")
        .parse()
        .expect("parse local anvil url");
    let provider = ProviderBuilder::new().connect_http(url);

    let mut ready = false;
    for _ in 0..240 {
        if let Ok(Some(status)) = fork.child.try_wait() {
            bail!("anvil exited early ({status})");
        }
        if provider
            .raw_request::<_, String>("eth_chainId".into(), Vec::<Value>::new())
            .await
            .is_ok()
        {
            ready = true;
            break;
        }
        sleep(Duration::from_millis(250)).await;
    }
    if !ready {
        bail!("anvil did not become ready on port {port}");
    }

    let code: String = provider
        .raw_request("eth_getCode".into(), (addr_hex(router), "latest"))
        .await
        .map_err(|err| anyhow!("eth_getCode failed: {err:?}"))?;
    if code.len() <= 2 {
        bail!(
            "no DexRouter code at {} on fork block {:?}",
            addr_hex(router),
            fork_block
        );
    }

    let _: Value = provider
        .raw_request(
            "anvil_impersonateAccount".into(),
            (addr_hex(DEFAULT_ACCOUNT),),
        )
        .await
        .map_err(|err| anyhow!("anvil_impersonateAccount failed: {err:?}"))?;
    let _: Value = provider
        .raw_request(
            "anvil_setBalance".into(),
            (
                addr_hex(DEFAULT_ACCOUNT),
                "0x21e19e0c9bab2400000".to_string(),
            ),
        )
        .await
        .map_err(|err| anyhow!("anvil_setBalance failed: {err:?}"))?;

    // 注入 Titan pending-block stateOverride 并把 fork 推进到目标块上下文，
    // 否则 PropAMM pool 的 oracle/lane 读数在 fork 区块上尚未落链，会直接 revert。
    for entry in &file.titan_state_diff {
        let _: Value = provider
            .raw_request(
                "anvil_setStorageAt".into(),
                (
                    entry.account.clone(),
                    entry.slot.clone(),
                    entry.value.clone(),
                ),
            )
            .await
            .map_err(|err| anyhow!("anvil_setStorageAt failed: {err:?}"))?;
    }
    if let (Some(target_block), Some(target_timestamp)) =
        (file.titan_target_block, file.titan_target_timestamp)
    {
        if fork_block.is_some_and(|forked| target_block > forked) {
            let _: Value = provider
                .raw_request("evm_setNextBlockTimestamp".into(), (target_timestamp,))
                .await
                .map_err(|err| anyhow!("evm_setNextBlockTimestamp failed: {err:?}"))?;
            let _: Value = provider
                .raw_request("anvil_mine".into(), vec![json!("0x1")])
                .await
                .map_err(|err| anyhow!("anvil_mine failed: {err:?}"))?;
        }
    }
    if !file.titan_state_diff.is_empty() {
        println!(
            "fork_route_execution: applied {} Titan stateDiff entries (targetBlock={:?}, targetTimestamp={:?})",
            file.titan_state_diff.len(),
            file.titan_target_block,
            file.titan_target_timestamp
        );
    }

    println!(
        "fork_route_execution: mode=anvil block={:?} (snapshotBlock={}) router={} routes={}..{}",
        fork_block,
        file.snapshot_block,
        addr_hex(router),
        start,
        end
    );

    let mut slot_cache: HashMap<Address, u64> = HashMap::new();
    let mut failures: Vec<String> = Vec::new();
    let mut executed = 0usize;
    let mut total_gas = U256::ZERO;

    for (idx, vector) in file.routes.iter().enumerate().take(end).skip(start) {
        let mut outcome = Err(anyhow!("route was not executed"));
        for attempt in 1..=3u32 {
            let snapshot = evm_snapshot(&provider).await?;
            let attempt_result =
                run_single_route_anvil(&provider, router, vector, &mut slot_cache).await;
            let _ = evm_revert(&provider, snapshot).await;
            match attempt_result {
                Ok(out) => {
                    outcome = Ok(out);
                    break;
                }
                Err(err) => {
                    if is_transient_rpc_error(&err) && attempt < 3 {
                        println!(
                            "[{idx:02}] transient RPC error (attempt {attempt}/3), retrying: {err:#}"
                        );
                        sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                    outcome = Err(err);
                    break;
                }
            }
        }
        report(
            idx,
            vector,
            outcome,
            tolerance_bps,
            &mut executed,
            &mut total_gas,
            &mut failures,
        );
    }

    println!(
        "fork_route_execution: executed {executed}/{} vectors, total_gas={} (mode=anvil)",
        end.saturating_sub(start),
        total_gas
    );

    if !failures.is_empty() {
        bail!(
            "{} route vector(s) failed on fork:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn mainnet_fork_route_vectors_execute() -> Result<()> {
    let rpc_url = env::var("MAINNET_RPC_URL")
        .or_else(|_| env::var("ETHEREUM_RPC_URL"))
        .unwrap_or_default();
    if rpc_url.trim().is_empty() {
        eprintln!(
            "skipping fork_route_execution: set MAINNET_RPC_URL (or ETHEREUM_RPC_URL) to run"
        );
        return Ok(());
    }

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let routes_path = env::var("ROUTES_JSON_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| manifest_dir.join("tests/fixtures/verification_routes.json"));
    let raw = std::fs::read_to_string(&routes_path)
        .with_context(|| format!("failed to read routes file {}", routes_path.display()))?;
    let file: RouteVectorFile = serde_json::from_str(&raw)?;

    let router = match env::var("DEX_ROUTER_ADDRESS") {
        Ok(value) if !value.trim().is_empty() => value
            .trim()
            .parse::<Address>()
            .with_context(|| format!("invalid DEX_ROUTER_ADDRESS '{value}'"))?,
        _ => DEFAULT_DEX_ROUTER,
    };

    let fork_latest = env_truthy("FORK_LATEST");
    let fork_block_override: Option<u64> = env::var("FORK_BLOCK")
        .ok()
        .and_then(|v| v.trim().parse().ok());
    // 状态块：向量记录的 `snapshotBlock`（quoter 同步/计算时刻的块，状态 = after N）。
    // PropAMM 的 Titan 报价针对 pending 块 N+1：执行时在 N 的状态上调 `blockOverrides`
    // 把区块上下文改成 N+1（number=N+1、time=titanTargetTimestamp），等价于 AAVE
    // Foundry 回放的 `vm.roll(target) + vm.warp(targetTimestamp)`，避免把 N+1 块内
    // 其它交易带入的状态算进来。
    let fork_block = if fork_latest {
        None
    } else {
        Some(fork_block_override.unwrap_or(file.snapshot_block))
    };
    let block_overrides: Option<Value> = if fork_latest || fork_block_override.is_some() {
        None
    } else if file.titan_target_block.is_some() || file.titan_target_timestamp.is_some() {
        let mut obj = serde_json::Map::new();
        if let Some(number) = file.titan_target_block {
            obj.insert("number".to_string(), Value::String(format!("0x{number:x}")));
        }
        if let Some(time) = file.titan_target_timestamp {
            obj.insert("time".to_string(), Value::String(format!("0x{time:x}")));
        }
        Some(Value::Object(obj))
    } else {
        None
    };
    let titan_overrides = if file.titan_state_diff.is_empty() {
        json!({})
    } else {
        titan_state_override(&file.titan_state_diff)
    };

    let start: usize = env::var("ROUTE_START")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let limit: usize = env::var("ROUTE_LIMIT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(usize::MAX);
    let (start, end) = route_slice(start, limit, file.routes.len());
    let tolerance_bps: Option<f64> = env::var("ROUTE_TOLERANCE_BPS")
        .ok()
        .and_then(|v| v.parse().ok());

    let mode = env::var("FORK_MODE").unwrap_or_else(|_| "direct".to_string());
    match mode.as_str() {
        "anvil" => {
            run_anvil_mode(
                &rpc_url,
                router,
                &file,
                fork_block,
                start,
                end,
                tolerance_bps,
            )
            .await
        }
        _ => {
            let provider = ProviderBuilder::new()
                .connect_http(rpc_url.parse().context("invalid MAINNET_RPC_URL")?);
            let block_tag = match fork_block {
                Some(block) => format!("0x{block:x}"),
                None => "latest".to_string(),
            };
            println!(
                "fork_route_execution: mode=direct block={block_tag} (snapshotBlock={}, titanTargetBlock={:?}, titanTargetTimestamp={:?}, titanStateDiff={}) router={} routes={}..{}",
                file.snapshot_block,
                file.titan_target_block,
                file.titan_target_timestamp,
                file.titan_state_diff.len(),
                addr_hex(router),
                start,
                end
            );
            run_direct_mode(
                &provider,
                router,
                &file,
                &block_tag,
                start,
                end,
                tolerance_bps,
                &titan_overrides,
                block_overrides.as_ref(),
            )
            .await
        }
    }
}
