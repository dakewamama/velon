use axum::{
    Json, Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use cataloger::Catalog;
use catalyst_indexer::{
    Journal,
    auth::{AuthState, create_api_key},
    catalog_manager::CatalogManager,
    features::FeatureCache,
    ottersec::{OtterSecClient, OtterSecConfig},
    rpc,
    v1::{
        MonitorAlertView, MonitorView, ProgramIdentityResponse, RegisteredAttestationView,
        V1State, emit_program_upgrade_alerts, router_with_auth, sign_webhook_payload,
    },
};
use serde_json::{Value, json};
use solana_account::Account;
use solana_clock::Clock;
use solana_commitment_config::CommitmentConfig;
use solana_loader_v3_interface::{get_program_data_address, state::UpgradeableLoaderState};
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_sdk_ids::{bpf_loader_upgradeable, sysvar};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Instant,
};
use tower::ServiceExt;

mod support;

const MAINNET_CLUSTER: &str = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";
const SLOT: u64 = 454_547_887;
const EPOCH: u64 = 1052;
const TIMESTAMP: i64 = 1_791_463_325;

fn ui_account_json(acc: &Account) -> Value {
    json!({
        "lamports": acc.lamports,
        "data": [STANDARD.encode(&acc.data), "base64"],
        "owner": acc.owner.to_string(),
        "executable": acc.executable,
        "rentEpoch": acc.rent_epoch,
        "space": acc.data.len()
    })
}

/// Build an exact 2-PHDR `lean-svm` sBPF v3 `.so` binary (`.rodata` + `.text` + section headers).
fn build_lean_svm_v3_elf(rodata: &[u8], text: &[u8]) -> Vec<u8> {
    let align_up = |n: usize, a: usize| ((n + a - 1) / a) * a;
    let mut rodata_padded = vec![0u8; 8];
    rodata_padded.extend_from_slice(rodata);
    rodata_padded.resize(align_up(rodata_padded.len(), 8), 0);

    let phnum: u16 = 2;
    let ph_end: usize = 64 + 56 * (phnum as usize);
    let rodata_off: usize = ph_end;
    let rodata_size: usize = rodata_padded.len();
    let text_off: usize = rodata_off + rodata_size;
    let text_size: usize = text.len();

    let mut shstrtab = vec![0u8];
    let rodata_name = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".rodata\0");
    let text_name = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".text\0");
    let shstrtab_name = shstrtab.len() as u32;
    shstrtab.extend_from_slice(b".shstrtab\0");

    let shstrtab_off = align_up(text_off + text_size, 8);
    let shoff = align_up(shstrtab_off + shstrtab.len(), 8);
    let shnum: u16 = 4;

    let mut out = Vec::with_capacity(shoff + 4 * 64);
    out.extend_from_slice(b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00");
    out.extend_from_slice(&3_u16.to_le_bytes());
    out.extend_from_slice(&247_u16.to_le_bytes());
    out.extend_from_slice(&1_u32.to_le_bytes());
    out.extend_from_slice(&0x100000000_u64.to_le_bytes());
    out.extend_from_slice(&64_u64.to_le_bytes());
    out.extend_from_slice(&(shoff as u64).to_le_bytes());
    out.extend_from_slice(&3_u32.to_le_bytes());
    out.extend_from_slice(&64_u16.to_le_bytes());
    out.extend_from_slice(&56_u16.to_le_bytes());
    out.extend_from_slice(&phnum.to_le_bytes());
    out.extend_from_slice(&64_u16.to_le_bytes());
    out.extend_from_slice(&shnum.to_le_bytes());
    out.extend_from_slice(&3_u16.to_le_bytes());

    let push_phdr = |buf: &mut Vec<u8>, flags: u32, off: usize, vaddr: u64, sz: usize| {
        buf.extend_from_slice(&1_u32.to_le_bytes());
        buf.extend_from_slice(&flags.to_le_bytes());
        buf.extend_from_slice(&(off as u64).to_le_bytes());
        buf.extend_from_slice(&vaddr.to_le_bytes());
        buf.extend_from_slice(&vaddr.to_le_bytes());
        buf.extend_from_slice(&(sz as u64).to_le_bytes());
        buf.extend_from_slice(&(sz as u64).to_le_bytes());
        buf.extend_from_slice(&8_u64.to_le_bytes());
    };
    push_phdr(&mut out, 4, rodata_off, 0x0, rodata_size);
    push_phdr(&mut out, 1, text_off, 0x100000000, text_size);

    out.extend_from_slice(&rodata_padded);
    out.extend_from_slice(text);
    out.resize(shstrtab_off, 0);
    out.extend_from_slice(&shstrtab);
    out.resize(shoff, 0);

    let push_shdr = |buf: &mut Vec<u8>,
                     name: u32,
                     sh_type: u32,
                     flags: u64,
                     addr: u64,
                     off: usize,
                     sz: usize,
                     align: u64| {
        buf.extend_from_slice(&name.to_le_bytes());
        buf.extend_from_slice(&sh_type.to_le_bytes());
        buf.extend_from_slice(&flags.to_le_bytes());
        buf.extend_from_slice(&addr.to_le_bytes());
        buf.extend_from_slice(&(off as u64).to_le_bytes());
        buf.extend_from_slice(&(sz as u64).to_le_bytes());
        buf.extend_from_slice(&0_u32.to_le_bytes());
        buf.extend_from_slice(&0_u32.to_le_bytes());
        buf.extend_from_slice(&align.to_le_bytes());
        buf.extend_from_slice(&0_u64.to_le_bytes());
    };
    push_shdr(&mut out, 0, 0, 0, 0, 0, 0, 0);
    push_shdr(&mut out, rodata_name, 1, 2, 0x0, rodata_off, rodata_size, 8);
    push_shdr(&mut out, text_name, 1, 6, 0x100000000, text_off, text_size, 8);
    push_shdr(
        &mut out,
        shstrtab_name,
        3,
        0,
        0,
        shstrtab_off,
        shstrtab.len(),
        1,
    );
    out
}

