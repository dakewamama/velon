//! x402 Protocol v2 Solana USDC pay-per-call rail (`PAYMENT-REQUIRED`, `PAYMENT-SIGNATURE`, `PAYMENT-RESPONSE`).
//!
//! Enables autonomous AI agents to pay per `/v1/*` request in Solana SPL USDC using the `exact`
//! scheme with zero pre-provisioned API keys, while coexisting cleanly alongside `Bearer vl_live_...`
//! tenant authentication. Supports both external x402 facilitators (`X402_FACILITATOR_URL`) and
//! direct Solana RPC verification + settlement with SQLite replay protection (`x402_receipts`).

use crate::Journal;
use axum::{
    Json,
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use solana_commitment_config::CommitmentConfig;
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_rpc_client_api::config::RpcSimulateTransactionConfig;
use solana_transaction::versioned::VersionedTransaction;
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

pub const DEFAULT_MAINNET_USDC_MINT: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
pub const DEFAULT_MAINNET_CAIP2: &str = "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp";
pub const DEFAULT_PRICE_ATOMIC: u64 = 1_000; // $0.001 USDC (6 decimals)
const ATA_PROGRAM_ID: Pubkey =
    solana_pubkey::pubkey!("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");

#[derive(Clone, Debug)]
pub struct X402Config {
    pub receiver_wallet: Pubkey,
    pub receiver_ata: Pubkey,
    pub usdc_mint: Pubkey,
    pub network_caip2: String,
    pub default_price_atomic: u64,
    pub simulate_price_atomic: Option<u64>,
    pub inspect_price_atomic: Option<u64>,
    pub facilitator_url: Option<String>,
    pub max_timeout_seconds: u64,
}

impl X402Config {
    pub fn from_env() -> Option<Self> {
        let receiver_raw = std::env::var("X402_RECEIVER_PUBKEY").ok()?;
        let receiver_wallet: Pubkey = receiver_raw.trim().parse().ok()?;
        let usdc_mint: Pubkey = std::env::var("X402_USDC_MINT")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or_else(|| DEFAULT_MAINNET_USDC_MINT.parse().expect("valid USDC mint"));
        let receiver_ata = std::env::var("X402_RECEIVER_ATA")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or_else(|| derive_ata(&receiver_wallet, &usdc_mint, &spl_token_interface::id()));
        let network_caip2 = std::env::var("X402_NETWORK")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_MAINNET_CAIP2.to_owned());
        let default_price_atomic = std::env::var("X402_PRICE_ATOMIC")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_PRICE_ATOMIC);
        let simulate_price_atomic = std::env::var("X402_SIMULATE_PRICE_ATOMIC")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v > 0);
        let inspect_price_atomic = std::env::var("X402_INSPECT_PRICE_ATOMIC")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v > 0);
        let facilitator_url = std::env::var("X402_FACILITATOR_URL")
            .ok()
            .map(|v| v.trim().trim_end_matches('/').to_owned())
            .filter(|v| !v.is_empty());
        Some(Self {
            receiver_wallet,
            receiver_ata,
            usdc_mint,
            network_caip2,
            default_price_atomic,
            simulate_price_atomic,
            inspect_price_atomic,
            facilitator_url,
            max_timeout_seconds: 60,
        })
    }

    pub fn price_for_route(&self, path: &str) -> u64 {
        if path.starts_with("/v1/transactions/simulate") {
            self.simulate_price_atomic.unwrap_or(self.default_price_atomic)
        } else if path.contains("/inspect") {
            self.inspect_price_atomic.unwrap_or(self.default_price_atomic)
        } else {
            self.default_price_atomic
        }
    }
}

