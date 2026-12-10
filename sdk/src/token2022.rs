use crate::{
    spl::{check_authority, AuthorityState},
    Action, ActionKind, Adapter, Context, Error, Protocol, SourceRequirements,
};
use arm::*;
use solana_account::Account;
use solana_instruction::Instruction;
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use spl_token_2022_interface::{
    extension::{
        permanent_delegate::PermanentDelegate, BaseStateWithExtensions, ExtensionType,
        StateWithExtensions,
    },
    instruction,
    state::{Account as TokenAccount, Mint, Multisig},
};

/// Account extensions the transfer and revoke paths never consult (token-2022 11.1.0
/// `process_transfer`, `process_revoke`). Anything else on the account is unsupported in strict mode.
const ACCOUNT_EXTENSIONS: [ExtensionType; 1] = [ExtensionType::ImmutableOwner];
/// Additional companion account extensions tolerated in explicit read-only partial observability mode.
const PARTIAL_ACCOUNT_EXTENSIONS: [ExtensionType; 4] = [
    ExtensionType::ImmutableOwner,
    ExtensionType::TransferFeeAmount,
    ExtensionType::TransferHookAccount,
    ExtensionType::PausableAccount,
];
/// Mint extensions that carry data only, plus the permanent delegate, which is modelled below.
/// Transfer fees, hooks, pausing, confidential transfers and non-transferability change what a
/// delegate can move, so they remain unsupported in strict mode.
const MINT_EXTENSIONS: [ExtensionType; 8] = [
    ExtensionType::PermanentDelegate,
    ExtensionType::MetadataPointer,
    ExtensionType::TokenMetadata,
    ExtensionType::GroupPointer,
    ExtensionType::GroupMemberPointer,
    ExtensionType::TokenGroup,
    ExtensionType::TokenGroupMember,
    ExtensionType::MintCloseAuthority,
];
/// Mint extensions accepted only in explicit read-only partial observability mode
/// (`Token2022PartialAdapter`). Active delegates and permanent delegates are emitted with
/// `Observability::Partial`, while `actions()` and `diff_transaction()` stay strictly fail-closed.
pub const PARTIAL_MINT_EXTENSIONS: [ExtensionType; 4] = [
    ExtensionType::TransferFeeConfig,
    ExtensionType::TransferHook,
    ExtensionType::Pausable,
    ExtensionType::DefaultAccountState,
];

/// Token-2022 reads a delegate as M-of-N signers when an account of exactly multisig size is
/// owned by either token program (11.1.0 `validate_owner`); any other key spends by signing.
fn check_delegate(state: &AuthorityState, key: Pubkey) -> Result<(), Error> {
    let mut observations = state
        .authorities
        .iter()
        .filter(|(address, _)| *address == key);
    let (_, account) = observations.next().ok_or(Error::InsufficientEvidence)?;
    if observations.next().is_some() {
        return Err(Error::InvalidState(
            "duplicate authority observation".into(),
        ));
    }
    let token_program = account.owner == spl_token_2022_interface::id()
        || account.owner == spl_token_interface::id();
    if token_program && account.data.len() == Multisig::LEN {
        return Err(Error::UnsupportedOperation);
    }
    Ok(())
}

pub const PROGRAM_VERSION: &str =
    "sha256:b2a7ce1ea6dfbcbc5ccb0e7f48f7c61dced1a86582d1c7d2e059ac54ed612da4";
pub const DEPLOYMENT: &str = "fixture:mollusk:token-2022:0.15.1";
/// Mainnet's Token-2022 at its 427147035 upgrade. The same bytes are the build OtterSec
/// verifies from solana-program/token-2022@9bc02757 (sha256 7ea94a02… without the
/// programdata padding). Token-2022 is upgradeable: any later deployment is unsupported until
/// it is verified and pinned here.
pub const LIVE_DEPLOYMENT: &str =
    "solana:loader-v3:DoU57AYuPFu2QU514RktNPG22QhApEjnKxnBcu4BHDTY:427147035";
