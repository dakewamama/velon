//! In-process program catalog manager and sBPF upgrade watcher.
//! Ports `app/scripts/catalog.ts` into Rust supporting SPL Token, Token-2022, Subscriptions,
//! and Squads V4, polling ProgramData headers every 60s and refreshing features at epoch boundaries.

use crate::{Error, Journal, SDK_REVISION, features::FeatureCache, rpc};
use cataloger::{
    AdapterRef, Catalog, ProgramVersion, Provenance, SchemaSource,
    executable::{AGAVE_REVISION, ExecutableEvidence, RuntimeEvidence},
};
use catalyst_sdk::{Adapter, spl, squads, stake, subscriptions, swig, token2022};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use solana_account_decoder_client_types::UiAccountEncoding;
use solana_clock::Clock;
use solana_commitment_config::CommitmentConfig;
use solana_loader_v3_interface::{get_program_data_address, state::UpgradeableLoaderState};
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_rpc_client_api::config::{RpcAccountInfoConfig, UiDataSliceConfig};
use solana_sdk_ids::sysvar;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};

/// One mainnet epoch (~432,000 slots).
const VALIDITY_SLOTS: u64 = 432_000;

#[derive(Clone, Debug)]
pub struct VerifiedBuild {
    pub version_hash: &'static str,
    pub source_revision: &'static str,
    pub build_toolchain: &'static str,
}

#[derive(Clone, Debug)]
pub struct BuiltinProgramSpec {
    pub program_id: Pubkey,
    pub name: &'static str,
    pub protocol: &'static str,
    pub schema_uri: &'static str,
    pub schema_revision: &'static str,
    pub adapter_file: &'static str,
    pub adapter_version: &'static str,
    pub builds: &'static [VerifiedBuild],
    pub required: bool,
}

const SPL_BUILDS: &[VerifiedBuild] = &[VerifiedBuild {
    version_hash: spl::PROGRAM_VERSION,
    source_revision: "solana-program/token@a94dd19750dc3b2409f73e15bb74754935b2a489",
    build_toolchain: "solana-verify; https://verify.osec.io/status/TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
}];

const TOKEN2022_BUILDS: &[VerifiedBuild] = &[
    VerifiedBuild {
        version_hash: token2022::UPGRADED_PROGRAM_VERSION,
        source_revision: "solana-program/token-2022@8867f751c0f69367ba03af4f85510b5611989491",
        build_toolchain: "solana-verify; https://verify.osec.io/status/TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb",
    },
    VerifiedBuild {
        version_hash: token2022::LIVE_PROGRAM_VERSION,
        source_revision: "solana-program/token-2022@9bc02757",
        build_toolchain: "solana-verify; https://verify.osec.io/status/TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb",
    },
];

const SUBSCRIPTIONS_BUILDS: &[VerifiedBuild] = &[
    VerifiedBuild {
        version_hash: subscriptions::DEVNET_PROGRAM_VERSION,
        source_revision: "solana-foundation/subscriptions@56de552a26a0f0af437c0ce5191b3309741cc596",
        build_toolchain: "solana-verify 0.5.2; Agave 3.1.10; platform-tools v1.52",
    },
    VerifiedBuild {
        version_hash: subscriptions::MAINNET_PROGRAM_VERSION,
        source_revision: "solana-foundation/subscriptions@364a41976c33347d092902443bbec2def9227e75",
        build_toolchain: "solana-verify; https://verify.osec.io/status/De1egAFMkMWZSN5rYXRj9CAdheBamobVNubTsi9avR44",
    },
];

const SQUADS_BUILDS: &[VerifiedBuild] = &[VerifiedBuild {
    version_hash: squads::PROGRAM_VERSION,
    source_revision: "Squads-Protocol/v4@mainnet",
    build_toolchain: "solana-verify; https://verify.osec.io/status/SQDS4ep65T869zMMBKyuUq6aD6EgTu8psMjkvj52pCf",
}];

const STAKE_BUILDS: &[VerifiedBuild] = &[VerifiedBuild {
    version_hash: "sha256:3d2d39c596ce8be2d47816b4ee5db9fc759d80fde54b08c930ad0b6daed64c2c",
    source_revision: "solana-program/stake@mainnet-443232000",
    build_toolchain: "core-bpf immutable mainnet deployment",
}];

