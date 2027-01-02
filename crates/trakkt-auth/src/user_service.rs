// SPDX-License-Identifier: AGPL-3.0-or-later

//! User service — CRUD operations against the `users` table.
//!
//! All queries use runtime dispatch macros for Postgres/SQLite compatibility.
//! Wire-compatible with Python's `PostgreSQLUserStore`.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use trakkt_core::models::{ApiToken, User, UserAuthMethod, Workspace, WorkspaceUser};
use trakkt_core::sql_compat;
use trakkt_core::DbPool;
use rand::Rng;
use sha2::{Digest, Sha256};

/// Returns true if any users exist in the database.
pub async fn has_any_users(pool: &DbPool) -> trakkt_core::Result<bool> {
    // Use EXISTS for efficiency — stops scanning after first row
    let row: (i32,) = trakkt_core::db_fetch_one!(
        pool, (i32,),
        "SELECT CASE WHEN EXISTS (SELECT 1 FROM users) THEN 1 ELSE 0 END"
    )?;
    Ok(row.0 == 1)
}

/// Get a user by their user_id.
pub async fn get_user_by_id(pool: &DbPool, user_id: &str) -> trakkt_core::Result<Option<User>> {
    let user = trakkt_core::db_fetch_optional!(
        pool, User,
        "SELECT * FROM users WHERE user_id = $1",
        user_id
    )?;
    Ok(user)
}

/// Get a user by their email address.
pub async fn get_user_by_email(pool: &DbPool, email: &str) -> trakkt_core::Result<Option<User>> {
    let user = trakkt_core::db_fetch_optional!(
        pool, User,
        "SELECT * FROM users WHERE email = $1",
        email
    )?;
    Ok(user)
}

/// Update the user's last_login timestamp.
pub async fn update_last_login(pool: &DbPool, user_id: &str) -> trakkt_core::Result<bool> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let sql = format!(
        "UPDATE users SET last_login = {now}, updated_at = {now} WHERE user_id = $1"
    );
    let result = trakkt_core::db_execute!(pool, &sql, user_id)?;
    Ok(result.rows_affected() > 0)
}

/// Update the user's display name.
pub async fn update_user_name(
    pool: &DbPool,
    user_id: &str,
    name: &str,
) -> trakkt_core::Result<bool> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let sql = format!(
        "UPDATE users SET name = $1, updated_at = {now} WHERE user_id = $2"
    );
    let result = trakkt_core::db_execute!(pool, &sql, name, user_id)?;
    Ok(result.rows_affected() > 0)
}


/// Update the user's last_workspace_id.
pub async fn update_last_workspace(
    pool: &DbPool,
    user_id: &str,
    workspace_id: &str,
) -> trakkt_core::Result<bool> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let sql = format!(
        "UPDATE users SET last_workspace_id = $1, updated_at = {now} WHERE user_id = $2"
    );
    let result = trakkt_core::db_execute!(pool, &sql, workspace_id, user_id)?;
    Ok(result.rows_affected() > 0)
}

/// Update the user's default_team_id.
pub async fn update_default_team(
    pool: &DbPool,
    user_id: &str,
    team_id: Option<&str>,
) -> trakkt_core::Result<bool> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let sql = format!(
        "UPDATE users SET default_team_id = $1, updated_at = {now} WHERE user_id = $2"
    );
    let result = trakkt_core::db_execute!(pool, &sql, team_id, user_id)?;
    Ok(result.rows_affected() > 0)
}

/// Mark a user as email-verified.
pub async fn mark_user_verified(pool: &DbPool, email: &str) -> trakkt_core::Result<bool> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let bt = sql_compat::bool_true(is_pg);
    let sql = format!(
        "UPDATE users SET verified = {bt}, updated_at = {now} WHERE email = $1"
    );
    let result = trakkt_core::db_execute!(pool, &sql, email)?;
    Ok(result.rows_affected() > 0)
}

