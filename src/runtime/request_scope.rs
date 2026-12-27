//! What server code can ask about the request it runs for: `cookies` and
//! `accessToken()`.
//!
//! Both read the open pass and nothing else, so a value cannot outlive the
//! request it came with: outside one (a module's top level, a job) they throw.
//! The token is a call rather than a field of `user` because `user` is handed to
//! components, and what a component is handed can end up in the page.

use serde::Serialize;
use std::collections::BTreeMap;

/// One request, as the pass that serves it sees it.
#[derive(Clone, Default, Serialize)]
pub struct RequestScope {
    /// The app's own cookies. The server strips its session cookies first.
    pub cookies: BTreeMap<String, String>,
    /// The visitor's verified token from an outside sign-in provider.
    #[serde(rename = "token")]
    pub access_token: Option<String>,
    /// Whether the answer has yet to start, so a cookie can still be set.
    #[serde(rename = "write")]
    pub may_set_cookies: bool,
}

/// Without the values: both halves are credentials.
impl std::fmt::Debug for RequestScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RequestScope")
            .field("cookies", &self.cookies.len())
            .field("signed_in", &self.access_token.is_some())
            .field("may_set_cookies", &self.may_set_cookies)
            .finish()
    }
}

impl RequestScope {
    /// The JSON `__ALBEDO_WEB_PASS` opens the pass with.
    #[must_use]
    pub fn to_script(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "null".to_string())
    }
}
