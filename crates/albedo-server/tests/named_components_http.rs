//! What a page draws from another file, over HTTP: a component by its name, by
//! the file's default, through a namespace or a barrel, beside other live
//! components and beside islands. A page that got the wrong one, or none, came
//! back a 200.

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
            fs::read_to_string(&log).unwrap_or_default()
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

/// How many elements of `page` open with `tag`, carry an id and start with
/// `word`, markup sent in a script included.
fn drawn(page: &str, tag: &str, word: &str) -> usize {
    let page = page
        .replace("\\u003c", "<")
        .replace("\\u003C", "<")
        .replace("\\u003e", ">")
        .replace("\\u003E", ">")
        .replace("\\\"", "\"");
    page.split(&format!("{tag} "))
        .skip(1)
        .filter(|rest| {
            rest.split_once('>').is_some_and(|(attrs, inside)| {
                attrs.contains("data-albedo-id=") && inside.starts_with(word)
            })
        })
        .count()
}

const PER_VISIT: &str = r#"import { cookies } from "albedo";
"#;

/// The same body as a page baked by the build and as one drawn on each visit.
fn both(files: &mut Vec<(String, String)>, name: &str, imports: &str, body: &str) {
    files.push((
        format!("src/routes/{name}.tsx"),
        format!("{imports}export default function Page() {{ return <main>{body}</main>; }}\n"),
    ));
    files.push((
        format!("src/routes/{name}-visit.tsx"),
        format!(
            "{PER_VISIT}{imports}export default function Page() {{ const c = cookies.get(\"none\"); \
             return <main>{{c}}{body}</main>; }}\n"
        ),
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_draws_the_component_it_imports() {
    let mut files: Vec<(String, String)> = [
        (
            "src/components/Kit.tsx",
            r#"import { LABEL } from "./labels";
export function Side() { return <b>side {LABEL}</b>; }
export const Other = ({ n }) => <b>other {n}</b>;
export default function Kit() { return <b>kit</b>; }
"#,
        ),
        (
            "src/components/labels.ts",
            "export const LABEL = \"label\";\n",
        ),
        (
            "src/components/index.ts",
            r#"export { default as Main } from "./Kit";
export { Side as Renamed } from "./Kit";
export * from "./Star";
export * as kit from "./Kit";
"#,
        ),
        (
            "src/components/Star.tsx",
            "export function Star() { return <b>star</b>; }\n",
        ),
        (
            "src/components/Tree.tsx",
            r#"import * as self from "./Tree";
import { Leaf as Again } from "./Tree";
export function Leaf() { return <b>leaf</b>; }
export default function Tree() { return <i><self.Leaf /><Again /></i>; }
"#,
        ),
    ]
    .into_iter()
    .map(|(path, source)| (path.to_string(), source.to_string()))
    .collect();
    let cases = [
        (
            "named",
            "import { Side, Other } from \"../components/Kit\";\n",
            "<Side /><Other n={2} />",
            "<b>side label</b><b>other 2</b>",
        ),
        (
            "mixed",
            "import Kit, { Side } from \"../components/Kit\";\n",
            "<Kit /><Side />",
            "<b>kit</b><b>side label</b>",
        ),
        (
            "namespace",
            "import * as ui from \"../components/Kit\";\n",
            "<ui.Side /><ui.default />",
            "<b>side label</b><b>kit</b>",
        ),
        (
            "barrel",
            "import { Main, Renamed, Star, kit } from \"../components\";\n",
            "<Main /><Renamed /><Star /><kit.Other n={3} />",
            "<b>kit</b><b>side label</b><b>star</b><b>other 3</b>",
        ),
        (
            "tree",
            "import Tree from \"../components/Tree\";\n",
            "<Tree />",
            "<i><b>leaf</b><b>leaf</b></i>",
        ),
    ];
    for (name, imports, body, _) in &cases {
        both(&mut files, name, imports, body);
    }
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect();
    let app = app(&files);
    let (_server, base) = serve(&app).await;
    for (name, _, _, want) in cases {
        for path in [format!("/{name}"), format!("/{name}-visit")] {
            let got = main_of(&base, &path).await.replace("<!-- -->", "");
            assert_eq!(got, format!("<main>{want}</main>"), "{path}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn live_components_of_one_file_are_drawn_as_themselves() {
    let live = r#"import { useSharedSlot } from "albedo";
export function Named() { const n = useSharedSlot("n"); return <i>named {n || 0}</i>; }
export default function Live() { const m = useSharedSlot("m"); return <b>live {m || 0}</b>; }
"#;
    let mut files = vec![
        ("src/components/Live.tsx".to_string(), live.to_string()),
        (
            "src/routes/writer.tsx".to_string(),
            r#"import { action, broadcast } from "albedo";
export const w = action(({ form }) => { broadcast("n", (v) => v); broadcast("m", (v) => v); });
export default function W() { return <main><form action="action:w" method="POST"><input name="t" /></form></main>; }
"#
            .to_string(),
        ),
    ];
    both(
        &mut files,
        "two",
        "import Live, { Named } from \"../components/Live\";\n",
        "<Live /><Named />",
    );
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect();
    let app = app(&files);
    let (_server, base) = serve(&app).await;
    for path in ["/two", "/two-visit"] {
        let page = reqwest::get(format!("{base}{path}"))
            .await
            .expect("request")
            .text()
            .await
            .expect("body");
        assert!(!page.contains("data-albedo-error"), "{path}: {page}");
        for (tag, word) in [("<b", "live"), ("<i", "named")] {
            assert_eq!(drawn(&page, tag, word), 1, "{path} `{word}`: {page}");
        }
        let mut ids: Vec<&str> = page
            .split(" data-albedo-id=\"")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .collect();
        let all = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(
            ids.len(),
            all,
            "{path} has two elements with one id: {page}"
        );
    }
}

/// An effect in a hook of the app's own runs only in a component the browser
/// draws again; one whose clicks are wired without that ran none.
#[tokio::test(flavor = "multi_thread")]
async fn a_component_whose_hook_has_an_effect_is_hydrated() {
    let app = app(&[
        (
            "src/components/title.ts",
            r#"import { useEffect } from "react";
export function useTitle(label) { useEffect(() => { document.title = label; }, [label]); }
"#,
        ),
        (
            "src/components/Titled.tsx",
            r#"import { useState } from "react";
import { useTitle } from "./title";
export default function Titled() { const [n, set] = useState(0); useTitle("n"); return <button onClick={() => set(n + 1)}>n {n}</button>; }
"#,
        ),
        (
            "src/routes/titled.tsx",
            r#"import Titled from "../components/Titled";
export default function Page() { return <main><Titled /></main>; }
"#,
        ),
    ]);
    let (_server, base) = serve(&app).await;
    let page = reqwest::get(format!("{base}/titled"))
        .await
        .expect("request")
        .text()
        .await
        .expect("body");
    assert!(page.contains("src=\"/_albedo/i/"), "not hydrated: {page}");
}

#[tokio::test(flavor = "multi_thread")]
async fn islands_of_one_file_are_each_drawn_and_registered() {
    let isles = r#"import { useEffect, useState } from "react";
export const LIMIT = 9;
export function Up({ label }) { const [n, set] = useState(1); useEffect(() => { document.title = label; }, []); return <button onClick={() => set(n + 1)}>up {label} {n}</button>; }
export default function Down({ label }) { const [n, set] = useState(2); useEffect(() => { document.title = label; }, []); return <button onClick={() => set(n - 1)}>down {label} {n}</button>; }
"#;
    let mut files = vec![("src/components/Isles.tsx".to_string(), isles.to_string())];
    both(
        &mut files,
        "isles",
        "import Down, { Up, LIMIT } from \"../components/Isles\";\n",
        "<Up label=\"a\" /><Down label=\"b\" /><i>{LIMIT}</i>",
    );
    files.push((
        "src/routes/own.tsx".to_string(),
        r#"import { cookies } from "albedo";
import { useEffect, useState } from "react";
function Own({ label }) { const [n, set] = useState(4); useEffect(() => { document.title = label; }, []); return <button onClick={() => set(n + 1)}>own {label} {n}</button>; }
export default function Page() { const c = cookies.get("none"); return <main>{c}<Own label="c" /></main>; }
"#
        .to_string(),
    ));
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect();
    let app = app(&files);
    let (_server, base) = serve(&app).await;
    for (path, wants) in [
        ("/isles", vec!["up a 1", "down b 2", "<i>9</i>"]),
        ("/isles-visit", vec!["up a 1", "down b 2", "<i>9</i>"]),
        ("/own", vec!["own c 4"]),
    ] {
        let main = main_of(&base, path).await.replace("<!-- -->", "");
        for want in &wants {
            assert_eq!(main.matches(want).count(), 1, "{path} `{want}`: {main}");
        }
        let page = reqwest::get(format!("{base}{path}"))
            .await
            .expect("request")
            .text()
            .await
            .expect("body");
        let islands = wants.iter().filter(|want| !want.starts_with('<')).count();
        let scripts: Vec<&str> = page
            .split("src=\"/_albedo/i/")
            .skip(1)
            .filter_map(|rest| rest.split('"').next())
            .collect();
        assert_eq!(scripts.len(), islands, "{path}: {page}");
        for (script, name) in scripts.iter().zip(["up ", "down "]) {
            let code = reqwest::get(format!("{base}/_albedo/i/{script}"))
                .await
                .expect("script")
                .text()
                .await
                .expect("code");
            let registered = code
                .rsplit("registerComponent(")
                .next()
                .expect("registration");
            if path == "/own" {
                assert!(registered.contains(", Own)"), "{registered}");
            } else {
                let local = if name == "up " { ", Up)" } else { ", Down)" };
                assert!(registered.contains(local), "{path} {name}: {registered}");
            }
        }
    }
    let built = cli(&app).args(["build"]).output().expect("build");
    assert!(built.status.success(), "{}", text(&built));
}

/// `import rows from "./rows.json"`, wherever a file of the app can say it.
#[tokio::test(flavor = "multi_thread")]
async fn data_is_imported_from_json_wherever_the_app_runs() {
    let data = "import app from \"../data/app.json\";\n";
    let mut files = vec![
        (
            "src/data/app.json".to_string(),
            "{ \"title\": \"T <1>\", \"rows\": [{ \"n\": 1 }, { \"n\": 2 }] }\n".to_string(),
        ),
        (
            "src/data/list.js".to_string(),
            "export default [\"x\", \"y\"];\n".to_string(),
        ),
        (
            "src/components/Pick.tsx".to_string(),
            format!("import {{ useState }} from \"react\";\n{data}export default function Pick() {{ const [n, set] = useState(0); return <button onClick={{() => set((n + 1) % app.rows.length)}}>{{app.title}} {{app.rows[n].n}}</button>; }}\n"),
        ),
        (
            "src/routes/island.tsx".to_string(),
            "import Pick from \"../components/Pick\";\nexport default function Page() { return <main><Pick /></main>; }\n".to_string(),
        ),
        (
            "src/routes/rows.ts".to_string(),
            format!("{data}export function GET() {{ return Response.json({{ rows: app.rows.length }}); }}\n"),
        ),
    ];
    both(
        &mut files,
        "data",
        &format!("{data}import list from \"../data/list.js\";\n"),
        "<h1>{app.title}</h1>{app.rows.map((r) => <b>{r.n}</b>)}{list.map((l) => <i>{l}</i>)}",
    );
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect();
    let app = app(&files);
    let (_server, base) = serve(&app).await;
    for path in ["/data", "/data-visit"] {
        assert_eq!(
            main_of(&base, path).await,
            "<main><h1>T &lt;1&gt;</h1><b>1</b><b>2</b><i>x</i><i>y</i></main>",
            "{path}"
        );
    }
    let island = main_of(&base, "/island").await.replace("<!-- -->", "");
    assert!(island.contains("T &lt;1&gt; 1</button>"), "{island}");
    let rows = reqwest::get(format!("{base}/rows")).await.expect("rows");
    assert_eq!(rows.text().await.expect("body"), "{\"rows\":2}");
}

/// A file that is not there, or is not JSON, stops the build and is named.
#[test]
fn json_that_cannot_be_read_fails_the_build() {
    let page = "import rows from \"../data/rows.json\";\nexport default function Page() { return <main>{rows.length}</main>; }\n";
    for (files, why) in [
        (vec![("src/routes/data.tsx", page)], "rows.json"),
        (
            vec![("src/routes/data.tsx", page), ("src/data/rows.json", "[1,")],
            "is not valid JSON",
        ),
    ] {
        let output = cli(&app(&files)).arg("build").output().expect("build");
        let said = text(&output);
        assert!(!output.status.success(), "built: {said}");
        assert!(said.contains("rows.json") && said.contains(why), "{said}");
    }
}
