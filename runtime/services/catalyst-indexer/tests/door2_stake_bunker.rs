use arm::{Observability, Principal};
use axum::{
    Json, Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use cataloger::{AdapterRef, Catalog, ProgramVersion, Provenance, SchemaSource};
use catalyst_indexer::{
    Journal, SDK_REVISION,
    auth::{AuthState, create_api_key},
    features::FeatureCache,
    rpc::WalletInspection,
    v1::{
        MonitorAlertView, MonitorView, V1State, poll_all_monitors_once, router_with_auth,
        sign_webhook_payload,
    },
};
use catalyst_sdk::{squads, stake};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use solana_account::Account;
use solana_clock::Clock;
use solana_commitment_config::CommitmentConfig;
use solana_loader_v3_interface::{get_program_data_address, state::UpgradeableLoaderState};
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_sdk_ids::{bpf_loader_upgradeable, sysvar};
use std::{
    collections::BTreeSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tower::ServiceExt;

mod support;

const MAINNET_CLUSTER: &str = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";
const BASE_SLOT: u64 = 454_547_887;
const BASE_EPOCH: u64 = 1_052;
const BASE_TS: i64 = 1_800_000_000;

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

fn minimal_sbpf_v3_elf() -> Vec<u8> {
    let mut elf = vec![0_u8; 144];
    elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    for (offset, value) in [
        (16, 3_u16),
        (18, 247),
        (52, 64),
        (54, 56),
        (56, 1),
        (58, 64),
        (60, 1),
    ] {
        elf[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }
    elf[20..24].copy_from_slice(&1_u32.to_le_bytes());
    elf[24..32].copy_from_slice(&(1_u64 << 32).to_le_bytes());
    elf[32..40].copy_from_slice(&64_u64.to_le_bytes());
    elf[48..52].copy_from_slice(&3_u32.to_le_bytes());
    elf[64..68].copy_from_slice(&1_u32.to_le_bytes());
    elf[68..72].copy_from_slice(&1_u32.to_le_bytes());
    for (field, value) in [
        (8, 120_u64),
        (16, 1 << 32),
        (24, 1 << 32),
        (32, 24),
        (40, 24),
    ] {
        elf[64 + field..64 + field + 8].copy_from_slice(&value.to_le_bytes());
    }
    elf[120..144].copy_from_slice(&[
        0xb7, 0, 0, 0, 0, 0, 0, 0, 0xb7, 0, 0, 0, 0, 0, 0, 0, 0x95, 0, 0, 0, 0, 0, 0, 0,
    ]);
    elf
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

fn make_programdata_account(slot: u64, elf: &[u8]) -> Account {
    let mut data = bincode::serialize(&UpgradeableLoaderState::ProgramData {
        slot,
        upgrade_authority_address: None,
    })
    .unwrap();
    let offset = UpgradeableLoaderState::size_of_programdata_metadata();
    data.resize(offset, 0);
    data.extend_from_slice(elf);
    Account {
        lamports: 10_000_000,
        data,
        owner: bpf_loader_upgradeable::id(),
        executable: false,
        rent_epoch: u64::MAX,
    }
}

fn pack_stake_v2(
    staker: Pubkey,
    withdrawer: Pubkey,
    lockup_ts: i64,
    lockup_epoch: u64,
    custodian: Pubkey,
    delegated_stake: u64,
) -> Account {
    let mut data = vec![0u8; stake::STAKE_ACCOUNT_SIZE];
    data[0..4].copy_from_slice(&2_u32.to_le_bytes()); // StakeStateV2::Stake
    data[4..12].copy_from_slice(&2_282_880_u64.to_le_bytes());
    data[12..44].copy_from_slice(staker.as_ref());
    data[44..76].copy_from_slice(withdrawer.as_ref());
    data[76..84].copy_from_slice(&lockup_ts.to_le_bytes());
    data[84..92].copy_from_slice(&lockup_epoch.to_le_bytes());
    data[92..124].copy_from_slice(custodian.as_ref());
    data[124..156].copy_from_slice(Pubkey::new_unique().as_ref());
    data[156..164].copy_from_slice(&delegated_stake.to_le_bytes());
    data[164..172].copy_from_slice(&900_u64.to_le_bytes());
    data[172..180].copy_from_slice(&u64::MAX.to_le_bytes());
    data[180..188].copy_from_slice(&0.25_f64.to_le_bytes());
    data[188..196].copy_from_slice(&100_u64.to_le_bytes());
    Account {
        lamports: delegated_stake + 2_282_880,
        data,
        owner: stake::PROGRAM_ID,
        executable: false,
        rent_epoch: u64::MAX,
    }
}

fn make_clock(slot: u64, epoch: u64, ts: i64) -> Account {
    let clk = Clock {
        slot,
        epoch_start_timestamp: ts - 10_000,
        epoch,
        leader_schedule_epoch: epoch + 1,
        unix_timestamp: ts,
    };
    Account {
        lamports: 1,
        data: bincode::serialize(&clk).unwrap(),
        owner: sysvar::id(),
        executable: false,
        rent_epoch: u64::MAX,
    }
}

#[tokio::test]
async fn door2_stake_discovery_bunker_postures_and_expiry_drift_webhooks() {
    let wallet = Pubkey::new_unique();
    let other_staker = Pubkey::new_unique();
    let other_withdrawer = Pubkey::new_unique();
    let rotated_withdrawer = Pubkey::new_unique();
    let pq_custodian = Pubkey::new_unique();
    let eoa_custodian = Pubkey::new_unique();

    let stake_a = Pubkey::new_unique(); // wallet is withdrawer (offset 44); timestamp-locked PQ Bunker
    let stake_b = Pubkey::new_unique(); // wallet is staker (offset 12); epoch-locked WeakCustodian EOA
    let stake_c = Pubkey::new_unique(); // wallet is custodian (offset 92); unlocked

    let unlock_ts_a = BASE_TS + 30 * 86_400; // 30 days out initially

    let stake_a_initial = pack_stake_v2(
        other_staker,
        wallet,
        unlock_ts_a,
        BASE_EPOCH,
        pq_custodian,
        500_000_000_000,
    );
    let stake_a_rotated = pack_stake_v2(
        other_staker,
        rotated_withdrawer,
        unlock_ts_a,
        BASE_EPOCH,
        pq_custodian,
        500_000_000_000,
    );
    let stake_b_acc = pack_stake_v2(
        wallet,
        other_withdrawer,
        0,
        BASE_EPOCH + 10,
        eoa_custodian,
        250_000_000_000,
    );
    let stake_c_acc = pack_stake_v2(
        other_staker,
        other_withdrawer,
        0,
        0,
        wallet,
        100_000_000_000,
    );

    let pq_custodian_acc = Account {
        lamports: 5_000_000,
        data: vec![0xfa, 0x1c, 0x05, 0x12, 1, 2, 3, 4],
        owner: squads::PROGRAM_ID,
        executable: false,
        rent_epoch: u64::MAX,
    };
    let eoa_acc = Account {
        lamports: 1_000_000,
        data: Vec::new(),
        owner: Pubkey::default(),
        executable: false,
        rent_epoch: u64::MAX,
    };

    let stake_pda = get_program_data_address(&stake::PROGRAM_ID);
    let stake_elf = minimal_sbpf_v3_elf();
    let stake_prog_acc = make_program_account(stake_pda);
    let stake_pda_acc = make_programdata_account(355_536_000, &stake_elf);

    let features = support::features(support::MAINNET_FEATURES, BASE_SLOT);
    let mut stake_version = ProgramVersion {
        cluster: MAINNET_CLUSTER.into(),
        program_id: stake::PROGRAM_ID,
        deployment: format!("solana:loader-v3:{stake_pda}:355536000"),
        version: format!("sha256:{:x}", Sha256::digest(&stake_elf)),
        executable: None,
        supported_from_slot: BASE_SLOT - 10,
        supported_until_slot_exclusive: BASE_SLOT + 10_000_000,
        schema: SchemaSource {
            uri: "https://docs.rs/solana-stake-interface/4.3.0".into(),
            revision: "4.3.0".into(),
        },
        adapter: AdapterRef {
            protocol: "stake".into(),
            version: "0.1".into(),
            source: format!("https://github.com/dakewamama/velon/blob/{SDK_REVISION}/sdk/src/stake.rs"),
        },
        provenance: Provenance {
            source: "fixture:door2-stake".into(),
            revision: "test".into(),
            evidence_reference: "fixture:door2-stake".into(),
        },
    };
    support::attest_fixture(&mut stake_version, &stake_elf, BASE_SLOT, &features);
    let catalog = Catalog::new(vec![stake_version]).unwrap();

    // Stages (strictly monotonic slots & timestamps):
    // 0: BASE_TS (30d left -> Intact on stake_a)
    // 1: unlock_ts_a - 3d (3d left -> ExpiringSoon on stake_a -> `stake.bunker_expiring`)
    // 2: unlock_ts_a + 10s (expired -> Expired on stake_a -> `stake.bunker_expired` + `authority.changed`)
    // 3: unlock_ts_a + 60s (withdrawer rotated on stake_a -> `authority.changed`)
    let stage = Arc::new(AtomicUsize::new(0));
    let seen_stake_offsets: Arc<Mutex<BTreeSet<u64>>> = Arc::new(Mutex::new(BTreeSet::new()));
    let features_val = support::feature_response(support::MAINNET_FEATURES);

    let stage_srv = stage.clone();
    let offsets_srv = seen_stake_offsets.clone();
    let mock_rpc = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            let stage_srv = stage_srv.clone();
            let offsets_srv = offsets_srv.clone();
            let stake_a_initial = stake_a_initial.clone();
            let stake_a_rotated = stake_a_rotated.clone();
            let stake_b_acc = stake_b_acc.clone();
            let stake_c_acc = stake_c_acc.clone();
            let pq_custodian_acc = pq_custodian_acc.clone();
            let eoa_acc = eoa_acc.clone();
            let stake_prog_acc = stake_prog_acc.clone();
            let stake_pda_acc = stake_pda_acc.clone();
            let features_val = features_val.clone();
            async move {
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or_default();
                let st = stage_srv.load(Ordering::SeqCst);
                let (cur_slot, cur_ts) = match st {
                    0 => (BASE_SLOT, BASE_TS),
                    1 => (BASE_SLOT + 100, unlock_ts_a - 3 * 86_400),
                    2 => (BASE_SLOT + 200, unlock_ts_a + 10),
                    _ => (BASE_SLOT + 300, unlock_ts_a + 60),
                };
                let cur_stake_a = if st >= 3 {
                    &stake_a_rotated
                } else {
                    &stake_a_initial
                };
                let result = match method {
                    "getGenesisHash" => json!(MAINNET_CLUSTER),
                    "getSlot" => json!(cur_slot),
                    "getEpochInfo" => json!({
                        "absoluteSlot": cur_slot,
                        "blockHeight": cur_slot,
                        "epoch": BASE_EPOCH,
                        "slotIndex": 100,
                        "slotsInEpoch": 432000,
                        "transactionCount": 1
                    }),
                    "getProgramAccounts" => {
                        let prog = req["params"][0].as_str().unwrap_or_default();
                        if prog == solana_sdk_ids::feature::id().to_string() {
                            let mut v = features_val.clone();
                            v["context"]["slot"] = json!(cur_slot);
                            v
                        } else if prog == stake::PROGRAM_ID.to_string() {
                            let filters = req["params"][1]["filters"].as_array().unwrap();
                            assert!(
                                filters
                                    .iter()
                                    .any(|f| f.get("dataSize").and_then(|v| v.as_u64()) == Some(200)),
                                "stake discovery must filter dataSize: 200"
                            );
                            let memcmp = filters
                                .iter()
                                .find_map(|f| f.get("memcmp"))
                                .expect("memcmp filter");
                            let offset = memcmp["offset"].as_u64().unwrap();
                            let bytes = memcmp["bytes"].as_str().unwrap();
                            offsets_srv.lock().unwrap().insert(offset);
                            let mut matches = Vec::new();
                            for (pk, acc) in [
                                (stake_a, cur_stake_a),
                                (stake_b, &stake_b_acc),
                                (stake_c, &stake_c_acc),
                            ] {
                                // At stage 3 we still report stake_a on offset 44 for monitoring continuity
                                // (or discover it via withdrawer=wallet / staker=wallet / custodian=wallet).
                                let slice_key = Pubkey::new_from_array(
                                    acc.data[offset as usize..offset as usize + 32]
                                        .try_into()
                                        .unwrap(),
                                );
                                if slice_key.to_string() == bytes
                                    || (st >= 3 && pk == stake_a && offset == 44)
                                {
                                    matches.push(json!({
                                        "pubkey": pk.to_string(),
                                        "account": ui_account_json(acc)
                                    }));
                                }
                            }
                            json!(matches)
                        } else {
                            json!([])
                        }
                    }
                    "getMultipleAccounts" => {
                        let keys = req["params"][0].as_array().unwrap();
                        let values: Vec<Value> = keys
                            .iter()
                            .map(|k| {
                                let pk: Pubkey = k.as_str().unwrap().parse().unwrap();
                                if pk == sysvar::clock::id() {
                                    ui_account_json(&make_clock(cur_slot, BASE_EPOCH, cur_ts))
                                } else if pk == stake_a {
                                    ui_account_json(cur_stake_a)
                                } else if pk == stake_b {
                                    ui_account_json(&stake_b_acc)
                                } else if pk == stake_c {
                                    ui_account_json(&stake_c_acc)
                                } else if pk == stake::PROGRAM_ID {
                                    ui_account_json(&stake_prog_acc)
                                } else if pk == stake_pda {
                                    ui_account_json(&stake_pda_acc)
                                } else if pk == pq_custodian {
                                    ui_account_json(&pq_custodian_acc)
                                } else if pk == eoa_custodian
                                    || pk == wallet
                                    || pk == other_withdrawer
                                    || pk == rotated_withdrawer
                                {
                                    ui_account_json(&eoa_acc)
                                } else {
                                    Value::Null
                                }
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
    let api_key = create_api_key(&journal, "bunker-treasury", "enterprise", 600)
        .await
        .unwrap();
    let auth_header = format!("Bearer {}", api_key.api_key);
    let rpc_client = Arc::new(RpcClient::new_with_commitment(
        format!("http://{rpc_addr}"),
        CommitmentConfig::finalized(),
    ));
    let state = V1State::new(
        journal.clone(),
        rpc_client,
        FeatureCache::new(),
        catalog,
    );
    let app = router_with_auth(state.clone(), AuthState::new(journal.clone()));

    // 1. Inspect wallet with protocols: ["stake"] across offsets 12, 44, 92.
    let inspect_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/wallets/{wallet}/inspect"))
                .header("Authorization", &auth_header)
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"protocols":["stake"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(inspect_resp.status(), StatusCode::OK);
    let inspection: WalletInspection = serde_json::from_slice(
        &axum::body::to_bytes(inspect_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();

    // Confirm discovery queried all three StakeStateV2 authority offsets: 12, 44, 92.
    assert_eq!(
        *seen_stake_offsets.lock().unwrap(),
        BTreeSet::from([12_u64, 44, 92])
    );
    assert_eq!(inspection.coverage.targets_discovered, 3);
    assert_eq!(inspection.coverage.targets_verified, 3);
    assert!(inspection.unverified.is_empty());
    assert!(inspection.authorizations.iter().all(|a| !a.revocable));

    // Verify ARM compilation details across stake_a (Exact timestamp-locked) and stake_b (Partial epoch-locked).
    let withdraw_a = inspection
        .authorizations
        .iter()
        .find(|a| a.authorization.id.contains(&stake_a.to_string()) && a.authorization.id.ends_with(":withdraw:spend"))
        .unwrap();
    assert_eq!(withdraw_a.authorization.observability, Observability::Exact);
    assert_eq!(
        withdraw_a.authorization.principal,
        Principal::AllOf(vec![
            Principal::Identity(wallet.to_string()),
            Principal::Identity(pq_custodian.to_string()),
        ])
    );
    assert!(withdraw_a.plain_summary.contains("withdraw staked SOL"));

    let withdraw_b = inspection
        .authorizations
        .iter()
        .find(|a| a.authorization.id.contains(&stake_b.to_string()) && a.authorization.id.ends_with(":withdraw:spend"))
        .unwrap();
    assert_eq!(withdraw_b.authorization.observability, Observability::Partial);

    // Verify all 3 BunkerPosture classifications returned directly on WalletInspection.
    assert_eq!(inspection.stake_postures.len(), 3);
    let posture_of = |addr: Pubkey| {
        inspection
            .stake_postures
            .iter()
            .find(|p| p.stake_account == addr.to_string())
            .unwrap()
    };
    assert_eq!(posture_of(stake_a).posture, "intact");
    assert!(!posture_of(stake_a).custodian_is_eoa);
    assert_eq!(posture_of(stake_b).posture, "weak_custodian");
    assert!(posture_of(stake_b).custodian_is_eoa);
    assert_eq!(posture_of(stake_c).posture, "unlocked");

    // Verify revoke prepare strictly fails closed on read-only Stake accounts (422).
    let revoke_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/actions/revoke/prepare")
                .header("Authorization", &auth_header)
                .header("Content-Type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "state_version": inspection.state_version.unwrap(),
                        "source": stake_a.to_string(),
                        "kind": "revoke"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(revoke_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // 2. Register monitor on `wallet` for `["stake"]` and drive Bunker expiry + authority drift alerts!
    let wh_secret = "whsec_bunker_mode";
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
                        "address": wallet.to_string(),
                        "protocols": ["stake"],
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

    let http = reqwest::Client::new();

    // Baseline poll (Stage 0: Intact): records baseline, emits 0 alerts.
    let base_alerts = poll_all_monitors_once(&state, &http).await.unwrap();
    assert!(base_alerts.is_empty());

    // Stage 1 (3 days before lockup expiry): Intact -> ExpiringSoon => emits `stake.bunker_expiring`!
    stage.store(1, Ordering::SeqCst);
    let exp_soon_alerts = poll_all_monitors_once(&state, &http).await.unwrap();
    assert!(
        exp_soon_alerts
            .iter()
            .any(|a| a.kind == "stake.bunker_expiring" && a.delivered_at.is_some()),
        "expected stake.bunker_expiring alert, got: {:?}",
        exp_soon_alerts
    );

    // Stage 2 (lockup expired): ExpiringSoon -> Expired => emits `stake.bunker_expired` AND `authority.changed`!
    stage.store(2, Ordering::SeqCst);
    let expired_alerts = poll_all_monitors_once(&state, &http).await.unwrap();
    assert!(
        expired_alerts
            .iter()
            .any(|a| a.kind == "stake.bunker_expired" && a.delivered_at.is_some()),
        "expected stake.bunker_expired alert, got: {:?}",
        expired_alerts
    );
    assert!(
        expired_alerts
            .iter()
            .any(|a| a.kind == "authority.changed" && a.delivered_at.is_some()),
        "expected authority.changed when locked withdrawer transitioned to solo withdrawer"
    );

    // Stage 3 (withdrawer rotated): emits `authority.changed`!
    stage.store(3, Ordering::SeqCst);
    let rotated_alerts = poll_all_monitors_once(&state, &http).await.unwrap();
    assert!(
        rotated_alerts
            .iter()
            .any(|a| a.kind == "authority.changed" && a.delivered_at.is_some()),
        "expected authority.changed on withdrawer rotation"
    );

    // Verify EVERY received webhook carried a valid HMAC-SHA256 `X-Velon-Signature`!
    {
        let received = hooks.lock().unwrap();
        assert!(received.iter().any(|(ev, _, _)| ev == "stake.bunker_expiring"));
        assert!(received.iter().any(|(ev, _, _)| ev == "stake.bunker_expired"));
        assert!(received.iter().any(|(ev, _, _)| ev == "authority.changed"));
        for (_, sig, body) in received.iter() {
            assert_eq!(sig, &sign_webhook_payload(wh_secret, body.as_bytes()));
        }
    }

    // Verify persisted alerts in GET /v1/monitors/:id/alerts.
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
    let persisted: Vec<MonitorAlertView> = serde_json::from_slice(
        &axum::body::to_bytes(alerts_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(persisted.iter().any(|a| a.kind == "stake.bunker_expiring"));
    assert!(persisted.iter().any(|a| a.kind == "stake.bunker_expired"));
    assert!(persisted.iter().any(|a| a.kind == "authority.changed"));
}
