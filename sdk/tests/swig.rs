use arm::{Capability, Constraint, ConstraintExpr, EvidenceBundle, NativeContext, Observability, Principal, UsageSemantics};
use catalyst_sdk::{
    Adapter, Context, Error, compile_state,
    swig::{
        ACTION_HEADER_LEN, DecodedAction, DecodedAuthority, POSITION_LEN, PROGRAM_ID,
        SWIG_HEADER_LEN, State, SwigWalletAdapter, WRAPPED_SOL_MINT, decode_account,
        derive_swig_wallet_address, wallet_references_key,
    },
};
use solana_account::Account;
use solana_pubkey::Pubkey;

fn build_action_bytes(action_type: u16, payload: &[u8], boundary: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(ACTION_HEADER_LEN + payload.len());
    out.extend_from_slice(&action_type.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    out.extend_from_slice(&boundary.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn build_swig_account(roles: &[(u32, u16, Vec<u8>, Vec<(u16, Vec<u8>)>)]) -> Account {
    let mut header = vec![0u8; SWIG_HEADER_LEN];
    header[0] = 1; // Discriminator::SwigConfigAccount
    header[1] = 254; // bump
    header[2..34].copy_from_slice(&[7u8; 32]); // id
    header[34..36].copy_from_slice(&(roles.len() as u16).to_le_bytes());
    header[36..40].copy_from_slice(&(roles.len() as u32).to_le_bytes());
    header[40] = 253; // wallet_bump

    let mut roles_buf = Vec::new();
    for (role_id, auth_type, auth_bytes, actions) in roles {
        let mut actions_buf = Vec::new();
        for (a_type, a_payload) in actions {
            let next_boundary = (actions_buf.len() + ACTION_HEADER_LEN + a_payload.len()) as u32;
            actions_buf.extend_from_slice(&build_action_bytes(*a_type, a_payload, next_boundary));
        }
        let role_boundary = (roles_buf.len() + POSITION_LEN + auth_bytes.len() + actions_buf.len()) as u32;
        roles_buf.extend_from_slice(&auth_type.to_le_bytes());
        roles_buf.extend_from_slice(&(auth_bytes.len() as u16).to_le_bytes());
        roles_buf.extend_from_slice(&(actions.len() as u16).to_le_bytes());
        roles_buf.extend_from_slice(&0_u16.to_le_bytes()); // padding
        roles_buf.extend_from_slice(&role_id.to_le_bytes());
        roles_buf.extend_from_slice(&role_boundary.to_le_bytes());
        roles_buf.extend_from_slice(auth_bytes);
        roles_buf.extend_from_slice(&actions_buf);
    }

    let mut data = header;
    data.extend_from_slice(&roles_buf);
    Account {
        lamports: 10_000_000,
        data,
        owner: PROGRAM_ID,
        executable: false,
        rent_epoch: 0,
    }
}

fn test_context() -> Context {
    Context {
        program_id: PROGRAM_ID,
        native: NativeContext {
            protocol: "swig".into(),
            deployment: "solana:mainnet:swig".into(),
            program_version: "sha256:swig".into(),
            adapter_version: "0.1".into(),
        },
        evidence: EvidenceBundle {
            references: vec!["solana:account:swig".into()],
            observed_at: "slot:454547887".into(),
        },
    }
}

#[test]
fn decodes_and_compiles_swig_ed25519_session_passkey_and_spending_limits() {
    let swig_addr = Pubkey::new_unique();
    let root_key = Pubkey::new_unique();
    let agent_root = Pubkey::new_unique();
    let agent_session = Pubkey::new_unique();
    let usdc_mint = Pubkey::new_unique();
    let dest = Pubkey::new_unique();
    let jupiter_prog = Pubkey::new_unique();

    // Role 0: Ed25519 root with Permission::All (7)
    let role0_auth = root_key.to_bytes().to_vec();
    let role0_actions = vec![(7_u16, vec![])];

    // Role 1: Ed25519Session (active until slot 500_000_000) with:
    //   - TokenLimit (5): 500 USDC
    //   - SolDestinationLimit (16): 2 SOL to dest
    //   - Program (3): jupiter_prog
    let mut role1_auth = Vec::with_capacity(80);
    role1_auth.extend_from_slice(agent_root.as_ref());
    role1_auth.extend_from_slice(agent_session.as_ref());
    role1_auth.extend_from_slice(&1000_u64.to_le_bytes()); // max_session_length
    role1_auth.extend_from_slice(&500_000_000_u64.to_le_bytes()); // current_session_expiration

    let mut token_limit_payload = Vec::with_capacity(40);
    token_limit_payload.extend_from_slice(usdc_mint.as_ref());
    token_limit_payload.extend_from_slice(&500_000_000_u64.to_le_bytes());

    let mut sol_dest_payload = Vec::with_capacity(40);
    sol_dest_payload.extend_from_slice(dest.as_ref());
    sol_dest_payload.extend_from_slice(&2_000_000_000_u64.to_le_bytes());

    let role1_actions = vec![
        (5_u16, token_limit_payload),
        (16_u16, sol_dest_payload),
        (3_u16, jupiter_prog.to_bytes().to_vec()),
    ];

    // Role 2: Secp256r1 passkey (type 5) with TokenRecurringLimit (6)
    let passkey_bytes = vec![0x02; 33];
    let mut tok_rec_payload = Vec::with_capacity(64);
    tok_rec_payload.extend_from_slice(usdc_mint.as_ref());
    tok_rec_payload.extend_from_slice(&216_000_u64.to_le_bytes()); // window_slots
    tok_rec_payload.extend_from_slice(&100_000_000_u64.to_le_bytes()); // limit
    tok_rec_payload.extend_from_slice(&75_000_000_u64.to_le_bytes()); // current
    tok_rec_payload.extend_from_slice(&454_000_000_u64.to_le_bytes()); // last_reset
    let role2_actions = vec![(6_u16, tok_rec_payload)];

    let account = build_swig_account(&[
        (0, 1, role0_auth, role0_actions),
        (1, 2, role1_auth, role1_actions),
        (2, 5, passkey_bytes, role2_actions),
    ]);

    let decoded = decode_account(swig_addr, &account).unwrap().unwrap();
    assert_eq!(decoded.role_count, 3);
    assert_eq!(decoded.wallet_address, derive_swig_wallet_address(&swig_addr));
    assert!(wallet_references_key(&decoded, &root_key));
    assert!(wallet_references_key(&decoded, &agent_session));
    assert!(!wallet_references_key(&decoded, &Pubkey::new_unique()));
    assert!(matches!(
        decoded.roles[1].authority,
        DecodedAuthority::Ed25519Session { .. }
    ));
    assert!(matches!(
        decoded.roles[1].actions[0],
        DecodedAction::TokenLimit { current_amount: 500_000_000, .. }
    ));

    // Active session at slot 454_547_887: Principal::AnyOf([agent_root, agent_session])
    let state_active = State {
        address: swig_addr,
        account: account.clone(),
        clock_slot: 454_547_887,
    };
    let ctx = test_context();
    let grants = compile_state(&SwigWalletAdapter, &state_active, &ctx).unwrap();
    // Role 0: 2 grants (spend + manage), Role 1: 3 grants, Role 2: 1 grant = 6 total
    assert_eq!(grants.len(), 6);

    let tok_grant = grants
        .iter()
        .find(|g| g.id.ends_with(":role:1:0:token-limit"))
        .unwrap();
    assert_eq!(tok_grant.capability, Capability::Spend);
    assert_eq!(
        tok_grant.principal,
        Principal::AnyOf(vec![
            Principal::Identity(agent_root.to_string()),
            Principal::Identity(agent_session.to_string()),
        ])
    );
    assert_eq!(
        tok_grant.usage,
        UsageSemantics::Cumulative {
            remaining: Some(500_000_000)
        }
    );

    let sol_dest_grant = grants
        .iter()
        .find(|g| g.id.ends_with(":role:1:1:sol-dest-limit"))
        .unwrap();
    match &sol_dest_grant.constraints {
        ConstraintExpr::All(items) => {
            assert_eq!(items.len(), 2);
            assert!(matches!(
                &items[0],
                ConstraintExpr::Constraint(Constraint::AmountAtMost { asset, amount: 2_000_000_000 })
                    if asset.id == WRAPPED_SOL_MINT
            ));
        }
        other => panic!("expected All constraint, got {other:?}"),
    }

    let passkey_grant = grants
        .iter()
        .find(|g| g.id.ends_with(":role:2:0:token-recurring"))
        .unwrap();
    assert_eq!(passkey_grant.observability, Observability::Partial);
    assert!(matches!(
        &passkey_grant.principal,
        Principal::Identity(id) if id.starts_with("secp256r1:")
    ));

    // After session expiration (slot 500_000_001), session key drops out of Principal!
    let state_expired = State {
        address: swig_addr,
        account,
        clock_slot: 500_000_001,
    };
    let expired_grants = compile_state(&SwigWalletAdapter, &state_expired, &ctx).unwrap();
    let tok_expired = expired_grants
        .iter()
        .find(|g| g.id.ends_with(":role:1:0:token-limit"))
        .unwrap();
    assert_eq!(tok_expired.principal, Principal::Identity(agent_root.to_string()));

    // Read-only: actions() strictly fails closed with UnsupportedOperation.
    assert_eq!(
        SwigWalletAdapter.actions(tok_grant, &state_active, &ctx),
        Err(Error::UnsupportedOperation)
    );
}
