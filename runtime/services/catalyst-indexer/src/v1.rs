//! `/v1` B2B HTTP API routes mounted in-process inside `authorization-api serve`.

use crate::{
    Error, Journal, Record,
    auth::{AuthState, TenantContext, generate_random_hex, require_v1_auth},
    batch_revoke::{
        BatchRevokePrepareRequest, BatchRevokePrepareResponse, BatchRevokeVerifyRequest,
        BatchRevokeVerifyResponse, prepare_batch_revoke, verify_batch_revoke,
    },
    catalog_manager::{CatalogManager, ProgramUpgradeEvent},
    diff_records, diff_wallet_records,
    features::FeatureCache,
    firewall::{SimulateTransactionRequest, SimulateTransactionResponse, simulate_preflight},
    market::{MarketClient, extract_action_source, is_spend_exposure_grant},
    ottersec::{OtterSecClient, OtterSecStatus},
    rpc::{
        self, Kind, Scope, WalletInspection, observe_catalogued_cached,
        observe_wallet_with_balances, revalidate_action, simulate_action, verify_action,
    },
    summary::{Facts, allowance, sentence},
};
use arm::{Authorization, AuthorizationChange};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{Extensions, StatusCode},
    routing::{delete, get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use cataloger::{Catalog, ProgramVersion};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use solana_commitment_config::CommitmentConfig;
use solana_loader_v3_interface::{get_program_data_address, state::UpgradeableLoaderState};
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_sdk_ids::{bpf_loader_upgradeable, sysvar};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, RwLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const V1_BODY_LIMIT: usize = 262_144;

#[derive(Clone)]
pub struct V1State {
    pub journal: Journal,
    pub client: Arc<RpcClient>,
    pub feature_cache: FeatureCache,
    pub catalog: Arc<RwLock<Catalog>>,
    pub catalog_manager: Option<CatalogManager>,
    pub market: MarketClient,
    pub ottersec: OtterSecClient,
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
            catalog_manager: None,
            market: MarketClient::from_env(),
            ottersec: OtterSecClient::disabled(),
        }
    }

    pub fn with_catalog_manager(mut self, catalog_manager: CatalogManager) -> Self {
        self.catalog_manager = Some(catalog_manager);
        self
    }

    pub fn with_market(mut self, market: MarketClient) -> Self {
        self.market = market;
        self
    }

    pub fn with_ottersec(mut self, ottersec: OtterSecClient) -> Self {
        self.ottersec = ottersec;
        self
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
    let mut catalog = state.current_catalog();
    if catalog.is_empty()
        && let Some(manager) = &state.catalog_manager
    {
        let _ = manager.refresh_catalog().await;
        catalog = state.current_catalog();
    }
    let (mut inspection, source_balances) = observe_wallet_with_balances(
        &state.client,
        &state.journal,
        &state.feature_cache,
        &catalog,
        owner,
        &protocols,
    )
    .await
    .map_err(api_error)?;
    state
        .market
        .enrich_inspection(&state.journal, &mut inspection, &source_balances)
        .await;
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofProvenance {
    pub label: String,
    pub verifier_kind: String,
    pub source_repo: String,
    pub source_commit: String,
    pub toolchain: String,
    pub proof_theorem: Option<String>,
    pub proof_axioms: Vec<String>,
    pub equiv_commit: Option<String>,
    pub artifact_url: Option<String>,
    pub registered_by_tenant: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramAttestation {
    /// `"certified"`, `"mismatch"`, or `"uncatalogued"`
    pub status: String,
    pub matched_registry_id: Option<String>,
    pub proof_provenance: Option<ProofProvenance>,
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
    pub unpadded_elf_hash: String,
    pub catalogued: bool,
    pub identity: cataloger::executable::ExecutableIdentity,
    pub runtime: cataloger::executable::RuntimeEvidence,
    pub runtime_warnings: Vec<String>,
    pub attestation: ProgramAttestation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ottersec: Option<OtterSecStatus>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterAttestationRequest {
    #[serde(default)]
    pub cluster: Option<String>,
    pub program_id: String,
    pub label: String,
    pub verifier_kind: String,
    pub expected_unpadded_elf_hash: String,
    pub expected_loaded_text_hash: String,
    pub expected_loaded_ro_hash: String,
    pub expected_sbpf_version: u32,
    pub source_repo: String,
    pub source_commit: String,
    pub toolchain: String,
    #[serde(default)]
    pub proof_theorem: Option<String>,
    #[serde(default)]
    pub proof_axioms: Vec<String>,
    #[serde(default)]
    pub equiv_commit: Option<String>,
    #[serde(default)]
    pub artifact_url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredAttestationView {
    pub id: String,
    pub cluster: String,
    pub program_id: String,
    pub label: String,
    pub verifier_kind: String,
    pub expected_unpadded_elf_hash: String,
    pub expected_loaded_text_hash: String,
    pub expected_loaded_ro_hash: String,
    pub expected_sbpf_version: u32,
    pub source_repo: String,
    pub source_commit: String,
    pub toolchain: String,
    pub proof_theorem: Option<String>,
    pub proof_axioms: Vec<String>,
    pub equiv_commit: Option<String>,
    pub artifact_url: Option<String>,
    pub registered_by_tenant: String,
    pub created_at: i64,
}

#[derive(sqlx::FromRow)]
struct CertifiedProgramRow {
    id: String,
    label: String,
    verifier_kind: String,
    expected_unpadded_elf_hash: String,
    expected_loaded_text_hash: String,
    expected_loaded_ro_hash: String,
    expected_sbpf_version: i64,
    source_repo: String,
    source_commit: String,
    toolchain: String,
    proof_theorem: Option<String>,
    proof_axioms_json: Option<String>,
    equiv_commit: Option<String>,
    artifact_url: Option<String>,
    registered_by_tenant: String,
    created_at: i64,
}

impl CertifiedProgramRow {
    fn to_provenance(&self) -> ProofProvenance {
        let proof_axioms = self
            .proof_axioms_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
            .unwrap_or_default();
        ProofProvenance {
            label: self.label.clone(),
            verifier_kind: self.verifier_kind.clone(),
            source_repo: self.source_repo.clone(),
            source_commit: self.source_commit.clone(),
            toolchain: self.toolchain.clone(),
            proof_theorem: self.proof_theorem.clone(),
            proof_axioms,
            equiv_commit: self.equiv_commit.clone(),
            artifact_url: self.artifact_url.clone(),
            registered_by_tenant: self.registered_by_tenant.clone(),
            created_at: self.created_at,
        }
    }
}

fn validate_sha256_prefixed(
    value: &str,
    field: &str,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    let valid = value
        .strip_prefix("sha256:")
        .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()));
    if !valid {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": format!("{field} must be sha256:<64 hex chars>") })),
        ));
    }
    Ok(())
}

