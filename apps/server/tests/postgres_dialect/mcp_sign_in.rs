// SPDX-License-Identifier: AGPL-3.0-or-later

//! MCP sign-in asks the signed-in user before an app gets a code.
//!
//! Every request goes through the router the server builds.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use tower::ServiceExt;
use trakkt_auth::token_service::{self, DeviceInfo};
use trakkt_core::{
    DbPool, KVPool, KVStore, db_execute, dual_backend_test, kv_peek_json, kv_store_json,
    sql_compat,
    test_helpers::{seed_user, seed_workspace},
};
use trakkt_server::state::AppState;
use url::{Url, form_urlencoded};

use super::{
    TEAM, USER, WORKSPACE, common, seed_tenancy, server_pages::WithFrontend,
    sign_in_support as browser,
};
use browser::{
    APPROVE, CALLBACK, CLIENT_STATE, ORIGIN, Reply, answer, authorize_path, decide, form, post,
    read_page, register, send, shown, sign_in, visit,
};

const OTHER_USER: &str = "usr_other";
const OTHER_WORKSPACE: &str = "ws_other";

async fn state_on(db: &DbPool) -> WithFrontend {
    seed_tenancy(db).await;
    seed_user(db, OTHER_USER, "other@example.test")
        .await
        .expect("seed a second user");
    seed_workspace(db, OTHER_WORKSPACE, OTHER_USER)
        .await
        .expect("seed the second user's workspace");
    browser::state_on(db).await
}

fn pair(name: &str, value: &str) -> (String, String) {
    (name.to_owned(), value.to_owned())
}

/// Nothing that could carry a code left the server.
fn assert_no_code(reply: &Reply, case: &str) {
    for leaked in [
        reply.header(header::LOCATION),
        reply.header(header::REFRESH),
    ] {
        assert!(!leaked.contains("code="), "{case}: {leaked}");
    }
    assert!(!reply.body.contains("code="), "{case}: {}", reply.body);
}

fn assert_refused(reply: &Reply, case: &str) {
    assert!(reply.status.is_client_error(), "{case}: {}", reply.status);
    assert!(reply.header(header::LOCATION).is_empty(), "{case}");
    assert!(reply.header(header::REFRESH).is_empty(), "{case}");
    assert_no_code(reply, case);
}

async fn token(state: &AppState, form: String) -> Reply {
    send(
        state,
        Request::post("/api/v1/oauth/token")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form))
            .expect("build the token request"),
    )
    .await
}

dual_backend_test! {
    async fn mcp_sign_in_code_comes_from_the_approval_page(db) {
        let state = state_on(db).await;
        let client = register(&state, "Editor").await;
        let cookie = sign_in(&state, USER).await;

        let direct = visit(&state, &authorize_path(&client), Some(&cookie)).await;
        assert_eq!(direct.status, StatusCode::OK);
        assert_no_code(&direct, "authorize");

        let signed_out = visit(&state, &authorize_path(&client), None).await;
        let login = Url::parse(signed_out.header(header::LOCATION)).expect("a login URL");
        let (_, pending) = login
            .query_pairs()
            .find(|(name, _)| name == "oauth_continue")
            .expect("a pending sign-in");
        let continued = visit(
            &state,
            &format!("{APPROVE}/continue?state={pending}"),
            Some(&cookie),
        )
        .await;
        assert_eq!(continued.status, StatusCode::OK);
        assert_no_code(&continued, "authorize/continue");

        let page = read_page(&continued, &cookie);
        let allowed = answer(&decide(&state, &page, "allow").await);
        assert!(allowed.iter().any(|(name, _)| name == "code"), "{allowed:?}");
    }
}

dual_backend_test! {
    async fn mcp_sign_in_allow_connects_the_app(db) {
        let state = state_on(db).await;
        // So that the MCP call below has a team to answer with.
        trakkt_auth::team_service::add_team_member(db, TEAM, USER, "member", WORKSPACE)
            .await
            .expect("join the team");
        let client = register(&state, "Editor").await;
        let page = shown(&state, USER, &client).await;

        let answered = answer(&decide(&state, &page, "allow").await);
        assert!(answered.contains(&pair("state", CLIENT_STATE)), "{answered:?}");
        assert!(answered.contains(&pair("iss", ORIGIN)), "{answered:?}");
        assert!(answered.contains(&pair("tab", "1")), "{answered:?}");
        let code = &answered.iter().find(|(n, _)| n == "code").expect("a code").1;

        let exchange = form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "authorization_code")
            .append_pair("code", code)
            .append_pair("client_id", &client)
            .append_pair("redirect_uri", CALLBACK)
            .finish();
        let issued = token(&state, exchange).await;
        assert_eq!(issued.status, StatusCode::OK, "{}", issued.body);
        let issued: serde_json::Value = serde_json::from_str(&issued.body).expect("token JSON");

        let call = send(
            &state,
            Request::post("/mcp")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/json, text/event-stream")
                .header(
                    header::AUTHORIZATION,
                    format!("Bearer {}", issued["access_token"].as_str().expect("access token")),
                )
                .body(Body::from(
                    serde_json::json!({
                        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": {"name": "list_teams", "arguments": {}},
                    })
                    .to_string(),
                ))
                .expect("build the MCP call"),
        )
        .await;
        assert_eq!(call.status, StatusCode::OK, "{}", call.body);
        assert!(call.body.contains("DIA"), "{}", call.body);

        let refreshed = token(
            &state,
            format!(
                "grant_type=refresh_token&client_id={client}&refresh_token={}",
                issued["refresh_token"].as_str().expect("refresh token")
            ),
        )
        .await;
        assert_eq!(refreshed.status, StatusCode::OK, "{}", refreshed.body);
    }
}

