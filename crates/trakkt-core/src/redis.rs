// SPDX-License-Identifier: AGPL-3.0-or-later

//! The connection every Redis command goes over.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use redis::aio::{ConnectionLike, ConnectionManager, MultiplexedConnection};
use redis::{Cmd, ErrorKind, Pipeline, RedisError, RedisFuture, RedisResult, Value};
use tokio::time::Instant;

/// Longest one Redis command may take, connecting included.
///
/// Commands are issued while a request is being served. Without a limit, a
/// connection that no longer answers would hold the request open for good.
pub const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(3);

/// A connection being opened, or the open one. Everyone who needs it while it
/// is being opened waits on the same attempt.
type Connection = Shared<BoxFuture<'static, Result<MultiplexedConnection, Arc<RedisError>>>>;

/// The shared Redis connection. Cheap to clone; clones share it.
///
/// It connects when a command needs it, and drops the connection when anything
/// fails, so that the next command connects afresh. Nothing reconnects in the
/// background, and no command is repeated unless the caller asks for that with
/// [`RedisPool::query_repeatable`].
///
/// This is used instead of the crate's `ConnectionManager`, which keeps a failed
/// reconnect, and never tries again, unless it failed on the network: one
/// rejected password left every later command failing.
///
/// A command whose caller gives up cannot shift replies onto later commands:
/// `MultiplexedConnection` pairs each reply with its command and discards the
/// ones nobody is waiting for.
#[derive(Clone)]
pub struct RedisPool {
    inner: Arc<Inner>,
}

struct Inner {
    client: redis::Client,
    connection: Mutex<Option<Connection>>,
}

impl RedisPool {
    fn new(client: redis::Client) -> Self {
        Self {
            inner: Arc::new(Inner {
                client,
                connection: Mutex::new(None),
            }),
        }
    }

    /// Run a pipeline that is safe to run twice, such as one that only
    /// publishes.
    ///
    /// A connection that was already open may turn out to be dead only when it
    /// is used, as after a Redis restart, so the pipeline is then run once more
    /// on a new one. A connection that could not be opened is not tried again.
    /// Both runs share one [`ATTEMPT_TIMEOUT`].
    pub async fn query_repeatable(&self, pipeline: &Pipeline) -> RedisResult<()> {
        let deadline = Instant::now() + ATTEMPT_TIMEOUT;
        let was_open = self
            .slot()
            .as_ref()
            .is_some_and(|connection| matches!(connection.peek(), Some(Ok(_))));
        let run = async || {
            self.run(deadline, async |mut connection| {
                let replies = connection
                    .req_packed_commands(pipeline, 0, pipeline.len())
                    .await?;
                for reply in replies {
                    reply.extract_error()?;
                }
                Ok(())
            })
            .await
        };
        let first = run().await;
        if first.is_err() && was_open && Instant::now() < deadline {
            run().await
        } else {
            first
        }
    }

    /// Run `command` on the connection, opening it if need be, and drop the
    /// connection if anything fails before `deadline`.
    async fn run<T>(
        &self,
        deadline: Instant,
        command: impl AsyncFnOnce(MultiplexedConnection) -> RedisResult<T>,
    ) -> RedisResult<T> {
        let connection = self.connection();
        let reply = tokio::time::timeout_at(deadline, async {
            let open = connection.clone().await.map_err(|e| {
                RedisError::from((e.kind(), "cannot connect to Redis", e.to_string()))
            })?;
            command(open).await
        })
        .await
        .unwrap_or_else(|_| {
            Err(RedisError::from((ErrorKind::IoError, "Redis did not answer in time")))
        });

        if reply.is_err() {
            let mut slot = self.slot();
            // Another command may have replaced it already.
            if slot.as_ref().is_some_and(|current| current.ptr_eq(&connection)) {
                *slot = None;
            }
        }
        reply
    }

    fn connection(&self) -> Connection {
        self.slot()
            .get_or_insert_with(|| {
                let client = self.inner.client.clone();
                async move {
                    client
                        .get_multiplexed_async_connection()
                        .await
                        .map_err(Arc::new)
                }
                .boxed()
                .shared()
            })
            .clone()
    }

    /// The lock is never held across an await, and nothing under it can panic.
    fn slot(&self) -> std::sync::MutexGuard<'_, Option<Connection>> {
        self.inner
            .connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl ConnectionLike for RedisPool {
    fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
        self.run(Instant::now() + ATTEMPT_TIMEOUT, async move |mut connection| {
            connection.req_packed_command(cmd).await?.extract_error()
        })
        .boxed()
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        cmd: &'a Pipeline,
        offset: usize,
        count: usize,
    ) -> RedisFuture<'a, Vec<Value>> {
        self.run(Instant::now() + ATTEMPT_TIMEOUT, async move |mut connection| {
            connection
                .req_packed_commands(cmd, offset, count)
                .await?
                .into_iter()
                .map(Value::extract_error)
                .collect()
        })
        .boxed()
    }

    fn get_db(&self) -> i64 {
        self.inner.client.get_connection_info().redis.db
    }
}

