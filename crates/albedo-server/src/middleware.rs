//! MIDDLEWARE · 15.6 — the request half of `dom_render_compiler::middleware`.
//!
//! The compiler crate finds the file, compiles the matcher and validates what
//! the body returns. This module owns the parts that need a request: which
//! requests are in scope, what the body is shown, running it on the render
//! pool, and turning its decision into a response.
//!
//! ## Which requests
//!
//! **Everything an app serves** — pages, `public/` files, actions and form
//! actions — and **nothing the framework serves to itself**: the live
//! lanes, the dev and inspector endpoints, the client runtime scripts, the npm
//! chunks and the sign-in endpoints. Those are either long-lived streams (where a
//! header or a refusal means something different from on a page), or the
//! machinery a page needs in order to work at all, or a credential surface whose
//! rate limiting is ordered around being reached directly.
//!
//! A live lane is not run through it as a request of its own, but it is judged
//! by it: before a lane is granted a page's topics, the middleware decides a
//! `GET` of that page (`server::lane_page_after_middleware`). Without that, a
//! role check here refused the page and streamed its rows anyway.
//!
//! ## What the body is shown
//!
//! Method, path, query, headers and cookies — **minus the framework's own
//! session cookies**, and with no raw `cookie` header. A session token belongs to
//! Rust: packages load into the same realm the middleware runs in, and the
//! identity the token proves is handed over already resolved, as `user`.

use std::time::Duration;

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Response, StatusCode};
use dom_render_compiler::middleware::outcome::Headers;
use dom_render_compiler::middleware::{Matcher, Outcome};
use serde_json::{Map, Value};

use dom_render_compiler::middleware::outcome::FRAMEWORK_COOKIE_PREFIX;

use crate::request_code::RequestCode;
pub use crate::request_code::{Outbound, RunError};

/// A project's middleware, ready to run.
pub struct MiddlewarePlan {
    matcher: Matcher,
    code: RequestCode,
}

impl MiddlewarePlan {
    pub(crate) const fn new(matcher: Matcher, code: RequestCode) -> Self {
        Self { matcher, code }
    }

    /// The file this plan runs, as the build named it.
    pub(crate) fn entry(&self) -> &str {
        self.code.entry()
    }

    /// Whether this request enters the middleware: in scope, and matched.
    pub(crate) fn applies_to(&self, path: &str) -> bool {
        in_scope(path) && self.matcher.matches(path)
    }

    /// Run the body to a decision and validate it.
    ///
    /// # Errors
    /// As [`RequestCode::run`], and when the body decided something no response
    /// can say.
    pub(crate) async fn run(
        &self,
        request_json: String,
        user_json: String,
        scope: dom_render_compiler::runtime::request_scope::RequestScope,
        timeout: Duration,
        outbound: Outbound<'_>,
    ) -> Result<Outcome, RunError> {
        let entry = self.entry();
        let (value, cookies) = self
            .code
            .run(request_json, user_json, scope, timeout, outbound)
            .await?;

        // The two ways to set a cookie end in one list, checked by one rule.
        dom_render_compiler::middleware::outcome::decode(&value)
            .and_then(|outcome| outcome.with_cookies(cookies))
            .map_err(|message| RunError::Failed(format!("middleware {entry}: {message}")))
    }
}

pub(crate) fn cookie_name(set_cookie: &str) -> &str {
    set_cookie
        .split(';')
        .next()
        .and_then(|pair| pair.split_once('='))
        .map_or("", |(name, _)| name.trim())
}

/// App-served paths, plus the two framework routes an app's requests arrive
/// on. See the module docs for why the rest of `/_albedo/` is excluded.
fn in_scope(path: &str) -> bool {
    let decoded = dom_render_compiler::middleware::matcher::percent_decode_path(path);
    if decoded != "/_albedo" && !decoded.starts_with("/_albedo/") {
        return true;
    }
    decoded == "/_albedo/action" || decoded.starts_with("/_albedo/action/")
}

/// Whether a request path is a framework lane — the lanes a rewrite may not
/// start from, because their branch has already been chosen by the request line.
pub fn is_framework_path(path: &str) -> bool {
    let decoded = dom_render_compiler::middleware::matcher::percent_decode_path(path);
    decoded == "/_albedo" || decoded.starts_with("/_albedo/")
}

/// The request's cookies, minus the server's own. The first of a repeated name wins, as every other
/// cookie reader here has it.
pub fn app_cookies(headers: &HeaderMap) -> std::collections::BTreeMap<String, String> {
    let mut cookies = std::collections::BTreeMap::new();
    for value in headers.get_all(header::COOKIE) {
        let Ok(value) = value.to_str() else { continue };
        for pair in value.split(';') {
            let Some((name, value)) = pair.trim().split_once('=') else {
                continue;
            };
            if name.is_empty() || name.starts_with(FRAMEWORK_COOKIE_PREFIX) {
                continue;
            }
            cookies
                .entry(name.to_string())
                .or_insert_with(|| value.to_string());
        }
    }
    cookies
}