pub const LIVE_PROGRAM_VERSION: &str =
    "sha256:0999dbf708971e723b08d1caafc988826a59c6001ed6dc02260da07defbe1469";
/// Its 460497271 upgrade, verified by OtterSec from @8867f751 (sha256 5e888b29… unpadded).
/// Approve, Revoke, owner checks and the account layout are unchanged from 9bc02757.
pub const UPGRADED_DEPLOYMENT: &str =
    "solana:loader-v3:DoU57AYuPFu2QU514RktNPG22QhApEjnKxnBcu4BHDTY:460497271";
pub const UPGRADED_PROGRAM_VERSION: &str =
    "sha256:15a2e615a42e20f31714bbaaee43002ae6f1cda2e8d7118243117ab3c1342e2d";

pub struct Token2022Adapter;

/// Explicit partial read-only Token-2022 observability adapter.
/// Surfaces active delegates and permanent delegates on mints carrying `TransferFeeConfig`,
/// `TransferHook`, `Pausable`, or `DefaultAccountState` with `Observability::Partial`, while
/// keeping `actions()` and `diff_transaction()` strictly fail-closed on non-allowlisted extensions.
pub struct Token2022PartialAdapter;

pub struct State {
    pub source: AuthorityState,
    pub mint: (Pubkey, Account),
}

fn decode_with_mode(
    state: &State,
    allow_partial: bool,
) -> Result<(TokenAccount, Option<Pubkey>, Observability), Error> {
    if state.source.account.owner != spl_token_2022_interface::id()
        || state.source.account.executable
    {
        return Err(Error::InvalidState("token account program owner".into()));
    }
    let account = StateWithExtensions::<TokenAccount>::unpack(&state.source.account.data)
        .map_err(|error| Error::InvalidState(error.to_string()))?;
    let account_extensions = account
        .get_extension_types()
        .map_err(|error| Error::InvalidState(error.to_string()))?;
    let mut partial = false;
    for extension in &account_extensions {
        if ACCOUNT_EXTENSIONS.contains(extension) {
            continue;
        }
        if allow_partial && PARTIAL_ACCOUNT_EXTENSIONS.contains(extension) {
            partial = true;
            continue;
        }
        return Err(Error::UnsupportedOperation);
    }
    if state.mint.0 != account.base.mint {
        return Err(Error::InvalidState("mint identity".into()));
    }
    if state.mint.1.data.is_empty() {
        return Err(Error::InsufficientEvidence);
    }
    if state.mint.1.owner != spl_token_2022_interface::id() || state.mint.1.executable {
        return Err(Error::InvalidState("mint program owner".into()));
    }
    let mint = StateWithExtensions::<Mint>::unpack(&state.mint.1.data)
        .map_err(|error| Error::InvalidState(error.to_string()))?;
    let extensions = mint
        .get_extension_types()
        .map_err(|error| Error::InvalidState(error.to_string()))?;
    for extension in &extensions {
        if MINT_EXTENSIONS.contains(extension) {
            continue;
        }
        if allow_partial && PARTIAL_MINT_EXTENSIONS.contains(extension) {
            partial = true;
            continue;
        }
        return Err(Error::UnsupportedOperation);
    }
    if extensions
        .iter()
        .enumerate()
        .any(|(index, extension)| extensions[..index].contains(extension))
    {
        return Err(Error::InvalidState("duplicate extension".into()));
    }
    let permanent = if !extensions.contains(&ExtensionType::PermanentDelegate) {
        None
    } else {
        let extension = mint
            .get_extension::<PermanentDelegate>()
            .map_err(|error| Error::InvalidState(error.to_string()))?;
        Option::<Pubkey>::from(extension.delegate)
    };
    // The permanent branch bypasses delegated_amount; it is not an independently consumed budget.
    if permanent.is_some() && permanent == Option::<Pubkey>::from(account.base.delegate) {
        return Err(Error::UnsupportedOperation);
    }
    let observability = if partial {
        Observability::Partial
    } else {
        Observability::Exact
    };
    Ok((account.base, permanent, observability))
}

