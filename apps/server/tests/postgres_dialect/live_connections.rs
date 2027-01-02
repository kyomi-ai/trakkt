// SPDX-License-Identifier: AGPL-3.0-or-later

//! The live connections, over real sockets on the router the server builds.

use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
use trakkt_core::{DbPool, db_execute, dual_backend_test, sql_compat};
use trakkt_server::state::AppState;

use super::{
    USER, WORKSPACE, create_issue, seed_tenancy, server_pages::WithFrontend,
    sign_in_support,
    tokens::{connect_app, live_token, token_with_claims},
};

const TITLE: &str = "visible to members only";
const REFUSED: u16 = 4001;
const FORBIDDEN: u16 = 4003;

type Socket = tokio_tungstenite::WebSocketStream<
    tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
>;

/// A server for `state` on a port of its own.
async fn serve(state: &AppState) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a port");
    let address = listener.local_addr().expect("the bound address");
    let service = trakkt_server::wrap_service(trakkt_server::build_router(state.clone()));
    tokio::spawn(async move { axum::serve(listener, service).await.expect("serve") });
    address
}

/// What a connection is sent until it closes, finishes a sync or goes quiet.
struct Received {
    text: String,
    closed: Option<u16>,
}

async fn receive(socket: &mut Socket) -> Received {
    let mut text = String::new();
    loop {
        let next = tokio::time::timeout(std::time::Duration::from_secs(2), socket.next()).await;
        match next {
            Err(_) | Ok(None) | Ok(Some(Err(_))) => return Received { text, closed: None },
            Ok(Some(Ok(Message::Close(frame)))) => {
                return Received { text, closed: frame.map(|f| u16::from(f.code)) };
            }
            Ok(Some(Ok(Message::Text(frame)))) => {
                text.push_str(&frame);
                if frame.contains("sync_complete") {
                    return Received { text, closed: None };
                }
            }
            Ok(Some(Ok(_))) => {}
        }
    }
}

async fn open(address: std::net::SocketAddr, path: &str) -> Socket {
    tokio_tungstenite::connect_async(format!("ws://{address}{path}"))
        .await
        .expect("upgrade")
        .0
}

async fn open_live(address: std::net::SocketAddr, workspace: &str, user: &str, token: &str) -> Socket {
    open(address, &format!("/ws/{workspace}_{user}?token={token}")).await
}

async fn open_agent(address: std::net::SocketAddr, token: &str) -> Socket {
    let mut request = format!("ws://{address}/ws/connect/agent")
        .into_client_request()
        .expect("a request");
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {token}").parse().expect("a header"),
    );
    tokio_tungstenite::connect_async(request)
        .await
        .expect("upgrade")
        .0
}

async fn request(socket: &mut Socket, message: &'static str) -> Received {
    // A refused connection may already be closed, which `receive` then reports.
    let _ = socket.send(Message::text(message)).await;
    receive(socket).await
}

