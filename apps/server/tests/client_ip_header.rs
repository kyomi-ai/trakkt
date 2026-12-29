// SPDX-License-Identifier: AGPL-3.0-or-later

//! Client address resolution through the real HTTP routes.

mod common;
mod server_pages;
mod sign_in_support;

use std::net::SocketAddr;
use std::sync::{Arc, Once, OnceLock};

use axum::{
    Router,
    body::Body,
    extract::connect_info::ConnectInfo,
    http::{HeaderName, HeaderValue, Request, StatusCode, header},
};
use tower::ServiceExt;
use trakkt_auth::client_ip::UNKNOWN_CLIENT_IP;
use trakkt_auth::token_service::DeviceInfo;
use trakkt_core::{
    db_fetch_all, db_fetch_scalar,
    test_helpers::{seed_user, seed_workspace, test_pool},
};
use trakkt_server::state::AppState;
use url::form_urlencoded;

use server_pages::WithFrontend;
use sign_in_support::{CALLBACK, Reply, answer, decide, register, send, shown};

const USER: &str = "usr_client_ip";
const WORKSPACE: &str = "ws_client_ip";
const PASSWORD: &str = "correct-horse-battery-staple";

fn password_hash() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| trakkt_auth::password::hash_password(PASSWORD).expect("hash test password"))
}

fn register_server_functions() {
    static REGISTERED: Once = Once::new();
    REGISTERED.call_once(trakkt_ui::register_server_functions);
}

async fn state_on() -> WithFrontend {
    let db = test_pool().await.expect("in-memory SQLite pool");
    seed_user(&db, USER, "client-ip@example.test")
        .await
        .expect("seed the user");
    seed_workspace(&db, WORKSPACE, USER)
        .await
        .expect("seed the workspace");
    trakkt_auth::user_service::upsert_auth_method(
        &db,
        USER,
        "password",
        &serde_json::json!({"hash": password_hash()}),
    )
    .await
    .expect("store a password method");
    sign_in_support::state_on(&db).await
}

fn configure_header(state: &mut AppState, name: &str) {
    Arc::make_mut(&mut state.config).client_ip_header =
        Some(HeaderName::from_bytes(name.as_bytes()).expect("test header name"));
}

fn request(method: &str, uri: &str, headers: &[(&str, &str)], body: Body) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .body(body)
        .expect("build request");
    for (name, value) in headers {
        request.headers_mut().append(
            HeaderName::from_bytes(name.as_bytes()).expect("test header name"),
            HeaderValue::from_str(value).expect("test header value"),
        );
    }
    request
}

async fn send_router(router: Router, request: Request<Body>) -> Reply {
    let response = router.oneshot(request).await.expect("router response");
    let (parts, body) = response.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX)
        .await
        .expect("read response body");
    Reply {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8(body.to_vec()).expect("UTF-8 response"),
    }
}

async fn send_with_peer(state: &AppState, peer: SocketAddr, request: Request<Body>) -> Reply {
    let router =
        trakkt_server::build_router(state.clone()).layer(axum::Extension(ConnectInfo(peer)));
    send_router(router, request).await
}

fn login_path() -> &'static str {
    <trakkt_ui::server_fns::auth::LoginWithPassword as leptos::server_fn::ServerFn>::PATH
}

fn sessions_path() -> &'static str {
    <trakkt_ui::server_fns::security::GetSessions as leptos::server_fn::ServerFn>::PATH
}

fn login_form(email: &str, password: &str) -> Body {
    Body::from(
        form_urlencoded::Serializer::new(String::new())
            .append_pair("email", email)
            .append_pair("password", password)
            .append_pair("totp_code", "")
            .finish(),
    )
}

fn login_request(headers: &[(&str, &str)]) -> Request<Body> {
    register_server_functions();
    let mut all_headers = vec![("content-type", "application/x-www-form-urlencoded")];
    all_headers.extend_from_slice(headers);
    request(
        "POST",
        login_path(),
        &all_headers,
        login_form("client-ip@example.test", PASSWORD),
    )
}

fn login_attempt(email: &str, headers: &[(&str, &str)]) -> Request<Body> {
    register_server_functions();
    let mut all_headers = vec![("content-type", "application/x-www-form-urlencoded")];
    all_headers.extend_from_slice(headers);
    request(
        "POST",
        login_path(),
        &all_headers,
        login_form(email, "not-the-password"),
    )
}

