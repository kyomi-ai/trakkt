// SPDX-License-Identifier: AGPL-3.0-or-later

//! Centralized WebSocket client for the Trakkt sync engine.
//!
//! Handles WebSocket connection lifecycle for the sync protocol only
//! (no chat, no message deduplication, no subscriber system).
//!
//! The client provides:
//! - `ConnectionState` — reactive signal tracking the connection lifecycle
//! - `WebSocketClient` — handle to the live connection, with `send()` and
//!   `on_message()` for the sync engine to hook into
//! - Automatic reconnection with exponential backoff (1s to 30s max)
//!
//! All types here use `web_sys::WebSocket` directly (browser-native API).
//! This module is gated to `wasm32` at the call site in `cache/mod.rs`.

use std::cell::RefCell;
use std::rc::Rc;

use leptos::prelude::*;
use send_wrapper::SendWrapper;
use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;
use web_sys::{CloseEvent, MessageEvent, WebSocket};

use trakkt_types::sync::SyncResponse;

/// WebSocket connection state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Connected,
    Reconnecting,
}

impl std::fmt::Display for ConnectionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disconnected => write!(f, "disconnected"),
            Self::Connecting => write!(f, "connecting"),
            Self::Connected => write!(f, "connected"),
            Self::Reconnecting => write!(f, "reconnecting"),
        }
    }
}

/// Callback type for incoming sync messages.
type MessageCallback = Box<dyn Fn(SyncResponse)>;

/// Base reconnect delay in milliseconds.
const BASE_RECONNECT_DELAY_MS: u32 = 1000;

/// Maximum reconnect delay in milliseconds (30 seconds).
const MAX_RECONNECT_DELAY_MS: u32 = 30_000;
/// Close code for a user who may not have this workspace's data
/// (`apps/server/src/routes/websocket.rs`).
const CLOSE_FORBIDDEN: u16 = 4003;

/// What follows a close this tab did not ask for.
#[derive(Debug, PartialEq, Eq)]
enum AfterClose {
    Reconnect,
    ReloadPage,
    Stop,
}

/// A refusal is final: a fresh token would be refused the same way. Only a page
/// that was being sent data reloads, so a page load that is refused outright
/// cannot reload in a loop.
fn after_close(code: u16, received_sync: bool) -> AfterClose {
    match (code, received_sync) {
        (CLOSE_FORBIDDEN, true) => AfterClose::ReloadPage,
        (CLOSE_FORBIDDEN, false) => AfterClose::Stop,
        _ => AfterClose::Reconnect,
    }
}

/// Shared mutable state for the WebSocket connection.
///
/// Wrapped in `Rc<RefCell<>>` because WASM is single-threaded and we need
/// interior mutability from multiple closures (event handlers, send).
struct WsState {
    /// The live WebSocket connection, if any.
    ws: Option<WebSocket>,
    /// Event handler closures — stored to prevent GC.
    _closures: Vec<JsValue>,
    /// Callback invoked on every incoming message.
    on_message: Option<MessageCallback>,
    /// Whether a `connect()` call is in progress (prevents concurrent connects).
    connecting: bool,
    /// Whether close was intentional (disconnect called).
    intentional_close: bool,
    /// Current reconnect attempt count.
    reconnect_attempts: u32,
    /// Whether this page has been sent any of the workspace's data, over this
    /// socket or relayed by the tab that holds it.
    received_sync: bool,
    /// Handle to the pending reconnect timeout (if any).
    reconnect_timeout: Option<SendWrapper<gloo_timers::callback::Timeout>>,
}

impl WsState {
    fn new() -> Self {
        Self {
            ws: None,
            _closures: Vec::new(),
            on_message: None,
            connecting: false,
            intentional_close: false,
            reconnect_attempts: 0,
            received_sync: false,
            reconnect_timeout: None,
        }
    }
}

/// Inner non-Send state handle. Wrapped in `SendWrapper` inside
/// `WebSocketClient` so Leptos context's `Send + Sync` bounds are satisfied
/// (WASM is single-threaded, so `SendWrapper` is a transparent no-op).
struct WsHandle {
    state: Rc<RefCell<WsState>>,
}

