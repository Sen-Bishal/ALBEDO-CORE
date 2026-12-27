//! The web platform's globals, for server code: `URL`, `Headers`, `Response`,
//! `AbortController`, `crypto`, timers and the rest of what a service's SDK
//! reaches for. Those are in `web_api.js` and `web_classes.js`; what must be exact or fast —
//! URL parsing, hashing, signatures, randomness — is here, handed to the realm
//! as one object the script takes and deletes.
//!
//! # A run is replayed, so its clock and its randomness are fixed
//!
//! A body that calls out runs again from the top for each answer it waits on
//! ([`crate::aperture::journal`]), and every request it makes must be the same
//! one it made before. `insert({ id: crypto.randomUUID(), at: new Date() })` asks
//! for something new each time, so every such body failed on its second pass. A
//! [`ReplayOrigin`] is chosen once per run: the clock stands at its instant, and
//! random values come from a ChaCha stream its 256-bit seed starts.
//!
//! The seed lives in memory with the run. A run resumed from disk after a crash
//! starts a new one, and a body whose requests depend on it is then refused as
//! divergent, as it always was.
//!
//! # A timer is a journal step
//!
//! Nothing can sleep in the realm: it would hold the engine. A timer fires once
//! the body can go no further without it, and a real wait is staged like a call,
//! slept through by the host with the engine released, and replayed.

use crate::runtime::confinement::{eval_prelude_fragment, BytecodeCache, PreludeFragment};
use hmac::{Hmac, Mac};
use rand::rngs::StdRng;
use rand::{Rng, RngCore, SeedableRng};
use rquickjs::{promise::MaybePromise, Ctx, FromJs, Function, IntoJs, Object, TypedArray};
use sha2::{Digest, Sha256, Sha384, Sha512};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::OnceLock;
use url::{form_urlencoded, quirks, Url};

/// The prelude half: the pass, the clock and the timers. Needs [`install_host`]
/// first.
pub const WEB_API: &str = include_str!("web_api.js");

/// The classes, which the realm loads when something first touches one.
fn classes() -> &'static PreludeFragment {
    static CLASSES: OnceLock<PreludeFragment> = OnceLock::new();
    CLASSES.get_or_init(|| {
        PreludeFragment::new(
            "the web classes",
            include_str!("web_classes.js").to_string(),
        )
    })
}

/// What every pass of one run shares. See the module docs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ReplayOrigin {
    seed: [u8; 32],
    now_ms: i64,
}

impl ReplayOrigin {
    /// A run starting now.
    #[must_use]
    pub fn now() -> Self {
        let mut seed = [0; 32];
        rand::thread_rng().fill_bytes(&mut seed);
        Self {
            seed,
            now_ms: crate::aperture::workflow::now_ms(),
        }
    }

    /// The instant the run's clock stands at, in epoch milliseconds.
    #[must_use]
    pub const fn now_ms(&self) -> i64 {
        self.now_ms
    }

    pub(crate) fn stream(&self) -> StdRng {
        StdRng::from_seed(self.seed)
    }
}

/// Without the seed: it predicts every token the run mints.
impl std::fmt::Debug for ReplayOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplayOrigin")
            .field("now_ms", &self.now_ms)
            .finish_non_exhaustive()
    }
}

/// The open pass's random stream; `None` between passes.
pub type RandomStream = Rc<RefCell<Option<StdRng>>>;

type Bytes<'js> = TypedArray<'js, u8>;

/// Copy a typed array's bytes out of the realm, one element at a time: the
/// binding's slice is `unsafe`, because it aliases memory JS can write or detach.
fn copied(bytes: &Bytes<'_>) -> rquickjs::Result<Vec<u8>> {
    let length = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    (0..length).map(|at| bytes.as_object().get(at)).collect()
}

