//! TSIX Shared Stablecoin Spending Authority adapter.
//!
//! Decodes Borsh-serialized Policy, Grant, and Session accounts matching the frozen layouts
//! and 8-byte Anchor discriminators in TSIX `crates/spending_engine/src/solana_adapter.rs`
//! and projects them into Velon ARM 0.1 authorizations.
//!
//! No host token emulation is performed. Unknown versions, non-legacy SPL token programs,
//! wrong discriminators, truncated or trailing bytes, invalid PDA derivations, and broken
//! relational links fail closed.

use crate::{Action, ActionKind, Adapter, Context, Error, Protocol, SourceRequirements};
use arm::*;
use solana_account::Account;
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::{pubkey, Pubkey};

pub const PROTOCOL_NAME: &str = "tsix-spending-authority";
pub const ADAPTER_VERSION: &str = "0.1";
/// Deterministic spec program identity derived from sha256("tsix:spending_authority:spec:v1").
/// Replaced with a Cataloger-verified deployment hash once tsix_agent_vault is deployed.
pub const PROGRAM_ID: Pubkey = Pubkey::new_from_array([
    205, 33, 84, 97, 244, 54, 101, 56, 119, 15, 36, 146, 94, 216, 119, 119, 157, 62, 138, 101, 127,
    126, 184, 152, 122, 138, 44, 32, 151, 109, 209, 149,
]);
pub const PROGRAM_VERSION: &str = "spec:tsix-spending-authority:v1";
pub const DEPLOYMENT: &str = "spec:tsix:spending-authority:v1";

/// Legacy SPL Token program ID required by TSIX Spending Authority (Token-2022 is rejected).
pub const LEGACY_SPL_TOKEN_PROGRAM_ID: Pubkey =
    pubkey!("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");

/// Canonical PDA seed prefixes matching TSIX `solana_adapter.rs`.
pub const POLICY_SEED: &[u8] = b"policy";
pub const GRANT_SEED: &[u8] = b"grant";
pub const SESSION_SEED: &[u8] = b"session";

/// Anchor 8-byte account discriminators: sha256("account:<Name>")[0..8].
pub const POLICY_DISCRIMINATOR: [u8; 8] = [222, 135, 7, 163, 235, 177, 33, 68];
pub const GRANT_DISCRIMINATOR: [u8; 8] = [161, 166, 11, 205, 204, 135, 205, 54];
pub const SESSION_DISCRIMINATOR: [u8; 8] = [243, 81, 72, 115, 214, 188, 72, 144];
pub const PAYMENT_RECEIPT_DISCRIMINATOR: [u8; 8] = [168, 198, 209, 4, 60, 235, 126, 109];

/// Anchor 8-byte instruction discriminator: sha256("global:revoke_agent")[0..8].
pub const REVOKE_AGENT_DISCRIMINATOR: [u8; 8] = [227, 60, 209, 125, 240, 117, 163, 73];

/// Exact Borsh account sizes including the 8-byte Anchor discriminator.
pub const POLICY_SPACE: usize = 138;
pub const GRANT_SPACE: usize = 130;
pub const SESSION_SPACE: usize = 74;
pub const PAYMENT_RECEIPT_SPACE: usize = 89;

/// Supported Policy layout version.
pub const POLICY_VERSION: u8 = 1;

pub struct SpendingAuthorityAdapter;

