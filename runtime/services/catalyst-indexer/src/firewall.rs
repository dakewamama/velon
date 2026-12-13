//! Pre-Sign Standing-Authority Transaction Firewall (`POST /v1/transactions/simulate`).
//!
//! Accepts any unsigned or partially signed Legacy or Versioned V0 Solana transaction,
//! resolves Address Lookup Tables (ALTs), runs static drainer/takeover checks, simulates
//! full post-execution account states via RPC, compiles before/after ARM v0.1 authorities,
//! detects CPI-hidden ownership and authority takeovers, checks Quantum Bunker Mode stake
//! posture transitions, verifies every invoked Loader-v3 program against local
//! `certified_programs` and cached OtterSec `verify.osec.io`, enriches newly added or
//! expanded spend grants with CoinGecko USD blast radius, and returns a deterministic
//! `allow` / `warn` / `block` verdict before a wallet or AI agent ever signs.

use crate::{
    Error, SDK_REVISION,
    market::WRAPPED_SOL_MINT,
    ottersec::OtterSecStatus,
    rpc,
    summary::{Facts, allowance, sentence},
    v1::{ProgramAttestation, ProofProvenance, V1State, resolve_program_attestation},
};
use arm::{
    Authorization, AuthorizationChange, Capability, Constraint, ConstraintExpr, Principal,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use catalyst_sdk::{Adapter, Context, spl, squads, stake, swig, token2022};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use solana_account::Account;
use solana_account_decoder_client_types::UiAccountEncoding;
use solana_clock::Clock;
use solana_commitment_config::CommitmentConfig;
use solana_loader_v3_interface::{get_program_data_address, state::UpgradeableLoaderState};
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use solana_rpc_client_api::config::{
    RpcSimulateTransactionAccountsConfig, RpcSimulateTransactionConfig,
};
use solana_sdk_ids::{bpf_loader_upgradeable, system_program, sysvar};
use solana_transaction::versioned::{TransactionVersion, VersionedTransaction};
use spl_token_2022_interface::{
    extension::StateWithExtensions,
    state::{Account as Token2022Account, Mint as Token2022Mint},
};
use spl_token_interface::state::{Account as SplTokenAccount, Mint as SplMint};
use std::collections::{BTreeMap, BTreeSet};

const COMPUTE_BUDGET_PROGRAM: Pubkey =
    solana_pubkey::pubkey!("ComputeBudget111111111111111111111111111111");
const ED25519_PROGRAM: Pubkey =
    solana_pubkey::pubkey!("Ed25519SigVerify111111111111111111111111111");
const SECP256K1_PROGRAM: Pubkey =
    solana_pubkey::pubkey!("KeccakSecp256k11111111111111111111111111111");
const SECP256R1_PROGRAM: Pubkey =
    solana_pubkey::pubkey!("Secp256r1SigVerify1111111111111111111111111");
const ATA_PROGRAM: Pubkey =
    solana_pubkey::pubkey!("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
const ADDRESS_LOOKUP_TABLE_PROGRAM: Pubkey =
    solana_pubkey::pubkey!("AddressLookupTab1e1111111111111111111111111");
const ALT_LOOKUP_TABLE_META_SIZE: usize = 56;
const NEAR_MAX: u64 = 1_000_000_000_000_000_000;
const UNLIMITED: u64 = u64::MAX;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FirewallPolicy {
    #[serde(default)]
    pub max_new_usd_exposure: Option<f64>,
    #[serde(default)]
    pub block_uncertified_programs: bool,
    #[serde(default = "default_true")]
    pub block_authority_takeover: bool,
    #[serde(default)]
    pub block_durable_nonce: bool,
    #[serde(default = "default_true")]
    pub block_bunker_weakening: bool,
}

fn default_true() -> bool {
    true
}

impl Default for FirewallPolicy {
    fn default() -> Self {
        Self {
            max_new_usd_exposure: None,
            block_uncertified_programs: false,
            block_authority_takeover: true,
            block_durable_nonce: false,
            block_bunker_weakening: true,
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimulateTransactionRequest {
    pub transaction_base64: String,
    pub signer: String,
    #[serde(default)]
    pub policy: FirewallPolicy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirewallVerdict {
    Allow,
    Warn,
    Block,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirewallFinding {
    pub severity: String,
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FirewallAuthorityChange {
    pub kind: String,
    pub authorization_id: String,
    pub protocol: String,
    pub plain_summary: String,
    pub allowance_label: String,
    pub change: AuthorizationChange,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_nominal_usd_at_risk: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_realizable_drain_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub market_risk_flags: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProgramVerificationSummary {
    pub program_id: String,
    pub is_native: bool,
    pub invoked: bool,
    pub delegated_authority_owner: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_slot: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upgrade_authority: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub immutable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unpadded_elf_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sbpf_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation: Option<ProgramAttestation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ottersec: Option<OtterSecStatus>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BunkerPostureTransition {
    pub stake_account: String,
    pub before_posture: String,
    pub after_posture: String,
    pub weakened: bool,
    pub reasons: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeltaUsdExposure {
    pub total_added_nominal_usd: f64,
    pub total_added_realizable_drain_usd: f64,
    pub priced_changes_count: usize,
    pub unpriced_changes_count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SimulateTransactionResponse {
    pub simulation_id: String,
    pub cluster: String,
    pub slot: u64,
    pub signer: String,
    pub message_version: String,
    pub verdict: FirewallVerdict,
    pub simulation_succeeded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simulation_error: Option<serde_json::Value>,
    pub findings: Vec<FirewallFinding>,
    pub authority_changes: Vec<FirewallAuthorityChange>,
    pub bunker_posture_changes: Vec<BunkerPostureTransition>,
    pub program_verifications: Vec<ProgramVerificationSummary>,
    pub market_status: String,
    pub delta_usd_exposure: DeltaUsdExposure,
    pub runtime_warnings: Vec<String>,
    pub plain_summary: String,
}

fn is_builtin_native_program(program: &Pubkey) -> bool {
    *program == system_program::id()
        || *program == COMPUTE_BUDGET_PROGRAM
        || *program == ED25519_PROGRAM
        || *program == SECP256K1_PROGRAM
        || *program == SECP256R1_PROGRAM
        || *program == ADDRESS_LOOKUP_TABLE_PROGRAM
        || *program == bpf_loader_upgradeable::id()
}

fn is_well_known_core_program(program: &Pubkey) -> bool {
    is_builtin_native_program(program)
        || *program == spl_token_interface::id()
        || *program == spl_token_2022_interface::id()
        || *program == ATA_PROGRAM
        || *program == stake::PROGRAM_ID
}

fn decode_alt_addresses(data: &[u8]) -> Result<Vec<Pubkey>, Error> {
    if data.len() < ALT_LOOKUP_TABLE_META_SIZE {
        return Err(Error::InvalidObservation("truncated address lookup table"));
    }
    let table_type = u32::from_le_bytes(data[0..4].try_into().unwrap());
    if table_type != 1 {
        return Err(Error::InvalidObservation(
            "uninitialized address lookup table",
        ));
    }
    let body = &data[ALT_LOOKUP_TABLE_META_SIZE..];
    if body.len() % 32 != 0 {
        return Err(Error::InvalidObservation(
            "misaligned address lookup table entries",
        ));
    }
    let mut out = Vec::with_capacity(body.len() / 32);
    for chunk in body.chunks_exact(32) {
        let arr: [u8; 32] = chunk.try_into().unwrap();
        out.push(Pubkey::new_from_array(arr));
    }
    Ok(out)
}

struct ResolvedTransaction {
    version_label: &'static str,
    account_keys: Vec<Pubkey>,
    writable_keys: Vec<Pubkey>,
    instructions: Vec<(Pubkey, Vec<Pubkey>, Vec<u8>)>,
}

async fn resolve_transaction(
    state: &V1State,
    tx: &VersionedTransaction,
) -> Result<ResolvedTransaction, Error> {
    let version_label = match tx.version() {
        TransactionVersion::Legacy(_) => "legacy",
        TransactionVersion::Number(0) => "v0",
        TransactionVersion::Number(_) => {
            return Err(Error::InvalidObservation("unsupported transaction version"));
        }
    };
    let static_keys = tx.message.static_account_keys();
    let header = tx.message.header();
    let mut account_keys = static_keys.to_vec();
    let mut writable_keys = Vec::new();
    let num_req = usize::from(header.num_required_signatures);
    let num_ro_signed = usize::from(header.num_readonly_signed_accounts);
    let num_ro_unsigned = usize::from(header.num_readonly_unsigned_accounts);
    let num_writable_signed = num_req.saturating_sub(num_ro_signed);
    let num_unsigned = static_keys.len().saturating_sub(num_req);
    let num_writable_unsigned = num_unsigned.saturating_sub(num_ro_unsigned);
    for (idx, key) in static_keys.iter().enumerate() {
        let is_writable = idx < num_writable_signed
            || (idx >= num_req && idx < num_req + num_writable_unsigned);
        if is_writable {
            writable_keys.push(*key);
        }
    }

    if let Some(lookups) = tx.message.address_table_lookups()
        && !lookups.is_empty()
    {
        let table_keys: Vec<Pubkey> = lookups.iter().map(|l| l.account_key).collect();
        let resp = state
            .client
            .get_multiple_accounts_with_commitment(&table_keys, CommitmentConfig::finalized())
            .await?;
        let mut loaded_writable = Vec::new();
        let mut loaded_readonly = Vec::new();
        for (lookup, maybe_acc) in lookups.iter().zip(resp.value.iter()) {
            let acc = maybe_acc.as_ref().ok_or(Error::InvalidObservation(
                "referenced address lookup table not found",
            ))?;
            let addresses = decode_alt_addresses(&acc.data)?;
            for &w_idx in &lookup.writable_indexes {
                let k = *addresses.get(usize::from(w_idx)).ok_or(
                    Error::InvalidObservation("ALT writable index out of bounds"),
                )?;
                loaded_writable.push(k);
            }
            for &r_idx in &lookup.readonly_indexes {
                let k = *addresses.get(usize::from(r_idx)).ok_or(
                    Error::InvalidObservation("ALT readonly index out of bounds"),
                )?;
                loaded_readonly.push(k);
            }
        }
        writable_keys.extend(loaded_writable.iter().copied());
        account_keys.extend(loaded_writable);
        account_keys.extend(loaded_readonly);
    }

    let raw_ixs = tx.message.instructions();
    let mut ixs = Vec::with_capacity(raw_ixs.len());
    for ix in raw_ixs {
        let program = *account_keys
            .get(usize::from(ix.program_id_index))
            .ok_or(Error::InvalidObservation(
                "instruction program index out of bounds",
            ))?;
        let mut accs = Vec::with_capacity(ix.accounts.len());
        for &acc_idx in &ix.accounts {
            let key = *account_keys
                .get(usize::from(acc_idx))
                .ok_or(Error::InvalidObservation(
                    "instruction account index out of bounds",
                ))?;
            accs.push(key);
        }
        ixs.push((program, accs, ix.data.clone()));
    }

    Ok(ResolvedTransaction {
        version_label,
        account_keys,
        writable_keys,
        instructions: ixs,
    })
}

fn scan_static_instructions(
    resolved: &ResolvedTransaction,
    signer: Pubkey,
    findings: &mut Vec<FirewallFinding>,
) {
    for (program, accounts, data) in &resolved.instructions {
        if *program == system_program::id() && data.len() >= 4 {
            let tag = u32::from_le_bytes(data[0..4].try_into().unwrap());
            match tag {
                // SystemInstruction::Assign = 1, AssignWithSeed = 10
                1 | 10 => {
                    let target = accounts.first().map(ToString::to_string);
                    findings.push(FirewallFinding {
                        severity: "critical".into(),
                        code: "account_ownership_takeover".into(),
                        message: "Transaction invokes SystemProgram::Assign, which reassigns native account ownership to another program.".into(),
                        account: target,
                        program_id: Some(program.to_string()),
                    });
                }
                // SystemInstruction::AdvanceNonceAccount = 4
                4 => {
                    findings.push(FirewallFinding {
                        severity: "warning".into(),
                        code: "durable_nonce_detected".into(),
                        message: "Transaction uses a durable nonce (AdvanceNonceAccount), so the signed payload does not expire with a recent blockhash.".into(),
                        account: accounts.first().map(ToString::to_string),
                        program_id: Some(program.to_string()),
                    });
                }
                // SystemInstruction::AuthorizeNonceAccount = 7
                7 => {
                    findings.push(FirewallFinding {
                        severity: "critical".into(),
                        code: "nonce_authority_transfer".into(),
                        message: "Transaction transfers durable nonce authority (AuthorizeNonceAccount).".into(),
                        account: accounts.first().map(ToString::to_string),
                        program_id: Some(program.to_string()),
                    });
                }
                _ => {}
            }
        } else if (*program == spl_token_interface::id()
            || *program == spl_token_2022_interface::id())
            && !data.is_empty()
        {
            match data[0] {
                // SetAuthority = 6: [6, authority_type: u8, ...]
                6 if data.len() >= 2 => {
                    let target = accounts.first().map(ToString::to_string);
                    let auth_kind = match data[1] {
                        0 => "MintTokens",
                        1 => "FreezeAccount",
                        2 => "AccountOwner",
                        3 => "CloseAccount",
                        _ => "UnknownAuthority",
                    };
                    let new_auth = if data.len() >= 35 && data[2] == 1 {
                        let arr: [u8; 32] = data[3..35].try_into().unwrap();
                        Some(Pubkey::new_from_array(arr))
                    } else {
                        None
                    };
                    let is_self_only = new_auth.is_some_and(|k| k == signer);
                    if !is_self_only {
                        findings.push(FirewallFinding {
                            severity: "critical".into(),
                            code: "token_set_authority".into(),
                            message: format!(
                                "Transaction invokes SetAuthority ({auth_kind}), changing standing control over a token account or mint."
                            ),
                            account: target,
                            program_id: Some(program.to_string()),
                        });
                    }
                }
                // Approve = 4, ApproveChecked = 13
                4 | 13 => {
                    let target = accounts.first().map(ToString::to_string);
                    findings.push(FirewallFinding {
                        severity: "info".into(),
                        code: "token_delegate_approve".into(),
                        message: "Transaction invokes token Approve/ApproveChecked, granting a standing token delegate.".into(),
                        account: target,
                        program_id: Some(program.to_string()),
                    });
                }
                _ => {}
            }
        } else if *program == stake::PROGRAM_ID && data.len() >= 4 {
            let tag = u32::from_le_bytes(data[0..4].try_into().unwrap());
            match tag {
                // Authorize = 1, AuthorizeWithSeed = 8, AuthorizeChecked = 10, AuthorizeCheckedWithSeed = 11
                1 | 8 | 10 | 11 => {
                    findings.push(FirewallFinding {
                        severity: "critical".into(),
                        code: "stake_authority_change".into(),
                        message: "Transaction modifies native Stake Account staker or withdrawer authority.".into(),
                        account: accounts.first().map(ToString::to_string),
                        program_id: Some(program.to_string()),
                    });
                }
                // SetLockup = 6, SetLockupChecked = 12
                6 | 12 => {
                    findings.push(FirewallFinding {
                        severity: "warning".into(),
                        code: "stake_lockup_change".into(),
                        message: "Transaction modifies native Stake Account lockup or Quantum Bunker Mode custodian.".into(),
                        account: accounts.first().map(ToString::to_string),
                        program_id: Some(program.to_string()),
                    });
                }
                _ => {}
            }
        } else if *program == bpf_loader_upgradeable::id() && data.len() >= 4 {
            let tag = u32::from_le_bytes(data[0..4].try_into().unwrap());
            if matches!(tag, 3 | 4 | 7) {
                findings.push(FirewallFinding {
                    severity: "critical".into(),
                    code: "program_upgrade_or_authority_change".into(),
                    message: "Transaction upgrades a BPF Loader v3 program or changes its upgrade authority.".into(),
                    account: accounts.first().map(ToString::to_string),
                    program_id: Some(program.to_string()),
                });
            }
        }
    }
}

fn scan_cpi_state_takeovers(
    before_map: &BTreeMap<Pubkey, Account>,
    after_map: &BTreeMap<Pubkey, Account>,
    signer: Pubkey,
    findings: &mut Vec<FirewallFinding>,
) {
    for (key, after) in after_map {
        let Some(before) = before_map.get(key) else {
            continue;
        };
        // 1. Native account ownership reassignment (catches CPI-hidden System::Assign).
        if before.owner != after.owner && before.owner == system_program::id() && before.lamports > 0
            && after.owner != spl_token_interface::id()
            && after.owner != spl_token_2022_interface::id()
            && (*key == signer || before.data.is_empty())
            && *key == signer
        {
            findings.push(FirewallFinding {
                severity: "critical".into(),
                code: "cpi_account_ownership_takeover".into(),
                message: format!(
                    "Simulated execution reassigns owner of signer account {key} from {} to {}.",
                    before.owner, after.owner
                ),
                account: Some(key.to_string()),
                program_id: Some(after.owner.to_string()),
            });
        }

        // 2. SPL Token / Token-2022 account owner or close_authority hijacks (including inside CPIs).
        if (before.owner == spl_token_interface::id()
            || before.owner == spl_token_2022_interface::id())
            && before.owner == after.owner
            && before.data.len() >= 165
            && after.data.len() >= 165
        {
            if let (Ok(b_tok), Ok(a_tok)) = (
                StateWithExtensions::<Token2022Account>::unpack(&before.data),
                StateWithExtensions::<Token2022Account>::unpack(&after.data),
            ) {
                if b_tok.base.owner != a_tok.base.owner
                    && b_tok.base.owner == signer
                    && a_tok.base.owner != signer
                {
                    findings.push(FirewallFinding {
                        severity: "critical".into(),
                        code: "cpi_token_owner_takeover".into(),
                        message: format!(
                            "Simulated execution transfers token account {key} ownership from {} to {}.",
                            b_tok.base.owner, a_tok.base.owner
                        ),
                        account: Some(key.to_string()),
                        program_id: Some(after.owner.to_string()),
                    });
                }
                let b_close: Option<Pubkey> = b_tok.base.close_authority.into();
                let a_close: Option<Pubkey> = a_tok.base.close_authority.into();
                if b_close != a_close && a_close.is_some_and(|c| c != signer) && b_tok.base.owner == signer {
                    findings.push(FirewallFinding {
                        severity: "critical".into(),
                        code: "cpi_close_authority_takeover".into(),
                        message: format!(
                            "Simulated execution assigns close authority on token account {key} to {}.",
                            a_close.unwrap()
                        ),
                        account: Some(key.to_string()),
                        program_id: Some(after.owner.to_string()),
                    });
                }
            }
        }

        // 3. Mint authority or freeze authority hijack on SPL / Token-2022 Mint accounts.
        if (before.owner == spl_token_interface::id()
            || before.owner == spl_token_2022_interface::id())
            && before.owner == after.owner
            && before.data.len() == SplMint::LEN
            && after.data.len() == SplMint::LEN
        {
            if let (Ok(b_mint), Ok(a_mint)) = (
                SplMint::unpack(&before.data),
                SplMint::unpack(&after.data),
            ) {
                let b_ma: Option<Pubkey> = b_mint.mint_authority.into();
                let a_ma: Option<Pubkey> = a_mint.mint_authority.into();
                if b_ma != a_ma && b_ma == Some(signer) && a_ma.is_some_and(|k| k != signer) {
                    findings.push(FirewallFinding {
                        severity: "critical".into(),
                        code: "cpi_mint_authority_takeover".into(),
                        message: format!(
                            "Simulated execution changes mint authority on {key} from {} to {}.",
                            signer,
                            a_ma.unwrap()
                        ),
                        account: Some(key.to_string()),
                        program_id: Some(after.owner.to_string()),
                    });
                }
                let b_fa: Option<Pubkey> = b_mint.freeze_authority.into();
                let a_fa: Option<Pubkey> = a_mint.freeze_authority.into();
                if b_fa != a_fa && b_fa == Some(signer) && a_fa.is_some_and(|k| k != signer) {
                    findings.push(FirewallFinding {
                        severity: "critical".into(),
                        code: "cpi_freeze_authority_takeover".into(),
                        message: format!(
                            "Simulated execution changes freeze authority on {key} from {} to {}.",
                            signer,
                            a_fa.unwrap()
                        ),
                        account: Some(key.to_string()),
                        program_id: Some(after.owner.to_string()),
                    });
                }
            }
        }
    }
}

fn compile_accounts_to_authorizations(
    accounts: &BTreeMap<Pubkey, Account>,
    mints: &BTreeMap<Pubkey, Account>,
    witnesses: &BTreeMap<Pubkey, Account>,
    clock: &Clock,
    cluster: &str,
) -> (
    Vec<Authorization>,
    BTreeMap<Pubkey, stake::BunkerAssessment>,
    BTreeMap<String, (u64, Option<u8>, Option<String>)>,
) {
    let mut auths = Vec::new();
    let mut stake_reports = BTreeMap::new();
    let mut source_balances: BTreeMap<String, (u64, Option<u8>, Option<String>)> = BTreeMap::new();

    let lookup_acc = |key: Pubkey| -> Account {
        accounts
            .get(&key)
            .or_else(|| witnesses.get(&key))
            .cloned()
            .unwrap_or_default()
    };

    let make_ctx = |program_id: Pubkey, protocol: &str| Context {
        program_id,
        native: arm::NativeContext {
            protocol: protocol.to_owned(),
            deployment: format!("solana:simulation:{cluster}"),
            program_version: "simulated".into(),
            adapter_version: SDK_REVISION.into(),
        },
        evidence: arm::EvidenceBundle {
            references: vec![format!("solana:simulation:slot:{}", clock.slot)],
            observed_at: format!("slot:{}", clock.slot),
        },
    };

    for (key, acc) in accounts {
        if acc.owner == spl_token_interface::id() && acc.data.len() == SplTokenAccount::LEN {
            if let Ok(parsed) = SplTokenAccount::unpack(&acc.data) {
                let decimals = mints
                    .get(&parsed.mint)
                    .and_then(|m| SplMint::unpack(&m.data).ok())
                    .map(|m| m.decimals);
                source_balances.insert(
                    key.to_string(),
                    (parsed.amount, decimals, Some(parsed.mint.to_string())),
                );
                let owner_acc = lookup_acc(parsed.owner);
                let delegate_acc = Option::<Pubkey>::from(parsed.delegate)
                    .map(lookup_acc)
                    .unwrap_or_default();
                let state = spl::State {
                    address: *key,
                    account: acc.clone(),
                    owner: owner_acc,
                    delegate: delegate_acc,
                };
                if let Ok(compiled) = spl::DelegateAdapter.compile_state(
                    &state,
                    &make_ctx(spl_token_interface::id(), "spl-token"),
                ) {
                    auths.extend(compiled);
                }
            }
        } else if acc.owner == spl_token_2022_interface::id() && acc.data.len() >= 165 {
            if let Ok(parsed) = StateWithExtensions::<Token2022Account>::unpack(&acc.data) {
                let mint_acc = mints.get(&parsed.base.mint);
                let decimals = mint_acc
                    .and_then(|m| StateWithExtensions::<Token2022Mint>::unpack(&m.data).ok())
                    .map(|m| m.base.decimals);
                source_balances.insert(
                    key.to_string(),
                    (
                        parsed.base.amount,
                        decimals,
                        Some(parsed.base.mint.to_string()),
                    ),
                );
                if let Some(m_acc) = mint_acc {
                    let mut authorities = vec![(parsed.base.owner, lookup_acc(parsed.base.owner))];
                    if let Some(del) = Option::<Pubkey>::from(parsed.base.delegate)
                        && del != parsed.base.owner
                    {
                        authorities.push((del, lookup_acc(del)));
                    }
                    let state = token2022::State {
                        source: spl::AuthorityState {
                            address: *key,
                            account: acc.clone(),
                            authorities,
                        },
                        mint: (parsed.base.mint, m_acc.clone()),
                    };
                    let ctx = make_ctx(spl_token_2022_interface::id(), "token-2022");
                    if let Ok(compiled) = token2022::Token2022Adapter.compile_state(&state, &ctx) {
                        auths.extend(compiled);
                    } else if let Ok(partial) =
                        token2022::Token2022PartialAdapter.compile_state(&state, &ctx)
                    {
                        auths.extend(partial);
                    }
                }
            }
        } else if acc.owner == stake::PROGRAM_ID && acc.data.len() == stake::STAKE_ACCOUNT_SIZE {
            let decoded_meta = match stake::decode_account(acc) {
                Ok(stake::DecodedStakeState::Active(meta)) => Some(meta),
                _ => None,
            };
            let custodian_account = decoded_meta.as_ref().and_then(|m| {
                let c = m.lockup.custodian;
                if c == Pubkey::default() {
                    None
                } else {
                    accounts.get(&c).or_else(|| witnesses.get(&c)).cloned()
                }
            });
            let withdrawer_account = decoded_meta.as_ref().and_then(|m| {
                let w = m.withdrawer;
                accounts.get(&w).or_else(|| witnesses.get(&w)).cloned()
            });
            let state = stake::State {
                address: *key,
                account: acc.clone(),
                clock_epoch: clock.epoch,
                clock_unix_timestamp: clock.unix_timestamp,
                custodian_account,
                withdrawer_account,
            };
            if let Some(meta) = decoded_meta {
                let delegated = meta
                    .delegation
                    .as_ref()
                    .map(|d| d.stake)
                    .unwrap_or(0)
                    .max(acc.lamports);
                source_balances.insert(
                    key.to_string(),
                    (delegated, Some(9), Some(WRAPPED_SOL_MINT.to_owned())),
                );
                if let Ok(report) = stake::assess_bunker(
                    &state,
                    stake::DEFAULT_WARNING_WINDOW_SECONDS,
                    stake::DEFAULT_WARNING_WINDOW_EPOCHS,
                ) {
                    stake_reports.insert(*key, report);
                }
            }
            if let Ok(compiled) = stake::StakeAccountAdapter
                .compile_state(&state, &make_ctx(stake::PROGRAM_ID, "stake"))
            {
                auths.extend(compiled);
            }
        } else if acc.owner == swig::PROGRAM_ID && acc.data.len() >= swig::SWIG_HEADER_LEN {
            let state = swig::State {
                address: *key,
                account: acc.clone(),
                clock_slot: clock.slot,
            };
            if let Ok(compiled) = swig::SwigWalletAdapter
                .compile_state(&state, &make_ctx(swig::PROGRAM_ID, "swig"))
            {
                auths.extend(compiled);
            }
        } else if acc.owner == squads::PROGRAM_ID
            && acc.data.len() >= 40
            && acc.data[0..8] == [10, 201, 27, 160, 218, 195, 222, 152]
        {
            let ms_bytes: [u8; 32] = acc.data[8..40].try_into().unwrap();
            let ms_key = Pubkey::new_from_array(ms_bytes);
            if let Some(ms_acc) = accounts.get(&ms_key).or_else(|| witnesses.get(&ms_key)) {
                let state = squads::State {
                    address: *key,
                    account: acc.clone(),
                    multisig: ms_acc.clone(),
                };
                if let Ok(compiled) = squads::SpendingLimitAdapter
                    .compile_state(&state, &make_ctx(squads::PROGRAM_ID, "squads-v4"))
                {
                    auths.extend(compiled);
                }
            }
        }
    }

    (auths, stake_reports, source_balances)
}

fn diff_authorizations(before: &[Authorization], after: &[Authorization]) -> Vec<AuthorizationChange> {
    let mut before_map: BTreeMap<&str, &Authorization> = BTreeMap::new();
    let mut after_map: BTreeMap<&str, &Authorization> = BTreeMap::new();
    for a in before {
        before_map.insert(&a.id, a);
    }
    for a in after {
        after_map.insert(&a.id, a);
    }
    let mut changes = Vec::new();
    for (id, after_auth) in &after_map {
        match before_map.get(id) {
            None => changes.push(AuthorizationChange::Added {
                authorization: Box::new((*after_auth).clone()),
            }),
            Some(before_auth) => {
                // Compare semantic fields (ignoring evidence.observed_at / slot timestamps).
                if before_auth.principal != after_auth.principal
                    || before_auth.subject != after_auth.subject
                    || before_auth.resource != after_auth.resource
                    || before_auth.capability != after_auth.capability
                    || before_auth.constraints != after_auth.constraints
                    || before_auth.usage != after_auth.usage
                    || before_auth.lifecycle != after_auth.lifecycle
                    || before_auth.delegability != after_auth.delegability
                    || before_auth.authority_kind != after_auth.authority_kind
                    || before_auth.enforcement != after_auth.enforcement
                    || before_auth.observability != after_auth.observability
                {
                    changes.push(AuthorizationChange::Changed {
                        before: Box::new((*before_auth).clone()),
                        after: Box::new((*after_auth).clone()),
                    });
                }
            }
        }
    }
    for (id, before_auth) in &before_map {
        if !after_map.contains_key(id) {
            changes.push(AuthorizationChange::Removed {
                authorization: Box::new((*before_auth).clone()),
            });
        }
    }
    changes
}

fn posture_rank(posture: stake::BunkerPosture) -> u8 {
    match posture {
        stake::BunkerPosture::Intact => 4,
        stake::BunkerPosture::ExpiringSoon => 3,
        stake::BunkerPosture::WeakCustodian => 2,
        stake::BunkerPosture::Expired => 1,
        stake::BunkerPosture::Unlocked => 0,
    }
}

fn posture_label(posture: stake::BunkerPosture) -> &'static str {
    match posture {
        stake::BunkerPosture::Intact => "intact",
        stake::BunkerPosture::ExpiringSoon => "expiring_soon",
        stake::BunkerPosture::Expired => "expired",
        stake::BunkerPosture::WeakCustodian => "weak_custodian",
        stake::BunkerPosture::Unlocked => "unlocked",
    }
}

fn extract_mint_and_amount(expr: &ConstraintExpr) -> (Option<String>, Option<u64>) {
    match expr {
        ConstraintExpr::Constraint(Constraint::AmountAtMost { asset, amount })
            if asset.namespace == "solana:mint" =>
        {
            (Some(asset.id.clone()), Some(*amount))
        }
        ConstraintExpr::All(items) | ConstraintExpr::Any(items) => {
            for item in items {
                let (m, a) = extract_mint_and_amount(item);
                if m.is_some() {
                    return (m, a);
                }
            }
            (None, None)
        }
        _ => (None, None),
    }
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

async fn verify_programs(
    state: &V1State,
    cluster: &str,
    clock: &Clock,
    invoked_programs: &BTreeSet<Pubkey>,
    delegated_owners: &BTreeSet<Pubkey>,
    runtime_warnings: &mut Vec<String>,
) -> Vec<ProgramVerificationSummary> {
    let mut all_programs: BTreeSet<Pubkey> = invoked_programs.clone();
    all_programs.extend(delegated_owners.iter().copied());

    let mut out = Vec::new();
    let mut loader_candidates = Vec::new();

    for prog in &all_programs {
        if is_builtin_native_program(prog) {
            out.push(ProgramVerificationSummary {
                program_id: prog.to_string(),
                is_native: true,
                invoked: invoked_programs.contains(prog),
                delegated_authority_owner: delegated_owners.contains(prog),
                deployment_slot: None,
                upgrade_authority: None,
                immutable: Some(true),
                unpadded_elf_hash: None,
                sbpf_version: None,
                attestation: None,
                ottersec: None,
            });
        } else {
            loader_candidates.push(*prog);
        }
    }

    if loader_candidates.is_empty() {
        return out;
    }

    let mut fetch_keys = Vec::with_capacity(loader_candidates.len() * 2);
    for prog in &loader_candidates {
        fetch_keys.push(*prog);
        fetch_keys.push(get_program_data_address(prog));
    }

    let accounts_resp = match state
        .client
        .get_multiple_accounts_with_commitment(&fetch_keys, CommitmentConfig::finalized())
        .await
    {
        Ok(r) => r,
        Err(_) => return out,
    };

    let svm_features = match state
        .feature_cache
        .observe_for_epoch(
            &state.client,
            &state.journal,
            cluster,
            clock.slot,
            clock.epoch,
        )
        .await
    {
        Ok(feats) => match feats.runtime(clock.slot) {
            Ok(f) => Some(f),
            Err(Error::InvalidObservation("feature unknown to the pinned runtime")) => {
                match feats.runtime_lenient(clock.slot) {
                    Ok((f, warns)) => {
                        for w in warns {
                            if !runtime_warnings.contains(&w) {
                                runtime_warnings.push(w);
                            }
                        }
                        Some(f)
                    }
                    Err(_) => None,
                }
            }
            Err(_) => None,
        },
        Err(_) => None,
    };

    for (idx, prog) in loader_candidates.iter().enumerate() {
        let prog_acc = accounts_resp.value.get(idx * 2).and_then(|v| v.as_ref());
        let data_acc = accounts_resp
            .value
            .get(idx * 2 + 1)
            .and_then(|v| v.as_ref());

        let Some(p_acc) = prog_acc else {
            out.push(ProgramVerificationSummary {
                program_id: prog.to_string(),
                is_native: false,
                invoked: invoked_programs.contains(prog),
                delegated_authority_owner: delegated_owners.contains(prog),
                deployment_slot: None,
                upgrade_authority: None,
                immutable: None,
                unpadded_elf_hash: None,
                sbpf_version: None,
                attestation: Some(ProgramAttestation {
                    status: "uncatalogued".into(),
                    matched_registry_id: None,
                    proof_provenance: None,
                }),
                ottersec: None,
            });
            continue;
        };

        if p_acc.owner != bpf_loader_upgradeable::id() || !p_acc.executable {
            out.push(ProgramVerificationSummary {
                program_id: prog.to_string(),
                is_native: false,
                invoked: invoked_programs.contains(prog),
                delegated_authority_owner: delegated_owners.contains(prog),
                deployment_slot: None,
                upgrade_authority: None,
                immutable: None,
                unpadded_elf_hash: None,
                sbpf_version: None,
                attestation: None,
                ottersec: None,
            });
            continue;
        }

        let offset = UpgradeableLoaderState::size_of_programdata_metadata();
        let Some(d_acc) = data_acc.filter(|d| d.data.len() > offset) else {
            continue;
        };
        let Ok(UpgradeableLoaderState::ProgramData {
            slot: deployment_slot,
            upgrade_authority_address,
        }) = bincode::deserialize(&d_acc.data[..offset])
        else {
            continue;
        };
        let elf = &d_acc.data[offset..];
        let unpadded_elf_hash = cataloger::executable::unpadded_elf_hash(elf);
        let identity = svm_features
            .as_ref()
            .and_then(|f| rpc::executable_identity(elf, f).ok());

        let mut attestation = if let Some(ident) = identity.as_ref() {
            resolve_program_attestation(
                &state.journal,
                cluster,
                &prog.to_string(),
                &unpadded_elf_hash,
                ident,
            )
            .await
            .unwrap_or(ProgramAttestation {
                status: "uncatalogued".into(),
                matched_registry_id: None,
                proof_provenance: None,
            })
        } else {
            ProgramAttestation {
                status: "uncatalogued".into(),
                matched_registry_id: None,
                proof_provenance: None,
            }
        };

        let mut ottersec = None;
        if attestation.status == "uncatalogued" {
            let lookup = state
                .ottersec
                .lookup(cluster, &prog.to_string(), &unpadded_elf_hash)
                .await;
            if let Some(osec) = &lookup
                && osec.is_verified
            {
                let prov = ProofProvenance {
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
                        matched_registry_id: Some(format!("ottersec:{prog}")),
                        proof_provenance: Some(prov),
                    };
                } else {
                    attestation = ProgramAttestation {
                        status: "mismatch".into(),
                        matched_registry_id: None,
                        proof_provenance: Some(prov),
                    };
                }
            }
            ottersec = lookup;
        }

        out.push(ProgramVerificationSummary {
            program_id: prog.to_string(),
            is_native: false,
            invoked: invoked_programs.contains(prog),
            delegated_authority_owner: delegated_owners.contains(prog),
            deployment_slot: Some(deployment_slot),
            upgrade_authority: upgrade_authority_address.map(|k| k.to_string()),
            immutable: Some(upgrade_authority_address.is_none()),
            unpadded_elf_hash: Some(unpadded_elf_hash),
            sbpf_version: identity.map(|i| i.sbpf_version),
            attestation: Some(attestation),
            ottersec,
        });
    }

    out
}

/// Evaluate an unsigned or partially signed Solana transaction before signing.
pub async fn simulate_preflight(
    state: &V1State,
    req: SimulateTransactionRequest,
) -> Result<SimulateTransactionResponse, Error> {
    let signer: Pubkey = req
        .signer
        .parse()
        .map_err(|_| Error::InvalidObservation("invalid signer pubkey"))?;
    if let Some(cap) = req.policy.max_new_usd_exposure
        && (!cap.is_finite() || cap < 0.0)
    {
        return Err(Error::InvalidObservation(
            "policy.max_new_usd_exposure must be a non-negative finite number",
        ));
    }

    let raw_bytes = STANDARD
        .decode(req.transaction_base64.trim())
        .map_err(|_| Error::InvalidObservation("invalid base64 transaction"))?;
    let tx: VersionedTransaction = bincode::deserialize(&raw_bytes)
        .map_err(|_| Error::InvalidObservation("invalid Solana VersionedTransaction wire bytes"))?;
    let simulation_id = format!("fw_{:x}", Sha256::digest(&raw_bytes));

    let resolved = resolve_transaction(state, &tx).await?;
    let mut findings = Vec::new();
    scan_static_instructions(&resolved, signer, &mut findings);

    // Fetch cluster genesis, finalized pre-state of all touched accounts + Clock, and run RPC simulation.
    let mut pre_keys: Vec<Pubkey> = resolved.account_keys.clone();
    if !pre_keys.contains(&sysvar::clock::id()) {
        pre_keys.push(sysvar::clock::id());
    }
    let mut sim_keys: Vec<Pubkey> = Vec::new();
    for k in &resolved.writable_keys {
        if !sim_keys.contains(k) {
            sim_keys.push(*k);
        }
    }
    if !sim_keys.contains(&sysvar::clock::id()) {
        sim_keys.push(sysvar::clock::id());
    }

    let sim_config = RpcSimulateTransactionConfig {
        sig_verify: false,
        replace_recent_blockhash: true,
        commitment: Some(CommitmentConfig::finalized()),
        accounts: Some(RpcSimulateTransactionAccountsConfig {
            encoding: Some(UiAccountEncoding::Base64),
            addresses: sim_keys.iter().map(ToString::to_string).collect(),
        }),
        ..Default::default()
    };

    let (genesis_res, pre_res, sim_res) = tokio::join!(
        state.client.get_genesis_hash(),
        state
            .client
            .get_multiple_accounts_with_commitment(&pre_keys, CommitmentConfig::finalized()),
        state.client.simulate_transaction_with_config(&tx, sim_config)
    );

    let cluster = genesis_res?.to_string();
    let pre_response = pre_res?;
    let sim_response = sim_res?;
    let slot = sim_response.context.slot.max(pre_response.context.slot);

    let mut before_map: BTreeMap<Pubkey, Account> = BTreeMap::new();
    for (key, maybe_acc) in pre_keys.iter().zip(pre_response.value.into_iter()) {
        if let Some(acc) = maybe_acc {
            before_map.insert(*key, acc);
        }
    }

    let mut after_map: BTreeMap<Pubkey, Account> = before_map.clone();
    let simulation_succeeded = sim_response.value.err.is_none();
    let simulation_error = sim_response
        .value
        .err
        .as_ref()
        .map(|e| serde_json::to_value(e).unwrap_or_else(|_| serde_json::json!(format!("{e:?}"))));

    if !simulation_succeeded {
        findings.push(FirewallFinding {
            severity: "critical".into(),
            code: "simulation_failed".into(),
            message: "Transaction failed during RPC pre-sign simulation.".into(),
            account: None,
            program_id: None,
        });
    } else if let Some(sim_accs) = sim_response.value.accounts.as_ref() {
        for (key, maybe_ui) in sim_keys.iter().zip(sim_accs.iter()) {
            if let Some(ui) = maybe_ui
                && let Some(acc) = ui.to_account()
            {
                after_map.insert(*key, acc);
            }
        }
    }

    let clock: Clock = after_map
        .get(&sysvar::clock::id())
        .or_else(|| before_map.get(&sysvar::clock::id()))
        .and_then(|c| bincode::deserialize(&c.data).ok())
        .unwrap_or(Clock {
            slot,
            epoch_start_timestamp: 0,
            epoch: 0,
            leader_schedule_epoch: 0,
            unix_timestamp: 0,
        });

    // Gather any referenced mints, token owners/delegates, and stake custodians not yet in before/after maps.
    let mut extra_keys: BTreeSet<Pubkey> = BTreeSet::new();
    for acc in before_map.values().chain(after_map.values()) {
        if (acc.owner == spl_token_interface::id() || acc.owner == spl_token_2022_interface::id())
            && acc.data.len() >= 165
            && let Ok(parsed) = StateWithExtensions::<Token2022Account>::unpack(&acc.data)
        {
            for k in [Some(parsed.base.mint), Some(parsed.base.owner), Option::<Pubkey>::from(parsed.base.delegate)]
                .into_iter()
                .flatten()
            {
                if !before_map.contains_key(&k) && !after_map.contains_key(&k) {
                    extra_keys.insert(k);
                }
            }
        } else if acc.owner == stake::PROGRAM_ID
            && acc.data.len() == stake::STAKE_ACCOUNT_SIZE
            && let Ok(stake::DecodedStakeState::Active(meta)) = stake::decode_account(acc)
        {
            for k in [meta.lockup.custodian, meta.withdrawer] {
                if k != Pubkey::default() && !before_map.contains_key(&k) && !after_map.contains_key(&k) {
                    extra_keys.insert(k);
                }
            }
        } else if acc.owner == squads::PROGRAM_ID
            && acc.data.len() >= 40
            && acc.data[0..8] == [10, 201, 27, 160, 218, 195, 222, 152]
        {
            let ms_bytes: [u8; 32] = acc.data[8..40].try_into().unwrap();
            let ms_key = Pubkey::new_from_array(ms_bytes);
            if !before_map.contains_key(&ms_key) && !after_map.contains_key(&ms_key) {
                extra_keys.insert(ms_key);
            }
        }
    }
    let mut mints: BTreeMap<Pubkey, Account> = BTreeMap::new();
    let mut witnesses: BTreeMap<Pubkey, Account> = BTreeMap::new();
    for (k, acc) in before_map.iter().chain(after_map.iter()) {
        if (acc.owner == spl_token_interface::id() || acc.owner == spl_token_2022_interface::id())
            && acc.data.len() >= SplMint::LEN
            && acc.data.len() < 165
        {
            mints.insert(*k, acc.clone());
        }
        witnesses.insert(*k, acc.clone());
    }
    if !extra_keys.is_empty() {
        let extra_vec: Vec<Pubkey> = extra_keys.into_iter().collect();
        if let Ok(extra_resp) = state
            .client
            .get_multiple_accounts_with_commitment(&extra_vec, CommitmentConfig::finalized())
            .await
        {
            for (k, maybe_acc) in extra_vec.into_iter().zip(extra_resp.value.into_iter()) {
                if let Some(acc) = maybe_acc {
                    if (acc.owner == spl_token_interface::id()
                        || acc.owner == spl_token_2022_interface::id())
                        && acc.data.len() >= SplMint::LEN
                        && acc.data.len() < 165
                    {
                        mints.insert(k, acc.clone());
                    }
                    witnesses.insert(k, acc);
                }
            }
        }
    }

    if simulation_succeeded {
        scan_cpi_state_takeovers(&before_map, &after_map, signer, &mut findings);
    }

    let (before_auths, before_stakes, _) =
        compile_accounts_to_authorizations(&before_map, &mints, &witnesses, &clock, &cluster);
    let (after_auths, after_stakes, after_balances) =
        compile_accounts_to_authorizations(&after_map, &mints, &witnesses, &clock, &cluster);

    let raw_changes = if simulation_succeeded {
        diff_authorizations(&before_auths, &after_auths)
    } else {
        Vec::new()
    };

    // Detect Quantum Bunker Mode stake posture downgrades.
    let mut bunker_posture_changes = Vec::new();
    for (stake_key, after_rep) in &after_stakes {
        if let Some(before_rep) = before_stakes.get(stake_key)
            && before_rep.posture != after_rep.posture
        {
            let weakened = posture_rank(after_rep.posture) < posture_rank(before_rep.posture);
            bunker_posture_changes.push(BunkerPostureTransition {
                stake_account: stake_key.to_string(),
                before_posture: posture_label(before_rep.posture).into(),
                after_posture: posture_label(after_rep.posture).into(),
                weakened,
                reasons: after_rep.reasons.clone(),
            });
            if weakened {
                findings.push(FirewallFinding {
                    severity: "critical".into(),
                    code: "bunker_mode_weakened".into(),
                    message: format!(
                        "Transaction weakens Quantum Bunker Mode posture on stake account {stake_key} from {} to {}.",
                        posture_label(before_rep.posture),
                        posture_label(after_rep.posture)
                    ),
                    account: Some(stake_key.to_string()),
                    program_id: Some(stake::PROGRAM_ID.to_string()),
                });
            }
        }
    }

    // Collect mints for CoinGecko USD delta blast radius on Added / Changed Spend grants,
    // and discover any program owners of newly granted principals.
    let mut delta_mints: BTreeSet<String> = BTreeSet::new();
    let mut delegated_principals: BTreeSet<Pubkey> = BTreeSet::new();
    for ch in &raw_changes {
        let target_auth = match ch {
            AuthorizationChange::Added { authorization } => Some(authorization.as_ref()),
            AuthorizationChange::Changed { after, .. } => Some(after.as_ref()),
            AuthorizationChange::Removed { .. } => None,
        };
        if let Some(auth) = target_auth {
            if let Principal::Identity(p_str) = &auth.principal
                && let Ok(pk) = p_str.parse::<Pubkey>()
            {
                delegated_principals.insert(pk);
            }
            if auth.capability == Capability::Spend {
                let (m_from_c, _) = extract_mint_and_amount(&auth.constraints);
                let mint = if auth.resource.namespace == "solana:stake-account" {
                    Some(WRAPPED_SOL_MINT.to_owned())
                } else {
                    m_from_c.or_else(|| {
                        after_balances
                            .get(&auth.resource.id)
                            .and_then(|(_, _, m)| m.clone())
                    })
                };
                if let Some(m) = mint {
                    delta_mints.insert(m);
                }
            }
        }
    }

    // Check which delegated principals are program-owned accounts (PDAs) or executable programs.
    let mut delegated_owners: BTreeSet<Pubkey> = BTreeSet::new();
    if !delegated_principals.is_empty() {
        let p_vec: Vec<Pubkey> = delegated_principals.into_iter().collect();
        if let Ok(resp) = state
            .client
            .get_multiple_accounts_with_commitment(&p_vec, CommitmentConfig::finalized())
            .await
        {
            for (pk, maybe_acc) in p_vec.into_iter().zip(resp.value.into_iter()) {
                if let Some(acc) = maybe_acc {
                    if acc.executable && acc.owner == bpf_loader_upgradeable::id() {
                        delegated_owners.insert(pk);
                    } else if acc.owner != system_program::id() {
                        delegated_owners.insert(acc.owner);
                    }
                }
            }
        }
    }

    let invoked_programs: BTreeSet<Pubkey> =
        resolved.instructions.iter().map(|(p, _, _)| *p).collect();
    let mut runtime_warnings = Vec::new();
    let mint_vec: Vec<String> = delta_mints.into_iter().collect();

    let (market_fetched, program_verifications) = tokio::join!(
        state.market.fetch_tokens(&state.journal, &mint_vec),
        verify_programs(
            state,
            &cluster,
            &clock,
            &invoked_programs,
            &delegated_owners,
            &mut runtime_warnings,
        )
    );

    // Enrich each ARM AuthorizationChange with plain-language summary + delta USD exposure.
    let mut authority_changes = Vec::with_capacity(raw_changes.len());
    let mut total_added_nominal = 0.0_f64;
    let mut total_added_realizable = 0.0_f64;
    let mut priced_changes = 0usize;
    let mut unpriced_changes = 0usize;
    let mut any_spend_escalation = false;

    let facts = Facts {
        viewer: Some(signer.to_string()),
        yours: true,
        now: Some(clock.unix_timestamp),
        ..Default::default()
    };

    for ch in raw_changes {
        let (kind, auth_ref, prev_auth_opt) = match &ch {
            AuthorizationChange::Added { authorization } => {
                ("added", authorization.as_ref(), None)
            }
            AuthorizationChange::Changed { before, after } => {
                ("changed", after.as_ref(), Some(before.as_ref()))
            }
            AuthorizationChange::Removed { authorization } => {
                ("removed", authorization.as_ref(), None)
            }
        };
        let plain_summary = sentence(auth_ref, &facts);
        let allowance_label = allowance(auth_ref, None);
        let mut mint_opt = None;
        let mut symbol_opt = None;
        let mut delta_nominal = None;
        let mut delta_realizable = None;
        let mut risk_flags = Vec::new();

        if matches!(kind, "added" | "changed") && auth_ref.capability == Capability::Spend {
            let (m_from_c, after_amt) = extract_mint_and_amount(&auth_ref.constraints);
            let before_amt = prev_auth_opt.and_then(|b| extract_mint_and_amount(&b.constraints).1);
            let is_increase = match (before_amt, after_amt) {
                (None, _) => true,
                (Some(b), Some(a)) => a > b,
                (Some(_), None) => true,
            };
            if is_increase {
                any_spend_escalation = true;
                let mint = if auth_ref.resource.namespace == "solana:stake-account" {
                    Some(WRAPPED_SOL_MINT.to_owned())
                } else {
                    m_from_c.or_else(|| {
                        after_balances
                            .get(&auth_ref.resource.id)
                            .and_then(|(_, _, m)| m.clone())
                    })
                };
                if let Some(m) = mint {
                    let md = market_fetched.tokens.get(&m);
                    symbol_opt = md.and_then(|d| d.symbol.clone());
                    let bal_info = after_balances.get(&auth_ref.resource.id);
                    let decimals = bal_info
                        .and_then(|(_, d, _)| *d)
                        .or_else(|| md.and_then(|d| d.decimals));
                    let bal_ui = match (bal_info.map(|(amt, _, _)| *amt), decimals) {
                        (Some(raw), Some(dec)) => Some((raw as f64) / 10_f64.powi(i32::from(dec))),
                        _ => None,
                    };
                    let allow_ui = match (after_amt, decimals) {
                        (Some(raw), Some(dec)) if raw < NEAR_MAX && raw != UNLIMITED => {
                            Some((raw as f64) / 10_f64.powi(i32::from(dec)))
                        }
                        _ => None,
                    };
                    let eff_ui = match (bal_ui, allow_ui) {
                        (Some(b), Some(a)) => Some(b.min(a)),
                        (Some(b), None) => Some(b),
                        (None, Some(a)) => Some(a),
                        (None, None) => None,
                    };
                    let price = md.and_then(|d| d.price_usd);
                    let reserve = md.and_then(|d| d.total_reserve_usd);
                    if let (Some(u), Some(p)) = (eff_ui, price) {
                        let nom = round_usd(u * p);
                        let real = reserve.map(|r| round_usd(nom.min(r * 0.5)));
                        delta_nominal = Some(nom);
                        delta_realizable = real;
                        priced_changes += 1;
                        total_added_nominal += nom;
                        total_added_realizable += real.unwrap_or(nom);
                        if reserve.is_some_and(|r| r < 10_000.0 || r * 0.5 < nom * 0.5) {
                            risk_flags.push("illiquid_pool".into());
                        }
                        if md.and_then(|d| d.launchpad_graduated) == Some(false) {
                            risk_flags.push("ungraduated_bonding_curve".into());
                        }
                        if md
                            .and_then(|d| d.price_change_24h_pct)
                            .is_some_and(|pct| pct.abs() >= 50.0)
                        {
                            risk_flags.push("extreme_24h_volatility".into());
                        }
                        if md.and_then(|d| d.market_cap_usd).is_none() {
                            risk_flags.push("unverified_market_cap".into());
                        }
                    } else {
                        unpriced_changes += 1;
                        risk_flags.push("unpriced_mint".into());
                    }
                    mint_opt = Some(m);
                }
            }
        }

        authority_changes.push(FirewallAuthorityChange {
            kind: kind.into(),
            authorization_id: auth_ref.id.clone(),
            protocol: auth_ref.native_context.protocol.clone(),
            plain_summary,
            allowance_label,
            change: ch,
            mint: mint_opt,
            symbol: symbol_opt,
            delta_nominal_usd_at_risk: delta_nominal,
            delta_realizable_drain_usd: delta_realizable,
            market_risk_flags: risk_flags,
        });
    }

    let delta_usd_exposure = DeltaUsdExposure {
        total_added_nominal_usd: round_usd(total_added_nominal),
        total_added_realizable_drain_usd: round_usd(total_added_realizable),
        priced_changes_count: priced_changes,
        unpriced_changes_count: unpriced_changes,
    };

    if any_spend_escalation {
        findings.push(FirewallFinding {
            severity: "warning".into(),
            code: "new_standing_spend_authority".into(),
            message: format!(
                "Transaction grants or expands standing spend authority (+${:.2} nominal USD at risk).",
                delta_usd_exposure.total_added_nominal_usd
            ),
            account: None,
            program_id: None,
        });
    }

    // Evaluate program verification findings.
    let mut any_program_mismatch = false;
    let mut any_uncertified_non_core = false;
    for pv in &program_verifications {
        if let Some(att) = &pv.attestation {
            if att.status == "mismatch" {
                any_program_mismatch = true;
                findings.push(FirewallFinding {
                    severity: "critical".into(),
                    code: "program_attestation_mismatch".into(),
                    message: format!(
                        "Program {} deployed sBPF ELF does NOT match its certified or OtterSec verified hash.",
                        pv.program_id
                    ),
                    account: None,
                    program_id: Some(pv.program_id.clone()),
                });
            } else if att.status == "uncatalogued" {
                let is_core = pv
                    .program_id
                    .parse::<Pubkey>()
                    .is_ok_and(|k| is_well_known_core_program(&k));
                if !is_core {
                    any_uncertified_non_core = true;
                    findings.push(FirewallFinding {
                        severity: "warning".into(),
                        code: "uncertified_program".into(),
                        message: format!(
                            "Program {} is not attested in Velon's certified registry or OtterSec verify.osec.io.",
                            pv.program_id
                        ),
                        account: None,
                        program_id: Some(pv.program_id.clone()),
                    });
                }
            }
        }
    }

    // Policy verdict calculation.
    let mut block = !simulation_succeeded || any_program_mismatch;
    let mut warn = false;

    if req.policy.block_authority_takeover
        && findings.iter().any(|f| {
            matches!(
                f.code.as_str(),
                "account_ownership_takeover"
                    | "nonce_authority_transfer"
                    | "token_set_authority"
                    | "stake_authority_change"
                    | "program_upgrade_or_authority_change"
                    | "cpi_account_ownership_takeover"
                    | "cpi_token_owner_takeover"
                    | "cpi_close_authority_takeover"
                    | "cpi_mint_authority_takeover"
                    | "cpi_freeze_authority_takeover"
            )
        })
    {
        block = true;
    }

    if req.policy.block_bunker_weakening
        && bunker_posture_changes.iter().any(|t| t.weakened)
    {
        block = true;
    }

    if req.policy.block_durable_nonce
        && findings.iter().any(|f| f.code == "durable_nonce_detected")
    {
        block = true;
    }

    if req.policy.block_uncertified_programs && any_uncertified_non_core {
        block = true;
    }

    if let Some(max_usd) = req.policy.max_new_usd_exposure
        && delta_usd_exposure.total_added_nominal_usd > max_usd
    {
        block = true;
        findings.push(FirewallFinding {
            severity: "critical".into(),
            code: "max_new_usd_exposure_exceeded".into(),
            message: format!(
                "New standing spend exposure (${:.2}) exceeds policy cap (${:.2}).",
                delta_usd_exposure.total_added_nominal_usd, max_usd
            ),
            account: None,
            program_id: None,
        });
    }

    if !block
        && findings
            .iter()
            .any(|f| f.severity == "warning" || f.severity == "critical")
    {
        warn = true;
    }

    let verdict = if block {
        FirewallVerdict::Block
    } else if warn {
        FirewallVerdict::Warn
    } else {
        FirewallVerdict::Allow
    };

    let plain_summary = match verdict {
        FirewallVerdict::Block => {
            let critical_codes: Vec<&str> = findings
                .iter()
                .filter(|f| f.severity == "critical")
                .map(|f| f.code.as_str())
                .collect();
            format!(
                "BLOCKED: {} standing authority change(s) and {} finding(s) triggered policy block [{}].",
                authority_changes.len(),
                findings.len(),
                critical_codes.join(", ")
            )
        }
        FirewallVerdict::Warn => format!(
            "WARNING: {} standing authority change(s) detected (+${:.2} nominal USD at risk); review findings before signing.",
            authority_changes.len(),
            delta_usd_exposure.total_added_nominal_usd
        ),
        FirewallVerdict::Allow => {
            if authority_changes.is_empty() {
                "ALLOWED: Simulation succeeded with no standing authority escalations or takeover risks.".into()
            } else {
                format!(
                    "ALLOWED: Simulation succeeded cleanly ({} authority removal/update change(s), zero risk triggers).",
                    authority_changes.len()
                )
            }
        }
    };

    Ok(SimulateTransactionResponse {
        simulation_id,
        cluster,
        slot,
        signer: signer.to_string(),
        message_version: resolved.version_label.into(),
        verdict,
        simulation_succeeded,
        simulation_error,
        findings,
        authority_changes,
        bunker_posture_changes,
        program_verifications,
        market_status: market_fetched.status,
        delta_usd_exposure,
        runtime_warnings,
        plain_summary,
    })
}
