// SPDX-License-Identifier: AGPL-3.0-or-later

//! Token service — refresh token and verification token operations.
//!
//! Refresh tokens: stored as SHA-256 hash of opaque `rt_<base64url>` value.
//! Verification tokens: stored as bcrypt hash.
//!
//! ## Token Rotation
//!
//! Each login creates a "token family" (shared `family_id`). On refresh,
//! the old token is marked as replaced (`replaced_at = NOW()`) and a new
//! token is created in the same family. A 30-second grace period allows
//! multi-tab race conditions. If an old token is used after the grace
//! period, the entire family is revoked (theft detection).

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration, Utc};
use trakkt_core::models::VerificationToken;
use trakkt_core::sql_compat;
use trakkt_core::DbPool;
use rand::Rng;
use sha2::{Digest, Sha256};

/// Device info extracted from the HTTP request.
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub user_agent: Option<String>,
    pub ip_address: Option<String>,
    pub country_code: Option<String>,
    pub oauth_client_id: Option<String>,
}

// ---------------------------------------------------------------------------
// Refresh token verification result
// ---------------------------------------------------------------------------

/// Result of verifying a refresh token, accounting for rotation state.
pub enum RefreshTokenVerifyResult {
    /// Token is valid and current (not replaced). Caller should rotate it.
    Valid(RefreshTokenUserData),
    /// Token was replaced but is within the grace period. Caller should
    /// rotate again so each tab gets a fresh token in its cookie.
    GracePeriod(RefreshTokenUserData),
    /// Token was replaced AND used after the grace period expired.
    /// This indicates theft — the entire family has been revoked.
    TheftDetected {
        family_id: String,
        user_id: String,
    },
    /// Token not found, expired, or revoked.
    Invalid,
}

// ---------------------------------------------------------------------------
// Refresh token operations
// ---------------------------------------------------------------------------

