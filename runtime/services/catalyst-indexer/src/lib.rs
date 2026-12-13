use arm::{
    AuthorityKind, Authorization, AuthorizationChange, EffectiveAuthorization, EvidenceBundle,
    NativeContext, Principal, Subject,
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::get,
};
use cataloger::{Catalog, ProgramVersion};
use catalyst_sdk::{self as sdk, Adapter, Context, spl, squads, stake, subscriptions, swig, token2022};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use solana_account::Account;
use solana_clock::Clock;
use solana_loader_v3_interface::state::UpgradeableLoaderState;
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use solana_rpc_client_api::response::{Response, RpcSimulateTransactionResult};
use solana_sdk_ids::{bpf_loader_upgradeable, sysvar};
use spl_token_interface::state::Account as TokenAccount;
use sqlx::{SqlitePool, sqlite::SqliteConnectOptions};
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    str::FromStr,
    time::Duration,
};

pub mod auth;
pub mod batch_revoke;
pub mod catalog_manager;
pub mod constants;
pub mod decoder;
pub mod events;
pub mod extractor;
pub mod features;
pub mod firewall;
pub mod history;
pub mod market;
pub mod ottersec;
pub mod rpc;
pub mod summary;
pub mod types;
pub mod v1;
pub mod x402;

/// The SDK is built from this repository, so its revision is the commit the runtime was built
/// from, marked dirty when the SDK or the permission model had uncommitted changes.
pub const SDK_REVISION: &str = env!("VELON_REVISION");
pub const RUNTIME_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Executable identity only. This does not assert RPC, journal or evidence freshness.
pub fn identity() -> serde_json::Value {
    serde_json::json!({"sdk_revision": SDK_REVISION, "runtime_version": RUNTIME_VERSION})
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Fixture,
    Finalized,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub cluster: String,
    pub bank: String,
    pub slot: u64,
    pub unix_timestamp: i64,
    pub origin: Origin,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Target {
    SplDelegate {
        source: Pubkey,
    },
    /// SPL Token mint authorities (mint / freeze / thaw).
    SplMint {
        mint: Pubkey,
    },
    /// SPL Token account close authority.
    SplClose {
        source: Pubkey,
    },
    /// A Token-2022 account's delegate; the mint is read for its extensions.
    Token2022Delegate {
        source: Pubkey,
        mint: Pubkey,
    },
    Subscription {
        delegation: Pubkey,
        authority: Pubkey,
        source: Pubkey,
        mint: Pubkey,
        plan: Option<Pubkey>,
    },
    /// A Squads V4 spending limit and its parent multisig account.
    SquadsSpendingLimit {
        spending_limit: Pubkey,
        multisig: Pubkey,
    },
    /// A native Solana Stake Program account (`StakeStateV2`, 200 bytes).
    StakeAccount {
        stake: Pubkey,
    },
    /// A Swig Smart Wallet config account (`swigypWHEksbC64pWKwah1WTeh9JXwx8H1rJHLdbQMB`).
    SwigWallet {
        swig: Pubkey,
    },
}

impl Target {
    pub fn key(&self) -> String {
        match self {
            Self::SplDelegate { source } => format!("spl:{source}"),
            Self::SplMint { mint } => format!("spl-mint:{mint}"),
            Self::SplClose { source } => format!("spl-close:{source}"),
            Self::Token2022Delegate { source, .. } => format!("token-2022:{source}"),
            Self::Subscription { delegation, .. } => format!("subscription:{delegation}"),
            Self::SquadsSpendingLimit { spending_limit, .. } => {
                format!("squads-spending-limit:{spending_limit}")
            }
            Self::StakeAccount { stake } => format!("stake:{stake}"),
            Self::SwigWallet { swig } => format!("swig:{swig}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub observation: Observation,
    pub accounts: Vec<(Pubkey, Account)>,
    pub targets: Vec<Target>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features: Option<features::Features>,
}

impl Snapshot {
    pub fn scope_id(&self) -> Result<String, Error> {
        let mut targets: Vec<_> = self.targets.iter().map(Target::key).collect();
        targets.sort();
        Ok(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&(
                "catalyst-indexer:scope:0.1",
                &self.observation.cluster,
                &self.observation.origin,
                targets,
            ))?)
        ))
    }

    fn normalize(&mut self) -> Result<(), Error> {
        if self.observation.cluster.is_empty()
            || self.observation.bank.is_empty()
            || self.accounts.is_empty()
            || self.targets.is_empty()
        {
            return Err(Error::InvalidSnapshot);
        }
        self.accounts.sort_by_key(|(key, _)| *key);
        self.targets.sort_by_key(Target::key);
        if self.accounts.windows(2).any(|pair| pair[0].0 == pair[1].0)
            || self
                .targets
                .windows(2)
                .any(|pair| pair[0].key() == pair[1].key())
        {
            return Err(Error::InvalidSnapshot);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum Projection<A = Authorization> {
    Compiled { authorizations: Vec<A> },
    Unsupported { reason: String },
    Incomplete { reason: String },
    Invalid { reason: String },
}

impl From<sdk::Error> for Projection {
    fn from(error: sdk::Error) -> Self {
        let reason = error.to_string();
        match error {
            sdk::Error::UnsupportedVersion | sdk::Error::UnsupportedOperation => {
                Self::Unsupported { reason }
            }
            sdk::Error::InsufficientEvidence => Self::Incomplete { reason },
            sdk::Error::InvalidState(_)
            | sdk::Error::InvalidProjection
            | sdk::Error::DiffMismatch => Self::Invalid { reason },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub id: String,
    pub coverage_complete: bool,
    pub snapshot: Snapshot,
    pub versions: Vec<ProgramVersion>,
    pub projection: Projection,
    pub runtime_version: String,
    pub sdk_revision: String,
}

fn context(
    program_id: Pubkey,
    snapshot: &Snapshot,
    catalog: &Catalog,
    id: &str,
    versions: &mut Vec<ProgramVersion>,
) -> Result<Context, sdk::Error> {
    let observed = &snapshot.observation;
    let record = catalog
        .resolve(&observed.cluster, &program_id, observed.slot, None)
        .map_err(|_| sdk::Error::UnsupportedVersion)?;
    if !versions.contains(record) {
        versions.push(record.clone());
    }
    // Fixture identities cannot substitute for an observed live deployment.
    if observed.origin == Origin::Finalized && record.deployment.starts_with("fixture:") {
        return Err(sdk::Error::UnsupportedVersion);
    }
    if observed.origin == Origin::Finalized {
        rpc::verify_program(snapshot, record)?;
    }
    Ok(Context {
        program_id,
        native: NativeContext {
            protocol: record.adapter.protocol.clone(),
            deployment: record.deployment.clone(),
            program_version: record.version.clone(),
            adapter_version: record.adapter.version.clone(),
        },
        evidence: EvidenceBundle {
            references: vec![
                format!("journal:sha256:{id}"),
                record.provenance.evidence_reference.clone(),
                format!("catalyst-sdk:git:{SDK_REVISION}"),
            ],
            observed_at: format!("{}:{}:{}", observed.cluster, observed.bank, observed.slot),
        },
    })
}

/// The Token-2022 account, its mint and every key the adapter needs to name, from one batch.
pub(crate) fn token2022_state(
    snapshot: &Snapshot,
    source: Pubkey,
    mint: Pubkey,
) -> Result<token2022::State, sdk::Error> {
    let account = |key: Pubkey| {
        snapshot
            .accounts
            .iter()
            .find(|(address, _)| *address == key)
            .map(|(_, account)| account.clone())
            .ok_or(sdk::Error::InsufficientEvidence)
    };
    let mut state = token2022::State {
        source: spl::AuthorityState {
            address: source,
            account: account(source)?,
            authorities: Vec::new(),
        },
        mint: (mint, account(mint)?),
    };
    for required in token2022::Token2022Adapter
        .source_requirements(&state)
        .accounts
    {
        let observed = account(required)?;
        state.source.authorities.push((required, observed));
    }
    Ok(state)
}

fn spl_state(snapshot: &Snapshot, source: Pubkey) -> Result<spl::State, sdk::Error> {
    let account = |key| {
        snapshot
            .accounts
            .iter()
            .find(|(address, _)| *address == key)
            .map(|(_, account)| account.clone())
            .ok_or(sdk::Error::InsufficientEvidence)
    };
    let mut state = spl::State {
        address: source,
        account: account(source)?,
        owner: Account::default(),
        delegate: Account::default(),
    };
    if state.account.owner == spl::DelegateAdapter.protocol().program_id
        && !state.account.executable
    {
        let native = TokenAccount::unpack(&state.account.data)
            .map_err(|error| sdk::Error::InvalidState(error.to_string()))?;
        state.owner = account(native.owner)?;
        state.delegate = Option::<Pubkey>::from(native.delegate)
            .map(account)
            .transpose()?
            .unwrap_or_default();
    }
    Ok(state)
}

/// The Subscriptions context and the SPL Token context its grants spend through. Both deployments
/// must resolve, verify and be supported; an unsupported version of either takes precedence.
pub(crate) fn subscription_contexts(
    snapshot: &Snapshot,
    catalog: &Catalog,
    id: &str,
    versions: &mut Vec<ProgramVersion>,
) -> Result<(Context, Context), sdk::Error> {
    let adapter = subscriptions::DelegationAdapter;
    let grant_context = context(
        adapter.protocol().program_id,
        snapshot,
        catalog,
        id,
        versions,
    );
    let token_adapter = spl::DelegateAdapter;
    let token_context = context(
        token_adapter.protocol().program_id,
        snapshot,
        catalog,
        id,
        versions,
    );
    if [&grant_context, &token_context]
        .iter()
        .any(|result| matches!(result, Err(sdk::Error::UnsupportedVersion)))
    {
        return Err(sdk::Error::UnsupportedVersion);
    }
    let grant_context = grant_context?;
    let token_context = token_context?;
    if !adapter.supports(&grant_context.native) {
        return Err(sdk::Error::UnsupportedVersion);
    }
    if !token_adapter.supports(&token_context.native) {
        return Err(sdk::Error::UnsupportedVersion);
    }
    Ok((grant_context, token_context))
}

/// The grant, its authority, the token account it spends, the mint and every key the adapter
/// needs to name, from one batch.
pub(crate) fn subscription_state(
    snapshot: &Snapshot,
    delegation: Pubkey,
    authority: Pubkey,
    source: Pubkey,
    mint: Pubkey,
    plan: Option<Pubkey>,
    token_program_version: String,
) -> Result<subscriptions::DelegationState, sdk::Error> {
    let account = |key: Pubkey| {
        snapshot
            .accounts
            .iter()
            .find(|(address, _)| *address == key)
            .map(|(_, account)| account.clone())
            .ok_or(sdk::Error::InsufficientEvidence)
    };
    let mut state = subscriptions::DelegationState {
        delegation: (delegation, account(delegation)?),
        authority: (authority, account(authority)?),
        source: spl::AuthorityState {
            address: source,
            account: account(source)?,
            authorities: Vec::new(),
        },
        mint: (mint, account(mint)?),
        plan: plan
            .map(|key| account(key).map(|value| (key, value)))
            .transpose()?,
        token_program_version,
        unix_timestamp: Some(snapshot.observation.unix_timestamp),
    };
    for required in subscriptions::DelegationAdapter
        .source_requirements(&state)
        .accounts
    {
        state
            .source
            .authorities
            .push((required, account(required)?));
    }
    Ok(state)
}

fn spl_mint_state(snapshot: &Snapshot, mint: Pubkey) -> Result<spl::AuthorityState, sdk::Error> {
    let account = |key: Pubkey| {
        snapshot
            .accounts
            .iter()
            .find(|(address, _)| *address == key)
            .map(|(_, account)| account.clone())
            .ok_or(sdk::Error::InsufficientEvidence)
    };
    let mut state = spl::AuthorityState {
        address: mint,
        account: account(mint)?,
        authorities: Vec::new(),
    };
    for required in spl::MintAdapter.source_requirements(&state).accounts {
        state.authorities.push((required, account(required)?));
    }
    Ok(state)
}

fn spl_close_state(snapshot: &Snapshot, source: Pubkey) -> Result<spl::AuthorityState, sdk::Error> {
    let account = |key: Pubkey| {
        snapshot
            .accounts
            .iter()
            .find(|(address, _)| *address == key)
            .map(|(_, account)| account.clone())
            .ok_or(sdk::Error::InsufficientEvidence)
    };
    let mut state = spl::AuthorityState {
        address: source,
        account: account(source)?,
        authorities: Vec::new(),
    };
    for required in spl::CloseAdapter.source_requirements(&state).accounts {
        state.authorities.push((required, account(required)?));
    }
    Ok(state)
}

fn squads_state(
    snapshot: &Snapshot,
    spending_limit: Pubkey,
    multisig: Pubkey,
) -> Result<squads::State, sdk::Error> {
    let account = |key: Pubkey| {
        snapshot
            .accounts
            .iter()
            .find(|(address, _)| *address == key)
            .map(|(_, account)| account.clone())
            .ok_or(sdk::Error::InsufficientEvidence)
    };
    Ok(squads::State {
        address: spending_limit,
        account: account(spending_limit)?,
        multisig: account(multisig)?,
    })
}

pub fn stake_state(snapshot: &Snapshot, stake: Pubkey) -> Result<stake::State, sdk::Error> {
    let find_account = |key: Pubkey| {
        snapshot
            .accounts
            .iter()
            .find(|(address, _)| *address == key)
            .map(|(_, account)| account.clone())
    };
    let account = find_account(stake).ok_or(sdk::Error::InsufficientEvidence)?;
    let (clock_epoch, clock_unix_timestamp) = if let Some(clock_acc) = find_account(sysvar::clock::id())
    {
        let clk: Clock = bincode::deserialize(&clock_acc.data)
            .map_err(|_| sdk::Error::InvalidState("clock data".into()))?;
        if clk.slot != snapshot.observation.slot {
            return Err(sdk::Error::InvalidState(
                "clock/context slot mismatch".into(),
            ));
        }
        (clk.epoch, clk.unix_timestamp)
    } else if snapshot.observation.origin == Origin::Fixture {
        (0, snapshot.observation.unix_timestamp)
    } else {
        return Err(sdk::Error::InsufficientEvidence);
    };
    let (custodian_account, withdrawer_account) = match stake::decode_account(&account)? {
        stake::DecodedStakeState::Active(meta) => (
            find_account(meta.lockup.custodian),
            find_account(meta.withdrawer),
        ),
        stake::DecodedStakeState::Uninitialized => (None, None),
    };
    Ok(stake::State {
        address: stake,
        account,
        clock_epoch,
        clock_unix_timestamp,
        custodian_account,
        withdrawer_account,
    })
}

/// Deterministic Quantum Bunker Mode assessments for every `Target::StakeAccount` inside a snapshot.
pub fn stake_bunker_assessments(
    snapshot: &Snapshot,
    warning_window_seconds: i64,
    warning_window_epochs: u64,
) -> Vec<stake::BunkerAssessment> {
    let mut assessments = Vec::new();
    for target in &snapshot.targets {
        if let Target::StakeAccount { stake } = target
            && let Ok(state) = stake_state(snapshot, *stake)
            && let Ok(assessment) =
                stake::assess_bunker(&state, warning_window_seconds, warning_window_epochs)
        {
            assessments.push(assessment);
        }
    }
    assessments
}

fn compile(snapshot: &Snapshot, catalog: &Catalog, id: &str) -> (Vec<ProgramVersion>, Projection) {
    compile_inner(snapshot, catalog, id, None)
}

/// Read-only lenient compilation when a newly activated Solana feature is unknown to the pinned
/// Agave runtime. Still verifies loader-v3 ELF bytes and loaded image hashes against the catalog.
pub(crate) fn compile_lenient(
    snapshot: &Snapshot,
    catalog: &Catalog,
    id: &str,
    lenient_features: &solana_svm_feature_set::SVMFeatureSet,
) -> (Vec<ProgramVersion>, Projection) {
    compile_inner(snapshot, catalog, id, Some(lenient_features))
}

fn context_with_mode(
    program_id: Pubkey,
    snapshot: &Snapshot,
    catalog: &Catalog,
    id: &str,
    versions: &mut Vec<ProgramVersion>,
    lenient_features: Option<&solana_svm_feature_set::SVMFeatureSet>,
) -> Result<Context, sdk::Error> {
    let observed = &snapshot.observation;
    let record = catalog
        .resolve(&observed.cluster, &program_id, observed.slot, None)
        .map_err(|_| sdk::Error::UnsupportedVersion)?;
    if !versions.contains(record) {
        versions.push(record.clone());
    }
    if observed.origin == Origin::Finalized && record.deployment.starts_with("fixture:") {
        return Err(sdk::Error::UnsupportedVersion);
    }
    if observed.origin == Origin::Finalized {
        match lenient_features {
            Some(features) => rpc::verify_program_lenient(snapshot, record, features)?,
            None => rpc::verify_program(snapshot, record)?,
        }
    }
    Ok(Context {
        program_id,
        native: NativeContext {
            protocol: record.adapter.protocol.clone(),
            deployment: record.deployment.clone(),
            program_version: record.version.clone(),
            adapter_version: record.adapter.version.clone(),
        },
        evidence: EvidenceBundle {
            references: vec![
                format!("journal:sha256:{id}"),
                record.provenance.evidence_reference.clone(),
                format!("catalyst-sdk:git:{SDK_REVISION}"),
            ],
            observed_at: format!("{}:{}:{}", observed.cluster, observed.bank, observed.slot),
        },
    })
}

fn compile_inner(
    snapshot: &Snapshot,
    catalog: &Catalog,
    id: &str,
    lenient_features: Option<&solana_svm_feature_set::SVMFeatureSet>,
) -> (Vec<ProgramVersion>, Projection) {
    let mut versions = Vec::new();
    let result = (|| {
        let mut authorizations = BTreeMap::new();
        for target in &snapshot.targets {
            let compiled = match target {
                Target::SplDelegate { source } => {
                    let adapter = spl::DelegateAdapter;
                    let context = context_with_mode(
                        adapter.protocol().program_id,
                        snapshot,
                        catalog,
                        id,
                        &mut versions,
                        lenient_features,
                    )?;
                    if !adapter.supports(&context.native) {
                        return Err(sdk::Error::UnsupportedVersion);
                    }
                    let state = spl_state(snapshot, *source)?;
                    sdk::compile_state(&adapter, &state, &context)?
                }
                Target::SplMint { mint } => {
                    let adapter = spl::MintAdapter;
                    let context = context_with_mode(
                        adapter.protocol().program_id,
                        snapshot,
                        catalog,
                        id,
                        &mut versions,
                        lenient_features,
                    )?;
                    if !adapter.supports(&context.native) {
                        return Err(sdk::Error::UnsupportedVersion);
                    }
                    let state = spl_mint_state(snapshot, *mint)?;
                    sdk::compile_state(&adapter, &state, &context)?
                }
                Target::SplClose { source } => {
                    let adapter = spl::CloseAdapter;
                    let context = context_with_mode(
                        adapter.protocol().program_id,
                        snapshot,
                        catalog,
                        id,
                        &mut versions,
                        lenient_features,
                    )?;
                    if !adapter.supports(&context.native) {
                        return Err(sdk::Error::UnsupportedVersion);
                    }
                    let state = spl_close_state(snapshot, *source)?;
                    sdk::compile_state(&adapter, &state, &context)?
                }
                Target::Token2022Delegate { source, mint } => {
                    let adapter = token2022::Token2022Adapter;
                    let context = context_with_mode(
                        adapter.protocol().program_id,
                        snapshot,
                        catalog,
                        id,
                        &mut versions,
                        lenient_features,
                    )?;
                    if !adapter.supports(&context.native) {
                        return Err(sdk::Error::UnsupportedVersion);
                    }
                    let state = token2022_state(snapshot, *source, *mint)?;
                    match sdk::compile_state(&adapter, &state, &context) {
                        Ok(grants) => grants,
                        Err(sdk::Error::UnsupportedOperation) => {
                            sdk::compile_state(&token2022::Token2022PartialAdapter, &state, &context)?
                        }
                        Err(error) => return Err(error),
                    }
                }
                Target::Subscription {
                    delegation,
                    authority,
                    source,
                    mint,
                    plan,
                } => {
                    let (grant_context, token_context) = if lenient_features.is_some() {
                        let adapter = subscriptions::DelegationAdapter;
                        let g = context_with_mode(
                            adapter.protocol().program_id,
                            snapshot,
                            catalog,
                            id,
                            &mut versions,
                            lenient_features,
                        )?;
                        let t = context_with_mode(
                            spl::DelegateAdapter.protocol().program_id,
                            snapshot,
                            catalog,
                            id,
                            &mut versions,
                            lenient_features,
                        )?;
                        if !adapter.supports(&g.native) || !spl::DelegateAdapter.supports(&t.native)
                        {
                            return Err(sdk::Error::UnsupportedVersion);
                        }
                        (g, t)
                    } else {
                        subscription_contexts(snapshot, catalog, id, &mut versions)?
                    };
                    let state = subscription_state(
                        snapshot,
                        *delegation,
                        *authority,
                        *source,
                        *mint,
                        *plan,
                        token_context.native.program_version,
                    )?;
                    sdk::compile_state(&subscriptions::DelegationAdapter, &state, &grant_context)?
                }
                Target::SquadsSpendingLimit {
                    spending_limit,
                    multisig,
                } => {
                    let adapter = squads::SpendingLimitAdapter;
                    let context = context_with_mode(
                        adapter.protocol().program_id,
                        snapshot,
                        catalog,
                        id,
                        &mut versions,
                        lenient_features,
                    )?;
                    if !adapter.supports(&context.native) {
                        return Err(sdk::Error::UnsupportedVersion);
                    }
                    let state = squads_state(snapshot, *spending_limit, *multisig)?;
                    sdk::compile_state(&adapter, &state, &context)?
                }
                Target::StakeAccount { stake } => {
                    let adapter = stake::StakeAccountAdapter;
                    let context = context_with_mode(
                        adapter.protocol().program_id,
                        snapshot,
                        catalog,
                        id,
                        &mut versions,
                        lenient_features,
                    )?;
                    if !adapter.supports(&context.native) {
                        return Err(sdk::Error::UnsupportedVersion);
                    }
                    let state = stake_state(snapshot, *stake)?;
                    sdk::compile_state(&adapter, &state, &context)?
                }
                Target::SwigWallet { swig } => {
                    let adapter = swig::SwigWalletAdapter;
                    let context = context_with_mode(
                        adapter.protocol().program_id,
                        snapshot,
                        catalog,
                        id,
                        &mut versions,
                        lenient_features,
                    )?;
                    if !adapter.supports(&context.native) {
                        return Err(sdk::Error::UnsupportedVersion);
                    }
                    let account = snapshot
                        .accounts
                        .iter()
                        .find(|(k, _)| k == swig)
                        .map(|(_, a)| a.clone())
                        .ok_or(sdk::Error::InsufficientEvidence)?;
                    let state = swig::State {
                        address: *swig,
                        account,
                        clock_slot: snapshot.observation.slot,
                    };
                    sdk::compile_state(&adapter, &state, &context)?
                }
            };
            for authorization in compiled {
                match authorizations.entry(authorization.id.clone()) {
                    Entry::Vacant(entry) => {
                        entry.insert(authorization);
                    }
                    Entry::Occupied(entry) => {
                        if entry.get() != &authorization {
                            return Err(sdk::Error::InvalidProjection);
                        }
                    }
                }
            }
        }
        Ok(authorizations.into_values().collect())
    })();
    versions.sort_by_key(|record| record.program_id);
    let projection = match result {
        Ok(authorizations) => Projection::Compiled { authorizations },
        Err(error) => Projection::from(error),
    };
    (versions, projection)
}

#[derive(Debug)]
pub enum Error {
    Database(sqlx::Error),
    Json(serde_json::Error),
    InvalidSnapshot,
    Conflict,
    AmbiguousScope,
    ReplayMismatch,
    NotFound,
    InvalidObservation(&'static str),
    Adapter(sdk::Error),
    SimulationFailed(Box<Response<RpcSimulateTransactionResult>>),
    Rpc(Box<solana_rpc_client_api::client_error::Error>),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Database(error) => error.fmt(f),
            Self::Json(error) => error.fmt(f),
            Self::Rpc(error) => error.fmt(f),
            Self::Adapter(error) => error.fmt(f),
            Self::SimulationFailed(response) => {
                write!(f, "native simulation failed: {:?}", response.value.err)
            }
            Self::InvalidObservation(reason) => write!(f, "Invalid observation: {reason}"),
            _ => write!(f, "{self:?}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

impl From<sdk::Error> for Error {
    fn from(error: sdk::Error) -> Self {
        Self::Adapter(error)
    }
}

impl From<solana_rpc_client_api::client_error::Error> for Error {
    fn from(error: solana_rpc_client_api::client_error::Error) -> Self {
        use solana_rpc_client_api::client_error::{Error as ClientError, ErrorKind};
        let kind = match *error.kind {
            ErrorKind::Reqwest(error) => ErrorKind::Reqwest(error.without_url()),
            kind => kind,
        };
        Self::Rpc(Box::new(ClientError {
            request: error.request,
            kind: Box::new(kind),
        }))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompactStoredRecord {
    record: Record,
    program_artifact_refs: BTreeMap<String, String>,
}

struct ExtractedArtifact {
    sha256: String,
    program_id: String,
    programdata_address: String,
    deployment_slot: i64,
    elf: Vec<u8>,
}

/// Separate valid loader-v3 ProgramData ELF payloads into content-addressed `program_artifacts`
/// rows while keeping the 45-byte loader metadata header in the compacted record.
fn compact_record(record: &Record) -> (Option<CompactStoredRecord>, Vec<ExtractedArtifact>) {
    let offset = UpgradeableLoaderState::size_of_programdata_metadata();
    // Map programdata address -> owning program pubkey from Program accounts or catalog versions.
    let mut program_by_data: BTreeMap<Pubkey, Pubkey> = BTreeMap::new();
    for (address, account) in &record.snapshot.accounts {
        if account.owner == bpf_loader_upgradeable::id()
            && account.executable
            && account.data.len() == UpgradeableLoaderState::size_of_program()
            && let Ok(UpgradeableLoaderState::Program {
                programdata_address,
            }) = bincode::deserialize::<UpgradeableLoaderState>(&account.data)
        {
            program_by_data.insert(programdata_address, *address);
        }
    }
    for version in &record.versions {
        if let Some(exec) = &version.executable {
            program_by_data
                .entry(exec.programdata_address)
                .or_insert(version.program_id);
        }
    }

    let mut artifacts = Vec::new();
    let mut refs = BTreeMap::new();
    let mut compacted = record.clone();

    for (address, account) in &mut compacted.snapshot.accounts {
        if account.owner != bpf_loader_upgradeable::id()
            || account.executable
            || account.lamports == 0
            || account.data.len() <= offset
        {
            continue;
        }
        let Ok(UpgradeableLoaderState::ProgramData { slot, .. }) =
            bincode::deserialize::<UpgradeableLoaderState>(&account.data[..offset])
        else {
            continue;
        };
        let elf = account.data[offset..].to_vec();
        let sha256 = format!("{:x}", Sha256::digest(&elf));
        let program_id = program_by_data
            .get(address)
            .copied()
            .unwrap_or(*address)
            .to_string();
        artifacts.push(ExtractedArtifact {
            sha256: sha256.clone(),
            program_id,
            programdata_address: address.to_string(),
            deployment_slot: i64::try_from(slot).unwrap_or(i64::MAX),
            elf,
        });
        account.data.truncate(offset);
        refs.insert(address.to_string(), sha256);
    }

    if refs.is_empty() {
        (None, Vec::new())
    } else {
        (
            Some(CompactStoredRecord {
                record: compacted,
                program_artifact_refs: refs,
            }),
            artifacts,
        )
    }
}

fn same_semantics(left: &Authorization, right: &Authorization) -> bool {
    left.schema_version == right.schema_version
        && left.id == right.id
        && left.subject == right.subject
        && left.principal == right.principal
        && left.resource == right.resource
        && left.capability == right.capability
        && left.constraints == right.constraints
        && left.usage == right.usage
        && left.lifecycle == right.lifecycle
        && left.delegability == right.delegability
        && left.authority_kind == right.authority_kind
        && left.enforcement == right.enforcement
        && left.observability == right.observability
        && left.native_context == right.native_context
}

fn indexed_authorizations(
    projection: &Projection,
) -> Result<BTreeMap<String, Authorization>, Error> {
    let Projection::Compiled { authorizations } = projection else {
        return Err(Error::InvalidObservation(
            "cannot compare uncompiled projections",
        ));
    };
    let mut map = BTreeMap::new();
    for authorization in authorizations {
        authorization
            .validate()
            .map_err(|_| Error::InvalidObservation("invalid authorization in projection"))?;
        if map
            .insert(authorization.id.clone(), authorization.clone())
            .is_some()
        {
            return Err(Error::InvalidObservation(
                "ambiguous authorization identity",
            ));
        }
    }
    Ok(map)
}

/// Canonical semantic diff between two compiled snapshots from the same scope.
/// Mirrors `app/src/wire.ts::compare`: evidence updates alone are not semantic changes,
/// while additions, removals, and field mutations emit canonical ARM `AuthorizationChange`s.
pub fn diff_records(before: &Record, after: &Record) -> Result<Vec<AuthorizationChange>, Error> {
    let start = &before.snapshot.observation;
    let end = &after.snapshot.observation;
    if start.cluster != end.cluster
        || start.origin != end.origin
        || before.snapshot.targets != after.snapshot.targets
    {
        return Err(Error::InvalidObservation(
            "cannot compare observations from different scopes",
        ));
    }
    diff_wallet_records(before, after)
}

/// Semantic diff between two compiled snapshots on the same cluster and origin where
/// discovered targets may have expanded or contracted across observations (e.g., wallet monitors).
pub fn diff_wallet_records(
    before: &Record,
    after: &Record,
) -> Result<Vec<AuthorizationChange>, Error> {
    let start = &before.snapshot.observation;
    let end = &after.snapshot.observation;
    if start.cluster != end.cluster || start.origin != end.origin {
        return Err(Error::InvalidObservation(
            "cannot compare observations from different scopes",
        ));
    }
    if start.slot >= end.slot {
        return Err(Error::InvalidObservation(
            "comparison requires an earlier and a later observed slot",
        ));
    }
    let previous = indexed_authorizations(&before.projection)?;
    let current = indexed_authorizations(&after.projection)?;
    let mut changes = Vec::new();
    for (id, grant) in &previous {
        match current.get(id) {
            None => changes.push(AuthorizationChange::Removed {
                authorization: Box::new(grant.clone()),
            }),
            Some(next) if !same_semantics(grant, next) => changes.push(AuthorizationChange::Changed {
                before: Box::new(grant.clone()),
                after: Box::new(next.clone()),
            }),
            Some(_) => {}
        }
    }
    for (id, grant) in &current {
        if !previous.contains_key(id) {
            changes.push(AuthorizationChange::Added {
                authorization: Box::new(grant.clone()),
            });
        }
    }
    Ok(changes)
}

#[derive(Clone)]
pub struct Journal {
    database: SqlitePool,
}

impl Journal {
    pub fn pool(&self) -> &SqlitePool {
        &self.database
    }

    pub async fn stored_record_bytes(&self, id: &str) -> Result<Option<usize>, Error> {
        let len: Option<i64> =
            sqlx::query_scalar("SELECT LENGTH(record) FROM authority_snapshots WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.database)
                .await?;
        Ok(len.map(|n| n as usize))
    }

    pub async fn open(url: &str) -> Result<Self, Error> {
        let options = SqliteConnectOptions::from_str(url)?
            .create_if_missing(true)
            .busy_timeout(Duration::from_secs(5))
            .pragma("journal_mode", "WAL")
            .pragma("synchronous", "FULL");
        let database = SqlitePool::connect_with(options).await?;
        sqlx::migrate!("./migrations")
            .run(&database)
            .await
            .map_err(sqlx::Error::from)?;
        let journal = Self { database };
        let pending: Vec<String> =
            sqlx::query_scalar("SELECT id FROM authority_snapshots WHERE scope_id IS NULL")
                .fetch_all(&journal.database)
                .await?;
        for id in pending {
            let record = journal.get(&id).await?.ok_or(Error::ReplayMismatch)?;
            let scope_id = record.snapshot.scope_id()?;
            sqlx::query(
                "UPDATE authority_snapshots SET scope_id = ?, observed_slot = ? WHERE id = ?",
            )
            .bind(&scope_id)
            .bind(record.snapshot.observation.slot.to_be_bytes().to_vec())
            .bind(&id)
            .execute(&journal.database)
            .await?;
        }
        Ok(journal)
    }

    pub async fn ingest(&self, mut snapshot: Snapshot, catalog: &Catalog) -> Result<Record, Error> {
        snapshot.normalize()?;
        let id = format!("{:x}", Sha256::digest(serde_json::to_vec(&snapshot)?));
        let (versions, projection) = compile(&snapshot, catalog, &id);
        let record = Record {
            id,
            coverage_complete: false,
            snapshot,
            versions,
            projection,
            runtime_version: RUNTIME_VERSION.into(),
            sdk_revision: SDK_REVISION.into(),
        };
        let (compacted, artifacts) = compact_record(&record);
        let raw = match &compacted {
            Some(compact) => serde_json::to_string(compact)?,
            None => serde_json::to_string(&record)?,
        };
        let scope_id = record.snapshot.scope_id()?;
        let mut tx = self.database.begin().await?;
        for artifact in &artifacts {
            sqlx::query(
                "INSERT INTO program_artifacts (sha256, program_id, programdata_address, deployment_slot, elf)
                 VALUES (?, ?, ?, ?, ?) ON CONFLICT(sha256) DO NOTHING",
            )
            .bind(&artifact.sha256)
            .bind(&artifact.program_id)
            .bind(&artifact.programdata_address)
            .bind(artifact.deployment_slot)
            .bind(&artifact.elf)
            .execute(&mut *tx)
            .await?;
            let stored_elf: Vec<u8> =
                sqlx::query_scalar("SELECT elf FROM program_artifacts WHERE sha256 = ?")
                    .bind(&artifact.sha256)
                    .fetch_one(&mut *tx)
                    .await?;
            if format!("{:x}", Sha256::digest(&stored_elf)) != artifact.sha256 {
                return Err(Error::ReplayMismatch);
            }
        }
        let inserted = sqlx::query(
            "INSERT INTO authority_snapshots (id, record, record_sha256, scope_id, observed_slot)
             VALUES (?, ?, ?, ?, ?) ON CONFLICT(id) DO NOTHING",
        )
        .bind(&record.id)
        .bind(&raw)
        .bind(format!("{:x}", Sha256::digest(raw.as_bytes())))
        .bind(&scope_id)
        .bind(record.snapshot.observation.slot.to_be_bytes().to_vec())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        if inserted == 0 && self.get(&record.id).await?.as_ref() != Some(&record) {
            return Err(Error::Conflict);
        }
        Ok(record)
    }

    pub async fn get(&self, id: &str) -> Result<Option<Record>, Error> {
        let raw: Option<(String, String)> =
            sqlx::query_as("SELECT record, record_sha256 FROM authority_snapshots WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.database)
                .await?;
        let Some((raw, checksum)) = raw else {
            return Ok(None);
        };
        if format!("{:x}", Sha256::digest(raw.as_bytes())) != checksum {
            return Err(Error::ReplayMismatch);
        }
        let record = if let Ok(compact) = serde_json::from_str::<CompactStoredRecord>(&raw) {
            let CompactStoredRecord {
                mut record,
                program_artifact_refs,
            } = compact;
            if program_artifact_refs.is_empty() {
                return Err(Error::ReplayMismatch);
            }
            let offset = UpgradeableLoaderState::size_of_programdata_metadata();
            for (address_str, expected_sha256) in program_artifact_refs {
                let address: Pubkey = address_str.parse().map_err(|_| Error::ReplayMismatch)?;
                let elf: Vec<u8> =
                    sqlx::query_scalar("SELECT elf FROM program_artifacts WHERE sha256 = ?")
                        .bind(&expected_sha256)
                        .fetch_optional(&self.database)
                        .await?
                        .ok_or(Error::ReplayMismatch)?;
                if format!("{:x}", Sha256::digest(&elf)) != expected_sha256 {
                    return Err(Error::ReplayMismatch);
                }
                let (_, account) = record
                    .snapshot
                    .accounts
                    .iter_mut()
                    .find(|(key, _)| *key == address)
                    .ok_or(Error::ReplayMismatch)?;
                if account.data.len() != offset {
                    return Err(Error::ReplayMismatch);
                }
                account.data.extend_from_slice(&elf);
            }
            record
        } else {
            serde_json::from_str::<Record>(&raw)?
        };
        if record.id != id
            || record.coverage_complete
            || format!(
                "{:x}",
                Sha256::digest(serde_json::to_vec(&record.snapshot)?)
            ) != id
        {
            return Err(Error::ReplayMismatch);
        }
        Ok(Some(record))
    }

    pub async fn latest(&self, scope_id: &str) -> Result<Option<Record>, Error> {
        let heads: Vec<(String, Vec<u8>)> = sqlx::query_as(
            "SELECT id, observed_slot FROM authority_snapshots WHERE scope_id = ?
             ORDER BY observed_slot DESC, id LIMIT 2",
        )
        .bind(scope_id)
        .fetch_all(&self.database)
        .await?;
        let Some((_, slot)) = heads.first() else {
            return Ok(None);
        };
        // Distinct observations at the same slot cannot be ordered by arrival.
        let ambiguous = heads.get(1).is_some_and(|(_, previous)| previous == slot);
        for (id, slot) in heads {
            let record = self.get(&id).await?.ok_or(Error::ReplayMismatch)?;
            if record.snapshot.scope_id()? != scope_id
                || record.snapshot.observation.slot.to_be_bytes().as_slice() != slot.as_slice()
                || record.runtime_version != RUNTIME_VERSION
            {
                return Err(Error::ReplayMismatch);
            }
            if !ambiguous {
                return Ok(Some(record));
            }
        }
        Err(Error::AmbiguousScope)
    }

    pub async fn replay(&self, id: &str) -> Result<Record, Error> {
        let record = self.get(id).await?.ok_or(Error::NotFound)?;
        let catalog = Catalog::new(record.versions.clone()).map_err(|_| Error::ReplayMismatch)?;
        let (versions, projection) = compile(&record.snapshot, &catalog, id);
        if record.sdk_revision != SDK_REVISION
            || record.runtime_version != RUNTIME_VERSION
            || record.versions != versions
            || record.projection != projection
        {
            return Err(Error::ReplayMismatch);
        }
        Ok(record)
    }

    /// Exact retained observation only; never interpolate authority across missing slots.
    pub async fn at_slot(&self, scope_id: &str, slot: u64) -> Result<Option<Record>, Error> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM authority_snapshots WHERE scope_id=? AND observed_slot=? ORDER BY id LIMIT 2",
        )
        .bind(scope_id)
        .bind(slot.to_be_bytes().to_vec())
        .fetch_all(&self.database)
        .await?;
        let mut found = None;
        for id in ids {
            let record = self.get(&id).await?.ok_or(Error::ReplayMismatch)?;
            if record.snapshot.scope_id()? != scope_id || record.snapshot.observation.slot != slot {
                return Err(Error::ReplayMismatch);
            }
            if found.is_some() {
                return Err(Error::AmbiguousScope);
            }
            found = Some(record);
        }
        Ok(found)
    }
}

#[derive(Serialize)]
pub struct Coverage {
    pub complete: bool,
    pub accounts: Vec<Pubkey>,
    pub targets: Vec<Target>,
}

#[derive(Serialize)]
pub struct AuthorizationView<A = Authorization> {
    pub state_version: String,
    pub observation: Observation,
    pub coverage: Coverage,
    pub versions: Vec<ProgramVersion>,
    pub projection: Projection<A>,
    pub runtime_version: String,
    pub sdk_revision: String,
    pub arm_schema_version: &'static str,
}

#[derive(Serialize)]
struct GraphView {
    #[serde(flatten)]
    state: AuthorizationView<EffectiveAuthorization>,
    unresolved_parents: Option<Vec<String>>,
}

fn principal_contains(principal: &Principal, address: &str) -> bool {
    match principal {
        Principal::Identity(identity) => identity == address,
        Principal::AnyOf(principals) | Principal::AllOf(principals) => principals
            .iter()
            .any(|principal| principal_contains(principal, address)),
    }
}

fn mentions(authorization: &Authorization, address: &str) -> bool {
    principal_contains(&authorization.principal, address)
        || authorization.resource.id == address
        || match &authorization.subject {
            Subject::Identity(identity) => identity == address,
            Subject::Resource(resource) => resource.id == address,
        }
}

async fn snapshot(
    State(journal): State<Journal>,
    Path(id): Path<String>,
) -> Result<Json<Record>, StatusCode> {
    journal
        .get(&id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn authorizations(
    State(journal): State<Journal>,
    Path((id, address)): Path<(String, String)>,
) -> Result<Json<AuthorizationView>, StatusCode> {
    let address = address
        .parse::<Pubkey>()
        .map_err(|_| StatusCode::BAD_REQUEST)?
        .to_string();
    let record = journal
        .get(&id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(authorization_view(record, Some(&address))))
}

fn authorization_view(record: Record, address: Option<&str>) -> AuthorizationView {
    let projection = match record.projection {
        Projection::Compiled { authorizations } => Projection::Compiled {
            authorizations: authorizations
                .into_iter()
                .filter(|authorization| {
                    address.is_none_or(|address| mentions(authorization, address))
                })
                .collect(),
        },
        projection => projection,
    };
    AuthorizationView {
        state_version: record.id,
        observation: record.snapshot.observation,
        coverage: Coverage {
            complete: false,
            accounts: record
                .snapshot
                .accounts
                .into_iter()
                .map(|(key, _)| key)
                .collect(),
            targets: record.snapshot.targets,
        },
        versions: record.versions,
        projection,
        runtime_version: record.runtime_version,
        sdk_revision: record.sdk_revision,
        arm_schema_version: arm::SCHEMA_VERSION,
    }
}

fn scope_error(error: Error) -> StatusCode {
    match error {
        Error::AmbiguousScope => StatusCode::CONFLICT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

async fn current_snapshot(
    State(journal): State<Journal>,
    Path(scope_id): Path<String>,
) -> Result<Json<Record>, StatusCode> {
    journal
        .latest(&scope_id)
        .await
        .map_err(scope_error)?
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn historical_snapshot(
    State(journal): State<Journal>,
    Path((scope_id, slot)): Path<(String, u64)>,
) -> Result<Json<Record>, StatusCode> {
    journal
        .at_slot(&scope_id, slot)
        .await
        .map_err(scope_error)?
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn current_authorizations(
    State(journal): State<Journal>,
    Path((scope_id, address)): Path<(String, String)>,
) -> Result<Json<AuthorizationView>, StatusCode> {
    let address = address
        .parse::<Pubkey>()
        .map_err(|_| StatusCode::BAD_REQUEST)?
        .to_string();
    let record = journal
        .latest(&scope_id)
        .await
        .map_err(scope_error)?
        .ok_or(StatusCode::NOT_FOUND)?;
    Ok(Json(authorization_view(record, Some(&address))))
}

async fn current_effective(
    State(journal): State<Journal>,
    Path((scope_id, address)): Path<(String, String)>,
) -> Result<Json<AuthorizationView<EffectiveAuthorization>>, StatusCode> {
    let Json(view) = current_authorizations(State(journal), Path((scope_id, address))).await?;
    Ok(Json(effective_view(view)?))
}

/// The most accounts one request may name; the launcher observes a wallet in batches this size.
const EFFECTIVE_BATCH: usize = 25;

#[derive(Deserialize)]
struct Addresses {
    addresses: String,
}

/// Every named account's effective view from one load of the scope's latest record, so a batch
/// observed together is not loaded and parsed once per account.
async fn current_effective_many(
    State(journal): State<Journal>,
    Path(scope_id): Path<String>,
    Query(query): Query<Addresses>,
) -> Result<Json<BTreeMap<String, AuthorizationView<EffectiveAuthorization>>>, StatusCode> {
    let addresses = query
        .addresses
        .split(',')
        .map(|address| address.parse::<Pubkey>().map(|key| key.to_string()))
        .collect::<Result<BTreeSet<_>, _>>()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if addresses.is_empty() || addresses.len() > EFFECTIVE_BATCH {
        return Err(StatusCode::BAD_REQUEST);
    }
    let record = journal
        .latest(&scope_id)
        .await
        .map_err(scope_error)?
        .ok_or(StatusCode::NOT_FOUND)?;
    addresses
        .into_iter()
        .map(|address| {
            let view = effective_view(authorization_view(record.clone(), Some(&address)))?;
            Ok((address, view))
        })
        .collect::<Result<_, _>>()
        .map(Json)
}

fn effective_view(
    view: AuthorizationView,
) -> Result<AuthorizationView<EffectiveAuthorization>, StatusCode> {
    let projection = match view.projection {
        Projection::Compiled { authorizations } => Projection::Compiled {
            authorizations: authorizations
                .iter()
                .map(|authorization| authorization.effective_at(view.observation.unix_timestamp))
                .collect::<Result<_, _>>()
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
        },
        Projection::Unsupported { reason } => Projection::Unsupported { reason },
        Projection::Incomplete { reason } => Projection::Incomplete { reason },
        Projection::Invalid { reason } => Projection::Invalid { reason },
    };
    Ok(AuthorizationView {
        state_version: view.state_version,
        observation: view.observation,
        coverage: view.coverage,
        versions: view.versions,
        projection,
        runtime_version: view.runtime_version,
        sdk_revision: view.sdk_revision,
        arm_schema_version: view.arm_schema_version,
    })
}

async fn current_coverage(
    State(journal): State<Journal>,
    Path(scope_id): Path<String>,
) -> Result<Json<AuthorizationView>, StatusCode> {
    let Json(record) = current_snapshot(State(journal), Path(scope_id)).await?;
    Ok(Json(authorization_view(record, None)))
}

async fn current_graph(
    State(journal): State<Journal>,
    Path((scope_id, address)): Path<(String, String)>,
) -> Result<Json<GraphView>, StatusCode> {
    let address = address
        .parse::<Pubkey>()
        .map_err(|_| StatusCode::BAD_REQUEST)?
        .to_string();
    let Json(view) = current_coverage(State(journal), Path(scope_id)).await?;
    let mut state = effective_view(view)?;
    let mut unresolved_parents = None;
    if let Projection::Compiled { authorizations } = &mut state.projection {
        let known: BTreeSet<_> = authorizations
            .iter()
            .map(|entry| entry.authorization.id.as_str())
            .collect();
        if known.len() != authorizations.len() {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        let mut selected: BTreeSet<_> = authorizations
            .iter()
            .filter(|entry| mentions(&entry.authorization, &address))
            .map(|entry| entry.authorization.id.clone())
            .collect();
        loop {
            let count = selected.len();
            for entry in authorizations.iter() {
                let authorization = &entry.authorization;
                if let AuthorityKind::Derived { parents } = &authorization.authority_kind
                    && (selected.contains(&authorization.id)
                        || parents.iter().any(|parent| selected.contains(parent)))
                {
                    selected.insert(authorization.id.clone());
                    selected.extend(parents.iter().cloned());
                }
            }
            if count == selected.len() {
                break;
            }
        }
        unresolved_parents = Some(
            selected
                .iter()
                .filter(|id| !known.contains(id.as_str()))
                .cloned()
                .collect(),
        );
        authorizations.retain(|entry| selected.contains(&entry.authorization.id));
    }
    Ok(Json(GraphView {
        state,
        unresolved_parents,
    }))
}

pub fn router(journal: Journal) -> Router {
    Router::new()
        .route("/identity", get(|| async { Json(identity()) }))
        .route(
            "/activity/transactions/:cluster/:signature",
            get(history::transaction),
        )
        .route(
            "/activity/blocks/:cluster/:slot",
            get(history::blocks::evidence),
        )
        .route("/activity/:cluster/:address", get(history::page))
        .route("/verifications/revoke/:id", get(rpc::retained_revoke))
        .route("/snapshots/:id", get(snapshot))
        .route(
            "/snapshots/:id/authorizations/:address",
            get(authorizations),
        )
        .route("/scopes/:scope_id", get(current_snapshot))
        .route("/scopes/:scope_id/at/:slot", get(historical_snapshot))
        .route(
            "/scopes/:scope_id/authorizations/:address",
            get(current_authorizations),
        )
        .route(
            "/scopes/:scope_id/effective/:address",
            get(current_effective),
        )
        .route("/scopes/:scope_id/effective", get(current_effective_many))
        .route("/scopes/:scope_id/coverage", get(current_coverage))
        .route("/scopes/:scope_id/graph/:address", get(current_graph))
        .with_state(journal)
}