/// Check whether a user has a password auth method.
pub async fn has_password(pool: &DbPool, user_id: &str) -> trakkt_core::Result<bool> {
    let is_pg = pool.is_postgres();
    let bt = sql_compat::bool_true(is_pg);
    let sql = format!(
        "SELECT COUNT(*) as count FROM user_auth_methods \
         WHERE user_id = $1 AND auth_type = 'password' AND active = {bt}"
    );
    let count: i64 = trakkt_core::db_fetch_scalar!(pool, i64, &sql, user_id)?;
    Ok(count > 0)
}

/// Get workspace details by workspace_id.
pub async fn get_workspace(
    pool: &DbPool,
    workspace_id: &str,
) -> trakkt_core::Result<Option<Workspace>> {
    let ws = trakkt_core::db_fetch_optional!(
        pool, Workspace,
        "SELECT * FROM workspaces WHERE workspace_id = $1",
        workspace_id
    )?;
    Ok(ws)
}

/// Get workspace membership for a user in a specific workspace.
pub async fn get_workspace_user(
    pool: &DbPool,
    workspace_id: &str,
    user_id: &str,
) -> trakkt_core::Result<Option<WorkspaceUser>> {
    let is_pg = pool.is_postgres();
    let bt = sql_compat::bool_true(is_pg);
    let sql = format!(
        "SELECT * FROM workspace_users \
         WHERE workspace_id = $1 AND user_id = $2 AND active = {bt}"
    );
    let wu = trakkt_core::db_fetch_optional!(pool, WorkspaceUser, &sql, workspace_id, user_id)?;
    Ok(wu)
}

/// The membership that lets `user_id` into `workspace_id` now: the account is
/// active and so is the membership. Everything that admits a person to a
/// workspace asks this.
pub async fn get_active_member(
    pool: &DbPool,
    workspace_id: &str,
    user_id: &str,
) -> trakkt_core::Result<Option<WorkspaceUser>> {
    let is_pg = pool.is_postgres();
    let bt = sql_compat::bool_true(is_pg);
    let sql = format!(
        "SELECT wu.* FROM workspace_users wu \
         JOIN users u ON u.user_id = wu.user_id \
         WHERE wu.workspace_id = $1 AND wu.user_id = $2 \
           AND wu.active = {bt} AND u.active = {bt}"
    );
    let member =
        trakkt_core::db_fetch_optional!(pool, WorkspaceUser, &sql, workspace_id, user_id)?;
    Ok(member)
}

/// Get the user's workspace context (first active workspace, or last used).
/// Returns (workspace, workspace_user) if found.
pub async fn get_user_workspace_context(
    pool: &DbPool,
    user_id: &str,
) -> trakkt_core::Result<Option<(Workspace, WorkspaceUser)>> {
    // First try last_workspace_id from the user record
    let user = get_user_by_id(pool, user_id).await?;
    if let Some(user) = &user
        && let Some(ref last_ws_id) = user.last_workspace_id
        && let Some(ws) = get_workspace(pool, last_ws_id).await?
        && let Some(wu) = get_workspace_user(pool, last_ws_id, user_id).await?
    {
        return Ok(Some((ws, wu)));
    }

    // Fallback: get first active workspace membership
    let is_pg = pool.is_postgres();
    let bt = sql_compat::bool_true(is_pg);
    let sql = format!(
        "SELECT * FROM workspace_users \
         WHERE user_id = $1 AND active = {bt} \
         ORDER BY created_at ASC LIMIT 1"
    );
    let wu = trakkt_core::db_fetch_optional!(pool, WorkspaceUser, &sql, user_id)?;

    if let Some(wu) = wu
        && let Some(ws) = get_workspace(pool, &wu.workspace_id).await?
    {
        return Ok(Some((ws, wu)));
    }

    Ok(None)
}

// ---------------------------------------------------------------------------
// User creation (Phase 3 — OAuth + Passkey signup)
// ---------------------------------------------------------------------------

/// Generate a user_id matching Python's format: `"user-{token_urlsafe(16)}"`.
fn generate_user_id() -> String {
    let random_bytes: [u8; 16] = rand::rng().random();
    format!("user-{}", URL_SAFE_NO_PAD.encode(random_bytes))
}