/// Hash a raw refresh token using SHA-256 for storage/lookup.
pub fn hash_refresh_token(raw_token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw_token.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Generate a new family_id for a login session.
pub fn generate_family_id() -> String {
    let random_bytes: [u8; 16] = rand::rng().random();
    format!("fam_{}", URL_SAFE_NO_PAD.encode(random_bytes))
}

/// Store a new refresh token in the database.
///
/// Returns the token_id (format: `"rt_{token_urlsafe(16)}"`).
pub async fn store_refresh_token(
    pool: &DbPool,
    user_id: &str,
    token_hash: &str,
    expires_at: DateTime<Utc>,
    device_info: &DeviceInfo,
    family_id: &str,
) -> trakkt_core::Result<String> {
    let random_bytes: [u8; 16] = rand::rng().random();
    let token_id = format!("rt_{}", URL_SAFE_NO_PAD.encode(random_bytes));

    trakkt_core::db_execute!(
        pool,
        "INSERT INTO refresh_tokens \
         (token_id, user_id, token_hash, expires_at, user_agent, ip_address, country_code, family_id, oauth_client_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        &token_id, user_id, token_hash, &expires_at,
        &device_info.user_agent, &device_info.ip_address,
        &device_info.country_code, family_id, &device_info.oauth_client_id
    )?;

    Ok(token_id)
}

/// Verify a raw refresh token, handling rotation grace period and theft detection.
pub async fn verify_refresh_token(
    pool: &DbPool,
    raw_token: &str,
) -> trakkt_core::Result<RefreshTokenVerifyResult> {
    let token_hash = hash_refresh_token(raw_token);
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let bt = sql_compat::bool_true(is_pg);
    // SQLite stores timestamps as text; chrono-bound values and SQL's current
    // timestamp use different separators, so compare their chronological values.
    // A lexicographic compare lets every same-day expiry through: 'T' sorts
    // after the space `datetime('now')` renders.
    let expiry = if is_pg { "rt.expires_at" } else { "julianday(rt.expires_at)" };
    let current = if is_pg { now } else { "julianday('now')" };

    // Fetch the token + user data in one query (include replaced_at and family_id)
    let sql = format!(
        "SELECT rt.token_id, rt.user_id, rt.family_id, rt.replaced_at, \
                u.email, u.name, u.extra_metadata, u.active as user_active \
         FROM refresh_tokens rt \
         JOIN users u ON u.user_id = rt.user_id \
         WHERE rt.token_hash = $1 \
           AND rt.is_active = {bt} \
           AND {expiry} > {current}"
    );
    let row = trakkt_core::db_fetch_optional!(
        pool, RefreshTokenWithUser, &sql, &token_hash
    )?;

    let Some(row) = row else {
        return Ok(RefreshTokenVerifyResult::Invalid);
    };

    if !row.user_active {
        return Ok(RefreshTokenVerifyResult::Invalid);
    }

    // Extract roles from extra_metadata
    let roles = row.extra_metadata
        .as_ref()
        .and_then(|m| m.get("roles"))
        .and_then(|r| serde_json::from_value::<Vec<String>>(r.clone()).ok())
        .unwrap_or_else(|| vec!["user".to_string()]);

    let user_data = RefreshTokenUserData {
        user_id: row.user_id.clone(),
        email: row.email,
        name: row.name,
        roles,
        token_id: row.token_id,
        family_id: row.family_id.clone(),
    };

    // Check if this token has been replaced (rotated)
    if let Some(replaced_at) = row.replaced_at {
        let grace_seconds = trakkt_core::constants::get().jwt.refresh_token_grace_period_seconds;
        let grace_deadline = replaced_at + Duration::seconds(grace_seconds);

        if Utc::now() <= grace_deadline {
            // Within grace period — allow but don't rotate again
            // Update last_used
            let update_sql = format!(
                "UPDATE refresh_tokens SET last_used = {now} WHERE token_id = $1"
            );
            trakkt_core::db_execute!(pool, &update_sql, &user_data.token_id)?;

            return Ok(RefreshTokenVerifyResult::GracePeriod(user_data));
        } else {
            // Past grace period — theft detected! Revoke entire family.
            tracing::warn!(
                family_id = %row.family_id,
                user_id = %row.user_id,
                token_id = %user_data.token_id,
                "refresh token reuse after grace period — revoking token family (theft detection)"
            );
            revoke_token_family(pool, &row.family_id).await?;
            return Ok(RefreshTokenVerifyResult::TheftDetected {
                family_id: row.family_id,
                user_id: row.user_id,
            });
        }
    }

    // Token is current (not replaced) — update last_used
    let update_sql = format!(
        "UPDATE refresh_tokens SET last_used = {now} WHERE token_id = $1"
    );
    trakkt_core::db_execute!(pool, &update_sql, &user_data.token_id)?;

    Ok(RefreshTokenVerifyResult::Valid(user_data))
}

/// Whether the token belongs to a family that was issued to an OAuth client.
///
/// Judged by family and not by the one row, because rotation carries a grant's
/// family forward. Reads only, and counts revoked and expired rows too: what a
/// family is does not change when a member stops being usable.
pub async fn is_oauth_client_token(pool: &DbPool, raw_token: &str) -> trakkt_core::Result<bool> {
    let count = trakkt_core::db_fetch_scalar!(
        pool,
        i64,
        "SELECT COUNT(*) FROM refresh_tokens \
         WHERE oauth_client_id IS NOT NULL AND family_id IN \
               (SELECT family_id FROM refresh_tokens WHERE token_hash = $1)",
        &hash_refresh_token(raw_token)
    )?;
    Ok(count > 0)
}

/// Persist successful MCP refresh activity without rotating the raw token.
///
/// Only a still-active, unexpired grant can renew. Replaced grants retain their
/// original expiry and must still be within the rotation grace period. The
/// atomic update cannot reactivate a revoked grant or shorten a newer expiry.
/// Browser refresh callers must continue using `rotate_refresh_token` instead.
pub async fn renew_mcp_refresh_token(
    pool: &DbPool,
    token_id: &str,
) -> trakkt_core::Result<bool> {
    let is_pg = pool.is_postgres();
    let now_sql = sql_compat::now(is_pg);
    let bt = sql_compat::bool_true(is_pg);
    let now = Utc::now();
    let config = &trakkt_core::constants::get().jwt;
    let expires_at = now + Duration::days(config.refresh_token_expire_days);
    let grace_start = now - Duration::seconds(config.refresh_token_grace_period_seconds);
    // SQLite stores timestamps as text; chrono-bound values and SQL's current
    // timestamp use different separators, so compare their chronological values.
    let expiry = if is_pg { "expires_at" } else { "julianday(expires_at)" };
    let target = if is_pg { "$2" } else { "julianday($2)" };
    let current = if is_pg { now_sql } else { "julianday('now')" };
    let within_grace = if is_pg {
        "replaced_at >= $3"
    } else {
        "julianday(replaced_at) >= julianday($3)"
    };
    let sql = format!(
        "UPDATE refresh_tokens \
         SET expires_at = CASE WHEN replaced_at IS NULL AND {expiry} < {target} \
                               THEN $2 ELSE expires_at END, last_used = {now_sql} \
         WHERE token_id = $1 AND is_active = {bt} AND {expiry} > {current} \
           AND (replaced_at IS NULL OR {within_grace})"
    );
    let result = trakkt_core::db_execute!(pool, &sql, token_id, &expires_at, &grace_start)?;
    Ok(result.rows_affected() == 1)
}

/// Rotate a refresh token: mark the old one as replaced, create a new one in the same family.
///
/// Returns the new token_id.
pub async fn rotate_refresh_token(
    pool: &DbPool,
    old_token_id: &str,
    user_id: &str,
    family_id: &str,
    new_token_hash: &str,
    expires_at: DateTime<Utc>,
    device_info: &DeviceInfo,
) -> trakkt_core::Result<String> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);

    // Mark the old token as replaced
    let replace_sql = format!(
        "UPDATE refresh_tokens SET replaced_at = {now} WHERE token_id = $1"
    );
    trakkt_core::db_execute!(pool, &replace_sql, old_token_id)?;

    // Create the new token in the same family
    let random_bytes: [u8; 16] = rand::rng().random();
    let new_token_id = format!("rt_{}", URL_SAFE_NO_PAD.encode(random_bytes));

    trakkt_core::db_execute!(
        pool,
        "INSERT INTO refresh_tokens \
         (token_id, user_id, token_hash, expires_at, user_agent, ip_address, country_code, family_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        &new_token_id, user_id, new_token_hash, &expires_at,
        &device_info.user_agent, &device_info.ip_address,
        &device_info.country_code, family_id
    )?;

    Ok(new_token_id)
}

