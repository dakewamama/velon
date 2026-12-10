//! `/v1` B2B HTTP API routes mounted in-process inside `authorization-api serve`.

use crate::{
    Error, Journal, Record, diff_records, diff_wallet_records,
    features::FeatureCache,
    rpc::{
        self, Kind, Scope, WalletInspection, observe_catalogued_cached, observe_wallet_in_process,
        revalidate_action, simulate_action, verify_action,
    },
    summary::{Facts, allowance, sentence},
};
use arm::{Authorization, AuthorizationChange};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::StatusCode,
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use cataloger::{Catalog, ProgramVersion};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use solana_commitment_config::CommitmentConfig;
use solana_loader_v3_interface::{get_program_data_address, state::UpgradeableLoaderState};
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_sdk_ids::{bpf_loader_upgradeable, sysvar};
use std::sync::{Arc, RwLock};

pub const V1_BODY_LIMIT: usize = 262_144;

#[derive(Clone)]
pub struct V1State {
    pub journal: Journal,
    pub client: Arc<RpcClient>,
    pub feature_cache: FeatureCache,
    pub catalog: Arc<RwLock<Catalog>>,
}

impl V1State {
    pub fn new(
        journal: Journal,
        client: Arc<RpcClient>,
        feature_cache: FeatureCache,
        catalog: Catalog,
    ) -> Self {
        Self {
            journal,
            client,
            feature_cache,
            catalog: Arc::new(RwLock::new(catalog)),
        }
    }

    pub fn current_catalog(&self) -> Catalog {
        self.catalog
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_else(|_| Catalog::new(Vec::new()).expect("empty catalog"))
    }
}

type ApiResult<T> = Result<Json<T>, (StatusCode, Json<serde_json::Value>)>;

