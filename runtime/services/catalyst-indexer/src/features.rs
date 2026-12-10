use crate::{Error, Journal};
use agave_feature_set::{FEATURE_NAMES, FeatureSet};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use solana_account_decoder_client_types::UiAccountEncoding;
use solana_commitment_config::CommitmentConfig;
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_rpc_client_api::{
    config::{RpcAccountInfoConfig, RpcProgramAccountsConfig},
    request::RpcRequest,
    response::{Response, RpcKeyedAccount},
};
use solana_svm_feature_set::SVMFeatureSet;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, LazyLock, RwLock},
};

/// Active on devnet or mainnet, absent from agave-feature-set 4.3.2, 4.4.0-beta.1 and 4.5.0-alpha.2.
/// Their behaviour is unconditional in the pinned runtime; anything else unknown fails closed.
static RETIRED: LazyLock<BTreeSet<Pubkey>> = LazyLock::new(|| {
    include_str!("retired_features.txt")
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.parse().expect("retired feature id"))
        .collect()
});

/// Every feature account the cluster reported active at or before the observed slot.
/// Activations are append-only, so a later bank reproduces the observed bank's set.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Features {
    pub slot: u64,
    pub active: Vec<(Pubkey, u64)>,
}

/// loaderv3_programdata_size_floor, active on mainnet from epoch 1079 and unknown to 4.3.2. It only
/// changes the loader's account data budget, which isn't executed here; removals still match the provider.
const BEYOND_EXECUTION: [Pubkey; 1] = [solana_pubkey::pubkey!(
    "8whkDenELnfwYLirBc4Wb4H2Z1z5K7tiykpdxJS7cWg1"
)];

impl Features {
    pub fn runtime(&self, observed: u64) -> Result<SVMFeatureSet, Error> {
        // Observation records the observed slot itself; anything else was not produced here.
        if self.slot != observed || self.active.iter().any(|(_, at)| *at > observed) {
            return Err(Error::InvalidObservation(
                "feature evidence outside observed bank",
            ));
        }
        let mut set = FeatureSet::default();
        for (id, slot) in &self.active {
            if FEATURE_NAMES.contains_key(id) {
                set.activate(id, *slot);
            } else if !RETIRED.contains(id) && !BEYOND_EXECUTION.contains(id) {
                return Err(Error::InvalidObservation(
                    "feature unknown to the pinned runtime",
                ));
            }
        }
        Ok(set.runtime_features())
    }

    /// Read-only inspection mode: activates every feature known to the pinned Agave runtime and
    /// surfaces unknown newly activated features as explicit warnings instead of halting reads.
    /// Execution paths (`simulate_action`, `revalidate_action`, `verify_action`) never call this.
    pub fn runtime_lenient(&self, observed: u64) -> Result<(SVMFeatureSet, Vec<String>), Error> {
        if self.slot != observed || self.active.iter().any(|(_, at)| *at > observed) {
            return Err(Error::InvalidObservation(
                "feature evidence outside observed bank",
            ));
        }
        let mut set = FeatureSet::default();
        let mut warnings = Vec::new();
        for (id, slot) in &self.active {
            if FEATURE_NAMES.contains_key(id) {
                set.activate(id, *slot);
            } else if !RETIRED.contains(id) && !BEYOND_EXECUTION.contains(id) {
                warnings.push(format!(
                    "Active Solana feature {id} (activated at slot {slot}) is unknown to pinned Agave {}; read-only inspection degraded while execution remains fail-closed.",
                    cataloger::executable::AGAVE_REVISION
                ));
            }
        }
        Ok((set.runtime_features(), warnings))
    }
}

/// Epoch-scoped feature cache backed by SQLite `epoch_features` and an in-memory map.
/// Solana only activates features at epoch boundaries, so one `getProgramAccounts` scan per epoch
/// reproduces every bank in that epoch without repeating full Feature-program scans per request.
#[derive(Clone, Default)]
pub struct FeatureCache {
    entries: Arc<RwLock<BTreeMap<(String, u64), Vec<(Pubkey, u64)>>>>,
}

