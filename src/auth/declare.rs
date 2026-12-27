//! The `auth` block in `albedo.config.ts`: who may sign your visitors in.
//!
//! ```ts
//! auth: {
//!   login: "/sign-in",
//!   roles: ["admin"],
//!   providers: {
//!     supabase: { domain: { env: "SUPABASE_DOMAIN" } },
//!     clerk:    { domain: { env: "CLERK_DOMAIN" } },
//!     acme:     { kind: "delegated", jwks: "https://id.acme.example/keys",
//!                 issuer: "https://id.acme.example" },
//!   },
//! }
//! ```
//!
//! Every provider is `"delegated"`: the service signs the visitor in, keeps the
//! account and issues a token, and this server checks that token against the
//! service's published keys (see [`super::outside`]). ALBEDO Core stores no
//! accounts, so a provider that would need them is a build error
//! ([`AuthSchemaError::NeedsAccounts`]).
//!
//! A known name brings its own addresses. Any other must say its `kind` and
//! where its keys are: guessing would give a sign-in nobody asked for.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use url::Url;

/// The one kind of provider there is.
pub const DELEGATED: &str = "delegated";

/// Names people write here that need accounts kept on the server.
const NEEDS_ACCOUNTS: &[&str] = &[
    "password",
    "magiclink",
    "passkey",
    "google",
    "microsoft",
    "apple",
    "twitch",
    "github",
    "gitlab",
    "discord",
];

/// How a secret reaches the runtime.
///
/// There is no bare-string form, deliberately. `clientSecret: "sk_live_…"` is
/// the spelling that puts a production credential in version control, and it is
/// also the spelling everyone reaches for first — so it is a build error that
/// names the alternative rather than a convenience that works.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum SecretDecl {
    /// Read from an environment variable at boot. **The intended form.**
    Env {
        /// The variable name.
        env: String,
    },
    /// A literal, for local experimentation. Second-class on purpose.
    Value {
        /// The literal secret.
        value: String,
    },
}

impl SecretDecl {
    /// Resolve against the process environment.
    ///
    /// # Errors
    /// [`AuthSchemaError::MissingEnv`] when an `env` form names a variable that
    /// is not set. Checked at boot rather than at declaration time, matching
    /// `SourceReader::from_declarations` — a config file is valid on a machine
    /// that has not exported the variable yet.
    pub fn resolve(&self, provider: &str, field: &'static str) -> Result<String, AuthSchemaError> {
        match self {
            Self::Value { value } => Ok(value.clone()),
            Self::Env { env } => std::env::var(env).map_err(|_| AuthSchemaError::MissingEnv {
                provider: provider.to_string(),
                field,
                variable: env.clone(),
            }),
        }
    }
}

/// A value that is not a secret, written as `"acme.example"` or, where it
/// differs between machines, as `{ env: "NAME" }`.
fn plain_or_declared<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<SecretDecl>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Written {
        Plain(String),
        Declared(SecretDecl),
    }
    Ok(
        Option::<Written>::deserialize(input)?.map(|written| match written {
            Written::Plain(value) => SecretDecl::Value { value },
            Written::Declared(declared) => declared,
        }),
    )
}

/// A provider whose addresses are known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Preset {
    /// The provider name this matches.
    pub name: &'static str,
    /// Where its keys are; `{domain}` is the provider's `domain`.
    pub jwks: &'static str,
    /// The `iss` its tokens carry.
    pub issuer: &'static str,
    /// The `aud` its tokens carry, when that is fixed.
    pub audience: Option<&'static str>,
    /// Principal field to claim, where the provider does not use the `OpenID` name.
    pub claims: &'static [(&'static str, &'static str)],
}

