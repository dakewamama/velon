//! Economy-scale Solana exposure engine powered by CoinGecko Onchain API.
//!
//! Strict determinism boundary: market prices, liquidity reserves, and USD exposure are
//! strictly a response/monitor enrichment layer and NEVER enter `Snapshot`, `Record.id`,
//! or offline replay verification. If CoinGecko is unconfigured, rate-limited, or unreachable,
//! inspections degrade gracefully with `market_status = "unavailable"`.

use crate::{
    Error, Journal,
    rpc::{InspectedAuthorization, WalletInspection},
    summary::{NEAR_MAX, UNLIMITED, append_market_context},
};
use arm::{Capability, Constraint, ConstraintExpr};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const WRAPPED_SOL_MINT: &str = "So11111111111111111111111111111111111111112";
pub const PRO_BASE_URL: &str = "https://pro-api.coingecko.com/api/v3";
pub const DEMO_BASE_URL: &str = "https://api.coingecko.com/api/v3";
pub const PRO_BATCH_LIMIT: usize = 50;
pub const DEMO_BATCH_LIMIT: usize = 30;
pub const DEFAULT_CACHE_TTL_S: u64 = 30;
pub const ILLIQUID_RESERVE_THRESHOLD_USD: f64 = 10_000.0;
pub const EXTREME_VOLATILITY_24H_PCT: f64 = 50.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarketTier {
    Pro,
    Demo,
}

impl MarketTier {
    pub fn header_name(self) -> &'static str {
        match self {
            Self::Pro => "x-cg-pro-api-key",
            Self::Demo => "x-cg-demo-api-key",
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::Pro => PRO_BASE_URL,
            Self::Demo => DEMO_BASE_URL,
        }
    }

    pub fn batch_limit(self) -> usize {
        match self {
            Self::Pro => PRO_BATCH_LIMIT,
            Self::Demo => DEMO_BATCH_LIMIT,
        }
    }
}

#[derive(Clone, Debug)]
pub struct MarketConfig {
    pub api_key: Option<String>,
    pub tier: MarketTier,
    pub base_url: String,
    pub cache_ttl_s: u64,
    pub timeout_s: u64,
}

