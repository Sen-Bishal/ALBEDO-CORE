//! ALBEDO Core over real HTTP: an app that keeps nothing on this machine. Its
//! data is behind `fetch`, its accounts are an outside login service's, and no
//! database is declared, so none may appear.

use axum::response::IntoResponse;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use reqwest::{redirect::Policy, StatusCode};
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const ISSUER: &str = "https://login.example/";

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn albedo(home: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_albedo"));
    cmd.current_dir(cwd)
        .env("USERPROFILE", home)
        .env("HOME", home)
        .env("ALBEDO_NO_TUI", "1")
        .env("NO_COLOR", "1")
        .env_remove("ALBEDO_FORGE_DB");
    cmd
}

/// The outside login service: one signing key.
struct Login {
    pair: EcdsaKeyPair,
    random: SystemRandom,
}

impl Login {
    fn new() -> Self {
        let random = SystemRandom::new();
        let der =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random).expect("a key");
        let pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, der.as_ref(), &random)
                .expect("its pair");
        Self { pair, random }
    }

    fn keys(&self) -> String {
        let point = self.pair.public_key().as_ref();
        json!({ "keys": [{
            "kty": "EC", "crv": "P-256", "kid": "k1", "alg": "ES256", "use": "sig",
            "x": URL_SAFE_NO_PAD.encode(&point[1..33]),
            "y": URL_SAFE_NO_PAD.encode(&point[33..65]),
        }]})
        .to_string()
    }

    fn token(&self, subject: &str, lasts: i64) -> String {
        let now = i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_secs(),
        )
        .expect("fits");
        let message = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(json!({ "alg": "ES256", "kid": "k1" }).to_string()),
            URL_SAFE_NO_PAD.encode(
                json!({
                    "iss": ISSUER, "sub": subject, "exp": now + lasts,
                    "email": format!("{subject}@people.example"),
                })
                .to_string()
            )
        );
        let signature = self
            .pair
            .sign(&self.random, message.as_bytes())
            .expect("signs");
        format!("{message}.{}", URL_SAFE_NO_PAD.encode(signature.as_ref()))
    }
}

