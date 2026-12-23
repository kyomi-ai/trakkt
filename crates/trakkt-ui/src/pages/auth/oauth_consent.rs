// SPDX-License-Identifier: AGPL-3.0-or-later

//! Server-rendered pages of the MCP sign-in approval step.
//!
//! None of them is a client route. The server renders them into a document that
//! loads no application bundle, so the form works without it and the decision
//! is only ever an explicit POST by the person looking at the page.

use leptos::prelude::*;

use crate::components::{Alert, AlertDescription, AlertVariant, Button, ButtonSize, ButtonVariant};
use crate::pages::auth::auth_layout::AuthLayout;

/// Where the approval form posts the decision.
pub const DECISION_PATH: &str = "/api/v1/oauth/authorize";

/// The address the user is sent to after deciding, split so that the part that
/// says who receives the answer can be picked out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Destination {
    /// Everything before [`Self::owner`], such as `https://`.
    pub before: String,
    /// The host of a web address, or the scheme of an app's own address.
    pub owner: String,
    /// Everything after [`Self::owner`]: port, path and query.
    pub after: String,
}

/// Ask the signed-in user whether the app may act as them.
#[component]
pub fn OAuthConsentPage(
    /// The name the app registered for itself. Unverified.
    client_name: String,
    /// The signed-in account, as its email address.
    account: String,
    /// The name of the workspace being connected.
    workspace: String,
    destination: Destination,
    /// How long an unused connection lasts.
    unused_days: i64,
    transaction: String,
    csrf: String,
) -> impl IntoView {
    view! {
        <AuthLayout
            title=Signal::derive(|| "Allow access?".to_string())
            subtitle=Signal::derive(|| "An app is asking to connect to Trakkt.".to_string())
        >
            <div class="space-y-6">
                <div class="rounded-lg border border-border bg-card p-5 space-y-4">
                    <dl class="space-y-4 text-sm">
                        <div>
                            <dt class="font-medium text-muted-foreground">"The app calls itself"</dt>
                            <dd class="text-base font-semibold text-foreground break-words">
                                <bdi>{client_name}</bdi>
                            </dd>
                        </div>
                        <div>
                            <dt class="font-medium text-muted-foreground">"You will be sent to"</dt>
                            <dd class="font-mono text-muted-foreground break-all">
                                {destination.before}
                                <strong class="text-foreground">{destination.owner}</strong>
                                {destination.after}
                            </dd>
                        </div>
                        <div>
                            <dt class="font-medium text-muted-foreground">"Your account"</dt>
                            <dd class="text-foreground break-all">{account}</dd>
                        </div>
                        <div>
                            <dt class="font-medium text-muted-foreground">"Workspace"</dt>
                            <dd class="text-foreground break-words">
                                <bdi>{workspace}</bdi>
                            </dd>
                        </div>
                        <div>
                            <dt class="font-medium text-muted-foreground">"What it will be able to do"</dt>
                            <dd class="text-foreground">
                                "Act as you in this workspace: read, create, change and delete anything you can. "
                                "If you switch to another workspace later, its access follows you there. "
                                "It stays connected until you revoke it in your security settings, or until it goes unused for "
                                {unused_days} " days."
                            </dd>
                        </div>
                    </dl>
                </div>

                <Alert variant=AlertVariant::Warning>
                    <AlertDescription>
                        "Trakkt has not checked who made this app. Allow it only if you started this sign-in yourself and you trust the address above."
                    </AlertDescription>
                </Alert>

                <div class="flex gap-3">
                    <form method="post" action=DECISION_PATH class="flex-1">
                        <input type="hidden" name="transaction" value=transaction.clone()/>
                        <input type="hidden" name="csrf" value=csrf.clone()/>
                        <input type="hidden" name="decision" value="deny"/>
                        <Button
                            button_type="submit"
                            variant=ButtonVariant::Outline
                            size=ButtonSize::Lg
                            class="w-full"
                        >
                            "Cancel"
                        </Button>
                    </form>
                    <form method="post" action=DECISION_PATH class="flex-1">
                        <input type="hidden" name="transaction" value=transaction/>
                        <input type="hidden" name="csrf" value=csrf/>
                        <input type="hidden" name="decision" value="allow"/>
                        <Button button_type="submit" size=ButtonSize::Lg class="w-full">
                            "Allow"
                        </Button>
                    </form>
                </div>
            </div>
        </AuthLayout>
    }
}

/// Shown when a sign-in request cannot be acted on. It deliberately offers no
/// way back to the app: nothing about the request is trusted here.
#[component]
pub fn OAuthStoppedPage(title: &'static str, message: &'static str) -> impl IntoView {
    view! {
        <AuthLayout
            title=Signal::derive(move || title.to_string())
            subtitle=Signal::derive(|| "No access was given by this page.".to_string())
        >
            <p class="text-sm text-muted-foreground text-center">{message}</p>
        </AuthLayout>
    }
}

/// Carries the answer back to the app once the decision has been accepted.
#[component]
pub fn OAuthReturnPage(
    /// The app's redirect address with the authorization response on it.
    target: String,
) -> impl IntoView {
    view! {
        <AuthLayout
            title=Signal::derive(|| "Returning to the app".to_string())
            subtitle=Signal::derive(|| "You can close this tab once the app has your answer.".to_string())
        >
            <p class="text-sm text-center">
                <a href=target class="text-primary underline-offset-4 hover:underline">
                    "Continue to the app"
                </a>
            </p>
        </AuthLayout>
    }
}
