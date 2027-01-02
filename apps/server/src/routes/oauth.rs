// SPDX-License-Identifier: AGPL-3.0-or-later

//! OAuth 2.0 endpoints for MCP client authentication.
//!
//! Implements:
//! - RFC 8414: OAuth 2.0 Authorization Server Metadata (`.well-known/oauth-authorization-server`)
//! - RFC 9728: OAuth 2.0 Protected Resource Metadata (`.well-known/oauth-protected-resource`)
//! - OpenID Connect Discovery (`.well-known/openid-configuration`)
//! - RFC 7591: Dynamic Client Registration (`/api/v1/oauth/register`)
//! - OAuth 2.0 Authorization Code Flow (`/api/v1/oauth/authorize`, `/api/v1/oauth/token`)
//! - RFC 9207: the `iss` parameter on every authorization response
//!
//! A code is issued when the signed-in user allows the app on the approval
//! page (see [`consent`]).
//!
//! All token creation reuses `trakkt_auth::jwt`, `trakkt_auth::token_service`, and
//! `trakkt_auth::redis_ops` — no credential logic is duplicated.

use std::net::{IpAddr, SocketAddr};

use axum::{
    Form, Json, Router,
    extract::{ConnectInfo, Extension, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use chrono::{Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use trakkt_auth::{jwt, redis_ops, token_service, user_service};
use url::form_urlencoded;

mod consent;

use consent::{Approver, AuthorizationRequest, Decision, DecisionForm, Visitor};

use crate::state::AppState;
use trakkt_core::Config;

/// Keep handler errors small while preserving their complete HTTP responses.
struct OAuthError(Box<Response>);

impl From<Response> for OAuthError {
    fn from(response: Response) -> Self {
        Self(Box::new(response))
    }
}

impl IntoResponse for OAuthError {
    fn into_response(self) -> Response {
        *self.0
    }
}

// ===========================================================================
// Well-known discovery routes (mounted at root level, no /api/v1 prefix)
// ===========================================================================

/// Build the well-known discovery router (mounted at root, not under /api/v1).
pub fn well_known_routes() -> Router<AppState> {
    Router::new()
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth_authorization_server_metadata),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            get(oauth_protected_resource_metadata),
        )
        .route(
            "/.well-known/oauth-protected-resource/{*path}",
            get(oauth_protected_resource_metadata_with_path),
        )
        .route(
            "/.well-known/openid-configuration",
            get(openid_configuration),
        )
}

/// Build the OAuth action router (mounted under /api/v1/oauth).
pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/authorize",
            get(oauth_authorize).post(oauth_authorize_decision),
        )
        .route("/authorize/continue", get(oauth_authorize_continue))
        .route("/token", post(oauth_token))
        .route("/register", post(register_client))
}

// ===========================================================================
// Shared helpers
// ===========================================================================

/// The server's public origin as this client sees it (X-Forwarded-Proto + Host).
///
/// The 401 challenge, the protected resource, the issuer and the `iss` of
/// authorization responses are all built from it: strict clients compare them
/// exactly.
///
/// When behind nginx/proxy, the client's actual URL may differ from `config.base_url`.
/// MCP clients (Cursor) validate that the protected resource URL matches
/// the URL they connected to, so we must return the URL as seen by the client.
pub(crate) fn public_base_url(headers: &HeaderMap, config: &Config) -> String {
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("http");
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_else(|| {
            config
                .base_url
                .trim_start_matches("https://")
                .trim_start_matches("http://")
        });
    format!("{scheme}://{host}")
}

/// Standard OAuth metadata shared by multiple discovery endpoints.
fn oauth_metadata(base: &str) -> serde_json::Value {
    json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/api/v1/oauth/authorize"),
        "token_endpoint": format!("{base}/api/v1/oauth/token"),
        "registration_endpoint": format!("{base}/api/v1/oauth/register"),
        "scopes_supported": ["mcp"],
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "token_endpoint_auth_methods_supported": ["none"],
        "code_challenge_methods_supported": ["S256"],
        "authorization_response_iss_parameter_supported": true,
    })
}

