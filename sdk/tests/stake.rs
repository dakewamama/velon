use arm::{
    Availability, Capability, Constraint, ConstraintExpr, EvidenceBundle, Lifecycle, NativeContext,
    Observability, Principal,
};
use catalyst_sdk::{
    self as sdk, Error,
    stake::{
        BunkerPosture, PROGRAM_ID, STAKE_ACCOUNT_SIZE, StakeAccountAdapter, State, assess_bunker,
        bunker_posture,
    },
};
use solana_account::Account;
use solana_pubkey::Pubkey;

const NOW_TS: i64 = 1_800_000_000;
const NOW_EPOCH: u64 = 1_050;
const WARN_SECS: i64 = 7 * 24 * 60 * 60;
const WARN_EPOCHS: u64 = 3;

fn context() -> sdk::Context {
    sdk::Context {
        program_id: PROGRAM_ID,
        native: NativeContext {
            protocol: "stake".into(),
            deployment: "solana:loader-v3:StakeProgramData11111111111111111111111111:355536000"
                .into(),
            program_version: format!("sha256:{}", "a".repeat(64)),
            adapter_version: "0.1".into(),
        },
        evidence: EvidenceBundle {
            references: vec!["fixture:stake-v2".into()],
            observed_at: "mainnet:finalized:454547887".into(),
        },
    }
}

fn pack_stake_v2(
    variant: u32,
    staker: Pubkey,
    withdrawer: Pubkey,
    lockup_ts: i64,
    lockup_epoch: u64,
    custodian: Pubkey,
    delegated_stake: u64,
) -> Account {
    let mut data = vec![0u8; STAKE_ACCOUNT_SIZE];
    data[0..4].copy_from_slice(&variant.to_le_bytes());
    data[4..12].copy_from_slice(&2_282_880_u64.to_le_bytes());
    data[12..44].copy_from_slice(staker.as_ref());
    data[44..76].copy_from_slice(withdrawer.as_ref());
    data[76..84].copy_from_slice(&lockup_ts.to_le_bytes());
    data[84..92].copy_from_slice(&lockup_epoch.to_le_bytes());
    data[92..124].copy_from_slice(custodian.as_ref());
    if variant == 2 {
        data[124..156].copy_from_slice(Pubkey::new_unique().as_ref());
        data[156..164].copy_from_slice(&delegated_stake.to_le_bytes());
        data[164..172].copy_from_slice(&900_u64.to_le_bytes());
        data[172..180].copy_from_slice(&u64::MAX.to_le_bytes());
        data[180..188].copy_from_slice(&0.25_f64.to_le_bytes());
        data[188..196].copy_from_slice(&42_u64.to_le_bytes());
        data[196] = 0;
    }
    Account {
        lamports: delegated_stake + 2_282_880,
        data,
        owner: PROGRAM_ID,
        executable: false,
        rent_epoch: u64::MAX,
    }
}

fn pq_multisig_custodian_account() -> Account {
    // Program-owned post-quantum multisig account (e.g. Squads V4 Falcon-512).
    Account {
        lamports: 5_000_000,
        data: vec![1, 2, 3, 4, 5, 6, 7, 8],
        owner: sdk::squads::PROGRAM_ID,
        executable: false,
        rent_epoch: u64::MAX,
    }
}

fn plain_eoa_account() -> Account {
    Account {
        lamports: 1_000_000,
        data: Vec::new(),
        owner: Pubkey::default(),
        executable: false,
        rent_epoch: u64::MAX,
    }
}