async fn bootstrap(socket: &mut Socket) -> Received {
    request(socket, r#"{"type":"sync_bootstrap"}"#).await
}

async fn setup(db: &DbPool) -> (WithFrontend, std::net::SocketAddr) {
    seed_tenancy(db).await;
    create_issue(db, TITLE).await;
    let state = sign_in_support::state_on(db).await;
    let address = serve(&state).await;
    (state, address)
}

/// The token of a website session for the seeded user.
async fn web_token(state: &AppState) -> String {
    let cookie = sign_in_support::sign_in(state, USER).await;
    cookie.split_once('=').expect("a cookie pair").1.to_owned()
}

dual_backend_test! {
    /// A member is sent the workspace's data.
    async fn live_connection_accepts_a_member_of_the_workspace(db) {
        let (state, address) = setup(db).await;
        let token = live_token(&state, USER).await;
        let mut socket = open_live(address, WORKSPACE, USER, &token).await;
        let received = bootstrap(&mut socket).await;
        assert!(received.text.contains(TITLE), "{}", received.text);
        assert_eq!(received.closed, None);
    }
}

dual_backend_test! {
    /// Only a workspace's members are sent its data.
    async fn live_connection_serves_the_members_of_the_workspace_it_names(db) {
        let (state, address) = setup(db).await;
        trakkt_core::test_helpers::seed_user(db, "usr_other", "other@example.test")
            .await
            .expect("seed another user");
        trakkt_core::test_helpers::seed_workspace(db, "ws_other", "usr_other")
            .await
            .expect("seed the other user's workspace");
        let token = live_token(&state, "usr_other").await;
        for path in [
            format!("/ws/{WORKSPACE}_usr_other?token={token}"),
            format!("/ws/ws_unknown_usr_other?token={token}"),
            format!("/ws/usr_other?token={token}"),
        ] {
            let mut socket = open(address, &path).await;
            let received = bootstrap(&mut socket).await;
            assert!(!received.text.contains(TITLE), "{path}: {}", received.text);
            assert_eq!(received.closed, Some(FORBIDDEN), "{path}");
        }
    }
}

dual_backend_test! {
    /// A connection is served while the account and the membership are active.
    async fn live_connection_serves_active_members(db) {
        let (state, address) = setup(db).await;
        let token = live_token(&state, USER).await;
        let bf = sql_compat::bool_false(db.is_postgres());
        let endings = [
            format!("DELETE FROM workspace_users WHERE user_id = '{USER}'"),
            format!("UPDATE workspace_users SET active = {bf} WHERE user_id = '{USER}'"),
            format!("UPDATE users SET active = {bf} WHERE user_id = '{USER}'"),
        ];
        let bt = sql_compat::bool_true(db.is_postgres());
        for ending in &endings {
            for message in [
                r#"{"type":"sync_bootstrap"}"#,
                r#"{"type":"sync_delta","last_sync_id":0}"#,
            ] {
                let mut open_before = open_live(address, WORKSPACE, USER, &token).await;
                let first = bootstrap(&mut open_before).await;
                assert!(first.text.contains(TITLE), "{}", first.text);

                db_execute!(db, ending).expect("end the access");
                let after = request(&mut open_before, message).await;
                assert!(!after.text.contains(TITLE), "{ending}: {}", after.text);
                assert_eq!(after.closed, Some(FORBIDDEN), "{ending} {message}");

                let mut open_after = open_live(address, WORKSPACE, USER, &token).await;
                let refused = receive(&mut open_after).await;
                assert_eq!(refused.closed, Some(FORBIDDEN), "{ending}");

                db_execute!(db, &format!("DELETE FROM workspace_users WHERE user_id = '{USER}'"))
                    .expect("clear the membership");
                db_execute!(db, &format!(
                    "INSERT INTO workspace_users (workspace_id, user_id, role, active) \
                     VALUES ('{WORKSPACE}', '{USER}', 'workspace_admin', {bt})"
                )).expect("restore the membership");
                db_execute!(db, &format!("UPDATE users SET active = {bt} WHERE user_id = '{USER}'"))
                    .expect("restore the account");
            }
        }
    }
}

dual_backend_test! {
    /// The sync connection takes a live connection token.
    async fn live_connection_accepts_a_live_connection_token(db) {
        let (state, address) = setup(db).await;
        let app = connect_app(&state, USER).await;
        let unnamed = token_with_claims(&state, USER, serde_json::json!({}));
        for (case, token) in [
            ("an app's token", app.access_token),
            ("a website session", web_token(&state).await),
            ("a token that names no use", unnamed),
        ] {
            let mut socket = open_live(address, WORKSPACE, USER, &token).await;
            let received = bootstrap(&mut socket).await;
            assert!(!received.text.contains(TITLE), "{case}: {}", received.text);
            assert_eq!(received.closed, Some(REFUSED), "{case}");
        }
    }
}

dual_backend_test! {
    /// The terminal connection takes a live connection token.
    async fn terminal_connection_accepts_a_live_connection_token(db) {
        let (state, address) = setup(db).await;
        let live = live_token(&state, USER).await;
        let mut socket = open(address, &format!("/ws/connect/terminal?token={live}")).await;
        let received = receive(&mut socket).await;
        assert!(received.text.contains("agent_status"), "{}", received.text);
        assert_eq!(received.closed, None);

        let app = connect_app(&state, USER).await;
        for (case, token) in [
            ("an app's token", app.access_token),
            ("a website session", web_token(&state).await),
        ] {
            let mut socket = open(address, &format!("/ws/connect/terminal?token={token}")).await;
            let received = receive(&mut socket).await;
            assert!(!received.text.contains("agent_status"), "{case}");
            assert_eq!(received.closed, Some(REFUSED), "{case}");
        }
    }
}

dual_backend_test! {
    /// A terminal agent signs in with the user's API key or website session.
    async fn agent_connection_accepts_the_users_own_credentials(db) {
        let (state, address) = setup(db).await;
        let (_, key) = trakkt_auth::user_service::create_api_token(
            db, USER, "agent", WORKSPACE, &[], None, USER,
        )
        .await
        .expect("an API key");
        for (case, token) in [("an API key", key), ("a website session", web_token(&state).await)] {
            let mut socket = open_agent(address, &token).await;
            assert_eq!(receive(&mut socket).await.closed, None, "{case}");
        }

        let app = connect_app(&state, USER).await;
        let live = live_token(&state, USER).await;
        for (case, token) in [("an app's token", app.access_token), ("a live token", live)] {
            let mut socket = open_agent(address, &token).await;
            assert_eq!(receive(&mut socket).await.closed, Some(REFUSED), "{case}");
        }
    }
}