/// Handle to the WebSocket connection.
///
/// Cheaply `Clone`-able — the actual data lives behind a `StoredValue`.
/// Provide via context at the Layout level and access with
/// `expect_context::<WebSocketClient>()`.
#[derive(Clone)]
pub struct WebSocketClient {
    inner: StoredValue<SendWrapper<WsHandle>>,
    /// Reactive connection state signal.
    pub connection_state: ArcRwSignal<ConnectionState>,
}

impl WebSocketClient {
    /// Send a JSON message through the WebSocket.
    ///
    /// Returns `true` if sent successfully, `false` if not connected.
    pub fn send(&self, message: serde_json::Value) -> bool {
        self.inner.with_value(|handle| {
            let s = handle.state.borrow();
            if let Some(ref ws) = s.ws
                && ws.ready_state() == WebSocket::OPEN
                && let Ok(json) = serde_json::to_string(&message)
            {
                return ws.send_with_str(&json).is_ok();
            }
            false
        })
    }

    /// Register the message callback. Only one callback is supported — the
    /// sync engine is the sole consumer of incoming WebSocket messages.
    pub fn set_on_message(&self, callback: impl Fn(SyncResponse) + 'static) {
        self.inner.with_value(|handle| {
            handle.state.borrow_mut().on_message = Some(Box::new(callback));
        });
    }

    /// Record that the tab holding the socket relayed workspace data to this one.
    pub fn note_sync_data(&self) {
        self.inner.with_value(|handle| handle.state.borrow_mut().received_sync = true);
    }

    /// Open the socket on a handle built by [`disconnected`].
    ///
    /// Construction and dialing are separate so the leader tab can publish the
    /// handle into the reactive scope synchronously — pages resolve
    /// `WebSocketClient` from context at setup time — while the socket itself
    /// stays closed until the local cache has finished hydrating the store. A
    /// socket that does not exist cannot deliver a sync action that hydration
    /// would then wipe. See [`crate::cache::hydration_gate`].
    ///
    /// Dialing a handle that is already connecting or open is a no-op; use
    /// [`WebSocketClient::reconnect`] to replace a live connection.
    pub fn dial(&self, user_id: &str, workspace_id: &str, token: &str) {
        let state = self.inner.with_value(|handle| handle.state.clone());
        do_connect(
            state,
            self.connection_state.clone(),
            user_id,
            workspace_id,
            token,
        );
    }

    /// Reconnect with a new token (e.g., after fetching a JWT asynchronously).
    ///
    /// Closes the existing connection and opens a new one with the provided
    /// credentials. The `on_message` callback is preserved across reconnects.
    /// Cancels any pending auto-reconnect timeout before opening the connection.
    pub fn reconnect(&self, user_id: &str, workspace_id: &str, token: &str) {
        let state = self.inner.with_value(|handle| handle.state.clone());
        let conn_state = self.connection_state.clone();

        // Close existing connection without triggering auto-reconnect.
        {
            let mut s = state.borrow_mut();
            if let Some(ref ws) = s.ws {
                ws.set_onclose(None);
                ws.set_onerror(None);
                ws.set_onopen(None);
                let _ = ws.close();
            }
            s.ws = None;
            s._closures.clear();
            s.connecting = false;
            s.reconnect_attempts = 0;
            s.reconnect_timeout = None;
        }

        do_connect(state, conn_state, user_id, workspace_id, token);
    }

    /// Access the raw `Rc<RefCell<WsState>>` for internal operations.
    /// Only used within this module by `disconnect()`.
    fn with_state<R>(&self, f: impl FnOnce(&Rc<RefCell<WsState>>) -> R) -> R {
        self.inner.with_value(|handle| f(&handle.state))
    }
}

