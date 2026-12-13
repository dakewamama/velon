//! Tenant API key issuance (`vl_live_...`), SHA-256 verification, and per-tenant token-bucket rate limiting.

use crate::{Error, Journal, x402::{X402Rail, attach_payment_response_header}};
use axum::{
    Json,
    extract::{Request, State},
    http::{HeaderName, HeaderValue, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

pub const API_KEY_PREFIX: &str = "vl_live_";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantContext {
    pub tenant_id: String,
    pub tier: String,
    pub rpm_limit: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreatedApiKey {
    pub api_key: String,
    pub key_hash: String,
    pub tenant_id: String,
    pub tier: String,
    pub rpm_limit: u32,
    pub created_at: i64,
}

pub fn hash_api_key(plaintext: &str) -> String {
    format!("{:x}", Sha256::digest(plaintext.as_bytes()))
}

pub fn generate_random_hex(byte_len: usize) -> Result<String, Error> {
    let mut bytes = vec![0u8; byte_len];
    getrandom::getrandom(&mut bytes)
        .map_err(|_| Error::InvalidObservation("failed to read OS randomness"))?;
    Ok(hex::encode(bytes))
}

/// Generate a new `vl_live_<random>` API key, persist ONLY its SHA-256 hash in `api_keys`,
/// and return the plaintext once to the operator.
pub async fn create_api_key(
    journal: &Journal,
    tenant_id: &str,
    tier: &str,
    rpm_limit: u32,
) -> Result<CreatedApiKey, Error> {
    if tenant_id.trim().is_empty() || tier.trim().is_empty() || rpm_limit == 0 {
        return Err(Error::InvalidObservation(
            "tenant, tier, and rpm (>0) are required",
        ));
    }
    let random = generate_random_hex(32)?;
    let api_key = format!("{API_KEY_PREFIX}{random}");
    let key_hash = hash_api_key(&api_key);
    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    sqlx::query(
        "INSERT INTO api_keys (key_hash, tenant_id, tier, rpm_limit, created_at, revoked_at)
         VALUES (?, ?, ?, ?, ?, NULL)",
    )
    .bind(&key_hash)
    .bind(tenant_id.trim())
    .bind(tier.trim())
    .bind(i64::from(rpm_limit))
    .bind(created_at)
    .execute(journal.pool())
    .await?;

    Ok(CreatedApiKey {
        api_key,
        key_hash,
        tenant_id: tenant_id.trim().to_owned(),
        tier: tier.trim().to_owned(),
        rpm_limit,
        created_at,
    })
}

pub async fn revoke_api_key(journal: &Journal, key_hash: &str) -> Result<bool, Error> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let affected = sqlx::query(
        "UPDATE api_keys SET revoked_at = ? WHERE key_hash = ? AND revoked_at IS NULL",
    )
    .bind(now)
    .bind(key_hash)
    .execute(journal.pool())
    .await?
    .rows_affected();
    Ok(affected > 0)
}

#[derive(Clone)]
struct TokenBucket {
    tokens: f64,
    capacity: f64,
    refill_per_sec: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(rpm_limit: u32) -> Self {
        let cap = f64::from(rpm_limit.max(1));
        Self {
            tokens: cap,
            capacity: cap,
            refill_per_sec: cap / 60.0,
            last_refill: Instant::now(),
        }
    }

    fn take(&mut self, rpm_limit: u32) -> Result<u32, u64> {
        let now = Instant::now();
        let cap = f64::from(rpm_limit.max(1));
        self.capacity = cap;
        self.refill_per_sec = cap / 60.0;
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        self.last_refill = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Ok(self.tokens.floor().max(0.0) as u32)
        } else {
            let needed = 1.0 - self.tokens;
            let wait_secs = (needed / self.refill_per_sec).ceil().max(1.0) as u64;
            Err(wait_secs)
        }
    }
}

#[derive(Clone)]
pub struct AuthState {
    journal: Journal,
    internal_key_hash: Option<String>,
    buckets: Arc<Mutex<BTreeMap<String, TokenBucket>>>,
    x402: Option<X402Rail>,
}

impl AuthState {
    pub fn new(journal: Journal) -> Self {
        let internal_key_hash = std::env::var("VELON_INTERNAL_API_KEY")
            .ok()
            .filter(|v| !v.is_empty())
            .map(|v| hash_api_key(&v));
        Self {
            journal,
            internal_key_hash,
            buckets: Arc::new(Mutex::new(BTreeMap::new())),
            x402: None,
        }
    }

    pub fn with_internal_key(mut self, plaintext: Option<String>) -> Self {
        self.internal_key_hash = plaintext
            .filter(|v| !v.is_empty())
            .map(|v| hash_api_key(&v));
        self
    }

    pub fn with_x402(mut self, rail: X402Rail) -> Self {
        self.x402 = Some(rail);
        self
    }

    async fn resolve_tenant(&self, token: &str) -> Result<Option<TenantContext>, Error> {
        let digest = hash_api_key(token);
        if let Some(internal) = &self.internal_key_hash
            && subtle::ConstantTimeEq::ct_eq(digest.as_bytes(), internal.as_bytes()).into()
        {
            return Ok(Some(TenantContext {
                tenant_id: "velon-internal".into(),
                tier: "internal".into(),
                rpm_limit: 6_000,
            }));
        }
        if !token.starts_with(API_KEY_PREFIX) {
            return Ok(None);
        }
        let row: Option<(String, String, i64, Option<i64>)> = sqlx::query_as(
            "SELECT tenant_id, tier, rpm_limit, revoked_at FROM api_keys WHERE key_hash = ?",
        )
        .bind(&digest)
        .fetch_optional(self.journal.pool())
        .await?;
        let Some((tenant_id, tier, rpm_limit, revoked_at)) = row else {
            return Ok(None);
        };
        if revoked_at.is_some() {
            return Ok(None);
        }
        Ok(Some(TenantContext {
            tenant_id,
            tier,
            rpm_limit: u32::try_from(rpm_limit).unwrap_or(60).max(1),
        }))
    }

    fn consume_token(&self, tenant: &TenantContext) -> Result<u32, u64> {
        let mut guard = self.buckets.lock().expect("rate limit lock poisoned");
        let bucket = guard
            .entry(tenant.tenant_id.clone())
            .or_insert_with(|| TokenBucket::new(tenant.rpm_limit));
        bucket.take(tenant.rpm_limit)
    }
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(serde_json::json!({ "error": "Valid Authorization: Bearer vl_live_... API key required" })),
    )
        .into_response()
}

