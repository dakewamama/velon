use arm::{AuthorizationChange, Constraint, ConstraintExpr, UsageSemantics};
use axum::{Json, Router, routing::post};
use base64::{Engine, engine::general_purpose::STANDARD};
use cataloger::{AdapterRef, Catalog, ProgramVersion, Provenance, SchemaSource};
use catalyst_indexer::{
    Error, Journal, Origin, Projection, Record, SDK_REVISION, Snapshot, Target, diff_records,
    diff_wallet_records,
    features::{FeatureCache, Features},
    rpc::{self, ExecutableCache},
};
use catalyst_sdk::{Adapter, spl, token2022};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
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
use spl_token_interface::state::Account as TokenAccount;
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

mod support;

const TOKEN2022_SLOT: u64 = 460_489_890;
const MAINNET_CLUSTER: &str = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";

fn token2022_snapshot() -> Snapshot {
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("fixtures/token2022-snapshot.json")).unwrap();
    for (program, bytes) in [
        (
            token2022::Token2022Adapter.protocol().program_id,
            &include_bytes!("fixtures/token2022-programdata.bin")[..],
        ),
        (
            spl::DelegateAdapter.protocol().program_id,
            &include_bytes!("fixtures/token-programdata.bin")[..],
        ),
    ] {
        let pda = get_program_data_address(&program);
        snapshot
            .accounts
            .iter_mut()
            .find(|(addr, _)| *addr == pda)
            .unwrap()
            .1
            .data = bytes.to_vec();
    }
    snapshot
}

fn token2022_catalog(snapshot: &Snapshot) -> Catalog {
    let program = token2022::Token2022Adapter.protocol().program_id;
    let mut version = ProgramVersion {
        cluster: MAINNET_CLUSTER.into(),
        program_id: program,
        deployment: token2022::LIVE_DEPLOYMENT.into(),
        version: token2022::LIVE_PROGRAM_VERSION.into(),
        executable: None,
        supported_from_slot: TOKEN2022_SLOT,
        supported_until_slot_exclusive: TOKEN2022_SLOT + 2,
        schema: SchemaSource {
            uri: "https://docs.rs/spl-token-2022-interface/3.1.2".into(),
            revision: "3.1.2".into(),
        },
        adapter: AdapterRef {
            protocol: "token-2022".into(),
            version: "0.1".into(),
            source: format!(
                "https://github.com/dakewamama/velon/blob/{SDK_REVISION}/sdk/src/token2022.rs"
            ),
        },
        provenance: Provenance {
            source: "fixture:mainnet-token2022-observation".into(),
            revision: format!("slot:{TOKEN2022_SLOT}"),
            evidence_reference: format!("rpc:finalized:{MAINNET_CLUSTER}:{TOKEN2022_SLOT}"),
        },
    };
    let pda = get_program_data_address(&program);
    let programdata = &snapshot
        .accounts
        .iter()
        .find(|(addr, _)| *addr == pda)
        .unwrap()
        .1
        .data;
    support::attest_fixture(
        &mut version,
        &programdata[UpgradeableLoaderState::size_of_programdata_metadata()..],
        TOKEN2022_SLOT,
        snapshot.features.as_ref().unwrap(),
    );
    Catalog::new(vec![version]).unwrap()
}

#[tokio::test]
async fn out_of_line_elf_storage_preserves_exact_id_replay_and_shrinks_token2022_row() {
    let snapshot = token2022_snapshot();
    let catalog = token2022_catalog(&snapshot);
    let journal = Journal::open("sqlite::memory:").await.unwrap();

    let mut normalized = snapshot.clone();
    normalized.accounts.sort_by_key(|(k, _)| *k);
    let expected_id = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&normalized).unwrap())
    );

    let record = journal.ingest(snapshot.clone(), &catalog).await.unwrap();
    assert_eq!(record.id, expected_id);

    let inline_bytes = serde_json::to_string(&record).unwrap().len();
    let stored_bytes = journal
        .stored_record_bytes(&record.id)
        .await
        .unwrap()
        .unwrap();
    eprintln!(
        "METRIC_TOKEN2022_ROW_BYTES inline={inline_bytes} out_of_line={stored_bytes} reduction_ratio={:.1}x",
        inline_bytes as f64 / stored_bytes as f64
    );
    assert!(
        stored_bytes * 20 < inline_bytes,
        "expected >20x row shrinkage, got inline={inline_bytes}, stored={stored_bytes}"
    );

    let artifact_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM program_artifacts")
        .fetch_one(journal.pool())
        .await
        .unwrap();
    assert_eq!(artifact_count, 2);

    // Transparent hydration and offline deterministic replay match byte-for-byte.
    let loaded = journal.get(&record.id).await.unwrap().unwrap();
    assert_eq!(loaded, record);
    let replayed = journal.replay(&record.id).await.unwrap();
    assert_eq!(replayed, record);

    // Tampering with out-of-line ELF bytes fails closed with ReplayMismatch.
    sqlx::query("UPDATE program_artifacts SET elf = X'deadbeef'")
        .execute(journal.pool())
        .await
        .unwrap();
    assert!(matches!(
        journal.get(&record.id).await,
        Err(Error::ReplayMismatch)
    ));
    assert!(matches!(
        journal.replay(&record.id).await,
        Err(Error::ReplayMismatch)
    ));
}

