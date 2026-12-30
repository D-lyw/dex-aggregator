use alloy::primitives::{Address, U256};
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct DexAggregatorConfig {
    pub chain_id: u64,
    pub enabled: bool,
    pub pool_index_path: PathBuf,
    pub wrapped_native: Address,
    pub native_aliases: Vec<Address>,
    pub bridge_tokens: Vec<Address>,
    pub ignored_tokens: HashSet<Address>,
    pub split_max_splits: usize,
    pub split_routing_threshold_usd: f64,
    pub realtime_ws_endpoints: Vec<String>,
    pub sync_intervals: AmmSyncIntervals,
    /// Optional RFQ candidate configuration. `None` (or `mode == RfqMode::Off`)
    /// keeps the legacy AMM-Router-only behaviour of `calculate_execution_candidates`.
    pub rfq: Option<RfqConfig>,
}

impl DexAggregatorConfig {
    pub fn is_ignored_token(&self, token: Address) -> bool {
        self.ignored_tokens.contains(&token)
    }

    pub fn should_suppress_pair_alert(&self, token_in: Address, token_out: Address) -> bool {
        self.is_ignored_token(token_in) || self.is_ignored_token(token_out)
    }
}

#[derive(Debug, Clone)]
pub struct AmmSyncIntervals {
    pub non_event_sync: Duration,
    pub curve_sync: Duration,
    pub drift_probe: Duration,
    pub slipstream_fee_sync: Duration,
    pub maintenance: Duration,
}

impl Default for AmmSyncIntervals {
    fn default() -> Self {
        Self {
            non_event_sync: Duration::from_secs(370),
            curve_sync: Duration::from_secs(190),
            drift_probe: Duration::from_secs(210),
            slipstream_fee_sync: Duration::from_secs(295),
            maintenance: Duration::from_secs(470),
        }
    }
}

/// RFQ provider kind (only Bebop is wired up initially).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RfqProviderKind {
    Bebop,
}

/// RFQ 渠道的启用模式。
///
/// - `Off`（默认）：完全不请求 RFQ，`calculate_execution_candidates` 直接走旧的本地
///   `calculate_routes` 路径，行为与引入 RFQ 前一致。
/// - `Shadow`（影子/观察）：并行请求 RFQ 并记录 `comparison` / `RouteDecision.rfq`，
///   但 `selected` **永远只用本地方案**。用于实盘流量上验证 RFQ 价格、校验通过率
///   和延迟，不影响任何实际执行。
/// - `Live`（实盘）：RFQ 净利超过本地净利 + `comparison_margin_usd` 时才选择 RFQ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RfqMode {
    #[default]
    Off,
    Shadow,
    Live,
}

impl RfqMode {
    /// `Off` 之外的模式都需要构建 provider 并真正发请求。
    pub fn is_enabled(&self) -> bool {
        !matches!(self, RfqMode::Off)
    }

    /// 字符串解析（环境变量 / CLI 用，大小写不敏感）。
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "false" | "0" | "none" | "" => Ok(RfqMode::Off),
            "shadow" | "observe" | "dry" => Ok(RfqMode::Shadow),
            "live" | "on" | "true" | "1" => Ok(RfqMode::Live),
            other => {
                anyhow::bail!("invalid RFQ mode `{other}` (expected one of: off | shadow | live)")
            }
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            RfqMode::Off => "off",
            RfqMode::Shadow => "shadow",
            RfqMode::Live => "live",
        }
    }
}

