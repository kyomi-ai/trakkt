// SPDX-License-Identifier: AGPL-3.0-or-later

//! WebSocket connection manager with optional Redis pub/sub for multi-replica delivery.
//!
//! Each pod tracks its local WebSocket connections in a `DashMap`.
//!
//! Two operating modes:
//! - **Multi-replica** (`REDIS_URL` set): Cross-pod delivery goes through Redis
//!   PUBLISH/SUBSCRIBE on `ws:user:{user_id}`. Each user with at least one local
//!   connection has a background Redis subscriber. Subscriber delivers incoming
//!   messages to all local WS connections for that user. When the last connection
//!   for a user closes, the subscriber is cancelled. Until then it never gives
//!   up: after losing Redis it subscribes again and closes the user's
//!   connections, so that each client reconnects and asks for what it missed.
//! - **Single-instance** (`REDIS_URL` absent): Messages are delivered directly
//!   to local connections — no pub/sub overhead, no external dependency.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use futures_util::StreamExt;
use trakkt_core::redis::ATTEMPT_TIMEOUT;
use trakkt_core::{DbPool, RedisPool, WebSocketMessage};
use tokio::sync::{mpsc, watch, Notify};
use tokio::task::JoinHandle;

/// Maximum number of WebSocket connections allowed per user.
/// Prevents a single user from exhausting server resources.
const MAX_CONNECTIONS_PER_USER: usize = 10;

/// Capacity of the bounded mpsc channel between the WebSocket manager
/// and each connection's outbound task. A client that lets this fill is not
/// keeping up; its connection is terminated rather than served a message with
/// a hole in it (see [`WebSocketManager::deliver_to_local_user`]).
const WS_CHANNEL_CAPACITY: usize = 1024;

/// Wait before the first retry of a failed or lost subscription.
const SUBSCRIBE_RETRY_MIN: Duration = Duration::from_millis(250);

/// Longest wait between two subscription attempts.
const SUBSCRIBE_RETRY_MAX: Duration = Duration::from_secs(5);

/// Sender half of an mpsc channel — the WS endpoint writes received
/// `axum::extract::ws::Message` items to this.
pub type WsSender = mpsc::Sender<String>;

/// Signal that asks a connection's socket tasks to shut down.
///
/// Firing it is the only way the manager can close a socket: since the
/// connection's own `tx` lives in its receive task for the connection's whole
/// lifetime, dropping the manager's sender (or removing the connection from
/// the map) never closes the outbound channel.
pub type KillSignal = Arc<Notify>;

/// Marks a connection as mid-catch-up (a bootstrap or delta stream in flight).
///
/// A catch-up stream writes with `send().await`, so it keeps the outbound
/// channel at capacity for as long as it runs — on a large workspace that is
/// thousands of frames. Every live edit landing in that window would otherwise
/// see a full buffer and kill a connection that is working exactly as intended.
/// Set it with [`CatchUpGuard`], never by hand.
pub type CatchUpFlag = Arc<AtomicBool>;

/// Marks a connection as catching up for as long as the guard is alive.
///
/// The flag has to be cleared on *every* exit path — a connection left flagged
/// would be permanently exempt from disconnect-on-full, silently reinstating
/// the message loss this whole mechanism exists to prevent. `Drop` covers the
/// early returns, the `?`s and a task aborted mid-stream; a manual reset does
/// not. It does not cover a panic here: the release profile sets
/// `panic = "abort"`, so the process dies before any destructor runs — which
/// clears the flag anyway, along with everything else.
///
/// One connection is never catching up twice at once: its socket task awaits
/// each client message before reading the next, so the streams are sequential.
pub struct CatchUpGuard(CatchUpFlag);

impl CatchUpGuard {
    /// Flag `flag`'s connection as catching up until the returned guard drops.
    pub fn new(flag: &CatchUpFlag) -> Self {
        flag.store(true, Ordering::Release);
        Self(Arc::clone(flag))
    }
}