/// Generate a workspace_id matching Python's format: `"ws-{uuid4()}"`.
fn generate_workspace_id() -> String {
    format!("ws-{}", uuid::Uuid::new_v4())
}

/// Create a new user in the database.
///
/// Returns the created User. `verified` defaults to false, `active` to true.
/// Matches Python's `user_store.create_user()`.
pub async fn create_user(
    pool: &DbPool,
    email: &str,
    name: Option<&str>,
    verified: bool,
) -> trakkt_core::Result<User> {
    let user_id = generate_user_id();
    let display_name = name.unwrap_or("");
    let is_pg = pool.is_postgres();
    let bt = sql_compat::bool_true(is_pg);

    let sql = format!(
        "INSERT INTO users (user_id, email, name, verified, active) \
         VALUES ($1, $2, $3, $4, {bt})"
    );
    trakkt_core::db_execute!(pool, &sql, &user_id, email, display_name, verified)?;

    // Return the created user
    get_user_by_id(pool, &user_id)
        .await?
        .ok_or_else(|| trakkt_core::Error::Internal("User created but not found".into()))
}

/// Create a personal workspace for a new user.
///
/// Returns the workspace_id.
pub async fn create_workspace_for_user(
    pool: &DbPool,
    user_id: &str,
    _user_name: Option<&str>,
    user_email: &str,
    config: Option<&trakkt_core::Config>,
) -> trakkt_core::Result<String> {
    let self_hosted = config
        .map(|c| c.self_hosted)
        .unwrap_or_else(|| std::env::var("SELF_HOSTED").unwrap_or_default() == "true");

    let workspace_id = generate_workspace_id();
    let is_pg = pool.is_postgres();
    let bt = sql_compat::bool_true(is_pg);

    let status = if self_hosted { "active" } else { "trial" };
    let user_limit: Option<i32> = if self_hosted { Some(999_999) } else { None };

    trakkt_core::db_execute!(
        pool,
        "INSERT INTO workspaces \
         (workspace_id, name, admin_email, owner_user_id, status, user_limit) \
         VALUES ($1, NULL, $2, $3, $4, $5)",
        &workspace_id, user_email, user_id, status, &user_limit
    )?;

    // Add user as admin of the workspace
    let ws_user_sql = format!(
        "INSERT INTO workspace_users (workspace_id, user_id, role, active) \
         VALUES ($1, $2, 'workspace_admin', {bt})"
    );
    trakkt_core::db_execute!(pool, &ws_user_sql, &workspace_id, user_id)?;

    // Create default team so issues can be created immediately
    let team_id = format!("team-{}", uuid::Uuid::new_v4());
    let team_now = sql_compat::now(is_pg);
    let team_sql = format!(
        "INSERT INTO teams (team_id, workspace_id, name, key, created_at) \
         VALUES ($1, $2, 'Default', 'TRK', {team_now})"
    );
    trakkt_core::db_execute!(pool, &team_sql, &team_id, &workspace_id)?;

    // Add user as team lead of the default team
    crate::team_service::add_team_member(pool, &team_id, user_id, "lead", &workspace_id).await?;

    // Seed default statuses so issues can use status_id FK.
    crate::status_service::seed_default_statuses(pool, &workspace_id).await?;

    // Set as last workspace
    update_last_workspace(pool, user_id, &workspace_id).await?;

    Ok(workspace_id)
}

// ---------------------------------------------------------------------------
// OAuth data (encrypted JSON in users.oauth_data)
// ---------------------------------------------------------------------------

/// Update the user's encrypted oauth_data field.
///
/// The `encrypted_data` should be the output of `encryption::encrypt(json_string, key)`.
pub async fn update_user_oauth_data(
    pool: &DbPool,
    user_id: &str,
    encrypted_data: Option<&str>,
) -> trakkt_core::Result<bool> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let sql = format!(
        "UPDATE users SET oauth_data = $1, updated_at = {now} WHERE user_id = $2"
    );
    let result = trakkt_core::db_execute!(pool, &sql, encrypted_data, user_id)?;
    Ok(result.rows_affected() > 0)
}

// ---------------------------------------------------------------------------
// Terms of Service
// ---------------------------------------------------------------------------

