// SPDX-License-Identifier: AGPL-3.0-or-later

//! A real Redis that tests can stop and start.
//!
//! `TEST_REDIS_URL` names a throwaway Redis and `TEST_REDIS_CONTAINER` the
//! Docker container behind it.

use std::time::{Duration, Instant};

pub fn redis_url() -> String {
    std::env::var("TEST_REDIS_URL").expect("TEST_REDIS_URL names a throwaway Redis")
}

pub fn docker(action: &str) {
    let container = std::env::var("TEST_REDIS_CONTAINER")
        .expect("TEST_REDIS_CONTAINER names the container behind TEST_REDIS_URL");
    let status = std::process::Command::new("docker")
        .args([action, &container])
        .stdout(std::process::Stdio::null())
        .status()
        .expect("run docker");
    assert!(status.success(), "docker {action} {container} failed");
}

/// Start Redis and wait until it answers.
pub async fn start_redis() {
    docker("start");
    let client = redis::Client::open(redis_url()).expect("redis URL");
    eventually("Redis to answer", async || {
        client.get_multiplexed_async_connection().await.is_ok()
    })
    .await;
}

pub async fn eventually(what: &str, mut holds: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !holds().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