impl Drop for CatchUpGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Monotonically increasing ID for connection deduplication.
static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);

/// A tracked WebSocket connection (sender + unique ID + kill signal).
#[derive(Debug, Clone)]
pub struct TrackedConnection {
    pub id: u64,
    pub sender: WsSender,
    /// Fired to tear this connection down; see [`KillSignal`].
    pub kill: KillSignal,
    /// Set while this connection is being caught up; see [`CatchUpFlag`].
    pub catching_up: CatchUpFlag,
}

impl PartialEq for TrackedConnection {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for TrackedConnection {}

impl Hash for TrackedConnection {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

/// Everything a caller needs to drive one registered WebSocket connection.
///
/// `rx` feeds the connection's outbound socket task. `tx` addresses *this*
/// connection alone — request/response traffic (sync bootstrap, delta,
/// complete, reset) must use it so a response is never fanned out to the
/// user's other connections, which would corrupt their sync watermarks.
pub struct ConnectionHandle {
    /// Unique ID of this connection, required to `disconnect()` it later.
    pub id: u64,
    /// Receiving end of the connection's outbound queue.
    pub rx: mpsc::Receiver<String>,
    /// Sending end of the connection's outbound queue.
    pub tx: WsSender,
    /// Fired by the manager when this connection must be torn down. The caller
    /// owns the teardown: it has to stop driving the socket when this fires,
    /// otherwise the connection lives on unregistered and deaf.
    pub kill: KillSignal,
    /// The caller must hold a [`CatchUpGuard`] on this for the whole of any
    /// bootstrap or delta stream it writes to `tx`, or that stream's own
    /// backpressure will get the connection killed.
    pub catching_up: CatchUpFlag,
    /// The caller must await this before reading anything the client will rely
    /// on to be complete; see [`FirstSubscribe`].
    pub first_subscribe: FirstSubscribe,
}

/// Lets a connection wait until its user's listener has tried to subscribe.
///
/// A catch-up read made before `SUBSCRIBE` is acknowledged can miss a change
/// published in between: too late for the read, too early for the listener.
/// Waiting closes that gap. The wait ends once the first attempt has finished,
/// whether or not it succeeded: with Redis down the client is served from the
/// database, and the listener closes the connection once it does subscribe.
pub struct FirstSubscribe(Option<watch::Receiver<bool>>);

impl FirstSubscribe {
    /// Returns at once without Redis, or once an attempt has already finished.
    pub async fn finished(self) {
        if let Some(mut attempted) = self.0 {
            // An error means the listener was cancelled, which happens only
            // when the user's last connection has gone: nothing left to wait for.
            let _ = attempted.wait_for(|finished| *finished).await;
        }
    }
}

/// One user's Redis listener task.
struct Subscriber {
    task: JoinHandle<()>,
    /// Becomes `true` when the first subscribe attempt has finished.
    attempted: watch::Receiver<bool>,
}

/// Redis pub/sub channel prefix for user messages.
const REDIS_CHANNEL_PREFIX: &str = "ws:user:";

/// Internal shared state behind Arc (cheap clones).
struct Inner {
    /// Local WS connections per user_id.
    connections: DashMap<String, HashSet<TrackedConnection>>,
    /// Redis subscriber per user_id, present exactly while the user has an
    /// entry in `connections`. Lock order: `connections`, then `subscribers`.
    subscribers: DashMap<String, Subscriber>,
    /// `Some` = multi-replica mode (Redis pub/sub enabled).
    /// `None` = single-instance mode (direct local delivery, no pub/sub).
    /// Tuple is (shared connection for PUBLISH, redis_url for subscriber connections).
    redis: Option<(RedisPool, String)>,
    /// Database pool (for broadcast_to_workspace — queries workspace_users).
    db: DbPool,
}

/// Unified WebSocket manager. Cheaply cloneable (inner Arc).
#[derive(Clone)]
pub struct WebSocketManager {
    inner: Arc<Inner>,
}

impl WebSocketManager {
    /// Create a new manager.
    ///
    /// Pass `Some((pool, url))` to enable multi-replica Redis pub/sub mode.
    /// Pass `None` to run in single-instance mode with direct local delivery.
    pub fn new(redis: Option<(RedisPool, String)>, db: DbPool) -> Self {
        Self {
            inner: Arc::new(Inner {
                connections: DashMap::new(),
                subscribers: DashMap::new(),
                redis,
                db,
            }),
        }
    }