async fn password_login(state: &AppState, headers: &[(&str, &str)]) -> Reply {
    send(state, login_request(headers)).await
}

async fn latest_web_session_ip(state: &AppState) -> Option<String> {
    db_fetch_scalar!(
        &state.db,
        Option<String>,
        "SELECT ip_address FROM refresh_tokens \
         WHERE user_id = $1 AND oauth_client_id IS NULL AND replaced_at IS NULL \
         ORDER BY created_at DESC LIMIT 1",
        USER
    )
    .expect("read the web session address")
}

#[derive(sqlx::FromRow)]
struct AddressRow {
    ip_address: Option<String>,
}

async fn session_addresses(state: &AppState) -> Vec<Option<String>> {
    db_fetch_all!(
        &state.db,
        AddressRow,
        "SELECT ip_address FROM refresh_tokens \
         WHERE user_id = $1 AND oauth_client_id IS NULL ORDER BY created_at ASC",
        USER
    )
    .expect("read the session addresses")
    .into_iter()
    .map(|row| row.ip_address)
    .collect()
}

async fn rate_key(state: &AppState, ip: &str, endpoint: &str) -> Option<String> {
    state
        .kv
        .get(&format!("rl:ip:{ip}:{endpoint}"))
        .await
        .expect("read rate-limit key")
}

async fn store_web_refresh(state: &AppState, raw: &str, family: &str) {
    trakkt_auth::token_service::store_refresh_token(
        &state.db,
        USER,
        &trakkt_auth::token_service::hash_refresh_token(raw),
        chrono::Utc::now() + chrono::Duration::days(1),
        &DeviceInfo {
            user_agent: None,
            ip_address: None,
            country_code: None,
            oauth_client_id: None,
        },
        family,
    )
    .await
    .expect("store a web refresh token");
}

fn refresh_cookie(raw: &str) -> String {
    let name = &trakkt_core::constants::get().cookies.refresh_token_name;
    format!("{name}={raw}")
}

fn refresh_request(cookie: &str, headers: &[(&str, &str)]) -> Request<Body> {
    let mut all_headers = vec![("cookie", cookie)];
    all_headers.extend_from_slice(headers);
    request("POST", "/api/v1/auth/refresh", &all_headers, Body::empty())
}

fn auth_router(state: &AppState) -> Router {
    Router::new()
        .nest("/api/v1/auth", trakkt_server::routes::auth_token::routes())
        .with_state(state.clone())
}

async fn oauth_code(state: &AppState, client: &str) -> String {
    let page = shown(state, USER, client).await;
    let answered = answer(&decide(state, &page, "allow").await);
    answered
        .into_iter()
        .find(|(name, _)| name == "code")
        .expect("the approval response carries a code")
        .1
}

fn oauth_exchange(code: &str, client: &str, headers: &[(&str, &str)]) -> Request<Body> {
    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("code", code)
        .append_pair("client_id", client)
        .append_pair("redirect_uri", CALLBACK)
        .finish();
    let mut all_headers = vec![("content-type", "application/x-www-form-urlencoded")];
    all_headers.extend_from_slice(headers);
    request(
        "POST",
        "/api/v1/oauth/token",
        &all_headers,
        Body::from(body),
    )
}

async fn oauth_session_ip(state: &AppState, client: &str) -> Option<String> {
    db_fetch_scalar!(
        &state.db,
        Option<String>,
        "SELECT ip_address FROM refresh_tokens WHERE oauth_client_id = $1",
        client
    )
    .expect("read the connected app session address")
}