/// Every known provider.
pub const PRESETS: &[Preset] = &[
    Preset {
        name: "clerk",
        jwks: "https://{domain}/.well-known/jwks.json",
        issuer: "https://{domain}",
        audience: None,
        claims: &[],
    },
    Preset {
        name: "auth0",
        jwks: "https://{domain}/.well-known/jwks.json",
        issuer: "https://{domain}/",
        audience: None,
        claims: &[],
    },
    Preset {
        name: "supabase",
        jwks: "https://{domain}/auth/v1/.well-known/jwks.json",
        issuer: "https://{domain}/auth/v1",
        audience: None,
        claims: &[
            ("name", "user_metadata.full_name"),
            ("image", "user_metadata.avatar_url"),
        ],
    },
    // One key set for every project, so the project is told apart by `iss` and
    // `aud` alone.
    Preset {
        name: "firebase",
        jwks: "https://www.googleapis.com/service_accounts/v1/jwk/securetoken@system.gserviceaccount.com",
        issuer: "https://securetoken.google.com/{domain}",
        audience: Some("{domain}"),
        claims: &[],
    },
];

/// Look a provider name up in [`PRESETS`].
#[must_use]
pub fn preset_for(name: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|preset| preset.name == name)
}

/// Longest in-app path this crate will accept anywhere — a declared login
/// route, a submitted return path.
pub const MAX_APP_PATH_BYTES: usize = 2048;

/// Whether `raw` is a path on **this** app and nothing else.
///
/// ## One rule, two readers
///
/// Two places need this and they must not disagree: the `login` route declared
/// below, which the route gate redirects a stranger to, and
/// `albedo_server::forms::ReturnPath`, which decides where a form submit sends
/// the browser afterwards. Both are "a URL we are about to put in a `Location`
/// header", and the second one is **request-supplied** — so if the two spellings
/// of the rule ever drifted, the looser one would be the one attackers found.
///
/// ## The two characters that do all the work
///
/// `//evil.example` and `/\evil.example` are paths by any naive check — they
/// start with `/` — and both resolve in every browser as **protocol-relative
/// URLs pointing at another host**. That is why the second byte is tested
/// explicitly rather than the rule being written as "starts with `/`". For a
/// sign-in flow this is not a generic open redirect: "authenticate, then get
/// bounced somewhere else" is the credential-phishing chain, with the victim
/// already primed to trust wherever they land.
///
/// Control characters and non-ASCII are refused because the value ends up in a
/// header: a CR or LF is response splitting, and a raw non-ASCII byte is
/// something the HTTP layer would have to re-encode or reject. A browser
/// percent-encodes those anyway, so nothing legitimate is lost.
#[must_use]
pub fn is_rooted_app_path(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > MAX_APP_PATH_BYTES {
        return false;
    }
    let mut bytes = raw.bytes();
    if bytes.next() != Some(b'/') {
        return false;
    }
    if matches!(bytes.next(), Some(b'/' | b'\\')) {
        return false;
    }
    !raw.bytes()
        .any(|byte| byte.is_ascii_control() || !byte.is_ascii() || byte == b' ')
}

/// One declared provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ProviderDecl {
    /// Optional **only** when the name is in [`PRESETS`]; always
    /// [`DELEGATED`].
    #[serde(default)]
    pub kind: Option<String>,
    /// The `iss` every accepted token must carry. Overrides a preset.
    #[serde(default)]
    pub issuer: Option<String>,
    /// Tenant domain, substituted into a preset's addresses. Firebase has none;
    /// there it is the project id, spelled `project`. Public either way, so a
    /// plain string will do.
    #[serde(default, alias = "project", deserialize_with = "plain_or_declared")]
    pub domain: Option<SecretDecl>,
    /// The cookie the provider's browser SDK leaves its token in. Clerk's and
    /// Supabase's are known; any other provider's defaults to `<name>-token`.
    #[serde(default)]
    pub cookie: Option<String>,
    /// The secret a provider signs its tokens with, for one that shares a secret
    /// instead of publishing keys (an older Supabase project).
    #[serde(default)]
    pub secret: Option<SecretDecl>,
    /// Where the keys are published. Overrides a preset.
    #[serde(default)]
    pub jwks: Option<String>,
    /// Expected `aud`. Absent means the audience is not checked, which is
    /// correct for issuers that do not set one.
    #[serde(default)]
    pub audience: Option<String>,
    /// Which claim carries each principal field. Defaults to the `OpenID` standard
    /// names (`sub`, `email`, `name`, `picture`).
    #[serde(default, rename = "claimMap", alias = "claim_map")]
    pub claim_map: BTreeMap<String, String>,
}