pub(crate) async fn resolve_program_attestation(
    journal: &Journal,
    cluster: &str,
    program_id: &str,
    unpadded_elf_hash: &str,
    identity: &cataloger::executable::ExecutableIdentity,
) -> Result<ProgramAttestation, Error> {
    let rows: Vec<CertifiedProgramRow> = sqlx::query_as(
        "SELECT id, label, verifier_kind, expected_unpadded_elf_hash, expected_loaded_text_hash,
                expected_loaded_ro_hash, expected_sbpf_version, source_repo, source_commit,
                toolchain, proof_theorem, proof_axioms_json, equiv_commit, artifact_url,
                registered_by_tenant, created_at
         FROM certified_programs
         WHERE cluster = ? AND program_id = ?
         ORDER BY created_at DESC, id DESC",
    )
    .bind(cluster)
    .bind(program_id)
    .fetch_all(journal.pool())
    .await?;

    if rows.is_empty() {
        return Ok(ProgramAttestation {
            status: "uncatalogued".into(),
            matched_registry_id: None,
            proof_provenance: None,
        });
    }

    if let Some(matched) = rows.iter().find(|row| {
        row.expected_unpadded_elf_hash == unpadded_elf_hash
            && row.expected_loaded_text_hash == identity.loaded_text_hash
            && row.expected_loaded_ro_hash == identity.loaded_ro_hash
            && u32::try_from(row.expected_sbpf_version).ok() == Some(identity.sbpf_version)
    }) {
        return Ok(ProgramAttestation {
            status: "certified".into(),
            matched_registry_id: Some(matched.id.clone()),
            proof_provenance: Some(matched.to_provenance()),
        });
    }

    Ok(ProgramAttestation {
        status: "mismatch".into(),
        matched_registry_id: None,
        proof_provenance: Some(rows[0].to_provenance()),
    })
}