/// Observed account set for one TSIX Spending Authority Policy and its Grants and Sessions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub policy: (Pubkey, Account),
    /// Observed SPL Token program ID bound to this Policy's mint and vault.
    pub token_program: Pubkey,
    pub grants: Vec<(Pubkey, Account)>,
    pub sessions: Vec<(Pubkey, Account)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyAccount {
    pub owner: Pubkey,
    pub policy_id: u64,
    pub mint: Pubkey,
    pub vault: Pubkey,
    pub lifetime_limit: u64,
    pub spent: u64,
    pub reserved: u64,
    pub version: u8,
    pub bump: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantAccount {
    pub policy: Pubkey,
    pub agent: Pubkey,
    pub recipient_token_account: Pubkey,
    pub lifetime_limit: u64,
    pub spent: u64,
    pub reserved: u64,
    pub active: bool,
    pub bump: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionStatus {
    Open,
    Settled,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionAccount {
    pub grant: Pubkey,
    pub session_id: u64,
    pub maximum: u64,
    pub settled_amount: u64,
    pub expires_at: i64,
    pub status: SessionStatus,
    pub bump: u8,
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        let (head, tail) = self
            .0
            .split_first_chunk::<N>()
            .ok_or_else(|| Error::InvalidState("truncated account".into()))?;
        self.0 = tail;
        Ok(*head)
    }

    fn key(&mut self) -> Result<Pubkey, Error> {
        self.take().map(Pubkey::new_from_array)
    }

    fn u64_le(&mut self) -> Result<u64, Error> {
        self.take().map(u64::from_le_bytes)
    }

    fn i64_le(&mut self) -> Result<i64, Error> {
        self.take().map(i64::from_le_bytes)
    }

    fn u8_val(&mut self) -> Result<u8, Error> {
        let [byte] = self.take()?;
        Ok(byte)
    }
}

fn owned_exact<'a>(
    account: &'a Account,
    program_id: &Pubkey,
    discriminator: [u8; 8],
    expected_len: usize,
) -> Result<Reader<'a>, Error> {
    if account.owner != *program_id || account.executable {
        return Err(Error::InvalidState("program owner".into()));
    }
    if account.data.len() != expected_len {
        return Err(Error::InvalidState("account length".into()));
    }
    let mut reader = Reader(&account.data);
    if reader.take::<8>()? != discriminator {
        return Err(Error::InvalidState("account discriminator".into()));
    }
    Ok(reader)
}

pub fn decode_policy(
    address: Pubkey,
    account: &Account,
    program_id: &Pubkey,
) -> Result<PolicyAccount, Error> {
    let mut reader = owned_exact(account, program_id, POLICY_DISCRIMINATOR, POLICY_SPACE)?;
    let owner = reader.key()?;
    let policy_id = reader.u64_le()?;
    let mint = reader.key()?;
    let vault = reader.key()?;
    let lifetime_limit = reader.u64_le()?;
    let spent = reader.u64_le()?;
    let reserved = reader.u64_le()?;
    let version = reader.u8_val()?;
    let bump = reader.u8_val()?;

    let used = spent
        .checked_add(reserved)
        .ok_or_else(|| Error::InvalidState("policy counter overflow".into()))?;
    let pda = Pubkey::find_program_address(
        &[POLICY_SEED, owner.as_ref(), &policy_id.to_le_bytes()],
        program_id,
    );
    if !reader.0.is_empty()
        || version != POLICY_VERSION
        || owner == Pubkey::default()
        || mint == Pubkey::default()
        || vault == Pubkey::default()
        || lifetime_limit == 0
        || used > lifetime_limit
        || pda != (address, bump)
    {
        return Err(Error::InvalidState("policy".into()));
    }
    Ok(PolicyAccount {
        owner,
        policy_id,
        mint,
        vault,
        lifetime_limit,
        spent,
        reserved,
        version,
        bump,
    })
}

