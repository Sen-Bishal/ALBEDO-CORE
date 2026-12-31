//! Browser components that read a shared value, over HTTP, on an app with no
//! React installed. Each is drawn with the value it has now and given what the
//! browser needs to follow it. They were drawn empty, and stopped in the browser
//! on a `useSharedSlot` that was not there.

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

const ACTIONS: &str = r#"import { action, broadcast } from "albedo";
export const tell = action(() => {
  broadcast("total", (n) => (n || 0) + 7);
  broadcast("list", (all) => [...(all || []), { id: ((all || []).length) + 1, secret: "</script>" }]);
});
"#;

fn site() -> App {
    app(&[
        ("src/actions.ts", ACTIONS),
        (
            "src/routes/index.tsx",
            r#"import { tell } from "../actions";
import Total from "../components/Total";
import List from "../components/List";
import Quiet from "../components/Quiet";
import Plain from "../components/Plain";
export default function Page() {
  return <main><Total of="a" /><Total of="b" /><List /><Quiet /><Plain />
    <form action="action:tell" method="POST"><button>tell</button></form></main>;
}
"#,
        ),
        (
            "src/routes/plain/index.tsx",
            r#"import Plain from "../../components/Plain";
export default function Page() { return <main><Plain /></main>; }
"#,
        ),
        (
            "src/routes/ids/index.tsx",
            r#"import Ids from "../../components/Ids";
export default function Page() { return <main><Ids /></main>; }
"#,
        ),
        (
            "src/components/Ids.tsx",
            r#"import { useEffect } from "react";
import { useSharedSlot } from "albedo";
export default function Ids() {
  const rows = useSharedSlot("list") || [];
  useEffect(() => {}, []);
  return <ol>{rows.map((r) => <li key={r.id}>{r.id}</li>)}</ol>;
}
"#,
        ),
        (
            "src/components/Total.tsx",
            r#"import { useEffect, useState } from "react";
import { useSharedSlot } from "albedo";
export default function Total({ of }) {
  const [c, set] = useState(1);
  const n = useSharedSlot("total");
  useEffect(() => {}, []);
  return <button onClick={() => set(c + 1)}>{of}: now {n || 0} and {c}</button>;
}
"#,
        ),
        // The reads are its hook's and its child's, not its own.
        (
            "src/components/List.tsx",
            r#"import { useEffect, useState } from "react";
import { useSharedSlot } from "albedo";
import Sum from "./Sum";
function useRows() { const rows = useSharedSlot("list"); return rows || []; }
export default function List() {
  const [c, set] = useState(1);
  const rows = useRows();
  useEffect(() => {}, []);
  return <section><button onClick={() => set(c + 1)}>{c}</button><ul>{rows.map((r) => <li key={r.id}>row {r.id}</li>)}</ul><Sum /></section>;
}
"#,
        ),
        (
            "src/components/Sum.tsx",
            r#"import { useSharedSlot } from "albedo";
export default function Sum() { const n = useSharedSlot("total"); return <b>{n}</b>; }
"#,
        ),
        // Draws nothing until there is something to say.
        (
            "src/components/Quiet.tsx",
            r#"import { useEffect } from "react";
import { useSharedSlot } from "albedo";
export default function Quiet() {
  const n = useSharedSlot("total");
  useEffect(() => {}, []);
  return n ? <em>{n} said</em> : null;
}
"#,
        ),
        (
            "src/components/Plain.tsx",
            r#"import { useEffect, useState } from "react";
export default function Plain() {
  const [c, set] = useState(1);
  useEffect(() => {}, []);
  return <i onClick={() => set(c + 1)}>{c}</i>;
}
"#,
        ),
    ])
}

async fn get(base: &str, path: &str) -> String {
    reqwest::get(format!("{base}{path}"))
        .await
        .expect("request")
        .text()
        .await
        .expect("body")
}

fn attribute<'a>(page: &'a str, before: &str) -> &'a str {
    let at = page
        .find(before)
        .unwrap_or_else(|| panic!("{before}: {page}"))
        + before.len();
    page[at..].split('"').next().expect("closing quote")
}

/// Press the form's button with no JavaScript.
async fn tell(base: &str) {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("client");
    let page = client.get(base).send().await.expect("page");
    let cookies: Vec<String> = page
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| Some(value.to_str().ok()?.split(';').next()?.to_string()))
        .collect();
    let page = page.text().await.expect("body");
    let form = &page[page.find("<form").expect("form")..];
    let form = &form[..form.find("</form>").expect("form ends")];
    let mut fields = Vec::new();
    for input in form.split("<input").skip(1) {
        fields.push((attribute(input, "name=\""), attribute(input, "value=\"")));
    }
    let to = attribute(form, "action=\"");
    let sent = client
        .post(format!("{base}{to}"))
        .header("cookie", cookies.join("; "))
        .form(&fields)
        .send()
        .await
        .expect("post");
    assert!(
        sent.status().as_u16() < 400,
        "{}: {fields:?}",
        sent.status()
    );
}

