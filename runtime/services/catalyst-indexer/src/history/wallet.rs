//! Wallet transaction facts from retained finalized RPC evidence, not native permission interpretation.
use super::Page;
use crate::{Error, Journal};
use serde::Serialize;
use serde_json::{Value, json};
use solana_pubkey::Pubkey;
use solana_transaction_status_client_types::{UiInnerInstructions, UiInstruction, UiRawMessage};
use std::collections::{BTreeMap, BTreeSet};

impl Journal {
    /// Reuse the retained address index, pagination, source gaps and raw evidence.
    /// Failed and uninterpreted transactions remain visible independently of Subscriptions events.
    pub async fn wallet_activity(
        &self,
        cluster: &str,
        wallet: Pubkey,
        query: Page,
    ) -> Result<Value, Error> {
        let mut page = self.activity(cluster, wallet, query).await?;
        let mut transactions = Vec::new();
        for retained in page["transactions"]
            .as_array()
            .ok_or(Error::ReplayMismatch)?
        {
            let signature = retained["signature"]
                .as_str()
                .ok_or(Error::ReplayMismatch)?;
            let raw = self.activity_transaction(cluster, signature).await?;
            // activity_transaction checks the original retained bytes. Do not reserialize parsed
            // uiAmount floats to check their checksum: token facts use the exact amount strings.
            if raw
                .pointer("/transaction/signatures/0")
                .and_then(Value::as_str)
                != Some(signature)
            {
                return Err(Error::ReplayMismatch);
            }
            let mut transaction = facts(&raw, &wallet.to_string());
            for key in [
                "signature",
                "source",
                "evidence",
                "sha256",
                "block_position",
            ] {
                transaction[key] = retained[key].clone();
            }
            transactions.push(transaction);
        }
        let object = page.as_object_mut().ok_or(Error::ReplayMismatch)?;
        object.remove("delegation");
        object.insert("wallet".into(), json!(wallet.to_string()));
        object.insert("transactions".into(), json!(transactions));
        page["coverage"]["protocols"] = json!(["solana_transaction_balance_facts"]);
        page["coverage"]["wallet_association"] = json!(
            "retained account keys and available token-owner evidence; not a complete wallet ledger"
        );
        page["native_enforcement"] = json!("not_interpreted_in_wallet_activity");
        Ok(page)
    }
}

fn ordered_keys(raw: &Value, message: &UiRawMessage) -> Option<Vec<String>> {
    match raw.get("version") {
        None | Some(Value::Null) => {}
        Some(value) if value == "legacy" || value == &json!(0) => {}
        _ => return None,
    }
    let loaded = |kind: &str| -> Option<Vec<String>> {
        match raw["meta"]["loadedAddresses"].get(kind) {
            None | Some(Value::Null) => Some(vec![]),
            Some(value) => value
                .as_array()?
                .iter()
                .map(|value| Some(value.as_str()?.to_owned()))
                .collect(),
        }
    };
    let writable = loaded("writable")?;
    let readonly = loaded("readonly")?;
    let lookups = message.address_table_lookups.as_deref().unwrap_or_default();
    if (!lookups.is_empty() && raw.get("version") != Some(&json!(0)))
        || lookups
            .iter()
            .any(|lookup| lookup.account_key.parse::<Pubkey>().is_err())
        || lookups
            .iter()
            .map(|lookup| lookup.writable_indexes.len())
            .sum::<usize>()
            != writable.len()
        || lookups
            .iter()
            .map(|lookup| lookup.readonly_indexes.len())
            .sum::<usize>()
            != readonly.len()
    {
        return None;
    }
    let keys = message
        .account_keys
        .iter()
        .chain(&writable)
        .chain(&readonly)
        .cloned()
        .collect::<Vec<_>>();
    if keys.is_empty()
        || keys.len() > 256
        || keys.iter().any(|key| key.parse::<Pubkey>().is_err())
        || keys.iter().collect::<BTreeSet<_>>().len() != keys.len()
    {
        return None;
    }
    Some(keys)
}

