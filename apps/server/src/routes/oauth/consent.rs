// SPDX-License-Identifier: AGPL-3.0-or-later

//! The approval step of MCP sign-in: who may decide, the pending decision, and
//! the pages shown around it.
//!
//! A pending decision is bound to the signed-in user, the workspace shown, the
//! browser (a cookie holding a nonce), the origin the page was served from and
//! a CSRF value in the form. It is taken from the key-value store atomically,
//! so it is answered at most once across every server instance.

use std::collections::HashMap;

use axum::{
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use leptos::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use trakkt_auth::{jwt, redis_ops, token_service, user_service};
use trakkt_ui::pages::auth::oauth_consent::{
    DECISION_PATH, Destination, OAuthConsentPage, OAuthReturnPage, OAuthStoppedPage,
};
use url::{Position, Url};

use super::OAuthError;
use crate::state::AppState;

/// Key-value namespace of pending decisions.
const PROVIDER: &str = "oauth_consent";
const COOKIE_PREFIX: &str = "mcp_consent_";
/// Sends the approval page's answer once: a second click while the first is on
/// its way would replace it with a refusal. Reset if Back restores the page.
const SUBMIT_ONCE_SCRIPT: &str = "let sent=false;\
    addEventListener('submit',e=>{if(sent)e.preventDefault();sent=true});\
    addEventListener('pageshow',e=>{if(e.persisted)sent=false});";

/// The parts of an authorization request a decision is made about.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct AuthorizationRequest {
    pub client_id: String,
    pub redirect_uri: String,
    pub state: Option<String>,
    pub scope: Option<String>,
    /// The `iss` of the authorization response.
    pub issuer: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct PendingDecision {
    request: AuthorizationRequest,
    user_id: String,
    workspace_id: String,
    origin: String,
    csrf: String,
    browser_hash: String,
}

/// The form on the approval page.
#[derive(Debug, Deserialize)]
pub(super) struct DecisionForm {
    transaction: String,
    csrf: String,
    decision: Decision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Decision {
    Allow,
    Deny,
}

/// The signed-in person at the browser, and the workspace they are in now.
pub(super) struct Approver {
    user_id: String,
    email: String,
    workspace_id: String,
    workspace_name: String,
}

pub(super) enum Visitor {
    SignedOut,
    WithoutWorkspace,
    Approver(Approver),
}

/// An accepted decision.
pub(super) struct Decided {
    pub request: AuthorizationRequest,
    pub user_id: String,
    pub workspace_id: String,
    pub decision: Decision,
}

fn internal(error: trakkt_core::Error) -> OAuthError {
    tracing::error!(%error, "MCP sign-in approval failed");
    (StatusCode::INTERNAL_SERVER_ERROR, "Internal error")
        .into_response()
        .into()
}

/// Signing in, and refreshing a session, issue a token that names the person's
/// email and no app.
fn is_browser_session(claims: &HashMap<String, serde_json::Value>) -> bool {
    claims.contains_key("email") && !claims.contains_key("client_name")
}

/// Who is at the browser.
///
/// Anything but a browser session counts as signed out.
///
/// The workspace is read from the database and not from the token's claims,
/// which go stale when the user switches workspace.
pub(super) async fn visitor(state: &AppState, headers: &HeaderMap) -> Result<Visitor, OAuthError> {
    let name = &trakkt_core::constants::get().cookies.access_token_name;
    let Some(claims) = trakkt_auth::cookies::get_cookie_value(headers, name)
        .and_then(|token| jwt::validate_token(token, &state.config.jwt_secret).ok())
        .map(|token| token.claims)
    else {
        return Ok(Visitor::SignedOut);
    };
    if !is_browser_session(&claims.extra) {
        return Ok(Visitor::SignedOut);
    }
    let Some(user) = user_service::get_user_by_id(&state.db, &claims.sub)
        .await
        .map_err(internal)?
        .filter(|user| user.active)
    else {
        return Ok(Visitor::SignedOut);
    };
    let Some((workspace, _)) = user_service::get_user_workspace_context(&state.db, &user.user_id)
        .await
        .map_err(internal)?
    else {
        return Ok(Visitor::WithoutWorkspace);
    };
    Ok(Visitor::Approver(Approver {
        user_id: user.user_id,
        email: user.email,
        workspace_name: workspace
            .name
            .unwrap_or_else(|| "Unnamed Workspace".to_owned()),
        workspace_id: workspace.workspace_id,
    }))
}

fn destination(redirect_uri: &str) -> Result<Destination, url::ParseError> {
    let url = Url::parse(redirect_uri)?;
    // Only a web address is answered by its host. Any other goes to whatever
    // handles its scheme, and its host is just text the app chose.
    let (start, end) = if matches!(url.scheme(), "http" | "https") {
        (Position::BeforeHost, Position::AfterHost)
    } else {
        (Position::BeforeScheme, Position::AfterScheme)
    };
    Ok(Destination {
        before: url[..start].to_owned(),
        owner: url[start..end].to_owned(),
        after: url[end..].to_owned(),
    })
}

fn nonce_cookie(transaction: &str, value: &str, max_age: u64) -> String {
    let secure = if trakkt_core::constants::get().cookies.secure {
        "; Secure"
    } else {
        ""
    };
    format!(
        "{COOKIE_PREFIX}{transaction}={value}; Max-Age={max_age}; Path={DECISION_PATH}; \
         SameSite=Strict; HttpOnly{secure}"
    )
}

/// Show the approval page for `request`. `origin` is the origin the page is
/// served from, which the decision must be posted from.
pub(super) async fn approval_page(
    state: &AppState,
    approver: Approver,
    client_name: String,
    request: AuthorizationRequest,
    origin: String,
) -> Result<Response, OAuthError> {
    let Ok(destination) = destination(&request.redirect_uri) else {
        return Err((StatusCode::BAD_REQUEST, "Invalid redirect_uri")
            .into_response()
            .into());
    };
    let transaction = redis_ops::generate_token();
    let csrf = redis_ops::generate_token();
    let nonce = redis_ops::generate_token();
    let pending = serde_json::to_value(PendingDecision {
        request,
        user_id: approver.user_id,
        workspace_id: approver.workspace_id,
        origin,
        csrf: csrf.clone(),
        browser_hash: token_service::hash_refresh_token(&nonce),
    })
    .map_err(|e| internal(e.into()))?;
    redis_ops::store_oauth_state(&state.kv, PROVIDER, &transaction, &pending)
        .await
        .map_err(internal)?;

    let ttl = trakkt_core::constants::get().redis.ttls.oauth_state;
    let cookie = nonce_cookie(&transaction, &nonce, ttl);
    let body = Owner::new().with(|| {
        view! {
            <OAuthConsentPage
                client_name=client_name
                account=approver.email
                workspace=approver.workspace_name
                destination=destination
                unused_days=trakkt_core::constants::get().jwt.refresh_token_expire_days
                transaction=transaction
                csrf=csrf
            />
        }
        .to_html()
    });
    let mut response = page(
        state,
        StatusCode::OK,
        "Allow access · Trakkt",
        &body,
        &[SUBMIT_ONCE_SCRIPT],
    )
    .await?;
    let headers = response.headers_mut();
    // `no-referrer` would make the browser send `Origin: null` with the form.
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    headers.append(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie)
            .map_err(|e| internal(trakkt_core::Error::Internal(e.to_string())))?,
    );
    Ok(response)
}

/// Accept the posted decision, or answer with the page saying it was not.
///
/// The pending decision is consumed by the attempt whether or not it passes.
pub(super) async fn take_decision(
    state: &AppState,
    headers: &HeaderMap,
    form: DecisionForm,
) -> Result<Decided, OAuthError> {
    let Visitor::Approver(approver) = visitor(state, headers).await? else {
        return Err(expired_page(state).await.into());
    };
    let Some(pending) = redis_ops::verify_oauth_state(&state.kv, PROVIDER, &form.transaction)
        .await
        .map_err(internal)?
    else {
        return Err(expired_page(state).await.into());
    };
    let pending: PendingDecision =
        serde_json::from_value(pending).map_err(|e| internal(e.into()))?;

    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    let nonce = trakkt_auth::cookies::get_cookie_value(
        headers,
        &format!("{COOKIE_PREFIX}{}", form.transaction),
    );
    let refused = if origin != Some(pending.origin.as_str()) {
        Some("origin")
    } else if pending.csrf != form.csrf {
        Some("form value")
    } else if nonce.map(token_service::hash_refresh_token) != Some(pending.browser_hash) {
        Some("browser")
    } else if pending.user_id != approver.user_id {
        Some("user")
    } else if pending.workspace_id != approver.workspace_id {
        Some("workspace")
    } else {
        None
    };
    if let Some(mismatch) = refused {
        tracing::warn!(user_id = %approver.user_id, mismatch, "MCP sign-in decision refused");
        return Err(expired_page(state).await.into());
    }
    Ok(Decided {
        request: pending.request,
        user_id: approver.user_id,
        workspace_id: pending.workspace_id,
        decision: form.decision,
    })
}

/// The "start again" page. It never redirects to the app.
pub(super) async fn expired_page(state: &AppState) -> Response {
    stopped_page(
        state,
        "Sign-in request expired",
        "This request has expired, was already used, or no longer matches your session. \
         Start the sign-in again from your app.",
    )
    .await
}

pub(super) async fn without_workspace_page(state: &AppState) -> Response {
    stopped_page(
        state,
        "No workspace",
        "Your account is not in a workspace, so there is nothing to connect. \
         Join or create one, then start the sign-in again from your app.",
    )
    .await
}

async fn stopped_page(state: &AppState, title: &'static str, message: &'static str) -> Response {
    let body =
        Owner::new().with(|| view! { <OAuthStoppedPage title=title message=message/> }.to_html());
    match page(
        state,
        StatusCode::BAD_REQUEST,
        "Sign-in not completed · Trakkt",
        &body,
        &[],
    )
    .await
    {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

/// Carry an accepted decision back to the app at `target`.
///
/// A page, not a redirect: a redirect answering the form POST is checked against
/// the approval page's `form-action`, which would block the app's address and
/// any further hop it makes.
pub(super) async fn return_page(state: &AppState, target: String) -> Result<Response, OAuthError> {
    let refresh = HeaderValue::from_str(&format!("0; url={target}"))
        .map_err(|e| internal(trakkt_core::Error::Internal(e.to_string())))?;
    let body = Owner::new().with(|| view! { <OAuthReturnPage target=target/> }.to_html());
    let mut response = page(
        state,
        StatusCode::OK,
        "Returning to the app · Trakkt",
        &body,
        &[],
    )
    .await?;
    let headers = response.headers_mut();
    headers.insert(header::REFRESH, refresh);
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    Ok(response)
}

/// Wrap a server-rendered body in a document with the app's stylesheet and
/// theme, the page's own `scripts`, and no application bundle.
async fn page(
    state: &AppState,
    status: StatusCode,
    title: &'static str,
    body: &str,
    scripts: &[&str],
) -> Result<Response, OAuthError> {
    let index_path = format!("{}/index.html", state.config.dist_dir);
    let index = tokio::fs::read_to_string(&index_path)
        .await
        .map_err(|e| internal(trakkt_core::Error::Internal(format!("{index_path}: {e}"))))?;
    let stylesheets: String = index
        .split("<link")
        .skip(1)
        .filter_map(|rest| rest.split_once('>'))
        .filter(|(attributes, _)| attributes.contains(r#"rel="stylesheet""#))
        .map(|(attributes, _)| format!("<link{attributes}>"))
        .collect();
    if stylesheets.is_empty() {
        return Err(internal(trakkt_core::Error::Internal(format!(
            "{index_path} links no stylesheet"
        ))));
    }
    let mut tags = String::new();
    let mut allowed = String::new();
    for script in [trakkt_ui::THEME_INIT_SCRIPT].iter().chain(scripts) {
        tags.push_str(&format!("<script>{script}</script>"));
        let hash = STANDARD.encode(Sha256::digest(script.as_bytes()));
        allowed.push_str(&format!(" 'sha256-{hash}'"));
    }
    let document = format!(
        r#"<!DOCTYPE html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>{title}</title><link rel="icon" type="image/svg+xml" href="/public/trakkt-logo.svg">{tags}{stylesheets}</head><body class="min-h-screen bg-background text-foreground antialiased">{body}</body></html>"#
    );
    // Only these scripts may run.
    let policy = format!(
        "default-src 'none'; script-src{allowed}; \
         style-src 'self' 'unsafe-inline' https://fonts.googleapis.com; \
         font-src https://fonts.gstatic.com; img-src 'self'; form-action 'self'; \
         frame-ancestors 'none'; base-uri 'none'"
    );
    let mut response = (status, Html(document)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_str(&policy)
            .map_err(|e| internal(trakkt_core::Error::Internal(e.to_string())))?,
    );
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_token_naming_a_person_and_no_app_is_a_browser_session() {
        let claims = |names: &[&str]| {
            names
                .iter()
                .map(|name| ((*name).to_owned(), serde_json::json!("x")))
                .collect::<HashMap<_, _>>()
        };
        assert!(is_browser_session(&claims(&["user_id", "email"])));
        assert!(!is_browser_session(&claims(&["email", "client_name"])));
        assert!(!is_browser_session(&claims(&[])));
    }

    #[test]
    fn the_destination_picks_out_who_receives_the_answer() {
        for (address, owner) in [
            ("https://app.example/cb?x=1", "app.example"),
            ("https://trakkt.app@evil.example/cb", "evil.example"),
            ("http://127.0.0.1:5123/callback", "127.0.0.1"),
            ("http://[::1]:5123/callback", "[::1]"),
            ("cursor://anysphere.cursor-mcp/oauth/callback", "cursor"),
            ("myapp://trakkt.app/cb", "myapp"),
            ("com.example.app:/callback", "com.example.app"),
        ] {
            let shown = destination(address).expect("parsing a redirect address");
            assert_eq!(shown.owner, owner, "{address}");
            assert_eq!(
                format!("{}{}{}", shown.before, shown.owner, shown.after),
                address
            );
        }
    }
}
