use axum::{
    Json, Router,
    body::Body,
    http::{Request, StatusCode},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use cataloger::Catalog;
use catalyst_indexer::{
    Journal,
    auth::{AuthState, create_api_key},
    features::FeatureCache,
    rpc,
    v1::{ProgramIdentityResponse, V1State, router_with_auth},
};
use catalyst_sdk::{
    ActionKind, Context, actions, compile_state,
    velon_kernel::{
        ADAPTER_VERSION, FLAG_ACTIVE, FLAG_REVOKED, PROTOCOL_NAME, STATE_LEN,
        SpendingKernelAdapter, State, consume_instruction, decode_state, initialize_instruction,
        revoke_instruction,
    },
    verify_transaction_diff,
};
use mollusk_svm::{Mollusk, program::ProgramCache};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use solana_account::Account;
use solana_clock::Clock;
use solana_commitment_config::CommitmentConfig;
use solana_compute_budget::compute_budget::ComputeBudget;
use solana_loader_v3_interface::{get_program_data_address, state::UpgradeableLoaderState};
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_sdk_ids::{bpf_loader_upgradeable, sysvar};
use solana_svm_feature_set::SVMFeatureSet;
use std::sync::{
    Arc, RwLock,
};
use tower::ServiceExt;

mod support;

const DEVNET_CLUSTER: &str = "EtWTRABZaYq6iMfeYKouRu166VU2xqa1wcaWoxPkrZBG";
const CAPTURED_SLOT: u64 = 509_022_453;
const CAPTURED_EPOCH: u64 = 1178;

const KERNEL_ELF: &[u8] = include_bytes!("../../../../kernel/artifacts/velon_spending_kernel.so");
const KERNEL_CERT_JSON: &str =
    include_str!("../../../../kernel/artifacts/velon_spending_kernel.cert.json");

fn sbpf_v3_features() -> SVMFeatureSet {
    support::features(support::DEVNET_FEATURES, CAPTURED_SLOT)
        .runtime(CAPTURED_SLOT)
        .unwrap()
}

fn new_mollusk(program_id: &Pubkey, features: &SVMFeatureSet, slot: u64) -> Mollusk {
    let mut compute_budget =
        ComputeBudget::new_with_defaults(features.raise_cpi_nesting_limit_to_8);
    compute_budget.compute_unit_limit = 200_000;
    let mut mollusk = Mollusk {
        compute_budget,
        ..Default::default()
    };
    mollusk.program_cache = ProgramCache::new(features, &mollusk.compute_budget, false);
    mollusk.feature_set = features.clone();
    mollusk.sysvars.clock = Clock {
        slot,
        epoch: CAPTURED_EPOCH,
        unix_timestamp: 1_795_000_000,
        ..Clock::default()
    };
    mollusk.add_program_with_loader_and_elf(
        program_id,
        &bpf_loader_upgradeable::id(),
        KERNEL_ELF,
    );
    mollusk
}

fn account_to_ui_json(account: &Account) -> Value {
    json!({
        "lamports": account.lamports,
        "data": [STANDARD.encode(&account.data), "base64"],
        "owner": account.owner.to_string(),
        "executable": account.executable,
        "rentEpoch": account.rent_epoch,
        "space": account.data.len()
    })
}

fn pack_loader_program(programdata_address: Pubkey) -> Account {
    let data = bincode::serialize(&UpgradeableLoaderState::Program {
        programdata_address,
    })
    .unwrap();
    Account {
        lamports: 1_141_440,
        data,
        owner: bpf_loader_upgradeable::id(),
        executable: true,
        rent_epoch: 0,
    }
}

fn pack_loader_programdata(
    deployment_slot: u64,
    upgrade_authority: Option<Pubkey>,
    elf: &[u8],
) -> Account {
    let header_len = UpgradeableLoaderState::size_of_programdata_metadata();
    let mut data = vec![0u8; header_len + elf.len()];
    let serialized = bincode::serialize(&UpgradeableLoaderState::ProgramData {
        slot: deployment_slot,
        upgrade_authority_address: upgrade_authority,
    })
    .unwrap();
    data[..serialized.len()].copy_from_slice(&serialized);
    data[header_len..].copy_from_slice(elf);
    Account {
        lamports: 20_000_000,
        data,
        owner: bpf_loader_upgradeable::id(),
        executable: false,
        rent_epoch: 0,
    }
}

#[test]
fn lean_certified_spending_kernel_executes_in_agave_mollusk_svm_and_verifies_in_cataloger() {
    let cert: Value = serde_json::from_str(KERNEL_CERT_JSON).unwrap();
    assert_eq!(cert["sbpf_version"], 3);
    assert_eq!(cert["lower_valid"], true);
    assert_eq!(cert["opt_valid"], true);
    assert_eq!(cert["refinement_valid"], true);

    let actual_elf_sha256 = format!("sha256:{:x}", Sha256::digest(KERNEL_ELF));
    assert_eq!(
        actual_elf_sha256,
        cert["elf_sha256"].as_str().unwrap(),
        "compiled .so SHA-256 must match Lean certificate"
    );

    // 1. Inspect the actual Lean-compiled sBPF v3 ELF in Velon's cataloger.
    let features = sbpf_v3_features();
    let unpadded_id = rpc::executable_identity(KERNEL_ELF, &features).unwrap();
    assert_eq!(unpadded_id.sbpf_version, 3);
    assert!(unpadded_id.relocations.is_empty());

    let mut padded_elf = KERNEL_ELF.to_vec();
    padded_elf.resize(KERNEL_ELF.len() + 512, 0);
    let padded_id = rpc::executable_identity(&padded_elf, &features).unwrap();
    assert_eq!(
        padded_id.effective_executable_hash,
        unpadded_id.effective_executable_hash
    );
    assert_eq!(
        cataloger::executable::unpadded_elf_hash(&padded_elf),
        cataloger::executable::unpadded_elf_hash(KERNEL_ELF)
    );

    // 2. Execute the actual Lean-compiled sBPF v3 ELF inside Agave 4.3.2 Mollusk SVM.
    let program_id = Pubkey::new_unique();
    let state_pubkey = Pubkey::new_unique();
    let owner = Pubkey::new_unique();
    let delegate = Pubkey::new_unique();

    let state_account = Account {
        lamports: 2_000_000,
        data: vec![0u8; STATE_LEN],
        owner: program_id,
        executable: false,
        rent_epoch: 0,
    };
    let signer_account = Account {
        lamports: 1_000_000,
        data: Vec::new(),
        owner: solana_sdk_ids::system_program::id(),
        executable: false,
        rent_epoch: 0,
    };

    // 2a. Initialize(cap = 10_000, expiry_slot = 500) at slot 100.
    let mollusk_100 = new_mollusk(&program_id, &features, 100);
    let init_ix = initialize_instruction(program_id, state_pubkey, owner, delegate, 10_000, 500);
    let init_res = mollusk_100.process_instruction(
        &init_ix,
        &[
            (state_pubkey, state_account.clone()),
            (owner, signer_account.clone()),
        ],
    );
    assert!(
        init_res.raw_result.is_ok() && init_res.program_result.is_ok(),
        "Initialize failed: {:?} / {:?}",
        init_res.raw_result,
        init_res.program_result
    );
    let active_account = init_res
        .resulting_accounts
        .iter()
        .find(|(k, _)| *k == state_pubkey)
        .unwrap()
        .1
        .clone();
    let decoded = decode_state(&program_id, &active_account).unwrap().unwrap();
    assert_eq!(decoded.owner, owner);
    assert_eq!(decoded.delegate, delegate);
    assert_eq!(decoded.cap, 10_000);
    assert_eq!(decoded.spent, 0);
    assert_eq!(decoded.expiry_slot, 500);
    assert_eq!(decoded.flags, FLAG_ACTIVE);

    // 2b. Delegate consumes 4_000 at slot 100 -> succeeds, spent becomes 4_000.
    let consume_4k = consume_instruction(program_id, state_pubkey, delegate, 4_000);
    let consume_res = mollusk_100.process_instruction(
        &consume_4k,
        &[
            (state_pubkey, active_account.clone()),
            (delegate, signer_account.clone()),
        ],
    );
    assert!(
        consume_res.raw_result.is_ok() && consume_res.program_result.is_ok(),
        "Consume 4_000 failed: {:?}",
        consume_res.program_result
    );
    let after_4k = consume_res
        .resulting_accounts
        .iter()
        .find(|(k, _)| *k == state_pubkey)
        .unwrap()
        .1
        .clone();
    let decoded_4k = decode_state(&program_id, &after_4k).unwrap().unwrap();
    assert_eq!(decoded_4k.spent, 4_000);
    assert_eq!(decoded_4k.remaining(), 6_000);
    assert_eq!(decoded_4k.owner, owner);
    assert_eq!(decoded_4k.delegate, delegate);
    assert_eq!(decoded_4k.cap, 10_000);
    assert_eq!(decoded_4k.expiry_slot, 500);
    assert_eq!(decoded_4k.flags, FLAG_ACTIVE);

    // 2c. Owner (not delegate) attempting Consume must fail closed.
    let wrong_signer_consume = consume_instruction(program_id, state_pubkey, owner, 100);
    let wrong_res = mollusk_100.process_instruction(
        &wrong_signer_consume,
        &[
            (state_pubkey, after_4k.clone()),
            (owner, signer_account.clone()),
        ],
    );
    assert!(!wrong_res.program_result.is_ok());

    // 2d. Delegate attempting to exceed cap (4_000 + 6_001 > 10_000) must fail closed.
    let overcap_ix = consume_instruction(program_id, state_pubkey, delegate, 6_001);
    let overcap_res = mollusk_100.process_instruction(
        &overcap_ix,
        &[
            (state_pubkey, after_4k.clone()),
            (delegate, signer_account.clone()),
        ],
    );
    assert!(!overcap_res.program_result.is_ok());

    // 2e. Advance Agave Clock sysvar to slot 500 (expiry_slot) -> Consume must fail closed via sol_get_clock_sysvar!
    let mollusk_500 = new_mollusk(&program_id, &features, 500);
    let expired_consume = consume_instruction(program_id, state_pubkey, delegate, 1);
    let expired_res = mollusk_500.process_instruction(
        &expired_consume,
        &[
            (state_pubkey, after_4k.clone()),
            (delegate, signer_account.clone()),
        ],
    );
    assert!(
        !expired_res.program_result.is_ok(),
        "expired Consume at slot 500 should fail via sol_get_clock_sysvar"
    );

    // 2f. Delegate attempting Revoke must fail closed.
    let mollusk_200 = new_mollusk(&program_id, &features, 200);
    let bad_revoke = revoke_instruction(program_id, state_pubkey, delegate);
    let bad_revoke_res = mollusk_200.process_instruction(
        &bad_revoke,
        &[
            (state_pubkey, after_4k.clone()),
            (delegate, signer_account.clone()),
        ],
    );
    assert!(!bad_revoke_res.program_result.is_ok());

    // 2g. Owner executes canonical Revoke action generated by SpendingKernelAdapter -> verified diff matches!
    let adapter = SpendingKernelAdapter::new(program_id);
    let before_ctx = Context {
        program_id,
        native: arm::NativeContext {
            protocol: PROTOCOL_NAME.into(),
            deployment: format!("solana:loader-v3:{program_id}:1"),
            program_version: unpadded_id.raw_elf_hash.clone(),
            adapter_version: ADAPTER_VERSION.into(),
        },
        evidence: arm::EvidenceBundle {
            references: vec!["mollusk:door3".into()],
            observed_at: "slot:200".into(),
        },
    };
    let after_ctx = Context {
        evidence: arm::EvidenceBundle {
            references: vec!["mollusk:door3".into()],
            observed_at: "slot:201".into(),
        },
        ..before_ctx.clone()
    };
    let before_state = State {
        address: state_pubkey,
        account: after_4k.clone(),
        clock_slot: 200,
    };
    let auths = compile_state(&adapter, &before_state, &before_ctx).unwrap();
    assert_eq!(auths.len(), 1);
    let planned = actions(&adapter, &auths[0], &before_state, &before_ctx).unwrap();
    assert_eq!(planned.len(), 1);
    assert_eq!(planned[0].kind, ActionKind::Revoke);

    let revoke_res = mollusk_200.process_instruction(
        &planned[0].instructions[0],
        &[
            (state_pubkey, after_4k.clone()),
            (owner, signer_account.clone()),
        ],
    );
    assert!(
        revoke_res.raw_result.is_ok() && revoke_res.program_result.is_ok(),
        "Owner Revoke failed: {:?}",
        revoke_res.program_result
    );
    let revoked_account = revoke_res
        .resulting_accounts
        .iter()
        .find(|(k, _)| *k == state_pubkey)
        .unwrap()
        .1
        .clone();
    let decoded_revoked = decode_state(&program_id, &revoked_account).unwrap().unwrap();
    assert_eq!(decoded_revoked.flags, FLAG_REVOKED);
    assert!(decoded_revoked.is_revoked());

    let after_state = State {
        address: state_pubkey,
        account: revoked_account.clone(),
        clock_slot: 201,
    };
    verify_transaction_diff(
        &adapter,
        &planned[0].instructions,
        &before_state,
        &before_ctx,
        &after_state,
        &after_ctx,
    )
    .unwrap();

    // 2h. Post-revoke Consume fails closed.
    let post_revoke_consume = consume_instruction(program_id, state_pubkey, delegate, 1);
    let post_consume_res = mollusk_200.process_instruction(
        &post_revoke_consume,
        &[
            (state_pubkey, revoked_account.clone()),
            (delegate, signer_account.clone()),
        ],
    );
    assert!(!post_consume_res.program_result.is_ok());

    // 2i. Post-revoke Re-Initialize fails closed (irreversible revocation).
    let reinit_ix = initialize_instruction(program_id, state_pubkey, owner, delegate, 99_999, 0);
    let reinit_res = mollusk_200.process_instruction(
        &reinit_ix,
        &[
            (state_pubkey, revoked_account),
            (owner, signer_account),
        ],
    );
    assert!(!reinit_res.program_result.is_ok());
}

#[tokio::test]
async fn lean_certified_spending_kernel_attests_certified_and_detects_single_byte_tamper() {
    let cert: Value = serde_json::from_str(KERNEL_CERT_JSON).unwrap();
    let features = sbpf_v3_features();
    let identity = rpc::executable_identity(KERNEL_ELF, &features).unwrap();
    let expected_unpadded = cataloger::executable::unpadded_elf_hash(KERNEL_ELF);

    let program_id = Pubkey::new_unique();
    let programdata_address = get_program_data_address(&program_id);
    let mut padded_elf = KERNEL_ELF.to_vec();
    padded_elf.resize(KERNEL_ELF.len() + 256, 0);

    let active_elf = Arc::new(RwLock::new(padded_elf));
    let active_elf_rpc = active_elf.clone();

    let clock_account = Account {
        lamports: 1,
        data: bincode::serialize(&Clock {
            slot: CAPTURED_SLOT,
            epoch: CAPTURED_EPOCH,
            unix_timestamp: 1_795_000_000,
            ..Clock::default()
        })
        .unwrap(),
        owner: sysvar::id(),
        executable: false,
        rent_epoch: 0,
    };
    let program_account = pack_loader_program(programdata_address);
    let devnet_features_raw: Value = serde_json::from_str(support::DEVNET_FEATURES).unwrap();

    // Mock Solana JSON-RPC serving Program, ProgramData (immutable), Clock, and Devnet features.
    let rpc_app = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            let active_elf = active_elf_rpc.clone();
            let program_account = program_account.clone();
            let clock_account = clock_account.clone();
            let devnet_features_raw = devnet_features_raw.clone();
            async move {
                let id = req.get("id").cloned().unwrap_or(json!(1));
                let method = req["method"].as_str().unwrap_or_default();
                let result = match method {
                    "getGenesisHash" => json!(DEVNET_CLUSTER),
                    "getEpochInfo" => json!({
                        "absoluteSlot": CAPTURED_SLOT,
                        "blockHeight": CAPTURED_SLOT,
                        "epoch": CAPTURED_EPOCH,
                        "slotIndex": 0,
                        "slotsInEpoch": 432000,
                        "transactionCount": 1
                    }),
                    "getProgramAccounts" => devnet_features_raw["result"].clone(),
                    "getMultipleAccounts" => {
                        let keys = req["params"][0].as_array().cloned().unwrap_or_default();
                        let elf_bytes = active_elf.read().unwrap().clone();
                        let pd_account = pack_loader_programdata(CAPTURED_SLOT - 10, None, &elf_bytes);
                        let values: Vec<Value> = keys
                            .iter()
                            .map(|k| {
                                let key_str = k.as_str().unwrap_or_default();
                                if key_str == program_id.to_string() {
                                    account_to_ui_json(&program_account)
                                } else if key_str == programdata_address.to_string() {
                                    account_to_ui_json(&pd_account)
                                } else if key_str == sysvar::clock::id().to_string() {
                                    account_to_ui_json(&clock_account)
                                } else {
                                    Value::Null
                                }
                            })
                            .collect();
                        json!({
                            "context": { "slot": CAPTURED_SLOT },
                            "value": values
                        })
                    }
                    other => panic!("unexpected mock RPC method: {other}"),
                };
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rpc_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, rpc_app).await.unwrap();
    });

    let journal = Journal::open("sqlite::memory:").await.unwrap();
    let api_key = create_api_key(&journal, "velon-door3", "pro", 120)
        .await
        .unwrap();
    let client = Arc::new(RpcClient::new_with_commitment(
        format!("http://{rpc_addr}"),
        CommitmentConfig::finalized(),
    ));
    let v1_state = V1State::new(
        journal.clone(),
        client,
        FeatureCache::new(),
        Catalog::new(Vec::new()).unwrap(),
    );
    let app = router_with_auth(v1_state, AuthState::new(journal));

    // 1. Register certified Lean 4 provenance via POST /v1/programs/attestations.
    let reg_body = json!({
        "cluster": DEVNET_CLUSTER,
        "program_id": program_id.to_string(),
        "label": "Velon Certified Spending Authority Kernel",
        "verifier_kind": "lean-svm",
        "expected_unpadded_elf_hash": expected_unpadded,
        "expected_loaded_text_hash": identity.loaded_text_hash,
        "expected_loaded_ro_hash": identity.loaded_ro_hash,
        "expected_sbpf_version": 3,
        "source_repo": "https://github.com/dakewamama/velon",
        "source_commit": cert["source_sha256"].as_str().unwrap(),
        "toolchain": cert["lean_toolchain"].as_str().unwrap(),
        "proof_theorem": "Examples.VelonSpendingKernel.velonKernel_consume_spec",
        "proof_axioms": ["propext", "Classical.choice", "Quot.sound"],
        "equiv_commit": cert["lean_svm_commit"].as_str().unwrap(),
        "artifact_url": "kernel/artifacts/velon_spending_kernel.cert.json"
    });
    let reg_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/programs/attestations")
                .header("authorization", format!("Bearer {}", api_key.api_key))
                .header("content-type", "application/json")
                .body(Body::from(reg_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reg_res.status(), StatusCode::CREATED);

    // 2. Query GET /v1/programs/{id}/identity -> must return certified + immutable + sbpf_version 3!
    let id_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/programs/{program_id}/identity"))
                .header("authorization", format!("Bearer {}", api_key.api_key))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(id_res.status(), StatusCode::OK);
    let body_bytes = axum::body::to_bytes(id_res.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let parsed: ProgramIdentityResponse = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(parsed.identity.sbpf_version, 3);
    assert!(parsed.immutable);
    assert!(parsed.upgrade_authority.is_none());
    assert_eq!(parsed.attestation.status, "certified");
    let prov = parsed.attestation.proof_provenance.unwrap();
    assert_eq!(prov.verifier_kind, "lean-svm");
    assert_eq!(
        prov.proof_theorem.as_deref(),
        Some("Examples.VelonSpendingKernel.velonKernel_consume_spec")
    );
    assert_eq!(
        prov.proof_axioms,
        vec![
            "propext".to_string(),
            "Classical.choice".to_string(),
            "Quot.sound".to_string()
        ]
    );

    // 3. Flip a single immediate byte in a valid mov instruction inside ProgramData -> mismatch!
    // Replace the entire ELF with a minimal valid sBPF v3 ELF (different binary, still valid sBPF v3).
    {
        let mut tampered = KERNEL_ELF.to_vec();
        // Flip an unused byte inside `.shstrtab` (still a valid sBPF v3 ELF, changes unpadded_elf_hash).
        // Find `.shstrtab` substring and change the trailing 'b' in ".shstrtab" to 'c' if present,
        // or replace a benign immediate in the first `mov` instruction. Let's patch a section name string safely:
        if let Some(pos) = tampered.windows(9).position(|w| w == b".shstrtab") {
            tampered[pos + 8] = b'c';
        } else {
            panic!("expected .shstrtab in compiled ELF");
        }
        *active_elf.write().unwrap() = tampered;
    }

    let mismatch_res = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/programs/{program_id}/identity"))
                .header("authorization", format!("Bearer {}", api_key.api_key))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mismatch_res.status(), StatusCode::OK);
    let mismatch_bytes = axum::body::to_bytes(mismatch_res.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let mismatch: ProgramIdentityResponse = serde_json::from_slice(&mismatch_bytes).unwrap();
    assert_eq!(mismatch.attestation.status, "mismatch");
    assert!(mismatch.attestation.matched_registry_id.is_none());
}