/// Update terms acceptance for a user.
pub async fn update_terms_acceptance(
    pool: &DbPool,
    user_id: &str,
    terms_version: &str,
    marketing_consent: bool,
) -> trakkt_core::Result<bool> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let sql = format!(
        "UPDATE users SET \
         terms_accepted_at = {now}, \
         terms_accepted_version = $1, \
         marketing_consent = $2, \
         updated_at = {now} \
         WHERE user_id = $3"
    );
    let result = trakkt_core::db_execute!(pool, &sql, terms_version, marketing_consent, user_id)?;
    Ok(result.rows_affected() > 0)
}

// ---------------------------------------------------------------------------
// Auth methods (user_auth_methods table)
// ---------------------------------------------------------------------------

/// Get an auth method for a user by type.
pub async fn get_auth_method(
    pool: &DbPool,
    user_id: &str,
    auth_type: &str,
) -> trakkt_core::Result<Option<UserAuthMethod>> {
    let is_pg = pool.is_postgres();
    let bt = sql_compat::bool_true(is_pg);
    let sql = format!(
        "SELECT * FROM user_auth_methods \
         WHERE user_id = $1 AND auth_type = $2 AND active = {bt}"
    );
    let method = trakkt_core::db_fetch_optional!(pool, UserAuthMethod, &sql, user_id, auth_type)?;
    Ok(method)
}

/// Upsert an auth method (insert or update auth_data).
///
/// Uses ON CONFLICT with the unique constraint on (user_id, auth_type).
///
/// Postgres receives `&serde_json::Value` directly so sqlx binds it as `jsonb`,
/// preserving type safety.  SQLite receives a serialized JSON string.
pub async fn upsert_auth_method(
    pool: &DbPool,
    user_id: &str,
    auth_type: &str,
    auth_data: &serde_json::Value,
) -> trakkt_core::Result<()> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let bt = sql_compat::bool_true(is_pg);
    let sql = format!(
        "INSERT INTO user_auth_methods (user_id, auth_type, auth_data, active) \
         VALUES ($1, $2, $3, {bt}) \
         ON CONFLICT (user_id, auth_type) \
         DO UPDATE SET auth_data = $3, last_used = {now}, active = {bt}"
    );

    match pool {
        DbPool::Postgres(pg) => {
            sqlx::query(&sql)
                .bind(user_id)
                .bind(auth_type)
                .bind(auth_data)
                .execute(pg)
                .await
                .map_err(|e| trakkt_core::Error::Internal(format!("upsert_auth_method: {e}")))?;
        }
        DbPool::Sqlite(sq) => {
            let auth_data_str = serde_json::to_string(auth_data)
                .map_err(|e| trakkt_core::Error::Internal(format!("JSON serialization failed: {e}")))?;
            sqlx::query(&sql)
                .bind(user_id)
                .bind(auth_type)
                .bind(&auth_data_str)
                .execute(sq)
                .await
                .map_err(|e| trakkt_core::Error::Internal(format!("upsert_auth_method: {e}")))?;
        }
    }
    Ok(())
}

/// Update the last_used timestamp on an auth method.
pub async fn touch_auth_method(
    pool: &DbPool,
    user_id: &str,
    auth_type: &str,
) -> trakkt_core::Result<()> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let bt = sql_compat::bool_true(is_pg);
    let sql = format!(
        "UPDATE user_auth_methods SET last_used = {now} \
         WHERE user_id = $1 AND auth_type = $2 AND active = {bt}"
    );
    trakkt_core::db_execute!(pool, &sql, user_id, auth_type)?;
    Ok(())
}

/// Check if a user has TOTP (2FA) enabled.
pub async fn has_totp_enabled(pool: &DbPool, user_id: &str) -> trakkt_core::Result<bool> {
    let is_pg = pool.is_postgres();
    let bt = sql_compat::bool_true(is_pg);
    let sql = format!(
        "SELECT COUNT(*) as count FROM user_auth_methods \
         WHERE user_id = $1 AND auth_type = 'totp' AND active = {bt}"
    );
    let count: i64 = trakkt_core::db_fetch_scalar!(pool, i64, &sql, user_id)?;
    Ok(count > 0)
}