pub fn decode_grant(
    address: Pubkey,
    account: &Account,
    policy_pda: Pubkey,
    policy_vault: Pubkey,
    program_id: &Pubkey,
) -> Result<GrantAccount, Error> {
    let mut reader = owned_exact(account, program_id, GRANT_DISCRIMINATOR, GRANT_SPACE)?;
    let policy = reader.key()?;
    let agent = reader.key()?;
    let recipient_token_account = reader.key()?;
    let lifetime_limit = reader.u64_le()?;
    let spent = reader.u64_le()?;
    let reserved = reader.u64_le()?;
    let active = match reader.u8_val()? {
        0 => false,
        1 => true,
        _ => return Err(Error::InvalidState("grant active flag".into())),
    };
    let bump = reader.u8_val()?;

    let used = spent
        .checked_add(reserved)
        .ok_or_else(|| Error::InvalidState("grant counter overflow".into()))?;
    let pda =
        Pubkey::find_program_address(&[GRANT_SEED, policy.as_ref(), agent.as_ref()], program_id);
    if !reader.0.is_empty()
        || policy != policy_pda
        || agent == Pubkey::default()
        || recipient_token_account == Pubkey::default()
        || recipient_token_account == policy_vault
        || lifetime_limit == 0
        || used > lifetime_limit
        || pda != (address, bump)
    {
        return Err(Error::InvalidState("grant".into()));
    }
    Ok(GrantAccount {
        policy,
        agent,
        recipient_token_account,
        lifetime_limit,
        spent,
        reserved,
        active,
        bump,
    })
}

pub fn decode_session(
    address: Pubkey,
    account: &Account,
    program_id: &Pubkey,
) -> Result<SessionAccount, Error> {
    let mut reader = owned_exact(account, program_id, SESSION_DISCRIMINATOR, SESSION_SPACE)?;
    let grant = reader.key()?;
    let session_id = reader.u64_le()?;
    let maximum = reader.u64_le()?;
    let settled_amount = reader.u64_le()?;
    let expires_at = reader.i64_le()?;
    let status = match reader.u8_val()? {
        0 => SessionStatus::Open,
        1 => SessionStatus::Settled,
        2 => SessionStatus::Closed,
        _ => return Err(Error::InvalidState("session status".into())),
    };
    let bump = reader.u8_val()?;

    let settled_valid = match status {
        SessionStatus::Open | SessionStatus::Closed => settled_amount == 0,
        SessionStatus::Settled => settled_amount > 0 && settled_amount <= maximum,
    };
    let pda = Pubkey::find_program_address(
        &[SESSION_SEED, grant.as_ref(), &session_id.to_le_bytes()],
        program_id,
    );
    if !reader.0.is_empty()
        || grant == Pubkey::default()
        || maximum == 0
        || !settled_valid
        || pda != (address, bump)
    {
        return Err(Error::InvalidState("session".into()));
    }
    Ok(SessionAccount {
        grant,
        session_id,
        maximum,
        settled_amount,
        expires_at,
        status,
        bump,
    })
}

pub fn policy_revoke_id(policy_pda: Pubkey) -> String {
    format!("{PROGRAM_ID}:{policy_pda}:policy:revoke")
}

pub fn grant_spend_id(grant_pda: Pubkey) -> String {
    format!("{PROGRAM_ID}:{grant_pda}:grant:spend")
}

pub fn session_spend_id(session_pda: Pubkey) -> String {
    format!("{PROGRAM_ID}:{session_pda}:session:spend")
}

pub fn revoke_agent_instruction(
    policy_pda: Pubkey,
    owner: Pubkey,
    grant_pda: Pubkey,
) -> Instruction {
    Instruction {
        program_id: PROGRAM_ID,
        accounts: vec![
            AccountMeta::new_readonly(policy_pda, false),
            AccountMeta::new_readonly(owner, true),
            AccountMeta::new(grant_pda, false),
        ],
        data: REVOKE_AGENT_DISCRIMINATOR.to_vec(),
    }
}

fn account_resource(key: Pubkey) -> Resource {
    Resource {
        namespace: "solana:account".into(),
        id: key.to_string(),
    }
}

fn mint_resource(key: Pubkey) -> Resource {
    Resource {
        namespace: "solana:mint".into(),
        id: key.to_string(),
    }
}

struct DecodedState {
    policy_pda: Pubkey,
    policy: PolicyAccount,
    grants: Vec<(Pubkey, GrantAccount)>,
    sessions: Vec<(Pubkey, SessionAccount)>,
}

