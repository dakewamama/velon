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
    features::FeatureCache,
    market::{MarketClient, MarketConfig, MarketTier},
    rpc::WalletInspection,
    v1::{V1State, router_with_auth},
    x402::{
        DEFAULT_MAINNET_CAIP2, X402Config, X402PaymentRequired, X402PaymentResponse, X402Rail,
        derive_ata,
    },
};
use catalyst_sdk::swig::{ACTION_HEADER_LEN, POSITION_LEN, PROGRAM_ID as SWIG_PROGRAM_ID, SWIG_HEADER_LEN};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use solana_account::Account;
use solana_clock::Clock;
use solana_commitment_config::CommitmentConfig;
use solana_keypair::Keypair;
use solana_loader_v3_interface::{get_program_data_address, state::UpgradeableLoaderState};
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_sdk_ids::{bpf_loader_upgradeable, sysvar};
use solana_signer::Signer;
use solana_transaction::{Hash, Message, Transaction, versioned::VersionedTransaction};
use std::collections::BTreeMap;
use std::sync::Arc;
use tower::ServiceExt;

mod support;

const MAINNET_CLUSTER: &str = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";
const SLOT: u64 = 454_547_887;
const EPOCH: u64 = 1052;
const TIMESTAMP: i64 = 1_800_000_000;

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

