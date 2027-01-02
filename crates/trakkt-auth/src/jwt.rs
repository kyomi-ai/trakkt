// SPDX-License-Identifier: AGPL-3.0-or-later

//! JWT token creation and validation.
//!
//! Wire-compatible with the Python backend — same secret, same claims shape.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{Duration, Utc};
use jsonwebtoken::{DecodingKey, EncodingKey, Header, TokenData, Validation, errors::ErrorKind};
use rand::Rng;
use serde::{Deserialize, Serialize};

/// Claims embedded in every JWT access token.
///
/// Must match the Python backend's JWT payload exactly for cross-service
/// compatibility during the migration.
///
/// Standard claims: `sub`, `exp`, `iat`, `jti`.
///
/// Python also puts `user_id`, `email`, `name`, `roles`, and workspace
/// context into the JWT. The `extra` field captures these so Rust can
/// decode Python-created tokens without losing data.
///
/// Note: Python's refresh tokens are opaque strings (`rt_<base64url>`), NOT JWTs.
#[derive(Debug, Serialize, Deserialize)]
pub struct Claims {
    /// Subject — the user's UUID.
    pub sub: String,
    /// Expiry (Unix timestamp).
    pub exp: i64,
    /// Issued-at (Unix timestamp).
    pub iat: i64,
    /// JWT ID — unique per token, used for revocation tracking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jti: Option<String>,
    /// Extra fields from the Python backend (user_id, email, name, roles, etc.).
    ///
    /// Rust-created tokens won't include these, but Python-created tokens will.
    /// Captured here for wire compatibility during the migration period.
    #[serde(flatten)]
    pub extra: std::collections::HashMap<String, serde_json::Value>,
}

/// The claim that names what a website token is for.
const TOKEN_USE: &str = "token_use";
const TOKEN_USE_WEB: &str = "web";
const TOKEN_USE_LIVE: &str = "live";
/// The claim that names the connected app a token was issued to.
const CLIENT_NAME: &str = "client_name";

/// What an access token is for. Every place that takes a token says which of
/// these it accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    /// A person signed in to the website.
    WebSession,
    /// An app the person connected, for the MCP tools and the REST API.
    ConnectedApp { client_name: String },
    /// Opens the website's live connections.
    LiveConnection,
}

impl Claims {
    /// What the token is for, or `None` when its claims do not say exactly one
    /// thing.
    pub fn kind(&self) -> Option<TokenKind> {
        match (self.extra.get(TOKEN_USE), self.extra.get(CLIENT_NAME)) {
            (Some(token_use), None) => match token_use.as_str()? {
                TOKEN_USE_WEB => Some(TokenKind::WebSession),
                TOKEN_USE_LIVE => Some(TokenKind::LiveConnection),
                _ => None,
            },
            (None, Some(client_name)) => Some(TokenKind::ConnectedApp {
                client_name: client_name.as_str()?.to_owned(),
            }),
            _ => None,
        }
    }
}

/// Create a JWT access token of the given kind, with extra claims.
///
/// The `extra` map should contain: `user_id`, `email`, `name`, `roles`,
/// and optionally `workspace_id`, `workspace_roles`, etc. The claims that say
/// what the token is for come from `kind` alone.
pub fn create_access_token_str(
    sub: &str,
    secret: &str,
    expires_minutes: i64,
    kind: TokenKind,
    mut extra: std::collections::HashMap<String, serde_json::Value>,
) -> trakkt_core::Result<String> {
    extra.remove(TOKEN_USE);
    extra.remove(CLIENT_NAME);
    let (claim, value) = match kind {
        TokenKind::WebSession => (TOKEN_USE, TOKEN_USE_WEB.to_owned()),
        TokenKind::LiveConnection => (TOKEN_USE, TOKEN_USE_LIVE.to_owned()),
        TokenKind::ConnectedApp { client_name } => (CLIENT_NAME, client_name),
    };
    extra.insert(claim.into(), value.into());

    let now = Utc::now();
    let jti = generate_jti();
    let claims = Claims {
        sub: sub.to_string(),
        iat: now.timestamp(),
        exp: (now + Duration::minutes(expires_minutes)).timestamp(),
        jti: Some(jti),
        extra,
    };

    jsonwebtoken::encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .map_err(|e| trakkt_core::Error::Internal(format!("jwt encode: {e}")))
}

/// Validate a token that must be a website session.
pub fn validate_web_session(token: &str, secret: &str) -> trakkt_core::Result<TokenData<Claims>> {
    let data = validate_token(token, secret)?;
    match data.claims.kind() {
        Some(TokenKind::WebSession) => Ok(data),
        _ => Err(trakkt_core::Error::Unauthorized("not a web session".into())),
    }
}

/// Create an opaque refresh token.
///
/// Refresh tokens are NOT JWTs — they are opaque strings with a prefix
/// for identification, matching Python's `f"rt_{secrets.token_urlsafe(32)}"`.
pub fn create_refresh_token() -> String {
    let prefix = &trakkt_core::constants::get().jwt.refresh_token_prefix;
    let random_bytes: [u8; 32] = rand::rng().random();
    let encoded = URL_SAFE_NO_PAD.encode(random_bytes);
    format!("{prefix}{encoded}")
}

