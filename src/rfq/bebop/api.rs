//! Bebop Spot RFQ HTTP client: `GET /pmm/{network}/v3/quote`.
//!
//! Notes:
//! - The API requires a Bearer API key for production pricing; without one the
//!   endpoint returns widened demo-mode quotes and is rate limited.
//! - Multi-output quotes use repeated `buy_tokens` query parameters (this form
//!   and the semantics of `limit_amount` for multi-buy are an open question in
//!   `docs/rfq-integration.md` §12; verify with the live API).

use std::time::Duration;

use alloy::primitives::U256;

use crate::rfq::bebop::types::BebopQuoteResponse;
use crate::rfq::{RfqError, RfqQuoteRequest};

#[derive(Debug, Clone)]
pub struct BebopApiClient {
    http: reqwest::Client,
    base_url: String,
    network: String,
    api_key: Option<String>,
    expiry_type: String,
    limit_amount: Option<U256>,
}

impl BebopApiClient {
    pub fn new(
        base_url: impl Into<String>,
        network: impl Into<String>,
        api_key: Option<String>,
        timeout: Duration,
        expiry_type: impl Into<String>,
        limit_amount: Option<U256>,
    ) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder().timeout(timeout).build()?;
        Ok(Self {
            http,
            base_url: base_url.into(),
            network: network.into(),
            api_key,
            expiry_type: expiry_type.into(),
            limit_amount,
        })
    }

    pub async fn fetch_quote(
        &self,
        request: &RfqQuoteRequest,
    ) -> Result<BebopQuoteResponse, RfqError> {
        let url = format!(
            "{}/pmm/{}/v3/quote",
            self.base_url.trim_end_matches('/'),
            self.network
        );

        let mut query: Vec<(String, String)> = Vec::new();
        query.push(("sell_tokens".into(), format!("{}", request.token_in)));
        query.push(("sell_amounts".into(), request.amount_in.to_string()));
        for out in request.outputs() {
            query.push(("buy_tokens".into(), format!("{out}")));
        }
        query.push(("taker_address".into(), format!("{}", request.taker)));
        query.push(("receiver_address".into(), format!("{}", request.receiver)));
        if let Some(limit) = self.limit_amount {
            query.push(("limit_amount".into(), limit.to_string()));
        }
        if !self.expiry_type.is_empty() {
            query.push(("expiry_type".into(), self.expiry_type.clone()));
        }

        let mut req = self.http.get(&url).query(&query);
        if let Some(key) = self.api_key.as_deref().filter(|k| !k.is_empty()) {
            req = req.bearer_auth(key);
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

        serde_json::from_str::<BebopQuoteResponse>(&body)
            .map_err(|e| RfqError::Parse(format!("{e}; body={}", truncate_body(&body))))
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
