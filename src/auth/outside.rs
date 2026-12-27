//! Sign-in that somebody else runs: Supabase, Firebase, Clerk, Auth0, or any
//! issuer that publishes its keys (`kind: "delegated"`).
//!
//! The provider's browser SDK signs the visitor in and leaves a signed token in
//! a cookie. This module finds that token and decides whether it is genuine;
//! fetching and keeping the provider's keys is the server's half. Nothing here
//! touches a network, a clock or a database.
//!
//! ## What is checked, and in which order
//!
//! 1. The **algorithm is chosen by our key, never by the token**. An `alg` the key was not made for
//!    is refused, which is what stops a token signed with a public key passing as an HMAC. `none`
//!    has no key and so no way in.
//! 2. The signature, before any claim is believed.
//! 3. `iss` exactly, `aud` when the provider declares one, `exp` always, `nbf` when present, and a
//!    non-empty `sub`.
//!
//! ## What a verified visitor becomes
//!
//! A principal whose id is a hash of the issuer and the subject: the same person
//! is the same `user.id` on every request with no row stored, and a subject such
//! as `google-oauth2|104…` never has to fit the id alphabet. The provider's own
//! id is `user.subject`, which is what its database rows are keyed by.
//!
//! A token stays good until it expires. There is no way to revoke one sooner:
//! the provider's token lifetime is the bound.

use super::cookies::cookie_entries;
use super::declare::ResolvedProvider;
use super::principal::{Principal, PrincipalId, PRINCIPAL_ID_PREFIX};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ring::signature::{
    RsaPublicKeyComponents, UnparsedPublicKey, ECDSA_P256_SHA256_FIXED, RSA_PKCS1_2048_8192_SHA256,
};
use serde::Deserialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

/// Longer than any token a provider issues, short enough that a hostile cookie
/// costs nothing to refuse.
const MAX_TOKEN_BYTES: usize = 16 * 1024;

/// How far ahead of us an issuer's clock may be, for `nbf` only. `exp` gets no
/// allowance: a token is over when it says so.
const CLOCK_SKEW_SECS: i64 = 60;

/// Most pieces a cookie library splits one token into.
const MAX_CHUNKS: usize = 16;

/// Why a token was refused. For the log: a visitor is only ever anonymous.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    Malformed,
    /// Signed by a key we do not hold. The one refusal that fetching the keys
    /// again could change.
    UnknownKey,
    WrongAlgorithm,
    BadSignature,
    WrongIssuer,
    WrongAudience,
    Expired,
    NotYetValid,
    NoSubject,
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Malformed => "it is not a signed token",
            Self::UnknownKey => "it was signed by a key the provider does not publish",
            Self::WrongAlgorithm => "its algorithm is not the one its key is for",
            Self::BadSignature => "its signature does not verify",
            Self::WrongIssuer => "another issuer made it",
            Self::WrongAudience => "it was made for another application",
            Self::Expired => "it has expired",
            Self::NotYetValid => "it is not valid yet",
            Self::NoSubject => "it names nobody",
        })
    }
}

/// One provider's published keys.
#[derive(Debug, Clone, Default)]
pub struct KeySet(Vec<Key>);

#[derive(Debug, Clone)]
struct Key {
    id: Option<String>,
    public: PublicKey,
}

#[derive(Debug, Clone)]
enum PublicKey {
    Rsa { n: Vec<u8>, e: Vec<u8> },
    P256 { point: Vec<u8> },
}

#[derive(Deserialize)]
struct Jwks {
    keys: Vec<Jwk>,
}

#[derive(Deserialize)]
struct Jwk {
    kty: String,
    kid: Option<String>,
    alg: Option<String>,
    #[serde(rename = "use")]
    usage: Option<String>,
    crv: Option<String>,
    n: Option<String>,
    e: Option<String>,
    x: Option<String>,
    y: Option<String>,
}

fn unpadded(text: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text.trim_end_matches('=')).ok()
}