fn make_program_account(pda: Pubkey) -> Account {
    Account {
        lamports: 1_141_440,
        data: bincode::serialize(&UpgradeableLoaderState::Program {
            programdata_address: pda,
        })
        .unwrap(),
        owner: bpf_loader_upgradeable::id(),
        executable: true,
        rent_epoch: u64::MAX,
    }
}

fn make_programdata_account(slot: u64, authority: Option<Pubkey>, elf_with_slack: &[u8]) -> Account {
    let mut data = bincode::serialize(&UpgradeableLoaderState::ProgramData {
        slot,
        upgrade_authority_address: authority,
    })
    .unwrap();
    let meta_len = UpgradeableLoaderState::size_of_programdata_metadata();
    data.resize(meta_len, 0);
    data.extend_from_slice(elf_with_slack);
    Account {
        lamports: 10_000_000,
        data,
        owner: bpf_loader_upgradeable::id(),
        executable: false,
        rent_epoch: u64::MAX,
    }
}

fn make_clock_account(slot: u64) -> Account {
    let clock = Clock {
        slot,
        epoch_start_timestamp: TIMESTAMP - 1000,
        epoch: EPOCH,
        leader_schedule_epoch: EPOCH + 1,
        unix_timestamp: TIMESTAMP,
    };
    Account {
        lamports: 1,
        data: bincode::serialize(&clock).unwrap(),
        owner: sysvar::id(),
        executable: false,
        rent_epoch: u64::MAX,
    }
}

