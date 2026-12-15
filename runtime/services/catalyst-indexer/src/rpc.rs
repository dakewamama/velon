use crate::{Coverage, Error, Journal, Observation, Origin, Record, Snapshot, Target};
use arm::{AuthorityKind, AuthorizationChange};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use cataloger::{Catalog, ProgramVersion};
use catalyst_sdk::{
    self as sdk, ActionKind, Adapter, Error as AdapterError, spl, squads, stake, subscriptions,
    swig, token2022,
};
use mollusk_svm::{Mollusk, program::ProgramCache};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use solana_account::Account;
use solana_account_decoder_client_types::UiAccountEncoding;
use solana_clock::Clock;
use solana_commitment_config::CommitmentConfig;
use solana_compute_budget::compute_budget::ComputeBudget;
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_loader_v3_interface::{get_program_data_address, state::UpgradeableLoaderState};
use solana_program_runtime::execution_budget::SVMTransactionExecutionBudget;
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_rpc_client_api::{
    config::{
        RpcAccountInfoConfig, RpcSimulateTransactionAccountsConfig, RpcSimulateTransactionConfig,
        RpcTransactionConfig,
    },
    request::RpcRequest,
    response::{Response, RpcSimulateTransactionResult},
};
use solana_sdk_ids::{bpf_loader_upgradeable, system_program, sysvar};
use solana_svm_feature_set::SVMFeatureSet;
use solana_transaction::Transaction;
use solana_transaction_status_client_types::{
    EncodedConfirmedTransactionWithStatusMeta, EncodedTransaction, TransactionBinaryEncoding,
    UiTransactionEncoding,
};
use spl_token_2022_interface::{
    extension::{StateWithExtensions, StateWithExtensionsMut},
    state::Account as TokenAccount,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, LazyLock, RwLock},
};

/// In-memory cache of verified sBPF executable identities keyed by `(raw_elf_hash, environment_hash)`.
/// Every call still hashes the observed ELF bytes fresh, so a 1-bit ELF or feature change always misses.
#[derive(Clone, Default)]
pub struct ExecutableCache {
    entries: Arc<RwLock<BTreeMap<(String, String), cataloger::executable::ExecutableIdentity>>>,
}

impl ExecutableCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.read().map(|map| map.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.entries.write() {
            guard.clear();
        }
    }

    pub fn inspect(
        &self,
        elf: &[u8],
        features: &SVMFeatureSet,
    ) -> Result<cataloger::executable::ExecutableIdentity, Box<dyn std::error::Error>> {
        let loader = solana_syscalls::create_program_runtime_environment(
            features,
            &SVMTransactionExecutionBudget::new_with_defaults(features.raise_cpi_nesting_limit_to_8),
            false,
            false,
        )?;
        let env_hash = cataloger::executable::environment_hash(&loader);
        let raw_elf_hash = format!("sha256:{:x}", Sha256::digest(elf));
        let key = (raw_elf_hash, env_hash);
        if let Ok(guard) = self.entries.read()
            && let Some(cached) = guard.get(&key)
        {
            return Ok(cached.clone());
        }
        let identity = cataloger::executable::inspect(elf, Arc::clone(&loader))?;
        if let Ok(mut guard) = self.entries.write() {
            guard.insert(key, identity.clone());
        }
        Ok(identity)
    }
}

static GLOBAL_EXECUTABLE_CACHE: LazyLock<ExecutableCache> = LazyLock::new(ExecutableCache::new);

/// Interpret an ELF in the loader environment that a cluster's activated features define.
pub fn executable_identity(
    elf: &[u8],
    features: &SVMFeatureSet,
) -> Result<cataloger::executable::ExecutableIdentity, Box<dyn std::error::Error>> {
    GLOBAL_EXECUTABLE_CACHE.inspect(elf, features)
}

#[derive(Serialize)]
pub struct Capture {
    pub cluster: String,
    pub observed_slot: u64,
    pub programdata_address: Pubkey,
    pub deployment_slot: u64,
    pub upgrade_authority: Option<Pubkey>,
    pub immutable: bool,
    pub version: String,
    pub unpadded_elf_hash: String,
    pub features: crate::features::Features,
    pub identity: cataloger::executable::ExecutableIdentity,
    pub runtime: cataloger::executable::RuntimeEvidence,
    pub runtime_warnings: Vec<String>,
}

