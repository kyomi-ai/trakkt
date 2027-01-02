// SPDX-License-Identifier: AGPL-3.0-or-later

//! Which tokens and memberships open the website's functions, MCP and the REST
//! API, driven through the router the server builds.

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use leptos::server_fn::ServerFn;
use trakkt_auth::token_service::{self, DeviceInfo};
use trakkt_core::{DbPool, db_execute, db_fetch_scalar, dual_backend_test, sql_compat};
use trakkt_server::state::AppState;
use trakkt_ui::server_fns::{
    auth::GetWsToken,
    security::{CreateApiKey, DisableTotp, GetSessions, SetPassword, StartPasskeyRegistration},
};

use super::{
    USER, WORKSPACE, common, seed_tenancy,
    sign_in_support::{Reply, send, sign_in, state_on},
    tokens::{connect_app, live_token, token, token_with_claims},
};

/// The account functions, each with a request that succeeds for its owner.
fn account_functions() -> [(&'static str, &'static str); 5] {
    [
        (SetPassword::PATH, "new_password=correct-horse-battery"),
        (StartPasskeyRegistration::PATH, "device_name=laptop"),
        (DisableTotp::PATH, ""),
        (CreateApiKey::PATH, "name=key&scopes="),
        (GetSessions::PATH, ""),
    ]
}

/// How a request carries its token.
#[derive(Clone, Copy, Debug)]
enum Carried {
    Header,
    Cookie,
}

const CARRIED: [Carried; 2] = [Carried::Header, Carried::Cookie];

fn with_token(
    request: axum::http::request::Builder,
    carried: Carried,
    value: &str,
) -> axum::http::request::Builder {
    match carried {
        Carried::Header => request.header(header::AUTHORIZATION, format!("Bearer {value}")),
        Carried::Cookie => request.header(
            header::COOKIE,
            format!("{}={value}", common::access_token_cookie_name()),
        ),
    }
}

async fn call(state: &AppState, path: &str, form: &str, carried: Carried, value: &str) -> Reply {
    let request = with_token(
        Request::post(path).header(header::CONTENT_TYPE, "application/x-www-form-urlencoded"),
        carried,
        value,
    );
    send(state, request.body(Body::from(form.to_owned())).expect("build the call")).await
}

async fn rest(state: &AppState, carried: Carried, value: &str) -> StatusCode {
    let request = with_token(Request::get("/api/v1/teams"), carried, value);
    send(state, request.body(Body::empty()).expect("build the call")).await.status
}

async fn mcp(state: &AppState, value: &str) -> StatusCode {
    let request = Request::post("/mcp")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::AUTHORIZATION, format!("Bearer {value}"))
        .body(Body::from(
            serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "list_teams", "arguments": {}},
            })
            .to_string(),
        ))
        .expect("build the MCP call");
    send(state, request).await.status
}

/// The user with an authenticator app set up, so that turning it off would show.
async fn setup(db: &DbPool) -> super::server_pages::WithFrontend {
    seed_tenancy(db).await;
    trakkt_auth::user_service::upsert_auth_method(db, USER, "totp", &serde_json::json!({}))
        .await
        .expect("set up TOTP");
    state_on(db).await
}

/// Everything the account functions write.
async fn account_rows(db: &DbPool) -> (i64, i64, i64) {
    let bt = sql_compat::bool_true(db.is_postgres());
    let count = |sql: String| async move {
        db_fetch_scalar!(db, i64, &sql).expect("count rows")
    };
    (
        count("SELECT COUNT(*) FROM user_auth_methods".to_owned()).await,
        count(format!("SELECT COUNT(*) FROM user_auth_methods WHERE active = {bt}")).await,
        count("SELECT COUNT(*) FROM api_tokens".to_owned()).await,
    )
}

fn cookie_token(cookie: &str) -> String {
    cookie.split_once('=').expect("a cookie pair").1.to_owned()
}