/// Generate a JWT ID (jti) matching Python's `secrets.token_urlsafe(16)`.
fn generate_jti() -> String {
    let random_bytes: [u8; 16] = rand::rng().random();
    URL_SAFE_NO_PAD.encode(random_bytes)
}

/// Validate a token and return its claims.
///
/// Returns specific error messages for different failure modes:
/// - Expired tokens → "token expired"
/// - Malformed tokens → "malformed token: ..."
/// - Wrong signature → "invalid token signature"
/// - Missing required claims → "token missing required claims: ..."
pub fn validate_token(token: &str, secret: &str) -> trakkt_core::Result<TokenData<Claims>> {
    let mut validation = Validation::default();
    validation.validate_exp = true;

    jsonwebtoken::decode::<Claims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &validation,
    )
    .map_err(|e| {
        let message = match e.kind() {
            ErrorKind::ExpiredSignature => "token expired".to_string(),
            ErrorKind::InvalidSignature => "invalid token signature".to_string(),
            ErrorKind::InvalidToken => format!("malformed token: {e}"),
            ErrorKind::Base64(_) => format!("malformed token: {e}"),
            ErrorKind::Json(json_err) => format!("malformed token payload: {json_err}"),
            ErrorKind::MissingRequiredClaim(claim) => {
                format!("token missing required claim: {claim}")
            }
            _ => format!("invalid token: {e}"),
        };
        trakkt_core::Error::Unauthorized(message)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn create_access_token(
        user_id: Uuid,
        secret: &str,
        expires_minutes: i64,
    ) -> trakkt_core::Result<String> {
        create_access_token_str(
            &user_id.to_string(),
            secret,
            expires_minutes,
            TokenKind::WebSession,
            Default::default(),
        )
    }

    fn kind_of(claims: serde_json::Value) -> Option<TokenKind> {
        let mut claims = claims;
        claims["sub"] = "user".into();
        claims["exp"] = 0.into();
        claims["iat"] = 0.into();
        serde_json::from_value::<Claims>(claims)
            .expect("claims")
            .kind()
    }

    #[test]
    fn kind_is_read_from_the_claim_that_names_it() {
        use serde_json::json;
        assert_eq!(kind_of(json!({"token_use": "web"})), Some(TokenKind::WebSession));
        assert_eq!(kind_of(json!({"token_use": "live"})), Some(TokenKind::LiveConnection));
        assert_eq!(
            kind_of(json!({"client_name": "Editor"})),
            Some(TokenKind::ConnectedApp { client_name: "Editor".into() })
        );
    }

    #[test]
    fn claims_that_do_not_say_exactly_one_thing_have_no_kind() {
        use serde_json::json;
        for claims in [
            json!({}),
            json!({"email": "user@example.test"}),
            json!({"token_use": "other"}),
            json!({"token_use": 1}),
            json!({"token_use": null}),
            json!({"client_name": 1}),
            json!({"token_use": "web", "client_name": "Editor"}),
            json!({"token_use": "live", "client_name": "Editor"}),
        ] {
            assert_eq!(kind_of(claims.clone()), None, "{claims}");
        }
    }

    #[test]
    fn the_kind_asked_for_is_the_kind_minted() {
        let extra = std::collections::HashMap::from([
            ("client_name".to_owned(), serde_json::json!("Editor")),
            ("token_use".to_owned(), serde_json::json!("live")),
        ]);
        let token = create_access_token_str("user", "secret", 5, TokenKind::WebSession, extra)
            .expect("mint");
        let data = validate_web_session(&token, "secret").expect("a web session");
        assert_eq!(data.claims.kind(), Some(TokenKind::WebSession));
    }

    #[test]
    fn roundtrip_access_token() {
        let secret = "test-secret-key";
        let user_id = Uuid::new_v4();

        let token = create_access_token(user_id, secret, 15).expect("minting a 15-minute access token");
        let decoded = validate_token(&token, secret).expect("validating a freshly minted token against its own secret");

        assert_eq!(decoded.claims.sub, user_id.to_string());
        assert!(decoded.claims.jti.is_some(), "access tokens must have jti");
        assert_eq!(decoded.claims.extra.len(), 1, "only the claim naming the kind");
    }

    #[test]
    fn refresh_token_is_opaque() {
        // Load constants (disk if available, embedded fallback otherwise).
        // Idempotent — repeat calls are a no-op via OnceLock.
        let _ = trakkt_core::constants::load_with_fallback();

        let token = create_refresh_token();
        assert!(token.starts_with("rt_"), "refresh token must start with rt_ prefix");
        assert!(token.len() >= 40, "refresh token must be at least 40 chars");
    }

    #[test]
    fn wrong_secret_rejects() {
        let user_id = Uuid::new_v4();
        let token = create_access_token(user_id, "secret-a", 15)
            .expect("minting a token signed with secret-a before validating it against secret-b");
        let result = validate_token(&token, "secret-b");
        assert!(result.is_err());
        // Should specifically identify signature mismatch
        let err_msg = format!(
            "{}",
            result.expect_err("validating a secret-a token against secret-b must be rejected")
        );
        assert!(
            err_msg.contains("invalid token signature"),
            "expected signature error, got: {err_msg}"
        );
    }

    #[test]
    fn expired_token_rejected_with_specific_error() {
        let secret = "test-secret-key";
        let user_id = Uuid::new_v4();

        // Create a token that expired 5 minutes ago (well past the default
        // 60-second leeway that jsonwebtoken allows).
        let token = create_access_token(user_id, secret, -5)
            .expect("minting a token with a negative TTL so it is already expired");
        let result = validate_token(&token, secret);

        assert!(result.is_err());
        let err_msg = format!(
            "{}",
            result.expect_err("validating a token that expired 5 minutes ago must be rejected")
        );
        assert!(
            err_msg.contains("token expired"),
            "expected 'token expired' error, got: {err_msg}"
        );
    }

    #[test]
    fn malformed_token_rejected() {
        let result = validate_token("not-a-jwt", "secret");
        assert!(result.is_err());
        let err_msg = format!(
            "{}",
            result.expect_err("validating a string that is not JWT-shaped must be rejected")
        );
        assert!(
            err_msg.contains("malformed token") || err_msg.contains("invalid token"),
            "expected malformed/invalid error, got: {err_msg}"
        );
    }

    #[test]
    fn empty_token_rejected() {
        let result = validate_token("", "secret");
        assert!(result.is_err());
    }

    #[test]
    fn decode_python_shaped_jwt_with_extra_fields() {
        // Simulate a JWT created by the Python backend which includes
        // extra fields: user_id, email, name, roles.
        let secret = "test-secret-key";

        // Build a Python-shaped payload manually
        let now = Utc::now();
        let mut payload = serde_json::Map::new();
        payload.insert("sub".into(), serde_json::json!("550e8400-e29b-41d4-a716-446655440000"));
        payload.insert("exp".into(), serde_json::json!((now + Duration::minutes(15)).timestamp()));
        payload.insert("iat".into(), serde_json::json!(now.timestamp()));
        payload.insert("jti".into(), serde_json::json!("abc123def456"));
        // Extra fields that Python includes
        payload.insert("user_id".into(), serde_json::json!("550e8400-e29b-41d4-a716-446655440000"));
        payload.insert("email".into(), serde_json::json!("user@example.com"));
        payload.insert("name".into(), serde_json::json!("Test User"));
        payload.insert("roles".into(), serde_json::json!(["admin"]));
        payload.insert("workspace_id".into(), serde_json::json!("ws-123"));

        let token = jsonwebtoken::encode(
            &Header::default(),
            &payload,
            &EncodingKey::from_secret(secret.as_bytes()),
        )
        .expect("encoding a Python-shaped claims map into a JWT");

        // Rust should decode this successfully and preserve extra fields
        let decoded = validate_token(&token, secret)
            .expect("validating a Python-shaped JWT carrying extra claims Rust does not model");
        assert_eq!(decoded.claims.sub, "550e8400-e29b-41d4-a716-446655440000");
        assert_eq!(decoded.claims.jti, Some("abc123def456".to_string()));

        // Extra fields are captured
        assert_eq!(
            decoded.claims.extra.get("email"),
            Some(&serde_json::json!("user@example.com"))
        );
        assert_eq!(
            decoded.claims.extra.get("name"),
            Some(&serde_json::json!("Test User"))
        );
        assert_eq!(
            decoded.claims.extra.get("roles"),
            Some(&serde_json::json!(["admin"]))
        );
        assert_eq!(
            decoded.claims.extra.get("workspace_id"),
            Some(&serde_json::json!("ws-123"))
        );
        assert_eq!(
            decoded.claims.extra.get("user_id"),
            Some(&serde_json::json!("550e8400-e29b-41d4-a716-446655440000"))
        );
    }

    #[test]
    fn jti_is_unique_per_token() {
        let secret = "test-secret-key";
        let user_id = Uuid::new_v4();

        let token1 = create_access_token(user_id, secret, 15).expect("minting the first access token for this user");
        let token2 = create_access_token(user_id, secret, 15).expect("minting the second access token for this user");

        let decoded1 = validate_token(&token1, secret).expect("validating the first token to read back its jti");
        let decoded2 = validate_token(&token2, secret).expect("validating the second token to read back its jti");

        assert_ne!(
            decoded1.claims.jti, decoded2.claims.jti,
            "each token must have a unique jti"
        );
    }

    #[test]
    fn refresh_tokens_are_unique() {
        // Load constants (disk if available, embedded fallback otherwise).
        let _ = trakkt_core::constants::load_with_fallback();

        let token1 = create_refresh_token();
        let token2 = create_refresh_token();
        assert_ne!(token1, token2, "refresh tokens must be unique");
    }
}
