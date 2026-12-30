//! Live probe for the Bebop Spot RFQ quote API.
//!
//! 用途：用真实 API key 打一发 `GET /pmm/{network}/v3/quote`，把「请求参数 →
//! 原始响应 → 解码后的 signed order（1→N 的每个 buy token/数量）→ 本地校验结果」
//! 全部打印出来，用来确认联调细节（`buy_tokens` 逗号分隔 + `buy_tokens_ratios`、
//! `tx.data` 入口是 `swapAggregate` 还是 `BebopRouter.swap`、`approvalType` 等）。
//!
//! 用法（key 只从环境变量读取，不落命令行）：
//! ```bash
//! export BEBOP_API_KEY=...
//! cargo run --release --bin rfq_quote_probe -- \
//!   --sell-token 0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599 \
//!   --sell-amount 92991326 \
//!   --buy-tokens 0xdAC17F958D2ee523a2206206994597C13D831ec7,0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2 \
//!   --buy-ratios 0.9655,0.0345 \
//!   --taker 0xYourDexRouter \
//!   --receiver 0xYourLiquidationContract
//! ```
//!
//! 只读：不发交易、不签名、不写状态。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use alloy::primitives::{Address, U256};
use anyhow::{Context, Result};
use clap::Parser;
use dex_aggregator::rfq::bebop::api::BebopApiClient;
use dex_aggregator::rfq::bebop::types::{decode_exec_calldata, parse_address, BebopQuoteResponse};
use dex_aggregator::rfq::bebop::validate::{validate_quote_response, BebopValidationConfig};
use dex_aggregator::rfq::RfqQuoteRequest;

const DEFAULT_SETTLEMENTS: &str =
    "0xBeb0009ACa35087ce7cCF11637E24dd1Aad3bf2A,0xbbbbbBB520d69a9775E85b458C58c648259FAD5F";
const DEFAULT_APPROVALS: &str = "0xBeb0009ACa35087ce7cCF11637E24dd1Aad3bf2A,0xbbbbbBB520d69a9775E85b458C58c648259FAD5F,0x000000000022D473030F116dDEE9F6B43aC78BA3";

#[derive(Parser, Debug)]
#[command(name = "rfq_quote_probe")]
#[command(
    about = "Probe Bebop v3 /quote with a real API key and print decode + validation details"
)]
struct Args {
    #[arg(long, default_value = "ethereum")]
    network: String,
    #[arg(long, default_value = "https://api.bebop.xyz")]
    base_url: String,
    /// Bearer key. 只从环境变量 `BEBOP_API_KEY` 读取。
    #[arg(long, env = "BEBOP_API_KEY", hide_env_values = true)]
    api_key: Option<String>,

    #[arg(long)]
    sell_token: String,
    /// 卖出数量（最小单位，十进制字符串）。
    #[arg(long)]
    sell_amount: String,
    /// 逗号分隔的 buy token（顺序 = [债务资产, wrapped native]）。
    #[arg(long)]
    buy_tokens: String,
    /// 可选：与 buy_tokens 对应的 `buy_tokens_ratios`（逗号分隔）。
    #[arg(long)]
    buy_ratios: Option<String>,
    #[arg(long)]
    taker: String,
    #[arg(long)]
    receiver: String,
    /// 仅用于校验硬门槛（债目标），不发给 API。
    #[arg(long, default_value = "0")]
    target_output_amount: String,
    /// 仅用于 expiry 校验（unix 秒），默认当前时间。
    #[arg(long)]
    target_block_ts: Option<u64>,
    #[arg(long, default_value = "short")]
    expiry_type: String,
    #[arg(long, default_value = "Standard")]
    approval_type: String,
    #[arg(long)]
    limit_amount: Option<String>,
    #[arg(long, default_value_t = 5000)]
    timeout_ms: u64,
    #[arg(long, default_value = DEFAULT_SETTLEMENTS)]
    settlement_whitelist: String,
    #[arg(long, default_value = DEFAULT_APPROVALS)]
    approval_target_whitelist: String,
    /// 打印完整原始 JSON。
    #[arg(long)]
    print_raw: bool,
}