dual_backend_test! {
    async fn account_functions_accept_a_website_session(db) {
        let state = setup(db).await;
        let session = cookie_token(&sign_in(&state, USER).await);
        for carried in CARRIED {
            // No password, and an authenticator app to turn off.
            db_execute!(db, "DELETE FROM user_auth_methods").expect("reset the methods");
            trakkt_auth::user_service::upsert_auth_method(db, USER, "totp", &serde_json::json!({}))
                .await
                .expect("set up TOTP");
            for (path, form) in account_functions() {
                let reply = call(&state, path, form, carried, &session).await;
                assert_eq!(reply.status, StatusCode::OK, "{carried:?} {path}: {}", reply.body);
            }
        }
    }
}

dual_backend_test! {
    /// An app's token reaches MCP, the REST API and its own refresh; the
    /// website's functions take a website session.
    async fn account_functions_require_a_website_session(db) {
        let state = setup(db).await;
        let app = connect_app(&state, USER).await;
        let live = live_token(&state, USER).await;
        let unnamed = token_with_claims(
            &state,
            USER,
            serde_json::json!({"workspace_id": WORKSPACE}),
        );
        let before = account_rows(db).await;
        for (case, value) in [
            ("an app's token", &app.access_token),
            ("a live connection token", &live),
            ("a token that names no use", &unnamed),
        ] {
            for carried in CARRIED {
                let paths = account_functions().into_iter().chain([(GetWsToken::PATH, "")]);
                for (path, form) in paths {
                    let reply = call(&state, path, form, carried, value).await;
                    assert_eq!(
                        reply.status,
                        StatusCode::UNAUTHORIZED,
                        "{case} {carried:?} {path}: {}",
                        reply.body
                    );
                }
            }
        }
        assert_eq!(account_rows(db).await, before);

        assert_eq!(mcp(&state, &app.access_token).await, StatusCode::OK);
        assert_eq!(rest(&state, Carried::Header, &app.access_token).await, StatusCode::OK);
        let refreshed = token(
            &state,
            format!(
                "grant_type=refresh_token&client_id={}&refresh_token={}",
                app.client, app.refresh_token
            ),
        )
        .await;
        assert_eq!(refreshed.status, StatusCode::OK, "{}", refreshed.body);
    }
}

dual_backend_test! {
    async fn a_live_connection_token_opens_live_connections_only(db) {
        let state = setup(db).await;
        let live = live_token(&state, USER).await;
        assert_eq!(mcp(&state, &live).await, StatusCode::UNAUTHORIZED);
        for carried in CARRIED {
            assert_eq!(rest(&state, carried, &live).await, StatusCode::UNAUTHORIZED);
        }
        let name = &trakkt_core::constants::get().cookies.refresh_token_name;
        let reply = send(
            &state,
            Request::post("/api/v1/auth/refresh")
                .header(header::COOKIE, format!("{name}={live}"))
                .body(Body::empty())
                .expect("build the refresh"),
        )
        .await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
        assert!(reply.header(header::SET_COOKIE).is_empty());
    }
}

// ── Sessions signed in before their tokens named a use ─────────────────────

async fn store_session(db: &DbPool, raw: &str) {
    token_service::store_refresh_token(
        db,
        USER,
        &token_service::hash_refresh_token(raw),
        chrono::Utc::now() + chrono::Duration::days(1),
        &DeviceInfo {
            user_agent: None,
            ip_address: None,
            country_code: None,
            oauth_client_id: None,
        },
        "family-web",
    )
    .await
    .expect("store a session");
}

/// What such a browser sends: an access token with no `token_use`, and its
/// refresh token.
fn older_cookies(state: &AppState, raw: &str) -> String {
    let access = token_with_claims(
        state,
        USER,
        serde_json::json!({
            "user_id": USER,
            "email": "dialect@example.test",
            "workspace_id": WORKSPACE,
        }),
    );
    let names = &trakkt_core::constants::get().cookies;
    format!(
        "{}={access}; {}={raw}",
        names.access_token_name, names.refresh_token_name
    )
}

