// SPDX-License-Identifier: AGPL-3.0-or-later

//! A proxy in front of the test Redis that can stop answering.
//!
//! Used beside `redis_support`, by the tests that need it.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use super::redis_support::redis_url;

/// A stand-in for the network in front of Redis.
pub struct Proxy {
    /// Names the Redis behind the proxy.
    pub url: String,
    /// While `false`, connections are still accepted and nothing sent either way
    /// arrives, so nothing ever answers.
    pub answering: watch::Sender<bool>,
    /// How many connections have been accepted.
    pub accepted: Arc<AtomicUsize>,
}

pub async fn proxy(answering: bool) -> Proxy {
    let (answering, is_answering) = watch::channel(answering);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("redis://{}", listener.local_addr().expect("address"));
    let upstream = redis_url().trim_start_matches("redis://").to_string();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&accepted);
    tokio::spawn(async move {
        while let Ok((inbound, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            let outbound = TcpStream::connect(&upstream).await.expect("reach Redis");
            let (from_client, to_client) = inbound.into_split();
            let (from_redis, to_redis) = outbound.into_split();
            tokio::spawn(forward(from_client, to_redis, is_answering.clone()));
            tokio::spawn(forward(from_redis, to_client, is_answering.clone()));
        }
    });
    Proxy { url, answering, accepted }
}

async fn forward(
    mut from: impl AsyncReadExt + Unpin,
    mut to: impl AsyncWriteExt + Unpin,
    answering: watch::Receiver<bool>,
) {
    let mut bytes = [0; 16 * 1024];
    while let Ok(read @ 1..) = from.read(&mut bytes).await {
        if *answering.borrow() && to.write_all(&bytes[..read]).await.is_err() {
            break;
        }
    }
}
