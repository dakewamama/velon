//! Deterministic plain-language summaries for canonical ARM authorizations.
//! Direct Rust port of `app/src/plain.ts` (`sentence`, `allowance`, `status`, `exposure`).

use arm::{
    AuthorityKind, Authorization, Availability, Capability, Constraint, ConstraintExpr, Lifecycle,
    Observability, Principal, Subject, UsageSemantics,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Past 2^63 an approval is beyond any real balance, so it reads as no practical limit.
pub const NEAR_MAX: u64 = 1_u64 << 63;
pub const UNLIMITED: u64 = u64::MAX;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenMeta {
    pub symbol: Option<String>,
    pub name: Option<String>,
    pub verified: bool,
    pub decimals: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HolderKind {
    Listed,
    Wallet,
    Program,
    Owned,
    Account,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    pub kind: HolderKind,
    pub title: String,
}

#[derive(Clone, Debug, Default)]
pub struct Facts {
    pub viewer: Option<String>,
    pub yours: bool,
    pub token: Option<TokenMeta>,
    pub delegate: Option<Holder>,
    pub now: Option<i64>,
    pub then: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLabel {
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorizationSummary {
    pub plain_summary: String,
    pub allowance_label: String,
    pub status_label: StatusLabel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exposure: Option<String>,
}

/// Word joiners keep a shortened address on one line (`app/src/wire.ts::short`).
pub fn short(address: &str) -> String {
    let chars: Vec<char> = address.chars().collect();
    if chars.len() <= 8 {
        return address.to_owned();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}\u{2060}…\u{2060}{tail}")
}

fn comma_u128(value: u128) -> String {
    let digits = value.to_string();
    let bytes = digits.as_bytes();
    let mut out = String::with_capacity(bytes.len() + bytes.len() / 3);
    for (idx, ch) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(*ch as char);
    }
    out
}

pub fn decimal(units: u64, scale: u8) -> String {
    if scale == 0 {
        return comma_u128(u128::from(units));
    }
    let base = 10_u128.pow(u32::from(scale));
    let whole = comma_u128(u128::from(units) / base);
    let rem = u128::from(units) % base;
    let padded = format!("{rem:0width$}", width = usize::from(scale));
    let trimmed = padded.trim_end_matches('0');
    if trimmed.is_empty() {
        whole
    } else {
        format!("{whole}.{trimmed}")
    }
}

/// Only exact calendar-like lengths get a name; anything else stays in seconds.
pub fn period_name(seconds: u64) -> String {
    match seconds {
        2_592_000 => "30 days".into(),
        604_800 => "week".into(),
        86_400 => "day".into(),
        3_600 => "hour".into(),
        other => format!("{} seconds", comma_u128(u128::from(other))),
    }
}

/// Fixed UTC format matching JS `toLocaleString("en-US", { dateStyle: "medium", timeStyle: "short", timeZone: "UTC" }) + " UTC"`.
pub fn when(seconds: i64) -> Option<String> {
    if !(-62_135_596_800..=253_402_300_799).contains(&seconds) {
        return None;
    }
    let days = seconds.div_euclid(86_400);
    let secs_of_day = seconds.rem_euclid(86_400);
    let hour24 = (secs_of_day / 3600) as u32;
    let minute = ((secs_of_day % 3600) / 60) as u32;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as usize;
    let year = y + if month <= 2 { 1 } else { 0 };
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (hour12, ampm) = match hour24 {
        0 => (12, "AM"),
        1..=11 => (hour24, "AM"),
        12 => (12, "PM"),
        _ => (hour24 - 12, "PM"),
    };
    Some(format!(
        "{} {day}, {year}, {hour12}:{minute:02} {ampm} UTC",
        MONTHS[month - 1]
    ))
}

fn date_label(seconds: i64) -> String {
    when(seconds).unwrap_or_else(|| "a date shown in Technical details".into())
}

fn listed(token: Option<&TokenMeta>) -> Option<&str> {
    let token = token?;
    if token.verified {
        token.symbol.as_deref().filter(|s| !s.is_empty())
    } else {
        None
    }
}

pub fn mint_of(grant: &Authorization) -> Option<&str> {
    let leaves: Vec<&ConstraintExpr> = match &grant.constraints {
        ConstraintExpr::All(items) => items.iter().collect(),
        other => vec![other],
    };
    for leaf in leaves {
        if let ConstraintExpr::Constraint(Constraint::AmountAtMost { asset, .. }) = leaf
            && asset.namespace == "solana:mint"
        {
            return Some(asset.id.as_str());
        }
    }
    None
}

pub fn asset_mint(grant: &Authorization) -> Option<&str> {
    mint_of(grant).or_else(|| {
        if grant.resource.namespace == "solana:mint-token-accounts" {
            Some(grant.resource.id.as_str())
        } else {
            None
        }
    })
}

pub struct Limit {
    pub amount: u64,
    pub more: bool,
}

pub fn limit_of(grant: &Authorization) -> Option<Limit> {
    let leaves: Vec<&ConstraintExpr> = match &grant.constraints {
        ConstraintExpr::All(items) => items.iter().collect(),
        other => vec![other],
    };
    let mut amount_found: Option<u64> = None;
    let mut count = 0usize;
    for leaf in &leaves {
        match leaf {
            ConstraintExpr::True => {}
            ConstraintExpr::Constraint(Constraint::AmountAtMost { amount, .. }) => {
                count += 1;
                amount_found = Some(*amount);
            }
            ConstraintExpr::Constraint(_) => {}
            _ => return None,
        }
    }
    if count != 1 {
        return None;
    }
    Some(Limit {
        amount: amount_found?,
        more: leaves.len() > 1,
    })
}

pub fn subscriptions_authority(grant: &Authorization) -> bool {
    grant.native_context.protocol == "subscriptions"
        && matches!(grant.authority_kind, AuthorityKind::Direct)
        && grant.capability == Capability::Spend
}

fn holder_of(grant: &Authorization, facts: &Facts) -> String {
    if subscriptions_authority(grant) {
        return "Solana Subscriptions".into();
    }
    match &grant.principal {
        Principal::AnyOf(items) => format!("Any of {} keys", items.len()),
        Principal::AllOf(items) => format!("{} keys acting together", items.len()),
        Principal::Identity(id) => {
            let key = short(id);
            match facts.delegate.as_ref() {
                Some(Holder {
                    kind: HolderKind::Listed,
                    title,
                }) => title.clone(),
                Some(Holder {
                    kind: HolderKind::Wallet,
                    ..
                }) => format!("Wallet {key}"),
                Some(Holder {
                    kind: HolderKind::Program,
                    ..
                }) => format!("Program {key}"),
                Some(Holder {
                    kind: HolderKind::Owned,
                    title,
                }) => format!("An account controlled by {title} ({key})"),
                Some(Holder {
                    kind: HolderKind::Account,
                    ..
                }) => format!("Program account {key}"),
                _ => format!("Address {key}"),
            }
        }
    }
}

pub fn who(grant: &Authorization, facts: &Facts, inside: bool) -> String {
    let phrase = holder_of(grant, facts);
    let named = subscriptions_authority(grant)
        || matches!(
            facts.delegate.as_ref().map(|h| &h.kind),
            Some(HolderKind::Listed)
        );
    if inside && !named {
        let mut chars = phrase.chars();
        match chars.next() {
            Some(first) => format!("{}{}", first.to_lowercase(), chars.as_str()),
            None => phrase,
        }
    } else {
        phrase
    }
}

fn where_place(grant: &Authorization, facts: &Facts) -> (String, bool) {
    if grant.resource.namespace == "solana:mint-token-accounts" {
        return ("any account that holds this token".into(), false);
    }
    let Subject::Identity(owner) = &grant.subject else {
        return (format!("account {}", short(&grant.resource.id)), false);
    };
    if facts.viewer.as_deref() != Some(owner.as_str()) {
        return (format!("an account owned by {}", short(owner)), false);
    }
    if facts.yours {
        ("your wallet".into(), true)
    } else {
        ("this wallet".into(), false)
    }
}

pub fn amount(units: u64, token: Option<&TokenMeta>) -> String {
    if units >= NEAR_MAX && units != UNLIMITED {
        let scale = token.and_then(|t| t.decimals);
        let value = (units as f64) / 10_f64.powi(i32::from(scale.unwrap_or(0)));
        const SCALES: [(f64, &str); 5] = [
            (1e18, "quintillion"),
            (1e15, "quadrillion"),
            (1e12, "trillion"),
            (1e9, "billion"),
            (1e6, "million"),
        ];
        let (size, name) = SCALES
            .iter()
            .copied()
            .find(|(s, _)| value >= *s)
            .unwrap_or((1.0, ""));
        let rounded = ((value / size) * 10.0).round() / 10.0;
        let num_str = if (rounded - rounded.trunc()).abs() < 1e-9 {
            comma_u128(rounded as u128)
        } else {
            let whole = comma_u128(rounded.trunc() as u128);
            let tenths = (((rounded - rounded.trunc()) * 10.0).round() as u32) % 10;
            format!("{whole}.{tenths}")
        };
        let words = if name.is_empty() {
            num_str
        } else {
            format!("{num_str} {name}")
        };
        let unit_label = match scale {
            None => "of this token's smallest units",
            Some(_) => listed(token).unwrap_or("of this token"),
        };
        return format!("{words} {unit_label} (no practical limit)");
    }
    let Some(decimals) = token.and_then(|t| t.decimals) else {
        return format!("{} of this token's smallest units", comma_u128(u128::from(units)));
    };
    format!(
        "{} {}",
        decimal(units, decimals),
        listed(token).unwrap_or("of this token")
    )
}

fn rules(grant: &Authorization) -> String {
    let ConstraintExpr::All(items) = &grant.constraints else {
        return String::new();
    };
    let others: Vec<&Constraint> = items
        .iter()
        .filter_map(|leaf| match leaf {
            ConstraintExpr::Constraint(c) if !matches!(c, Constraint::AmountAtMost { .. }) => {
                Some(c)
            }
            _ => None,
        })
        .collect();
    if others.is_empty() {
        return String::new();
    }
    let mut paid = BTreeSet::new();
    for rule in others {
        match rule {
            Constraint::Recipient {
                principal: Principal::Identity(id),
            } => {
                paid.insert(id.as_str());
            }
            _ => {
                paid.insert("");
            }
        }
    }
    if paid.len() == 1
        && let Some(only) = paid.iter().next()
        && !only.is_empty()
    {
        format!(", paid only to {}", short(only))
    } else {
        ", under other rules listed in Technical details".into()
    }
}

struct Standing {
    over: bool,
    held: bool,
    barred: bool,
    starting: String,
    ending: String,
}

fn standing(grant: &Authorization, now: Option<i64>) -> Standing {
    let (over, held, from, until) = match grant.lifecycle {
        Lifecycle::Revoked => (true, false, None, None),
        Lifecycle::Suspended => (false, true, None, None),
        Lifecycle::Unknown => (false, false, None, None),
        Lifecycle::Active {
            valid_from,
            valid_until,
        } => {
            let expired = valid_until.is_some_and(|u| now.is_some_and(|n| u <= n));
            (expired, false, valid_from, valid_until)
        }
    };
    let starting = match (from, now) {
        (Some(f), Some(n)) if f > n => format!(", starting {}", date_label(f)),
        _ => String::new(),
    };
    let ending = match until {
        Some(u) => format!(" until {}", date_label(u)),
        None => String::new(),
    };
    Standing {
        over,
        held,
        barred: grant.constraints == ConstraintExpr::False,
        starting,
        ending,
    }
}

fn capability_name(cap: &Capability) -> &'static str {
    match cap {
        Capability::Spend => "spend",
        Capability::Execute => "execute",
        Capability::Mint => "mint",
        Capability::Burn => "burn",
        Capability::Freeze => "freeze",
        Capability::Thaw => "thaw",
        Capability::Close => "close",
        Capability::ModifyAuthority => "modify authority",
        Capability::RevokeAuthority => "revoke authority",
    }
}

fn power(grant: &Authorization, holder: &str, state: &Standing, then: bool) -> String {
    let (can, is, has, dont, owns) = if then {
        ("could", "was", "had", "didn't", "owned")
    } else {
        ("can", "is", "has", "don't", "owns")
    };
    let account = format!("account {}", short(&grant.resource.id));
    let plan = grant.capability == Capability::ModifyAuthority
        && grant.native_context.protocol == "subscriptions"
        && grant.resource.namespace == "solana:authority-set";
    let act: Option<String> = if plan {
        Some("change who is allowed to charge through this subscription plan".into())
    } else {
        match grant.capability {
            Capability::ModifyAuthority => Some(format!("change who is allowed to act on {account}")),
            Capability::RevokeAuthority => Some(format!("remove permissions on {account}")),
            Capability::Close => Some(format!("close {account} and collect the SOL it holds")),
            _ => None,
        }
    };
    let right = match &act {
        Some(a) => format!("permission to {a}"),
        None => format!(
            "the \"{}\" permission on {account}",
            capability_name(&grant.capability)
        ),
    };
    if state.over {
        return format!("{holder} no longer {has} {right}.");
    }
    if state.held && plan {
        return format!(
            "{holder} {owns} this subscription plan, but changing who is allowed to charge through it {is} on hold."
        );
    }
    if state.held {
        return format!("{holder} {has} {right}, but it {is} on hold.");
    }
    if state.barred {
        return format!("{holder} {has} {right}, but its rules {dont} allow any use.");
    }
    if plan {
        return format!(
            "{holder} {owns} this subscription plan and {can} change who is allowed to charge through it{}.",
            state.starting
        );
    }
    match act {
        Some(a) => format!("{holder} {can} {a}{}.", state.starting),
        None => format!("{holder} {has} {right}{}.", state.starting),
    }
}

/// Deterministic plain-language sentence describing an authorization (`app/src/plain.ts::sentence`).
pub fn sentence(grant: &Authorization, facts: &Facts) -> String {
    let (can, is, has, dont) = if facts.then {
        ("could", "was", "had", "didn't")
    } else {
        ("can", "is", "has", "don't")
    };
    let holder = who(grant, facts, false);
    let state = standing(grant, facts.now);
    if grant.capability != Capability::Spend {
        return power(grant, &holder, &state, facts.then);
    }
    let symbol = listed(facts.token.as_ref());
    let (place, mine) = where_place(grant, facts);
    let limit = limit_of(grant);
    let recurring = matches!(grant.usage, UsageSemantics::Recurring { .. });
    if state.over {
        return if recurring {
            format!("This subscription {has} ended and {can} no longer charge {place}.")
        } else {
            format!("This approval {has} ended and {can} no longer take from {place}.")
        };
    }
    if state.barred {
        return format!("{holder} {is} approved on {place}, but its rules {dont} allow any use.");
    }
    if let UsageSemantics::Cumulative { remaining: Some(0) } = grant.usage {
        return format!("{holder} {is} still approved on {place} but {has} nothing left to take.");
    }
    let unlimited = limit.as_ref().is_some_and(|l| l.amount == UNLIMITED);
    let allowed = limit.as_ref().map(|l| {
        if unlimited {
            format!("any amount of {}", symbol.unwrap_or("this token"))
        } else {
            format!("up to {}", amount(l.amount, facts.token.as_ref()))
        }
    });
    let span = match grant.usage {
        UsageSemantics::Recurring { period_seconds, .. } => {
            format!(" every {}", period_name(period_seconds))
        }
        UsageSemantics::Cumulative { .. }
            if !unlimited && limit.as_ref().is_some_and(|l| l.amount < NEAR_MAX) =>
        {
            " in total".into()
        }
        _ => String::new(),
    };
    if grant.resource.namespace == "solana:stake-account" {
        let stake_id = short(&grant.resource.id);
        let action = match grant.capability {
            Capability::Spend => format!("withdraw staked SOL from stake account {stake_id}"),
            Capability::Execute => format!("delegate or manage stake on stake account {stake_id}"),
            Capability::ModifyAuthority => {
                if grant.id.ends_with(":lockup:modify") || grant.id.ends_with(":lockup:unlocked:modify") {
                    format!("modify the lockup custody on stake account {stake_id}")
                } else if grant.id.ends_with(":staker:modify") {
                    format!("rotate the staker authority on stake account {stake_id}")
                } else {
                    format!("rotate the withdrawer authority on stake account {stake_id}")
                }
            }
            _ => format!("act on stake account {stake_id}"),
        };
        return format!("{holder} {can} {action}{}{}.", state.starting, state.ending);
    }
    let wide = grant.resource.namespace == "solana:mint-token-accounts";
    let act = if wide {
        format!(
            "move {} out of any account that holds it",
            symbol.unwrap_or("this token")
        )
    } else if let Some(allowed_str) = &allowed {
        format!(
            "{} {allowed_str}{span} from {place}",
            if recurring { "charge" } else { "take" }
        )
    } else {
        format!("take tokens from {place} under rules listed in Technical details")
    };
    if state.held {
        return format!("{holder} {is} approved to {act}, but it {is} on hold.");
    }
    if wide {
        let cant = if facts.then { "couldn't" } else { "can't" };
        return format!(
            "{holder} {can} {act}{}. It {is} set on the token itself, so holders {cant} remove it.",
            state.starting
        );
    }
    let Some(limit) = limit else {
        return format!("{holder} {can} {act}{}.", state.starting);
    };
    if subscriptions_authority(grant) {
        let uses = if facts.then { "used" } else { "uses" };
        let allowed_str = allowed.as_deref().unwrap_or_default();
        return format!(
            "{holder} {can} take {allowed_str} from {place}{}; it {uses} this approval to collect payments for any subscription on this account.",
            state.starting
        );
    }
    let asks = if matches!(grant.authority_kind, AuthorityKind::Direct) {
        let now_later = if unlimited { ", now and later," } else { "" };
        let you = if mine { "you " } else { "" };
        format!("{now_later} without asking {you}again")
    } else {
        String::new()
    };
    let extra_rules = if limit.more {
        rules(grant)
    } else {
        String::new()
    };
    format!(
        "{holder} {can} {act}{}{}{extra_rules}{asks}.",
        state.starting, state.ending
    )
}

/// Concise allowance cell (`app/src/plain.ts::allowance`).
pub fn allowance(grant: &Authorization, token: Option<&TokenMeta>) -> String {
    if grant.resource.namespace == "solana:stake-account" {
        return match grant.capability {
            Capability::Spend => "Full stake balance".into(),
            Capability::Execute => "Stake delegation".into(),
            Capability::ModifyAuthority => "Authority control".into(),
            _ => "Set by rules, see details".into(),
        };
    }
    let Some(limit) = limit_of(grant) else {
        return "Set by rules, see details".into();
    };
    if let UsageSemantics::Cumulative { remaining: Some(0) } = grant.usage {
        return "Nothing left".into();
    }
    if limit.amount == UNLIMITED {
        return "No limit".into();
    }
    if limit.amount >= NEAR_MAX {
        return "No practical limit".into();
    }
    let units = match token.and_then(|t| t.decimals) {
        None => format!("{} smallest units", comma_u128(u128::from(limit.amount))),
        Some(dec) => match listed(token) {
            Some(sym) => format!("{} {sym}", decimal(limit.amount, dec)),
            None => decimal(limit.amount, dec),
        },
    };
    match grant.usage {
        UsageSemantics::Recurring { period_seconds, .. } => {
            format!("Up to {units} every {}", period_name(period_seconds))
        }
        _ => format!("Up to {units}"),
    }
}

fn inactive_status(grant: &Authorization, now: Option<i64>) -> StatusLabel {
    match grant.lifecycle {
        Lifecycle::Revoked => {
            return StatusLabel {
                label: "Ended".into(),
                reason: Some("It has ended.".into()),
            };
        }
        Lifecycle::Suspended => {
            return StatusLabel {
                label: "On hold".into(),
                reason: Some("It is on hold, so it can't be used right now.".into()),
            };
        }
        Lifecycle::Active {
            valid_from,
            valid_until,
        } => {
            if let (Some(n), Some(from)) = (now, valid_from)
                && n < from
            {
                return StatusLabel {
                    label: "Not started".into(),
                    reason: Some(format!("It starts on {}.", date_label(from))),
                };
            }
            if let (Some(n), Some(until)) = (now, valid_until)
                && n >= until
            {
                return StatusLabel {
                    label: "Ended".into(),
                    reason: Some(format!("It ended on {}.", date_label(until))),
                };
            }
        }
        Lifecycle::Unknown => {}
    }
    if grant.constraints == ConstraintExpr::False {
        return StatusLabel {
            label: "Not usable now".into(),
            reason: Some("Its rules don't allow any use.".into()),
        };
    }
    match grant.usage {
        UsageSemantics::Cumulative { remaining: Some(0) }
        | UsageSemantics::OneShot {
            consumed: Some(true),
        } => StatusLabel {
            label: "Used up".into(),
            reason: Some("Nothing is left to take.".into()),
        },
        UsageSemantics::Recurring {
            remaining: Some(0), ..
        } => StatusLabel {
            label: "Used up for now".into(),
            reason: Some("Nothing is left for this period.".into()),
        },
        _ => StatusLabel {
            label: "Not usable now".into(),
            reason: None,
        },
    }
}

fn unknown_status(grant: &Authorization, now: Option<i64>) -> StatusLabel {
    let label = "Not confirmed".to_owned();
    if matches!(grant.lifecycle, Lifecycle::Unknown) {
        return StatusLabel {
            label,
            reason: Some("Velon couldn't tell whether it has started or ended.".into()),
        };
    }
    if let (
        UsageSemantics::Recurring {
            period_seconds,
            observed_period_start,
            ..
        },
        Some(n),
    ) = (&grant.usage, now)
    {
        if n >= observed_period_start.saturating_add(*period_seconds as i64) {
            return StatusLabel {
                label,
                reason: Some(
                    "Velon's reading is from an earlier period, so it can't say how much is left now."
                        .into(),
                ),
            };
        }
        if n < *observed_period_start {
            return StatusLabel {
                label,
                reason: Some(
                    "Velon's reading is for a later period, so it can't say how much is left now."
                        .into(),
                ),
            };
        }
    }
    if matches!(
        grant.usage,
        UsageSemantics::Cumulative { remaining: None }
            | UsageSemantics::Recurring {
                remaining: None, ..
            }
            | UsageSemantics::OneShot { consumed: None }
    ) {
        return StatusLabel {
            label,
            reason: Some("Velon couldn't read how much is left.".into()),
        };
    }
    if grant.observability != Observability::Exact {
        return StatusLabel {
            label,
            reason: Some(
                "Velon can see who holds this, but not every rule the program applies.".into(),
            ),
        };
    }
    if matches!(grant.authority_kind, AuthorityKind::Derived { .. }) {
        return StatusLabel {
            label,
            reason: Some(
                "It works through another approval on this account, so Velon doesn't confirm it on its own."
                    .into(),
            ),
        };
    }
    StatusLabel {
        label,
        reason: Some("Velon can't confirm it is usable right now.".into()),
    }
}

/// Plain-language status label matching `app/src/plain.ts::status`.
pub fn status(grant: &Authorization, availability: Availability, now: Option<i64>) -> StatusLabel {
    match availability {
        Availability::Conditional => StatusLabel {
            label: "In force".into(),
            reason: None,
        },
        Availability::Inactive => inactive_status(grant, now),
        Availability::Unknown => unknown_status(grant, now),
    }
}

/// Blast radius exposure statement (`app/src/plain.ts::exposure`).
pub fn exposure(limit: Option<u64>, balance: u64, token: Option<&TokenMeta>) -> String {
    if balance == 0 {
        return "None of it is here now".into();
    }
    let Some(limit) = limit else {
        return format!("{} here now", amount(balance, token));
    };
    if limit >= NEAR_MAX {
        return format!("All {} here now, and anything sent later", amount(balance, token));
    }
    if limit >= balance {
        return format!("All {} here now", amount(balance, token));
    }
    format!(
        "{} of the {} here now",
        amount(limit, token),
        amount(balance, token)
    )
}

/// Build the full summary bundle attached to every `/v1` authorization entry.
pub fn summarize_authorization(
    grant: &Authorization,
    facts: &Facts,
    balance: Option<u64>,
) -> AuthorizationSummary {
    let availability = facts
        .now
        .and_then(|ts| grant.availability_at(ts).ok())
        .unwrap_or(Availability::Unknown);
    let plain_summary = sentence(grant, facts);
    let allowance_label = allowance(grant, facts.token.as_ref());
    let status_label = status(grant, availability, facts.now);
    let exposure_str = balance.map(|bal| {
        let lim = limit_of(grant).map(|l| l.amount);
        exposure(lim, bal, facts.token.as_ref())
    });
    AuthorizationSummary {
        plain_summary,
        allowance_label,
        status_label,
        exposure: exposure_str,
    }
}

/// Format a USD amount with commas and two decimal places (or sub-cent precision for tiny amounts).
pub fn format_usd(amount: f64) -> String {
    if !amount.is_finite() || amount <= 0.0 {
        return "$0.00".into();
    }
    if amount < 0.01 {
        return format!("${amount:.4}");
    }
    let cents = (amount * 100.0).round() as u128;
    let whole = comma_u128(cents / 100);
    let frac = cents % 100;
    format!("${whole}.{frac:02}")
}

/// Append concise USD blast-radius and pool-liquidity context to an existing `plain_summary`
/// whenever live CoinGecko market data is available.
pub fn append_market_context(
    base_summary: &str,
    symbol: Option<&str>,
    nominal_usd: Option<f64>,
    realizable_usd: Option<f64>,
    total_reserve_usd: Option<f64>,
    flags: &[String],
) -> String {
    let Some(nom) = nominal_usd else {
        return base_summary.to_owned();
    };
    let mut parts = Vec::new();
    match symbol {
        Some(sym) if !sym.trim().is_empty() => {
            parts.push(format!("~{} nominal {} at risk", format_usd(nom), sym.trim()));
        }
        _ => {
            parts.push(format!("~{} nominal USD at risk", format_usd(nom)));
        }
    }
    if let Some(real) = realizable_usd {
        if let Some(res) = total_reserve_usd {
            parts.push(format!(
                "~{} realizable drain across {} pool reserves",
                format_usd(real),
                format_usd(res)
            ));
        } else {
            parts.push(format!("~{} realizable drain", format_usd(real)));
        }
    }
    if flags.iter().any(|f| f == "illiquid_pool") {
        parts.push("illiquid pool".into());
    }
    if flags.iter().any(|f| f == "ungraduated_bonding_curve") {
        parts.push("ungraduated bonding curve".into());
    }
    if flags.iter().any(|f| f == "extreme_24h_volatility") {
        parts.push("extreme 24h volatility".into());
    }
    if flags.iter().any(|f| f == "permanent_delegate_full_balance") {
        parts.push("permanent delegate covers full balance".into());
    }
    format!("{base_summary} ({})", parts.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arm::{Delegability, Enforcement, EvidenceBundle, NativeContext, Resource, SCHEMA_VERSION};

    fn sample_spl(amount_val: u64) -> Authorization {
        Authorization {
            schema_version: SCHEMA_VERSION.into(),
            id: "spl:source:delegate:spend".into(),
            subject: Subject::Identity("GgBaCs3NCBuZN12kCJgAW63ydqohFkHEdfdEXBPzLHq".into()),
            principal: Principal::Identity("8qbHbw2BbbTHBW1sbeqakYXVKRQM8Ne7pLK7m6CVfeR".into()),
            resource: Resource {
                namespace: "solana:token-account".into(),
                id: "11111111111111111111111111111111".into(),
            },
            capability: Capability::Spend,
            constraints: ConstraintExpr::Constraint(Constraint::AmountAtMost {
                asset: Resource {
                    namespace: "solana:mint".into(),
                    id: "CktRuQ2mttgRGkXJtyksdKHjUdc2C4TgDzyB98oEzy8".into(),
                },
                amount: amount_val,
            }),
            usage: UsageSemantics::Cumulative {
                remaining: Some(amount_val),
            },
            lifecycle: Lifecycle::Active {
                valid_from: None,
                valid_until: None,
            },
            delegability: Delegability::Unknown,
            authority_kind: AuthorityKind::Direct,
            enforcement: Enforcement::Native,
            observability: Observability::Exact,
            evidence: EvidenceBundle {
                references: vec!["journal:test".into()],
                observed_at: "mainnet:1:1".into(),
            },
            native_context: NativeContext {
                protocol: "spl-token".into(),
                deployment: "live".into(),
                program_version: "sha256:test".into(),
                adapter_version: "0.1".into(),
            },
        }
    }

    #[test]
    fn sentence_allowance_status_and_exposure_match_plain_ts_parity() {
        let usdc = TokenMeta {
            symbol: Some("USDC".into()),
            name: Some("USD Coin".into()),
            verified: true,
            decimals: Some(6),
        };
        let facts = Facts {
            viewer: Some("GgBaCs3NCBuZN12kCJgAW63ydqohFkHEdfdEXBPzLHq".into()),
            yours: true,
            token: Some(usdc.clone()),
            delegate: Some(Holder {
                kind: HolderKind::Wallet,
                title: "Wallet".into(),
            }),
            now: Some(1_800_000_000),
            then: false,
        };
        let grant = sample_spl(50_000_000);
        assert_eq!(
            sentence(&grant, &facts),
            format!(
                "Wallet {} can take up to 50 USDC in total from your wallet without asking you again.",
                short("8qbHbw2BbbTHBW1sbeqakYXVKRQM8Ne7pLK7m6CVfeR")
            )
        );
        assert_eq!(allowance(&grant, Some(&usdc)), "Up to 50 USDC");
        assert_eq!(
            status(&grant, Availability::Conditional, facts.now),
            StatusLabel {
                label: "In force".into(),
                reason: None
            }
        );
        assert_eq!(
            exposure(Some(50_000_000), 100_000_000, Some(&usdc)),
            "50 USDC of the 100 USDC here now"
        );
        assert_eq!(
            exposure(Some(UNLIMITED), 100_000_000, Some(&usdc)),
            "All 100 USDC here now, and anything sent later"
        );
        assert_eq!(exposure(Some(50_000_000), 0, Some(&usdc)), "None of it is here now");

        let unlimited = sample_spl(UNLIMITED);
        assert_eq!(allowance(&unlimited, Some(&usdc)), "No limit");
        let near_max = sample_spl(UNLIMITED - 60);
        assert_eq!(allowance(&near_max, Some(&usdc)), "No practical limit");
        assert!(sentence(&near_max, &Facts::default())
            .contains("up to 18.4 quintillion of this token's smallest units (no practical limit)"));

        let unverified = TokenMeta {
            symbol: Some("FAKE".into()),
            name: None,
            verified: false,
            decimals: Some(6),
        };
        assert!(!sentence(
            &sample_spl(25),
            &Facts {
                token: Some(unverified),
                ..facts.clone()
            }
        )
        .contains("FAKE"));

        assert_eq!(decimal(1_234_567, 6), "1.234567");
        assert_eq!(decimal(1, 9), "0.000000001");
        assert_eq!(decimal(25, 0), "25");
        assert_eq!(when(0).as_deref(), Some("Jan 1, 1970, 12:00 AM UTC"));
    }
}