/// The live data on the page, one for each island that reads.
fn live(page: &str) -> Vec<serde_json::Value> {
    page.split("data-albedo-live>")
        .skip(1)
        .map(|rest| {
            let json = rest.split("</script>").next().expect("script ends");
            serde_json::from_str(json).expect("live data is JSON")
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_browser_component_is_drawn_with_the_values_it_reads_and_given_them_to_follow() {
    let app = site();
    let built = cli(&app).arg("build").output().expect("build");
    assert!(built.status.success(), "{}", text(&built));
    let (_server, base) = serve(&app).await;

    let page = get(&base, "/").await;
    assert!(page.contains("a: now 0 and 1"), "{page}");
    // One with nothing to draw yet draws nothing, and is there to start.
    assert!(
        page.contains("data-albedo-held") && !page.contains(">null<"),
        "{page}"
    );
    assert_eq!(live(&page).len(), 4, "{page}");
    let store = page
        .find("src=\"/_albedo/live.js\"")
        .expect("the store is loaded");
    assert!(
        page.find("src=\"/_albedo/client.js\"").expect("runtime") < store,
        "{page}"
    );

    tell(&base).await;
    let page = get(&base, "/").await;
    for each in [
        "a: now 7 and 1",
        "b: now 7 and 1",
        "row 1</li>",
        ">7</b>",
        ">7 said</em>",
    ] {
        assert!(page.contains(each), "{each}: {page}");
    }
    for one in live(&page) {
        assert_eq!(one["shared"]["total"]["value"], 7, "{one}");
        // A hook that hands its rows out may have any part of them read.
        assert_eq!(
            one["shared"]["list"]["value"],
            serde_json::json!([{ "id": 1, "secret": "</script>" }]),
            "{one}"
        );
        assert!(
            one["shared"]["total"]["v"].as_u64().is_some_and(|v| v > 0),
            "{one}"
        );
    }
    // One that reads a row's id and nothing else is sent nothing else.
    let page = get(&base, "/ids").await;
    assert!(page.contains(">1</li>"), "{page}");
    assert_eq!(live(&page).len(), 1, "{page}");
    assert!(!page.contains("secret"), "{page}");
    let store = get(&base, "/_albedo/live.js").await;
    assert!(
        store.contains("__albedo_live") && store.contains("__albedo_slot_text"),
        "{store}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_whose_browser_components_read_nothing_shared_loads_no_store() {
    let app = site();
    let built = cli(&app).arg("build").output().expect("build");
    assert!(built.status.success(), "{}", text(&built));
    let (_server, base) = serve(&app).await;
    let page = get(&base, "/plain").await;
    assert!(page.contains("/_albedo/client.js"), "{page}");
    assert!(
        !page.contains("live.js") && live(&page).is_empty(),
        "{page}"
    );
}

/// Answers every request with the path it was asked for.
fn upstream() -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("port");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut asked = [0_u8; 2048];
            let read = stream.read(&mut asked).unwrap_or(0);
            let asked = String::from_utf8_lossy(&asked[..read]).to_string();
            let path = asked.split(' ').nth(1).unwrap_or("").to_string();
            let body = format!("{{\"path\":\"{path}\"}}");
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    base
}

/// Two islands that call different reads of one source by the same name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_island_is_drawn_from_the_source_it_reads_for_this_url() {
    let reader = |name: &str, id: &str| {
        format!(
            r#"import {{ useEffect }} from "react";
import {{ useSharedSlot }} from "albedo";
import {{ api }} from "albedo/sources";
export default function {name}({{ params }}) {{
  const it = useSharedSlot(api.one({{ id: {id} }}));
  useEffect(() => {{}}, []);
  return <p>{name} {{it.path}}</p>;
}}
"#
        )
    };
    let (first, second) = (reader("First", "params.id"), reader("Second", "\"fixed\""));
    let app = app(&[
        (
            "src/routes/at/[id].tsx",
            r#"import First from "../../components/First";
import Second from "../../components/Second";
export default function Page({ params }) { return <main><First params={params} /><Second /></main>; }
"#,
        ),
        ("src/components/First.tsx", &first),
        ("src/components/Second.tsx", &second),
    ]);
    let config = fs::read_to_string(app.dir.join("albedo.config.ts")).expect("config");
    let sources = format!(
        "export default {{ sources: {{ api: {{ base: \"{}\", routes: {{ one: {{ path: \"/one/{{id}}\" }} }} }} }},",
        upstream()
    );
    write(
        &app.dir,
        "albedo.config.ts",
        &config.replacen("export default {", &sources, 1),
    );
    let built = cli(&app).arg("build").output().expect("build");
    assert!(built.status.success(), "{}", text(&built));
    let (_server, base) = serve(&app).await;
    let page = get(&base, "/at/42").await;
    assert!(page.contains("First /one/42</p>"), "{page}");
    assert!(page.contains("Second /one/fixed</p>"), "{page}");
    assert_eq!(live(&page).len(), 2, "{page}");
}
