//! The request half of [`dom_render_compiler::endpoints`]: which URL runs which
//! file, what the function is shown, and how its `Response` goes out.
//!
//! # A request from another site is nobody's
//!
//! An action carries a CSRF token; an endpoint is called by whoever knows its URL. A
//! browser attaches this site's cookies to some requests another site makes, so a
//! request that can change something and comes from elsewhere loses its cookies
//! before anyone is resolved ([`forget_cookies_from_elsewhere`]): it runs, as a
//! stranger's. A client that is not a browser proves itself with `Authorization`,
//! which no other site can send for a visitor, and is untouched.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::http::{
    header, request::Parts, HeaderMap, HeaderName, HeaderValue, Response, StatusCode,
};
use dom_render_compiler::endpoints::EndpointDecl;
use dom_render_compiler::manifest::schema::RouteAuth;
use dom_render_compiler::runtime::request_scope::RequestScope;
use dom_render_compiler::runtime::web_api::{from_base64, to_base64};
use dom_render_compiler::shutter::OperationClass;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::config::RouteSpec;
use crate::lifecycle::CookieJar;
use crate::request_code::{Outbound, RequestCode, RunError};
use crate::routing::HttpMethod;

/// The largest body an endpoint reads. A bigger file belongs in a service's own
/// upload, straight from the browser: the whole of this one is held in memory.
pub const MAX_BODY_BYTES: usize = 10 * 1024 * 1024;

const HANDLER_PREFIX: &str = "albedo:endpoint:";

/// Every endpoint the app declares, by the handler id its routes carry.
#[derive(Default)]
pub struct Endpoints {
    by_handler: HashMap<String, Arc<Endpoint>>,
}

pub(crate) struct Endpoint {
    pub(crate) auth: RouteAuth,
    /// The URL pattern, for messages.
    pub(crate) url_path: String,
    methods: Vec<&'static str>,
    code: RequestCode,
}

impl Endpoints {
    /// Add one endpoint, and the routes that reach it. `HEAD` is answered by `GET`
    /// unless the file exports its own.
    pub(crate) fn add(&mut self, decl: EndpointDecl, code: RequestCode) -> Vec<RouteSpec> {
        let handler = format!("{HANDLER_PREFIX}{}", decl.module);
        let mut answered: Vec<HttpMethod> =
            decl.methods.iter().copied().filter_map(method).collect();
        if answered.contains(&HttpMethod::Get) && !answered.contains(&HttpMethod::Head) {
            answered.push(HttpMethod::Head);
        }
        let routes = answered
            .into_iter()
            .map(|method| RouteSpec {
                name: format!("{} {}", method.as_str(), decl.url_path),
                method,
                path: decl.url_path.clone(),
                handler: handler.clone(),
                entry_module: None,
                props_loader: None,
                middleware: Vec::new(),
                auth: None,
            })
            .collect();
        self.by_handler.insert(
            handler,
            Arc::new(Endpoint {
                auth: decl.auth,
                url_path: decl.url_path,
                methods: decl.methods,
                code,
            }),
        );
        routes
    }

    pub(crate) fn get(&self, handler_id: &str) -> Option<&Arc<Endpoint>> {
        self.by_handler.get(handler_id)
    }

    /// The files, for what a static export must refuse.
    pub(crate) fn entries(&self) -> impl Iterator<Item = &str> {
        self.by_handler
            .values()
            .map(|endpoint| endpoint.code.entry())
    }
}

fn method(name: &str) -> Option<HttpMethod> {
    axum::http::Method::from_bytes(name.as_bytes())
        .ok()
        .and_then(|method| HttpMethod::try_from(&method).ok())
}

/// A method that by its own meaning changes nothing.
const fn is_safe(method: HttpMethod) -> bool {
    matches!(
        method,
        HttpMethod::Get | HttpMethod::Head | HttpMethod::Options
    )
}

/// What one call is charged as: the server cannot see what the function does.
pub(crate) const fn class(method: HttpMethod) -> OperationClass {
    if is_safe(method) {
        OperationClass::Read
    } else {
        OperationClass::Write
    }
}