/// RFQ candidate configuration.
///
/// `mode == RfqMode::Off` (the default) or `DexAggregatorConfig::rfq == None`
/// keeps the AMM-Router-only behavior. API credentials are read from
/// deployment configuration (environment variable is recommended) and are
/// redacted by the `Debug` impl so they never end up in logs.
#[derive(Clone)]
pub struct RfqConfig {
    /// 渠道模式（见 [`RfqMode`]），默认 `Off`。
    pub mode: RfqMode,
    pub provider: RfqProviderKind,
    /// Base URL, e.g. `https://api.bebop.xyz`.
    pub api_base_url: String,
    /// Network path segment, e.g. `ethereum`. See
    /// [`crate::rfq::bebop::network_for_chain`].
    pub api_network: String,
    /// Bearer API key. Without one Bebop returns widened demo-mode quotes and
    /// is heavily rate limited.
    pub api_key: Option<String>,
    /// Address that calls the settlement (`msg.sender`): the DexRouter contract.
    pub taker: Address,
    /// Whitelisted settlement/router targets (`tx.to`).
    pub settlement_whitelist: Vec<Address>,
    /// Whitelisted approval targets (`approvalTarget`).
    pub approval_target_whitelist: Vec<Address>,
    /// Minimum remaining seconds between `target_block_ts` and quote expiry.
    pub expiry_safety_secs: u64,
    /// HTTP timeout for a single quote request.
    pub request_timeout: Duration,
    /// RFQ must beat the AMM Router net profit by at least this many USD to be selected.
    pub comparison_margin_usd: f64,
    /// Subtract this from the provider `tx.gas` to match the AMM Router gas basis
    /// (`AggregatedSwapRoutes.estimated_gas` does not include the 21,000 intrinsic cost).
    pub gas_intrinsic_deduction: u64,
    /// 当报价响应缺少 `tx.gas` 时使用的保守 gas 估计（避免按 0 gas 高估 RFQ 净利）。
    pub default_gas_estimate: u64,
    /// Extra explicit fee (USD) to subtract from the RFQ candidate if it is not
    /// already netted out of the quoted buy amounts.
    pub explicit_fee_usd: f64,
    /// Optional `limit_amount` sent on the quote request. Semantics for
    /// multi-buy quotes are provider-specific (see docs §12); `None` = not sent.
    pub limit_amount: Option<U256>,
    /// Bebop `expiry_type`: `short` or `standard`.
    pub expiry_type: String,
    /// Bebop `approval_type` sent on the request (`Standard` | `Permit2`).
    /// 当前只接 `Standard`（DexRouter 直接 approve `approvalTarget`）。
    pub approval_type: String,
    /// 响应 `approvalType` 允许取值（白名单，默认仅 `Standard`）。
    pub allowed_approval_types: Vec<String>,
    /// Optional `origin_address` sent on the request (tx.origin / original user).
    pub origin_address: Option<Address>,
    /// Optional `user-region` header (ISO 3166-1 alpha-2), e.g. `HK`.
    pub user_region: Option<String>,
    /// 1→N（多输出）报价的 `buy_tokens_ratios` 覆盖值，顺序与
    /// `RfqQuoteRequest::outputs()` 一致（`[output_asset, wrapped_native]`）。
    /// `None` = 每个机会按 USD 目标自动计算（见 `compute_buy_ratios`）。
    pub buy_tokens_ratios: Option<Vec<f64>>,
    /// 自动计算债务占比时的缓冲（基点，100 = 1%），防止成交价略差于预期时债务
    /// 覆盖不足被硬门槛拒绝。默认 50（0.5%）。
    pub debt_ratio_buffer_bps: u32,
}

impl Default for RfqConfig {
    fn default() -> Self {
        Self {
            mode: RfqMode::Off,
            provider: RfqProviderKind::Bebop,
            api_base_url: "https://api.bebop.xyz".to_string(),
            api_network: "ethereum".to_string(),
            api_key: None,
            taker: Address::ZERO,
            settlement_whitelist: Vec::new(),
            approval_target_whitelist: Vec::new(),
            expiry_safety_secs: 2,
            request_timeout: Duration::from_secs(2),
            comparison_margin_usd: 0.0,
            gas_intrinsic_deduction: 21_000,
            default_gas_estimate: 250_000,
            explicit_fee_usd: 0.0,
            limit_amount: None,
            expiry_type: "short".to_string(),
            approval_type: "Standard".to_string(),
            allowed_approval_types: vec!["Standard".to_string()],
            origin_address: None,
            user_region: None,
            buy_tokens_ratios: None,
            debt_ratio_buffer_bps: 50,
        }
    }
}

