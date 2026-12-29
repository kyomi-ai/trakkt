// SPDX-License-Identifier: AGPL-3.0-or-later

//! Token-refresh endpoint — external caller, cannot be a server_fn.
//!
//! `POST /api/v1/auth/refresh` is called directly by client-side JavaScript
//! in two places:
//!
//! 1. `crates/trakkt-ui/index.html` — page-load token pre-warm before WASM boots.
//! 2. `crates/trakkt-ui/src/utils/auth_refresh.rs` — silent retry after server_fn
//!    auth failures.
//!
//! Token refresh must set `Set-Cookie` response headers with the rotated tokens,
//! which requires a real HTTP handler — Leptos server functions cannot set
//! arbitrary response headers.

use std::net::SocketAddr;

use axum::{
    extract::{ConnectInfo, Extension, State},
    http::HeaderMap,
    response::IntoResponse,
    routing::post,
    Json, Router,
};

use trakkt_auth::{cookies, rate_limiter, token_refresh};

use crate::state::AppState;

/// Build the token-refresh sub-router mounted at `/api/v1/auth`.
pub fn routes() -> Router<AppState> {
    Router::new().route("/refresh", post(refresh_token))
}

// ---------------------------------------------------------------------------
// Endpoint: POST /auth/refresh
// ---------------------------------------------------------------------------

async fn refresh_token(
    State(state): State<AppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, trakkt_core::Error> {
    // Get refresh token from cookie
    let refresh_token_value = cookies::get_cookie_value(
        &headers,
        &trakkt_core::constants::get().cookies.refresh_token_name,
    )
    .ok_or_else(|| trakkt_core::Error::Unauthorized("No refresh token provided".into()))?
    .to_string();

    let connection_ip = connect_info.map(|Extension(ConnectInfo(addr))| addr.ip());
    let client_ip =
        trakkt_auth::client_ip::resolve_client_ip(&headers, &state.config, connection_ip);

    // Rate limit check
    let device = trakkt_auth::token_service::DeviceInfo {
        user_agent: headers.get("user-agent").and_then(|v| v.to_str().ok()).map(|s| s.to_string()),
        ip_address: Some(client_ip.clone()),
        country_code: None,
        oauth_client_id: None,
    };
    let rate_result =
        rate_limiter::check_rate_limit(&state.kv, &client_ip, "refresh", None).await?;
    if !rate_result.allowed {
        return Err(trakkt_core::Error::TooManyRequests(
            format!("Rate limited. Try again in {} seconds", rate_result.retry_after_secs),
            rate_result.retry_after_secs,
        ));
    }

    // Shared refresh-token flow (verify + mint + rotate).
    let refreshed = token_refresh::refresh_tokens(
        &state.db,
        &state.config.jwt_secret,
        &refresh_token_value,
        &device,
    )
    .await?;

    // Set cookies
    let mut response_headers = HeaderMap::new();
    cookies::set_token_cookies(
        &mut response_headers,
        Some(&refreshed.access_token),
        Some(&refreshed.raw_refresh_token),
    );

    let body = serde_json::json!({
        "access_token": refreshed.access_token,
        "token_type": "bearer",
        "expires_in": refreshed.access_expires_in_secs,
        "user": {
            "user_id": refreshed.user_id,
            "email": refreshed.email,
            "name": refreshed.name,
            "roles": refreshed.roles,
        }
    });

    Ok((response_headers, Json(body)))
}