/// The `auth` block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AuthDeclaration {
    /// The providers, by name. A `BTreeMap` because the hosts they yield become
    /// the egress allowlist, which must be the same on every build.
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderDecl>,

    /// The app's own sign-in route, e.g. `"/sign-in"`: where a page with
    /// `export const auth = "required"` sends a stranger. Without one, such a
    /// page answers `401`.
    #[serde(default)]
    pub login: Option<String>,

    /// The roles this app knows, e.g. `["admin", "payroll"]`.
    ///
    /// Declared, not inferred from what routes ask for: a route naming a role
    /// nobody declared is a typo until proven otherwise, and boot refuses it.
    /// Only a declared role counts, whatever a token claims.
    #[serde(default)]
    pub roles: Vec<String>,
}

/// Why an `auth` block was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthSchemaError {
    /// A role name outside `^[a-z][a-z0-9_-]{0,31}$`.
    InvalidRole {
        /// The offending name.
        role: String,
    },
    /// The same role declared twice.
    DuplicateRole {
        /// The repeated name.
        role: String,
    },
    /// Roles declared with no provider, so nobody could ever hold one.
    RolesWithoutProviders,
    /// A provider name outside its alphabet.
    InvalidName {
        /// The offending name.
        name: String,
    },
    /// The name is not a preset and no `kind` was declared.
    ProviderNeedsKind {
        /// The offending name.
        provider: String,
    },
    /// A sign-in this server would have to keep accounts for.
    NeedsAccounts {
        /// Provider name.
        provider: String,
    },
    /// A `kind` that is not one.
    UnknownKind {
        /// Provider name.
        provider: String,
        /// The value written.
        kind: String,
    },
    /// A field the declaration did not supply.
    MissingField {
        /// Provider name.
        provider: String,
        /// The absent field.
        field: &'static str,
        /// Why it is needed.
        reason: &'static str,
    },
    /// A declared URL did not parse, or is not an `https` origin.
    InvalidUrl {
        /// Provider name.
        provider: String,
        /// Which field.
        field: &'static str,
        /// The offending value.
        value: String,
        /// What was wrong.
        reason: String,
    },
    /// A cookie name is not a valid cookie token.
    InvalidCookie {
        /// The offending value.
        value: String,
        /// What was wrong.
        reason: String,
    },
    /// The declared `login` route is not a path on this app.
    InvalidLoginPath {
        /// The offending value.
        value: String,
    },
    /// A `SecretDecl::Env` named a variable that is not set.
    MissingEnv {
        /// Provider name.
        provider: String,
        /// Which field.
        field: &'static str,
        /// The variable name.
        variable: String,
    },
    /// An option has a value it does not accept.
    InvalidOption {
        /// Provider name.
        provider: String,
        /// Which field.
        field: &'static str,
        /// The offending value.
        value: String,
        /// What it accepts.
        expected: &'static str,
    },
}

