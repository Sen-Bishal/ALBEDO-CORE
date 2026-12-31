//! Server-drawn components in a `layout.tsx`, over HTTP. A layout used to be drawn
//! whole at build time: a component in one that read a topic or a cookie took the
//! layout off every page, and an `async` one lost the value it waited for.

#[path = "support/outside_login.rs"]
mod outside_login;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};
use std::time::{Duration, Instant};

struct App {
    _work: tempfile::TempDir,
    home: tempfile::TempDir,
    dir: PathBuf,
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn cli(app: &App) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_albedo"));
    command
        .current_dir(&app.dir)
        .env("HOME", app.home.path())
        .env("USERPROFILE", app.home.path())
        .env("ALBEDO_NO_TUI", "1")
        .env("NO_COLOR", "1");
    command
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn write(dir: &Path, path: &str, source: &str) {
    let path = dir.join(path);
    fs::create_dir_all(path.parent().expect("parent")).expect("directory");
    fs::write(path, source).expect("source");
}

fn app(files: &[(&str, &str)]) -> App {
    let work = tempfile::tempdir().expect("work");
    let home = tempfile::tempdir().expect("home");
    let dir = work.path().join("app");
    write(
        &dir,
        "albedo.config.ts",
        r#"export default { contract_version: 1, root: "src", entry: "routes/index.tsx",
  server: { host: "127.0.0.1", port: 3000 } };
"#,
    );
    write(
        &dir,
        "src/routes/index.tsx",
        "export default function Page() { return <main>home</main>; }\n",
    );
    for (path, source) in files {
        write(&dir, path, source);
    }
    App {
        _work: work,
        home,
        dir,
    }
}

async fn serve(app: &App) -> (Server, String) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("port");
    let port = listener.local_addr().expect("address").port();
    drop(listener);
    let log = app.dir.join("serve.log");
    let mut server = Server(
        cli(app)
            .args(["serve", ".", "--port", &port.to_string()])
            .stdout(fs::File::create(app.dir.join("serve.out")).expect("stdout"))
            .stderr(fs::File::create(&log).expect("stderr"))
            .spawn()
            .expect("serve starts"),
    );
    let base = format!("http://127.0.0.1:{port}");
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        if let Ok(response) = reqwest::get(format!("{base}/_albedo/ready")).await {
            if response.status().is_success() {
                return (server, base);
            }
        }
        assert!(
            server.0.try_wait().expect("status").is_none() && Instant::now() < deadline,
            "serve failed: {}",
            fs::read_to_string(app.dir.join("serve.out")).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The page down to the end of its own content, without what only the runtime
/// reads.
fn drawn(page: &str) -> String {
    let start = page.find("<body").expect("a body");
    let end = page
        .find("</main>")
        .unwrap_or_else(|| panic!("no page: {page}"));
    let mut out = String::new();
    let mut rest = &page[start..end];
    while let Some(at) = rest.find(" data-albedo-") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let close = after
            .find('"')
            .and_then(|open| after[open + 1..].find('"').map(|end| open + end + 2))
            .unwrap_or(0);
        rest = &after[close..];
    }
    out + rest
}

const LAYOUT: &str = r#"import Alerts from "../components/Alerts";
import Theme from "../components/Theme";
import Slow from "../components/Slow";
import Frame from "../components/Frame";
export default function Shell({ route }) {
  return <div>
    <header><Alerts /><Theme of="top" at={route} /><Slow /></header>
    <children />
    <footer><Theme of="end" at={route} /><Frame /></footer>
  </div>;
}
"#;

fn site() -> App {
    app(&[
        ("src/routes/layout.tsx", LAYOUT),
        (
            "src/routes/index.tsx",
            r#"import { action, broadcast } from "albedo";
export const tell = action(() => { broadcast("alerts", [{ id: 1, text: "fire" }]); });
export default function Page() {
  return <main><form action="action:tell" method="POST"><button>tell</button></form></main>;
}
"#,
        ),
        (
            "src/routes/docs/layout.tsx",
            r#"import Theme from "../../components/Theme";
export default function Docs() { return <section><Theme of="docs" at="docs" /><children /></section>; }
"#,
        ),
        (
            "src/routes/docs/index.tsx",
            r#"import Theme from "../../components/Theme";
export default function Page() { return <main><Theme of="page" at="page" /></main>; }
"#,
        ),
        (
            "src/components/Alerts.tsx",
            r#"import { useSharedSlot } from "albedo";
export default function Alerts() {
  const all = useSharedSlot("alerts") || [];
  return <ul>{all.map((one) => <li key={one.id}>{one.text}</li>)}</ul>;
}
"#,
        ),
        (
            "src/components/Theme.tsx",
            r#"import { cookies } from "albedo";
export default function Theme({ of, at }) {
  return <i>{of} {at} {cookies.get("theme") || "none"}</i>;
}
"#,
        ),
        (
            "src/components/Slow.tsx",
            r#"export default async function Slow() {
  const said = await Promise.resolve("waited");
  return <b>{said}</b>;
}
"#,
        ),
        (
            "src/components/Frame.tsx",
            r#"import { cookies } from "albedo";
import Count from "./Count";
export default function Frame() {
  return <div>{cookies.get("theme") || "none"}<Count label="up" /></div>;
}
"#,
        ),
        (
            "src/components/Count.tsx",
            r#"import { useState } from "albedo";
export default function Count({ label }) {
  const [n, set] = useState(4);
  return <button onClick={() => set(n + 1)}>{label} {n}</button>;
}
"#,
        ),
    ])
}

