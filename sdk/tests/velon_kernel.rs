use arm::{AuthorizationChange, Capability, Lifecycle, NativeContext, Observability, UsageSemantics};
use catalyst_sdk::{
    ActionKind, Context, Error, actions, compile_state,
    velon_kernel::{
        ADAPTER_VERSION, FLAG_ACTIVE, FLAG_REVOKED, FLAG_UNINIT, PROTOCOL_NAME, STATE_LEN,
        SpendingKernelAdapter, State, consume_instruction, decode_state, initialize_instruction,
        revoke_instruction,
    },
    verify_transaction_diff,
};
use solana_account::Account;
use solana_pubkey::Pubkey;

fn pack_kernel_account(
    program_id: Pubkey,
    owner: Pubkey,
    delegate: Pubkey,
    cap: u64,
    spent: u64,
    expiry_slot: u64,
    flags: u64,
) -> Account {
    let mut data = vec![0u8; STATE_LEN];
    data[0..32].copy_from_slice(owner.as_ref());
    data[32..64].copy_from_slice(delegate.as_ref());
    data[64..72].copy_from_slice(&cap.to_le_bytes());
    data[72..80].copy_from_slice(&spent.to_le_bytes());
    data[80..88].copy_from_slice(&expiry_slot.to_le_bytes());
    data[88..96].copy_from_slice(&flags.to_le_bytes());
    Account {
        lamports: 1_500_000,
        data,
        owner: program_id,
        executable: false,
        rent_epoch: 0,
    }
}

fn ctx(program_id: Pubkey, observed_at: &str) -> Context {
    Context {
        program_id,
        native: NativeContext {
            protocol: PROTOCOL_NAME.into(),
            deployment: format!("solana:loader-v3:{program_id}:1"),
            program_version: "sha256:velon-kernel-test".into(),
            adapter_version: ADAPTER_VERSION.into(),
        },
        evidence: arm::EvidenceBundle {
            references: vec!["fixture:velon-kernel".into()],
            observed_at: observed_at.into(),
        },
    }
}

#[test]
fn velon_spending_kernel_adapter_compiles_diffs_and_builds_revoke_action() {
    let program_id = Pubkey::new_unique();
    let state_pubkey = Pubkey::new_unique();
    let owner = Pubkey::new_unique();
    let delegate = Pubkey::new_unique();
    let adapter = SpendingKernelAdapter::new(program_id);
    let before_ctx = ctx(program_id, "slot:100");
    let after_ctx = ctx(program_id, "slot:101");

    // 1. Uninitialized account yields empty authorization set.
    let uninit = State {
        address: state_pubkey,
        account: pack_kernel_account(program_id, owner, delegate, 0, 0, 0, FLAG_UNINIT),
        clock_slot: 100,
    };
    assert!(compile_state(&adapter, &uninit, &before_ctx).unwrap().is_empty());
    assert!(decode_state(&program_id, &uninit.account).unwrap().is_none());

    // 2. Active session with cap = 5_000, spent = 1_200, expiry_slot = 500 at slot 100.
    let active = State {
        address: state_pubkey,
        account: pack_kernel_account(program_id, owner, delegate, 5_000, 1_200, 500, FLAG_ACTIVE),
        clock_slot: 100,
    };
    let auths = compile_state(&adapter, &active, &before_ctx).unwrap();
    assert_eq!(auths.len(), 1);
    let auth = &auths[0];
    assert_eq!(auth.capability, Capability::Spend);
    assert_eq!(
        auth.usage,
        UsageSemantics::Cumulative {
            remaining: Some(3_800)
        }
    );
    assert_eq!(
        auth.lifecycle,
        Lifecycle::Active {
            valid_from: None,
            valid_until: None
        }
    );
    assert_eq!(auth.observability, Observability::Partial);

    // 3. Actions emits the canonical owner-signed op=3 Revoke instruction.
    let revoke_actions = actions(&adapter, auth, &active, &before_ctx).unwrap();
    assert_eq!(revoke_actions.len(), 1);
    assert_eq!(revoke_actions[0].kind, ActionKind::Revoke);
    let expected_revoke = revoke_instruction(program_id, state_pubkey, owner);
    assert_eq!(revoke_actions[0].instructions, vec![expected_revoke.clone()]);

    // 4. verify_transaction_diff confirms exact transition Active -> Revoked.
    let revoked = State {
        address: state_pubkey,
        account: pack_kernel_account(program_id, owner, delegate, 5_000, 1_200, 500, FLAG_REVOKED),
        clock_slot: 101,
    };
    let changes = verify_transaction_diff(
        &adapter,
        &[expected_revoke],
        &active,
        &before_ctx,
        &revoked,
        &after_ctx,
    )
    .unwrap();
    assert_eq!(changes.len(), 1);
    match &changes[0] {
        AuthorizationChange::Changed { before, after } => {
            assert!(matches!(before.lifecycle, Lifecycle::Active { .. }));
            assert_eq!(after.lifecycle, Lifecycle::Revoked);
            assert_eq!(after.observability, Observability::Exact);
        }
        other => panic!("expected Changed, got {other:?}"),
    }

    // 5. Revoked state emits zero further revoke actions.
    let revoked_auths = compile_state(&adapter, &revoked, &after_ctx).unwrap();
    assert_eq!(revoked_auths.len(), 1);
    assert_eq!(revoked_auths[0].lifecycle, Lifecycle::Revoked);
    assert!(
        actions(&adapter, &revoked_auths[0], &revoked, &after_ctx)
            .unwrap()
            .is_empty()
    );

    // 6. Expired session compiles as Suspended with Exact observability.
    let expired = State {
        address: state_pubkey,
        account: pack_kernel_account(program_id, owner, delegate, 5_000, 1_200, 500, FLAG_ACTIVE),
        clock_slot: 500,
    };
    let expired_auths = compile_state(&adapter, &expired, &before_ctx).unwrap();
    assert_eq!(expired_auths[0].lifecycle, Lifecycle::Suspended);
    assert_eq!(expired_auths[0].observability, Observability::Exact);

    // 7. Reject wrong owner or malformed length fail-closed.
    let mut bad_owner = active.account.clone();
    bad_owner.owner = Pubkey::new_unique();
    assert!(matches!(
        decode_state(&program_id, &bad_owner),
        Err(Error::InvalidState(_))
    ));
    let mut bad_len = active.account.clone();
    bad_len.data.truncate(64);
    assert!(matches!(
        decode_state(&program_id, &bad_len),
        Err(Error::InvalidState(_))
    ));

    // 8. Check instruction builders encode exact wire lengths.
    let init_ix = initialize_instruction(program_id, state_pubkey, owner, delegate, 5_000, 500);
    assert_eq!(init_ix.data.len(), 49);
    assert_eq!(init_ix.data[0], 1);
    let consume_ix = consume_instruction(program_id, state_pubkey, delegate, 250);
    assert_eq!(consume_ix.data.len(), 9);
    assert_eq!(consume_ix.data[0], 2);
}