#[test]
fn timestamp_locked_stake_compiles_exact_all_of_and_future_unlocked_grants() {
    let stake_addr = Pubkey::new_unique();
    let staker = Pubkey::new_unique();
    let withdrawer = Pubkey::new_unique();
    let custodian = Pubkey::new_unique();
    let unlock_ts = NOW_TS + 30 * 86_400;

    let state = State {
        address: stake_addr,
        account: pack_stake_v2(
            2,
            staker,
            withdrawer,
            unlock_ts,
            NOW_EPOCH, // epoch <= clock.epoch => timestamp-only Exact!
            custodian,
            50_000_000_000,
        ),
        clock_epoch: NOW_EPOCH,
        clock_unix_timestamp: NOW_TS,
        custodian_account: Some(pq_multisig_custodian_account()),
        withdrawer_account: Some(plain_eoa_account()),
    };

    let auths = sdk::compile_state(&StakeAccountAdapter, &state, &context()).unwrap();
    // 5 current grants + 3 future unlocked timestamp-handoff grants = 8 grants.
    assert_eq!(auths.len(), 8);

    let locked_withdraw = auths
        .iter()
        .find(|a| a.id.ends_with(":withdraw:spend"))
        .unwrap();
    assert_eq!(locked_withdraw.capability, Capability::Spend);
    assert_eq!(locked_withdraw.observability, Observability::Exact);
    assert_eq!(
        locked_withdraw.principal,
        Principal::AllOf(vec![
            Principal::Identity(withdrawer.to_string()),
            Principal::Identity(custodian.to_string()),
        ])
    );
    assert_eq!(
        locked_withdraw.lifecycle,
        Lifecycle::Active {
            valid_from: None,
            valid_until: Some(unlock_ts),
        }
    );
    // Half-open [None, unlock_ts): active at unlock_ts - 1, inactive at unlock_ts.
    assert_eq!(
        locked_withdraw.availability_at(unlock_ts - 1).unwrap(),
        Availability::Conditional
    );
    assert_eq!(
        locked_withdraw.availability_at(unlock_ts).unwrap(),
        Availability::Inactive
    );

    let future_withdraw = auths
        .iter()
        .find(|a| a.id.ends_with(":withdraw:unlocked:spend"))
        .unwrap();
    assert_eq!(
        future_withdraw.principal,
        Principal::Identity(withdrawer.to_string())
    );
    assert_eq!(
        future_withdraw.lifecycle,
        Lifecycle::Active {
            valid_from: Some(unlock_ts),
            valid_until: None,
        }
    );
    assert_eq!(
        future_withdraw.availability_at(unlock_ts - 1).unwrap(),
        Availability::Inactive
    );
    assert_eq!(
        future_withdraw.availability_at(unlock_ts).unwrap(),
        Availability::Conditional
    );

    let staker_rot = auths
        .iter()
        .find(|a| a.id.ends_with(":staker:modify"))
        .unwrap();
    assert_eq!(
        staker_rot.principal,
        Principal::AnyOf(vec![
            Principal::Identity(staker.to_string()),
            Principal::Identity(withdrawer.to_string()),
        ])
    );

    let staker_exec = auths
        .iter()
        .find(|a| a.id.ends_with(":staker:execute"))
        .unwrap();
    assert_eq!(staker_exec.capability, Capability::Execute);
    assert!(matches!(
        &staker_exec.constraints,
        ConstraintExpr::Constraint(Constraint::AllowedProgram { program })
            if program.id == PROGRAM_ID.to_string()
    ));

    let lockup_mod = auths
        .iter()
        .find(|a| a.id.ends_with(":lockup:modify"))
        .unwrap();
    assert_eq!(
        lockup_mod.principal,
        Principal::Identity(custodian.to_string())
    );

    // Read-only adapter: actions() and diff_transaction() must fail closed.
    assert_eq!(
        sdk::actions(&StakeAccountAdapter, locked_withdraw, &state, &context()),
        Err(Error::UnsupportedOperation)
    );
    assert_eq!(
        sdk::diff_transaction(&StakeAccountAdapter, &[], &state, &context()),
        Err(Error::UnsupportedOperation)
    );
}