/// Serves the login's keys, a slow list, a till, and an echo of who is asking.
/// Returns its address, the most `/slow` requests it ever held at once, and how
/// many times the till was rung.
async fn upstream(keys: String) -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let charged = Arc::new(AtomicUsize::new(0));
    let till = Arc::clone(&charged);
    let most = Arc::new(AtomicUsize::new(0));
    let open = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&most);
    let app = axum::Router::new().fallback(
        move |uri: axum::http::Uri, headers: axum::http::HeaderMap, body: bytes::Bytes| {
            let (keys, open, seen) = (keys.clone(), Arc::clone(&open), Arc::clone(&seen));
            let till = Arc::clone(&till);
            async move {
                let text = match uri.path() {
                    // A file store: hands back the bytes it was sent.
                    "/store" => return (headers, body).into_response(),
                    "/keys" => keys,
                    "/slow" => {
                        let held = open.fetch_add(1, Ordering::SeqCst) + 1;
                        seen.fetch_max(held, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        open.fetch_sub(1, Ordering::SeqCst);
                        json!({ "item": uri.query() }).to_string()
                    }
                    "/charge" => (till.fetch_add(1, Ordering::SeqCst) + 1).to_string(),
                    _ => json!({
                        "path": uri.path(),
                        "bearer": headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok()),
                    })
                    .to_string(),
                };
                text.into_response()
            }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binds");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), most, charged)
}

fn write_app(app: &Path, base: &str) {
    let files = [
        (
            "package.json",
            r#"{ "name": "core-app", "private": true, "type": "module" }"#.to_string(),
        ),
        (
            "albedo.config.ts",
            format!(
                r#"export default {{
  contract_version: 1,
  root: "src",
  entry: "routes/index.tsx",
  server: {{ host: "127.0.0.1", port: 3000 }},
  sources: {{ api: {{ base: "{base}" }} }},
  env: ["CORE_KEY", "CORE_SPARE?"],
  auth: {{
    login: "/",
    providers: {{
      acme: {{ kind: "delegated", jwks: "{base}/keys", issuer: "{ISSUER}" }},
    }},
  }},
}};
"#
            ),
        ),
        (
            "src/routes/index.tsx",
            format!(
                r#"export async function generateMetadata() {{
  const res = await fetch("{base}/title");
  return {{ title: "from" + (await res.json()).path }};
}}
export default async function Home() {{
  const items = await Promise.all([1, 2, 3, 4, 5].map(async (n) => {{
    const res = await fetch("{base}/slow?n=" + n);
    return (await res.json()).item;
  }}));
  return <main><ul>{{items.map((item) => <li key={{item}}>{{item}}</li>)}}</ul></main>;
}}
"#
            ),
        ),
        (
            "src/routes/me.tsx",
            format!(
                r#"import {{ action }} from "albedo";
export const pick = action(async ({{ form, user }}) => {{
  await fetch("{base}/charge", {{ method: "POST", body: "1" }});
  cookies.set("theme", String(form.theme) + "-" + (user?.subject ?? "nobody"));
}});
export default async function Me({{ user }}) {{
  const token = accessToken();
  const res = await fetch("{base}/who", token ? {{ headers: {{ authorization: "Bearer " + token }} }} : {{}});
  const seen = await res.json();
  return <main>
    <p id="who">{{user ? user.subject + "|" + user.email : "nobody"}}</p>
    <p id="sent">{{seen.bearer === null ? "no token" : String(seen.bearer === "Bearer " + token)}}</p>
    <p id="theme">{{cookies.get("theme") ?? "none"}}</p>
    <form action="action:pick" method="POST"><input name="theme" /></form>
  </main>;
}}
"#
            ),
        ),
        (
            "src/client.ts",
            // As the published ones do: built where the module loads, and it
            // throws without its key.
            r#"function createClient(key) {
  if (!key) { throw new Error("a key is required"); }
  return { sign: (text) => key.length + ":" + text };
}
export const client = createClient(process.env.CORE_KEY);
"#
            .to_string(),
        ),
        (
            "src/routes/signed.tsx",
            r#"import { client } from "../client";
export default function Signed() {
  return <main>
    <p id="signed">{client.sign("hi")}</p>
    <p id="rest">{String(process.env.CORE_SPARE) + "," + String(process.env.PATH)}</p>
  </main>;
}
"#
            .to_string(),
        ),
        (
            "src/routes/members.tsx",
            "export const auth = \"required\";\nexport default function Members({ user }) { return <p>{\"in:\" + user.subject}</p>; }\n"
                .to_string(),
        ),
        (
            "src/routes/api/items/[id].ts",
            r#"import { sign } from "../../../lib/sign";
export async function GET(request, { params, user }) {
  const url = new URL(request.url);
  return Response.json({
    id: params.id, q: url.searchParams.get("q"), who: user?.subject ?? null,
    method: request.method, cookie: request.headers.get("cookie"), signed: sign(params.id),
  }, { headers: { "x-kind": "item" } });
}
export function DELETE() { cookies.set("gone", "1"); return new Response(null, { status: 204 }); }
export async function POST(request, { user }) {
  return Response.json({ who: user?.subject ?? null, sent: await request.json(), theme: cookies.get("theme") });
}
"#
            .to_string(),
        ),
        (
            "src/routes/api/items/latest.tsx",
            "export default function Latest() { return <p>a page</p>; }\n".to_string(),
        ),
        (
            "src/lib/sign.ts",
            "import { client } from \"../client\";\nexport const sign = (text) => client.sign(text);\n"
                .to_string(),
        ),
        (
            "src/routes/api/upload.ts",
            format!(
                r#"export const auth = "required";
export const POST = async (request, {{ user }}) => {{
  const form = await request.formData();
  const file = form.get("file");
  const stored = await fetch("{base}/store", {{ method: "POST", body: file }});
  return new Response(await stored.arrayBuffer(), {{
    status: 201,
    headers: {{ "content-type": stored.headers.get("content-type"), "x-name": file.name, "x-by": user.subject + form.get("note") }},
  }});
}};
"#
            ),
        ),
        (
            "src/routes/api/broken.ts",
            r#"export function GET() { throw new Error("private detail"); }
export function POST() { return { not: "a response" }; }
"#
            .to_string(),
        ),
        (
            "src/middleware.ts",
            r#"import { next } from "albedo/middleware";
export default function middleware(request) {
  if (request.path === "/me") { cookies.set("visits", String(Number(cookies.get("visits") ?? 0) + 1)); }
  return next();
}
"#
            .to_string(),
        ),
    ];
    for (path, source) in files {
        let target = app.join(path);
        fs::create_dir_all(target.parent().expect("parent")).expect("dirs");
        fs::write(target, source).expect("source");
    }
}