    /// Register a new WebSocket connection for a user.
    ///
    /// Returns a [`ConnectionHandle`] on success, or `Err` if the user has
    /// reached `MAX_CONNECTIONS_PER_USER`. The caller should forward items from
    /// `handle.rx` to the actual WebSocket sink, and use `handle.tx` to address
    /// this connection alone.
    ///
    /// Starts a Redis subscriber if this is the first connection for the user.
    pub fn connect(&self, user_id: &str) -> Result<ConnectionHandle, String> {
        let conn_id = NEXT_CONNECTION_ID.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel(WS_CHANNEL_CAPACITY);
        let kill: KillSignal = Arc::new(Notify::new());
        let catching_up: CatchUpFlag = Arc::new(AtomicBool::new(false));

        // The entry stays locked until the connection is registered and has a
        // listener, so that neither another `connect()` nor a `disconnect()`
        // can come in between and start a second listener or cancel this one.
        let attempted = {
            let mut conns = self
                .inner
                .connections
                .entry(user_id.to_string())
                .or_default();

            // Prune stale connections before checking the limit.
            // A connection is stale when its mpsc sender is closed (the outbound
            // task dropped the receiver — e.g., after a server restart killed the
            // TCP socket). Without this, dead connections count toward the limit
            // and block new connections indefinitely.
            let before = conns.len();
            conns.retain(|c| !c.sender.is_closed());
            let pruned = before - conns.len();
            if pruned > 0 {
                tracing::info!(
                    user_id,
                    pruned,
                    remaining = conns.len(),
                    "Pruned stale WebSocket connections"
                );
            }

            // Enforce per-user connection limit.
            if conns.len() >= MAX_CONNECTIONS_PER_USER {
                tracing::warn!(
                    user_id,
                    limit = MAX_CONNECTIONS_PER_USER,
                    "WebSocket connection rejected: per-user limit reached"
                );
                return Err("per-user connection limit reached".into());
            }

            conns.insert(TrackedConnection {
                id: conn_id,
                sender: tx.clone(),
                kill: Arc::clone(&kill),
                catching_up: Arc::clone(&catching_up),
            });

            // Start a Redis subscriber if the user has none (multi-replica mode only).
            self.inner.redis.as_ref().map(|(_, redis_url)| {
                self.inner
                    .subscribers
                    .entry(user_id.to_string())
                    .or_insert_with(|| self.start_redis_subscriber(user_id, redis_url))
                    .attempted
                    .clone()
            })
        };

        // Send heartbeat immediately (directly, not via Redis).
        let heartbeat = WebSocketMessage::new(trakkt_core::MessageType::Heartbeat);
        if let Ok(json) = serde_json::to_string(&heartbeat) {
            self.deliver_to_local_user(user_id, &json);
        }

        Ok(ConnectionHandle {
            id: conn_id,
            rx,
            tx,
            kill,
            catching_up,
            first_subscribe: FirstSubscribe(attempted),
        })
    }