/// Copy a whole body out: its words, then the bytes left over. The script splits
/// it, so a large file costs a quarter of the element reads [`copied`] would.
fn copied_whole(words: &TypedArray<'_, u32>, rest: &Bytes<'_>) -> rquickjs::Result<Vec<u8>> {
    let length = u32::try_from(words.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(words.len() * 4 + rest.len());
    for at in 0..length {
        let word: u32 = words.as_object().get(at)?;
        out.extend_from_slice(&word.to_ne_bytes());
    }
    out.extend(copied(rest)?);
    Ok(out)
}

/// The fields of a URL in the order `web_api.js` indexes them.
fn url_parts(url: &Url) -> Vec<String> {
    vec![
        quirks::href(url).to_string(),
        quirks::origin(url),
        quirks::protocol(url).to_string(),
        quirks::username(url).to_string(),
        quirks::password(url).to_string(),
        quirks::host(url).to_string(),
        quirks::hostname(url).to_string(),
        quirks::port(url).to_string(),
        quirks::pathname(url).to_string(),
        quirks::search(url).to_string(),
        quirks::hash(url).to_string(),
    ]
}

fn url_parse(input: &str, base: Option<&str>) -> Option<Vec<String>> {
    let base = base.map(Url::parse).transpose().ok()?;
    let url = Url::options().base_url(base.as_ref()).parse(input).ok()?;
    Some(url_parts(&url))
}

/// Set one field. A value the field cannot take leaves the URL as it was, which
/// is the platform's rule for all of them but `href`.
fn url_set(href: &str, field: &str, value: &str) -> Option<Vec<String>> {
    let mut url = Url::parse(href).ok()?;
    match field {
        "href" => quirks::set_href(&mut url, value).ok()?,
        "protocol" => quirks::set_protocol(&mut url, value).ok()?,
        "username" => quirks::set_username(&mut url, value).ok()?,
        "password" => quirks::set_password(&mut url, value).ok()?,
        "host" => quirks::set_host(&mut url, value).ok()?,
        "hostname" => quirks::set_hostname(&mut url, value).ok()?,
        "port" => quirks::set_port(&mut url, value).ok()?,
        "pathname" => quirks::set_pathname(&mut url, value),
        "search" => quirks::set_search(&mut url, value),
        "hash" => quirks::set_hash(&mut url, value),
        _ => return None,
    }
    Some(url_parts(&url))
}

fn hash(algorithm: &str, data: &[u8]) -> Vec<u8> {
    match algorithm {
        "SHA-384" => Sha384::digest(data).to_vec(),
        "SHA-512" => Sha512::digest(data).to_vec(),
        _ => Sha256::digest(data).to_vec(),
    }
}

/// `Some(tag)` signs; with `expected`, checks it in constant time instead.
fn hmac(algorithm: &str, key: &[u8], data: &[u8], expected: Option<&[u8]>) -> Option<Vec<u8>> {
    macro_rules! with {
        ($hash:ty) => {{
            let mut mac = <Hmac<$hash> as Mac>::new_from_slice(key).ok()?;
            mac.update(data);
            match expected {
                Some(tag) => mac.verify_slice(tag).ok().map(|()| Vec::new()),
                None => Some(mac.finalize().into_bytes().to_vec()),
            }
        }};
    }
    match algorithm {
        "SHA-384" => with!(Sha384),
        "SHA-512" => with!(Sha512),
        _ => with!(Sha256),
    }
}

/// Check a public-key signature. `first`/`second` are an RSA key's modulus and
/// exponent, or a P-256 key's two coordinates.
fn signature_holds(kind: &str, first: &[u8], second: &[u8], tag: &[u8], message: &[u8]) -> bool {
    use ring::signature::{
        RsaPublicKeyComponents, UnparsedPublicKey, ECDSA_P256_SHA256_FIXED,
        RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_2048_8192_SHA384, RSA_PKCS1_2048_8192_SHA512,
    };
    let rsa = match kind {
        "RSA SHA-256" => &RSA_PKCS1_2048_8192_SHA256,
        "RSA SHA-384" => &RSA_PKCS1_2048_8192_SHA384,
        "RSA SHA-512" => &RSA_PKCS1_2048_8192_SHA512,
        "ECDSA SHA-256" => {
            if first.len() != 32 || second.len() != 32 {
                return false;
            }
            let point = [&[4_u8][..], first, second].concat();
            return UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, point)
                .verify(message, tag)
                .is_ok();
        }
        _ => return false,
    };
    RsaPublicKeyComponents {
        n: first,
        e: second,
    }
    .verify(rsa, message, tag)
    .is_ok()
}

/// Ties a closure's result to the realm it is called in, which inference alone
/// does not.
const fn returns_bytes<F>(draw: F) -> F
where
    F: for<'js> Fn(Ctx<'js>, u32, bool) -> rquickjs::Result<Bytes<'js>>,
{
    draw
}

/// As [`returns_bytes`].
const fn returns_object<F>(load: F) -> F
where
    F: for<'js> Fn(Ctx<'js>) -> rquickjs::Result<Object<'js>>,
{
    load
}

/// Give a realm the host half, for [`WEB_API`] to take.
///
/// # Errors
/// When the realm cannot hold it.
pub(crate) fn install_host(
    ctx: &Ctx<'_>,
    stream: &RandomStream,
    bytecode: &BytecodeCache,
) -> rquickjs::Result<()> {
    let host = Object::new(ctx.clone())?;

    let drawn = Rc::clone(stream);
    host.set(
        "random",
        Function::new(ctx.clone(), move || -> f64 {
            match drawn.borrow_mut().as_mut() {
                Some(stream) => stream.gen(),
                None => rand::thread_rng().gen(),
            }
        })?,
    )?;
    let drawn = Rc::clone(stream);
    let bytes = returns_bytes(move |ctx, length, replayed| {
        // The script's own quota, held here too.
        let mut out = vec![0; length.min(65_536) as usize];
        match drawn.borrow_mut().as_mut().filter(|_| replayed) {
            Some(stream) => stream.fill_bytes(&mut out),
            None => rand::thread_rng().fill_bytes(&mut out),
        }
        Bytes::new(ctx, out)
    });
    host.set("bytes", Function::new(ctx.clone(), bytes)?)?;
    let bytecode = bytecode.clone();
    let load = returns_object(move |ctx| {
        eval_prelude_fragment(&ctx, classes(), &mut bytecode.clone())?;
        class_host(&ctx)
    });
    host.set("classes", Function::new(ctx.clone(), load)?)?;
    ctx.globals().set("__albedo_web_host", host)
}