/// Build a WebSocket URL from the current page location.
///
/// Format: `ws[s]://host:port/ws/{workspace_id}_{user_id}?token={token}`
fn build_ws_url(user_id: &str, workspace_id: &str, token: &str) -> Result<String, String> {
    let window = web_sys::window().ok_or("no window")?;
    let location = window.location();

    let protocol = location.protocol().map_err(|_| "no protocol")?;
    let ws_protocol = if protocol == "https:" { "wss:" } else { "ws:" };

    let host = location.host().map_err(|_| "no host")?;

    Ok(format!(
        "{ws_protocol}//{host}/ws/{workspace_id}_{user_id}?token={token}"
    ))
}

/// Build a client handle with no socket behind it.
///
/// This is the only constructor: every tab creates its handle here and publishes
/// it into the reactive scope immediately, because pages resolve
/// `WebSocketClient` from context at setup time. A handle reports `Disconnected`
/// and drops anything sent through it until someone calls
/// [`WebSocketClient::dial`] on it, which only the leader tab does, and only
/// once the store has been hydrated.
///
/// Follower tabs never dial at all — the leader holds the workspace's single
/// socket and republishes what it applies over the broadcast channel.
pub fn disconnected() -> WebSocketClient {
    WebSocketClient {
        inner: StoredValue::new(SendWrapper::new(WsHandle {
            state: Rc::new(RefCell::new(WsState::new())),
        })),
        connection_state: ArcRwSignal::new(ConnectionState::Disconnected),
    }
}

/// Intentionally disconnect the WebSocket.
///
/// Nulls event handlers before closing to prevent spurious reconnect
/// triggers. Cancels any pending reconnect timeout.
pub fn disconnect(client: &WebSocketClient) {
    client.with_state(|state| {
        let mut s = state.borrow_mut();
        s.intentional_close = true;

        // Cancel any pending reconnect timeout
        s.reconnect_timeout = None;

        // Close the WebSocket
        if let Some(ref ws) = s.ws {
            ws.set_onclose(None);
            ws.set_onerror(None);
            ws.set_onmessage(None);
            ws.set_onopen(None);
            let _ = ws.close();
        }
        s.ws = None;
        s._closures.clear();
    });
    client.connection_state.set(ConnectionState::Disconnected);
}