    /// Unregister a WebSocket connection.
    ///
    /// If this was the last connection for the user, cancels the Redis subscriber.
    ///
    /// The subscriber is cancelled inside `remove_if`, while the user's entry is
    /// still locked, so `connect()` cannot register a connection that then loses
    /// its listener.
    pub fn disconnect(&self, user_id: &str, connection_id: u64) {
        // Step 1: Remove the specific connection (holds shard write lock during get_mut).
        if let Some(mut conns) = self.inner.connections.get_mut(user_id) {
            conns.retain(|c| c.id != connection_id);
        }

        // Step 2: Atomically remove the entry only if still empty.
        self.inner.connections.remove_if(user_id, |_, conns| {
            let empty = conns.is_empty();
            if empty && let Some((_, subscriber)) = self.inner.subscribers.remove(user_id) {
                subscriber.task.abort();
            }
            empty
        });
    }

    // ── Delivery (private) ────────────────────────────────────────────────

    /// Route a pre-serialized JSON message to users.
    ///
    /// The caller doesn't know or care whether delivery uses Redis pub/sub
    /// (multi-pod) or direct local dispatch (single-instance). This is the
    /// single decision point for that routing.
    async fn deliver(&self, user_ids: &[&str], json: &str) {
        if let Some((redis, _)) = &self.inner.redis {
            // One request for all of them: a request waits on this, and with
            // Redis unreachable it must not wait once per recipient.
            // If a repeat delivers a message twice, the client applies the
            // change twice, which is harmless: sync actions are upserts and
            // deletes.
            let mut publish = redis::pipe();
            for user_id in user_ids {
                publish
                    .cmd("PUBLISH")
                    .arg(format!("{REDIS_CHANNEL_PREFIX}{user_id}"))
                    .arg(json);
            }
            if !user_ids.is_empty()
                && let Err(e) = redis.query_repeatable(&publish).await
            {
                tracing::error!("Redis PUBLISH to {} users failed: {e}", user_ids.len());
            }
        } else {
            for user_id in user_ids {
                self.deliver_to_local_user(user_id, json);
            }
        }
    }

    // ── Public send methods ─────────────────────────────────────────────

    /// Send a typed WebSocketMessage to a user.
    pub async fn send_to_user(&self, user_id: &str, message: WebSocketMessage) {
        let json = match serde_json::to_string(&message) {
            Ok(j) => j,
            Err(e) => {
                tracing::error!("Failed to serialize WS message: {e}");
                return;
            }
        };
        self.deliver(&[user_id], &json).await;
    }

    /// Send a pre-serialized JSON string to a user.
    pub async fn send_to_user_raw(&self, user_id: &str, json: &str) {
        self.deliver(&[user_id], json).await;
    }

    /// Broadcast a message to all members of a workspace.
    ///
    /// Serializes once, delivers to each member. Optionally excludes one
    /// user (typically the sender to avoid echo).
    pub async fn broadcast_to_workspace(
        &self,
        workspace_id: &str,
        message: WebSocketMessage,
        exclude_user_id: Option<&str>,
    ) {
        let json = match serde_json::to_string(&message) {
            Ok(j) => j,
            Err(e) => {
                tracing::error!("Failed to serialize WS message for broadcast: {e}");
                return;
            }
        };

        let members: Vec<(String,)> = match trakkt_core::db_fetch_all!(
            &self.inner.db,
            (String,),
            "SELECT user_id FROM workspace_users WHERE workspace_id = $1",
            workspace_id
        ) {
            Ok(rows) => rows,
            Err(e) => {
                tracing::error!("Failed to query workspace members for broadcast: {e}");
                return;
            }
        };

        let recipients: Vec<&str> = members
            .iter()
            .map(|(member,)| member.as_str())
            .filter(|member| exclude_user_id != Some(*member))
            .collect();
        self.deliver(&recipients, &json).await;
    }

    /// Broadcast a pre-serialized JSON string to all members of a workspace.
    ///
    /// Same as `broadcast_to_workspace` but accepts raw JSON instead of a
    /// `WebSocketMessage`. Used by the sync protocol to broadcast
    /// `SyncResponse` messages that don't wrap in the `WebSocketMessage` envelope.
    pub async fn broadcast_raw_to_workspace(
        &self,
        workspace_id: &str,
        json: &str,
    ) {
        self.deliver_raw_to_recipients(
            "SELECT user_id FROM workspace_users WHERE workspace_id = $1",
            workspace_id,
            "workspace members",
            json,
        )
        .await;
    }

