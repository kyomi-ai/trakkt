// SPDX-License-Identifier: AGPL-3.0-or-later

//! Web session refresh, and the tokens of connected apps.
//!
//! A web session is continued by two callers of the same refresh function: the
//! cookie middleware in front of every route, and `POST /api/v1/auth/refresh`.

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
    response::Response,
};
use tower::ServiceExt;
use trakkt_auth::token_service::{self, DeviceInfo};
use trakkt_core::{DbPool, db_execute, db_fetch_all, dual_backend_test, sql_compat};
use trakkt_server::state::AppState;

use super::{USER, common, seed_tenancy};

const CLIENT: &str = "dialect-mcp-client";

async fn state_on(db: &DbPool) -> AppState {
    seed_tenancy(db).await;
    let mut state = common::test_state().await;
    state.ws_manager = trakkt_auth::websocket::WebSocketManager::new(None, db.clone());
    state.db = db.clone();
    state
}

/// Store a refresh token as sign-in does: a web session has no OAuth client,
/// an MCP grant names one.
pub(super) async fn store_token(db: &DbPool, raw: &str, family: &str, client: Option<&str>) -> String {
    token_service::store_refresh_token(
        db,
        USER,
        &token_service::hash_refresh_token(raw),
        chrono::Utc::now() + chrono::Duration::days(1),
        &DeviceInfo {
            user_agent: None,
            ip_address: None,
            country_code: None,
            oauth_client_id: client.map(str::to_owned),
        },
        family,
    )
    .await
    .expect("store a refresh token")
}

async fn register_client(db: &DbPool) {
    let sql = format!(
        "INSERT INTO oauth_clients (id, client_id, name, redirect_uris, scopes, client_type, active) \
         VALUES ($1, $2, 'Dialect client', $3, $4, 'public', {})",
        sql_compat::bool_true(db.is_postgres())
    );
    let id = uuid::Uuid::new_v4();
    let uris = serde_json::json!(["https://example.test/callback"]);
    let scopes = serde_json::json!(["mcp"]);
    match db {
        DbPool::Postgres(pool) => sqlx::query(&sql)
            .bind(id)
            .bind(CLIENT)
            .bind(&uris)
            .bind(&scopes)
            .execute(pool)
            .await
            .map(|_| ()),
        DbPool::Sqlite(pool) => sqlx::query(&sql)
            .bind(id.to_string())
            .bind(CLIENT)
            .bind(uris.to_string())
            .bind(scopes.to_string())
            .execute(pool)
            .await
            .map(|_| ()),
    }
    .expect("register the MCP client");
}

/// Every column a refresh can write, for every token.
async fn token_rows(db: &DbPool) -> Vec<(String, bool, bool, bool)> {
    #[derive(sqlx::FromRow)]
    struct Row {
        token_id: String,
        active: bool,
        replaced: bool,
        used: bool,
    }
    db_fetch_all!(
        db,
        Row,
        "SELECT token_id, is_active AS active, replaced_at IS NOT NULL AS replaced, \
                last_used IS NOT NULL AS used \
         FROM refresh_tokens ORDER BY token_id"
    )
    .expect("read the refresh tokens")
    .into_iter()
    .map(|r| (r.token_id, r.active, r.replaced, r.used))
    .collect()
}

async fn send(state: &AppState, request: Request<Body>) -> Response {
    trakkt_server::build_router(state.clone())
        .oneshot(request)
        .await
        .expect("router response")
}

/// The cookie middleware, reached through a route that needs no session.
async fn through_middleware(state: &AppState, raw: &str) -> Response {
    let name = &trakkt_core::constants::get().cookies.refresh_token_name;
    send(
        state,
        Request::get("/api/health")
            .header(header::COOKIE, format!("{name}={raw}"))
            .body(Body::empty())
            .expect("build request"),
    )
    .await
}