// ===========================================================================
// Discovery endpoints
// ===========================================================================

/// `GET /.well-known/oauth-authorization-server` — RFC 8414.
///
/// Returns 404 in personal mode — no OAuth needed for single-user desktop app.
/// MCP clients interpret missing discovery as "no auth required" and connect directly.
async fn oauth_authorization_server_metadata(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    if state.config.is_personal() {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(Json(oauth_metadata(&public_base_url(
        &headers,
        &state.config,
    ))))
}

/// `GET /.well-known/oauth-protected-resource` — RFC 9728.
///
/// Returns 404 in personal mode — no OAuth needed for single-user desktop app.
async fn oauth_protected_resource_metadata(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    if state.config.is_personal() {
        return Err(StatusCode::NOT_FOUND);
    }
    let base = public_base_url(&headers, &state.config);
    Ok(Json(json!({
        "resource": base,
        "authorization_servers": [base],
        "scopes_supported": ["mcp"],
        "bearer_methods_supported": ["header"],
    })))
}

/// `GET /.well-known/oauth-protected-resource/{*path}` — RFC 9728 with resource path.
///
/// Returns 404 in personal mode — no OAuth needed for single-user desktop app.
async fn oauth_protected_resource_metadata_with_path(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(path): Path<String>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    if state.config.is_personal() {
        return Err(StatusCode::NOT_FOUND);
    }
    let base = public_base_url(&headers, &state.config);
    Ok(Json(json!({
        "resource": format!("{base}/{path}"),
        "authorization_servers": [base],
        "scopes_supported": ["mcp"],
        "bearer_methods_supported": ["header"],
    })))
}

/// `GET /.well-known/openid-configuration` — OpenID Connect Discovery.
///
/// Returns 404 in personal mode — no OAuth needed for single-user desktop app.
async fn openid_configuration(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    if state.config.is_personal() {
        return Err(StatusCode::NOT_FOUND);
    }
    let mut meta = oauth_metadata(&public_base_url(&headers, &state.config));
    if let Some(obj) = meta.as_object_mut() {
        obj.insert("subject_types_supported".into(), json!(["public"]));
    }
    Ok(Json(meta))
}

// ===========================================================================
// MCP-relative discovery (mounted inside the /mcp router)
// ===========================================================================

/// `GET /mcp/.well-known/openid-configuration` — OAuth discovery relative to MCP URL.
///
/// Some MCP clients look for discovery relative to the server URL.
/// Returns 404 in personal mode — no OAuth needed for single-user desktop app.
pub async fn mcp_openid_configuration(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    if state.config.is_personal() {
        return Err(StatusCode::NOT_FOUND);
    }
    let mut meta = oauth_metadata(&public_base_url(&headers, &state.config));
    if let Some(obj) = meta.as_object_mut() {
        obj.insert("subject_types_supported".into(), json!(["public"]));
    }
    Ok(Json(meta))
}

// ===========================================================================
// OAuth Authorization Code Flow
// ===========================================================================

#[derive(Debug, Deserialize)]
struct AuthorizeParams {
    client_id: String,
    redirect_uri: String,
    #[serde(default = "default_response_type")]
    response_type: String,
    state: Option<String>,
    scope: Option<String>,
}

fn default_response_type() -> String {
    "code".into()
}

/// `GET /api/v1/oauth/authorize` — OAuth 2.0 Authorization Endpoint.
///
/// 1. Validate client_id and redirect_uri
/// 2. If user not logged in -> redirect to Trakkt login with return URL
/// 3. If user logged in -> show the approval page
async fn oauth_authorize(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<AuthorizeParams>,
) -> Result<Response, OAuthError> {
    if params.response_type != "code" {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Only response_type=code is supported"})),
        )
            .into_response()
            .into());
    }

    // Validate client
    let client = lookup_active_client(&state, &params.client_id)
        .await
        .map_err(|e| e.into_response())?;

    // Validate redirect_uri
    validate_redirect_uri(&client.redirect_uris, &params.redirect_uri)
        .map_err(|e| e.into_response())?;

    let origin = public_base_url(&headers, &state.config);
    let request = AuthorizationRequest {
        client_id: params.client_id,
        redirect_uri: params.redirect_uri,
        state: params.state,
        scope: params.scope,
        issuer: origin.clone(),
    };

    match consent::visitor(&state, &headers).await? {
        Visitor::Approver(approver) => {
            Ok(consent::approval_page(&state, approver, client.name, request, origin).await?)
        }
        Visitor::WithoutWorkspace => Ok(consent::without_workspace_page(&state).await),
        // If not logged in, redirect to login
        Visitor::SignedOut => {
            // The pending request keeps the issuer: `/authorize/continue` is
            // called on the login page's host, which need not be the one this
            // client discovered.
            let oauth_state = redis_ops::generate_token();
            let state_data = serde_json::to_value(&request).map_err(|e| {
                tracing::error!(error = %e, "Failed to encode OAuth pending state");
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
            })?;
            redis_ops::store_oauth_state(&state.kv, "oauth_pending", &oauth_state, &state_data)
                .await
                .map_err(|e| {
                    tracing::error!(error = %e, "Failed to store OAuth pending state");
                    (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
                })?;

            let login_url = format!(
                "{}/login?oauth_continue={}",
                state.config.frontend_url.trim_end_matches('/'),
                oauth_state
            );
            Ok(Redirect::to(&login_url).into_response())
        }
    }
}