/// Remove an auth method (set active = false).
pub async fn remove_auth_method(
    pool: &DbPool,
    user_id: &str,
    auth_type: &str,
) -> trakkt_core::Result<bool> {
    let is_pg = pool.is_postgres();
    let bf = sql_compat::bool_false(is_pg);
    let bt = sql_compat::bool_true(is_pg);
    let sql = format!(
        "UPDATE user_auth_methods SET active = {bf} \
         WHERE user_id = $1 AND auth_type = $2 AND active = {bt}"
    );
    let result = trakkt_core::db_execute!(pool, &sql, user_id, auth_type)?;
    Ok(result.rows_affected() > 0)
}

// ---------------------------------------------------------------------------
// Passkey-specific user lookups
// ---------------------------------------------------------------------------

/// Find a user by a WebAuthn credential_id (searches all webauthn auth methods).
///
/// This scans the `auth_data->'credentials'` JSON for a matching key.
/// Postgres uses the `?` jsonb operator; SQLite uses json_each to check keys.
pub async fn find_user_by_credential_id(
    pool: &DbPool,
    credential_id: &str,
) -> trakkt_core::Result<Option<User>> {
    let is_pg = pool.is_postgres();
    let bt = sql_compat::bool_true(is_pg);
    let sql = if is_pg {
        format!(
            "SELECT u.* FROM users u \
             JOIN user_auth_methods am ON u.user_id = am.user_id \
             WHERE am.auth_type = 'webauthn' \
               AND am.active = {bt} \
               AND (am.auth_data->'credentials')::jsonb ? $1"
        )
    } else {
        format!(
            "SELECT u.* FROM users u \
             JOIN user_auth_methods am ON u.user_id = am.user_id \
             WHERE am.auth_type = 'webauthn' \
               AND am.active = {bt} \
               AND $1 IN (SELECT key FROM json_each(json_extract(am.auth_data, '$.credentials')))"
        )
    };
    let user = trakkt_core::db_fetch_optional!(pool, User, &sql, credential_id)?;
    Ok(user)
}

// ---------------------------------------------------------------------------
// Passkey credential management (stored in auth_data JSON)
// ---------------------------------------------------------------------------

/// Add a passkey credential to a user's webauthn auth method.
///
/// Creates the auth method if it doesn't exist. Stores credential in the
/// `auth_data.credentials` JSON map keyed by credential_id.
///
/// `passkey_json` is the serialized webauthn-rs `Passkey` for direct Rust use.
/// `public_key_b64` is the base64-encoded public key for Python compatibility.
pub async fn add_passkey_to_user(
    pool: &DbPool,
    user_id: &str,
    credential_id: &str,
    public_key_b64: &str,
    sign_count: u32,
    device_name: &str,
    passkey_json: &serde_json::Value,
) -> trakkt_core::Result<()> {
    let now = chrono::Utc::now().to_rfc3339();

    let credential_entry = serde_json::json!({
        "public_key": public_key_b64,
        "sign_count": sign_count,
        "device_name": device_name,
        "created_at": now,
        "last_used": null,
        "passkey": passkey_json,
    });

    // Try to get existing webauthn auth method
    let existing = get_auth_method(pool, user_id, "webauthn").await?;

    match existing {
        Some(method) => {
            let mut auth_data = method.auth_data.clone();
            let credentials = auth_data
                .as_object_mut()
                .and_then(|o| o.get_mut("credentials"))
                .and_then(|c| c.as_object_mut());

            match credentials {
                Some(creds) => {
                    creds.insert(credential_id.to_string(), credential_entry);
                }
                None => {
                    let mut creds = serde_json::Map::new();
                    creds.insert(credential_id.to_string(), credential_entry);
                    auth_data["credentials"] = serde_json::Value::Object(creds);
                }
            }

            upsert_auth_method(pool, user_id, "webauthn", &auth_data).await?;
        }
        None => {
            let auth_data = serde_json::json!({
                "credentials": {
                    credential_id: credential_entry,
                },
                "created_at": now,
            });
            upsert_auth_method(pool, user_id, "webauthn", &auth_data).await?;
        }
    }

    Ok(())
}

