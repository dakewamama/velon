//! One-Slot Atomic Panic Kill-Switch (`POST /v1/actions/revoke/batch-prepare` and `batch-verify`).
//!
//! Packs all revocable SPL Token and Token-2022 delegates for a wallet into one (or chunked)
//! canonical legacy Solana transactions, executes the full multi-instruction chain inside local
//! Agave 4.3.2 Mollusk SVM under the cluster's exact activated features, asserts byte-for-byte
//! execution agreement with Solana RPC simulation for every target account, and fails closed on
//! any binary mismatch, unknown feature, non-allowlisted Token-2022 extension, or RPC disagreement.

use crate::{
    Error, Origin, Record, Snapshot, Target,
    market::round_usd_public,
    rpc::{self, observe_wallet_with_balances},
    v1::V1State,
};
use arm::{Authorization, AuthorizationChange, Capability};
use base64::{Engine, engine::general_purpose::STANDARD};
use catalyst_sdk::{self as sdk, Adapter, Error as AdapterError, spl, token2022};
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
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use solana_rpc_client_api::{
    config::{
        RpcSimulateTransactionAccountsConfig, RpcSimulateTransactionConfig, RpcTransactionConfig,
    },
    request::RpcRequest,
};
use solana_sdk_ids::{bpf_loader_upgradeable, sysvar};
use solana_transaction::{Hash, Instruction, Message, Transaction};
use solana_transaction_status_client_types::{
    EncodedConfirmedTransactionWithStatusMeta, EncodedTransaction, TransactionBinaryEncoding,
    UiTransactionEncoding,
};
use spl_token_2022_interface::{
    extension::StateWithExtensions,
    state::{Account as Token2022Account, Mint as Token2022Mint},
};
use spl_token_interface::state::{Account as SplTokenAccount, Mint as SplMint};
use std::collections::{BTreeMap, BTreeSet};