/// Fingerprint a loader-v3 program's finalized code under the cluster's activated features.
pub async fn capture(client: &RpcClient, program: Pubkey) -> Result<Capture, Error> {
    let programdata_address = get_program_data_address(&program);
    let keys = [program, programdata_address, sysvar::clock::id()];
    let response = client
        .get_multiple_accounts_with_commitment(&keys, CommitmentConfig::finalized())
        .await?;
    let [Some(program_account), Some(data), Some(clock_account)] = response.value.as_slice() else {
        return Err(Error::NotFound);
    };
    if program_account.owner != bpf_loader_upgradeable::id() || !program_account.executable {
        return Err(Error::InvalidObservation(
            "program is not owned by BPF Loader v3",
        ));
    }
    let clock = clock(
        &[(sysvar::clock::id(), clock_account.clone())],
        response.context.slot,
    )
    .map_err(|_| Error::InvalidObservation("invalid bank clock"))?;
    let offset = UpgradeableLoaderState::size_of_programdata_metadata();
    let Ok(UpgradeableLoaderState::ProgramData {
        slot,
        upgrade_authority_address,
    }) = bincode::deserialize(data.data.get(..offset).unwrap_or_default())
    else {
        return Err(AdapterError::InvalidState("loader programdata state".into()).into());
    };
    let features = crate::features::observe(client, clock.slot).await?;
    let (svm_features, runtime_warnings) = match features.runtime(clock.slot) {
        Ok(f) => (f, Vec::new()),
        Err(Error::InvalidObservation("feature unknown to the pinned runtime")) => {
            features.runtime_lenient(clock.slot)?
        }
        Err(other) => return Err(other),
    };
    let elf = data
        .data
        .get(offset..)
        .ok_or_else(|| AdapterError::InvalidState("truncated loader programdata".into()))?;
    let identity =
        executable_identity(elf, &svm_features).map_err(|_| AdapterError::UnsupportedVersion)?;
    let cluster = client.get_genesis_hash().await?.to_string();
    let runtime = cataloger::executable::RuntimeEvidence {
        revision: cataloger::executable::AGAVE_REVISION.into(),
        environment_hash: identity.environment_hash.clone(),
        evidence_reference: format!(
            "features:{cluster}:{}:sha256:{:x}",
            features.slot,
            Sha256::digest(serde_json::to_vec(&features.active)?)
        ),
    };
    Ok(Capture {
        cluster,
        observed_slot: clock.slot,
        programdata_address,
        deployment_slot: slot,
        upgrade_authority: upgrade_authority_address,
        immutable: upgrade_authority_address.is_none(),
        version: format!("sha256:{:x}", Sha256::digest(elf)),
        unpadded_elf_hash: cataloger::executable::unpadded_elf_hash(elf),
        features,
        identity,
        runtime,
        runtime_warnings,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scope {
    pub cluster: String,
    pub accounts: Vec<Pubkey>,
    pub targets: Vec<Target>,
    pub min_context_slot: Option<u64>,
}

impl Scope {
    pub fn accounts(&self) -> Result<Vec<Pubkey>, Error> {
        self.keys(|_| true)
    }

    /// The accounts to read when only catalogued programs can be verified. A program with no
    /// catalogued build is reported unsupported whatever its bytes are, so its programdata,
    /// 1.4 MB for Token-2022, is not downloaded and stored with every observation.
    pub fn accounts_known(&self, catalog: &Catalog) -> Result<Vec<Pubkey>, Error> {
        self.keys(|program| catalog.knows(&self.cluster, program))
    }

    fn keys(&self, verifiable: impl Fn(&Pubkey) -> bool) -> Result<Vec<Pubkey>, Error> {
        if self.cluster.is_empty() || self.targets.is_empty() {
            return Err(Error::InvalidObservation("empty scope"));
        }
        let mut targets = BTreeSet::new();
        let mut keys: BTreeSet<_> = self.accounts.iter().copied().collect();
        keys.insert(sysvar::clock::id());
        keys.insert(spl::DelegateAdapter.protocol().program_id);
        for target in &self.targets {
            if !targets.insert(target.key()) {
                return Err(Error::InvalidObservation("duplicate target"));
            }
            match target {
                Target::SplDelegate { source } | Target::SplClose { source } => {
                    keys.insert(*source);
                }
                Target::SplMint { mint } => {
                    keys.insert(*mint);
                }
                Target::Token2022Delegate { source, mint } => {
                    keys.extend([*source, *mint]);
                    keys.insert(token2022::Token2022Adapter.protocol().program_id);
                }
                Target::Subscription {
                    delegation,
                    authority,
                    source,
                    mint,
                    plan,
                } => {
                    keys.extend([*delegation, *authority, *source, *mint]);
                    keys.extend(*plan);
                    keys.insert(subscriptions::DelegationAdapter.protocol().program_id);
                    // Cancel names the program's event authority, so it is read with the plan.
                    if plan.is_some() {
                        keys.insert(EVENT_AUTHORITY);
                    }
                }
                Target::SquadsSpendingLimit {
                    spending_limit,
                    multisig,
                } => {
                    keys.extend([*spending_limit, *multisig]);
                    keys.insert(squads::SpendingLimitAdapter.protocol().program_id);
                }
                Target::StakeAccount { stake } => {
                    keys.insert(*stake);
                    keys.insert(stake::PROGRAM_ID);
                }
                Target::SwigWallet { swig } => {
                    keys.insert(*swig);
                    keys.insert(swig::PROGRAM_ID);
                }
            }
        }
        for program in [
            spl::DelegateAdapter.protocol().program_id,
            token2022::Token2022Adapter.protocol().program_id,
            subscriptions::DelegationAdapter.protocol().program_id,
            squads::SpendingLimitAdapter.protocol().program_id,
            stake::PROGRAM_ID,
            swig::PROGRAM_ID,
        ] {
            if keys.contains(&program) && verifiable(&program) {
                keys.insert(get_program_data_address(&program));
            }
        }
        // Splitting the RPC limit into chunks would combine different banks.
        if keys.len() > 100 {
            return Err(Error::InvalidObservation("scope exceeds one RPC batch"));
        }
        Ok(keys.into_iter().collect())
    }
}

fn clock(accounts: &[(Pubkey, Account)], slot: u64) -> Result<Clock, AdapterError> {
    let account = accounts
        .iter()
        .find(|(key, _)| *key == sysvar::clock::id())
        .map(|(_, account)| account)
        .ok_or(AdapterError::InsufficientEvidence)?;
    if account.lamports == 0
        || account.owner != sysvar::id()
        || account.executable
        || account.data.len() != solana_clock::SIZE
    {
        return Err(AdapterError::InvalidState("clock account".into()));
    }
    let clock: Clock = bincode::deserialize(&account.data)
        .map_err(|_| AdapterError::InvalidState("clock data".into()))?;
    if clock.slot != slot {
        return Err(AdapterError::InvalidState(
            "clock/context slot mismatch".into(),
        ));
    }
    Ok(clock)
}

pub async fn observe(client: &RpcClient, scope: Scope) -> Result<Snapshot, Error> {
    let keys = scope.accounts()?;
    observe_keys(client, scope, keys, None).await
}

/// Observes a scope reading program bytes only for programs the catalog can verify.
pub async fn observe_catalogued(
    client: &RpcClient,
    scope: Scope,
    catalog: &Catalog,
) -> Result<Snapshot, Error> {
    let keys = scope.accounts_known(catalog)?;
    observe_keys(client, scope, keys, None).await
}

/// Observes a catalogued scope while reusing epoch-cached Solana features via `FeatureCache`.
pub async fn observe_catalogued_cached(
    client: &RpcClient,
    journal: &Journal,
    feature_cache: &crate::features::FeatureCache,
    scope: Scope,
    catalog: &Catalog,
) -> Result<Snapshot, Error> {
    let keys = scope.accounts_known(catalog)?;
    observe_keys(client, scope, keys, Some((journal, feature_cache))).await
}

async fn observe_keys(
    client: &RpcClient,
    scope: Scope,
    keys: Vec<Pubkey>,
    cache: Option<(&Journal, &crate::features::FeatureCache)>,
) -> Result<Snapshot, Error> {
    if !client.commitment().is_finalized() {
        return Err(Error::InvalidObservation("finalized commitment required"));
    }
    if client.get_genesis_hash().await?.to_string() != scope.cluster {
        return Err(Error::InvalidObservation("cluster genesis mismatch"));
    }
    let response = client
        .get_multiple_ui_accounts_with_config(
            &keys,
            RpcAccountInfoConfig {
                encoding: Some(UiAccountEncoding::Base64),
                commitment: Some(client.commitment()),
                min_context_slot: scope.min_context_slot,
                ..Default::default()
            },
        )
        .await?;
    if response.value.len() != keys.len()
        || scope
            .min_context_slot
            .is_some_and(|minimum| response.context.slot < minimum)
    {
        return Err(Error::InvalidObservation("invalid finalized response"));
    }
    let accounts = keys
        .into_iter()
        .zip(response.value)
        .map(|(key, value)| {
            let account = match value {
                None => Account::default(),
                Some(value) => {
                    let account = value
                        .to_account()
                        .ok_or(Error::InvalidObservation("undecodable RPC account"))?;
                    if value
                        .space
                        .is_some_and(|space| space != account.data.len() as u64)
                    {
                        return Err(Error::InvalidObservation("truncated RPC account"));
                    }
                    account
                }
            };
            Ok((key, account))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let clock = clock(&accounts, response.context.slot)
        .map_err(|_| Error::InvalidObservation("invalid bank clock"))?;
    let features = match cache {
        Some((journal, feature_cache)) => {
            feature_cache
                .observe_for_epoch(client, journal, &scope.cluster, clock.slot, clock.epoch)
                .await?
        }
        None => crate::features::observe(client, clock.slot).await?,
    };
    Ok(Snapshot {
        observation: Observation {
            cluster: scope.cluster,
            bank: format!("rpc:finalized:{}", clock.slot),
            slot: clock.slot,
            unix_timestamp: clock.unix_timestamp,
            origin: Origin::Finalized,
        },
        accounts,
        targets: scope.targets,
        features: Some(features),
    })
}

// The fixed budget prevents wallet-added fees from changing the reviewed message. Each action's
// price is set so its priority fee is the same 10,000 lamports.
const REVOKE_UNIT_LIMIT: u32 = 10_000;
// Measured at 1,943 units with its event on the pinned build; the same budget as a revoke.
const CANCEL_UNIT_LIMIT: u32 = 10_000;
const PRIORITY_FEE_MICRO_LAMPORTS: u64 = 10_000 * 1_000_000;

/// The reviewed action a request simulates or verifies. Only a subscription can be cancelled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Revoke,
    Cancel,
}

impl Kind {
    fn is_revoke(&self) -> bool {
        *self == Self::Revoke
    }

    fn action(self) -> ActionKind {
        match self {
            Self::Revoke => ActionKind::Revoke,
            Self::Cancel => ActionKind::Cancel,
        }
    }

    fn unit_limit(self) -> u32 {
        match self {
            Self::Revoke => REVOKE_UNIT_LIMIT,
            Self::Cancel => CANCEL_UNIT_LIMIT,
        }
    }
}

fn action_transaction(kind: Kind, action: &sdk::Action, payer: Pubkey) -> Transaction {
    let mut instructions = vec![
        ComputeBudgetInstruction::set_compute_unit_limit(kind.unit_limit()),
        ComputeBudgetInstruction::set_compute_unit_price(
            PRIORITY_FEE_MICRO_LAMPORTS / u64::from(kind.unit_limit()),
        ),
    ];
    instructions.extend_from_slice(&action.instructions);
    Transaction::new_with_payer(&instructions, Some(&payer))
}

#[derive(Serialize)]
pub struct SimulatedRevoke {
    pub kind: Kind,
    pub id: String,
    pub state_version: String,
    pub observation: Observation,
    pub coverage: Coverage,
    pub versions: Vec<ProgramVersion>,
    pub runtime_version: String,
    pub sdk_revision: String,
    pub arm_schema_version: &'static str,
    pub transaction: Transaction,
    pub signing_transaction: String,
    pub config: RpcSimulateTransactionConfig,
    pub response: Response<RpcSimulateTransactionResult>,
    pub changes: Vec<AuthorizationChange>,
}

/// Simulate one canonical revoke against the retained finalized bank.
/// The result is unsigned simulation evidence, never finalized journal state.
pub async fn simulate_revoke(
    client: &RpcClient,
    journal: &Journal,
    id: &str,
    source: Pubkey,
) -> Result<SimulatedRevoke, Error> {
    simulate_action(client, journal, id, source, Kind::Revoke).await
}

/// Simulate one canonical revoke or cancel against the retained finalized bank.
pub async fn simulate_action(
    client: &RpcClient,
    journal: &Journal,
    id: &str,
    source: Pubkey,
    kind: Kind,
) -> Result<SimulatedRevoke, Error> {
    let record = journal.replay(id).await?;
    let snapshot = &record.snapshot;
    if snapshot.observation.origin != Origin::Finalized || !client.commitment().is_finalized() {
        return Err(Error::InvalidObservation("finalized evidence required"));
    }
    let token = Token::of(&snapshot.targets, source)?;
    if journal
        .latest(&snapshot.scope_id()?)
        .await?
        .is_none_or(|latest| latest.id != id)
    {
        return Err(Error::Conflict);
    }
    let (context, token_version) = token.context(snapshot, &record.versions, &record.id)?;
    match &record.projection {
        crate::Projection::Compiled { .. } => {}
        crate::Projection::Incomplete { .. } => return Err(AdapterError::InsufficientEvidence.into()),
        crate::Projection::Unsupported { .. } | crate::Projection::Invalid { .. } => {
            return Err(AdapterError::UnsupportedOperation.into());
        }
    }
    let action = token.action(snapshot, (&context, &token_version), source, kind)?;
    let payer = token.payer(snapshot, source, &action)?;
    let transaction = action_transaction(kind, &action, payer);
    let mut keys = execution_keys(&action);
    // The action runs in the observed bank itself, so no provider bank has to coincide with it.
    let executed = execute_revoke(snapshot, &action, &keys, token.program(), kind)?;
    keys.push(sysvar::clock::id());
    let config = RpcSimulateTransactionConfig {
        sig_verify: false,
        replace_recent_blockhash: true,
        commitment: Some(client.commitment()),
        accounts: Some(RpcSimulateTransactionAccountsConfig {
            encoding: Some(UiAccountEncoding::Base64),
            addresses: keys.iter().map(ToString::to_string).collect(),
        }),
        min_context_slot: Some(snapshot.observation.slot),
        ..Default::default()
    };
    if client.get_genesis_hash().await?.to_string() != snapshot.observation.cluster {
        return Err(Error::InvalidObservation("cluster genesis mismatch"));
    }
    let response = client
        .simulate_transaction_with_config(&transaction, config.clone())
        .await?;
    if response.value.err.is_some() {
        return Err(Error::SimulationFailed(Box::new(response)));
    }
    // The provider simulates in its own later bank and must reach the same token data.
    if response.context.slot < snapshot.observation.slot {
        return Err(Error::InvalidObservation("simulation precedes observation"));
    }
    let values = response
        .value
        .accounts
        .as_ref()
        .filter(|values| values.len() == keys.len())
        .ok_or(Error::InvalidObservation("missing simulated accounts"))?;
    let mut simulated = Vec::new();
    for (key, value) in keys.into_iter().zip(values) {
        let account = match value {
            Some(value) => {
                let account = value
                    .to_account()
                    .ok_or(Error::InvalidObservation("undecodable RPC account"))?;
                if value
                    .space
                    .is_some_and(|space| space != account.data.len() as u64)
                {
                    return Err(Error::InvalidObservation("truncated RPC account"));
                }
                account
            }
            // A closed delegation is absent; a token account never is.
            None if key == source && !matches!(token, Token::Subscription { .. }) => {
                return Err(Error::InvalidObservation("missing simulated source"));
            }
            None => Account::default(),
        };
        simulated.push((key, account));
    }
    clock(&simulated, response.context.slot)
        .map_err(|_| Error::InvalidObservation("simulation/context slot mismatch"))?;
    let mut after = snapshot.clone();
    for (key, account) in &executed {
        let entry = after
            .accounts
            .iter_mut()
            .find(|(address, _)| address == key)
            .ok_or(AdapterError::InsufficientEvidence)?;
        entry.1 = account.clone();
    }
    let agrees = match token {
        Token::Spl | Token::Token2022 { .. } => {
            // The delegate projection omits owner authority; require Revoke's full token-data change.
            let expected = revoked(source_data(snapshot, source)?, token)?;
            source_data(&after, source)? == expected.as_slice() && simulated[0].1.data == expected
        }
        Token::Subscription { delegation, .. } if kind == Kind::Cancel => {
            cancel_agrees(snapshot, &executed, &simulated, delegation, payer)?
        }
        Token::Subscription { delegation, .. } => {
            // The provider's later bank must match every account but the fee payer's exactly,
            // and the delegation must no longer exist.
            let expected = closed(snapshot, &action)?;
            let agrees = |key: &Pubkey, expected: &Account, actual: &Account| {
                if *key == delegation {
                    is_closed(actual)
                } else {
                    expected == actual
                }
            };
            expected.len() == executed.len()
                && expected.iter().zip(&executed).all(
                    |((key, account), (executed_key, executed))| {
                        key == executed_key && agrees(key, account, executed)
                    },
                )
                && expected
                    .iter()
                    .zip(&simulated)
                    .all(|((key, account), (_, simulated))| {
                        *key == payer || agrees(key, account, simulated)
                    })
        }
    };
    if !agrees {
        return Err(AdapterError::DiffMismatch.into());
    }
    let simulation_id = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(
            &record.id,
            &transaction,
            &config,
            &response
        ))?)
    );
    let mut observed = context.clone();
    observed
        .evidence
        .references
        .push(format!("simulation:sha256:{simulation_id}"));
    observed.evidence.observed_at = format!(
        "{}:execution:{}",
        snapshot.observation.cluster, snapshot.observation.slot
    );
    let changes = token.changes(
        &action,
        (snapshot, &context, &token_version),
        (&after, &observed, &token_version),
        source,
    )?;
    let replacement = response
        .value
        .replacement_blockhash
        .as_ref()
        .filter(|replacement| replacement.last_valid_block_height > 0)
        .ok_or(Error::InvalidObservation(
            "missing simulation blockhash lifetime",
        ))?;
    let mut signing_transaction = transaction.clone();
    signing_transaction.message.recent_blockhash = replacement
        .blockhash
        .parse()
        .map_err(|_| Error::InvalidObservation("invalid simulation blockhash"))?;
    if signing_transaction.message.recent_blockhash == Default::default() {
        return Err(Error::InvalidObservation("invalid simulation blockhash"));
    }
    let signing_transaction = STANDARD.encode(
        bincode::serialize(&signing_transaction)
            .map_err(|_| Error::InvalidObservation("transaction encoding failed"))?,
    );
    // A checkpoint observed during RPC must invalidate the older simulation input.
    if journal
        .latest(&snapshot.scope_id()?)
        .await?
        .is_none_or(|latest| latest.id != id)
    {
        return Err(Error::Conflict);
    }
    Ok(SimulatedRevoke {
        kind,
        id: simulation_id,
        state_version: record.id,
        observation: snapshot.observation.clone(),
        coverage: Coverage {
            complete: false,
            accounts: snapshot.accounts.iter().map(|(key, _)| *key).collect(),
            targets: snapshot.targets.clone(),
        },
        versions: record.versions,
        runtime_version: record.runtime_version,
        sdk_revision: record.sdk_revision,
        arm_schema_version: arm::SCHEMA_VERSION,
        transaction,
        signing_transaction,
        config,
        response,
        changes,
    })
}

/// The program a revocable target belongs to. A Token-2022 account's first 165 bytes use
/// SPL Token's account layout, so the base fields read and change the same way for both.
/// A subscription grant is keyed by its delegation account, which RevokeDelegation closes.
#[derive(Clone, Copy)]
enum Token {
    Spl,
    Token2022 {
        mint: Pubkey,
    },
    Subscription {
        delegation: Pubkey,
        authority: Pubkey,
        source: Pubkey,
        mint: Pubkey,
        plan: Option<Pubkey>,
    },
}

impl Token {
    /// Locate the unique revocable target naming `source` inside a single- or multi-target snapshot.
    fn of(targets: &[Target], source: Pubkey) -> Result<Self, Error> {
        let mut found = None;
        for target in targets {
            let matched = match target {
                Target::SplDelegate { source: key } if *key == source => Some(Self::Spl),
                Target::Token2022Delegate { source: key, mint } if *key == source => {
                    Some(Self::Token2022 { mint: *mint })
                }
                Target::Subscription {
                    delegation,
                    authority,
                    source: token_source,
                    mint,
                    plan,
                } if *delegation == source => Some(Self::Subscription {
                    delegation: *delegation,
                    authority: *authority,
                    source: *token_source,
                    mint: *mint,
                    plan: *plan,
                }),
                _ => None,
            };
            if let Some(token) = matched {
                if found.replace(token).is_some() {
                    return Err(AdapterError::UnsupportedOperation.into());
                }
            }
        }
        found.ok_or_else(|| AdapterError::UnsupportedOperation.into())
    }

    /// Derive a single-target scope for `source` from either a single-target or multi-target
    /// snapshot, preserving exact accounts on single-target snapshots and pulling only `source`'s
    /// required witness accounts on multi-target wallet snapshots.
    fn derived_scope(
        snapshot: &Snapshot,
        source: Pubkey,
        min_context_slot: Option<u64>,
    ) -> Result<Scope, Error> {
        let target = snapshot
            .targets
            .iter()
            .find(|target| match target {
                Target::SplDelegate { source: key }
                | Target::Token2022Delegate { source: key, .. } => *key == source,
                Target::Subscription { delegation, .. } => *delegation == source,
                Target::SplMint { .. }
                | Target::SplClose { .. }
                | Target::SquadsSpendingLimit { .. }
                | Target::StakeAccount { .. }
                | Target::SwigWallet { .. } => false,
            })
            .cloned()
            .ok_or(AdapterError::UnsupportedOperation)?;
        if snapshot.targets.len() == 1 {
            return Ok(Scope {
                cluster: snapshot.observation.cluster.clone(),
                accounts: snapshot.accounts.iter().map(|(key, _)| *key).collect(),
                targets: snapshot.targets.clone(),
                min_context_slot,
            });
        }
        let mut witnesses = BTreeSet::new();
        match &target {
            Target::SplDelegate { source } => {
                if let Ok(state) = crate::spl_state(snapshot, *source) {
                    witnesses.extend(spl::DelegateAdapter.source_requirements(&state).accounts);
                }
            }
            Target::Token2022Delegate { source, mint } => {
                if let Ok(state) = crate::token2022_state(snapshot, *source, *mint) {
                    witnesses.extend(token2022::Token2022Adapter.source_requirements(&state).accounts);
                }
            }
            Target::Subscription {
                delegation,
                authority,
                source: token_source,
                mint,
                plan,
            } => {
                if let Ok(state) = crate::subscription_state(
                    snapshot,
                    *delegation,
                    *authority,
                    *token_source,
                    *mint,
                    *plan,
                    spl::PROGRAM_VERSION.into(),
                ) {
                    witnesses.extend(
                        subscriptions::DelegationAdapter
                            .source_requirements(&state)
                            .accounts,
                    );
                }
                if let Some((_, account)) = snapshot.accounts.iter().find(|(k, _)| k == delegation)
                    && account.data.len() >= 99
                    && let Ok(payer) = <[u8; 32]>::try_from(&account.data[67..99])
                {
                    witnesses.insert(Pubkey::new_from_array(payer));
                }
            }
            Target::SplMint { .. }
            | Target::SplClose { .. }
            | Target::SquadsSpendingLimit { .. }
            | Target::StakeAccount { .. }
            | Target::SwigWallet { .. } => {
                return Err(AdapterError::UnsupportedOperation.into());
            }
        }
        Ok(Scope {
            cluster: snapshot.observation.cluster.clone(),
            accounts: witnesses.into_iter().collect(),
            targets: vec![target],
            min_context_slot,
        })
    }

    fn source(targets: &[Target]) -> Result<(Pubkey, Self), Error> {
        match targets {
            [Target::SplDelegate { source }] => Ok((*source, Self::Spl)),
            [Target::Token2022Delegate { source, mint }] => {
                Ok((*source, Self::Token2022 { mint: *mint }))
            }
            [
                Target::Subscription {
                    delegation,
                    authority,
                    source,
                    mint,
                    plan,
                },
            ] => Ok((
                *delegation,
                Self::Subscription {
                    delegation: *delegation,
                    authority: *authority,
                    source: *source,
                    mint: *mint,
                    plan: *plan,
                },
            )),
            _ => Err(AdapterError::UnsupportedOperation.into()),
        }
    }

    fn program(self) -> Pubkey {
        match self {
            Self::Spl => spl::DelegateAdapter.protocol().program_id,
            Self::Token2022 { .. } => token2022::Token2022Adapter.protocol().program_id,
            Self::Subscription { .. } => subscriptions::DelegationAdapter.protocol().program_id,
        }
    }

    /// The target program's context and the version of the token program it spends through,
    /// both resolved from the reviewed catalog. A subscription verifies both deployments.
    fn context(
        self,
        snapshot: &Snapshot,
        versions: &[ProgramVersion],
        id: &str,
    ) -> Result<(sdk::Context, String), Error> {
        let catalog = Catalog::new(versions.to_vec()).map_err(|_| Error::ReplayMismatch)?;
        if let Self::Subscription { .. } = self {
            let (context, token) =
                crate::subscription_contexts(snapshot, &catalog, id, &mut Vec::new())?;
            return Ok((context, token.native.program_version));
        }
        let context = crate::context(self.program(), snapshot, &catalog, id, &mut Vec::new())?;
        let version = context.native.program_version.clone();
        Ok((context, version))
    }

    /// The owner-signed Revoke of the account's delegate, the delegator-signed RevokeDelegation of
    /// an ended subscription, or the subscriber-signed CancelSubscription of a running one.
    fn action(
        self,
        snapshot: &Snapshot,
        (context, token_version): (&sdk::Context, &str),
        source: Pubkey,
        kind: Kind,
    ) -> Result<sdk::Action, Error> {
        if kind == Kind::Cancel && !matches!(self, Self::Subscription { .. }) {
            return Err(AdapterError::UnsupportedOperation.into());
        }
        match self {
            Self::Spl => {
                let adapter = spl::DelegateAdapter;
                let state = crate::spl_state(snapshot, source)?;
                let authorization = sdk::compile_state(&adapter, &state, context)?
                    .into_iter()
                    .next()
                    .ok_or(Error::NotFound)?;
                Ok(sdk::actions(&adapter, &authorization, &state, context)?.remove(0))
            }
            Self::Token2022 { mint } => {
                let adapter = token2022::Token2022Adapter;
                let state = crate::token2022_state(snapshot, source, mint)?;
                // The mint's permanent delegate is not revocable; only the account's delegate is.
                let authorization = sdk::compile_state(&adapter, &state, context)?
                    .into_iter()
                    .find(|authorization| {
                        authorization.resource.namespace == "solana:token-account"
                    })
                    .ok_or(Error::NotFound)?;
                // Actions list the owner's revoke first, then the delegate's own.
                Ok(sdk::actions(&adapter, &authorization, &state, context)?.remove(0))
            }
            Self::Subscription {
                delegation, plan, ..
            } => {
                let adapter = subscriptions::DelegationAdapter;
                let state = self.state(snapshot, token_version)?;
                let authorization = sdk::compile_state(&adapter, &state, context)?
                    .into_iter()
                    .find(|authorization| {
                        matches!(authorization.authority_kind, AuthorityKind::Derived { .. })
                    })
                    .ok_or(Error::NotFound)?;
                // A running subscription can only be cancelled, which keeps the grant until its
                // paid period ends; only an ended one closes.
                let action = sdk::actions(&adapter, &authorization, &state, context)?
                    .into_iter()
                    .find(|action| action.kind == kind.action())
                    .ok_or(AdapterError::UnsupportedOperation)?;
                let program = self.program();
                let exact = match (kind, action.instructions.as_slice()) {
                    (Kind::Revoke, [instruction]) => {
                        instruction.program_id == program
                            && instruction.data == [REVOKE_DELEGATION]
                            && instruction.accounts.len() >= 2
                            && instruction.accounts[0].is_signer
                            && instruction.accounts[1].pubkey == delegation
                    }
                    (Kind::Cancel, [instruction]) => {
                        instruction.program_id == program
                            && instruction.data == [CANCEL_SUBSCRIPTION]
                            && matches!(
                                instruction.accounts.as_slice(),
                                [subscriber, reviewed_plan, subscription, events, own]
                                    if subscriber.is_signer
                                        && Some(reviewed_plan.pubkey) == plan
                                        && subscription.pubkey == delegation
                                        && subscription.is_writable
                                        && events.pubkey == EVENT_AUTHORITY
                                        && own.pubkey == program
                            )
                    }
                    _ => false,
                };
                if exact {
                    Ok(action)
                } else {
                    Err(AdapterError::DiffMismatch.into())
                }
            }
        }
    }

    fn state(
        self,
        snapshot: &Snapshot,
        token_version: &str,
    ) -> Result<subscriptions::DelegationState, Error> {
        let Self::Subscription {
            delegation,
            authority,
            source,
            mint,
            plan,
        } = self
        else {
            return Err(AdapterError::UnsupportedOperation.into());
        };
        Ok(crate::subscription_state(
            snapshot,
            delegation,
            authority,
            source,
            mint,
            plan,
            token_version.into(),
        )?)
    }

    /// The transaction's fee payer and only signer: the token account's owner, or the delegator.
    fn payer(
        self,
        snapshot: &Snapshot,
        source: Pubkey,
        action: &sdk::Action,
    ) -> Result<Pubkey, Error> {
        match self {
            Self::Spl | Self::Token2022 { .. } => owner_of(source_data(snapshot, source)?),
            Self::Subscription { .. } => Ok(action.instructions[0].accounts[0].pubkey),
        }
    }

    /// What the revoke removed, checked by the adapter against both observations.
    fn changes(
        self,
        action: &sdk::Action,
        before: (&Snapshot, &sdk::Context, &str),
        after: (&Snapshot, &sdk::Context, &str),
        source: Pubkey,
    ) -> Result<Vec<AuthorizationChange>, Error> {
        Ok(match self {
            Self::Spl => sdk::verify_transaction_diff(
                &spl::DelegateAdapter,
                &action.instructions,
                &crate::spl_state(before.0, source)?,
                before.1,
                &crate::spl_state(after.0, source)?,
                after.1,
            )?,
            Self::Token2022 { mint } => sdk::verify_transaction_diff(
                &token2022::Token2022Adapter,
                &action.instructions,
                &crate::token2022_state(before.0, source, mint)?,
                before.1,
                &crate::token2022_state(after.0, source, mint)?,
                after.1,
            )?,
            Self::Subscription { .. } => sdk::verify_transaction_diff(
                &subscriptions::DelegationAdapter,
                &action.instructions,
                &self.state(before.0, before.2)?,
                before.1,
                &self.state(after.0, after.2)?,
                after.1,
            )?,
        })
    }

    /// The state Revoke must leave: SPL Token and Token-2022 clear the account's delegate, while
    /// RevokeDelegation closes the delegation account.
    fn check_revoked(
        self,
        before: &Snapshot,
        after: &Snapshot,
        source: Pubkey,
    ) -> Result<(), Error> {
        let cleared = match self {
            Self::Spl | Self::Token2022 { .. } => {
                source_data(after, source)? == revoked(source_data(before, source)?, self)?
            }
            Self::Subscription { delegation, .. } => is_closed(account(after, delegation)?),
        };
        if !cleared {
            return Err(AdapterError::DiffMismatch.into());
        }
        Ok(())
    }
}

/// RevokeDelegation's and CancelSubscription's discriminators in the pinned Subscriptions program.
const REVOKE_DELEGATION: u8 = 3;
const CANCEL_SUBSCRIPTION: u8 = 12;
/// The program's event authority, PDA ["event_authority"]; Cancel emits its event through it.
pub const EVENT_AUTHORITY: Pubkey =
    solana_pubkey::pubkey!("3Hnj4BYoDgtpBuqXfiy7Y8cNa3jXaNd4oqgSXBzkMcH7");
/// CancelSubscription writes one field: the subscription's end, an i64 at these bytes. A charge
/// moves only the period's usage, the bytes just before it.
const CANCEL_END: std::ops::Range<usize> = 147..155;
const PERIOD_USAGE: std::ops::Range<usize> = 131..147;

/// The same account, where a nonexistent one may carry the provider's rent-epoch sentinel.
fn same(expected: &Account, actual: &Account) -> bool {
    expected == actual || (is_closed(expected) && is_closed(actual))
}

/// The subscription after Cancel: every byte as observed but its end, which must now be set.
fn only_end_changed(before: &Account, after: &Account) -> bool {
    before.lamports == after.lamports
        && before.owner == after.owner
        && before.executable == after.executable
        && before.data.len() == after.data.len()
        && before.data.len() >= CANCEL_END.end
        && before.data[..CANCEL_END.start] == after.data[..CANCEL_END.start]
        && before.data[CANCEL_END.end..] == after.data[CANCEL_END.end..]
        && before.data[CANCEL_END] == [0; 8]
        && after.data[CANCEL_END] != [0; 8]
}

/// Cancel in the observed bank changes only the subscription's end, and the provider's later
/// bank reaches the same bytes for every account but the fee payer's.
fn cancel_agrees(
    snapshot: &Snapshot,
    executed: &[(Pubkey, Account)],
    simulated: &[(Pubkey, Account)],
    delegation: Pubkey,
    payer: Pubkey,
) -> Result<bool, Error> {
    for (key, after) in executed {
        let before = account(snapshot, *key)?;
        let kept = if *key == delegation {
            only_end_changed(before, after)
        } else {
            same(before, after)
        };
        if !kept {
            return Ok(false);
        }
    }
    Ok(executed
        .iter()
        .zip(simulated)
        .all(|((key, executed), (simulated_key, simulated))| {
            key == simulated_key && (*key == payer || same(executed, simulated))
        }))
}

/// The accounts the reviewed instruction names, in order. Revoke reads nothing else.
fn execution_keys(action: &sdk::Action) -> Vec<Pubkey> {
    action
        .instructions
        .iter()
        .flat_map(|instruction| instruction.accounts.iter().map(|meta| meta.pubkey))
        .collect()
}

/// The accounts after RevokeDelegation: the delegation closed and its lamports credited to the
/// rent recipient, the sponsoring payer if named and otherwise the delegator. Nothing else
/// changes.
fn closed(snapshot: &Snapshot, action: &sdk::Action) -> Result<Vec<(Pubkey, Account)>, Error> {
    let [instruction] = action.instructions.as_slice() else {
        return Err(AdapterError::DiffMismatch.into());
    };
    let delegation = instruction.accounts[1].pubkey;
    let recipient = instruction.accounts[2..]
        .iter()
        .find(|meta| meta.is_writable)
        .unwrap_or(&instruction.accounts[0])
        .pubkey;
    let rent = account(snapshot, delegation)?.lamports;
    let mut accounts = Vec::new();
    for key in execution_keys(action) {
        let mut account = account(snapshot, key)?.clone();
        if key == delegation {
            account = Account::default();
        } else if key == recipient {
            account.lamports = account
                .lamports
                .checked_add(rent)
                .ok_or(AdapterError::InvalidState("rent recipient lamports".into()))?;
        }
        accounts.push((key, account));
    }
    Ok(accounts)
}

/// A closed account no longer exists: no lamports, no data, owned by the system program and not
/// executable. Its rent epoch is not account state; providers report the exempt sentinel for it.
fn is_closed(account: &Account) -> bool {
    account.lamports == 0
        && account.data.is_empty()
        && account.owner == system_program::id()
        && !account.executable
}

fn account(snapshot: &Snapshot, key: Pubkey) -> Result<&Account, Error> {
    Ok(&snapshot
        .accounts
        .iter()
        .find(|(address, _)| *address == key)
        .ok_or(AdapterError::InsufficientEvidence)?
        .1)
}

fn source_data(snapshot: &Snapshot, source: Pubkey) -> Result<&[u8], Error> {
    Ok(&account(snapshot, source)?.data)
}

fn owner_of(data: &[u8]) -> Result<Pubkey, Error> {
    Ok(StateWithExtensions::<TokenAccount>::unpack(data)
        .map_err(|error| AdapterError::InvalidState(error.to_string()))?
        .base
        .owner)
}

/// The account's bytes after Revoke: delegate and allowance cleared, everything else, including
/// any extensions, unchanged. SPL Token clears only the delegate's option tag and leaves the old
/// key in place; Token-2022 writes its pod `None`, which zeroes the key as well.
fn revoked(data: &[u8], token: Token) -> Result<Vec<u8>, Error> {
    const DELEGATE_KEY: std::ops::Range<usize> = 76..108;
    let mut data = data.to_vec();
    let mut account = StateWithExtensionsMut::<TokenAccount>::unpack(&mut data)
        .map_err(|error| AdapterError::InvalidState(error.to_string()))?;
    account.base.delegate = None.into();
    account.base.delegated_amount = 0;
    account.pack_base();
    if let Token::Token2022 { .. } = token {
        data[DELEGATE_KEY].fill(0);
    }
    Ok(data)
}

/// Run the canonical Revoke through the verified token program under the observed features.
fn execute_revoke(
    snapshot: &Snapshot,
    action: &sdk::Action,
    keys: &[Pubkey],
    program: Pubkey,
    kind: Kind,
) -> Result<Vec<(Pubkey, Account)>, Error> {
    let features = snapshot
        .features
        .as_ref()
        .ok_or(AdapterError::InsufficientEvidence)?
        .runtime(snapshot.observation.slot)?;
    let offset = UpgradeableLoaderState::size_of_programdata_metadata();
    let elf = snapshot
        .accounts
        .iter()
        .find(|(key, _)| *key == get_program_data_address(&program))
        .and_then(|(_, account)| account.data.get(offset..))
        .ok_or(AdapterError::InsufficientEvidence)?;
    let mut compute_budget =
        ComputeBudget::new_with_defaults(features.raise_cpi_nesting_limit_to_8);
    // The transaction's two compute-budget instructions use 150 units each before the action runs.
    compute_budget.compute_unit_limit = (kind.unit_limit() - 2 * 150).into();
    let mut mollusk = Mollusk {
        compute_budget,
        ..Default::default()
    };
    mollusk.program_cache = ProgramCache::new(&features, &mollusk.compute_budget, false);
    mollusk.feature_set = features;
    mollusk.sysvars.clock = clock(&snapshot.accounts, snapshot.observation.slot)?;
    mollusk.add_program_with_loader_and_elf(&program, &bpf_loader_upgradeable::id(), elf);
    let accounts: Vec<_> = keys
        .iter()
        .map(|key| {
            snapshot
                .accounts
                .iter()
                .find(|(address, _)| address == key)
                .cloned()
                .ok_or(AdapterError::InsufficientEvidence)
        })
        .collect::<Result<_, _>>()?;
    let result = mollusk.process_instruction_chain(&action.instructions, &accounts);
    // Rent-state and other post-execution failures surface only in program_result.
    if result.raw_result.is_err() || !result.program_result.is_ok() {
        return Err(Error::InvalidObservation("native execution failed"));
    }
    Ok(result.resulting_accounts)
}

pub const CURRENT_BANK_ATTEMPTS: usize = 8;

/// Observe the scope's finalized bank, then simulate one revoke in that same bank.
/// Finalized slots advance between requests, so a retained record cannot be simulated later.
pub async fn simulate_current_revoke(
    client: &RpcClient,
    journal: &Journal,
    scope_id: &str,
    source: Pubkey,
) -> Result<SimulatedRevoke, Error> {
    simulate_current(client, journal, scope_id, source, Kind::Revoke).await
}

/// Observe the scope's finalized bank, then simulate one revoke or cancel in that same bank.
pub async fn simulate_current(
    client: &RpcClient,
    journal: &Journal,
    scope_id: &str,
    source: Pubkey,
    kind: Kind,
) -> Result<SimulatedRevoke, Error> {
    for _ in 0..CURRENT_BANK_ATTEMPTS {
        let record = journal.latest(scope_id).await?.ok_or(Error::NotFound)?;
        let snapshot = record.snapshot;
        if snapshot.observation.origin != Origin::Finalized {
            return Err(Error::InvalidObservation("finalized evidence required"));
        }
        Token::of(&snapshot.targets, source)?;
        let catalog = Catalog::new(record.versions).map_err(|_| Error::ReplayMismatch)?;
        let derived = Token::derived_scope(&snapshot, source, Some(snapshot.observation.slot))?;
        let current = match observe(client, derived).await {
            // A node can answer with a Clock from the bank next to the one it names; read again.
            Err(Error::InvalidObservation("invalid bank clock")) => continue,
            current => current?,
        };
        let id = journal.ingest(current, &catalog).await?.id;
        match simulate_action(client, journal, &id, source, kind).await {
            Err(Error::InvalidObservation("simulation/context slot mismatch")) => continue,
            result => return result,
        }
    }
    Err(Error::InvalidObservation(
        "simulation/context slot mismatch",
    ))
}

#[derive(Serialize)]
pub struct VerifiedRevoke {
    pub kind: Kind,
    pub verification_id: String,
    pub state_version: String,
    pub transaction: EncodedConfirmedTransactionWithStatusMeta,
    pub observation: Record,
    pub changes: Vec<AuthorizationChange>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RevokeEvidence {
    // Absent on a revoke, so earlier receipts keep their exact bytes and ids.
    #[serde(default, skip_serializing_if = "Kind::is_revoke")]
    kind: Kind,
    state_version: String,
    observation_id: String,
    transaction: EncodedConfirmedTransactionWithStatusMeta,
}

impl Journal {
    pub async fn replay_revoke(&self, id: &str) -> Result<VerifiedRevoke, Error> {
        let raw: String =
            sqlx::query_scalar("SELECT evidence FROM revoke_verifications WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.database)
                .await?
                .ok_or(Error::NotFound)?;
        if format!("{:x}", Sha256::digest(raw.as_bytes())) != id {
            return Err(Error::ReplayMismatch);
        }
        let evidence: RevokeEvidence = serde_json::from_str(&raw)?;
        let record = self
            .replay(&evidence.state_version)
            .await
            .map_err(|error| match error {
                Error::NotFound => Error::ReplayMismatch,
                error => error,
            })?;
        let observation =
            self.replay(&evidence.observation_id)
                .await
                .map_err(|error| match error {
                    Error::NotFound => Error::ReplayMismatch,
                    error => error,
                })?;
        let (source, _) =
            Token::source(&observation.snapshot.targets).map_err(|_| Error::ReplayMismatch)?;
        Token::of(&record.snapshot.targets, source).map_err(|_| Error::ReplayMismatch)?;
        let signed = evidence
            .transaction
            .transaction
            .transaction
            .decode()
            .and_then(|transaction| transaction.into_legacy_transaction())
            .ok_or(Error::ReplayMismatch)?;
        let action = checked_action(&record, source, &signed, evidence.kind)
            .map_err(|_| Error::ReplayMismatch)?;
        check_receipt(
            &evidence.transaction,
            &signed,
            record.snapshot.observation.slot,
        )
        .map_err(|_| Error::ReplayMismatch)?;
        let changes = applied_changes(
            &record,
            &observation,
            &action,
            evidence.transaction.slot,
            evidence.kind,
        )
        .map_err(|_| Error::ReplayMismatch)?;
        Ok(VerifiedRevoke {
            kind: evidence.kind,
            verification_id: id.into(),
            state_version: record.id,
            transaction: evidence.transaction,
            observation,
            changes,
        })
    }
}

pub(crate) async fn retained_revoke(
    State(journal): State<Journal>,
    Path(id): Path<String>,
) -> Result<Json<VerifiedRevoke>, (StatusCode, Json<serde_json::Value>)> {
    journal.replay_revoke(&id).await.map(Json).map_err(|error| {
        if matches!(error, Error::NotFound) {
            action_error(error)
        } else {
            action_error(Error::ReplayMismatch)
        }
    })
}

fn checked_action(
    record: &Record,
    source: Pubkey,
    signed: &Transaction,
    kind: Kind,
) -> Result<sdk::Action, Error> {
    signed
        .verify()
        .map_err(|_| Error::InvalidObservation("invalid transaction signature"))?;
    checked_message(record, source, signed, kind, true)
}

fn checked_message(
    record: &Record,
    source: Pubkey,
    transaction: &Transaction,
    kind: Kind,
    allow_historical_legacy_revoke: bool,
) -> Result<sdk::Action, Error> {
    let snapshot = &record.snapshot;
    if snapshot.observation.origin != Origin::Finalized {
        return Err(Error::InvalidObservation("finalized evidence required"));
    }
    let token = Token::of(&snapshot.targets, source)?;
    let (context, token_version) = token.context(snapshot, &record.versions, &record.id)?;
    match &record.projection {
        crate::Projection::Compiled { .. } => {}
        crate::Projection::Incomplete { .. } => return Err(AdapterError::InsufficientEvidence.into()),
        crate::Projection::Unsupported { .. } | crate::Projection::Invalid { .. } => {
            return Err(AdapterError::UnsupportedOperation.into());
        }
    }
    let action = token.action(snapshot, (&context, &token_version), source, kind)?;
    let payer = token.payer(snapshot, source, &action)?;
    // Earlier revoke receipts contain only Revoke; both historical formats remain exact.
    let mut expected = if allow_historical_legacy_revoke
        && kind == Kind::Revoke
        && transaction.message.instructions.len() == 1
    {
        Transaction::new_with_payer(&action.instructions, Some(&payer))
    } else {
        action_transaction(kind, &action, payer)
    };
    expected.message.recent_blockhash = transaction.message.recent_blockhash;
    if transaction.message != expected.message {
        return Err(AdapterError::DiffMismatch.into());
    }
    Ok(action)
}

fn check_receipt(
    transaction: &EncodedConfirmedTransactionWithStatusMeta,
    signed: &Transaction,
    before_slot: u64,
) -> Result<(), Error> {
    let executed = transaction
        .transaction
        .transaction
        .decode()
        .and_then(|transaction| transaction.into_legacy_transaction())
        .ok_or(Error::InvalidObservation("invalid finalized transaction"))?;
    if executed != *signed || transaction.slot <= before_slot {
        return Err(Error::InvalidObservation("finalized transaction mismatch"));
    }
    let meta = transaction
        .transaction
        .meta
        .as_ref()
        .ok_or(Error::InvalidObservation(
            "missing transaction execution metadata",
        ))?;
    if meta.err.is_some() || meta.status.is_err() {
        return Err(Error::InvalidObservation("finalized transaction failed"));
    }
    Ok(())
}

fn applied_changes(
    record: &Record,
    observation: &Record,
    action: &sdk::Action,
    transaction_slot: u64,
    kind: Kind,
) -> Result<Vec<AuthorizationChange>, Error> {
    let snapshot = &record.snapshot;
    let after = &observation.snapshot;
    let scope_matches = if snapshot.targets.len() == 1 {
        after.scope_id()? == snapshot.scope_id()?
    } else {
        after.observation.cluster == snapshot.observation.cluster
            && after.targets.len() == 1
            && snapshot.targets.contains(&after.targets[0])
    };
    if after.observation.origin != Origin::Finalized
        || !scope_matches
        || after.observation.slot < transaction_slot
    {
        return Err(Error::InvalidObservation("revoke observation mismatch"));
    }
    let (source, token) = Token::source(&after.targets)?;
    let (context, token_version) = token.context(snapshot, &record.versions, &record.id)?;
    // The later observation is checked against the catalog the action was reviewed with.
    let (after_context, after_version) = token.context(after, &record.versions, &observation.id)?;
    if kind == Kind::Cancel {
        return cancel_changes(
            record,
            after,
            action,
            token,
            (&context, &token_version),
            source,
        );
    }
    token.check_revoked(snapshot, after, source)?;
    token.changes(
        action,
        (snapshot, &context, &token_version),
        (after, &after_context, &after_version),
        source,
    )
}

/// A cancel keeps the subscription, so a charge can land between it and the later reading. The
/// later subscription must be the reviewed one with exactly the reviewed end; only the period's
/// usage may differ. The change reported is the one reviewed, from the bank it was reviewed in.
fn cancel_changes(
    record: &Record,
    after: &Snapshot,
    action: &sdk::Action,
    token: Token,
    (context, token_version): (&sdk::Context, &str),
    source: Pubkey,
) -> Result<Vec<AuthorizationChange>, Error> {
    let snapshot = &record.snapshot;
    let Token::Subscription { delegation, .. } = token else {
        return Err(AdapterError::UnsupportedOperation.into());
    };
    let keys = execution_keys(action);
    let executed = execute_revoke(snapshot, action, &keys, token.program(), Kind::Cancel)?;
    let reviewed = executed
        .iter()
        .find(|(key, _)| *key == delegation)
        .map(|(_, account)| account)
        .ok_or(AdapterError::InsufficientEvidence)?;
    let now = account(after, delegation)?;
    let usage = PERIOD_USAGE.start..PERIOD_USAGE.end;
    let landed = now.lamports == reviewed.lamports
        && now.owner == reviewed.owner
        && !now.executable
        && now.data.len() == reviewed.data.len()
        && now.data[..usage.start] == reviewed.data[..usage.start]
        && now.data[usage.end..] == reviewed.data[usage.end..];
    if !landed || !only_end_changed(account(snapshot, delegation)?, reviewed) {
        return Err(AdapterError::DiffMismatch.into());
    }
    let mut expected = snapshot.clone();
    for (key, value) in &executed {
        if let Some(entry) = expected
            .accounts
            .iter_mut()
            .find(|(address, _)| address == key)
        {
            entry.1 = value.clone();
        }
    }
    token.changes(
        action,
        (snapshot, context, token_version),
        (&expected, context, token_version),
        source,
    )
}

/// Verify a finalized canonical revoke and a later scoped observation.
/// The observation is not the transaction's immediate post-state.
pub async fn verify_revoke(
    client: &RpcClient,
    journal: &Journal,
    id: &str,
    source: Pubkey,
    signed_transaction: &str,
) -> Result<VerifiedRevoke, Error> {
    verify_action(
        client,
        journal,
        id,
        source,
        signed_transaction,
        Kind::Revoke,
    )
    .await
}

/// Fresh finalized pre-submission evidence. This does not lock native state:
/// SPL Revoke cannot bind a delegate identity atomically with execution.
#[derive(Serialize)]
pub struct RevalidatedAction {
    pub state_version: String,
    pub observation_id: String,
    pub slot: u64,
}

pub async fn revalidate_action(
    client: &RpcClient,
    journal: &Journal,
    id: &str,
    source: Pubkey,
    reviewed_transaction: &str,
    kind: Kind,
) -> Result<RevalidatedAction, Error> {
    let record = journal.replay(id).await?;
    let snapshot = &record.snapshot;
    if !client.commitment().is_finalized() {
        return Err(Error::InvalidObservation("finalized evidence required"));
    }
    if journal
        .latest(&snapshot.scope_id()?)
        .await?
        .is_none_or(|latest| latest.id != id)
    {
        return Err(Error::Conflict);
    }
    let reviewed = decode_transaction(reviewed_transaction)?;
    if reviewed.signatures.len() != usize::from(reviewed.message.header.num_required_signatures)
        || reviewed
            .signatures
            .iter()
            .any(|signature| *signature != Default::default())
    {
        return Err(Error::InvalidObservation(
            "reviewed transaction must contain only empty signature slots",
        ));
    }
    checked_message(&record, source, &reviewed, kind, false)?;
    let catalog = Catalog::new(record.versions.clone()).map_err(|_| Error::ReplayMismatch)?;
    // Bind the read to this provider's independently requested finalized tip,
    // rather than allowing a cached response from the old review slot.
    let tip = client
        .get_slot_with_commitment(CommitmentConfig::finalized())
        .await?;
    if tip < snapshot.observation.slot {
        return Err(Error::InvalidObservation(
            "provider finalized tip predates review",
        ));
    }
    let derived = Token::derived_scope(snapshot, source, Some(tip))?;
    let current = observe(client, derived).await?;
    // Only the clock may advance. Account bytes, executable identities and
    // runtime features must remain the same, including parent/plan dependencies.
    let before_map: BTreeMap<_, _> = snapshot.accounts.iter().cloned().collect();
    let same_accounts = if snapshot.targets.len() == 1 {
        let unchanged = |state: &Snapshot| {
            state
                .accounts
                .iter()
                .filter(|(key, _)| *key != sysvar::clock::id())
                .cloned()
                .collect::<BTreeMap<_, _>>()
        };
        unchanged(snapshot) == unchanged(&current)
    } else {
        current.accounts.iter().all(|(key, after_account)| {
            *key == sysvar::clock::id() || before_map.get(key) == Some(after_account)
        })
    };
    let same_state = same_accounts
        && snapshot.features.as_ref().map(|features| &features.active)
            == current.features.as_ref().map(|features| &features.active);
    // Changed/unsupported observations replace stale journal state as well.
    let observation = journal.ingest(current, &catalog).await?;
    if !same_state {
        return Err(Error::InvalidObservation(
            "authority evidence changed while signing",
        ));
    }
    // Recompile with the fresh clock: expiry or native action availability may
    // have changed without any token/delegation account bytes changing.
    checked_message(&observation, source, &reviewed, kind, false)?;
    let check_scope = observation.snapshot.scope_id()?;
    if journal
        .latest(&check_scope)
        .await?
        .is_none_or(|latest| latest.id != observation.id)
    {
        return Err(Error::Conflict);
    }
    Ok(RevalidatedAction {
        state_version: record.id,
        slot: observation.snapshot.observation.slot,
        observation_id: observation.id,
    })
}

fn decode_transaction(signed_transaction: &str) -> Result<Transaction, Error> {
    let signed =
        EncodedTransaction::Binary(signed_transaction.into(), TransactionBinaryEncoding::Base64)
            .decode()
            .and_then(|transaction| transaction.into_legacy_transaction())
            .ok_or(Error::InvalidObservation(
                "invalid signed legacy transaction",
            ))?;
    let supplied = STANDARD
        .decode(signed_transaction)
        .map_err(|_| Error::InvalidObservation("invalid transaction encoding"))?;
    let canonical = bincode::serialize(&signed)
        .map_err(|_| Error::InvalidObservation("transaction encoding failed"))?;
    if supplied != canonical {
        return Err(Error::InvalidObservation("noncanonical signed transaction"));
    }
    Ok(signed)
}

/// Verify a finalized canonical revoke or cancel and a later scoped observation.
pub async fn verify_action(
    client: &RpcClient,
    journal: &Journal,
    id: &str,
    source: Pubkey,
    signed_transaction: &str,
    kind: Kind,
) -> Result<VerifiedRevoke, Error> {
    let record = journal.replay(id).await?;
    let snapshot = &record.snapshot;
    if snapshot.observation.origin != Origin::Finalized || !client.commitment().is_finalized() {
        return Err(Error::InvalidObservation("finalized evidence required"));
    }
    Token::of(&snapshot.targets, source)?;
    let signed = decode_transaction(signed_transaction)?;
    let action = checked_action(&record, source, &signed, kind)?;
    let catalog = Catalog::new(record.versions.clone()).map_err(|_| Error::ReplayMismatch)?;
    if client.get_genesis_hash().await?.to_string() != snapshot.observation.cluster {
        return Err(Error::InvalidObservation("cluster genesis mismatch"));
    }
    let transaction: Option<EncodedConfirmedTransactionWithStatusMeta> = client
        .send(
            RpcRequest::GetTransaction,
            serde_json::json!([
                signed.signatures[0].to_string(),
                RpcTransactionConfig {
                    encoding: Some(UiTransactionEncoding::Base64),
                    commitment: Some(client.commitment()),
                    max_supported_transaction_version: None,
                }
            ]),
        )
        .await?;
    let transaction = transaction.ok_or(Error::NotFound)?;
    check_receipt(&transaction, &signed, snapshot.observation.slot)?;
    let derived = Token::derived_scope(snapshot, source, Some(transaction.slot))?;
    let after = observe(client, derived).await?;
    // Retain upgrades and incomplete evidence too, so stale grants stop being current.
    let observation = journal.ingest(after, &catalog).await?;
    let changes = applied_changes(&record, &observation, &action, transaction.slot, kind)?;
    if journal
        .latest(&observation.snapshot.scope_id()?)
        .await?
        .is_none_or(|latest| latest.id != observation.id)
    {
        return Err(Error::Conflict);
    }
    let evidence = RevokeEvidence {
        kind,
        state_version: record.id,
        observation_id: observation.id.clone(),
        transaction,
    };
    let raw = serde_json::to_string(&evidence)?;
    let verification_id = format!("{:x}", Sha256::digest(raw.as_bytes()));
    sqlx::query(
        "INSERT INTO revoke_verifications (id, evidence) VALUES (?, ?) ON CONFLICT(id) DO NOTHING",
    )
    .bind(&verification_id)
    .bind(&raw)
    .execute(&journal.database)
    .await?;
    let retained: String =
        sqlx::query_scalar("SELECT evidence FROM revoke_verifications WHERE id = ?")
            .bind(&verification_id)
            .fetch_one(&journal.database)
            .await?;
    if retained != raw {
        return Err(Error::ReplayMismatch);
    }
    Ok(VerifiedRevoke {
        kind,
        verification_id,
        state_version: evidence.state_version,
        transaction: evidence.transaction,
        observation,
        changes,
    })
}

pub fn action_router(journal: Journal, client: RpcClient) -> Router {
    Router::new()
        .route("/snapshots/:id/actions/revoke/:source", post(revoke))
        .route("/snapshots/:id/actions/revoke/:source/verify", post(verify))
        .route(
            "/snapshots/:id/actions/revoke/:source/revalidate",
            post(revalidate_revoke),
        )
        .route(
            "/snapshots/:id/actions/cancel/:source/revalidate",
            post(revalidate_cancel),
        )
        .route(
            "/scopes/:scope_id/actions/revoke/:source",
            post(current_revoke),
        )
        .route("/snapshots/:id/actions/cancel/:source", post(cancel))
        .route(
            "/snapshots/:id/actions/cancel/:source/verify",
            post(verify_cancel),
        )
        .route(
            "/scopes/:scope_id/actions/cancel/:source",
            post(current_cancel),
        )
        .with_state((journal, Arc::new(client)))
}

type Handled<T> = Result<Json<T>, (StatusCode, Json<serde_json::Value>)>;

fn address(source: &str) -> Result<Pubkey, (StatusCode, Json<serde_json::Value>)> {
    source.parse().map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "Invalid account address"})),
        )
    })
}