/// Get all passkey credentials for a user as a map of credential_id -> data.
pub async fn get_passkey_credentials(
    pool: &DbPool,
    user_id: &str,
) -> trakkt_core::Result<serde_json::Map<String, serde_json::Value>> {
    let method = get_auth_method(pool, user_id, "webauthn").await?;

    match method {
        Some(m) => {
            let creds = m.auth_data
                .get("credentials")
                .and_then(|c| c.as_object())
                .cloned()
                .unwrap_or_default();
            Ok(creds)
        }
        None => Ok(serde_json::Map::new()),
    }
}

/// Update a credential's sign_count and last_used after successful authentication.
pub async fn update_credential_usage(
    pool: &DbPool,
    user_id: &str,
    credential_id: &str,
    new_sign_count: u32,
    updated_passkey_json: &serde_json::Value,
) -> trakkt_core::Result<bool> {
    let method = get_auth_method(pool, user_id, "webauthn").await?;

    let Some(method) = method else {
        return Ok(false);
    };

    let mut auth_data = method.auth_data.clone();
    let credentials = auth_data
        .as_object_mut()
        .and_then(|o| o.get_mut("credentials"))
        .and_then(|c| c.as_object_mut());

    let Some(creds) = credentials else {
        return Ok(false);
    };

    let Some(cred) = creds.get_mut(credential_id).and_then(|c| c.as_object_mut()) else {
        return Ok(false);
    };

    cred.insert("sign_count".to_string(), serde_json::json!(new_sign_count));
    cred.insert("last_used".to_string(), serde_json::json!(chrono::Utc::now().to_rfc3339()));
    cred.insert("passkey".to_string(), updated_passkey_json.clone());

    upsert_auth_method(pool, user_id, "webauthn", &auth_data).await?;

    // Also touch the auth method last_used
    touch_auth_method(pool, user_id, "webauthn").await?;

    Ok(true)
}

/// Delete a passkey credential from a user's webauthn auth method.
///
/// Returns false if credential not found or would be the last passkey.
pub async fn delete_passkey_from_user(
    pool: &DbPool,
    user_id: &str,
    credential_id: &str,
) -> trakkt_core::Result<Option<&'static str>> {
    let method = get_auth_method(pool, user_id, "webauthn").await?;

    let Some(method) = method else {
        return Ok(Some("Passkey not found"));
    };

    let mut auth_data = method.auth_data.clone();
    let credentials = auth_data
        .as_object_mut()
        .and_then(|o| o.get_mut("credentials"))
        .and_then(|c| c.as_object_mut());

    let Some(creds) = credentials else {
        return Ok(Some("Passkey not found"));
    };

    if !creds.contains_key(credential_id) {
        return Ok(Some("Passkey not found"));
    }

    if creds.len() <= 1 {
        return Ok(Some("Cannot delete your only passkey. Add another passkey first."));
    }

    creds.remove(credential_id);
    upsert_auth_method(pool, user_id, "webauthn", &auth_data).await?;

    Ok(None)
}

/// Update the device name for a passkey credential.
///
/// Returns an error message if credential not found or validation fails.
pub async fn update_passkey_device_name(
    pool: &DbPool,
    user_id: &str,
    credential_id: &str,
    new_device_name: &str,
) -> trakkt_core::Result<bool> {
    let method = get_auth_method(pool, user_id, "webauthn").await?;

    let Some(method) = method else {
        return Ok(false);
    };

    let mut auth_data = method.auth_data.clone();
    let credentials = auth_data
        .as_object_mut()
        .and_then(|o| o.get_mut("credentials"))
        .and_then(|c| c.as_object_mut());

    let Some(creds) = credentials else {
        return Ok(false);
    };

    let Some(cred) = creds.get_mut(credential_id).and_then(|c| c.as_object_mut()) else {
        return Ok(false);
    };

    cred.insert("device_name".to_string(), serde_json::json!(new_device_name));
    upsert_auth_method(pool, user_id, "webauthn", &auth_data).await?;

    Ok(true)
}