const DEFAULT_MAX_IX_PER_TX: usize = 18;
const HARD_MAX_IX_PER_TX: usize = 20;
const BASE_CU_OVERHEAD: u32 = 1_000;
const CU_PER_REVOKE: u32 = 10_000;
const PRIORITY_MICRO_LAMPORTS: u64 = 1_000;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchRevokePrepareRequest {
    pub wallet: String,
    #[serde(default)]
    pub state_versions: Vec<String>,
    #[serde(default)]
    pub sources: Option<Vec<String>>,
    #[serde(default)]
    pub max_instructions_per_tx: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TransactionLifetime {
    pub blockhash: String,
    pub last_valid_block_height: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PreparedBatchTransaction {
    pub chunk_index: usize,
    pub signing_transaction_base64: String,
    pub lifetime: TransactionLifetime,
    pub sources: Vec<String>,
    pub instruction_count: usize,
    pub execution_agreement: bool,
    pub changes: Vec<AuthorizationChange>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SkippedRevokeTarget {
    pub source: String,
    pub protocol: String,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchRevokePrepareResponse {
    pub batch_simulation_id: String,
    pub wallet: String,
    pub cluster: String,
    pub min_context_slot: u64,
    pub state_versions: Vec<String>,
    pub transactions: Vec<PreparedBatchTransaction>,
    pub total_revoked_count: usize,
    pub skipped_unrevocable: Vec<SkippedRevokeTarget>,
    pub eliminated_nominal_usd: f64,
    pub eliminated_realizable_drain_usd: f64,
    pub market_status: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchRevokeVerifyRequest {
    pub wallet: String,
    pub signed_transaction: String,
    pub sources: Vec<String>,
    #[serde(default)]
    pub state_versions: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchRevokeVerifyResponse {
    pub verification_id: String,
    pub signature: String,
    pub finalized_slot: u64,
    pub wallet: String,
    pub verified_sources: Vec<String>,
    pub removed_count: usize,
    pub all_delegates_cleared: bool,
}

struct RevocableItem {
    source: Pubkey,
    program: Pubkey,
    mint: Pubkey,
    instruction: Instruction,
    before_account: Account,
    program_elf: Vec<u8>,
    removed_auth: Authorization,
    raw_amount: u64,
    raw_delegated: u64,
    decimals: Option<u8>,
}

fn find_account(snapshot: &Snapshot, key: Pubkey) -> Option<&Account> {
    snapshot
        .accounts
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, acc)| acc)
}

fn extract_program_elf(snapshot: &Snapshot, program: Pubkey) -> Result<Vec<u8>, Error> {
    let offset = UpgradeableLoaderState::size_of_programdata_metadata();
    let pda = get_program_data_address(&program);
    let acc = find_account(snapshot, pda).ok_or(AdapterError::InsufficientEvidence)?;
    if acc.data.len() <= offset {
        return Err(Error::InvalidObservation("truncated programdata"));
    }
    Ok(acc.data[offset..].to_vec())
}

fn extract_clock(snapshot: &Snapshot) -> Result<Clock, Error> {
    let acc = find_account(snapshot, sysvar::clock::id()).ok_or(AdapterError::InsufficientEvidence)?;
    let clock: Clock =
        bincode::deserialize(&acc.data).map_err(|_| Error::InvalidObservation("invalid bank clock"))?;
    if clock.slot != snapshot.observation.slot {
        return Err(Error::InvalidObservation("invalid bank clock"));
    }
    Ok(clock)
}

fn make_adapter_context(
    record: &Record,
    program: Pubkey,
    auth: &Authorization,
) -> Result<sdk::Context, Error> {
    let version = record
        .versions
        .iter()
        .find(|v| v.program_id == program)
        .ok_or(AdapterError::UnsupportedVersion)?;
    if auth.native_context.deployment != version.deployment
        || auth.native_context.program_version != version.version
    {
        return Err(AdapterError::UnsupportedVersion.into());
    }
    Ok(sdk::Context {
        program_id: program,
        native: auth.native_context.clone(),
        evidence: auth.evidence.clone(),
    })
}

fn check_delegate_cleared(acc: &Account) -> bool {
    if acc.owner == spl_token_interface::id() && acc.data.len() == SplTokenAccount::LEN {
        SplTokenAccount::unpack(&acc.data)
            .is_ok_and(|t| Option::<Pubkey>::from(t.delegate).is_none() && t.delegated_amount == 0)
    } else if acc.owner == spl_token_2022_interface::id() && acc.data.len() >= 165 {
        StateWithExtensions::<Token2022Account>::unpack(&acc.data).is_ok_and(|t| {
            Option::<Pubkey>::from(t.base.delegate).is_none() && t.base.delegated_amount == 0
        })
    } else {
        false
    }
}

fn accounts_agree_for_token(executed: &Account, simulated: &Account) -> bool {
    executed.lamports == simulated.lamports
        && executed.owner == simulated.owner
        && executed.executable == simulated.executable
        && executed.data == simulated.data
}

/// Prepare one or more dual-verified atomic batch revoke transactions for a wallet.
pub async fn prepare_batch_revoke(
    state: &V1State,
    req: BatchRevokePrepareRequest,
) -> Result<BatchRevokePrepareResponse, Error> {
    let wallet: Pubkey = req
        .wallet
        .parse()
        .map_err(|_| Error::InvalidObservation("invalid wallet pubkey"))?;
    let max_per_tx = req
        .max_instructions_per_tx
        .unwrap_or(DEFAULT_MAX_IX_PER_TX)
        .clamp(1, HARD_MAX_IX_PER_TX);

    let source_filter: Option<BTreeSet<Pubkey>> = match &req.sources {
        Some(list) => {
            let mut set = BTreeSet::new();
            for s in list {
                let pk: Pubkey = s
                    .parse()
                    .map_err(|_| Error::InvalidObservation("invalid source pubkey in filter"))?;
                set.insert(pk);
            }
            Some(set)
        }
        None => None,
    };

    // Resolve snapshot records either from explicit state_versions or by observing wallet fresh in-process.
    let mut state_versions = req.state_versions.clone();
    let mut fresh_balances: BTreeMap<String, (u64, Option<u8>, Option<String>)> = BTreeMap::new();
    if state_versions.is_empty() {
        let mut catalog = state.current_catalog();
        if catalog.is_empty()
            && let Some(manager) = &state.catalog_manager
        {
            let _ = manager.refresh_catalog().await;
            catalog = state.current_catalog();
        }
        let protocols = vec!["spl-token".to_owned(), "token-2022".to_owned()];
        let (inspection, balances) = observe_wallet_with_balances(
            &state.client,
            &state.journal,
            &state.feature_cache,
            &catalog,
            wallet,
            &protocols,
        )
        .await?;
        state_versions = inspection.state_versions;
        fresh_balances = balances;
    }

    let cluster = state.client.get_genesis_hash().await?.to_string();
    let mut records: Vec<Record> = Vec::with_capacity(state_versions.len());
    for id in &state_versions {
        let rec = state.journal.replay(id).await?;
        if rec.snapshot.observation.origin != Origin::Finalized {
            return Err(Error::InvalidObservation("finalized evidence required"));
        }
        if rec.snapshot.observation.cluster != cluster {
            return Err(Error::InvalidObservation("cluster genesis mismatch"));
        }
        records.push(rec);
    }

    let mut revocable_items: Vec<RevocableItem> = Vec::new();
    let mut seen_sources: BTreeSet<Pubkey> = BTreeSet::new();
    let mut skipped_unrevocable: Vec<SkippedRevokeTarget> = Vec::new();
    let mut base_slot: u64 = 0;
    let mut strict_features = None;
    let mut latest_clock: Option<Clock> = None;
    let mut wallet_account: Option<Account> = None;

    for record in &records {
        let snapshot = &record.snapshot;
        // Strict fail-closed feature verification (never lenient for execution!).
        let feats = snapshot
            .features
            .as_ref()
            .ok_or(AdapterError::InsufficientEvidence)?
            .runtime(snapshot.observation.slot)?;
        let clk = extract_clock(snapshot)?;
        if snapshot.observation.slot >= base_slot {
            base_slot = snapshot.observation.slot;
            strict_features = Some(feats);
            latest_clock = Some(clk);
        }
        if wallet_account.is_none()
            && let Some(acc) = find_account(snapshot, wallet)
        {
            wallet_account = Some(acc.clone());
        }

        let compiled_auths: BTreeMap<String, Authorization> = match &record.projection {
            crate::Projection::Compiled { authorizations } => authorizations
                .iter()
                .map(|a| (a.id.clone(), a.clone()))
                .collect(),
            _ => BTreeMap::new(),
        };

        for target in &snapshot.targets {
            match target {
                Target::SplDelegate { source } => {
                    if let Some(f) = &source_filter
                        && !f.contains(source)
                    {
                        continue;
                    }
                    if !seen_sources.insert(*source) {
                        continue;
                    }
                    let Ok(spl_state) = crate::spl_state(snapshot, *source) else {
                        skipped_unrevocable.push(SkippedRevokeTarget {
                            source: source.to_string(),
                            protocol: "spl-token".into(),
                            reason: "missing token or owner account in snapshot".into(),
                        });
                        continue;
                    };
                    let Ok(parsed) = SplTokenAccount::unpack(&spl_state.account.data) else {
                        continue;
                    };
                    if Option::<Pubkey>::from(parsed.delegate).is_none() {
                        continue;
                    }
                    if parsed.owner != wallet {
                        skipped_unrevocable.push(SkippedRevokeTarget {
                            source: source.to_string(),
                            protocol: "spl-token".into(),
                            reason: "token account owner does not match requested wallet".into(),
                        });
                        continue;
                    }
                    let Some(auth) = compiled_auths
                        .values()
                        .find(|a| {
                            a.resource.id == source.to_string()
                                && a.capability == Capability::Spend
                                && a.native_context.protocol == "spl-token"
                        })
                        .cloned()
                    else {
                        skipped_unrevocable.push(SkippedRevokeTarget {
                            source: source.to_string(),
                            protocol: "spl-token".into(),
                            reason: "no spend authorization compiled for token account".into(),
                        });
                        continue;
                    };
                    let ctx = make_adapter_context(record, spl_token_interface::id(), &auth)?;
                    match spl::DelegateAdapter.actions(&auth, &spl_state, &ctx) {
                        Ok(actions) if !actions.is_empty() => {
                            let action = &actions[0];
                            let Some(ix) = action.instructions.first().cloned() else {
                                continue;
                            };
                            let elf = extract_program_elf(snapshot, spl_token_interface::id())?;
                            let decimals = find_account(snapshot, parsed.mint)
                                .and_then(|m| SplMint::unpack(&m.data).ok())
                                .map(|m| m.decimals)
                                .or_else(|| {
                                    fresh_balances
                                        .get(&source.to_string())
                                        .and_then(|(_, d, _)| *d)
                                });
                            revocable_items.push(RevocableItem {
                                source: *source,
                                program: spl_token_interface::id(),
                                mint: parsed.mint,
                                instruction: ix,
                                before_account: spl_state.account.clone(),
                                program_elf: elf,
                                removed_auth: auth,
                                raw_amount: parsed.amount,
                                raw_delegated: parsed.delegated_amount,
                                decimals,
                            });
                        }
                        Ok(_) => {
                            skipped_unrevocable.push(SkippedRevokeTarget {
                                source: source.to_string(),
                                protocol: "spl-token".into(),
                                reason: "account is frozen or non-revocable".into(),
                            });
                        }
                        Err(e) => {
                            skipped_unrevocable.push(SkippedRevokeTarget {
                                source: source.to_string(),
                                protocol: "spl-token".into(),
                                reason: format!("not revocable: {e:?}"),
                            });
                        }
                    }
                }
                Target::Token2022Delegate { source, mint } => {
                    if let Some(f) = &source_filter
                        && !f.contains(source)
                    {
                        continue;
                    }
                    if !seen_sources.insert(*source) {
                        continue;
                    }
                    let Ok(t22_state) = crate::token2022_state(snapshot, *source, *mint) else {
                        skipped_unrevocable.push(SkippedRevokeTarget {
                            source: source.to_string(),
                            protocol: "token-2022".into(),
                            reason: "missing token-2022 account or mint in snapshot".into(),
                        });
                        continue;
                    };
                    let Ok(parsed) =
                        StateWithExtensions::<Token2022Account>::unpack(&t22_state.source.account.data)
                    else {
                        continue;
                    };
                    if Option::<Pubkey>::from(parsed.base.delegate).is_none() {
                        continue;
                    }
                    if parsed.base.owner != wallet {
                        skipped_unrevocable.push(SkippedRevokeTarget {
                            source: source.to_string(),
                            protocol: "token-2022".into(),
                            reason: "token-2022 account owner does not match requested wallet".into(),
                        });
                        continue;
                    }
                    let Some(auth) = compiled_auths
                        .values()
                        .find(|a| {
                            a.resource.id == source.to_string()
                                && a.capability == Capability::Spend
                                && a.native_context.protocol == "token-2022"
                                && !a.id.contains(":permanent-delegate")
                        })
                        .cloned()
                    else {
                        skipped_unrevocable.push(SkippedRevokeTarget {
                            source: source.to_string(),
                            protocol: "token-2022".into(),
                            reason: "no ordinary spend delegate compiled for token-2022 account".into(),
                        });
                        continue;
                    };
                    let ctx =
                        make_adapter_context(record, spl_token_2022_interface::id(), &auth)?;
                    // Strictly fail-closed: only strict Token2022Adapter actions are allowed (never partial).
                    match token2022::Token2022Adapter.actions(&auth, &t22_state, &ctx) {
                        Ok(actions) if !actions.is_empty() => {
                            let action = &actions[0];
                            let Some(ix) = action.instructions.first().cloned() else {
                                continue;
                            };
                            let elf = extract_program_elf(snapshot, spl_token_2022_interface::id())?;
                            let decimals =
                                StateWithExtensions::<Token2022Mint>::unpack(&t22_state.mint.1.data)
                                    .ok()
                                    .map(|m| m.base.decimals);
                            revocable_items.push(RevocableItem {
                                source: *source,
                                program: spl_token_2022_interface::id(),
                                mint: *mint,
                                instruction: ix,
                                before_account: t22_state.source.account.clone(),
                                program_elf: elf,
                                removed_auth: auth,
                                raw_amount: parsed.base.amount,
                                raw_delegated: parsed.base.delegated_amount,
                                decimals,
                            });
                        }
                        Ok(_) => {
                            skipped_unrevocable.push(SkippedRevokeTarget {
                                source: source.to_string(),
                                protocol: "token-2022".into(),
                                reason: "token-2022 account is frozen or non-revocable".into(),
                            });
                        }
                        Err(e) => {
                            skipped_unrevocable.push(SkippedRevokeTarget {
                                source: source.to_string(),
                                protocol: "token-2022".into(),
                                reason: format!("fail-closed extension or state: {e:?}"),
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if revocable_items.is_empty() {
        let sim_id = format!(
            "batch_{:x}",
            Sha256::digest(format!("empty:{wallet}:{cluster}:{base_slot}").as_bytes())
        );
        return Ok(BatchRevokePrepareResponse {
            batch_simulation_id: sim_id,
            wallet: wallet.to_string(),
            cluster,
            min_context_slot: base_slot,
            state_versions,
            transactions: Vec::new(),
            total_revoked_count: 0,
            skipped_unrevocable,
            eliminated_nominal_usd: 0.0,
            eliminated_realizable_drain_usd: 0.0,
            market_status: "unavailable".into(),
        });
    }

    let features = strict_features.ok_or(AdapterError::InsufficientEvidence)?;
    let clock = latest_clock.ok_or(AdapterError::InsufficientEvidence)?;
    let payer_account = match wallet_account {
        Some(acc) => acc,
        None => state
            .client
            .get_account_with_commitment(&wallet, CommitmentConfig::finalized())
            .await?
            .value
            .unwrap_or_else(|| Account {
                lamports: 1_000_000,
                ..Account::default()
            }),
    };

    // Fetch live/cached CoinGecko prices for eliminated USD calculation (fail-safe; never blocks revokes).
    let mints_to_price: Vec<String> = revocable_items
        .iter()
        .map(|i| i.mint.to_string())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let market_fetched = state
        .market
        .fetch_tokens(&state.journal, &mints_to_price)
        .await;

    let mut eliminated_nominal = 0.0_f64;
    let mut eliminated_realizable = 0.0_f64;
    for item in &revocable_items {
        if item.removed_auth.capability == Capability::Spend
            && let Some(md) = market_fetched.tokens.get(&item.mint.to_string())
            && let Some(price) = md.price_usd
            && let Some(dec) = item.decimals.or(md.decimals)
        {
            let eff_raw = item.raw_amount.min(item.raw_delegated);
            let ui = (eff_raw as f64) / 10_f64.powi(i32::from(dec));
            let nom = round_usd_public(ui * price);
            let real = md
                .total_reserve_usd
                .map(|r| round_usd_public(nom.min(r * 0.5)))
                .unwrap_or(nom);
            eliminated_nominal += nom;
            eliminated_realizable += real;
        }
    }

    let mut prepared_txs = Vec::new();
    let mut id_hasher = Sha256::new();
    id_hasher.update(wallet.as_ref());
    id_hasher.update(cluster.as_bytes());
    id_hasher.update(base_slot.to_le_bytes());

    for (chunk_idx, chunk) in revocable_items.chunks(max_per_tx).enumerate() {
        let cu_limit = BASE_CU_OVERHEAD + (chunk.len() as u32) * CU_PER_REVOKE;
        let mut tx_ixs = Vec::with_capacity(chunk.len() + 2);
        tx_ixs.push(ComputeBudgetInstruction::set_compute_unit_limit(cu_limit));
        tx_ixs.push(ComputeBudgetInstruction::set_compute_unit_price(
            PRIORITY_MICRO_LAMPORTS,
        ));
        let mut revoke_only_ixs = Vec::with_capacity(chunk.len());
        let mut elf_by_program: BTreeMap<Pubkey, Vec<u8>> = BTreeMap::new();
        let mut mollusk_accounts: Vec<(Pubkey, Account)> = Vec::with_capacity(chunk.len() + 1);
        mollusk_accounts.push((wallet, payer_account.clone()));
        let mut target_sources: Vec<Pubkey> = Vec::with_capacity(chunk.len());
        let mut changes = Vec::with_capacity(chunk.len());

        for item in chunk {
            tx_ixs.push(item.instruction.clone());
            revoke_only_ixs.push(item.instruction.clone());
            elf_by_program
                .entry(item.program)
                .or_insert_with(|| item.program_elf.clone());
            mollusk_accounts.push((item.source, item.before_account.clone()));
            target_sources.push(item.source);
            changes.push(AuthorizationChange::Removed {
                authorization: Box::new(item.removed_auth.clone()),
            });
        }

        // Step A: Local Agave 4.3.2 Mollusk SVM multi-instruction execution (in a sync scope so
        // `!Send` Mollusk VM state is dropped cleanly before any `.await`).
        let local_after = {
            let mut compute_budget =
                ComputeBudget::new_with_defaults(features.raise_cpi_nesting_limit_to_8);
            compute_budget.compute_unit_limit = (cu_limit - 300).into();
            let mut mollusk = Mollusk {
                compute_budget,
                ..Default::default()
            };
            mollusk.program_cache = ProgramCache::new(&features, &mollusk.compute_budget, false);
            mollusk.feature_set = features.clone();
            mollusk.sysvars.clock = clock.clone();
            for (prog_id, elf) in &elf_by_program {
                mollusk.add_program_with_loader_and_elf(
                    prog_id,
                    &bpf_loader_upgradeable::id(),
                    elf,
                );
            }
            let local_res = mollusk.process_instruction_chain(&revoke_only_ixs, &mollusk_accounts);
            if local_res.raw_result.is_err() || !local_res.program_result.is_ok() {
                return Err(Error::InvalidObservation(
                    "local batch revoke execution failed",
                ));
            }
            let after: BTreeMap<Pubkey, Account> =
                local_res.resulting_accounts.into_iter().collect();
            for src in &target_sources {
                let acc = after
                    .get(src)
                    .ok_or(Error::InvalidObservation("missing local post-state account"))?;
                if !check_delegate_cleared(acc) {
                    return Err(Error::InvalidObservation(
                        "local SVM execution did not clear delegate",
                    ));
                }
            }
            after
        };

        // Step B: Solana RPC simulation requesting post-state of all target accounts + wallet + Clock.
        let mut unsigned_tx = Transaction::new_unsigned(Message::new(&tx_ixs, Some(&wallet)));
        let mut sim_keys: Vec<Pubkey> = Vec::with_capacity(target_sources.len() + 2);
        sim_keys.push(wallet);
        sim_keys.extend(target_sources.iter().copied());
        sim_keys.push(sysvar::clock::id());

        let sim_config = RpcSimulateTransactionConfig {
            sig_verify: false,
            replace_recent_blockhash: true,
            commitment: Some(CommitmentConfig::finalized()),
            accounts: Some(RpcSimulateTransactionAccountsConfig {
                encoding: Some(UiAccountEncoding::Base64),
                addresses: sim_keys.iter().map(ToString::to_string).collect(),
            }),
            min_context_slot: Some(base_slot),
            ..Default::default()
        };
        let sim_resp = state
            .client
            .simulate_transaction_with_config(&unsigned_tx, sim_config)
            .await?;
        if sim_resp.value.err.is_some() {
            return Err(Error::SimulationFailed(Box::new(sim_resp)));
        }
        let sim_accs = sim_resp
            .value
            .accounts
            .as_ref()
            .filter(|v| v.len() == sim_keys.len())
            .ok_or(Error::InvalidObservation("missing simulated batch accounts"))?;

        // Step C: Strictly assert byte-for-byte execution agreement for EVERY target account!
        for (idx, src) in target_sources.iter().enumerate() {
            let rpc_acc = sim_accs[idx + 1]
                .as_ref()
                .and_then(|u| u.to_account())
                .ok_or(Error::InvalidObservation(
                    "undecodable simulated batch account",
                ))?;
            let local_acc = local_after
                .get(src)
                .ok_or(Error::InvalidObservation("missing local post-state account"))?;
            if !accounts_agree_for_token(local_acc, &rpc_acc) {
                return Err(Error::InvalidObservation(
                    "batch execution disagreement between local SVM and RPC",
                ));
            }
        }

        let replacement = sim_resp
            .value
            .replacement_blockhash
            .ok_or(Error::InvalidObservation("missing replacement blockhash"))?;
        let blockhash: Hash = replacement
            .blockhash
            .parse()
            .map_err(|_| Error::InvalidObservation("invalid replacement blockhash"))?;
        unsigned_tx.message.recent_blockhash = blockhash;
        let wire_bytes = bincode::serialize(&unsigned_tx)
            .map_err(|_| Error::InvalidObservation("failed to serialize batch revoke tx"))?;
        id_hasher.update(&wire_bytes);

        prepared_txs.push(PreparedBatchTransaction {
            chunk_index: chunk_idx,
            signing_transaction_base64: STANDARD.encode(&wire_bytes),
            lifetime: TransactionLifetime {
                blockhash: replacement.blockhash,
                last_valid_block_height: replacement.last_valid_block_height,
            },
            sources: target_sources.iter().map(ToString::to_string).collect(),
            instruction_count: chunk.len(),
            execution_agreement: true,
            changes,
        });
    }

    let batch_simulation_id = format!("batch_{:x}", id_hasher.finalize());
    Ok(BatchRevokePrepareResponse {
        batch_simulation_id,
        wallet: wallet.to_string(),
        cluster,
        min_context_slot: base_slot,
        state_versions,
        transactions: prepared_txs,
        total_revoked_count: revocable_items.len(),
        skipped_unrevocable,
        eliminated_nominal_usd: round_usd_public(eliminated_nominal),
        eliminated_realizable_drain_usd: round_usd_public(eliminated_realizable),
        market_status: market_fetched.status,
    })
}

/// Verify a finalized atomic batch revoke transaction and confirm every delegate is cleared on-chain.
pub async fn verify_batch_revoke(
    state: &V1State,
    req: BatchRevokeVerifyRequest,
) -> Result<BatchRevokeVerifyResponse, Error> {
    let wallet: Pubkey = req
        .wallet
        .parse()
        .map_err(|_| Error::InvalidObservation("invalid wallet pubkey"))?;
    if req.sources.is_empty() {
        return Err(Error::InvalidObservation("sources must not be empty"));
    }
    let mut source_keys = Vec::with_capacity(req.sources.len());
    for s in &req.sources {
        let pk: Pubkey = s
            .parse()
            .map_err(|_| Error::InvalidObservation("invalid source pubkey"))?;
        source_keys.push(pk);
    }

    let signed = EncodedTransaction::Binary(
        req.signed_transaction.clone(),
        TransactionBinaryEncoding::Base64,
    )
    .decode()
    .and_then(|tx| tx.into_legacy_transaction())
    .ok_or(Error::InvalidObservation("invalid signed legacy transaction"))?;
    let supplied = STANDARD
        .decode(&req.signed_transaction)
        .map_err(|_| Error::InvalidObservation("invalid base64 transaction"))?;
    let canonical = bincode::serialize(&signed)
        .map_err(|_| Error::InvalidObservation("transaction encoding failed"))?;
    if supplied != canonical {
        return Err(Error::InvalidObservation("noncanonical signed transaction"));
    }
    signed
        .verify()
        .map_err(|_| Error::InvalidObservation("invalid transaction signature"))?;

    // Verify fee payer == wallet and every listed source has a canonical Revoke instruction in the tx.
    if signed.message.account_keys.first() != Some(&wallet) {
        return Err(Error::InvalidObservation("fee payer does not match wallet"));
    }
    let mut revoked_in_tx: BTreeSet<Pubkey> = BTreeSet::new();
    for ix in &signed.message.instructions {
        let prog = signed
            .message
            .account_keys
            .get(usize::from(ix.program_id_index))
            .copied();
        if matches!(
            prog,
            Some(p) if p == spl_token_interface::id() || p == spl_token_2022_interface::id()
        ) && ix.data == [5u8]
            && ix.accounts.len() >= 2
        {
            let src_key = signed
                .message
                .account_keys
                .get(usize::from(ix.accounts[0]))
                .copied();
            let auth_key = signed
                .message
                .account_keys
                .get(usize::from(ix.accounts[1]))
                .copied();
            if let (Some(src), Some(auth)) = (src_key, auth_key)
                && auth == wallet
            {
                revoked_in_tx.insert(src);
            }
        }
    }
    for src in &source_keys {
        if !revoked_in_tx.contains(src) {
            return Err(Error::InvalidObservation(
                "signed transaction missing canonical Revoke instruction for source",
            ));
        }
    }

    let sig = signed.signatures[0].to_string();
    let confirmed: Option<EncodedConfirmedTransactionWithStatusMeta> = state
        .client
        .send(
            RpcRequest::GetTransaction,
            serde_json::json!([
                sig,
                RpcTransactionConfig {
                    encoding: Some(UiTransactionEncoding::Base64),
                    commitment: Some(CommitmentConfig::finalized()),
                    max_supported_transaction_version: None,
                }
            ]),
        )
        .await?;
    let confirmed = confirmed.ok_or(Error::NotFound)?;
    let executed = confirmed
        .transaction
        .transaction
        .decode()
        .and_then(|tx| tx.into_legacy_transaction())
        .ok_or(Error::InvalidObservation("invalid finalized transaction"))?;
    if executed != signed {
        return Err(Error::InvalidObservation("finalized transaction mismatch"));
    }
    let meta = confirmed
        .transaction
        .meta
        .as_ref()
        .ok_or(Error::InvalidObservation("missing transaction meta"))?;
    if meta.err.is_some() || meta.status.is_err() {
        return Err(Error::InvalidObservation("finalized batch transaction failed"));
    }

    // Re-observe all affected sources at finalized commitment and confirm EVERY delegate is gone!
    let after_resp = state
        .client
        .get_multiple_accounts_with_commitment(&source_keys, CommitmentConfig::finalized())
        .await?;
    if after_resp.context.slot < confirmed.slot {
        return Err(Error::InvalidObservation(
            "post-state observation precedes transaction slot",
        ));
    }
    for (src, maybe_acc) in source_keys.iter().zip(after_resp.value.iter()) {
        let Some(acc) = maybe_acc else {
            return Err(Error::InvalidObservation("missing post-revoke token account"));
        };
        if !check_delegate_cleared(acc) {
            return Err(Error::InvalidObservation(
                "delegate still active after finalized batch transaction",
            ));
        }
        let _ = src;
    }

    let mut hash = Sha256::new();
    hash.update(b"velon:batch-verify:v1:");
    hash.update(sig.as_bytes());
    hash.update(confirmed.slot.to_le_bytes());
    for src in &source_keys {
        hash.update(src.as_ref());
    }
    let verification_id = format!("bver_{:x}", hash.finalize());

    Ok(BatchRevokeVerifyResponse {
        verification_id,
        signature: sig,
        finalized_slot: confirmed.slot,
        wallet: wallet.to_string(),
        verified_sources: source_keys.iter().map(ToString::to_string).collect(),
        removed_count: source_keys.len(),
        all_delegates_cleared: true,
    })
}

/// Re-export helper for verifying an individual target outside batch preparation.
#[allow(dead_code)]
fn _keep_rpc_used(_: &rpc::Kind) {}