#[tokio::test]
async fn diff_records_matches_wire_compare_semantics_and_rejects_invalid_pairs() {
    let journal = Journal::open("sqlite::memory:").await.unwrap();
    let versions: Vec<ProgramVersion> =
        serde_json::from_str(include_str!("fixtures/catalog.json")).unwrap();
    let catalog = Catalog::new(versions).unwrap();

    let mut before_snap: Snapshot =
        serde_json::from_str(include_str!("fixtures/spl-snapshot.json")).unwrap();
    let before = journal.ingest(before_snap.clone(), &catalog).await.unwrap();

    // Slot advances with unchanged account data => evidence changes only => empty diff.
    before_snap.observation.slot += 1;
    let same_semantics = journal.ingest(before_snap.clone(), &catalog).await.unwrap();
    assert_eq!(diff_records(&before, &same_semantics).unwrap(), vec![]);

    // Reduced delegated_amount => Changed.
    let mut reduced_snap = before_snap.clone();
    reduced_snap.observation.slot += 1;
    let token_account = &mut reduced_snap
        .accounts
        .iter_mut()
        .find(|(k, _)| *k == Pubkey::new_from_array([1; 32]))
        .unwrap()
        .1;
    let mut unpacked = TokenAccount::unpack(&token_account.data).unwrap();
    unpacked.delegated_amount = 10;
    TokenAccount::pack(unpacked, &mut token_account.data).unwrap();
    let reduced = journal.ingest(reduced_snap.clone(), &catalog).await.unwrap();
    let changed = diff_records(&before, &reduced).unwrap();
    assert_eq!(changed.len(), 1);
    match &changed[0] {
        AuthorizationChange::Changed { before: b, after: a } => {
            assert_eq!(b.id, a.id);
            assert_eq!(a.usage, UsageSemantics::Cumulative { remaining: Some(10) });
            assert!(matches!(
                a.constraints,
                ConstraintExpr::Constraint(Constraint::AmountAtMost { amount: 10, .. })
            ));
        }
        other => panic!("expected Changed, got {other:?}"),
    }

    // Revoked delegate => Removed; reversed slots => Added.
    let mut cleared_snap = reduced_snap.clone();
    cleared_snap.observation.slot += 1;
    let token_account = &mut cleared_snap
        .accounts
        .iter_mut()
        .find(|(k, _)| *k == Pubkey::new_from_array([1; 32]))
        .unwrap()
        .1;
    let mut unpacked = TokenAccount::unpack(&token_account.data).unwrap();
    unpacked.delegate = None.into();
    unpacked.delegated_amount = 0;
    TokenAccount::pack(unpacked, &mut token_account.data).unwrap();
    let cleared = journal.ingest(cleared_snap, &catalog).await.unwrap();
    let removed = diff_records(&reduced, &cleared).unwrap();
    assert!(matches!(removed.as_slice(), [AuthorizationChange::Removed { .. }]));

    // Added when going from cleared (at an earlier slot) to reduced (at a later slot).
    let mut earlier_cleared = cleared.clone();
    earlier_cleared.snapshot.observation.slot = 1;
    let mut later_reduced = reduced.clone();
    later_reduced.snapshot.observation.slot = 5;
    let added = diff_records(&earlier_cleared, &later_reduced).unwrap();
    assert!(matches!(added.as_slice(), [AuthorizationChange::Added { .. }]));

    // Error cases matching wire.ts::compare.
    assert!(diff_records(&reduced, &before).is_err());
    assert!(diff_records(&before, &before).is_err());

    let mut wrong_cluster = same_semantics.clone();
    wrong_cluster.snapshot.observation.cluster = "other-cluster".into();
    assert!(diff_records(&before, &wrong_cluster).is_err());

    let mut wrong_origin = same_semantics.clone();
    wrong_origin.snapshot.observation.origin = Origin::Finalized;
    assert!(diff_records(&before, &wrong_origin).is_err());

    let mut diff_targets = same_semantics.clone();
    diff_targets.snapshot.targets.push(Target::SplDelegate {
        source: Pubkey::new_from_array([99; 32]),
    });
    assert!(diff_records(&before, &diff_targets).is_err());
    // Wallet-level diff allows target sets to evolve on the same cluster/origin.
    assert!(diff_wallet_records(&before, &diff_targets).is_ok());

    let mut uncompiled = same_semantics.clone();
    uncompiled.projection = Projection::Unsupported {
        reason: "unknown".into(),
    };
    assert!(diff_records(&before, &uncompiled).is_err());

    let mut duplicate_ids = same_semantics.clone();
    if let Projection::Compiled { authorizations } = &mut duplicate_ids.projection {
        let dup = authorizations[0].clone();
        authorizations.push(dup);
    }
    assert!(diff_records(&before, &duplicate_ids).is_err());
}

