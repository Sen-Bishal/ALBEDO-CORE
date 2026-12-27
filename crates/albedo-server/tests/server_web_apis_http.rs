//! The web platform in server code, over real HTTP: a service client written the
//! way the published ones are (Supabase, Firebase, Neon) works in an action and
//! a middleware.
//!
//! What such a client sends is the hard part. A body re-runs from the top for
//! each answer it waits on, so a request carrying `crypto.randomUUID()` or
//! `new Date()` used to be a different request the second time, and failed.

use reqwest::{redirect::Policy, StatusCode};
use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// `ServiceClient` holds what the real ones do: a base `URL`, default `Headers`,
/// the realm's `fetch` taken when it is built, a timeout around each request and
/// a wait between retries.
const CLIENT: &str = r#"
class ServiceClient {
  base: URL; headers: Headers; send: typeof fetch;
  constructor(url: string, key: string) {
    this.base = new URL(url);
    this.headers = new Headers({ apikey: key, "X-Client": "demo/1" });
    this.send = globalThis.fetch;
  }
  async request(path: string, init: any = {}) {
    const url = new URL(path, this.base);
    for (const [name, value] of Object.entries(init.params ?? {})) { url.searchParams.set(name, String(value)); }
    const headers = new Headers(this.headers);
    headers.set("content-type", "application/json");
    for (let attempt = 0; ; attempt++) {
      const controller = new AbortController();
      const timer = setTimeout(() => controller.abort(), 8000);
      try {
        const res = await this.send(new Request(url, { method: init.method ?? "GET", headers, body: init.body, signal: controller.signal }));
        if (!(res instanceof Response)) { throw new Error("not a Response"); }
        if (res.status === 503 && attempt < 2) {
          await new Promise((resolve) => setTimeout(resolve, 60 * (attempt + 1)));
          continue;
        }
        const type = [...res.headers].find(([name]) => name === "content-type");
        return { status: res.status, type: type?.[1], data: await res.json() };
      } finally { clearTimeout(timer); }
    }
  }
}
export function createServiceClient(url: string, key: string) { return new ServiceClient(url, key); }
"#;

const ACTIONS: &[(&str, &str)] = &[
    (
        "insert",
        r#"const row = { id: crypto.randomUUID(), at: new Date() }; const first = await service.request("/rows", { method: "POST", body: JSON.stringify(row) }); const again = await service.request("/rows", { params: { id: row.id, q: "a b" } }); W(first.data.sent.includes(row.id) + "," + again.type);"#,
    ),
    (
        "retry",
        r#"const from = Date.now(); const r = await service.request("/flaky"); W(r.status + "," + (Date.now() - from));"#,
    ),
    (
        "sign",
        r#"const e = new TextEncoder(); const key = await crypto.subtle.importKey("raw", e.encode("key"), { name: "HMAC", hash: "SHA-256" }, false, ["sign"]); const mac = await crypto.subtle.sign("HMAC", key, e.encode("msg")); W(btoa(String.fromCharCode(...new Uint8Array(mac))));"#,
    ),
];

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
        .env("ALBEDO_NO_TUI", "1");
    cmd
}

