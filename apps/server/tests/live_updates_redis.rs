// SPDX-License-Identifier: AGPL-3.0-or-later

//! Live updates survive Redis going away and coming back.
//!
//! Each test drives the real WebSocket route with a client that does what the
//! browser does: it reconnects when its socket closes and asks for everything
//! after its sync cursor.
//!
//! These tests stop and start a real Redis, so they are `#[ignore]`d. Run them
//! against a throwaway container, one at a time (they share it):
//!
//! ```text
//! docker run -d --name trakkt-test-redis -p 127.0.0.1:16390:6379 redis:7-alpine
//! TEST_REDIS_URL=redis://127.0.0.1:16390 TEST_REDIS_CONTAINER=trakkt-test-redis \
//!     cargo test -p trakkt-server --test live_updates_redis -- --include-ignored --test-threads=1
//! ```

pub mod common;
mod redis_proxy;
mod redis_support;

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

use redis_proxy::proxy;
use redis_support::{docker, eventually, redis_url, start_redis};
use trakkt_auth::jwt::TokenKind;
use trakkt_auth::sync_log_service::{self, SyncAudience};
use trakkt_auth::websocket::WebSocketManager;
use trakkt_core::test_helpers::channel::recv_soon;
use trakkt_core::test_helpers::{seed_user, seed_workspace};
use trakkt_server::state::AppState;
use trakkt_types::sync::{SyncActionType, SyncResponse};

const USER: &str = "usr_live";
const WORKSPACE: &str = "ws-live";
const CHANNEL: &str = "ws:user:usr_live";

// ─── Redis ───────────────────────────────────────────────────────────────────

/// How many connections are subscribed to the test user's channel.
async fn listeners() -> i64 {
    let client = redis::Client::open(redis_url()).expect("redis URL");
    let mut conn = client
        .get_multiplexed_async_connection()
        .await
        .expect("connect to Redis");
    let (_, count): (String, i64) = redis::cmd("PUBSUB")
        .arg("NUMSUB")
        .arg(CHANNEL)
        .query_async(&mut conn)
        .await
        .expect("PUBSUB NUMSUB");
    count
}

// ─── Server ──────────────────────────────────────────────────────────────────

struct Server {
    state: AppState,
    address: std::net::SocketAddr,
}

/// A server that publishes at `publish_url` and whose listeners subscribe at
/// `subscribe_url`.
async fn server_at(publish_url: String, subscribe_url: String) -> Server {
    let mut state = common::test_state().await;
    seed_user(&state.db, USER, "live@example.test")
        .await
        .expect("seed a user");
    seed_workspace(&state.db, WORKSPACE, USER)
        .await
        .expect("seed a workspace");
    let pool = trakkt_core::redis::create_pool(&publish_url)
        .await
        .expect("connect to Redis");
    state.ws_manager = WebSocketManager::new(Some((pool, subscribe_url)), state.db.clone());

    let router = axum::Router::new()
        .route(
            "/ws/{user_id}",
            axum::routing::get(trakkt_server::routes::websocket::ws_handler),
        )
        .with_state(state.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move { axum::serve(listener, router).await });

    Server { state, address }
}

async fn server() -> Server {
    server_at(redis_url(), redis_url()).await
}

/// Record a change and send it live, as a mutation does after committing.
async fn change(server: &Server, id: &str) {
    let sync_id = sync_log_service::write_sync_entry(
        &server.state.db,
        "label",
        id,
        WORKSPACE,
        SyncAudience::Workspace,
        SyncActionType::Delete,
        None,
    )
    .await
    .expect("record the change");
    sync_log_service::broadcast_sync_action(
        &server.state.ws_manager,
        WORKSPACE,
        "label",
        id,
        SyncActionType::Delete,
        None,
        sync_id,
    )
    .await;
}

// ─── Client ──────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Seen {
    changes: HashSet<String>,
    connections: usize,
    catch_ups: usize,
}

/// One open browser tab. Dropping it closes its socket for good.
struct Tab {
    seen: Arc<Mutex<Seen>>,
    task: JoinHandle<()>,
}

