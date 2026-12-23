// SPDX-License-Identifier: AGPL-3.0-or-later

//! MCP sign-in discovery and authorization responses through the production
//! router: the RFC 9728 challenge and resource metadata, the RFC 9207 `iss`
//! parameter, and dynamic client registration.
mod common;
pub mod server_pages;

use axum::{
    body::{Body, to_bytes},
    http::{Request, Response, StatusCode, header},
};
use serde_json::{Value, json};
use server_pages::{WithFrontend, hidden, with_frontend};
use tower::ServiceExt;
use trakkt_core::test_helpers::{seed_user, seed_workspace};
use trakkt_server::{build_router, state::AppState};
use url::Url;

const USER: &str = "oauth-user";
const WORKSPACE: &str = "oauth-workspace";
const HOST: &str = "trakkt.example.test";
const ISSUER: &str = "https://trakkt.example.test";
const CALLBACK: &str = "https://client.example.test/callback";

async fn fixture() -> WithFrontend {
    let state = common::test_state().await;
    seed_user(&state.db, USER, "oauth@example.test")
        .await
        .expect("seed user");
    seed_workspace(&state.db, WORKSPACE, USER)
        .await
        .expect("seed workspace");
    with_frontend(state)
}

/// A request as the reverse proxy forwards it.
fn proxied(method: &str, uri: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", HOST)
        .header("x-forwarded-proto", "https")
}

fn session_cookie(state: &AppState) -> String {
    format!(
        "{}={}",
        common::access_token_cookie_name(),
        common::access_token(state, USER, WORKSPACE)
    )
}

async fn send(state: &AppState, request: Request<Body>) -> Response<Body> {
    build_router(state.clone())
        .oneshot(request)
        .await
        .expect("router responds")
}

async fn json_body(response: Response<Body>) -> Value {
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read response body");
    serde_json::from_slice(&bytes).expect("JSON response body")
}

async fn get_json(state: &AppState, path: &str) -> Value {
    let response = send(
        state,
        proxied("GET", path).body(Body::empty()).expect("request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK, "GET {path}");
    json_body(response).await
}

async fn register(state: &AppState, redirect_uri: &str) -> Value {
    let response = send(
        state,
        proxied("POST", "/api/v1/oauth/register")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"redirect_uris": [redirect_uri], "client_name": "Test client"}).to_string(),
            ))
            .expect("registration request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    json_body(response).await
}

async fn client_id(state: &AppState, redirect_uri: &str) -> String {
    register(state, redirect_uri).await["client_id"]
        .as_str()
        .expect("client_id")
        .to_owned()
}

fn authorize_path(client: &str, redirect_uri: &str, client_state: Option<&str>) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.extend_pairs([
        ("response_type", "code"),
        ("client_id", client),
        ("redirect_uri", redirect_uri),
    ]);
    if let Some(value) = client_state {
        query.append_pair("state", value);
    }
    format!("/api/v1/oauth/authorize?{}", query.finish())
}

fn location(response: &Response<Body>) -> String {
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    response.headers()[header::LOCATION]
        .to_str()
        .expect("Location header")
        .to_owned()
}

/// Query parameters in order, keeping duplicates so an injected one is visible.
fn params(url: &str) -> Vec<(String, String)> {
    Url::parse(url)
        .expect("redirect URL")
        .query_pairs()
        .into_owned()
        .collect()
}

fn values<'a>(pairs: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    pairs
        .iter()
        .filter(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
        .collect()
}