impl MarketConfig {
    /// Load CoinGecko configuration from environment:
    /// - `COINGECKO_API_KEY`: API key (if absent, enrichment degrades to `market_status = "unavailable"`).
    /// - `COINGECKO_API_TIER`: `"pro"` (default when key is present) or `"demo"`.
    /// - `COINGECKO_BASE_URL`: optional override for tests or private proxies.
    /// - `MARKET_CACHE_TTL_S`: cache TTL in seconds (default 30s).
    pub fn from_env() -> Self {
        let api_key = std::env::var("COINGECKO_API_KEY")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let tier = match std::env::var("COINGECKO_API_TIER")
            .ok()
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("demo") => MarketTier::Demo,
            _ => MarketTier::Pro,
        };
        let base_url = std::env::var("COINGECKO_BASE_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| tier.default_base_url().to_owned());
        let cache_ttl_s = std::env::var("MARKET_CACHE_TTL_S")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(DEFAULT_CACHE_TTL_S);
        Self {
            api_key,
            tier,
            base_url,
            cache_ttl_s,
            timeout_s: 8,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.api_key.is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TokenMarketData {
    pub mint: String,
    pub symbol: Option<String>,
    pub name: Option<String>,
    pub decimals: Option<u8>,
    pub price_usd: Option<f64>,
    pub fdv_usd: Option<f64>,
    pub market_cap_usd: Option<f64>,
    pub total_reserve_usd: Option<f64>,
    pub volume_24h_usd: Option<f64>,
    pub price_change_24h_pct: Option<f64>,
    pub coingecko_coin_id: Option<String>,
    pub launchpad_graduated: Option<bool>,
    pub gt_score: Option<f64>,
    pub source: String,
    pub fetched_at: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TokenInfoAnalytics {
    pub mint: String,
    pub symbol: Option<String>,
    pub name: Option<String>,
    pub coingecko_coin_id: Option<String>,
    pub gt_score: Option<f64>,
    pub gt_verified: Option<bool>,
    pub holders_count: Option<u64>,
    pub mint_authority: Option<String>,
    pub freeze_authority: Option<String>,
    pub is_honeypot: Option<String>,
    pub launchpad_graduated: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuthorityMarketExposure {
    pub mint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_balance_ui: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delegated_allowance_ui: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nominal_usd_at_risk: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub realizable_drain_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_reserve_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_24h_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_change_24h_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fdv_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_cap_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coingecko_coin_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launchpad_graduated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gt_score: Option<f64>,
    pub market_risk_flags: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HighestRiskAuthority {
    pub authorization_id: String,
    pub source: String,
    pub protocol: String,
    pub mint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    pub nominal_usd_at_risk: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub realizable_drain_usd: Option<f64>,
    pub revocable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EconomySummary {
    pub total_nominal_usd_at_risk: f64,
    pub total_realizable_drain_usd: f64,
    pub priced_authorities_count: usize,
    pub unpriced_authorities_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub highest_risk_authority: Option<HighestRiskAuthority>,
    pub by_protocol_usd: BTreeMap<String, f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_as_of_unix: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct MarketFetchResult {
    pub status: String,
    pub tokens: HashMap<String, TokenMarketData>,
    pub as_of_unix: Option<i64>,
}

#[derive(Clone)]
pub struct MarketClient {
    config: MarketConfig,
    http: reqwest::Client,
    cache: Arc<RwLock<HashMap<String, TokenMarketData>>>,
}

impl MarketClient {
    pub fn from_env() -> Self {
        Self::new(MarketConfig::from_env())
    }

    pub fn disabled() -> Self {
        Self::new(MarketConfig {
            api_key: None,
            tier: MarketTier::Pro,
            base_url: PRO_BASE_URL.into(),
            cache_ttl_s: DEFAULT_CACHE_TTL_S,
            timeout_s: 8,
        })
    }

    pub fn new(config: MarketConfig) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_s))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            config,
            http,
            cache: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.config.is_enabled()
    }

    pub fn batch_limit(&self) -> usize {
        self.config.tier.batch_limit()
    }

    fn auth_header(&self) -> Option<(&'static str, &str)> {
        self.config
            .api_key
            .as_deref()
            .map(|key| (self.config.tier.header_name(), key))
    }

    /// Resolve CoinGecko market data for an arbitrary set of Solana token mints.
    /// Checks in-memory TTL cache -> SQLite `token_market_cache` -> parallel CoinGecko batches
    /// (50/call on Pro/Analyst, 30/call on Demo) with simple price & native SOL fallbacks.
    pub async fn fetch_tokens(
        &self,
        journal: &Journal,
        mints: &[String],
    ) -> MarketFetchResult {
        if !self.is_enabled() {
            return MarketFetchResult {
                status: "unavailable".into(),
                tokens: HashMap::new(),
                as_of_unix: None,
            };
        }
        let unique: Vec<String> = mints
            .iter()
            .filter(|m| !m.is_empty())
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if unique.is_empty() {
            return MarketFetchResult {
                status: "live".into(),
                tokens: HashMap::new(),
                as_of_unix: Some(unix_now()),
            };
        }

        let now = unix_now();
        let ttl = i64::try_from(self.config.cache_ttl_s).unwrap_or(30);
        let mut resolved: HashMap<String, TokenMarketData> = HashMap::new();
        let mut stale_fallback: HashMap<String, TokenMarketData> = HashMap::new();
        let mut missing_mem = Vec::new();
        let mut hit_cache = false;

        // 1. In-memory TTL cache.
        if let Ok(guard) = self.cache.read() {
            for mint in &unique {
                if let Some(entry) = guard.get(mint) {
                    if now.saturating_sub(entry.fetched_at) <= ttl {
                        resolved.insert(mint.clone(), entry.clone());
                        hit_cache = true;
                    } else {
                        stale_fallback.insert(mint.clone(), entry.clone());
                        missing_mem.push(mint.clone());
                    }
                } else {
                    missing_mem.push(mint.clone());
                }
            }
        } else {
            missing_mem = unique.clone();
        }

        // 2. SQLite `token_market_cache` for memory misses.
        let mut to_fetch = Vec::new();
        for mint in missing_mem {
            if let Ok(Some(row)) = load_cached_token(journal, &mint).await {
                if now.saturating_sub(row.fetched_at) <= ttl {
                    if let Ok(mut guard) = self.cache.write() {
                        guard.insert(mint.clone(), row.clone());
                    }
                    resolved.insert(mint, row);
                    hit_cache = true;
                } else {
                    stale_fallback.insert(mint.clone(), row);
                    to_fetch.push(mint);
                }
            } else {
                to_fetch.push(mint);
            }
        }

        if to_fetch.is_empty() {
            let as_of = resolved.values().map(|v| v.fetched_at).max();
            return MarketFetchResult {
                status: "cached".into(),
                tokens: resolved,
                as_of_unix: as_of,
            };
        }

        if !self.is_enabled() {
            // Graceful degradation when COINGECKO_API_KEY is unset.
            if resolved.is_empty() {
                return MarketFetchResult {
                    status: "unavailable".into(),
                    tokens: HashMap::new(),
                    as_of_unix: None,
                };
            }
            let as_of = resolved.values().map(|v| v.fetched_at).max();
            return MarketFetchResult {
                status: "partial".into(),
                tokens: resolved,
                as_of_unix: as_of,
            };
        }

        // 3. Parallel batch fetch from CoinGecko `/onchain/networks/solana/tokens/multi/{addresses}`.
        let batch_size = self.batch_limit().max(1);
        let mut join_set = tokio::task::JoinSet::new();
        for chunk in to_fetch.chunks(batch_size) {
            let chunk_owned: Vec<String> = chunk.to_vec();
            let this = self.clone();
            join_set.spawn(async move { this.fetch_batch_live(&chunk_owned).await });
        }

        let mut any_live_ok = false;
        let mut any_live_err = false;
        let mut freshly_fetched: HashMap<String, TokenMarketData> = HashMap::new();
        while let Some(joined) = join_set.join_next().await {
            match joined {
                Ok(Ok(batch_map)) => {
                    any_live_ok = true;
                    freshly_fetched.extend(batch_map);
                }
                _ => {
                    any_live_err = true;
                }
            }
        }

        // Persist freshly fetched tokens to SQLite + memory cache.
        for (mint, data) in &freshly_fetched {
            let _ = store_cached_token(journal, data).await;
            if let Ok(mut guard) = self.cache.write() {
                guard.insert(mint.clone(), data.clone());
            }
            resolved.insert(mint.clone(), data.clone());
        }

        // If upstream failed for some mints, fall back to stale cache if available.
        let mut used_stale = false;
        if any_live_err {
            for (mint, stale) in stale_fallback {
                if !resolved.contains_key(&mint) {
                    resolved.insert(mint, stale);
                    used_stale = true;
                }
            }
        }

        let status = if any_live_err && !any_live_ok && resolved.is_empty() {
            "unavailable".into()
        } else if any_live_err && (!any_live_ok || used_stale) {
            if resolved.is_empty() {
                "unavailable".into()
            } else {
                "partial".into()
            }
        } else if any_live_ok {
            "live".into()
        } else if hit_cache {
            "cached".into()
        } else {
            "unavailable".into()
        };

        let as_of = resolved.values().map(|v| v.fetched_at).max().or_else(|| {
            if any_live_ok {
                Some(unix_now())
            } else {
                None
            }
        });

        MarketFetchResult {
            status,
            tokens: resolved,
            as_of_unix: as_of,
        }
    }

    async fn fetch_batch_live(
        &self,
        mints: &[String],
    ) -> Result<HashMap<String, TokenMarketData>, Error> {
        let now = unix_now();
        let mut out: HashMap<String, TokenMarketData> = HashMap::new();
        let mut multi_ok = false;

        // Primary: GET /onchain/networks/solana/tokens/multi/{addresses}?include=top_pools&include_composition=true&include_inactive_source=true
        let joined = mints.join(",");
        let multi_url = format!(
            "{}/onchain/networks/solana/tokens/multi/{joined}?include=top_pools&include_composition=true&include_inactive_source=true",
            self.config.base_url
        );
        if let Ok(body) = self.get_json(&multi_url).await {
            multi_ok = true;
            parse_tokens_multi_response(&body, now, &mut out);
        }

        // Fallback 1: GET /onchain/simple/networks/solana/token_price/{missing} (available on Analyst/Pro & Demo)
        // Also fills `price_change_24h_pct` for any token whose top pool wasn't in `included`.
        let need_simple: Vec<String> = mints
            .iter()
            .filter(|m| {
                out.get(*m)
                    .is_none_or(|d| d.price_usd.is_none() || d.price_change_24h_pct.is_none())
            })
            .cloned()
            .collect();
        let mut simple_ok = false;
        if !need_simple.is_empty() {
            let need_joined = need_simple.join(",");
            let simple_net_url = format!(
                "{}/onchain/simple/networks/solana/token_price/{need_joined}?include_market_cap=true&mcap_fdv_fallback=true&include_24hr_vol=true&include_24hr_price_change=true&include_total_reserve_in_usd=true&include_inactive_source=true",
                self.config.base_url
            );
            if let Ok(body) = self.get_json(&simple_net_url).await {
                simple_ok = true;
                parse_simple_token_price_response(&body, false, now, &mut out);
            } else {
                // Fallback 2: Cross-network GET /onchain/simple/token_price/multi (Enterprise / custom proxies)
                let prefixed = need_simple
                    .iter()
                    .map(|m| format!("solana:{m}"))
                    .collect::<Vec<_>>()
                    .join(",");
                let simple_multi_url = format!(
                    "{}/onchain/simple/token_price/multi?tokens={prefixed}&include_market_cap=true&mcap_fdv_fallback=true&include_24hr_vol=true&include_24hr_price_change=true&include_total_reserve_in_usd=true&include_inactive_source=true",
                    self.config.base_url
                );
                if let Ok(body) = self.get_json(&simple_multi_url).await {
                    simple_ok = true;
                    parse_simple_token_price_response(&body, true, now, &mut out);
                }
            }
        }

        // Fallback 3: Native SOL pricing via GET /simple/price?ids=solana&vs_currencies=usd...
        let mut sol_ok = false;
        if mints.iter().any(|m| m == WRAPPED_SOL_MINT)
            && out
                .get(WRAPPED_SOL_MINT)
                .is_none_or(|d| d.price_usd.is_none())
        {
            let sol_url = format!(
                "{}/simple/price?ids=solana&vs_currencies=usd&include_market_cap=true&include_24hr_vol=true&include_24hr_change=true",
                self.config.base_url
            );
            if let Ok(body) = self.get_json(&sol_url).await {
                sol_ok = true;
                parse_native_sol_simple_price(&body, now, &mut out);
            }
        }

        if !multi_ok && !simple_ok && !sol_ok {
            return Err(Error::InvalidObservation("coingecko upstream unavailable"));
        }

        // Negative-cache mints absent from a healthy CoinGecko response so unpriced spam/airdrop
        // mints do not trigger redundant upstream calls on warm inspections within the TTL window.
        for mint in mints {
            out.entry(mint.clone()).or_insert_with(|| TokenMarketData {
                mint: mint.clone(),
                symbol: None,
                name: None,
                decimals: None,
                price_usd: None,
                fdv_usd: None,
                market_cap_usd: None,
                total_reserve_usd: None,
                volume_24h_usd: None,
                price_change_24h_pct: None,
                coingecko_coin_id: None,
                launchpad_graduated: None,
                gt_score: None,
                source: "coingecko:unpriced".into(),
                fetched_at: now,
            });
        }

        Ok(out)
    }

    /// Fetch detailed token analytics (`gt_score`, `holders`, `mint_authority`, `is_honeypot`)
    /// from `GET /onchain/networks/solana/tokens/{address}/info` and update `gt_score` in SQLite cache.
    pub async fn fetch_token_info(
        &self,
        journal: &Journal,
        mint: &str,
    ) -> Result<Option<TokenInfoAnalytics>, Error> {
        if !self.is_enabled() {
            return Ok(None);
        }
        let url = format!(
            "{}/onchain/networks/solana/tokens/{mint}/info",
            self.config.base_url
        );
        let body = self.get_json(&url).await?;
        let Some(attrs) = body.pointer("/data/attributes") else {
            return Ok(None);
        };
        let gt_score = parse_opt_non_negative_f64(attrs.get("gt_score"));
        let launchpad_graduated = parse_launchpad_graduated(attrs.get("launchpad_details"));
        let info = TokenInfoAnalytics {
            mint: mint.to_owned(),
            symbol: parse_opt_non_empty_str(attrs.get("symbol")),
            name: parse_opt_non_empty_str(attrs.get("name")),
            coingecko_coin_id: parse_opt_non_empty_str(attrs.get("coingecko_coin_id")),
            gt_score,
            gt_verified: attrs.get("gt_verified").and_then(Value::as_bool),
            holders_count: parse_opt_u64(attrs.pointer("/holders/count")),
            mint_authority: parse_opt_non_empty_str(attrs.get("mint_authority")),
            freeze_authority: parse_opt_non_empty_str(attrs.get("freeze_authority")),
            is_honeypot: attrs.get("is_honeypot").and_then(|v| match v {
                Value::Null => None,
                Value::Bool(b) => Some(b.to_string()),
                Value::String(s) => {
                    let trimmed = s.trim();
                    (!trimmed.is_empty()).then(|| trimmed.to_owned())
                }
                other => Some(other.to_string()),
            }),
            launchpad_graduated,
        };
        if let Some(score) = gt_score {
            let _ = sqlx::query("UPDATE token_market_cache SET gt_score = ? WHERE mint = ?")
                .bind(score)
                .bind(mint)
                .execute(journal.pool())
                .await;
            if let Ok(mut guard) = self.cache.write()
                && let Some(cached) = guard.get_mut(mint)
            {
                cached.gt_score = Some(score);
            }
        }
        Ok(Some(info))
    }

    async fn get_json(&self, url: &str) -> Result<Value, Error> {
        let mut req = self.http.get(url).header("Accept", "application/json");
        if let Some((hdr, key)) = self.auth_header() {
            req = req.header(hdr, key);
        }
        let resp = req
            .send()
            .await
            .map_err(|_| Error::InvalidObservation("coingecko network failure"))?;
        if !resp.status().is_success() {
            return Err(Error::InvalidObservation("coingecko non-200 response"));
        }
        resp.json::<Value>()
            .await
            .map_err(|_| Error::InvalidObservation("coingecko invalid json"))
    }

    /// Enrich a compiled `WalletInspection` with live CoinGecko USD blast radius, liquidity-adjusted
    /// realizable drain, structured risk flags, `economy_summary`, and USD-enriched `plain_summary`.
    /// Pure enrichment: NEVER mutates `Record.id` or journal snapshots, and degrades gracefully.
    pub async fn enrich_inspection(
        &self,
        journal: &Journal,
        inspection: &mut WalletInspection,
        source_balances: &BTreeMap<String, (u64, Option<u8>, Option<String>)>,
    ) {
        let stake_lamports: HashMap<String, u64> = inspection
            .stake_postures
            .iter()
            .map(|p| (p.stake_account.clone(), p.delegated_lamports))
            .collect();

        // Collect all mints referenced by spendable authorities.
        let mut mints: BTreeSet<String> = BTreeSet::new();
        for auth in &inspection.authorizations {
            if let Some(mint) = extract_spend_mint(auth, source_balances) {
                mints.insert(mint);
            }
        }
        if !inspection.stake_postures.is_empty() {
            mints.insert(WRAPPED_SOL_MINT.to_owned());
        }

        let mint_list: Vec<String> = mints.into_iter().collect();
        let fetched = self.fetch_tokens(journal, &mint_list).await;
        inspection.market_status = fetched.status.clone();

        let mut total_nominal = 0.0_f64;
        let mut total_realizable = 0.0_f64;
        let mut priced_count = 0usize;
        let mut unpriced_count = 0usize;
        let mut by_protocol: BTreeMap<String, f64> = BTreeMap::new();
        let mut highest: Option<HighestRiskAuthority> = None;

        for auth in &mut inspection.authorizations {
            if !is_spend_exposure_grant(auth) {
                continue;
            }
            let Some(mint) = extract_spend_mint(auth, source_balances) else {
                continue;
            };
            let market_data = fetched.tokens.get(&mint);
            let is_stake = auth.authorization.resource.namespace == "solana:stake-account";
            let is_permanent_delegate =
                auth.authorization.resource.namespace == "solana:mint-token-accounts"
                    || auth.authorization.id.contains(":permanent-delegate");

            let (raw_balance, balance_decimals) = if is_stake {
                (
                    stake_lamports
                        .get(&auth.authorization.resource.id)
                        .copied(),
                    Some(9_u8),
                )
            } else if is_permanent_delegate {
                // PermanentDelegate applies across every token account the wallet holds for this mint.
                let mut total: u64 = 0;
                let mut found = false;
                let mut dec = None;
                for (amt, d, entry_mint) in source_balances.values() {
                    if entry_mint.as_deref() == Some(mint.as_str()) {
                        total = total.saturating_add(*amt);
                        found = true;
                        if dec.is_none() {
                            dec = *d;
                        }
                    }
                }
                if found {
                    (Some(total), dec)
                } else {
                    (None, None)
                }
            } else {
                source_balances
                    .get(&auth.authorization.resource.id)
                    .or_else(|| {
                        let source_id = auth
                            .authorization
                            .id
                            .split(':')
                            .nth(1)
                            .unwrap_or_default();
                        source_balances.get(source_id)
                    })
                    .map(|(amt, dec, _)| (Some(*amt), *dec))
                    .unwrap_or((None, None))
            };

            let decimals = balance_decimals
                .or_else(|| market_data.and_then(|m| m.decimals))
                .or(if is_stake { Some(9) } else { None });

            let token_balance_ui = match (raw_balance, decimals) {
                (Some(raw), Some(dec)) => Some(units_to_ui(raw, dec)),
                _ => None,
            };

            let raw_allowance = extract_amount_limit(&auth.authorization.constraints);
            let delegated_allowance_ui = if is_permanent_delegate || is_stake {
                None
            } else {
                match (raw_allowance, decimals) {
                    (Some(amt), Some(dec)) if amt < NEAR_MAX && amt != UNLIMITED => {
                        Some(units_to_ui(amt, dec))
                    }
                    _ => None,
                }
            };

            let effective_ui = match (token_balance_ui, delegated_allowance_ui) {
                (Some(bal), Some(allow)) => Some(bal.min(allow)),
                (Some(bal), None) => Some(bal),
                (None, Some(allow)) => Some(allow),
                (None, None) => None,
            };

            let price_usd = market_data.and_then(|m| m.price_usd);
            let total_reserve_usd = market_data.and_then(|m| m.total_reserve_usd);
            let nominal_usd_at_risk = match (effective_ui, price_usd) {
                (Some(units), Some(price)) if units >= 0.0 && price >= 0.0 => {
                    Some(round_usd(units * price))
                }
                _ => None,
            };
            let realizable_drain_usd = match (nominal_usd_at_risk, total_reserve_usd) {
                (Some(nom), Some(res)) if res >= 0.0 => Some(round_usd(nom.min(res * 0.5))),
                _ => None,
            };

            let mut flags = Vec::new();
            if price_usd.is_none() {
                flags.push("unpriced_mint".to_owned());
            }
            if is_permanent_delegate {
                flags.push("permanent_delegate_full_balance".to_owned());
            }
            if let Some(res) = total_reserve_usd {
                if res < ILLIQUID_RESERVE_THRESHOLD_USD
                    || nominal_usd_at_risk.is_some_and(|nom| nom > 0.0 && res * 0.5 < nom * 0.5)
                {
                    flags.push("illiquid_pool".to_owned());
                }
            }
            if market_data.and_then(|m| m.launchpad_graduated) == Some(false) {
                flags.push("ungraduated_bonding_curve".to_owned());
            }
            if market_data
                .and_then(|m| m.price_change_24h_pct)
                .is_some_and(|pct| pct.abs() >= EXTREME_VOLATILITY_24H_PCT)
            {
                flags.push("extreme_24h_volatility".to_owned());
            }
            if price_usd.is_some() && market_data.and_then(|m| m.market_cap_usd).is_none() {
                flags.push("unverified_market_cap".to_owned());
            }

            if let Some(nom) = nominal_usd_at_risk {
                priced_count += 1;
                total_nominal += nom;
                total_realizable += realizable_drain_usd.unwrap_or(nom);
                *by_protocol
                    .entry(auth.authorization.native_context.protocol.clone())
                    .or_insert(0.0) += nom;

                let is_higher = highest
                    .as_ref()
                    .is_none_or(|cur| nom > cur.nominal_usd_at_risk);
                if is_higher {
                    let source = extract_action_source(auth);
                    highest = Some(HighestRiskAuthority {
                        authorization_id: auth.authorization.id.clone(),
                        source,
                        protocol: auth.authorization.native_context.protocol.clone(),
                        mint: mint.clone(),
                        symbol: market_data.and_then(|m| m.symbol.clone()),
                        nominal_usd_at_risk: nom,
                        realizable_drain_usd,
                        revocable: auth.revocable,
                        state_version: Some(auth.state_version.clone()),
                    });
                }

                auth.plain_summary = append_market_context(
                    &auth.plain_summary,
                    market_data.and_then(|m| m.symbol.as_deref()),
                    Some(nom),
                    realizable_drain_usd,
                    total_reserve_usd,
                    &flags,
                );
            } else {
                unpriced_count += 1;
            }

            auth.market = Some(AuthorityMarketExposure {
                mint,
                symbol: market_data.and_then(|m| m.symbol.clone()),
                name: market_data.and_then(|m| m.name.clone()),
                price_usd,
                token_balance_ui,
                delegated_allowance_ui,
                nominal_usd_at_risk,
                realizable_drain_usd,
                total_reserve_usd,
                volume_24h_usd: market_data.and_then(|m| m.volume_24h_usd),
                price_change_24h_pct: market_data.and_then(|m| m.price_change_24h_pct),
                fdv_usd: market_data.and_then(|m| m.fdv_usd),
                market_cap_usd: market_data.and_then(|m| m.market_cap_usd),
                coingecko_coin_id: market_data.and_then(|m| m.coingecko_coin_id.clone()),
                launchpad_graduated: market_data.and_then(|m| m.launchpad_graduated),
                gt_score: market_data.and_then(|m| m.gt_score),
                market_risk_flags: flags,
            });
        }

        // Round protocol rollups cleanly to cents.
        for val in by_protocol.values_mut() {
            *val = round_usd(*val);
        }

        inspection.economy_summary = Some(EconomySummary {
            total_nominal_usd_at_risk: round_usd(total_nominal),
            total_realizable_drain_usd: round_usd(total_realizable),
            priced_authorities_count: priced_count,
            unpriced_authorities_count: unpriced_count,
            highest_risk_authority: highest,
            by_protocol_usd: by_protocol,
            market_as_of_unix: fetched.as_of_unix,
        });
    }
}

/// Only count direct spend/withdraw authorities toward USD blast radius (avoid double-counting
/// administrative `RevokeAuthority`/`ModifyAuthority` or future unlocked stake handoffs).
pub fn is_spend_exposure_grant(auth: &InspectedAuthorization) -> bool {
    let grant = &auth.authorization;
    if grant.capability != Capability::Spend {
        return false;
    }
    if grant.resource.namespace == "solana:stake-account"
        && grant.id.ends_with(":withdraw:unlocked:spend")
    {
        return false;
    }
    true
}

/// Extract the actionable `source` pubkey for `POST /v1/actions/revoke/prepare`.
pub fn extract_action_source(auth: &InspectedAuthorization) -> String {
    let grant = &auth.authorization;
    match grant.native_context.protocol.as_str() {
        "subscriptions" => grant
            .id
            .split(':')
            .nth(1)
            .unwrap_or(&grant.resource.id)
            .to_owned(),
        _ => grant.resource.id.clone(),
    }
}

fn extract_spend_mint(
    auth: &InspectedAuthorization,
    source_balances: &BTreeMap<String, (u64, Option<u8>, Option<String>)>,
) -> Option<String> {
    let grant = &auth.authorization;
    if grant.resource.namespace == "solana:stake-account" {
        return Some(WRAPPED_SOL_MINT.to_owned());
    }
    if let Some(mint) = extract_mint_from_constraints(&grant.constraints) {
        return Some(mint);
    }
    if grant.resource.namespace == "solana:mint-token-accounts" {
        return Some(grant.resource.id.clone());
    }
    source_balances
        .get(&grant.resource.id)
        .and_then(|(_, _, mint)| mint.clone())
}

fn extract_mint_from_constraints(expr: &ConstraintExpr) -> Option<String> {
    match expr {
        ConstraintExpr::Constraint(Constraint::AmountAtMost { asset, .. })
            if asset.namespace == "solana:mint" =>
        {
            Some(asset.id.clone())
        }
        ConstraintExpr::All(items) | ConstraintExpr::Any(items) => {
            items.iter().find_map(extract_mint_from_constraints)
        }
        _ => None,
    }
}

fn extract_amount_limit(expr: &ConstraintExpr) -> Option<u64> {
    match expr {
        ConstraintExpr::Constraint(Constraint::AmountAtMost { amount, .. }) => Some(*amount),
        ConstraintExpr::All(items) => items.iter().find_map(extract_amount_limit),
        _ => None,
    }
}

fn units_to_ui(raw: u64, decimals: u8) -> f64 {
    (raw as f64) / 10_f64.powi(i32::from(decimals))
}

pub fn round_usd_public(value: f64) -> f64 {
    round_usd(value)
}

fn round_usd(value: f64) -> f64 {
    if !value.is_finite() || value <= 0.0 {
        return 0.0;
    }
    if value < 0.01 {
        (value * 1_000_000.0).round() / 1_000_000.0
    } else {
        (value * 100.0).round() / 100.0
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn parse_opt_f64(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64().filter(|v| v.is_finite()),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            trimmed.parse::<f64>().ok().filter(|v| v.is_finite())
        }
        _ => None,
    }
}

fn parse_opt_non_negative_f64(value: Option<&Value>) -> Option<f64> {
    parse_opt_f64(value).filter(|v| *v >= 0.0)
}

fn parse_opt_non_empty_str(value: Option<&Value>) -> Option<String> {
    let trimmed = value?.as_str()?.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn parse_opt_u64(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn parse_opt_u8(value: Option<&Value>) -> Option<u8> {
    parse_opt_u64(value).and_then(|d| u8::try_from(d).ok())
}

fn parse_launchpad_graduated(details: Option<&Value>) -> Option<bool> {
    let obj = details?.as_object()?;
    if let Some(completed) = obj.get("completed").and_then(Value::as_bool) {
        return Some(completed);
    }
    parse_opt_non_negative_f64(obj.get("graduation_percentage")).map(|pct| pct >= 100.0)
}

fn parse_tokens_multi_response(
    body: &Value,
    now: i64,
    out: &mut HashMap<String, TokenMarketData>,
) {
    // Index `included` top pools by pool ID so we can pull 24h price change % without extra calls.
    let mut pool_h24_change: HashMap<String, f64> = HashMap::new();
    if let Some(included) = body.get("included").and_then(Value::as_array) {
        for item in included {
            if let Some(id) = parse_opt_non_empty_str(item.get("id"))
                && let Some(pct) =
                    parse_opt_f64(item.pointer("/attributes/price_change_percentage/h24"))
            {
                pool_h24_change.insert(id, pct);
            }
        }
    }

    let Some(data) = body.get("data").and_then(Value::as_array) else {
        return;
    };
    for item in data {
        let Some(attrs) = item.get("attributes") else {
            continue;
        };
        let Some(mint) = parse_opt_non_empty_str(attrs.get("address")) else {
            continue;
        };
        // Inspect every pool entry under `relationships.top_pools.data` rather than assuming index 0
        // exists or is present in `included`, tolerating null or empty `top_pools`.
        let price_change_24h_pct = item
            .pointer("/relationships/top_pools/data")
            .and_then(Value::as_array)
            .and_then(|pools| {
                pools.iter().find_map(|p| {
                    p.get("id")
                        .and_then(Value::as_str)
                        .and_then(|id| pool_h24_change.get(id).copied())
                })
            });

        let decimals = parse_opt_u8(attrs.get("decimals"));
        let launchpad_graduated = parse_launchpad_graduated(attrs.get("launchpad_details"));

        out.insert(
            mint.clone(),
            TokenMarketData {
                mint,
                symbol: parse_opt_non_empty_str(attrs.get("symbol")),
                name: parse_opt_non_empty_str(attrs.get("name")),
                decimals,
                price_usd: parse_opt_non_negative_f64(attrs.get("price_usd")),
                fdv_usd: parse_opt_non_negative_f64(attrs.get("fdv_usd")),
                market_cap_usd: parse_opt_non_negative_f64(attrs.get("market_cap_usd")),
                total_reserve_usd: parse_opt_non_negative_f64(attrs.get("total_reserve_in_usd")),
                volume_24h_usd: parse_opt_non_negative_f64(attrs.pointer("/volume_usd/h24")),
                price_change_24h_pct,
                coingecko_coin_id: parse_opt_non_empty_str(attrs.get("coingecko_coin_id")),
                launchpad_graduated,
                gt_score: parse_opt_non_negative_f64(attrs.get("gt_score")),
                source: "coingecko:tokens_multi".into(),
                fetched_at: now,
            },
        );
    }
}

fn parse_simple_token_price_response(
    body: &Value,
    prefixed_network: bool,
    now: i64,
    out: &mut HashMap<String, TokenMarketData>,
) {
    let Some(attrs) = body.pointer("/data/attributes") else {
        return;
    };
    let Some(prices) = attrs.get("token_prices").and_then(Value::as_object) else {
        return;
    };
    let mcaps = attrs.get("market_cap_usd").and_then(Value::as_object);
    let vols = attrs.get("h24_volume_usd").and_then(Value::as_object);
    let changes = attrs
        .get("h24_price_change_percentage")
        .and_then(Value::as_object);
    let reserves = attrs.get("total_reserve_in_usd").and_then(Value::as_object);

    for (raw_key, price_val) in prices {
        let mint = if prefixed_network {
            raw_key
                .strip_prefix("solana:")
                .unwrap_or(raw_key)
                .to_owned()
        } else {
            raw_key.clone()
        };
        let price = parse_opt_non_negative_f64(Some(price_val));
        let mcap = mcaps.and_then(|m| parse_opt_non_negative_f64(m.get(raw_key)));
        let vol = vols.and_then(|m| parse_opt_non_negative_f64(m.get(raw_key)));
        let chg = changes.and_then(|m| parse_opt_f64(m.get(raw_key)));
        let res = reserves.and_then(|m| parse_opt_non_negative_f64(m.get(raw_key)));

        if let Some(existing) = out.get_mut(&mint) {
            if existing.price_usd.is_none() {
                existing.price_usd = price;
            }
            // When `tokens/multi` explicitly returned `market_cap_usd: null`, keep it `None` so
            // `mcap_fdv_fallback=true` does not erase the `unverified_market_cap` risk flag.
            if existing.source == "coingecko:tokens_multi" {
                if existing.fdv_usd.is_none() {
                    existing.fdv_usd = mcap;
                }
            } else if existing.market_cap_usd.is_none() {
                existing.market_cap_usd = mcap;
            }
            if existing.volume_24h_usd.is_none() {
                existing.volume_24h_usd = vol;
            }
            if existing.price_change_24h_pct.is_none() {
                existing.price_change_24h_pct = chg;
            }
            if existing.total_reserve_usd.is_none() {
                existing.total_reserve_usd = res;
            }
        } else if price.is_some() {
            out.insert(
                mint.clone(),
                TokenMarketData {
                    mint,
                    symbol: None,
                    name: None,
                    decimals: None,
                    price_usd: price,
                    fdv_usd: None,
                    market_cap_usd: mcap,
                    total_reserve_usd: res,
                    volume_24h_usd: vol,
                    price_change_24h_pct: chg,
                    coingecko_coin_id: None,
                    launchpad_graduated: None,
                    gt_score: None,
                    source: if prefixed_network {
                        "coingecko:simple_multi".into()
                    } else {
                        "coingecko:simple_solana".into()
                    },
                    fetched_at: now,
                },
            );
        }
    }
}

fn parse_native_sol_simple_price(
    body: &Value,
    now: i64,
    out: &mut HashMap<String, TokenMarketData>,
) {
    let Some(sol) = body.get("solana") else {
        return;
    };
    let Some(price) = parse_opt_non_negative_f64(sol.get("usd")) else {
        return;
    };
    out.insert(
        WRAPPED_SOL_MINT.to_owned(),
        TokenMarketData {
            mint: WRAPPED_SOL_MINT.to_owned(),
            symbol: Some("SOL".into()),
            name: Some("Solana".into()),
            decimals: Some(9),
            price_usd: Some(price),
            fdv_usd: None,
            market_cap_usd: parse_opt_non_negative_f64(sol.get("usd_market_cap")),
            total_reserve_usd: None,
            volume_24h_usd: parse_opt_non_negative_f64(sol.get("usd_24h_vol")),
            price_change_24h_pct: parse_opt_f64(sol.get("usd_24h_change")),
            coingecko_coin_id: Some("solana".into()),
            launchpad_graduated: None,
            gt_score: None,
            source: "coingecko:simple_price_sol".into(),
            fetched_at: now,
        },
    );
}

#[derive(sqlx::FromRow)]
struct MarketCacheRow {
    mint: String,
    symbol: Option<String>,
    name: Option<String>,
    decimals: Option<i64>,
    price_usd: Option<f64>,
    fdv_usd: Option<f64>,
    market_cap_usd: Option<f64>,
    total_reserve_usd: Option<f64>,
    volume_24h_usd: Option<f64>,
    price_change_24h_pct: Option<f64>,
    coingecko_coin_id: Option<String>,
    launchpad_graduated: Option<i64>,
    gt_score: Option<f64>,
    source: Option<String>,
    fetched_at: i64,
}

async fn load_cached_token(
    journal: &Journal,
    mint: &str,
) -> Result<Option<TokenMarketData>, Error> {
    let row: Option<MarketCacheRow> = sqlx::query_as(
        "SELECT mint, symbol, name, decimals, price_usd, fdv_usd, market_cap_usd,
                total_reserve_usd, volume_24h_usd, price_change_24h_pct, coingecko_coin_id,
                launchpad_graduated, gt_score, source, fetched_at
         FROM token_market_cache
         WHERE mint = ?",
    )
    .bind(mint)
    .fetch_optional(journal.pool())
    .await?;

    Ok(row.map(|r| TokenMarketData {
        mint: r.mint,
        symbol: r.symbol,
        name: r.name,
        decimals: r.decimals.and_then(|d| u8::try_from(d).ok()),
        price_usd: r.price_usd,
        fdv_usd: r.fdv_usd,
        market_cap_usd: r.market_cap_usd,
        total_reserve_usd: r.total_reserve_usd,
        volume_24h_usd: r.volume_24h_usd,
        price_change_24h_pct: r.price_change_24h_pct,
        coingecko_coin_id: r.coingecko_coin_id,
        launchpad_graduated: r.launchpad_graduated.map(|v| v != 0),
        gt_score: r.gt_score,
        source: r.source.unwrap_or_else(|| "sqlite:cache".into()),
        fetched_at: r.fetched_at,
    }))
}

async fn store_cached_token(journal: &Journal, data: &TokenMarketData) -> Result<(), Error> {
    sqlx::query(
        "INSERT OR REPLACE INTO token_market_cache
         (mint, symbol, name, decimals, price_usd, fdv_usd, market_cap_usd, total_reserve_usd,
          volume_24h_usd, price_change_24h_pct, coingecko_coin_id, launchpad_graduated, gt_score,
          source, fetched_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&data.mint)
    .bind(&data.symbol)
    .bind(&data.name)
    .bind(data.decimals.map(i64::from))
    .bind(data.price_usd)
    .bind(data.fdv_usd)
    .bind(data.market_cap_usd)
    .bind(data.total_reserve_usd)
    .bind(data.volume_24h_usd)
    .bind(data.price_change_24h_pct)
    .bind(&data.coingecko_coin_id)
    .bind(data.launchpad_graduated.map(|b| if b { 1_i64 } else { 0_i64 }))
    .bind(data.gt_score)
    .bind(&data.source)
    .bind(data.fetched_at)
    .execute(journal.pool())
    .await?;
    Ok(())
}