/// The `name=value` a reply leaves in the browser: the last one set wins.
fn set_cookie(reply: &Reply, name: &str) -> Option<String> {
    reply
        .headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok()?.split(';').next())
        .rfind(|pair| pair.starts_with(&format!("{name}=")))
        .map(str::to_owned)
}

async fn create_key(state: &AppState, cookies: &str) -> Reply {
    send(
        state,
        Request::post(CreateApiKey::PATH)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, cookies)
            .body(Body::from("name=key&scopes="))
            .expect("build the call"),
    )
    .await
}

dual_backend_test! {
    /// The request is served, and the browser is left holding a website session.
    async fn an_older_session_is_renewed_by_its_next_request(db) {
        let state = setup(db).await;
        store_session(db, "older").await;
        let names = &trakkt_core::constants::get().cookies;

        let reply = create_key(&state, &older_cookies(&state, "older")).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        let renewed = set_cookie(&reply, &names.access_token_name).expect("a new access token");
        set_cookie(&reply, &names.refresh_token_name).expect("a new refresh token");
        let again = create_key(&state, &renewed).await;
        assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    }
}

dual_backend_test! {
    async fn an_older_access_token_needs_its_refresh_token(db) {
        let state = setup(db).await;
        let names = &trakkt_core::constants::get().cookies;
        let cookies = older_cookies(&state, "never-stored");
        let access_only = cookies.split(';').next().expect("the access cookie");
        for cookies in [access_only, cookies.as_str()] {
            let reply = create_key(&state, cookies).await;
            assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
            assert!(set_cookie(&reply, &names.access_token_name).is_none());
        }
    }
}

dual_backend_test! {
    /// A page that sends several requests at once, and a second tab with the
    /// same cookies, are all served and the session stays signed in.
    async fn an_older_session_is_renewed_by_requests_sent_at_once(db) {
        let state = setup(db).await;
        store_session(db, "older").await;
        let names = &trakkt_core::constants::get().cookies;
        let cookies = older_cookies(&state, "older");

        let replies = futures_util::future::join_all(
            (0..8).map(|_| create_key(&state, &cookies)),
        )
        .await;
        for reply in &replies {
            assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        }
        // A tab that had not yet received the new cookies.
        let late = create_key(&state, &cookies).await;
        assert_eq!(late.status, StatusCode::OK, "{}", late.body);

        for reply in replies.iter().chain([&late]) {
            let refresh = set_cookie(reply, &names.refresh_token_name).expect("a refresh token");
            let next = send(
                &state,
                Request::post("/api/v1/auth/refresh")
                    .header(header::COOKIE, refresh)
                    .body(Body::empty())
                    .expect("build the refresh"),
            )
            .await;
            assert_eq!(next.status, StatusCode::OK, "{}", next.body);
        }
    }
}