/// `GET /api/v1/oauth/authorize/continue` — Post-login OAuth continuation.
#[derive(Debug, Deserialize)]
struct AuthorizeContinueParams {
    state: String,
}

async fn oauth_authorize_continue(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<AuthorizeContinueParams>,
) -> Result<Response, OAuthError> {
    // Check authentication FIRST, before consuming the state.
    let approver: Approver = match consent::visitor(&state, &headers).await? {
        Visitor::Approver(approver) => approver,
        Visitor::WithoutWorkspace => return Ok(consent::without_workspace_page(&state).await),
        Visitor::SignedOut => {
            return Err((StatusCode::UNAUTHORIZED, "Not logged in")
                .into_response()
                .into());
        }
    };

    // Now that we've verified auth, consume the state
    let pending = redis_ops::verify_oauth_state(&state.kv, "oauth_pending", &params.state)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "Failed to verify OAuth pending state");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
        })?;

    // Gone (expired or already used), or stored without an issuer: there is
    // nothing to approve.
    let Some(request) =
        pending.and_then(|pending| serde_json::from_value::<AuthorizationRequest>(pending).ok())
    else {
        tracing::info!("OAuth authorize/continue: no usable pending sign-in");
        return Ok(consent::expired_page(&state).await);
    };

    // Validate client still exists
    let client = lookup_active_client(&state, &request.client_id)
        .await
        .map_err(|e| e.into_response())?;

    validate_redirect_uri(&client.redirect_uris, &request.redirect_uri)
        .map_err(|e| e.into_response())?;

    let origin = public_base_url(&headers, &state.config);
    consent::approval_page(&state, approver, client.name, request, origin).await
}