fn decode_state(state: &State) -> Result<Option<DecodedState>, Error> {
    if state.token_program != LEGACY_SPL_TOKEN_PROGRAM_ID {
        return Err(Error::InvalidState("unsupported token program".into()));
    }
    if state.policy.1 == Account::default() {
        if state.grants.is_empty() && state.sessions.is_empty() {
            return Ok(None);
        }
        return Err(Error::InvalidState(
            "grants or sessions without policy".into(),
        ));
    }

    let policy_pda = state.policy.0;
    let policy = decode_policy(policy_pda, &state.policy.1, &PROGRAM_ID)?;

    let mut grants: Vec<(Pubkey, GrantAccount)> = Vec::with_capacity(state.grants.len());
    let mut sum_grant_spent: u128 = 0;
    let mut sum_grant_reserved: u128 = 0;
    for (grant_pda, grant_acc) in &state.grants {
        if grants.iter().any(|(addr, _)| addr == grant_pda) {
            return Err(Error::InvalidState("duplicate grant account".into()));
        }
        let grant = decode_grant(*grant_pda, grant_acc, policy_pda, policy.vault, &PROGRAM_ID)?;
        sum_grant_spent = sum_grant_spent
            .checked_add(u128::from(grant.spent))
            .ok_or_else(|| Error::InvalidState("grant spent sum overflow".into()))?;
        sum_grant_reserved = sum_grant_reserved
            .checked_add(u128::from(grant.reserved))
            .ok_or_else(|| Error::InvalidState("grant reserved sum overflow".into()))?;
        grants.push((*grant_pda, grant));
    }
    if sum_grant_spent > u128::from(policy.spent)
        || sum_grant_reserved > u128::from(policy.reserved)
    {
        return Err(Error::InvalidState(
            "grant counters exceed policy counters".into(),
        ));
    }

    let mut sessions: Vec<(Pubkey, SessionAccount)> = Vec::with_capacity(state.sessions.len());
    for (session_pda, session_acc) in &state.sessions {
        if sessions.iter().any(|(addr, _)| addr == session_pda) {
            return Err(Error::InvalidState("duplicate session account".into()));
        }
        let session = decode_session(*session_pda, session_acc, &PROGRAM_ID)?;
        if !grants.iter().any(|(addr, _)| *addr == session.grant) {
            return Err(Error::InvalidState("session grant not found".into()));
        }
        sessions.push((*session_pda, session));
    }

    for (grant_pda, grant) in &grants {
        let open_sum: u128 = sessions
            .iter()
            .filter(|(_, s)| s.grant == *grant_pda && s.status == SessionStatus::Open)
            .try_fold(0u128, |acc, (_, s)| acc.checked_add(u128::from(s.maximum)))
            .ok_or_else(|| Error::InvalidState("open session sum overflow".into()))?;
        if open_sum > u128::from(grant.reserved) {
            return Err(Error::InvalidState(
                "open sessions exceed grant reserved".into(),
            ));
        }
    }

    Ok(Some(DecodedState {
        policy_pda,
        policy,
        grants,
        sessions,
    }))
}