async fn register_program_attestation(
    State(state): State<V1State>,
    ext: Extensions,
    Json(req): Json<RegisterAttestationRequest>,
) -> Result<(StatusCode, Json<RegisteredAttestationView>), (StatusCode, Json<serde_json::Value>)> {
    let program_id = parse_pubkey(&req.program_id, "program")?;
    for (field, value) in [
        ("label", req.label.trim()),
        ("verifier_kind", req.verifier_kind.trim()),
        ("source_repo", req.source_repo.trim()),
        ("source_commit", req.source_commit.trim()),
        ("toolchain", req.toolchain.trim()),
    ] {
        if value.is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": format!("{field} must not be empty") })),
            ));
        }
    }
    validate_sha256_prefixed(&req.expected_unpadded_elf_hash, "expected_unpadded_elf_hash")?;
    validate_sha256_prefixed(&req.expected_loaded_text_hash, "expected_loaded_text_hash")?;
    validate_sha256_prefixed(&req.expected_loaded_ro_hash, "expected_loaded_ro_hash")?;
    if !matches!(req.expected_sbpf_version, 0 | 3) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "expected_sbpf_version must be 0 or 3" })),
        ));
    }
    let cluster = match req.cluster {
        Some(c) if !c.trim().is_empty() => c,
        _ => state
            .client
            .get_genesis_hash()
            .await
            .map_err(|e| api_error(e.into()))?
            .to_string(),
    };
    let id = format!("att_{}", generate_random_hex(12).map_err(api_error)?);
    let tenant_id = tenant_id_from_ext(&ext);
    let created_at = unix_now();
    let proof_axioms_json = if req.proof_axioms.is_empty() {
        None
    } else {
        Some(serde_json::to_string(&req.proof_axioms).map_err(|e| api_error(Error::Json(e)))?)
    };

    sqlx::query(
        "INSERT INTO certified_programs
         (id, cluster, program_id, label, verifier_kind, expected_unpadded_elf_hash,
          expected_loaded_text_hash, expected_loaded_ro_hash, expected_sbpf_version,
          source_repo, source_commit, toolchain, proof_theorem, proof_axioms_json,
          equiv_commit, artifact_url, registered_by_tenant, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&cluster)
    .bind(program_id.to_string())
    .bind(&req.label)
    .bind(&req.verifier_kind)
    .bind(&req.expected_unpadded_elf_hash)
    .bind(&req.expected_loaded_text_hash)
    .bind(&req.expected_loaded_ro_hash)
    .bind(i64::from(req.expected_sbpf_version))
    .bind(&req.source_repo)
    .bind(&req.source_commit)
    .bind(&req.toolchain)
    .bind(&req.proof_theorem)
    .bind(&proof_axioms_json)
    .bind(&req.equiv_commit)
    .bind(&req.artifact_url)
    .bind(&tenant_id)
    .bind(created_at)
    .execute(state.journal.pool())
    .await
    .map_err(|e| api_error(e.into()))?;

    if let Some(manager) = &state.catalog_manager {
        manager.watch_program(program_id);
    }

    Ok((
        StatusCode::CREATED,
        Json(RegisteredAttestationView {
            id,
            cluster,
            program_id: program_id.to_string(),
            label: req.label,
            verifier_kind: req.verifier_kind,
            expected_unpadded_elf_hash: req.expected_unpadded_elf_hash,
            expected_loaded_text_hash: req.expected_loaded_text_hash,
            expected_loaded_ro_hash: req.expected_loaded_ro_hash,
            expected_sbpf_version: req.expected_sbpf_version,
            source_repo: req.source_repo,
            source_commit: req.source_commit,
            toolchain: req.toolchain,
            proof_theorem: req.proof_theorem,
            proof_axioms: req.proof_axioms,
            equiv_commit: req.equiv_commit,
            artifact_url: req.artifact_url,
            registered_by_tenant: tenant_id,
            created_at,
        }),
    ))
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
    let unpadded_elf_hash = cataloger::executable::unpadded_elf_hash(elf);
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
    let mut attestation = resolve_program_attestation(
        &state.journal,
        &cluster,
        &program_id.to_string(),
        &unpadded_elf_hash,
        &identity,
    )
    .await
    .map_err(api_error)?;
    let ottersec = if attestation.status == "uncatalogued" {
        let lookup = state
            .ottersec
            .lookup(&cluster, &program_id.to_string(), &unpadded_elf_hash)
            .await;
        if let Some(osec) = &lookup
            && osec.is_verified
        {
            let provenance = ProofProvenance {
                label: osec
                    .lib_name
                    .clone()
                    .unwrap_or_else(|| "OtterSec Verified Build".into()),
                verifier_kind: "ottersec-verify".into(),
                source_repo: osec.repo_url.clone().unwrap_or_default(),
                source_commit: osec.commit.clone().unwrap_or_default(),
                toolchain: "solana-verify".into(),
                proof_theorem: None,
                proof_axioms: Vec::new(),
                equiv_commit: None,
                artifact_url: Some(osec.status_url.clone()),
                registered_by_tenant: "ottersec:verify.osec.io".into(),
                created_at: 0,
            };
            if osec.matches_observed_elf {
                attestation = ProgramAttestation {
                    status: "verified".into(),
                    matched_registry_id: Some(format!("ottersec:{program_id}")),
                    proof_provenance: Some(provenance),
                };
            } else {
                attestation = ProgramAttestation {
                    status: "mismatch".into(),
                    matched_registry_id: None,
                    proof_provenance: Some(provenance),
                };
            }
        }
        lookup
    } else {
        None
    };
    Ok(Json(ProgramIdentityResponse {
        cluster,
        program_id: program_id.to_string(),
        programdata_address: programdata_address.to_string(),
        deployment_slot,
        observed_slot: clock.slot,
        upgrade_authority: upgrade_authority_address.map(|k| k.to_string()),
        immutable: upgrade_authority_address.is_none(),
        unpadded_elf_hash,
        catalogued,
        identity,
        runtime,
        runtime_warnings,
        attestation,
        ottersec,
    }))
}

type HmacSha256 = Hmac<Sha256>;

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Compute `X-Velon-Signature: sha256=<hex>` over the exact webhook payload bytes.
pub fn sign_webhook_payload(secret: &str, body: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key size");
    mac.update(body);
    let result = mac.finalize().into_bytes();
    format!("sha256={}", hex::encode(result))
}

