// SPDX-License-Identifier: AGPL-3.0-or-later

//! What tests of the pages the server renders itself need: a frontend
//! directory for them to read, and their form fields.

use std::{
    ops::{Deref, DerefMut},
    path::PathBuf,
    sync::Arc,
};

use trakkt_server::state::AppState;

/// A throwaway directory standing in for the Trunk `dist` output.
///
/// `cargo test` never builds the frontend, so no real dist directory exists;
/// each test creates its own and populates it with exactly the files that test
/// needs. Owning a directory per test is also what keeps them independent: one
/// without `index.html` can run alongside others that have it.
pub struct TempDistDir(PathBuf);

impl TempDistDir {
    /// Create an empty dist directory. `label` only makes a leaked directory
    /// traceable to the test that made it; the uuid is what makes it unique.
    pub fn empty(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("trakkt-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).expect("creating the temporary dist directory");
        Self(path)
    }

    /// Create a dist directory holding `index_html` as `index.html`, which is
    /// the state a built frontend is in.
    pub fn containing(label: &str, index_html: &str) -> Self {
        let dir = Self::empty(label);
        std::fs::write(dir.0.join("index.html"), index_html)
            .expect("writing index.html into the temporary dist directory");
        dir
    }

    pub fn path(&self) -> &str {
        self.0
            .to_str()
            .expect("the temporary dist directory path is valid UTF-8")
    }
}

impl Drop for TempDistDir {
    fn drop(&mut self) {
        // Reported rather than propagated: this runs during unwinding when a
        // test fails, and panicking there aborts the process and destroys the
        // assertion failure that matters. `eprintln!` rather than
        // `tracing::warn!` because an integration test binary installs no
        // subscriber, so a tracing event here would go nowhere.
        if let Err(err) = std::fs::remove_dir_all(&self.0) {
            eprintln!(
                "could not remove temporary dist directory {}: {err}",
                self.0.display()
            );
        }
    }
}

/// A server state together with the frontend directory it reads, which lasts
/// as long as the state does.
pub struct WithFrontend {
    state: AppState,
    _dist: TempDistDir,
}

/// Give `state` a frontend with a stylesheet for the server's pages to link.
pub fn with_frontend(mut state: AppState) -> WithFrontend {
    let dist = TempDistDir::containing(
        "server-pages",
        r#"<head><link rel="stylesheet" href="/output-test.css"/></head>"#,
    );
    Arc::make_mut(&mut state.config).dist_dir = dist.path().to_owned();
    WithFrontend { state, _dist: dist }
}

impl Deref for WithFrontend {
    type Target = AppState;

    fn deref(&self) -> &AppState {
        &self.state
    }
}

impl DerefMut for WithFrontend {
    fn deref_mut(&mut self) -> &mut AppState {
        &mut self.state
    }
}

/// The value of the hidden field `name` on a server-rendered form.
pub fn hidden(page: &str, name: &str) -> String {
    page.split_once(&format!(r#"name="{name}" value=""#))
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(value, _)| value.to_owned())
        .unwrap_or_else(|| panic!("the page has no {name} field: {page}"))
}