    /// Broadcast a pre-serialized JSON string to the *current* members of one
    /// team.
    ///
    /// The team counterpart of [`Self::broadcast_raw_to_workspace`], and the
    /// live half of the `team_members` predicate in
    /// `sync_log_service::ENTRIES_SINCE_SQL`. The recipient set is deliberately
    /// the same one that predicate admits — `team_members` as it stands right
    /// now, with no `workspace_users` join — so a member cannot be sent a frame
    /// live that their next delta would withhold, or the reverse. Changing this
    /// query without changing that predicate re-opens TRA-10039.
    ///
    /// "Current" is resolved here, at delivery time, and delivery runs strictly
    /// after the mutation's transaction commits (see
    /// `sync_log_service::SyncBatch::commit_and_deliver`). That ordering is what
    /// makes membership changes made by the same transaction visible to this
    /// read — and it is also mandatory, because this read reaches the pool,
    /// which an open transaction on SQLite is holding the only connection to.
    pub async fn broadcast_raw_to_team_members(&self, team_id: &str, json: &str) {
        self.deliver_raw_to_recipients(
            "SELECT user_id FROM team_members WHERE team_id = $1",
            team_id,
            "team members",
            json,
        )
        .await;
    }

    /// Resolve a recipient set with `sql` and deliver `json` to every user in
    /// it.
    ///
    /// `sql` must select exactly one `user_id` column and take exactly one bind
    /// parameter, which `scope_id` supplies. `scope` names the recipient set in
    /// the log line a failed resolve emits, which is the only trace a dropped
    /// broadcast leaves — delivery is best-effort and nothing here propagates.
    async fn deliver_raw_to_recipients(&self, sql: &str, scope_id: &str, scope: &str, json: &str) {
        let recipients: Vec<(String,)> =
            match trakkt_core::db_fetch_all!(&self.inner.db, (String,), sql, scope_id) {
                Ok(rows) => rows,
                Err(e) => {
                    tracing::error!("Failed to query {scope} for broadcast: {e}");
                    return;
                }
            };

        let recipients: Vec<&str> = recipients.iter().map(|(user,)| user.as_str()).collect();
        self.deliver(&recipients, json).await;
    }

    /// Get the count of local connections across all users on this pod.
    pub fn local_connection_count(&self) -> usize {
        self.inner
            .connections
            .iter()
            .map(|entry| entry.value().len())
            .sum()
    }