impl std::fmt::Display for AuthSchemaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let presets = || {
            PRESETS
                .iter()
                .map(|preset| preset.name)
                .collect::<Vec<_>>()
                .join(", ")
        };
        match self {
            Self::InvalidRole { role } => write!(
                f,
                "auth role `{role}`: a role name must match [a-z][a-z0-9_-]{{0,31}}"
            ),
            Self::DuplicateRole { role } => {
                write!(f, "auth role `{role}` is declared more than once")
            }
            Self::RolesWithoutProviders => write!(
                f,
                "auth declares `roles` but no `providers` — nobody can sign in, so nobody could \
                 ever hold a role. Declare a provider, or remove `roles`"
            ),
            Self::InvalidName { name } => write!(
                f,
                "auth provider `{name}`: a provider name must match [a-z0-9_-]{{1,32}}"
            ),
            Self::ProviderNeedsKind { provider } => write!(
                f,
                "auth provider `{provider}` is not one ALBEDO Core knows ({}). For any other \
                 service, add `kind: \"delegated\"` with its `jwks` and `issuer`",
                presets()
            ),
            Self::NeedsAccounts { provider } => write!(
                f,
                "auth provider `{provider}` needs a server that keeps accounts, and ALBEDO Core \
                 keeps none. Turn it on in a sign-in service ({}) and declare that service here",
                presets()
            ),
            Self::UnknownKind { provider, kind } => write!(
                f,
                "auth provider `{provider}`: `kind: \"{kind}\"` is not one ALBEDO Core has. The \
                 only kind is \"delegated\": a service that signs people in and publishes the \
                 keys its tokens are checked with"
            ),
            Self::MissingField {
                provider,
                field,
                reason,
            } => write!(
                f,
                "auth provider `{provider}`: missing `{field}` — {reason}"
            ),
            Self::InvalidUrl {
                provider,
                field,
                value,
                reason,
            } => write!(
                f,
                "auth provider `{provider}`: `{field}` = `{value}` is not usable — {reason}"
            ),
            Self::InvalidCookie { value, reason } => {
                write!(f, "auth `cookie` = `{value}`: {reason}")
            }
            Self::InvalidLoginPath { value } => write!(
                f,
                "auth `login` = `{value}` is not a route on this app. It becomes a `Location` \
                 header the moment a stranger reaches a gated page, so it must be a rooted path \
                 like `/sign-in` — not an absolute URL, not protocol-relative (`//host`), and \
                 with no spaces or control characters"
            ),
            Self::MissingEnv {
                provider,
                field,
                variable,
            } => write!(
                f,
                "auth provider `{provider}`: `{field}` reads environment variable `{variable}`, \
                 which is not set"
            ),
            Self::InvalidOption {
                provider,
                field,
                value,
                expected,
            } => write!(
                f,
                "auth provider `{provider}`: `{field}` = `{value}` is not accepted — {expected}"
            ),
        }
    }
}

impl std::error::Error for AuthSchemaError {}

/// A validated provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProvider {
    /// The declared name.
    pub name: String,
    /// Where its keys are published.
    pub jwks: Url,
    /// The `iss` every accepted token must carry.
    pub issuer: String,
    /// Expected `aud`, when one is checked.
    pub audience: Option<String>,
    /// The cookie the token arrives in, when declared.
    pub cookie: Option<String>,
    /// The HMAC secret, still unresolved.
    pub secret: Option<SecretDecl>,
    /// Principal field to claim.
    pub claim_map: BTreeMap<String, String>,
}

/// The lowered `auth` block.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthRegistry {
    /// Providers, in name order.
    pub providers: Vec<ResolvedProvider>,
    /// The app's sign-in route. `None` means a gated page answers `401` rather
    /// than redirecting.
    pub login_path: Option<String>,
    /// The declared roles, sorted. The only ones a principal is ever credited
    /// with.
    pub roles: Vec<String>,
}

impl AuthRegistry {
    /// Whether `role` is one this app declared.
    #[must_use]
    pub fn declares_role(&self, role: &str) -> bool {
        self.roles
            .binary_search_by(|declared| declared.as_str().cmp(role))
            .is_ok()
    }

    /// Whether this app has no way to recognise anyone.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    /// Look a provider up by declared name.
    #[must_use]
    pub fn provider(&self, name: &str) -> Option<&ResolvedProvider> {
        self.providers.iter().find(|provider| provider.name == name)
    }

    /// Every host this block talks to: its share of the egress allowlist. Sorted,
    /// so the list is the same on every build.
    #[must_use]
    pub fn egress_hosts(&self) -> BTreeSet<String> {
        self.providers
            .iter()
            .filter_map(|provider| provider.jwks.host_str().map(str::to_string))
            .collect()
    }
}

