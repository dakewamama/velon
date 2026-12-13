use axum::{
    Json, Router,
    body::Body,
    http::{Request, StatusCode},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use cataloger::Catalog;
use catalyst_indexer::{
    Journal,
    auth::{AuthState, create_api_key},
    features::FeatureCache,
    firewall::{FirewallVerdict, SimulateTransactionResponse},
    market::{MarketClient, MarketConfig, MarketTier},
    ottersec::{OtterSecClient, OtterSecConfig},
    v1::{V1State, router_with_auth},
};
use catalyst_sdk::stake;
use serde_json::{Value, json};
use solana_account::Account;
use solana_clock::Clock;
use solana_commitment_config::CommitmentConfig;
use solana_loader_v3_interface::{get_program_data_address, state::UpgradeableLoaderState};
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_sdk_ids::{bpf_loader_upgradeable, system_program, sysvar};
use solana_transaction::{
    AccountMeta, Hash, Instruction, Message, Transaction,
    versioned::VersionedTransaction,
};
use spl_token_interface::state::{Account as TokenAccount, AccountState, Mint};
use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};
use tower::ServiceExt;

const MAINNET_CLUSTER: &str = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";
const SLOT: u64 = 454_547_887;
const EPOCH: u64 = 1052;
const TIMESTAMP: i64 = 1_800_000_000;

fn minimal_sbpf_v3_elf(tag: u8) -> Vec<u8> {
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
        0xb7, 0, 0, 0, tag, 0, 0, 0, 0xb7, 0, 0, 0, 0, 0, 0, 0, 0x95, 0, 0, 0, 0, 0, 0, 0,
    ]);
    elf
}