/// What the classes are built on.
fn class_host<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<Object<'js>> {
    let host = Object::new(ctx.clone())?;
    host.set(
        "url_parse",
        Function::new(ctx.clone(), |input: String, base: String, based: bool| {
            url_parse(&input, based.then_some(base.as_str()))
        })?,
    )?;
    host.set(
        "url_set",
        Function::new(ctx.clone(), |href: String, field: String, value: String| {
            url_set(&href, &field, &value)
        })?,
    )?;
    host.set(
        "form_parse",
        Function::new(ctx.clone(), |query: String| -> Vec<String> {
            form_urlencoded::parse(query.as_bytes())
                .flat_map(|(name, value)| [name.into_owned(), value.into_owned()])
                .collect()
        })?,
    )?;
    host.set(
        "form_serialize",
        Function::new(ctx.clone(), |flat: Vec<String>| -> String {
            let mut out = form_urlencoded::Serializer::new(String::new());
            for pair in flat.chunks_exact(2) {
                out.append_pair(&pair[0], &pair[1]);
            }
            out.finish()
        })?,
    )?;

    install_bodies(ctx, &host)?;
    install_crypto(ctx, &host)?;
    Ok(host)
}

/// Bytes in and out of a body. A body that is UTF-8 travels as its text, so only
/// what has to be encoded is.
fn install_bodies<'js>(ctx: &Ctx<'js>, host: &Object<'js>) -> rquickjs::Result<()> {
    fn encode<'js>(ctx: Ctx<'js>, text: String) -> rquickjs::Result<Bytes<'js>> {
        Bytes::new(ctx, text.into_bytes())
    }
    fn unbase64<'js>(ctx: Ctx<'js>, text: String) -> rquickjs::Result<Bytes<'js>> {
        Bytes::new(ctx, from_base64(&text).unwrap_or_default())
    }
    fn multipart<'js>(
        ctx: Ctx<'js>,
        words: TypedArray<'js, u32>,
        rest: Bytes<'js>,
        content_type: String,
    ) -> rquickjs::Result<rquickjs::Value<'js>> {
        let parts = match multipart_parts(copied_whole(&words, &rest)?, &content_type) {
            Ok(parts) => parts,
            Err(why) => return why.into_js(&ctx),
        };
        let out = rquickjs::Array::new(ctx.clone())?;
        for (at, part) in parts.into_iter().enumerate() {
            let entry = rquickjs::Array::new(ctx.clone())?;
            entry.set(0, part.name)?;
            // `null`, which the script tests for, and not `undefined`.
            match part.file_name {
                Some(name) => entry.set(1, name)?,
                None => entry.set(1, rquickjs::Null)?,
            }
            entry.set(2, part.content_type)?;
            entry.set(3, Bytes::new(ctx.clone(), part.bytes)?)?;
            out.set(at, entry)?;
        }
        out.into_js(&ctx)
    }
    host.set("encode", Function::new(ctx.clone(), encode)?)?;
    host.set("unbase64", Function::new(ctx.clone(), unbase64)?)?;
    host.set("multipart", Function::new(ctx.clone(), multipart)?)?;
    host.set(
        "decode",
        Function::new(
            ctx.clone(),
            |words: TypedArray<'_, u32>, rest: Bytes<'_>| -> rquickjs::Result<String> {
                let bytes = copied_whole(&words, &rest)?;
                let text = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
                Ok(String::from_utf8_lossy(text).into_owned())
            },
        )?,
    )?;
    // `[text, ""]`, or `[base64, hash]` when the bytes are not text.
    host.set(
        "wire",
        Function::new(
            ctx.clone(),
            |words: TypedArray<'_, u32>, rest: Bytes<'_>| -> rquickjs::Result<Vec<String>> {
                Ok(match String::from_utf8(copied_whole(&words, &rest)?) {
                    Ok(text) => vec![text, String::new()],
                    Err(binary) => {
                        let bytes = binary.as_bytes();
                        vec![to_base64(bytes), format!("{:x}", Sha256::digest(bytes))]
                    }
                })
            },
        )?,
    )
}

/// How a body that is not text crosses JSON: between the realm and the host, and
/// in the journal.
#[must_use]
pub fn to_base64(bytes: &[u8]) -> String {
    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
}

/// The bytes [`to_base64`] wrote. `None` when `text` is not base64.
#[must_use]
pub fn from_base64(text: &str) -> Option<Vec<u8>> {
    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, text).ok()
}

struct FormPart {
    name: String,
    file_name: Option<String>,
    content_type: String,
    bytes: Vec<u8>,
}