fn pack_swig_agent_wallet(agent_key: Pubkey, usdc_mint: Pubkey, cap_atomic: u64) -> Account {
    let mut header = vec![0u8; SWIG_HEADER_LEN];
    header[0] = 1; // SwigConfigAccount
    header[1] = 254;
    header[2..34].copy_from_slice(&[9u8; 32]);
    header[34..36].copy_from_slice(&1_u16.to_le_bytes()); // 1 role
    header[36..40].copy_from_slice(&1_u32.to_le_bytes());
    header[40] = 253;

    let auth_bytes = agent_key.to_bytes().to_vec();
    let mut token_limit_payload = Vec::with_capacity(40);
    token_limit_payload.extend_from_slice(usdc_mint.as_ref());
    token_limit_payload.extend_from_slice(&cap_atomic.to_le_bytes());

    let mut action_bytes = Vec::with_capacity(ACTION_HEADER_LEN + 40);
    action_bytes.extend_from_slice(&5_u16.to_le_bytes()); // Permission::TokenLimit
    action_bytes.extend_from_slice(&40_u16.to_le_bytes());
    action_bytes.extend_from_slice(&((ACTION_HEADER_LEN + 40) as u32).to_le_bytes());
    action_bytes.extend_from_slice(&token_limit_payload);

    let boundary = (POSITION_LEN + auth_bytes.len() + action_bytes.len()) as u32;
    let mut role_buf = Vec::new();
    role_buf.extend_from_slice(&1_u16.to_le_bytes()); // AuthorityType::Ed25519
    role_buf.extend_from_slice(&(auth_bytes.len() as u16).to_le_bytes());
    role_buf.extend_from_slice(&1_u16.to_le_bytes()); // 1 action
    role_buf.extend_from_slice(&0_u16.to_le_bytes());
    role_buf.extend_from_slice(&0_u32.to_le_bytes()); // role_id = 0
    role_buf.extend_from_slice(&boundary.to_le_bytes());
    role_buf.extend_from_slice(&auth_bytes);
    role_buf.extend_from_slice(&action_bytes);

    header.extend_from_slice(&role_buf);
    Account {
        lamports: 10_000_000,
        data: header,
        owner: SWIG_PROGRAM_ID,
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
async fn x402_solana_usdc_pay_per_call_and_swig_smart_wallet_inspection_end_to_end() {
    let agent_kp = Keypair::new();
    let agent_pub = agent_kp.pubkey();
    let receiver_wallet = Pubkey::new_unique();
    let usdc_mint = Pubkey::new_unique();
    let receiver_ata = derive_ata(&receiver_wallet, &usdc_mint, &spl_token_interface::id());
    let agent_usdc_ata = derive_ata(&agent_pub, &usdc_mint, &spl_token_interface::id());
    let swig_config = Pubkey::new_unique();

    let swig_pda = get_program_data_address(&SWIG_PROGRAM_ID);
    let swig_elf = minimal_sbpf_v3_elf();
    let mut swig_pda_data = bincode::serialize(&UpgradeableLoaderState::ProgramData {
        slot: SLOT - 50,
        upgrade_authority_address: None,
    })
    .unwrap();
    swig_pda_data.resize(UpgradeableLoaderState::size_of_programdata_metadata(), 0);
    swig_pda_data.extend_from_slice(&swig_elf);

    let clock = Clock {
        slot: SLOT,
        epoch_start_timestamp: TIMESTAMP - 1000,
        epoch: EPOCH,
        leader_schedule_epoch: EPOCH + 1,
        unix_timestamp: TIMESTAMP,
    };

    let mut accounts: BTreeMap<Pubkey, Account> = BTreeMap::new();
    accounts.insert(
        sysvar::clock::id(),
        Account {
            lamports: 1,
            data: bincode::serialize(&clock).unwrap(),
            owner: sysvar::id(),
            executable: false,
            rent_epoch: 0,
        },
    );
    accounts.insert(
        swig_config,
        pack_swig_agent_wallet(agent_pub, usdc_mint, 2_500_000_000), // 2,500 USDC agent cap
    );
    accounts.insert(
        SWIG_PROGRAM_ID,
        Account {
            lamports: 1_141_440,
            data: bincode::serialize(&UpgradeableLoaderState::Program {
                programdata_address: swig_pda,
            })
            .unwrap(),
            owner: bpf_loader_upgradeable::id(),
            executable: true,
            rent_epoch: 0,
        },
    );
    accounts.insert(
        swig_pda,
        Account {
            lamports: 10_000_000,
            data: swig_pda_data,
            owner: bpf_loader_upgradeable::id(),
            executable: false,
            rent_epoch: 0,
        },
    );

    let features_fixture: Value =
        serde_json::from_str(include_str!("fixtures/mainnet-features-response.json")).unwrap();
    let feature_entries = features_fixture["result"]["value"].as_array().unwrap().clone();
    let features = support::features(support::MAINNET_FEATURES, SLOT);

    let mut swig_ver = ProgramVersion {
        cluster: MAINNET_CLUSTER.into(),
        program_id: SWIG_PROGRAM_ID,
        deployment: format!("solana:loader-v3:{swig_pda}:{}", SLOT - 50),
        version: format!("sha256:{:x}", Sha256::digest(&swig_elf)),
        executable: None,
        supported_from_slot: SLOT - 10,
        supported_until_slot_exclusive: SLOT + 100_000,
        schema: SchemaSource {
            uri: "https://github.com/anagrambuild/swig-wallet".into(),
            revision: "main".into(),
        },
        adapter: AdapterRef {
            protocol: "swig".into(),
            version: "0.1".into(),
            source: format!(
                "https://github.com/dakewamama/velon/blob/{SDK_REVISION}/sdk/src/swig.rs"
            ),
        },
        provenance: Provenance {
            source: "fixture:track3-swig".into(),
            revision: "test".into(),
            evidence_reference: "fixture:track3-swig".into(),
        },
    };
    support::attest_fixture(&mut swig_ver, &swig_elf, SLOT, &features);
    let catalog = Catalog::new(vec![swig_ver]).unwrap();

    let rpc_accounts = Arc::new(accounts);
    let rpc_router = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            let base = rpc_accounts.clone();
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
                    "getAccountInfo" => {
                        let k: Pubkey = req["params"][0].as_str().unwrap().parse().unwrap();
                        json!({
                            "context": { "slot": SLOT },
                            "value": base.get(&k).map(ui_account_json).unwrap_or(Value::Null)
                        })
                    }
                    "getProgramAccounts" => {
                        let prog = req["params"][0].as_str().unwrap_or("");
                        if prog == SWIG_PROGRAM_ID.to_string() {
                            json!([{
                                "pubkey": swig_config.to_string(),
                                "account": ui_account_json(&base[&swig_config])
                            }])
                        } else {
                            json!({ "context": { "slot": SLOT }, "value": feature_entries })
                        }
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
                            .map(|k| base.get(k).map(ui_account_json).unwrap_or(Value::Null))
                            .collect();
                        json!({ "context": { "slot": SLOT }, "value": vals })
                    }
                    "simulateTransaction" => json!({
                        "context": { "slot": SLOT },
                        "value": { "err": null }
                    }),
                    "sendTransaction" => {
                        let raw = STANDARD.decode(req["params"][0].as_str().unwrap()).unwrap();
                        let tx: VersionedTransaction = bincode::deserialize(&raw).unwrap();
                        json!(tx.signatures[0].to_string())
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

    let usdc_str = usdc_mint.to_string();
    let cg_router = Router::new().route(
        "/onchain/networks/solana/tokens/multi/:addresses",
        get(move || {
            let m = usdc_str.clone();
            async move {
                Json(json!({
                    "data": [{
                        "id": format!("solana_{m}"),
                        "type": "token",
                        "attributes": {
                            "address": m,
                            "name": "USD Coin",
                            "symbol": "USDC",
                            "decimals": 6,
                            "price_usd": "1.0",
                            "fdv_usd": "40000000000",
                            "market_cap_usd": "40000000000",
                            "total_reserve_in_usd": "500000000"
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
    let rpc_client = Arc::new(RpcClient::new_with_commitment(
        format!("http://{rpc_addr}"),
        CommitmentConfig::finalized(),
    ));
    let x402_rail = X402Rail::new(
        X402Config {
            receiver_wallet,
            receiver_ata,
            usdc_mint,
            network_caip2: DEFAULT_MAINNET_CAIP2.into(),
            default_price_atomic: 1_000, // $0.001 USDC
            simulate_price_atomic: Some(2_000),
            inspect_price_atomic: Some(1_500),
            facilitator_url: None,
            max_timeout_seconds: 60,
        },
        journal.clone(),
        rpc_client.clone(),
    );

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
    let auth = AuthState::new(journal.clone()).with_x402(x402_rail);
    let app = router_with_auth(state, auth);

    // 1. Unauthenticated request without Bearer or PAYMENT-SIGNATURE -> 402 PAYMENT-REQUIRED!
    let r402 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/wallets/{agent_pub}/inspect"))
                .header("Content-Type", "application/json")
                .body(Body::from(serde_json::to_vec(&json!({ "protocols": ["swig"] })).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r402.status(), StatusCode::PAYMENT_REQUIRED);
    let hdr = r402.headers().get("payment-required").unwrap().to_str().unwrap();
    let challenge: X402PaymentRequired =
        serde_json::from_slice(&STANDARD.decode(hdr).unwrap()).unwrap();
    assert_eq!(challenge.x402_version, 2);
    assert_eq!(challenge.accepts[0].scheme, "exact");
    assert_eq!(challenge.accepts[0].network, DEFAULT_MAINNET_CAIP2);
    assert_eq!(challenge.accepts[0].amount, "1500");
    assert_eq!(challenge.accepts[0].pay_to, receiver_wallet.to_string());

    // Helper to build a signed Solana USDC TransferChecked x402 PAYMENT-SIGNATURE header.
    let build_payment_hdr = |amount: u64, dest_ata: Pubkey, bh: Hash| -> String {
        let ix = spl_token_interface::instruction::transfer_checked(
            &spl_token_interface::id(),
            &agent_usdc_ata,
            &usdc_mint,
            &dest_ata,
            &agent_pub,
            &[],
            amount,
            6,
        )
        .unwrap();
        let mut tx = Transaction::new_unsigned(Message::new_with_blockhash(&[ix], Some(&agent_pub), &bh));
        tx.sign(&[&agent_kp], bh);
        let vtx = VersionedTransaction::from(tx);
        let tx_b64 = STANDARD.encode(bincode::serialize(&vtx).unwrap());
        let payload = json!({
            "x402Version": 2,
            "payload": {
                "scheme": "exact",
                "network": DEFAULT_MAINNET_CAIP2,
                "transaction": tx_b64
            }
        });
        STANDARD.encode(serde_json::to_vec(&payload).unwrap())
    };

    // 2. Underpaid transaction (500 < 1500) -> rejected with 402!
    let underpaid_hdr = build_payment_hdr(500, receiver_ata, Hash::new_from_array([1u8; 32]));
    let r_under = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/wallets/{agent_pub}/inspect"))
                .header("Content-Type", "application/json")
                .header("PAYMENT-SIGNATURE", underpaid_hdr)
                .body(Body::from(serde_json::to_vec(&json!({ "protocols": ["swig"] })).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_under.status(), StatusCode::PAYMENT_REQUIRED);

    // 3. Exact valid x402 USDC payment -> 200 OK with PAYMENT-RESPONSE AND Swig Wallet + $2,500 USD exposure!
    let valid_hdr = build_payment_hdr(1500, receiver_ata, Hash::new_from_array([2u8; 32]));
    let r_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/wallets/{agent_pub}/inspect"))
                .header("Content-Type", "application/json")
                .header("PAYMENT-SIGNATURE", &valid_hdr)
                .body(Body::from(serde_json::to_vec(&json!({ "protocols": ["swig"] })).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_ok.status(), StatusCode::OK);
    let pay_resp_hdr = r_ok
        .headers()
        .get("payment-response")
        .unwrap()
        .to_str()
        .unwrap();
    let pay_resp: X402PaymentResponse =
        serde_json::from_slice(&STANDARD.decode(pay_resp_hdr).unwrap()).unwrap();
    assert!(pay_resp.success);
    assert_eq!(pay_resp.payer, agent_pub.to_string());
    assert_eq!(pay_resp.network, DEFAULT_MAINNET_CAIP2);

    let inspection: WalletInspection = serde_json::from_slice(
        &axum::body::to_bytes(r_ok.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(inspection.authorizations.len(), 1);
    assert_eq!(inspection.authorizations[0].authorization.native_context.protocol, "swig");
    assert_eq!(
        inspection.economy_summary.as_ref().unwrap().total_nominal_usd_at_risk,
        2500.0
    );
    assert_eq!(
        inspection.economy_summary.as_ref().unwrap().by_protocol_usd.get("swig"),
        Some(&2500.0)
    );

    // 4. Replaying the exact same PAYMENT-SIGNATURE -> rejected with 402!
    let r_replay = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/wallets/{agent_pub}/inspect"))
                .header("Content-Type", "application/json")
                .header("PAYMENT-SIGNATURE", &valid_hdr)
                .body(Body::from(serde_json::to_vec(&json!({ "protocols": ["swig"] })).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_replay.status(), StatusCode::PAYMENT_REQUIRED);

    // 5. Traditional Bearer API key still bypasses x402 cleanly!
    let key = create_api_key(&journal, "enterprise-tenant", "pro", 120)
        .await
        .unwrap();
    let r_bearer = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/v1/wallets/{agent_pub}/inspect"))
                .header("Authorization", format!("Bearer {}", key.api_key))
                .header("Content-Type", "application/json")
                .body(Body::from(serde_json::to_vec(&json!({ "protocols": ["swig"] })).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r_bearer.status(), StatusCode::OK);
    assert!(r_bearer.headers().get("payment-response").is_none());
}