impl std::fmt::Debug for RfqConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the API key.
        let key = match self.api_key.as_deref() {
            Some(k) if !k.is_empty() => "<redacted>",
            _ => "<none>",
        };
        f.debug_struct("RfqConfig")
            .field("mode", &self.mode)
            .field("provider", &self.provider)
            .field("api_base_url", &self.api_base_url)
            .field("api_network", &self.api_network)
            .field("api_key", &key)
            .field("taker", &self.taker)
            .field("settlement_whitelist", &self.settlement_whitelist)
            .field("approval_target_whitelist", &self.approval_target_whitelist)
            .field("expiry_safety_secs", &self.expiry_safety_secs)
            .field("request_timeout", &self.request_timeout)
            .field("comparison_margin_usd", &self.comparison_margin_usd)
            .field("gas_intrinsic_deduction", &self.gas_intrinsic_deduction)
            .field("default_gas_estimate", &self.default_gas_estimate)
            .field("explicit_fee_usd", &self.explicit_fee_usd)
            .field("limit_amount", &self.limit_amount)
            .field("expiry_type", &self.expiry_type)
            .field("approval_type", &self.approval_type)
            .field("allowed_approval_types", &self.allowed_approval_types)
            .field("origin_address", &self.origin_address)
            .field("user_region", &self.user_region)
            .field("buy_tokens_ratios", &self.buy_tokens_ratios)
            .field("debt_ratio_buffer_bps", &self.debt_ratio_buffer_bps)
            .finish()
    }
}

impl RfqConfig {
    /// Ethereum 主网 Bebop 预置配置（`mode` 需要调用方显式设定）。
    ///
    /// 白名单只包含 Bebop 官方文档/源码中的合约：
    /// - 结算目标：`BebopRouter`（新版默认）+ `BebopSettlement`（老版 `swapAggregate`）；
    /// - 授权目标：`BebopRouter` + `BebopSettlement` + `Permit2`。
    pub fn bebop_ethereum(taker: Address, api_key: Option<String>) -> Self {
        use crate::rfq::bebop::{BEBOP_ROUTER, BEBOP_SETTLEMENT_V2, PERMIT2};
        Self {
            mode: RfqMode::Live,
            api_base_url: "https://api.bebop.xyz".to_string(),
            api_network: "ethereum".to_string(),
            api_key,
            taker,
            settlement_whitelist: vec![BEBOP_ROUTER, BEBOP_SETTLEMENT_V2],
            approval_target_whitelist: vec![BEBOP_ROUTER, BEBOP_SETTLEMENT_V2, PERMIT2],
            ..Self::default()
        }
    }

    /// Fail-fast 配置校验。在任何请求发出前调用，配置不完整就让 provider 构建失败
    /// （上层会记录警告并退回"仅本地"），而不是让每条报价都静默校验失败。
    pub fn validate(&self, chain_id: u64) -> anyhow::Result<()> {
        if chain_id == 0 {
            anyhow::bail!("chain_id must be non-zero");
        }
        if !self.mode.is_enabled() {
            return Ok(());
        }
        if self.api_base_url.trim().is_empty() {
            anyhow::bail!("rfq.api_base_url is empty");
        }
        if self.api_network.trim().is_empty() {
            anyhow::bail!("rfq.api_network is empty");
        }
        if self.taker == Address::ZERO {
            anyhow::bail!("rfq.taker must be the DexRouter contract address (got zero)");
        }
        if self.settlement_whitelist.is_empty() {
            anyhow::bail!("rfq.settlement_whitelist is empty (every quote would be rejected)");
        }
        if self.settlement_whitelist.contains(&Address::ZERO) {
            anyhow::bail!("rfq.settlement_whitelist contains the zero address");
        }
        if self.approval_target_whitelist.is_empty() {
            anyhow::bail!("rfq.approval_target_whitelist is empty (every quote would be rejected)");
        }
        if self.approval_target_whitelist.contains(&Address::ZERO) {
            anyhow::bail!("rfq.approval_target_whitelist contains the zero address");
        }
        if self.request_timeout.is_zero() {
            anyhow::bail!("rfq.request_timeout is zero");
        }
        if !self.comparison_margin_usd.is_finite() || self.comparison_margin_usd < 0.0 {
            anyhow::bail!("rfq.comparison_margin_usd must be finite and >= 0");
        }
        if !self.explicit_fee_usd.is_finite() || self.explicit_fee_usd < 0.0 {
            anyhow::bail!("rfq.explicit_fee_usd must be finite and >= 0");
        }
        if self.allowed_approval_types.is_empty() {
            anyhow::bail!("rfq.allowed_approval_types is empty");
        }
        if let Some(ratios) = &self.buy_tokens_ratios {
            if ratios.len() != 2 {
                anyhow::bail!(
                    "rfq.buy_tokens_ratios must contain exactly 2 values [output_asset, wrapped_native]"
                );
            }
            if ratios
                .iter()
                .any(|r| !r.is_finite() || *r <= 0.0 || *r >= 1.0)
            {
                anyhow::bail!("rfq.buy_tokens_ratios values must be finite and in (0, 1)");
            }
            let sum: f64 = ratios.iter().sum();
            if (sum - 1.0).abs() > 1e-6 {
                anyhow::bail!("rfq.buy_tokens_ratios must sum to 1 (got {sum})");
            }
        }
        Ok(())
    }