#[tokio::test]
async fn feature_cache_scans_once_per_epoch_persists_in_sqlite_and_lenient_warns() {
    let gpa_calls = Arc::new(AtomicUsize::new(0));
    let epoch = Arc::new(AtomicUsize::new(800));
    let gpa_counter = gpa_calls.clone();
    let epoch_state = epoch.clone();

    let app = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            let gpa_counter = gpa_counter.clone();
            let epoch_state = epoch_state.clone();
            async move {
                let current_epoch = epoch_state.load(Ordering::SeqCst) as u64;
                let slot = current_epoch * 432_000 + 100;
                let result = match req["method"].as_str().unwrap() {
                    "getEpochInfo" => json!({
                        "epoch": current_epoch,
                        "slotIndex": 100,
                        "slotsInEpoch": 432_000,
                        "absoluteSlot": slot,
                        "blockHeight": slot,
                        "transactionCount": 1
                    }),
                    "getProgramAccounts" => {
                        gpa_counter.fetch_add(1, Ordering::SeqCst);
                        let mut features = support::feature_response(support::MAINNET_FEATURES);
                        features["context"]["slot"] = json!(slot);
                        features
                    }
                    other => panic!("unexpected RPC method: {other}"),
                };
                Json(json!({"jsonrpc": "2.0", "id": req["id"], "result": result}))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = RpcClient::new_with_timeout_and_commitment(
        format!("http://{addr}"),
        Duration::from_secs(5),
        CommitmentConfig::finalized(),
    );

    let journal = Journal::open("sqlite::memory:").await.unwrap();
    let cache = FeatureCache::new();
    let slot_800 = 800 * 432_000 + 100;

    // First call hits RPC getProgramAccounts once.
    let f1 = cache
        .observe(&client, &journal, MAINNET_CLUSTER, slot_800)
        .await
        .unwrap();
    assert_eq!(gpa_calls.load(Ordering::SeqCst), 1);

    // Second call in same epoch hits memory cache (0 additional getProgramAccounts).
    let f2 = cache
        .observe(&client, &journal, MAINNET_CLUSTER, slot_800 + 50)
        .await
        .unwrap();
    assert_eq!(gpa_calls.load(Ordering::SeqCst), 1);
    assert_eq!(f1.active, f2.active);
    assert_eq!(f2.slot, slot_800 + 50);

    // Fresh FeatureCache instance hits SQLite epoch_features table (still 1 RPC scan).
    let fresh_cache = FeatureCache::new();
    let f3 = fresh_cache
        .observe(&client, &journal, MAINNET_CLUSTER, slot_800 + 75)
        .await
        .unwrap();
    assert_eq!(gpa_calls.load(Ordering::SeqCst), 1);
    assert_eq!(f3.active, f1.active);

    // Epoch rollover triggers one new getProgramAccounts fetch.
    epoch.store(801, Ordering::SeqCst);
    let slot_801 = 801 * 432_000 + 100;
    let _f4 = cache
        .observe(&client, &journal, MAINNET_CLUSTER, slot_801)
        .await
        .unwrap();
    assert_eq!(gpa_calls.load(Ordering::SeqCst), 2);
    task.abort();

    // Unknown active feature fails closed in strict `runtime` but degrades with warning in `runtime_lenient`.
    let unknown_id = Pubkey::new_unique();
    let with_unknown = Features {
        slot: 100,
        active: vec![(unknown_id, 50)],
    };
    assert!(with_unknown.runtime(100).is_err());
    let (_svm, warnings) = with_unknown.runtime_lenient(100).unwrap();
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains(&unknown_id.to_string()));
}