    /// Start a Redis subscriber for a user. Runs in a background tokio task
    /// until [`Self::disconnect`] cancels it.
    ///
    /// IMPORTANT: the shared connection (`RedisPool`) does NOT support SUBSCRIBE.
    /// We must create a fresh `redis::Client` for the subscriber connection.
    fn start_redis_subscriber(&self, user_id: &str, redis_url: &str) -> Subscriber {
        let user_id = user_id.to_string();
        let channel = format!("{REDIS_CHANNEL_PREFIX}{user_id}");
        let redis_url = redis_url.to_string();
        let manager = self.clone();
        let (attempt_finished, attempted) = watch::channel(false);

        let task = tokio::spawn(async move {
            // Set once anything published to this user may have gone unheard.
            let mut missed = false;
            let mut retry_in = SUBSCRIBE_RETRY_MIN;
            loop {
                let attempt = tokio::time::timeout(
                    // Bounds the subscribe too: sync waits for the first
                    // attempt to finish (see `FirstSubscribe`).
                    ATTEMPT_TIMEOUT,
                    subscribe(&redis_url, &channel),
                )
                .await;
                match attempt {
                    Ok(Ok(mut pubsub)) => {
                        // Only now that we are listening: a client told to
                        // reconnect any earlier could catch up and still miss a
                        // change made before the subscription took effect.
                        if missed {
                            manager.close_connections(&user_id);
                        }
                        attempt_finished.send_replace(true);
                        retry_in = SUBSCRIBE_RETRY_MIN;
                        tracing::debug!("Redis subscriber started for {user_id} on {channel}");

                        let mut stream = pubsub.on_message();
                        while let Some(msg) = stream.next().await {
                            let payload: String = match msg.get_payload() {
                                Ok(p) => p,
                                Err(e) => {
                                    tracing::warn!("Bad Redis pub/sub payload for {user_id}: {e}");
                                    continue;
                                }
                            };
                            manager.deliver_to_local_user(&user_id, &payload);
                        }
                        tracing::warn!("Redis subscription to {channel} was lost");
                    }
                    Ok(Err(e)) => tracing::error!("Redis SUBSCRIBE to {channel} failed: {e}"),
                    Err(_) => tracing::error!("Redis SUBSCRIBE to {channel} timed out"),
                }
                missed = true;
                attempt_finished.send_replace(true);
                tokio::time::sleep(retry_in).await;
                retry_in = (retry_in * 2).min(SUBSCRIBE_RETRY_MAX);
            }
        });

        Subscriber { task, attempted }
    }

    /// Close every local connection of a user. Each client reconnects and asks
    /// for everything after its sync cursor, which is how it receives changes
    /// that were published while nobody was listening.
    fn close_connections(&self, user_id: &str) {
        if let Some(mut conns) = self.inner.connections.get_mut(user_id) {
            tracing::info!(
                user_id,
                connections = conns.len(),
                "Closing WebSocket connections so that they catch up on missed changes"
            );
            for conn in conns.drain() {
                // `notify_one` leaves a permit behind; see `deliver_to_local_user`.
                conn.kill.notify_one();
            }
        }
    }

    /// Deliver a JSON-encoded message to all local WebSocket connections for a user.
    ///
    /// Uses `try_send` so one connection can never block delivery to the others.
    ///
    /// A full channel means the client is not draining its socket. Dropping the
    /// message there would lose a sync frame permanently and invisibly — the
    /// client's cursor only advances on `SyncComplete`, so nothing would ever
    /// re-fetch it. Instead the connection is killed and unregistered: the
    /// client reconnects and delta-syncs from its cursor, which recovers the
    /// missed change. Closed connections are unregistered as before.
    ///
    /// The exception is a connection mid-catch-up. A bootstrap or delta stream
    /// writes with `send().await`, so it holds the channel at capacity for its
    /// whole run; killing on `Full` there would kill every client loading a
    /// large workspace while anyone is editing it, and the client would
    /// reconnect straight back into the same bootstrap. Dropping the frame is
    /// safe *only* in that window: the in-flight stream's `SyncComplete`
    /// watermark was read before this change landed, so the client's cursor
    /// ends up below it and a later delta re-delivers it — bounded staleness,
    /// not permanent loss.
    ///
    /// Known residual: the flag clears when `SyncComplete` is queued, while the
    /// channel may still hold ~1024 undrained frames, so an edit in that gap
    /// can still kill the connection. Drain time is short and the client
    /// recovers by reconnecting, so this is accepted rather than overlooked.
    ///
    /// This is also the delivery path the Redis subscriber uses, so slow
    /// consumers are handled identically in single-pod and multi-pod mode.
    fn deliver_to_local_user(&self, user_id: &str, json: &str) {
        let mut stale_ids: Vec<u64> = Vec::new();

        if let Some(conns) = self.inner.connections.get(user_id) {
            for conn in conns.value().iter() {
                match conn.sender.try_send(json.to_string()) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        stale_ids.push(conn.id);
                    }
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        if conn.catching_up.load(Ordering::Acquire) {
                            tracing::warn!(
                                user_id,
                                connection_id = conn.id,
                                "WebSocket send buffer full during catch-up, dropping live frame"
                            );
                            continue;
                        }
                        tracing::warn!(
                            user_id,
                            connection_id = conn.id,
                            "WebSocket send buffer full, disconnecting slow sync consumer"
                        );
                        // `notify_one` leaves a permit behind, so the socket
                        // task is torn down even if it has not started waiting
                        // on the signal yet.
                        conn.kill.notify_one();
                        stale_ids.push(conn.id);
                    }
                }
            }
        }