fn signers(raw: &Value, message: &UiRawMessage) -> Option<Vec<String>> {
    let required = usize::from(message.header.num_required_signatures);
    let count = message.account_keys.len();
    if required == 0
        || required > count
        || required != raw["transaction"]["signatures"].as_array()?.len()
        || usize::from(message.header.num_readonly_signed_accounts) >= required
        || usize::from(message.header.num_readonly_unsigned_accounts) > count - required
    {
        return None;
    }
    Some(message.account_keys[..required].to_vec())
}

fn programs(
    raw: &Value,
    message: &UiRawMessage,
    keys: &[String],
    issues: &mut Vec<&'static str>,
) -> Vec<String> {
    let mut programs = BTreeSet::new();
    {
        let mut add =
            |instruction: &solana_transaction_status_client_types::UiCompiledInstruction| {
                if let Some(program) = keys.get(usize::from(instruction.program_id_index))
                    && instruction
                        .accounts
                        .iter()
                        .all(|index| usize::from(*index) < keys.len())
                    && bs58::decode(&instruction.data).into_vec().is_ok()
                {
                    programs.insert(program.clone());
                } else {
                    issues.push("invalid_instruction_indices_or_bytes");
                }
            };
        for instruction in &message.instructions {
            add(instruction);
        }
    }
    let groups = serde_json::from_value::<Vec<UiInnerInstructions>>(
        raw["meta"]["innerInstructions"].clone(),
    );
    match groups {
        Ok(groups) => {
            let mut positions = BTreeSet::new();
            for group in groups {
                if usize::from(group.index) >= message.instructions.len()
                    || !positions.insert(group.index)
                {
                    issues.push("invalid_inner_instruction_group");
                    continue;
                }
                for instruction in group.instructions {
                    if let UiInstruction::Compiled(instruction) = instruction
                        && let Some(program) = keys.get(usize::from(instruction.program_id_index))
                        && instruction
                            .accounts
                            .iter()
                            .all(|index| usize::from(*index) < keys.len())
                        && bs58::decode(&instruction.data).into_vec().is_ok()
                    {
                        programs.insert(program.clone());
                    } else {
                        issues.push("invalid_inner_instruction");
                    }
                }
            }
        }
        Err(_) => issues.push("inner_instruction_coverage_unavailable"),
    }
    programs.into_iter().collect()
}

fn invocations(raw: &Value, keys: &[String], issues: &mut Vec<&'static str>) -> Vec<String> {
    let Some(logs) = raw["meta"]["logMessages"].as_array() else {
        issues.push("invocation_logs_unavailable");
        return vec![];
    };
    let mut invoked = BTreeSet::new();
    for line in logs {
        let Some(line) = line.as_str() else {
            issues.push("invalid_invocation_log");
            continue;
        };
        if line == "Log truncated" {
            issues.push("invocation_logs_truncated");
        }
        let words = line.split_whitespace().collect::<Vec<_>>();
        if let ["Program", program, "invoke", depth] = words.as_slice()
            && depth
                .strip_prefix('[')
                .and_then(|depth| depth.strip_suffix(']'))
                .and_then(|depth| depth.parse::<u32>().ok())
                .is_some_and(|depth| depth > 0)
        {
            if program.parse::<Pubkey>().is_ok() && keys.iter().any(|key| key == program) {
                invoked.insert((*program).to_owned());
            } else {
                issues.push("invalid_invocation_program");
            }
        }
    }
    invoked.into_iter().collect()
}

#[derive(Clone, Serialize)]
struct TokenBalance {
    mint: String,
    owner: Option<String>,
    program_id: Option<String>,
    amount_units: String,
    decimals: u8,
}

fn token_balances(
    raw: &Value,
    field: &str,
    keys: &[String],
) -> Option<BTreeMap<usize, Vec<TokenBalance>>> {
    let mut balances = BTreeMap::<usize, Vec<TokenBalance>>::new();
    for entry in raw["meta"][field].as_array()? {
        let index = usize::try_from(entry["accountIndex"].as_u64()?).ok()?;
        keys.get(index)?;
        let mint = entry["mint"].as_str()?.parse::<Pubkey>().ok()?.to_string();
        let optional_key = |field: &str| -> Option<Option<String>> {
            match entry.get(field) {
                None | Some(Value::Null) => Some(None),
                Some(value) => Some(Some(value.as_str()?.parse::<Pubkey>().ok()?.to_string())),
            }
        };
        let amount = entry["uiTokenAmount"]["amount"].as_str()?;
        // Native token amounts are u64 strings; uiAmount floats are deliberately ignored.
        if amount.is_empty() || !amount.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let units = amount.parse::<u64>().ok()?;
        let decimals = u8::try_from(entry["uiTokenAmount"]["decimals"].as_u64()?).ok()?;
        balances.entry(index).or_default().push(TokenBalance {
            mint,
            owner: optional_key("owner")?,
            program_id: optional_key("programId")?,
            amount_units: units.to_string(),
            decimals,
        });
    }
    Some(balances)
}

