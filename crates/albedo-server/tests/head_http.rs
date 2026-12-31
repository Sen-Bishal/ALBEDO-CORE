//! T-0113 · HEAD on a page. Uptime checks, link previews and crawlers ask with
//! HEAD, and every page answered 405 while its GET answered 200.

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

/// The answer to one request as it came over the socket: the head, and whatever
/// followed it. An HTTP client drops a HEAD body without saying so.
fn raw(base: &str, method: &str, path: &str) -> (Vec<String>, Vec<u8>) {
    use std::io::{Read, Write};
    let host = base.trim_start_matches("http://");
    let mut stream = std::net::TcpStream::connect(host).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("timeout");
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nhost: {host}\r\naccept: text/html\r\nconnection: close\r\n\r\n"
    )
    .expect("send");
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).expect("answer");
    let end = answer
        .windows(4)
        .position(|four| four == b"\r\n\r\n")
        .expect("a full head");
    let head = String::from_utf8_lossy(&answer[..end])
        .lines()
        .map(str::to_string)
        .collect();
    (head, answer[end + 4..].to_vec())
}

/// The status line and the headers a check reads, without what changes on every
/// request, or says how a body that HEAD has none of is framed.
fn stable(head: &[String]) -> Vec<String> {
    let mut lines: Vec<String> = head
        .iter()
        .filter(|line| !line.starts_with("transfer-encoding: "))
        .map(|line| match line.split_once(": ") {
            Some((
                name @ ("date" | "x-request-id" | "set-cookie" | "ratelimit" | "location"),
                _,
            )) => name.to_string(),
            Some((name, _)) if name.contains("ratelimit") => name.to_string(),
            _ => line.clone(),
        })
        .collect();
    lines[1..].sort();
    lines
}

#[tokio::test(flavor = "multi_thread")]
async fn head_is_what_get_would_have_answered_without_the_body() {
    let app = app(&[
        (
            "src/routes/visit.tsx",
            "import { cookies } from \"albedo\";\nexport default function Page() { const seen = cookies.get(\"seen\"); return <main>{seen ?? \"new\"}</main>; }\n",
        ),
        (
            "src/routes/post/[id].tsx",
            "export default function Page({ params }) { return <main>{params.id}</main>; }\n",
        ),
        ("public/hello.txt", "hello"),
    ]);
    let (_server, base) = serve(&app).await;

    for (path, status) in [
        ("/", "200"),
        ("/visit", "200"),
        ("/post/7", "200"),
        ("/hello.txt", "200"),
        ("/_albedo/ready", "200"),
        ("/_albedo/runtime.js", "200"),
        ("/nowhere", "404"),
    ] {
        let (get, body) = raw(&base, "GET", path);
        let (head, nothing) = raw(&base, "HEAD", path);
        assert!(get[0].contains(status), "GET {path}: {}", get[0]);
        assert!(!body.is_empty(), "GET {path} has a body");
        assert!(
            nothing.is_empty(),
            "HEAD {path} sent a body: {}",
            String::from_utf8_lossy(&nothing)
        );
        assert_eq!(stable(&head), stable(&get), "HEAD {path}");
    }
}

/// What a page does not answer still says so, and says HEAD is allowed.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_method_lists_head_beside_get() {
    let app = app(&[]);
    let (_server, base) = serve(&app).await;
    let (head, _) = raw(&base, "DELETE", "/");
    assert!(head[0].contains("405"), "{}", head[0]);
    let allow = head
        .iter()
        .find_map(|line| line.strip_prefix("allow: "))
        .expect("an allow header");
    assert_eq!(allow, "GET, HEAD");
}