dual_backend_test! {
    async fn mcp_sign_in_cancel_returns_access_denied(db) {
        let state = state_on(db).await;
        let client = register(&state, "Editor").await;
        let page = shown(&state, USER, &client).await;

        let answered = answer(&decide(&state, &page, "deny").await);
        assert_eq!(
            answered,
            vec![
                pair("tab", "1"),
                pair("error", "access_denied"),
                pair("state", CLIENT_STATE),
                pair("iss", ORIGIN),
            ]
        );
        assert_refused(&decide(&state, &page, "allow").await, "allow after cancel");
    }
}

dual_backend_test! {
    /// Each of these is a fresh page, so no case passes because an earlier one
    /// spent the decision.
    async fn mcp_sign_in_refuses_a_decision_that_is_not_the_users(db) {
        let state = state_on(db).await;
        let client = register(&state, "Editor").await;

        let page = shown(&state, USER, &client).await;
        let missing = post(&state, "decision=allow".into(), &page.cookies, Some(ORIGIN)).await;
        assert_refused(&missing, "missing");

        for case in ["transaction", "csrf"] {
            let mut page = shown(&state, USER, &client).await;
            match case {
                "transaction" => page.transaction = "not-a-transaction".into(),
                _ => page.csrf = "not-the-value".into(),
            }
            assert_refused(&decide(&state, &page, "allow").await, case);
        }

        let page = shown(&state, USER, &client).await;
        answer(&decide(&state, &page, "allow").await);
        assert_refused(&decide(&state, &page, "allow").await, "reused");

        // A colleague in the same workspace, so that only who they are differs.
        let join = format!(
            "INSERT INTO workspace_users (workspace_id, user_id, role, active, created_at) \
             VALUES ($1, $2, 'workspace_user', {}, {})",
            sql_compat::bool_true(db.is_postgres()),
            sql_compat::now(db.is_postgres()),
        );
        db_execute!(db, &join, WORKSPACE, OTHER_USER).expect("join the workspace");
        trakkt_auth::user_service::update_last_workspace(db, OTHER_USER, WORKSPACE)
            .await
            .expect("work in the same workspace");
        let page = shown(&state, USER, &client).await;
        let other = sign_in(&state, OTHER_USER).await;
        let (_, own) = page.cookies.split_once("; ").expect("two cookies");
        let reply = post(&state, form(&page, "allow"), &format!("{other}; {own}"), Some(ORIGIN)).await;
        assert_refused(&reply, "another user's session");

        let page = shown(&state, USER, &client).await;
        let (session_only, _) = page.cookies.split_once("; ").expect("two cookies");
        let reply = post(&state, form(&page, "allow"), session_only, Some(ORIGIN)).await;
        assert_refused(&reply, "another browser");

        let page = shown(&state, USER, &client).await;
        let elsewhere = shown(&state, USER, &client).await;
        let (session_only, _) = page.cookies.split_once("; ").expect("two cookies");
        let (_, their_nonce) = elsewhere.cookies.split_once("; ").expect("two cookies");
        let forged = their_nonce.replace(&elsewhere.transaction, &page.transaction);
        let reply = post(&state, form(&page, "allow"), &format!("{session_only}; {forged}"), Some(ORIGIN)).await;
        assert_refused(&reply, "another browser's nonce");

        for origin in [
            None,
            Some("null"),
            Some("http://evil.test"),
            Some("https://trakkt.test"),
            Some("http://trakkt.test:81"),
            Some("http://app.trakkt.test"),
        ] {
            let page = shown(&state, USER, &client).await;
            let reply = post(&state, form(&page, "allow"), &page.cookies, origin).await;
            assert_refused(&reply, &format!("origin {origin:?}"));
        }

        let page = shown(&state, USER, &client).await;
        let cookie = page.cookies.split_once("; ").expect("two cookies").1;
        let reply = post(&state, form(&page, "allow"), cookie, Some(ORIGIN)).await;
        assert_refused(&reply, "signed out");
    }
}

