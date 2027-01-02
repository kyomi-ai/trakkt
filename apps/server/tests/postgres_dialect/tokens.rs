// SPDX-License-Identifier: AGPL-3.0-or-later

//! The tokens a signed-in user, their browser and an app they connect hold.

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use trakkt_server::state::AppState;
use url::form_urlencoded;

use super::sign_in_support::{
    CALLBACK, Reply, answer, decide, register, send, shown, sign_in,
};

/// A token signed with the server's secret that carries exactly `claims` besides
/// its subject and lifetime, for the shapes the product does not mint.
pub fn token_with_claims(state: &AppState, user_id: &str, claims: serde_json::Value) -> String {
    let now = chrono::Utc::now().timestamp();
    let mut claims = claims;
    claims["sub"] = user_id.into();
    claims["iat"] = now.into();
    claims["exp"] = (now + 300).into();
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(state.config.jwt_secret.as_bytes()),
    )
    .expect("sign the claims")
}

/// The token of a website session for `user`.
pub async fn web_token(state: &AppState, user: &str) -> String {
    let cookie = sign_in(state, user).await;
    cookie.split_once('=').expect("a cookie pair").1.to_owned()
}

/// The token the signed-in `user`'s browser opens a live connection with.
pub async fn live_token(state: &AppState, user: &str) -> String {
    use leptos::server_fn::ServerFn;

    let session = sign_in(state, user).await;
    let reply = send(
        state,
        Request::post(trakkt_ui::server_fns::auth::GetWsToken::PATH)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, session)
            .body(Body::empty())
            .expect("build the request"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    serde_json::from_str(&reply.body).expect("the token as a JSON string")
}

/// A request to the token endpoint.
pub async fn token(state: &AppState, form: String) -> Reply {
    send(
        state,
        Request::post("/api/v1/oauth/token")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form))
            .expect("build the token request"),
    )
    .await
}

/// The tokens an app holds once the signed-in `user` has connected it.
pub struct ConnectedApp {
    pub client: String,
    pub access_token: String,
    pub refresh_token: String,
}

pub async fn connect_app(state: &AppState, user: &str) -> ConnectedApp {
    let client = register(state, "Editor").await;
    let page = shown(state, user, &client).await;
    let answered = answer(&decide(state, &page, "allow").await);
    let code = &answered.iter().find(|(n, _)| n == "code").expect("a code").1;
    let exchange = form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("code", code)
        .append_pair("client_id", &client)
        .append_pair("redirect_uri", CALLBACK)
        .finish();
    let issued = token(state, exchange).await;
    assert_eq!(issued.status, StatusCode::OK, "{}", issued.body);
    let issued: serde_json::Value = serde_json::from_str(&issued.body).expect("token JSON");
    let field = |name: &str| issued[name].as_str().expect(name).to_owned();
    ConnectedApp {
        access_token: field("access_token"),
        refresh_token: field("refresh_token"),
        client,
    }
}