#[test]
fn executable_cache_hits_for_identical_elf_and_misses_on_mutation() {
    let snapshot = token2022_snapshot();
    let pda = get_program_data_address(&spl::DelegateAdapter.protocol().program_id);
    let programdata = &snapshot
        .accounts
        .iter()
        .find(|(addr, _)| *addr == pda)
        .unwrap()
        .1
        .data;
    let elf = &programdata[UpgradeableLoaderState::size_of_programdata_metadata()..];
    let svm_features = snapshot
        .features
        .as_ref()
        .unwrap()
        .runtime(TOKEN2022_SLOT)
        .unwrap();

    let cache = ExecutableCache::new();
    assert!(cache.is_empty());
    let first = cache.inspect(elf, &svm_features).unwrap();
    assert_eq!(cache.len(), 1);
    let second = cache.inspect(elf, &svm_features).unwrap();
    assert_eq!(cache.len(), 1);
    assert_eq!(first, second);

    // Changing a byte in ELF produces a cache miss (and different hash / failure).
    let mut mutated = elf.to_vec();
    *mutated.last_mut().unwrap() ^= 1;
    let res = cache.inspect(&mutated, &svm_features);
    if let Ok(other) = res {
        assert_ne!(other.raw_elf_hash, first.raw_elf_hash);
        assert_eq!(cache.len(), 2);
    }
}

fn ui_account(account: &Account) -> Value {
    json!({
        "lamports": account.lamports,
        "owner": account.owner.to_string(),
        "executable": account.executable,
        "rentEpoch": account.rent_epoch,
        "space": account.data.len(),
        "data": [STANDARD.encode(&account.data), "base64"]
    })
}

