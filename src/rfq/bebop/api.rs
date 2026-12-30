//! Bebop Spot RFQ HTTP client: `GET /pmm/{network}/v3/quote`.
//!
//! Notes:
//! - The API requires a Bearer API key for production pricing; without one the
//!   endpoint returns widened demo-mode quotes and is rate limited.
//! - Multi-output quotes (`buy_tokens`) use **comma-separated** lists plus
//!   `buy_tokens_ratios` (same order), e.g. `buy_tokens=A,B&buy_tokens_ratios=0.96,0.04`.
//!   This matches the Bebop one-to-many example (legacy docs `Submit Order`:
//!   `params: { buy_tokens: USDC + "," + USDbC, sell_tokens: WETH, sell_amounts, buy_tokens_ratios: "0.5,0.5" }`).
//!   Confirm once with `src/bin/rfq_quote_probe.rs` against the live API.
//! - `limit_amount` semantics for multi-buy are provider-specific (docs §12);
//!   it is only sent when configured, and the hard gate on the debt output is
//!   enforced locally anyway.

use std::fmt;
use std::time::Duration;

use alloy::primitives::{Address, U256};

use crate::rfq::bebop::types::BebopQuoteResponse;
use crate::rfq::{RfqError, RfqQuoteRequest};

#[derive(Clone)]
pub struct BebopApiClient {
    http: reqwest::Client,
    base_url: String,
    network: String,
    api_key: Option<String>,
    expiry_type: String,
    approval_type: String,
    origin_address: Option<Address>,
    user_region: Option<String>,
    limit_amount: Option<U256>,
}

impl fmt::Debug for BebopApiClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let key = match self.api_key.as_deref() {
            Some(k) if !k.is_empty() => "<redacted>",
            _ => "<none>",
        };
        f.debug_struct("BebopApiClient")
            .field("base_url", &self.base_url)
            .field("network", &self.network)
            .field("api_key", &key)
            .field("expiry_type", &self.expiry_type)
            .field("approval_type", &self.approval_type)
            .field("origin_address", &self.origin_address)
            .field("user_region", &self.user_region)
            .field("limit_amount", &self.limit_amount)
            .finish_non_exhaustive()
    }
}

/// 组装后的请求（URL 不含 key，可安全打印）。
#[derive(Debug, Clone)]
pub struct BebopQuoteHttp {
    pub url: String,
    pub query: Vec<(String, String)>,
}

impl BebopApiClient {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        base_url: impl Into<String>,
        network: impl Into<String>,
        api_key: Option<String>,
        timeout: Duration,
        expiry_type: impl Into<String>,
        approval_type: impl Into<String>,
        origin_address: Option<Address>,
        user_region: Option<String>,
        limit_amount: Option<U256>,
    ) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder().timeout(timeout).build()?;
        Ok(Self {
            http,
            base_url: base_url.into(),
            network: network.into(),
            api_key,
            expiry_type: expiry_type.into(),
            approval_type: approval_type.into(),
            origin_address,
            user_region,
            limit_amount,
        })
    }

    pub fn quote_url(&self) -> String {
        format!(
            "{}/pmm/{}/v3/quote",
            self.base_url.trim_end_matches('/'),
            self.network
        )
    }

    /// Query 参数（公开以便探针/测试检查实际发出的请求）。
    pub fn build_query(&self, request: &RfqQuoteRequest) -> Vec<(String, String)> {
        let mut query: Vec<(String, String)> = Vec::new();
        query.push(("sell_tokens".into(), format!("{}", request.token_in)));
        query.push(("sell_amounts".into(), request.amount_in.to_string()));

        let outputs = request.outputs();
        // Bebop: 多个 buy token 用逗号分隔（不是重复参数）。
        query.push((
            "buy_tokens".into(),
            outputs
                .iter()
                .map(|a| format!("{a}"))
                .collect::<Vec<_>>()
                .join(","),
        ));
        if outputs.len() > 1 {
            if request.buy_ratios.len() == outputs.len() {
                query.push((
                    "buy_tokens_ratios".into(),
                    request
                        .buy_ratios
                        .iter()
                        .map(|r| format_ratio(*r))
                        .collect::<Vec<_>>()
                        .join(","),
                ));
            }
        }

        query.push(("taker_address".into(), format!("{}", request.taker)));
        query.push(("receiver_address".into(), format!("{}", request.receiver)));
        if let Some(origin) = self.origin_address {
            query.push(("origin_address".into(), format!("{origin}")));
        }
        if !self.approval_type.trim().is_empty() {
            query.push(("approval_type".into(), self.approval_type.clone()));
        }
        if !self.expiry_type.trim().is_empty() {
            query.push(("expiry_type".into(), self.expiry_type.clone()));
        }
        if let Some(limit) = self.limit_amount {
            query.push(("limit_amount".into(), limit.to_string()));
        }
        query
    }

    /// 发出请求并返回原始 JSON 文本（探针 / 错误信息用）。
    pub async fn fetch_quote_raw(&self, request: &RfqQuoteRequest) -> Result<String, RfqError> {
        let url = self.quote_url();
        let query = self.build_query(request);

        let mut req = self.http.get(&url).query(&query);
        if let Some(key) = self.api_key.as_deref().filter(|k| !k.is_empty()) {
            req = req.bearer_auth(key);
        }
        if let Some(region) = self.user_region.as_deref().filter(|r| !r.is_empty()) {
            req = req.header("user-region", region);
        }

        let resp = req
            .send()
            .await
            .map_err(|e| RfqError::Http(e.to_string()))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| RfqError::Http(e.to_string()))?;
        if !status.is_success() {
            return Err(RfqError::Http(format!(
                "status {}: {}",
                status.as_u16(),
                truncate_body(&body)
            )));
        }
        Ok(body)
    }

    pub async fn fetch_quote(
        &self,
        request: &RfqQuoteRequest,
    ) -> Result<BebopQuoteResponse, RfqError> {
        let body = self.fetch_quote_raw(request).await?;
        serde_json::from_str::<BebopQuoteResponse>(&body)
            .map_err(|e| RfqError::Parse(format!("{e}; body={}", truncate_body(&body))))
    }
}

/// 比例格式化：最多 6 位小数并去掉尾零（`0.965500 -> 0.9655`）。
fn format_ratio(r: f64) -> String {
    let s = format!("{r:.6}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() {
        "0".to_string()
    } else {
        s.to_string()
    }
}

fn truncate_body(body: &str) -> String {
    const MAX: usize = 512;
    if body.chars().count() <= MAX {
        body.to_string()
    } else {
        let s: String = body.chars().take(MAX).collect();
        format!("{s}...")
    }
}
