use axum::{
    Json, Router,
    body::Body,
    http::{Request, StatusCode},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use cataloger::{AdapterRef, Catalog, ProgramVersion, Provenance, SchemaSource};
use catalyst_indexer::{
    Journal, SDK_REVISION,
    auth::{AuthState, create_api_key},
    batch_revoke::{BatchRevokePrepareResponse, BatchRevokeVerifyResponse},
    features::FeatureCache,
    market::{MarketClient, MarketConfig, MarketTier},
    v1::{V1State, router_with_auth},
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
use solana_sdk_ids::{system_program, sysvar};
use solana_signer::Signer;
use solana_transaction::Transaction;
use spl_token_interface::state::{Account as TokenAccount, AccountState, Mint};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};
use tower::ServiceExt;

mod support;

const MAINNET_CLUSTER: &str = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";
const SLOT: u64 = 454_547_887;
const EPOCH: u64 = 1052;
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

fn pack_token(
    mint: Pubkey,
    owner: Pubkey,
    delegate: Option<Pubkey>,
    amount: u64,
    delegated_amount: u64,
    frozen: bool,
) -> Account {
    let mut data = vec![0u8; TokenAccount::LEN];
    TokenAccount::pack(
        TokenAccount {
            mint,
            owner,
            amount,
            delegate: delegate.into(),
            state: if frozen {
                AccountState::Frozen
            } else {
                AccountState::Initialized
            },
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
        rent_epoch: 0,
    }
}

fn pack_revoked_spl(before: &Account) -> Account {
    // SPL Token Revoke clears only the COption tag (bytes 72..76) and delegated_amount (121..129),
    // leaving bytes 76..108 untouched — matching real Agave SPL Token execution byte-for-byte!
    let mut after = before.clone();
    after.data[72..76].fill(0);
    after.data[121..129].fill(0);
    after
}

fn pack_mint(decimals: u8) -> Account {
    let mut data = vec![0u8; Mint::LEN];
    Mint::pack(
        Mint {
            mint_authority: None.into(),
            supply: 1_000_000_000_000,
            decimals,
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
        rent_epoch: 0,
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
async fn atomic_panic_kill_switch_dual_verifies_3_delegates_in_one_tx_rejects_disagreement_and_verifies_finality()
{
    let wallet_kp = Keypair::new();
    let wallet = wallet_kp.pubkey();
    let delegate_a = Pubkey::new_unique();
    let delegate_b = Pubkey::new_unique();
    let delegate_c = Pubkey::new_unique();
    let mint = Pubkey::new_unique();
    let src1 = Pubkey::new_unique();
    let src2 = Pubkey::new_unique();
    let src3 = Pubkey::new_unique();
    let src_frozen = Pubkey::new_unique();
    let blockhash = Pubkey::new_unique().to_string();

    let mut accounts = load_spl_base_accounts();
    accounts.insert(mint, pack_mint(6));
    accounts.insert(
        wallet,
        Account {
            lamports: 5_000_000,
            owner: system_program::id(),
            ..Account::default()
        },
    );
    accounts.insert(delegate_a, Account::default());
    accounts.insert(delegate_b, Account::default());
    accounts.insert(delegate_c, Account::default());

    let acc1 = pack_token(mint, wallet, Some(delegate_a), 1_000_000_000, 1_000_000_000, false);
    let acc2 = pack_token(mint, wallet, Some(delegate_b), 1_000_000_000, 1_000_000_000, false);
    let acc3 = pack_token(mint, wallet, Some(delegate_c), 1_000_000_000, 1_000_000_000, false);
    let acc_frozen = pack_token(mint, wallet, Some(delegate_a), 500_000_000, 500_000_000, true);
    accounts.insert(src1, acc1.clone());
    accounts.insert(src2, acc2.clone());
    accounts.insert(src3, acc3.clone());
    accounts.insert(src_frozen, acc_frozen.clone());

    let revoked1 = pack_revoked_spl(&acc1);
    let revoked2 = pack_revoked_spl(&acc2);
    let revoked3 = pack_revoked_spl(&acc3);

    // Build verified SPL Token catalog entry from the real mainnet ELF.
    let spl_prog = spl::DelegateAdapter.protocol().program_id;
    let spl_pda = get_program_data_address(&spl_prog);
    let offset = UpgradeableLoaderState::size_of_programdata_metadata();
    let features_fixture: Value =
        serde_json::from_str(include_str!("fixtures/mainnet-features-response.json")).unwrap();
    let feature_entries = features_fixture["result"]["value"].as_array().unwrap().clone();
    let features = support::features(support::MAINNET_FEATURES, SLOT);
    let mut spl_ver = ProgramVersion {
        cluster: MAINNET_CLUSTER.into(),
        program_id: spl_prog,
        deployment: spl::LIVE_DEPLOYMENT.into(),
        version: spl::PROGRAM_VERSION.into(),
        executable: None,
        supported_from_slot: SLOT - 10,
        supported_until_slot_exclusive: SLOT + 100_000,
        schema: SchemaSource {
            uri: "https://docs.rs/spl-token-interface/3.0.0".into(),
            revision: "3.0.0".into(),
        },
        adapter: AdapterRef {
            protocol: "spl-token".into(),
            version: "0.1".into(),
            source: format!(
                "https://github.com/dakewamama/velon/blob/{SDK_REVISION}/sdk/src/spl.rs"
            ),
        },
        provenance: Provenance {
            source: "fixture:track2".into(),
            revision: "test".into(),
            evidence_reference: "fixture:track2".into(),
        },
    };
    support::attest_fixture(
        &mut spl_ver,
        &accounts[&spl_pda].data[offset..],
        SLOT,
        &features,
    );
    let catalog = Catalog::new(vec![spl_ver]).unwrap();

    let tamper_rpc_sim = Arc::new(AtomicBool::new(false));
    let post_finalized = Arc::new(AtomicBool::new(false));
    let stored_signed_b64: Arc<RwLock<Option<String>>> = Arc::new(RwLock::new(None));

    let rpc_accounts = Arc::new(accounts);
    let rpc_tamper = tamper_rpc_sim.clone();
    let rpc_fin = post_finalized.clone();
    let rpc_signed = stored_signed_b64.clone();
    let bh_clone = blockhash.clone();
    let r1 = revoked1.clone();
    let r2 = revoked2.clone();
    let r3 = revoked3.clone();

    let rpc_router = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            let base = rpc_accounts.clone();
            let tamper = rpc_tamper.clone();
            let finalized = rpc_fin.clone();
            let signed_slot = rpc_signed.clone();
            let feature_entries = feature_entries.clone();
            let bh = bh_clone.clone();
            let r1 = r1.clone();
            let r2 = r2.clone();
            let r3 = r3.clone();
            async move {
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or("");
                let is_fin = finalized.load(Ordering::SeqCst);
                let cur_slot = if is_fin { SLOT + 5 } else { SLOT };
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
                    "getTokenAccountsByOwner" => {
                        let filter_prog = req["params"][1]["programId"].as_str().unwrap_or("");
                        let list = if filter_prog == spl_token_interface::id().to_string() {
                            vec![
                                json!({ "pubkey": src1.to_string(), "account": ui_account_json(&base[&src1]) }),
                                json!({ "pubkey": src2.to_string(), "account": ui_account_json(&base[&src2]) }),
                                json!({ "pubkey": src3.to_string(), "account": ui_account_json(&base[&src3]) }),
                                json!({ "pubkey": src_frozen.to_string(), "account": ui_account_json(&base[&src_frozen]) }),
                            ]
                        } else {
                            Vec::new()
                        };
                        json!({ "context": { "slot": cur_slot }, "value": list })
                    }
                    "getMultipleAccounts" => {
                        let keys: Vec<Pubkey> = req["params"][0]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|k| k.as_str().unwrap().parse().unwrap())
                            .collect();
                        let vals: Vec<Value> = keys
                            .iter()
                            .map(|k| {
                                if *k == sysvar::clock::id() {
                                    let clk = Clock {
                                        slot: cur_slot,
                                        epoch_start_timestamp: TIMESTAMP - 1000,
                                        epoch: EPOCH,
                                        leader_schedule_epoch: EPOCH + 1,
                                        unix_timestamp: TIMESTAMP + if is_fin { 5 } else { 0 },
                                    };
                                    return ui_account_json(&Account {
                                        lamports: 1,
                                        data: bincode::serialize(&clk).unwrap(),
                                        owner: sysvar::id(),
                                        executable: false,
                                        rent_epoch: 0,
                                    });
                                }
                                if is_fin {
                                    if *k == src1 {
                                        return ui_account_json(&r1);
                                    }
                                    if *k == src2 {
                                        return ui_account_json(&r2);
                                    }
                                    if *k == src3 {
                                        return ui_account_json(&r3);
                                    }
                                }
                                base.get(k).map(ui_account_json).unwrap_or(Value::Null)
                            })
                            .collect();
                        json!({ "context": { "slot": cur_slot }, "value": vals })
                    }
                    "simulateTransaction" => {
                        let addrs: Vec<Pubkey> = req["params"][1]["accounts"]["addresses"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|k| k.as_str().unwrap().parse().unwrap())
                            .collect();
                        let should_tamper = tamper.load(Ordering::SeqCst);
                        let vals: Vec<Value> = addrs
                            .iter()
                            .map(|k| {
                                if *k == src1 {
                                    return ui_account_json(&r1);
                                }
                                if *k == src2 {
                                    // Tamper: leave delegate active on src2 when testing fail-closed!
                                    return ui_account_json(if should_tamper { &base[&src2] } else { &r2 });
                                }
                                if *k == src3 {
                                    return ui_account_json(&r3);
                                }
                                base.get(k).map(ui_account_json).unwrap_or(Value::Null)
                            })
                            .collect();
                        json!({
                            "context": { "slot": cur_slot },
                            "value": {
                                "err": null,
                                "accounts": vals,
                                "replacementBlockhash": {
                                    "blockhash": bh,
                                    "lastValidBlockHeight": 999999
                                }
                            }
                        })
                    }
                    "getTransaction" => {
                        let b64 = signed_slot.read().unwrap().clone().unwrap();
                        json!({
                            "slot": SLOT + 5,
                            "blockTime": TIMESTAMP + 5,
                            "transaction": [b64, "base64"],
                            "meta": {
                                "err": null,
                                "status": { "Ok": null },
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
                    other => panic!("unexpected rpc method: {other}"),
                };
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            }
        }),
    );

    let rpc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rpc_addr = rpc_listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(rpc_listener, rpc_router).await.unwrap() });

    let mint_str = mint.to_string();
    let cg_router = Router::new().route(
        "/onchain/networks/solana/tokens/multi/:addresses",
        get(move || {
            let m = mint_str.clone();
            async move {
                Json(json!({
                    "data": [{
                        "id": format!("solana_{m}"),
                        "type": "token",
                        "attributes": {
                            "address": m,
                            "name": "Panic Token",
                            "symbol": "PNC",
                            "decimals": 6,
                            "price_usd": "1.0",
                            "fdv_usd": "1000000",
                            "market_cap_usd": "1000000",
                            "total_reserve_in_usd": "500000"
                        }
                    }]
                }))
            }
        }),
    );
    let cg_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cg_addr = cg_listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(cg_listener, cg_router).await.unwrap() });

    let journal = Journal::open("sqlite::memory:").await.unwrap();
    let created = create_api_key(&journal, "panic-tenant", "pro", 120)
        .await
        .unwrap();
    let auth_header = format!("Bearer {}", created.api_key);
    let rpc_client = Arc::new(RpcClient::new_with_commitment(
        format!("http://{rpc_addr}"),
        CommitmentConfig::finalized(),
    ));
    let state = V1State::new(
        journal.clone(),
        rpc_client,
        FeatureCache::new(),
        catalog,
    )
    .with_market(MarketClient::new(MarketConfig {
        api_key: Some("cg-key".into()),
        tier: MarketTier::Pro,
        base_url: format!("http://{cg_addr}"),
        cache_ttl_s: 30,
        timeout_s: 5,
    }));
    let app = router_with_auth(state, AuthState::new(journal));

    // 1. Tampered RPC simulation where 1 of 3 accounts keeps its delegate -> strictly FAIL CLOSED (422)!
    tamper_rpc_sim.store(true, Ordering::SeqCst);
    let fail_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/actions/revoke/batch-prepare")
                .header("Authorization", &auth_header)
                .header("Content-Type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "wallet": wallet.to_string() })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fail_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // 2. Clean dual-verified batch prepare -> 1 single atomic transaction wiping all 3 delegates,
    //    skipping the 1 frozen account cleanly, with $3,000 eliminated nominal USD!
    tamper_rpc_sim.store(false, Ordering::SeqCst);
    let prep_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/actions/revoke/batch-prepare")
                .header("Authorization", &auth_header)
                .header("Content-Type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "wallet": wallet.to_string() })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prep_resp.status(), StatusCode::OK);
    let prep: BatchRevokePrepareResponse = serde_json::from_slice(
        &axum::body::to_bytes(prep_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(prep.transactions.len(), 1);
    assert_eq!(prep.total_revoked_count, 3);
    assert_eq!(prep.skipped_unrevocable.len(), 1);
    assert_eq!(prep.skipped_unrevocable[0].source, src_frozen.to_string());
    assert!(prep.transactions[0].execution_agreement);
    assert_eq!(prep.transactions[0].instruction_count, 3);
    assert_eq!(prep.transactions[0].changes.len(), 3);
    assert_eq!(prep.eliminated_nominal_usd, 3000.0);
    assert_eq!(prep.eliminated_realizable_drain_usd, 3000.0);

    // 3. Sign the exact single batch transaction with wallet_kp, mark finalized, and call batch-verify!
    let unsigned_bytes = STANDARD
        .decode(&prep.transactions[0].signing_transaction_base64)
        .unwrap();
    let mut tx: Transaction = bincode::deserialize(&unsigned_bytes).unwrap();
    tx.sign(&[&wallet_kp], tx.message.recent_blockhash);
    let signed_b64 = STANDARD.encode(bincode::serialize(&tx).unwrap());
    *stored_signed_b64.write().unwrap() = Some(signed_b64.clone());
    post_finalized.store(true, Ordering::SeqCst);

    let ver_resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/actions/revoke/batch-verify")
                .header("Authorization", &auth_header)
                .header("Content-Type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "wallet": wallet.to_string(),
                        "signed_transaction": signed_b64,
                        "sources": prep.transactions[0].sources,
                        "state_versions": prep.state_versions
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ver_resp.status(), StatusCode::OK);
    let verified: BatchRevokeVerifyResponse = serde_json::from_slice(
        &axum::body::to_bytes(ver_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(verified.all_delegates_cleared);
    assert_eq!(verified.removed_count, 3);
    assert_eq!(verified.finalized_slot, SLOT + 5);
    assert!(verified.verification_id.starts_with("bver_"));
}