/// `POST /api/v1/oauth/authorize` — the user's answer on the approval page.
///
/// Allow sends the client an authorization code, Cancel `access_denied`.
async fn oauth_authorize_decision(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<DecisionForm>,
) -> Result<Response, OAuthError> {
    let decided = consent::take_decision(&state, &headers, form).await?;
    let request = &decided.request;

    // The client may have been removed while the page was open.
    let client = lookup_active_client(&state, &request.client_id)
        .await
        .map_err(|e| e.into_response())?;
    validate_redirect_uri(&client.redirect_uris, &request.redirect_uri)
        .map_err(|e| e.into_response())?;

    let (name, value) = match decided.decision {
        Decision::Allow => {
            let auth_code = redis_ops::generate_token();
            let code_data = json!({
                "user_id": decided.user_id,
                "workspace_id": decided.workspace_id,
                "client_id": request.client_id,
                "redirect_uri": request.redirect_uri,
                "scope": request.scope,
                "created_at": Utc::now().to_rfc3339(),
            });
            redis_ops::store_oauth_state(&state.kv, "oauth_code", &auth_code, &code_data)
                .await
                .map_err(|e| {
                    tracing::error!(error = %e, "Failed to store OAuth auth code");
                    (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
                })?;
            ("code", auth_code)
        }
        Decision::Deny => ("error", "access_denied".to_owned()),
    };

    let target = authorization_response_url(
        &request.redirect_uri,
        (name, &value),
        request.state.as_deref(),
        &request.issuer,
    );

    tracing::info!(
        user_id = %decided.user_id,
        client_id = %request.client_id,
        decision = ?decided.decision,
        "OAuth authorize: returning to client"
    );

    consent::return_page(&state, target).await
}

/// Add the authorization response parameters to the client's redirect URI.
///
/// The URI is kept byte for byte as registered, including any query it already
/// has; the parameters are form-encoded, as RFC 6749 section 4.1.2 requires.
fn authorization_response_url(
    redirect_uri: &str,
    (name, value): (&str, &str),
    client_state: Option<&str>,
    issuer: &str,
) -> String {
    let (target, fragment) = match redirect_uri.find('#') {
        Some(index) => redirect_uri.split_at(index),
        None => (redirect_uri, ""),
    };
    let mut url = target.to_owned();
    url.push(if target.contains('?') { '&' } else { '?' });
    let query_start = url.len();
    let mut query = form_urlencoded::Serializer::for_suffix(url, query_start);
    query.append_pair(name, value);
    if let Some(client_state) = client_state {
        query.append_pair("state", client_state);
    }
    query.append_pair("iss", issuer);
    let mut url = query.finish();
    url.push_str(fragment);
    url
}

// ===========================================================================
// Token endpoint
// ===========================================================================

#[derive(Debug, Deserialize)]
struct TokenRequest {
    grant_type: String,
    code: Option<String>,
    refresh_token: Option<String>,
    client_id: String,
    redirect_uri: Option<String>,
}

#[derive(Debug, Serialize)]
struct TokenResponse {
    access_token: String,
    token_type: String,
    expires_in: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
}

/// `POST /api/v1/oauth/token` — OAuth 2.0 Token Endpoint.
async fn oauth_token(
    State(state): State<AppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Form(params): Form<TokenRequest>,
) -> Result<Json<TokenResponse>, OAuthError> {
    tracing::info!(
        grant_type = %params.grant_type,
        client_id = %&params.client_id[..std::cmp::min(20, params.client_id.len())],
        "OAuth token request"
    );

    let connection_ip = connect_info.map(|Extension(ConnectInfo(addr))| addr.ip());

    // Validate client
    let client = lookup_active_client(&state, &params.client_id)
        .await
        .map_err(|e| e.into_response())?;

    match params.grant_type.as_str() {
        "authorization_code" => handle_authorization_code(
            &state,
            &headers,
            &params,
            &client.name,
            connection_ip,
        )
        .await
        .map(Json)
        .map_err(|e| OAuthError::from(e.into_response())),
        "refresh_token" => handle_refresh_token(&state, &headers, &params, &client.name)
            .await
            .map(Json)
            .map_err(|e| OAuthError::from(e.into_response())),
        other => Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("Unsupported grant_type: {other}")})),
        )
            .into_response()
            .into()),
    }
}

