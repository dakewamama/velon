use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use cataloger::{AdapterRef, Catalog, ProgramVersion, Provenance, SchemaSource};
use catalyst_indexer::{
    Journal, SDK_REVISION,
    auth::CreatedApiKey,
    catalog_manager::CatalogManager,
    features::FeatureCache,
    rpc::WalletInspection,
    v1::{
        CompactRevokeEvidence, DiffResponse, MonitorAlertView, MonitorView, PrepareRevokeResponse,
        V1State, VerifyRevokeResponse, emit_program_upgrade_alerts, sign_webhook_payload,
    },
};
use catalyst_sdk::{Adapter, spl};
use serde_json::{Value, json};
use solana_account::Account;
use solana_account_decoder_client_types::UiAccount;
use solana_clock::Clock;
use solana_commitment_config::CommitmentConfig;
use solana_keypair::Keypair;
use solana_loader_v3_interface::{get_program_data_address, state::UpgradeableLoaderState};
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_sdk_ids::sysvar;
use solana_signer::Signer;
use solana_transaction::Transaction;
use spl_token_interface::state::{Account as TokenAccount, AccountState, Mint};
use std::{
    collections::BTreeMap,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

mod support;

const MAINNET_CLUSTER: &str = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";
const SLOT: u64 = 454_547_887;
const TIMESTAMP: i64 = 1_791_463_325;

fn load_spl_base_accounts() -> BTreeMap<Pubkey, Account> {
    let capture: Value =
        serde_json::from_str(include_str!("fixtures/mainnet-spl-capture.json")).unwrap();
    let response: Value =
        serde_json::from_str(include_str!("fixtures/mainnet-spl-response.json")).unwrap();
    let mut map = BTreeMap::new();
    for (k, v) in capture["keys"]
        .as_array()
        .unwrap()
        .iter()
        .zip(response["result"]["value"].as_array().unwrap())
    {
        if !v.is_null() {
            let key: Pubkey = k.as_str().unwrap().parse().unwrap();
            let acc: UiAccount = serde_json::from_value(v.clone()).unwrap();
            map.insert(key, acc.to_account().unwrap());
        }
    }
    map
}

fn spl_version(base: &BTreeMap<Pubkey, Account>, slot: u64) -> ProgramVersion {
    let program = spl::DelegateAdapter.protocol().program_id;
    let pda = get_program_data_address(&program);
    let data = &base[&pda].data;
    let features = support::features(support::MAINNET_FEATURES, slot);
    let mut version = ProgramVersion {
        cluster: MAINNET_CLUSTER.into(),
        program_id: program,
        deployment: spl::LIVE_DEPLOYMENT.into(),
        version: spl::PROGRAM_VERSION.into(),
        executable: None,
        supported_from_slot: slot.saturating_sub(10),
        supported_until_slot_exclusive: slot + 10_000,
        schema: SchemaSource {
            uri: "https://docs.rs/spl-token-interface/3.0.0".into(),
            revision: "3.0.0".into(),
        },
        adapter: AdapterRef {
            protocol: "spl-token".into(),
            version: "0.1".into(),
            source: format!("https://github.com/dakewamama/velon/blob/{SDK_REVISION}/sdk/src/spl.rs"),
        },
        provenance: Provenance {
            source: "fixture:phase3".into(),
            revision: "test".into(),
            evidence_reference: "fixture:phase3".into(),
        },
    };
    support::attest_fixture(
        &mut version,
        &data[UpgradeableLoaderState::size_of_programdata_metadata()..],
        slot,
        &features,
    );
    version
}

fn pack_token(mint: Pubkey, owner: Pubkey, delegate: Option<Pubkey>, delegated_amount: u64) -> Account {
    let mut data = vec![0u8; TokenAccount::LEN];
    TokenAccount::pack(
        TokenAccount {
            mint,
            owner,
            amount: 100_000_000,
            delegate: delegate.into(),
            state: AccountState::Initialized,
            is_native: None.into(),
            delegated_amount,
            close_authority: None.into(),
        },
        &mut data,
    )
    .unwrap();
    Account {
        lamports: 2_039_280,
        data,
        owner: spl_token_interface::id(),
        executable: false,
        rent_epoch: u64::MAX,
    }
}

fn pack_mint() -> Account {
    let mut data = vec![0u8; Mint::LEN];
    Mint::pack(
        Mint {
            mint_authority: None.into(),
            supply: 1_000_000_000,
            decimals: 6,
            is_initialized: true,
            freeze_authority: None.into(),
        },
        &mut data,
    )
    .unwrap();
    Account {
        lamports: 1_461_600,
        data,
        owner: spl_token_interface::id(),
        executable: false,
        rent_epoch: u64::MAX,
    }
}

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

/// End-to-end test against the real `authorization-api` binary:
/// CLI `api-key create` -> `serve` -> authenticated `/v1/wallets/:address/inspect` (cold vs warm) ->
/// `/v1/diff` -> `/v1/actions/revoke/prepare` -> `/v1/actions/revoke/verify` ->
/// compact `/v1/evidence/revoke/:id` -> monitor creation + live HMAC-SHA256 webhook delivery on
/// BOTH simulated authority drift AND simulated `program.upgraded`!
#[tokio::test]
async fn phase3_full_e2e_against_authorization_api_serve_and_signed_webhooks() {
    let temp_dir = std::env::temp_dir().join(format!("velon-phase3-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let db_path = temp_dir.join("e2e.db");
    let db_url = format!("sqlite://{}", db_path.display());
    let catalog_path = temp_dir.join("catalog.json");

    let owner_kp = Keypair::new();
    let owner = owner_kp.pubkey();
    let mint = Pubkey::new_unique();
    let source = Pubkey::new_unique();
    let delegate = Pubkey::new_unique();

    let mut accounts = load_spl_base_accounts();
    accounts.insert(mint, pack_mint());
    accounts.insert(source, pack_token(mint, owner, Some(delegate), 50_000_000));
    accounts.insert(
        owner,
        Account {
            lamports: 5_000_000,
            ..Account::default()
        },
    );
    accounts.insert(delegate, Account::default());

    let version = spl_version(&accounts, SLOT);
    std::fs::write(&catalog_path, serde_json::to_vec(&vec![version.clone()]).unwrap()).unwrap();

    // 1. Create API key via the real `authorization-api api-key create` CLI binary.
    let bin = env!("CARGO_BIN_EXE_authorization-api");
    let cli_out = Command::new(bin)
        .args([
            "api-key",
            "create",
            "--tenant",
            "treasury-alpha",
            "--tier",
            "enterprise",
            "--rpm",
            "120",
        ])
        .env("DATABASE_URL", &db_url)
        .output()
        .expect("run api-key create");
    assert!(
        cli_out.status.success(),
        "api-key create failed: {}",
        String::from_utf8_lossy(&cli_out.stderr)
    );
    let created_key: CreatedApiKey = serde_json::from_slice(&cli_out.stdout).unwrap();
    assert!(created_key.api_key.starts_with("vl_live_"));

    // Prepare drift state (delegated_amount bumped 50M -> 90M) and exact SPL-revoked state.
    // Real SPL Token clears the COption tag (72..76) and delegated_amount (121..129) while leaving
    // the prior delegate pubkey bytes (76..108) untouched.
    let drifted_source = pack_token(mint, owner, Some(delegate), 90_000_000);
    let mut revoked_source = drifted_source.clone();
    revoked_source.data[72..76].fill(0);
    revoked_source.data[121..129].fill(0);
    let spl_pda = get_program_data_address(&spl_token_interface::id());

    // Prepare simulated upgraded ProgramData (bumped deployment_slot + flipped last byte of ELF).
    let mut upgraded_pda_acc = accounts[&spl_pda].clone();
    let new_header = bincode::serialize(&UpgradeableLoaderState::ProgramData {
        slot: SLOT + 50,
        upgrade_authority_address: None,
    })
    .unwrap();
    upgraded_pda_acc.data[..new_header.len()].copy_from_slice(&new_header);
    *upgraded_pda_acc.data.last_mut().unwrap() ^= 0xff;

    let clock_template = accounts[&sysvar::clock::id()].clone();
    let clock_base: Clock = bincode::deserialize(&clock_template.data).unwrap();
    let clock_epoch = clock_base.epoch;
    let make_clock = Arc::new(move |s: u64| {
        let mut c = clock_base.clone();
        c.slot = s;
        Account {
            data: bincode::serialize(&c).unwrap(),
            ..clock_template.clone()
        }
    });

    // Stage (strictly monotonic slots): 0=initial(50M @ SLOT), 1=drifted(90M @ SLOT+5), 2=revoked(0 @ SLOT+10)
    let stage = Arc::new(AtomicUsize::new(0));
    let program_upgraded = Arc::new(AtomicBool::new(false));
    let signed_tx_store: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let accounts_arc = Arc::new(accounts.clone());
    let drifted_arc = Arc::new(drifted_source);
    let revoked_arc = Arc::new(revoked_source);
    let upgraded_pda_arc = Arc::new(upgraded_pda_acc);
    let features_val = support::feature_response(support::MAINNET_FEATURES);

    let stage_srv = stage.clone();
    let upgraded_srv = program_upgraded.clone();
    let signed_srv = signed_tx_store.clone();
    let accounts_srv = accounts_arc.clone();
    let drifted_srv = drifted_arc.clone();
    let revoked_srv = revoked_arc.clone();
    let upgraded_pda_srv = upgraded_pda_arc.clone();
    let make_clock_srv = make_clock.clone();

    let mock_rpc = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            let stage_srv = stage_srv.clone();
            let upgraded_srv = upgraded_srv.clone();
            let signed_srv = signed_srv.clone();
            let accounts_srv = accounts_srv.clone();
            let drifted_srv = drifted_srv.clone();
            let revoked_srv = revoked_srv.clone();
            let upgraded_pda_srv = upgraded_pda_srv.clone();
            let make_clock_srv = make_clock_srv.clone();
            let features_val = features_val.clone();
            async move {
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or_default();
                let st = stage_srv.load(Ordering::SeqCst);
                let is_upgraded = upgraded_srv.load(Ordering::SeqCst);
                let current_slot = SLOT + (st as u64) * 5;
                let source_acc = match st {
                    0 => &accounts_srv[&source],
                    1 => &*drifted_srv,
                    _ => &*revoked_srv,
                };
                let pda_acc = if is_upgraded {
                    &*upgraded_pda_srv
                } else {
                    &accounts_srv[&spl_pda]
                };
                let result = match method {
                    "getGenesisHash" => json!(MAINNET_CLUSTER),
                    "getSlot" => json!(current_slot),
                    "getEpochInfo" => json!({
                        "absoluteSlot": current_slot,
                        "blockHeight": current_slot,
                        "epoch": clock_epoch,
                        "slotIndex": 100,
                        "slotsInEpoch": 432000,
                        "transactionCount": 1
                    }),
                    "getTokenAccountsByOwner" => {
                        let program = req["params"][1]["programId"].as_str().unwrap_or_default();
                        let list = if program == spl_token_interface::id().to_string() {
                            json!([{ "pubkey": source.to_string(), "account": ui_account_json(source_acc) }])
                        } else {
                            json!([])
                        };
                        json!({ "context": { "slot": current_slot }, "value": list })
                    }
                    "getProgramAccounts" => {
                        let program = req["params"][0].as_str().unwrap_or_default();
                        if program == solana_sdk_ids::feature::id().to_string() {
                            let mut v = features_val.clone();
                            v["context"]["slot"] = json!(current_slot);
                            v
                        } else {
                            json!([])
                        }
                    }
                    "getAccountInfo" => {
                        let pk: Pubkey = req["params"][0].as_str().unwrap().parse().unwrap();
                        let val = if pk == spl_pda {
                            ui_account_json(pda_acc)
                        } else {
                            accounts_srv.get(&pk).map(ui_account_json).unwrap_or(Value::Null)
                        };
                        json!({ "context": { "slot": current_slot }, "value": val })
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
                                let mut acc = if pk == sysvar::clock::id() {
                                    make_clock_srv(current_slot)
                                } else if pk == source {
                                    source_acc.clone()
                                } else if pk == spl_pda {
                                    pda_acc.clone()
                                } else if let Some(a) = accounts_srv.get(&pk) {
                                    a.clone()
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
                        json!({ "context": { "slot": current_slot }, "value": values })
                    }
                    "simulateTransaction" => {
                        let addrs = req["params"][1]["accounts"]["addresses"].as_array().unwrap();
                        let sim_accs: Vec<Value> = addrs
                            .iter()
                            .map(|a| {
                                let pk: Pubkey = a.as_str().unwrap().parse().unwrap();
                                if pk == source {
                                    ui_account_json(&revoked_srv)
                                } else if pk == sysvar::clock::id() {
                                    ui_account_json(&make_clock_srv(current_slot))
                                } else if let Some(acc) = accounts_srv.get(&pk) {
                                    ui_account_json(acc)
                                } else {
                                    Value::Null
                                }
                            })
                            .collect();
                        json!({
                            "context": { "slot": current_slot },
                            "value": {
                                "err": null,
                                "accounts": sim_accs,
                                "replacementBlockhash": {
                                    "blockhash": Pubkey::new_unique().to_string(),
                                    "lastValidBlockHeight": 999_999
                                }
                            }
                        })
                    }
                    "getTransaction" => {
                        let raw_b64 = signed_srv.lock().unwrap().clone().unwrap();
                        json!({
                            "slot": SLOT + 10,
                            "blockTime": TIMESTAMP + 10,
                            "transaction": [raw_b64, "base64"],
                            "meta": {
                                "err": null,
                                "status": { "Ok": null },
                                "fee": 15000,
                                "preBalances": [5_000_000],
                                "postBalances": [4_985_000],
                                "innerInstructions": [],
                                "logMessages": [],
                                "preTokenBalances": [],
                                "postTokenBalances": [],
                                "rewards": []
                            }
                        })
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

    // Start local webhook receiver capturing signed HMAC deliveries.
    let received_webhooks: Arc<Mutex<Vec<(String, String, String)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let wh_store = received_webhooks.clone();
    let webhook_app = Router::new().route(
        "/hook",
        post(move |headers: HeaderMap, body: String| {
            let wh_store = wh_store.clone();
            async move {
                let sig = headers
                    .get("x-velon-signature")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                let ev = headers
                    .get("x-velon-event")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                wh_store.lock().unwrap().push((ev, sig, body));
                StatusCode::OK
            }
        }),
    );
    let wh_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wh_addr = wh_listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(wh_listener, webhook_app).await.unwrap() });

    // Pick free port for `authorization-api serve`.
    let port_probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_addr = port_probe.local_addr().unwrap();
    drop(port_probe);

    let mut server_proc = Command::new(bin)
        .args(["serve", &api_addr.to_string()])
        .env("DATABASE_URL", &db_url)
        .env("RPC_URL", format!("http://{rpc_addr}"))
        .env("LIVE_CATALOG", &catalog_path)
        .spawn()
        .expect("spawn authorization-api serve");

    let http = reqwest::Client::new();
    let base_url = format!("http://{api_addr}");

    // Wait for server readiness.
    let mut ready = false;
    for _ in 0..60 {
        if let Ok(r) = http.get(format!("{base_url}/identity")).send().await
            && r.status().is_success()
        {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(ready, "authorization-api serve did not start");

    let run_test = async {
        // 2. Unauthenticated /v1 call rejects with 401.
        let unauth = http
            .post(format!("{base_url}/v1/wallets/{owner}/inspect"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 3. Authenticated /v1/wallets/:address/inspect (Cold vs Warm latency).
        let auth_hdr = format!("Bearer {}", created_key.api_key);
        let t_cold = Instant::now();
        let cold_resp = http
            .post(format!("{base_url}/v1/wallets/{owner}/inspect"))
            .header("Authorization", &auth_hdr)
            .json(&json!({ "protocols": ["spl-token"] }))
            .send()
            .await
            .unwrap();
        assert_eq!(cold_resp.status(), StatusCode::OK);
        assert_eq!(
            cold_resp.headers().get("x-ratelimit-limit").unwrap(),
            "120"
        );
        let cold_body: WalletInspection = cold_resp.json().await.unwrap();
        let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;

        let t_warm = Instant::now();
        let warm_resp = http
            .post(format!("{base_url}/v1/wallets/{owner}/inspect"))
            .header("Authorization", &auth_hdr)
            .json(&json!({ "protocols": ["spl-token"] }))
            .send()
            .await
            .unwrap();
        assert_eq!(warm_resp.status(), StatusCode::OK);
        let _warm_body: WalletInspection = warm_resp.json().await.unwrap();
        let warm_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
        println!("METRIC_INSPECT_LATENCY cold_ms={cold_ms:.2} warm_ms={warm_ms:.2}");

        let initial_state = cold_body.state_version.clone().unwrap();
        assert_eq!(cold_body.authorizations.len(), 1);
        assert!(cold_body.authorizations[0].revocable);

        // 4. Create monitor with 1s poll interval -> let background monitor_worker capture baseline,
        // then mutate authority (50M -> 90M) and assert live signed HMAC webhook delivery!
        let webhook_secret = "whsec_e2e_signing_secret";
        let mon_resp = http
            .post(format!("{base_url}/v1/monitors"))
            .header("Authorization", &auth_hdr)
            .json(&json!({
                "address": owner.to_string(),
                "protocols": ["spl-token"],
                "webhook_url": format!("http://{wh_addr}/hook"),
                "webhook_secret": webhook_secret,
                "poll_interval_s": 1
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(mon_resp.status(), StatusCode::CREATED);
        let monitor: MonitorView = mon_resp.json().await.unwrap();

        // Wait for baseline poll to record last_snapshot_id.
        let mut baselined = false;
        for _ in 0..40 {
            let list: Vec<MonitorView> = http
                .get(format!("{base_url}/v1/monitors"))
                .header("Authorization", &auth_hdr)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if list.iter().any(|m| m.id == monitor.id && m.last_snapshot_id.is_some()) {
                baselined = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        assert!(baselined, "monitor_worker did not establish baseline snapshot");

        // Trigger authority drift (delegated_amount 50M -> 90M at SLOT + 5).
        stage.store(1, Ordering::SeqCst);
        let mut drift_received = false;
        for _ in 0..50 {
            if received_webhooks
                .lock()
                .unwrap()
                .iter()
                .any(|(ev, _, _)| ev == "authority.changed")
            {
                drift_received = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        assert!(drift_received, "did not receive authority.changed webhook");

        // Verify HMAC-SHA256 X-Velon-Signature on the delivered drift webhook!
        {
            let hooks = received_webhooks.lock().unwrap();
            let (_, sig, body) = hooks
                .iter()
                .find(|(ev, _, _)| ev == "authority.changed")
                .unwrap();
            assert_eq!(sig, &sign_webhook_payload(webhook_secret, body.as_bytes()));
        }

        // Verify persisted alert via GET /v1/monitors/:id/alerts.
        let alerts: Vec<MonitorAlertView> = http
            .get(format!("{base_url}/v1/monitors/{}/alerts", monitor.id))
            .header("Authorization", &auth_hdr)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(alerts
            .iter()
            .any(|a| a.kind == "authority.changed" && a.delivered_at.is_some()));

        // 5. Simulate `program.upgraded` via CatalogManager::poll_once + emit_program_upgrade_alerts
        // against the same shared SQLite DB & webhook receiver.
        let shared_journal = Journal::open(&db_url).await.unwrap();
        let rpc_client = Arc::new(RpcClient::new_with_commitment(
            format!("http://{rpc_addr}"),
            CommitmentConfig::finalized(),
        ));
        let v1_state = V1State::new(
            shared_journal.clone(),
            rpc_client.clone(),
            FeatureCache::new(),
            Catalog::new(vec![version]).unwrap(),
        );
        let mgr = CatalogManager::new(
            rpc_client,
            shared_journal,
            FeatureCache::new(),
            v1_state.catalog.clone(),
        );
        assert!(mgr.poll_once().await.unwrap().is_empty()); // initial baseline
        program_upgraded.store(true, Ordering::SeqCst);
        let events = mgr.poll_once().await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "program.upgraded");
        let upg_alerts = emit_program_upgrade_alerts(&v1_state, &http, &events[0])
            .await
            .unwrap();
        assert_eq!(upg_alerts.len(), 1);
        assert!(upg_alerts[0].delivered_at.is_some());
        {
            let hooks = received_webhooks.lock().unwrap();
            let (_, sig, body) = hooks
                .iter()
                .find(|(ev, _, _)| ev == "program.upgraded")
                .unwrap();
            assert_eq!(sig, &sign_webhook_payload(webhook_secret, body.as_bytes()));
        }

        // Un-upgrade program (staying at monotonic stage 1 / SLOT+5) to run /v1/actions/revoke/prepare -> verify -> diff -> compact evidence!
        program_upgraded.store(false, Ordering::SeqCst);
        // Delete monitor so background monitor doesn't race with revoke.
        let del_resp = http
            .delete(format!("{base_url}/v1/monitors/{}", monitor.id))
            .header("Authorization", &auth_hdr)
            .send()
            .await
            .unwrap();
        assert_eq!(del_resp.status(), StatusCode::NO_CONTENT);

        // Fresh inspect at stage 1 (90M delegated, latest in scope).
        let prep_snap: WalletInspection = http
            .post(format!("{base_url}/v1/wallets/{owner}/inspect"))
            .header("Authorization", &auth_hdr)
            .json(&json!({ "protocols": ["spl-token"] }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let state_v = prep_snap.state_version.unwrap();

        // Prepare revoke
        let prep_http = http
            .post(format!("{base_url}/v1/actions/revoke/prepare"))
            .header("Authorization", &auth_hdr)
            .json(&json!({
                "state_version": state_v,
                "source": source.to_string(),
                "kind": "revoke"
            }))
            .send()
            .await
            .unwrap();
        let prep_status = prep_http.status();
        let prep_text = prep_http.text().await.unwrap();
        assert_eq!(prep_status, StatusCode::OK, "prepare failed: {prep_text}");
        let prep: PrepareRevokeResponse = serde_json::from_str(&prep_text).unwrap();
        assert!(prep.execution_agreement);

        // Sign & verify revoke (advancing monotonically to stage 2 / SLOT + 10)
        let mut tx: Transaction =
            bincode::deserialize(&STANDARD.decode(&prep.signing_transaction_base64).unwrap())
                .unwrap();
        tx.sign(&[&owner_kp], tx.message.recent_blockhash);
        let signed_b64 = STANDARD.encode(bincode::serialize(&tx).unwrap());
        *signed_tx_store.lock().unwrap() = Some(signed_b64.clone());
        stage.store(2, Ordering::SeqCst);

        let verified: VerifyRevokeResponse = http
            .post(format!("{base_url}/v1/actions/revoke/verify"))
            .header("Authorization", &auth_hdr)
            .json(&json!({
                "state_version": state_v,
                "source": source.to_string(),
                "signed_transaction": signed_b64,
                "kind": "revoke"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(verified.changes.len(), 1);

        // /v1/diff
        let diff: DiffResponse = http
            .post(format!("{base_url}/v1/diff"))
            .header("Authorization", &auth_hdr)
            .json(&json!({
                "before_snapshot_id": initial_state,
                "after_snapshot_id": verified.after_snapshot_id
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(diff.changes.len(), 1);
        assert_eq!(diff.summaries[0].kind, "removed");

        // Compact /v1/evidence/revoke/:id
        let evidence: CompactRevokeEvidence = http
            .get(format!("{base_url}{}", verified.replay_url))
            .header("Authorization", &auth_hdr)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(evidence.replay_verified);
        assert!(evidence.raw_elfs_base64.is_none());
        assert!(evidence.bundle_sha256.starts_with("sha256:"));
    };

    let test_res = tokio::time::timeout(Duration::from_secs(45), run_test).await;
    let _ = server_proc.kill();
    let _ = server_proc.wait();
    let _ = std::fs::remove_dir_all(&temp_dir);
    test_res.expect("phase3 E2E test timed out");
}
