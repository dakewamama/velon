//! Native Solana Stake Program (`Stake111...`) authority and Quantum Bunker Mode adapter.
//!
//! Decodes the canonical 200-byte bincode `StakeStateV2` layout with zero external crate
//! dependencies beyond `solana-pubkey`/`solana-account`, compiles ARM v0.1 grants for
//! withdrawer, staker, and lockup custodian roles, and classifies Quantum Bunker Mode posture.
//! Read-only: `actions()` and `diff_transaction()` strictly fail closed with `UnsupportedOperation`.

use crate::{Action, Adapter, Context, Error, Protocol, SourceRequirements};
use arm::*;
use solana_account::Account;
use solana_instruction::Instruction;
use solana_pubkey::{pubkey, Pubkey};

pub const PROGRAM_ID: Pubkey = pubkey!("Stake11111111111111111111111111111111111111");
pub const STAKE_ACCOUNT_SIZE: usize = 200;
pub const STAKER_OFFSET: usize = 12;
pub const WITHDRAWER_OFFSET: usize = 44;
pub const CUSTODIAN_OFFSET: usize = 92;

/// Default Quantum Bunker Mode expiry alert windows (7 days / 3 epochs).
pub const DEFAULT_WARNING_WINDOW_SECONDS: i64 = 7 * 24 * 60 * 60;
pub const DEFAULT_WARNING_WINDOW_EPOCHS: u64 = 3;

const VARIANT_UNINITIALIZED: u32 = 0;
const VARIANT_INITIALIZED: u32 = 1;
const VARIANT_STAKE: u32 = 2;
const VARIANT_REWARDS_POOL: u32 = 3;

pub struct StakeAccountAdapter;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub address: Pubkey,
    pub account: Account,
    pub clock_epoch: u64,
    pub clock_unix_timestamp: i64,
    /// Optional witness account for `lockup.custodian` used to detect plain System-owned EOA custodians.
    pub custodian_account: Option<Account>,
    /// Optional witness account for `authorized.withdrawer`.
    pub withdrawer_account: Option<Account>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedLockup {
    pub unix_timestamp: i64,
    pub epoch: u64,
    pub custodian: Pubkey,
}

impl DecodedLockup {
    /// Matches `solana_stake_interface::state::Lockup::is_in_force(clock, None)`.
    pub fn is_in_force(&self, clock_unix_timestamp: i64, clock_epoch: u64) -> bool {
        self.unix_timestamp > clock_unix_timestamp || self.epoch > clock_epoch
    }