/// Revoke all tokens in a family (theft detection or logout).
pub async fn revoke_token_family(
    pool: &DbPool,
    family_id: &str,
) -> trakkt_core::Result<u64> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let bf = sql_compat::bool_false(is_pg);
    let bt = sql_compat::bool_true(is_pg);
    let sql = format!(
        "UPDATE refresh_tokens \
         SET is_active = {bf}, revoked_at = {now} \
         WHERE family_id = $1 AND is_active = {bt}"
    );
    let result = trakkt_core::db_execute!(pool, &sql, family_id)?;
    Ok(result.rows_affected())
}

/// Revoke a specific refresh token.
pub async fn revoke_refresh_token(
    pool: &DbPool,
    token_id: &str,
) -> trakkt_core::Result<bool> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let bf = sql_compat::bool_false(is_pg);
    let sql = format!(
        "UPDATE refresh_tokens \
         SET is_active = {bf}, revoked_at = {now} \
         WHERE token_id = $1"
    );
    let result = trakkt_core::db_execute!(pool, &sql, token_id)?;
    Ok(result.rows_affected() > 0)
}

/// Revoke a specific refresh token owned by a user — revokes the entire family.
///
/// Looks up the token's family_id, then revokes all tokens in that family.
pub async fn revoke_user_refresh_token(
    pool: &DbPool,
    user_id: &str,
    token_id: &str,
) -> trakkt_core::Result<bool> {
    let is_pg = pool.is_postgres();
    let bt = sql_compat::bool_true(is_pg);
    let sql = format!(
        "SELECT family_id FROM refresh_tokens \
         WHERE token_id = $1 AND user_id = $2 AND is_active = {bt}"
    );

    // Use a helper struct for the scalar-like query
    #[derive(sqlx::FromRow)]
    struct FamilyIdRow {
        family_id: String,
    }

    let row = trakkt_core::db_fetch_optional!(pool, FamilyIdRow, &sql, token_id, user_id)?;

    let Some(row) = row else {
        return Ok(false);
    };

    // Revoke the entire family
    let count = revoke_token_family(pool, &row.family_id).await?;
    Ok(count > 0)
}