/// Exchange authorization code for tokens.
async fn handle_authorization_code(
    state: &AppState,
    headers: &HeaderMap,
    params: &TokenRequest,
    client_name: &str,
    connection_ip: Option<IpAddr>,
) -> Result<TokenResponse, (StatusCode, Json<serde_json::Value>)> {
    let code = params.code.as_deref().ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "code required"})),
        )
    })?;

    // Verify and consume auth code
    let code_data = redis_ops::verify_oauth_state(&state.kv, "oauth_code", code)
        .await
        .map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant", "error_description": "code expired or invalid"})),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant", "error_description": "code expired or invalid"})),
            )
        })?;

    // Verify client_id matches
    if code_data.get("client_id").and_then(|v| v.as_str()) != Some(&params.client_id) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant", "error_description": "client_id mismatch"})),
        ));
    }

    // Verify redirect_uri matches (if provided)
    if let Some(redirect_uri) = &params.redirect_uri
        && code_data.get("redirect_uri").and_then(|v| v.as_str()) != Some(redirect_uri)
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant", "error_description": "redirect_uri mismatch"})),
        ));
    }

    let user_id = code_data["user_id"].as_str().unwrap_or("");
    let workspace_id = code_data["workspace_id"].as_str();

    // Verify user still exists and is active
    let user = user_service::get_user_by_id(&state.db, user_id)
        .await
        .map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant", "error_description": "user not found"})),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant", "error_description": "user not found"})),
            )
        })?;

    if !user.active {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant", "error_description": "user not found"})),
        ));
    }

    // Build JWT claims with workspace context.
    let jwt_config = &trakkt_core::constants::get().jwt;
    let mut extra = std::collections::HashMap::new();
    extra.insert("user_id".into(), json!(&user.user_id));
    extra.insert("email".into(), json!(&user.email));
    extra.insert("name".into(), json!(&user.name));

    if let Some(ws_id) = workspace_id {
        extra.insert("workspace_id".into(), json!(ws_id));
    }

    let access_token = jwt::create_access_token_str(
        &user.user_id,
        &state.config.jwt_secret,
        jwt_config.access_token_expire_minutes,
        jwt::TokenKind::ConnectedApp {
            client_name: client_name.to_owned(),
        },
        extra,
    )
    .map_err(|e| {
        tracing::error!(error = %e, "Failed to create access token");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "internal_error"})),
        )
    })?;

    // Create refresh token with a new family
    let raw_refresh = jwt::create_refresh_token();
    let token_hash = token_service::hash_refresh_token(&raw_refresh);
    let expires_at = Utc::now() + Duration::days(jwt_config.refresh_token_expire_days);
    let device_info = extract_device_info(
        headers,
        Some(&params.client_id),
        &state.config,
        connection_ip,
    );
    let family_id = token_service::generate_family_id();

    token_service::store_refresh_token(
        &state.db,
        &user.user_id,
        &token_hash,
        expires_at,
        &device_info,
        &family_id,
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "Failed to store refresh token");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "internal_error"})),
        )
    })?;

    tracing::info!(
        user_id = %user.user_id,
        client_id = %params.client_id,
        "OAuth token issued"
    );

    Ok(TokenResponse {
        access_token,
        token_type: "Bearer".into(),
        expires_in: jwt_config.access_token_expire_minutes * 60,
        refresh_token: Some(raw_refresh),
        scope: Some("mcp".into()),
    })
}