    pub fn is_unset(&self) -> bool {
        self.unix_timestamp == 0 && self.epoch == 0 && self.custodian == Pubkey::default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedDelegation {
    pub voter_pubkey: Pubkey,
    pub stake: u64,
    pub activation_epoch: u64,
    pub deactivation_epoch: u64,
    pub credits_observed: u64,
    pub stake_flags: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedStakeMeta {
    pub rent_exempt_reserve: u64,
    pub staker: Pubkey,
    pub withdrawer: Pubkey,
    pub lockup: DecodedLockup,
    pub delegation: Option<DecodedDelegation>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodedStakeState {
    Uninitialized,
    Active(DecodedStakeMeta),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BunkerPosture {
    /// Lockup is in force, custodian is a non-EOA program-controlled authority distinct from withdrawer,
    /// and lockup expiry lies beyond the configured warning windows.
    Intact,
    /// Lockup is in force with a strong custodian, but remaining protection is within the warning window.
    ExpiringSoon,
    /// A lockup was configured (`unix_timestamp > 0 || epoch > 0`), and it has now elapsed.
    Expired,
    /// Lockup is in force, but the custodian is weak (`Pubkey::default()`, equal to `withdrawer`,
    /// or a plain System-owned EOA account).
    WeakCustodian,
    /// No lockup is configured (`unix_timestamp == 0 && epoch == 0`).
    Unlocked,
}

impl BunkerPosture {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Intact => "intact",
            Self::ExpiringSoon => "expiring_soon",
            Self::Expired => "expired",
            Self::WeakCustodian => "weak_custodian",
            Self::Unlocked => "unlocked",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BunkerAssessment {
    pub stake_account: Pubkey,
    pub posture: BunkerPosture,
    pub staker: Pubkey,
    pub withdrawer: Pubkey,
    pub custodian: Pubkey,
    pub delegated_lamports: u64,
    pub lockup_in_force: bool,
    pub lockup_unix_timestamp: i64,
    pub lockup_epoch: u64,
    pub seconds_remaining: Option<i64>,
    pub epochs_remaining: Option<u64>,
    pub custodian_is_eoa: bool,
    pub reasons: Vec<String>,
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32, Error> {
    let bytes: [u8; 4] = data
        .get(offset..offset + 4)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| Error::InvalidState("truncated stake account".into()))?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64(data: &[u8], offset: usize) -> Result<u64, Error> {
    let bytes: [u8; 8] = data
        .get(offset..offset + 8)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| Error::InvalidState("truncated stake account".into()))?;
    Ok(u64::from_le_bytes(bytes))
}

fn read_i64(data: &[u8], offset: usize) -> Result<i64, Error> {
    let bytes: [u8; 8] = data
        .get(offset..offset + 8)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| Error::InvalidState("truncated stake account".into()))?;
    Ok(i64::from_le_bytes(bytes))
}

fn read_pubkey(data: &[u8], offset: usize) -> Result<Pubkey, Error> {
    let bytes: [u8; 32] = data
        .get(offset..offset + 32)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| Error::InvalidState("truncated stake account".into()))?;
    Ok(Pubkey::new_from_array(bytes))
}

/// Zero-dependency decoder for the canonical 200-byte Solana `StakeStateV2` bincode layout.
pub fn decode_account(account: &Account) -> Result<DecodedStakeState, Error> {
    if *account == Account::default() {
        return Ok(DecodedStakeState::Uninitialized);
    }
    if account.owner != PROGRAM_ID || account.executable {
        return Err(Error::InvalidState("stake program owner".into()));
    }
    if account.data.len() != STAKE_ACCOUNT_SIZE {
        return Err(Error::InvalidState("stake account length".into()));
    }
    let data = &account.data;
    let variant = read_u32(data, 0)?;
    match variant {
        VARIANT_UNINITIALIZED => Ok(DecodedStakeState::Uninitialized),
        VARIANT_INITIALIZED | VARIANT_STAKE => {
            let rent_exempt_reserve = read_u64(data, 4)?;
            let staker = read_pubkey(data, STAKER_OFFSET)?;
            let withdrawer = read_pubkey(data, WITHDRAWER_OFFSET)?;
            let unix_timestamp = read_i64(data, 76)?;
            let epoch = read_u64(data, 84)?;
            let custodian = read_pubkey(data, CUSTODIAN_OFFSET)?;
            let delegation = if variant == VARIANT_STAKE {
                Some(DecodedDelegation {
                    voter_pubkey: read_pubkey(data, 124)?,
                    stake: read_u64(data, 156)?,
                    activation_epoch: read_u64(data, 164)?,
                    deactivation_epoch: read_u64(data, 172)?,
                    credits_observed: read_u64(data, 188)?,
                    stake_flags: data[196],
                })
            } else {
                None
            };
            Ok(DecodedStakeState::Active(DecodedStakeMeta {
                rent_exempt_reserve,
                staker,
                withdrawer,
                lockup: DecodedLockup {
                    unix_timestamp,
                    epoch,
                    custodian,
                },
                delegation,
            }))
        }
        VARIANT_REWARDS_POOL => Err(Error::UnsupportedOperation),
        _ => Err(Error::InvalidState("unknown stake state variant".into())),
    }
}

/// Whether the witness account looks like a plain System-owned EOA (`owner == SystemProgram`,
/// empty data, non-executable). Program-owned PQ multisigs (e.g., Squads Falcon-512) are
/// owned by a non-system program and/or carry program state data.
pub fn is_plain_system_eoa(account: &Account) -> bool {
    account.owner == Pubkey::default() && account.data.is_empty() && !account.executable
}

/// Deterministic Quantum Bunker Mode classification for a native Stake Account.
pub fn bunker_posture(
    state: &State,
    warning_window_seconds: i64,
    warning_window_epochs: u64,
) -> Result<BunkerPosture, Error> {
    Ok(assess_bunker(state, warning_window_seconds, warning_window_epochs)?.posture)
}

/// Full deterministic Quantum Bunker Mode assessment with remaining windows and diagnostic reasons.
pub fn assess_bunker(
    state: &State,
    warning_window_seconds: i64,
    warning_window_epochs: u64,
) -> Result<BunkerAssessment, Error> {
    let meta = match decode_account(&state.account)? {
        DecodedStakeState::Uninitialized => {
            return Ok(BunkerAssessment {
                stake_account: state.address,
                posture: BunkerPosture::Unlocked,
                staker: Pubkey::default(),
                withdrawer: Pubkey::default(),
                custodian: Pubkey::default(),
                delegated_lamports: 0,
                lockup_in_force: false,
                lockup_unix_timestamp: 0,
                lockup_epoch: 0,
                seconds_remaining: None,
                epochs_remaining: None,
                custodian_is_eoa: false,
                reasons: vec!["Stake account is uninitialized".into()],
            });
        }
        DecodedStakeState::Active(meta) => meta,
    };

    let lockup = &meta.lockup;
    let in_force = lockup.is_in_force(state.clock_unix_timestamp, state.clock_epoch);
    let ts_active = lockup.unix_timestamp > state.clock_unix_timestamp;
    let ep_active = lockup.epoch > state.clock_epoch;
    let seconds_remaining = if ts_active {
        Some(lockup.unix_timestamp.saturating_sub(state.clock_unix_timestamp))
    } else {
        None
    };
    let epochs_remaining = if ep_active {
        Some(lockup.epoch.saturating_sub(state.clock_epoch))
    } else {
        None
    };
    let custodian_is_eoa = state
        .custodian_account
        .as_ref()
        .is_some_and(is_plain_system_eoa);

    let mut reasons = Vec::new();
    let posture = if lockup.unix_timestamp == 0 && lockup.epoch == 0 {
        reasons.push("No timestamp or epoch lockup is configured".into());
        BunkerPosture::Unlocked
    } else if !in_force {
        reasons.push("Stake lockup has expired; withdrawer can now act solo".into());
        BunkerPosture::Expired
    } else if lockup.custodian == Pubkey::default()
        || lockup.custodian == meta.withdrawer
        || custodian_is_eoa
    {
        if lockup.custodian == Pubkey::default() {
            reasons.push("Lockup custodian is the default zero address".into());
        }
        if lockup.custodian == meta.withdrawer {
            reasons.push("Lockup custodian matches the withdrawer key".into());
        }
        if custodian_is_eoa {
            reasons.push("Lockup custodian is a plain System-owned EOA rather than a program-controlled multisig".into());
        }
        BunkerPosture::WeakCustodian
    } else {
        let warning_secs = warning_window_seconds.max(0);
        let expiring = match (seconds_remaining, epochs_remaining) {
            (Some(s), Some(e)) => s <= warning_secs && e <= warning_window_epochs,
            (Some(s), None) => s <= warning_secs,
            (None, Some(e)) => e <= warning_window_epochs,
            (None, None) => false,
        };
        if expiring {
            reasons.push("Stake lockup expires within the configured Bunker Mode warning window".into());
            BunkerPosture::ExpiringSoon
        } else {
            BunkerPosture::Intact
        }
    };

    Ok(BunkerAssessment {
        stake_account: state.address,
        posture,
        staker: meta.staker,
        withdrawer: meta.withdrawer,
        custodian: lockup.custodian,
        delegated_lamports: meta.delegation.as_ref().map_or(0, |d| d.stake),
        lockup_in_force: in_force,
        lockup_unix_timestamp: lockup.unix_timestamp,
        lockup_epoch: lockup.epoch,
        seconds_remaining,
        epochs_remaining,
        custodian_is_eoa,
        reasons,
    })
}

fn stake_resource(address: Pubkey) -> Resource {
    Resource {
        namespace: "solana:stake-account".into(),
        id: address.to_string(),
    }
}

fn all_of(a: Pubkey, b: Pubkey) -> Principal {
    if a == b {
        Principal::Identity(a.to_string())
    } else {
        Principal::AllOf(vec![
            Principal::Identity(a.to_string()),
            Principal::Identity(b.to_string()),
        ])
    }
}

fn any_of(a: Pubkey, b: Pubkey) -> Principal {
    if a == b {
        Principal::Identity(a.to_string())
    } else {
        Principal::AnyOf(vec![
            Principal::Identity(a.to_string()),
            Principal::Identity(b.to_string()),
        ])
    }
}

impl Adapter for StakeAccountAdapter {
    type State = State;

    fn protocol(&self) -> Protocol {
        Protocol {
            name: "stake",
            program_id: PROGRAM_ID,
        }
    }

    fn supports(&self, native: &NativeContext) -> bool {
        native.protocol == "stake"
            && native.adapter_version == "0.1"
            && native.program_version.starts_with("sha256:")
            && (native.deployment.starts_with("solana:loader-v3:")
                || native.deployment.starts_with("fixture:"))
    }

    fn source_requirements(&self, state: &State) -> SourceRequirements {
        let mut accounts = vec![state.address];
        if let Ok(DecodedStakeState::Active(meta)) = decode_account(&state.account) {
            if !accounts.contains(&meta.withdrawer) {
                accounts.push(meta.withdrawer);
            }
            if meta.lockup.custodian != Pubkey::default()
                && !accounts.contains(&meta.lockup.custodian)
            {
                accounts.push(meta.lockup.custodian);
            }
        }
        SourceRequirements {
            accounts,
            clock: true,
        }
    }

    fn compile_state(&self, state: &State, context: &Context) -> Result<Vec<Authorization>, Error> {
        let meta = match decode_account(&state.account)? {
            DecodedStakeState::Uninitialized => return Ok(Vec::new()),
            DecodedStakeState::Active(meta) => meta,
        };

        let resource = stake_resource(state.address);
        let subject = Subject::Resource(resource.clone());
        let stake_program = Resource {
            namespace: "solana:program".into(),
            id: PROGRAM_ID.to_string(),
        };

        let in_force = meta
            .lockup
            .is_in_force(state.clock_unix_timestamp, state.clock_epoch);
        let epoch_gated = meta.lockup.epoch > state.clock_epoch;
        let timestamp_only_locked =
            !epoch_gated && meta.lockup.unix_timestamp > state.clock_unix_timestamp;
        let lockup_observability = if epoch_gated {
            Observability::Partial
        } else {
            Observability::Exact
        };

        let current_lockup_lifecycle = if timestamp_only_locked {
            Lifecycle::Active {
                valid_from: None,
                valid_until: Some(meta.lockup.unix_timestamp),
            }
        } else {
            Lifecycle::Active {
                valid_from: None,
                valid_until: None,
            }
        };

        let base = |id_suffix: &str,
                    principal: Principal,
                    capability: Capability,
                    constraints: ConstraintExpr,
                    lifecycle: Lifecycle,
                    authority_kind: AuthorityKind,
                    observability: Observability| Authorization {
            schema_version: SCHEMA_VERSION.into(),
            id: format!("{PROGRAM_ID}:{}:{id_suffix}", state.address),
            subject: subject.clone(),
            principal,
            resource: resource.clone(),
            capability,
            constraints,
            usage: UsageSemantics::Unlimited,
            lifecycle,
            delegability: Delegability::None,
            authority_kind,
            enforcement: Enforcement::Native,
            observability,
            evidence: context.evidence.clone(),
            native_context: context.native.clone(),
        };

        let mut authorizations = Vec::new();

        // 1. Withdraw authority (`Capability::Spend`): co-signed by withdrawer + custodian while locked,
        // solo withdrawer once unlocked.
        let withdraw_principal = if in_force {
            all_of(meta.withdrawer, meta.lockup.custodian)
        } else {
            Principal::Identity(meta.withdrawer.to_string())
        };
        authorizations.push(base(
            "withdraw:spend",
            withdraw_principal,
            Capability::Spend,
            ConstraintExpr::True,
            current_lockup_lifecycle.clone(),
            AuthorityKind::Direct,
            lockup_observability.clone(),
        ));
        if timestamp_only_locked {
            authorizations.push(base(
                "withdraw:unlocked:spend",
                Principal::Identity(meta.withdrawer.to_string()),
                Capability::Spend,
                ConstraintExpr::True,
                Lifecycle::Active {
                    valid_from: Some(meta.lockup.unix_timestamp),
                    valid_until: None,
                },
                AuthorityKind::Direct,
                Observability::Exact,
            ));
        }

        // 2. Withdrawer rotation (`Capability::ModifyAuthority`): requires custodian co-signature while locked.
        let withdrawer_modify_principal = if in_force {
            all_of(meta.withdrawer, meta.lockup.custodian)
        } else {
            Principal::Identity(meta.withdrawer.to_string())
        };
        authorizations.push(base(
            "withdrawer:modify",
            withdrawer_modify_principal,
            Capability::ModifyAuthority,
            ConstraintExpr::True,
            current_lockup_lifecycle.clone(),
            AuthorityKind::Administrative,
            lockup_observability.clone(),
        ));
        if timestamp_only_locked {
            authorizations.push(base(
                "withdrawer:unlocked:modify",
                Principal::Identity(meta.withdrawer.to_string()),
                Capability::ModifyAuthority,
                ConstraintExpr::True,
                Lifecycle::Active {
                    valid_from: Some(meta.lockup.unix_timestamp),
                    valid_until: None,
                },
                AuthorityKind::Administrative,
                Observability::Exact,
            ));
        }

        // 3. Staker operational delegation (`Capability::Execute` on Stake Program).
        authorizations.push(base(
            "staker:execute",
            Principal::Identity(meta.staker.to_string()),
            Capability::Execute,
            ConstraintExpr::Constraint(Constraint::AllowedProgram {
                program: stake_program,
            }),
            Lifecycle::Active {
                valid_from: None,
                valid_until: None,
            },
            AuthorityKind::Direct,
            Observability::Exact,
        ));

        // 4. Staker rotation (`Capability::ModifyAuthority`): either staker OR withdrawer may rotate staker.
        authorizations.push(base(
            "staker:modify",
            any_of(meta.staker, meta.withdrawer),
            Capability::ModifyAuthority,
            ConstraintExpr::True,
            Lifecycle::Active {
                valid_from: None,
                valid_until: None,
            },
            AuthorityKind::Administrative,
            Observability::Exact,
        ));

        // 5. Lockup custody (`Capability::ModifyAuthority`): custodian while locked, withdrawer once unlocked.
        let lockup_principal = if in_force {
            Principal::Identity(meta.lockup.custodian.to_string())
        } else {
            Principal::Identity(meta.withdrawer.to_string())
        };
        authorizations.push(base(
            "lockup:modify",
            lockup_principal,
            Capability::ModifyAuthority,
            ConstraintExpr::True,
            current_lockup_lifecycle,
            AuthorityKind::Administrative,
            lockup_observability,
        ));
        if timestamp_only_locked {
            authorizations.push(base(
                "lockup:unlocked:modify",
                Principal::Identity(meta.withdrawer.to_string()),
                Capability::ModifyAuthority,
                ConstraintExpr::True,
                Lifecycle::Active {
                    valid_from: Some(meta.lockup.unix_timestamp),
                    valid_until: None,
                },
                AuthorityKind::Administrative,
                Observability::Exact,
            ));
        }

        Ok(authorizations)
    }

    fn diff_transaction(
        &self,
        _instructions: &[Instruction],
        _state: &State,
        _context: &Context,
    ) -> Result<Vec<AuthorizationChange>, Error> {
        Err(Error::UnsupportedOperation)
    }

    fn actions(
        &self,
        _authorization: &Authorization,
        _state: &State,
        _context: &Context,
    ) -> Result<Vec<Action>, Error> {
        Err(Error::UnsupportedOperation)
    }
}