/// Internal: perform the actual WebSocket connection.
fn do_connect(
    state: Rc<RefCell<WsState>>,
    connection_state: ArcRwSignal<ConnectionState>,
    user_id: &str,
    workspace_id: &str,
    token: &str,
) {
    // Guard against concurrent connect() calls.
    {
        let s = state.borrow();
        if s.connecting {
            tracing::info!("connect(): already connecting, skipping");
            return;
        }
        if let Some(ref ws) = s.ws && ws.ready_state() == WebSocket::OPEN {
            tracing::info!("connect(): already OPEN, skipping");
            return;
        }
    }

    // Set the guard and clean up any stale non-OPEN connection.
    {
        let mut s = state.borrow_mut();
        s.connecting = true;
        if let Some(ref ws) = s.ws {
            ws.set_onclose(None);
            ws.set_onerror(None);
            ws.set_onmessage(None);
            ws.set_onopen(None);
            let _ = ws.close();
        }
        s.ws = None;
        s._closures.clear();
    }

    connection_state.set(ConnectionState::Connecting);

    let url = match build_ws_url(user_id, workspace_id, token) {
        Ok(u) => {
            web_sys::console::log_1(&format!("[trakkt-sync] WS URL: {u}").into());
            u
        }
        Err(e) => {
            web_sys::console::error_1(&format!("[trakkt-sync] Failed to build WS URL: {e}").into());
            state.borrow_mut().connecting = false;
            connection_state.set(ConnectionState::Disconnected);
            schedule_reconnect(
                state,
                connection_state,
                user_id.to_owned(),
                workspace_id.to_owned(),
            );
            return;
        }
    };

    let ws = match WebSocket::new(&url) {
        Ok(ws) => {
            web_sys::console::log_1(&"[trakkt-sync] WebSocket::new succeeded".into());
            ws
        }
        Err(e) => {
            web_sys::console::error_1(&format!("[trakkt-sync] WebSocket::new FAILED: {:?}", e).into());
            state.borrow_mut().connecting = false;
            connection_state.set(ConnectionState::Disconnected);
            schedule_reconnect(
                state,
                connection_state,
                user_id.to_owned(),
                workspace_id.to_owned(),
            );
            return;
        }
    };

    let mut closures: Vec<JsValue> = Vec::new();

    // -- onopen ---------------------------------------------------------------
    let onopen_state = state.clone();
    let onopen_conn = connection_state.clone();
    let on_open = Closure::<dyn FnMut(JsValue)>::new(move |_event: JsValue| {
        web_sys::console::log_1(&"[trakkt-sync] WS OPEN - connected!".into());
        onopen_conn.set(ConnectionState::Connected);
        onopen_state.borrow_mut().reconnect_attempts = 0;
    });
    ws.set_onopen(Some(on_open.as_ref().unchecked_ref()));
    closures.push(on_open.into_js_value());

    // -- onmessage ------------------------------------------------------------
    let onmsg_state = state.clone();
    let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
        let Some(text) = event.data().as_string() else {
            return;
        };

        let raw: serde_json::Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => return,
        };
        let msg_type = raw.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if !matches!(msg_type, "sync_action" | "sync_complete" | "sync_reset") {
            return;
        }

        let msg: SyncResponse = match serde_json::from_value(raw) {
            Ok(m) => m,
            Err(e) => {
                web_sys::console::warn_1(&format!("[trakkt-sync] parse error: {e}").into());
                return;
            }
        };

        onmsg_state.borrow_mut().received_sync = true;
        let s = onmsg_state.borrow();
        if let Some(ref cb) = s.on_message {
            cb(msg);
        }
    });
    ws.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
    closures.push(on_message.into_js_value());

    // -- onerror --------------------------------------------------------------
    let onerr_conn = connection_state.clone();
    let on_error = Closure::<dyn FnMut(JsValue)>::new(move |e: JsValue| {
        web_sys::console::error_1(&format!("[trakkt-sync] WS ERROR: {:?}", e).into());
        onerr_conn.set(ConnectionState::Disconnected);
    });
    ws.set_onerror(Some(on_error.as_ref().unchecked_ref()));
    closures.push(on_error.into_js_value());

    // -- onclose --------------------------------------------------------------
    let onclose_state = state.clone();
    let onclose_conn = connection_state.clone();
    let uid_close = user_id.to_owned();
    let wid_close = workspace_id.to_owned();
    let on_close = Closure::<dyn FnMut(CloseEvent)>::new(move |event: CloseEvent| {
        let code = event.code();
        let reason = event.reason();
        web_sys::console::log_1(&format!("[trakkt-sync] WS CLOSED code={code} reason={reason}").into());

        onclose_conn.set(ConnectionState::Disconnected);
        onclose_state.borrow_mut().ws = None;

        let (intentional, received_sync) = {
            let s = onclose_state.borrow();
            (s.intentional_close, s.received_sync)
        };
        if intentional {
            return;
        }
        match after_close(code, received_sync) {
            AfterClose::Reconnect => schedule_reconnect(
                onclose_state.clone(),
                onclose_conn.clone(),
                uid_close.clone(),
                wid_close.clone(),
            ),
            // What is on screen is no longer the user's to see, or to keep
            // current: load the page again.
            AfterClose::ReloadPage => {
                if let Some(window) = web_sys::window()
                    && let Err(e) = window.location().reload()
                {
                    web_sys::console::error_1(&e);
                }
            }
            AfterClose::Stop => {}
        }
    });
    ws.set_onclose(Some(on_close.as_ref().unchecked_ref()));
    closures.push(on_close.into_js_value());

    // Store the connection and clear the connecting guard.
    let mut s = state.borrow_mut();
    s.ws = Some(ws);
    s._closures = closures;
    s.connecting = false;
}