const SWIG_BUILDS: &[VerifiedBuild] = &[VerifiedBuild {
    version_hash: "sha256:299d02195b68343e503203685aa204ed7834528a5790b3df4d2d43032e346230",
    source_revision: "anagrambuild/swig-wallet@mainnet-481548632",
    build_toolchain: "solana-program mainnet deployment",
}];

pub fn builtin_programs() -> Vec<BuiltinProgramSpec> {
    vec![
        BuiltinProgramSpec {
            program_id: spl::DelegateAdapter.protocol().program_id,
            name: "SPL Token",
            protocol: "spl-token",
            schema_uri: "https://docs.rs/spl-token-interface/3.0.0",
            schema_revision: "3.0.0",
            adapter_file: "spl.rs",
            adapter_version: "0.1",
            builds: SPL_BUILDS,
            required: true,
        },
        BuiltinProgramSpec {
            program_id: token2022::Token2022Adapter.protocol().program_id,
            name: "Token-2022",
            protocol: "token-2022",
            schema_uri: "https://docs.rs/spl-token-2022-interface/3.1.2",
            schema_revision: "3.1.2",
            adapter_file: "token2022.rs",
            adapter_version: "0.1",
            builds: TOKEN2022_BUILDS,
            required: false,
        },
        BuiltinProgramSpec {
            program_id: subscriptions::DelegationAdapter.protocol().program_id,
            name: "Solana Subscriptions",
            protocol: "subscriptions",
            schema_uri: "https://docs.rs/subscriptions/0.5.0",
            schema_revision: "0.5.0",
            adapter_file: "subscriptions.rs",
            adapter_version: subscriptions::ADAPTER_VERSION,
            builds: SUBSCRIPTIONS_BUILDS,
            required: false,
        },
        BuiltinProgramSpec {
            program_id: squads::PROGRAM_ID,
            name: "Squads V4",
            protocol: "squads-v4",
            schema_uri: "https://github.com/Squads-Protocol/v4",
            schema_revision: "4.0.0",
            adapter_file: "squads.rs",
            adapter_version: "0.1",
            builds: SQUADS_BUILDS,
            required: false,
        },
        BuiltinProgramSpec {
            program_id: stake::PROGRAM_ID,
            name: "Native Stake",
            protocol: "stake",
            schema_uri: "https://github.com/solana-program/stake",
            schema_revision: "2.0.0",
            adapter_file: "stake.rs",
            adapter_version: "0.1",
            builds: STAKE_BUILDS,
            required: false,
        },
        BuiltinProgramSpec {
            program_id: swig::PROGRAM_ID,
            name: "Swig Smart Wallet",
            protocol: "swig",
            schema_uri: "https://github.com/anagrambuild/swig-wallet",
            schema_revision: "2.0.0",
            adapter_file: "swig.rs",
            adapter_version: "0.1",
            builds: SWIG_BUILDS,
            required: false,
        },
    ]
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedProgramState {
    pub program_id: Pubkey,
    pub programdata_address: Pubkey,
    pub deployment_slot: u64,
    pub elf_sha256: String,
    pub upgrade_authority: Option<Pubkey>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramUpgradeEvent {
    pub kind: String,
    pub cluster: String,
    pub program_id: String,
    pub programdata_address: String,
    pub previous_deployment_slot: u64,
    pub current_deployment_slot: u64,
    pub previous_elf_sha256: String,
    pub current_elf_sha256: String,
    pub previous_upgrade_authority: Option<String>,
    pub current_upgrade_authority: Option<String>,
    pub observed_slot: u64,
}

#[derive(Clone)]
pub struct CatalogManager {
    client: Arc<RpcClient>,
    journal: Journal,
    feature_cache: FeatureCache,
    catalog: Arc<RwLock<Catalog>>,
    tracked: Arc<Mutex<BTreeMap<Pubkey, ObservedProgramState>>>,
    extra_programs: Arc<Mutex<Vec<Pubkey>>>,
    last_epoch: Arc<Mutex<Option<u64>>>,
}

impl CatalogManager {
    pub fn new(
        client: Arc<RpcClient>,
        journal: Journal,
        feature_cache: FeatureCache,
        catalog: Arc<RwLock<Catalog>>,
    ) -> Self {
        Self {
            client,
            journal,
            feature_cache,
            catalog,
            tracked: Arc::new(Mutex::new(BTreeMap::new())),
            extra_programs: Arc::new(Mutex::new(Vec::new())),
            last_epoch: Arc::new(Mutex::new(None)),
        }
    }

    pub fn watch_program(&self, program_id: Pubkey) {
        let mut guard = self.extra_programs.lock().expect("extra_programs lock");
        if !guard.contains(&program_id) {
            guard.push(program_id);
        }
    }

    pub fn watched_programs(&self) -> Vec<Pubkey> {
        self.extra_programs
            .lock()
            .expect("extra_programs lock")
            .clone()
    }

    /// Enroll all programs currently persisted in `certified_programs` into the 60s ProgramData poller.
    pub async fn load_certified_programs(&self) -> Result<usize, Error> {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT DISTINCT program_id FROM certified_programs")
                .fetch_all(self.journal.pool())
                .await?;
        let mut count = 0;
        for (raw,) in rows {
            if let Ok(program_id) = raw.parse::<Pubkey>() {
                self.watch_program(program_id);
                count += 1;
            }
        }
        Ok(count)
    }

    pub fn seed_observed(&self, state: ObservedProgramState) {
        let mut guard = self.tracked.lock().expect("tracked lock");
        guard.insert(state.program_id, state);
    }

    /// Capture all verified builtin programs from the cluster and install the fresh `Catalog`.
    pub async fn refresh_catalog(&self) -> Result<Vec<ProgramVersion>, Error> {
        let cluster = self.client.get_genesis_hash().await?.to_string();
        let mut versions = Vec::new();
        for spec in builtin_programs() {
            match self.capture_one(&cluster, &spec).await {
                Ok(Some((version, observed))) => {
                    self.seed_observed(observed);
                    versions.push(version);
                }
                Ok(None) => {}
                Err(err) if spec.required => return Err(err),
                Err(_) => {}
            }
        }
        if !versions.is_empty()
            && let Ok(fresh) = Catalog::new(versions.clone())
            && let Ok(mut guard) = self.catalog.write()
        {
            *guard = fresh;
        }
        Ok(versions)
    }

    async fn capture_one(
        &self,
        cluster: &str,
        spec: &BuiltinProgramSpec,
    ) -> Result<Option<(ProgramVersion, ObservedProgramState)>, Error> {
        let programdata_address = get_program_data_address(&spec.program_id);
        let keys = [spec.program_id, programdata_address, sysvar::clock::id()];
        let resp = self
            .client
            .get_multiple_accounts_with_commitment(&keys, CommitmentConfig::finalized())
            .await?;
        let [Some(_), Some(data), Some(clock_acc)] = resp.value.as_slice() else {
            return Ok(None);
        };
        let clk: Clock = bincode::deserialize(&clock_acc.data)
            .map_err(|_| Error::InvalidObservation("invalid bank clock"))?;
        if clk.slot != resp.context.slot {
            return Err(Error::InvalidObservation("clock/context slot mismatch"));
        }
        let offset = UpgradeableLoaderState::size_of_programdata_metadata();
        if data.data.len() <= offset {
            return Ok(None);
        }
        let UpgradeableLoaderState::ProgramData {
            slot: deployment_slot,
            upgrade_authority_address,
        } = bincode::deserialize(&data.data[..offset])
            .map_err(|_| Error::InvalidObservation("invalid loader programdata"))?
        else {
            return Ok(None);
        };
        let elf = &data.data[offset..];
        let version_hash = format!("sha256:{:x}", Sha256::digest(elf));
        let observed = ObservedProgramState {
            program_id: spec.program_id,
            programdata_address,
            deployment_slot,
            elf_sha256: version_hash.clone(),
            upgrade_authority: upgrade_authority_address,
        };
        let Some(build) = spec.builds.iter().find(|b| b.version_hash == version_hash) else {
            return Ok(None);
        };
        let features = self
            .feature_cache
            .observe_for_epoch(&self.client, &self.journal, cluster, clk.slot, clk.epoch)
            .await?;
        let (svm_features, feature_warnings) = match features.runtime(clk.slot) {
            Ok(f) => (f, Vec::new()),
            Err(Error::InvalidObservation("feature unknown to the pinned runtime")) => {
                features.runtime_lenient(clk.slot)?
            }
            Err(other) => return Err(other),
        };
        let identity = rpc::executable_identity(elf, &svm_features)
            .map_err(|_| Error::Adapter(catalyst_sdk::Error::UnsupportedVersion))?;
        let active_bytes = serde_json::to_vec(&features.active)?;
        let runtime = if feature_warnings.is_empty() {
            Some(RuntimeEvidence {
                revision: AGAVE_REVISION.into(),
                environment_hash: identity.environment_hash.clone(),
                evidence_reference: format!(
                    "features:{cluster}:{}:sha256:{:x}",
                    features.slot,
                    Sha256::digest(&active_bytes)
                ),
            })
        } else {
            // Read-only lenient catalog hydration: omit RuntimeEvidence so strict execution paths
            // (`ProgramVersion::verify_execution`) stay strictly fail-closed until Agave is updated.
            None
        };
        let version = ProgramVersion {
            cluster: cluster.to_owned(),
            program_id: spec.program_id,
            deployment: format!("solana:loader-v3:{programdata_address}:{deployment_slot}"),
            version: version_hash,
            supported_from_slot: deployment_slot + 1,
            supported_until_slot_exclusive: clk.slot + VALIDITY_SLOTS,
            schema: SchemaSource {
                uri: spec.schema_uri.into(),
                revision: spec.schema_revision.into(),
            },
            adapter: AdapterRef {
                protocol: spec.protocol.into(),
                version: spec.adapter_version.into(),
                source: format!(
                    "https://github.com/dakewamama/velon/blob/{SDK_REVISION}/sdk/src/{}",
                    spec.adapter_file
                ),
            },
            provenance: Provenance {
                source: "rpc:in-process".into(),
                revision: format!("sha256:{:x}", Sha256::digest(elf)),
                evidence_reference: format!("rpc:finalized:{cluster}:{}", clk.slot),
            },
            executable: Some(ExecutableEvidence {
                programdata_address,
                observed_slot: clk.slot,
                source_revision: Some(build.source_revision.into()),
                build_toolchain: Some(build.build_toolchain.into()),
                identity,
                runtime,
            }),
        };
        Ok(Some((version, observed)))
    }

    /// Poll ProgramData 45-byte headers for every tracked program and refresh features on epoch flip.
    /// Returns any detected `program.upgraded` or `program.authority_changed` events immediately.
    pub async fn poll_once(&self) -> Result<Vec<ProgramUpgradeEvent>, Error> {
        let _ = self.load_certified_programs().await;
        let cluster = self.client.get_genesis_hash().await?.to_string();
        if let Ok((epoch, _)) = self
            .feature_cache
            .refresh_epoch(&self.client, &self.journal, &cluster)
            .await
        {
            let changed = {
                let mut ep_guard = self.last_epoch.lock().expect("last_epoch lock");
                let changed = ep_guard.is_some_and(|prev| prev != epoch);
                *ep_guard = Some(epoch);
                changed
            };
            if changed {
                let _ = self.refresh_catalog().await;
            }
        }

        let mut programs: Vec<Pubkey> = builtin_programs()
            .into_iter()
            .map(|p| p.program_id)
            .collect();
        {
            let extras = self.extra_programs.lock().expect("extra_programs lock");
            for pk in extras.iter() {
                if !programs.contains(pk) {
                    programs.push(*pk);
                }
            }
        }
        if programs.is_empty() {
            return Ok(Vec::new());
        }

        let offset = UpgradeableLoaderState::size_of_programdata_metadata();
        let pdas: Vec<Pubkey> = programs.iter().map(get_program_data_address).collect();
        let resp = self
            .client
            .get_multiple_ui_accounts_with_config(
                &pdas,
                RpcAccountInfoConfig {
                    encoding: Some(UiAccountEncoding::Base64),
                    data_slice: Some(UiDataSliceConfig {
                        offset: 0,
                        length: offset,
                    }),
                    commitment: Some(CommitmentConfig::finalized()),
                    ..Default::default()
                },
            )
            .await?;
        let observed_slot = resp.context.slot;
        let mut events = Vec::new();

        for ((program_id, pda), maybe_ui) in programs.into_iter().zip(pdas).zip(resp.value) {
            let Some(acc) = maybe_ui.and_then(|v| v.to_account()) else {
                continue;
            };
            if acc.data.len() < offset {
                continue;
            }
            let Ok(UpgradeableLoaderState::ProgramData {
                slot: deployment_slot,
                upgrade_authority_address,
            }) = bincode::deserialize(&acc.data[..offset])
            else {
                continue;
            };

            let prev = self
                .tracked
                .lock()
                .expect("tracked lock")
                .get(&program_id)
                .cloned();

            let needs_full_elf = prev
                .as_ref()
                .is_none_or(|p| p.deployment_slot != deployment_slot);

            let elf_sha256 = if needs_full_elf {
                match self
                    .client
                    .get_account_with_commitment(&pda, CommitmentConfig::finalized())
                    .await?
                    .value
                {
                    Some(full) if full.data.len() > offset => {
                        format!("sha256:{:x}", Sha256::digest(&full.data[offset..]))
                    }
                    _ => continue,
                }
            } else {
                prev.as_ref().unwrap().elf_sha256.clone()
            };

            let current = ObservedProgramState {
                program_id,
                programdata_address: pda,
                deployment_slot,
                elf_sha256: elf_sha256.clone(),
                upgrade_authority: upgrade_authority_address,
            };

            if let Some(previous) = prev {
                let upgraded = previous.deployment_slot != current.deployment_slot
                    || previous.elf_sha256 != current.elf_sha256;
                let authority_changed = previous.upgrade_authority != current.upgrade_authority;
                if upgraded {
                    events.push(ProgramUpgradeEvent {
                        kind: "program.upgraded".into(),
                        cluster: cluster.clone(),
                        program_id: program_id.to_string(),
                        programdata_address: pda.to_string(),
                        previous_deployment_slot: previous.deployment_slot,
                        current_deployment_slot: current.deployment_slot,
                        previous_elf_sha256: previous.elf_sha256.clone(),
                        current_elf_sha256: current.elf_sha256.clone(),
                        previous_upgrade_authority: previous
                            .upgrade_authority
                            .map(|k| k.to_string()),
                        current_upgrade_authority: current
                            .upgrade_authority
                            .map(|k| k.to_string()),
                        observed_slot,
                    });
                }
                if authority_changed {
                    events.push(ProgramUpgradeEvent {
                        kind: "program.authority_changed".into(),
                        cluster: cluster.clone(),
                        program_id: program_id.to_string(),
                        programdata_address: pda.to_string(),
                        previous_deployment_slot: previous.deployment_slot,
                        current_deployment_slot: current.deployment_slot,
                        previous_elf_sha256: previous.elf_sha256.clone(),
                        current_elf_sha256: current.elf_sha256.clone(),
                        previous_upgrade_authority: previous
                            .upgrade_authority
                            .map(|k| k.to_string()),
                        current_upgrade_authority: current
                            .upgrade_authority
                            .map(|k| k.to_string()),
                        observed_slot,
                    });
                }
            }

            self.tracked
                .lock()
                .expect("tracked lock")
                .insert(program_id, current);
        }

        if !events.is_empty() {
            let _ = self.refresh_catalog().await;
        }

        Ok(events)
    }

    pub fn spawn_poller<F, Fut>(self, interval: Duration, on_event: F) -> tokio::task::JoinHandle<()>
    where
        F: Fn(ProgramUpgradeEvent) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                if let Ok(events) = self.poll_once().await {
                    for event in events {
                        on_event(event).await;
                    }
                }
            }
        })
    }
}
