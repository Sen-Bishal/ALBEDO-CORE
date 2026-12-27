//! The request half of `dom_render_compiler::auth::outside`: keeping each
//! provider's published keys, and answering who a request's token belongs to.
//!
//! Keys are fetched through the server's one outbound client and kept for
//! [`KEYS_LAST`]. A token signed by a key we do not hold makes us look again, at
//! most once per [`LOOK_AGAIN`], so a stranger inventing key ids cannot turn us
//! into a source of traffic against the provider. When the provider cannot be
//! reached the keys we have stay in use, and with none everyone is a stranger.

use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use axum::http::{header, HeaderMap};
use dom_render_compiler::aperture::{ApertureClient, ApertureRequest};
use dom_render_compiler::auth::outside::{KeySet, Rejection, Verifier};
use dom_render_compiler::auth::{AuthRegistry, Principal};

const KEYS_LAST: Duration = Duration::from_secs(60 * 60);
const LOOK_AGAIN: Duration = Duration::from_secs(60);
/// The same, while we hold no keys at all and nobody can be recognised.
const LOOK_AGAIN_WITH_NONE: Duration = Duration::from_secs(5);
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

type Client = Arc<OnceLock<Arc<ApertureClient>>>;

/// Every outside provider an app declared.
#[derive(Default)]
pub struct OutsideLogin {
    providers: Vec<Provider>,
}

struct Provider {
    verifier: Verifier,
    keys_url: String,
    client: Client,
    held: RwLock<Held>,
    /// One fetch at a time; everyone else waits for its answer.
    fetching: tokio::sync::Mutex<()>,
}

#[derive(Clone, Default)]
struct Held {
    keys: Arc<KeySet>,
    /// When the keys were last read, and when they were last asked for.
    read: Option<Instant>,
    asked: Option<Instant>,
}

impl OutsideLogin {
    /// # Errors
    /// When a declared secret names a variable that is not set.
    pub fn new(registry: &AuthRegistry, client: &Client) -> Result<Self, String> {
        let mut providers = Vec::new();
        for declared in &registry.providers {
            providers.push(Provider {
                verifier: Verifier::of(declared).map_err(|err| err.to_string())?,
                keys_url: declared.jwks.to_string(),
                client: Arc::clone(client),
                held: RwLock::default(),
                fetching: tokio::sync::Mutex::default(),
            });
        }
        Ok(Self { providers })
    }

    /// Whose token the request carries, if it is genuine.
    pub async fn resolve(&self, headers: &HeaderMap) -> Option<(Principal, String)> {
        for (provider, token) in self.candidates(headers) {
            match provider.judge(&token).await {
                Ok(principal) => return Some((principal, token)),
                Err(reason) => tracing::debug!(
                    target: "albedo.auth",
                    provider = provider.verifier.provider(),
                    %reason,
                    "a presented token was not accepted"
                ),
            }
        }
        None
    }

    /// `Authorization: Bearer`, which an app without a browser sends, then each
    /// provider's cookie. A header is not a way round `SameSite`: another site
    /// cannot attach one without this server agreeing to it first.
    fn candidates<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> impl Iterator<Item = (&'a Provider, String)> + 'a {
        let text = |name: header::HeaderName| headers.get(name).and_then(|v| v.to_str().ok());
        let bearer = text(header::AUTHORIZATION)
            .and_then(|value| value.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, token)| token.trim())
            // Three parts: an app's own API key in this header is not for us.
            .filter(|token| token.split('.').count() == 3);
        let cookies = text(header::COOKIE);
        let by_header = self
            .providers
            .iter()
            .filter_map(move |provider| Some((provider, bearer?.to_string())));
        let by_cookie = self
            .providers
            .iter()
            .filter_map(move |provider| Some((provider, provider.verifier.token_in(cookies?)?)));
        by_header.chain(by_cookie)
    }
}

impl Provider {
    async fn judge(&self, token: &str) -> Result<Principal, Rejection> {
        let now = crate::auth::now_ms() / 1000;
        let held = self.held();
        let verdict = self.verifier.verify(token, &held.keys, now);
        let stale = held.read.is_none_or(|read| read.elapsed() > KEYS_LAST);
        let worth_asking = match &verdict {
            Err(Rejection::UnknownKey) => true,
            // Only a published key goes stale; a shared secret does not.
            Ok(_) => stale && !self.verifier.uses_secret(),
            Err(_) => false,
        };
        if !worth_asking || !self.ask_again(held.asked).await {
            return verdict;
        }
        self.verifier.verify(token, &self.held().keys, now)
    }

    fn held(&self) -> Held {
        self.held
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Fetch the keys, unless they were just asked for. Whether what we hold may
    /// have changed since the caller read it.
    async fn ask_again(&self, seen: Option<Instant>) -> bool {
        let _one = self.fetching.lock().await;
        let held = self.held();
        if held.asked != seen {
            // Somebody else asked while we waited.
            return true;
        }
        let wait = if held.keys.is_empty() {
            LOOK_AGAIN_WITH_NONE
        } else {
            LOOK_AGAIN
        };
        if held.asked.is_some_and(|asked| asked.elapsed() < wait) {
            return false;
        }
        let fetched = self.fetch().await;
        let now = Instant::now();
        let mut slot = self
            .held
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.asked = Some(now);
        match fetched {
            Ok(keys) => {
                slot.keys = Arc::new(keys);
                slot.read = Some(now);
                true
            }
            Err(reason) => {
                tracing::warn!(
                    target: "albedo.auth",
                    provider = self.verifier.provider(),
                    url = %self.keys_url,
                    %reason,
                    "the provider's keys could not be read"
                );
                false
            }
        }
    }

    async fn fetch(&self) -> Result<KeySet, String> {
        let client = self.client.get().ok_or("no outbound client")?;
        let request = ApertureRequest::get(self.keys_url.as_str(), Duration::ZERO);
        let response = tokio::time::timeout(FETCH_TIMEOUT, client.send_effect(&request))
            .await
            .map_err(|_| "it did not answer in time".to_string())?
            .map_err(|err| err.to_string())?;
        if response.status != 200 {
            return Err(format!("it answered {}", response.status));
        }
        let keys = KeySet::parse(&response.body)?;
        if keys.is_empty() {
            return Err("it publishes no key this server can use (RS256 or ES256)".to_string());
        }
        Ok(keys)
    }
}