fn tenant_id_from_ext(ext: &Extensions) -> String {
    ext.get::<TenantContext>()
        .map(|ctx| ctx.tenant_id.clone())
        .unwrap_or_else(|| "default".into())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateMonitorRequest {
    pub address: String,
    #[serde(default)]
    pub cluster: Option<String>,
    #[serde(default)]
    pub protocols: Vec<String>,
    pub webhook_url: String,
    #[serde(default)]
    pub webhook_secret: Option<String>,
    #[serde(default = "default_poll_interval")]
    pub poll_interval_s: u64,
    #[serde(default)]
    pub max_total_usd_exposure: Option<f64>,
    #[serde(default)]
    pub max_single_grant_usd: Option<f64>,
    #[serde(default)]
    pub alert_on_24h_spike_pct: Option<f64>,
}

fn default_poll_interval() -> u64 {
    60
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MonitorView {
    pub id: String,
    pub tenant_id: String,
    pub cluster: String,
    pub address: String,
    pub protocols: Vec<String>,
    pub webhook_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webhook_secret: Option<String>,
    pub poll_interval_s: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_usd_exposure: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_single_grant_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alert_on_24h_spike_pct: Option<f64>,
    pub last_snapshot_id: Option<String>,
    pub last_slot: Option<u64>,
    pub active: bool,
}

#[derive(Clone, Debug)]
pub struct MonitorRow {
    pub id: String,
    pub tenant_id: String,
    pub cluster: String,
    pub address: String,
    pub protocols: Vec<String>,
    pub webhook_url: String,
    pub webhook_secret: String,
    pub poll_interval_s: u64,
    pub max_total_usd_exposure: Option<f64>,
    pub max_single_grant_usd: Option<f64>,
    pub alert_on_24h_spike_pct: Option<f64>,
    pub active_breaches: BTreeSet<String>,
    pub last_snapshot_id: Option<String>,
    pub last_slot: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MonitorAlertView {
    pub id: String,
    pub monitor_id: String,
    pub kind: String,
    pub before_snapshot_id: Option<String>,
    pub after_snapshot_id: Option<String>,
    pub payload: serde_json::Value,
    pub created_at: i64,
    pub delivered_at: Option<i64>,
    pub attempts: i64,
}

async fn create_monitor(
    State(state): State<V1State>,
    ext: Extensions,
    Json(req): Json<CreateMonitorRequest>,
) -> Result<(StatusCode, Json<MonitorView>), (StatusCode, Json<serde_json::Value>)> {
    let tenant_id = tenant_id_from_ext(&ext);
    let address = parse_pubkey(&req.address, "monitor")?.to_string();
    if !req.webhook_url.starts_with("https://") && !req.webhook_url.starts_with("http://") {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "webhook_url must start with http:// or https://" })),
        ));
    }
    if req.poll_interval_s == 0 || req.poll_interval_s > 86_400 {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "poll_interval_s must be between 1 and 86400" })),
        ));
    }
    for (field, value) in [
        ("max_total_usd_exposure", req.max_total_usd_exposure),
        ("max_single_grant_usd", req.max_single_grant_usd),
        ("alert_on_24h_spike_pct", req.alert_on_24h_spike_pct),
    ] {
        if let Some(v) = value
            && (!v.is_finite() || v <= 0.0)
        {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": format!("{field} must be a positive finite number") })),
            ));
        }
    }
    let cluster = match req.cluster {
        Some(c) if !c.trim().is_empty() => c.trim().to_owned(),
        _ => state
            .client
            .get_genesis_hash()
            .await
            .map_err(|e| api_error(e.into()))?
            .to_string(),
    };
    let protocols = if req.protocols.is_empty() {
        vec![
            "spl-token".into(),
            "token-2022".into(),
            "subscriptions".into(),
            "squads-v4".into(),
            "stake".into(),
        ]
    } else {
        req.protocols
    };
    let protocols_json = serde_json::to_string(&protocols).map_err(|e| api_error(Error::Json(e)))?;
    let id = format!("mon_{}", generate_random_hex(12).map_err(api_error)?);
    let webhook_secret = match req.webhook_secret {
        Some(s) if !s.is_empty() => s,
        _ => format!("whsec_{}", generate_random_hex(24).map_err(api_error)?),
    };

    sqlx::query(
        "INSERT INTO monitors (id, tenant_id, cluster, address, protocols_json, webhook_url, webhook_secret, poll_interval_s, max_total_usd_exposure, max_single_grant_usd, alert_on_24h_spike_pct, active_breaches_json, last_snapshot_id, last_slot, active)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, '{}', NULL, NULL, 1)",
    )
    .bind(&id)
    .bind(&tenant_id)
    .bind(&cluster)
    .bind(&address)
    .bind(&protocols_json)
    .bind(&req.webhook_url)
    .bind(&webhook_secret)
    .bind(i64::try_from(req.poll_interval_s).unwrap_or(60))
    .bind(req.max_total_usd_exposure)
    .bind(req.max_single_grant_usd)
    .bind(req.alert_on_24h_spike_pct)
    .execute(state.journal.pool())
    .await
    .map_err(|e| api_error(Error::Database(e)))?;

    Ok((
        StatusCode::CREATED,
        Json(MonitorView {
            id,
            tenant_id,
            cluster,
            address,
            protocols,
            webhook_url: req.webhook_url,
            webhook_secret: Some(webhook_secret),
            poll_interval_s: req.poll_interval_s,
            max_total_usd_exposure: req.max_total_usd_exposure,
            max_single_grant_usd: req.max_single_grant_usd,
            alert_on_24h_spike_pct: req.alert_on_24h_spike_pct,
            last_snapshot_id: None,
            last_slot: None,
            active: true,
        }),
    ))
}

#[derive(sqlx::FromRow)]
struct MonitorDbRow {
    id: String,
    tenant_id: String,
    cluster: String,
    address: String,
    protocols_json: String,
    webhook_url: String,
    webhook_secret: String,
    poll_interval_s: i64,
    max_total_usd_exposure: Option<f64>,
    max_single_grant_usd: Option<f64>,
    alert_on_24h_spike_pct: Option<f64>,
    active_breaches_json: String,
    last_snapshot_id: Option<String>,
    last_slot: Option<i64>,
    active: i64,
}

async fn list_monitors(
    State(state): State<V1State>,
    ext: Extensions,
) -> ApiResult<Vec<MonitorView>> {
    let tenant_id = tenant_id_from_ext(&ext);
    let rows: Vec<MonitorDbRow> = sqlx::query_as(
        "SELECT id, tenant_id, cluster, address, protocols_json, webhook_url, webhook_secret,
                poll_interval_s, max_total_usd_exposure, max_single_grant_usd,
                alert_on_24h_spike_pct, active_breaches_json, last_snapshot_id, last_slot, active
         FROM monitors WHERE tenant_id = ? AND active = 1 ORDER BY id ASC",
    )
    .bind(&tenant_id)
    .fetch_all(state.journal.pool())
    .await
    .map_err(|e| api_error(Error::Database(e)))?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let protocols: Vec<String> = serde_json::from_str(&row.protocols_json).unwrap_or_default();
        out.push(MonitorView {
            id: row.id,
            tenant_id: row.tenant_id,
            cluster: row.cluster,
            address: row.address,
            protocols,
            webhook_url: row.webhook_url,
            webhook_secret: None,
            poll_interval_s: u64::try_from(row.poll_interval_s).unwrap_or(60),
            max_total_usd_exposure: row.max_total_usd_exposure,
            max_single_grant_usd: row.max_single_grant_usd,
            alert_on_24h_spike_pct: row.alert_on_24h_spike_pct,
            last_snapshot_id: row.last_snapshot_id,
            last_slot: row.last_slot.and_then(|s| u64::try_from(s).ok()),
            active: row.active != 0,
        });
    }
    Ok(Json(out))
}