fn pack_token(
    mint: Pubkey,
    owner: Pubkey,
    delegate: Option<Pubkey>,
    amount: u64,
    delegated_amount: u64,
) -> Account {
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

fn pack_stake_v2(
    staker: Pubkey,
    withdrawer: Pubkey,
    custodian: Pubkey,
    lockup_ts: i64,
    delegated_lamports: u64,
) -> Account {
    let mut data = vec![0u8; stake::STAKE_ACCOUNT_SIZE];
    data[0..4].copy_from_slice(&2_u32.to_le_bytes());
    data[4..12].copy_from_slice(&2_282_880_u64.to_le_bytes());
    data[12..44].copy_from_slice(staker.as_ref());
    data[44..76].copy_from_slice(withdrawer.as_ref());
    data[76..84].copy_from_slice(&lockup_ts.to_le_bytes());
    data[84..92].copy_from_slice(&0_u64.to_le_bytes());
    data[92..124].copy_from_slice(custodian.as_ref());
    data[124..156].copy_from_slice(Pubkey::new_unique().as_ref());
    data[156..164].copy_from_slice(&delegated_lamports.to_le_bytes());
    data[164..172].copy_from_slice(&900_u64.to_le_bytes());
    data[172..180].copy_from_slice(&u64::MAX.to_le_bytes());
    Account {
        lamports: delegated_lamports + 2_282_880,
        data,
        owner: stake::PROGRAM_ID,
        executable: false,
        rent_epoch: 0,
    }
}

fn pack_alt(addresses: &[Pubkey]) -> Account {
    let mut data = vec![0u8; 56 + addresses.len() * 32];
    data[0..4].copy_from_slice(&1_u32.to_le_bytes());
    data[4..12].copy_from_slice(&u64::MAX.to_le_bytes());
    for (idx, addr) in addresses.iter().enumerate() {
        data[56 + idx * 32..56 + (idx + 1) * 32].copy_from_slice(addr.as_ref());
    }
    Account {
        lamports: 1_000_000,
        data,
        owner: solana_pubkey::pubkey!("AddressLookupTab1e1111111111111111111111111"),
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

fn make_program_pair(program: Pubkey, elf: &[u8], authority: Option<Pubkey>) -> [(Pubkey, Account); 2] {
    let pda = get_program_data_address(&program);
    let mut pda_data = bincode::serialize(&UpgradeableLoaderState::ProgramData {
        slot: SLOT - 100,
        upgrade_authority_address: authority,
    })
    .unwrap();
    pda_data.resize(UpgradeableLoaderState::size_of_programdata_metadata(), 0);
    pda_data.extend_from_slice(elf);
    [
        (
            program,
            Account {
                lamports: 1_141_440,
                data: bincode::serialize(&UpgradeableLoaderState::Program {
                    programdata_address: pda,
                })
                .unwrap(),
                owner: bpf_loader_upgradeable::id(),
                executable: true,
                rent_epoch: 0,
            },
        ),
        (
            pda,
            Account {
                lamports: 10_000_000,
                data: pda_data,
                owner: bpf_loader_upgradeable::id(),
                executable: false,
                rent_epoch: 0,
            },
        ),
    ]
}

#[tokio::test]
async fn pre_sign_firewall_blocks_cpi_drainers_bunker_weakening_hash_mismatch_and_handles_v0_alt() {
    let signer = Pubkey::new_unique();
    let attacker = Pubkey::new_unique();
    let delegate = Pubkey::new_unique();
    let mint = Pubkey::new_unique();
    let token_clean = Pubkey::new_unique();
    let token_with_del = Pubkey::new_unique();
    let stake_acc_key = Pubkey::new_unique();
    let pqc_custodian = Pubkey::new_unique();
    let router_verified = Pubkey::new_unique();
    let router_tampered = Pubkey::new_unique();
    let alt_key = Pubkey::new_unique();
    let nonce_key = Pubkey::new_unique();

    let elf_verified = minimal_sbpf_v3_elf(1);
    let elf_tampered = minimal_sbpf_v3_elf(2);
    let verified_hex = cataloger::executable::unpadded_elf_hash(&elf_verified)
        .strip_prefix("sha256:")
        .unwrap()
        .to_owned();
    let stale_hex = cataloger::executable::unpadded_elf_hash(&minimal_sbpf_v3_elf(9))
        .strip_prefix("sha256:")
        .unwrap()
        .to_owned();

    let clock = Clock {
        slot: SLOT,
        epoch_start_timestamp: TIMESTAMP - 1000,
        epoch: EPOCH,
        leader_schedule_epoch: EPOCH + 1,
        unix_timestamp: TIMESTAMP,
    };
    let clock_acc = Account {
        lamports: 1,
        data: bincode::serialize(&clock).unwrap(),
        owner: sysvar::id(),
        executable: false,
        rent_epoch: 0,
    };

    let mut base_accounts: BTreeMap<Pubkey, Account> = BTreeMap::new();
    base_accounts.insert(sysvar::clock::id(), clock_acc);
    base_accounts.insert(
        signer,
        Account {
            lamports: 10_000_000_000,
            owner: system_program::id(),
            ..Account::default()
        },
    );
    base_accounts.insert(mint, pack_mint(6));
    // Clean token account (1,000 tokens held, no delegate)
    base_accounts.insert(
        token_clean,
        pack_token(mint, signer, None, 1_000_000_000, 0),
    );
    // Token account with an existing delegate (for clean revoke test)
    base_accounts.insert(
        token_with_del,
        pack_token(mint, signer, Some(delegate), 500_000_000, 500_000_000),
    );
    // Intact Quantum Bunker Mode stake account (Squads/program custodian, lockup +60 days)
    base_accounts.insert(
        pqc_custodian,
        Account {
            lamports: 1_000_000,
            data: vec![1; 64],
            owner: catalyst_sdk::squads::PROGRAM_ID,
            executable: false,
            rent_epoch: 0,
        },
    );
    base_accounts.insert(
        stake_acc_key,
        pack_stake_v2(
            signer,
            signer,
            pqc_custodian,
            TIMESTAMP + 60 * 24 * 60 * 60,
            500_000_000_000,
        ),
    );
    base_accounts.insert(alt_key, pack_alt(&[token_clean, nonce_key]));
    for (k, a) in make_program_pair(router_verified, &elf_verified, None) {
        base_accounts.insert(k, a);
    }
    for (k, a) in make_program_pair(router_tampered, &elf_tampered, Some(attacker)) {
        base_accounts.insert(k, a);
    }

    // Shared mutable post-simulation override map so each scenario tests exact simulated post-state bytes.
    let sim_overrides: Arc<RwLock<BTreeMap<Pubkey, Account>>> =
        Arc::new(RwLock::new(BTreeMap::new()));
    let features_fixture: Value =
        serde_json::from_str(include_str!("fixtures/mainnet-features-response.json")).unwrap();
    let feature_entries = features_fixture["result"]["value"].as_array().unwrap().clone();

    let rpc_base = Arc::new(base_accounts);
    let rpc_over = sim_overrides.clone();
    let rpc_router = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            let base = rpc_base.clone();
            let overrides = rpc_over.clone();
            let feature_entries = feature_entries.clone();
            async move {
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or("");
                let result = match method {
                    "getGenesisHash" => json!(MAINNET_CLUSTER),
                    "getEpochInfo" => json!({
                        "absoluteSlot": SLOT,
                        "blockHeight": SLOT,
                        "epoch": EPOCH,
                        "slotIndex": 100,
                        "slotsInEpoch": 432000,
                        "transactionCount": 1
                    }),
                    "getProgramAccounts" => json!({
                        "context": { "slot": SLOT },
                        "value": feature_entries
                    }),
                    "getMultipleAccounts" => {
                        let keys: Vec<Pubkey> = req["params"][0]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|k| k.as_str().unwrap().parse().unwrap())
                            .collect();
                        let vals: Vec<Value> = keys
                            .iter()
                            .map(|k| base.get(k).map(ui_account_json).unwrap_or(Value::Null))
                            .collect();
                        json!({ "context": { "slot": SLOT }, "value": vals })
                    }
                    "simulateTransaction" => {
                        let addrs: Vec<Pubkey> = req["params"][1]["accounts"]["addresses"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|k| k.as_str().unwrap().parse().unwrap())
                            .collect();
                        let ov = overrides.read().unwrap();
                        let vals: Vec<Value> = addrs
                            .iter()
                            .map(|k| {
                                ov.get(k)
                                    .or_else(|| base.get(k))
                                    .map(ui_account_json)
                                    .unwrap_or(Value::Null)
                            })
                            .collect();
                        json!({
                            "context": { "slot": SLOT },
                            "value": { "err": null, "accounts": vals }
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
                            "name": "Longtail Meme",
                            "symbol": "LTME",
                            "decimals": 6,
                            "price_usd": "5.0",
                            "fdv_usd": "5000000",
                            "market_cap_usd": null,
                            "total_reserve_in_usd": "4000",
                            "volume_usd": { "h24": "90000" },
                            "launchpad_details": { "graduation_percentage": 70, "completed": false }
                        },
                        "relationships": {
                            "top_pools": { "data": [{ "id": "solana_pool_ltme", "type": "pool" }] }
                        }
                    }],
                    "included": [{
                        "id": "solana_pool_ltme",
                        "type": "pool",
                        "attributes": { "price_change_percentage": { "h24": "95.0" } }
                    }]
                }))
            }
        }),
    );
    let cg_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cg_addr = cg_listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(cg_listener, cg_router).await.unwrap() });

    let rv_str = router_verified.to_string();
    let rt_str = router_tampered.to_string();
    let osec_router = Router::new().route(
        "/status/:program_id",
        get(move |axum::extract::Path(pid): axum::extract::Path<String>| {
            let rv = rv_str.clone();
            let rt = rt_str.clone();
            let vh = verified_hex.clone();
            let sh = stale_hex.clone();
            async move {
                if pid == rv {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "is_verified": true,
                            "on_chain_hash": vh,
                            "executable_hash": vh,
                            "repo_url": "https://github.com/velon/verified-router",
                            "commit": "1111111111111111111111111111111111111111",
                            "lib_name": "verified_router"
                        })),
                    )
                } else if pid == rt {
                    (
                        StatusCode::OK,
                        Json(json!({
                            "is_verified": true,
                            "on_chain_hash": sh,
                            "executable_hash": sh,
                            "repo_url": "https://github.com/velon/tampered-router",
                            "commit": "2222222222222222222222222222222222222222",
                            "lib_name": "tampered_router"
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
    let created = create_api_key(&journal, "fw-tenant", "pro", 120).await.unwrap();
    let auth_header = format!("Bearer {}", created.api_key);
    let rpc_client = Arc::new(RpcClient::new_with_commitment(
        format!("http://{rpc_addr}"),
        CommitmentConfig::finalized(),
    ));
    let state = V1State::new(
        journal.clone(),
        rpc_client.clone(),
        FeatureCache::new(),
        Catalog::new(Vec::new()).unwrap(),
    )
    .with_market(MarketClient::new(MarketConfig {
        api_key: Some("cg-key".into()),
        tier: MarketTier::Pro,
        base_url: format!("http://{cg_addr}"),
        cache_ttl_s: 30,
        timeout_s: 5,
    }))
    .with_ottersec(OtterSecClient::new(OtterSecConfig {
        base_url: Some(format!("http://{osec_addr}")),
        cache_ttl_s: 300,
        timeout_s: 5,
        mainnet_only: true,
    }));
    let app = router_with_auth(state, AuthState::new(journal.clone()));

    let call_fw = |app: Router, tx: VersionedTransaction, policy: Value| {
        let auth = auth_header.clone();
        let signer_s = signer.to_string();
        async move {
            let b64 = STANDARD.encode(bincode::serialize(&tx).unwrap());
            let resp = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/transactions/simulate")
                        .header("Authorization", auth)
                        .header("Content-Type", "application/json")
                        .body(Body::from(
                            serde_json::to_vec(&json!({
                                "transaction_base64": b64,
                                "signer": signer_s,
                                "policy": policy
                            }))
                            .unwrap(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice::<SimulateTransactionResponse>(&bytes).unwrap()
        }
    };

    // 1. Clean SPL Revoke -> ALLOW with Removed authority diff!
    {
        let mut ov = sim_overrides.write().unwrap();
        ov.clear();
        ov.insert(token_with_del, pack_token(mint, signer, None, 500_000_000, 0));
    }
    let revoke_ix = spl_token_interface::instruction::revoke(
        &spl_token_interface::id(),
        &token_with_del,
        &signer,
        &[],
    )
    .unwrap();
    let revoke_tx = VersionedTransaction::from(Transaction::new_unsigned(Message::new_with_blockhash(
        &[revoke_ix],
        Some(&signer),
        &Hash::default(),
    )));
    let res1 = call_fw(app.clone(), revoke_tx, json!({})).await;
    assert_eq!(res1.verdict, FirewallVerdict::Allow);
    assert_eq!(res1.authority_changes.len(), 1);
    assert_eq!(res1.authority_changes[0].kind, "removed");
    assert_eq!(res1.delta_usd_exposure.total_added_nominal_usd, 0.0);

    // 2. Hidden CPI Approve inside verified router granting 1,000 LTME ($5,000 nominal, $2,000 realizable):
    //    - Blocked when max_new_usd_exposure = 1000
    //    - Warned when max_new_usd_exposure = 10000
    {
        let mut ov = sim_overrides.write().unwrap();
        ov.clear();
        ov.insert(
            token_clean,
            pack_token(mint, signer, Some(attacker), 1_000_000_000, 1_000_000_000),
        );
    }
    let opaque_ix = Instruction {
        program_id: router_verified,
        accounts: vec![
            AccountMeta::new(signer, true),
            AccountMeta::new(token_clean, false),
        ],
        data: vec![0xaa, 0xbb, 0xcc],
    };
    let cpi_tx = VersionedTransaction::from(Transaction::new_unsigned(Message::new_with_blockhash(
        &[opaque_ix],
        Some(&signer),
        &Hash::default(),
    )));
    let res2_block = call_fw(app.clone(), cpi_tx.clone(), json!({ "max_new_usd_exposure": 1000.0 })).await;
    assert_eq!(res2_block.verdict, FirewallVerdict::Block);
    assert_eq!(res2_block.delta_usd_exposure.total_added_nominal_usd, 5000.0);
    assert_eq!(res2_block.delta_usd_exposure.total_added_realizable_drain_usd, 2000.0);
    assert!(res2_block.findings.iter().any(|f| f.code == "max_new_usd_exposure_exceeded"));
    assert_eq!(res2_block.authority_changes[0].kind, "added");
    assert!(res2_block.authority_changes[0].market_risk_flags.contains(&"illiquid_pool".to_owned()));
    assert!(res2_block.authority_changes[0].market_risk_flags.contains(&"ungraduated_bonding_curve".to_owned()));
    let rv_check = res2_block
        .program_verifications
        .iter()
        .find(|p| p.program_id == router_verified.to_string())
        .unwrap();
    assert_eq!(rv_check.attestation.as_ref().unwrap().status, "verified");

    let res2_warn = call_fw(app.clone(), cpi_tx, json!({ "max_new_usd_exposure": 10000.0 })).await;
    assert_eq!(res2_warn.verdict, FirewallVerdict::Warn);

    // 3. CPI-hidden Token::SetAuthority(AccountOwner) takeover -> BLOCK!
    {
        let mut ov = sim_overrides.write().unwrap();
        ov.clear();
        ov.insert(
            token_clean,
            pack_token(mint, attacker, None, 1_000_000_000, 0),
        );
    }
    let takeover_tx = VersionedTransaction::from(Transaction::new_unsigned(Message::new_with_blockhash(
        &[Instruction {
            program_id: router_verified,
            accounts: vec![
                AccountMeta::new(signer, true),
                AccountMeta::new(token_clean, false),
            ],
            data: vec![0x01],
        }],
        Some(&signer),
        &Hash::default(),
    )));
    let res3 = call_fw(app.clone(), takeover_tx, json!({})).await;
    assert_eq!(res3.verdict, FirewallVerdict::Block);
    assert!(res3.findings.iter().any(|f| f.code == "cpi_token_owner_takeover"));

    // 4. Native Stake SetLockup weakening Quantum Bunker Mode (Intact -> WeakCustodian) -> BLOCK!
    {
        let mut ov = sim_overrides.write().unwrap();
        ov.clear();
        ov.insert(
            stake_acc_key,
            pack_stake_v2(
                signer,
                signer,
                signer, // weak custodian == withdrawer!
                TIMESTAMP + 60 * 24 * 60 * 60,
                500_000_000_000,
            ),
        );
    }
    let mut set_lockup_data = Vec::new();
    set_lockup_data.extend_from_slice(&6_u32.to_le_bytes());
    let stake_tx = VersionedTransaction::from(Transaction::new_unsigned(Message::new_with_blockhash(
        &[Instruction {
            program_id: stake::PROGRAM_ID,
            accounts: vec![
                AccountMeta::new(stake_acc_key, false),
                AccountMeta::new_readonly(signer, true),
            ],
            data: set_lockup_data,
        }],
        Some(&signer),
        &Hash::default(),
    )));
    let res4 = call_fw(app.clone(), stake_tx, json!({})).await;
    assert_eq!(res4.verdict, FirewallVerdict::Block);
    assert_eq!(res4.bunker_posture_changes.len(), 1);
    assert_eq!(res4.bunker_posture_changes[0].before_posture, "intact");
    assert_eq!(res4.bunker_posture_changes[0].after_posture, "weak_custodian");
    assert!(res4.bunker_posture_changes[0].weakened);

    // 5. Versioned V0 transaction with ALT + Durable Nonce -> resolves ALT cleanly and respects policy!
    {
        let mut ov = sim_overrides.write().unwrap();
        ov.clear();
    }
    let mut advance_nonce_data = Vec::new();
    advance_nonce_data.extend_from_slice(&4_u32.to_le_bytes());
    // Construct canonical Solana V0 wire bytes directly:
    // [1 sig (64 zero bytes)] [0x80 v0 prefix] [header: 1, 0, 1] [2 static keys: signer, system_program]
    // [32-byte blockhash] [1 ix: prog=1, accs=[3, 0], data=advance_nonce] [1 ALT: alt_key, w=[0, 1], r=[]]
    let mut v0_wire = Vec::new();
    v0_wire.push(1); // compact-u16: 1 signature
    v0_wire.extend_from_slice(&[0u8; 64]);
    v0_wire.push(0x80); // V0 message prefix
    v0_wire.extend_from_slice(&[1, 0, 1]); // MessageHeader
    v0_wire.push(2); // 2 static keys
    v0_wire.extend_from_slice(signer.as_ref());
    v0_wire.extend_from_slice(system_program::id().as_ref());
    v0_wire.extend_from_slice(&[0u8; 32]); // recent_blockhash
    v0_wire.push(1); // 1 instruction
    v0_wire.push(1); // program_id_index = 1 (system_program)
    v0_wire.push(2); // 2 accounts
    v0_wire.extend_from_slice(&[3, 0]); // index 3 is nonce_key from ALT writable_indexes [0, 1]
    v0_wire.push(advance_nonce_data.len() as u8);
    v0_wire.extend_from_slice(&advance_nonce_data);
    v0_wire.push(1); // 1 address table lookup
    v0_wire.extend_from_slice(alt_key.as_ref());
    v0_wire.push(2); // 2 writable indexes
    v0_wire.extend_from_slice(&[0, 1]);
    v0_wire.push(0); // 0 readonly indexes
    let v0_tx: VersionedTransaction = bincode::deserialize(&v0_wire).unwrap();
    let res5_warn = call_fw(app.clone(), v0_tx.clone(), json!({ "block_durable_nonce": false })).await;
    assert_eq!(res5_warn.message_version, "v0");
    assert_eq!(res5_warn.verdict, FirewallVerdict::Warn);
    assert!(res5_warn.findings.iter().any(|f| f.code == "durable_nonce_detected"));

    let res5_block = call_fw(app.clone(), v0_tx, json!({ "block_durable_nonce": true })).await;
    assert_eq!(res5_block.verdict, FirewallVerdict::Block);

    // 6. Invoked program whose live ELF mismatches OtterSec verified hash -> unconditional BLOCK!
    let tampered_tx = VersionedTransaction::from(Transaction::new_unsigned(Message::new_with_blockhash(
        &[Instruction {
            program_id: router_tampered,
            accounts: vec![AccountMeta::new(signer, true)],
            data: vec![0x00],
        }],
        Some(&signer),
        &Hash::default(),
    )));
    let res6 = call_fw(app.clone(), tampered_tx, json!({})).await;
    assert_eq!(res6.verdict, FirewallVerdict::Block);
    assert!(res6.findings.iter().any(|f| f.code == "program_attestation_mismatch"));

    // 7. CoinGecko unavailable graceful degradation -> firewall still runs cleanly!
    let nocg_state = V1State::new(
        journal.clone(),
        rpc_client,
        FeatureCache::new(),
        Catalog::new(Vec::new()).unwrap(),
    )
    .with_market(MarketClient::new(MarketConfig {
        api_key: None,
        tier: MarketTier::Pro,
        base_url: "http://127.0.0.1:1".into(),
        cache_ttl_s: 30,
        timeout_s: 1,
    }));
    let nocg_app = router_with_auth(nocg_state, AuthState::new(journal));
    {
        let mut ov = sim_overrides.write().unwrap();
        ov.clear();
        ov.insert(token_clean, pack_token(mint, attacker, None, 1_000_000_000, 0));
    }
    let res7 = call_fw(
        nocg_app,
        VersionedTransaction::from(Transaction::new_unsigned(Message::new_with_blockhash(
            &[Instruction {
                program_id: router_verified,
                accounts: vec![
                    AccountMeta::new(signer, true),
                    AccountMeta::new(token_clean, false),
                ],
                data: vec![0x01],
            }],
            Some(&signer),
            &Hash::default(),
        ))),
        json!({}),
    )
    .await;
    assert_eq!(res7.market_status, "unavailable");
    assert_eq!(res7.verdict, FirewallVerdict::Block);
    assert!(res7.findings.iter().any(|f| f.code == "cpi_token_owner_takeover"));
}