fn project_grant_spend(
    policy_pda: Pubkey,
    policy: &PolicyAccount,
    grant_pda: Pubkey,
    grant: &GrantAccount,
    context: &Context,
) -> Result<Authorization, Error> {
    let policy_used = policy
        .spent
        .checked_add(policy.reserved)
        .ok_or_else(|| Error::InvalidState("policy counter overflow".into()))?;
    let policy_avail = policy
        .lifetime_limit
        .checked_sub(policy_used)
        .ok_or_else(|| Error::InvalidState("policy over limit".into()))?;
    let grant_used = grant
        .spent
        .checked_add(grant.reserved)
        .ok_or_else(|| Error::InvalidState("grant counter overflow".into()))?;
    let grant_avail = grant
        .lifetime_limit
        .checked_sub(grant_used)
        .ok_or_else(|| Error::InvalidState("grant over limit".into()))?;
    let conservative_remaining = grant_avail.min(policy_avail);

    Ok(Authorization {
        schema_version: SCHEMA_VERSION.into(),
        id: grant_spend_id(grant_pda),
        subject: Subject::Resource(account_resource(policy_pda)),
        principal: Principal::Identity(grant.agent.to_string()),
        resource: account_resource(policy.vault),
        capability: Capability::Spend,
        constraints: ConstraintExpr::All(vec![
            ConstraintExpr::Constraint(Constraint::AmountAtMost {
                asset: mint_resource(policy.mint),
                amount: grant.lifetime_limit,
            }),
            ConstraintExpr::Constraint(Constraint::Recipient {
                principal: Principal::Identity(grant.recipient_token_account.to_string()),
            }),
            ConstraintExpr::Constraint(Constraint::AllowedProgram {
                program: account_resource(LEGACY_SPL_TOKEN_PROGRAM_ID),
            }),
        ]),
        usage: UsageSemantics::Cumulative {
            remaining: Some(conservative_remaining),
        },
        lifecycle: Lifecycle::Active {
            valid_from: None,
            valid_until: None,
        },
        delegability: Delegability::None,
        authority_kind: AuthorityKind::Direct,
        enforcement: Enforcement::Native,
        observability: Observability::Exact,
        evidence: context.evidence.clone(),
        native_context: context.native.clone(),
    })
}

impl Adapter for SpendingAuthorityAdapter {
    type State = State;

    fn protocol(&self) -> Protocol {
        Protocol {
            name: PROTOCOL_NAME,
            program_id: PROGRAM_ID,
        }
    }

    fn supports(&self, native: &NativeContext) -> bool {
        native.protocol == PROTOCOL_NAME
            && native.deployment == DEPLOYMENT
            && native.program_version == PROGRAM_VERSION
            && native.adapter_version == ADAPTER_VERSION
    }

    fn source_requirements(&self, state: &State) -> SourceRequirements {
        let mut accounts = vec![state.policy.0];
        if let Ok(policy) = decode_policy(state.policy.0, &state.policy.1, &PROGRAM_ID) {
            if !accounts.contains(&policy.vault) {
                accounts.push(policy.vault);
            }
        }
        for (grant_pda, _) in &state.grants {
            if !accounts.contains(grant_pda) {
                accounts.push(*grant_pda);
            }
        }
        for (session_pda, _) in &state.sessions {
            if !accounts.contains(session_pda) {
                accounts.push(*session_pda);
            }
        }
        SourceRequirements {
            accounts,
            clock: true,
        }
    }