impl KeySet {
    /// Read a published key set. Keys of a kind we do not verify with are
    /// skipped, so a provider that adds one breaks nothing.
    ///
    /// # Errors
    /// When the body is not a key set at all.
    pub fn parse(body: &[u8]) -> Result<Self, String> {
        let jwks: Jwks =
            serde_json::from_slice(body).map_err(|err| format!("not a JSON key set: {err}"))?;
        Ok(Self(
            jwks.keys.into_iter().filter_map(Jwk::usable).collect(),
        ))
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The key a token names. A token that names none is matched only when there
    /// is a single key it could mean.
    fn find(&self, id: Option<&str>) -> Option<&Key> {
        match id {
            Some(id) => self.0.iter().find(|key| key.id.as_deref() == Some(id)),
            None => match self.0.as_slice() {
                [only] => Some(only),
                _ => None,
            },
        }
    }
}

impl Jwk {
    fn usable(self) -> Option<Key> {
        if self.usage.as_deref().is_some_and(|usage| usage != "sig") {
            return None;
        }
        let declared = |alg: &str| self.alg.as_deref().is_none_or(|stated| stated == alg);
        let public = match self.kty.as_str() {
            "RSA" if declared("RS256") => PublicKey::Rsa {
                n: unpadded(self.n.as_deref()?)?,
                e: unpadded(self.e.as_deref()?)?,
            },
            "EC" if declared("ES256") && self.crv.as_deref() == Some("P-256") => {
                let (x, y) = (unpadded(self.x.as_deref()?)?, unpadded(self.y.as_deref()?)?);
                if x.len() != 32 || y.len() != 32 {
                    return None;
                }
                PublicKey::P256 {
                    point: [&[4], x.as_slice(), y.as_slice()].concat(),
                }
            }
            _ => return None,
        };
        Some(Key {
            id: self.kid,
            public,
        })
    }
}

impl PublicKey {
    const fn algorithm(&self) -> &'static str {
        match self {
            Self::Rsa { .. } => "RS256",
            Self::P256 { .. } => "ES256",
        }
    }

    fn verifies(&self, message: &[u8], signature: &[u8]) -> bool {
        match self {
            Self::Rsa { n, e } => RsaPublicKeyComponents { n, e }
                .verify(&RSA_PKCS1_2048_8192_SHA256, message, signature)
                .is_ok(),
            Self::P256 { point } => UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, point)
                .verify(message, signature)
                .is_ok(),
        }
    }
}

/// Where a provider's browser SDK leaves its token.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TokenCookie {
    /// The token itself.
    Plain(String),
    /// Supabase's: the whole session as JSON, possibly encoded and split.
    SupabaseSession(String),
}

/// One declared provider, ready to judge tokens.
#[derive(Clone)]
pub struct Verifier {
    provider: String,
    issuer: String,
    audience: Option<String>,
    /// HMAC secret, for a provider that signs with one. Its presence is what
    /// makes HS256 acceptable at all.
    secret: Option<Vec<u8>>,
    cookie: TokenCookie,
    claims: std::collections::BTreeMap<String, String>,
}

/// Without the secret.
impl std::fmt::Debug for Verifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Verifier")
            .field("provider", &self.provider)
            .field("issuer", &self.issuer)
            .field("cookie", &self.cookie)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct Header {
    alg: String,
    kid: Option<String>,
    crit: Option<Value>,
}

impl Verifier {
    /// The verifier for a declared provider.
    ///
    /// # Errors
    /// When its secret names a variable that is not set.
    pub fn of(provider: &ResolvedProvider) -> Result<Self, super::AuthSchemaError> {
        let secret = provider
            .secret
            .as_ref()
            .map(|secret| secret.resolve(&provider.name, "secret"))
            .transpose()?
            .map(String::into_bytes);
        let cookie = match (&provider.cookie, provider.name.as_str()) {
            (Some(name), _) => TokenCookie::Plain(name.clone()),
            (None, "clerk") => TokenCookie::Plain("__session".to_string()),
            (None, "supabase") => {
                // supabase-js names it after the first label of the project URL.
                let label = provider
                    .jwks
                    .host_str()
                    .and_then(|host| host.split('.').next())
                    .unwrap_or_default();
                TokenCookie::SupabaseSession(format!("sb-{label}-auth-token"))
            }
            (None, name) => TokenCookie::Plain(format!("{name}-token")),
        };
        Ok(Self {
            provider: provider.name.clone(),
            issuer: provider.issuer.clone(),
            audience: provider.audience.clone(),
            secret,
            cookie,
            claims: provider.claim_map.clone(),
        })
    }

