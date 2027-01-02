// SPDX-License-Identifier: AGPL-3.0-or-later

//! Sign-in while Redis is away.
//!
//! These tests stop and start a real Redis, so they are `#[ignore]`d. Run them
//! against a throwaway container, one at a time (they share it):
//!
//! ```text
//! docker run -d --name trakkt-test-redis -p 127.0.0.1:16390:6379 redis:7-alpine
//! TEST_REDIS_URL=redis://127.0.0.1:16390 TEST_REDIS_CONTAINER=trakkt-test-redis \
//!     cargo test -p trakkt-server --test kv_store_redis_outage -- --include-ignored --test-threads=1
//! ```

pub mod common;
mod redis_support;

use std::time::Duration;

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use leptos::server_fn::ServerFn;
use tower::ServiceExt;

use redis_support::{docker, redis_url, start_redis};
use trakkt_core::{create_kv_store, test_helpers::seed_user};
use trakkt_server::state::AppState;

const EMAIL: &str = "signing-in@example.test";
const PASSWORD: &str = "a long enough password";

async fn kv_at(url: &str) -> trakkt_core::KVPool {
    let pool = trakkt_core::redis::create_pool(url)
        .await
        .expect("connect to Redis");
    create_kv_store(Some(pool))
}

/// Sign in with a password. Returns whether a session was handed out.
async fn sign_in(state: &AppState) -> bool {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("email", EMAIL)
        .append_pair("password", PASSWORD)
        .finish();
    let request = Request::post(trakkt_ui::server_fns::auth::LoginWithPassword::PATH)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .expect("build the request");
    let response = tokio::time::timeout(
        Duration::from_secs(2),
        trakkt_server::build_router(state.clone()).oneshot(request),
    )
    .await
    .expect("sign-in was not answered within 2 seconds")
    .expect("router response");

    let signed_in = response.headers().contains_key(header::SET_COOKIE);
    assert_eq!(
        response.status() == StatusCode::OK,
        signed_in,
        "{}",
        response.status()
    );
    signed_in
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "stops and starts the Redis at TEST_REDIS_URL"]
async fn sign_in_is_refused_promptly_while_redis_is_down_and_works_afterwards() {
    start_redis().await;
    let mut state = common::test_state().await;
    state.kv = kv_at(&redis_url()).await;
    seed_user(&state.db, "usr_signing_in", EMAIL)
        .await
        .expect("seed a user");
    let hash = trakkt_auth::password::hash_password(PASSWORD).expect("hash the password");
    trakkt_auth::user_service::upsert_auth_method(
        &state.db,
        "usr_signing_in",
        "password",
        &serde_json::json!({"hash": hash}),
    )
    .await
    .expect("set the password");
    assert!(sign_in(&state).await, "cannot sign in to begin with");

    docker("stop");
    // The first finds the connection dead, the later ones a failed reconnect.
    for _ in 0..3 {
        assert!(!sign_in(&state).await, "signed in without the sign-in limit");
    }

    start_redis().await;
    // The first command after a restart may still find the failed reconnect.
    sign_in(&state).await;
    assert!(sign_in(&state).await, "sign-in did not come back");
}
