use arm::{
    AuthorityKind, AuthorizationChange, Availability, Capability, Constraint, ConstraintExpr,
    EvidenceBundle, Lifecycle, NativeContext, Principal, Resource, UsageSemantics,
};
use catalyst_sdk::{
    actions, compile_state, diff_transaction,
    spending_authority::{
        grant_spend_id, policy_revoke_id, revoke_agent_instruction, session_spend_id,
        SpendingAuthorityAdapter, State, ADAPTER_VERSION, DEPLOYMENT, GRANT_DISCRIMINATOR,
        GRANT_SEED, GRANT_SPACE, LEGACY_SPL_TOKEN_PROGRAM_ID, PAYMENT_RECEIPT_DISCRIMINATOR,
        POLICY_DISCRIMINATOR, POLICY_SEED, POLICY_SPACE, POLICY_VERSION, PROGRAM_ID,
        PROGRAM_VERSION, PROTOCOL_NAME, REVOKE_AGENT_DISCRIMINATOR, SESSION_DISCRIMINATOR,
        SESSION_SEED, SESSION_SPACE,
    },
    verify_transaction_diff, ActionKind, Adapter, Context, Error,
};
use sha2::{Digest, Sha256};
use solana_account::Account;
use solana_pubkey::{pubkey, Pubkey};

const TOKEN_2022_PROGRAM_ID: Pubkey = pubkey!("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");

fn test_context() -> Context {
    Context {
        program_id: PROGRAM_ID,
        native: NativeContext {
            protocol: PROTOCOL_NAME.into(),
            deployment: DEPLOYMENT.into(),
            program_version: PROGRAM_VERSION.into(),
            adapter_version: ADAPTER_VERSION.into(),
        },
        evidence: EvidenceBundle {
            references: vec!["spec:tsix:spending_authority:rs10-fixture".into()],
            observed_at: "spec:tsix:finalized:100".into(),
        },
    }
}

fn pda_policy(owner: Pubkey, policy_id: u64) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        &[POLICY_SEED, owner.as_ref(), &policy_id.to_le_bytes()],
        &PROGRAM_ID,
    )
}

fn pda_grant(policy_pda: Pubkey, agent: Pubkey) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        &[GRANT_SEED, policy_pda.as_ref(), agent.as_ref()],
        &PROGRAM_ID,
    )
}

fn pda_session(grant_pda: Pubkey, session_id: u64) -> (Pubkey, u8) {
    Pubkey::find_program_address(
        &[SESSION_SEED, grant_pda.as_ref(), &session_id.to_le_bytes()],
        &PROGRAM_ID,
    )
}

