//! Who is asking: `user` on a page, in an action, in middleware and in an
//! endpoint.
//!
//! ALBEDO Core keeps no accounts. A service the app already uses signs its
//! visitors in, and this server checks the token that service issued.
//!
//! | module | holds |
//! |---|---|
//! | [`declare`] | the `auth` block: providers, roles, the sign-in route, the hosts it adds |
//! | [`outside`] | finding a token and deciding whether it is genuine |
//! | [`principal`] | [`Principal`], [`PrincipalId`] — the one shape every provider lands on |
//! | [`cookies`] | the one cookie reader |

pub mod cookies;
pub mod declare;
pub mod outside;
pub mod principal;

pub use cookies::{cookie_entries, read_cookie};
pub use declare::{
    is_valid_provider_name, preset_for, AuthDeclaration, AuthRegistry, AuthSchemaError, Preset,
    ProviderDecl, ResolvedProvider, SecretDecl, PRESETS,
};
pub use principal::{Principal, PrincipalId, PrincipalIdError, PRINCIPAL_ID_PREFIX};