    /// 从环境变量读取配置（便于测试/灰度，不把 key 写进代码或配置文件）。
    ///
    /// | 变量 | 说明 | 默认 |
    /// |---|---|---|
    /// | `RFQ_MODE` | `off` / `shadow` / `live` | `off` |
    /// | `BEBOP_API_KEY` | Bearer API key | 无（demo 模式） |
    /// | `BEBOP_API_BASE_URL` | API base | `https://api.bebop.xyz` |
    /// | `BEBOP_API_NETWORK` | 网络名 | 由 `chain_id` 推断 |
    /// | `RFQ_TAKER` | taker（DexRouter）地址，必填（非 off 时） | 无 |
    /// | `RFQ_SETTLEMENT_WHITELIST` | 逗号分隔地址 | 无 |
    /// | `RFQ_APPROVAL_TARGET_WHITELIST` | 逗号分隔地址 | 无 |
    /// | `RFQ_EXPIRY_TYPE` | `short` / `standard` | `short` |
    /// | `RFQ_EXPIRY_SAFETY_SECS` | 过期安全余量 | `2` |
    /// | `RFQ_REQUEST_TIMEOUT_MS` | 单次 HTTP 超时 | `2000` |
    /// | `RFQ_COMPARISON_MARGIN_USD` | 选用 RFQ 所需的最小领先 | `0` |
    /// | `RFQ_GAS_INTRINSIC_DEDUCTION` | 从 `tx.gas` 中扣除的 intrinsic gas | `21000` |
    /// | `RFQ_DEFAULT_GAS_ESTIMATE` | `tx.gas` 缺失时的保守估计 | `250000` |
    /// | `RFQ_DEBT_RATIO_BUFFER_BPS` | 自动计算债务占比的缓冲 | `50` |
    /// | `RFQ_BUY_RATIOS` | 形如 `0.96,0.04`，覆盖自动比例 | 无 |
    /// | `RFQ_APPROVAL_TYPE` | 请求的 `approval_type` | `Standard` |
    /// | `RFQ_ALLOWED_APPROVAL_TYPES` | 逗号分隔 | `Standard` |
    /// | `RFQ_ORIGIN_ADDRESS` | `origin_address` | 无 |
    /// | `RFQ_USER_REGION` | `user-region` 头（如 `HK`） | 无 |
    /// | `RFQ_LIMIT_AMOUNT` | `limit_amount` | 无 |
    pub fn from_env(chain_id: u64) -> anyhow::Result<Self> {
        use std::str::FromStr;

        let mut cfg = RfqConfig::default();
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());