async fn current_revoke(
    State((journal, client)): State<(Journal, Arc<RpcClient>)>,
    Path((scope_id, source)): Path<(String, String)>,
) -> Handled<SimulatedRevoke> {
    simulate_current(
        &client,
        &journal,
        &scope_id,
        address(&source)?,
        Kind::Revoke,
    )
    .await
    .map(Json)
    .map_err(action_error)
}

async fn current_cancel(
    State((journal, client)): State<(Journal, Arc<RpcClient>)>,
    Path((scope_id, source)): Path<(String, String)>,
) -> Handled<SimulatedRevoke> {
    simulate_current(
        &client,
        &journal,
        &scope_id,
        address(&source)?,
        Kind::Cancel,
    )
    .await
    .map(Json)
    .map_err(action_error)
}

async fn cancel(
    State((journal, client)): State<(Journal, Arc<RpcClient>)>,
    Path((id, source)): Path<(String, String)>,
) -> Handled<SimulatedRevoke> {
    simulate_action(&client, &journal, &id, address(&source)?, Kind::Cancel)
        .await
        .map(Json)
        .map_err(action_error)
}

async fn verify_cancel(
    State((journal, client)): State<(Journal, Arc<RpcClient>)>,
    Path((id, source)): Path<(String, String)>,
    Json(request): Json<SignedRevoke>,
) -> Handled<VerifiedRevoke> {
    let source = address(&source)?;
    verify_action(
        &client,
        &journal,
        &id,
        source,
        &request.signed_transaction,
        Kind::Cancel,
    )
    .await
    .map(Json)
    .map_err(action_error)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SignedRevoke {
    signed_transaction: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewedRevoke {
    reviewed_transaction: String,
}

async fn revalidate_revoke(
    State((journal, client)): State<(Journal, Arc<RpcClient>)>,
    Path((id, source)): Path<(String, String)>,
    Json(request): Json<ReviewedRevoke>,
) -> Handled<RevalidatedAction> {
    revalidate_action(
        &client,
        &journal,
        &id,
        address(&source)?,
        &request.reviewed_transaction,
        Kind::Revoke,
    )
    .await
    .map(Json)
    .map_err(action_error)
}

async fn revalidate_cancel(
    State((journal, client)): State<(Journal, Arc<RpcClient>)>,
    Path((id, source)): Path<(String, String)>,
    Json(request): Json<ReviewedRevoke>,
) -> Handled<RevalidatedAction> {
    revalidate_action(
        &client,
        &journal,
        &id,
        address(&source)?,
        &request.reviewed_transaction,
        Kind::Cancel,
    )
    .await
    .map(Json)
    .map_err(action_error)
}

async fn verify(
    State((journal, client)): State<(Journal, Arc<RpcClient>)>,
    Path((id, source)): Path<(String, String)>,
    Json(request): Json<SignedRevoke>,
) -> Result<Json<VerifiedRevoke>, (StatusCode, Json<serde_json::Value>)> {
    let source = source.parse().map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "Invalid account address"})),
        )
    })?;
    verify_revoke(&client, &journal, &id, source, &request.signed_transaction)
        .await
        .map(Json)
        .map_err(action_error)
}