fn decode(state: &State) -> Result<(TokenAccount, Option<Pubkey>), Error> {
    let (account, permanent, _) = decode_with_mode(state, false)?;
    Ok((account, permanent))
}

fn revoke(state: &State, signer: Pubkey) -> Result<Instruction, Error> {
    let (account, _) = decode(state)?;
    if account.is_frozen()
        || (signer != account.owner && Some(signer) != Option::<Pubkey>::from(account.delegate))
    {
        return Err(Error::UnsupportedOperation);
    }
    check_authority(&state.source, signer)?;
    instruction::revoke(
        &spl_token_2022_interface::id(),
        &state.source.address,
        &signer,
        &[],
    )
    .map_err(|error| Error::InvalidState(error.to_string()))
}

fn compile_with_mode(
    state: &State,
    context: &Context,
    allow_partial: bool,
) -> Result<Vec<Authorization>, Error> {
    let (account, permanent, observability) = decode_with_mode(state, allow_partial)?;
    let mint = Resource {
        namespace: "solana:mint".into(),
        id: account.mint.to_string(),
    };
    let mut authorizations = Vec::new();
    for (role, principal) in [
        ("delegate", Option::<Pubkey>::from(account.delegate)),
        ("permanent-delegate", permanent),
    ] {
        let Some(principal) = principal else { continue };
        check_delegate(&state.source, principal)?;
        let cumulative = role == "delegate";
        authorizations.push(Authorization {
            schema_version: SCHEMA_VERSION.into(),
            id: format!(
                "{}:{}:{role}:spend",
                context.program_id,
                if cumulative {
                    state.source.address
                } else {
                    account.mint
                }
            ),
            subject: if cumulative {
                Subject::Identity(account.owner.to_string())
            } else {
                Subject::Resource(mint.clone())
            },
            principal: Principal::Identity(principal.to_string()),
            resource: Resource {
                namespace: if cumulative {
                    "solana:token-account"
                } else {
                    "solana:mint-token-accounts"
                }
                .into(),
                id: if cumulative {
                    state.source.address
                } else {
                    account.mint
                }
                .to_string(),
            },
            capability: Capability::Spend,
            constraints: if cumulative {
                ConstraintExpr::Constraint(Constraint::AmountAtMost {
                    asset: mint.clone(),
                    amount: account.delegated_amount,
                })
            } else {
                ConstraintExpr::True
            },
            usage: if cumulative {
                UsageSemantics::Cumulative {
                    remaining: Some(account.delegated_amount),
                }
            } else {
                UsageSemantics::Unlimited
            },
            lifecycle: if cumulative && account.is_frozen() {
                Lifecycle::Suspended
            } else {
                Lifecycle::Active {
                    valid_from: None,
                    valid_until: None,
                }
            },
            delegability: Delegability::Unknown,
            authority_kind: AuthorityKind::Direct,
            enforcement: Enforcement::Native,
            observability: observability.clone(),
            evidence: context.evidence.clone(),
            native_context: context.native.clone(),
        });
    }
    Ok(authorizations)
}

impl Adapter for Token2022Adapter {
    type State = State;

    fn protocol(&self) -> Protocol {
        Protocol {
            name: "token-2022",
            program_id: spl_token_2022_interface::id(),
        }
    }

    fn supports(&self, native: &NativeContext) -> bool {
        native.protocol == "token-2022"
            && ((native.deployment == DEPLOYMENT && native.program_version == PROGRAM_VERSION)
                || (native.deployment == LIVE_DEPLOYMENT
                    && native.program_version == LIVE_PROGRAM_VERSION)
                || (native.deployment == UPGRADED_DEPLOYMENT
                    && native.program_version == UPGRADED_PROGRAM_VERSION))
            && native.adapter_version == "0.1"
    }

