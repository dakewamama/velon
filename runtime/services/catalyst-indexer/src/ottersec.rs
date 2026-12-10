//! Cached OtterSec verifiable-build lookup (`https://verify.osec.io/status/{program_id}`).
//!
//! Local `certified_programs` entries always take precedence over OtterSec. When no local entry
//! exists for a program, `OtterSecClient` checks OtterSec's verifiable-build registry and compares
//! the returned `executable_hash` and `on_chain_hash` against the live trailing-zero-trimmed
//! `unpadded_elf_hash` that Velon read directly from finalized `ProgramData`.

use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

pub const DEFAULT_OTTERSEC_BASE_URL: &str = "https://verify.osec.io";
pub const MAINNET_GENESIS_HASH: &str = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";
pub const DEFAULT_OTTERSEC_CACHE_TTL_S: u64 = 300;
pub const DEFAULT_OTTERSEC_TIMEOUT_S: u64 = 5;

#[derive(Clone, Debug)]
pub struct OtterSecConfig {
    pub base_url: Option<String>,
    pub cache_ttl_s: u64,
    pub timeout_s: u64,
    pub mainnet_only: bool,
}

impl OtterSecConfig {
    pub fn disabled() -> Self {
        Self {
            base_url: None,
            cache_ttl_s: DEFAULT_OTTERSEC_CACHE_TTL_S,
            timeout_s: DEFAULT_OTTERSEC_TIMEOUT_S,
            mainnet_only: true,
        }
    }

    pub fn from_env() -> Self {
        let disabled = std::env::var("OTTERSEC_VERIFY_ENABLED")
            .ok()
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no"))
            .unwrap_or(false);
        if disabled {
            return Self::disabled();
        }
        let cache_ttl_s = std::env::var("OTTERSEC_CACHE_TTL_S")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_OTTERSEC_CACHE_TTL_S);
        let timeout_s = std::env::var("OTTERSEC_TIMEOUT_S")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_OTTERSEC_TIMEOUT_S);
        match std::env::var("OTTERSEC_VERIFY_BASE_URL") {
            Ok(raw) => {
                let trimmed = raw.trim().trim_end_matches('/');
                if trimmed.is_empty() {
                    Self::disabled()
                } else {
                    Self {
                        base_url: Some(trimmed.to_owned()),
                        cache_ttl_s,
                        timeout_s,
                        mainnet_only: false,
                    }
                }
            }
            Err(_) => Self {
                base_url: Some(DEFAULT_OTTERSEC_BASE_URL.to_owned()),
                cache_ttl_s,
                timeout_s,
                mainnet_only: true,
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtterSecStatus {
    pub is_verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_chain_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lib_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_frozen: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_closed: Option<bool>,
    pub status_url: String,
    pub matches_observed_elf: bool,
}

#[derive(Clone, Debug, Deserialize)]
struct RawOtterSecResponse {
    #[serde(default)]
    is_verified: bool,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    on_chain_hash: Option<String>,
    #[serde(default)]
    executable_hash: Option<String>,
    #[serde(default)]
    repo_url: Option<String>,
    #[serde(default)]
    commit: Option<String>,
    #[serde(default)]
    last_verified_at: Option<String>,
    #[serde(default)]
    lib_name: Option<String>,
    #[serde(default)]
    is_frozen: Option<bool>,
    #[serde(default)]
    is_closed: Option<bool>,
}

#[derive(Clone)]
struct CachedLookup {
    raw: Option<RawOtterSecResponse>,
    cached_at: Instant,
}

#[derive(Clone)]
pub struct OtterSecClient {
    config: OtterSecConfig,
    http: reqwest::Client,
    cache: Arc<RwLock<HashMap<String, CachedLookup>>>,
}

impl OtterSecClient {
    pub fn disabled() -> Self {
        Self::new(OtterSecConfig::disabled())
    }

    pub fn from_env() -> Self {
        Self::new(OtterSecConfig::from_env())
    }

    pub fn new(config: OtterSecConfig) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_s))
            .user_agent("velon-authorization-api/0.3")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            config,
            http,
            cache: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.config.base_url.is_some()
    }

    /// Look up verifiable-build status for `program_id` and compare against the live
    /// `observed_unpadded_elf_hash`. Always fails safe (returns `None`) on timeout, network
    /// failure, non-200 status, or disabled configuration.
    pub async fn lookup(
        &self,
        cluster: &str,
        program_id: &str,
        observed_unpadded_elf_hash: &str,
    ) -> Option<OtterSecStatus> {
        let base_url = self.config.base_url.as_deref()?;
        if self.config.mainnet_only && cluster != MAINNET_GENESIS_HASH {
            return None;
        }
        let status_url = format!("{base_url}/status/{program_id}");
        let ttl = Duration::from_secs(self.config.cache_ttl_s);

        if let Ok(guard) = self.cache.read()
            && let Some(cached) = guard.get(program_id)
            && cached.cached_at.elapsed() < ttl
        {
            return cached
                .raw
                .as_ref()
                .map(|raw| build_status(raw, status_url, observed_unpadded_elf_hash));
        }

        let resp = self
            .http
            .get(&status_url)
            .header("Accept", "application/json")
            .send()
            .await
            .ok()?;

        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            if let Ok(mut guard) = self.cache.write() {
                guard.insert(
                    program_id.to_owned(),
                    CachedLookup {
                        raw: None,
                        cached_at: Instant::now(),
                    },
                );
            }
            return None;
        }
        if !resp.status().is_success() {
            return None;
        }
        let raw = resp.json::<RawOtterSecResponse>().await.ok()?;
        let status = build_status(&raw, status_url, observed_unpadded_elf_hash);
        if let Ok(mut guard) = self.cache.write() {
            guard.insert(
                program_id.to_owned(),
                CachedLookup {
                    raw: Some(raw),
                    cached_at: Instant::now(),
                },
            );
        }
        Some(status)
    }
}