dual_backend_test! {
    async fn mcp_sign_in_grants_only_the_workspace_shown(db) {
        let state = state_on(db).await;
        let client = register(&state, "Editor").await;
        let join = format!(
            "INSERT INTO workspace_users (workspace_id, user_id, role, active, created_at) \
             VALUES ($1, $2, 'workspace_user', {}, {})",
            sql_compat::bool_true(db.is_postgres()),
            sql_compat::now(db.is_postgres()),
        );
        db_execute!(db, &join, OTHER_WORKSPACE, USER).expect("join a second workspace");

        let page = shown(&state, USER, &client).await;
        trakkt_auth::user_service::update_last_workspace(db, USER, OTHER_WORKSPACE)
            .await
            .expect("switch workspace");
        assert_refused(&decide(&state, &page, "allow").await, "switched workspace");

        let page = shown(&state, USER, &client).await;
        db_execute!(
            db,
            "DELETE FROM workspace_users WHERE workspace_id = $1 AND user_id = $2",
            OTHER_WORKSPACE,
            USER
        )
        .expect("leave the workspace shown on the page");
        assert_refused(&decide(&state, &page, "allow").await, "no longer a member");
    }
}

dual_backend_test! {
    /// Approving takes the token a person gets by signing in.
    async fn mcp_sign_in_approval_needs_a_browser_session(db) {
        let state = state_on(db).await;
        let client = register(&state, "Editor").await;
        let app = std::collections::HashMap::from([
            ("email".to_owned(), serde_json::json!("dialect@example.test")),
            ("workspace_id".to_owned(), serde_json::json!(WORKSPACE)),
            ("client_name".to_owned(), serde_json::json!("Editor")),
        ]);
        for (case, claims) in [("an app's token", app), ("a bare token", Default::default())] {
            let token = trakkt_auth::jwt::create_access_token_str(USER, &state.config.jwt_secret, 5, claims)
                .expect("mint a token");
            let cookie = format!("{}={token}", common::access_token_cookie_name());

            let reply = visit(&state, &authorize_path(&client), Some(&cookie)).await;
            assert!(
                reply.header(header::LOCATION).contains("/login?oauth_continue="),
                "{case}: {}",
                reply.status
            );
            assert!(!reply.body.contains("transaction"), "{case}");

            let page = shown(&state, USER, &client).await;
            let (_, own) = page.cookies.split_once("; ").expect("two cookies");
            let reply = post(&state, form(&page, "allow"), &format!("{cookie}; {own}"), Some(ORIGIN)).await;
            assert_refused(&reply, case);
        }
    }
}

dual_backend_test! {
    /// A session that the cookie middleware has refreshed is still the user's.
    async fn mcp_sign_in_accepts_a_refreshed_web_session(db) {
        let state = state_on(db).await;
        let client = register(&state, "Editor").await;
        token_service::store_refresh_token(
            db,
            USER,
            &token_service::hash_refresh_token("web"),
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
        .expect("store a web session");

        let cookies = &trakkt_core::constants::get().cookies;
        let refreshed = trakkt_server::build_router(state.clone())
            .oneshot(
                Request::get("/api/health")
                    .header(header::COOKIE, format!("{}=web", cookies.refresh_token_name))
                    .body(Body::empty())
                    .expect("build the request"),
            )
            .await
            .expect("router response");
        let prefix = format!("{}=", cookies.access_token_name);
        let session = refreshed
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|v| v.starts_with(&prefix))
            .and_then(|v| v.split(';').next())
            .expect("a refreshed access token")
            .to_owned();

        let reply = visit(&state, &authorize_path(&client), Some(&session)).await;
        let page = read_page(&reply, &session);
        let allowed = answer(&decide(&state, &page, "allow").await);
        assert!(allowed.iter().any(|(name, _)| name == "code"), "{allowed:?}");
    }
}

/// The key and lifetime of each entry written to the key-value store.
type Writes = Arc<Mutex<Vec<(String, Option<u64>)>>>;

/// The server's key-value store, noting the lifetime of each entry written.
struct Lifetimes {
    inner: KVPool,
    written: Writes,
}

