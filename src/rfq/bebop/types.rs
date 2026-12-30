//! Bebop RFQ response DTOs, calldata decode and parsing helpers.
//!
//! The provider response is treated as untrusted input. `tx.data` is decoded
//! **only** for validation; execution must use the provider's original bytes.

use std::collections::{BTreeMap, HashMap};

use alloy::primitives::{Address, Bytes, U256};
use alloy::sol;
use alloy::sol_types::SolCall;
use serde::Deserialize;

use crate::rfq::RfqError;

sol! {
    // Bebop `Order.Aggregate` — on-chain ABI struct passed to
    // `BebopSettlement.swapAggregate(Order.Aggregate, MakerSignature[], uint256)`.
    //
    // Field order/types must match the verified BebopSettlement ABI. Verify with:
    //   cast sig "swapAggregate((uint256,address,address[],uint256[],address[][],address[][],uint256[][],uint256[][],address,bytes,uint256),(bytes,uint256)[],uint256)"
    // before mainnet use.
    struct BebopAggregateOrder {
        uint256 expiry;
        address taker_address;
        address[] maker_addresses;
        uint256[] maker_nonces;
        address[][] taker_tokens;
        address[][] maker_tokens;
        uint256[][] taker_amounts;
        uint256[][] maker_amounts;
        address receiver;
        bytes commands;
        uint256 flags;
    }

    struct BebopMakerSignature {
        bytes signatureBytes;
        uint256 flags;
    }

    function swapAggregate(
        BebopAggregateOrder order,
        BebopMakerSignature[] makersSignatures,
        uint256 filledTakerAmount
    ) external payable;
}

/// Aggregated view of a decoded `swapAggregate` calldata.
///
/// Amounts are summed across all makers and legs (a Bebop aggregate order is
/// one-to-many; do not assume a single maker).
#[derive(Debug, Clone)]
pub struct DecodedAggregateOrder {
    pub expiry: u64,
    pub taker_address: Address,
    pub receiver: Address,
    pub maker_count: usize,
    /// Aggregated sell side (token -> amount), sorted by token address.
    pub taker_totals: Vec<(Address, U256)>,
    /// Aggregated buy side (token -> amount), sorted by token address.
    pub maker_totals: Vec<(Address, U256)>,
    pub filled_taker_amount: U256,
    pub maker_nonces: Vec<U256>,
    pub signature_count: usize,
}

/// Decode `BebopSettlement.swapAggregate` calldata.
///
/// Rejects any other selector. Other entry points (`swapSingle`, `swapMulti`,
/// `BebopRouter.swap`) are intentionally not decoded until their ABI has been
/// verified against the verified contract source.
pub fn decode_swap_aggregate(calldata: &[u8]) -> Result<DecodedAggregateOrder, RfqError> {
    if calldata.len() < 4 {
        return Err(RfqError::Decode("calldata shorter than 4 bytes".into()));
    }
    if calldata[..4] != swapAggregateCall::SELECTOR {
        return Err(RfqError::Decode(format!(
            "unsupported selector 0x{} (expected swapAggregate 0x{})",
            hex::encode(&calldata[..4]),
            hex::encode(swapAggregateCall::SELECTOR),
        )));
    }

    let call = swapAggregateCall::abi_decode(calldata)
        .map_err(|e| RfqError::Decode(format!("swapAggregate decode failed: {e}")))?;

    let order = &call.order;
    let n = order.maker_addresses.len();
    if order.maker_nonces.len() != n
        || order.taker_tokens.len() != n
        || order.maker_tokens.len() != n
        || order.taker_amounts.len() != n
        || order.maker_amounts.len() != n
    {
        return Err(RfqError::Decode(
            "aggregate order array lengths mismatch".into(),
        ));
    }
    if call.makersSignatures.len() != n {
        return Err(RfqError::Decode(format!(
            "makersSignatures length {} != maker_addresses length {}",
            call.makersSignatures.len(),
            n
        )));
    }

    let mut taker_totals: BTreeMap<Address, U256> = BTreeMap::new();
    let mut maker_totals: BTreeMap<Address, U256> = BTreeMap::new();

    for i in 0..n {
        if order.taker_tokens[i].len() != order.taker_amounts[i].len() {
            return Err(RfqError::Decode(format!(
                "maker[{i}] taker tokens/amounts length mismatch"
            )));
        }
        if order.maker_tokens[i].len() != order.maker_amounts[i].len() {
            return Err(RfqError::Decode(format!(
                "maker[{i}] maker tokens/amounts length mismatch"
            )));
        }
        for (token, amount) in order.taker_tokens[i]
            .iter()
            .zip(order.taker_amounts[i].iter())
        {
            *taker_totals.entry(*token).or_default() += *amount;
        }
        for (token, amount) in order.maker_tokens[i]
            .iter()
            .zip(order.maker_amounts[i].iter())
        {
            *maker_totals.entry(*token).or_default() += *amount;
        }
    }

    if order.expiry > U256::from(u64::MAX) {
        return Err(RfqError::Decode("order.expiry does not fit in u64".into()));
    }

    Ok(DecodedAggregateOrder {
        expiry: order.expiry.to::<u64>(),
        taker_address: order.taker_address,
        receiver: order.receiver,
        maker_count: n,
        taker_totals: taker_totals.into_iter().collect(),
        maker_totals: maker_totals.into_iter().collect(),
        filled_taker_amount: call.filledTakerAmount,
        maker_nonces: order.maker_nonces.clone(),
        signature_count: call.makersSignatures.len(),
    })
}

