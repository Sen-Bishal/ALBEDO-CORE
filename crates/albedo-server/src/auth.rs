//! Who is making a request.
//!
//! An app that signs people in with an outside provider (Supabase, Firebase,
//! Clerk, Auth0) names it in the config's `auth` block. A request then carries
//! that provider's token, and [`AuthRuntime`] turns it into a principal.
//!
//! A principal is request-scoped and never cached across requests: it is
//! resolved per request and passed down, so nothing here could hand one
//! visitor's answer to another. Caches that key rendered bytes by URL ask
//! [`Identity::varies_response`] first.

use axum::http::HeaderMap;
use dom_render_compiler::auth::{AuthRegistry, Principal};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Who is making this request, resolved once and passed down.
///
/// `Anonymous` is an ordinary outcome, not a failure: most requests to most apps
/// carry no sign-in, and an app that declared no provider has none at all.
#[derive(Debug, Clone, Default)]
pub enum Identity {
    /// No token, or one that was not accepted. Why it was not belongs in the
    /// log, not in anything a handler might branch on and leak.
    #[default]
    Anonymous,
    /// Signed in with an outside provider, whose token we verified.
    Outside {
        /// The principal.
        principal: Box<Principal>,
        /// The token itself, for `accessToken()`.
        access_token: AccessToken,
    },
}

/// A visitor's verified token. Debug never prints it.
#[derive(Clone, PartialEq, Eq)]
pub struct AccessToken(Arc<str>);

impl AccessToken {
    /// The credential, for handing to the server code it belongs to.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AccessToken(…)")
    }
}

impl Identity {
    /// The principal, if any.
    #[must_use]
    pub fn principal(&self) -> Option<&Principal> {
        match self {
            Self::Anonymous => None,
            Self::Outside { principal, .. } => Some(principal),
        }
    }

    /// The visitor's verified token.
    #[must_use]
    pub const fn access_token(&self) -> Option<&AccessToken> {
        match self {
            Self::Anonymous => None,
            Self::Outside { access_token, .. } => Some(access_token),
        }
    }

    /// Whether a response produced under this identity must stay out of a cache
    /// another visitor reads. `true` for anyone signed in: that can cost a cache
    /// hit, never a leak.
    #[must_use]
    pub const fn varies_response(&self) -> bool {
        !matches!(self, Self::Anonymous)
    }

    /// A signed-in visitor, for tests.
    #[cfg(test)]
    pub(crate) fn of(principal: Principal) -> Self {
        Self::Outside {
            principal: Box::new(principal),
            access_token: AccessToken("token".into()),
        }
    }
}

/// The app's declared providers, and what checks their tokens.
pub struct AuthRuntime {
    registry: AuthRegistry,
    outside: crate::outside_login::OutsideLogin,
}

impl AuthRuntime {
    /// Assemble from a lowered declaration.
    #[must_use]
    pub const fn new(registry: AuthRegistry, outside: crate::outside_login::OutsideLogin) -> Self {
        Self { registry, outside }
    }

    /// The lowered `auth` block.
    #[must_use]
    pub const fn registry(&self) -> &AuthRegistry {
        &self.registry
    }

    /// Resolve a request's identity.
    ///
    /// Never returns an error: a token nobody can check is a stranger's. The
    /// reason is logged and the request goes on as anonymous.
    pub async fn resolve(&self, headers: &HeaderMap) -> Identity {
        if self.registry.is_empty() {
            return Identity::Anonymous;
        }
        match self.outside.resolve(headers).await {
            Some((mut principal, access_token)) => {
                principal.retain_declared_roles(&self.registry.roles);
                Identity::Outside {
                    principal: Box::new(principal),
                    access_token: AccessToken(access_token.into()),
                }
            }
            None => Identity::Anonymous,
        }
    }
}

/// Wall-clock milliseconds since the epoch, the unit JavaScript's `Date` speaks.
#[must_use]
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dom_render_compiler::auth::PrincipalId;

    #[tokio::test]
    async fn an_app_with_no_provider_resolves_everyone_as_anonymous() {
        let runtime = AuthRuntime::new(
            AuthRegistry::default(),
            crate::outside_login::OutsideLogin::default(),
        );
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer a.b.c".parse().unwrap());
        assert!(runtime.resolve(&headers).await.principal().is_none());
    }

    #[test]
    fn a_signed_in_response_is_never_marked_shareable() {
        assert!(!Identity::Anonymous.varies_response());
        let signed_in = Identity::of(Principal::new(PrincipalId::mint(), "clerk"));
        assert!(signed_in.varies_response());
        assert!(
            !format!("{signed_in:?}").contains("token\""),
            "{signed_in:?}"
        );
    }
}