/// Refresh access token using refresh token.
///
/// MCP/Cursor OAuth flow intentionally does NOT rotate — returns the same refresh token.
async fn handle_refresh_token(
    state: &AppState,
    _headers: &HeaderMap,
    params: &TokenRequest,
    client_name: &str,
) -> Result<TokenResponse, (StatusCode, Json<serde_json::Value>)> {
    let refresh_token = params.refresh_token.as_deref().ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "refresh_token required"})),
        )
    })?;

    // Verify refresh token via DB (handles rotation state)
    let verify_result = token_service::verify_refresh_token(&state.db, refresh_token)
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "OAuth refresh token verification failed");
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant", "error_description": "refresh token invalid or expired"})),
            )
        })?;

    // Accept Valid or GracePeriod (both mean the token is usable).
    // TheftDetected and Invalid are rejected.
    let user_data = match verify_result {
        token_service::RefreshTokenVerifyResult::Valid(data)
        | token_service::RefreshTokenVerifyResult::GracePeriod(data) => data,
        token_service::RefreshTokenVerifyResult::TheftDetected { .. } => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(
                    json!({"error": "invalid_grant", "error_description": "refresh token revoked"}),
                ),
            ));
        }
        token_service::RefreshTokenVerifyResult::Invalid => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(
                    json!({"error": "invalid_grant", "error_description": "refresh token invalid or expired"}),
                ),
            ));
        }
    };

    // Verify user still exists and is active
    let user = user_service::get_user_by_id(&state.db, &user_data.user_id)
        .await
        .map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant", "error_description": "user not found"})),
            )
        })?
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant", "error_description": "user not found"})),
            )
        })?;

    if !user.active {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant", "error_description": "user not found"})),
        ));
    }

    // Get workspace context
    let workspace_id = user_service::get_user_workspace_context(&state.db, &user.user_id)
        .await
        .ok()
        .flatten()
        .map(|(ws, _)| ws.workspace_id);

    let Some(workspace_id) = workspace_id else {
        tracing::warn!(user_id = %user.user_id, "OAuth refresh: no workspace found");
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant", "error_description": "no workspace access"})),
        ));
    };

    // Issue new access token.
    let jwt_config = &trakkt_core::constants::get().jwt;
    let mut extra = std::collections::HashMap::new();
    extra.insert("user_id".into(), json!(&user.user_id));
    extra.insert("email".into(), json!(&user.email));
    extra.insert("name".into(), json!(&user.name));
    extra.insert("workspace_id".into(), json!(&workspace_id));

    let access_token = jwt::create_access_token_str(
        &user.user_id,
        &state.config.jwt_secret,
        jwt_config.access_token_expire_minutes,
        jwt::TokenKind::ConnectedApp {
            client_name: client_name.to_owned(),
        },
        extra,
    )
    .map_err(|e| {
        tracing::error!(error = %e, "Failed to create access token");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "internal_error"})),
        )
    })?;

    // Persist sliding expiry only after every grant check and JWT creation succeeds.
    // Recheck token state atomically so revocation/rotation cannot be undone.
    let renewed = token_service::renew_mcp_refresh_token(&state.db, &user_data.token_id)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "Failed to renew OAuth refresh token");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "internal_error"})),
            )
        })?;
    if !renewed {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(
                json!({"error": "invalid_grant", "error_description": "refresh token invalid or expired"}),
            ),
        ));
    }

    tracing::info!(
        user_id = %user.user_id,
        client_id = %params.client_id,
        "OAuth token refreshed"
    );

    // Return same refresh_token (no rotation) — required by Cursor
    Ok(TokenResponse {
        access_token,
        token_type: "Bearer".into(),
        expires_in: jwt_config.access_token_expire_minutes * 60,
        refresh_token: Some(refresh_token.to_string()),
        scope: Some("mcp".into()),
    })
}

// ===========================================================================
// Dynamic Client Registration (RFC 7591)
// ===========================================================================