    fn source_requirements(&self, state: &State) -> SourceRequirements {
        let mut accounts = vec![state.source.address];
        if let Ok(account) = StateWithExtensions::<TokenAccount>::unpack(&state.source.account.data)
        {
            for key in [
                Some(account.base.mint),
                Some(account.base.owner),
                Option::<Pubkey>::from(account.base.delegate),
            ]
            .into_iter()
            .flatten()
            {
                if !accounts.contains(&key) {
                    accounts.push(key);
                }
            }
        }
        if let Ok((_, Some(permanent), _)) = decode_with_mode(state, true) {
            if !accounts.contains(&permanent) {
                accounts.push(permanent);
            }
        }
        SourceRequirements {
            accounts,
            clock: false,
        }
    }

    fn compile_state(&self, state: &State, context: &Context) -> Result<Vec<Authorization>, Error> {
        compile_with_mode(state, context, false)
    }

    fn diff_transaction(
        &self,
        instructions: &[Instruction],
        state: &State,
        context: &Context,
    ) -> Result<Vec<AuthorizationChange>, Error> {
        if instructions.len() != 1 {
            return Err(Error::UnsupportedOperation);
        }
        let (account, _) = decode(state)?;
        let instruction = &instructions[0];
        let signer = instruction
            .accounts
            .get(1)
            .ok_or(Error::UnsupportedOperation)?
            .pubkey;
        if *instruction != revoke(state, signer)? {
            return Err(Error::UnsupportedOperation);
        }
        let delegate = Option::<Pubkey>::from(account.delegate);
        Ok(self
            .compile_state(state, context)?
            .into_iter()
            .filter(|authorization| {
                delegate.is_some() && authorization.resource.namespace == "solana:token-account"
            })
            .map(|authorization| AuthorizationChange::Removed {
                authorization: Box::new(authorization),
            })
            .collect())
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
        if authorization.resource.namespace != "solana:token-account" {
            return Err(Error::UnsupportedOperation);
        }
        let (account, _) = decode(state)?;
        let mut actions = Vec::new();
        for signer in [
            Some(account.owner),
            Option::<Pubkey>::from(account.delegate),
        ]
        .into_iter()
        .flatten()
        {
            let instruction = match revoke(state, signer) {
                Ok(instruction) => instruction,
                // A delegate held by a program signs through that program, not here; the owner's
                // revoke, checked in full, still stands. Missing evidence still fails closed.
                Err(Error::UnsupportedOperation) if signer != account.owner => continue,
                Err(error) => return Err(error),
            };
            if actions
                .iter()
                .any(|action: &Action| action.instructions.first() == Some(&instruction))
            {
                continue;
            }
            actions.push(Action {
                kind: ActionKind::Revoke,
                authorization_id: authorization.id.clone(),
                instructions: vec![instruction],
            });
        }
        Ok(actions)
    }
}

impl Adapter for Token2022PartialAdapter {
    type State = State;

    fn protocol(&self) -> Protocol {
        Token2022Adapter.protocol()
    }

    fn supports(&self, native: &NativeContext) -> bool {
        Token2022Adapter.supports(native)
    }

    fn source_requirements(&self, state: &State) -> SourceRequirements {
        Token2022Adapter.source_requirements(state)
    }

    fn compile_state(&self, state: &State, context: &Context) -> Result<Vec<Authorization>, Error> {
        compile_with_mode(state, context, true)
    }

    fn diff_transaction(
        &self,
        instructions: &[Instruction],
        state: &State,
        context: &Context,
    ) -> Result<Vec<AuthorizationChange>, Error> {
        // Strictly fail-closed: non-allowlisted extensions never produce executable diffs.
        Token2022Adapter.diff_transaction(instructions, state, context)
    }

    fn actions(
        &self,
        authorization: &Authorization,
        state: &State,
        context: &Context,
    ) -> Result<Vec<Action>, Error> {
        // Strictly fail-closed: partial observability never authorizes executable actions.
        if authorization.observability != Observability::Exact {
            return Err(Error::UnsupportedOperation);
        }
        Token2022Adapter.actions(authorization, state, context)
    }
}
