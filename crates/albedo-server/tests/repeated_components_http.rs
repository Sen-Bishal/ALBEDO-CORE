//! One component used more than once on a page, over HTTP: each use is drawn from
//! what it was given, and each one in the browser is woken with it. Every use used
//! to be the last one, and only the first answered a click.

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

/// `<main>` as the page has it once its islands and live parts are in, without
/// what only the runtime reads.
async fn main_of(base: &str, path: &str) -> String {
    let page = reqwest::get(format!("{base}{path}"))
        .await
        .expect("request")
        .text()
        .await
        .expect("body");
    let start = page
        .find("<main")
        .unwrap_or_else(|| panic!("{path} has no <main>: {page}"));
    let end = page.rfind("</main>").expect("closing main");
    let mut out = String::new();
    let mut rest = &page[start..end + "</main>".len()];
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

/// `(props on the root, copy)` of every island root on the page.
fn roots(page: &str) -> Vec<(serde_json::Value, Option<String>)> {
    let attribute = |tag: &str, name: &str| {
        let value = tag.split_once(&format!(" {name}=\""))?.1;
        Some(value.split('"').next()?.replace("&quot;", "\""))
    };
    page.split(" data-albedo-island=\"")
        .skip(1)
        .map(|rest| {
            let tag = format!(" {}", rest.split('>').next().unwrap_or_default());
            (
                attribute(&tag, "data-albedo-props")
                    .and_then(|props| serde_json::from_str(&props).ok())
                    .unwrap_or_default(),
                attribute(&tag, "data-albedo-copy"),
            )
        })
        .collect()
}

fn listed(page: &str) -> Vec<serde_json::Value> {
    let payload = page
        .split("id=\"__ALBEDO_HYDRATION_PAYLOAD__\"")
        .nth(1)
        .and_then(|rest| rest.split_once('>'))
        .and_then(|(_, body)| body.split("</script>").next())
        .expect("payload");
    let payload: serde_json::Value = serde_json::from_str(payload).expect("JSON");
    payload["islands"].as_array().expect("islands").clone()
}

async fn page_of(base: &str, path: &str) -> String {
    reqwest::get(format!("{base}{path}"))
        .await
        .expect("request")
        .text()
        .await
        .expect("body")
}

const PRICE: &str = r#"import { useSharedSlot } from "albedo";
export default function Price({ of, children }) {
  const sold = useSharedSlot("sold");
  return <p>{of}:{children}</p>;
}
"#;

const COUNT: &str = r#"import { useState } from "react";
export default function Count({ label }) {
  const [n, set] = useState(0);
  return <button onClick={() => set(n + 1)}>{label} {n}</button>;
}
"#;

const FIELD: &str = r#"import { useEffect, useId, useState } from "react";
export default function Field({ label }) {
  const id = useId();
  const [v, set] = useState("");
  useEffect(() => { document.title = label; }, []);
  return <div><label htmlFor={id}>{label}</label><input id={id} value={v} onInput={(e) => set(e.target.value)} /></div>;
}
"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_live_component_of_a_static_page_is_given_its_props() {
    let app = app(&[
        ("src/components/Price.tsx", PRICE),
        ("src/components/Count.tsx", COUNT),
        (
            "src/routes/sell.tsx",
            "import { action, broadcast } from 'albedo';
export const sell = action(() => { broadcast('sold', (n) => (n || 0) + 1); });
export default function Sell() { return <main><form action=\"action:sell\" method=\"POST\"><button>sell</button></form></main>; }
",
        ),
        (
            "src/routes/one.tsx",
            "import Price from '../components/Price';
export default function Page() { return <main><Price of=\"Tea\" /></main>; }
",
        ),
        (
            "src/routes/two.tsx",
            "import Price from '../components/Price';
import Count from '../components/Count';
export default function Page() { return <main><Price of=\"Tea\">1</Price><Price of=\"Milk\"><b>2</b><Count label=\"add\" /></Price></main>; }
",
        ),
    ]);
    let (_server, base) = serve(&app).await;
    assert_eq!(main_of(&base, "/one").await, "<main><p>Tea:</p></main>");
    assert_eq!(
        main_of(&base, "/two").await,
        "<main><p>Tea:1</p><p>Milk:<b>2</b><button>add 0</button></p></main>"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn each_use_of_an_island_has_its_own_props_and_its_own_ids() {
    let app = app(&[
        ("src/components/Count.tsx", COUNT),
        ("src/components/Field.tsx", FIELD),
        (
            "src/routes/one.tsx",
            "import Count from '../components/Count';
export default function Page() { return <main><Count label=\"a\" /></main>; }
",
        ),
        (
            "src/routes/two.tsx",
            "import Count from '../components/Count';
export default function Page() { return <main><Count label=\"a\" /><Count label=\"b\" /></main>; }
",
        ),
        (
            "src/routes/form.tsx",
            "import Field from '../components/Field';
export default function Page() { return <main><Field label=\"Name\" /><Field label=\"Mail\" /></main>; }
",
        ),
        (
            "src/routes/rows.tsx",
            "import { cookies } from 'albedo';
import Field from '../components/Field';
export default function Page() {
  const none = cookies.get('none');
  return <main>{none}{['x', 'y', 'z'].map((label) => <Field label={label} />)}</main>;
}
",
        ),
    ]);
    let (_server, base) = serve(&app).await;

    // Used once, it still needs no component code.
    let one = page_of(&base, "/one").await;
    assert!(one.contains("data-albedo-reactive"), "{one}");
    assert!(!one.contains("/_albedo/client.js"), "{one}");

    let two = page_of(&base, "/two").await;
    assert!(!two.contains("data-albedo-reactive"), "{two}");
    let labels = |roots: &[(serde_json::Value, Option<String>)]| -> Vec<String> {
        roots
            .iter()
            .map(|(props, _)| props["label"].as_str().unwrap_or("?").to_string())
            .collect()
    };
    assert_eq!(labels(&roots(&two)), ["a", "b"]);
    assert_eq!(
        listed(&two)
            .iter()
            .map(|island| island["props"]["label"].clone())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert_eq!(two.matches("<script src=\"/_albedo/i/").count(), 1, "{two}");

    for (path, expected) in [
        ("/form", vec!["Name", "Mail"]),
        ("/rows", vec!["x", "y", "z"]),
    ] {
        let page = page_of(&base, path).await;
        let roots = roots(&page);
        assert_eq!(labels(&roots), expected, "{page}");
        // A label points at its own input: no id is on the page twice.
        let ids: Vec<&str> = page
            .split("<input ")
            .skip(1)
            .filter_map(|rest| rest.split('>').next()?.split("id=\"").nth(1))
            .filter_map(|value| value.split('"').next())
            .collect();
        assert_eq!(ids.len(), expected.len(), "{page}");
        for (index, id) in ids.iter().enumerate() {
            assert!(!ids[index + 1..].contains(id), "{path} {ids:?}");
            assert!(page.contains(&format!("for=\"{id}\"")), "{path} {id}");
        }
        assert_eq!(roots[0].1, None);
        assert!(
            roots[1..].iter().all(|(_, copy)| copy.is_some()),
            "{roots:?}"
        );
    }
}

/// An island inside a static component of a page drawn per request had no script
/// and an empty place.
#[tokio::test(flavor = "multi_thread")]
async fn an_island_under_a_static_part_of_a_live_page_is_drawn_and_woken() {
    let app = app(&[
        ("src/components/Count.tsx", COUNT),
        (
            "src/components/Card.tsx",
            "import Count from './Count';
export default function Card({ title }) { return <section><h2>{title}</h2><Count label={title} /></section>; }
",
        ),
        (
            "src/routes/live.tsx",
            "import { cookies } from 'albedo';
import Card from '../components/Card';
export default function Page() { const none = cookies.get('none'); return <main>{none}<Card title=\"t\" /></main>; }
",
        ),
        (
            "src/routes/cards.tsx",
            "import { cookies } from 'albedo';
import Card from '../components/Card';
export default function Page() { const none = cookies.get('none'); return <main>{none}<Card title=\"t\" /><Card title=\"u\" /></main>; }
",
        ),
    ]);
    let (_server, base) = serve(&app).await;
    assert_eq!(
        main_of(&base, "/live").await,
        "<main><section><h2>t</h2><button>t 0</button></section></main>"
    );
    assert!(page_of(&base, "/live")
        .await
        .contains("data-albedo-reactive"));
    assert_eq!(
        main_of(&base, "/cards").await,
        "<main><section><h2>t</h2><button>t 0</button></section><section><h2>u</h2><button>u 0</button></section></main>"
    );
    let page = page_of(&base, "/cards").await;
    assert_eq!(roots(&page).len(), 2, "{page}");
    assert!(page.contains("/_albedo/client.js"), "{page}");
}

/// A page is its file's default export: not the component declared above it, and
/// still a page when another one imports from it.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_is_what_its_file_exports_by_default() {
    let app = app(&[
        (
            "src/routes/own.tsx",
            "import { useState } from 'react';
function Own() { const [n, set] = useState(4); return <button onClick={() => set(n + 1)}>own {n}</button>; }
export function money(n) { return '$' + n; }
export default function Page() { return <main>{money(1)}<Own /></main>; }
",
        ),
        (
            "src/routes/other.tsx",
            "import { money } from './own';
export default function Other() { return <main>{money(2)}</main>; }
",
        ),
    ]);
    let (_server, base) = serve(&app).await;
    assert_eq!(
        main_of(&base, "/own").await,
        "<main>$1<button>own 4</button></main>"
    );
    assert_eq!(main_of(&base, "/other").await, "<main>$2</main>");
}