/// Revoke ALL refresh tokens for a user. Returns count of revoked tokens.
pub async fn revoke_all_user_refresh_tokens(
    pool: &DbPool,
    user_id: &str,
) -> trakkt_core::Result<u64> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let bf = sql_compat::bool_false(is_pg);
    let bt = sql_compat::bool_true(is_pg);
    let sql = format!(
        "UPDATE refresh_tokens \
         SET is_active = {bf}, revoked_at = {now} \
         WHERE user_id = $1 AND is_active = {bt}"
    );
    let result = trakkt_core::db_execute!(pool, &sql, user_id)?;
    Ok(result.rows_affected())
}

/// Get all active sessions (refresh tokens) for a user.
///
/// Only returns the *current* token per family (where `replaced_at IS NULL`),
/// so rotated-away tokens don't clutter the session list.
///
/// Postgres uses `DISTINCT ON`; SQLite uses a subquery with GROUP BY.
pub async fn get_user_sessions(
    pool: &DbPool,
    user_id: &str,
) -> trakkt_core::Result<Vec<SessionInfo>> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let bt = sql_compat::bool_true(is_pg);

    let sql = if is_pg {
        format!(
            "SELECT s.token_id, s.token_hash, s.family_id, s.created_at, s.last_used, \
                    s.expires_at, s.user_agent, s.ip_address, s.country_code, \
                    s.oauth_client_name \
             FROM ( \
                 SELECT DISTINCT ON (rt.family_id) \
                        rt.token_id, rt.token_hash, rt.family_id, rt.created_at, rt.last_used, \
                        rt.expires_at, rt.user_agent, rt.ip_address, rt.country_code, \
                        oc.name AS oauth_client_name \
                 FROM refresh_tokens rt \
                 LEFT JOIN oauth_clients oc ON rt.oauth_client_id = oc.client_id \
                 WHERE rt.user_id = $1 AND rt.is_active = {bt} AND rt.expires_at > {now} \
                       AND rt.replaced_at IS NULL \
                 ORDER BY rt.family_id, rt.created_at DESC \
             ) s \
             ORDER BY s.last_used DESC NULLS LAST"
        )
    } else {
        // SQLite: replaced_at IS NULL already gives us one token per family
        // (the current non-replaced token). No DISTINCT ON needed.
        // Timestamps are text with different separators (chrono binds RFC3339
        // with a 'T', `datetime('now')` uses a space), so compare their
        // chronological values instead of sorting them as strings.
        format!(
            "SELECT rt.token_id, rt.token_hash, rt.family_id, rt.created_at, rt.last_used, \
                    rt.expires_at, rt.user_agent, rt.ip_address, rt.country_code, \
                    oc.name AS oauth_client_name \
             FROM refresh_tokens rt \
             LEFT JOIN oauth_clients oc ON rt.oauth_client_id = oc.client_id \
             WHERE rt.user_id = $1 AND rt.is_active = {bt} \
                   AND julianday(rt.expires_at) > julianday('now') \
                   AND rt.replaced_at IS NULL \
             ORDER BY COALESCE(rt.last_used, '1970-01-01') DESC"
        )
    };

    let sessions = trakkt_core::db_fetch_all!(pool, SessionInfo, &sql, user_id)?;
    Ok(sessions)
}

// ---------------------------------------------------------------------------
// Verification token operations
// ---------------------------------------------------------------------------

/// Create a new email verification token.
///
/// Returns the raw (unhashed) token value for inclusion in the verification link.
///
/// `expire_hours` overrides the default from constants.toml — used for short-lived
/// recovery tokens (15 min = 0.25 hours). Pass `None` for the default.
pub async fn create_verification_token(
    pool: &DbPool,
    email: &str,
    token_type: &str,
) -> trakkt_core::Result<String> {
    create_verification_token_with_expiry(pool, email, token_type, None).await
}