dual_backend_test! {
    /// The page load's own refresh call, made with the older cookies.
    async fn an_older_session_is_renewed_by_a_page_load(db) {
        let state = setup(db).await;
        store_session(db, "older").await;
        let names = &trakkt_core::constants::get().cookies;
        let reply = send(
            &state,
            Request::post("/api/v1/auth/refresh")
                .header(header::COOKIE, older_cookies(&state, "older"))
                .body(Body::empty())
                .expect("build the refresh"),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        let renewed = set_cookie(&reply, &names.access_token_name).expect("a new access token");
        let call = create_key(&state, &renewed).await;
        assert_eq!(call.status, StatusCode::OK, "{}", call.body);
    }
}

// ── Membership ─────────────────────────────────────────────────────────────

/// One credential of each kind the user can hold for the seeded workspace.
struct Credentials {
    session: String,
    app: String,
    key: String,
}

impl Credentials {
    async fn of(state: &AppState) -> Self {
        let (_, key) = trakkt_auth::user_service::create_api_token(
            &state.db, USER, "key", WORKSPACE, &[], None, USER,
        )
        .await
        .expect("an API key");
        Self {
            session: cookie_token(&sign_in(state, USER).await),
            app: connect_app(state, USER).await.access_token,
            key,
        }
    }

    async fn expect(&self, state: &AppState, status: StatusCode, case: &str) {
        for (kind, value) in [("session", &self.session), ("app", &self.app), ("key", &self.key)] {
            assert_eq!(rest(state, Carried::Header, value).await, status, "{case}: {kind}");
            assert_eq!(mcp(state, value).await, status, "{case}: {kind} over MCP");
        }
        let reply = call(state, CreateApiKey::PATH, "name=more&scopes=", Carried::Cookie, &self.session).await;
        assert_eq!(reply.status, status, "{case}: website function: {}", reply.body);
    }
}

async fn restore(db: &DbPool) {
    let bt = sql_compat::bool_true(db.is_postgres());
    db_execute!(db, "DELETE FROM workspace_users WHERE workspace_id = $1 AND user_id = $2", WORKSPACE, USER)
        .expect("clear the membership");
    db_execute!(
        db,
        &format!("INSERT INTO workspace_users (workspace_id, user_id, role, active) VALUES ($1, $2, 'workspace_admin', {bt})"),
        WORKSPACE,
        USER
    )
    .expect("add the member");
    db_execute!(db, &format!("UPDATE users SET active = {bt} WHERE user_id = $1"), USER)
        .expect("switch the account on");
}

dual_backend_test! {
    /// Credentials work while the membership and the account are active.
    async fn credentials_work_for_active_members(db) {
        let state = setup(db).await;
        let held = Credentials::of(&state).await;
        held.expect(&state, StatusCode::OK, "a member").await;

        let bf = sql_compat::bool_false(db.is_postgres());
        for (case, ending) in [
            ("removed", "DELETE FROM workspace_users WHERE user_id = $1".to_owned()),
            ("inactive membership", format!("UPDATE workspace_users SET active = {bf} WHERE user_id = $1")),
            ("inactive account", format!("UPDATE users SET active = {bf} WHERE user_id = $1")),
        ] {
            db_execute!(db, &ending, USER).expect("end the access");
            held.expect(&state, StatusCode::UNAUTHORIZED, case).await;
            restore(db).await;
            held.expect(&state, StatusCode::OK, "added back").await;
        }
    }
}

dual_backend_test! {
    /// Leaving one workspace leaves the credentials for another working.
    async fn credentials_follow_the_membership_they_are_for(db) {
        let state = setup(db).await;
        trakkt_core::test_helpers::seed_user(db, "usr_other", "other@example.test")
            .await
            .expect("seed another owner");
        trakkt_core::test_helpers::seed_workspace(db, "ws_other", "usr_other")
            .await
            .expect("seed a second workspace");
        trakkt_auth::workspace_service::create_workspace_user(db, "ws_other", USER, "workspace_user")
            .await
            .expect("join it");
        let (_, other_key) = trakkt_auth::user_service::create_api_token(
            db, USER, "other", "ws_other", &[], None, USER,
        )
        .await
        .expect("a key for the second workspace");
        let (key_id, unscoped) = trakkt_auth::user_service::create_api_token(
            db, USER, "unscoped", WORKSPACE, &[], None, USER,
        )
        .await
        .expect("a key");
        db_execute!(db, "UPDATE api_tokens SET workspace_id = NULL WHERE token_id = $1", &key_id)
            .expect("a key that names no workspace");
        let here = Credentials::of(&state).await;

        let bf = sql_compat::bool_false(db.is_postgres());
        db_execute!(
            db,
            &format!("UPDATE workspace_users SET active = {bf} WHERE workspace_id = $1 AND user_id = $2"),
            WORKSPACE,
            USER
        )
        .expect("leave the first workspace");

        here.expect(&state, StatusCode::UNAUTHORIZED, "left").await;
        assert_eq!(rest(&state, Carried::Header, &other_key).await, StatusCode::OK);
        assert_eq!(rest(&state, Carried::Header, &unscoped).await, StatusCode::OK);
    }
}