    /// The declared provider name.
    #[must_use]
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// This provider's token in a `Cookie` header, unverified.
    #[must_use]
    pub fn token_in(&self, cookies: &str) -> Option<String> {
        let read = |name: &str| {
            cookie_entries(cookies)
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value)
        };
        let token = match &self.cookie {
            TokenCookie::Plain(name) => read(name)?.to_string(),
            TokenCookie::SupabaseSession(name) => {
                let whole = match read(name) {
                    Some(value) => value.to_string(),
                    None => (0..MAX_CHUNKS)
                        .map_while(|index| read(&format!("{name}.{index}")))
                        .collect(),
                };
                access_token_of(&whole)?
            }
        };
        (!token.is_empty() && token.len() <= MAX_TOKEN_BYTES).then_some(token)
    }

    /// Whether `token` can be judged without the provider's published keys.
    #[must_use]
    pub fn uses_secret(&self) -> bool {
        self.secret.is_some()
    }

    /// Judge `token` at `now_secs`.
    ///
    /// # Errors
    /// Why it was refused.
    pub fn verify(
        &self,
        token: &str,
        keys: &KeySet,
        now_secs: i64,
    ) -> Result<Principal, Rejection> {
        if token.len() > MAX_TOKEN_BYTES {
            return Err(Rejection::Malformed);
        }
        let (message, signature) = token.rsplit_once('.').ok_or(Rejection::Malformed)?;
        let (header, payload) = message.split_once('.').ok_or(Rejection::Malformed)?;
        let signature = unpadded(signature).ok_or(Rejection::Malformed)?;
        let header: Header = unpadded(header)
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .ok_or(Rejection::Malformed)?;
        // An extension the issuer says must be understood, and we do not.
        if header.crit.is_some() {
            return Err(Rejection::Malformed);
        }

        let genuine = if header.alg == "HS256" {
            let secret = self.secret.as_ref().ok_or(Rejection::WrongAlgorithm)?;
            let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret);
            ring::hmac::verify(&key, message.as_bytes(), &signature).is_ok()
        } else {
            let key = keys
                .find(header.kid.as_deref())
                .ok_or(Rejection::UnknownKey)?;
            if key.public.algorithm() != header.alg {
                return Err(Rejection::WrongAlgorithm);
            }
            key.public.verifies(message.as_bytes(), &signature)
        };
        if !genuine {
            return Err(Rejection::BadSignature);
        }

        let claims: Map<String, Value> = unpadded(payload)
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .ok_or(Rejection::Malformed)?;
        self.judge(claims, now_secs)
    }

    fn judge(&self, claims: Map<String, Value>, now_secs: i64) -> Result<Principal, Rejection> {
        if claims.get("iss").and_then(Value::as_str) != Some(self.issuer.as_str()) {
            return Err(Rejection::WrongIssuer);
        }
        if let Some(wanted) = &self.audience {
            let made_for_us = match claims.get("aud") {
                Some(Value::String(one)) => one == wanted,
                Some(Value::Array(many)) => many.iter().any(|one| one.as_str() == Some(wanted)),
                _ => false,
            };
            if !made_for_us {
                return Err(Rejection::WrongAudience);
            }
        }
        let expires = seconds(&claims, "exp").ok_or(Rejection::Expired)?;
        if expires <= now_secs {
            return Err(Rejection::Expired);
        }
        if seconds(&claims, "nbf").is_some_and(|from| from > now_secs + CLOCK_SKEW_SECS) {
            return Err(Rejection::NotYetValid);
        }
        let subject = self
            .claim(&claims, "subject")
            .and_then(Value::as_str)
            .filter(|subject| !subject.is_empty())
            .ok_or(Rejection::NoSubject)?
            .to_string();

        let id = PrincipalId::parse(outside_id(&self.issuer, &subject))
            .map_err(|_| Rejection::NoSubject)?;
        let mut principal = Principal::new(id, self.provider.clone());
        let text = |field: &str| {
            self.claim(&claims, field)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        // An address the provider itself says is unproven belongs to whoever
        // typed it, so it is not shown as this person's.
        principal.email = match claims.get("email_verified") {
            Some(Value::Bool(false)) => None,
            _ => text("email"),
        };
        principal.name = text("name");
        principal.image = text("image");
        principal.roles = match self.claim(&claims, "roles") {
            Some(Value::String(one)) => vec![one.clone()],
            Some(Value::Array(many)) => many
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            _ => Vec::new(),
        };
        principal.roles.sort();
        principal.roles.dedup();
        principal.providers = vec![self.provider.clone()];
        principal.subject = Some(subject);
        principal.session_expires_at = Some(expires.saturating_mul(1000));
        principal.claims = claims;
        Ok(principal)
    }

    /// The claim a principal field is mapped to: by its full name first, since
    /// some are URLs with dots in them, then as a path into nested objects.
    fn claim<'a>(&self, claims: &'a Map<String, Value>, field: &str) -> Option<&'a Value> {
        let name = self.claims.get(field)?;
        if let Some(value) = claims.get(name) {
            return Some(value);
        }
        let mut parts = name.split('.');
        let first = claims.get(parts.next()?)?;
        parts.try_fold(first, |value, part| value.get(part))
    }
}

