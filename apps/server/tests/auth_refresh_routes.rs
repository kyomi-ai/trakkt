// SPDX-License-Identifier: AGPL-3.0-or-later

//! Exercise the browser token-refresh route with same-day expired grants.
//!
//! TRA-10095: on SQLite the shared verification compared expiry timestamps as
//! text, and a chrono-bound RFC3339 value sorts after `datetime('now')` on the
//! separator alone, so a grant that expired earlier the same day verified and
//! the route issued fresh tokens. These tests drive the real router with a
//! grant stored through real token storage, and assert the rejection leaves
//! the stored row untouched.
pub mod common;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use chrono::{DateTime, Duration, Timelike, Utc};
use serde_json::Value;
use tower::ServiceExt;
use trakkt_auth::{jwt, token_service};
use trakkt_core::{db_fetch_scalar, test_helpers::seed_user};
use trakkt_server::{routes, state::AppState};

const USER: &str = "browser-refresh-user";
const RAW: &str = "browser-refresh-grant";
const FAMILY: &str = "browser-refresh-family";

async fn state_with_grant(expiry: DateTime<Utc>) -> (AppState, String) {
    let state = common::test_state().await;
    seed_user(&state.db, USER, "browser-refresh@example.test")
        .await
        .expect("seed the browser refresh user");
    let token_id = token_service::store_refresh_token(
        &state.db,
        USER,
        &token_service::hash_refresh_token(RAW),
        expiry,
        &token_service::DeviceInfo {
            user_agent: None,
            ip_address: None,
            country_code: None,
            oauth_client_id: None,
        },
        FAMILY,
    )
    .await
    .expect("store the browser refresh grant");
    (state, token_id)
}

/// POST /api/v1/auth/refresh with the grant in the cookie the route reads,
/// returning the status, the issued access token (if any) and the Set-Cookie
/// headers. Both the success body and the error body are JSON, so one decode
/// covers both.
async fn refresh(state: &AppState) -> (StatusCode, Option<String>, Vec<String>) {
    let router = Router::new()
        .nest("/api/v1/auth", routes::auth_token::routes())
        .with_state(state.clone());
    let cookie_name = trakkt_core::constants::get().cookies.refresh_token_name.clone();
    let request = Request::builder()
        .method("POST")
        .uri("/api/v1/auth/refresh")
        .header("cookie", format!("{cookie_name}={RAW}"))
        .body(Body::empty())
        .expect("build the browser refresh request");
    let response = router
        .oneshot(request)
        .await
        .expect("browser refresh router response");
    let status = response.status();
    let set_cookie: Vec<String> = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|value| {
            value
                .to_str()
                .expect("set-cookie header is valid ASCII")
                .to_string()
        })
        .collect();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read the browser refresh response body");
    let body: Value =
        serde_json::from_slice(&bytes).expect("decode the browser refresh response JSON");
    (
        status,
        body.get("access_token")
            .and_then(Value::as_str)
            .map(String::from),
        set_cookie,
    )
}

#[tokio::test]
async fn same_day_expired_grant_is_rejected_without_rotation() {
    // One hour and one second into the past: both same-day, so the
    // lexicographic text compare the fix replaced let both through on SQLite.
    for elapsed in [Duration::hours(1), Duration::seconds(1)] {
        let expiry = (Utc::now() - elapsed)
            .with_nanosecond(0)
            .expect("normalize the seeded expiry to whole seconds");
        let (state, token_id) = state_with_grant(expiry).await;
        let rows_before: i64 =
            db_fetch_scalar!(&state.db, i64, "SELECT COUNT(*) FROM refresh_tokens")
                .expect("count the stored grants before the refresh attempt");

        let (status, access_token, set_cookie) = refresh(&state).await;

        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "an expired grant must not refresh — the route answers the \
             Unauthorized error with 401"
        );
        assert!(
            access_token.is_none(),
            "no access token may be issued for an expired grant"
        );
        assert!(
            set_cookie.is_empty(),
            "no token cookies may be set for an expired grant"
        );

        let rows_after: i64 =
            db_fetch_scalar!(&state.db, i64, "SELECT COUNT(*) FROM refresh_tokens")
                .expect("count the stored grants after the refresh attempt");
        assert_eq!(
            rows_after, rows_before,
            "a rejected refresh must not create a rotated grant"
        );
        let replaced: Option<DateTime<Utc>> = db_fetch_scalar!(
            &state.db,
            Option<DateTime<Utc>>,
            "SELECT replaced_at FROM refresh_tokens WHERE token_id = $1",
            &token_id
        )
        .expect("read replaced_at after the rejected refresh");
        assert!(
            replaced.is_none(),
            "the expired grant must not be marked replaced"
        );
        let active: bool = db_fetch_scalar!(
            &state.db,
            bool,
            "SELECT is_active FROM refresh_tokens WHERE token_id = $1",
            &token_id
        )
        .expect("read is_active after the rejected refresh");
        assert!(
            active,
            "the rejected refresh must leave the grant exactly as it was — \
             not revived, not revoked"
        );
        let stored: DateTime<Utc> = db_fetch_scalar!(
            &state.db,
            DateTime<Utc>,
            "SELECT expires_at FROM refresh_tokens WHERE token_id = $1",
            &token_id
        )
        .expect("read expires_at after the rejected refresh");
        assert_eq!(
            stored, expiry,
            "the rejected refresh must not touch the stored expiry"
        );
    }
}

#[tokio::test]
async fn valid_grant_still_rotates_through_the_route() {
    let expiry = (Utc::now() + Duration::hours(1))
        .with_nanosecond(0)
        .expect("normalize the seeded expiry to whole seconds");
    let (state, token_id) = state_with_grant(expiry).await;

    let (status, access_token, set_cookie) = refresh(&state).await;

    assert_eq!(
        status,
        StatusCode::OK,
        "an unexpired grant must still refresh successfully"
    );
    assert!(
        access_token.is_some(),
        "the refreshed session must receive an access token"
    );
    assert!(
        set_cookie
            .iter()
            .any(|cookie| cookie.starts_with(&trakkt_core::constants::get().cookies.refresh_token_name)),
        "the rotated refresh token must be re-set in its cookie"
    );

    // Rotation happened: the old grant is replaced and exactly one successor
    // exists in the family.
    let replaced: Option<DateTime<Utc>> = db_fetch_scalar!(
        &state.db,
        Option<DateTime<Utc>>,
        "SELECT replaced_at FROM refresh_tokens WHERE token_id = $1",
        &token_id
    )
    .expect("read replaced_at after the successful refresh");
    assert!(
        replaced.is_some(),
        "the old grant must be marked replaced by the rotation"
    );
    let count: i64 = db_fetch_scalar!(
        &state.db,
        i64,
        "SELECT COUNT(*) FROM refresh_tokens WHERE family_id = $1",
        FAMILY
    )
    .expect("count the family grants after rotation");
    assert_eq!(
        count, 2,
        "rotation must create exactly one successor grant"
    );

    // And the issued access token is a real JWT for the user.
    let claims = jwt::validate_token(
        access_token.as_deref().expect("the issued access token string"),
        &state.config.jwt_secret,
    )
    .expect("the issued access token must validate")
    .claims;
    assert_eq!(claims.sub, USER);
}