#[allow(clippy::too_many_arguments)]
fn encode_policy(
    owner: Pubkey,
    policy_id: u64,
    mint: Pubkey,
    vault: Pubkey,
    lifetime_limit: u64,
    spent: u64,
    reserved: u64,
    version: u8,
) -> (Pubkey, Account) {
    let (pda, bump) = pda_policy(owner, policy_id);
    let mut data = Vec::with_capacity(POLICY_SPACE);
    data.extend_from_slice(&POLICY_DISCRIMINATOR);
    data.extend_from_slice(owner.as_ref());
    data.extend_from_slice(&policy_id.to_le_bytes());
    data.extend_from_slice(mint.as_ref());
    data.extend_from_slice(vault.as_ref());
    data.extend_from_slice(&lifetime_limit.to_le_bytes());
    data.extend_from_slice(&spent.to_le_bytes());
    data.extend_from_slice(&reserved.to_le_bytes());
    data.push(version);
    data.push(bump);
    assert_eq!(data.len(), POLICY_SPACE);
    (
        pda,
        Account {
            lamports: 2_000_000,
            data,
            owner: PROGRAM_ID,
            executable: false,
            rent_epoch: 0,
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn encode_grant(
    policy_pda: Pubkey,
    agent: Pubkey,
    recipient: Pubkey,
    lifetime_limit: u64,
    spent: u64,
    reserved: u64,
    active: bool,
) -> (Pubkey, Account) {
    let (pda, bump) = pda_grant(policy_pda, agent);
    let mut data = Vec::with_capacity(GRANT_SPACE);
    data.extend_from_slice(&GRANT_DISCRIMINATOR);
    data.extend_from_slice(policy_pda.as_ref());
    data.extend_from_slice(agent.as_ref());
    data.extend_from_slice(recipient.as_ref());
    data.extend_from_slice(&lifetime_limit.to_le_bytes());
    data.extend_from_slice(&spent.to_le_bytes());
    data.extend_from_slice(&reserved.to_le_bytes());
    data.push(u8::from(active));
    data.push(bump);
    assert_eq!(data.len(), GRANT_SPACE);
    (
        pda,
        Account {
            lamports: 2_000_000,
            data,
            owner: PROGRAM_ID,
            executable: false,
            rent_epoch: 0,
        },
    )
}

fn encode_session(
    grant_pda: Pubkey,
    session_id: u64,
    maximum: u64,
    settled_amount: u64,
    expires_at: i64,
    status: u8,
) -> (Pubkey, Account) {
    let (pda, bump) = pda_session(grant_pda, session_id);
    let mut data = Vec::with_capacity(SESSION_SPACE);
    data.extend_from_slice(&SESSION_DISCRIMINATOR);
    data.extend_from_slice(grant_pda.as_ref());
    data.extend_from_slice(&session_id.to_le_bytes());
    data.extend_from_slice(&maximum.to_le_bytes());
    data.extend_from_slice(&settled_amount.to_le_bytes());
    data.extend_from_slice(&expires_at.to_le_bytes());
    data.push(status);
    data.push(bump);
    assert_eq!(data.len(), SESSION_SPACE);
    (
        pda,
        Account {
            lamports: 1_500_000,
            data,
            owner: PROGRAM_ID,
            executable: false,
            rent_epoch: 0,
        },
    )
}

fn pk(seed: u8) -> Pubkey {
    Pubkey::new_from_array([seed; 32])
}

#[test]
fn discriminators_and_legacy_spl_match_anchor_sha256_spec() {
    assert_eq!(POLICY_DISCRIMINATOR, Sha256::digest(b"account:Policy")[..8]);
    assert_eq!(GRANT_DISCRIMINATOR, Sha256::digest(b"account:Grant")[..8]);
    assert_eq!(
        SESSION_DISCRIMINATOR,
        Sha256::digest(b"account:Session")[..8]
    );
    assert_eq!(
        PAYMENT_RECEIPT_DISCRIMINATOR,
        Sha256::digest(b"account:PaymentReceipt")[..8]
    );
    assert_eq!(
        REVOKE_AGENT_DISCRIMINATOR,
        Sha256::digest(b"global:revoke_agent")[..8]
    );
    assert_eq!(LEGACY_SPL_TOKEN_PROGRAM_ID, spl_token_interface::id());
}

#[test]
fn full_lifecycle_projection_policy_grant_session_and_conservative_remaining() {
    let owner = pk(1);
    let mint = pk(2);
    let vault = pk(3);
    let agent = pk(10);
    let recipient = pk(20);

    // Org limit 100 with 20 spent + 50 reserved -> policy_avail = 30.
    // Grant limit 90 with 10 spent + 50 reserved -> grant_avail = 30? Make grant_avail = 40
    // (limit 100, spent 10, reserved 50) so policy_avail = 30 strictly clamps remaining to 30.
    let policy = encode_policy(owner, 42, mint, vault, 100, 20, 50, POLICY_VERSION);
    let grant = encode_grant(policy.0, agent, recipient, 100, 10, 50, true);
    let session = encode_session(grant.0, 7, 50, 0, 200, 0);

    let state = State {
        policy: policy.clone(),
        token_program: LEGACY_SPL_TOKEN_PROGRAM_ID,
        grants: vec![grant.clone()],
        sessions: vec![session.clone()],
    };

    let reqs = SpendingAuthorityAdapter.source_requirements(&state);
    assert!(reqs.clock);
    assert_eq!(reqs.accounts, vec![policy.0, vault, grant.0, session.0]);

    let auths = compile_state(&SpendingAuthorityAdapter, &state, &test_context()).unwrap();
    assert_eq!(auths.len(), 3);

    // 1. Policy administrative RevokeAuthority.
    let policy_auth = &auths[0];
    assert_eq!(policy_auth.id, policy_revoke_id(policy.0));
    assert_eq!(policy_auth.capability, Capability::RevokeAuthority);
    assert_eq!(policy_auth.authority_kind, AuthorityKind::Administrative);
    assert_eq!(
        policy_auth.principal,
        Principal::Identity(owner.to_string())
    );
    assert_eq!(
        policy_auth.subject,
        arm::Subject::Resource(Resource {
            namespace: "solana:account".into(),
            id: policy.0.to_string(),
        })
    );
    assert_eq!(policy_auth.resource.id, vault.to_string());

    // 2. Active Grant Direct Spend with conservative remaining = min(40, 30) = 30.
    let grant_auth = &auths[1];
    assert_eq!(grant_auth.id, grant_spend_id(grant.0));
    assert_eq!(grant_auth.capability, Capability::Spend);
    assert_eq!(grant_auth.authority_kind, AuthorityKind::Direct);
    assert_eq!(grant_auth.principal, Principal::Identity(agent.to_string()));
    assert_eq!(grant_auth.resource.id, vault.to_string());
    assert_eq!(
        grant_auth.usage,
        UsageSemantics::Cumulative {
            remaining: Some(30),
        }
    );
    assert_eq!(
        grant_auth.constraints,
        ConstraintExpr::All(vec![
            ConstraintExpr::Constraint(Constraint::AmountAtMost {
                asset: Resource {
                    namespace: "solana:mint".into(),
                    id: mint.to_string(),
                },
                amount: 100,
            }),
            ConstraintExpr::Constraint(Constraint::Recipient {
                principal: Principal::Identity(recipient.to_string()),
            }),
            ConstraintExpr::Constraint(Constraint::AllowedProgram {
                program: Resource {
                    namespace: "solana:account".into(),
                    id: LEGACY_SPL_TOKEN_PROGRAM_ID.to_string(),
                },
            }),
        ])
    );
    assert_eq!(
        grant_auth.availability_at(100).unwrap(),
        Availability::Conditional
    );

    // 3. Open Session Derived Spend bounded by expires_at = 200 (half-open [_, 200)).
    let session_auth = &auths[2];
    assert_eq!(session_auth.id, session_spend_id(session.0));
    assert_eq!(session_auth.capability, Capability::Spend);
    assert_eq!(
        session_auth.authority_kind,
        AuthorityKind::Derived {
            parents: vec![grant_spend_id(grant.0)],
        }
    );
    assert_eq!(
        session_auth.usage,
        UsageSemantics::OneShot {
            consumed: Some(false),
        }
    );
    assert_eq!(
        session_auth.lifecycle,
        Lifecycle::Active {
            valid_from: None,
            valid_until: Some(200),
        }
    );
    assert_eq!(
        session_auth.constraints,
        ConstraintExpr::All(vec![
            ConstraintExpr::Constraint(Constraint::AmountAtMost {
                asset: Resource {
                    namespace: "solana:mint".into(),
                    id: mint.to_string(),
                },
                amount: 50,
            }),
            ConstraintExpr::Constraint(Constraint::Recipient {
                principal: Principal::Identity(recipient.to_string()),
            }),
            ConstraintExpr::Constraint(Constraint::AllowedProgram {
                program: Resource {
                    namespace: "solana:account".into(),
                    id: LEGACY_SPL_TOKEN_PROGRAM_ID.to_string(),
                },
            }),
            ConstraintExpr::Constraint(Constraint::Before { unix_seconds: 200 }),
        ])
    );
    // Derived authorities stay Unknown before expiry and flip Inactive at exact expiry.
    assert_eq!(
        session_auth.availability_at(199).unwrap(),
        Availability::Unknown
    );
    assert_eq!(
        session_auth.availability_at(200).unwrap(),
        Availability::Inactive
    );
}

#[test]
fn rs10_shared_budget_contention_drop_and_partial_settle_recovery() {
    let owner = pk(1);
    let mint = pk(2);
    let vault = pk(3);
    let agent1 = pk(10);
    let agent2 = pk(11);
    let recip1 = pk(20);
    let recip2 = pk(21);
    let ctx = test_context();

    let grant_remaining = |state: &State, grant_pda: Pubkey| -> u64 {
        let auths = compile_state(&SpendingAuthorityAdapter, state, &ctx).unwrap();
        let target = grant_spend_id(grant_pda);
        let auth = auths.iter().find(|a| a.id == target).unwrap();
        match auth.usage {
            UsageSemantics::Cumulative { remaining } => remaining.unwrap(),
            ref other => panic!("expected cumulative usage, got {other:?}"),
        }
    };

    // Phase 0: 100 shared org limit, two oversubscribed grants (80 each).
    let p0 = encode_policy(owner, 10, mint, vault, 100, 0, 0, POLICY_VERSION);
    let g1_0 = encode_grant(p0.0, agent1, recip1, 80, 0, 0, true);
    let g2_0 = encode_grant(p0.0, agent2, recip2, 80, 0, 0, true);
    let s0 = State {
        policy: p0.clone(),
        token_program: LEGACY_SPL_TOKEN_PROGRAM_ID,
        grants: vec![g1_0.clone(), g2_0.clone()],
        sessions: vec![],
    };
    assert_eq!(grant_remaining(&s0, g1_0.0), 80);
    assert_eq!(grant_remaining(&s0, g2_0.0), 80);

    // Phase 1: Agent 1 reserves a 50-unit session. Both grants drop under shared 100 org cap:
    // grant1 -> min(80 - 50, 100 - 50) = 30; grant2 -> min(80, 100 - 50) = 50 (< 60 directPay).
    let p1 = encode_policy(owner, 10, mint, vault, 100, 0, 50, POLICY_VERSION);
    let g1_1 = encode_grant(p1.0, agent1, recip1, 80, 0, 50, true);
    let sess_open = encode_session(g1_1.0, 1, 50, 0, 300, 0);
    let s1 = State {
        policy: p1,
        token_program: LEGACY_SPL_TOKEN_PROGRAM_ID,
        grants: vec![g1_1.clone(), g2_0.clone()],
        sessions: vec![sess_open],
    };
    assert_eq!(grant_remaining(&s1, g1_1.0), 30);
    assert_eq!(grant_remaining(&s1, g2_0.0), 50);

    // Phase 2: Agent 1 settles its 50-unit session at 30, releasing 20 back to the shared cap:
    // grant1 -> min(80 - 30, 100 - 30) = 50; grant2 -> min(80, 100 - 30) = 70 (>= 60 directPay).
    let p2 = encode_policy(owner, 10, mint, vault, 100, 30, 0, POLICY_VERSION);
    let g1_2 = encode_grant(p2.0, agent1, recip1, 80, 30, 0, true);
    let sess_settled = encode_session(g1_2.0, 1, 50, 30, 300, 1);
    let s2 = State {
        policy: p2,
        token_program: LEGACY_SPL_TOKEN_PROGRAM_ID,
        grants: vec![g1_2.clone(), g2_0.clone()],
        sessions: vec![sess_settled.clone()],
    };
    assert_eq!(grant_remaining(&s2, g1_2.0), 50);
    assert_eq!(grant_remaining(&s2, g2_0.0), 70);

    let auths_after_settle = compile_state(&SpendingAuthorityAdapter, &s2, &ctx).unwrap();
    assert!(
        !auths_after_settle
            .iter()
            .any(|a| a.id == session_spend_id(sess_settled.0)),
        "settled session must not emit active spend authority"
    );
}

#[test]
fn post_revocation_diff_removes_grant_spend_while_open_session_stays_bounded() {
    let owner = pk(1);
    let mint = pk(2);
    let vault = pk(3);
    let agent1 = pk(10);
    let agent2 = pk(11);
    let recip1 = pk(20);
    let recip2 = pk(21);
    let ctx = test_context();

    let policy = encode_policy(owner, 15, mint, vault, 100, 0, 50, POLICY_VERSION);
    let grant1_active = encode_grant(policy.0, agent1, recip1, 100, 0, 50, true);
    let grant1_revoked = encode_grant(policy.0, agent1, recip1, 100, 0, 50, false);
    let grant2_active = encode_grant(policy.0, agent2, recip2, 100, 0, 0, true);
    let open_session = encode_session(grant1_active.0, 1, 50, 0, 250, 0);

    let before = State {
        policy: policy.clone(),
        token_program: LEGACY_SPL_TOKEN_PROGRAM_ID,
        grants: vec![grant1_active.clone(), grant2_active.clone()],
        sessions: vec![open_session.clone()],
    };
    let after = State {
        policy: policy.clone(),
        token_program: LEGACY_SPL_TOKEN_PROGRAM_ID,
        grants: vec![grant1_revoked, grant2_active.clone()],
        sessions: vec![open_session.clone()],
    };

    let before_auths = compile_state(&SpendingAuthorityAdapter, &before, &ctx).unwrap();
    assert_eq!(before_auths.len(), 4);

    let policy_auth = &before_auths[0];
    let grant1_auth = &before_auths[1];
    let session_auth = &before_auths[3];

    // Only active Direct Grant spend authorizations expose a Revoke action.
    assert_eq!(
        actions(&SpendingAuthorityAdapter, policy_auth, &before, &ctx).unwrap_err(),
        Error::UnsupportedOperation
    );
    assert_eq!(
        actions(&SpendingAuthorityAdapter, session_auth, &before, &ctx).unwrap_err(),
        Error::UnsupportedOperation
    );

    let revoke_actions = actions(&SpendingAuthorityAdapter, grant1_auth, &before, &ctx).unwrap();
    let [action] = revoke_actions.as_slice() else {
        panic!("expected one revoke action");
    };
    assert_eq!(action.kind, ActionKind::Revoke);
    assert_eq!(action.authorization_id, grant_spend_id(grant1_active.0));
    assert_eq!(
        action.instructions,
        vec![revoke_agent_instruction(policy.0, owner, grant1_active.0)]
    );

    // verify_transaction_diff confirms revoke_agent removes ONLY grant1 spend authority while
    // leaving Policy revoke, sibling grant2 spend, and grant1's open session intact.
    let changes = verify_transaction_diff(
        &SpendingAuthorityAdapter,
        &action.instructions,
        &before,
        &ctx,
        &after,
        &ctx,
    )
    .unwrap();
    assert_eq!(
        changes,
        vec![AuthorizationChange::Removed {
            authorization: Box::new(grant1_auth.clone()),
        }]
    );

    // Post-revocation state retains open session bounded until expires_at = 250.
    let after_auths = compile_state(&SpendingAuthorityAdapter, &after, &ctx).unwrap();
    assert_eq!(after_auths.len(), 3);
    assert!(!after_auths
        .iter()
        .any(|a| a.id == grant_spend_id(grant1_active.0)));
    assert!(after_auths
        .iter()
        .any(|a| a.id == policy_revoke_id(policy.0)));
    assert!(after_auths
        .iter()
        .any(|a| a.id == grant_spend_id(grant2_active.0)));
    let surviving_session = after_auths
        .iter()
        .find(|a| a.id == session_spend_id(open_session.0))
        .expect("open session must remain settleable until expires_at after grant revocation");
    assert_eq!(
        surviving_session.lifecycle,
        Lifecycle::Active {
            valid_from: None,
            valid_until: Some(250),
        }
    );
    assert_eq!(
        surviving_session.availability_at(250).unwrap(),
        Availability::Inactive
    );

    // Re-running revoke_agent on an already revoked grant or with a forged signer is rejected.
    assert_eq!(
        diff_transaction(
            &SpendingAuthorityAdapter,
            &action.instructions,
            &after,
            &ctx
        )
        .unwrap_err(),
        Error::UnsupportedOperation
    );
    let forged = vec![revoke_agent_instruction(policy.0, agent1, grant1_active.0)];
    assert_eq!(
        diff_transaction(&SpendingAuthorityAdapter, &forged, &before, &ctx).unwrap_err(),
        Error::UnsupportedOperation
    );
}

#[test]
fn terminal_settled_and_closed_sessions_emit_no_active_spend() {
    let owner = pk(1);
    let mint = pk(2);
    let vault = pk(3);
    let agent = pk(10);
    let recipient = pk(20);
    let ctx = test_context();

    let policy = encode_policy(owner, 99, mint, vault, 100, 30, 0, POLICY_VERSION);
    let grant = encode_grant(policy.0, agent, recipient, 100, 30, 0, true);
    let settled = encode_session(grant.0, 1, 50, 30, 200, 1);
    let closed = encode_session(grant.0, 2, 40, 0, 200, 2);

    let state = State {
        policy: policy.clone(),
        token_program: LEGACY_SPL_TOKEN_PROGRAM_ID,
        grants: vec![grant.clone()],
        sessions: vec![settled.clone(), closed.clone()],
    };
    let auths = compile_state(&SpendingAuthorityAdapter, &state, &ctx).unwrap();
    assert_eq!(auths.len(), 2);
    assert_eq!(auths[0].id, policy_revoke_id(policy.0));
    assert_eq!(auths[1].id, grant_spend_id(grant.0));
    assert!(!auths.iter().any(|a| a.id == session_spend_id(settled.0)));
    assert!(!auths.iter().any(|a| a.id == session_spend_id(closed.0)));

    // Uninitialized default policy with no child accounts compiles to empty authority set.
    let empty = State {
        policy: (policy.0, Account::default()),
        token_program: LEGACY_SPL_TOKEN_PROGRAM_ID,
        grants: vec![],
        sessions: vec![],
    };
    assert!(compile_state(&SpendingAuthorityAdapter, &empty, &ctx)
        .unwrap()
        .is_empty());
}

#[test]
fn fail_closed_negative_cases() {
    let owner = pk(1);
    let mint = pk(2);
    let vault = pk(3);
    let agent = pk(10);
    let recipient = pk(20);
    let ctx = test_context();

    let base_state = || {
        let policy = encode_policy(owner, 7, mint, vault, 100, 10, 50, POLICY_VERSION);
        let grant = encode_grant(policy.0, agent, recipient, 100, 10, 50, true);
        let session = encode_session(grant.0, 1, 50, 0, 200, 0);
        State {
            policy,
            token_program: LEGACY_SPL_TOKEN_PROGRAM_ID,
            grants: vec![grant],
            sessions: vec![session],
        }
    };

    // Baseline compiles cleanly.
    assert_eq!(
        compile_state(&SpendingAuthorityAdapter, &base_state(), &ctx)
            .unwrap()
            .len(),
        3
    );

    type Mutation = fn(&mut State);
    let invalid_mutations: [(&str, Mutation); 18] = [
        ("bad policy discriminator", |s| s.policy.1.data[0] ^= 1),
        ("bad grant discriminator", |s| s.grants[0].1.data[0] ^= 1),
        ("bad session discriminator", |s| {
            s.sessions[0].1.data[0] ^= 1
        }),
        ("truncated policy payload", |s| {
            s.policy.1.data.truncate(POLICY_SPACE - 1)
        }),
        ("trailing byte on policy", |s| s.policy.1.data.push(0)),
        ("truncated grant payload", |s| {
            s.grants[0].1.data.truncate(GRANT_SPACE - 1)
        }),
        ("truncated session payload", |s| {
            s.sessions[0].1.data.truncate(SESSION_SPACE - 1)
        }),
        ("wrong policy version 0", |s| s.policy.1.data[136] = 0),
        ("wrong policy version 2", |s| s.policy.1.data[136] = 2),
        ("Token-2022 token program rejected", |s| {
            s.token_program = TOKEN_2022_PROGRAM_ID
        }),
        ("unknown token program rejected", |s| {
            s.token_program = pk(99)
        }),
        ("mismatched grant.policy", |s| {
            let other_policy = encode_policy(pk(1), 8, pk(2), pk(3), 100, 0, 0, POLICY_VERSION);
            s.grants[0] = encode_grant(other_policy.0, pk(10), pk(20), 100, 0, 50, true);
        }),
        ("self-vault recipient rejected", |s| {
            s.grants[0] = encode_grant(s.policy.0, pk(10), pk(3), 100, 10, 50, true);
        }),
        ("wrong policy owner program", |s| {
            s.policy.1.owner = Pubkey::default()
        }),
        ("invalid grant active bool byte", |s| {
            s.grants[0].1.data[128] = 2
        }),
        ("invalid session status enum byte", |s| {
            s.sessions[0].1.data[72] = 3
        }),
        ("open session with non-zero settled_amount", |s| {
            s.sessions[0].1.data[56..64].copy_from_slice(&1u64.to_le_bytes());
        }),
        ("policy spent + reserved exceeds lifetime_limit", |s| {
            s.policy.1.data[120..128].copy_from_slice(&60u64.to_le_bytes());
        }),
    ];

    for (label, mutate) in invalid_mutations {
        let mut state = base_state();
        mutate(&mut state);
        let err = compile_state(&SpendingAuthorityAdapter, &state, &ctx).unwrap_err();
        assert!(
            matches!(err, Error::InvalidState(_)),
            "case '{label}' expected InvalidState, got {err:?}"
        );
    }

    // Unknown program version fails with UnsupportedVersion; empty evidence fails with InsufficientEvidence.
    let mut bad_ctx = test_context();
    bad_ctx.native.program_version = "spec:tsix-spending-authority:v99".into();
    assert_eq!(
        compile_state(&SpendingAuthorityAdapter, &base_state(), &bad_ctx).unwrap_err(),
        Error::UnsupportedVersion
    );

    let mut no_ev = test_context();
    no_ev.evidence.references.clear();
    assert_eq!(
        compile_state(&SpendingAuthorityAdapter, &base_state(), &no_ev).unwrap_err(),
        Error::InsufficientEvidence
    );
}
