use arm::{AuthorizationChange, Capability, Observability};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use cataloger::{AdapterRef, Catalog, ProgramVersion, Provenance, SchemaSource};
use catalyst_indexer::{
    Journal, Origin, Projection, SDK_REVISION, Snapshot, Target,
    features::FeatureCache,
    v1::{
        CompactRevokeEvidence, DiffResponse, PrepareRevokeResponse, ProgramIdentityResponse,
        RevalidateRevokeResponse, V1State, VerifyRevokeResponse, router as v1_router,
    },
};
use catalyst_sdk::{Adapter, spl, squads};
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
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use tower::ServiceExt;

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

fn spl_catalog(base: &BTreeMap<Pubkey, Account>, slot: u64) -> Catalog {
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
            source: "fixture:phase2".into(),
            revision: "test".into(),
            evidence_reference: "fixture:phase2".into(),
        },
    };
    support::attest_fixture(
        &mut version,
        &data[UpgradeableLoaderState::size_of_programdata_metadata()..],
        slot,
        &features,
    );
    Catalog::new(vec![version]).unwrap()
}

fn pack_token_account(mint: Pubkey, owner: Pubkey, delegate: Option<Pubkey>, delegated_amount: u64, amount: u64, close_authority: Option<Pubkey>) -> Account {
    let mut data = vec![0u8; TokenAccount::LEN];
    TokenAccount::pack(
        TokenAccount {
            mint,
            owner,
            amount,
            delegate: delegate.into(),
            state: AccountState::Initialized,
            is_native: None.into(),
            delegated_amount,
            close_authority: close_authority.into(),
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

fn pack_mint(decimals: u8, mint_authority: Option<Pubkey>, freeze_authority: Option<Pubkey>) -> Account {
    let mut data = vec![0u8; Mint::LEN];
    Mint::pack(
        Mint {
            mint_authority: mint_authority.into(),
            supply: 1_000_000_000,
            decimals,
            is_initialized: true,
            freeze_authority: freeze_authority.into(),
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

#[tokio::test]
async fn spl_mint_and_close_targets_compile_through_journal() {
    let mut base = load_spl_base_accounts();
    let mint_key = Pubkey::new_unique();
    let source_key = Pubkey::new_unique();
    let owner_key = Pubkey::new_unique();
    let mint_auth = Pubkey::new_unique();
    let close_auth = Pubkey::new_unique();

    base.insert(mint_key, pack_mint(6, Some(mint_auth), Some(mint_auth)));
    base.insert(
        source_key,
        pack_token_account(mint_key, owner_key, None, 0, 500, Some(close_auth)),
    );
    base.insert(owner_key, Account::default());
    base.insert(mint_auth, Account::default());
    base.insert(close_auth, Account::default());

    let catalog = spl_catalog(&base, SLOT);
    let snapshot = Snapshot {
        observation: catalyst_indexer::Observation {
            cluster: MAINNET_CLUSTER.into(),
            bank: format!("rpc:finalized:{SLOT}"),
            slot: SLOT,
            unix_timestamp: TIMESTAMP,
            origin: Origin::Finalized,
        },
        accounts: base.into_iter().collect(),
        targets: vec![
            Target::SplMint { mint: mint_key },
            Target::SplClose { source: source_key },
        ],
        features: Some(support::features(support::MAINNET_FEATURES, SLOT)),
    };
    let journal = Journal::open("sqlite::memory:").await.unwrap();
    let record = journal.ingest(snapshot, &catalog).await.unwrap();
    let Projection::Compiled { authorizations } = record.projection else {
        panic!("expected compiled mint & close targets: {:?}", record.projection);
    };
    // MintAdapter emits Mint + Freeze + Thaw; CloseAdapter emits Close.
    assert_eq!(authorizations.len(), 4);
    assert!(authorizations.iter().any(|a| a.capability == Capability::Mint));
    assert!(authorizations.iter().any(|a| a.capability == Capability::Freeze));
    assert!(authorizations.iter().any(|a| a.capability == Capability::Thaw));
    assert!(authorizations.iter().any(|a| a.capability == Capability::Close));
}

#[tokio::test]
async fn v1_inspect_prepare_revalidate_verify_diff_evidence_and_program_identity_end_to_end() {
    let owner_kp = Keypair::new();
    let owner = owner_kp.pubkey();
    let mint = Pubkey::new_unique();
    let source_a = Pubkey::new_unique();
    let source_b = Pubkey::new_unique();
    let delegate_a = Pubkey::new_unique();
    let delegate_b = Pubkey::new_unique();

    let mut accounts = load_spl_base_accounts();
    accounts.insert(mint, pack_mint(6, None, None));
    accounts.insert(
        source_a,
        pack_token_account(mint, owner, Some(delegate_a), 50_000_000, 100_000_000, None),
    );
    accounts.insert(
        source_b,
        pack_token_account(mint, owner, Some(delegate_b), 25_000_000, 100_000_000, None),
    );
    accounts.insert(
        owner,
        Account {
            lamports: 5_000_000,
            ..Account::default()
        },
    );
    accounts.insert(delegate_a, Account::default());
    accounts.insert(delegate_b, Account::default());

    let catalog = spl_catalog(&accounts, SLOT);

    // Revoked version of source_a after revoke lands.
    let mut revoked_a = accounts[&source_a].clone();
    let mut parsed_a = TokenAccount::unpack(&revoked_a.data).unwrap();
    parsed_a.delegate = None.into();
    parsed_a.delegated_amount = 0;
    TokenAccount::pack(parsed_a, &mut revoked_a.data).unwrap();

    let clock_template = accounts[&sysvar::clock::id()].clone();
    let clock_base: Clock = bincode::deserialize(&clock_template.data).unwrap();
    let make_clock = Arc::new(move |s: u64| {
        let mut c = clock_base.clone();
        c.slot = s;
        Account {
            data: bincode::serialize(&c).unwrap(),
            ..clock_template.clone()
        }
    });

    let features_val = support::feature_response(support::MAINNET_FEATURES);
    let state_slot = Arc::new(AtomicUsize::new(0)); // 0=initial, 1=reval, 2=after_revoke
    let signed_tx_store: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let accounts_arc = Arc::new(accounts.clone());
    let revoked_a_arc = Arc::new(revoked_a.clone());

    let state_slot_srv = state_slot.clone();
    let signed_store_srv = signed_tx_store.clone();
    let accounts_srv = accounts_arc.clone();
    let revoked_srv = revoked_a_arc.clone();

    let mock_rpc = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            let state_slot_srv = state_slot_srv.clone();
            let signed_store_srv = signed_store_srv.clone();
            let accounts_srv = accounts_srv.clone();
            let revoked_srv = revoked_srv.clone();
            let features_val = features_val.clone();
            let make_clock = make_clock.clone();
            async move {
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or_default();
                let stage = state_slot_srv.load(Ordering::SeqCst);
                let current_slot = SLOT + stage as u64;
                let result = match method {
                    "getGenesisHash" => json!(MAINNET_CLUSTER),
                    "getSlot" => json!(current_slot),
                    "getTokenAccountsByOwner" => {
                        let program = req["params"][1]["programId"].as_str().unwrap_or_default();
                        let list = if program == spl_token_interface::id().to_string() {
                            let acc_a = if stage >= 2 {
                                &*revoked_srv
                            } else {
                                &accounts_srv[&source_a]
                            };
                            json!([
                                { "pubkey": source_a.to_string(), "account": ui_account_json(acc_a) },
                                { "pubkey": source_b.to_string(), "account": ui_account_json(&accounts_srv[&source_b]) }
                            ])
                        } else {
                            json!([])
                        };
                        json!({ "context": { "slot": current_slot }, "value": list })
                    }
                    "getProgramAccounts" => {
                        let program = req["params"][0].as_str().unwrap_or_default();
                        if program == solana_sdk_ids::feature::id().to_string() {
                            let mut val = features_val.clone();
                            val["context"]["slot"] = json!(current_slot);
                            val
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
                                    ui_account_json(&make_clock(current_slot))
                                } else if pk == source_a && stage >= 2 {
                                    ui_account_json(&revoked_srv)
                                } else if let Some(acc) = accounts_srv.get(&pk) {
                                    ui_account_json(acc)
                                } else {
                                    Value::Null
                                }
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
                                if pk == source_a {
                                    ui_account_json(&revoked_srv)
                                } else if pk == sysvar::clock::id() {
                                    ui_account_json(&make_clock(current_slot))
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
                                    "blockhash": solana_pubkey::Pubkey::new_unique().to_string(),
                                    "lastValidBlockHeight": 999_999
                                }
                            }
                        })
                    }
                    "getTransaction" => {
                        let raw_b64 = signed_store_srv.lock().unwrap().clone().unwrap();
                        json!({
                            "slot": SLOT + 2,
                            "blockTime": TIMESTAMP + 2,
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

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, mock_rpc).await.unwrap() });

    let client = Arc::new(RpcClient::new_with_commitment(
        format!("http://{addr}"),
        CommitmentConfig::finalized(),
    ));
    let journal = Journal::open("sqlite::memory:").await.unwrap();
    let v1_state = V1State::new(journal.clone(), client, FeatureCache::new(), catalog);
    let app = v1_router(v1_state);

    // 1. Multi-target POST /v1/wallets/:address/inspect (zero CLI spawn!)
    let inspect_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/wallets/{owner}/inspect"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"protocols":["spl-token","token-2022","subscriptions","squads-v4"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(inspect_res.status(), StatusCode::OK);
    let inspect_bytes = to_bytes(inspect_res.into_body(), usize::MAX).await.unwrap();
    let inspected: catalyst_indexer::rpc::WalletInspection =
        serde_json::from_slice(&inspect_bytes).unwrap();
    assert_eq!(inspected.authorizations.len(), 2);
    assert!(inspected.unverified.is_empty());
    assert!(inspected.runtime_warnings.is_empty());
    assert!(inspected.authorizations.iter().all(|a| a.revocable));
    assert!(inspected
        .authorizations
        .iter()
        .all(|a| !a.plain_summary.is_empty() && a.exposure.is_some() && a.program_identity.is_some()));
    let multi_state_version = inspected.state_version.clone().unwrap();

    // 2. Directly prepare single-target revoke from the multi-target wallet snapshot (ZERO double observation!)
    let prep_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/actions/revoke/prepare")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "state_version": multi_state_version,
                        "source": source_a.to_string(),
                        "kind": "revoke"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prep_res.status(), StatusCode::OK);
    let prep: PrepareRevokeResponse =
        serde_json::from_slice(&to_bytes(prep_res.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert!(prep.execution_agreement);
    assert_eq!(prep.lifetime.last_valid_block_height, 999_999);
    assert_eq!(prep.changes.len(), 1);

    // 3. Revalidate before signing.
    state_slot.store(1, Ordering::SeqCst);
    let reval_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/actions/revoke/revalidate")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "state_version": multi_state_version,
                        "source": source_a.to_string(),
                        "reviewed_transaction": prep.signing_transaction_base64,
                        "kind": "revoke"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(reval_res.status(), StatusCode::OK);
    let reval: RevalidateRevokeResponse =
        serde_json::from_slice(&to_bytes(reval_res.into_body(), usize::MAX).await.unwrap())
            .unwrap();
    assert_eq!(reval.slot, SLOT + 1);

    // 4. Sign reviewed transaction and verify finalized revoke.
    let mut tx: Transaction =
        bincode::deserialize(&STANDARD.decode(&prep.signing_transaction_base64).unwrap()).unwrap();
    tx.sign(&[&owner_kp], tx.message.recent_blockhash);
    let signed_b64 = STANDARD.encode(bincode::serialize(&tx).unwrap());
    *signed_tx_store.lock().unwrap() = Some(signed_b64.clone());
    state_slot.store(2, Ordering::SeqCst);

    let verify_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/actions/revoke/verify")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "state_version": multi_state_version,
                        "source": source_a.to_string(),
                        "signed_transaction": signed_b64,
                        "kind": "revoke"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(verify_res.status(), StatusCode::OK);
    let verified: VerifyRevokeResponse =
        serde_json::from_slice(&to_bytes(verify_res.into_body(), usize::MAX).await.unwrap())
            .unwrap();
    assert_eq!(verified.finalized_slot, SLOT + 2);
    assert_eq!(verified.changes.len(), 1);
    assert!(matches!(
        verified.changes[0],
        AuthorizationChange::Removed { .. }
    ));

    // 5. Compact proof bundle (default ?include_elf=false) vs full (?include_elf=true).
    let compact_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(&verified.replay_url)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(compact_res.status(), StatusCode::OK);
    let compact_bytes = to_bytes(compact_res.into_body(), usize::MAX).await.unwrap();
    let compact: CompactRevokeEvidence = serde_json::from_slice(&compact_bytes).unwrap();
    assert!(compact.replay_verified);
    assert!(compact.bundle_sha256.starts_with("sha256:"));
    assert!(compact.raw_elfs_base64.is_none());
    assert!(compact.observation.is_none());

    let full_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("{}?include_elf=true", verified.replay_url))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(full_res.status(), StatusCode::OK);
    let full_bytes = to_bytes(full_res.into_body(), usize::MAX).await.unwrap();
    let full: CompactRevokeEvidence = serde_json::from_slice(&full_bytes).unwrap();
    assert!(full.replay_verified);
    assert_eq!(full.bundle_sha256, compact.bundle_sha256);
    assert!(full.raw_elfs_base64.as_ref().is_some_and(|m| !m.is_empty()));
    assert!(compact_bytes.len() * 5 < full_bytes.len());

    // 6. POST /v1/diff comparing before (reval single-target snapshot) and after (verified post-revoke snapshot).
    let diff_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/diff")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "before_snapshot_id": reval.observation_id,
                        "after_snapshot_id": verified.after_snapshot_id
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(diff_res.status(), StatusCode::OK);
    let diff: DiffResponse =
        serde_json::from_slice(&to_bytes(diff_res.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(diff.before_slot, SLOT + 1);
    assert_eq!(diff.after_slot, SLOT + 2);
    assert_eq!(diff.changes.len(), 1);
    assert_eq!(diff.summaries.len(), 1);
    assert_eq!(diff.summaries[0].kind, "removed");

    // 7. GET /v1/programs/:program_id/identity
    let prog_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/programs/{}/identity", spl_token_interface::id()))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prog_res.status(), StatusCode::OK);
    let prog: ProgramIdentityResponse =
        serde_json::from_slice(&to_bytes(prog_res.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert!(prog.catalogued);
    assert_eq!(prog.identity.raw_elf_hash, spl::PROGRAM_VERSION);
    assert!(prog.runtime_warnings.is_empty());
}

#[tokio::test]
async fn unknown_active_feature_degrades_v1_inspect_with_warning_while_prepare_fails_closed() {
    let owner = Pubkey::new_unique();
    let mint = Pubkey::new_unique();
    let source = Pubkey::new_unique();
    let delegate = Pubkey::new_unique();

    let mut accounts = load_spl_base_accounts();
    accounts.insert(mint, pack_mint(6, None, None));
    accounts.insert(
        source,
        pack_token_account(mint, owner, Some(delegate), 100, 1000, None),
    );
    accounts.insert(owner, Account::default());
    accounts.insert(delegate, Account::default());

    let catalog = spl_catalog(&accounts, SLOT);

    // Inject an unknown active Solana feature activated at SLOT - 1.
    let mut features_val = support::feature_response(support::MAINNET_FEATURES);
    let unknown_feature = Pubkey::new_unique();
    let mut feat_data = vec![1u8];
    feat_data.extend_from_slice(&(SLOT - 1).to_le_bytes());
    features_val["value"].as_array_mut().unwrap().push(json!({
        "pubkey": unknown_feature.to_string(),
        "account": {
            "lamports": 953520,
            "data": [STANDARD.encode(&feat_data), "base64"],
            "owner": solana_sdk_ids::feature::id().to_string(),
            "executable": false,
            "rentEpoch": u64::MAX,
            "space": 9
        }
    }));

    let accounts_arc = Arc::new(accounts);
    let mock_rpc = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            let accounts_arc = accounts_arc.clone();
            let features_val = features_val.clone();
            async move {
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or_default();
                let result = match method {
                    "getGenesisHash" => json!(MAINNET_CLUSTER),
                    "getTokenAccountsByOwner" => {
                        let program = req["params"][1]["programId"].as_str().unwrap_or_default();
                        let list = if program == spl_token_interface::id().to_string() {
                            json!([{ "pubkey": source.to_string(), "account": ui_account_json(&accounts_arc[&source]) }])
                        } else {
                            json!([])
                        };
                        json!({ "context": { "slot": SLOT }, "value": list })
                    }
                    "getProgramAccounts" => {
                        let program = req["params"][0].as_str().unwrap_or_default();
                        if program == solana_sdk_ids::feature::id().to_string() {
                            let mut val = features_val.clone();
                            val["context"]["slot"] = json!(SLOT);
                            val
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
                                accounts_arc.get(&pk).map(ui_account_json).unwrap_or(Value::Null)
                            })
                            .collect();
                        json!({ "context": { "slot": SLOT }, "value": values })
                    }
                    other => panic!("unexpected RPC method {other}"),
                };
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, mock_rpc).await.unwrap() });

    let client = Arc::new(RpcClient::new_with_commitment(
        format!("http://{addr}"),
        CommitmentConfig::finalized(),
    ));
    let journal = Journal::open("sqlite::memory:").await.unwrap();
    let app = v1_router(V1State::new(journal, client, FeatureCache::new(), catalog));

    // Read-only inspection succeeds honestly with explicit runtime_warnings and revocable=false.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/wallets/{owner}/inspect"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"protocols":["spl-token"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let inspected: catalyst_indexer::rpc::WalletInspection =
        serde_json::from_slice(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(inspected.authorizations.len(), 1);
    assert!(!inspected.authorizations[0].revocable);
    assert!(!inspected.runtime_warnings.is_empty());
    assert!(inspected.runtime_warnings[0].contains(&unknown_feature.to_string()));
    assert!(!inspected.coverage.complete);

    // Revoke prepare MUST still fail closed (422) on the degraded state_version.
    let prep_res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/actions/revoke/prepare")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "state_version": inspected.state_version.unwrap(),
                        "source": source.to_string(),
                        "kind": "revoke"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prep_res.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // Keep squads import used and verified in this test crate.
    let _ = squads::PROGRAM_ID;
    let _ = Observability::Partial;
}