fn token_changes(
    raw: &Value,
    wallet: &str,
    keys: &[String],
    issues: &mut Vec<&'static str>,
) -> (Vec<Value>, BTreeMap<String, i128>) {
    let (Some(pre), Some(post)) = (
        token_balances(raw, "preTokenBalances", keys),
        token_balances(raw, "postTokenBalances", keys),
    ) else {
        issues.push("token_balance_evidence_unavailable_or_invalid");
        return (vec![], BTreeMap::new());
    };
    let indices = pre
        .keys()
        .chain(post.keys())
        .copied()
        .collect::<BTreeSet<_>>();
    let mut changes = Vec::new();
    let mut totals = BTreeMap::<String, i128>::new();
    let mut scales = BTreeMap::new();
    let mut incompatible = BTreeSet::new();
    for index in indices {
        let before = pre.get(&index).cloned().unwrap_or_default();
        let after = post.get(&index).cloned().unwrap_or_default();
        let mut reason = "missing_or_duplicate_balance_snapshot";
        let mut association = "unresolved";
        let mut delta = None;
        if let ([a], [b]) = (before.as_slice(), after.as_slice()) {
            reason = if a.mint != b.mint {
                "mint_changed"
            } else if a.decimals != b.decimals {
                "decimals_changed"
            } else if a.owner.is_none() || b.owner.is_none() {
                "owner_missing"
            } else if a.owner != b.owner {
                "owner_changed"
            } else if a.program_id.is_some()
                && b.program_id.is_some()
                && a.program_id != b.program_id
            {
                "token_program_changed"
            } else {
                "resolved_rpc_balance_facts"
            };
            if reason == "resolved_rpc_balance_facts" {
                association = if a.owner.as_deref() == Some(wallet) {
                    "wallet"
                } else {
                    "other_owner"
                };
                if association == "wallet" {
                    let value = i128::from(b.amount_units.parse::<u64>().unwrap())
                        - i128::from(a.amount_units.parse::<u64>().unwrap());
                    delta = Some(value.to_string());
                    *totals.entry(a.mint.clone()).or_default() += value;
                    if scales
                        .insert(a.mint.clone(), a.decimals)
                        .is_some_and(|scale| scale != a.decimals)
                    {
                        incompatible.insert(a.mint.clone());
                    }
                }
            }
        }
        if association == "unresolved" {
            issues.push("token_account_attribution_unresolved");
        }
        changes.push(json!({"account_index":index,"account":keys[index],"pre":before,"post":after,
            "wallet_association":association,"delta_units":delta,"status":reason,"native_enforcement":"not_assessed"}));
    }
    for mint in incompatible {
        totals.remove(&mint);
        issues.push("conflicting_decimals_for_mint");
    }
    (changes, totals)
}

