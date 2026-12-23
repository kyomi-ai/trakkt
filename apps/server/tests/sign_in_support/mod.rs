// SPDX-License-Identifier: AGPL-3.0-or-later

//! A browser at MCP sign-in, driving the router the server builds.

use axum::{
    body::{Body, to_bytes},
    http::{HeaderMap, Request, StatusCode, header},
};
use tower::ServiceExt;
use trakkt_auth::{session, token_service::DeviceInfo, user_service};
use trakkt_core::DbPool;
use trakkt_server::state::AppState;
use url::{Url, form_urlencoded};

use super::{
    common,
    server_pages::{WithFrontend, hidden, with_frontend},
};

pub const HOST: &str = "trakkt.test";
pub const ORIGIN: &str = "http://trakkt.test";
pub const CALLBACK: &str = "http://127.0.0.1:5123/callback?tab=1";
pub const CLIENT_STATE: &str = "st ate&=1";
pub const APPROVE: &str = "/api/v1/oauth/authorize";

/// The server's state on `db`.
pub async fn state_on(db: &DbPool) -> WithFrontend {
    let mut state = common::test_state().await;
    state.ws_manager = trakkt_auth::websocket::WebSocketManager::new(None, db.clone());
    state.db = db.clone();
    with_frontend(state)
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
}

impl Reply {
    pub fn header(&self, name: header::HeaderName) -> &str {
        self.headers
            .get(name)
            .map(|v| v.to_str().expect("an ASCII header"))
            .unwrap_or("")
    }
}

pub async fn send(state: &AppState, request: Request<Body>) -> Reply {
    let response = trakkt_server::build_router(state.clone())
        .oneshot(request)
        .await
        .expect("router response");
    let (parts, body) = response.into_parts();
    let body = to_bytes(body, usize::MAX).await.expect("read the response");
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8(body.to_vec()).expect("a UTF-8 response"),
    }
}

/// The session cookie of a user who has just signed in.
pub async fn sign_in(state: &AppState, user: &str) -> String {
    let user = user_service::get_user_by_id(&state.db, user)
        .await
        .expect("read the user")
        .expect("a seeded user");
    let signed_in = session::create_authenticated_session(
        &state.db,
        &state.kv,
        &state.config.jwt_secret,
        &user,
        &DeviceInfo {
            user_agent: None,
            ip_address: None,
            country_code: None,
            oauth_client_id: None,
        },
    )
    .await
    .expect("sign the user in");
    format!(
        "{}={}",
        common::access_token_cookie_name(),
        signed_in.access_token
    )
}

pub async fn register(state: &AppState, name: &str) -> String {
    let reply = send(
        state,
        Request::post("/api/v1/oauth/register")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::json!({"redirect_uris": [CALLBACK], "client_name": name}).to_string(),
            ))
            .expect("build the registration"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    serde_json::from_str::<serde_json::Value>(&reply.body).expect("registration JSON")["client_id"]
        .as_str()
        .expect("a client id")
        .to_owned()
}

pub fn authorize_path(client: &str) -> String {
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", client)
        .append_pair("redirect_uri", CALLBACK)
        .append_pair("state", CLIENT_STATE)
        .finish();
    format!("{APPROVE}?{query}")
}

pub async fn visit(state: &AppState, path: &str, cookie: Option<&str>) -> Reply {
    let mut request = Request::get(path).header(header::HOST, HOST);
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    send(state, request.body(Body::empty()).expect("build the visit")).await
}

/// What a browser holds after being shown the approval page.
pub struct Page {
    pub transaction: String,
    pub csrf: String,
    /// The session cookie and the page's own cookie.
    pub cookies: String,
}

pub fn read_page(reply: &Reply, session: &str) -> Page {
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let own = reply
        .header(header::SET_COOKIE)
        .split(';')
        .next()
        .expect("a cookie pair");
    Page {
        transaction: hidden(&reply.body, "transaction"),
        csrf: hidden(&reply.body, "csrf"),
        cookies: format!("{session}; {own}"),
    }
}

pub async fn shown(state: &AppState, user: &str, client: &str) -> Page {
    let session = sign_in(state, user).await;
    let reply = visit(state, &authorize_path(client), Some(&session)).await;
    read_page(&reply, &session)
}

pub fn form(page: &Page, decision: &str) -> String {
    form_urlencoded::Serializer::new(String::new())
        .append_pair("transaction", &page.transaction)
        .append_pair("csrf", &page.csrf)
        .append_pair("decision", decision)
        .finish()
}

pub async fn post(state: &AppState, body: String, cookie: &str, origin: Option<&str>) -> Reply {
    let mut request = Request::post(APPROVE)
        .header(header::HOST, HOST)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, cookie);
    if let Some(origin) = origin {
        request = request.header(header::ORIGIN, origin);
    }
    send(
        state,
        request.body(Body::from(body)).expect("build the decision"),
    )
    .await
}

pub async fn decide(state: &AppState, page: &Page, decision: &str) -> Reply {
    post(state, form(page, decision), &page.cookies, Some(ORIGIN)).await
}

/// The parameters the return page sends the browser back to the app with.
pub fn answer(reply: &Reply) -> Vec<(String, String)> {
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let target = reply
        .header(header::REFRESH)
        .strip_prefix("0; url=")
        .expect("a Refresh to the app");
    assert!(target.starts_with(CALLBACK), "{target}");
    Url::parse(target)
        .expect("a URL")
        .query_pairs()
        .into_owned()
        .collect()
}