/// Response DTO of `GET /pmm/{network}/v3/quote`.
///
/// Address-keyed maps are kept as `String -> ...` and parsed explicitly so that
/// case/checksum quirks of the provider response cannot break deserialization.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BebopQuoteResponse {
    pub quote_id: String,
    pub expiry: u64,
    pub chain_id: u64,
    #[serde(default)]
    pub approval_type: Option<String>,
    pub approval_target: String,
    pub sell_tokens: HashMap<String, BebopTokenAmount>,
    pub buy_tokens: HashMap<String, BebopTokenAmount>,
    pub tx: BebopTxData,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BebopTokenAmount {
    pub amount: String,
    #[serde(default)]
    pub decimals: Option<u8>,
    #[serde(default)]
    pub symbol: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BebopTxData {
    pub to: String,
    pub data: String,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub gas: Option<u64>,
    #[serde(default)]
    pub gas_price: Option<String>,
}

/// Parse a `0x`-prefixed (or bare) hex address, case-insensitively.
pub fn parse_address(raw: &str) -> Result<Address, RfqError> {
    let t = raw.trim();
    let h = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .unwrap_or(t);
    if h.len() != 40 {
        return Err(RfqError::Parse(format!("invalid address: {raw}")));
    }
    let bytes =
        hex::decode(h).map_err(|e| RfqError::Parse(format!("invalid address {raw}: {e}")))?;
    Ok(Address::from_slice(&bytes))
}

/// Parse a decimal (or `0x`-prefixed hex) U256 amount string.
pub fn parse_u256(raw: &str) -> Result<U256, RfqError> {
    let t = raw.trim();
    let parsed = if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        U256::from_str_radix(h, 16)
    } else {
        U256::from_str_radix(t, 10)
    };
    parsed.map_err(|e| RfqError::Parse(format!("invalid amount {raw}: {e}")))
}

/// Parse a `0x`-prefixed hex byte string into [`Bytes`].
pub fn parse_hex_bytes(raw: &str) -> Result<Bytes, RfqError> {
    let t = raw.trim();
    let h = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .unwrap_or(t);
    if h.is_empty() || h.len() % 2 != 0 {
        return Err(RfqError::Parse("invalid hex byte string".into()));
    }
    let bytes = hex::decode(h).map_err(|e| RfqError::Parse(format!("invalid hex bytes: {e}")))?;
    Ok(Bytes::from(bytes))
}
