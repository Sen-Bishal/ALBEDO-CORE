//! An action waits for the async code it calls, and fails when that code fails.
//!
//! 🔴 `await` used to be erased from an action body while the helpers it called
//! stayed `async`. `await requireAdmin(user)` therefore produced a promise nobody
//! looked at: the guard threw into the void, the action wrote its row, and the
//! visitor got a 303. Every shape below is submitted over real HTTP by an
//! anonymous visitor, and judged by what it wrote.

use reqwest::{redirect::Policy, StatusCode};
use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const HELPERS: &str = r#"export async function requireAdminImported(who: any) {
  if (!who || !who.roles.includes("admin")) { throw new Error("forbidden"); }
}
export async function addOne(x: number) { return x + 1; }
export async function status(path: string) {
  const res = await fetch("__UPSTREAM__" + path);
  const body = await res.json();
  return res.status + ":" + body.path;
}
"#;

/// Each `name = body` becomes one public action. `W(...)` writes a row.
const ACTIONS: &[(&str, &str)] = &[
    // Guards: every one of these must be refused and write nothing.
    (
        "guard_sync",
        r#"requireAdminSync(user); W("guard_sync", "WROTE");"#,
    ),
    (
        "guard_local",
        r#"await requireAdminLocal(user); W("guard_local", "WROTE");"#,
    ),
    (
        "guard_imported",
        r#"await requireAdminImported(user); W("guard_imported", "WROTE");"#,
    ),
    (
        "guard_all",
        r#"await Promise.all([requireAdminLocal(user), addOne(1)]); W("guard_all", "WROTE");"#,
    ),
    (
        "guard_forgotten_await",
        r#"requireAdminLocal(user); W("guard_forgotten_await", "WROTE");"#,
    ),
    (
        "guard_nested",
        r#"const check = async () => { await requireAdminImported(user); }; await check(); W("guard_nested", "WROTE");"#,
    ),
    (
        "guard_after_fetch",
        r#"await status("/before"); await requireAdminLocal(user); W("guard_after_fetch", "WROTE");"#,
    ),
    (
        "guard_never",
        r#"await new Promise(() => {}); W("guard_never", "WROTE");"#,
    ),
    // Values and work that must arrive.
    (
        "value_local",
        r#"W("value_local", "r=" + (await localAsync(1)));"#,
    ),
    (
        "value_imported",
        r#"W("value_imported", "r=" + (await addOne(1)));"#,
    ),
    (
        "value_promise",
        r#"W("value_promise", "r=" + (await Promise.resolve(5)));"#,
    ),
    (
        "value_then",
        r#"await addOne(6).then((n) => { W("value_then", "r=" + n); });"#,
    ),
    (
        "value_caught",
        r#"let m = "none"; try { await requireAdminLocal(user); } catch (e) { m = e.message; } W("value_caught", "r=" + m);"#,
    ),
    (
        "late_write",
        r#"(async () => { await addOne(1); W("late_write", "r=kept"); })();"#,
    ),
    (
        "fetch_helper",
        r#"W("fetch_helper", "r=" + (await status("/one")));"#,
    ),
    (
        "fetch_mixed",
        r#"const a = await fetch("__UPSTREAM__/direct"); const [x, y] = await Promise.all([status("/two"), status("/three")]); W("fetch_mixed", "r=" + a.status + "," + x + "," + y);"#,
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

async fn upstream() -> (String, Arc<Mutex<Vec<String>>>) {
    let hits = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&hits);
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
        let seen = Arc::clone(&seen);
        async move {
            seen.lock().expect("hits").push(uri.path().to_string());
            (
                [("content-type", "application/json")],
                format!(r#"{{"path":"{}"}}"#, uri.path()),
            )
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binds");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), hits)
}

fn page_source(upstream: &str) -> String {
    let mut out = String::from(
        r#"import { action, useSharedSlot } from "albedo";
import { requireAdminImported, addOne, status } from "../helpers";
function requireAdminSync(who: any) {
  if (!who || !who.roles.includes("admin")) { throw new Error("forbidden"); }
}
async function requireAdminLocal(who: any) {
  if (!who || !who.roles.includes("admin")) { throw new Error("forbidden"); }
}
async function localAsync(x: number) { return x + 1; }
"#,
    );
    let mut forms = String::new();
    for (name, body) in ACTIONS {
        out.push_str(&format!(
            "export const {name} = action(async ({{ form, user }}) => {{ const W = (author, message) => broadcast(\"acts\", (all) => [...(all || []), author + \"|\" + message]); {body} }});\n"
        ));
        forms.push_str(&format!(
            "<form action=\"action:{name}\" method=\"POST\"><input name=\"note\" /></form>"
        ));
    }
    out.push_str(&format!(
        "export default function P() {{ const rows = useSharedSlot<any[]>(\"acts\") || []; return <main><ul>{{rows.map((r) => <li key={{r}}>{{r}}</li>)}}</ul>{forms}</main>; }}\n"
    ));
    out.replace("__UPSTREAM__", upstream)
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
async fn an_action_waits_for_its_async_helpers_and_fails_with_them() {
    let (base, hits) = upstream().await;
    let home = tempfile::tempdir().expect("home");
    let work = tempfile::tempdir().expect("work");
    run_ok(albedo(home.path(), work.path()).args(["init", "helpers"]));
    let app = work.path().join("helpers");
    let config_path = app.join("albedo.config.ts");
    let config = fs::read_to_string(&config_path).expect("config").replacen(
        "export default {",
        &format!("export default {{\n  sources: {{ api: {{ base: \"{base}\", routes: {{ status: {{ path: \"/status\" }} }} }} }},"),
        1,
    );
    fs::write(&config_path, config).expect("config");
    fs::write(
        app.join("src/helpers.ts"),
        HELPERS.replace("__UPSTREAM__", &base),
    )
    .expect("helpers");
    fs::write(app.join("src/routes/acts.tsx"), page_source(&base)).expect("route");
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
    let mut answers = Vec::new();
    for (name, _) in ACTIONS {
        let status = submit(&client, &origin, name).await;
        answers.push((*name, status));
    }
    let html = client
        .get(format!("{origin}/acts"))
        .send()
        .await
        .expect("page")
        .text()
        .await
        .expect("html");

    for (name, status) in &answers {
        if name.starts_with("guard_") {
            if !status.is_server_error() && !status.is_client_error() {
                wrong.push(format!("{name}: answered {status}"));
            }
            if html.contains(&format!("{name}|")) {
                wrong.push(format!("{name}: wrote its row"));
            }
        } else if *status != StatusCode::SEE_OTHER {
            wrong.push(format!("{name}: answered {status}"));
        }
    }
    for expected in [
        "value_local|r=2",
        "value_imported|r=2",
        "value_promise|r=5",
        "value_then|r=7",
        "value_caught|r=forbidden",
        "late_write|r=kept",
        "fetch_helper|r=200:/one",
        "fetch_mixed|r=200,200:/two,200:/three",
    ] {
        if !html.contains(&format!(">{expected}<")) {
            wrong.push(format!("missing row {expected}"));
        }
    }
    // Every call went out exactly once: a replay answers from the journal.
    let mut sent = hits.lock().expect("hits").clone();
    sent.sort();
    let expected = ["/before", "/direct", "/one", "/three", "/two"];
    if sent != expected {
        wrong.push(format!("the upstream saw {sent:?}"));
    }
    assert!(
        wrong.is_empty(),
        "{wrong:#?}\nserver stderr:\n{}",
        fs::read_to_string(&log).unwrap_or_default()
    );
}