// ---------------------------------------------------------------------------
// Default (CLIENT_IP_HEADER unset)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unset_web_sign_in_uses_real_ip_and_rate_limit_key() {
    let state = state_on().await;
    let reply = password_login(
        &state,
        &[
            ("x-real-ip", "203.0.113.10"),
            ("x-forwarded-for", "198.51.100.99"),
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(reply.body.contains("Success"), "{}", reply.body);
    assert_eq!(
        latest_web_session_ip(&state).await.as_deref(),
        Some("203.0.113.10")
    );
    assert_eq!(
        rate_key(&state, "203.0.113.10", "login").await.as_deref(),
        Some("1")
    );
    assert_eq!(rate_key(&state, "198.51.100.99", "login").await, None);
}

#[tokio::test]
async fn unset_web_sign_in_falls_back_to_first_forwarded_for_entry() {
    let state = state_on().await;
    let reply = password_login(
        &state,
        &[("x-forwarded-for", " 198.51.100.20 , 203.0.113.30")],
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        latest_web_session_ip(&state).await.as_deref(),
        Some("198.51.100.20")
    );
    assert_eq!(
        rate_key(&state, "198.51.100.20", "login").await.as_deref(),
        Some("1")
    );
}

#[tokio::test]
async fn unset_web_sign_in_returns_trimmed_input_without_canonicalising() {
    let state = state_on().await;
    let reply = password_login(&state, &[("x-real-ip", " 2001:0db8:0000::0001 ")]).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        latest_web_session_ip(&state).await.as_deref(),
        Some("2001:0db8:0000::0001")
    );
}

#[tokio::test]
async fn unset_web_sign_in_unknown_without_address_headers_ignores_connection_address() {
    let state = state_on().await;
    let peer: SocketAddr = "192.0.2.55:1234".parse().expect("peer socket address");
    let reply = send_with_peer(&state, peer, login_request(&[])).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        latest_web_session_ip(&state).await.as_deref(),
        Some(UNKNOWN_CLIENT_IP)
    );
    assert_eq!(
        rate_key(&state, UNKNOWN_CLIENT_IP, "login")
            .await
            .as_deref(),
        Some("1")
    );
    assert_eq!(rate_key(&state, "192.0.2.55", "login").await, None);
}

