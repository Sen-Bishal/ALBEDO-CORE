//! Async server components over real HTTP: a page that fetches keeps its form's
//! messages, an async component renders wherever it is used, its calls go out
//! once, and none of its source reaches a browser.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The app's outside data: a list of one, and how often it was asked for.
fn notes_service() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("binds");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let asked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let count = Arc::clone(&count);
            std::thread::spawn(move || answer(stream, &count));
        }
    });
    (base, asked)
}

fn answer(mut stream: TcpStream, count: &AtomicUsize) {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if !matches!(stream.read(&mut byte), Ok(1)) {
            return;
        }
        head.push(byte[0]);
    }
    count.fetch_add(1, Ordering::SeqCst);
    let body = r#"[{"id":1,"text":"first & <last>"}]"#;
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
}

const READ: &str = "const notes = await (await fetch(`${process.env.NOTES_URL}/notes`)).json();";
const FORM: &str =
    r#"<form action="action:NAME" method="POST"><input name="text" /><button>Keep</button></form>"#;

fn action(name: &str) -> String {
    format!(
        "export const {name} = action(async ({{ form }}) => {{
  if (!form.text.trim()) return {{ error: {{ text: \"Write something first.\" }} }};
  broadcast(\"kept\", (n) => (n || 0) + 1);
  return {{ ok: \"Kept it.\" }};
}});\n"
    )
}

fn write_app(app: &Path, base: &str) {
    let imports = "import { action, broadcast, useSharedSlot } from \"albedo\";\nimport List from \"../components/List\";\nimport Count from \"../components/Count\";\n";
    let form = |name: &str| FORM.replace("NAME", name);
    let files = [
        (
            "package.json",
            r#"{ "name": "async-app", "private": true, "type": "module" }"#.to_string(),
        ),
        (
            "albedo.config.ts",
            format!(
                r#"export default {{
  contract_version: 1, root: "src", entry: "routes/index.tsx",
  server: {{ host: "127.0.0.1", port: 3000 }},
  env: ["NOTES_URL"],
  sources: {{ notes: {{ base: "{base}" }} }},
}};
"#
            ),
        ),
        (
            "src/components/List.tsx",
            format!("export default async function List() {{ {READ} return <ul>{{notes.map((n) => <li key={{n.id}}>{{n.text}}</li>)}}</ul>; }}\n"),
        ),
        (
            "src/components/Count.tsx",
            "import { useSharedSlot } from \"albedo\";\nexport default function Count() { const kept = useSharedSlot(\"kept\"); return <p id=\"count\"><b>{kept}</b></p>; }\n".to_string(),
        ),
        (
            "src/routes/index.tsx",
            format!("{imports}{}export default async function Home() {{ {READ} return <main><p id=\"many\">{{notes.length}}</p>{}</main>; }}\n", action("home"), form("home")),
        ),
        (
            "src/routes/child.tsx",
            format!("{imports}{}export default function Page() {{ return <main><List />{}</main>; }}\n", action("child"), form("child")),
        ),
        (
            "src/routes/live.tsx",
            format!("{imports}{}export default async function Live() {{ {READ} const kept = useSharedSlot(\"kept\"); return <main><p id=\"own\"><b>{{kept}}</b></p><Count />{}</main>; }}\n", action("live"), form("live")),
        ),
    ];
    for (path, source) in files {
        let target = app.join(path);
        fs::create_dir_all(target.parent().expect("parent")).expect("dirs");
        fs::write(target, source).expect("source");
    }
}

fn hidden(html: &str, name: &str) -> String {
    let needle = format!(r#"name="{name}" value=""#);
    html.split_once(&needle)
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(value, _)| value.to_string())
        .unwrap_or_default()
}

/// `data-albedo-id` of the `n`th element `file` draws.
fn anchor_id(file: &str, n: u32) -> u32 {
    format!("{file}#{n}")
        .bytes()
        .fold(0x811c_9dc5, |hash: u32, byte| {
            (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
        })
}

/// The text of the element `id` holds, tags dropped.
fn text(html: &str, id: &str) -> String {
    let Some((_, rest)) = html.split_once(&format!("id=\"{id}\"")) else {
        return "(absent)".to_string();
    };
    let inner = rest.split_once('>').map_or("", |(_, rest)| rest);
    let inner = inner.split_once("</p>").map_or(inner, |(inner, _)| inner);
    let mut out = String::new();
    let mut tag = false;
    for ch in inner.chars() {
        match ch {
            '<' => tag = true,
            '>' => tag = false,
            _ if !tag => out.push(ch),
            _ => {}
        }
    }
    out
}

#[tokio::test]
async fn async_components_keep_their_forms_render_as_children_and_stay_here() {
    let (base, asked) = notes_service();
    let home = tempfile::tempdir().expect("home");
    let work = tempfile::tempdir().expect("work");
    write_app(work.path(), &base);
    let port = TcpListener::bind("127.0.0.1:0")
        .expect("port")
        .local_addr()
        .expect("addr")
        .port();
    let log = home.path().join("serve.log");
    let out = fs::File::create(&log).expect("log");
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_albedo"))
            .args(["serve", ".", "--port", &port.to_string()])
            .current_dir(work.path())
            .env("USERPROFILE", home.path())
            .env("HOME", home.path())
            .env("ALBEDO_NO_TUI", "1")
            .env("NO_COLOR", "1")
            .env("NOTES_URL", &base)
            .stdout(Stdio::null())
            .stderr(out)
            .spawn()
            .expect("serve"),
    );
    let said = || fs::read_to_string(&log).unwrap_or_default();
    let origin = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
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
    // One visitor: what it was given comes back on the next request.
    let jar = Mutex::new(BTreeMap::<String, String>::new());
    let cookies = || {
        let held = jar.lock().expect("jar");
        let pairs: Vec<String> = held
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        pairs.join("; ")
    };
    let keep = |response: &reqwest::Response| {
        for set in response.headers().get_all("set-cookie") {
            let pair = set.to_str().expect("cookie").split(';').next();
            if let Some((name, value)) = pair.and_then(|pair| pair.split_once('=')) {
                jar.lock()
                    .expect("jar")
                    .insert(name.to_string(), value.to_string());
            }
        }
    };
    let get = |path: String| {
        let request = client
            .get(format!("{origin}{path}"))
            .header("accept", "text/html")
            .header("cookie", cookies());
        async {
            let response = request.send().await.expect("get");
            keep(&response);
            response.text().await.expect("text")
        }
    };

    const LIST: &str = "first &amp; &lt;last&gt;";
    for (path, name, calls, lists) in [
        ("/", "home", 1, 0),
        ("/child", "child", 1, 1),
        ("/live", "live", 1, 0),
    ] {
        asked.store(0, Ordering::SeqCst);
        let html = get(path.to_string()).await;
        assert_eq!(
            asked.load(Ordering::SeqCst),
            calls,
            "{path} calls out once per read"
        );
        assert_eq!(
            html.matches(LIST).count(),
            lists,
            "{path}: {html}\n{}",
            said()
        );
        assert!(!html.contains("[object"), "{path}: {html}");
        assert!(!html.contains('\u{0}'), "{path}: {html}");

        // Nothing it loads holds an async component's source.
        for script in html.split("src=\"").skip(1) {
            let Some((script, _)) = script.split_once('"') else {
                continue;
            };
            let code = get(script.to_string()).await;
            assert!(
                !code.contains("NOTES_URL") && !code.contains("Write something first"),
                "{path} serves server code as {script}"
            );
        }

        // Submitted without a script, twice: refused beside its field, then kept.
        for (typed, answer) in [("", "Write something first."), ("tea", "Kept it.")] {
            // The outside calls one visitor may make in a burst are few.
            tokio::time::sleep(Duration::from_millis(700)).await;
            let page = get(path.to_string()).await;
            let fields = [
                ("_csrf", hidden(&page, "_csrf")),
                ("_albedo_return", hidden(&page, "_albedo_return")),
                ("_albedo_intent", hidden(&page, "_albedo_intent")),
                ("text", typed.to_string()),
            ];
            let sent = client
                .post(format!("{origin}/_albedo/action/{name}"))
                .header("accept", "text/html")
                .header("cookie", cookies())
                .form(&fields)
                .send()
                .await
                .expect("submit");
            assert!(sent.status().is_redirection(), "{}", sent.status());
            keep(&sent);
            let after = get(path.to_string()).await;
            assert!(
                after.contains(answer),
                "{path} `{typed}`: {after}\n{}",
                said()
            );
        }
    }

    // A value read after an await, and one read by a child, are in the first HTML.
    let html = get("/live".to_string()).await;
    // A child's elements have the ids the build addressed when it rendered the
    // child alone, or its values and clicks go to some other element.
    let bold = anchor_id("components/Count.tsx", 1);
    assert!(
        html.contains(&format!("data-albedo-id=\"{bold}\">3</b>")),
        "{bold}: {html}"
    );
    assert_eq!(text(&html, "own"), "3", "{html}");
    assert_eq!(text(&html, "count"), "3", "{html}");
}