/// Allow the request on the approval page served by `host`, returning the
/// address the browser is then sent to.
async fn approve(state: &AppState, page: Response<Body>, host: &str) -> String {
    assert_eq!(page.status(), StatusCode::OK);
    let own_cookie = page.headers()[header::SET_COOKIE]
        .to_str()
        .expect("the page's cookie")
        .split(';')
        .next()
        .expect("a cookie pair")
        .to_owned();
    let body = to_bytes(page.into_body(), usize::MAX)
        .await
        .expect("read the page");
    let body = String::from_utf8(body.to_vec()).expect("a UTF-8 page");
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("transaction", &hidden(&body, "transaction"))
        .append_pair("csrf", &hidden(&body, "csrf"))
        .append_pair("decision", "allow")
        .finish();

    let response = send(
        state,
        Request::post("/api/v1/oauth/authorize")
            .header("host", host)
            .header("x-forwarded-proto", "https")
            .header("origin", format!("https://{host}"))
            .header("cookie", format!("{}; {own_cookie}", session_cookie(state)))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(form))
            .expect("decision request"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    response.headers()[header::REFRESH]
        .to_str()
        .expect("Refresh header")
        .strip_prefix("0; url=")
        .expect("a Refresh to the client")
        .to_owned()
}

async fn authorize_signed_in(state: &AppState, path: &str) -> String {
    let response = send(
        state,
        proxied("GET", path)
            .header("cookie", session_cookie(state))
            .body(Body::empty())
            .expect("authorize request"),
    )
    .await;
    approve(state, response, HOST).await
}

/// Start signed out, returning the pending-state token handed to the login page.
async fn authorize_signed_out(state: &AppState, path: &str) -> String {
    let response = send(
        state,
        proxied("GET", path).body(Body::empty()).expect("request"),
    )
    .await;
    let login = location(&response);
    assert!(login.starts_with(&format!("{}/login?", state.config.frontend_url)));
    let pairs = params(&login);
    assert_eq!(
        values(&pairs, "iss"),
        Vec::<&str>::new(),
        "the redirect to Trakkt's own login page is not an authorization response"
    );
    values(&pairs, "oauth_continue")[0].to_owned()
}

/// The page that asks the user to start the sign-in again, leading nowhere.
async fn assert_start_again(response: Response<Body>) {
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(!response.headers().contains_key(header::LOCATION));
    assert!(!response.headers().contains_key(header::REFRESH));
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read the page");
    let body = String::from_utf8(body.to_vec()).expect("a UTF-8 page");
    assert!(body.contains("Start the sign-in again"), "{body}");
}

#[tokio::test]
async fn mcp_challenge_leads_to_metadata_for_the_exact_mcp_url() {
    let state = fixture().await;
    for (method, body) in [
        (
            "POST",
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}).to_string(),
        ),
        ("GET", String::new()),
        ("DELETE", String::new()),
    ] {
        let response = send(
            &state,
            proxied(method, "/mcp")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .expect("MCP request"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{method}");
        let challenge = response.headers()[header::WWW_AUTHENTICATE]
            .to_str()
            .expect("challenge");
        assert!(
            challenge.contains(&format!(
                r#"resource_metadata="{ISSUER}/.well-known/oauth-protected-resource/mcp""#
            )),
            "{method}: {challenge}"
        );
    }

    let resource = get_json(&state, "/.well-known/oauth-protected-resource/mcp").await;
    assert_eq!(resource["resource"], format!("{ISSUER}/mcp"));
    assert_eq!(resource["authorization_servers"], json!([ISSUER]));
    let server = get_json(&state, "/.well-known/oauth-authorization-server").await;
    assert_eq!(server["issuer"], ISSUER);
}

/// Without `X-Forwarded-Proto` the challenge and the metadata must still name
/// the same origin.
#[tokio::test]
async fn challenge_and_metadata_agree_on_an_unproxied_request() {
    let state = fixture().await;
    let direct = |method: &str, uri: &str| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost:3000")
            .header("content-type", "application/json")
    };
    let response = send(
        &state,
        direct("POST", "/mcp")
            .body(Body::from(
                json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}).to_string(),
            ))
            .expect("MCP request"),
    )
    .await;
    let challenge = response.headers()[header::WWW_AUTHENTICATE]
        .to_str()
        .expect("challenge")
        .to_owned();
    let response = send(
        &state,
        direct("GET", "/.well-known/oauth-protected-resource/mcp")
            .body(Body::empty())
            .expect("metadata request"),
    )
    .await;
    let resource = json_body(response).await;
    let origin = resource["authorization_servers"][0]
        .as_str()
        .expect("authorization server");
    assert!(
        challenge.contains(&format!(
            r#"resource_metadata="{origin}/.well-known/oauth-protected-resource/mcp""#
        )),
        "{challenge} does not use {origin}"
    );
}