impl FeatureCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cached_epochs(&self) -> usize {
        self.entries.read().map(|map| map.len()).unwrap_or(0)
    }

    /// Resolve the current epoch via `getEpochInfo` and return cached features for `slot`.
    pub async fn observe(
        &self,
        client: &RpcClient,
        journal: &Journal,
        cluster: &str,
        slot: u64,
    ) -> Result<Features, Error> {
        let info = client
            .get_epoch_info_with_commitment(CommitmentConfig::finalized())
            .await?;
        let epoch_start = info.absolute_slot.saturating_sub(info.slot_index);
        if slot < epoch_start {
            // Historical slot from an older epoch; do not associate it with the current epoch.
            return observe(client, slot).await;
        }
        self.observe_for_epoch(client, journal, cluster, slot, info.epoch)
            .await
    }

    /// Resolve active features for a known `(cluster, epoch)` at `slot`, checking memory,
    /// SQLite `epoch_features`, and finally RPC `getProgramAccounts` on a cache miss.
    pub async fn observe_for_epoch(
        &self,
        client: &RpcClient,
        journal: &Journal,
        cluster: &str,
        slot: u64,
        epoch: u64,
    ) -> Result<Features, Error> {
        let key = (cluster.to_owned(), epoch);
        if let Ok(guard) = self.entries.read()
            && let Some(active) = guard.get(&key)
            && active.iter().all(|(_, at)| *at <= slot)
        {
            return Ok(Features {
                slot,
                active: active.clone(),
            });
        }
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT active_json, sha256 FROM epoch_features WHERE cluster = ? AND epoch = ?",
        )
        .bind(cluster)
        .bind(i64::try_from(epoch).unwrap_or(i64::MAX))
        .fetch_optional(journal.pool())
        .await?;
        if let Some((active_json, checksum)) = row {
            if format!("{:x}", Sha256::digest(active_json.as_bytes())) != checksum {
                return Err(Error::ReplayMismatch);
            }
            let active: Vec<(Pubkey, u64)> = serde_json::from_str(&active_json)?;
            if active.iter().all(|(_, at)| *at <= slot) {
                if let Ok(mut guard) = self.entries.write() {
                    guard.insert(key, active.clone());
                }
                return Ok(Features { slot, active });
            }
        }
        let observed = observe(client, slot).await?;
        let active_json = serde_json::to_string(&observed.active)?;
        let checksum = format!("{:x}", Sha256::digest(active_json.as_bytes()));
        sqlx::query(
            "INSERT INTO epoch_features (cluster, epoch, observed_slot, active_json, sha256)
             VALUES (?, ?, ?, ?, ?) ON CONFLICT(cluster, epoch) DO NOTHING",
        )
        .bind(cluster)
        .bind(i64::try_from(epoch).unwrap_or(i64::MAX))
        .bind(i64::try_from(slot).unwrap_or(i64::MAX))
        .bind(&active_json)
        .bind(&checksum)
        .execute(journal.pool())
        .await?;
        if let Ok(mut guard) = self.entries.write() {
            guard.insert(key, observed.active.clone());
        }
        Ok(observed)
    }

    /// Refresh the current finalized epoch via `getEpochInfo` and ensure its feature set is cached.
    pub async fn refresh_epoch(
        &self,
        client: &RpcClient,
        journal: &Journal,
        cluster: &str,
    ) -> Result<(u64, Features), Error> {
        let info = client
            .get_epoch_info_with_commitment(CommitmentConfig::finalized())
            .await?;
        let features = self
            .observe_for_epoch(client, journal, cluster, info.absolute_slot, info.epoch)
            .await?;
        Ok((info.epoch, features))
    }
}

pub async fn observe(client: &RpcClient, slot: u64) -> Result<Features, Error> {
    let response: Response<Vec<RpcKeyedAccount>> = client
        .send(
            RpcRequest::GetProgramAccounts,
            serde_json::json!([
                solana_sdk_ids::feature::id().to_string(),
                RpcProgramAccountsConfig {
                    account_config: RpcAccountInfoConfig {
                        encoding: Some(UiAccountEncoding::Base64),
                        commitment: Some(client.commitment()),
                        min_context_slot: Some(slot),
                        ..Default::default()
                    },
                    with_context: Some(true),
                    ..Default::default()
                }
            ]),
        )
        .await?;
    if response.context.slot < slot {
        return Err(Error::InvalidObservation(
            "feature bank precedes observation",
        ));
    }
    let mut active = Vec::new();
    for keyed in response.value {
        let id: Pubkey = keyed
            .pubkey
            .parse()
            .map_err(|_| Error::InvalidObservation("invalid feature address"))?;
        let account = keyed
            .account
            .to_account()
            .ok_or(Error::InvalidObservation("undecodable feature account"))?;
        if account.owner != solana_sdk_ids::feature::id() || account.lamports == 0 {
            return Err(Error::InvalidObservation("invalid feature account"));
        }
        // Feature { activated_at: Option<u64> } is the account's leading bincode value.
        let activated: Option<u64> = bincode::deserialize(&account.data)
            .map_err(|_| Error::InvalidObservation("invalid feature data"))?;
        if let Some(at) = activated.filter(|at| *at <= slot) {
            active.push((id, at));
        }
    }
    active.sort();
    // The set is the observed bank's, whichever later bank answered; recording the observed
    // slot keeps two observations of one bank identical.
    Ok(Features { slot, active })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_reviewed_loader_feature_is_accepted_beyond_the_pinned_set() {
        let features = |id: Pubkey| Features {
            slot: 10,
            active: vec![(id, 5)],
        };
        assert!(features(BEYOND_EXECUTION[0]).runtime(10).is_ok());
        assert!(matches!(
            features(Pubkey::new_unique()).runtime(10),
            Err(Error::InvalidObservation(
                "feature unknown to the pinned runtime"
            ))
        ));
    }
}