fn parse_addr_list(raw: &str) -> Result<Vec<Address>> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| parse_address(s).map_err(|e| anyhow::anyhow!(e.to_string())))
        .collect()
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    let token_in = parse_address(&args.sell_token).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let amount_in = U256::from_str_radix(args.sell_amount.trim(), 10)
        .context("invalid --sell-amount (decimal string)")?;
    let buys = parse_addr_list(&args.buy_tokens)?;
    anyhow::ensure!(!buys.is_empty(), "--buy-tokens is empty");
    let output_asset = buys[0];
    let wrapped_native = buys.get(1).copied().unwrap_or(output_asset);
    anyhow::ensure!(
        buys.len() <= 2,
        "probe supports at most 2 buy tokens ([output_asset, wrapped_native])"
    );
    let buy_ratios: Vec<f64> = match &args.buy_ratios {
        Some(s) => s
            .split(',')
            .map(|v| v.trim().parse::<f64>())
            .collect::<Result<Vec<_>, _>>()
            .context("invalid --buy-ratios")?,
        None => Vec::new(),
    };
    let taker = parse_address(&args.taker).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let receiver = parse_address(&args.receiver).map_err(|e| anyhow::anyhow!(e.to_string()))?;
    let target_output_amount = U256::from_str_radix(args.target_output_amount.trim(), 10)
        .context("invalid --target-output-amount")?;
    let target_block_ts = args.target_block_ts.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    });
    let limit_amount = match &args.limit_amount {
        Some(s) => Some(U256::from_str_radix(s.trim(), 10).context("invalid --limit-amount")?),
        None => None,
    };

    let request = RfqQuoteRequest {
        chain_id: 1,
        taker,
        receiver,
        token_in,
        amount_in,
        output_asset,
        wrapped_native,
        target_output_amount,
        target_block_ts,
        buy_ratios: buy_ratios.clone(),
    };

    let client = BebopApiClient::new(
        args.base_url.clone(),
        args.network.clone(),
        args.api_key.clone(),
        Duration::from_millis(args.timeout_ms),
        args.expiry_type.clone(),
        args.approval_type.clone(),
        None,
        None,
        limit_amount,
    )?;

    println!("== request ==");
    println!("GET {}", client.quote_url());
    for (k, v) in client.build_query(&request) {
        println!("  {k}={v}");
    }
    println!(
        "  Authorization: Bearer {}",
        if args.api_key.as_deref().unwrap_or("").is_empty() {
            "<none: demo mode>"
        } else {
            "<redacted>"
        }
    );

    println!("\n== http ==");
    let raw = match client.fetch_quote_raw(&request).await {
        Ok(body) => {
            println!("status: 200");
            body
        }
        Err(e) => {
            println!("ERROR: {e}");
            anyhow::bail!("quote request failed: {e}");
        }
    };
    if args.print_raw {
        println!("\n== raw body ==\n{raw}");
    }

    let resp: BebopQuoteResponse =
        serde_json::from_str(&raw).context("response is not valid quote JSON")?;

    println!("\n== response summary ==");
    println!("  quoteId:            {}", resp.quote_id);
    println!("  chainId:            {}", resp.chain_id);
    println!("  expiry:             {}", resp.expiry);
    println!("  approvalType:       {:?}", resp.approval_type);
    println!("  approvalTarget:     {}", resp.approval_target);
    println!("  settlementAddress:  {:?}", resp.settlement_address);
    println!("  onchainOrderType:   {:?}", resp.onchain_order_type);
    println!("  tx.to:              {}", resp.tx.to);
    println!("  tx.gas:             {:?}", resp.tx.gas);
    println!("  sellTokens:");
    for (t, v) in &resp.sell_tokens {
        println!("    {t} -> {}", v.amount);
    }
    println!("  buyTokens:");
    for (t, v) in &resp.buy_tokens {
        println!("    {t} -> {}", v.amount);
    }

    println!("\n== decoded tx.data ==");
    match parse_address(&resp.tx.to).map(|to| to) {
        Ok(to) => println!("  exec_to:            {to}"),
        Err(e) => println!("  exec_to:            <invalid: {e}>"),
    }
    match hex::decode(resp.tx.data.trim().trim_start_matches("0x")) {
        Ok(bytes) => {
            println!(
                "  selector:           0x{}",
                hex::encode(&bytes[..bytes.len().min(4)])
            );
            match decode_exec_calldata(&bytes) {
                Ok(exec) => {
                    println!("  entry:              {:?}", exec.entry);
                    let a = &exec.aggregate;
                    println!("  expiry:             {}", a.expiry);
                    println!("  taker_address:      {}", a.taker_address);
                    println!("  receiver:           {}", a.receiver);
                    println!("  makers:             {}", a.maker_count);
                    println!("  filledTakerAmount:  {}", a.filled_taker_amount);
                    println!("  taker_totals:       {:?}", a.taker_totals);
                    println!("  maker_totals:       {:?}", a.maker_totals);
                    if let Some(r) = &exec.router {
                        println!("  router.exactAmount: {}", r.exact_amount);
                        println!("  router.fromToken:   {}", r.from_token);
                        println!("  router.toToken:     {}", r.to_token);
                        println!("  router.tokensOwner: {}", r.tokens_owner);
                        println!("  router.receiver:    {}", r.receiver);
                        println!("  router.hooks:       {}", r.hook_count);
                    }
                }
                Err(e) => println!("  decode ERROR:       {e}"),
            }
        }
        Err(e) => println!("  hex decode ERROR:   {e}"),
    }

    println!("\n== validation ==");
    let settlements = parse_addr_list(&args.settlement_whitelist)?;
    let approvals = parse_addr_list(&args.approval_target_whitelist)?;
    let allowed_approvals = vec![args.approval_type.clone()];
    let cfg = BebopValidationConfig {
        chain_id: 1,
        taker,
        settlement_whitelist: &settlements,
        approval_target_whitelist: &approvals,
        expiry_safety_secs: 2,
        allowed_approval_types: &allowed_approvals,
        default_gas_estimate: 250_000,
    };
    match validate_quote_response(&resp, &request, &cfg) {
        Ok(q) => {
            println!("  OK");
            println!("  quote_id:       {}", q.quote_id);
            println!("  exec_to:        {}", q.exec_to);
            println!("  approval_target:{}", q.approval_target);
            println!("  approval_type:  {}", q.approval_type);
            println!("  expiry:         {}", q.expiry);
            println!("  gas_estimate:   {}", q.gas_estimate);
            println!("  buy:            {:?}", q.buy);
        }
        Err(e) => println!("  FAILED: {e}"),
    }

    Ok(())
}
