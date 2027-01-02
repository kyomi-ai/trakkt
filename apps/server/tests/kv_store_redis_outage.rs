// SPDX-License-Identifier: AGPL-3.0-or-later

//! Sign-in while Redis is away, and the sign-in limit counters.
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

#[tokio::test]
#[ignore = "starts the Redis container behind TEST_REDIS_URL"]
async fn a_counter_on_redis_expires_a_window_after_its_first_increment() {
    start_redis().await;
    let kv = kv_at(&redis_url()).await;
    kv.del("test:window").await.expect("start without a counter");
    assert_eq!(kv.incr("test:window", 2).await.expect("first increment"), 1);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(kv.incr("test:window", 2).await.expect("second increment"), 2);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    // 2.4s after the first increment: the second did not move the window.
    assert_eq!(kv.incr("test:window", 2).await.expect("a new window"), 1);
}

/// A counter without an expiry would keep its address locked out for good.
#[tokio::test]
#[ignore = "starts the Redis container behind TEST_REDIS_URL"]
async fn a_sign_in_counter_never_exists_without_its_expiry() {
    start_redis().await;
    let url = redis_url();
    let mut admin = redis::Client::open(url.as_str())
        .expect("redis URL")
        .get_multiplexed_async_connection()
        .await
        .expect("connect to Redis");
    // A user for whom setting an expiry on an existing key fails, which is what
    // losing Redis between the count and the expiry does.
    redis::cmd("ACL")
        .arg(&["SETUSER", "no-expire", "on", ">pw", "~*", "+@all", "-expire"])
        .query_async::<()>(&mut admin)
        .await
        .expect("create the user");
    let key = trakkt_core::constants::get()
        .redis
        .key_prefixes
        .rate_limit_ip
        .replace("{ip}", "198.51.100.7")
        .replace("{endpoint}", "login");
    let _ = redis::cmd("DEL")
        .arg(&key)
        .query_async::<i64>(&mut admin)
        .await
        .expect("start without a counter");

    let kv = kv_at(&url.replace("redis://", "redis://no-expire:pw@")).await;
    let _ = trakkt_auth::rate_limiter::check_rate_limit(&kv, "198.51.100.7", "login", None).await;

    let ttl: i64 = redis::cmd("TTL")
        .arg(&key)
        .query_async(&mut admin)
        .await
        .expect("TTL");
    // -2 is no key at all, which locks nobody out either.
    assert_ne!(ttl, -1, "the counter has no expiry");
    assert_ne!(ttl, -2, "nothing was counted");
}