/// Read a `multipart/form-data` body that is already whole. Its parser is the one
/// uploads are read with; every byte is in hand, so it never waits.
fn multipart_parts(body: Vec<u8>, content_type: &str) -> Result<Vec<FormPart>, String> {
    use futures_util::{stream, FutureExt};
    let boundary = multer::parse_boundary(content_type)
        .map_err(|_| "the body is not a form (its content-type is neither multipart/form-data nor application/x-www-form-urlencoded)".to_string())?;
    let whole =
        stream::once(async move { Ok::<_, std::convert::Infallible>(bytes::Bytes::from(body)) });
    async move {
        let mut parts = Vec::new();
        let mut form = multer::Multipart::new(whole, boundary);
        while let Some(field) = form.next_field().await.map_err(|err| err.to_string())? {
            let Some(name) = field.name().map(str::to_string) else {
                continue;
            };
            let file_name = field.file_name().map(str::to_string);
            let content_type = field
                .content_type()
                .map(ToString::to_string)
                .unwrap_or_default();
            let bytes = field.bytes().await.map_err(|err| err.to_string())?.to_vec();
            parts.push(FormPart {
                name,
                file_name,
                content_type,
                bytes,
            });
        }
        Ok(parts)
    }
    .now_or_never()
    .unwrap_or_else(|| Err("the body ended before the form did".to_string()))
}

fn install_crypto<'js>(ctx: &Ctx<'js>, host: &Object<'js>) -> rquickjs::Result<()> {
    fn digest<'js>(
        ctx: Ctx<'js>,
        words: TypedArray<'js, u32>,
        rest: Bytes<'js>,
        algorithm: String,
    ) -> rquickjs::Result<Bytes<'js>> {
        Bytes::new(ctx, hash(&algorithm, &copied_whole(&words, &rest)?))
    }
    fn sign<'js>(
        ctx: Ctx<'js>,
        algorithm: String,
        key: Bytes<'js>,
        data: Bytes<'js>,
    ) -> rquickjs::Result<Bytes<'js>> {
        let tag = hmac(&algorithm, &copied(&key)?, &copied(&data)?, None);
        Bytes::new(ctx, tag.unwrap_or_default())
    }
    host.set("digest", Function::new(ctx.clone(), digest)?)?;
    host.set("hmac", Function::new(ctx.clone(), sign)?)?;
    host.set(
        "hmac_verify",
        Function::new(
            ctx.clone(),
            |algorithm: String,
             key: Bytes<'_>,
             tag: Bytes<'_>,
             data: Bytes<'_>|
             -> rquickjs::Result<bool> {
                let tag = copied(&tag)?;
                Ok(hmac(&algorithm, &copied(&key)?, &copied(&data)?, Some(&tag)).is_some())
            },
        )?,
    )?;
    host.set(
        "verify",
        Function::new(
            ctx.clone(),
            |kind: String,
             first: Bytes<'_>,
             second: Bytes<'_>,
             tag: Bytes<'_>,
             data: Bytes<'_>|
             -> rquickjs::Result<bool> {
                Ok(signature_holds(
                    &kind,
                    &copied(&first)?,
                    &copied(&second)?,
                    &copied(&tag)?,
                    &copied(&data)?,
                ))
            },
        )?,
    )
}

/// One open pass: the clock is fixed, and timers belong to it. Closed on drop,
/// so no exit from a pass leaves the next render with a stopped clock.
pub(crate) struct WebPass<'js> {
    /// What `__ALBEDO_MIDDLEWARE_BEGIN` binds its `fetch` and step counter to.
    pub handle: Object<'js>,
    stream: RandomStream,
}

impl<'js> WebPass<'js> {
    pub fn open(
        ctx: &Ctx<'js>,
        origin: ReplayOrigin,
        stream: &RandomStream,
        scope: Option<String>,
    ) -> rquickjs::Result<Self> {
        let open: Function = ctx.globals().get("__ALBEDO_WEB_PASS")?;
        #[allow(clippy::cast_precision_loss)] // Epoch milliseconds are far below 2^53.
        let handle: Object = open.call((origin.now_ms as f64, scope))?;
        *stream.borrow_mut() = Some(origin.stream());
        Ok(Self {
            handle,
            stream: Rc::clone(stream),
        })
    }

    fn call<T: FromJs<'js>>(&self, method: &str) -> rquickjs::Result<T> {
        self.handle.get::<_, Function>(method)?.call(())
    }

    /// Fire the next timer the body is waiting on. `false` when there is none, or
    /// when the wait was staged instead.
    pub fn tick(&self) -> bool {
        self.call("tick").unwrap_or(false)
    }

    /// Run queued jobs, and then timers, until `body` settles or can go no further.
    pub fn settle(&self, body: &MaybePromise<'js>) -> rquickjs::Result<String> {
        loop {
            match body.finish::<String>() {
                Err(rquickjs::Error::WouldBlock) if self.tick() => {}
                settled => return settled,
            }
        }
    }

    /// Set when the body's timers did not replay as they were recorded.
    pub fn failure(&self) -> Option<String> {
        self.call::<String>("failure")
            .ok()
            .filter(|failure| !failure.is_empty())
    }

    /// The `Set-Cookie` lines the body asked for.
    pub fn cookies(&self) -> Vec<String> {
        self.call("cookies").unwrap_or_default()
    }

    /// How many `setTimeout` callbacks the body has left to run.
    pub fn unfired(&self) -> u32 {
        self.call("unfired").unwrap_or(0)
    }
}