impl AuthDeclaration {
    /// Whether every provider is one Core can serve. Reads no secret, so a build
    /// machine that holds none can ask.
    ///
    /// # Errors
    /// The first provider that is not.
    pub fn check_supported(&self) -> Result<(), AuthSchemaError> {
        self.providers
            .iter()
            .try_for_each(|(name, decl)| decl.check_kind(name))
    }

    /// Validate and lower the whole block.
    ///
    /// # Errors
    /// The first [`AuthSchemaError`] in name order, so the message is stable.
    pub fn lower(&self) -> Result<AuthRegistry, AuthSchemaError> {
        let providers = self
            .providers
            .iter()
            .map(|(name, decl)| decl.lower(name))
            .collect::<Result<Vec<_>, _>>()?;

        if let Some(raw) = self.login.as_deref().filter(|raw| !is_rooted_app_path(raw)) {
            return Err(AuthSchemaError::InvalidLoginPath {
                value: raw.to_string(),
            });
        }

        let mut roles = Vec::with_capacity(self.roles.len());
        for role in &self.roles {
            if !is_valid_role_name(role) {
                return Err(AuthSchemaError::InvalidRole { role: role.clone() });
            }
            if roles.contains(role) {
                return Err(AuthSchemaError::DuplicateRole { role: role.clone() });
            }
            roles.push(role.clone());
        }
        if !roles.is_empty() && providers.is_empty() {
            return Err(AuthSchemaError::RolesWithoutProviders);
        }
        roles.sort();

        Ok(AuthRegistry {
            providers,
            login_path: self.login.clone(),
            roles,
        })
    }
}

impl ProviderDecl {
    fn check_kind(&self, name: &str) -> Result<(), AuthSchemaError> {
        let provider = || name.to_string();
        match self.kind.as_deref() {
            Some(DELEGATED) => Ok(()),
            Some("password" | "magiclink" | "passkey" | "oauth" | "oidc") => {
                Err(AuthSchemaError::NeedsAccounts {
                    provider: provider(),
                })
            }
            Some(kind) => Err(AuthSchemaError::UnknownKind {
                provider: provider(),
                kind: kind.to_string(),
            }),
            None if preset_for(name).is_some() => Ok(()),
            None if NEEDS_ACCOUNTS.contains(&name) => Err(AuthSchemaError::NeedsAccounts {
                provider: provider(),
            }),
            None => Err(AuthSchemaError::ProviderNeedsKind {
                provider: provider(),
            }),
        }
    }

    /// Validate and lower one provider.
    ///
    /// # Errors
    /// See [`AuthSchemaError`].
    pub fn lower(&self, name: &str) -> Result<ResolvedProvider, AuthSchemaError> {
        if !is_valid_provider_name(name) {
            return Err(AuthSchemaError::InvalidName {
                name: name.to_string(),
            });
        }
        self.check_kind(name)?;
        let preset = preset_for(name);
        let domain = self
            .domain
            .as_ref()
            .map(|domain| domain.resolve(name, "domain"))
            .transpose()?;
        let built = |template: Option<&str>| Some(template?.replace("{domain}", domain.as_ref()?));

        let jwks = self
            .jwks
            .clone()
            .or_else(|| built(preset.map(|preset| preset.jwks)))
            .ok_or_else(|| AuthSchemaError::MissingField {
                provider: name.to_string(),
                field: "jwks",
                reason: "tokens are checked against the service's public keys, so we need their \
                         address — or a `domain`, for a service this one knows",
            })?;
        let issuer = self
            .issuer
            .clone()
            .or_else(|| built(preset.map(|preset| preset.issuer)))
            .ok_or_else(|| AuthSchemaError::MissingField {
                provider: name.to_string(),
                field: "issuer",
                reason: "a token is only accepted if its `iss` matches, so an unchecked issuer \
                         would accept any token these keys happen to verify",
            })?;
        let audience = self
            .audience
            .clone()
            .or_else(|| built(preset.and_then(|preset| preset.audience)));
        if let Some(cookie) = &self.cookie {
            validate_cookie_name(cookie)?;
        }

        let claim_map = self.claim_map_with_defaults(preset);
        // Whatever a person can edit about themself cannot say what they may do.
        if let Some(claim) = claim_map
            .get("roles")
            .filter(|claim| name == "supabase" && claim.starts_with("user_metadata"))
        {
            return Err(AuthSchemaError::InvalidOption {
                provider: name.to_string(),
                field: "claimMap.roles",
                value: claim.clone(),
                expected: "a signed-in user can edit their own `user_metadata`, so a role read \
                           from it is one they can give themself. Use `app_metadata`",
            });
        }

        Ok(ResolvedProvider {
            name: name.to_string(),
            jwks: key_set_url(name, &jwks)?,
            issuer,
            audience,
            cookie: self.cookie.clone(),
            secret: self.secret.clone(),
            claim_map,
        })
    }