#[tokio::test]
async fn connected_app_session_records_the_proxy_real_ip_not_forwarded_for() {
    let state = state_on().await;
    let client = register(&state, "Editor").await;
    let code = oauth_code(&state, &client).await;

    let reply = send(
        &state,
        oauth_exchange(
            &code,
            &client,
            &[
                ("x-real-ip", "203.0.113.10"),
                ("x-forwarded-for", "198.51.100.99"),
            ],
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        oauth_session_ip(&state, &client).await.as_deref(),
        Some("203.0.113.10"),
        "the session record must use X-Real-IP, not the client-supplied X-Forwarded-For"
    );
}

#[tokio::test]
async fn sessions_endpoint_reports_stored_addresses_including_unknown() {
    let state = state_on().await;
    let first = password_login(&state, &[]).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let second = password_login(&state, &[("x-real-ip", "203.0.113.99")]).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.body);
    assert_eq!(
        session_addresses(&state).await,
        vec![
            Some(UNKNOWN_CLIENT_IP.to_owned()),
            Some("203.0.113.99".to_owned())
        ]
    );

    let token = common::access_token(&state, USER, WORKSPACE);
    let cookie = format!("{}={token}", common::access_token_cookie_name());
    let reply = send(
        &state,
        request(
            "POST",
            sessions_path(),
            &[
                ("cookie", &cookie),
                ("content-type", "application/x-www-form-urlencoded"),
            ],
            Body::empty(),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(reply.body.contains(UNKNOWN_CLIENT_IP), "{}", reply.body);
    assert!(reply.body.contains("203.0.113.99"), "{}", reply.body);
}

// ---------------------------------------------------------------------------
// CLIENT_IP_HEADER set
// ---------------------------------------------------------------------------

#[tokio::test]
async fn configured_header_is_used_by_web_sign_in_and_fake_headers_are_ignored() {
    let mut state = state_on().await;
    configure_header(&mut state, "CF-Connecting-IP");
    let reply = password_login(
        &state,
        &[
            ("cf-connecting-ip", "203.0.113.30"),
            ("x-real-ip", "198.51.100.1"),
            ("x-forwarded-for", "198.51.100.2"),
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        latest_web_session_ip(&state).await.as_deref(),
        Some("203.0.113.30")
    );
    assert_eq!(
        rate_key(&state, "203.0.113.30", "login").await.as_deref(),
        Some("1")
    );
    assert_eq!(rate_key(&state, "198.51.100.1", "login").await, None);
    assert_eq!(rate_key(&state, "198.51.100.2", "login").await, None);
}

#[tokio::test]
async fn configured_ipv6_header_is_used_by_web_sign_in() {
    let mut state = state_on().await;
    configure_header(&mut state, "CF-Connecting-IP");
    let reply = password_login(
        &state,
        &[
            ("cf-connecting-ip", "2001:0db8:0000::0005"),
            ("x-real-ip", "198.51.100.1"),
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        latest_web_session_ip(&state).await.as_deref(),
        Some("2001:db8::5")
    );
    assert_eq!(
        rate_key(&state, "2001:db8::5", "login").await.as_deref(),
        Some("1")
    );
}

#[tokio::test]
async fn configured_header_missing_uses_connection_address_and_ignores_fake_headers() {
    let mut state = state_on().await;
    configure_header(&mut state, "CF-Connecting-IP");
    let peer: SocketAddr = "192.0.2.55:1234".parse().expect("peer socket address");
    let reply = send_with_peer(
        &state,
        peer,
        login_request(&[
            ("x-real-ip", "198.51.100.1"),
            ("x-forwarded-for", "198.51.100.2"),
        ]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        latest_web_session_ip(&state).await.as_deref(),
        Some("192.0.2.55")
    );
    assert_eq!(
        rate_key(&state, "192.0.2.55", "login").await.as_deref(),
        Some("1")
    );
    assert_eq!(rate_key(&state, "198.51.100.1", "login").await, None);
    assert_eq!(rate_key(&state, "198.51.100.2", "login").await, None);
}

#[tokio::test]
async fn configured_header_invalid_uses_unknown_without_connection_or_other_headers() {
    let mut state = state_on().await;
    configure_header(&mut state, "CF-Connecting-IP");
    let reply = password_login(
        &state,
        &[
            ("cf-connecting-ip", "not-an-ip"),
            ("x-real-ip", "198.51.100.1"),
            ("x-forwarded-for", "198.51.100.2"),
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        latest_web_session_ip(&state).await.as_deref(),
        Some(UNKNOWN_CLIENT_IP)
    );
    assert_eq!(
        rate_key(&state, UNKNOWN_CLIENT_IP, "login")
            .await
            .as_deref(),
        Some("1")
    );
    assert_eq!(rate_key(&state, "198.51.100.1", "login").await, None);
    assert_eq!(rate_key(&state, "198.51.100.2", "login").await, None);
}

#[tokio::test]
async fn configured_comma_list_is_invalid_and_uses_connection_address() {
    let mut state = state_on().await;
    configure_header(&mut state, "CF-Connecting-IP");
    let peer: SocketAddr = "192.0.2.60:1234".parse().expect("peer socket address");
    let reply = send_with_peer(
        &state,
        peer,
        login_request(&[
            ("cf-connecting-ip", "203.0.113.30, 198.51.100.1"),
            ("x-real-ip", "198.51.100.2"),
        ]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        latest_web_session_ip(&state).await.as_deref(),
        Some("192.0.2.60")
    );
    assert_eq!(rate_key(&state, "198.51.100.2", "login").await, None);
}

#[tokio::test]
async fn configured_repeated_header_is_invalid_and_uses_connection_address() {
    let mut state = state_on().await;
    configure_header(&mut state, "CF-Connecting-IP");
    let peer: SocketAddr = "192.0.2.61:1234".parse().expect("peer socket address");
    let reply = send_with_peer(
        &state,
        peer,
        login_request(&[
            ("cf-connecting-ip", "203.0.113.30"),
            ("cf-connecting-ip", "203.0.113.31"),
            ("x-real-ip", "198.51.100.2"),
        ]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        latest_web_session_ip(&state).await.as_deref(),
        Some("192.0.2.61")
    );
    assert_eq!(rate_key(&state, "198.51.100.2", "login").await, None);
}

#[tokio::test]
async fn configured_ipv4_mapped_ipv6_connection_address_is_canonicalised() {
    let mut state = state_on().await;
    configure_header(&mut state, "CF-Connecting-IP");
    let peer: SocketAddr = "[::ffff:192.0.2.56]:5555"
        .parse()
        .expect("mapped IPv6 peer socket address");
    let reply = send_with_peer(
        &state,
        peer,
        login_request(&[("x-real-ip", "198.51.100.1")]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        latest_web_session_ip(&state).await.as_deref(),
        Some("192.0.2.56")
    );
    assert_eq!(
        rate_key(&state, "192.0.2.56", "login").await.as_deref(),
        Some("1")
    );
    assert_eq!(rate_key(&state, "198.51.100.1", "login").await, None);
}

#[tokio::test]
async fn configured_sign_in_limit_is_per_address_and_fake_real_ip_does_not_escape() {
    let mut state = state_on().await;
    configure_header(&mut state, "CF-Connecting-IP");
    let address_a = "203.0.113.50";
    let address_b = "203.0.113.51";

    for attempt in 0..10 {
        let fake = format!("198.51.100.{}", attempt + 1);
        let reply = send(
            &state,
            login_attempt(
                "nobody@example.test",
                &[("cf-connecting-ip", address_a), ("x-real-ip", &fake)],
            ),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        assert!(!reply.body.contains("RateLimited"), "{}", reply.body);
    }

    let limited = send(
        &state,
        login_attempt(
            "nobody@example.test",
            &[
                ("cf-connecting-ip", address_a),
                ("x-real-ip", "203.0.113.199"),
            ],
        ),
    )
    .await;
    assert_eq!(limited.status, StatusCode::OK, "{}", limited.body);
    assert!(limited.body.contains("RateLimited"), "{}", limited.body);

    let other = send(
        &state,
        login_attempt(
            "nobody@example.test",
            &[
                ("cf-connecting-ip", address_b),
                ("x-real-ip", "203.0.113.199"),
            ],
        ),
    )
    .await;
    assert_eq!(other.status, StatusCode::OK, "{}", other.body);
    assert!(!other.body.contains("RateLimited"), "{}", other.body);

    assert_eq!(
        rate_key(&state, address_a, "login").await.as_deref(),
        Some("11")
    );
    assert_eq!(
        rate_key(&state, address_b, "login").await.as_deref(),
        Some("1")
    );
    assert_eq!(rate_key(&state, "203.0.113.199", "login").await, None);
}

#[tokio::test]
async fn configured_header_used_by_token_refresh_limit_and_session_record() {
    let mut state = state_on().await;
    configure_header(&mut state, "CF-Connecting-IP");
    store_web_refresh(&state, "refresh-cf", "family-refresh-cf").await;
    let cookie = refresh_cookie("refresh-cf");

    let reply = send_router(
        auth_router(&state),
        refresh_request(
            &cookie,
            &[
                ("cf-connecting-ip", "203.0.113.70"),
                ("x-real-ip", "198.51.100.1"),
                ("x-forwarded-for", "198.51.100.2"),
            ],
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        latest_web_session_ip(&state).await.as_deref(),
        Some("203.0.113.70")
    );
    assert_eq!(
        rate_key(&state, "203.0.113.70", "refresh").await.as_deref(),
        Some("1")
    );
    assert_eq!(rate_key(&state, "198.51.100.1", "refresh").await, None);
    assert_eq!(rate_key(&state, "198.51.100.2", "refresh").await, None);
}

#[tokio::test]
async fn configured_ipv6_header_used_by_token_refresh_limit_and_session_record() {
    let mut state = state_on().await;
    configure_header(&mut state, "CF-Connecting-IP");
    store_web_refresh(&state, "refresh-cf-v6", "family-refresh-cf-v6").await;
    let cookie = refresh_cookie("refresh-cf-v6");

    let reply = send_router(
        auth_router(&state),
        refresh_request(
            &cookie,
            &[
                ("cf-connecting-ip", "2001:0db8:0000::0070"),
                ("x-real-ip", "198.51.100.1"),
            ],
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        latest_web_session_ip(&state).await.as_deref(),
        Some("2001:db8::70")
    );
    assert_eq!(
        rate_key(&state, "2001:db8::70", "refresh").await.as_deref(),
        Some("1")
    );
    assert_eq!(rate_key(&state, "198.51.100.1", "refresh").await, None);
}

#[tokio::test]
async fn configured_token_refresh_limit_is_per_address_and_fake_real_ip_does_not_escape() {
    let mut state = state_on().await;
    configure_header(&mut state, "CF-Connecting-IP");
    let address_a = "203.0.113.80";
    let address_b = "203.0.113.81";
    let bogus_cookie = refresh_cookie("no-such-token");

    for _ in 0..30 {
        let reply = send_router(
            auth_router(&state),
            refresh_request(
                &bogus_cookie,
                &[
                    ("cf-connecting-ip", address_a),
                    ("x-real-ip", "198.51.100.1"),
                ],
            ),
        )
        .await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
    }

    let limited = send_router(
        auth_router(&state),
        refresh_request(
            &bogus_cookie,
            &[
                ("cf-connecting-ip", address_a),
                ("x-real-ip", "203.0.113.199"),
            ],
        ),
    )
    .await;
    assert_eq!(
        limited.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        limited.body
    );

    let other = send_router(
        auth_router(&state),
        refresh_request(
            &bogus_cookie,
            &[
                ("cf-connecting-ip", address_b),
                ("x-real-ip", "203.0.113.199"),
            ],
        ),
    )
    .await;
    assert_eq!(other.status, StatusCode::UNAUTHORIZED, "{}", other.body);

    assert_eq!(
        rate_key(&state, address_a, "refresh").await.as_deref(),
        Some("31")
    );
    assert_eq!(
        rate_key(&state, address_b, "refresh").await.as_deref(),
        Some("1")
    );
    assert_eq!(rate_key(&state, "203.0.113.199", "refresh").await, None);
}

#[tokio::test]
async fn configured_header_used_by_transparent_refresh_middleware() {
    let mut state = state_on().await;
    configure_header(&mut state, "CF-Connecting-IP");
    store_web_refresh(&state, "refresh-middleware", "family-middleware").await;
    let cookie = refresh_cookie("refresh-middleware");

    let reply = send(
        &state,
        request(
            "GET",
            "/api/health",
            &[
                ("cookie", &cookie),
                ("cf-connecting-ip", "203.0.113.90"),
                ("x-real-ip", "198.51.100.1"),
                ("x-forwarded-for", "198.51.100.2"),
            ],
            Body::empty(),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let set_cookies = reply.headers.get_all(header::SET_COOKIE).iter().count();
    assert_eq!(set_cookies, 2);
    assert_eq!(
        latest_web_session_ip(&state).await.as_deref(),
        Some("203.0.113.90")
    );
}

#[tokio::test]
async fn configured_transparent_refresh_missing_header_uses_connection_address() {
    let mut state = state_on().await;
    configure_header(&mut state, "CF-Connecting-IP");
    store_web_refresh(&state, "refresh-middleware-peer", "family-middleware-peer").await;
    let cookie = refresh_cookie("refresh-middleware-peer");
    let peer: SocketAddr = "192.0.2.91:1234".parse().expect("peer socket address");

    let reply = send_with_peer(
        &state,
        peer,
        request(
            "GET",
            "/api/health",
            &[
                ("cookie", &cookie),
                ("x-real-ip", "198.51.100.1"),
                ("x-forwarded-for", "198.51.100.2"),
            ],
            Body::empty(),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        latest_web_session_ip(&state).await.as_deref(),
        Some("192.0.2.91")
    );
}

#[tokio::test]
async fn configured_header_used_by_connected_app_session_record() {
    let mut state = state_on().await;
    configure_header(&mut state, "CF-Connecting-IP");
    let client = register(&state, "Editor").await;
    let code = oauth_code(&state, &client).await;

    let reply = send(
        &state,
        oauth_exchange(
            &code,
            &client,
            &[
                ("cf-connecting-ip", "2001:0db8:0000::0010"),
                ("x-real-ip", "198.51.100.1"),
                ("x-forwarded-for", "198.51.100.2"),
            ],
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        oauth_session_ip(&state, &client).await.as_deref(),
        Some("2001:db8::10")
    );
}

#[tokio::test]
async fn configured_connected_app_missing_header_uses_connection_and_ignores_fake_headers() {
    let mut state = state_on().await;
    configure_header(&mut state, "CF-Connecting-IP");
    let client = register(&state, "Editor").await;
    let code = oauth_code(&state, &client).await;
    let peer: SocketAddr = "192.0.2.70:4321".parse().expect("peer socket address");

    let reply = send_with_peer(
        &state,
        peer,
        oauth_exchange(
            &code,
            &client,
            &[
                ("x-real-ip", "198.51.100.1"),
                ("x-forwarded-for", "198.51.100.2"),
            ],
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        oauth_session_ip(&state, &client).await.as_deref(),
        Some("192.0.2.70")
    );
}