async fn delete_monitor(
    State(state): State<V1State>,
    ext: Extensions,
    Path(id): Path<String>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    let tenant_id = tenant_id_from_ext(&ext);
    let affected = sqlx::query(
        "UPDATE monitors SET active = 0 WHERE id = ? AND tenant_id = ? AND active = 1",
    )
    .bind(&id)
    .bind(&tenant_id)
    .execute(state.journal.pool())
    .await
    .map_err(|e| api_error(Error::Database(e)))?
    .rows_affected();
    if affected == 0 {
        return Err(api_error(Error::NotFound));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn list_monitor_alerts(
    State(state): State<V1State>,
    ext: Extensions,
    Path(id): Path<String>,
) -> ApiResult<Vec<MonitorAlertView>> {
    let tenant_id = tenant_id_from_ext(&ext);
    let owned: Option<String> =
        sqlx::query_scalar("SELECT id FROM monitors WHERE id = ? AND tenant_id = ?")
            .bind(&id)
            .bind(&tenant_id)
            .fetch_optional(state.journal.pool())
            .await
            .map_err(|e| api_error(Error::Database(e)))?;
    if owned.is_none() {
        return Err(api_error(Error::NotFound));
    }
    let rows: Vec<(
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        i64,
        Option<i64>,
        i64,
    )> = sqlx::query_as(
        "SELECT id, monitor_id, kind, before_snapshot_id, after_snapshot_id, payload_json, created_at, delivered_at, attempts
         FROM monitor_alerts WHERE monitor_id = ? ORDER BY created_at DESC, id DESC LIMIT 100",
    )
    .bind(&id)
    .fetch_all(state.journal.pool())
    .await
    .map_err(|e| api_error(Error::Database(e)))?;

    let mut out = Vec::with_capacity(rows.len());
    for (aid, mid, kind, before_id, after_id, payload_json, created_at, delivered_at, attempts) in
        rows
    {
        let payload: serde_json::Value =
            serde_json::from_str(&payload_json).unwrap_or(serde_json::Value::Null);
        out.push(MonitorAlertView {
            id: aid,
            monitor_id: mid,
            kind,
            before_snapshot_id: before_id,
            after_snapshot_id: after_id,
            payload,
            created_at,
            delivered_at,
            attempts,
        });
    }
    Ok(Json(out))
}

async fn load_active_monitors(journal: &Journal) -> Result<Vec<MonitorRow>, Error> {
    let rows: Vec<MonitorDbRow> = sqlx::query_as(
        "SELECT id, tenant_id, cluster, address, protocols_json, webhook_url, webhook_secret,
                poll_interval_s, max_total_usd_exposure, max_single_grant_usd,
                alert_on_24h_spike_pct, active_breaches_json, last_snapshot_id, last_slot, active
         FROM monitors WHERE active = 1 ORDER BY id ASC",
    )
    .fetch_all(journal.pool())
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let protocols: Vec<String> = serde_json::from_str(&row.protocols_json).unwrap_or_default();
        let active_breaches: BTreeSet<String> = serde_json::from_str::<BTreeMap<String, bool>>(
            &row.active_breaches_json,
        )
        .map(|m| m.into_iter().filter(|(_, v)| *v).map(|(k, _)| k).collect())
        .unwrap_or_default();
        out.push(MonitorRow {
            id: row.id,
            tenant_id: row.tenant_id,
            cluster: row.cluster,
            address: row.address,
            protocols,
            webhook_url: row.webhook_url,
            webhook_secret: row.webhook_secret,
            poll_interval_s: u64::try_from(row.poll_interval_s).unwrap_or(60).max(1),
            max_total_usd_exposure: row.max_total_usd_exposure,
            max_single_grant_usd: row.max_single_grant_usd,
            alert_on_24h_spike_pct: row.alert_on_24h_spike_pct,
            active_breaches,
            last_snapshot_id: row.last_snapshot_id,
            last_slot: row.last_slot.and_then(|s| u64::try_from(s).ok()),
        });
    }
    Ok(out)
}

/// Persist an alert in `monitor_alerts` and deliver it to `webhook_url` with HMAC-SHA256
/// `X-Velon-Signature` headers and exponential backoff retries.
pub async fn enqueue_and_deliver_alert(
    journal: &Journal,
    http: &reqwest::Client,
    monitor: &MonitorRow,
    kind: &str,
    before_snapshot_id: Option<&str>,
    after_snapshot_id: Option<&str>,
    payload: serde_json::Value,
) -> Result<MonitorAlertView, Error> {
    let alert_id = format!("alt_{}", generate_random_hex(12)?);
    let created_at = unix_now();
    let body_json = serde_json::to_string(&serde_json::json!({
        "alert_id": &alert_id,
        "monitor_id": &monitor.id,
        "tenant_id": &monitor.tenant_id,
        "kind": kind,
        "address": &monitor.address,
        "cluster": &monitor.cluster,
        "before_snapshot_id": before_snapshot_id,
        "after_snapshot_id": after_snapshot_id,
        "created_at": created_at,
        "data": payload,
    }))?;

    sqlx::query(
        "INSERT INTO monitor_alerts (id, monitor_id, kind, before_snapshot_id, after_snapshot_id, payload_json, created_at, delivered_at, attempts)
         VALUES (?, ?, ?, ?, ?, ?, ?, NULL, 0)",
    )
    .bind(&alert_id)
    .bind(&monitor.id)
    .bind(kind)
    .bind(before_snapshot_id)
    .bind(after_snapshot_id)
    .bind(&body_json)
    .bind(created_at)
    .execute(journal.pool())
    .await?;

    let signature = sign_webhook_payload(&monitor.webhook_secret, body_json.as_bytes());
    let backoffs = [
        Duration::from_millis(0),
        Duration::from_millis(200),
        Duration::from_millis(800),
    ];
    let mut delivered_at: Option<i64> = None;
    let mut attempts: i64 = 0;

    for delay in backoffs {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        attempts += 1;
        let _ = sqlx::query("UPDATE monitor_alerts SET attempts = ? WHERE id = ?")
            .bind(attempts)
            .bind(&alert_id)
            .execute(journal.pool())
            .await;
        let sent = http
            .post(&monitor.webhook_url)
            .header("Content-Type", "application/json")
            .header("X-Velon-Signature", &signature)
            .header("X-Velon-Event", kind)
            .header("X-Velon-Alert-Id", &alert_id)
            .body(body_json.clone())
            .timeout(Duration::from_secs(5))
            .send()
            .await;
        if let Ok(resp) = sent
            && resp.status().is_success()
        {
            let ts = unix_now();
            delivered_at = Some(ts);
            let _ = sqlx::query("UPDATE monitor_alerts SET delivered_at = ? WHERE id = ?")
                .bind(ts)
                .bind(&alert_id)
                .execute(journal.pool())
                .await;
            break;
        }
    }

    Ok(MonitorAlertView {
        id: alert_id,
        monitor_id: monitor.id.clone(),
        kind: kind.to_owned(),
        before_snapshot_id: before_snapshot_id.map(ToOwned::to_owned),
        after_snapshot_id: after_snapshot_id.map(ToOwned::to_owned),
        payload: serde_json::from_str(&body_json).unwrap_or(serde_json::Value::Null),
        created_at,
        delivered_at,
        attempts,
    })
}

/// Poll one active monitor once: observe wallet, diff against `last_snapshot_id`, persist and
/// deliver signed HMAC webhooks for `authority.added`, `authority.changed`, and `authority.removed`.
pub async fn poll_monitor_once(
    state: &V1State,
    http: &reqwest::Client,
    monitor: &MonitorRow,
) -> Result<Vec<MonitorAlertView>, Error> {
    let owner: Pubkey = monitor
        .address
        .parse()
        .map_err(|_| Error::InvalidObservation("invalid monitor address"))?;
    let mut catalog = state.current_catalog();
    if catalog.is_empty()
        && let Some(manager) = &state.catalog_manager
    {
        let _ = manager.refresh_catalog().await;
        catalog = state.current_catalog();
    }
    let (mut inspection, source_balances) = observe_wallet_with_balances(
        &state.client,
        &state.journal,
        &state.feature_cache,
        &catalog,
        owner,
        &monitor.protocols,
    )
    .await?;
    state
        .market
        .enrich_inspection(&state.journal, &mut inspection, &source_balances)
        .await;

    let mut emitted = Vec::new();
    let new_snapshot_id = inspection.state_version.clone();
    let new_slot = inspection.slot;

    let prev_record = if let Some(prev_id) = &monitor.last_snapshot_id {
        state.journal.replay(prev_id).await.ok()
    } else {
        None
    };

    if let Some(prev_id) = &monitor.last_snapshot_id {
        if new_snapshot_id.as_deref() != Some(prev_id.as_str()) {
            let changes = match (&new_snapshot_id, prev_record.as_ref()) {
                (Some(after_id), Some(before_rec)) => {
                    if let Ok(after_rec) = state.journal.replay(after_id).await {
                        diff_wallet_records(before_rec, &after_rec).unwrap_or_default()
                    } else {
                        Vec::new()
                    }
                }
                // All delegations cleared -> every grant in `before_rec` was removed.
                (None, Some(before_rec)) => {
                    if let crate::Projection::Compiled { authorizations } = &before_rec.projection {
                        authorizations
                            .iter()
                            .cloned()
                            .map(|a| AuthorizationChange::Removed {
                                authorization: Box::new(a),
                            })
                            .collect()
                    } else {
                        Vec::new()
                    }
                }
                _ => Vec::new(),
            };
            for change in changes {
                let kind = match &change {
                    AuthorizationChange::Added { .. } => "authority.added",
                    AuthorizationChange::Changed { .. } => "authority.changed",
                    AuthorizationChange::Removed { .. } => "authority.removed",
                };
                let summary = summarize_change(&change, inspection.unix_timestamp);
                let alert = enqueue_and_deliver_alert(
                    &state.journal,
                    http,
                    monitor,
                    kind,
                    Some(prev_id.as_str()),
                    new_snapshot_id.as_deref(),
                    serde_json::json!({
                        "change": change,
                        "summary": summary,
                        "slot": new_slot,
                    }),
                )
                .await?;
                emitted.push(alert);
            }
        }

        // Quantum Bunker Mode transition alerts (`stake.bunker_expiring`, `stake.bunker_expired`).
        if !inspection.stake_postures.is_empty() {
            let prev_postures: BTreeMap<String, String> = prev_record
                .as_ref()
                .map(|rec| {
                    crate::stake_bunker_assessments(
                        &rec.snapshot,
                        catalyst_sdk::stake::DEFAULT_WARNING_WINDOW_SECONDS,
                        catalyst_sdk::stake::DEFAULT_WARNING_WINDOW_EPOCHS,
                    )
                    .into_iter()
                    .map(|a| (a.stake_account.to_string(), a.posture.as_str().to_owned()))
                    .collect()
                })
                .unwrap_or_default();
            for posture in &inspection.stake_postures {
                let prev_state = prev_postures.get(&posture.stake_account).map(String::as_str);
                let alert_kind = match posture.posture.as_str() {
                    "expiring_soon" if prev_state != Some("expiring_soon") => {
                        Some("stake.bunker_expiring")
                    }
                    "expired" if prev_state != Some("expired") => Some("stake.bunker_expired"),
                    _ => None,
                };
                if let Some(kind) = alert_kind {
                    let alert = enqueue_and_deliver_alert(
                        &state.journal,
                        http,
                        monitor,
                        kind,
                        Some(prev_id.as_str()),
                        new_snapshot_id.as_deref(),
                        serde_json::json!({
                            "stake_account": posture.stake_account,
                            "previous_posture": prev_state,
                            "posture": posture,
                            "slot": new_slot,
                        }),
                    )
                    .await?;
                    emitted.push(alert);
                }
            }
        }
    } else if monitor.last_slot.is_some() && !inspection.authorizations.is_empty() {
        // Transition from previously-empty baseline to newly added authorizations.
        for auth in &inspection.authorizations {
            let change = AuthorizationChange::Added {
                authorization: Box::new(auth.authorization.clone()),
            };
            let summary = summarize_change(&change, inspection.unix_timestamp);
            let alert = enqueue_and_deliver_alert(
                &state.journal,
                http,
                monitor,
                "authority.added",
                None,
                new_snapshot_id.as_deref(),
                serde_json::json!({
                    "change": change,
                    "summary": summary,
                    "slot": new_slot,
                }),
            )
            .await?;
            emitted.push(alert);
        }
    }

    // Evaluate USD-threshold kill-switch policies on EVERY poll cycle, even when no on-chain
    // authority changed (e.g., a long-tail token pumps past `max_single_grant_usd` or
    // `max_total_usd_exposure`, or spikes >= `alert_on_24h_spike_pct`).
    let mut curr_breaches: BTreeSet<String> = BTreeSet::new();
    let mut pending_breach_payloads: Vec<(String, serde_json::Value)> = Vec::new();

    if let Some(max_single) = monitor.max_single_grant_usd {
        for auth in &inspection.authorizations {
            if !is_spend_exposure_grant(auth) {
                continue;
            }
            if let Some(mkt) = &auth.market
                && let Some(nom) = mkt.nominal_usd_at_risk
                && nom > max_single
            {
                let key = format!("grant:{}", auth.authorization.id);
                curr_breaches.insert(key.clone());
                if !monitor.active_breaches.contains(&key) {
                    let source = extract_action_source(auth);
                    pending_breach_payloads.push((
                        key,
                        serde_json::json!({
                            "reason": "max_single_grant_usd",
                            "threshold": max_single,
                            "observed_value": nom,
                            "state_version": auth.state_version,
                            "authorization_id": auth.authorization.id,
                            "protocol": auth.authorization.native_context.protocol,
                            "source": source,
                            "mint": mkt.mint,
                            "symbol": mkt.symbol,
                            "nominal_usd_at_risk": nom,
                            "realizable_drain_usd": mkt.realizable_drain_usd,
                            "revocable": auth.revocable,
                            "revoke_prepare_request": {
                                "state_version": auth.state_version,
                                "source": source,
                                "kind": "revoke",
                            },
                            "slot": new_slot,
                        }),
                    ));
                }
            }
        }
    }

    if let Some(max_total) = monitor.max_total_usd_exposure
        && let Some(summary) = &inspection.economy_summary
        && summary.total_nominal_usd_at_risk > max_total
    {
        let key = "total_usd".to_owned();
        curr_breaches.insert(key.clone());
        if !monitor.active_breaches.contains(&key) {
            let highest = summary.highest_risk_authority.as_ref();
            let state_ver = highest
                .and_then(|h| h.state_version.clone())
                .or_else(|| new_snapshot_id.clone());
            let source = highest.map(|h| h.source.clone());
            let mint = highest.map(|h| h.mint.clone());
            let revocable = highest.is_some_and(|h| h.revocable);
            pending_breach_payloads.push((
                key,
                serde_json::json!({
                    "reason": "max_total_usd_exposure",
                    "threshold": max_total,
                    "observed_value": summary.total_nominal_usd_at_risk,
                    "state_version": state_ver,
                    "source": source,
                    "mint": mint,
                    "symbol": highest.and_then(|h| h.symbol.clone()),
                    "nominal_usd_at_risk": summary.total_nominal_usd_at_risk,
                    "realizable_drain_usd": summary.total_realizable_drain_usd,
                    "revocable": revocable,
                    "highest_risk_authority": highest,
                    "revoke_prepare_request": state_ver.as_ref().zip(source.as_ref()).map(|(sv, src)| serde_json::json!({
                        "state_version": sv,
                        "source": src,
                        "kind": "revoke",
                    })),
                    "slot": new_slot,
                }),
            ));
        }
    }

    if let Some(spike_pct) = monitor.alert_on_24h_spike_pct {
        for auth in &inspection.authorizations {
            if !is_spend_exposure_grant(auth) {
                continue;
            }
            if let Some(mkt) = &auth.market
                && let Some(pct) = mkt.price_change_24h_pct
                && pct >= spike_pct
            {
                let key = format!("spike:{}:{}", auth.authorization.id, mkt.mint);
                curr_breaches.insert(key.clone());
                if !monitor.active_breaches.contains(&key) {
                    let source = extract_action_source(auth);
                    pending_breach_payloads.push((
                        key,
                        serde_json::json!({
                            "reason": "alert_on_24h_spike_pct",
                            "threshold": spike_pct,
                            "observed_value": pct,
                            "state_version": auth.state_version,
                            "authorization_id": auth.authorization.id,
                            "protocol": auth.authorization.native_context.protocol,
                            "source": source,
                            "mint": mkt.mint,
                            "symbol": mkt.symbol,
                            "nominal_usd_at_risk": mkt.nominal_usd_at_risk,
                            "realizable_drain_usd": mkt.realizable_drain_usd,
                            "revocable": auth.revocable,
                            "revoke_prepare_request": {
                                "state_version": auth.state_version,
                                "source": source,
                                "kind": "revoke",
                            },
                            "slot": new_slot,
                        }),
                    ));
                }
            }
        }
    }

    for (_, payload) in pending_breach_payloads {
        let alert = enqueue_and_deliver_alert(
            &state.journal,
            http,
            monitor,
            "exposure.threshold_breached",
            monitor.last_snapshot_id.as_deref(),
            new_snapshot_id.as_deref(),
            payload,
        )
        .await?;
        emitted.push(alert);
    }

    let breaches_map: BTreeMap<String, bool> =
        curr_breaches.into_iter().map(|k| (k, true)).collect();
    let active_breaches_json = serde_json::to_string(&breaches_map)?;

    sqlx::query(
        "UPDATE monitors SET last_snapshot_id = ?, last_slot = ?, active_breaches_json = ? WHERE id = ?",
    )
    .bind(&new_snapshot_id)
    .bind(i64::try_from(new_slot).unwrap_or(i64::MAX))
    .bind(&active_breaches_json)
    .bind(&monitor.id)
    .execute(state.journal.pool())
    .await?;

    Ok(emitted)
}

/// Poll every currently active monitor once (useful for tests and explicit sweeps).
pub async fn poll_all_monitors_once(
    state: &V1State,
    http: &reqwest::Client,
) -> Result<Vec<MonitorAlertView>, Error> {
    let monitors = load_active_monitors(&state.journal).await?;
    let mut alerts = Vec::new();
    for monitor in &monitors {
        if let Ok(mut found) = poll_monitor_once(state, http, monitor).await {
            alerts.append(&mut found);
        }
    }
    Ok(alerts)
}

/// Emit `program.upgraded` / `program.authority_changed` alerts to every active monitor on that cluster.
pub async fn emit_program_upgrade_alerts(
    state: &V1State,
    http: &reqwest::Client,
    event: &ProgramUpgradeEvent,
) -> Result<Vec<MonitorAlertView>, Error> {
    let monitors = load_active_monitors(&state.journal).await?;
    let mut alerts = Vec::new();
    let payload = serde_json::to_value(event)?;
    for monitor in &monitors {
        if monitor.cluster != event.cluster {
            continue;
        }
        let alert = enqueue_and_deliver_alert(
            &state.journal,
            http,
            monitor,
            &event.kind,
            monitor.last_snapshot_id.as_deref(),
            monitor.last_snapshot_id.as_deref(),
            payload.clone(),
        )
        .await?;
        alerts.push(alert);
    }
    Ok(alerts)
}

/// Background Tokio task polling active monitors on their `poll_interval_s` schedules.
pub fn spawn_monitor_worker(state: V1State) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let http = reqwest::Client::new();
        let mut last_run: BTreeMap<String, Instant> = BTreeMap::new();
        loop {
            if let Ok(monitors) = load_active_monitors(&state.journal).await {
                let now = Instant::now();
                for monitor in monitors {
                    let due = last_run.get(&monitor.id).is_none_or(|prev| {
                        now.duration_since(*prev) >= Duration::from_secs(monitor.poll_interval_s)
                    });
                    if due {
                        last_run.insert(monitor.id.clone(), now);
                        let _ = poll_monitor_once(&state, &http, &monitor).await;
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
}

async fn simulate_transaction_firewall(
    State(state): State<V1State>,
    Json(req): Json<SimulateTransactionRequest>,
) -> ApiResult<SimulateTransactionResponse> {
    let resp = simulate_preflight(&state, req).await.map_err(api_error)?;
    Ok(Json(resp))
}

async fn batch_prepare_revoke(
    State(state): State<V1State>,
    Json(req): Json<BatchRevokePrepareRequest>,
) -> ApiResult<BatchRevokePrepareResponse> {
    let resp = prepare_batch_revoke(&state, req).await.map_err(api_error)?;
    Ok(Json(resp))
}

async fn batch_verify_revoke(
    State(state): State<V1State>,
    Json(req): Json<BatchRevokeVerifyRequest>,
) -> ApiResult<BatchRevokeVerifyResponse> {
    let resp = verify_batch_revoke(&state, req).await.map_err(api_error)?;
    Ok(Json(resp))
}

pub fn router(state: V1State) -> Router {
    Router::new()
        .route("/v1/wallets/:address/inspect", post(inspect_wallet))
        .route("/v1/transactions/simulate", post(simulate_transaction_firewall))
        .route("/v1/observe", post(observe_scope))
        .route("/v1/diff", post(diff_snapshots))
        .route("/v1/actions/revoke/prepare", post(prepare_revoke))
        .route("/v1/actions/revoke/revalidate", post(revalidate_revoke))
        .route("/v1/actions/revoke/verify", post(verify_revoke))
        .route("/v1/actions/revoke/batch-prepare", post(batch_prepare_revoke))
        .route("/v1/actions/revoke/batch-verify", post(batch_verify_revoke))
        .route("/v1/evidence/revoke/:verification_id", get(get_revoke_evidence))
        .route("/v1/programs/attestations", post(register_program_attestation))
        .route("/v1/programs/:program_id/identity", get(get_program_identity))
        .route("/v1/monitors", post(create_monitor).get(list_monitors))
        .route("/v1/monitors/:id", delete(delete_monitor))
        .route("/v1/monitors/:id/alerts", get(list_monitor_alerts))
        .layer(DefaultBodyLimit::max(V1_BODY_LIMIT))
        .with_state(state)
}

/// Production `/v1/*` router protected by Bearer API key authentication and per-tenant RPM limits.
pub fn router_with_auth(state: V1State, auth: AuthState) -> Router {
    router(state).layer(axum::middleware::from_fn_with_state(auth, require_v1_auth))
}