    /// The `OpenID` names, then the preset's, then whatever the author declared.
    fn claim_map_with_defaults(&self, preset: Option<&Preset>) -> BTreeMap<String, String> {
        [
            ("subject", "sub"),
            ("email", "email"),
            ("name", "name"),
            ("image", "picture"),
        ]
        .iter()
        .chain(preset.map_or(&[][..], |preset| preset.claims))
        .map(|(field, claim)| ((*field).to_string(), (*claim).to_string()))
        .chain(self.claim_map.clone())
        .collect()
    }
}

/// A provider name has to survive being a URL path segment, a JSON key and a
/// column value, so it gets the narrow alphabet rather than a general one.
///
/// Lowercase-only because the name appears in `/_albedo/auth/{name}/start` and a
/// case-sensitive route that reads like a case-insensitive one is a support
/// ticket waiting to happen.
#[must_use]
pub fn is_valid_provider_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn require_https(provider: &str, field: &'static str, raw: &str) -> Result<Url, AuthSchemaError> {
    let url = Url::parse(raw).map_err(|err| AuthSchemaError::InvalidUrl {
        provider: provider.to_string(),
        field,
        value: raw.to_string(),
        reason: err.to_string(),
    })?;
    if url.scheme() != "https" {
        return Err(AuthSchemaError::InvalidUrl {
            provider: provider.to_string(),
            field,
            value: raw.to_string(),
            reason: format!(
                "scheme is `{}`; provider endpoints carry authorization codes and client \
                 secrets, so https is required even in development",
                url.scheme()
            ),
        });
    }
    if url.host_str().is_none() {
        return Err(AuthSchemaError::InvalidUrl {
            provider: provider.to_string(),
            field,
            value: raw.to_string(),
            reason: "no host".to_string(),
        });
    }
    Ok(url)
}

/// A key set's address. `https`, or `http` on this machine: `supabase start` and
/// the Firebase emulator serve theirs there, the keys are public, and nobody is
/// between us and a loopback address to swap them.
fn key_set_url(provider: &str, raw: &str) -> Result<Url, AuthSchemaError> {
    match Url::parse(raw) {
        Ok(url) if url.scheme() == "http" && is_loopback(&url) => Ok(url),
        _ => require_https(provider, "jwks", raw),
    }
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(name)) => name == "localhost",
        None => false,
    }
}