/// Update extra_metadata JSON field for a user (merge semantics).
///
/// Postgres: uses `jsonb || jsonb` merge operator.
/// SQLite: uses `json_patch()` for merge semantics.
pub async fn update_extra_metadata(
    pool: &DbPool,
    user_id: &str,
    metadata: &serde_json::Value,
) -> trakkt_core::Result<bool> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let metadata_str = serde_json::to_string(metadata)
        .map_err(|e| trakkt_core::Error::Internal(format!("JSON serialization failed: {e}")))?;

    let sql = if is_pg {
        format!(
            "UPDATE users SET \
             extra_metadata = (COALESCE(extra_metadata::jsonb, '{{}}'::jsonb) || $1::jsonb)::json, \
             updated_at = {now} \
             WHERE user_id = $2"
        )
    } else {
        format!(
            "UPDATE users SET \
             extra_metadata = json_patch(COALESCE(extra_metadata, '{{}}'), $1), \
             updated_at = {now} \
             WHERE user_id = $2"
        )
    };
    let result = trakkt_core::db_execute!(pool, &sql, &metadata_str, user_id)?;
    Ok(result.rows_affected() > 0)
}


// ---------------------------------------------------------------------------
// API tokens (Phase 4B — user endpoints)
// ---------------------------------------------------------------------------

/// Generate a token_id matching Python's format: `"tok-{uuid4()}"`.
fn generate_token_id() -> String {
    format!("tok-{}", uuid::Uuid::new_v4())
}

/// Create an API token. Returns `(token_id, token_plaintext)`.
///
/// The raw token is format `trakkt-{random_hex_32}`.
/// Only the SHA-256 hash is stored — the plaintext is returned once.
pub async fn create_api_token(
    pool: &DbPool,
    user_id: &str,
    name: &str,
    workspace_id: &str,
    scopes: &[String],
    expires_days: Option<i32>,
    created_by: &str,
) -> trakkt_core::Result<(String, String)> {
    let token_id = generate_token_id();
    let random_bytes: [u8; 32] = rand::rng().random();
    let token_plaintext = format!("trakkt-{}", format_hex(&random_bytes));

    let mut hasher = Sha256::new();
    hasher.update(token_plaintext.as_bytes());
    let token_hash = format!("{:x}", hasher.finalize());

    let expires_at = expires_days.map(|days| {
        chrono::Utc::now() + chrono::Duration::days(days as i64)
    });

    // Store the first 12 chars as a recognizable prefix (e.g. "trakkt-abcd...")
    let token_prefix = token_plaintext.get(..12).unwrap_or(&token_plaintext).to_string();

    let scopes_json = serde_json::to_string(scopes)
        .map_err(|e| trakkt_core::Error::Internal(format!("JSON serialization failed: {e}")))?;

    let is_pg = pool.is_postgres();
    let bt = sql_compat::bool_true(is_pg);
    let sql = format!(
        "INSERT INTO api_tokens (token_id, user_id, name, token_hash, active, expires_at, created_by, workspace_id, token_prefix, scopes) \
         VALUES ($1, $2, $3, $4, {bt}, $5, $6, $7, $8, $9)"
    );
    trakkt_core::db_execute!(
        pool, &sql,
        &token_id, user_id, name, &token_hash, &expires_at, created_by, workspace_id, &token_prefix, &scopes_json
    )?;

    Ok((token_id, token_plaintext))
}

/// Format bytes as a lowercase hex string.
fn format_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Get API tokens for a user (active and revoked).
pub async fn get_user_api_tokens(
    pool: &DbPool,
    user_id: &str,
) -> trakkt_core::Result<Vec<ApiToken>> {
    let tokens = trakkt_core::db_fetch_all!(
        pool, ApiToken,
        "SELECT * FROM api_tokens WHERE user_id = $1 ORDER BY created_at DESC",
        user_id
    )?;
    Ok(tokens)
}