fn api_error(error: Error) -> (StatusCode, Json<serde_json::Value>) {
    let status = match &error {
        Error::NotFound => StatusCode::NOT_FOUND,
        Error::Conflict | Error::AmbiguousScope => StatusCode::CONFLICT,
        Error::InvalidSnapshot | Error::InvalidObservation(_) | Error::Adapter(_) => {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        Error::SimulationFailed(_) => StatusCode::UNPROCESSABLE_ENTITY,
        Error::Rpc(_) => StatusCode::BAD_GATEWAY,
        Error::Database(_) | Error::Json(_) | Error::ReplayMismatch => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    let body = match &error {
        Error::SimulationFailed(response) => serde_json::json!({
            "error": "Native simulation failed",
            "response": response,
        }),
        Error::Rpc(_) => serde_json::json!({ "error": "RPC provider unavailable" }),
        Error::Database(_) | Error::ReplayMismatch => {
            serde_json::json!({ "error": "Journal verification failed" })
        }
        other => serde_json::json!({ "error": other.to_string() }),
    };
    (status, Json(body))
}

fn parse_pubkey(raw: &str, label: &str) -> Result<Pubkey, (StatusCode, Json<serde_json::Value>)> {
    raw.parse().map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("Invalid {label} address") })),
        )
    })
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectQuery {
    pub protocols: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectBody {
    #[serde(default)]
    pub protocols: Vec<String>,
}

async fn inspect_wallet(
    State(state): State<V1State>,
    Path(address): Path<String>,
    Query(query): Query<InspectQuery>,
    body: Option<Json<InspectBody>>,
) -> ApiResult<WalletInspection> {
    let owner = parse_pubkey(&address, "wallet")?;
    let mut protocols = body.map(|Json(b)| b.protocols).unwrap_or_default();
    if protocols.is_empty()
        && let Some(csv) = query.protocols
    {
        protocols = csv
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
    }
    let catalog = state.current_catalog();
    let inspection = observe_wallet_in_process(
        &state.client,
        &state.journal,
        &state.feature_cache,
        &catalog,
        owner,
        &protocols,
    )
    .await
    .map_err(api_error)?;
    Ok(Json(inspection))
}

#[derive(Serialize)]
struct ObserveScopeResponse {
    id: String,
    scope_id: String,
    targets: Vec<crate::Target>,
}

/// In-process scope observation used by `demo.ts` and direct callers (eliminating CLI spawning).
async fn observe_scope(
    State(state): State<V1State>,
    Json(scope): Json<Scope>,
) -> ApiResult<ObserveScopeResponse> {
    let catalog = state.current_catalog();
    let snapshot = observe_catalogued_cached(
        &state.client,
        &state.journal,
        &state.feature_cache,
        scope,
        &catalog,
    )
    .await
    .map_err(api_error)?;
    let record = state
        .journal
        .ingest(snapshot, &catalog)
        .await
        .map_err(api_error)?;
    let scope_id = record.snapshot.scope_id().map_err(api_error)?;
    Ok(Json(ObserveScopeResponse {
        id: record.id,
        scope_id,
        targets: record.snapshot.targets,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiffRequest {
    pub before_snapshot_id: String,
    pub after_snapshot_id: String,
    #[serde(default)]
    pub allow_scope_change: bool,
}

#[derive(Serialize, Deserialize)]
pub struct DiffSummaryEntry {
    pub kind: String,
    pub authorization_id: String,
    pub plain_summary: String,
    pub allowance_label: String,
}

#[derive(Serialize, Deserialize)]
pub struct DiffResponse {
    pub scope_id: String,
    pub before_slot: u64,
    pub after_slot: u64,
    pub changes: Vec<AuthorizationChange>,
    pub summaries: Vec<DiffSummaryEntry>,
}

fn summarize_change(change: &AuthorizationChange, now: i64) -> DiffSummaryEntry {
    let (kind, grant, then): (&str, &Authorization, bool) = match change {
        AuthorizationChange::Added { authorization } => ("added", authorization, false),
        AuthorizationChange::Removed { authorization } => ("removed", authorization, true),
        AuthorizationChange::Changed { after, .. } => ("changed", after, false),
    };
    let facts = Facts {
        now: Some(now),
        then,
        ..Facts::default()
    };
    DiffSummaryEntry {
        kind: kind.into(),
        authorization_id: grant.id.clone(),
        plain_summary: sentence(grant, &facts),
        allowance_label: allowance(grant, None),
    }
}

async fn diff_snapshots(
    State(state): State<V1State>,
    Json(req): Json<DiffRequest>,
) -> ApiResult<DiffResponse> {
    let before = state
        .journal
        .replay(&req.before_snapshot_id)
        .await
        .map_err(api_error)?;
    let after = state
        .journal
        .replay(&req.after_snapshot_id)
        .await
        .map_err(api_error)?;
    let changes = if req.allow_scope_change {
        diff_wallet_records(&before, &after).map_err(api_error)?
    } else {
        diff_records(&before, &after).map_err(api_error)?
    };
    let scope_id = after.snapshot.scope_id().map_err(api_error)?;
    let now = after.snapshot.observation.unix_timestamp;
    let summaries = changes
        .iter()
        .map(|change| summarize_change(change, now))
        .collect();
    Ok(Json(DiffResponse {
        scope_id,
        before_slot: before.snapshot.observation.slot,
        after_slot: after.snapshot.observation.slot,
        changes,
        summaries,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareRevokeRequest {
    pub state_version: String,
    pub source: String,
    #[serde(default)]
    pub kind: Kind,
}

#[derive(Serialize, Deserialize)]
pub struct TransactionLifetime {
    pub blockhash: String,
    pub last_valid_block_height: u64,
}

#[derive(Serialize, Deserialize)]
pub struct PrepareRevokeResponse {
    pub simulation_id: String,
    pub state_version: String,
    pub cluster: String,
    pub min_context_slot: u64,
    pub signing_transaction_base64: String,
    pub lifetime: TransactionLifetime,
    pub changes: Vec<AuthorizationChange>,
    pub execution_agreement: bool,
}

async fn prepare_revoke(
    State(state): State<V1State>,
    Json(req): Json<PrepareRevokeRequest>,
) -> ApiResult<PrepareRevokeResponse> {
    let source = parse_pubkey(&req.source, "source")?;
    let simulated = simulate_action(
        &state.client,
        &state.journal,
        &req.state_version,
        source,
        req.kind,
    )
    .await
    .map_err(api_error)?;
    let replacement = simulated
        .response
        .value
        .replacement_blockhash
        .as_ref()
        .ok_or_else(|| {
            api_error(Error::InvalidObservation(
                "missing simulation blockhash lifetime",
            ))
        })?;
    Ok(Json(PrepareRevokeResponse {
        simulation_id: simulated.id,
        state_version: simulated.state_version,
        cluster: simulated.observation.cluster,
        min_context_slot: simulated.observation.slot,
        signing_transaction_base64: simulated.signing_transaction,
        lifetime: TransactionLifetime {
            blockhash: replacement.blockhash.clone(),
            last_valid_block_height: replacement.last_valid_block_height,
        },
        changes: simulated.changes,
        execution_agreement: true,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevalidateRevokeRequest {
    pub state_version: String,
    pub source: String,
    pub reviewed_transaction: String,
    #[serde(default)]
    pub kind: Kind,
}

#[derive(Serialize, Deserialize)]
pub struct RevalidateRevokeResponse {
    pub state_version: String,
    pub observation_id: String,
    pub slot: u64,
}

async fn revalidate_revoke(
    State(state): State<V1State>,
    Json(req): Json<RevalidateRevokeRequest>,
) -> ApiResult<RevalidateRevokeResponse> {
    let source = parse_pubkey(&req.source, "source")?;
    let result = revalidate_action(
        &state.client,
        &state.journal,
        &req.state_version,
        source,
        &req.reviewed_transaction,
        req.kind,
    )
    .await
    .map_err(api_error)?;
    Ok(Json(RevalidateRevokeResponse {
        state_version: result.state_version,
        observation_id: result.observation_id,
        slot: result.slot,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyRevokeRequest {
    pub state_version: String,
    pub source: String,
    pub signed_transaction: String,
    #[serde(default)]
    pub kind: Kind,
}

#[derive(Serialize, Deserialize)]
pub struct VerifyRevokeResponse {
    pub verification_id: String,
    pub signature: String,
    pub finalized_slot: u64,
    pub after_snapshot_id: String,
    pub changes: Vec<AuthorizationChange>,
    pub replay_url: String,
}

async fn verify_revoke(
    State(state): State<V1State>,
    Json(req): Json<VerifyRevokeRequest>,
) -> ApiResult<VerifyRevokeResponse> {
    let source = parse_pubkey(&req.source, "source")?;
    let verified = verify_action(
        &state.client,
        &state.journal,
        &req.state_version,
        source,
        &req.signed_transaction,
        req.kind,
    )
    .await
    .map_err(api_error)?;
    let signature = verified
        .transaction
        .transaction
        .transaction
        .decode()
        .and_then(|tx| tx.signatures.first().map(ToString::to_string))
        .unwrap_or_default();
    let replay_url = format!("/v1/evidence/revoke/{}", verified.verification_id);
    Ok(Json(VerifyRevokeResponse {
        verification_id: verified.verification_id,
        signature,
        finalized_slot: verified.transaction.slot,
        after_snapshot_id: verified.observation.id,
        changes: verified.changes,
        replay_url,
    }))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceQuery {
    #[serde(default)]
    pub include_elf: bool,
}

#[derive(Serialize, Deserialize)]
pub struct CompactRevokeEvidence {
    pub verification_id: String,
    pub kind: Kind,
    pub state_version: String,
    pub observation_id: String,
    pub signature: String,
    pub finalized_slot: u64,
    pub cluster: String,
    pub program_versions: Vec<ProgramVersion>,
    pub changes: Vec<AuthorizationChange>,
    pub bundle_sha256: String,
    pub replay_verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_elfs_base64: Option<std::collections::BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observation: Option<Record>,
}

async fn get_revoke_evidence(
    State(state): State<V1State>,
    Path(verification_id): Path<String>,
    Query(query): Query<EvidenceQuery>,
) -> ApiResult<CompactRevokeEvidence> {
    let verified = state
        .journal
        .replay_revoke(&verification_id)
        .await
        .map_err(api_error)?;
    let signature = verified
        .transaction
        .transaction
        .transaction
        .decode()
        .and_then(|tx| tx.signatures.first().map(ToString::to_string))
        .unwrap_or_default();
    let cluster = verified.observation.snapshot.observation.cluster.clone();
    let finalized_slot = verified.transaction.slot;
    let observation_id = verified.observation.id.clone();

    let canonical_payload = serde_json::to_vec(&(
        &verified.verification_id,
        &verified.kind,
        &verified.state_version,
        &observation_id,
        &signature,
        finalized_slot,
        &cluster,
        &verified.observation.versions,
        &verified.changes,
    ))
    .map_err(|e| api_error(Error::Json(e)))?;
    let bundle_sha256 = format!("sha256:{:x}", Sha256::digest(&canonical_payload));

    let (raw_elfs_base64, observation) = if query.include_elf {
        let offset = UpgradeableLoaderState::size_of_programdata_metadata();
        let mut elfs = std::collections::BTreeMap::new();
        for (addr, acc) in &verified.observation.snapshot.accounts {
            if acc.owner == bpf_loader_upgradeable::id()
                && !acc.executable
                && acc.data.len() > offset
                && matches!(
                    bincode::deserialize::<UpgradeableLoaderState>(&acc.data[..offset]),
                    Ok(UpgradeableLoaderState::ProgramData { .. })
                )
            {
                elfs.insert(addr.to_string(), STANDARD.encode(&acc.data[offset..]));
            }
        }
        (Some(elfs), Some(verified.observation.clone()))
    } else {
        (None, None)
    };

    Ok(Json(CompactRevokeEvidence {
        verification_id: verified.verification_id,
        kind: verified.kind,
        state_version: verified.state_version,
        observation_id,
        signature,
        finalized_slot,
        cluster,
        program_versions: verified.observation.versions,
        changes: verified.changes,
        bundle_sha256,
        replay_verified: true,
        raw_elfs_base64,
        observation,
    }))
}

#[derive(Serialize, Deserialize)]
pub struct ProgramIdentityResponse {
    pub cluster: String,
    pub program_id: String,
    pub programdata_address: String,
    pub deployment_slot: u64,
    pub observed_slot: u64,
    pub upgrade_authority: Option<String>,
    pub immutable: bool,
    pub catalogued: bool,
    pub identity: cataloger::executable::ExecutableIdentity,
    pub runtime: cataloger::executable::RuntimeEvidence,
    pub runtime_warnings: Vec<String>,
}

async fn get_program_identity(
    State(state): State<V1State>,
    Path(program_id_str): Path<String>,
) -> ApiResult<ProgramIdentityResponse> {
    let program_id = parse_pubkey(&program_id_str, "program")?;
    let programdata_address = get_program_data_address(&program_id);
    let keys = [program_id, programdata_address, sysvar::clock::id()];
    let (genesis_res, accounts_res) = tokio::join!(
        state.client.get_genesis_hash(),
        state
            .client
            .get_multiple_accounts_with_commitment(&keys, CommitmentConfig::finalized())
    );
    let cluster = genesis_res.map_err(|e| api_error(e.into()))?.to_string();
    let response = accounts_res.map_err(|e| api_error(e.into()))?;
    let [Some(program_acc), Some(data_acc), Some(clock_acc)] = response.value.as_slice() else {
        return Err(api_error(Error::NotFound));
    };
    if program_acc.owner != bpf_loader_upgradeable::id() || !program_acc.executable {
        return Err(api_error(Error::InvalidObservation(
            "program is not owned by BPF Loader v3",
        )));
    }
    let clock: solana_clock::Clock = bincode::deserialize(&clock_acc.data)
        .map_err(|_| api_error(Error::InvalidObservation("invalid bank clock")))?;
    if clock.slot != response.context.slot {
        return Err(api_error(Error::InvalidObservation(
            "clock/context slot mismatch",
        )));
    }
    let offset = UpgradeableLoaderState::size_of_programdata_metadata();
    if data_acc.data.len() <= offset {
        return Err(api_error(Error::InvalidObservation(
            "truncated loader programdata",
        )));
    }
    let UpgradeableLoaderState::ProgramData {
        slot: deployment_slot,
        upgrade_authority_address,
    } = bincode::deserialize(&data_acc.data[..offset])
        .map_err(|_| api_error(Error::InvalidObservation("invalid loader programdata")))?
    else {
        return Err(api_error(Error::InvalidObservation(
            "invalid loader programdata state",
        )));
    };
    let features = state
        .feature_cache
        .observe_for_epoch(
            &state.client,
            &state.journal,
            &cluster,
            clock.slot,
            clock.epoch,
        )
        .await
        .map_err(api_error)?;
    let (svm_features, runtime_warnings) = match features.runtime(clock.slot) {
        Ok(f) => (f, Vec::new()),
        Err(Error::InvalidObservation("feature unknown to the pinned runtime")) => {
            features.runtime_lenient(clock.slot).map_err(api_error)?
        }
        Err(other) => return Err(api_error(other)),
    };
    let elf = &data_acc.data[offset..];
    let identity = rpc::executable_identity(elf, &svm_features)
        .map_err(|_| api_error(Error::Adapter(catalyst_sdk::Error::UnsupportedVersion)))?;
    let active_json = serde_json::to_vec(&features.active).map_err(|e| api_error(Error::Json(e)))?;
    let runtime = cataloger::executable::RuntimeEvidence {
        revision: cataloger::executable::AGAVE_REVISION.into(),
        environment_hash: identity.environment_hash.clone(),
        evidence_reference: format!(
            "features:{cluster}:{}:sha256:{:x}",
            features.slot,
            Sha256::digest(&active_json)
        ),
    };
    let catalog = state.current_catalog();
    let catalogued = catalog
        .resolve(&cluster, &program_id, clock.slot, None)
        .ok()
        .is_some_and(|version| {
            version
                .verify_execution(programdata_address, clock.slot, &identity)
                .is_ok()
        });
    Ok(Json(ProgramIdentityResponse {
        cluster,
        program_id: program_id.to_string(),
        programdata_address: programdata_address.to_string(),
        deployment_slot,
        observed_slot: clock.slot,
        upgrade_authority: upgrade_authority_address.map(|k| k.to_string()),
        immutable: upgrade_authority_address.is_none(),
        catalogued,
        identity,
        runtime,
        runtime_warnings,
    }))
}

pub fn router(state: V1State) -> Router {
    Router::new()
        .route("/v1/wallets/:address/inspect", post(inspect_wallet))
        .route("/v1/observe", post(observe_scope))
        .route("/v1/diff", post(diff_snapshots))
        .route("/v1/actions/revoke/prepare", post(prepare_revoke))
        .route("/v1/actions/revoke/revalidate", post(revalidate_revoke))
        .route("/v1/actions/revoke/verify", post(verify_revoke))
        .route("/v1/evidence/revoke/:verification_id", get(get_revoke_evidence))
        .route("/v1/programs/:program_id/identity", get(get_program_identity))
        .layer(DefaultBodyLimit::max(V1_BODY_LIMIT))
        .with_state(state)
}
