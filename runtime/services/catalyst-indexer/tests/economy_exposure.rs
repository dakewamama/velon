use axum::{
    Json, Router,
    body::Body,
    extract::Query,
    http::{HeaderMap, Request, StatusCode},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use cataloger::{AdapterRef, Catalog, ProgramVersion, Provenance, SchemaSource};
use catalyst_indexer::{
    Journal, SDK_REVISION,
    auth::{AuthState, create_api_key},
    features::FeatureCache,
    market::{MarketClient, MarketConfig, MarketTier, WRAPPED_SOL_MINT},
    rpc::WalletInspection,
    v1::{
        MonitorAlertView, MonitorView, PrepareRevokeResponse, V1State, poll_all_monitors_once,
        router_with_auth, sign_webhook_payload,
    },
};
use catalyst_sdk::{Adapter, spl, stake};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use solana_account::Account;
use solana_account_decoder_client_types::UiAccount;
use solana_clock::Clock;
use solana_commitment_config::CommitmentConfig;
use solana_loader_v3_interface::{get_program_data_address, state::UpgradeableLoaderState};
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_sdk_ids::{bpf_loader_upgradeable, sysvar};
use spl_token_interface::state::{Account as TokenAccount, AccountState, Mint};
use std::{
    collections::{BTreeMap, HashMap},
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
const EPOCH: u64 = 1_052;
const TIMESTAMP: i64 = 1_800_000_000;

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
        rent_epoch: u64::MAX,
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
        rent_epoch: u64::MAX,
    }
}