fn seconds(claims: &Map<String, Value>, name: &str) -> Option<i64> {
    let value = claims.get(name)?;
    // Some issuers write a fraction; the whole second before it is the safe one.
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|seconds| seconds.floor() as i64))
}

fn outside_id(issuer: &str, subject: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"albedo outside principal\0");
    hash.update(issuer.as_bytes());
    hash.update([0]);
    hash.update(subject.as_bytes());
    let mut id = String::from(PRINCIPAL_ID_PREFIX);
    for byte in hash.finalize().iter().take(16) {
        let _ = write!(id, "{byte:02x}");
    }
    id
}

/// The access token inside a stored Supabase session: JSON, percent-encoded or
/// `base64-` prefixed, an object today and an array in older helpers.
fn access_token_of(stored: &str) -> Option<String> {
    // The JSON around the token is larger than the token alone.
    if stored.is_empty() || stored.len() > MAX_TOKEN_BYTES * 4 {
        return None;
    }
    let json = match stored.strip_prefix("base64-") {
        Some(encoded) => unpadded(encoded)?,
        None => crate::middleware::matcher::percent_decode_path(stored)
            .as_bytes()
            .to_vec(),
    };
    let session: Value = serde_json::from_slice(&json).ok()?;
    session
        .get("access_token")
        .or_else(|| session.get(0))
        .and_then(Value::as_str)
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::super::declare::ProviderDecl;
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
    use serde_json::json;

    const NOW: i64 = 1_800_000_000;
    const ISSUER: &str = "https://abc.supabase.co/auth/v1";

    struct Signer {
        pair: EcdsaKeyPair,
        random: SystemRandom,
    }

    impl Signer {
        fn new() -> Self {
            let random = SystemRandom::new();
            let der = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random)
                .expect("a key");
            Self {
                pair: EcdsaKeyPair::from_pkcs8(
                    &ECDSA_P256_SHA256_FIXED_SIGNING,
                    der.as_ref(),
                    &random,
                )
                .expect("its pair"),
                random,
            }
        }

        fn jwks(&self, kid: &str) -> Vec<u8> {
            let point = self.pair.public_key().as_ref();
            json!({ "keys": [{
                "kty": "EC", "crv": "P-256", "kid": kid, "alg": "ES256", "use": "sig",
                "x": URL_SAFE_NO_PAD.encode(&point[1..33]),
                "y": URL_SAFE_NO_PAD.encode(&point[33..65]),
            }]})
            .to_string()
            .into_bytes()
        }

        fn sign(&self, header: &Value, claims: &Value) -> String {
            let message = message(header, claims);
            let signature = self
                .pair
                .sign(&self.random, message.as_bytes())
                .expect("signs");
            format!("{message}.{}", URL_SAFE_NO_PAD.encode(signature.as_ref()))
        }
    }

    fn message(header: &Value, claims: &Value) -> String {
        format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        )
    }

    fn hmac_signed(secret: &[u8], header: &Value, claims: &Value) -> String {
        let message = message(header, claims);
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret);
        let tag = ring::hmac::sign(&key, message.as_bytes());
        format!("{message}.{}", URL_SAFE_NO_PAD.encode(tag.as_ref()))
    }

    fn verifier(name: &str, decl: Value) -> Verifier {
        let decl: ProviderDecl = serde_json::from_value(decl).expect("parses");
        Verifier::of(&decl.lower(name).expect("lowers")).expect("resolves")
    }

    fn supabase() -> Verifier {
        verifier(
            "supabase",
            json!({ "domain": { "value": "abc.supabase.co" } }),
        )
    }

    fn claims() -> Value {
        json!({
            "iss": ISSUER, "sub": "0b1c-uuid", "aud": "authenticated",
            "exp": NOW + 3600, "email": "a@b.c",
            "user_metadata": { "full_name": "Ada" },
        })
    }

    fn es256() -> Value {
        json!({ "alg": "ES256", "kid": "k1", "typ": "JWT" })
    }

    #[test]
    fn a_genuine_token_is_the_same_person_every_time() {
        let signer = Signer::new();
        let keys = KeySet::parse(&signer.jwks("k1")).expect("keys");
        let token = signer.sign(&es256(), &claims());
        let first = supabase().verify(&token, &keys, NOW).expect("verifies");
        let second = supabase()
            .verify(&signer.sign(&es256(), &claims()), &keys, NOW + 5)
            .expect("verifies");
        assert_eq!(first.id, second.id);
        assert_eq!(first.subject.as_deref(), Some("0b1c-uuid"));
        assert_eq!(first.email.as_deref(), Some("a@b.c"));
        assert_eq!(first.name.as_deref(), Some("Ada"));
        assert_eq!(first.session_expires_at, Some((NOW + 3600) * 1000));
        assert!(first.roles.is_empty());
    }

    #[test]
    fn the_same_subject_at_another_issuer_is_another_person() {
        assert_ne!(
            outside_id("https://a.test", "1"),
            outside_id("https://b.test", "1")
        );
        assert_ne!(
            outside_id("https://a.test", "12"),
            outside_id("https://a.test1", "2")
        );
    }

    #[test]
    fn every_claim_that_must_hold_is_checked() {
        let signer = Signer::new();
        let keys = KeySet::parse(&signer.jwks("k1")).expect("keys");
        let with = |field: &str, value: Value| {
            let mut claims = claims();
            claims[field] = value;
            signer.sign(&es256(), &claims)
        };
        let refused = |token: &str| supabase().verify(token, &keys, NOW).unwrap_err();
        assert_eq!(
            refused(&with("iss", json!("https://evil.test"))),
            Rejection::WrongIssuer
        );
        assert_eq!(refused(&with("exp", json!(NOW))), Rejection::Expired);
        assert_eq!(refused(&with("exp", Value::Null)), Rejection::Expired);
        assert_eq!(
            refused(&with("nbf", json!(NOW + 61))),
            Rejection::NotYetValid
        );
        assert_eq!(refused(&with("sub", json!(""))), Rejection::NoSubject);

        let audience = verifier(
            "supabase",
            json!({ "domain": { "value": "abc.supabase.co" }, "audience": "mine" }),
        );
        assert_eq!(
            audience.verify(&with("aud", json!("yours")), &keys, NOW),
            Err(Rejection::WrongAudience)
        );
        assert!(audience
            .verify(&with("aud", json!(["yours", "mine"])), &keys, NOW)
            .is_ok());
    }

    /// The two classic forgeries: no signature, and the public key used as an
    /// HMAC secret.
    #[test]
    fn a_token_cannot_choose_its_own_algorithm() {
        let signer = Signer::new();
        let jwks = signer.jwks("k1");
        let keys = KeySet::parse(&jwks).expect("keys");
        let header = |alg: &str| json!({ "alg": alg, "kid": "k1" });

        let unsigned = format!("{}.", message(&header("none"), &claims()));
        assert_eq!(
            supabase().verify(&unsigned, &keys, NOW),
            Err(Rejection::WrongAlgorithm)
        );
        let forged = hmac_signed(&jwks, &header("HS256"), &claims());
        assert_eq!(
            supabase().verify(&forged, &keys, NOW),
            Err(Rejection::WrongAlgorithm)
        );
        assert_eq!(
            supabase().verify(&signer.sign(&header("RS256"), &claims()), &keys, NOW),
            Err(Rejection::WrongAlgorithm)
        );
    }

    #[test]
    fn a_tampered_or_foreign_token_is_refused() {
        let signer = Signer::new();
        let keys = KeySet::parse(&signer.jwks("k1")).expect("keys");
        let token = signer.sign(&es256(), &claims());
        let (message, signature) = token.rsplit_once('.').expect("three parts");
        let (header, _) = message.split_once('.').expect("two parts");
        let mut other = claims();
        other["sub"] = json!("someone-else");
        let tampered = format!(
            "{header}.{}.{signature}",
            URL_SAFE_NO_PAD.encode(other.to_string())
        );
        assert_eq!(
            supabase().verify(&tampered, &keys, NOW),
            Err(Rejection::BadSignature)
        );
        assert_eq!(
            supabase().verify(&Signer::new().sign(&es256(), &claims()), &keys, NOW),
            Err(Rejection::BadSignature)
        );
        assert_eq!(
            supabase().verify(
                &signer.sign(&json!({ "alg": "ES256", "kid": "k2" }), &claims()),
                &keys,
                NOW
            ),
            Err(Rejection::UnknownKey)
        );
        for junk in ["", ".", "..", "a.b", "a.b.c", "💥.💥.💥"] {
            assert_eq!(
                supabase().verify(junk, &keys, NOW),
                Err(Rejection::Malformed),
                "{junk:?}"
            );
        }
    }

    #[test]
    fn a_secret_signs_only_where_one_is_declared() {
        let declared = verifier(
            "supabase",
            json!({
                "domain": { "value": "abc.supabase.co" },
                "secret": { "value": "a-long-shared-secret" },
            }),
        );
        let token = hmac_signed(
            b"a-long-shared-secret",
            &json!({ "alg": "HS256" }),
            &claims(),
        );
        let none = KeySet::default();
        assert!(declared.verify(&token, &none, NOW).is_ok());
        assert_eq!(
            declared.verify(
                &hmac_signed(b"guess", &json!({ "alg": "HS256" }), &claims()),
                &none,
                NOW
            ),
            Err(Rejection::BadSignature)
        );
        assert!(!format!("{declared:?}").contains("shared-secret"));
    }

    #[test]
    fn the_supabase_session_cookie_is_read_in_every_form_it_is_written() {
        let session = json!({ "access_token": "a.b.c", "refresh_token": "r" }).to_string();
        let encoded = format!("base64-{}", URL_SAFE_NO_PAD.encode(&session));
        let (one, two) = encoded.split_at(20);
        let percent: String = session.bytes().map(|b| format!("%{b:02X}")).collect();
        let older: String = "[\"a.b.c\",\"r\"]"
            .bytes()
            .map(|b| format!("%{b:02X}"))
            .collect();
        for cookies in [
            format!("x=1; sb-abc-auth-token={encoded}"),
            format!("sb-abc-auth-token.1={two}; sb-abc-auth-token.0={one}"),
            format!("sb-abc-auth-token={percent}"),
            format!("sb-abc-auth-token={older}"),
        ] {
            assert_eq!(
                supabase().token_in(&cookies).as_deref(),
                Some("a.b.c"),
                "{cookies}"
            );
        }
        for cookies in [
            "",
            "sb-other-auth-token=base64-e30",
            "sb-abc-auth-token=base64-!!",
            "sb-abc-auth-token.1=x",
        ] {
            assert_eq!(supabase().token_in(cookies), None, "{cookies}");
        }
    }

    #[test]
    fn firebase_expects_its_own_project_and_hides_an_unproven_address() {
        let firebase = verifier("firebase", json!({ "project": { "value": "shop-1" } }));
        assert_eq!(
            firebase.token_in("firebase-token=a.b.c").as_deref(),
            Some("a.b.c")
        );
        let signer = Signer::new();
        let keys = KeySet::parse(&signer.jwks("k1")).expect("keys");
        let mut claims = json!({
            "iss": "https://securetoken.google.com/shop-1", "aud": "shop-1", "sub": "uid",
            "exp": NOW + 10, "email": "ceo@corp.test", "email_verified": false,
        });
        let person = firebase
            .verify(&signer.sign(&es256(), &claims), &keys, NOW)
            .expect("verifies");
        assert_eq!(person.email, None);
        claims["aud"] = json!("another-project");
        assert_eq!(
            firebase.verify(&signer.sign(&es256(), &claims), &keys, NOW),
            Err(Rejection::WrongAudience)
        );
    }

    #[test]
    fn roles_come_only_from_a_claim_the_app_named() {
        let signer = Signer::new();
        let keys = KeySet::parse(&signer.jwks("k1")).expect("keys");
        let mut given = claims();
        given["roles"] = json!(["admin"]);
        given["https://app.test/roles"] = json!(["editor", "admin", "editor"]);
        let token = signer.sign(&es256(), &given);
        assert!(supabase()
            .verify(&token, &keys, NOW)
            .expect("verifies")
            .roles
            .is_empty());
        let mapped = verifier(
            "supabase",
            json!({
                "domain": { "value": "abc.supabase.co" },
                "claimMap": { "roles": "https://app.test/roles" },
            }),
        );
        assert_eq!(
            mapped.verify(&token, &keys, NOW).expect("verifies").roles,
            ["admin", "editor"]
        );
    }

    #[test]
    fn a_key_of_an_unknown_kind_is_skipped() {
        let keys = KeySet::parse(
            json!({ "keys": [
                { "kty": "OKP", "crv": "Ed25519", "kid": "e", "x": "AA" },
                { "kty": "RSA", "kid": "enc", "use": "enc", "n": "AQAB", "e": "AQAB" },
            ]})
            .to_string()
            .as_bytes(),
        )
        .expect("a key set");
        assert!(keys.is_empty());
        assert!(KeySet::parse(b"<html>").is_err());
    }
}