#[tokio::test]
async fn every_authorization_metadata_document_advertises_issuer_responses() {
    let state = fixture().await;
    for path in [
        "/.well-known/oauth-authorization-server",
        "/.well-known/openid-configuration",
        "/mcp/.well-known/openid-configuration",
    ] {
        let metadata = get_json(&state, path).await;
        assert_eq!(metadata["issuer"], ISSUER, "{path}");
        assert_eq!(
            metadata["authorization_response_iss_parameter_supported"], true,
            "{path}"
        );
    }
}

#[tokio::test]
async fn authorize_response_carries_the_issuer_and_the_client_state_unchanged() {
    let state = fixture().await;
    let client = client_id(&state, CALLBACK).await;
    // A state with reserved and non-ASCII characters.
    let client_state = "a&iss=https://other.example.test&code=x b+c=#d %2F 100% é ☃";
    let redirect = authorize_signed_in(
        &state,
        &authorize_path(&client, CALLBACK, Some(client_state)),
    )
    .await;

    assert!(
        redirect.starts_with(&format!("{CALLBACK}?code=")),
        "{redirect}"
    );
    let pairs = params(&redirect);
    assert_eq!(values(&pairs, "iss"), [ISSUER]);
    assert_eq!(values(&pairs, "state"), [client_state]);
    assert_eq!(values(&pairs, "code").len(), 1);
    assert!(
        redirect.contains("iss=https%3A%2F%2Ftrakkt.example.test"),
        "{redirect}"
    );
}

#[tokio::test]
async fn authorize_response_extends_a_redirect_uri_that_already_has_a_query() {
    let state = fixture().await;
    for (registered, expected_start) in [
        (
            "https://client.example.test/callback?tenant=a%20b",
            "https://client.example.test/callback?tenant=a%20b&code=",
        ),
        (
            "cursor://anysphere.cursor-mcp/oauth/callback",
            "cursor://anysphere.cursor-mcp/oauth/callback?code=",
        ),
        ("http://localhost:1455", "http://localhost:1455?code="),
    ] {
        let client = client_id(&state, registered).await;
        let redirect =
            authorize_signed_in(&state, &authorize_path(&client, registered, None)).await;
        assert!(redirect.starts_with(expected_start), "{redirect}");
        let pairs = params(&redirect);
        assert_eq!(values(&pairs, "iss"), [ISSUER], "{redirect}");
        assert!(values(&pairs, "state").is_empty(), "{redirect}");
    }
}

/// The login page calls `/authorize/continue` on its own host, which need not be
/// the host the client discovered. The issuer stays the one the client used.
#[tokio::test]
async fn continued_authorization_carries_the_issuer_the_client_started_with() {
    let state = fixture().await;
    let registered = "https://client.example.test/callback?tenant=1";
    let client = client_id(&state, registered).await;
    let pending =
        authorize_signed_out(&state, &authorize_path(&client, registered, Some("s+t&u"))).await;

    let response = send(
        &state,
        Request::builder()
            .uri(format!("/api/v1/oauth/authorize/continue?state={pending}"))
            .header("host", "app.example.test")
            .header("x-forwarded-proto", "https")
            .header("cookie", session_cookie(&state))
            .body(Body::empty())
            .expect("continue request"),
    )
    .await;
    let redirect = approve(&state, response, "app.example.test").await;
    assert!(
        redirect.starts_with(&format!("{registered}&code=")),
        "{redirect}"
    );
    let pairs = params(&redirect);
    assert_eq!(values(&pairs, "iss"), [ISSUER]);
    assert_eq!(values(&pairs, "state"), ["s+t&u"]);

    // The state is single-use; the replay is asked to start again.
    let replay = send(
        &state,
        proxied(
            "GET",
            &format!("/api/v1/oauth/authorize/continue?state={pending}"),
        )
        .header("cookie", session_cookie(&state))
        .body(Body::empty())
        .expect("replay request"),
    )
    .await;
    assert_start_again(replay).await;
}