/// Create a verification token with custom expiry (in hours).
pub async fn create_verification_token_with_expiry(
    pool: &DbPool,
    email: &str,
    token_type: &str,
    expire_hours: Option<f64>,
) -> trakkt_core::Result<String> {
    let random_bytes: [u8; 32] = rand::rng().random();
    let raw_token = URL_SAFE_NO_PAD.encode(random_bytes);

    // Hash with bcrypt (verification tokens are low-entropy, need slow hash)
    let token_hash = bcrypt::hash(&raw_token, bcrypt::DEFAULT_COST)
        .map_err(|e| trakkt_core::Error::Internal(format!("bcrypt hash failed: {e}")))?;

    let id_bytes: [u8; 16] = rand::rng().random();
    let token_id = format!("vt_{}", URL_SAFE_NO_PAD.encode(id_bytes));

    let default_hours = trakkt_core::constants::get().jwt.email_verification_expire_hours as f64;
    let hours = expire_hours.unwrap_or(default_hours);
    let expires_at = Utc::now() + Duration::seconds((hours * 3600.0) as i64);

    trakkt_core::db_execute!(
        pool,
        "INSERT INTO verification_tokens \
         (token_id, email, token_hash, token_type, expires_at) \
         VALUES ($1, $2, $3, $4, $5)",
        &token_id, email, &token_hash, token_type, &expires_at
    )?;

    Ok(raw_token)
}

/// Verify an email verification token.
///
/// Checks all unused, unexpired tokens of the given type and compares with bcrypt.
/// If valid, marks the token as used and returns the associated email.
pub async fn verify_verification_token(
    pool: &DbPool,
    raw_token: &str,
    token_type: &str,
) -> trakkt_core::Result<Option<String>> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let bf = sql_compat::bool_false(is_pg);
    let bt = sql_compat::bool_true(is_pg);
    // SQLite stores timestamps as text; chrono-bound values and SQL's current
    // timestamp use different separators, so compare their chronological values.
    let expiry = if is_pg { "expires_at" } else { "julianday(expires_at)" };
    let current = if is_pg { now } else { "julianday('now')" };

    let fetch_sql = format!(
        "SELECT * FROM verification_tokens \
         WHERE token_type = $1 AND used = {bf} AND {expiry} > {current}"
    );
    let tokens = trakkt_core::db_fetch_all!(pool, VerificationToken, &fetch_sql, token_type)?;

    for db_token in tokens {
        let is_match = bcrypt::verify(raw_token, &db_token.token_hash)
            .unwrap_or(false);

        if is_match {
            // Mark as used
            let update_sql = format!(
                "UPDATE verification_tokens \
                 SET used = {bt}, used_at = {now} \
                 WHERE token_id = $1"
            );
            trakkt_core::db_execute!(pool, &update_sql, &db_token.token_id)?;

            return Ok(Some(db_token.email));
        }
    }

    Ok(None)
}

// ---------------------------------------------------------------------------
// Helper types
// ---------------------------------------------------------------------------

/// User data returned by refresh token verification.
#[derive(Debug, Clone)]
pub struct RefreshTokenUserData {
    pub user_id: String,
    pub email: String,
    pub name: Option<String>,
    pub roles: Vec<String>,
    pub token_id: String,
    pub family_id: String,
}

/// Internal query result for refresh token + user join.
#[derive(Debug, sqlx::FromRow)]
struct RefreshTokenWithUser {
    token_id: String,
    user_id: String,
    family_id: String,
    replaced_at: Option<DateTime<Utc>>,
    email: String,
    name: Option<String>,
    extra_metadata: Option<serde_json::Value>,
    user_active: bool,
}

/// Session info returned to the frontend.
#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize)]
pub struct SessionInfo {
    pub token_id: String,
    /// Used internally for `is_current` comparison — never serialized.
    #[serde(skip)]
    pub token_hash: String,
    /// Family ID for this session — used for current-session comparison.
    #[serde(skip)]
    pub family_id: String,
    pub created_at: DateTime<Utc>,
    pub last_used: Option<DateTime<Utc>>,
    pub expires_at: DateTime<Utc>,
    pub user_agent: Option<String>,
    pub ip_address: Option<String>,
    pub country_code: Option<String>,
    pub oauth_client_name: Option<String>,
}