/// Schedule a reconnect with exponential backoff.
///
/// Fetches a fresh JWT token before each reconnect attempt so expired
/// tokens don't cause an infinite 4001 reconnect loop.
///
/// Delay formula: `min(1000 * 2^attempt, 30000)`.
fn schedule_reconnect(
    state: Rc<RefCell<WsState>>,
    connection_state: ArcRwSignal<ConnectionState>,
    user_id: String,
    workspace_id: String,
) {
    let (intentional, attempts) = {
        let s = state.borrow();
        (s.intentional_close, s.reconnect_attempts)
    };

    if intentional {
        return;
    }

    let delay_ms = std::cmp::min(
        BASE_RECONNECT_DELAY_MS.saturating_mul(2u32.saturating_pow(attempts)),
        MAX_RECONNECT_DELAY_MS,
    );

    {
        let mut s = state.borrow_mut();
        s.reconnect_attempts = attempts + 1;
    }

    connection_state.set(ConnectionState::Reconnecting);

    tracing::info!(
        "WebSocket reconnect attempt {} in {}ms",
        attempts + 1,
        delay_ms,
    );

    let reconnect_state = state.clone();
    let reconnect_conn = connection_state.clone();
    let timeout = gloo_timers::callback::Timeout::new(delay_ms, move || {
        let rs = reconnect_state.clone();
        let rc = reconnect_conn.clone();
        let uid = user_id.clone();
        let wid = workspace_id.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let token = match crate::server_fns::auth::get_ws_token().await {
                Ok(t) if !t.is_empty() => t,
                _ => {
                    web_sys::console::warn_1(
                        &"[trakkt-sync] Failed to fetch fresh WS token, retrying".into(),
                    );
                    schedule_reconnect(rs, rc, uid, wid);
                    return;
                }
            };
            do_connect(rs, rc, &uid, &wid, &token);
        });
    });

    state.borrow_mut().reconnect_timeout = Some(SendWrapper::new(timeout));
}

#[cfg(test)]
mod wasm_tests {
    use super::*;
    use gloo_timers::callback::Timeout;
    use gloo_timers::future::TimeoutFuture;
    use std::cell::Cell;
    use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};

    wasm_bindgen_test_configure!(run_in_browser);

    #[wasm_bindgen_test]
    fn only_a_page_that_received_data_reloads_when_refused() {
        assert_eq!(after_close(CLOSE_FORBIDDEN, true), AfterClose::ReloadPage);
        assert_eq!(after_close(CLOSE_FORBIDDEN, false), AfterClose::Stop);
        for code in [1000, 1001, 1006, 4001, 4029] {
            assert_eq!(after_close(code, true), AfterClose::Reconnect);
            assert_eq!(after_close(code, false), AfterClose::Reconnect);
        }
    }

    #[wasm_bindgen_test]
    async fn explicit_reconnect_cancels_the_pending_browser_timeout() {
        let owner = Owner::new();
        owner.set();
        let client = disconnected();
        let retry_fired = Rc::new(Cell::new(false));

        // Retain a real pending Gloo timeout exactly where schedule_reconnect
        // stores it, observing its callback without fetching a JWT from a server.
        client.with_state(|state| {
            let retry_fired = retry_fired.clone();
            state.borrow_mut().reconnect_timeout =
                Some(SendWrapper::new(Timeout::new(0, move || {
                    retry_fired.set(true)
                })));
        });

        client.reconnect(
            "timer-test-user",
            "timer-test-workspace",
            "timer-test-token",
        );

        // Close only the newly dialed socket, without disconnect()'s timeout
        // cancellation, so its network events cannot schedule another retry
        // against the browser test harness while we observe the original timer.
        client.with_state(|state| {
            let mut state = state.borrow_mut();
            let ws = state
                .ws
                .take()
                .expect("explicit reconnect creates a socket");
            ws.set_onclose(None);
            ws.set_onerror(None);
            ws.set_onmessage(None);
            ws.set_onopen(None);
            ws.close()
                .expect("closing the test socket before network callbacks");
            state._closures.clear();
        });

        // This later browser timer proves we yielded past the pending callback's
        // deadline; merely checking that the Option is empty would not do that.
        TimeoutFuture::new(10).await;
        assert!(
            !retry_fired.get(),
            "explicit reconnect must cancel the pending retry"
        );
        disconnect(&client);
    }
}