#[test]
fn epoch_gated_lockup_marks_observability_partial_without_wall_clock_expiry() {
    let stake_addr = Pubkey::new_unique();
    let staker = Pubkey::new_unique();
    let withdrawer = Pubkey::new_unique();
    let custodian = Pubkey::new_unique();

    let state = State {
        address: stake_addr,
        account: pack_stake_v2(
            2,
            staker,
            withdrawer,
            0,
            NOW_EPOCH + 15, // epoch > clock.epoch => Partial!
            custodian,
            10_000_000_000,
        ),
        clock_epoch: NOW_EPOCH,
        clock_unix_timestamp: NOW_TS,
        custodian_account: Some(pq_multisig_custodian_account()),
        withdrawer_account: None,
    };

    let auths = sdk::compile_state(&StakeAccountAdapter, &state, &context()).unwrap();
    // No future unlocked timestamp handoff because epoch expiry has no deterministic Unix second.
    assert_eq!(auths.len(), 5);
    let withdraw = auths
        .iter()
        .find(|a| a.id.ends_with(":withdraw:spend"))
        .unwrap();
    assert_eq!(withdraw.observability, Observability::Partial);
    assert_eq!(
        withdraw.lifecycle,
        Lifecycle::Active {
            valid_from: None,
            valid_until: None,
        }
    );
    assert_eq!(
        withdraw.principal,
        Principal::AllOf(vec![
            Principal::Identity(withdrawer.to_string()),
            Principal::Identity(custodian.to_string()),
        ])
    );
}

#[test]
fn unlocked_and_expired_stake_grants_solo_withdrawer_exact() {
    let stake_addr = Pubkey::new_unique();
    let staker = Pubkey::new_unique();
    let withdrawer = Pubkey::new_unique();
    let custodian = Pubkey::new_unique();

    let expired_state = State {
        address: stake_addr,
        account: pack_stake_v2(
            1, // Initialized variant (not yet delegated)
            staker,
            withdrawer,
            NOW_TS - 1,
            NOW_EPOCH,
            custodian,
            0,
        ),
        clock_epoch: NOW_EPOCH,
        clock_unix_timestamp: NOW_TS,
        custodian_account: Some(pq_multisig_custodian_account()),
        withdrawer_account: None,
    };

    let auths = sdk::compile_state(&StakeAccountAdapter, &expired_state, &context()).unwrap();
    assert_eq!(auths.len(), 5);
    let withdraw = auths
        .iter()
        .find(|a| a.id.ends_with(":withdraw:spend"))
        .unwrap();
    assert_eq!(withdraw.observability, Observability::Exact);
    assert_eq!(
        withdraw.principal,
        Principal::Identity(withdrawer.to_string())
    );
    let lockup_mod = auths
        .iter()
        .find(|a| a.id.ends_with(":lockup:modify"))
        .unwrap();
    assert_eq!(
        lockup_mod.principal,
        Principal::Identity(withdrawer.to_string())
    );
}

