//! Semantic adapter for Velon's formally verified Lean 4 sBPF v3 Spending Authority Kernel
//! (`kernel/VelonSpendingKernel.lean`).
//!
//! Decodes the 96-byte canonical kernel state account (`owner`, `delegate`, `cap`, `spent`,
//! `expiry_slot`, `flags`), compiles ARM v0.1 standing spending authorizations, diffs
//! canonical `Revoke` (`op = 3`) instructions, and emits owner-signed kill-switch actions.

use crate::{Action, ActionKind, Adapter, Context, Error, Protocol, SourceRequirements};
use arm::*;
use solana_account::Account;
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;

pub const PROTOCOL_NAME: &str = "velon-spending-kernel";
pub const ADAPTER_VERSION: &str = "0.1";
pub const STATE_LEN: usize = 96;

pub const FLAG_UNINIT: u64 = 0;
pub const FLAG_ACTIVE: u64 = 1;
pub const FLAG_REVOKED: u64 = 3;

pub const OP_INITIALIZE: u8 = 1;
pub const OP_CONSUME: u8 = 2;
pub const OP_REVOKE: u8 = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpendingKernelAdapter {
    pub program_id: Pubkey,
}

impl SpendingKernelAdapter {
    pub fn new(program_id: Pubkey) -> Self {
        Self { program_id }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub address: Pubkey,
    pub account: Account,
    pub clock_slot: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedKernelState {
    pub owner: Pubkey,
    pub delegate: Pubkey,
    pub cap: u64,
    pub spent: u64,
    pub expiry_slot: u64,
    pub flags: u64,
}

impl DecodedKernelState {
    pub fn remaining(&self) -> u64 {
        self.cap.saturating_sub(self.spent)
    }

    pub fn is_active(&self) -> bool {
        self.flags == FLAG_ACTIVE
    }

    pub fn is_revoked(&self) -> bool {
        self.flags == FLAG_REVOKED
    }

    pub fn is_expired(&self, clock_slot: u64) -> bool {
        self.expiry_slot != 0 && clock_slot >= self.expiry_slot
    }
}

fn read_pubkey(data: &[u8], off: usize) -> Result<Pubkey, Error> {
    let bytes: [u8; 32] = data
        .get(off..off + 32)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| Error::InvalidState("truncated velon kernel state".into()))?;
    Ok(Pubkey::new_from_array(bytes))
}

fn read_u64(data: &[u8], off: usize) -> Result<u64, Error> {
    let bytes: [u8; 8] = data
        .get(off..off + 8)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| Error::InvalidState("truncated velon kernel state".into()))?;
    Ok(u64::from_le_bytes(bytes))
}

/// Decode the 96-byte Velon Spending Kernel account state.
pub fn decode_state(program_id: &Pubkey, account: &Account) -> Result<Option<DecodedKernelState>, Error> {
    if account.owner == Pubkey::default()
        && !account.executable
        && account.lamports == 0
        && account.data.is_empty()
    {
        return Ok(None);
    }
    if account.owner != *program_id || account.executable {
        return Err(Error::InvalidState("velon kernel program owner mismatch".into()));
    }
    if account.data.len() != STATE_LEN {
        return Err(Error::InvalidState("velon kernel state length must be 96".into()));
    }
    let flags = read_u64(&account.data, 88)?;
    if flags == FLAG_UNINIT {
        return Ok(None);
    }
    if flags != FLAG_ACTIVE && flags != FLAG_REVOKED {
        return Err(Error::InvalidState(format!("unknown kernel flags {flags}")));
    }
    Ok(Some(DecodedKernelState {
        owner: read_pubkey(&account.data, 0)?,
        delegate: read_pubkey(&account.data, 32)?,
        cap: read_u64(&account.data, 64)?,
        spent: read_u64(&account.data, 72)?,
        expiry_slot: read_u64(&account.data, 80)?,
        flags,
    }))
}

/// Build the canonical `op = 1` Initialize instruction (`49` bytes).
pub fn initialize_instruction(
    program_id: Pubkey,
    state_account: Pubkey,
    owner: Pubkey,
    delegate: Pubkey,
    cap: u64,
    expiry_slot: u64,
) -> Instruction {
    let mut data = Vec::with_capacity(49);
    data.push(OP_INITIALIZE);
    data.extend_from_slice(delegate.as_ref());
    data.extend_from_slice(&cap.to_le_bytes());
    data.extend_from_slice(&expiry_slot.to_le_bytes());
    Instruction {
        program_id,
        accounts: vec![
            AccountMeta::new(state_account, false),
            AccountMeta::new_readonly(owner, true),
        ],
        data,
    }
}

/// Build the canonical `op = 2` Consume instruction (`9` bytes).
pub fn consume_instruction(
    program_id: Pubkey,
    state_account: Pubkey,
    delegate: Pubkey,
    amount: u64,
) -> Instruction {
    let mut data = Vec::with_capacity(9);
    data.push(OP_CONSUME);
    data.extend_from_slice(&amount.to_le_bytes());
    Instruction {
        program_id,
        accounts: vec![
            AccountMeta::new(state_account, false),
            AccountMeta::new_readonly(delegate, true),
        ],
        data,
    }
}