        // Unregister the connections that are closed or being killed.
        if !stale_ids.is_empty()
            && let Some(mut conns) = self.inner.connections.get_mut(user_id)
        {
            conns.retain(|c| !stale_ids.contains(&c.id));
        }
    }
}

/// Open a dedicated Redis connection subscribed to `channel`.
async fn subscribe(redis_url: &str, channel: &str) -> redis::RedisResult<redis::aio::PubSub> {
    let mut pubsub = redis::Client::open(redis_url)?.get_async_pubsub().await?;
    pubsub.subscribe(channel).await?;
    Ok(pubsub)
}

impl std::fmt::Debug for WebSocketManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebSocketManager")
            .field("local_users", &self.inner.connections.len())
            .field("local_connections", &self.local_connection_count())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trakkt_core::test_helpers::channel::recv_soon;

    /// Single-instance manager (no Redis) backed by a throwaway in-memory DB.
    /// None of the paths exercised here run a query; the pool only satisfies
    /// `WebSocketManager::new`.
    async fn test_manager() -> WebSocketManager {
        let db = DbPool::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite pool");
        WebSocketManager::new(None, db)
    }

    /// `connect()` heartbeats every local connection of the user, so a receiver
    /// starts with one frame per connect that happened after it registered.
    /// Drain them so the assertions below only observe test traffic.
    async fn drain_heartbeats(rx: &mut mpsc::Receiver<String>, expected: usize) {
        for drained in 0..expected {
            let frame = recv_soon(
                rx,
                &format!("connect heartbeat {} of {expected}", drained + 1),
            )
            .await;
            let parsed: WebSocketMessage =
                serde_json::from_str(&frame).expect("heartbeat frame is a WebSocketMessage");
            assert!(
                matches!(parsed.msg_type, trakkt_core::MessageType::Heartbeat),
                "expected heartbeat, got {frame}"
            );
        }
    }

    #[tokio::test]
    async fn connection_sender_addresses_only_its_own_connection() {
        let manager = test_manager().await;
        let user_id = "usr_two_browsers";

        let mut first = manager.connect(user_id).expect("first connection");
        let mut second = manager.connect(user_id).expect("second connection");

        // `first` saw its own connect heartbeat plus the one `second` triggered.
        drain_heartbeats(&mut first.rx, 2).await;
        drain_heartbeats(&mut second.rx, 1).await;

        first
            .tx
            .send("bootstrap-for-first".to_string())
            .await
            .expect("send to the first connection");

        assert_eq!(
            recv_soon(&mut first.rx, "the first connection's own bootstrap frame").await,
            "bootstrap-for-first"
        );
        assert!(
            matches!(second.rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
            "the second connection must not observe the first connection's sync traffic"
        );
    }

    #[tokio::test]
    async fn live_broadcast_still_reaches_every_connection_of_the_user() {
        let manager = test_manager().await;
        let user_id = "usr_two_browsers";

        let mut first = manager.connect(user_id).expect("first connection");
        let mut second = manager.connect(user_id).expect("second connection");

        drain_heartbeats(&mut first.rx, 2).await;
        drain_heartbeats(&mut second.rx, 1).await;

        manager.deliver_to_local_user(user_id, "workspace-broadcast");

        assert_eq!(
            recv_soon(&mut first.rx, "the broadcast reaching the first connection").await,
            "workspace-broadcast"
        );
        assert_eq!(
            recv_soon(&mut second.rx, "the broadcast reaching the second connection").await,
            "workspace-broadcast"
        );
    }

    /// Queue messages until the connection's outbound channel refuses more.
    /// The connection is left registered — only its buffer is full.
    fn saturate(handle: &ConnectionHandle) {
        let mut queued = 0;
        while handle.tx.try_send("backlog".to_string()).is_ok() {
            queued += 1;
        }
        assert!(
            queued > 0,
            "expected to queue at least one message before the buffer filled"
        );
    }

    /// A connection that fired its kill signal must be torn down promptly; the
    /// signal carries a permit, so this resolves without the socket task having
    /// been waiting beforehand.
    async fn assert_killed(handle: &ConnectionHandle, what: &str) {
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            handle.kill.notified(),
        )
        .await
        .unwrap_or_else(|_| panic!("{what}: kill signal was never fired"));
    }

    #[tokio::test]
    async fn saturated_connection_is_killed_and_unregistered() {
        let manager = test_manager().await;
        let user_id = "usr_slow_client";

        // The connect heartbeat is never read, so the buffer only fills up.
        let slow = manager.connect(user_id).expect("connection");
        saturate(&slow);
        assert_eq!(manager.local_connection_count(), 1);

        manager.deliver_to_local_user(user_id, "workspace-broadcast");

        assert_eq!(
            manager.local_connection_count(),
            0,
            "a connection that cannot take its sync frame must be unregistered"
        );
        assert_killed(&slow, "saturated connection").await;
    }

    #[tokio::test]
    async fn saturated_connection_survives_while_it_is_catching_up() {
        let manager = test_manager().await;
        let user_id = "usr_bootstrapping_client";

        // A bootstrap stream holds the channel at capacity for its whole run.
        let loading = manager.connect(user_id).expect("connection");
        let _catching_up = CatchUpGuard::new(&loading.catching_up);
        saturate(&loading);

        manager.deliver_to_local_user(user_id, "workspace-broadcast");

        assert_eq!(
            manager.local_connection_count(),
            1,
            "a connection mid-catch-up must stay registered when a live frame cannot fit"
        );
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(100),
                loading.kill.notified(),
            )
            .await
            .is_err(),
            "a connection mid-catch-up must not be killed"
        );
    }

    #[tokio::test]
    async fn a_finished_catch_up_no_longer_exempts_the_connection() {
        let manager = test_manager().await;
        let user_id = "usr_finished_bootstrap";

        let slow = manager.connect(user_id).expect("connection");
        // The guard's scope is the stream; once it ends the exemption ends.
        {
            let _catching_up = CatchUpGuard::new(&slow.catching_up);
        }
        saturate(&slow);

        manager.deliver_to_local_user(user_id, "workspace-broadcast");

        assert_eq!(
            manager.local_connection_count(),
            0,
            "the exemption must not outlive the catch-up stream"
        );
        assert_killed(&slow, "connection that finished catching up").await;
    }

    #[tokio::test]
    async fn one_saturated_connection_does_not_cost_a_healthy_one_its_frame() {
        let manager = test_manager().await;
        let user_id = "usr_two_browsers";

        let slow = manager.connect(user_id).expect("first connection");
        let mut healthy = manager.connect(user_id).expect("second connection");

        drain_heartbeats(&mut healthy.rx, 1).await;
        saturate(&slow);

        manager.deliver_to_local_user(user_id, "workspace-broadcast");

        assert_eq!(
            recv_soon(
                &mut healthy.rx,
                "the broadcast reaching the connection that is keeping up"
            )
            .await,
            "workspace-broadcast",
            "a healthy connection must still get the frame"
        );
        assert_eq!(
            manager.local_connection_count(),
            1,
            "only the saturated connection should be unregistered"
        );
        assert_killed(&slow, "saturated connection").await;
    }
}