#[test]
fn bunker_posture_classifies_all_five_states_deterministically() {
    let stake_addr = Pubkey::new_unique();
    let staker = Pubkey::new_unique();
    let withdrawer = Pubkey::new_unique();
    let pq_custodian = Pubkey::new_unique();
    let make_state = |ts: i64, ep: u64, cust: Pubkey, cust_acc: Option<Account>| State {
        address: stake_addr,
        account: pack_stake_v2(2, staker, withdrawer, ts, ep, cust, 100_000_000_000),
        clock_epoch: NOW_EPOCH,
        clock_unix_timestamp: NOW_TS,
        custodian_account: cust_acc,
        withdrawer_account: Some(plain_eoa_account()),
    };

    // 1. Intact (timestamp well outside warning window)
    assert_eq!(
        bunker_posture(
            &make_state(
                NOW_TS + 30 * 86_400,
                0,
                pq_custodian,
                Some(pq_multisig_custodian_account())
            ),
            WARN_SECS,
            WARN_EPOCHS
        )
        .unwrap(),
        BunkerPosture::Intact
    );
    // Intact when timestamp is expiring soon BUT epoch lockup still holds far beyond window!
    assert_eq!(
        bunker_posture(
            &make_state(
                NOW_TS + 3_600,
                NOW_EPOCH + 20,
                pq_custodian,
                Some(pq_multisig_custodian_account())
            ),
            WARN_SECS,
            WARN_EPOCHS
        )
        .unwrap(),
        BunkerPosture::Intact
    );

    // 2. ExpiringSoon (timestamp-only inside window, epoch-only inside window, both inside window)
    assert_eq!(
        bunker_posture(
            &make_state(
                NOW_TS + 3 * 86_400,
                0,
                pq_custodian,
                Some(pq_multisig_custodian_account())
            ),
            WARN_SECS,
            WARN_EPOCHS
        )
        .unwrap(),
        BunkerPosture::ExpiringSoon
    );
    assert_eq!(
        bunker_posture(
            &make_state(
                0,
                NOW_EPOCH + 2,
                pq_custodian,
                Some(pq_multisig_custodian_account())
            ),
            WARN_SECS,
            WARN_EPOCHS
        )
        .unwrap(),
        BunkerPosture::ExpiringSoon
    );
    assert_eq!(
        bunker_posture(
            &make_state(
                NOW_TS + 2 * 86_400,
                NOW_EPOCH + 1,
                pq_custodian,
                Some(pq_multisig_custodian_account())
            ),
            WARN_SECS,
            WARN_EPOCHS
        )
        .unwrap(),
        BunkerPosture::ExpiringSoon
    );

    // 3. Expired (lockup was configured and has elapsed)
    assert_eq!(
        bunker_posture(
            &make_state(
                NOW_TS,
                NOW_EPOCH,
                pq_custodian,
                Some(pq_multisig_custodian_account())
            ),
            WARN_SECS,
            WARN_EPOCHS
        )
        .unwrap(),
        BunkerPosture::Expired
    );

    // 4. WeakCustodian: Pubkey::default(), custodian == withdrawer, or plain System-owned EOA!
    assert_eq!(
        bunker_posture(
            &make_state(NOW_TS + 30 * 86_400, 0, Pubkey::default(), None),
            WARN_SECS,
            WARN_EPOCHS
        )
        .unwrap(),
        BunkerPosture::WeakCustodian
    );
    assert_eq!(
        bunker_posture(
            &make_state(
                NOW_TS + 30 * 86_400,
                0,
                withdrawer,
                Some(pq_multisig_custodian_account())
            ),
            WARN_SECS,
            WARN_EPOCHS
        )
        .unwrap(),
        BunkerPosture::WeakCustodian
    );
    let eoa_assessment = assess_bunker(
        &make_state(
            NOW_TS + 30 * 86_400,
            0,
            pq_custodian,
            Some(plain_eoa_account()),
        ),
        WARN_SECS,
        WARN_EPOCHS,
    )
    .unwrap();
    assert_eq!(eoa_assessment.posture, BunkerPosture::WeakCustodian);
    assert!(eoa_assessment.custodian_is_eoa);

    // 5. Unlocked (zero timestamp, zero epoch, zero custodian)
    assert_eq!(
        bunker_posture(
            &make_state(0, 0, Pubkey::default(), None),
            WARN_SECS,
            WARN_EPOCHS
        )
        .unwrap(),
        BunkerPosture::Unlocked
    );
}

#[test]
fn malformed_stake_accounts_and_rewards_pool_fail_closed() {
    let stake_addr = Pubkey::new_unique();
    // Uninitialized compiles cleanly to empty authorizations.
    let uninit = State {
        address: stake_addr,
        account: pack_stake_v2(
            0,
            Pubkey::default(),
            Pubkey::default(),
            0,
            0,
            Pubkey::default(),
            0,
        ),
        clock_epoch: NOW_EPOCH,
        clock_unix_timestamp: NOW_TS,
        custodian_account: None,
        withdrawer_account: None,
    };
    assert!(sdk::compile_state(&StakeAccountAdapter, &uninit, &context()).unwrap().is_empty());

    // RewardsPool rejects with UnsupportedOperation.
    let rewards = State {
        account: pack_stake_v2(
            3,
            Pubkey::default(),
            Pubkey::default(),
            0,
            0,
            Pubkey::default(),
            0,
        ),
        ..uninit.clone()
    };
    assert_eq!(
        sdk::compile_state(&StakeAccountAdapter, &rewards, &context()),
        Err(Error::UnsupportedOperation)
    );

    // Wrong length rejects with InvalidState.
    let mut bad_len = uninit.clone();
    bad_len.account.data.truncate(100);
    assert!(matches!(
        sdk::compile_state(&StakeAccountAdapter, &bad_len, &context()),
        Err(Error::InvalidState(_))
    ));

    // Wrong owner rejects with InvalidState.
    let mut bad_owner = uninit;
    bad_owner.account.owner = Pubkey::new_unique();
    assert!(matches!(
        sdk::compile_state(&StakeAccountAdapter, &bad_owner, &context()),
        Err(Error::InvalidState(_))
    ));
}