    fn compile_state(&self, state: &State, context: &Context) -> Result<Vec<Authorization>, Error> {
        let Some(decoded) = decode_state(state)? else {
            return Ok(vec![]);
        };
        let mut out = Vec::new();

        // Policy administrative revoke authority for the policy owner.
        out.push(Authorization {
            schema_version: SCHEMA_VERSION.into(),
            id: policy_revoke_id(decoded.policy_pda),
            subject: Subject::Resource(account_resource(decoded.policy_pda)),
            principal: Principal::Identity(decoded.policy.owner.to_string()),
            resource: account_resource(decoded.policy.vault),
            capability: Capability::RevokeAuthority,
            constraints: ConstraintExpr::True,
            usage: UsageSemantics::Unlimited,
            lifecycle: Lifecycle::Active {
                valid_from: None,
                valid_until: None,
            },
            delegability: Delegability::None,
            authority_kind: AuthorityKind::Administrative,
            enforcement: Enforcement::Native,
            observability: Observability::Exact,
            evidence: context.evidence.clone(),
            native_context: context.native.clone(),
        });

        // Active Grants emit Direct Capability::Spend; inactive Grants emit no spend authority.
        for (grant_pda, grant) in &decoded.grants {
            if grant.active {
                out.push(project_grant_spend(
                    decoded.policy_pda,
                    &decoded.policy,
                    *grant_pda,
                    grant,
                    context,
                )?);
            }
        }

        // Open Sessions emit Derived Capability::Spend bounded by expires_at even after revoke.
        // Settled and Closed Sessions emit no active spend authority.
        for (session_pda, session) in &decoded.sessions {
            if session.status != SessionStatus::Open {
                continue;
            }
            let (_, parent_grant) = decoded
                .grants
                .iter()
                .find(|(addr, _)| *addr == session.grant)
                .ok_or_else(|| Error::InvalidState("session grant not found".into()))?;
            out.push(Authorization {
                schema_version: SCHEMA_VERSION.into(),
                id: session_spend_id(*session_pda),
                subject: Subject::Resource(account_resource(decoded.policy_pda)),
                principal: Principal::Identity(parent_grant.agent.to_string()),
                resource: account_resource(decoded.policy.vault),
                capability: Capability::Spend,
                constraints: ConstraintExpr::All(vec![
                    ConstraintExpr::Constraint(Constraint::AmountAtMost {
                        asset: mint_resource(decoded.policy.mint),
                        amount: session.maximum,
                    }),
                    ConstraintExpr::Constraint(Constraint::Recipient {
                        principal: Principal::Identity(
                            parent_grant.recipient_token_account.to_string(),
                        ),
                    }),
                    ConstraintExpr::Constraint(Constraint::AllowedProgram {
                        program: account_resource(LEGACY_SPL_TOKEN_PROGRAM_ID),
                    }),
                    ConstraintExpr::Constraint(Constraint::Before {
                        unix_seconds: session.expires_at,
                    }),
                ]),
                usage: UsageSemantics::OneShot {
                    consumed: Some(false),
                },
                lifecycle: Lifecycle::Active {
                    valid_from: None,
                    valid_until: Some(session.expires_at),
                },
                delegability: Delegability::None,
                authority_kind: AuthorityKind::Derived {
                    parents: vec![grant_spend_id(session.grant)],
                },
                enforcement: Enforcement::Native,
                observability: Observability::Exact,
                evidence: context.evidence.clone(),
                native_context: context.native.clone(),
            });
        }

        Ok(out)
    }

    fn diff_transaction(
        &self,
        instructions: &[Instruction],
        state: &State,
        context: &Context,
    ) -> Result<Vec<AuthorizationChange>, Error> {
        let Some(decoded) = decode_state(state)? else {
            return Err(Error::UnsupportedOperation);
        };
        let [instruction] = instructions else {
            return Err(Error::UnsupportedOperation);
        };
        for (grant_pda, grant) in &decoded.grants {
            if !grant.active {
                continue;
            }
            let expected =
                revoke_agent_instruction(decoded.policy_pda, decoded.policy.owner, *grant_pda);
            if *instruction == expected {
                let removed = project_grant_spend(
                    decoded.policy_pda,
                    &decoded.policy,
                    *grant_pda,
                    grant,
                    context,
                )?;
                return Ok(vec![AuthorizationChange::Removed {
                    authorization: Box::new(removed),
                }]);
            }
        }
        Err(Error::UnsupportedOperation)
    }

    fn actions(
        &self,
        authorization: &Authorization,
        state: &State,
        context: &Context,
    ) -> Result<Vec<Action>, Error> {
        if !self.compile_state(state, context)?.contains(authorization) {
            return Err(Error::InvalidProjection);
        }
        if authorization.capability != Capability::Spend
            || authorization.authority_kind != AuthorityKind::Direct
        {
            return Err(Error::UnsupportedOperation);
        }
        let Some(decoded) = decode_state(state)? else {
            return Err(Error::InvalidProjection);
        };
        for (grant_pda, grant) in &decoded.grants {
            if grant.active && grant_spend_id(*grant_pda) == authorization.id {
                return Ok(vec![Action {
                    kind: ActionKind::Revoke,
                    authorization_id: authorization.id.clone(),
                    instructions: vec![revoke_agent_instruction(
                        decoded.policy_pda,
                        decoded.policy.owner,
                        *grant_pda,
                    )],
                }]);
            }
        }
        Err(Error::InvalidProjection)
    }
}