/// The object `middleware(request, …)` receives.
pub fn request_json(method: &str, path: &str, query: Option<&str>, headers: &HeaderMap) -> String {
    // Built straight into the JSON value the engine parses — no intermediate
    // map to copy from. Repeated headers are joined the way HTTP folds them.
    let mut header_map = Map::new();
    for (name, value) in headers {
        if name == header::COOKIE {
            continue;
        }
        let Ok(value) = value.to_str() else { continue };
        match header_map.get_mut(name.as_str()) {
            Some(Value::String(existing)) => {
                existing.push_str(", ");
                existing.push_str(value);
            }
            _ => {
                header_map.insert(name.as_str().to_string(), Value::String(value.to_string()));
            }
        }
    }

    let cookies: Map<String, Value> = app_cookies(headers)
        .into_iter()
        .map(|(name, value)| (name, Value::String(value)))
        .collect();

    let mut request = Map::with_capacity(5);
    request.insert("method".to_string(), Value::String(method.to_string()));
    request.insert("path".to_string(), Value::String(path.to_string()));
    request.insert(
        "query".to_string(),
        query.map_or(Value::Null, |q| Value::String(q.to_string())),
    );
    request.insert("headers".to_string(), Value::Object(header_map));
    request.insert("cookies".to_string(), Value::Object(cookies));
    Value::Object(request).to_string()
}

/// `user` as every render sees it — `Principal::user_value`, or `null`.
pub fn user_json(identity: &crate::auth::Identity) -> String {
    match identity.principal() {
        Some(principal) => principal.user_value().to_string(),
        None => "null".to_string(),
    }
}

/// A decision that ends the request, as a response.
pub fn terminal_response(outcome: &Outcome) -> Option<Response<Body>> {
    let mut response = match outcome {
        Outcome::Redirect {
            location, status, ..
        } => {
            let mut response = Response::new(Body::empty());
            *response.status_mut() =
                StatusCode::from_u16(*status).unwrap_or(StatusCode::TEMPORARY_REDIRECT);
            // Validated as CR/LF-free by `outcome::decode`; a value the header
            // type still rejects is a server error, not a silently dropped
            // redirect.
            match HeaderValue::from_str(location) {
                Ok(value) => {
                    response.headers_mut().insert(header::LOCATION, value);
                }
                Err(_) => {
                    return Some(failure_response(
                        "middleware redirect location is not a valid header value",
                    ))
                }
            }
            response
        }
        Outcome::Respond { status, body, .. } => {
            let mut response = Response::new(Body::from(body.clone()));
            *response.status_mut() =
                StatusCode::from_u16(*status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            response
        }
        Outcome::Next { .. } | Outcome::Rewrite { .. } => return None,
    };
    stamp(response.headers_mut(), outcome.headers());
    Some(response)
}

/// Apply a middleware's headers to a response the route produced.
///
/// **The middleware wins** over a header the route set, except `set-cookie`,
/// which is appended: a middleware that sets `cache-control` means it, and a
/// cookie set by a route must not be erased by an unrelated one.
pub fn stamp(target: &mut HeaderMap, headers: &Headers) {
    for (name, values) in headers {
        let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        let values: Vec<HeaderValue> = values
            .iter()
            .filter_map(|value| HeaderValue::from_str(value).ok())
            .collect();
        if name == header::SET_COOKIE {
            for value in values {
                target.append(name.clone(), value);
            }
        } else {
            target.remove(&name);
            for value in values {
                target.append(name.clone(), value);
            }
        }
    }
}

/// The response for a middleware that failed. Loud on the terminal — `tracing`
/// reaches nobody without `RUST_LOG`, which is how island SSR failed silently
/// three times — and generic on the wire.
pub fn failure_response(message: &str) -> Response<Body> {
    eprintln!("albedo: {message}");
    tracing::error!(target: "albedo.middleware", error = %message, "middleware failed");
    let mut response = Response::new(Body::from("middleware failed"));
    *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn framework_lanes_are_out_of_scope_and_app_requests_are_in() {
        for path in [
            "/",
            "/logo.png",
            "/admin/x",
            "/_albedo/action",
            "/_albedo/action/sign",
        ] {
            assert!(in_scope(path), "{path}");
        }
        for path in [
            "/_albedo/phosphor",
            "/_albedo/patches",
            "/_albedo/runtime.js",
            "/_albedo/auth/password/login",
            "/_albedo/dev/events",
            "/%5Falbedo/phosphor",
        ] {
            assert!(!in_scope(path), "{path}");
        }
    }

    #[test]
    fn the_framework_session_cookies_never_reach_the_body() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_static(
                "theme=dark; __Host-albedo_session=secret; __Host-albedo-session=tab",
            ),
        );
        headers.insert("x-forwarded-for", HeaderValue::from_static("1.2.3.4"));
        let json: Value =
            serde_json::from_str(&request_json("GET", "/a", Some("q=1"), &headers)).unwrap();
        assert_eq!(json["cookies"], json!({ "theme": "dark" }));
        assert!(json["headers"].get("cookie").is_none(), "{json}");
        assert_eq!(json["headers"]["x-forwarded-for"], "1.2.3.4");
        assert_eq!(json["query"], "q=1");
        assert!(!json.to_string().contains("secret"), "{json}");
    }

    #[test]
    fn stamped_headers_replace_the_routes_but_cookies_accumulate() {
        let mut target = HeaderMap::new();
        target.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        target.insert(header::SET_COOKIE, HeaderValue::from_static("route=1"));
        let mut headers = Headers::new();
        headers.insert("cache-control".into(), vec!["public, max-age=60".into()]);
        headers.insert("set-cookie".into(), vec!["mw=1".into()]);
        stamp(&mut target, &headers);
        assert_eq!(target[header::CACHE_CONTROL], "public, max-age=60");
        assert_eq!(target.get_all(header::SET_COOKIE).iter().count(), 2);
    }
}
