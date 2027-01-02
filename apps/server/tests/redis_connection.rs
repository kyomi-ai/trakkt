// SPDX-License-Identifier: AGPL-3.0-or-later

//! The shared Redis connection when Redis refuses it, stops answering, or a
//! caller gives up.
//!
//! These tests need a real Redis in a container, so they are `#[ignore]`d. Run
//! them against a throwaway one, one at a time (they share it):
//!
//! ```text
//! docker run -d --name trakkt-test-redis -p 127.0.0.1:16390:6379 redis:7-alpine
//! TEST_REDIS_URL=redis://127.0.0.1:16390 TEST_REDIS_CONTAINER=trakkt-test-redis \
//!     cargo test -p trakkt-server --test redis_connection -- --include-ignored --test-threads=1
//! ```

mod redis_proxy;
mod redis_support;

use futures_util::FutureExt;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use redis_proxy::proxy;
use redis_support::{redis_url, start_redis};
use trakkt_auth::websocket::WebSocketManager;
use trakkt_core::{KVPool, create_kv_store, redis::create_pool};

const USER: &str = "usr_connection";

async fn store(url: &str) -> KVPool {
    create_kv_store(Some(create_pool(url).await.expect("connect to Redis")))
}

/// One rejected reconnect must not leave the connection broken once the password
/// works again.
#[tokio::test]
#[ignore = "starts the Redis container behind TEST_REDIS_URL"]
async fn publishing_and_the_store_recover_after_a_rejected_password() {
    start_redis().await;
    let url = redis_url();
    let admin_client = redis::Client::open(url.as_str()).expect("redis URL");
    let mut admin = admin_client
        .get_multiplexed_async_connection()
        .await
        .expect("connect to Redis");
    let mut set_password = async |password: &str| {
        redis::cmd("ACL")
            .arg(&["SETUSER", "rotated", "reset", "on", password, "~*", "&*", "+@all"])
            .query_async::<()>(&mut admin)
            .await
            .expect("set the password");
        redis::cmd("CLIENT")
            .arg(&["KILL", "USER", "rotated"])
            .query_async::<i64>(&mut admin)
            .await
            .expect("close the user's connections");
    };
    set_password(">pw").await;
    let as_user = url.replace("redis://", "redis://rotated:pw@");

    let kv = store(&as_user).await;
    let db = trakkt_core::test_helpers::test_pool()
        .await
        .expect("in-memory SQLite pool");
    let publisher = create_pool(&as_user).await.expect("connect to Redis");
    let manager = WebSocketManager::new(Some((publisher, url.clone())), db);
    let mut channel = admin_client.get_async_pubsub().await.expect("pub/sub");
    channel
        .subscribe(format!("ws:user:{USER}"))
        .await
        .expect("subscribe");
    let mut published = channel.on_message();

    kv.set("test:rotated", "1", Some(60)).await.expect("store");
    manager.send_to_user_raw(USER, "before").await;

    set_password(">another").await;
    for _ in 0..3 {
        assert!(kv.set("test:rotated", "2", Some(60)).await.is_err());
        manager.send_to_user_raw(USER, "rejected").await;
    }

    set_password(">pw").await;
    kv.set("test:rotated", "3", Some(60))
        .await
        .expect("the store stayed broken");
    manager.send_to_user_raw(USER, "after").await;

    for expected in ["before", "after"] {
        let message = tokio::time::timeout(Duration::from_secs(5), published.next())
            .await
            .expect("publishing stayed broken")
            .expect("subscription");
        assert_eq!(message.get_payload::<String>().expect("payload"), expected);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "starts the Redis container behind TEST_REDIS_URL"]
async fn requests_waiting_for_a_connection_share_one_attempt() {
    start_redis().await;
    let network = proxy(true).await;
    let kv = store(&network.url).await;
    network.answering.send(false).expect("proxy is running");
    let before = network.accepted.load(Ordering::SeqCst);

    let started = Instant::now();
    let requests: Vec<_> = (0..20)
        .map(|_| {
            let kv = kv.clone();
            tokio::spawn(async move { kv.get("test:shared").await })
        })
        .collect();
    for request in requests {
        assert!(request.await.expect("request").is_err());
    }
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "20 requests took {:?}",
        started.elapsed()
    );
    assert_eq!(network.accepted.load(Ordering::SeqCst) - before, 1);

    network.answering.send(true).expect("proxy is running");
    kv.get("test:shared").await.expect("connect again");
}

/// A connection that dies without being closed must not hold a request.
#[tokio::test]
#[ignore = "starts the Redis container behind TEST_REDIS_URL"]
async fn an_open_connection_that_stops_answering_is_replaced() {
    start_redis().await;
    let network = proxy(true).await;
    let kv = store(&network.url).await;
    kv.set("test:silent", "1", Some(60)).await.expect("store");

    network.answering.send(false).expect("proxy is running");
    let started = Instant::now();
    assert!(kv.get("test:silent").await.is_err());
    assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());

    network.answering.send(true).expect("proxy is running");
    let started = Instant::now();
    assert_eq!(
        kv.get("test:silent").await.expect("a new connection"),
        Some("1".to_string())
    );
    assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
}

#[tokio::test]
#[ignore = "starts the Redis container behind TEST_REDIS_URL"]
async fn a_caller_that_gives_up_does_not_shift_replies() {
    start_redis().await;
    let kv = store(&redis_url()).await;
    let key = |i: usize| format!("test:reply:{i}");
    for i in 0..=100 {
        kv.set(&key(i), &i.to_string(), Some(60)).await.expect("store");
    }
    for i in 0..100 {
        // Polled once, which sends the command, and then dropped.
        let abandoned = kv.get(&key(i)).now_or_never();
        assert!(abandoned.is_none(), "round {i}: answered {abandoned:?} at once");
        assert_eq!(
            kv.get(&key(i + 1)).await.expect("read"),
            Some((i + 1).to_string())
        );
    }
}