impl Tab {
    fn open(server: &Server) -> Self {
        let token = trakkt_auth::jwt::create_access_token_str(
            USER,
            &server.state.config.jwt_secret,
            60,
            TokenKind::LiveConnection,
            Default::default(),
        )
        .expect("mint a live connection token");
        let url = format!(
            "ws://{}/ws/{WORKSPACE}_{USER}?token={token}",
            server.address
        );
        let seen = Arc::new(Mutex::new(Seen::default()));
        let recorded = Arc::clone(&seen);
        let task = tokio::spawn(async move {
            let mut cursor = 0;
            loop {
                let (mut socket, _) = tokio_tungstenite::connect_async(&url)
                    .await
                    .expect("open the socket");
                recorded.lock().expect("lock").connections += 1;
                let request = serde_json::json!({"type": "sync_delta", "last_sync_id": cursor});
                // A socket the server has already closed shows up below.
                let _ = socket.send(Message::text(request.to_string())).await;
                while let Some(Ok(message)) = socket.next().await {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    match serde_json::from_str::<SyncResponse>(&text) {
                        Ok(SyncResponse::SyncAction(action)) => {
                            recorded
                                .lock()
                                .expect("lock")
                                .changes
                                .insert(action.entity_id);
                        }
                        Ok(SyncResponse::SyncComplete { last_sync_id }) => {
                            cursor = last_sync_id;
                            recorded.lock().expect("lock").catch_ups += 1;
                        }
                        Ok(SyncResponse::SyncReset) => panic!("unexpected sync_reset"),
                        // The connect heartbeat.
                        Err(_) => {}
                    }
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });
        Self { seen, task }
    }

    /// Open a tab and wait until it is caught up, which with Redis up also
    /// means its listener is subscribed.
    async fn ready(server: &Server) -> Self {
        let tab = Self::open(server);
        eventually("the first catch-up", async || tab.catch_ups() > 0).await;
        tab
    }

    async fn sees(&self, id: &str) {
        eventually(&format!("a tab to see {id}"), async || {
            self.seen.lock().expect("lock").changes.contains(id)
        })
        .await;
    }

    fn connections(&self) -> usize {
        self.seen.lock().expect("lock").connections
    }

    fn catch_ups(&self) -> usize {
        self.seen.lock().expect("lock").catch_ups
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        self.task.abort();
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread")]
#[ignore = "stops and starts the Redis at TEST_REDIS_URL"]
async fn open_tabs_receive_changes_made_during_and_after_an_outage() {
    start_redis().await;
    let server = server().await;
    let tabs = [Tab::ready(&server).await, Tab::ready(&server).await];
    assert_eq!(listeners().await, 1, "two tabs share one listener");
    change(&server, "before").await;
    for tab in &tabs {
        tab.sees("before").await;
    }

    docker("stop");
    change(&server, "during").await;
    start_redis().await;
    for tab in &tabs {
        tab.sees("during").await;
    }
    change(&server, "after").await;
    for tab in &tabs {
        tab.sees("after").await;
        assert_eq!(tab.connections(), 2, "one reconnect for one outage");
    }
    assert_eq!(listeners().await, 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "stops and starts the Redis at TEST_REDIS_URL"]
async fn a_tab_opened_while_redis_is_down_is_served_and_then_kept_live() {
    start_redis().await;
    let server = server().await;

    docker("stop");
    change(&server, "before-opening").await;
    let tabs = [Tab::open(&server), Tab::open(&server)];
    for tab in &tabs {
        tab.sees("before-opening").await;
    }
    change(&server, "during").await;
    start_redis().await;
    for tab in &tabs {
        tab.sees("during").await;
    }
    change(&server, "after").await;
    for tab in &tabs {
        tab.sees("after").await;
    }
    assert_eq!(listeners().await, 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "stops and starts the Redis at TEST_REDIS_URL"]
async fn closing_the_last_tab_leaves_no_listener() {
    start_redis().await;
    let server = server().await;

    // Closed while Redis is up.
    let tab = Tab::ready(&server).await;
    drop(tab);
    eventually("the listener to end", async || listeners().await == 0).await;

    // Closed while Redis is down.
    let tab = Tab::ready(&server).await;
    docker("stop");
    drop(tab);
    eventually("the server to notice", async || {
        server.state.ws_manager.local_connection_count() == 0
    })
    .await;
    start_redis().await;
    // Longer than the longest wait between two attempts.
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(listeners().await, 0, "a cancelled listener came back");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "stops and starts the Redis at TEST_REDIS_URL"]
async fn connections_arriving_and_leaving_together_share_one_listener() {
    start_redis().await;
    let server = server().await;
    let manager = &server.state.ws_manager;

    for _ in 0..200 {
        let [first, second] = [(); 2].map(|()| {
            let manager = manager.clone();
            tokio::spawn(async move { manager.connect(USER).expect("connect") })
        });
        let first = first.await.expect("connect task");
        let second = second.await.expect("connect task");

        // One leaves while another arrives.
        let leaving = {
            let manager = manager.clone();
            tokio::spawn(async move {
                manager.disconnect(USER, first.id);
                manager.disconnect(USER, second.id);
            })
        };
        let third = manager.connect(USER).expect("connect");
        leaving.await.expect("disconnect task");
        third.first_subscribe.finished().await;
        // Dropping a cancelled task's socket is asynchronous.
        eventually("exactly one listener", async || listeners().await == 1).await;
        manager.disconnect(USER, third.id);
    }
    eventually("no listener", async || listeners().await == 0).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "restarts the Redis at TEST_REDIS_URL"]
async fn the_first_publish_after_a_restart_is_not_lost() {
    start_redis().await;
    // A second server that only publishes: it holds no connections, so nothing
    // but its own publishing tells it that Redis went away.
    let publisher = server().await;
    change(&publisher, "warm").await;
    docker("restart");
    start_redis().await;

    let listener = server().await;
    let mut conn = listener.state.ws_manager.connect(USER).expect("connect");
    recv_soon(&mut conn.rx, "the connect heartbeat").await;
    eventually("the listener", async || listeners().await == 1).await;

    publisher
        .state
        .ws_manager
        .send_to_user_raw(USER, "first")
        .await;
    assert_eq!(recv_soon(&mut conn.rx, "the first publish").await, "first");
}

/// Give the workspace four members besides the test user.
async fn enrol_more_members(server: &Server) {
    for member in ["usr_second", "usr_third", "usr_fourth", "usr_fifth"] {
        seed_user(&server.state.db, member, &format!("{member}@example.test"))
            .await
            .expect("seed a member");
        trakkt_core::db_execute!(
            &server.state.db,
            "INSERT INTO workspace_users (workspace_id, user_id) VALUES ($1, $2)",
            WORKSPACE,
            member
        )
        .expect("enrol a member");
    }
}

/// With Redis not answering at all, a change must cost one wait, not one for
/// each member.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "starts the Redis container behind TEST_REDIS_URL"]
async fn a_redis_that_stops_answering_costs_a_change_one_wait_however_many_members() {
    start_redis().await;
    let network = proxy(true).await;
    let server = server_at(network.url.clone(), redis_url()).await;
    enrol_more_members(&server).await;
    let tab = Tab::ready(&server).await;
    change(&server, "open").await;
    tab.sees("open").await;

    network.answering.send(false).expect("proxy is running");
    // The first waits on the open connection, the second on a new one.
    for id in ["silent", "still-silent"] {
        let started = Instant::now();
        change(&server, id).await;
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{id} took {:?}",
            started.elapsed()
        );
    }
    network.answering.send(true).expect("proxy is running");
    change(&server, "answering").await;
    tab.sees("answering").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "stops and starts the Redis at TEST_REDIS_URL"]
async fn a_change_is_served_promptly_while_redis_is_down() {
    start_redis().await;
    let server = server().await;
    enrol_more_members(&server).await;
    let tab = Tab::ready(&server).await;

    docker("stop");
    // The first change finds the connection dead; the later ones find a
    // reconnect that has failed.
    for id in ["first", "second", "third"] {
        let started = Instant::now();
        change(&server, id).await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{id} took {:?}",
            started.elapsed()
        );
    }

    start_redis().await;
    tab.sees("third").await;
    change(&server, "back").await;
    tab.sees("back").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "starts the Redis container behind TEST_REDIS_URL"]
async fn a_redis_that_never_answers_does_not_hold_up_sync() {
    start_redis().await;
    let network = proxy(false).await;
    let server = server_at(redis_url(), network.url.clone()).await;
    change(&server, "before-opening").await;

    let opened = Instant::now();
    let tab = Tab::ready(&server).await;
    assert!(
        opened.elapsed() < Duration::from_secs(8),
        "sync waited {:?}",
        opened.elapsed()
    );
    tab.sees("before-opening").await;
    // Published while no listener is subscribed.
    change(&server, "unheard").await;

    assert!(network.accepted.load(Ordering::SeqCst) > 0, "nothing went through the proxy");
    network.answering.send(true).expect("proxy is running");
    tab.sees("unheard").await;
    change(&server, "after").await;
    tab.sees("after").await;
}
