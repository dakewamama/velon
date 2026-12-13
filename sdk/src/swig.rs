//! Swig Smart Wallet (`swigypWHEksbC64pWKwah1WTeh9JXwx8H1rJHLdbQMB`) read-only authority adapter.
//!
//! Zero-dependency exact-byte decoder matching `anagrambuild/swig-wallet`'s `#[repr(C, align(8))]`
//! `Swig` config header (48 bytes), `Position` role headers (16 bytes), all 8 `AuthorityType`
//! variants (Ed25519, Secp256k1, Secp256r1 passkey, ProgramExec, and their Session variants),
//! and `Action` permission entries (SOL/Token one-shot, recurring, and destination limits,
//! program execution allowlists, stake limits, and root/authority management permissions).
//! Read-only: `actions()` and `diff_transaction()` strictly fail closed with `UnsupportedOperation`.

use crate::{Action, Adapter, Context, Error, Protocol, SourceRequirements};
use arm::*;
use solana_account::Account;
use solana_instruction::Instruction;
use solana_pubkey::{pubkey, Pubkey};

pub const PROGRAM_ID: Pubkey = pubkey!("swigypWHEksbC64pWKwah1WTeh9JXwx8H1rJHLdbQMB");
pub const WRAPPED_SOL_MINT: &str = "So11111111111111111111111111111111111111112";
pub const SWIG_HEADER_LEN: usize = 48;
pub const POSITION_LEN: usize = 16;
pub const ACTION_HEADER_LEN: usize = 8;

const DISCRIMINATOR_SWIG_CONFIG: u8 = 1;
const DISCRIMINATOR_CLOSED: u8 = 255;