fn non_empty(value: Option<&String>) -> Option<String> {
    let trimmed = value?.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn normalize_sha256_hex(raw: &str) -> Option<String> {
    let stripped = raw
        .trim()
        .strip_prefix("sha256:")
        .unwrap_or_else(|| raw.trim());
    if stripped.len() == 64 && stripped.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(stripped.to_ascii_lowercase())
    } else {
        None
    }
}

fn hashes_match(expected: &str, observed_unpadded_elf_hash: &str) -> bool {
    match (
        normalize_sha256_hex(expected),
        normalize_sha256_hex(observed_unpadded_elf_hash),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn build_status(
    raw: &RawOtterSecResponse,
    status_url: String,
    observed_unpadded_elf_hash: &str,
) -> OtterSecStatus {
    let executable_hash = non_empty(raw.executable_hash.as_ref());
    let on_chain_hash = non_empty(raw.on_chain_hash.as_ref());
    let exec_matches = executable_hash
        .as_deref()
        .is_some_and(|h| hashes_match(h, observed_unpadded_elf_hash));
    let on_chain_matches = on_chain_hash
        .as_deref()
        .is_none_or(|h| hashes_match(h, observed_unpadded_elf_hash));
    let matches_observed_elf = raw.is_verified && exec_matches && on_chain_matches;

    OtterSecStatus {
        is_verified: raw.is_verified,
        message: non_empty(raw.message.as_ref()),
        on_chain_hash,
        executable_hash,
        repo_url: non_empty(raw.repo_url.as_ref()),
        commit: non_empty(raw.commit.as_ref()),
        last_verified_at: non_empty(raw.last_verified_at.as_ref()),
        lib_name: non_empty(raw.lib_name.as_ref()),
        is_frozen: raw.is_frozen,
        is_closed: raw.is_closed,
        status_url,
        matches_observed_elf,
    }
}