/// Build the canonical `op = 3` Revoke kill-switch instruction (`1` byte).
pub fn revoke_instruction(program_id: Pubkey, state_account: Pubkey, owner: Pubkey) -> Instruction {
    Instruction {
        program_id,
        accounts: vec![
            AccountMeta::new(state_account, false),
            AccountMeta::new_readonly(owner, true),
        ],
        data: vec![OP_REVOKE],
    }
}

fn compile_decoded(
    decoded: &DecodedKernelState,
    state: &State,
    context: &Context,
) -> Authorization {
    let resource = Resource {
        namespace: "solana:velon-spending-kernel".into(),
        id: state.address.to_string(),
    };
    let asset = Resource {
        namespace: "velon:spending-unit".into(),
        id: state.address.to_string(),
    };
    let lifecycle = if decoded.is_revoked() {
        Lifecycle::Revoked
    } else if decoded.is_expired(state.clock_slot) {
        Lifecycle::Suspended
    } else {
        Lifecycle::Active {
            valid_from: None,
            valid_until: None,
        }
    };
    let observability = if decoded.expiry_slot > 0 && !decoded.is_revoked() && !decoded.is_expired(state.clock_slot) {
        // Slot-based expiry cannot be projected to an exact Unix timestamp without slot duration assumptions.
        Observability::Partial
    } else {
        Observability::Exact
    };
    Authorization {
        schema_version: SCHEMA_VERSION.into(),
        id: format!(
            "{}:{}:spend:{}",
            context.program_id, state.address, decoded.delegate
        ),
        subject: Subject::Identity(decoded.owner.to_string()),
        principal: Principal::Identity(decoded.delegate.to_string()),
        resource,
        capability: Capability::Spend,
        constraints: ConstraintExpr::Constraint(Constraint::AmountAtMost {
            asset,
            amount: decoded.cap,
        }),
        usage: UsageSemantics::Cumulative {
            remaining: Some(decoded.remaining()),
        },
        lifecycle,
        delegability: Delegability::None,
        authority_kind: AuthorityKind::Direct,
        enforcement: Enforcement::Native,
        observability,
        evidence: context.evidence.clone(),
        native_context: context.native.clone(),
    }
}

impl Adapter for SpendingKernelAdapter {
    type State = State;

    fn protocol(&self) -> Protocol {
        Protocol {
            name: PROTOCOL_NAME,
            program_id: self.program_id,
        }
    }

    fn supports(&self, native: &NativeContext) -> bool {
        native.protocol == PROTOCOL_NAME && native.adapter_version == ADAPTER_VERSION
    }

    fn source_requirements(&self, state: &State) -> SourceRequirements {
        SourceRequirements {
            accounts: vec![state.address],
            clock: true,
        }
    }

    fn compile_state(&self, state: &State, context: &Context) -> Result<Vec<Authorization>, Error> {
        let Some(decoded) = decode_state(&self.program_id, &state.account)? else {
            return Ok(vec![]);
        };
        Ok(vec![compile_decoded(&decoded, state, context)])
    }

    fn diff_transaction(
        &self,
        instructions: &[Instruction],
        state: &State,
        context: &Context,
    ) -> Result<Vec<AuthorizationChange>, Error> {
        let Some(decoded) = decode_state(&self.program_id, &state.account)? else {
            return Err(Error::UnsupportedOperation);
        };
        if !decoded.is_active() {
            return Err(Error::UnsupportedOperation);
        }
        let expected_revoke = revoke_instruction(self.program_id, state.address, decoded.owner);
        if instructions != [expected_revoke] {
            return Err(Error::UnsupportedOperation);
        }
        let before = compile_decoded(&decoded, state, context);
        let mut after_decoded = decoded;
        after_decoded.flags = FLAG_REVOKED;
        let after = compile_decoded(&after_decoded, state, context);
        Ok(vec![AuthorizationChange::Changed {
            before: Box::new(before),
            after: Box::new(after),
        }])
    }

    fn actions(
        &self,
        authorization: &Authorization,
        state: &State,
        context: &Context,
    ) -> Result<Vec<Action>, Error> {
        let compiled = self.compile_state(state, context)?;
        if !compiled.contains(authorization) {
            return Err(Error::InvalidProjection);
        }
        let Some(decoded) = decode_state(&self.program_id, &state.account)? else {
            return Ok(vec![]);
        };
        if !decoded.is_active() {
            return Ok(vec![]);
        }
        Ok(vec![Action {
            kind: ActionKind::Revoke,
            authorization_id: authorization.id.clone(),
            instructions: vec![revoke_instruction(
                self.program_id,
                state.address,
                decoded.owner,
            )],
        }])
    }
}
