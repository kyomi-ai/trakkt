// SPDX-License-Identifier: AGPL-3.0-or-later

//! Redis connection manager via the `redis` crate.

use std::time::Duration;

use redis::aio::{ConnectionManager, ConnectionManagerConfig};

/// Type alias for the Redis connection manager.
///
/// `ConnectionManager` reconnects by itself: a command that finds the
/// connection gone fails and starts one new attempt. It is cheaply cloneable
/// (internally Arc'd).
pub type RedisPool = ConnectionManager;

/// Longest one attempt to connect to Redis may take.
///
/// A server that accepts the connection and never answers would otherwise hold
/// the attempt, and the request waiting on it, open for good.
pub const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(3);

/// Create a Redis connection manager from the given URL.
///
/// Waits for Redis first, with the crate's own schedule of retries, and fails if
/// it never answers. The manager returned makes one attempt per reconnect, so
/// its commands fail at once while Redis is away. Commands are issued while a
/// request is being served, and with the crate's default of six retries, waiting
/// up to a minute between them, one issued during an outage is held for several
/// minutes, and can still be waiting well after Redis is back.
pub async fn create_pool(redis_url: &str) -> crate::Result<RedisPool> {
    let client = redis::Client::open(redis_url)
        .map_err(|e| crate::Error::Internal(format!("invalid redis URL: {e}")))?;
    let failed = |e| crate::Error::Internal(format!("redis connection failed: {e}"));

    // The patient wait, on a connection that is then dropped.
    ConnectionManager::new(client.clone()).await.map_err(failed)?;

    let config = ConnectionManagerConfig::new()
        .set_number_of_retries(0)
        .set_connection_timeout(ATTEMPT_TIMEOUT);
    let manager = ConnectionManager::new_with_config(client, config)
        .await
        .map_err(failed)?;

    tracing::info!("Redis connection manager ready");
    Ok(manager)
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