#[tokio::test]
async fn registration_states_the_public_client_authentication_method() {
    let state = fixture().await;
    let registration = register(&state, CALLBACK).await;
    assert_eq!(registration["token_endpoint_auth_method"], "none");
}

/// The whole sign-in as a strict client sees it: the challenge, the resource,
/// the issuer and the returned `iss` are compared byte for byte, with the login
/// page continuing on a different host from the one the client discovered.
#[tokio::test]
async fn challenge_resource_issuer_and_iss_agree_across_one_sign_in() {
    let state = fixture().await;
    let response = send(
        &state,
        proxied("POST", "/mcp")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}).to_string(),
            ))
            .expect("MCP request"),
    )
    .await;
    let challenge = response.headers()[header::WWW_AUTHENTICATE]
        .to_str()
        .expect("challenge");
    let metadata_url = challenge
        .split_once("resource_metadata=\"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(url, _)| url.to_owned())
        .expect("resource_metadata");
    let metadata_path = metadata_url
        .strip_prefix(ISSUER)
        .expect("metadata on the public origin");

    let resource = get_json(&state, metadata_path).await;
    assert_eq!(resource["resource"], format!("{ISSUER}/mcp"));
    let issuer = resource["authorization_servers"][0]
        .as_str()
        .expect("authorization server")
        .to_owned();
    let server = get_json(&state, "/.well-known/oauth-authorization-server").await;
    assert_eq!(server["issuer"], issuer);
    assert_eq!(
        server["authorization_response_iss_parameter_supported"],
        true
    );

    let client = client_id(&state, CALLBACK).await;
    let endpoint = server["authorization_endpoint"]
        .as_str()
        .expect("authorization endpoint")
        .strip_prefix(&issuer)
        .expect("endpoint on the issuer");
    let pending = authorize_signed_out(
        &state,
        &authorize_path(&client, CALLBACK, Some("flow"))
            .replace("/api/v1/oauth/authorize", endpoint),
    )
    .await;
    let response = send(
        &state,
        Request::builder()
            .uri(format!("/api/v1/oauth/authorize/continue?state={pending}"))
            .header("host", "app.example.test")
            .header("x-forwarded-proto", "https")
            .header("cookie", session_cookie(&state))
            .body(Body::empty())
            .expect("continue request"),
    )
    .await;
    let redirect = approve(&state, response, "app.example.test").await;
    assert_eq!(values(&params(&redirect), "iss"), [issuer]);
}

/// A sign-in left pending by the previous release recorded no issuer. It must
/// not reach the client with a guessed one.
#[tokio::test]
async fn pending_sign_in_without_an_issuer_asks_the_user_to_start_again() {
    let state = fixture().await;
    let client = client_id(&state, CALLBACK).await;
    trakkt_auth::redis_ops::store_oauth_state(
        &state.kv,
        "oauth_pending",
        "previous-release",
        &json!({"client_id": client, "redirect_uri": CALLBACK, "state": "s", "scope": null}),
    )
    .await
    .expect("store pending state");

    let response = send(
        &state,
        proxied(
            "GET",
            "/api/v1/oauth/authorize/continue?state=previous-release",
        )
        .header("cookie", session_cookie(&state))
        .body(Body::empty())
        .expect("continue request"),
    )
    .await;
    assert_start_again(response).await;
}