async fn through_endpoint(state: &AppState, raw: &str) -> Response {
    let name = &trakkt_core::constants::get().cookies.refresh_token_name;
    let request = Request::post("/api/v1/auth/refresh")
        .header(header::COOKIE, format!("{name}={raw}"))
        .body(Body::empty())
        .expect("build request");
    // The middleware would refresh first and hand the handler a spent token,
    // so the handler is exercised on its own router.
    axum::Router::new()
        .nest("/api/v1/auth", trakkt_server::routes::auth_token::routes())
        .with_state(state.clone())
        .oneshot(request)
        .await
        .expect("router response")
}

async fn refresh_as_client(state: &AppState, raw: &str) -> StatusCode {
    send(
        state,
        Request::post("/api/v1/oauth/token")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "grant_type=refresh_token&refresh_token={raw}&client_id={CLIENT}"
            )))
            .expect("build request"),
    )
    .await
    .status()
}

fn cookies_set(response: &Response) -> usize {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .count()
}

dual_backend_test! {
    /// An app refreshes at the token endpoint, and its connection is as it was
    /// after the web session refresh has been asked.
    async fn web_session_refresh_leaves_app_connections_alone(db) {
        let state = state_on(db).await;
        register_client(db).await;
        store_token(db, "mcp-grant", "family-mcp", Some(CLIENT)).await;
        let before = token_rows(db).await;

        let response = through_middleware(&state, "mcp-grant").await;
        assert_eq!(cookies_set(&response), 0, "no cookies expected");
        let response = through_endpoint(&state, "mcp-grant").await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(cookies_set(&response), 0, "no cookies expected");
        assert_eq!(token_rows(db).await, before, "a refused refresh changed a token");

        assert_eq!(refresh_as_client(&state, "mcp-grant").await, StatusCode::OK);
    }
}

dual_backend_test! {
    /// The same for every token of an app's connection, current or replaced.
    async fn web_session_refresh_leaves_rotated_app_connections_alone(db) {
        let state = state_on(db).await;
        register_client(db).await;
        let grant = store_token(db, "mcp-grant", "family-mcp", Some(CLIENT)).await;
        token_service::rotate_refresh_token(
            db,
            &grant,
            USER,
            "family-mcp",
            &token_service::hash_refresh_token("descendant"),
            chrono::Utc::now() + chrono::Duration::days(1),
            &DeviceInfo {
                user_agent: None,
                ip_address: None,
                country_code: None,
                oauth_client_id: None,
            },
        )
        .await
        .expect("rotate the grant");
        let long_ago = if db.is_postgres() {
            "UPDATE refresh_tokens SET replaced_at = NOW() - INTERVAL '1 day' WHERE token_id = $1"
        } else {
            "UPDATE refresh_tokens SET replaced_at = datetime('now', '-1 day') WHERE token_id = $1"
        };
        let before = token_rows(db).await;
        for raw in ["descendant", "mcp-grant"] {
            if raw == "mcp-grant" {
                db_execute!(db, long_ago, &grant).expect("age the replaced grant");
            }
            let response = through_middleware(&state, raw).await;
            assert_eq!(cookies_set(&response), 0, "{raw}: no cookies expected");
            let response = through_endpoint(&state, raw).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{raw}");
        }
        assert_eq!(token_rows(db).await, before, "a refused refresh changed a token");
    }
}

dual_backend_test! {
    /// A web session still refreshes through both callers, including a second
    /// tab presenting the just-replaced token inside the grace period.
    async fn web_session_refresh_still_serves_web_sessions(db) {
        let state = state_on(db).await;
        for (family, raw) in [("family-a", "web-a"), ("family-b", "web-b")] {
            store_token(db, raw, family, None).await;
        }
        for _tab in 0..2 {
            let response = through_middleware(&state, "web-a").await;
            assert_eq!(cookies_set(&response), 2, "middleware refresh");
            let response = through_endpoint(&state, "web-b").await;
            assert_eq!(response.status(), StatusCode::OK, "endpoint refresh");
            assert_eq!(cookies_set(&response), 2);
        }
    }
}