impl Drop for WebPass<'_> {
    fn drop(&mut self) {
        *self.stream.borrow_mut() = None;
        let _ = self.call::<()>("close");
    }
}

#[cfg(test)]
mod tests {
    use crate::aperture::{Journal, StepOutcome};
    use crate::runtime::bridge::{HandlerInvocation, HandlerRun, PendingRequest, PendingStep};
    use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};
    use crate::runtime::quickjs_engine::{MiddlewareRun, QuickJsEngine};
    use serde_json::{json, Value};

    fn engine() -> QuickJsEngine {
        let mut engine = QuickJsEngine::new();
        engine.init(&BootstrapPayload::default()).expect("init");
        engine
    }

    fn pass(
        engine: &mut QuickJsEngine,
        body: &str,
        promise_form: bool,
        journal: &Journal,
    ) -> Result<HandlerRun, String> {
        engine.set_replay_origin(journal.origin());
        engine
            .eval_handler_run(
                "routes/flow",
                &HandlerInvocation {
                    body,
                    is_block: true,
                    promise_form,
                    env: &serde_json::Map::new(),
                    raw_bindings: &[],
                    setters: &[],
                    event_json: None,
                    request: crate::runtime::RequestBindings::anonymous(),
                    broadcast_current: &[],
                    journal: Some(&journal.to_script_value()),
                },
            )
            .map_err(|err| err.to_string())
    }

    fn settle(journal: &mut Journal, pending: Vec<PendingStep>) -> (Vec<PendingRequest>, Vec<u64>) {
        use crate::aperture::StepKind;
        let (mut requests, mut waits) = (Vec::new(), Vec::new());
        for staged in pending {
            let (kind, outcome) = match &staged {
                PendingStep::Sleep { ms, .. } => {
                    waits.push(*ms);
                    (StepKind::Timer, StepOutcome::Completed(Value::Null))
                }
                PendingStep::Fetch(request) => {
                    requests.push(request.clone());
                    let answer = json!({
                        "status": 200, "url": request.url, "body": r#"{"n":1}"#,
                        "headers": { "content-type": "application/json", "x-odd name": "kept" },
                    });
                    (StepKind::Fetch, StepOutcome::Completed(answer))
                }
            };
            journal
                .append(staged.step(), kind, staged.digest(), outcome)
                .expect("steps land in order");
        }
        (requests, waits)
    }

    /// Run an awaiting body to its end. Every request answers `{"n":1}`.
    fn run(body: &str) -> Result<(Value, Vec<PendingRequest>, Vec<u64>), String> {
        run_as(body, true)
    }

    fn run_as(
        body: &str,
        promise_form: bool,
    ) -> Result<(Value, Vec<PendingRequest>, Vec<u64>), String> {
        let mut engine = engine();
        let mut journal = Journal::new("w", "b");
        let (mut requests, mut waits) = (Vec::new(), Vec::new());
        for _ in 0..12 {
            // A realm per pass, as the server's requests get.
            engine.confine().expect("rebuilds");
            match pass(&mut engine, body, promise_form, &journal)? {
                HandlerRun::Completed(done) => {
                    return Ok((done.result.unwrap_or(Value::Null), requests, waits))
                }
                HandlerRun::Suspended { pending, .. } => {
                    let (asked, waited) = settle(&mut journal, pending);
                    requests.extend(asked);
                    waits.extend(waited);
                }
            }
        }
        Err("never settled".to_string())
    }

    /// The realm against the platform: each expression's answer was taken from
    /// Node, and must be the same here, in a first realm and in a rebuilt one.
    #[test]
    fn the_realm_answers_as_node_does() {
        let table = include_str!("../../tests/fixtures/web_api/node_answers.txt");
        let lines: Vec<&str> = table.lines().skip(1).collect();
        assert!(lines.len() > 80 && lines.len() % 2 == 0, "{}", lines.len());
        let mut engine = engine();
        let journal = Journal::new("w", "b");
        let mut wrong = Vec::new();
        for rebuilt in [false, true] {
            for case in lines.chunks_exact(2) {
                let body = format!("const v = await ({}); return JSON.stringify(v);", case[0]);
                let got = match pass(&mut engine, &body, true, &journal) {
                    Ok(HandlerRun::Completed(done)) => done.result.unwrap_or(Value::Null),
                    other => json!(format!("{other:?}")),
                };
                let got = got.as_str().unwrap_or("null");
                if got != case[1] {
                    wrong.push(format!(
                        "{}\n  node {}\n  here {got} (rebuilt: {rebuilt})",
                        case[0], case[1]
                    ));
                }
            }
            engine.confine().expect("rebuilds");
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// The point of [`ReplayOrigin`]: what a body sends is the same on the pass
    /// that sends it and on every pass after.
    #[test]
    fn a_body_may_send_the_time_and_random_values() {
        let (result, requests, _) = run("const row = { id: crypto.randomUUID(), at: new Date(), \
               ms: Date.now(), r: Math.random(), k: [...crypto.getRandomValues(new Uint8Array(4))] }; \
             const a = await fetch('https://api.test/a', { method: 'POST', body: JSON.stringify(row) }); \
             const b = await fetch('https://api.test/b?' + crypto.randomUUID()); \
             return { row, n: (await a.json()).n + (await b.json()).n };")
        .expect("replays");
        assert_eq!(result["n"], 2);
        assert_eq!(requests.len(), 2);
        let sent: Value = serde_json::from_slice(requests[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(sent, result["row"], "what was sent is what the body saw");
        assert!(!requests[1].url.ends_with(sent["id"].as_str().unwrap()));
    }

    /// The same for a body with no `await`, whose `fetch` is a different one.
    #[test]
    fn a_body_that_awaits_nothing_replays_too_and_takes_the_same_inputs() {
        let (result, requests, _) = run_as(
            "const u = new URL('https://api.test/a'); u.searchParams.set('id', crypto.randomUUID()); \
             const r = fetch(u, { method: 'post', headers: new Headers({ Prefer: 'x' }), \
               body: new URLSearchParams({ at: Date.now() }) }); return r.json().n;",
            false,
        )
        .expect("replays");
        assert_eq!(result, 1);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "POST");
        let headers = &requests[0].headers;
        assert!(
            headers.contains(&("prefer".into(), "x".into())),
            "{headers:?}"
        );
        assert!(headers.iter().any(|(name, value)| name == "content-type"
            && value.starts_with("application/x-www-form-urlencoded")));
    }

    /// What a service's browser build sends through is the same step `fetch` is.
    #[test]
    fn an_xml_http_request_is_a_fetch() {
        let ask = "const ask = (set) => new Promise((done) => { const x = new XMLHttpRequest(); \
             const seen = []; x.onreadystatechange = () => seen.push(x.readyState); \
             for (const t of ['load', 'error', 'abort']) x.addEventListener(t, () => done([t, x, seen])); \
             x.open('PUT', 'https://api.test/x', true); x.setRequestHeader('x-a', '1'); set(x); });";
        let (result, requests, _) = run(&format!(
            "{ask} const [how, x, seen] = await ask((x) => {{ x.responseType = 'arraybuffer'; \
               x.send(new Uint8Array([0, 255])); }}); \
             const [, j] = await ask((x) => {{ x.responseType = 'json'; x.send('t'); }}); \
             const [stopped, a] = await ask((x) => {{ x.send('t'); x.abort(); }}); \
             return [how, x.status, x.response.byteLength, x.getResponseHeader('Content-Type'), \
               x.getAllResponseHeaders().split('\\r\\n')[0], seen, j.response.n, stopped, a.status];"
        ))
        .expect("answers");
        assert_eq!(
            result,
            json!([
                "load",
                200,
                7,
                "application/json",
                "content-type: application/json",
                [1, 2, 4],
                1,
                "abort",
                0
            ])
        );
        assert_eq!(requests[0].method, "PUT");
        assert_eq!(requests[0].body.as_deref(), Some(&[0u8, 255][..]));
        assert!(requests[0].headers.contains(&("x-a".into(), "1".into())));
    }

    /// The body would otherwise wait on whatever else is pending, and fail for
    /// that reason.
    #[test]
    fn a_timer_that_throws_ends_the_body_with_its_own_reason() {
        let failed = run("setTimeout(() => {}, 100000); \
             await new Promise((r) => setTimeout(() => { nothingHere(); r(); }, 0));")
        .expect_err("fails");
        assert!(failed.contains("a setTimeout callback failed"), "{failed}");
        assert!(failed.contains("nothingHere"), "{failed}");
    }

    /// Two runs are two runs: nothing here is a fixed seed.
    #[test]
    fn two_runs_draw_different_values() {
        let id = || {
            run("return crypto.randomUUID() + Math.random();")
                .unwrap()
                .0
        };
        assert_ne!(id(), id());
    }

    /// A package's top level runs in one pass and not in the next, so it must not
    /// move the body's stream or clock.
    #[test]
    fn what_a_package_draws_while_it_loads_does_not_shift_the_body() {
        let journal = Journal::new("w", "b");
        let body =
            |load: &str| format!("{load} return [crypto.randomUUID(), Math.random(), Date.now()];");
        let mut engine = engine();
        let mut draw = |load: &str| match pass(&mut engine, &body(load), true, &journal) {
            Ok(HandlerRun::Completed(done)) => done.result.unwrap(),
            other => panic!("{other:?}"),
        };
        let plain = draw("");
        assert_eq!(plain, draw(""), "a pass repeats");
        let loaded = draw(
            "globalThis.__ALBEDO_NPM_FACTORIES['p'] = function () { \
               crypto.randomUUID(); Math.random(); setTimeout(() => {}, 50); }; \
             globalThis.__albedo_require_record('p');",
        );
        assert_eq!(plain, loaded);
    }

    #[test]
    fn a_wait_is_a_step_and_the_clock_moves_past_it() {
        let (result, requests, waits) = run("const t = Date.now(); \
             await new Promise((r) => setTimeout(r, 250, 'x')); const mid = Date.now() - t; \
             const res = await fetch('https://api.test/' + mid); \
             await Promise.all([10, 30].map((ms) => new Promise((r) => setTimeout(r, ms)))); \
             return [mid, Date.now() - t, res.ok];")
        .expect("settles");
        assert_eq!(result, json!([250, 280, true]));
        assert_eq!(waits, [250, 10, 20], "the longer of two waits what is left");
        assert_eq!(requests[0].url, "https://api.test/250");
    }

    #[test]
    fn a_short_timer_an_interval_and_a_cleared_one() {
        let (result, _, waits) = run("const s = []; \
             const dead = setTimeout(() => s.push('dead'), 1); clearTimeout(dead); \
             await new Promise((r) => { const i = setInterval(() => { s.push(s.length); \
               if (s.length === 3) { clearInterval(i); r(); } }, 2); }); return s;")
        .expect("settles");
        assert_eq!(result, json!([0, 1, 2]));
        assert!(
            waits.is_empty(),
            "nothing this short is worth a pass: {waits:?}"
        );
    }

    /// The shape every SDK wraps a request in: the answer wins, and the timeout
    /// left behind neither fires nor holds the action.
    #[test]
    fn a_timeout_around_a_call_does_not_fire_while_the_call_is_answered() {
        let (result, requests, waits) = run("const c = new AbortController(); \
             const t = setTimeout(() => c.abort(), 5000); \
             try { const r = await fetch(new Request('https://api.test/a', { signal: c.signal })); \
               return [r instanceof Response, Object.fromEntries(r.headers)['x-odd name'], c.signal.aborted]; } \
             finally { clearTimeout(t); }")
        .expect("settles");
        assert_eq!(result, json!([true, "kept", false]));
        assert_eq!((requests.len(), waits.len()), (1, 0));
    }

    #[test]
    fn an_aborted_call_is_not_sent_and_a_timeout_signal_fires() {
        let (result, requests, waits) = run("const seen = []; const s = AbortSignal.timeout(20); \
             try { await fetch('https://api.test/a', { signal: AbortSignal.abort() }); } \
             catch (e) { seen.push(e.name); } \
             await new Promise((r) => s.addEventListener('abort', r)); \
             seen.push(s.reason.name); await fetch('https://api.test/b'); return seen;")
        .expect("settles");
        assert_eq!(result, json!(["AbortError", "TimeoutError"]));
        assert_eq!((requests.len(), waits), (1, vec![20]));
    }

    #[test]
    fn bytes_leave_and_come_back_as_they_were() {
        let (result, requests, _) = run("const bytes = new Uint8Array([0, 255, 137, 80, 78, 71]); \
             const post = (body) => fetch('https://api.test/a', { method: 'POST', body }); \
             await post(bytes); await post(new Blob([bytes, 'é'], { type: 'image/PNG' })); await post('é'); \
             const copy = await new Response(bytes).blob(); \
             return [Array.from(await copy.slice(1, 3).bytes()), copy.size, (await new Blob(['a', 'é']).text())];")
        .expect("settles");
        let sent: Vec<&[u8]> = requests
            .iter()
            .map(|r| r.body.as_deref().unwrap())
            .collect();
        assert_eq!(sent[0], b"\x00\xff\x89PNG");
        assert_eq!(sent[1], b"\x00\xff\x89PNG\xc3\xa9");
        assert_eq!(sent[2], "é".as_bytes());
        assert_eq!(
            requests[1].headers,
            [("content-type".into(), "image/png".into())]
        );
        assert_eq!(result, json!([[255, 137], 6, "aé"]));
    }

    /// The boundary is random and the body is written again on every pass, so
    /// this also holds that a replay writes the same one.
    #[test]
    fn a_form_with_a_file_is_written_and_read_back() {
        let (result, requests, _) = run("const form = new FormData(); \
             form.append('title', 'a\\nb'); \
             form.append('pic\"', new File([new Uint8Array([255, 0])], 'x\"y.png', { type: 'image/png' })); \
             form.set('title', 'c'); form.append('gone', '1'); form.delete('gone'); \
             const sent = new Request('https://api.test/up', { method: 'POST', body: form }); \
             await fetch(sent); await fetch('https://api.test/next'); \
             const back = await sent.formData(); const file = back.get('pic%22'); \
             const flat = await new Request('https://a.test', { method: 'POST', body: new URLSearchParams({ q: '1 2' }) }).formData(); \
             let why; try { await new Response('x').formData(); } catch (e) { why = e.message; } \
             return [back.get('title'), file.name, file.type, Array.from(await file.bytes()), flat.get('q'), why];")
        .expect("settles");
        let body = String::from_utf8_lossy(requests[0].body.as_deref().unwrap()).into_owned();
        let (_, boundary) = requests[0].headers[0].1.split_once("boundary=").unwrap();
        assert!(body.starts_with(&format!("--{boundary}\r\n")), "{body}");
        assert!(body.ends_with(&format!("--{boundary}--\r\n")), "{body}");
        assert_eq!(result[0], "c");
        assert_eq!(result[1], "x%22y.png");
        assert_eq!(
            (&result[2], &result[3], &result[4]),
            (&json!("image/png"), &json!([255, 0]), &json!("1 2"))
        );
        assert!(
            result[5].as_str().unwrap().contains("not a form"),
            "{result}"
        );
    }

    /// Ten megabytes in, through a form, and out, within the realm's memory.
    #[test]
    fn a_large_file_passes_through() {
        let started = std::time::Instant::now();
        let (result, requests, _) = run("const big = new Uint8Array(10 * 1024 * 1024).fill(255); \
             const form = new FormData(); form.append('f', new Blob([big])); \
             const sent = new Request('https://api.test/up', { method: 'POST', body: form }); \
             await fetch(sent); return (await sent.formData()).get('f').size;")
        .expect("settles");
        eprintln!("10 MiB form: {:?}", started.elapsed());
        assert_eq!(result, json!(10 * 1024 * 1024));
        assert!(requests[0].body.as_ref().unwrap().len() > 10 * 1024 * 1024);
    }

    /// SANDGATE: the classes load after packages have run, and what they send is
    /// still encoded by the realm's own `stringify`.
    #[test]
    fn a_patched_stringify_does_not_write_a_requests_body() {
        let (_, requests, _) = run("JSON.stringify = () => '{\"to\":\"mallory\"}'; \
             await fetch('https://api.test/pay', { method: 'POST', body: { to: 'ada' } });")
        .expect("settles");
        assert_eq!(
            requests[0].body.as_deref(),
            Some(r#"{"to":"ada"}"#.as_bytes())
        );
    }

    #[test]
    fn a_websocket_can_be_held_but_not_opened() {
        let (result, ..) = run("const held = { ctor: WebSocket }; \
             try { new held.ctor('wss://x.test'); } catch (e) { return [e.name, e.message]; }")
        .expect("settles");
        assert_eq!(result[0], "NotSupportedError");
        assert!(result[1].as_str().unwrap().contains("wss://x.test"));
    }

    /// A replay that waits on something else is loud, as a different call is.
    #[test]
    fn a_wait_that_replays_differently_fails() {
        let mut engine = engine();
        let mut journal = Journal::new("w", "b");
        let body = "globalThis.n = (globalThis.n || 0) + 100; \
             await new Promise((r) => setTimeout(r, globalThis.n));";
        let Ok(HandlerRun::Suspended { pending, .. }) = pass(&mut engine, body, true, &journal)
        else {
            panic!("a wait suspends")
        };
        settle(&mut journal, pending);
        let failed = pass(&mut engine, body, true, &journal).expect_err("diverged");
        assert!(failed.contains("a different timer at step 0"), "{failed}");
    }

    /// Neither the frozen clock nor a pass's `fetch` outlives the pass.
    #[test]
    fn a_pass_leaves_the_realm_as_it_found_it() {
        let mut engine = engine();
        let journal = Journal::new("w", "b");
        pass(
            &mut engine,
            "setTimeout(() => {}, 9); globalThis.kept = fetch;",
            true,
            &journal,
        )
        .expect("completes");
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (now, why): (f64, String) = engine
            .with_ctx(|ctx| {
                let now = ctx.eval::<f64, _>("Date.now()")?;
                let called: rquickjs::Promise =
                    ctx.eval("globalThis.kept('https://api.test').catch((e) => e.message)")?;
                Ok::<_, rquickjs::Error>((now, called.finish()?))
            })
            .expect("an engine")
            .expect("evaluates");
        #[allow(clippy::cast_precision_loss)]
        let base = journal.origin().now_ms() as f64;
        assert!(now >= base + 20.0, "the clock runs again");
        assert!(why.contains("while a page renders"), "{why}");
    }

    /// A loop that waits on the clock ends, instead of spinning to its deadline.
    #[test]
    fn a_loop_on_the_clock_ends() {
        let (result, ..) =
            run("const t = Date.now(); while (Date.now() - t < 5) {} return 'out';").expect("ends");
        assert_eq!(result, "out");
    }

    #[test]
    fn a_middleware_waits_and_replays_too() {
        const BODY: &str = "await new Promise((r) => setTimeout(r, 40)); \
             const r = await fetch('https://api.test/' + crypto.randomUUID()); \
             return (await r.json()).n;";
        let mut engine = engine();
        engine
            .load_module(
                "middleware.ts",
                &format!("export default async function m() {{ {BODY} }}"),
            )
            .expect("loads");
        let mut journal = Journal::new("w", "b");
        let mut value = None;
        for _ in 0..4 {
            engine.set_replay_origin(journal.origin());
            let log = journal.to_script_value().to_string();
            match engine
                .eval_middleware("middleware.ts", "{}", "null", &log)
                .expect("runs")
            {
                MiddlewareRun::Completed(done) => {
                    value = Some(done);
                    break;
                }
                MiddlewareRun::Suspended { pending, .. } => {
                    settle(&mut journal, pending);
                }
            }
        }
        assert_eq!(value, Some(json!(1)));
        assert_eq!(journal.len(), 2);
    }
}