/// Create the shared connection for the given URL.
///
/// Waits for Redis first, with the crate's own schedule of retries, and fails if
/// it never answers.
pub async fn create_pool(redis_url: &str) -> crate::Result<RedisPool> {
    let client = redis::Client::open(redis_url)
        .map_err(|e| crate::Error::Internal(format!("invalid redis URL: {e}")))?;

    // The patient wait, on a connection that is then dropped.
    ConnectionManager::new(client.clone())
        .await
        .map_err(|e| crate::Error::Internal(format!("redis connection failed: {e}")))?;

    tracing::info!("Redis connection ready");
    Ok(RedisPool::new(client))
}

/// Run a PING command — useful for health endpoints.
pub async fn ping(conn: &mut RedisPool) -> crate::Result<()> {
    redis::cmd("PING")
        .query_async::<String>(conn)
        .await
        .map_err(|e| crate::Error::Internal(format!("redis ping failed: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    /// How long the test waits for Redis before declaring it unreachable.
    ///
    /// `create_pool` first waits for Redis with exponential backoff and takes
    /// roughly eight minutes to give up.  That behaviour is correct for
    /// production callers — a server should wait for its Redis to come up — so
    /// the bound is applied here, at the call site that wants to fail fast.
    const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

    /// Opens a connection manager against a live Redis and PINGs it.
    ///
    /// This test needs a real Redis listening on `REDIS_URL` (default
    /// `redis://localhost:6381`).  Run it explicitly:
    ///
    /// ```text
    /// cargo test -p trakkt-core -- --ignored
    /// ```
    ///
    /// # Why `#[ignore]` rather than skipping when Redis is absent
    ///
    /// The tempting alternative is to catch the connection error and return
    /// early.  Don't.  A test that returns early prints `test_redis_connects
    /// ... ok`, which is indistinguishable from a run where Redis *was* present
    /// and the code genuinely worked.  The day `create_pool` or `ping` breaks,
    /// every machine without Redis — which is most of them — would report
    /// success.  `#[ignore]` prints `1 ignored`, which says plainly that nothing
    /// was verified.  Please do not "improve" this into a silent skip.
    ///
    /// # Why port 6381 and not 6379
    ///
    /// 6381 is deliberate, not a typo.  These projects allocate Redis ports in a
    /// ladder by role — 6379 production, 6380 local development, 6381 tests — so
    /// that a test run can never reach a Redis the developer is using for
    /// something else.  Pointing this at the default 6379 would make the test
    /// talk to whatever Redis happens to be running.  Set `REDIS_URL` to
    /// override.
    ///
    /// Note that the Redis rungs look to be shared *between* projects, unlike
    /// the Postgres ones: the development rung is held by another project's
    /// Redis, so 6381 is most likely one shared test Redis rather than Trakkt's
    /// own.  That is tolerable here only because this test opens a connection
    /// and PINGs — it reads and writes no key, so two projects landing on it at
    /// once cannot corrupt each other.  A test that stores anything needs a
    /// rung of its own established first.
    ///
    /// Postgres does **not** follow the same scheme; do not infer its ports
    /// from these.  It is allocated per project as well as per role, and
    /// `test_helpers::dual_backend::DEFAULT_PG_TEST_URL` is where those rungs
    /// are recorded.  Until TRA-10002 this paragraph asserted that Postgres ran
    /// 5432/5433/5434 "which is why `Config::test_config` points at 5434" — a
    /// justification for a rung that belongs to another project's test
    /// database, and that `test_config` no longer names.
    #[tokio::test]
    #[ignore = "requires a live Redis; run with `cargo test -p trakkt-core -- --ignored`"]
    async fn test_redis_connects() {
        let cfg = Config::test_config();
        let url = cfg.redis_url.as_deref().unwrap_or("redis://localhost:6381");

        let mut pool = match tokio::time::timeout(CONNECT_TIMEOUT, create_pool(url)).await {
            Ok(result) => result.expect("redis should connect"),
            Err(_elapsed) => panic!(
                "no Redis answered at {url} within {}s — start one (e.g. \
                 `podman run --rm -p 6381:6379 docker.io/library/redis:7-alpine`) or point \
                 REDIS_URL at an existing instance",
                CONNECT_TIMEOUT.as_secs()
            ),
        };

        ping(&mut pool).await.expect("ping should succeed");
    }
}