/// R1a · `^[a-z][a-z0-9_-]{0,31}$`. Stricter than a provider name on purpose: a
/// role is joined with `,` by the resolution query, named in route modules, and
/// may become part of a query instance's identity in R2.
#[must_use]
pub fn is_valid_role_name(role: &str) -> bool {
    let bytes = role.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && bytes.first().is_some_and(u8::is_ascii_lowercase)
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

/// Cookie names are RFC 6265 tokens, and the `__Host-` prefix carries
/// requirements a deployment has to actually meet.
fn validate_cookie_name(name: &str) -> Result<(), AuthSchemaError> {
    if name.is_empty() || name.len() > 64 {
        return Err(AuthSchemaError::InvalidCookie {
            value: name.to_string(),
            reason: "a cookie name must be 1–64 characters".to_string(),
        });
    }
    // RFC 6265 token: no separators, no control characters, ASCII only.
    const SEPARATORS: &[u8] = b"()<>@,;:\\\"/[]?={} \t";
    if !name
        .bytes()
        .all(|b| b.is_ascii_graphic() && !SEPARATORS.contains(&b))
    {
        return Err(AuthSchemaError::InvalidCookie {
            value: name.to_string(),
            reason: "a cookie name must be an RFC 6265 token — no spaces, separators or \
                     control characters"
                .to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn decl(json: serde_json::Value) -> AuthDeclaration {
        serde_json::from_value(json).expect("declaration parses")
    }

    fn lowered(json: serde_json::Value) -> Result<AuthRegistry, AuthSchemaError> {
        decl(json).lower()
    }

    #[test]
    fn a_known_service_builds_its_addresses_from_the_domain() {
        let registry = lowered(json!({ "providers": {
            "clerk": { "domain": "acme.clerk.test" },
            "firebase": { "project": "shop-1" },
            "supabase": { "domain": { "value": "abc.supabase.co" } },
        }}))
        .expect("lowers");
        let found = |name: &str| {
            let provider = registry.provider(name).expect(name);
            (provider.jwks.to_string(), provider.issuer.clone())
        };
        assert_eq!(
            found("clerk"),
            (
                "https://acme.clerk.test/.well-known/jwks.json".into(),
                "https://acme.clerk.test".into()
            )
        );
        assert_eq!(found("firebase").1, "https://securetoken.google.com/shop-1");
        assert_eq!(
            registry.provider("firebase").expect("firebase").audience,
            Some("shop-1".into())
        );
        assert_eq!(
            registry.provider("supabase").expect("supabase").claim_map["name"],
            "user_metadata.full_name"
        );
        assert_eq!(
            registry.egress_hosts().into_iter().collect::<Vec<_>>(),
            ["abc.supabase.co", "acme.clerk.test", "www.googleapis.com"]
        );
    }

    #[test]
    fn any_other_service_says_where_its_keys_are() {
        let own = json!({ "kind": "delegated", "jwks": "https://id.acme.test/keys",
                          "issuer": "https://id.acme.test", "claimMap": { "name": "nick" } });
        let registry = lowered(json!({ "providers": { "acme": own } })).expect("lowers");
        let acme = registry.provider("acme").expect("acme");
        assert_eq!(acme.jwks.as_str(), "https://id.acme.test/keys");
        assert_eq!(acme.claim_map["name"], "nick");
        assert_eq!(acme.claim_map["subject"], "sub");

        for (provider, field) in [
            (json!({ "kind": "delegated" }), "jwks"),
            (
                json!({ "kind": "delegated", "jwks": "https://id.acme.test/keys" }),
                "issuer",
            ),
        ] {
            let err = lowered(json!({ "providers": { "acme": provider } })).expect_err(field);
            assert!(
                matches!(&err, AuthSchemaError::MissingField { field: named, .. } if *named == field),
                "{err}"
            );
        }
        let err = lowered(json!({ "providers": { "acme": {} } })).expect_err("no kind");
        assert!(err.to_string().contains("kind: \"delegated\""), "{err}");
    }

    #[test]
    fn a_sign_in_that_needs_accounts_is_refused_and_says_what_to_use() {
        for providers in [
            json!({ "password": {} }),
            json!({ "google": { "clientId": { "env": "ID" } } }),
            json!({ "github": {} }),
            json!({ "okta": { "kind": "oidc", "issuer": "https://acme.okta.test" } }),
        ] {
            let declared = decl(json!({ "providers": providers }));
            let err = declared.check_supported().expect_err("refused");
            assert!(
                matches!(err, AuthSchemaError::NeedsAccounts { .. }),
                "{err}"
            );
            assert!(err.to_string().contains("supabase"), "{err}");
            assert_eq!(declared.lower(), Err(err));
        }
        let err = lowered(json!({ "providers": { "x": { "kind": "saml" } } })).expect_err("saml");
        assert!(matches!(err, AuthSchemaError::UnknownKind { .. }), "{err}");
    }

    #[test]
    fn keys_come_over_https_or_from_this_machine() {
        let with = |jwks: &str| {
            lowered(json!({ "providers": { "acme": {
                "kind": "delegated", "jwks": jwks, "issuer": "https://id.acme.test" } } }))
        };
        assert!(with("http://127.0.0.1:54321/keys").is_ok());
        assert!(with("http://localhost/keys").is_ok());
        for refused in [
            "http://id.acme.test/keys",
            "ftp://id.acme.test/keys",
            "keys",
        ] {
            assert!(
                matches!(with(refused), Err(AuthSchemaError::InvalidUrl { .. })),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_role_cannot_come_from_what_a_visitor_can_edit() {
        let with = |claim: &str| {
            lowered(json!({ "providers": { "supabase": {
                "domain": "abc.supabase.co", "claimMap": { "roles": claim } } } }))
        };
        assert!(with("app_metadata.roles").is_ok());
        assert!(matches!(
            with("user_metadata.roles"),
            Err(AuthSchemaError::InvalidOption { .. })
        ));
    }

    #[test]
    fn a_bare_string_secret_is_refused() {
        let parsed: Result<AuthDeclaration, _> = serde_json::from_value(json!({
            "providers": { "supabase": { "secret": "sk_live_oops" } }
        }));
        assert!(parsed.is_err());
    }

    #[test]
    fn an_unset_environment_variable_is_reported_with_its_name() {
        let err = lowered(json!({ "providers": {
            "clerk": { "domain": { "env": "ALBEDO_TEST_UNSET_DOMAIN" } } } }))
        .expect_err("unset");
        assert!(
            err.to_string().contains("ALBEDO_TEST_UNSET_DOMAIN"),
            "{err}"
        );
    }

    #[test]
    fn names_and_cookies_keep_to_their_alphabets() {
        for name in ["", "Clerk", "a b", "a/b"] {
            assert!(!is_valid_provider_name(name), "{name:?}");
        }
        assert!(is_valid_provider_name("my-idp_2"));
        let err = lowered(json!({ "providers": {
            "clerk": { "domain": "a.test", "cookie": "bad name" } } }))
        .expect_err("a space");
        assert!(
            matches!(err, AuthSchemaError::InvalidCookie { .. }),
            "{err}"
        );
    }

    #[test]
    fn the_login_route_is_a_path_on_this_app() {
        let with = |login: &str| lowered(json!({ "login": login }));
        assert_eq!(
            with("/sign-in").expect("rooted").login_path.as_deref(),
            Some("/sign-in")
        );
        for refused in [
            "",
            "sign-in",
            "//evil.test",
            "/\\evil.test",
            "https://x.test",
            "/a b",
        ] {
            assert!(
                matches!(with(refused), Err(AuthSchemaError::InvalidLoginPath { .. })),
                "{refused:?}"
            );
        }
        assert_eq!(lowered(json!({})).expect("empty").login_path, None);
    }

    #[test]
    fn roles_are_declared_once_and_held_by_someone() {
        let with = |roles: serde_json::Value| {
            lowered(json!({ "roles": roles,
                            "providers": { "clerk": { "domain": "a.test" } } }))
        };
        let registry = with(json!(["payroll", "admin"])).expect("lowers");
        assert_eq!(registry.roles, ["admin", "payroll"]);
        assert!(registry.declares_role("admin") && !registry.declares_role("root"));
        assert!(matches!(
            with(json!(["Admin"])),
            Err(AuthSchemaError::InvalidRole { .. })
        ));
        assert!(matches!(
            with(json!(["a", "a"])),
            Err(AuthSchemaError::DuplicateRole { .. })
        ));
        assert_eq!(
            lowered(json!({ "roles": ["admin"] })),
            Err(AuthSchemaError::RolesWithoutProviders)
        );
    }
}
