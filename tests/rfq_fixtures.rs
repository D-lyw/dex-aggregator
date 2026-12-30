//! 离线回归：重放 `tests/fixtures/rfq/*.json`（由 `rfq_live.rs` 在 `RFQ_SAVE_FIXTURES=1` 下采集）。
//!
//! 放到仓库 `tests/rfq_fixtures.rs`。没有 fixture 目录/文件时自动跳过（不失败），
//! 采集后运行：`cargo test --test rfq_fixtures -- --nocapture`
//!
//! 回放时把 `target_block_ts` 置 0（否则随时间推进会必然过期），其余字段完全按采集时的请求。
//! 断言：响应可解析 → `tx.data` 可解码 → `validate_quote_response` 结果与采集时一致
//! （`expected == "ok"` 或 `expected == "err:<substring>"`）→ ok 的 fixture 再核对
//! 「解码出的 buy 数量 == buyTokens JSON」。

use std::path::Path;

use alloy::primitives::{Address, U256};
use dex_aggregator::rfq::bebop::types::{decode_exec_calldata, BebopQuoteResponse};
use dex_aggregator::rfq::bebop::validate::{validate_quote_response, BebopValidationConfig};
use dex_aggregator::rfq::bebop::{BEBOP_ROUTER, BEBOP_SETTLEMENT_V2, PERMIT2};
use dex_aggregator::rfq::RfqQuoteRequest;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct Fixture {
    name: String,
    request: ReqJson,
    expected: String,
    raw_response: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct ReqJson {
    chain_id: u64,
    taker: String,
    receiver: String,
    token_in: String,
    amount_in: String,
    output_asset: String,
    wrapped_native: String,
    target_output_amount: String,
    #[serde(default)]
    #[allow(dead_code)]
    target_block_ts: u64,
    #[serde(default)]
    buy_ratios: Vec<f64>,
}

fn addr(s: &str) -> Address {
    s.trim()
        .parse::<Address>()
        .unwrap_or_else(|e| panic!("bad addr {s}: {e}"))
}

fn u256(s: &str) -> U256 {
    s.trim()
        .parse::<U256>()
        .unwrap_or_else(|e| panic!("bad u256 {s}: {e}"))
}

#[test]
fn replay_saved_bebop_fixtures() {
    let dir = Path::new("tests/fixtures/rfq");
    let Ok(rd) = std::fs::read_dir(dir) else {
        eprintln!(
            "[skip] {} 不存在：先跑 `RFQ_SAVE_FIXTURES=1 cargo test --test rfq_live -- --ignored` 采集",
            dir.display()
        );
        return;
    };

    let mut files: Vec<_> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    files.sort();
    if files.is_empty() {
        eprintln!("[skip] {} 下没有 *.json", dir.display());
        return;
    }

    let settlements = [BEBOP_ROUTER, BEBOP_SETTLEMENT_V2];
    let approvals = [BEBOP_ROUTER, BEBOP_SETTLEMENT_V2, PERMIT2];
    let allowed = vec!["Standard".to_string()];

    for path in files {
        let fx: Fixture = serde_json::from_str(&std::fs::read_to_string(&path).unwrap())
            .unwrap_or_else(|e| panic!("{}: bad fixture json: {e}", path.display()));

        let req = RfqQuoteRequest {
            chain_id: fx.request.chain_id,
            taker: addr(&fx.request.taker),
            receiver: addr(&fx.request.receiver),
            token_in: addr(&fx.request.token_in),
            amount_in: u256(&fx.request.amount_in),
            output_asset: addr(&fx.request.output_asset),
            wrapped_native: addr(&fx.request.wrapped_native),
            target_output_amount: u256(&fx.request.target_output_amount),
            // 回放时置 0，避免旧报价因时间推进而必然过期
            target_block_ts: 0,
            buy_ratios: fx.request.buy_ratios.clone(),
        };

        let resp: BebopQuoteResponse = serde_json::from_value(fx.raw_response.clone())
            .unwrap_or_else(|e| panic!("{}: response parse failed: {e}", fx.name));

        let cfg = BebopValidationConfig {
            chain_id: fx.request.chain_id,
            taker: req.taker,
            settlement_whitelist: &settlements,
            approval_target_whitelist: &approvals,
            expiry_safety_secs: 2,
            allowed_approval_types: &allowed,
            default_gas_estimate: 250_000,
        };
        let outcome = validate_quote_response(&resp, &req, &cfg);

        println!(
            "{} => {}",
            fx.name,
            match &outcome {
                Ok(q) => format!("OK exec_to={} buy={:?}", q.exec_to, q.buy),
                Err(e) => format!("ERR {e}"),
            }
        );

        if fx.expected == "ok" {
            let q = outcome.unwrap_or_else(|e| panic!("{}: expected ok, got err: {e}", fx.name));
            // 原始 calldata 必须可解码，且解码件与 JSON 一致（validate 内部已核对，这里再断言一次留痕）
            let exec = decode_exec_calldata(q.exec_calldata.as_ref())
                .unwrap_or_else(|e| panic!("{}: calldata decode failed: {e}", fx.name));
            assert_eq!(
                exec.aggregate.maker_totals, q.buy,
                "{}: decoded maker_totals must equal quote.buy",
                fx.name
            );
            assert!(!q.exec_calldata.is_empty());
        } else if let Some(sub) = fx.expected.strip_prefix("err:") {
            let err = outcome
                .err()
                .unwrap_or_else(|| panic!("{}: expected err containing `{sub}`, got Ok", fx.name))
                .to_string();
            assert!(
                err.to_lowercase().contains(&sub.to_lowercase()),
                "{}: expected err containing `{sub}`, got `{err}`",
                fx.name
            );
        } else {
            panic!("{}: unknown expected `{}`", fx.name, fx.expected);
        }
    }
}