async fn get(base: &str, path: &str, cookie: &str) -> (String, String) {
    let response = reqwest::Client::new()
        .get(format!("{base}{path}"))
        .header("cookie", cookie)
        .send()
        .await
        .expect("request");
    let set = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok()?.split(';').next())
        .collect::<Vec<_>>()
        .join("; ");
    (response.text().await.expect("body"), set)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_draws_what_it_holds_for_each_visit() {
    let app = site();
    let built = cli(&app).arg("build").output().expect("build");
    assert!(built.status.success(), "{}", text(&built));
    let (_server, base) = serve(&app).await;

    let (page, _) = get(&base, "/", "theme=dark").await;
    let shown = drawn(&page);
    assert!(shown.contains("<i>top / dark</i><b>waited</b>"), "{shown}");
    let after = &page[page.find("</main>").expect("main")..];
    assert!(after.contains(">end / dark</i>"), "{after}");
    assert!(after.contains("dark<") && after.contains("up 4"), "{after}");

    // Nobody else's cookie is in it.
    let (page, _) = get(&base, "/", "").await;
    assert!(drawn(&page).contains("top / none"), "{page}");
    assert!(!page.contains("dark"), "{page}");

    // Two layouts and the page itself, each use with its own props.
    let (page, _) = get(&base, "/docs", "theme=dark").await;
    let shown = drawn(&page);
    for each in ["top /docs dark", "docs docs dark", "page page dark"] {
        assert_eq!(shown.matches(each).count(), 1, "{each}: {shown}");
    }
    assert!(page.contains("end /docs dark"), "{page}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_list_in_a_layout_has_what_was_broadcast() {
    let app = site();
    let (_server, base) = serve(&app).await;
    let (page, session) = get(&base, "/", "").await;
    assert!(
        drawn(&page).contains("</ul>") && !page.contains("fire"),
        "{page}"
    );

    let field = |name: &str| {
        page.split_once(&format!("name=\"{name}\" value=\""))
            .and_then(|(_, rest)| rest.split('"').next())
            .unwrap_or_else(|| panic!("no {name}: {page}"))
            .to_string()
    };
    let told = reqwest::Client::new()
        .post(format!("{base}/_albedo/action/tell"))
        .header("cookie", &session)
        .header("origin", &base)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!(
            "_csrf={}&_albedo_intent={}&_albedo_return=/",
            field("_csrf"),
            field("_albedo_intent")
        ))
        .send()
        .await
        .expect("post");
    assert!(told.status().is_success(), "{}", told.status());

    for path in ["/", "/docs"] {
        let (page, _) = get(&base, path, "").await;
        assert!(drawn(&page).contains(">fire</li>"), "{path}: {page}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_component_in_a_layout_knows_who_is_signed_in() {
    let app = app(&[
        (
            "src/routes/layout.tsx",
            "import Hello from \"../components/Hello\";\nexport default function Shell() { return <div><Hello /><children /></div>; }\n",
        ),
        (
            "src/routes/shop.tsx",
            "export default function Shop() { return <main>shop</main>; }\n",
        ),
        (
            "src/components/Hello.tsx",
            "export default function Hello({ user }) { return <i>{user ? user.id : \"nobody\"}</i>; }\n",
        ),
    ]);
    outside_login::add_to(&app.dir);
    let built = cli(&app).arg("build").output().expect("build");
    assert!(built.status.success(), "{}", text(&built));
    let (_server, base) = serve(&app).await;

    let (page, _) = get(&base, "/", "").await;
    assert!(drawn(&page).contains("<i>nobody</i>"), "{page}");
    let ada = outside_login::cookie("ada@example.test");
    let (page, _) = get(&base, "/shop", &ada).await;
    assert!(drawn(&page).contains("<i>u_"), "{page}");
}