async fn revoke(
    State((journal, client)): State<(Journal, Arc<RpcClient>)>,
    Path((id, source)): Path<(String, String)>,
) -> Result<Json<SimulatedRevoke>, (StatusCode, Json<serde_json::Value>)> {
    let source = source.parse().map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "Invalid account address"})),
        )
    })?;
    simulate_revoke(&client, &journal, &id, source)
        .await
        .map(Json)
        .map_err(action_error)
}

fn action_error(error: Error) -> (StatusCode, Json<serde_json::Value>) {
    let status = match &error {
        Error::NotFound => StatusCode::NOT_FOUND,
        Error::Conflict
        | Error::AmbiguousScope
        | Error::InvalidObservation("simulation/context slot mismatch") => StatusCode::CONFLICT,
        Error::Rpc(_) => StatusCode::BAD_GATEWAY,
        Error::Adapter(_) | Error::InvalidObservation(_) | Error::SimulationFailed(_) => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let body = match error {
        Error::SimulationFailed(response) => {
            serde_json::json!({"error": "Native simulation failed", "response": response})
        }
        _ if status == StatusCode::INTERNAL_SERVER_ERROR => {
            serde_json::json!({"error": "Journal verification failed"})
        }
        Error::Rpc(_) => serde_json::json!({"error": "RPC provider unavailable"}),
        error => serde_json::json!({"error": error.to_string()}),
    };
    (status, Json(body))
}

pub(crate) fn verify_program(
    snapshot: &Snapshot,
    version: &ProgramVersion,
) -> Result<(), AdapterError> {
    let observed = &snapshot.observation;
    if clock(&snapshot.accounts, observed.slot)?.unix_timestamp != observed.unix_timestamp {
        return Err(AdapterError::InvalidState(
            "clock timestamp mismatch".into(),
        ));
    }
    let account = |key| {
        snapshot
            .accounts
            .iter()
            .find(|(address, _)| *address == key)
            .map(|(_, account)| account)
            .ok_or(AdapterError::InsufficientEvidence)
    };
    let program = account(version.program_id)?;
    if program.owner != bpf_loader_upgradeable::id() {
        return Err(AdapterError::UnsupportedVersion);
    }
    if program.lamports == 0
        || !program.executable
        || program.data.len() != UpgradeableLoaderState::size_of_program()
    {
        return Err(AdapterError::InvalidState("loader program account".into()));
    }
    let state: UpgradeableLoaderState = bincode::deserialize(&program.data)
        .map_err(|_| AdapterError::InvalidState("loader program data".into()))?;
    let UpgradeableLoaderState::Program {
        programdata_address,
    } = state
    else {
        return Err(AdapterError::InvalidState("loader program state".into()));
    };
    if programdata_address != get_program_data_address(&version.program_id) {
        return Err(AdapterError::InvalidState(
            "loader programdata address".into(),
        ));
    }
    let data = account(programdata_address)?;
    let offset = UpgradeableLoaderState::size_of_programdata_metadata();
    if data.lamports == 0
        || data.owner != bpf_loader_upgradeable::id()
        || data.executable
        || data.data.len() <= offset
    {
        return Err(AdapterError::InvalidState(
            "loader programdata account".into(),
        ));
    }
    let state: UpgradeableLoaderState = bincode::deserialize(&data.data[..offset])
        .map_err(|_| AdapterError::InvalidState("loader programdata metadata".into()))?;
    let UpgradeableLoaderState::ProgramData { slot, .. } = state else {
        return Err(AdapterError::InvalidState(
            "loader programdata state".into(),
        ));
    };
    // Loader-v3 activates new code in the slot after its deployment.
    if slot >= observed.slot
        || version.deployment != format!("solana:loader-v3:{programdata_address}:{slot}")
        || version.version != format!("sha256:{:x}", Sha256::digest(&data.data[offset..]))
    {
        return Err(AdapterError::UnsupportedVersion);
    }
    let features = snapshot
        .features
        .as_ref()
        .ok_or(AdapterError::InsufficientEvidence)?
        .runtime(observed.slot)
        .map_err(|_| AdapterError::UnsupportedVersion)?;
    let identity = executable_identity(&data.data[offset..], &features)
        .map_err(|_| AdapterError::UnsupportedVersion)?;
    version
        .verify_execution(programdata_address, observed.slot, &identity)
        .map_err(|error| match error {
            cataloger::Error::InsufficientExecutableEvidence => AdapterError::InsufficientEvidence,
            _ => AdapterError::UnsupportedVersion,
        })?;
    Ok(())
}

/// Read-only lenient loader verification used ONLY when a newly activated Solana feature is
/// unknown to the pinned Agave runtime. Still enforces exact deployment slot, raw ELF hash,
/// sBPF version, and loaded `.text`/`.rodata` hashes, never accepting binary tampering.
pub(crate) fn verify_program_lenient(
    snapshot: &Snapshot,
    version: &ProgramVersion,
    lenient_features: &SVMFeatureSet,
) -> Result<(), AdapterError> {
    let observed = &snapshot.observation;
    if clock(&snapshot.accounts, observed.slot)?.unix_timestamp != observed.unix_timestamp {
        return Err(AdapterError::InvalidState(
            "clock timestamp mismatch".into(),
        ));
    }
    let account = |key| {
        snapshot
            .accounts
            .iter()
            .find(|(address, _)| *address == key)
            .map(|(_, account)| account)
            .ok_or(AdapterError::InsufficientEvidence)
    };
    let program = account(version.program_id)?;
    if program.owner != bpf_loader_upgradeable::id() {
        return Err(AdapterError::UnsupportedVersion);
    }
    if program.lamports == 0
        || !program.executable
        || program.data.len() != UpgradeableLoaderState::size_of_program()
    {
        return Err(AdapterError::InvalidState("loader program account".into()));
    }
    let UpgradeableLoaderState::Program {
        programdata_address,
    } = bincode::deserialize(&program.data)
        .map_err(|_| AdapterError::InvalidState("loader program data".into()))?
    else {
        return Err(AdapterError::InvalidState("loader program state".into()));
    };
    if programdata_address != get_program_data_address(&version.program_id) {
        return Err(AdapterError::InvalidState(
            "loader programdata address".into(),
        ));
    }
    let data = account(programdata_address)?;
    let offset = UpgradeableLoaderState::size_of_programdata_metadata();
    if data.lamports == 0
        || data.owner != bpf_loader_upgradeable::id()
        || data.executable
        || data.data.len() <= offset
    {
        return Err(AdapterError::InvalidState(
            "loader programdata account".into(),
        ));
    }
    let UpgradeableLoaderState::ProgramData { slot, .. } =
        bincode::deserialize(&data.data[..offset])
            .map_err(|_| AdapterError::InvalidState("loader programdata metadata".into()))?
    else {
        return Err(AdapterError::InvalidState(
            "loader programdata state".into(),
        ));
    };
    let raw_elf_hash = format!("sha256:{:x}", Sha256::digest(&data.data[offset..]));
    if slot >= observed.slot
        || version.deployment != format!("solana:loader-v3:{programdata_address}:{slot}")
        || version.version != raw_elf_hash
    {
        return Err(AdapterError::UnsupportedVersion);
    }
    let identity = executable_identity(&data.data[offset..], lenient_features)
        .map_err(|_| AdapterError::UnsupportedVersion)?;
    let evidence = version
        .executable
        .as_ref()
        .ok_or(AdapterError::InsufficientEvidence)?;
    if evidence.programdata_address != programdata_address
        || evidence.observed_slot > observed.slot
        || observed.slot < version.supported_from_slot
        || observed.slot >= version.supported_until_slot_exclusive
        || evidence.identity.raw_elf_hash != identity.raw_elf_hash
        || evidence.identity.sbpf_version != identity.sbpf_version
        || evidence.identity.loaded_text_hash != identity.loaded_text_hash
        || evidence.identity.loaded_ro_hash != identity.loaded_ro_hash
    {
        return Err(AdapterError::UnsupportedVersion);
    }
    Ok(())
}

/// Check whether a single compiled authorization in `record` has a strictly revocable action.
pub fn is_revocable(record: &Record, authorization: &arm::Authorization) -> bool {
    if authorization.observability != arm::Observability::Exact {
        return false;
    }
    let source: Pubkey = match authorization.native_context.protocol.as_str() {
        "spl-token" | "token-2022" => {
            if authorization.resource.namespace != "solana:token-account" {
                return false;
            }
            let Ok(key) = authorization.resource.id.parse() else {
                return false;
            };
            key
        }
        "subscriptions" => {
            if matches!(authorization.authority_kind, AuthorityKind::Direct) {
                return false;
            }
            let Some(delegation_str) = authorization.id.split(':').nth(1) else {
                return false;
            };
            let Ok(key) = delegation_str.parse() else {
                return false;
            };
            key
        }
        _ => return false,
    };
    let Ok(token) = Token::of(&record.snapshot.targets, source) else {
        return false;
    };
    let Ok((ctx, ver)) = token.context(&record.snapshot, &record.versions, &record.id) else {
        return false;
    };
    token
        .action(&record.snapshot, (&ctx, &ver), source, Kind::Revoke)
        .is_ok()
}

const ASSOCIATED_TOKEN_PROGRAM_ID: Pubkey =
    solana_pubkey::pubkey!("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
const SUBSCRIPTIONS_DELEGATOR_OFFSET: usize = 3;
const SQUADS_SPENDING_LIMIT_DISC: [u8; 8] = [10, 201, 27, 160, 218, 195, 222, 152];
const MAX_TARGETS_PER_SCOPE: usize = 25;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InspectedAuthorization {
    pub authorization: arm::Authorization,
    pub state_version: String,
    pub scope_id: String,
    pub plain_summary: String,
    pub allowance_label: String,
    pub status_label: crate::summary::StatusLabel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exposure: Option<String>,
    pub revocable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program_identity: Option<cataloger::executable::ExecutableIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub market: Option<crate::market::AuthorityMarketExposure>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UnverifiedAuthority {
    pub source: String,
    pub protocol: String,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delegate: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delegated_amount: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decimals: Option<u8>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InspectionCoverage {
    pub complete: bool,
    pub protocols_checked: Vec<String>,
    pub scopes_observed: usize,
    pub targets_discovered: usize,
    pub targets_verified: usize,
    pub targets_unverified: usize,
    pub unread_accounts: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StakeBunkerView {
    pub stake_account: String,
    pub posture: String,
    pub staker: String,
    pub withdrawer: String,
    pub custodian: String,
    pub delegated_lamports: u64,
    pub lockup_in_force: bool,
    pub lockup_unix_timestamp: i64,
    pub lockup_epoch: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seconds_remaining: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub epochs_remaining: Option<u64>,
    pub custodian_is_eoa: bool,
    pub reasons: Vec<String>,
}

impl From<stake::BunkerAssessment> for StakeBunkerView {
    fn from(a: stake::BunkerAssessment) -> Self {
        Self {
            stake_account: a.stake_account.to_string(),
            posture: a.posture.as_str().into(),
            staker: a.staker.to_string(),
            withdrawer: a.withdrawer.to_string(),
            custodian: a.custodian.to_string(),
            delegated_lamports: a.delegated_lamports,
            lockup_in_force: a.lockup_in_force,
            lockup_unix_timestamp: a.lockup_unix_timestamp,
            lockup_epoch: a.lockup_epoch,
            seconds_remaining: a.seconds_remaining,
            epochs_remaining: a.epochs_remaining,
            custodian_is_eoa: a.custodian_is_eoa,
            reasons: a.reasons,
        }
    }
}

fn default_market_status() -> String {
    "unavailable".into()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WalletInspection {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
    pub state_versions: Vec<String>,
    pub cluster: String,
    pub slot: u64,
    pub unix_timestamp: i64,
    pub coverage: InspectionCoverage,
    pub runtime_warnings: Vec<String>,
    pub authorizations: Vec<InspectedAuthorization>,
    pub unverified: Vec<UnverifiedAuthority>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stake_postures: Vec<StakeBunkerView>,
    #[serde(default = "default_market_status")]
    pub market_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub economy_summary: Option<crate::market::EconomySummary>,
}

struct DiscoveredTarget {
    target: Target,
    witnesses: Vec<Pubkey>,
    source: Pubkey,
    protocol: String,
    reported_delegate: Option<String>,
    reported_mint: Option<String>,
    reported_amount: Option<String>,
    decimals: Option<u8>,
}

fn read_pubkey(data: &[u8], offset: usize) -> Option<Pubkey> {
    let slice = data.get(offset..offset + 32)?;
    Some(Pubkey::new_from_array(slice.try_into().ok()?))
}

async fn get_token_accounts_by_owner(
    client: &RpcClient,
    owner: Pubkey,
    program_id: Pubkey,
) -> Result<Vec<(Pubkey, Account)>, Error> {
    let response: Response<Vec<solana_rpc_client_api::response::RpcKeyedAccount>> = client
        .send(
            RpcRequest::GetTokenAccountsByOwner,
            serde_json::json!([
                owner.to_string(),
                { "programId": program_id.to_string() },
                {
                    "encoding": "base64",
                    "commitment": client.commitment().commitment.to_string(),
                }
            ]),
        )
        .await?;
    let mut out = Vec::with_capacity(response.value.len());
    for keyed in response.value {
        let Ok(key) = keyed.pubkey.parse::<Pubkey>() else {
            continue;
        };
        if let Some(account) = keyed.account.to_account() {
            out.push((key, account));
        }
    }
    Ok(out)
}

async fn get_program_accounts_filtered(
    client: &RpcClient,
    program_id: Pubkey,
    filters: Vec<serde_json::Value>,
) -> Result<Vec<(Pubkey, Account)>, Error> {
    let response: Vec<solana_rpc_client_api::response::RpcKeyedAccount> = client
        .send(
            RpcRequest::GetProgramAccounts,
            serde_json::json!([
                program_id.to_string(),
                {
                    "encoding": "base64",
                    "commitment": client.commitment().commitment.to_string(),
                    "filters": filters,
                }
            ]),
        )
        .await?;
    let mut out = Vec::with_capacity(response.len());
    for keyed in response {
        let Ok(key) = keyed.pubkey.parse::<Pubkey>() else {
            continue;
        };
        if let Some(account) = keyed.account.to_account() {
            out.push((key, account));
        }
    }
    Ok(out)
}

async fn fetch_accounts_chunked(
    client: &RpcClient,
    keys: &[Pubkey],
) -> Result<BTreeMap<Pubkey, Account>, Error> {
    let mut map = BTreeMap::new();
    for chunk in keys.chunks(100) {
        let resp = client
            .get_multiple_ui_accounts_with_config(
                chunk,
                RpcAccountInfoConfig {
                    encoding: Some(UiAccountEncoding::Base64),
                    commitment: Some(client.commitment()),
                    ..Default::default()
                },
            )
            .await?;
        for (key, value) in chunk.iter().zip(resp.value) {
            if let Some(acc) = value.and_then(|v| v.to_account()) {
                map.insert(*key, acc);
            }
        }
    }
    Ok(map)
}

fn mint_decimals_and_perm(account: &Account) -> (Option<u8>, Option<Pubkey>) {
    if account.owner == spl_token_interface::id() {
        if let Ok(mint) =
            <spl_token_interface::state::Mint as solana_program_pack::Pack>::unpack(&account.data)
        {
            return (Some(mint.decimals), None);
        }
    } else if account.owner == spl_token_2022_interface::id()
        && let Ok(mint) = StateWithExtensions::<spl_token_2022_interface::state::Mint>::unpack(
            &account.data,
        )
    {
        use spl_token_2022_interface::extension::{
            BaseStateWithExtensions, permanent_delegate::PermanentDelegate,
        };
        let perm = mint
            .get_extension::<PermanentDelegate>()
            .ok()
            .and_then(|ext| Option::<Pubkey>::from(ext.delegate));
        return (Some(mint.base.decimals), perm);
    }
    (None, None)
}

fn chunk_targets(items: Vec<DiscoveredTarget>) -> Vec<Vec<DiscoveredTarget>> {
    let mut chunks: Vec<Vec<DiscoveredTarget>> = Vec::new();
    let mut current: Vec<DiscoveredTarget> = Vec::new();
    let mut current_keys: BTreeSet<Pubkey> = BTreeSet::new();
    // Reserve space for clock + up to 4 programs + 4 programdata + event authority = 10 keys.
    const MAX_KEYS_PER_CHUNK: usize = 85;

    for item in items {
        let mut needed: BTreeSet<Pubkey> = item.witnesses.iter().copied().collect();
        needed.insert(item.source);
        match &item.target {
            Target::Token2022Delegate { mint, .. } => {
                needed.insert(*mint);
            }
            Target::Subscription {
                delegation,
                authority,
                source,
                mint,
                plan,
            } => {
                needed.extend([*delegation, *authority, *source, *mint]);
                needed.extend(*plan);
            }
            Target::SquadsSpendingLimit {
                spending_limit,
                multisig,
            } => {
                needed.extend([*spending_limit, *multisig]);
            }
            Target::StakeAccount { stake } => {
                needed.insert(*stake);
            }
            Target::SwigWallet { swig } => {
                needed.insert(*swig);
            }
            _ => {}
        }
        let added = needed.difference(&current_keys).count();
        if !current.is_empty()
            && (current.len() >= MAX_TARGETS_PER_SCOPE
                || current_keys.len() + added > MAX_KEYS_PER_CHUNK)
        {
            chunks.push(current);
            current = Vec::new();
            current_keys.clear();
        }
        current_keys.extend(needed);
        current.push(item);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn resolve_program_identity(
    versions: &[ProgramVersion],
    protocol: &str,
) -> Option<cataloger::executable::ExecutableIdentity> {
    versions
        .iter()
        .find(|v| v.adapter.protocol == protocol)
        .and_then(|v| v.executable.as_ref().map(|e| e.identity.clone()))
}

fn evaluate_chunk(
    record: &Record,
    catalog: &Catalog,
    owner: Pubkey,
    chunk: &[DiscoveredTarget],
    balances: &BTreeMap<Pubkey, (u64, Option<u8>)>,
    runtime_warnings: &mut Vec<String>,
) -> (Vec<InspectedAuthorization>, Vec<UnverifiedAuthority>) {
    let mut strict_compiled = matches!(record.projection, crate::Projection::Compiled { .. });
    let mut authorizations_out = Vec::new();
    let mut unverified_out = Vec::new();

    let (versions_used, grants, failure_projection): (
        Vec<ProgramVersion>,
        Option<Vec<arm::Authorization>>,
        Option<crate::Projection>,
    ) = match &record.projection {
        crate::Projection::Compiled { authorizations } => {
            (record.versions.clone(), Some(authorizations.clone()), None)
        }
        _ => {
            // Check whether failure was solely due to an unknown newly activated Agave feature.
            if let Some(features) = &record.snapshot.features
                && matches!(
                    features.runtime(record.snapshot.observation.slot),
                    Err(Error::InvalidObservation(
                        "feature unknown to the pinned runtime"
                    ))
                )
                && let Ok((lenient_svm, warnings)) =
                    features.runtime_lenient(record.snapshot.observation.slot)
            {
                for w in warnings {
                    if !runtime_warnings.contains(&w) {
                        runtime_warnings.push(w);
                    }
                }
                let (v, proj) =
                    crate::compile_lenient(&record.snapshot, catalog, &record.id, &lenient_svm);
                strict_compiled = false;
                match proj {
                    crate::Projection::Compiled { authorizations } => (v, Some(authorizations), None),
                    other => (v, None, Some(other)),
                }
            } else {
                (record.versions.clone(), None, None)
            }
        }
    };

    if let Some(grants) = grants {
        let scope_id = record.snapshot.scope_id().unwrap_or_default();
        for grant in grants {
            let revocable = strict_compiled && is_revocable(record, &grant);
            let source_key = grant.resource.id.parse::<Pubkey>().ok();
            let (bal, dec) = source_key
                .and_then(|k| balances.get(&k).copied())
                .unwrap_or((0, None));
            let bal_opt = source_key.and_then(|k| balances.get(&k).map(|(b, _)| *b));
            let token_meta = dec.map(|d| crate::summary::TokenMeta {
                symbol: None,
                name: None,
                verified: false,
                decimals: Some(d),
            });
            let facts = crate::summary::Facts {
                viewer: Some(owner.to_string()),
                yours: false,
                token: token_meta,
                delegate: None,
                now: Some(record.snapshot.observation.unix_timestamp),
                then: false,
            };
            let summary = crate::summary::summarize_authorization(
                &grant,
                &facts,
                bal_opt.or(if bal > 0 { Some(bal) } else { None }),
            );
            let program_identity =
                resolve_program_identity(&versions_used, &grant.native_context.protocol);
            authorizations_out.push(InspectedAuthorization {
                authorization: grant,
                state_version: record.id.clone(),
                scope_id: scope_id.clone(),
                plain_summary: summary.plain_summary,
                allowance_label: summary.allowance_label,
                status_label: summary.status_label,
                exposure: summary.exposure,
                revocable,
                program_identity,
                market: None,
            });
        }
    } else {
        let failed = failure_projection.as_ref().unwrap_or(&record.projection);
        let reason = match failed {
            crate::Projection::Unsupported { reason }
            | crate::Projection::Incomplete { reason }
            | crate::Projection::Invalid { reason } => reason.clone(),
            crate::Projection::Compiled { .. } => "unverified".into(),
        };
        for item in chunk {
            unverified_out.push(UnverifiedAuthority {
                source: item.source.to_string(),
                protocol: item.protocol.clone(),
                reason: reason.clone(),
                delegate: item.reported_delegate.clone(),
                mint: item.reported_mint.clone(),
                delegated_amount: item.reported_amount.clone(),
                decimals: item.decimals,
            });
        }
    }

    (authorizations_out, unverified_out)
}

/// In-process wallet discovery, compilation, and plain-language summarization across
/// SPL Token, Token-2022, Subscriptions, Squads V4, and Stake over a shared `Arc<RpcClient>`.
pub async fn observe_wallet_in_process(
    client: &Arc<RpcClient>,
    journal: &Journal,
    feature_cache: &crate::features::FeatureCache,
    catalog: &Catalog,
    owner: Pubkey,
    protocols: &[String],
) -> Result<WalletInspection, Error> {
    let (inspection, _) = observe_wallet_with_balances(
        client,
        journal,
        feature_cache,
        catalog,
        owner,
        protocols,
    )
    .await?;
    Ok(inspection)
}

/// Same as `observe_wallet_in_process`, also returning discovered token account balances
/// (`source_pubkey -> (raw_amount, decimals, Some(mint))`) for off-record USD market enrichment.
pub async fn observe_wallet_with_balances(
    client: &Arc<RpcClient>,
    journal: &Journal,
    feature_cache: &crate::features::FeatureCache,
    catalog: &Catalog,
    owner: Pubkey,
    protocols: &[String],
) -> Result<(WalletInspection, BTreeMap<String, (u64, Option<u8>, Option<String>)>), Error> {
    if !client.commitment().is_finalized() {
        return Err(Error::InvalidObservation("finalized commitment required"));
    }
    let want_all = protocols.is_empty();
    let want = |name: &str| want_all || protocols.iter().any(|p| p == name);
    let want_spl = want("spl-token");
    let want_t22 = want("token-2022");
    let want_subs = want("subscriptions");
    let want_squads = want("squads-v4");
    let want_stake = want("stake");

    let mut protocols_checked = Vec::new();
    if want_spl {
        protocols_checked.push("spl-token".into());
    }
    if want_t22 {
        protocols_checked.push("token-2022".into());
    }
    if want_subs {
        protocols_checked.push("subscriptions".into());
    }
    if want_squads {
        protocols_checked.push("squads-v4".into());
    }
    if want_stake {
        protocols_checked.push("stake".into());
    }
    let want_swig = protocols
        .iter()
        .any(|p| matches!(p.to_ascii_lowercase().as_str(), "swig" | "swig-wallet"));
    if want_swig {
        protocols_checked.push("swig".into());
    }

    let spl_fut = async {
        if want_spl {
            get_token_accounts_by_owner(client, owner, spl_token_interface::id()).await
        } else {
            Ok(Vec::new())
        }
    };
    let t22_fut = async {
        if want_t22 {
            get_token_accounts_by_owner(client, owner, spl_token_2022_interface::id()).await
        } else {
            Ok(Vec::new())
        }
    };
    let subs_fut = async {
        if want_subs {
            get_program_accounts_filtered(
                client,
                subscriptions::DelegationAdapter.protocol().program_id,
                vec![serde_json::json!({
                    "memcmp": {
                        "offset": SUBSCRIPTIONS_DELEGATOR_OFFSET,
                        "bytes": owner.to_string(),
                    }
                })],
            )
            .await
        } else {
            Ok(Vec::new())
        }
    };
    let squads_fut = async {
        if want_squads {
            let disc = bs58::encode(SQUADS_SPENDING_LIMIT_DISC).into_string();
            get_program_accounts_filtered(
                client,
                squads::PROGRAM_ID,
                vec![
                    serde_json::json!({ "memcmp": { "offset": 0, "bytes": disc } }),
                    serde_json::json!({ "memcmp": { "offset": 8, "bytes": owner.to_string() } }),
                ],
            )
            .await
        } else {
            Ok(Vec::new())
        }
    };

    let stake_staker_fut = async {
        if want_stake {
            get_program_accounts_filtered(
                client,
                stake::PROGRAM_ID,
                vec![
                    serde_json::json!({ "dataSize": stake::STAKE_ACCOUNT_SIZE }),
                    serde_json::json!({
                        "memcmp": {
                            "offset": stake::STAKER_OFFSET,
                            "bytes": owner.to_string(),
                        }
                    }),
                ],
            )
            .await
        } else {
            Ok(Vec::new())
        }
    };
    let stake_withdrawer_fut = async {
        if want_stake {
            get_program_accounts_filtered(
                client,
                stake::PROGRAM_ID,
                vec![
                    serde_json::json!({ "dataSize": stake::STAKE_ACCOUNT_SIZE }),
                    serde_json::json!({
                        "memcmp": {
                            "offset": stake::WITHDRAWER_OFFSET,
                            "bytes": owner.to_string(),
                        }
                    }),
                ],
            )
            .await
        } else {
            Ok(Vec::new())
        }
    };
    let stake_custodian_fut = async {
        if want_stake {
            get_program_accounts_filtered(
                client,
                stake::PROGRAM_ID,
                vec![
                    serde_json::json!({ "dataSize": stake::STAKE_ACCOUNT_SIZE }),
                    serde_json::json!({
                        "memcmp": {
                            "offset": stake::CUSTODIAN_OFFSET,
                            "bytes": owner.to_string(),
                        }
                    }),
                ],
            )
            .await
        } else {
            Ok(Vec::new())
        }
    };

    let swig_fut = async {
        if want_swig {
            let direct = client
                .get_account_with_commitment(&owner, client.commitment())
                .await
                .ok()
                .and_then(|r| r.value)
                .filter(|acc| acc.owner == swig::PROGRAM_ID);
            if let Some(acc) = direct {
                Ok(vec![(owner, acc)])
            } else {
                let disc = bs58::encode([1u8]).into_string();
                get_program_accounts_filtered(
                    client,
                    swig::PROGRAM_ID,
                    vec![serde_json::json!({
                        "memcmp": { "offset": 0, "bytes": disc }
                    })],
                )
                .await
            }
        } else {
            Ok(Vec::new())
        }
    };

    let (
        genesis_res,
        spl_res,
        t22_res,
        subs_res,
        squads_res,
        stake_staker_res,
        stake_withdrawer_res,
        stake_custodian_res,
        swig_res,
    ) = tokio::join!(
        client.get_genesis_hash(),
        spl_fut,
        t22_fut,
        subs_fut,
        squads_fut,
        stake_staker_fut,
        stake_withdrawer_fut,
        stake_custodian_fut,
        swig_fut
    );
    let cluster = genesis_res?.to_string();

    let mut unread_accounts = 0usize;
    let mut discovered: Vec<DiscoveredTarget> = Vec::new();
    let mut balances: BTreeMap<Pubkey, (u64, Option<u8>)> = BTreeMap::new();
    let mut balance_mints: BTreeMap<Pubkey, Pubkey> = BTreeMap::new();
    let mut mints_to_fetch: BTreeSet<Pubkey> = BTreeSet::new();

    // 1. SPL Token accounts with active delegates.
    match spl_res {
        Ok(accounts) => {
            for (pubkey, account) in accounts {
                match <spl_token_interface::state::Account as solana_program_pack::Pack>::unpack(
                    &account.data,
                ) {
                    Ok(parsed) => {
                        balances.insert(pubkey, (parsed.amount, None));
                        balance_mints.insert(pubkey, parsed.mint);
                        if let Some(delegate) = Option::<Pubkey>::from(parsed.delegate) {
                            mints_to_fetch.insert(parsed.mint);
                            discovered.push(DiscoveredTarget {
                                target: Target::SplDelegate { source: pubkey },
                                witnesses: vec![parsed.owner, delegate],
                                source: pubkey,
                                protocol: "spl-token".into(),
                                reported_delegate: Some(delegate.to_string()),
                                reported_mint: Some(parsed.mint.to_string()),
                                reported_amount: Some(parsed.delegated_amount.to_string()),
                                decimals: None,
                            });
                        }
                    }
                    Err(_) => unread_accounts += 1,
                }
            }
        }
        Err(_) => unread_accounts += 1,
    }

    // 2. Token-2022 accounts (check delegates AND permanent delegates on their mints).
    let mut t22_candidates: Vec<(Pubkey, TokenAccount)> = Vec::new();
    match t22_res {
        Ok(accounts) => {
            for (pubkey, account) in accounts {
                match StateWithExtensions::<TokenAccount>::unpack(&account.data) {
                    Ok(parsed) => {
                        balances.insert(pubkey, (parsed.base.amount, None));
                        balance_mints.insert(pubkey, parsed.base.mint);
                        mints_to_fetch.insert(parsed.base.mint);
                        t22_candidates.push((pubkey, parsed.base));
                    }
                    Err(_) => unread_accounts += 1,
                }
            }
        }
        Err(_) => unread_accounts += 1,
    }

    // 3. Subscriptions delegations.
    struct SubCand {
        delegation: Pubkey,
        delegator: Pubkey,
        delegatee: Pubkey,
        payer: Pubkey,
        plan: Option<Pubkey>,
        mint: Option<Pubkey>,
        amount: u64,
    }
    let mut sub_cands = Vec::new();
    let mut plan_keys_to_fetch: BTreeSet<Pubkey> = BTreeSet::new();
    match subs_res {
        Ok(accounts) => {
            for (pubkey, account) in accounts {
                let data = &account.data;
                let supported = data.len() >= 99
                    && data[1] == 1
                    && ((data[0] == 2 && data.len() == 187)
                        || (data[0] == 3 && data.len() == 211)
                        || (data[0] == 4 && data.len() == 155));
                if !supported {
                    unread_accounts += 1;
                    continue;
                }
                let (Some(delegator), Some(delegatee), Some(payer)) = (
                    read_pubkey(data, 3),
                    read_pubkey(data, 35),
                    read_pubkey(data, 67),
                ) else {
                    unread_accounts += 1;
                    continue;
                };
                if delegator != owner {
                    continue;
                }
                match data[0] {
                    2 => {
                        let mint = read_pubkey(data, 139);
                        let amount = u64::from_le_bytes(data[171..179].try_into().unwrap());
                        if let Some(m) = mint {
                            mints_to_fetch.insert(m);
                        }
                        sub_cands.push(SubCand {
                            delegation: pubkey,
                            delegator,
                            delegatee,
                            payer,
                            plan: None,
                            mint,
                            amount,
                        });
                    }
                    3 => {
                        let mint = read_pubkey(data, 139);
                        let amount = u64::from_le_bytes(data[195..203].try_into().unwrap());
                        if let Some(m) = mint {
                            mints_to_fetch.insert(m);
                        }
                        sub_cands.push(SubCand {
                            delegation: pubkey,
                            delegator,
                            delegatee,
                            payer,
                            plan: None,
                            mint,
                            amount,
                        });
                    }
                    4 => {
                        let amount = u64::from_le_bytes(data[107..115].try_into().unwrap());
                        plan_keys_to_fetch.insert(delegatee);
                        sub_cands.push(SubCand {
                            delegation: pubkey,
                            delegator,
                            delegatee,
                            payer,
                            plan: Some(delegatee),
                            mint: None,
                            amount,
                        });
                    }
                    _ => {}
                }
            }
        }
        Err(_) => unread_accounts += 1,
    }

    // Fetch subscription plans if needed.
    let plan_map = if !plan_keys_to_fetch.is_empty() {
        let keys: Vec<Pubkey> = plan_keys_to_fetch.into_iter().collect();
        fetch_accounts_chunked(client, &keys)
            .await
            .unwrap_or_default()
    } else {
        BTreeMap::new()
    };

    for cand in &mut sub_cands {
        if let Some(plan_key) = cand.plan
            && let Some(plan_acc) = plan_map.get(&plan_key)
            && plan_acc.data.len() == 491
            && plan_acc.data[0] == 1
            && let Some(mint) = read_pubkey(&plan_acc.data, 43)
        {
            cand.mint = Some(mint);
            mints_to_fetch.insert(mint);
        }
    }

    // Fetch all referenced mints once to read decimals, token program owner, and permanent delegates.
    let mint_map = if !mints_to_fetch.is_empty() {
        let keys: Vec<Pubkey> = mints_to_fetch.into_iter().collect();
        fetch_accounts_chunked(client, &keys)
            .await
            .unwrap_or_default()
    } else {
        BTreeMap::new()
    };

    // Update decimals on SPL discovered targets & balance map.
    for item in &mut discovered {
        if let Some(mint_str) = &item.reported_mint
            && let Ok(mint_key) = mint_str.parse::<Pubkey>()
            && let Some(mint_acc) = mint_map.get(&mint_key)
        {
            let (dec, _) = mint_decimals_and_perm(mint_acc);
            item.decimals = dec;
            if let Some(entry) = balances.get_mut(&item.source) {
                entry.1 = dec;
            }
        }
    }

    // Add Token-2022 discovered targets (active delegate OR mint permanent delegate).
    for (pubkey, base) in t22_candidates {
        let (dec, perm) = mint_map
            .get(&base.mint)
            .map(mint_decimals_and_perm)
            .unwrap_or((None, None));
        if let Some(entry) = balances.get_mut(&pubkey) {
            entry.1 = dec;
        }
        let delegate = Option::<Pubkey>::from(base.delegate);
        if delegate.is_none() && perm.is_none() {
            continue;
        }
        let mut witnesses = vec![base.owner];
        if let Some(d) = delegate {
            witnesses.push(d);
        }
        if let Some(p) = perm {
            witnesses.push(p);
        }
        discovered.push(DiscoveredTarget {
            target: Target::Token2022Delegate {
                source: pubkey,
                mint: base.mint,
            },
            witnesses,
            source: pubkey,
            protocol: "token-2022".into(),
            reported_delegate: delegate.or(perm).map(|k| k.to_string()),
            reported_mint: Some(base.mint.to_string()),
            reported_amount: Some(base.delegated_amount.to_string()),
            decimals: dec,
        });
    }

    // Add Subscriptions discovered targets.
    let subs_prog = subscriptions::DelegationAdapter.protocol().program_id;
    for cand in sub_cands {
        let Some(mint) = cand.mint else {
            unread_accounts += 1;
            continue;
        };
        let Some(mint_acc) = mint_map.get(&mint) else {
            unread_accounts += 1;
            continue;
        };
        let token_program = mint_acc.owner;
        let (dec, _) = mint_decimals_and_perm(mint_acc);
        let (authority, _) = Pubkey::find_program_address(
            &[b"SubscriptionAuthority", cand.delegator.as_ref(), mint.as_ref()],
            &subs_prog,
        );
        let (source, _) = Pubkey::find_program_address(
            &[cand.delegator.as_ref(), token_program.as_ref(), mint.as_ref()],
            &ASSOCIATED_TOKEN_PROGRAM_ID,
        );
        let mut witnesses = vec![cand.delegator, cand.payer];
        if let Some(plan_key) = cand.plan
            && let Some(plan_acc) = plan_map.get(&plan_key)
            && plan_acc.data.len() == 491
        {
            if let Some(plan_owner) = read_pubkey(&plan_acc.data, 1) {
                witnesses.push(plan_owner);
            }
            for i in 0..4 {
                if let Some(puller) = read_pubkey(&plan_acc.data, 235 + i * 32)
                    && puller != Pubkey::default()
                {
                    witnesses.push(puller);
                }
            }
        } else {
            witnesses.push(cand.delegatee);
        }
        discovered.push(DiscoveredTarget {
            target: Target::Subscription {
                delegation: cand.delegation,
                authority,
                source,
                mint,
                plan: cand.plan,
            },
            witnesses,
            source: cand.delegation,
            protocol: "subscriptions".into(),
            reported_delegate: Some(cand.delegatee.to_string()),
            reported_mint: Some(mint.to_string()),
            reported_amount: Some(cand.amount.to_string()),
            decimals: dec,
        });
    }

    // 4. Squads V4 spending limits for this multisig.
    match squads_res {
        Ok(accounts) => {
            for (pubkey, account) in accounts {
                if account.data.len() >= 105
                    && account.data[..8] == SQUADS_SPENDING_LIMIT_DISC
                    && let Some(multisig) = read_pubkey(&account.data, 8)
                {
                    let mint = read_pubkey(&account.data, 73);
                    let amount = u64::from_le_bytes(account.data[105..113].try_into().unwrap_or([0; 8]));
                    discovered.push(DiscoveredTarget {
                        target: Target::SquadsSpendingLimit {
                            spending_limit: pubkey,
                            multisig,
                        },
                        witnesses: vec![multisig],
                        source: pubkey,
                        protocol: "squads-v4".into(),
                        reported_delegate: None,
                        reported_mint: mint.map(|m| m.to_string()),
                        reported_amount: Some(amount.to_string()),
                        decimals: None,
                    });
                }
            }
        }
        Err(_) => unread_accounts += 1,
    }

    // 5. Native Stake Accounts discovered across staker (12), withdrawer (44), and custodian (92).
    let mut stake_accounts: BTreeMap<Pubkey, Account> = BTreeMap::new();
    for res in [stake_staker_res, stake_withdrawer_res, stake_custodian_res] {
        match res {
            Ok(accounts) => {
                for (pubkey, account) in accounts {
                    stake_accounts.entry(pubkey).or_insert(account);
                }
            }
            Err(_) => unread_accounts += 1,
        }
    }
    for (stake_pubkey, account) in stake_accounts {
        match stake::decode_account(&account) {
            Ok(stake::DecodedStakeState::Active(meta)) => {
                let mut witnesses = vec![meta.withdrawer];
                if meta.lockup.custodian != Pubkey::default()
                    && !witnesses.contains(&meta.lockup.custodian)
                {
                    witnesses.push(meta.lockup.custodian);
                }
                let lamports = meta
                    .delegation
                    .as_ref()
                    .map_or(account.lamports, |d| d.stake);
                discovered.push(DiscoveredTarget {
                    target: Target::StakeAccount {
                        stake: stake_pubkey,
                    },
                    witnesses,
                    source: stake_pubkey,
                    protocol: "stake".into(),
                    reported_delegate: Some(meta.withdrawer.to_string()),
                    reported_mint: None,
                    reported_amount: Some(lamports.to_string()),
                    decimals: Some(9),
                });
            }
            Ok(stake::DecodedStakeState::Uninitialized) => {}
            Err(_) => unread_accounts += 1,
        }
    }

    if let Ok(swig_accounts) = swig_res {
        for (swig_pubkey, account) in swig_accounts {
            if let Ok(Some(decoded)) = swig::decode_account(swig_pubkey, &account)
                && (swig_pubkey == owner || swig::wallet_references_key(&decoded, &owner))
            {
                discovered.push(DiscoveredTarget {
                    target: Target::SwigWallet { swig: swig_pubkey },
                    witnesses: Vec::new(),
                    source: swig_pubkey,
                    protocol: "swig".into(),
                    reported_delegate: None,
                    reported_mint: None,
                    reported_amount: None,
                    decimals: None,
                });
            }
        }
    }

    let targets_discovered = discovered.len();
    let mut runtime_warnings = Vec::new();
    let mut authorizations = Vec::new();
    let mut unverified = Vec::new();
    let mut stake_postures: Vec<StakeBunkerView> = Vec::new();
    let mut state_versions = Vec::new();
    let mut primary_scope_id: Option<String> = None;
    let mut observed_slot = 0u64;
    let mut observed_unix_timestamp = 0i64;
    let mut scopes_observed = 0usize;

    if discovered.is_empty() {
        // Still anchor the empty wallet check to a finalized Clock + epoch feature set.
        let resp = client
            .get_multiple_ui_accounts_with_config(
                &[sysvar::clock::id()],
                RpcAccountInfoConfig {
                    encoding: Some(UiAccountEncoding::Base64),
                    commitment: Some(client.commitment()),
                    ..Default::default()
                },
            )
            .await?;
        let clock_account = resp
            .value
            .into_iter()
            .next()
            .flatten()
            .and_then(|v| v.to_account())
            .ok_or(Error::InvalidObservation("missing clock account"))?;
        let clk = clock(&[(sysvar::clock::id(), clock_account)], resp.context.slot)
            .map_err(|_| Error::InvalidObservation("invalid bank clock"))?;
        observed_slot = clk.slot;
        observed_unix_timestamp = clk.unix_timestamp;
        let features = feature_cache
            .observe_for_epoch(client, journal, &cluster, clk.slot, clk.epoch)
            .await?;
        if let Err(Error::InvalidObservation("feature unknown to the pinned runtime")) =
            features.runtime(clk.slot)
            && let Ok((_, warnings)) = features.runtime_lenient(clk.slot)
        {
            runtime_warnings.extend(warnings);
        }
    } else {
        // Partition targets into catalogued (verifiable) vs uncatalogued so one uncatalogued
        // protocol never prevents compiling verified targets in the same chunk.
        let mut verifiable = Vec::new();
        for item in discovered {
            let prog = match &item.target {
                Target::SplDelegate { .. } | Target::SplMint { .. } | Target::SplClose { .. } => {
                    spl::DelegateAdapter.protocol().program_id
                }
                Target::Token2022Delegate { .. } => token2022::Token2022Adapter.protocol().program_id,
                Target::Subscription { .. } => subscriptions::DelegationAdapter.protocol().program_id,
                Target::SquadsSpendingLimit { .. } => squads::PROGRAM_ID,
                Target::StakeAccount { .. } => stake::PROGRAM_ID,
                Target::SwigWallet { .. } => swig::PROGRAM_ID,
            };
            if catalog.knows(&cluster, &prog) {
                verifiable.push(item);
            } else {
                unverified.push(UnverifiedAuthority {
                    source: item.source.to_string(),
                    protocol: item.protocol,
                    reason: "UnsupportedVersion".into(),
                    delegate: item.reported_delegate,
                    mint: item.reported_mint,
                    delegated_amount: item.reported_amount,
                    decimals: item.decimals,
                });
            }
        }

        let chunks = chunk_targets(verifiable);
        for chunk in chunks {
            let witnesses: Vec<Pubkey> = chunk
                .iter()
                .flat_map(|item| item.witnesses.iter().copied())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let targets: Vec<Target> = chunk.iter().map(|item| item.target.clone()).collect();
            let scope = Scope {
                cluster: cluster.clone(),
                accounts: witnesses,
                targets,
                min_context_slot: None,
            };
            let snapshot =
                observe_catalogued_cached(client, journal, feature_cache, scope, catalog).await?;
            // Ensure Subscription source ATAs carry live token balances even when only `subscriptions`
            // was requested (without scanning `spl-token` / `token-2022`).
            for item in &chunk {
                if let Target::Subscription { source, mint, .. } = item.target
                    && !balances.contains_key(&source)
                    && let Some((_, acc)) = snapshot.accounts.iter().find(|(k, _)| *k == source)
                    && let Ok(parsed) = StateWithExtensions::<TokenAccount>::unpack(&acc.data)
                {
                    balances.insert(source, (parsed.base.amount, item.decimals));
                    balance_mints.insert(source, mint);
                }
            }
            observed_slot = observed_slot.max(snapshot.observation.slot);
            observed_unix_timestamp = snapshot.observation.unix_timestamp;
            scopes_observed += 1;
            let record = journal.ingest(snapshot.clone(), catalog).await?;
            let (mut auths, mut unv) = evaluate_chunk(
                &record,
                catalog,
                owner,
                &chunk,
                &balances,
                &mut runtime_warnings,
            );
            // If a multi-target chunk failed because one individual target had an unsupported
            // extension or malformed state, isolate the verifiable targets cleanly.
            if auths.is_empty() && !unv.is_empty() && chunk.len() > 1 {
                unv.clear();
                let mut good_targets = Vec::new();
                for item in &chunk {
                    let single = Snapshot {
                        observation: snapshot.observation.clone(),
                        accounts: snapshot.accounts.clone(),
                        targets: vec![item.target.clone()],
                        features: snapshot.features.clone(),
                    };
                    let single_rec = journal.ingest(single, catalog).await?;
                    let (mut sa, mut su) = evaluate_chunk(
                        &single_rec,
                        catalog,
                        owner,
                        std::slice::from_ref(item),
                        &balances,
                        &mut runtime_warnings,
                    );
                    if !sa.is_empty() || su.is_empty() {
                        good_targets.push(item.target.clone());
                        state_versions.push(single_rec.id.clone());
                        if primary_scope_id.is_none() {
                            primary_scope_id = single_rec.snapshot.scope_id().ok();
                        }
                        for assessment in crate::stake_bunker_assessments(
                            &single_rec.snapshot,
                            stake::DEFAULT_WARNING_WINDOW_SECONDS,
                            stake::DEFAULT_WARNING_WINDOW_EPOCHS,
                        ) {
                            stake_postures.push(assessment.into());
                        }
                        auths.append(&mut sa);
                    } else {
                        unv.append(&mut su);
                    }
                }
                let _ = good_targets;
            } else {
                state_versions.push(record.id.clone());
                if primary_scope_id.is_none() {
                    primary_scope_id = record.snapshot.scope_id().ok();
                }
                for assessment in crate::stake_bunker_assessments(
                    &record.snapshot,
                    stake::DEFAULT_WARNING_WINDOW_SECONDS,
                    stake::DEFAULT_WARNING_WINDOW_EPOCHS,
                ) {
                    stake_postures.push(assessment.into());
                }
            }
            authorizations.append(&mut auths);
            unverified.append(&mut unv);
        }
    }

    let targets_unverified = unverified.len();
    let targets_verified = targets_discovered.saturating_sub(targets_unverified);
    let state_version = state_versions.first().cloned();

    let source_balances: BTreeMap<String, (u64, Option<u8>, Option<String>)> = balances
        .into_iter()
        .map(|(pk, (amt, dec))| {
            let mint = balance_mints.get(&pk).map(|m| m.to_string());
            (pk.to_string(), (amt, dec, mint))
        })
        .collect();

    Ok((
        WalletInspection {
            state_version,
            scope_id: primary_scope_id,
            state_versions,
            cluster,
            slot: observed_slot,
            unix_timestamp: observed_unix_timestamp,
            coverage: InspectionCoverage {
                complete: unread_accounts == 0
                    && targets_unverified == 0
                    && runtime_warnings.is_empty(),
                protocols_checked,
                scopes_observed,
                targets_discovered,
                targets_verified,
                targets_unverified,
                unread_accounts,
            },
            runtime_warnings,
            authorizations,
            unverified,
            stake_postures,
            market_status: default_market_status(),
            economy_summary: None,
        },
        source_balances,
    ))
}