fn run_ok(cmd: &mut Command) {
    let out = cmd.output().expect("CLI starts");
    assert!(
        out.status.success(),
        "CLI {:?}: {} {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

type Seen = Arc<Mutex<Vec<(String, String, String)>>>;

/// Echoes a request's body back, and answers `/flaky` once with a 503.
async fn upstream() -> (String, Seen) {
    let seen: Seen = Arc::default();
    let log = Arc::clone(&seen);
    let app = axum::Router::new().fallback(
        move |uri: axum::http::Uri, headers: axum::http::HeaderMap, body: String| {
            let log = Arc::clone(&log);
            async move {
                let key = headers
                    .get("apikey")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default();
                let mut log = log.lock().expect("log");
                let first = !log.iter().any(|(path, ..)| path == "/flaky");
                log.push((uri.to_string(), body.clone(), key.to_string()));
                let status = if uri.path() == "/flaky" && first {
                    axum::http::StatusCode::SERVICE_UNAVAILABLE
                } else {
                    axum::http::StatusCode::OK
                };
                let answer = serde_json::json!({ "sent": body }).to_string();
                (status, [("content-type", "application/json")], answer)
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
    (format!("http://{addr}"), seen)
}

fn page_source(upstream: &str) -> String {
    let mut out = format!(
        "import {{ action, useSharedSlot }} from \"albedo\";\nimport {{ createServiceClient }} from \"../service\";\nconst service = createServiceClient(\"{upstream}\", \"anon\");\n"
    );
    let mut forms = String::new();
    for (name, body) in ACTIONS {
        out.push_str(&format!(
            "export const {name} = action(async ({{ form }}) => {{ const W = (message) => broadcast(\"acts\", (all) => [...(all || []), \"{name}|\" + String(message)]); {body} }});\n"
        ));
        forms.push_str(&format!(
            "<form action=\"action:{name}\" method=\"POST\"><input name=\"note\" /></form>"
        ));
    }
    out.push_str(&format!(
        "export default function P() {{ const rows = useSharedSlot<any[]>(\"acts\") || []; return <main><ul>{{rows.map((r) => <li key={{r}}>{{r}}</li>)}}</ul>{forms}</main>; }}\n"
    ));
    out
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

/// Load the page and submit one of its actions, waiting out the rate limiter.
async fn submit(client: &reqwest::Client, origin: &str, name: &str) -> StatusCode {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let page = client
            .get(format!("{origin}/acts"))
            .send()
            .await
            .expect("page");
        assert_eq!(page.status(), StatusCode::OK);
        let tab = page
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok()?.split(';').next())
            .find(|v| v.starts_with("__Host-albedo-session="))
            .expect("tab session")
            .to_string();
        let html = page.text().await.expect("html");
        let response = client
            .post(format!("{origin}/_albedo/action/{name}"))
            .header("cookie", &tab)
            .form(&[
                ("_csrf", hidden(&html, "_csrf")),
                ("_albedo_return", hidden(&html, "_albedo_return")),
                ("note", "x".to_string()),
            ])
            .send()
            .await
            .expect("submit");
        if response.status() != StatusCode::TOO_MANY_REQUESTS || Instant::now() > deadline {
            return response.status();
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[tokio::test]
async fn a_service_client_works_in_an_action_and_a_middleware() {
    let (base, seen) = upstream().await;
    let home = tempfile::tempdir().expect("home");
    let work = tempfile::tempdir().expect("work");
    run_ok(albedo(home.path(), work.path()).args(["init", "service"]));
    let app = work.path().join("service");
    // The upstream is on loopback, which egress refuses unless it is a source.
    let config = app.join("albedo.config.ts");
    let scaffold = fs::read_to_string(&config).expect("config");
    let declared = scaffold.replacen(
        "export default {",
        &format!("export default {{\n  sources: {{ service: {{ base: \"{base}\" }} }},"),
        1,
    );
    assert_ne!(declared, scaffold, "the source is declared");
    fs::write(&config, declared).expect("config");
    fs::write(app.join("src/service.ts"), CLIENT).expect("client");
    fs::write(app.join("src/routes/acts.tsx"), page_source(&base)).expect("route");
    let with_client = |rest: &str| {
        format!(
            "import {{ createServiceClient }} from \"./service\";\nconst service = createServiceClient(\"{base}\", \"anon\");\n{rest}"
        )
    };
    fs::write(
        app.join("src/middleware.ts"),
        with_client(
            r#"import { next } from "albedo/middleware";
export default async function middleware(request) {
  if (request.path !== "/") { return next(); }
  const id = crypto.randomUUID();
  await new Promise((resolve) => setTimeout(resolve, 20));
  const res = await service.request("/mw", { params: { id } });
  return next({ headers: { "x-seen": id + res.status } });
}
"#,
        ),
    )
    .expect("middleware");
    run_ok(albedo(home.path(), &app).arg("build"));

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("port")
        .local_addr()
        .expect("addr")
        .port();
    let log = app.join("serve.stderr.log");
    let _server = Server(
        albedo(home.path(), &app)
            .args(["serve", ".", "--port", &port.to_string()])
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log).expect("log"))
            .spawn()
            .expect("serve"),
    );
    let origin = format!("http://127.0.0.1:{port}");
    let deadline = Instant::now() + Duration::from_secs(60);
    while reqwest::get(format!("{origin}/_albedo/runtime.js"))
        .await
        .is_err()
    {
        assert!(
            Instant::now() < deadline,
            "serve never answered: {}",
            fs::read_to_string(&log).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .build()
        .expect("client");

    let mut wrong = Vec::new();
    for (name, _) in ACTIONS {
        let status = submit(&client, &origin, name).await;
        if status != StatusCode::SEE_OTHER {
            wrong.push(format!("{name}: answered {status}"));
        }
    }
    let home_page = client.get(&origin).send().await.expect("home");
    let stamped = home_page
        .headers()
        .get("x-seen")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();

    let expected = [
        "insert|true,application/json",
        // The clock moves by the wait it asked for, and by nothing else.
        "retry|200,60",
        "sign|LZPLwb4We8sWN6SiPL/wGnh48MUO6DOVTqUiG7G4xig=",
    ];
    let html = client
        .get(format!("{origin}/acts"))
        .send()
        .await
        .expect("page")
        .text()
        .await
        .expect("html");
    for row in expected {
        if !html.contains(&format!(">{row}<")) {
            wrong.push(format!("missing row {row}"));
        }
    }

    let seen = seen.lock().expect("log").clone();
    let mut paths: Vec<&str> = seen
        .iter()
        .map(|(uri, ..)| uri.split('?').next().unwrap_or_default())
        .collect();
    paths.sort_unstable();
    // Each once, whatever number of times its body ran, and `/flaky` twice.
    if paths != ["/flaky", "/flaky", "/mw", "/rows", "/rows"] {
        wrong.push(format!("the upstream saw {seen:?}"));
    }
    if seen.iter().any(|(_, _, key)| key != "anon") {
        wrong.push(format!("a call went out without its headers: {seen:?}"));
    }
    let asked = seen
        .iter()
        .find_map(|(uri, ..)| uri.strip_prefix("/mw?id="))
        .unwrap_or_default();
    if stamped.is_empty() || stamped != format!("{asked}200") {
        wrong.push(format!(
            "middleware sent {asked:?} and answered {stamped:?}"
        ));
    }
    assert!(
        wrong.is_empty(),
        "{wrong:#?}\nserver stderr:\n{}",
        fs::read_to_string(&log).unwrap_or_default()
    );
}