        cfg.mode = match env("RFQ_MODE") {
            Some(v) => RfqMode::parse(&v)?,
            None => RfqMode::Off,
        };
        if let Some(v) = env("BEBOP_API_BASE_URL") {
            cfg.api_base_url = v;
        }
        cfg.api_network = env("BEBOP_API_NETWORK").unwrap_or_else(|| {
            crate::rfq::bebop::network_for_chain(chain_id)
                .unwrap_or("ethereum")
                .to_string()
        });
        cfg.api_key = env("BEBOP_API_KEY");
        cfg.taker = parse_addr_opt(env("RFQ_TAKER"), "RFQ_TAKER")?.unwrap_or(Address::ZERO);
        if let Some(v) = env("RFQ_SETTLEMENT_WHITELIST") {
            cfg.settlement_whitelist = parse_addr_list(&v, "RFQ_SETTLEMENT_WHITELIST")?;
        }
        if let Some(v) = env("RFQ_APPROVAL_TARGET_WHITELIST") {
            cfg.approval_target_whitelist = parse_addr_list(&v, "RFQ_APPROVAL_TARGET_WHITELIST")?;
        }
        if let Some(v) = env("RFQ_EXPIRY_TYPE") {
            cfg.expiry_type = v;
        }
        if let Some(v) = env("RFQ_EXPIRY_SAFETY_SECS") {
            cfg.expiry_safety_secs = v
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid RFQ_EXPIRY_SAFETY_SECS: {v}"))?;
        }
        if let Some(v) = env("RFQ_REQUEST_TIMEOUT_MS") {
            let ms: u64 = v
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid RFQ_REQUEST_TIMEOUT_MS: {v}"))?;
            cfg.request_timeout = Duration::from_millis(ms);
        }
        if let Some(v) = env("RFQ_COMPARISON_MARGIN_USD") {
            cfg.comparison_margin_usd = v
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid RFQ_COMPARISON_MARGIN_USD: {v}"))?;
        }
        if let Some(v) = env("RFQ_GAS_INTRINSIC_DEDUCTION") {
            cfg.gas_intrinsic_deduction = v
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid RFQ_GAS_INTRINSIC_DEDUCTION: {v}"))?;
        }
        if let Some(v) = env("RFQ_DEFAULT_GAS_ESTIMATE") {
            cfg.default_gas_estimate = v
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid RFQ_DEFAULT_GAS_ESTIMATE: {v}"))?;
        }
        if let Some(v) = env("RFQ_DEBT_RATIO_BUFFER_BPS") {
            cfg.debt_ratio_buffer_bps = v
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid RFQ_DEBT_RATIO_BUFFER_BPS: {v}"))?;
        }
        if let Some(v) = env("RFQ_BUY_RATIOS") {
            let ratios = v
                .split(',')
                .map(|s| s.trim().parse::<f64>())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| anyhow::anyhow!("invalid RFQ_BUY_RATIOS: {v}"))?;
            cfg.buy_tokens_ratios = Some(ratios);
        }
        if let Some(v) = env("RFQ_APPROVAL_TYPE") {
            cfg.approval_type = v;
        }
        if let Some(v) = env("RFQ_ALLOWED_APPROVAL_TYPES") {
            cfg.allowed_approval_types = v
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        cfg.origin_address = parse_addr_opt(env("RFQ_ORIGIN_ADDRESS"), "RFQ_ORIGIN_ADDRESS")?;
        cfg.user_region = env("RFQ_USER_REGION");
        if let Some(v) = env("RFQ_LIMIT_AMOUNT") {
            cfg.limit_amount = Some(
                U256::from_str(&v).map_err(|_| anyhow::anyhow!("invalid RFQ_LIMIT_AMOUNT: {v}"))?,
            );
        }
        Ok(cfg)
    }
}

fn parse_addr_opt(raw: Option<String>, name: &str) -> anyhow::Result<Option<Address>> {
    match raw {
        None => Ok(None),
        Some(v) => {
            let a = v
                .trim()
                .parse::<Address>()
                .map_err(|e| anyhow::anyhow!("invalid {name} `{v}`: {e}"))?;
            Ok(Some(a))
        }
    }
}

fn parse_addr_list(raw: &str, name: &str) -> anyhow::Result<Vec<Address>> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let a = p
            .parse::<Address>()
            .map_err(|e| anyhow::anyhow!("invalid address in {name} `{p}`: {e}"))?;
        out.push(a);
    }
    Ok(out)
}