/// Axum middleware enforcing `Authorization: Bearer vl_live_...` (with per-tenant RPM limits)
/// OR optional x402 Protocol v2 Solana USDC pay-per-call settlement (`PAYMENT-SIGNATURE`).
pub async fn require_v1_auth(
    State(auth): State<AuthState>,
    mut request: Request,
    next: Next,
) -> Response {
    let maybe_bearer = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|s| !s.is_empty());

    let (tenant, x402_receipt) = if let Some(token) = maybe_bearer {
        match auth.resolve_tenant(token).await {
            Ok(Some(tenant)) => (tenant, None),
            Ok(None) => return unauthorized(),
            Err(_) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(serde_json::json!({ "error": "Authentication lookup failed" })),
                )
                    .into_response();
            }
        }
    } else if let Some(rail) = &auth.x402 {
        let route = request.uri().path().to_owned();
        match rail.verify_and_settle(request.headers(), &route).await {
            Ok(receipt) => (
                TenantContext {
                    tenant_id: format!("x402:{}", receipt.payer),
                    tier: "x402".into(),
                    rpm_limit: 60,
                },
                Some(receipt),
            ),
            Err(challenge_resp) => return challenge_resp,
        }
    } else {
        return unauthorized();
    };

    let limit_header = HeaderName::from_static("x-ratelimit-limit");
    let remaining_header = HeaderName::from_static("x-ratelimit-remaining");

    match auth.consume_token(&tenant) {
        Ok(remaining) => {
            let limit = tenant.rpm_limit;
            request.extensions_mut().insert(tenant);
            let mut response = next.run(request).await;
            let headers = response.headers_mut();
            if let Ok(v) = HeaderValue::from_str(&limit.to_string()) {
                headers.insert(limit_header, v);
            }
            if let Ok(v) = HeaderValue::from_str(&remaining.to_string()) {
                headers.insert(remaining_header, v);
            }
            if let Some(receipt) = x402_receipt {
                attach_payment_response_header(&mut response, &receipt);
            }
            response
        }
        Err(retry_after) => {
            let mut response = (
                StatusCode::TOO_MANY_REQUESTS,
                Json(serde_json::json!({
                    "error": "Rate limit exceeded",
                    "retry_after_seconds": retry_after,
                })),
            )
                .into_response();
            let headers = response.headers_mut();
            if let Ok(v) = HeaderValue::from_str(&tenant.rpm_limit.to_string()) {
                headers.insert(limit_header, v);
            }
            headers.insert(remaining_header, HeaderValue::from_static("0"));
            if let Ok(v) = HeaderValue::from_str(&retry_after.to_string()) {
                headers.insert(header::RETRY_AFTER, v);
            }
            response
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, routing::get};
    use tower::ServiceExt;

    #[tokio::test]
    async fn api_key_creation_hashing_auth_and_rpm_rate_limits() {
        let journal = Journal::open("sqlite::memory:").await.unwrap();
        let created = create_api_key(&journal, "acme-treasury", "pro", 2)
            .await
            .unwrap();
        assert!(created.api_key.starts_with(API_KEY_PREFIX));
        assert_eq!(created.key_hash, hash_api_key(&created.api_key));

        // Verify plaintext is NEVER stored in SQLite.
        let stored_hash: String =
            sqlx::query_scalar("SELECT key_hash FROM api_keys WHERE tenant_id = ?")
                .bind("acme-treasury")
                .fetch_one(journal.pool())
                .await
                .unwrap();
        assert_eq!(stored_hash, created.key_hash);
        assert_ne!(stored_hash, created.api_key);

        let auth_state = AuthState::new(journal.clone());
        let app = Router::new()
            .route(
                "/v1/ping",
                get(|axum::Extension(tenant): axum::Extension<TenantContext>| async move {
                    Json(tenant)
                }),
            )
            .layer(axum::middleware::from_fn_with_state(
                auth_state,
                require_v1_auth,
            ));

        // Missing auth -> 401
        let unauth = app
            .clone()
            .oneshot(Request::builder().uri("/v1/ping").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Request 1 & 2 succeed with rate-limit headers.
        for expected_rem in ["1", "0"] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/v1/ping")
                        .header(header::AUTHORIZATION, format!("Bearer {}", created.api_key))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            assert_eq!(res.headers().get("x-ratelimit-limit").unwrap(), "2");
            assert_eq!(
                res.headers().get("x-ratelimit-remaining").unwrap(),
                expected_rem
            );
        }

        // Request 3 hits 429 with Retry-After.
        let limited = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/ping")
                    .header(header::AUTHORIZATION, format!("Bearer {}", created.api_key))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(limited.headers().get(header::RETRY_AFTER).is_some());

        // Revoked key fails closed with 401.
        assert!(revoke_api_key(&journal, &created.key_hash).await.unwrap());
        let revoked = app
            .oneshot(
                Request::builder()
                    .uri("/v1/ping")
                    .header(header::AUTHORIZATION, format!("Bearer {}", created.api_key))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(revoked.status(), StatusCode::UNAUTHORIZED);
    }
}