#[async_trait::async_trait]
impl KVStore for Lifetimes {
    async fn set(&self, key: &str, value: &str, ttl: Option<u64>) -> trakkt_core::Result<()> {
        self.written
            .lock()
            .expect("the record of writes")
            .push((key.to_owned(), ttl));
        self.inner.set(key, value, ttl).await
    }
    async fn get(&self, key: &str) -> trakkt_core::Result<Option<String>> {
        self.inner.get(key).await
    }
    async fn del(&self, key: &str) -> trakkt_core::Result<()> {
        self.inner.del(key).await
    }
    async fn getdel(&self, key: &str) -> trakkt_core::Result<Option<String>> {
        self.inner.getdel(key).await
    }
    async fn incr(&self, key: &str) -> trakkt_core::Result<i64> {
        self.inner.incr(key).await
    }
    async fn expire(&self, key: &str, ttl: u64) -> trakkt_core::Result<()> {
        self.inner.expire(key, ttl).await
    }
    async fn sadd(&self, key: &str, member: &str) -> trakkt_core::Result<()> {
        self.inner.sadd(key, member).await
    }
    async fn srem(&self, key: &str, member: &str) -> trakkt_core::Result<()> {
        self.inner.srem(key, member).await
    }
    async fn smembers(&self, key: &str) -> trakkt_core::Result<Vec<String>> {
        self.inner.smembers(key).await
    }
    async fn sdel(&self, key: &str) -> trakkt_core::Result<()> {
        self.inner.sdel(key).await
    }
}

dual_backend_test! {
    async fn mcp_sign_in_decision_expires(db) {
        let mut state = state_on(db).await;
        let written = Arc::new(Mutex::new(Vec::new()));
        state.kv = Arc::new(Lifetimes {
            inner: state.kv.clone(),
            written: written.clone(),
        });
        let client = register(&state, "Editor").await;
        let page = shown(&state, USER, &client).await;

        let redis = &trakkt_core::constants::get().redis;
        let key = redis
            .key_prefixes
            .oauth_state
            .replace("{provider}", "oauth_consent")
            .replace("{state}", &page.transaction);
        let lifetime = written
            .lock()
            .expect("the record of writes")
            .iter()
            .find(|(written, _)| *written == key)
            .map(|(_, ttl)| *ttl)
            .expect("the page stored a pending decision");
        assert_eq!(lifetime, Some(redis.ttls.oauth_state));
        assert_eq!(lifetime, Some(300));

        // The same entry, on its last second.
        let entry: serde_json::Value = kv_peek_json(&state.kv, &key)
            .await
            .expect("read the pending decision")
            .expect("a pending decision");
        kv_store_json(&state.kv, &key, &entry, 1)
            .await
            .expect("shorten its lifetime");
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_refused(&decide(&state, &page, "allow").await, "expired");
    }
}

dual_backend_test! {
    async fn mcp_sign_in_page_shows_the_request_as_text_and_cannot_be_framed(db) {
        let state = state_on(db).await;
        let client = register(&state, r#"<img src=x onerror="alert(1)">"#).await;
        let cookie = sign_in(&state, USER).await;
        let reply = visit(&state, &authorize_path(&client), Some(&cookie)).await;

        assert!(!reply.body.contains("<img"), "{}", reply.body);
        assert!(reply.body.contains("&lt;img src=x"), "{}", reply.body);
        assert!(reply.body.contains("dialect@example.test"));
        assert!(reply.body.contains("Test Workspace"), "{}", reply.body);
        assert!(reply.body.contains("127.0.0.1"));
        assert!(reply.body.contains(":5123/callback?tab=1"));

        assert_eq!(reply.header(header::X_FRAME_OPTIONS), "DENY");
        let policy = reply.header(header::CONTENT_SECURITY_POLICY);
        assert!(policy.contains("frame-ancestors 'none'"), "{policy}");
        assert!(policy.contains("form-action 'self'"), "{policy}");
        assert_eq!(reply.header(header::CACHE_CONTROL), "no-store");
        assert_eq!(reply.header(header::REFERRER_POLICY), "same-origin");
        let own = reply.header(header::SET_COOKIE);
        for attribute in ["HttpOnly", "SameSite=Strict", "Path=/api/v1/oauth/authorize", "Max-Age=300"] {
            assert!(own.contains(attribute), "{own}");
        }
    }
}

dual_backend_test! {
    /// Signing up creates a workspace without a name.
    async fn mcp_sign_in_page_names_an_unnamed_workspace_in_words(db) {
        let state = state_on(db).await;
        db_execute!(db, "UPDATE workspaces SET name = NULL WHERE workspace_id = $1", WORKSPACE)
            .expect("clear the workspace name");
        let client = register(&state, "Editor").await;
        let cookie = sign_in(&state, USER).await;
        let reply = visit(&state, &authorize_path(&client), Some(&cookie)).await;

        assert!(reply.body.contains("Unnamed Workspace"), "{}", reply.body);
        assert!(!reply.body.contains(WORKSPACE), "{}", reply.body);
    }
}