#[tokio::test]
async fn multi_target_wallet_snapshot_revokes_revalidates_and_verifies_without_reobserve() {
    let owner_kp = Keypair::new();
    let owner = owner_kp.pubkey();
    let source_a = Pubkey::new_unique();
    let source_b = Pubkey::new_unique();
    let delegate_a = Pubkey::new_unique();
    let delegate_b = Pubkey::new_unique();
    let mint = Pubkey::new_unique();

    let make_token_account = |delegate: Pubkey, delegated_amount: u64| {
        let mut data = vec![0u8; TokenAccount::LEN];
        TokenAccount::pack(
            TokenAccount {
                mint,
                owner,
                amount: 1000,
                delegate: Some(delegate).into(),
                state: spl_token_interface::state::AccountState::Initialized,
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
            owner: spl::DelegateAdapter.protocol().program_id,
            executable: false,
            rent_epoch: u64::MAX,
        }
    };

    let capture: Value =
        serde_json::from_str(include_str!("fixtures/mainnet-spl-capture.json")).unwrap();
    let response: Value =
        serde_json::from_str(include_str!("fixtures/mainnet-spl-response.json")).unwrap();
    let slot: u64 = 454_547_887;
    let unix_ts: i64 = 1_791_463_325;

    let mut accounts: Vec<(Pubkey, Account)> = vec![
        (source_a, make_token_account(delegate_a, 250)),
        (source_b, make_token_account(delegate_b, 500)),
        (owner, Account { lamports: 5_000_000, ..Account::default() }),
        (delegate_a, Account::default()),
        (delegate_b, Account::default()),
    ];
    for (k, v) in capture["keys"]
        .as_array()
        .unwrap()
        .iter()
        .zip(response["result"]["value"].as_array().unwrap())
    {
        if !v.is_null() {
            let key: Pubkey = k.as_str().unwrap().parse().unwrap();
            let acc: UiAccount = serde_json::from_value(v.clone()).unwrap();
            accounts.push((key, acc.to_account().unwrap()));
        }
    }

    let snapshot = Snapshot {
        observation: catalyst_indexer::Observation {
            cluster: MAINNET_CLUSTER.into(),
            bank: format!("rpc:finalized:{slot}"),
            slot,
            unix_timestamp: unix_ts,
            origin: Origin::Finalized,
        },
        accounts: accounts.clone(),
        targets: vec![
            Target::SplDelegate { source: source_a },
            Target::SplDelegate { source: source_b },
        ],
        features: Some(support::features(support::MAINNET_FEATURES, slot)),
    };

    let program = spl::DelegateAdapter.protocol().program_id;
    let mut version = ProgramVersion {
        cluster: MAINNET_CLUSTER.into(),
        program_id: program,
        deployment: spl::LIVE_DEPLOYMENT.into(),
        version: spl::PROGRAM_VERSION.into(),
        executable: None,
        supported_from_slot: slot,
        supported_until_slot_exclusive: slot + 100,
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
            source: "fixture:multi-target".into(),
            revision: "test".into(),
            evidence_reference: "fixture:multi-target".into(),
        },
    };
    let pda = get_program_data_address(&program);
    let programdata = &accounts.iter().find(|(k, _)| *k == pda).unwrap().1.data;
    support::attest_fixture(
        &mut version,
        &programdata[UpgradeableLoaderState::size_of_programdata_metadata()..],
        slot,
        snapshot.features.as_ref().unwrap(),
    );
    let catalog = Catalog::new(vec![version]).unwrap();

    let journal = Journal::open("sqlite::memory:").await.unwrap();
    let record: Record = journal.ingest(snapshot.clone(), &catalog).await.unwrap();
    let Projection::Compiled { authorizations } = &record.projection else {
        panic!("expected compiled multi-target snapshot");
    };
    assert_eq!(authorizations.len(), 2);

    // Prepare post-revoke source_a account (delegate option cleared, delegated_amount = 0, key bytes kept as SPL Token does).
    let mut revoked_source_a = accounts.iter().find(|(k, _)| *k == source_a).unwrap().1.clone();
    let mut token = TokenAccount::unpack(&revoked_source_a.data).unwrap();
    token.delegate = None.into();
    token.delegated_amount = 0;
    TokenAccount::pack(token, &mut revoked_source_a.data).unwrap();

    let clock_acc = accounts.iter().find(|(k, _)| *k == sysvar::clock::id()).unwrap().1.clone();
    let owner_acc = accounts.iter().find(|(k, _)| *k == owner).unwrap().1.clone();

    let mut after_clock = clock_acc.clone();
    let mut clock_val: Clock = bincode::deserialize(&after_clock.data).unwrap();
    clock_val.slot = slot + 2;
    after_clock.data = bincode::serialize(&clock_val).unwrap();

    let reval_slot = slot + 1;
    let mut reval_clock = clock_acc.clone();
    let mut r_clock_val: Clock = bincode::deserialize(&reval_clock.data).unwrap();
    r_clock_val.slot = reval_slot;
    reval_clock.data = bincode::serialize(&r_clock_val).unwrap();

    let signed_tx_holder: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let signed_tx_server = signed_tx_holder.clone();
    let accounts_for_server = accounts.clone();
    let revoked_for_server = revoked_source_a.clone();
    let phase = Arc::new(AtomicUsize::new(0)); // 0=reval, 1=after-revoke
    let phase_server = phase.clone();

    let app = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            let signed_tx_server = signed_tx_server.clone();
            let accounts_for_server = accounts_for_server.clone();
            let revoked_for_server = revoked_for_server.clone();
            let reval_clock = reval_clock.clone();
            let after_clock = after_clock.clone();
            let clock_acc = clock_acc.clone();
            let owner_acc = owner_acc.clone();
            let phase_server = phase_server.clone();
            async move {
                let result = match req["method"].as_str().unwrap() {
                    "getGenesisHash" => json!(MAINNET_CLUSTER),
                    "getSlot" => json!(reval_slot),
                    "simulateTransaction" => json!({
                        "context": {"slot": slot},
                        "value": {
                            "err": null,
                            "logs": ["Program log: Instruction: Revoke"],
                            "accounts": [
                                ui_account(&revoked_for_server),
                                ui_account(&owner_acc),
                                ui_account(&clock_acc),
                            ],
                            "unitsConsumed": 1000,
                            "replacementBlockhash": {
                                "blockhash": "5LyjeY4xs2T6RWFAYsxXX3mb3znxqEwSzX4hLyHZxsVE",
                                "lastValidBlockHeight": 100
                            }
                        }
                    }),
                    "getMultipleAccounts" => {
                        let p = phase_server.load(Ordering::SeqCst);
                        let resp_slot = if p == 0 { reval_slot } else { slot + 2 };
                        let req_keys: Vec<Pubkey> = req["params"][0]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|k| k.as_str().unwrap().parse().unwrap())
                            .collect();
                        let vals: Vec<Value> = req_keys
                            .iter()
                            .map(|k| {
                                if *k == sysvar::clock::id() {
                                    ui_account(if p == 0 { &reval_clock } else { &after_clock })
                                } else if *k == source_a && p == 1 {
                                    ui_account(&revoked_for_server)
                                } else if let Some((_, acc)) =
                                    accounts_for_server.iter().find(|(a, _)| a == k)
                                {
                                    ui_account(acc)
                                } else {
                                    Value::Null
                                }
                            })
                            .collect();
                        json!({"context": {"slot": resp_slot}, "value": vals})
                    }
                    "getProgramAccounts" => {
                        let p = phase_server.load(Ordering::SeqCst);
                        let resp_slot = if p == 0 { reval_slot } else { slot + 2 };
                        let mut f = support::feature_response(support::MAINNET_FEATURES);
                        f["context"]["slot"] = json!(resp_slot);
                        f
                    }
                    "getTransaction" => {
                        let b64 = signed_tx_server.lock().unwrap().clone().unwrap();
                        json!({
                            "slot": slot + 1,
                            "blockTime": unix_ts + 1,
                            "transaction": [b64, "base64"],
                            "meta": {
                                "err": null,
                                "status": {"Ok": null},
                                "fee": 15000,
                                "preBalances": [5000000],
                                "postBalances": [4985000],
                                "innerInstructions": [],
                                "logMessages": [],
                                "preTokenBalances": [],
                                "postTokenBalances": [],
                                "rewards": []
                            }
                        })
                    }
                    other => panic!("unexpected RPC method: {other}"),
                };
                Json(json!({"jsonrpc": "2.0", "id": req["id"], "result": result}))
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = RpcClient::new_with_timeout_and_commitment(
        format!("http://{addr}"),
        Duration::from_secs(5),
        CommitmentConfig::finalized(),
    );

    // 1. Simulate revoke directly from the 2-target wallet snapshot (zero re-observation!).
    let simulated = rpc::simulate_revoke(&client, &journal, &record.id, source_a)
        .await
        .unwrap();
    assert_eq!(simulated.state_version, record.id);
    assert_eq!(simulated.changes.len(), 1);
    assert!(matches!(simulated.changes[0], AuthorizationChange::Removed { .. }));

    // 2. Revalidate unsigned reviewed tx against fresh finalized tip for derived single-target scope.
    let revalidated = rpc::revalidate_action(
        &client,
        &journal,
        &record.id,
        source_a,
        &simulated.signing_transaction,
        rpc::Kind::Revoke,
    )
    .await
    .unwrap();
    assert_eq!(revalidated.state_version, record.id);
    assert_eq!(revalidated.slot, reval_slot);

    // 3. Sign exact reviewed transaction bytes and verify post-finality + offline replay.
    let mut tx: Transaction = bincode::deserialize(
        &STANDARD.decode(&simulated.signing_transaction).unwrap(),
    )
    .unwrap();
    let bh = tx.message.recent_blockhash;
    tx.sign(&[&owner_kp], bh);
    let signed_b64 = STANDARD.encode(bincode::serialize(&tx).unwrap());
    *signed_tx_holder.lock().unwrap() = Some(signed_b64.clone());
    phase.store(1, Ordering::SeqCst);

    let verified = rpc::verify_revoke(&client, &journal, &record.id, source_a, &signed_b64)
        .await
        .unwrap();
    assert_eq!(verified.state_version, record.id);
    assert_eq!(verified.changes.len(), 1);

    // 4. Offline replay verifies receipt without RPC.
    let replayed = journal
        .replay_revoke(&verified.verification_id)
        .await
        .unwrap();
    assert_eq!(replayed.verification_id, verified.verification_id);
    assert_eq!(replayed.changes, verified.changes);
    task.abort();
}