#[tokio::test]
async fn door1_certified_sbpf_v3_oracle_attestation_drift_and_webhooks() {
    let program_id = Pubkey::new_unique();
    let pda = get_program_data_address(&program_id);
    let auth_a = Pubkey::new_unique();
    let auth_b = Pubkey::new_unique();

    let text_v1: [u8; 24] = [
        0xb7, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // mov64 r0, 0
        0xb7, 0x01, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, // mov64 r1, 7
        0x95, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // exit
    ];
    let text_v2: [u8; 24] = [
        0xb7, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // mov64 r0, 0
        0xb7, 0x01, 0x00, 0x00, 0x63, 0x00, 0x00, 0x00, // mov64 r1, 99 (swapped!)
        0x95, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // exit
    ];

    let elf_v1_unpadded = build_lean_svm_v3_elf(b"percolator-lean-v1", &text_v1);
    let mut elf_v1_padded = elf_v1_unpadded.clone();
    elf_v1_padded.resize(elf_v1_unpadded.len() + 512, 0);

    let elf_v2_unpadded = build_lean_svm_v3_elf(b"percolator-lean-v2-rogue", &text_v2);
    let mut elf_v2_padded = elf_v2_unpadded.clone();
    elf_v2_padded.resize(elf_v2_unpadded.len() + 512, 0);

    let prog_acc = make_program_account(pda);
    // Stage 0: v1 ELF @ SLOT-100, auth_a
    // Stage 1: v1 ELF @ SLOT-100, auth_b (authority_changed only)
    // Stage 2: v2 ELF @ SLOT+10, None (upgraded + immutable authority_changed!)
    let pda_stage0 = make_programdata_account(SLOT - 100, Some(auth_a), &elf_v1_padded);
    let pda_stage1 = make_programdata_account(SLOT - 100, Some(auth_b), &elf_v1_padded);
    let pda_stage2 = make_programdata_account(SLOT + 10, None, &elf_v2_padded);

    let stage = Arc::new(AtomicUsize::new(0));
    let inject_unknown_feature = Arc::new(AtomicBool::new(false));
    let features_clean = support::feature_response(support::MAINNET_FEATURES);
    let mut features_with_unknown = features_clean.clone();
    // Inject an active feature unknown to the pinned Agave runtime.
    let unknown_feature_key = Pubkey::new_unique();
    let mut unknown_feat_data = vec![1u8];
    unknown_feat_data.extend_from_slice(&(SLOT - 5).to_le_bytes());
    features_with_unknown["value"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "pubkey": unknown_feature_key.to_string(),
            "account": {
                "lamports": 1,
                "data": [STANDARD.encode(&unknown_feat_data), "base64"],
                "owner": solana_sdk_ids::feature::id().to_string(),
                "executable": false,
                "rentEpoch": u64::MAX,
                "space": unknown_feat_data.len()
            }
        }));

    let stage_srv = stage.clone();
    let unknown_srv = inject_unknown_feature.clone();
    let mock_rpc = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            let stage_srv = stage_srv.clone();
            let unknown_srv = unknown_srv.clone();
            let prog_acc = prog_acc.clone();
            let pda_stage0 = pda_stage0.clone();
            let pda_stage1 = pda_stage1.clone();
            let pda_stage2 = pda_stage2.clone();
            let features_clean = features_clean.clone();
            let features_with_unknown = features_with_unknown.clone();
            async move {
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or_default();
                let st = stage_srv.load(Ordering::SeqCst);
                let cur_slot = SLOT + (st as u64) * 20;
                let cur_pda = match st {
                    0 => &pda_stage0,
                    1 => &pda_stage1,
                    _ => &pda_stage2,
                };
                let result = match method {
                    "getGenesisHash" => json!(MAINNET_CLUSTER),
                    "getSlot" => json!(cur_slot),
                    "getEpochInfo" => json!({
                        "absoluteSlot": cur_slot,
                        "blockHeight": cur_slot,
                        "epoch": EPOCH,
                        "slotIndex": 500,
                        "slotsInEpoch": 432000,
                        "transactionCount": 1
                    }),
                    "getProgramAccounts" => {
                        let prog = req["params"][0].as_str().unwrap_or_default();
                        if prog == solana_sdk_ids::feature::id().to_string() {
                            let mut v = if unknown_srv.load(Ordering::SeqCst) {
                                features_with_unknown.clone()
                            } else {
                                features_clean.clone()
                            };
                            v["context"]["slot"] = json!(cur_slot);
                            v
                        } else {
                            json!([])
                        }
                    }
                    "getAccountInfo" => {
                        let pk: Pubkey = req["params"][0].as_str().unwrap().parse().unwrap();
                        let val = if pk == pda {
                            ui_account_json(cur_pda)
                        } else if pk == program_id {
                            ui_account_json(&prog_acc)
                        } else {
                            Value::Null
                        };
                        json!({ "context": { "slot": cur_slot }, "value": val })
                    }
                    "getMultipleAccounts" => {
                        let keys = req["params"][0].as_array().unwrap();
                        let data_slice = req["params"]
                            .get(1)
                            .and_then(|cfg| cfg.get("dataSlice"))
                            .and_then(|ds| {
                                Some((
                                    ds["offset"].as_u64()? as usize,
                                    ds["length"].as_u64()? as usize,
                                ))
                            });
                        let values: Vec<Value> = keys
                            .iter()
                            .map(|k| {
                                let pk: Pubkey = k.as_str().unwrap().parse().unwrap();
                                let mut acc = if pk == program_id {
                                    prog_acc.clone()
                                } else if pk == pda {
                                    cur_pda.clone()
                                } else if pk == sysvar::clock::id() {
                                    make_clock_account(cur_slot)
                                } else {
                                    return Value::Null;
                                };
                                if let Some((off, len)) = data_slice {
                                    let end = (off + len).min(acc.data.len());
                                    acc.data = acc.data[off.min(acc.data.len())..end].to_vec();
                                }
                                ui_account_json(&acc)
                            })
                            .collect();
                        json!({ "context": { "slot": cur_slot }, "value": values })
                    }
                    other => panic!("unexpected RPC method {other}"),
                };
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            }
        }),
    );

    let rpc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rpc_addr = rpc_listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(rpc_listener, mock_rpc).await.unwrap() });

    // Local webhook receiver verifying HMAC signatures for program.authority_changed and program.upgraded.
    let hooks: Arc<Mutex<Vec<(String, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let hooks_srv = hooks.clone();
    let hook_app = Router::new().route(
        "/hook",
        post(move |headers: HeaderMap, body: String| {
            let hooks_srv = hooks_srv.clone();
            async move {
                let ev = headers
                    .get("x-velon-event")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                let sig = headers
                    .get("x-velon-signature")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                hooks_srv.lock().unwrap().push((ev, sig, body));
                StatusCode::OK
            }
        }),
    );
    let hook_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hook_addr = hook_listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(hook_listener, hook_app).await.unwrap() });

    let journal = Journal::open("sqlite::memory:").await.unwrap();
    let api_key = create_api_key(&journal, "percolator-auditor", "enterprise", 600)
        .await
        .unwrap();
    let auth_header = format!("Bearer {}", api_key.api_key);

    let rpc_client = Arc::new(RpcClient::new_with_commitment(
        format!("http://{rpc_addr}"),
        CommitmentConfig::finalized(),
    ));
    let feature_cache = FeatureCache::new();
    let base_state = V1State::new(
        journal.clone(),
        rpc_client.clone(),
        feature_cache.clone(),
        Catalog::new(Vec::new()).unwrap(),
    );
    let catalog_manager = CatalogManager::new(
        rpc_client.clone(),
        journal.clone(),
        feature_cache,
        base_state.catalog.clone(),
    );
    let state = base_state.with_catalog_manager(catalog_manager.clone());
    let app = router_with_auth(state.clone(), AuthState::new(journal.clone()));

    // 1. Open GET /v1/programs/:program_id/identity on an uncatalogued lean-svm sBPF v3 program.
    // Measure Cold vs Warm latency!
    let t_cold = Instant::now();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/programs/{program_id}/identity"))
                .header("Authorization", &auth_header)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let cold_body: ProgramIdentityResponse = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;

    let t_warm = Instant::now();
    let warm_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/programs/{program_id}/identity"))
                .header("Authorization", &auth_header)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(warm_resp.status(), StatusCode::OK);
    let _warm_body: ProgramIdentityResponse = serde_json::from_slice(
        &axum::body::to_bytes(warm_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let warm_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
    println!("METRIC_PROGRAM_IDENTITY_LATENCY cold_ms={cold_ms:.2} warm_ms={warm_ms:.2}");

    assert_eq!(cold_body.identity.sbpf_version, 3);
    assert_eq!(
        cold_body.unpadded_elf_hash,
        cataloger::executable::unpadded_elf_hash(&elf_v1_unpadded)
    );
    assert_eq!(cold_body.upgrade_authority.as_deref(), Some(auth_a.to_string().as_str()));
    assert!(!cold_body.immutable);
    assert!(!cold_body.catalogued);
    assert!(cold_body.runtime_warnings.is_empty());
    assert_eq!(cold_body.attestation.status, "uncatalogued");
    assert!(cold_body.attestation.matched_registry_id.is_none());

    // 2. Register certified lean-svm provenance via POST /v1/programs/attestations!
    let reg_payload = json!({
        "program_id": program_id.to_string(),
        "label": "percolator-lean",
        "verifier_kind": "lean-svm",
        "expected_unpadded_elf_hash": cold_body.unpadded_elf_hash,
        "expected_loaded_text_hash": cold_body.identity.loaded_text_hash,
        "expected_loaded_ro_hash": cold_body.identity.loaded_ro_hash,
        "expected_sbpf_version": 3,
        "source_repo": "https://github.com/aeyakovenko/percolator-lean",
        "source_commit": "deadbeef1234567890",
        "toolchain": "lean-svm@11988d8; Lean 4.24.0",
        "proof_theorem": "Percolator.Safety.solvency_preserved",
        "proof_axioms": ["propext", "Classical.choice", "Quot.sound"],
        "equiv_commit": "asymmetric-research/lean-svm@abcdef",
        "artifact_url": "https://github.com/aeyakovenko/percolator-lean/releases/v1/percolator.so"
    });
    let reg_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/programs/attestations")
                .header("Authorization", &auth_header)
                .header("Content-Type", "application/json")
                .body(Body::from(serde_json::to_vec(&reg_payload).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reg_resp.status(), StatusCode::CREATED);
    let registered: RegisteredAttestationView = serde_json::from_slice(
        &axum::body::to_bytes(reg_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(registered.registered_by_tenant, "percolator-auditor");
    assert!(catalog_manager.watched_programs().contains(&program_id));

    // Re-query GET /v1/programs/:program_id/identity -> now "certified"!
    let cert_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/programs/{program_id}/identity"))
                .header("Authorization", &auth_header)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cert_resp.status(), StatusCode::OK);
    let cert_body: ProgramIdentityResponse = serde_json::from_slice(
        &axum::body::to_bytes(cert_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cert_body.attestation.status, "certified");
    assert_eq!(
        cert_body.attestation.matched_registry_id.as_deref(),
        Some(registered.id.as_str())
    );
    let prov = cert_body.attestation.proof_provenance.unwrap();
    assert_eq!(
        prov.proof_theorem.as_deref(),
        Some("Percolator.Safety.solvency_preserved")
    );
    assert_eq!(prov.proof_axioms.len(), 3);

    // Create an active monitor to receive signed HMAC webhooks for program drift events.
    let wh_secret = "whsec_door1_oracle";
    let mon_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/monitors")
                .header("Authorization", &auth_header)
                .header("Content-Type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "address": Pubkey::new_unique().to_string(),
                        "protocols": ["spl-token"],
                        "webhook_url": format!("http://{hook_addr}/hook"),
                        "webhook_secret": wh_secret,
                        "poll_interval_s": 60
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mon_resp.status(), StatusCode::CREATED);
    let monitor: MonitorView = serde_json::from_slice(
        &axum::body::to_bytes(mon_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();

    // 3. Baseline poll -> rotate upgrade authority (auth_a -> auth_b) -> program.authority_changed!
    let http = reqwest::Client::new();
    assert!(catalog_manager.poll_once().await.unwrap().is_empty());

    stage.store(1, Ordering::SeqCst);
    let auth_events = catalog_manager.poll_once().await.unwrap();
    assert_eq!(auth_events.len(), 1);
    assert_eq!(auth_events[0].kind, "program.authority_changed");
    assert_eq!(
        auth_events[0].previous_upgrade_authority.as_deref(),
        Some(auth_a.to_string().as_str())
    );
    assert_eq!(
        auth_events[0].current_upgrade_authority.as_deref(),
        Some(auth_b.to_string().as_str())
    );
    let delivered_auth = emit_program_upgrade_alerts(&state, &http, &auth_events[0])
        .await
        .unwrap();
    assert_eq!(delivered_auth.len(), 1);
    assert!(delivered_auth[0].delivered_at.is_some());

    // 4. Swap deployed binary (v1 -> v2) AND revoke upgrade authority (immutable = true)!
    stage.store(2, Ordering::SeqCst);
    let swap_events = catalog_manager.poll_once().await.unwrap();
    assert_eq!(swap_events.len(), 2);
    assert!(swap_events.iter().any(|e| e.kind == "program.upgraded"));
    assert!(
        swap_events
            .iter()
            .any(|e| e.kind == "program.authority_changed")
    );
    for ev in &swap_events {
        let alerts = emit_program_upgrade_alerts(&state, &http, ev).await.unwrap();
        assert_eq!(alerts.len(), 1);
        assert!(alerts[0].delivered_at.is_some());
    }

    // Verify all 3 HMAC-SHA256 webhooks delivered cleanly and persisted in monitor_alerts.
    {
        let received = hooks.lock().unwrap();
        assert_eq!(received.len(), 3);
        for (_, sig, body) in received.iter() {
            assert_eq!(sig, &sign_webhook_payload(wh_secret, body.as_bytes()));
        }
        assert!(received.iter().any(|(ev, _, _)| ev == "program.upgraded"));
        assert_eq!(
            received
                .iter()
                .filter(|(ev, _, _)| ev == "program.authority_changed")
                .count(),
            2
        );
    }
    let alerts_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/monitors/{}/alerts", monitor.id))
                .header("Authorization", &auth_header)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let persisted_alerts: Vec<MonitorAlertView> = serde_json::from_slice(
        &axum::body::to_bytes(alerts_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(persisted_alerts.len(), 3);

    // 5. GET /v1/programs/:program_id/identity now detects "mismatch" and immutable = true!
    let mismatch_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/programs/{program_id}/identity"))
                .header("Authorization", &auth_header)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mismatch_resp.status(), StatusCode::OK);
    let mismatch_body: ProgramIdentityResponse = serde_json::from_slice(
        &axum::body::to_bytes(mismatch_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(mismatch_body.attestation.status, "mismatch");
    assert!(mismatch_body.attestation.matched_registry_id.is_none());
    assert!(mismatch_body.immutable);
    assert!(mismatch_body.upgrade_authority.is_none());
    assert_eq!(
        mismatch_body.unpadded_elf_hash,
        cataloger::executable::unpadded_elf_hash(&elf_v2_unpadded)
    );

    // 6. Verify rpc::capture directly exposes upgrade_authority, immutable, unpadded_elf_hash,
    // and graceful runtime_warnings when an unknown active Solana feature appears!
    inject_unknown_feature.store(true, Ordering::SeqCst);
    let captured = rpc::capture(&rpc_client, program_id).await.unwrap();
    assert!(captured.immutable);
    assert!(captured.upgrade_authority.is_none());
    assert_eq!(
        captured.unpadded_elf_hash,
        cataloger::executable::unpadded_elf_hash(&elf_v2_unpadded)
    );
    assert!(
        !captured.runtime_warnings.is_empty(),
        "expected graceful runtime warning for unknown active feature"
    );
}

#[tokio::test]
async fn ottersec_verifiable_build_lookup_cache_mismatch_and_degradation() {
    let program_verified = Pubkey::new_unique();
    let pda_verified = get_program_data_address(&program_verified);
    let program_unverified = Pubkey::new_unique();
    let pda_unverified = get_program_data_address(&program_unverified);
    let authority = Pubkey::new_unique();

    let mut text_v1 = Vec::new();
    text_v1.extend_from_slice(&[0xb7, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    text_v1.extend_from_slice(&[0x95, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    let elf_v1 = build_lean_svm_v3_elf(b"ottersec-v1", &text_v1);
    let mut elf_v1_padded = elf_v1.clone();
    elf_v1_padded.extend_from_slice(&vec![0u8; 512]);
    let hash_v1_hex = cataloger::executable::unpadded_elf_hash(&elf_v1)
        .strip_prefix("sha256:")
        .unwrap()
        .to_owned();

    let mut text_v2 = Vec::new();
    text_v2.extend_from_slice(&[0xb7, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00]);
    text_v2.extend_from_slice(&[0x95, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
    let elf_v2 = build_lean_svm_v3_elf(b"ottersec-v2", &text_v2);

    let stage = Arc::new(AtomicUsize::new(0));
    let stage_rpc = stage.clone();
    let elf_v1_rpc = elf_v1_padded.clone();
    let elf_v2_rpc = elf_v2.clone();
    let features_fixture: Value =
        serde_json::from_str(include_str!("fixtures/mainnet-features-response.json")).unwrap();
    let feature_entries = features_fixture["result"]["value"].as_array().unwrap().clone();

    let rpc_router = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            let stage = stage_rpc.clone();
            let elf_v1 = elf_v1_rpc.clone();
            let elf_v2 = elf_v2_rpc.clone();
            let feature_entries = feature_entries.clone();
            async move {
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or("");
                let s = stage.load(Ordering::SeqCst);
                let cur_slot = SLOT + (s as u64) * 5;
                let result = match method {
                    "getGenesisHash" => json!(MAINNET_CLUSTER),
                    "getEpochInfo" => json!({
                        "absoluteSlot": cur_slot,
                        "blockHeight": cur_slot,
                        "epoch": EPOCH,
                        "slotIndex": 100,
                        "slotsInEpoch": 432000,
                        "transactionCount": 1
                    }),
                    "getProgramAccounts" => json!({
                        "context": { "slot": cur_slot },
                        "value": feature_entries
                    }),
                    "getMultipleAccounts" => {
                        let keys: Vec<String> = req["params"][0]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|k| k.as_str().unwrap().to_owned())
                            .collect();
                        let values: Vec<Value> = keys
                            .iter()
                            .map(|k| {
                                if k == &sysvar::clock::id().to_string() {
                                    let clock = Clock {
                                        slot: cur_slot,
                                        epoch_start_timestamp: TIMESTAMP - 1000,
                                        epoch: EPOCH,
                                        leader_schedule_epoch: EPOCH + 1,
                                        unix_timestamp: TIMESTAMP + (s as i64) * 5,
                                    };
                                    ui_account_json(&Account {
                                        lamports: 1,
                                        data: bincode::serialize(&clock).unwrap(),
                                        owner: sysvar::id(),
                                        executable: false,
                                        rent_epoch: u64::MAX,
                                    })
                                } else if k == &program_verified.to_string() {
                                    ui_account_json(&Account {
                                        lamports: 1_141_440,
                                        data: bincode::serialize(
                                            &UpgradeableLoaderState::Program {
                                                programdata_address: pda_verified,
                                            },
                                        )
                                        .unwrap(),
                                        owner: bpf_loader_upgradeable::id(),
                                        executable: true,
                                        rent_epoch: u64::MAX,
                                    })
                                } else if k == &pda_verified.to_string() {
                                    let elf = if s == 0 { &elf_v1 } else { &elf_v2 };
                                    let mut data = bincode::serialize(
                                        &UpgradeableLoaderState::ProgramData {
                                            slot: SLOT - 10 + (s as u64) * 5,
                                            upgrade_authority_address: Some(authority),
                                        },
                                    )
                                    .unwrap();
                                    data.resize(
                                        UpgradeableLoaderState::size_of_programdata_metadata(),
                                        0,
                                    );
                                    data.extend_from_slice(elf);
                                    ui_account_json(&Account {
                                        lamports: 10_000_000,
                                        data,
                                        owner: bpf_loader_upgradeable::id(),
                                        executable: false,
                                        rent_epoch: u64::MAX,
                                    })
                                } else if k == &program_unverified.to_string() {
                                    ui_account_json(&Account {
                                        lamports: 1_141_440,
                                        data: bincode::serialize(
                                            &UpgradeableLoaderState::Program {
                                                programdata_address: pda_unverified,
                                            },
                                        )
                                        .unwrap(),
                                        owner: bpf_loader_upgradeable::id(),
                                        executable: true,
                                        rent_epoch: u64::MAX,
                                    })
                                } else if k == &pda_unverified.to_string() {
                                    let mut data = bincode::serialize(
                                        &UpgradeableLoaderState::ProgramData {
                                            slot: SLOT - 20,
                                            upgrade_authority_address: None,
                                        },
                                    )
                                    .unwrap();
                                    data.resize(
                                        UpgradeableLoaderState::size_of_programdata_metadata(),
                                        0,
                                    );
                                    data.extend_from_slice(&elf_v1);
                                    ui_account_json(&Account {
                                        lamports: 10_000_000,
                                        data,
                                        owner: bpf_loader_upgradeable::id(),
                                        executable: false,
                                        rent_epoch: u64::MAX,
                                    })
                                } else {
                                    Value::Null
                                }
                            })
                            .collect();
                        json!({ "context": { "slot": cur_slot }, "value": values })
                    }
                    other => panic!("unexpected rpc method: {other}"),
                };
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            }
        }),
    );

    let rpc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rpc_addr = rpc_listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(rpc_listener, rpc_router).await.unwrap() });

    let osec_calls = Arc::new(AtomicUsize::new(0));
    let osec_calls_h = osec_calls.clone();
    let hash_v1_h = hash_v1_hex.clone();
    let verified_id_str = program_verified.to_string();
    let unverified_id_str = program_unverified.to_string();
    let osec_router = Router::new().route(
        "/status/:program_id",
        get(move |axum::extract::Path(pid): axum::extract::Path<String>| {
            let calls = osec_calls_h.clone();
            let hash_v1 = hash_v1_h.clone();
            let verified_id = verified_id_str.clone();
            let unverified_id = unverified_id_str.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                if pid == verified_id {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "is_verified": true,
                            "message": "On chain program verified",
                            "on_chain_hash": hash_v1,
                            "executable_hash": hash_v1,
                            "last_verified_at": "2026-12-10T18:00:00Z",
                            "repo_url": "https://github.com/Squads-Protocol/v4",
                            "commit": "3742e5521a3e833f24a4c6bc024dd1aa5385d010",
                            "lib_name": "squads_multisig_program",
                            "is_frozen": false,
                            "is_closed": false
                        })),
                    )
                } else if pid == unverified_id {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "is_verified": false,
                            "message": "On chain program not verified"
                        })),
                    )
                } else {
                    (StatusCode::NOT_FOUND, Json(json!({ "error": "not found" })))
                }
            }
        }),
    );

    let osec_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let osec_addr = osec_listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(osec_listener, osec_router).await.unwrap() });

    let journal = Journal::open("sqlite::memory:").await.unwrap();
    let created = create_api_key(&journal, "osec-tenant", "pro", 120)
        .await
        .unwrap();
    let auth_header = format!("Bearer {}", created.api_key);
    let rpc_client = Arc::new(RpcClient::new_with_commitment(
        format!("http://{rpc_addr}"),
        CommitmentConfig::finalized(),
    ));
    let ottersec = OtterSecClient::new(OtterSecConfig {
        base_url: Some(format!("http://{osec_addr}")),
        cache_ttl_s: 300,
        timeout_s: 5,
        mainnet_only: true,
    });
    let state = V1State::new(
        journal.clone(),
        rpc_client.clone(),
        FeatureCache::new(),
        Catalog::new(Vec::new()).unwrap(),
    )
    .with_ottersec(ottersec);
    let app = router_with_auth(state, AuthState::new(journal.clone()));

    // 1. Live OtterSec verified build lookup matches live unpadded ELF hash.
    let resp1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/programs/{program_verified}/identity"))
                .header("Authorization", &auth_header)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    let body1: ProgramIdentityResponse = serde_json::from_slice(
        &axum::body::to_bytes(resp1.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body1.attestation.status, "verified");
    assert_eq!(
        body1.attestation.matched_registry_id.as_deref(),
        Some(format!("ottersec:{program_verified}").as_str())
    );
    let prov = body1.attestation.proof_provenance.as_ref().unwrap();
    assert_eq!(prov.verifier_kind, "ottersec-verify");
    assert_eq!(prov.label, "squads_multisig_program");
    assert_eq!(prov.source_repo, "https://github.com/Squads-Protocol/v4");
    assert_eq!(prov.source_commit, "3742e5521a3e833f24a4c6bc024dd1aa5385d010");
    let osec1 = body1.ottersec.as_ref().unwrap();
    assert!(osec1.is_verified);
    assert!(osec1.matches_observed_elf);
    assert_eq!(osec_calls.load(Ordering::SeqCst), 1);

    // 2. Second request serves OtterSec status from TTL cache with zero extra upstream calls.
    let resp2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/programs/{program_verified}/identity"))
                .header("Authorization", &auth_header)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    assert_eq!(osec_calls.load(Ordering::SeqCst), 1);

    // 3. On-chain binary swaps to elf_v2 while OtterSec cache still holds elf_v1 hash:
    // Velon detects the drift immediately and reports attestation.status = "mismatch".
    stage.store(1, Ordering::SeqCst);
    let resp3 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/programs/{program_verified}/identity"))
                .header("Authorization", &auth_header)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp3.status(), StatusCode::OK);
    let body3: ProgramIdentityResponse = serde_json::from_slice(
        &axum::body::to_bytes(resp3.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body3.attestation.status, "mismatch");
    assert!(body3.attestation.matched_registry_id.is_none());
    assert!(!body3.ottersec.as_ref().unwrap().matches_observed_elf);
    assert_eq!(osec_calls.load(Ordering::SeqCst), 1);

    // 4. Unverified OtterSec response stays "uncatalogued" and attaches ottersec metadata.
    let resp4 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/programs/{program_unverified}/identity"))
                .header("Authorization", &auth_header)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp4.status(), StatusCode::OK);
    let body4: ProgramIdentityResponse = serde_json::from_slice(
        &axum::body::to_bytes(resp4.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body4.attestation.status, "uncatalogued");
    assert!(!body4.ottersec.as_ref().unwrap().is_verified);

    // 5. Unreachable OtterSec upstream degrades cleanly to "uncatalogued" without failing identity reads.
    let dead_state = V1State::new(
        journal.clone(),
        rpc_client,
        FeatureCache::new(),
        Catalog::new(Vec::new()).unwrap(),
    )
    .with_ottersec(OtterSecClient::new(OtterSecConfig {
        base_url: Some("http://127.0.0.1:1".into()),
        cache_ttl_s: 60,
        timeout_s: 1,
        mainnet_only: false,
    }));
    let dead_app = router_with_auth(dead_state, AuthState::new(journal));
    let resp5 = dead_app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/programs/{program_unverified}/identity"))
                .header("Authorization", &auth_header)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp5.status(), StatusCode::OK);
    let body5: ProgramIdentityResponse = serde_json::from_slice(
        &axum::body::to_bytes(resp5.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body5.attestation.status, "uncatalogued");
    assert!(body5.ottersec.is_none());
}