/// Revoke an API token (set active = false, record revoked_by).
pub async fn revoke_api_token(
    pool: &DbPool,
    token_id: &str,
    revoked_by: &str,
) -> trakkt_core::Result<bool> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let bf = sql_compat::bool_false(is_pg);
    let bt = sql_compat::bool_true(is_pg);
    let sql = format!(
        "UPDATE api_tokens SET active = {bf}, revoked_at = {now}, revoked_by = $1 \
         WHERE token_id = $2 AND active = {bt}"
    );
    let result = trakkt_core::db_execute!(pool, &sql, revoked_by, token_id)?;
    Ok(result.rows_affected() > 0)
}

// ---------------------------------------------------------------------------
// Admin user management (Phase 4B — user endpoints)
// ---------------------------------------------------------------------------

/// List all users (admin).
pub async fn list_all_users(pool: &DbPool) -> trakkt_core::Result<Vec<User>> {
    let users = trakkt_core::db_fetch_all!(
        pool, User,
        "SELECT * FROM users ORDER BY created_at DESC"
    )?;
    Ok(users)
}

/// Admin: create a user with specified roles (no password).
///
/// The admin creates the account; the user sets their password later.
/// This wraps `create_user` and sets roles via `extra_metadata`.
pub async fn admin_create_user(
    pool: &DbPool,
    email: &str,
    name: &str,
    roles: &[String],
) -> trakkt_core::Result<User> {
    // Create the user (verified = false by default for admin-created users
    // actually the Python sets require_verification=False which means verified=true)
    let user = create_user(pool, email, Some(name), true).await?;

    // Set roles in extra_metadata
    let metadata = serde_json::json!({ "roles": roles });
    update_extra_metadata(pool, &user.user_id, &metadata).await?;

    // Re-fetch to get updated extra_metadata
    get_user_by_id(pool, &user.user_id)
        .await?
        .ok_or_else(|| trakkt_core::Error::Internal("User created but not found".into()))
}

/// Admin: update user fields (name, email, active status).
///
/// Only updates provided fields (None = no change).
pub async fn admin_update_user(
    pool: &DbPool,
    user_id: &str,
    name: Option<&str>,
    active: Option<bool>,
    roles: Option<&[String]>,
) -> trakkt_core::Result<bool> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);

    // Update name if provided
    if let Some(name) = name {
        let sql = format!(
            "UPDATE users SET name = $1, updated_at = {now} WHERE user_id = $2"
        );
        trakkt_core::db_execute!(pool, &sql, name, user_id)?;
    }

    // Update active status if provided
    if let Some(active) = active {
        let sql = format!(
            "UPDATE users SET active = $1, updated_at = {now} WHERE user_id = $2"
        );
        trakkt_core::db_execute!(pool, &sql, active, user_id)?;
    }

    // Update roles if provided
    if let Some(roles) = roles {
        let metadata = serde_json::json!({ "roles": roles });
        update_extra_metadata(pool, user_id, &metadata).await?;
    }

    Ok(true)
}

/// Delete a user from the database.
pub async fn delete_user(pool: &DbPool, user_id: &str) -> trakkt_core::Result<bool> {
    let result = trakkt_core::db_execute!(
        pool, "DELETE FROM users WHERE user_id = $1", user_id
    )?;
    Ok(result.rows_affected() > 0)
}

/// Get the first active user in the database (for personal mode fallback).
pub async fn get_first_user(pool: &DbPool) -> trakkt_core::Result<Option<User>> {
    let user = trakkt_core::db_fetch_optional!(
        pool, User,
        "SELECT * FROM users ORDER BY created_at ASC LIMIT 1"
    )?;
    Ok(user)
}

/// Get the first workspace a user belongs to (for personal mode fallback).
pub async fn get_first_workspace_for_user(
    pool: &DbPool,
    user_id: &str,
) -> trakkt_core::Result<Option<Workspace>> {
    let ws = trakkt_core::db_fetch_optional!(
        pool, Workspace,
        "SELECT w.* FROM workspaces w \
         JOIN workspace_users wu ON wu.workspace_id = w.workspace_id \
         WHERE wu.user_id = $1 \
         ORDER BY w.created_at ASC LIMIT 1",
        user_id
    )?;
    Ok(ws)
}