pub fn derive_ata(owner: &Pubkey, mint: &Pubkey, token_program: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(
        &[owner.as_ref(), token_program.as_ref(), mint.as_ref()],
        &ATA_PROGRAM_ID,
    )
    .0
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct X402Resource {
    pub url: String,
    pub description: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct X402PaymentRequirements {
    pub scheme: String,
    pub network: String,
    pub amount: String,
    pub asset: String,
    pub pay_to: String,
    pub max_timeout_seconds: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct X402PaymentRequired {
    pub x402_version: u8,
    pub error: String,
    pub resource: X402Resource,
    pub accepts: Vec<X402PaymentRequirements>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct X402PayloadInner {
    #[serde(default)]
    pub scheme: Option<String>,
    #[serde(default)]
    pub network: Option<String>,
    pub transaction: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct X402PaymentPayload {
    pub x402_version: u8,
    pub payload: X402PayloadInner,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct X402PaymentResponse {
    pub success: bool,
    pub transaction_hash: String,
    pub network: String,
    pub payer: String,
}

#[derive(Clone)]
pub struct X402Rail {
    pub config: X402Config,
    pub journal: Journal,
    pub rpc: Arc<RpcClient>,
    http: reqwest::Client,
}

impl X402Rail {
    pub fn new(config: X402Config, journal: Journal, rpc: Arc<RpcClient>) -> Self {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            config,
            journal,
            rpc,
            http,
        }
    }

    pub fn challenge(&self, route: &str, error_msg: &str) -> Response {
        let amount = self.config.price_for_route(route);
        let challenge = X402PaymentRequired {
            x402_version: 2,
            error: error_msg.to_owned(),
            resource: X402Resource {
                url: route.to_owned(),
                description: format!("Velon Authorization Intelligence API ({route})"),
            },
            accepts: vec![X402PaymentRequirements {
                scheme: "exact".into(),
                network: self.config.network_caip2.clone(),
                amount: amount.to_string(),
                asset: self.config.usdc_mint.to_string(),
                pay_to: self.config.receiver_wallet.to_string(),
                max_timeout_seconds: self.config.max_timeout_seconds,
            }],
        };
        let encoded = STANDARD.encode(serde_json::to_vec(&challenge).unwrap_or_default());
        let mut resp = (StatusCode::PAYMENT_REQUIRED, Json(challenge)).into_response();
        if let Ok(val) = HeaderValue::from_str(&encoded) {
            resp.headers_mut()
                .insert(HeaderName::from_static("payment-required"), val);
        }
        resp
    }

    /// Extract and verify `PAYMENT-SIGNATURE` (or legacy `X-PAYMENT`) header, settle payment,
    /// record replay-proof receipt in SQLite, and return `X402PaymentResponse`.
    pub async fn verify_and_settle(
        &self,
        headers: &HeaderMap,
        route: &str,
    ) -> Result<X402PaymentResponse, Response> {
        let raw_hdr = headers
            .get("payment-signature")
            .or_else(|| headers.get("x-payment"))
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| self.challenge(route, "PAYMENT-SIGNATURE header is required"))?;

        let decoded_json = STANDARD
            .decode(raw_hdr)
            .map_err(|_| self.challenge(route, "Invalid base64 PAYMENT-SIGNATURE header"))?;
        let payment: X402PaymentPayload = serde_json::from_slice(&decoded_json)
            .map_err(|_| self.challenge(route, "Invalid x402 PaymentPayload JSON"))?;
        if payment.x402_version != 2 && payment.x402_version != 1 {
            return Err(self.challenge(route, "Unsupported x402Version"));
        }
        if let Some(scheme) = &payment.payload.scheme
            && scheme != "exact"
        {
            return Err(self.challenge(route, "Unsupported x402 payment scheme; expected exact"));
        }
        if let Some(net) = &payment.payload.network
            && net != &self.config.network_caip2
        {
            return Err(self.challenge(route, "x402 network mismatch"));
        }

        let tx_bytes = STANDARD
            .decode(payment.payload.transaction.trim())
            .map_err(|_| self.challenge(route, "Invalid base64 Solana payment transaction"))?;
        let tx: VersionedTransaction = bincode::deserialize(&tx_bytes)
            .map_err(|_| self.challenge(route, "Invalid Solana VersionedTransaction in x402 payload"))?;

        // 1. Verify valid Ed25519 signature(s) and extract payer + payment instruction.
        tx.verify_with_results()
            .into_iter()
            .all(|ok| ok)
            .then_some(())
            .ok_or_else(|| self.challenge(route, "Invalid Ed25519 signature on x402 transaction"))?;

        let sig = tx
            .signatures
            .first()
            .ok_or_else(|| self.challenge(route, "Missing transaction signature"))?
            .to_string();
        let static_keys = tx.message.static_account_keys();
        let payer = static_keys
            .first()
            .ok_or_else(|| self.challenge(route, "Missing fee payer in x402 transaction"))?
            .to_string();

        let required_amount = self.config.price_for_route(route);
        let expected_ata_spl = derive_ata(
            &self.config.receiver_wallet,
            &self.config.usdc_mint,
            &spl_token_interface::id(),
        );
        let expected_ata_t22 = derive_ata(
            &self.config.receiver_wallet,
            &self.config.usdc_mint,
            &spl_token_2022_interface::id(),
        );

        let mut valid_transfer_amount: Option<u64> = None;
        for ix in tx.message.instructions() {
            let Some(&prog) = static_keys.get(usize::from(ix.program_id_index)) else {
                continue;
            };
            let is_token = prog == spl_token_interface::id() || prog == spl_token_2022_interface::id();
            if !is_token || ix.data.is_empty() {
                continue;
            }
            match ix.data[0] {
                // TransferChecked = 12: [12, amount: u64 LE, decimals: u8], accounts = [source, mint, dest, owner]
                12 if ix.data.len() >= 10 && ix.accounts.len() >= 4 => {
                    let amount = u64::from_le_bytes(ix.data[1..9].try_into().unwrap());
                    let mint_key = static_keys.get(usize::from(ix.accounts[1])).copied();
                    let dest_key = static_keys.get(usize::from(ix.accounts[2])).copied();
                    let dest_ok = dest_key.is_some_and(|d| {
                        d == self.config.receiver_ata
                            || d == expected_ata_spl
                            || d == expected_ata_t22
                            || d == self.config.receiver_wallet
                    });
                    if mint_key == Some(self.config.usdc_mint) && dest_ok && amount >= required_amount
                    {
                        valid_transfer_amount = Some(amount);
                        break;
                    }
                }
                // Transfer = 3: [3, amount: u64 LE], accounts = [source, dest, owner]
                3 if ix.data.len() >= 9 && ix.accounts.len() >= 3 => {
                    let amount = u64::from_le_bytes(ix.data[1..9].try_into().unwrap());
                    let dest_key = static_keys.get(usize::from(ix.accounts[1])).copied();
                    let dest_ok = dest_key.is_some_and(|d| {
                        d == self.config.receiver_ata
                            || d == expected_ata_spl
                            || d == expected_ata_t22
                    });
                    if dest_ok && amount >= required_amount {
                        valid_transfer_amount = Some(amount);
                        break;
                    }
                }
                _ => {}
            }
        }
        let paid_amount = valid_transfer_amount.ok_or_else(|| {
            self.challenge(
                route,
                "x402 transaction does not contain a valid USDC Transfer/TransferChecked meeting amount and payTo",
            )
        })?;

        // 2. Replay protection: reject any signature already redeemed in SQLite.
        let exists: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM x402_receipts WHERE tx_sig = ?")
                .bind(&sig)
                .fetch_optional(self.journal.pool())
                .await
                .map_err(|_| self.challenge(route, "x402 replay check failed"))?;
        if exists.is_some() {
            return Err(self.challenge(route, "x402 payment signature already redeemed (replay rejected)"));
        }

        // 3. Settle via external facilitator OR direct Solana RPC simulate + send.
        let settled_sig = if let Some(fac_url) = &self.config.facilitator_url {
            let req_body = serde_json::json!({
                "x402Version": 2,
                "paymentPayload": {
                    "x402Version": payment.x402_version,
                    "payload": {
                        "scheme": "exact",
                        "network": self.config.network_caip2,
                        "transaction": payment.payload.transaction
                    }
                },
                "paymentRequirements": {
                    "scheme": "exact",
                    "network": self.config.network_caip2,
                    "amount": required_amount.to_string(),
                    "asset": self.config.usdc_mint.to_string(),
                    "payTo": self.config.receiver_wallet.to_string(),
                    "maxTimeoutSeconds": self.config.max_timeout_seconds
                }
            });
            let settle_resp = self
                .http
                .post(format!("{fac_url}/settle"))
                .json(&req_body)
                .send()
                .await
                .map_err(|_| self.challenge(route, "x402 facilitator unreachable"))?;
            if !settle_resp.status().is_success() {
                return Err(self.challenge(route, "x402 facilitator rejected payment settlement"));
            }
            let body: serde_json::Value = settle_resp
                .json()
                .await
                .map_err(|_| self.challenge(route, "Invalid x402 facilitator response"))?;
            if body.get("success").and_then(|v| v.as_bool()) != Some(true) {
                return Err(self.challenge(route, "x402 facilitator settlement unsuccessful"));
            }
            body.get("transactionHash")
                .or_else(|| body.get("transaction"))
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| sig.clone())
        } else {
            let sim = self
                .rpc
                .simulate_transaction_with_config(
                    &tx,
                    RpcSimulateTransactionConfig {
                        sig_verify: true,
                        commitment: Some(CommitmentConfig::confirmed()),
                        ..Default::default()
                    },
                )
                .await
                .map_err(|_| self.challenge(route, "Solana RPC simulation failed for x402 payment"))?;
            if sim.value.err.is_some() {
                return Err(self.challenge(route, "x402 payment transaction failed simulation"));
            }
            let sent = self
                .rpc
                .send_transaction(&tx)
                .await
                .map_err(|_| self.challenge(route, "Solana RPC sendTransaction failed for x402 payment"))?;
            sent.to_string()
        };

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let inserted = sqlx::query(
            "INSERT OR IGNORE INTO x402_receipts
             (tx_sig, payer, recipient, mint, amount_atomic, route, network, settled_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&sig)
        .bind(&payer)
        .bind(self.config.receiver_wallet.to_string())
        .bind(self.config.usdc_mint.to_string())
        .bind(paid_amount.to_string())
        .bind(route)
        .bind(&self.config.network_caip2)
        .bind(now)
        .execute(self.journal.pool())
        .await
        .map_err(|_| self.challenge(route, "Failed to persist x402 receipt"))?;
        if inserted.rows_affected() == 0 {
            return Err(self.challenge(route, "x402 payment signature already redeemed"));
        }

        Ok(X402PaymentResponse {
            success: true,
            transaction_hash: settled_sig,
            network: self.config.network_caip2.clone(),
            payer,
        })
    }
}

pub fn attach_payment_response_header(resp: &mut Response, payment: &X402PaymentResponse) {
    if let Ok(bytes) = serde_json::to_vec(payment) {
        let encoded = STANDARD.encode(bytes);
        if let Ok(val) = HeaderValue::from_str(&encoded) {
            resp.headers_mut()
                .insert(HeaderName::from_static("payment-response"), val);
        }
    }
}