pub struct SwigWalletAdapter;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub address: Pubkey,
    pub account: Account,
    pub clock_slot: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodedAuthority {
    Ed25519 {
        public_key: Pubkey,
    },
    Ed25519Session {
        public_key: Pubkey,
        session_key: Pubkey,
        max_session_length: u64,
        current_session_expiration: u64,
    },
    Secp256k1 {
        public_key_hex: String,
    },
    Secp256k1Session {
        public_key_hex: String,
        session_key: Pubkey,
        max_session_length: u64,
        current_session_expiration: u64,
    },
    Secp256r1 {
        public_key_hex: String,
    },
    Secp256r1Session {
        public_key_hex: String,
        session_key: Pubkey,
        max_session_length: u64,
        current_session_expiration: u64,
    },
    ProgramExec {
        program_id: Pubkey,
        instruction_prefix_len: u8,
    },
    ProgramExecSession {
        program_id: Pubkey,
        instruction_prefix_len: u8,
        session_key: Pubkey,
        max_session_length: u64,
        current_session_expiration: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodedAction {
    SolLimit {
        amount: u64,
    },
    SolRecurringLimit {
        recurring_amount: u64,
        window_slots: u64,
        last_reset_slot: u64,
        current_amount: u64,
    },
    SolDestinationLimit {
        destination: Pubkey,
        amount: u64,
    },
    SolRecurringDestinationLimit {
        destination: Pubkey,
        recurring_amount: u64,
        window_slots: u64,
        last_reset_slot: u64,
        current_amount: u64,
    },
    TokenLimit {
        mint: Pubkey,
        current_amount: u64,
    },
    TokenRecurringLimit {
        mint: Pubkey,
        window_slots: u64,
        limit: u64,
        current: u64,
        last_reset_slot: u64,
    },
    TokenDestinationLimit {
        mint: Pubkey,
        destination: Pubkey,
        amount: u64,
    },
    TokenRecurringDestinationLimit {
        mint: Pubkey,
        destination: Pubkey,
        recurring_amount: u64,
        window_slots: u64,
        last_reset_slot: u64,
        current_amount: u64,
    },
    Program {
        program_id: Pubkey,
    },
    ProgramAll,
    ProgramCurated,
    All,
    AllButManageAuthority,
    ManageAuthority,
    CloseSwigAuthority,
    ReplaceAuthority,
    ManageAuthorizationLocks,
    StakeLimit {
        amount: u64,
    },
    StakeRecurringLimit {
        recurring_amount: u64,
        window_slots: u64,
        last_reset_slot: u64,
        current_amount: u64,
    },
    StakeAll,
    Other {
        permission_code: u16,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedRole {
    pub role_id: u32,
    pub authority: DecodedAuthority,
    pub actions: Vec<DecodedAction>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedSwigWallet {
    pub id: [u8; 32],
    pub bump: u8,
    pub wallet_bump: u8,
    pub role_count: u16,
    pub role_counter: u32,
    pub sub_account_counter: u32,
    pub wallet_address: Pubkey,
    pub roles: Vec<DecodedRole>,
}

fn read_u16(data: &[u8], off: usize) -> Result<u16, Error> {
    let bytes: [u8; 2] = data
        .get(off..off + 2)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| Error::InvalidState("truncated swig account".into()))?;
    Ok(u16::from_le_bytes(bytes))
}

fn read_u32(data: &[u8], off: usize) -> Result<u32, Error> {
    let bytes: [u8; 4] = data
        .get(off..off + 4)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| Error::InvalidState("truncated swig account".into()))?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64(data: &[u8], off: usize) -> Result<u64, Error> {
    let bytes: [u8; 8] = data
        .get(off..off + 8)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| Error::InvalidState("truncated swig account".into()))?;
    Ok(u64::from_le_bytes(bytes))
}

fn read_pubkey(data: &[u8], off: usize) -> Result<Pubkey, Error> {
    let bytes: [u8; 32] = data
        .get(off..off + 32)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| Error::InvalidState("truncated swig account".into()))?;
    Ok(Pubkey::new_from_array(bytes))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn decode_authority(authority_type: u16, bytes: &[u8]) -> Result<DecodedAuthority, Error> {
    match authority_type {
        1 => {
            if bytes.len() < 32 {
                return Err(Error::InvalidState("truncated ed25519 authority".into()));
            }
            Ok(DecodedAuthority::Ed25519 {
                public_key: read_pubkey(bytes, 0)?,
            })
        }
        2 => {
            if bytes.len() < 80 {
                return Err(Error::InvalidState(
                    "truncated ed25519 session authority".into(),
                ));
            }
            Ok(DecodedAuthority::Ed25519Session {
                public_key: read_pubkey(bytes, 0)?,
                session_key: read_pubkey(bytes, 32)?,
                max_session_length: read_u64(bytes, 64)?,
                current_session_expiration: read_u64(bytes, 72)?,
            })
        }
        3 => {
            if bytes.len() < 33 {
                return Err(Error::InvalidState("truncated secp256k1 authority".into()));
            }
            Ok(DecodedAuthority::Secp256k1 {
                public_key_hex: hex_lower(&bytes[0..33]),
            })
        }
        4 => {
            // Secp256k1SessionAuthority: [public_key: 33][pad/odometer..][session_key: 32][max_len: u64][exp: u64]
            // Trailing 48 bytes store session_key (32), max_session_length (8), current_session_expiration (8).
            if bytes.len() < 88 {
                return Err(Error::InvalidState(
                    "truncated secp256k1 session authority".into(),
                ));
            }
            let tail = bytes.len();
            Ok(DecodedAuthority::Secp256k1Session {
                public_key_hex: hex_lower(&bytes[0..33]),
                session_key: read_pubkey(bytes, tail - 48)?,
                max_session_length: read_u64(bytes, tail - 16)?,
                current_session_expiration: read_u64(bytes, tail - 8)?,
            })
        }
        5 => {
            if bytes.len() < 33 {
                return Err(Error::InvalidState("truncated secp256r1 authority".into()));
            }
            Ok(DecodedAuthority::Secp256r1 {
                public_key_hex: hex_lower(&bytes[0..33]),
            })
        }
        6 => {
            if bytes.len() < 88 {
                return Err(Error::InvalidState(
                    "truncated secp256r1 session authority".into(),
                ));
            }
            let tail = bytes.len();
            Ok(DecodedAuthority::Secp256r1Session {
                public_key_hex: hex_lower(&bytes[0..33]),
                session_key: read_pubkey(bytes, tail - 48)?,
                max_session_length: read_u64(bytes, tail - 16)?,
                current_session_expiration: read_u64(bytes, tail - 8)?,
            })
        }
        7 => {
            if bytes.len() < 40 {
                return Err(Error::InvalidState(
                    "truncated programexec authority".into(),
                ));
            }
            Ok(DecodedAuthority::ProgramExec {
                program_id: read_pubkey(bytes, 0)?,
                instruction_prefix_len: bytes[32],
            })
        }
        8 => {
            if bytes.len() < 128 {
                return Err(Error::InvalidState(
                    "truncated programexec session authority".into(),
                ));
            }
            let tail = bytes.len();
            Ok(DecodedAuthority::ProgramExecSession {
                program_id: read_pubkey(bytes, 0)?,
                instruction_prefix_len: bytes[32],
                session_key: read_pubkey(bytes, tail - 48)?,
                max_session_length: read_u64(bytes, tail - 16)?,
                current_session_expiration: read_u64(bytes, tail - 8)?,
            })
        }
        _ => Err(Error::InvalidState(format!(
            "unknown swig authority type {authority_type}"
        ))),
    }
}

fn decode_action(permission: u16, payload: &[u8]) -> Result<DecodedAction, Error> {
    match permission {
        1 => Ok(DecodedAction::SolLimit {
            amount: read_u64(payload, 0)?,
        }),
        2 => Ok(DecodedAction::SolRecurringLimit {
            recurring_amount: read_u64(payload, 0)?,
            window_slots: read_u64(payload, 8)?,
            last_reset_slot: read_u64(payload, 16)?,
            current_amount: read_u64(payload, 24)?,
        }),
        3 => Ok(DecodedAction::Program {
            program_id: read_pubkey(payload, 0)?,
        }),
        5 => Ok(DecodedAction::TokenLimit {
            mint: read_pubkey(payload, 0)?,
            current_amount: read_u64(payload, 32)?,
        }),
        6 => Ok(DecodedAction::TokenRecurringLimit {
            mint: read_pubkey(payload, 0)?,
            window_slots: read_u64(payload, 32)?,
            limit: read_u64(payload, 40)?,
            current: read_u64(payload, 48)?,
            last_reset_slot: read_u64(payload, 56)?,
        }),
        7 => Ok(DecodedAction::All),
        8 => Ok(DecodedAction::ManageAuthority),
        10 => Ok(DecodedAction::StakeLimit {
            amount: read_u64(payload, 0)?,
        }),
        11 => Ok(DecodedAction::StakeRecurringLimit {
            recurring_amount: read_u64(payload, 0)?,
            window_slots: read_u64(payload, 8)?,
            last_reset_slot: read_u64(payload, 16)?,
            current_amount: read_u64(payload, 24)?,
        }),
        12 => Ok(DecodedAction::StakeAll),
        13 => Ok(DecodedAction::ProgramAll),
        14 => Ok(DecodedAction::ProgramCurated),
        15 => Ok(DecodedAction::AllButManageAuthority),
        16 => Ok(DecodedAction::SolDestinationLimit {
            destination: read_pubkey(payload, 0)?,
            amount: read_u64(payload, 32)?,
        }),
        17 => Ok(DecodedAction::SolRecurringDestinationLimit {
            destination: read_pubkey(payload, 0)?,
            recurring_amount: read_u64(payload, 32)?,
            window_slots: read_u64(payload, 40)?,
            last_reset_slot: read_u64(payload, 48)?,
            current_amount: read_u64(payload, 56)?,
        }),
        18 => Ok(DecodedAction::TokenDestinationLimit {
            mint: read_pubkey(payload, 0)?,
            destination: read_pubkey(payload, 32)?,
            amount: read_u64(payload, 64)?,
        }),
        19 => Ok(DecodedAction::TokenRecurringDestinationLimit {
            mint: read_pubkey(payload, 0)?,
            destination: read_pubkey(payload, 32)?,
            recurring_amount: read_u64(payload, 64)?,
            window_slots: read_u64(payload, 72)?,
            last_reset_slot: read_u64(payload, 80)?,
            current_amount: read_u64(payload, 88)?,
        }),
        20 => Ok(DecodedAction::CloseSwigAuthority),
        21 => Ok(DecodedAction::ReplaceAuthority),
        27 => Ok(DecodedAction::ManageAuthorizationLocks),
        other => Ok(DecodedAction::Other {
            permission_code: other,
        }),
    }
}

/// Derive the canonical Swig wallet execution PDA (`["swig-wallet-address", swig_config_key]`).
pub fn derive_swig_wallet_address(swig_config_key: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[b"swig-wallet-address", swig_config_key.as_ref()],
        &PROGRAM_ID,
    )
    .0
}

/// Zero-dependency decoder for a Swig config account (`Discriminator::SwigConfigAccount = 1`).
pub fn decode_account(address: Pubkey, account: &Account) -> Result<Option<DecodedSwigWallet>, Error> {
    if *account == Account::default() || account.data.is_empty() {
        return Ok(None);
    }
    if account.owner != PROGRAM_ID || account.executable {
        return Err(Error::InvalidState("swig program owner".into()));
    }
    let disc = account.data[0];
    if disc == DISCRIMINATOR_CLOSED {
        return Ok(None);
    }
    if disc != DISCRIMINATOR_SWIG_CONFIG {
        return Err(Error::InvalidState("swig account discriminator".into()));
    }
    if account.data.len() < SWIG_HEADER_LEN {
        return Err(Error::InvalidState("truncated swig header".into()));
    }
    let data = &account.data;
    let bump = data[1];
    let id: [u8; 32] = data[2..34].try_into().unwrap();
    let role_count = read_u16(data, 34)?;
    let role_counter = read_u32(data, 36)?;
    let wallet_bump = data[40];
    let sub_account_counter = read_u32(data, 44)?;

    let roles_region = &data[SWIG_HEADER_LEN..];
    let mut cursor = 0usize;
    let mut roles = Vec::with_capacity(usize::from(role_count));

    for _ in 0..role_count {
        if cursor + POSITION_LEN > roles_region.len() {
            return Err(Error::InvalidState("truncated swig role position".into()));
        }
        let authority_type = read_u16(roles_region, cursor)?;
        let authority_length = usize::from(read_u16(roles_region, cursor + 2)?);
        let num_actions = usize::from(read_u16(roles_region, cursor + 4)?);
        let role_id = read_u32(roles_region, cursor + 8)?;
        let boundary = read_u32(roles_region, cursor + 12)? as usize;

        let auth_start = cursor + POSITION_LEN;
        let auth_end = auth_start
            .checked_add(authority_length)
            .ok_or_else(|| Error::InvalidState("swig authority length overflow".into()))?;
        if boundary < auth_end || boundary > roles_region.len() {
            return Err(Error::InvalidState("invalid swig role boundary".into()));
        }
        let authority = decode_authority(authority_type, &roles_region[auth_start..auth_end])?;
        let actions_slice = &roles_region[auth_end..boundary];

        let mut actions = Vec::with_capacity(num_actions);
        let mut a_cursor = 0usize;
        while a_cursor < actions_slice.len() {
            if a_cursor + ACTION_HEADER_LEN > actions_slice.len() {
                return Err(Error::InvalidState("truncated swig action header".into()));
            }
            let action_type = read_u16(actions_slice, a_cursor)?;
            let action_len = usize::from(read_u16(actions_slice, a_cursor + 2)?);
            let a_boundary = read_u32(actions_slice, a_cursor + 4)? as usize;
            let payload_start = a_cursor + ACTION_HEADER_LEN;
            let payload_end = payload_start
                .checked_add(action_len)
                .ok_or_else(|| Error::InvalidState("swig action length overflow".into()))?;
            if a_boundary < payload_end || a_boundary > actions_slice.len() || a_boundary <= a_cursor {
                return Err(Error::InvalidState("invalid swig action boundary".into()));
            }
            actions.push(decode_action(
                action_type,
                &actions_slice[payload_start..payload_end],
            )?);
            a_cursor = a_boundary;
        }
        roles.push(DecodedRole {
            role_id,
            authority,
            actions,
        });
        cursor = boundary;
    }

    Ok(Some(DecodedSwigWallet {
        id,
        bump,
        wallet_bump,
        role_count,
        role_counter,
        sub_account_counter,
        wallet_address: derive_swig_wallet_address(&address),
        roles,
    }))
}

fn principal_for_authority(auth: &DecodedAuthority, clock_slot: u64) -> (Principal, bool) {
    match auth {
        DecodedAuthority::Ed25519 { public_key } => (Principal::Identity(public_key.to_string()), false),
        DecodedAuthority::Ed25519Session {
            public_key,
            session_key,
            current_session_expiration,
            ..
        } => {
            let active = *current_session_expiration > clock_slot && *session_key != Pubkey::default();
            if active && session_key != public_key {
                (
                    Principal::AnyOf(vec![
                        Principal::Identity(public_key.to_string()),
                        Principal::Identity(session_key.to_string()),
                    ]),
                    true,
                )
            } else {
                (Principal::Identity(public_key.to_string()), true)
            }
        }
        DecodedAuthority::Secp256k1 { public_key_hex } => {
            (Principal::Identity(format!("secp256k1:{public_key_hex}")), false)
        }
        DecodedAuthority::Secp256k1Session {
            public_key_hex,
            session_key,
            current_session_expiration,
            ..
        } => {
            let root = Principal::Identity(format!("secp256k1:{public_key_hex}"));
            let active = *current_session_expiration > clock_slot && *session_key != Pubkey::default();
            if active {
                (
                    Principal::AnyOf(vec![root, Principal::Identity(session_key.to_string())]),
                    true,
                )
            } else {
                (root, true)
            }
        }
        DecodedAuthority::Secp256r1 { public_key_hex } => {
            (Principal::Identity(format!("secp256r1:{public_key_hex}")), false)
        }
        DecodedAuthority::Secp256r1Session {
            public_key_hex,
            session_key,
            current_session_expiration,
            ..
        } => {
            let root = Principal::Identity(format!("secp256r1:{public_key_hex}"));
            let active = *current_session_expiration > clock_slot && *session_key != Pubkey::default();
            if active {
                (
                    Principal::AnyOf(vec![root, Principal::Identity(session_key.to_string())]),
                    true,
                )
            } else {
                (root, true)
            }
        }
        DecodedAuthority::ProgramExec { program_id, .. } => {
            (Principal::Identity(program_id.to_string()), false)
        }
        DecodedAuthority::ProgramExecSession {
            program_id,
            session_key,
            current_session_expiration,
            ..
        } => {
            let root = Principal::Identity(program_id.to_string());
            let active = *current_session_expiration > clock_slot && *session_key != Pubkey::default();
            if active {
                (
                    Principal::AnyOf(vec![root, Principal::Identity(session_key.to_string())]),
                    true,
                )
            } else {
                (root, true)
            }
        }
    }
}

/// Return true if any role on the decoded Swig wallet names `key` as an Ed25519 root, session key,
/// or program execution authority.
pub fn wallet_references_key(wallet: &DecodedSwigWallet, key: &Pubkey) -> bool {
    if wallet.wallet_address == *key {
        return true;
    }
    wallet.roles.iter().any(|r| match &r.authority {
        DecodedAuthority::Ed25519 { public_key } => public_key == key,
        DecodedAuthority::Ed25519Session {
            public_key,
            session_key,
            ..
        } => public_key == key || session_key == key,
        DecodedAuthority::Secp256k1Session { session_key, .. }
        | DecodedAuthority::Secp256r1Session { session_key, .. } => session_key == key,
        DecodedAuthority::ProgramExec { program_id, .. } => program_id == key,
        DecodedAuthority::ProgramExecSession {
            program_id,
            session_key,
            ..
        } => program_id == key || session_key == key,
        _ => false,
    })
}

fn mint_resource(mint: &str) -> Resource {
    Resource {
        namespace: "solana:mint".into(),
        id: mint.to_owned(),
    }
}

impl Adapter for SwigWalletAdapter {
    type State = State;

    fn protocol(&self) -> Protocol {
        Protocol {
            name: "swig",
            program_id: PROGRAM_ID,
        }
    }

    fn supports(&self, context: &NativeContext) -> bool {
        context.protocol == self.protocol().name
            && !context.deployment.is_empty()
            && !context.program_version.is_empty()
    }

    fn source_requirements(&self, state: &Self::State) -> SourceRequirements {
        SourceRequirements {
            accounts: vec![state.address],
            clock: true,
        }
    }

    fn compile_state(
        &self,
        state: &Self::State,
        context: &Context,
    ) -> Result<Vec<Authorization>, Error> {
        let Some(wallet) = decode_account(state.address, &state.account)? else {
            return Ok(Vec::new());
        };
        let subject = Subject::Identity(wallet.wallet_address.to_string());
        let resource = Resource {
            namespace: "solana:swig-wallet".into(),
            id: state.address.to_string(),
        };
        let mut grants = Vec::new();

        for role in &wallet.roles {
            let (principal, has_session) = principal_for_authority(&role.authority, state.clock_slot);
            let base_obs = if has_session {
                Observability::Partial
            } else {
                Observability::Exact
            };
            let lifecycle = Lifecycle::Active {
                valid_from: None,
                valid_until: None,
            };

            for (idx, action) in role.actions.iter().enumerate() {
                let make_auth = |suffix: &str,
                                 capability: Capability,
                                 authority_kind: AuthorityKind,
                                 constraints: ConstraintExpr,
                                 usage: UsageSemantics,
                                 observability: Observability| Authorization {
                    schema_version: SCHEMA_VERSION.into(),
                    id: format!("swig:{}:role:{}:{idx}:{suffix}", state.address, role.role_id),
                    subject: subject.clone(),
                    principal: principal.clone(),
                    resource: resource.clone(),
                    capability,
                    constraints,
                    usage,
                    lifecycle: lifecycle.clone(),
                    delegability: Delegability::None,
                    authority_kind,
                    enforcement: Enforcement::Native,
                    observability,
                    evidence: context.evidence.clone(),
                    native_context: context.native.clone(),
                };

                match action {
                    DecodedAction::All => {
                        grants.push(make_auth(
                            "all:spend",
                            Capability::Spend,
                            AuthorityKind::Direct,
                            ConstraintExpr::True,
                            UsageSemantics::Unlimited,
                            base_obs.clone(),
                        ));
                        grants.push(make_auth(
                            "all:manage",
                            Capability::ModifyAuthority,
                            AuthorityKind::Administrative,
                            ConstraintExpr::True,
                            UsageSemantics::Unlimited,
                            base_obs.clone(),
                        ));
                    }
                    DecodedAction::AllButManageAuthority => {
                        grants.push(make_auth(
                            "all-but-manage:spend",
                            Capability::Spend,
                            AuthorityKind::Direct,
                            ConstraintExpr::True,
                            UsageSemantics::Unlimited,
                            base_obs.clone(),
                        ));
                    }
                    DecodedAction::ManageAuthority
                    | DecodedAction::ReplaceAuthority
                    | DecodedAction::ManageAuthorizationLocks => {
                        grants.push(make_auth(
                            "manage-authority",
                            Capability::ModifyAuthority,
                            AuthorityKind::Administrative,
                            ConstraintExpr::True,
                            UsageSemantics::Unlimited,
                            base_obs.clone(),
                        ));
                    }
                    DecodedAction::CloseSwigAuthority => {
                        grants.push(make_auth(
                            "close",
                            Capability::Close,
                            AuthorityKind::Administrative,
                            ConstraintExpr::True,
                            UsageSemantics::OneShot { consumed: Some(false) },
                            base_obs.clone(),
                        ));
                    }
                    DecodedAction::SolLimit { amount } => {
                        grants.push(make_auth(
                            "sol-limit",
                            Capability::Spend,
                            AuthorityKind::Direct,
                            ConstraintExpr::Constraint(Constraint::AmountAtMost {
                                asset: mint_resource(WRAPPED_SOL_MINT),
                                amount: *amount,
                            }),
                            UsageSemantics::Cumulative {
                                remaining: Some(*amount),
                            },
                            base_obs.clone(),
                        ));
                    }
                    DecodedAction::SolRecurringLimit {
                        recurring_amount,
                        current_amount,
                        ..
                    } => {
                        grants.push(make_auth(
                            "sol-recurring",
                            Capability::Spend,
                            AuthorityKind::Direct,
                            ConstraintExpr::Constraint(Constraint::AmountAtMost {
                                asset: mint_resource(WRAPPED_SOL_MINT),
                                amount: *recurring_amount,
                            }),
                            UsageSemantics::Cumulative {
                                remaining: Some(*current_amount),
                            },
                            Observability::Partial,
                        ));
                    }
                    DecodedAction::SolDestinationLimit {
                        destination,
                        amount,
                    } => {
                        grants.push(make_auth(
                            "sol-dest-limit",
                            Capability::Spend,
                            AuthorityKind::Direct,
                            ConstraintExpr::All(vec![
                                ConstraintExpr::Constraint(Constraint::AmountAtMost {
                                    asset: mint_resource(WRAPPED_SOL_MINT),
                                    amount: *amount,
                                }),
                                ConstraintExpr::Constraint(Constraint::Recipient {
                                    principal: Principal::Identity(destination.to_string()),
                                }),
                            ]),
                            UsageSemantics::Cumulative {
                                remaining: Some(*amount),
                            },
                            base_obs.clone(),
                        ));
                    }
                    DecodedAction::SolRecurringDestinationLimit {
                        destination,
                        recurring_amount,
                        current_amount,
                        ..
                    } => {
                        grants.push(make_auth(
                            "sol-dest-recurring",
                            Capability::Spend,
                            AuthorityKind::Direct,
                            ConstraintExpr::All(vec![
                                ConstraintExpr::Constraint(Constraint::AmountAtMost {
                                    asset: mint_resource(WRAPPED_SOL_MINT),
                                    amount: *recurring_amount,
                                }),
                                ConstraintExpr::Constraint(Constraint::Recipient {
                                    principal: Principal::Identity(destination.to_string()),
                                }),
                            ]),
                            UsageSemantics::Cumulative {
                                remaining: Some(*current_amount),
                            },
                            Observability::Partial,
                        ));
                    }
                    DecodedAction::TokenLimit {
                        mint,
                        current_amount,
                    } => {
                        grants.push(make_auth(
                            "token-limit",
                            Capability::Spend,
                            AuthorityKind::Direct,
                            ConstraintExpr::Constraint(Constraint::AmountAtMost {
                                asset: mint_resource(&mint.to_string()),
                                amount: *current_amount,
                            }),
                            UsageSemantics::Cumulative {
                                remaining: Some(*current_amount),
                            },
                            base_obs.clone(),
                        ));
                    }
                    DecodedAction::TokenRecurringLimit {
                        mint,
                        limit,
                        current,
                        ..
                    } => {
                        grants.push(make_auth(
                            "token-recurring",
                            Capability::Spend,
                            AuthorityKind::Direct,
                            ConstraintExpr::Constraint(Constraint::AmountAtMost {
                                asset: mint_resource(&mint.to_string()),
                                amount: *limit,
                            }),
                            UsageSemantics::Cumulative {
                                remaining: Some(*current),
                            },
                            Observability::Partial,
                        ));
                    }
                    DecodedAction::TokenDestinationLimit {
                        mint,
                        destination,
                        amount,
                    } => {
                        grants.push(make_auth(
                            "token-dest-limit",
                            Capability::Spend,
                            AuthorityKind::Direct,
                            ConstraintExpr::All(vec![
                                ConstraintExpr::Constraint(Constraint::AmountAtMost {
                                    asset: mint_resource(&mint.to_string()),
                                    amount: *amount,
                                }),
                                ConstraintExpr::Constraint(Constraint::Recipient {
                                    principal: Principal::Identity(destination.to_string()),
                                }),
                            ]),
                            UsageSemantics::Cumulative {
                                remaining: Some(*amount),
                            },
                            base_obs.clone(),
                        ));
                    }
                    DecodedAction::TokenRecurringDestinationLimit {
                        mint,
                        destination,
                        recurring_amount,
                        current_amount,
                        ..
                    } => {
                        grants.push(make_auth(
                            "token-dest-recurring",
                            Capability::Spend,
                            AuthorityKind::Direct,
                            ConstraintExpr::All(vec![
                                ConstraintExpr::Constraint(Constraint::AmountAtMost {
                                    asset: mint_resource(&mint.to_string()),
                                    amount: *recurring_amount,
                                }),
                                ConstraintExpr::Constraint(Constraint::Recipient {
                                    principal: Principal::Identity(destination.to_string()),
                                }),
                            ]),
                            UsageSemantics::Cumulative {
                                remaining: Some(*current_amount),
                            },
                            Observability::Partial,
                        ));
                    }
                    DecodedAction::Program { program_id } => {
                        grants.push(make_auth(
                            "program",
                            Capability::Execute,
                            AuthorityKind::Direct,
                            ConstraintExpr::Constraint(Constraint::AllowedProgram {
                                program: Resource {
                                    namespace: "solana:program".into(),
                                    id: program_id.to_string(),
                                },
                            }),
                            UsageSemantics::Unlimited,
                            base_obs.clone(),
                        ));
                    }
                    DecodedAction::ProgramAll => {
                        grants.push(make_auth(
                            "program-all",
                            Capability::Execute,
                            AuthorityKind::Direct,
                            ConstraintExpr::True,
                            UsageSemantics::Unlimited,
                            base_obs.clone(),
                        ));
                    }
                    DecodedAction::ProgramCurated => {
                        grants.push(make_auth(
                            "program-curated",
                            Capability::Execute,
                            AuthorityKind::Direct,
                            ConstraintExpr::True,
                            UsageSemantics::Unlimited,
                            Observability::Partial,
                        ));
                    }
                    DecodedAction::StakeLimit { amount } => {
                        grants.push(make_auth(
                            "stake-limit",
                            Capability::Execute,
                            AuthorityKind::Direct,
                            ConstraintExpr::Constraint(Constraint::AmountAtMost {
                                asset: mint_resource(WRAPPED_SOL_MINT),
                                amount: *amount,
                            }),
                            UsageSemantics::Cumulative {
                                remaining: Some(*amount),
                            },
                            base_obs.clone(),
                        ));
                    }
                    DecodedAction::StakeRecurringLimit {
                        recurring_amount,
                        current_amount,
                        ..
                    } => {
                        grants.push(make_auth(
                            "stake-recurring",
                            Capability::Execute,
                            AuthorityKind::Direct,
                            ConstraintExpr::Constraint(Constraint::AmountAtMost {
                                asset: mint_resource(WRAPPED_SOL_MINT),
                                amount: *recurring_amount,
                            }),
                            UsageSemantics::Cumulative {
                                remaining: Some(*current_amount),
                            },
                            Observability::Partial,
                        ));
                    }
                    DecodedAction::StakeAll => {
                        grants.push(make_auth(
                            "stake-all",
                            Capability::Execute,
                            AuthorityKind::Direct,
                            ConstraintExpr::True,
                            UsageSemantics::Unlimited,
                            base_obs.clone(),
                        ));
                    }
                    DecodedAction::Other { .. } => {
                        grants.push(make_auth(
                            "other",
                            Capability::Execute,
                            AuthorityKind::Direct,
                            ConstraintExpr::True,
                            UsageSemantics::Unlimited,
                            Observability::Partial,
                        ));
                    }
                }
            }
        }

        Ok(grants)
    }

    fn actions(
        &self,
        _authorization: &Authorization,
        _state: &Self::State,
        _context: &Context,
    ) -> Result<Vec<Action>, Error> {
        Err(Error::UnsupportedOperation)
    }

    fn diff_transaction(
        &self,
        _instructions: &[Instruction],
        _state: &Self::State,
        _context: &Context,
    ) -> Result<Vec<AuthorizationChange>, Error> {
        Err(Error::UnsupportedOperation)
    }
}