/// Take the cookies off a request that can change something and that a page of
/// another site sent. `true` when it did. See the module docs.
pub(crate) fn forget_cookies_from_elsewhere(
    method: HttpMethod,
    headers: &mut HeaderMap,
    own_origin: &str,
) -> bool {
    if is_safe(method) || !headers.contains_key(header::COOKIE) {
        return false;
    }
    let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    // `Sec-Fetch-Site` is the browser's own word and no page can set it. `none` is a
    // person's own navigation. An older browser sends `Origin` alone.
    let elsewhere = match (text("sec-fetch-site"), text("origin")) {
        (Some(site), _) => !matches!(site, "same-origin" | "none"),
        (None, Some(origin)) => origin != own_origin,
        (None, None) => false,
    };
    if elsewhere {
        headers.remove(header::COOKIE);
    }
    elsewhere
}

/// Everything one call needs from the server around it.
pub(crate) struct Call<'a> {
    pub method: HttpMethod,
    pub origin: String,
    pub params: BTreeMap<String, String>,
    pub identity: &'a crate::auth::Identity,
    pub scope: RequestScope,
    pub jar: CookieJar,
    pub timeout: Duration,
    pub outbound: Outbound<'a>,
    /// Say in the answer why it failed: `albedo dev` only.
    pub explain: bool,
}

impl Endpoint {
    /// Run the function for one request.
    pub(crate) async fn answer(&self, parts: &Parts, body: Body, call: Call<'_>) -> Response<Body> {
        let Ok(body) = to_bytes(body, MAX_BODY_BYTES).await else {
            return plain(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "the body could not be read, or is over {} MiB",
                    MAX_BODY_BYTES >> 20
                ),
            );
        };
        let handler = match call.method {
            HttpMethod::Head if !self.methods.contains(&"HEAD") => "GET",
            method => method.as_str(),
        };
        let request = request_json(&call, handler, parts, &body);
        // `user` as every render sees it, so a function can hand it to a component.
        let user = call.identity.principal().map_or(
            Value::Null,
            dom_render_compiler::auth::Principal::user_value,
        );
        let context = json!({ "params": call.params, "user": user });

        let run = self.code.run(
            request.to_string(),
            context.to_string(),
            call.scope,
            call.timeout,
            call.outbound,
        );
        let (value, cookies) = match run.await {
            Ok(answered) => answered,
            Err(RunError::Refused(verdict)) => return crate::shutter::too_many_requests(&verdict),
            Err(RunError::Failed(message)) => {
                let status = StatusCode::INTERNAL_SERVER_ERROR;
                return failed(status, "endpoint failed", &message, call.explain);
            }
        };
        call.jar.put(cookies);
        match serde_json::from_value::<Answer>(value) {
            Ok(answer) => answer.into_response(&call.jar, call.method == HttpMethod::Head),
            Err(err) => failed(
                StatusCode::INTERNAL_SERVER_ERROR,
                "endpoint failed",
                &format!("endpoint {}: unreadable answer: {err}", self.code.entry()),
                call.explain,
            ),
        }
    }
}

/// The record `new Request` is made from. Its `cookie` header holds the app's own
/// cookies: the server's session is not the code's to read.
fn request_json(call: &Call<'_>, handler: &str, parts: &Parts, body: &[u8]) -> Value {
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in &parts.headers {
        let Ok(value) = value.to_str() else { continue };
        if name == header::COOKIE {
            continue;
        }
        headers
            .entry(name.as_str().to_string())
            .and_modify(|held| {
                held.push_str(", ");
                held.push_str(value);
            })
            .or_insert_with(|| value.to_string());
    }
    if !call.scope.cookies.is_empty() {
        let cookies: Vec<String> = call
            .scope
            .cookies
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        headers.insert("cookie".to_string(), cookies.join("; "));
    }
    let path = parts.uri.path_and_query().map_or("/", |path| path.as_str());
    let mut request = json!({
        "url": format!("{}{path}", call.origin),
        "method": call.method.as_str(),
        "handler": handler,
        "headers": headers,
        "body": Value::Null,
    });
    if !body.is_empty() && !matches!(call.method, HttpMethod::Get | HttpMethod::Head) {
        match std::str::from_utf8(body) {
            Ok(text) => request["body"] = Value::from(text),
            Err(_) => {
                request["body"] = Value::from(to_base64(body));
                request["b64"] = Value::Bool(true);
            }
        }
    }
    request
}

/// What the function returned, as the realm describes it.
#[derive(Deserialize)]
struct Answer {
    status: u16,
    headers: Vec<(String, String)>,
    body: Option<String>,
    #[serde(default)]
    b64: bool,
}