fn pack_stake_v2(staker: Pubkey, withdrawer: Pubkey, delegated_lamports: u64) -> Account {
    let mut data = vec![0u8; stake::STAKE_ACCOUNT_SIZE];
    data[0..4].copy_from_slice(&2_u32.to_le_bytes());
    data[4..12].copy_from_slice(&2_282_880_u64.to_le_bytes());
    data[12..44].copy_from_slice(staker.as_ref());
    data[44..76].copy_from_slice(withdrawer.as_ref());
    data[124..156].copy_from_slice(Pubkey::new_unique().as_ref());
    data[156..164].copy_from_slice(&delegated_lamports.to_le_bytes());
    data[164..172].copy_from_slice(&900_u64.to_le_bytes());
    data[172..180].copy_from_slice(&u64::MAX.to_le_bytes());
    Account {
        lamports: delegated_lamports + 2_282_880,
        data,
        owner: stake::PROGRAM_ID,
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
async fn coingecko_batching_respects_pro_50_demo_30_headers_fallbacks_and_token_info() {
    let batch_sizes: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_headers: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let bs = batch_sizes.clone();
    let sh = seen_headers.clone();
    let mock_cg = Router::new()
        .route(
            "/onchain/networks/solana/tokens/multi/:addresses",
            get(move |headers: HeaderMap, axum::extract::Path(addresses): axum::extract::Path<String>| {
                let bs = bs.clone();
                let sh = sh.clone();
                async move {
                    if headers.contains_key("x-cg-pro-api-key") {
                        sh.lock().unwrap().push("x-cg-pro-api-key".into());
                    }
                    if headers.contains_key("x-cg-demo-api-key") {
                        sh.lock().unwrap().push("x-cg-demo-api-key".into());
                    }
                    let mints: Vec<&str> = addresses.split(',').collect();
                    bs.lock().unwrap().push(mints.len());
                    let data: Vec<Value> = mints
                        .iter()
                        .filter(|m| **m != WRAPPED_SOL_MINT && !m.starts_with("fallback_"))
                        .map(|m| {
                            json!({
                                "id": format!("solana_{m}"),
                                "type": "token",
                                "attributes": {
                                    "address": m,
                                    "name": format!("Token {m}"),
                                    "symbol": "LONGTAIL",
                                    "decimals": 6,
                                    "price_usd": "1.25",
                                    "fdv_usd": "1250000",
                                    "market_cap_usd": "1250000",
                                    "total_reserve_in_usd": "50000",
                                    "volume_usd": { "h24": "12000" },
                                    "coingecko_coin_id": null,
                                    "launchpad_details": { "graduation_percentage": 100, "completed": true }
                                },
                                "relationships": {
                                    "top_pools": { "data": [{ "id": format!("solana_pool_{m}"), "type": "pool" }] }
                                }
                            })
                        })
                        .collect();
                    let included: Vec<Value> = mints
                        .iter()
                        .filter(|m| **m != WRAPPED_SOL_MINT && !m.starts_with("fallback_"))
                        .map(|m| {
                            json!({
                                "id": format!("solana_pool_{m}"),
                                "type": "pool",
                                "attributes": {
                                    "price_change_percentage": { "h24": "12.5" }
                                }
                            })
                        })
                        .collect();
                    Json(json!({ "data": data, "included": included }))
                }
            }),
        )
        .route(
            "/onchain/simple/networks/solana/token_price/:addresses",
            get(|axum::extract::Path(addresses): axum::extract::Path<String>| async move {
                let mut prices = serde_json::Map::new();
                let mut changes = serde_json::Map::new();
                let mut reserves = serde_json::Map::new();
                for m in addresses.split(',') {
                    if m.starts_with("fallback_") {
                        prices.insert(m.into(), json!("0.42"));
                        changes.insert(m.into(), json!("88.5"));
                        reserves.insert(m.into(), json!("4000"));
                    }
                }
                Json(json!({
                    "data": {
                        "id": "simple",
                        "type": "simple_token_price",
                        "attributes": {
                            "token_prices": prices,
                            "h24_price_change_percentage": changes,
                            "total_reserve_in_usd": reserves
                        }
                    }
                }))
            }),
        )
        .route(
            "/simple/price",
            get(|Query(_q): Query<HashMap<String, String>>| async move {
                Json(json!({
                    "solana": {
                        "usd": 200.0,
                        "usd_market_cap": 100000000000.0,
                        "usd_24h_vol": 4000000000.0,
                        "usd_24h_change": 4.2
                    }
                }))
            }),
        )
        .route(
            "/onchain/networks/solana/tokens/:address/info",
            get(|axum::extract::Path(address): axum::extract::Path<String>| async move {
                Json(json!({
                    "data": {
                        "id": format!("solana_{address}"),
                        "type": "token",
                        "attributes": {
                            "address": address,
                            "symbol": "LONGTAIL",
                            "name": "Long Tail Token",
                            "coingecko_coin_id": "long-tail",
                            "gt_score": 84.5,
                            "gt_verified": true,
                            "holders": { "count": 4200 },
                            "mint_authority": "no",
                            "freeze_authority": "no",
                            "is_honeypot": false,
                            "launchpad_details": { "completed": true }
                        }
                    }
                }))
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, mock_cg).await.unwrap() });

    let journal = Journal::open("sqlite::memory:").await.unwrap();
    let mut mints: Vec<String> = (0..63).map(|i| format!("mint_{i:03}")).collect();
    mints.push("fallback_longtail".into());
    mints.push(WRAPPED_SOL_MINT.into());
    assert_eq!(mints.len(), 65);

    // 1. Pro tier chunks 65 mints into 50 + 15 and sends x-cg-pro-api-key.
    let pro_client = MarketClient::new(MarketConfig {
        api_key: Some("cg-pro-secret".into()),
        tier: MarketTier::Pro,
        base_url: format!("http://{addr}"),
        cache_ttl_s: 30,
        timeout_s: 5,
    });
    let pro_res = pro_client.fetch_tokens(&journal, &mints).await;
    assert_eq!(pro_res.status, "live");
    assert_eq!(pro_res.tokens.len(), 65);
    assert_eq!(pro_res.tokens["fallback_longtail"].price_usd, Some(0.42));
    assert_eq!(pro_res.tokens[WRAPPED_SOL_MINT].price_usd, Some(200.0));
    {
        let mut sizes = batch_sizes.lock().unwrap().clone();
        sizes.sort();
        assert_eq!(sizes, vec![15, 50]);
        assert!(seen_headers.lock().unwrap().iter().all(|h| h == "x-cg-pro-api-key"));
    }

    // Second call hits cache with zero upstream calls!
    batch_sizes.lock().unwrap().clear();
    let cached_res = pro_client.fetch_tokens(&journal, &mints).await;
    assert_eq!(cached_res.status, "cached");
    assert!(batch_sizes.lock().unwrap().is_empty());

    // Token info analytics updates gt_score in SQLite cache.
    let info = pro_client
        .fetch_token_info(&journal, "mint_001")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info.gt_score, Some(84.5));
    assert_eq!(info.holders_count, Some(4200));

    // 2. Demo tier chunks 65 mints into 30 + 30 + 5 and sends x-cg-demo-api-key.
    let journal_demo = Journal::open("sqlite::memory:").await.unwrap();
    batch_sizes.lock().unwrap().clear();
    seen_headers.lock().unwrap().clear();
    let demo_client = MarketClient::new(MarketConfig {
        api_key: Some("cg-demo-secret".into()),
        tier: MarketTier::Demo,
        base_url: format!("http://{addr}"),
        cache_ttl_s: 30,
        timeout_s: 5,
    });
    let demo_res = demo_client.fetch_tokens(&journal_demo, &mints).await;
    assert_eq!(demo_res.status, "live");
    assert_eq!(demo_res.tokens.len(), 65);
    {
        let mut sizes = batch_sizes.lock().unwrap().clone();
        sizes.sort();
        assert_eq!(sizes, vec![5, 30, 30]);
        assert!(seen_headers.lock().unwrap().iter().all(|h| h == "x-cg-demo-api-key"));
    }
}

#[tokio::test]
async fn economy_exposure_determinism_degradation_and_usd_threshold_kill_switch_policies() {
    let owner = Pubkey::new_unique();
    let delegate = Pubkey::new_unique();
    let mint_pump = Pubkey::new_unique();
    let mint_unpriced = Pubkey::new_unique();
    let src_pump = Pubkey::new_unique();
    let src_unpriced = Pubkey::new_unique();
    let stake_addr = Pubkey::new_unique();

    let mut accounts = load_spl_base_accounts();
    accounts.insert(mint_pump, pack_mint(6));
    accounts.insert(mint_unpriced, pack_mint(6));
    // 100 tokens held, 80 delegated (80_000_000 base units @ 6 decimals)
    accounts.insert(
        src_pump,
        pack_token(mint_pump, owner, Some(delegate), 100_000_000, 80_000_000),
    );
    accounts.insert(
        src_unpriced,
        pack_token(mint_unpriced, owner, Some(delegate), 50_000_000, 50_000_000),
    );
    accounts.insert(
        owner,
        Account {
            lamports: 5_000_000,
            ..Account::default()
        },
    );
    accounts.insert(delegate, Account::default());

    // Add StakeAccount (500 SOL = 500_000_000_000 lamports) and Stake Core BPF catalog entry.
    let stake_acc = pack_stake_v2(owner, owner, 500_000_000_000);
    let stake_pda = get_program_data_address(&stake::PROGRAM_ID);
    let stake_elf = minimal_sbpf_v3_elf();
    let mut stake_pda_data = bincode::serialize(&UpgradeableLoaderState::ProgramData {
        slot: 355_536_000,
        upgrade_authority_address: None,
    })
    .unwrap();
    stake_pda_data.resize(UpgradeableLoaderState::size_of_programdata_metadata(), 0);
    stake_pda_data.extend_from_slice(&stake_elf);
    accounts.insert(stake_addr, stake_acc.clone());
    accounts.insert(
        stake::PROGRAM_ID,
        Account {
            lamports: 1_141_440,
            data: bincode::serialize(&UpgradeableLoaderState::Program {
                programdata_address: stake_pda,
            })
            .unwrap(),
            owner: bpf_loader_upgradeable::id(),
            executable: true,
            rent_epoch: u64::MAX,
        },
    );
    accounts.insert(
        stake_pda,
        Account {
            lamports: 10_000_000,
            data: stake_pda_data,
            owner: bpf_loader_upgradeable::id(),
            executable: false,
            rent_epoch: u64::MAX,
        },
    );

    let spl_prog = spl::DelegateAdapter.protocol().program_id;
    let spl_pda = get_program_data_address(&spl_prog);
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
            source: format!("https://github.com/dakewamama/velon/blob/{SDK_REVISION}/sdk/src/spl.rs"),
        },
        provenance: Provenance {
            source: "fixture:economy".into(),
            revision: "test".into(),
            evidence_reference: "fixture:economy".into(),
        },
    };
    support::attest_fixture(
        &mut spl_ver,
        &accounts[&spl_pda].data[UpgradeableLoaderState::size_of_programdata_metadata()..],
        SLOT,
        &features,
    );
    let mut stake_ver = ProgramVersion {
        cluster: MAINNET_CLUSTER.into(),
        program_id: stake::PROGRAM_ID,
        deployment: format!("solana:loader-v3:{stake_pda}:355536000"),
        version: format!("sha256:{:x}", Sha256::digest(&stake_elf)),
        executable: None,
        supported_from_slot: SLOT - 10,
        supported_until_slot_exclusive: SLOT + 100_000,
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
            source: "fixture:economy-stake".into(),
            revision: "test".into(),
            evidence_reference: "fixture:economy-stake".into(),
        },
    };
    support::attest_fixture(&mut stake_ver, &stake_elf, SLOT, &features);
    let catalog = Catalog::new(vec![spl_ver, stake_ver]).unwrap();

    // Prepare exact SPL-revoked state for revoke prepare proof while CoinGecko is down!
    let mut revoked_pump = accounts[&src_pump].clone();
    revoked_pump.data[72..76].fill(0);
    revoked_pump.data[121..129].fill(0);

    let clock_template = accounts[&sysvar::clock::id()].clone();
    let clock_base: Clock = bincode::deserialize(&clock_template.data).unwrap();
    let accounts_arc = Arc::new(accounts);
    let revoked_arc = Arc::new(revoked_pump);
    let features_val = support::feature_response(support::MAINNET_FEATURES);

    let accounts_srv = accounts_arc.clone();
    let revoked_srv = revoked_arc.clone();
    let mock_rpc = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            let accounts_srv = accounts_srv.clone();
            let revoked_srv = revoked_srv.clone();
            let features_val = features_val.clone();
            let clock_base = clock_base.clone();
            let clock_template = clock_template.clone();
            async move {
                let id = req["id"].clone();
                let method = req["method"].as_str().unwrap_or_default();
                let result = match method {
                    "getGenesisHash" => json!(MAINNET_CLUSTER),
                    "getSlot" => json!(SLOT),
                    "getEpochInfo" => json!({
                        "absoluteSlot": SLOT,
                        "blockHeight": SLOT,
                        "epoch": EPOCH,
                        "slotIndex": 100,
                        "slotsInEpoch": 432000,
                        "transactionCount": 1
                    }),
                    "getTokenAccountsByOwner" => {
                        let program = req["params"][1]["programId"].as_str().unwrap_or_default();
                        let list = if program == spl_token_interface::id().to_string() {
                            json!([
                                { "pubkey": src_pump.to_string(), "account": ui_account_json(&accounts_srv[&src_pump]) },
                                { "pubkey": src_unpriced.to_string(), "account": ui_account_json(&accounts_srv[&src_unpriced]) }
                            ])
                        } else {
                            json!([])
                        };
                        json!({ "context": { "slot": SLOT }, "value": list })
                    }
                    "getProgramAccounts" => {
                        let prog = req["params"][0].as_str().unwrap_or_default();
                        if prog == solana_sdk_ids::feature::id().to_string() {
                            let mut v = features_val.clone();
                            v["context"]["slot"] = json!(SLOT);
                            v
                        } else if prog == stake::PROGRAM_ID.to_string() {
                            json!([
                                { "pubkey": stake_addr.to_string(), "account": ui_account_json(&accounts_srv[&stake_addr]) }
                            ])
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
                                    let mut c = clock_base.clone();
                                    c.slot = SLOT;
                                    c.epoch = EPOCH;
                                    c.unix_timestamp = TIMESTAMP;
                                    ui_account_json(&Account {
                                        data: bincode::serialize(&c).unwrap(),
                                        ..clock_template.clone()
                                    })
                                } else {
                                    accounts_srv.get(&pk).map(ui_account_json).unwrap_or(Value::Null)
                                }
                            })
                            .collect();
                        json!({ "context": { "slot": SLOT }, "value": values })
                    }
                    "simulateTransaction" => {
                        let addrs = req["params"][1]["accounts"]["addresses"].as_array().unwrap();
                        let sim_accs: Vec<Value> = addrs
                            .iter()
                            .map(|a| {
                                let pk: Pubkey = a.as_str().unwrap().parse().unwrap();
                                if pk == src_pump {
                                    ui_account_json(&revoked_srv)
                                } else if pk == sysvar::clock::id() {
                                    let mut c = clock_base.clone();
                                    c.slot = SLOT;
                                    c.epoch = EPOCH;
                                    c.unix_timestamp = TIMESTAMP;
                                    ui_account_json(&Account {
                                        data: bincode::serialize(&c).unwrap(),
                                        ..clock_template.clone()
                                    })
                                } else {
                                    accounts_srv.get(&pk).map(ui_account_json).unwrap_or(Value::Null)
                                }
                            })
                            .collect();
                        json!({
                            "context": { "slot": SLOT },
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
                    other => panic!("unexpected RPC method {other}"),
                };
                Json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            }
        }),
    );

    let rpc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rpc_addr = rpc_listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(rpc_listener, mock_rpc).await.unwrap() });

    // Dynamic mock CoinGecko server with price stage + failure toggle!
    // price_stage: 0 = $5 (+5%, reserve $50k), 1 = $30 (+85%, reserve $3k, ungraduated, unverified mcap), 2 = $5 again, 3 = $25
    let cg_stage = Arc::new(AtomicUsize::new(0));
    let cg_fail = Arc::new(AtomicBool::new(false));
    let cg_hits = Arc::new(AtomicUsize::new(0));

    let cg_stage_srv = cg_stage.clone();
    let cg_fail_srv = cg_fail.clone();
    let cg_hits_srv = cg_hits.clone();
    let mint_pump_str = mint_pump.to_string();
    let mock_cg = Router::new().route(
        "/onchain/networks/solana/tokens/multi/:addresses",
        get(move |axum::extract::Path(addresses): axum::extract::Path<String>| {
            let cg_stage_srv = cg_stage_srv.clone();
            let cg_fail_srv = cg_fail_srv.clone();
            let cg_hits_srv = cg_hits_srv.clone();
            let mint_pump_str = mint_pump_str.clone();
            async move {
                cg_hits_srv.fetch_add(1, Ordering::SeqCst);
                if cg_fail_srv.load(Ordering::SeqCst) {
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({ "error": "rate limited" })),
                    );
                }
                let st = cg_stage_srv.load(Ordering::SeqCst);
                let (price, h24, reserve, mcap, graduated) = match st {
                    0 | 2 => ("5.0", "5.0", "50000.0", Some("5000000.0"), true),
                    1 => ("30.0", "85.0", "3000.0", None, false),
                    _ => ("25.0", "15.0", "3000.0", None, false),
                };
                let mut data = Vec::new();
                let mut included = Vec::new();
                for m in addresses.split(',') {
                    if m == mint_pump_str {
                        data.push(json!({
                            "id": format!("solana_{m}"),
                            "type": "token",
                            "attributes": {
                                "address": m,
                                "name": "Longtail Pump",
                                "symbol": "LTAI",
                                "decimals": 6,
                                "price_usd": price,
                                "fdv_usd": "30000000",
                                "market_cap_usd": mcap,
                                "total_reserve_in_usd": reserve,
                                "volume_usd": { "h24": "250000" },
                                "coingecko_coin_id": null,
                                "launchpad_details": {
                                    "graduation_percentage": if graduated { 100 } else { 62 },
                                    "completed": graduated
                                }
                            },
                            "relationships": {
                                "top_pools": { "data": [{ "id": "solana_pool_ltai", "type": "pool" }] }
                            }
                        }));
                        included.push(json!({
                            "id": "solana_pool_ltai",
                            "type": "pool",
                            "attributes": { "price_change_percentage": { "h24": h24 } }
                        }));
                    } else if m == WRAPPED_SOL_MINT {
                        data.push(json!({
                            "id": format!("solana_{m}"),
                            "type": "token",
                            "attributes": {
                                "address": m,
                                "name": "Wrapped SOL",
                                "symbol": "SOL",
                                "decimals": 9,
                                "price_usd": "200.0",
                                "fdv_usd": "100000000000",
                                "market_cap_usd": "100000000000",
                                "total_reserve_in_usd": "500000000",
                                "volume_usd": { "h24": "4000000000" },
                                "coingecko_coin_id": "solana"
                            },
                            "relationships": {
                                "top_pools": { "data": [{ "id": "solana_pool_sol", "type": "pool" }] }
                            }
                        }));
                        included.push(json!({
                            "id": "solana_pool_sol",
                            "type": "pool",
                            "attributes": { "price_change_percentage": { "h24": "3.1" } }
                        }));
                    }
                }
                (
                    StatusCode::OK,
                    Json(json!({ "data": data, "included": included })),
                )
            }
        }),
    );

    let cg_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cg_addr = cg_listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(cg_listener, mock_cg).await.unwrap() });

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
    let api_key = create_api_key(&journal, "economy-agent", "enterprise", 600)
        .await
        .unwrap();
    let auth_header = format!("Bearer {}", api_key.api_key);
    let rpc_client = Arc::new(RpcClient::new_with_commitment(
        format!("http://{rpc_addr}"),
        CommitmentConfig::finalized(),
    ));

    // A. Inspect with live CoinGecko enrichment (stage 1: $30, reserve $3k, ungraduated, +85% volatility, unverified mcap)
    cg_stage.store(1, Ordering::SeqCst);
    let market_live = MarketClient::new(MarketConfig {
        api_key: Some("cg-test-key".into()),
        tier: MarketTier::Pro,
        base_url: format!("http://{cg_addr}"),
        cache_ttl_s: 30,
        timeout_s: 5,
    });
    let state_live = V1State::new(
        journal.clone(),
        rpc_client.clone(),
        FeatureCache::new(),
        catalog.clone(),
    )
    .with_market(market_live);
    let app_live = router_with_auth(state_live.clone(), AuthState::new(journal.clone()));

    let t_live = Instant::now();
    let live_resp = app_live
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/wallets/{owner}/inspect"))
                .header("Authorization", &auth_header)
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"protocols":["spl-token","stake"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(live_resp.status(), StatusCode::OK);
    let live_body: WalletInspection = serde_json::from_slice(
        &axum::body::to_bytes(live_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let live_ms = t_live.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(live_body.market_status, "live");

    // Second inspect hits warm 30s TTL cache (`market_status == "cached"` and zero new CG hits!).
    let hits_before_warm = cg_hits.load(Ordering::SeqCst);
    let t_cached = Instant::now();
    let cached_resp = app_live
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/wallets/{owner}/inspect"))
                .header("Authorization", &auth_header)
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"protocols":["spl-token","stake"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cached_resp.status(), StatusCode::OK);
    let cached_body: WalletInspection = serde_json::from_slice(
        &axum::body::to_bytes(cached_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let cached_ms = t_cached.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(cached_body.market_status, "cached");
    assert_eq!(cg_hits.load(Ordering::SeqCst), hits_before_warm);

    // Verify blast radius math:
    // - LTAI: min(100, 80) * $30 = $2,400 nominal; realizable = min(2400, 3000 * 0.5) = $1,500
    // - Stake: 500 SOL * $200 = $100,000 nominal & realizable
    // - Unpriced SPL: unpriced_mint flag
    let ltai_auth = live_body
        .authorizations
        .iter()
        .find(|a| a.authorization.resource.id == src_pump.to_string())
        .unwrap();
    let ltai_mkt = ltai_auth.market.as_ref().unwrap();
    assert_eq!(ltai_mkt.nominal_usd_at_risk, Some(2400.0));
    assert_eq!(ltai_mkt.realizable_drain_usd, Some(1500.0));
    assert!(ltai_mkt.market_risk_flags.contains(&"illiquid_pool".to_owned()));
    assert!(
        ltai_mkt
            .market_risk_flags
            .contains(&"ungraduated_bonding_curve".to_owned())
    );
    assert!(
        ltai_mkt
            .market_risk_flags
            .contains(&"extreme_24h_volatility".to_owned())
    );
    assert!(
        ltai_mkt
            .market_risk_flags
            .contains(&"unverified_market_cap".to_owned())
    );
    assert!(ltai_auth.plain_summary.contains("$2,400.00"));
    assert!(ltai_auth.plain_summary.contains("$1,500.00"));

    let unpriced_auth = live_body
        .authorizations
        .iter()
        .find(|a| a.authorization.resource.id == src_unpriced.to_string())
        .unwrap();
    assert!(
        unpriced_auth
            .market
            .as_ref()
            .unwrap()
            .market_risk_flags
            .contains(&"unpriced_mint".to_owned())
    );

    let summary = live_body.economy_summary.as_ref().unwrap();
    assert_eq!(summary.total_nominal_usd_at_risk, 102_400.0);
    assert_eq!(summary.total_realizable_drain_usd, 101_500.0);
    assert_eq!(summary.priced_authorities_count, 2);
    assert_eq!(summary.unpriced_authorities_count, 1);
    assert_eq!(summary.by_protocol_usd.get("spl-token"), Some(&2400.0));
    assert_eq!(summary.by_protocol_usd.get("stake"), Some(&100_000.0));
    let highest = summary.highest_risk_authority.as_ref().unwrap();
    assert_eq!(highest.source, stake_addr.to_string());
    assert_eq!(highest.nominal_usd_at_risk, 100_000.0);

    // B. Determinism boundary + graceful degradation when COINGECKO_API_KEY is unset!
    let state_disabled = V1State::new(
        journal.clone(),
        rpc_client.clone(),
        FeatureCache::new(),
        catalog.clone(),
    )
    .with_market(MarketClient::disabled());
    let app_disabled = router_with_auth(state_disabled, AuthState::new(journal.clone()));

    let t_unavail = Instant::now();
    let unavail_resp = app_disabled
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/wallets/{owner}/inspect"))
                .header("Authorization", &auth_header)
                .header("Content-Type", "application/json")
                .body(Body::from(r#"{"protocols":["spl-token","stake"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unavail_resp.status(), StatusCode::OK);
    let unavail_body: WalletInspection = serde_json::from_slice(
        &axum::body::to_bytes(unavail_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    let unavailable_ms = t_unavail.elapsed().as_secs_f64() * 1000.0;
    println!(
        "METRIC_ECONOMY_INSPECT_LATENCY live_ms={live_ms:.2} cached_ms={cached_ms:.2} unavailable_ms={unavailable_ms:.2}"
    );

    // Byte-identical Record.id SHA-256 regardless of CoinGecko availability or price!
    assert_eq!(live_body.state_version, unavail_body.state_version);
    assert_eq!(live_body.state_versions, unavail_body.state_versions);
    assert_eq!(unavail_body.market_status, "unavailable");
    assert_eq!(
        journal.replay(live_body.state_version.as_deref().unwrap()).await.unwrap(),
        journal
            .replay(unavail_body.state_version.as_deref().unwrap())
            .await
            .unwrap()
    );

    // Even when CoinGecko is returning 429, revoke prepare succeeds cleanly (zero CG dependency)!
    cg_fail.store(true, Ordering::SeqCst);
    let prep_resp = app_disabled
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/actions/revoke/prepare")
                .header("Authorization", &auth_header)
                .header("Content-Type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "state_version": unavail_body.state_version.unwrap(),
                        "source": src_pump.to_string(),
                        "kind": "revoke"
                    }))
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(prep_resp.status(), StatusCode::OK);
    let prep: PrepareRevokeResponse = serde_json::from_slice(
        &axum::body::to_bytes(prep_resp.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(prep.execution_agreement);

    // C. Step 3: USD-threshold kill-switch policies with TTL=0 (fresh price per poll) & dedup!
    cg_fail.store(false, Ordering::SeqCst);
    cg_stage.store(0, Ordering::SeqCst); // $5 => $400 exposure (below thresholds)
    let journal_pol = Journal::open("sqlite::memory:").await.unwrap();
    let api_key_pol = create_api_key(&journal_pol, "treasury-guard", "enterprise", 600)
        .await
        .unwrap();
    let auth_pol = format!("Bearer {}", api_key_pol.api_key);
    let market_pol = MarketClient::new(MarketConfig {
        api_key: Some("cg-pol-key".into()),
        tier: MarketTier::Pro,
        base_url: format!("http://{cg_addr}"),
        cache_ttl_s: 0,
        timeout_s: 5,
    });
    let state_pol = V1State::new(
        journal_pol.clone(),
        rpc_client.clone(),
        FeatureCache::new(),
        catalog,
    )
    .with_market(market_pol);
    let app_pol = router_with_auth(state_pol.clone(), AuthState::new(journal_pol.clone()));

    let wh_secret = "whsec_usd_kill_switch";
    let mon_resp = app_pol
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/monitors")
                .header("Authorization", &auth_pol)
                .header("Content-Type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "address": owner.to_string(),
                        "protocols": ["spl-token"],
                        "webhook_url": format!("http://{hook_addr}/hook"),
                        "webhook_secret": wh_secret,
                        "poll_interval_s": 60,
                        "max_single_grant_usd": 1000.0,
                        "max_total_usd_exposure": 2000.0,
                        "alert_on_24h_spike_pct": 40.0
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
    assert_eq!(monitor.max_single_grant_usd, Some(1000.0));
    assert_eq!(monitor.max_total_usd_exposure, Some(2000.0));
    assert_eq!(monitor.alert_on_24h_spike_pct, Some(40.0));

    let http = reqwest::Client::new();

    // Poll 1: $5 => $400 exposure, +5% 24h => 0 alerts.
    assert!(poll_all_monitors_once(&state_pol, &http).await.unwrap().is_empty());

    // Poll 2: NO on-chain change! Token pumps to $30 (+85%) => $2,400 exposure!
    // Breaches all 3 thresholds and fires signed HMAC webhooks!
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    cg_stage.store(1, Ordering::SeqCst);
    let breach_alerts = poll_all_monitors_once(&state_pol, &http).await.unwrap();
    assert_eq!(breach_alerts.len(), 3);
    assert!(breach_alerts.iter().all(|a| {
        a.kind == "exposure.threshold_breached" && a.delivered_at.is_some()
    }));
    // Verify actionable revoke_prepare_request & HMAC signature on every webhook.
    {
        let received = hooks.lock().unwrap();
        assert_eq!(received.len(), 3);
        for (ev, sig, body) in received.iter() {
            assert_eq!(ev, "exposure.threshold_breached");
            assert_eq!(sig, &sign_webhook_payload(wh_secret, body.as_bytes()));
            let parsed: Value = serde_json::from_str(body).unwrap();
            assert_eq!(parsed["data"]["revocable"], json!(true));
            assert_eq!(
                parsed["data"]["revoke_prepare_request"]["source"],
                json!(src_pump.to_string())
            );
            assert!(parsed["data"]["state_version"].is_string());
        }
    }

    // Poll 3: still at $30 => deduplicated cleanly (0 duplicate alerts)!
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert!(poll_all_monitors_once(&state_pol, &http).await.unwrap().is_empty());

    // Poll 4: price cools down to $5 => breaches clear, 0 alerts.
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    cg_stage.store(2, Ordering::SeqCst);
    assert!(poll_all_monitors_once(&state_pol, &http).await.unwrap().is_empty());

    // Poll 5: price pumps to $25 ($2,000 -> exceeds max_single_grant_usd=1000, not total>2000 or spike>=40%) => 1 fresh alert!
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    cg_stage.store(3, Ordering::SeqCst);
    let second_breach = poll_all_monitors_once(&state_pol, &http).await.unwrap();
    assert_eq!(second_breach.len(), 1);
    assert_eq!(second_breach[0].kind, "exposure.threshold_breached");

    let alerts_resp = app_pol
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/v1/monitors/{}/alerts", monitor.id))
                .header("Authorization", &auth_pol)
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
    assert_eq!(persisted.len(), 4);
}

#[tokio::test]
async fn coingecko_handles_scientific_notation_null_fields_and_partial_50_mint_batches() {
    let multi_calls = Arc::new(AtomicUsize::new(0));
    let simple_calls = Arc::new(AtomicUsize::new(0));

    let mc = multi_calls.clone();
    let sc = simple_calls.clone();
    let mock_cg = Router::new()
        .route(
            "/onchain/networks/solana/tokens/multi/:addresses",
            get(move |axum::extract::Path(addresses): axum::extract::Path<String>| {
                let mc = mc.clone();
                async move {
                    mc.fetch_add(1, Ordering::SeqCst);
                    let mints: Vec<&str> = addresses.split(',').collect();
                    let mut data = Vec::new();
                    let mut included = Vec::new();
                    for m in mints {
                        if m == "mint_000" {
                            // Scientific notation price, explicit null market_cap_usd, null top_pools,
                            // null total_reserve_in_usd, null launchpad_details.
                            data.push(json!({
                                "id": format!("solana_{m}"),
                                "type": "token",
                                "attributes": {
                                    "address": m,
                                    "name": "Micro Cap Meme",
                                    "symbol": "MICRO",
                                    "decimals": "6",
                                    "price_usd": "1.23e-7",
                                    "fdv_usd": "123000",
                                    "market_cap_usd": null,
                                    "total_reserve_in_usd": null,
                                    "volume_usd": { "h24": "500" },
                                    "coingecko_coin_id": "",
                                    "launchpad_details": null
                                },
                                "relationships": {
                                    "top_pools": null
                                }
                            }));
                        } else if m == "mint_001" {
                            // Second top pool present in included, negative 24h change, graduation_percentage < 100
                            // without explicit `completed` boolean.
                            data.push(json!({
                                "id": format!("solana_{m}"),
                                "type": "token",
                                "attributes": {
                                    "address": m,
                                    "name": "Curve Token",
                                    "symbol": "CURVE",
                                    "decimals": 6,
                                    "price_usd": "4.5E-6",
                                    "fdv_usd": "45000",
                                    "market_cap_usd": null,
                                    "total_reserve_in_usd": "1200",
                                    "volume_usd": { "h24": "3000" },
                                    "launchpad_details": { "graduation_percentage": 62.5 }
                                },
                                "relationships": {
                                    "top_pools": {
                                        "data": [
                                            { "id": "solana_missing_pool", "type": "pool" },
                                            { "id": "solana_second_pool", "type": "pool" }
                                        ]
                                    }
                                }
                            }));
                            included.push(json!({
                                "id": "solana_second_pool",
                                "type": "pool",
                                "attributes": {
                                    "price_change_percentage": { "h24": "-55.5" }
                                }
                            }));
                        } else if let Some(idx) = m.strip_prefix("mint_").and_then(|s| s.parse::<usize>().ok())
                            && idx < 30
                        {
                            data.push(json!({
                                "id": format!("solana_{m}"),
                                "type": "token",
                                "attributes": {
                                    "address": m,
                                    "name": format!("Present {idx}"),
                                    "symbol": format!("T{idx}"),
                                    "decimals": 6,
                                    "price_usd": "0.25",
                                    "fdv_usd": "250000",
                                    "market_cap_usd": "250000",
                                    "total_reserve_in_usd": "40000",
                                    "volume_usd": { "h24": "10000" },
                                    "launchpad_details": { "completed": true }
                                },
                                "relationships": {
                                    "top_pools": { "data": [] }
                                }
                            }));
                        }
                        // mint_030..mint_049 omitted from tokens/multi to simulate partial batch response.
                    }
                    Json(json!({ "data": data, "included": included }))
                }
            }),
        )
        .route(
            "/onchain/simple/networks/solana/token_price/:addresses",
            get(move |axum::extract::Path(addresses): axum::extract::Path<String>| {
                let sc = sc.clone();
                async move {
                    sc.fetch_add(1, Ordering::SeqCst);
                    let mut prices = serde_json::Map::new();
                    let mut mcaps = serde_json::Map::new();
                    let mut changes = serde_json::Map::new();
                    let mut reserves = serde_json::Map::new();
                    for m in addresses.split(',') {
                        if m == "mint_000" {
                            // Simulate mcap_fdv_fallback=true returning FDV as market_cap_usd!
                            prices.insert(m.into(), json!("1.23e-7"));
                            mcaps.insert(m.into(), json!("123000"));
                            changes.insert(m.into(), json!("18.2"));
                        } else if let Some(idx) = m.strip_prefix("mint_").and_then(|s| s.parse::<usize>().ok())
                            && (30..35).contains(&idx)
                        {
                            prices.insert(m.into(), json!("8.5e-8"));
                            changes.insert(m.into(), json!("75.0"));
                            reserves.insert(m.into(), json!("2500"));
                        }
                        // mint_035..mint_049 omitted completely (unpriced long-tail spam mints).
                    }
                    Json(json!({
                        "data": {
                            "id": "simple",
                            "type": "simple_token_price",
                            "attributes": {
                                "token_prices": prices,
                                "market_cap_usd": mcaps,
                                "h24_price_change_percentage": changes,
                                "total_reserve_in_usd": reserves
                            }
                        }
                    }))
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, mock_cg).await.unwrap() });

    let journal = Journal::open("sqlite::memory:").await.unwrap();
    let client = MarketClient::new(MarketConfig {
        api_key: Some("cg-pro-edge".into()),
        tier: MarketTier::Pro,
        base_url: format!("http://{addr}"),
        cache_ttl_s: 30,
        timeout_s: 5,
    });

    // Full 50-mint Pro batch with partial responses (30 in multi, 5 in simple fallback, 15 omitted).
    let mints: Vec<String> = (0..50).map(|i| format!("mint_{i:03}")).collect();
    let live = client.fetch_tokens(&journal, &mints).await;
    assert_eq!(live.status, "live");
    assert_eq!(multi_calls.load(Ordering::SeqCst), 1);
    assert_eq!(simple_calls.load(Ordering::SeqCst), 1);
    assert_eq!(live.tokens.len(), 50);

    // mint_000: scientific notation parsed, string decimals parsed, empty coingecko_coin_id -> None,
    // and market_cap_usd stayed None despite simple_price mcap_fdv_fallback=true!
    let m0 = &live.tokens["mint_000"];
    assert!((m0.price_usd.unwrap() - 1.23e-7).abs() < 1e-12);
    assert_eq!(m0.decimals, Some(6));
    assert_eq!(m0.coingecko_coin_id, None);
    assert_eq!(m0.market_cap_usd, None);
    assert_eq!(m0.total_reserve_usd, None);
    assert_eq!(m0.launchpad_graduated, None);
    assert_eq!(m0.price_change_24h_pct, Some(18.2));

    // mint_001: second top pool picked up (-55.5%), graduation_percentage=62.5 => Some(false).
    let m1 = &live.tokens["mint_001"];
    assert!((m1.price_usd.unwrap() - 4.5e-6).abs() < 1e-12);
    assert_eq!(m1.price_change_24h_pct, Some(-55.5));
    assert_eq!(m1.launchpad_graduated, Some(false));

    // mint_030..mint_034: recovered via simple fallback with scientific notation.
    for idx in 30..35 {
        let key = format!("mint_{idx:03}");
        assert!((live.tokens[&key].price_usd.unwrap() - 8.5e-8).abs() < 1e-12);
    }

    // mint_035..mint_049: omitted from both endpoints, negative-cached with price_usd: None.
    for idx in 35..50 {
        let key = format!("mint_{idx:03}");
        assert_eq!(live.tokens[&key].price_usd, None);
        assert_eq!(live.tokens[&key].source, "coingecko:unpriced");
    }

    // Warm retry hits cache for all 50 mints (including negative-cached mints) with 0 upstream calls.
    let cached = client.fetch_tokens(&journal, &mints).await;
    assert_eq!(cached.status, "cached");
    assert_eq!(multi_calls.load(Ordering::SeqCst), 1);
    assert_eq!(simple_calls.load(Ordering::SeqCst), 1);

    // Verify sub-cent exposure preservation and unverified_market_cap flag through enrich_inspection.
    let owner = Pubkey::new_unique();
    let delegate = Pubkey::new_unique();
    let src = Pubkey::new_unique();
    let mut inspection = WalletInspection {
        state_version: Some("sha256:subcent".into()),
        scope_id: Some("sha256:scope".into()),
        state_versions: vec!["sha256:subcent".into()],
        cluster: MAINNET_CLUSTER.into(),
        slot: SLOT,
        unix_timestamp: TIMESTAMP,
        coverage: catalyst_indexer::rpc::InspectionCoverage {
            protocols_checked: vec!["spl-token".into()],
            complete: true,
            scopes_observed: 1,
            targets_discovered: 1,
            targets_verified: 1,
            targets_unverified: 0,
            unread_accounts: 0,
        },
        runtime_warnings: Vec::new(),
        authorizations: vec![catalyst_indexer::rpc::InspectedAuthorization {
            state_version: "sha256:subcent".into(),
            scope_id: "sha256:scope".into(),
            authorization: arm::Authorization {
                schema_version: arm::SCHEMA_VERSION.into(),
                id: format!("spl-token:{src}:delegate"),
                principal: arm::Principal::Identity(delegate.to_string()),
                subject: arm::Subject::Identity(owner.to_string()),
                resource: arm::Resource {
                    namespace: "solana:token-account".into(),
                    id: src.to_string(),
                },
                capability: arm::Capability::Spend,
                authority_kind: arm::AuthorityKind::Direct,
                constraints: arm::ConstraintExpr::Constraint(arm::Constraint::AmountAtMost {
                    asset: arm::Resource {
                        namespace: "solana:mint".into(),
                        id: "mint_000".into(),
                    },
                    amount: 10_000_000_000, // 10,000 UI units @ 6 decimals -> $0.00123 nominal
                }),
                usage: arm::UsageSemantics::Cumulative {
                    remaining: Some(10_000_000_000),
                },
                lifecycle: arm::Lifecycle::Active {
                    valid_from: None,
                    valid_until: None,
                },
                delegability: arm::Delegability::None,
                enforcement: arm::Enforcement::Native,
                observability: arm::Observability::Exact,
                evidence: arm::EvidenceBundle {
                    references: vec![format!("solana:account:{src}")],
                    observed_at: format!("slot:{SLOT}"),
                },
                native_context: arm::NativeContext {
                    protocol: "spl-token".into(),
                    deployment: spl_token_interface::id().to_string(),
                    program_version: "sha256:test".into(),
                    adapter_version: SDK_REVISION.into(),
                },
            },
            plain_summary: "Delegate can spend up to 10,000 MICRO.".into(),
            allowance_label: "Up to 10,000".into(),
            status_label: catalyst_indexer::summary::StatusLabel {
                label: "In force".into(),
                reason: None,
            },
            exposure: Some("All 10,000 here now".into()),
            revocable: true,
            program_identity: None,
            market: None,
        }],
        unverified: Vec::new(),
        stake_postures: Vec::new(),
        market_status: String::new(),
        economy_summary: None,
    };
    let mut source_balances = BTreeMap::new();
    source_balances.insert(
        src.to_string(),
        (10_000_000_000_u64, Some(6_u8), Some("mint_000".into())),
    );
    client
        .enrich_inspection(&journal, &mut inspection, &source_balances)
        .await;
    assert_eq!(inspection.market_status, "cached");
    let m_exp = inspection.authorizations[0].market.as_ref().unwrap();
    assert!((m_exp.nominal_usd_at_risk.unwrap() - 0.00123).abs() < 1e-9);
    assert_eq!(m_exp.realizable_drain_usd, None);
    assert!(m_exp.market_risk_flags.contains(&"unverified_market_cap".to_owned()));
    assert!(inspection.authorizations[0].plain_summary.contains("$0.0012"));
    let econ = inspection.economy_summary.as_ref().unwrap();
    assert!((econ.total_nominal_usd_at_risk - 0.00123).abs() < 1e-9);
}