fn facts(raw: &Value, wallet: &str) -> Value {
    let mut issues = Vec::new();
    let message =
        serde_json::from_value::<UiRawMessage>(raw["transaction"]["message"].clone()).ok();
    let keys = message
        .as_ref()
        .and_then(|message| ordered_keys(raw, message));
    let signers = message
        .as_ref()
        .filter(|_| keys.is_some())
        .and_then(|message| signers(raw, message));
    if keys.is_none() {
        issues.push("account_keys_unresolved");
    }
    if signers.is_none() {
        issues.push("signer_evidence_unresolved");
    }
    let referenced = match (&message, &keys) {
        (Some(message), Some(keys)) => programs(raw, message, keys, &mut issues),
        _ => vec![],
    };
    let invoked = keys
        .as_ref()
        .map(|keys| invocations(raw, keys, &mut issues))
        .unwrap_or_default();
    let fee = raw["meta"]["fee"].as_u64().map(|fee| fee.to_string());
    if fee.is_none() {
        issues.push("fee_unavailable_or_invalid");
    }
    let balance = keys.as_ref().and_then(|keys| {
        let index = keys.iter().position(|key| key == wallet)?;
        let pre = raw["meta"]["preBalances"].as_array()?;
        let post = raw["meta"]["postBalances"].as_array()?;
        if pre.len() != keys.len() || post.len() != keys.len() {
            return None;
        }
        let before = pre[index].as_u64()?;
        let after = post[index].as_u64()?;
        Some(
            json!({"pre_lamports":before.to_string(),"post_lamports":after.to_string(),
            "delta_lamports":(i128::from(after)-i128::from(before)).to_string(),
            "scope":"net account balance change, including fees/rent; not an inferred transfer"}),
        )
    });
    if balance.is_none() {
        issues.push("wallet_sol_balance_unresolved");
    }
    let (tokens, totals) = keys
        .as_ref()
        .map(|keys| token_changes(raw, wallet, keys, &mut issues))
        .unwrap_or_default();
    let failed = raw["meta"].get("err").is_some_and(|error| !error.is_null());
    let outgoing = totals
        .iter()
        .filter(|(_, delta)| **delta < 0)
        .map(|(mint, _)| mint)
        .collect::<BTreeSet<_>>();
    let incoming = totals
        .iter()
        .filter(|(_, delta)| **delta > 0)
        .map(|(mint, _)| mint)
        .collect::<BTreeSet<_>>();
    let kind = if failed {
        "failed"
    } else if !outgoing.is_empty() && !incoming.is_empty() {
        "swap_like_exchange"
    } else if tokens.iter().any(|token| {
        token["wallet_association"] == "wallet"
            && token["delta_units"]
                .as_str()
                .is_some_and(|delta| delta != "0")
    }) {
        "token_balance_change"
    } else if balance
        .as_ref()
        .is_some_and(|balance| balance["delta_lamports"] != "0")
    {
        "sol_balance_change"
    } else {
        "uninterpreted"
    };
    issues.sort_unstable();
    issues.dedup();
    json!({"slot":raw["slot"].as_u64().map(|slot|slot.to_string()),
        "time":raw["blockTime"].as_i64().map(|time|time.to_string()),"finality":"finalized_rpc",
        "fee_units":fee,"fee_payer":signers.as_ref().and_then(|signers|signers.first()),"signers":signers,
        "instruction_programs":referenced,"invoked_programs":invoked,
        "program_scope":"references from message/CPI instructions; observed invocations from native log lines, not protocol interpretation",
        "program_coverage":if keys.is_none() || issues.iter().any(|issue|issue.contains("instruction")||issue.contains("invocation")) {"partial"} else {"available"},
        "sol_balance_change":balance,"token_balance_changes":tokens,
        "classification":{"kind":kind,"scope":"balance facts only; swap-like is an inference, never a verified protocol action or merchant identity"},
        "execution_error":raw["meta"]["err"],"interpretation":if issues.is_empty(){"balance_facts_available"}else{"partial"},"issues":issues})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(byte: u8) -> String {
        Pubkey::new_from_array([byte; 32]).to_string()
    }

    fn raw(signature: &str, slot: u64) -> Value {
        json!({"slot":slot,"blockTime":1800000000,"version":"legacy",
            "transaction":{"signatures":[signature],"message":{
                "accountKeys":[key(1),key(2),key(3),key(4),key(9)],
                "header":{"numRequiredSignatures":1,"numReadonlySignedAccounts":0,"numReadonlyUnsignedAccounts":1},
                "recentBlockhash":key(8),"instructions":[{"programIdIndex":4,"accounts":[1,2,3],"data":"1"}]}},
            "meta":{"err":null,"fee":5000,"preBalances":[10000,100,100,100,1],
                "postBalances":[5000,100,100,100,1],"innerInstructions":[],
                "logMessages":[format!("Program {} invoke [1]",key(9)),format!("Program {} success",key(9))],
                "preTokenBalances":[],"postTokenBalances":[]}})
    }

    fn token(index: usize, mint: u8, amount: u64, decimals: u8, owner: u8) -> Value {
        json!({"accountIndex":index,"mint":key(mint),"owner":key(owner),
            "programId":"TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb",
            "uiTokenAmount":{"amount":amount.to_string(),"decimals":decimals,"uiAmount":999999999999999.9}})
    }

    #[test]
    fn exact_u64_sol_fee_signers_and_alt_account_order() {
        let mut transaction = raw("alt", u64::MAX);
        transaction["version"] = json!(0);
        transaction["transaction"]["message"]["accountKeys"] = json!([key(1)]);
        transaction["transaction"]["message"]["header"]["numReadonlyUnsignedAccounts"] = json!(0);
        transaction["transaction"]["message"]["addressTableLookups"] = json!([
            {"accountKey":key(7),"writableIndexes":[0],"readonlyIndexes":[1]}]);
        transaction["transaction"]["message"]["instructions"] = json!([
            {"programIdIndex":2,"accounts":[0,1],"data":"1"}]);
        transaction["meta"]["loadedAddresses"] = json!({"writable":[key(2)],"readonly":[key(9)]});
        transaction["meta"]["fee"] = json!(u64::MAX);
        transaction["meta"]["preBalances"] = json!([u64::MAX, 100, 1]);
        transaction["meta"]["postBalances"] = json!([0, 100, 1]);
        transaction["meta"]["preTokenBalances"] = json!([token(1, 6, u64::MAX, 9, 1)]);
        transaction["meta"]["postTokenBalances"] = json!([token(1, 6, u64::MAX - 7, 9, 1)]);
        let value = facts(&transaction, &key(1));
        assert_eq!(value["slot"], u64::MAX.to_string());
        assert_eq!(value["fee_units"], u64::MAX.to_string());
        assert_eq!(
            value["sol_balance_change"]["delta_lamports"],
            format!("-{}", u64::MAX)
        );
        assert_eq!(value["signers"], json!([key(1)]));
        assert_eq!(value["invoked_programs"], json!([key(9)]));
        let balance = &value["token_balance_changes"][0];
        assert_eq!(balance["account"], key(2));
        assert_eq!(balance["pre"][0]["amount_units"], u64::MAX.to_string());
        assert_eq!(balance["post"][0]["decimals"], 9);
        assert_eq!(balance["delta_units"], "-7");
        assert_eq!(balance["native_enforcement"], "not_assessed");
        assert_eq!(value["classification"]["kind"], "token_balance_change");
    }

    #[test]
    fn swap_like_is_only_an_inference_from_distinct_mint_net_movements() {
        let mut transaction = raw("exchange", 1);
        transaction["meta"]["preTokenBalances"] = json!([
            token(1, 6, 200, 6, 1),
            token(2, 6, 100, 6, 1),
            token(3, 7, 0, 9, 1)
        ]);
        transaction["meta"]["postTokenBalances"] = json!([
            token(1, 6, 100, 6, 1),
            token(2, 6, 200, 6, 1),
            token(3, 7, 20, 9, 1)
        ]);
        assert_eq!(
            facts(&transaction, &key(1))["classification"]["kind"],
            "token_balance_change"
        );
        transaction["meta"]["postTokenBalances"][0] = token(1, 6, 50, 6, 1);
        let value = facts(&transaction, &key(1));
        assert_eq!(value["classification"]["kind"], "swap_like_exchange");
        assert!(
            value["classification"]["scope"]
                .as_str()
                .unwrap()
                .contains("inference")
        );
        assert_eq!(value["token_balance_changes"][0]["delta_units"], "-150");
        assert_eq!(value["token_balance_changes"][2]["post"][0]["decimals"], 9);
        transaction["meta"]["err"] = json!({"InstructionError":[0,"Custom"]});
        assert_eq!(
            facts(&transaction, &key(1))["classification"]["kind"],
            "failed"
        );
    }

    #[test]
    fn invocation_logs_do_not_promote_unexecuted_instructions_or_spoofed_program_logs() {
        let mut transaction = raw("failed", 1);
        transaction["transaction"]["message"]["instructions"]
            .as_array_mut()
            .unwrap()
            .push(json!({"programIdIndex":3,"accounts":[],"data":"1"}));
        transaction["meta"]["err"] = json!({"InstructionError":[0,1]});
        transaction["meta"]["logMessages"]
            .as_array_mut()
            .unwrap()
            .push(json!(format!("Program log: Program {} invoke [1]", key(4))));
        let value = facts(&transaction, &key(1));
        assert_eq!(
            value["instruction_programs"],
            json!([key(4), key(9)].into_iter().collect::<BTreeSet<_>>())
        );
        assert_eq!(value["invoked_programs"], json!([key(9)]));
        transaction["meta"]["logMessages"] = Value::Null;
        assert!(
            facts(&transaction, &key(1))["invoked_programs"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(facts(&transaction, &key(1))["program_coverage"], "partial");
    }

    #[test]
    fn uncertain_token_snapshots_never_invent_wallet_deltas() {
        for case in [
            "missing_owner",
            "changed_owner",
            "changed_mint",
            "changed_decimals",
            "changed_program",
            "missing_post",
            "duplicate",
        ] {
            let mut transaction = raw("uncertain", 1);
            transaction["meta"]["preTokenBalances"] = json!([token(1, 6, 100, 6, 1)]);
            transaction["meta"]["postTokenBalances"] = json!([token(1, 6, 90, 6, 1)]);
            match case {
                "missing_owner" => {
                    transaction["meta"]["preTokenBalances"][0]
                        .as_object_mut()
                        .unwrap()
                        .remove("owner");
                }
                "changed_owner" => {
                    transaction["meta"]["postTokenBalances"][0]["owner"] = json!(key(8))
                }
                "changed_mint" => {
                    transaction["meta"]["postTokenBalances"][0]["mint"] = json!(key(7))
                }
                "changed_decimals" => {
                    transaction["meta"]["postTokenBalances"][0]["uiTokenAmount"]["decimals"] =
                        json!(9)
                }
                "changed_program" => {
                    transaction["meta"]["postTokenBalances"][0]["programId"] = json!(key(9))
                }
                "missing_post" => transaction["meta"]["postTokenBalances"] = json!([]),
                "duplicate" => transaction["meta"]["preTokenBalances"]
                    .as_array_mut()
                    .unwrap()
                    .push(token(1, 6, 100, 6, 1)),
                _ => unreachable!(),
            }
            let value = facts(&transaction, &key(1));
            assert!(
                value["token_balance_changes"][0]["delta_units"].is_null(),
                "{case}"
            );
            assert_eq!(
                value["token_balance_changes"][0]["wallet_association"], "unresolved",
                "{case}"
            );
            assert_eq!(value["interpretation"], "partial", "{case}");
        }
    }

    #[test]
    fn captured_devnet_payment_has_exact_distinct_subscriber_and_receiver_balance_facts() {
        let transaction: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/devnet-wallet-payment.json"
        ))
        .unwrap();
        assert_eq!(transaction["slot"], 525008564u64);
        for (wallet, delta) in [
            ("6pZqfK9uvcBxpTUc4sZLDN9BHJ1LKLbm5PodsrDEgfmQ", "-40"),
            ("fVFXZ946BDsg1C8yNE3aakkG93uhLE5uBNWpXqBcS8F", "40"),
        ] {
            let value = facts(&transaction, wallet);
            let changes = value["token_balance_changes"].as_array().unwrap();
            let change = changes
                .iter()
                .find(|change| change["wallet_association"] == "wallet")
                .unwrap();
            assert_eq!(change["delta_units"], delta);
            assert_eq!(
                change["post"][0]["mint"],
                "7s84u7neVuUfqk5RJknmEQkM2SChNSFk19yMMxznyfss"
            );
            assert_eq!(change["post"][0]["decimals"], 0);
            assert_eq!(value["classification"]["kind"], "token_balance_change");
            assert!(
                value["invoked_programs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|program| program == crate::constants::SUBSCRIPTIONS_PROGRAM_ID)
            );
            assert!(value["execution_error"].is_null());
        }
    }

    #[tokio::test]
    async fn wallet_pagination_preserves_failed_unsupported_and_provider_gaps() {
        let journal = Journal::open("sqlite::memory:").await.unwrap();
        let wallet = Pubkey::new_from_array([1; 32]);
        for (signature, slot) in [("first", u64::MAX), ("second", 2), ("third", 1)] {
            let mut transaction = raw(signature, slot);
            if signature == "first" {
                transaction["meta"]["err"] = json!({"InstructionError":[0,1]});
            }
            if signature == "second" {
                transaction["transaction"]["message"]
                    .as_object_mut()
                    .unwrap()
                    .remove("header");
            }
            journal
                .retain_activity("cluster", signature, slot, "test", transaction.clone())
                .await
                .unwrap();
            journal
                .retain_activity("cluster", signature, slot, "test", transaction)
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO activity_gaps VALUES ('cluster',?,'missing','test','provider unavailable',1)")
            .bind(wallet.to_string()).execute(&journal.database).await.unwrap();
        let page = journal
            .wallet_activity(
                "cluster",
                wallet,
                Page {
                    limit: Some(2),
                    before: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(page["transactions"].as_array().unwrap().len(), 2);
        assert_eq!(page["transactions"][0]["classification"]["kind"], "failed");
        assert_eq!(
            page["transactions"][1]["classification"]["kind"],
            "uninterpreted"
        );
        assert_eq!(page["transactions"][1]["interpretation"], "partial");
        assert_eq!(page["coverage"]["gap_count"], 1);
        assert_eq!(page["complete"], false);
        let next = journal
            .wallet_activity(
                "cluster",
                wallet,
                Page {
                    limit: Some(2),
                    before: page["next"].as_str().map(str::to_owned),
                },
            )
            .await
            .unwrap();
        assert_eq!(next["transactions"].as_array().unwrap().len(), 1);
        assert_eq!(next["transactions"][0]["signature"], "third");
        assert!(next["next"].is_null());
    }

    #[tokio::test]
    async fn owner_only_association_reindexes_replayed_rows_without_inventing_sol_or_signatures() {
        let journal = Journal::open("sqlite::memory:").await.unwrap();
        let wallet = Pubkey::new_from_array([6; 32]);
        let mut transaction = raw("owner-only", 1);
        transaction["meta"]["preTokenBalances"] = json!([token(1, 7, 1, 6, 6)]);
        transaction["meta"]["postTokenBalances"] = json!([token(1, 7, 10, 6, 6)]);
        journal
            .retain_activity("cluster", "owner-only", 1, "test", transaction.clone())
            .await
            .unwrap();
        sqlx::query("DELETE FROM activity_addresses WHERE cluster='cluster' AND address=?")
            .bind(wallet.to_string())
            .execute(&journal.database)
            .await
            .unwrap();
        assert!(
            journal
                .wallet_activity("cluster", wallet, Page::default())
                .await
                .unwrap()["transactions"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        journal
            .retain_activity("cluster", "owner-only", 1, "test", transaction)
            .await
            .unwrap();
        let page = journal
            .wallet_activity("cluster", wallet, Page::default())
            .await
            .unwrap();
        assert_eq!(page["transactions"].as_array().unwrap().len(), 1);
        let entry = &page["transactions"][0];
        assert!(entry["sol_balance_change"].is_null());
        assert_eq!(entry["signers"], json!([key(1)]));
        assert_eq!(entry["token_balance_changes"][0]["delta_units"], "9");
    }

    #[tokio::test]
    async fn subscriptions_events_and_corruption_checks_remain_available() {
        let journal = Journal::open("sqlite::memory:").await.unwrap();
        let transaction = super::super::tests::raw("subscription", 9);
        journal
            .retain_activity("cluster", "subscription", 9, "test", transaction)
            .await
            .unwrap();
        let page = journal
            .wallet_activity("cluster", Pubkey::new_from_array([1; 32]), Page::default())
            .await
            .unwrap();
        assert!(!page["events"].as_array().unwrap().is_empty());
        assert_eq!(page["events"][0]["attribution"]["status"], "unresolved");
        assert_eq!(page["transactions"].as_array().unwrap().len(), 1);
        sqlx::query("UPDATE activity_transactions SET raw_json='{}'")
            .execute(&journal.database)
            .await
            .unwrap();
        assert!(matches!(
            journal
                .wallet_activity("cluster", Pubkey::new_from_array([1; 32]), Page::default())
                .await,
            Err(Error::ReplayMismatch)
        ));
    }
}