#[derive(Debug, Deserialize)]
struct ClientRegistrationRequest {
    redirect_uris: Vec<String>,
    client_name: Option<String>,
    logo_uri: Option<String>,
    grant_types: Option<Vec<String>>,
    response_types: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
struct ClientRegistrationResponse {
    client_id: String,
    client_id_issued_at: i64,
    redirect_uris: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    client_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    logo_uri: Option<String>,
    grant_types: Vec<String>,
    response_types: Vec<String>,
    token_endpoint_auth_method: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
}

/// `POST /api/v1/oauth/register` — Dynamic Client Registration (RFC 7591).
async fn register_client(
    State(state): State<AppState>,
    Json(registration): Json<ClientRegistrationRequest>,
) -> Result<Json<ClientRegistrationResponse>, OAuthError> {
    if registration.redirect_uris.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "redirect_uris is required and must not be empty"})),
        )
            .into_response()
            .into());
    }

    // Generate unique client_id
    let client_id = format!("mcp-{}", &redis_ops::generate_token()[..22]);

    let grant_types = registration
        .grant_types
        .unwrap_or_else(|| vec!["authorization_code".into(), "refresh_token".into()]);
    let response_types = registration
        .response_types
        .unwrap_or_else(|| vec!["code".into()]);
    let client_name = registration
        .client_name
        .clone()
        .unwrap_or_else(|| "MCP Client".into());

    let redirect_uris_json = json!(registration.redirect_uris);
    let scopes_json = json!(["mcp"]);
    let new_id = uuid::Uuid::new_v4();

    // Insert into database — Postgres needs uuid type and jsonb; SQLite uses text.
    let is_pg = state.db.is_postgres();
    let bool_true = trakkt_core::sql_compat::bool_true(is_pg);
    let insert_sql = format!(
        "INSERT INTO oauth_clients (id, client_id, name, redirect_uris, scopes, client_type, active) \
         VALUES ($1, $2, $3, $4, $5, 'public', {bool_true})"
    );
    let insert_result = match &state.db {
        trakkt_core::DbPool::Postgres(pool) => sqlx::query(&insert_sql)
            .bind(new_id)
            .bind(&client_id)
            .bind(&client_name)
            .bind(&redirect_uris_json)
            .bind(&scopes_json)
            .execute(pool)
            .await
            .map(|_| ()),
        trakkt_core::DbPool::Sqlite(pool) => {
            let id_str = new_id.to_string();
            let redirect_str = serde_json::to_string(&redirect_uris_json).unwrap_or_default();
            let scopes_str = serde_json::to_string(&scopes_json).unwrap_or_default();
            sqlx::query(&insert_sql)
                .bind(&id_str)
                .bind(&client_id)
                .bind(&client_name)
                .bind(&redirect_str)
                .bind(&scopes_str)
                .execute(pool)
                .await
                .map(|_| ())
        }
    };
    insert_result.map_err(|e| {
        tracing::error!(error = %e, "Failed to register OAuth client");
        (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
    })?;

    tracing::info!(client_id = %client_id, name = %client_name, "Registered new OAuth client");

    Ok(Json(ClientRegistrationResponse {
        client_id,
        client_id_issued_at: Utc::now().timestamp(),
        redirect_uris: registration.redirect_uris,
        client_name: Some(client_name),
        logo_uri: registration.logo_uri,
        grant_types,
        response_types,
        // Every registered client is public, whatever it asked for.
        token_endpoint_auth_method: "none",
        scope: Some("mcp".into()),
    }))
}

// ===========================================================================
// Helpers
// ===========================================================================

/// Look up an active OAuth client by client_id.
async fn lookup_active_client(
    state: &AppState,
    client_id: &str,
) -> Result<trakkt_core::models::OAuthClient, (StatusCode, Json<serde_json::Value>)> {
    let is_pg = state.db.is_postgres();
    let bool_true = trakkt_core::sql_compat::bool_true(is_pg);
    let select_sql = format!(
        "SELECT CAST(id AS TEXT) AS id, client_id, client_secret_hash, name, \
                redirect_uris, scopes, client_type, active, created_at \
         FROM oauth_clients \
         WHERE client_id = $1 AND active = {bool_true}"
    );
    trakkt_core::db_fetch_optional!(
        &state.db,
        trakkt_core::models::OAuthClient,
        &select_sql,
        client_id
    )
    .map_err(|e| {
        tracing::error!(error = %e, "OAuth client lookup failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "internal_error"})),
        )
    })?
    .ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("Unknown client_id: {client_id}")})),
        )
    })
}

/// Validate that redirect_uri is in the client's allowed list.
fn validate_redirect_uri(
    allowed: &serde_json::Value,
    redirect_uri: &str,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    let is_allowed = allowed
        .as_array()
        .map(|uris| uris.iter().any(|u| u.as_str() == Some(redirect_uri)))
        .unwrap_or(false);

    if !is_allowed {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Invalid redirect_uri"})),
        ));
    }

    Ok(())
}