impl Answer {
    fn into_response(self, jar: &CookieJar, head: bool) -> Response<Body> {
        let bytes = match self.body {
            _ if head => Vec::new(),
            None => Vec::new(),
            Some(encoded) if self.b64 => from_base64(&encoded).unwrap_or_default(),
            Some(text) => text.into_bytes(),
        };
        let mut response = Response::new(Body::from(bytes));
        *response.status_mut() =
            StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let headers = response.headers_mut();
        let mut cookies = Vec::new();
        for (name, value) in self.headers {
            let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
                continue;
            };
            if name == header::SET_COOKIE {
                cookies.push(value);
            } else if !belongs_to_the_connection(&name) {
                if let Ok(value) = HeaderValue::from_str(&value) {
                    headers.append(name, value);
                }
            }
        }
        // Whatever it answered may be about this visitor, so nothing keeps it
        // unless the function says so.
        headers
            .entry(header::CACHE_CONTROL)
            .or_insert(HeaderValue::from_static("no-store"));
        jar.put(cookies);
        jar.stamp(headers);
        response
    }
}

/// Headers that describe one connection or one encoding of the body. A function that
/// returns an upstream's `Response` passes on what the upstream said, and these are
/// no longer true of it.
fn belongs_to_the_connection(name: &HeaderName) -> bool {
    [
        header::CONNECTION,
        header::CONTENT_LENGTH,
        header::TRANSFER_ENCODING,
        header::TE,
        header::TRAILER,
        header::UPGRADE,
    ]
    .contains(name)
        || name == "keep-alive"
}

fn plain(status: StatusCode, text: String) -> Response<Body> {
    let mut response = Response::new(Body::from(text));
    *response.status_mut() = status;
    let kind = HeaderValue::from_static("text/plain; charset=utf-8");
    response.headers_mut().insert(header::CONTENT_TYPE, kind);
    response
}

/// Loud on the terminal, and general on the wire unless this is `albedo dev`.
fn failed(status: StatusCode, public: &str, message: &str, explain: bool) -> Response<Body> {
    eprintln!("albedo: {message}");
    tracing::error!(target: "albedo.endpoint", error = %message, "endpoint failed");
    plain(status, if explain { message } else { public }.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        map.insert("cookie", HeaderValue::from_static("a=1"));
        for (name, value) in pairs {
            map.insert(*name, HeaderValue::from_static(value));
        }
        map
    }

    #[test]
    fn a_change_asked_for_by_another_site_loses_its_cookies() {
        let own = "https://app.test";
        for (method, sent, forgotten) in [
            (
                HttpMethod::Post,
                vec![("sec-fetch-site", "cross-site")],
                true,
            ),
            (
                HttpMethod::Post,
                vec![("sec-fetch-site", "same-site")],
                true,
            ),
            (
                HttpMethod::Post,
                vec![("sec-fetch-site", "same-origin")],
                false,
            ),
            (
                HttpMethod::Delete,
                vec![("origin", "https://evil.test")],
                true,
            ),
            (HttpMethod::Post, vec![("origin", "null")], true),
            (HttpMethod::Post, vec![("origin", own)], false),
            (HttpMethod::Post, vec![], false),
            (
                HttpMethod::Get,
                vec![("sec-fetch-site", "cross-site")],
                false,
            ),
        ] {
            let mut map = headers(&sent);
            assert_eq!(
                forget_cookies_from_elsewhere(method, &mut map, own),
                forgotten,
                "{sent:?}"
            );
            assert_eq!(map.contains_key("cookie"), !forgotten, "{sent:?}");
        }
    }

    #[test]
    fn an_upstreams_answer_is_passed_on_without_its_framing() {
        let answer: Answer = serde_json::from_value(json!({
            "status": 201, "b64": true, "body": "/wA=",
            "headers": [["content-length", "99"], ["Transfer-Encoding", "chunked"], ["x-a", "1"],
                        ["set-cookie", "seen=1"], ["set-cookie", "__Host-albedo-session=x"]],
        }))
        .unwrap();
        let response = answer.into_response(&CookieJar::default(), false);
        assert_eq!(response.status(), 201);
        assert_eq!(response.headers()["x-a"], "1");
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert!(!response.headers().contains_key("content-length"));
        assert!(!response.headers().contains_key("transfer-encoding"));
        let cookies: Vec<_> = response.headers().get_all("set-cookie").iter().collect();
        assert_eq!(cookies, ["seen=1"]);
    }
}