fn paragraph<'a>(html: &'a str, id: &str) -> &'a str {
    html.find(&format!("id=\"{id}\""))
        .and_then(|at| {
            let rest = &html[at..];
            let rest = &rest[rest.find('>')? + 1..];
            Some(&rest[..rest.find('<')?])
        })
        .unwrap_or("(absent)")
}

fn hidden(html: &str, name: &str) -> String {
    let needle = format!(r#"name="{name}" value=""#);
    html.find(&needle)
        .map(|at| {
            let rest = &html[at + needle.len()..];
            rest[..rest.find('"').unwrap_or(0)].to_string()
        })
        .unwrap_or_default()
}

fn set_cookies(response: &reqwest::Response) -> Vec<String> {
    response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok().map(str::to_string))
        .collect()
}

#[tokio::test]
async fn an_app_with_outside_data_and_outside_accounts_needs_nothing_here() {
    let login = Login::new();
    let (base, most, charged) = upstream(login.keys()).await;
    let home = tempfile::tempdir().expect("home");
    let work = tempfile::tempdir().expect("work");
    let app = work.path();
    write_app(app, &base);
    let built = albedo(home.path(), app)
        .arg("build")
        .output()
        .expect("build");
    assert!(
        built.status.success(),
        "{}{}",
        String::from_utf8_lossy(&built.stdout),
        String::from_utf8_lossy(&built.stderr)
    );

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("port")
        .local_addr()
        .expect("addr")
        .port();
    let mut serve = albedo(home.path(), app);
    serve.args(["serve", ".", "--port", &port.to_string()]);
    // The build above had no key, as a build machine may not. A server needs it.
    let refused = serve.output().expect("serve");
    let why = String::from_utf8_lossy(&refused.stderr).to_string()
        + &String::from_utf8_lossy(&refused.stdout);
    assert!(
        !refused.status.success() && why.contains("CORE_KEY") && !why.contains("CORE_SPARE"),
        "{why}"
    );
    let log = home.path().join("serve.stderr.log");
    let mut server = Server(
        serve
            .env("CORE_KEY", "sk_live_12345")
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log).expect("log"))
            .spawn()
            .expect("serve"),
    );
    let said = || fs::read_to_string(&log).unwrap_or_default();
    let origin = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .expect("client");
    let deadline = Instant::now() + Duration::from_secs(60);
    while client
        .get(format!("{origin}/_albedo/runtime.js"))
        .send()
        .await
        .is_err()
    {
        assert!(
            server.0.try_wait().expect("status").is_none() && Instant::now() < deadline,
            "serve never answered: {}",
            said()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let page = |path: &'static str, cookie: String| {
        let request = client
            .get(format!("{origin}{path}"))
            .header("accept", "text/html")
            .header("cookie", cookie);
        async move {
            let response = request.send().await.expect("page");
            let (status, set) = (response.status(), set_cookies(&response));
            (status, set, response.text().await.expect("html"))
        }
    };

    // A page awaiting five calls sends them together, and its content is in the
    // first HTML.
    let (status, _, html) = page("/", String::new()).await;
    assert_eq!(status, StatusCode::OK, "{}", said());
    for n in 1..=5 {
        assert!(html.contains(&format!(">n={n}<")), "{html}\n{}", said());
    }
    assert!(html.contains("<title>from/title</title>"), "{html}");
    assert_eq!(
        most.load(Ordering::SeqCst),
        5,
        "the calls went out one by one"
    );

    // Two visitors at once, each with a token of their own, and a stranger.
    let (ana, ben) = (login.token("ana", 600), login.token("ben", 600));
    let (a, b, nobody) = tokio::join!(
        page("/me", format!("acme-token={ana}; theme=dark")),
        page("/me", format!("acme-token={ben}")),
        page("/me", String::new()),
    );
    assert_eq!(
        paragraph(&a.2, "who"),
        "ana|ana@people.example",
        "{}\n{}",
        a.2,
        said()
    );
    assert_eq!(paragraph(&a.2, "sent"), "true");
    assert_eq!(paragraph(&a.2, "theme"), "dark");
    assert_eq!(paragraph(&b.2, "who"), "ben|ben@people.example");
    assert_eq!(paragraph(&b.2, "sent"), "true");
    assert_eq!(paragraph(&b.2, "theme"), "none");
    assert_eq!(paragraph(&nobody.2, "who"), "nobody");
    assert_eq!(paragraph(&nobody.2, "sent"), "no token");
    // The token is the browser's already; the page must not repeat it.
    assert!(!a.2.contains(&ana), "the page printed the visitor's token");
    let visits = |lines: &[String]| {
        lines
            .iter()
            .find(|line| line.starts_with("visits="))
            .cloned()
            .unwrap_or_default()
    };
    assert_eq!(
        visits(&a.1),
        "visits=1; Path=/; SameSite=Lax; HttpOnly; Secure",
        "{:?}",
        a.1
    );

    // A token that ran out, one that was altered, and one from another key.
    let stale = login.token("ana", -5);
    // Never the character already there, or the "altered" token is the real one.
    let at = ana.len() - 9;
    let other = if ana.as_bytes()[at] == b'x' { 'y' } else { 'x' };
    let altered = format!("{}{other}{}", &ana[..at], &ana[at + 1..]);
    let forged = Login::new().token("ana", 600);
    for bad in [stale, altered, forged] {
        let (_, _, html) = page("/me", format!("acme-token={bad}")).await;
        assert_eq!(paragraph(&html, "who"), "nobody", "{html}");
        assert_eq!(paragraph(&html, "sent"), "no token", "{html}");
    }

    // A gated route.
    let (status, _, html) = page("/members", format!("acme-token={ana}")).await;
    assert_eq!(
        (status, html.contains("in:ana")),
        (StatusCode::OK, true),
        "{html}"
    );
    let (status, _, _) = page("/members", String::new()).await;
    assert!(status.is_redirection(), "a stranger got {status}");

    // An action sees the same person and answers with its cookie.
    let (_, set, html) = page("/me", format!("acme-token={ana}")).await;
    let tab = set
        .iter()
        .filter_map(|line| line.split(';').next())
        .find(|pair| pair.starts_with("__Host-albedo-session="))
        .expect("tab session");
    // Sent twice, as a double click does: it runs once, and both get its answer.
    for _ in 0..2 {
        let response = client
            .post(format!("{origin}/_albedo/action/pick"))
            .header("cookie", format!("{tab}; acme-token={ana}"))
            .form(&[
                ("_csrf", hidden(&html, "_csrf")),
                ("_albedo_return", hidden(&html, "_albedo_return")),
                ("_albedo_intent", hidden(&html, "_albedo_intent")),
                ("theme", "sepia".to_string()),
            ])
            .send()
            .await
            .expect("submit");
        let lines = set_cookies(&response);
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{}", said());
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("theme=sepia-ana;")),
            "{lines:?}\n{}",
            said()
        );
        assert_eq!(charged.load(Ordering::SeqCst), 1);
    }
    // Back, changed, sent again: refused with a reason, and not run.
    let changed = client
        .post(format!("{origin}/_albedo/action/pick"))
        .header("cookie", format!("{tab}; acme-token={ana}"))
        .form(&[
            ("_csrf", hidden(&html, "_csrf")),
            ("_albedo_return", hidden(&html, "_albedo_return")),
            ("_albedo_intent", hidden(&html, "_albedo_intent")),
            ("theme", "dark".to_string()),
        ])
        .send()
        .await
        .expect("submit");
    assert_eq!(changed.status(), StatusCode::CONFLICT);
    let told = changed.text().await.expect("body");
    assert!(told.contains("already sent"), "{told}");
    assert_eq!(charged.load(Ordering::SeqCst), 1);

    // A declared secret reaches server code, an undeclared one does not, and no
    // file the build wrote or the server sends holds its value.
    let (_, _, html) = page("/signed", String::new()).await;
    assert_eq!(paragraph(&html, "signed"), "13:hi", "{html}\n{}", said());
    assert_eq!(paragraph(&html, "rest"), "undefined,undefined");
    for file in walk(app) {
        let bytes = fs::read(&file).unwrap_or_default();
        assert!(
            !bytes.windows(13).any(|w| w == b"sk_live_12345"),
            "{file} holds the secret"
        );
    }

    // Endpoints. The function sees the request, the params, and who is asking.
    let api = |method: &str, path: &str, cookie: &str| {
        client
            .request(method.parse().expect("method"), format!("{origin}{path}"))
            .header("cookie", cookie)
    };
    let as_ana = format!("acme-token={ana}; theme=dark");
    let response = api("GET", "/api/items/a%20b?q=1+2", &as_ana)
        .send()
        .await
        .expect("item");
    assert_eq!(response.status(), StatusCode::OK, "{}", said());
    assert_eq!(response.headers()["x-kind"], "item");
    assert_eq!(response.headers()["cache-control"], "no-store");
    let item = read_json(response).await;
    assert_eq!(item["id"], "a b");
    assert_eq!(item["q"], "1 2");
    assert_eq!(item["who"], "ana");
    assert_eq!(item["signed"], "13:a b");
    assert!(item["cookie"]
        .as_str()
        .expect("cookie")
        .contains("theme=dark"));
    let stranger = read_json(api("GET", "/api/items/1", "").send().await.expect("item")).await;
    assert!(
        stranger["who"].is_null() && stranger["q"].is_null(),
        "{stranger}"
    );

    // HEAD is GET without the body; a method with no export is refused by name; a
    // page beside a dynamic endpoint keeps its own URL.
    let head = api("HEAD", "/api/items/1", "").send().await.expect("head");
    assert_eq!(
        (head.status(), head.headers()["x-kind"].as_bytes()),
        (StatusCode::OK, &b"item"[..])
    );
    let put = api("PUT", "/api/items/1", "").send().await.expect("put");
    assert_eq!(put.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(put.headers()["allow"], "GET, POST, DELETE, HEAD");
    let (status, _, html) = page("/api/items/latest", String::new()).await;
    assert_eq!(
        (status, html.contains("a page")),
        (StatusCode::OK, true),
        "{html}"
    );
    let gone = api("DELETE", "/api/items/1", "")
        .send()
        .await
        .expect("delete");
    assert_eq!(gone.status(), StatusCode::NO_CONTENT);
    assert!(set_cookies(&gone)
        .iter()
        .any(|line| line.starts_with("gone=1;")));

    // The same change, asked for by this site's own page and by another's.
    for (site, who, theme) in [
        ("same-origin", json!("ana"), json!("dark")),
        ("cross-site", json!(null), json!(null)),
    ] {
        let asked = api("POST", "/api/items/1", &as_ana)
            .header("sec-fetch-site", site)
            .body(r#"{"n":1}"#);
        let answer = read_json(asked.send().await.expect("post")).await;
        assert_eq!(
            answer,
            json!({ "who": who, "sent": { "n": 1 }, "theme": theme }),
            "{site}"
        );
    }

    // A file goes through the function to a store and back, byte for byte.
    let picture: Vec<u8> = (0..=255_u8).cycle().take(300_000).collect();
    let mut form =
        b"--edge\r\nContent-Disposition: form-data; name=\"note\"\r\n\r\nda\r\n--edge\r\n\
        Content-Disposition: form-data; name=\"file\"; filename=\"p.png\"\r\n\
        Content-Type: image/png\r\n\r\n"
            .to_vec();
    form.extend_from_slice(&picture);
    form.extend_from_slice(b"\r\n--edge--\r\n");
    let upload = |cookie: &str| {
        api("POST", "/api/upload", cookie)
            .header("content-type", "multipart/form-data; boundary=edge")
            .body(form.clone())
    };
    let sent = upload(&as_ana).send().await.expect("up");
    assert_eq!(sent.status(), StatusCode::CREATED, "{}", said());
    assert_eq!(sent.headers()["content-type"], "image/png");
    assert_eq!(sent.headers()["x-name"], "p.png");
    assert_eq!(sent.headers()["x-by"], "anada");
    assert!(
        sent.bytes().await.expect("bytes") == picture,
        "the file changed on its way"
    );
    let refused = upload("").send().await.expect("up");
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    let large = api("POST", "/api/items/1", "")
        .body(vec![b'1'; 11 << 20])
        .send()
        .await;
    assert!(large.map_or(true, |r| r.status() == StatusCode::PAYLOAD_TOO_LARGE));

    // What went wrong is for the terminal, not the caller.
    for (method, why) in [
        ("GET", "private detail"),
        ("POST", "did not return a Response"),
    ] {
        let broken = api(method, "/api/broken", "").send().await.expect("broken");
        assert_eq!(broken.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(broken.text().await.expect("text"), "endpoint failed");
        assert!(said().contains(why), "{}", said());
    }

    // Nothing was stored here.
    let stored: Vec<_> = walk(app)
        .into_iter()
        .filter(|path| path.contains(".db"))
        .collect();
    assert!(stored.is_empty(), "a database appeared: {stored:?}");
}

async fn read_json(response: reqwest::Response) -> serde_json::Value {
    serde_json::from_str(&response.text().await.expect("text")).expect("json")
}

fn walk(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).expect("dir").flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path.display().to_string());
        }
    }
    out
}
