// SPDX-License-Identifier: AGPL-3.0-or-later

//! One approval, one code, when the same decision arrives twice at once, on
//! both key-value stores.
//!
//! The Redis half needs a server, so it is `#[ignore]`d. Run it against a
//! throwaway one:
//!
//! ```text
//! TEST_REDIS_URL=redis://127.0.0.1:6379 cargo test -p trakkt-server \
//!     --test mcp_sign_in_redis -- --include-ignored
//! ```

pub mod common;
pub mod server_pages;
mod sign_in_support;

use server_pages::WithFrontend;
use trakkt_core::{
    create_kv_store,
    test_helpers::{seed_user, seed_workspace},
};
use trakkt_server::state::AppState;

use sign_in_support::{answer, decide, register, shown, state_on};

const USER: &str = "usr_sign_in";
const ROUNDS: usize = 25;

async fn state() -> WithFrontend {
    let state = state_on(
        &trakkt_core::test_helpers::test_pool()
            .await
            .expect("in-memory SQLite pool"),
    )
    .await;
    seed_user(&state.db, USER, "sign-in@example.test")
        .await
        .expect("seed a user");
    seed_workspace(&state.db, "ws_sign_in", USER)
        .await
        .expect("seed a workspace");
    state
}

async fn answers_once(state: &AppState) {
    let client = register(state, "Editor").await;
    for round in 0..ROUNDS {
        let page = std::sync::Arc::new(shown(state, USER, &client).await);
        let attempts: Vec<_> = (0..2)
            .map(|_| {
                let (state, page) = (state.clone(), page.clone());
                tokio::spawn(async move { decide(&state, &page, "allow").await })
            })
            .collect();
        let mut codes = 0;
        for attempt in attempts {
            let reply = attempt.await.expect("a decision");
            if reply.status.is_success() {
                assert!(answer(&reply).iter().any(|(name, _)| name == "code"));
                codes += 1;
            } else {
                assert!(reply.status.is_client_error(), "{}", reply.status);
            }
        }
        assert_eq!(codes, 1, "round {round}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_decision_is_answered_once_in_memory() {
    let state = state().await;
    answers_once(&state).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs Redis at TEST_REDIS_URL"]
async fn a_decision_is_answered_once_on_redis() {
    let url = std::env::var("TEST_REDIS_URL").expect("TEST_REDIS_URL names a throwaway Redis");
    let mut state = state().await;
    let pool = trakkt_core::redis::create_pool(&url)
        .await
        .expect("connect to Redis");
    state.kv = create_kv_store(Some(pool));
    answers_once(&state).await;
}