/// Extract device info from request headers (for refresh token storage).
fn extract_device_info(
    headers: &HeaderMap,
    oauth_client_id: Option<&str>,
    config: &Config,
    connection_ip: Option<IpAddr>,
) -> token_service::DeviceInfo {
    let user_agent = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let ip_address = trakkt_auth::client_ip::resolve_client_ip(headers, config, connection_ip);

    let country_code = headers
        .get("cf-ipcountry")
        .and_then(|v| v.to_str().ok())
        .filter(|s| *s != "XX")
        .map(|s| s.to_uppercase());

    token_service::DeviceInfo {
        user_agent,
        ip_address: Some(ip_address),
        country_code,
        oauth_client_id: oauth_client_id.map(|s| s.to_string()),
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn boxed_oauth_errors_preserve_http_responses() {
        let responses = [
            (StatusCode::UNAUTHORIZED, "Not logged in").into_response(),
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Unsupported grant_type: invalid"})),
            )
                .into_response(),
            Redirect::to("https://example.com/callback").into_response(),
        ];

        for response in responses {
            let (parts, body) = response.into_parts();
            let expected_body = axum::body::to_bytes(body, usize::MAX)
                .await
                .expect("reading the original OAuth error body");
            let expected_status = parts.status;
            let expected_headers = parts.headers.clone();
            let response =
                Response::from_parts(parts, axum::body::Body::from(expected_body.clone()));

            let wrapped = OAuthError::from(response).into_response();
            assert_eq!(wrapped.status(), expected_status);
            assert_eq!(wrapped.headers(), &expected_headers);
            assert_eq!(
                axum::body::to_bytes(wrapped.into_body(), usize::MAX)
                    .await
                    .expect("reading the boxed OAuth error body"),
                expected_body
            );
        }
    }

    #[test]
    fn oauth_metadata_shape() {
        let meta = oauth_metadata("https://app.trakkt.dev");
        assert_eq!(meta["issuer"], "https://app.trakkt.dev");
        assert_eq!(
            meta["authorization_endpoint"],
            "https://app.trakkt.dev/api/v1/oauth/authorize"
        );
        assert_eq!(
            meta["token_endpoint"],
            "https://app.trakkt.dev/api/v1/oauth/token"
        );
        assert_eq!(
            meta["registration_endpoint"],
            "https://app.trakkt.dev/api/v1/oauth/register"
        );
        assert_eq!(meta["code_challenge_methods_supported"], json![["S256"]]);
    }

    #[test]
    fn authorization_response_url_keeps_the_parameters_in_the_query() {
        for (redirect_uri, expected) in [
            (
                "https://a.test/cb#part",
                "https://a.test/cb?code=c&iss=https%3A%2F%2Ft.test#part",
            ),
            (
                "https://a.test/cb?x=1#part",
                "https://a.test/cb?x=1&code=c&iss=https%3A%2F%2Ft.test#part",
            ),
        ] {
            assert_eq!(
                authorization_response_url(redirect_uri, ("code", "c"), None, "https://t.test"),
                expected
            );
        }
    }

    #[test]
    fn validate_redirect_uri_accepts_valid() {
        let allowed = json!(["https://example.com/callback", "cursor://oauth/callback"]);
        assert!(validate_redirect_uri(&allowed, "cursor://oauth/callback").is_ok());
    }

    #[test]
    fn validate_redirect_uri_rejects_invalid() {
        let allowed = json!(["https://example.com/callback"]);
        assert!(validate_redirect_uri(&allowed, "https://evil.com/steal").is_err());
    }

    #[test]
    fn validate_redirect_uri_handles_empty_array() {
        let allowed = json!([]);
        assert!(validate_redirect_uri(&allowed, "anything").is_err());
    }
}
