//! What a component returns is drawn as a child is: text is text, whatever is in
//! it, and nothing is nothing. A component that returned a visitor's text had it
//! put on the page as markup, and one that returned `null` drew the word.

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

const RAW: &str = "<i>raw</i>";
const TEXT: &str = "&lt;i&gt;raw&lt;/i&gt;";

async fn page(base: &str, path: &str) -> String {
    let response = reqwest::Client::new()
        .get(format!("{base}{path}"))
        .header("cookie", format!("t={RAW}"))
        .send()
        .await
        .expect("page");
    assert!(
        response.status().is_success(),
        "{path}: {}",
        response.status()
    );
    response.text().await.expect("html")
}

/// The page's own markup without the attributes ALB'DO adds.
fn main_of(html: &str) -> String {
    let start = html
        .find("<main")
        .unwrap_or_else(|| panic!("no main: {html}"));
    let end = html.find("</main>").expect("end of main");
    let mut out = String::new();
    let mut rest = &html[start..end];
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        rest = &rest[open..];
        let close = rest.find('>').expect("tag");
        let name = rest[1..close].split_whitespace().next().unwrap_or("");
        out.push('<');
        out.push_str(name);
        out.push('>');
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    out
}

const NOTHING: &[(&str, &str)] = &[
    ("Null", "null"),
    ("False", "false"),
    ("Missing", "undefined"),
];

#[tokio::test(flavor = "multi_thread")]
async fn text_a_component_returns_is_text_and_nothing_is_nothing() {
    let mut files = vec![
        (
            "src/components/Said.tsx".to_string(),
            "import { cookies } from \"albedo\";\nexport default function Said() { return cookies.get(\"t\"); }\n".to_string(),
        ),
        (
            "src/components/Later.tsx".to_string(),
            "import { cookies } from \"albedo\";\nexport default async function Later() { const t = cookies.get(\"t\"); await Promise.resolve(); return t; }\n".to_string(),
        ),
        (
            "src/components/Given.tsx".to_string(),
            "export default function Given({ a }) { return a; }\n".to_string(),
        ),
        (
            "src/components/Arrow.tsx".to_string(),
            "const Arrow = ({ a }) => a;\nexport default Arrow;\n".to_string(),
        ),
        (
            "src/components/Isle.tsx".to_string(),
            "import { useEffect } from \"react\";\nexport default function Isle({ a }) { useEffect(() => {}, []); return a; }\n".to_string(),
        ),
        (
            "src/components/IsleGone.tsx".to_string(),
            "import { useEffect } from \"react\";\nexport default function IsleGone() { useEffect(() => {}, []); return null; }\n".to_string(),
        ),
        (
            "src/routes/request/index.tsx".to_string(),
            "import Said from \"../../components/Said\";\nimport Later from \"../../components/Later\";\n\
             export default function Page() { return <main><p>1<Said /></p><p>2<Later /></p></main>; }\n".to_string(),
        ),
        (
            "src/routes/built/index.tsx".to_string(),
            "import Given from \"../../components/Given\";\nimport Arrow from \"../../components/Arrow\";\n\
             export default function Page() { return <main><p>1<Given a=\"<i>raw</i>\" /></p><p>2<Arrow a=\"<i>raw</i>\" /></p>\
             <p>3<Given a={null} /></p><p>4<Given a={false} /></p><p>5<Given a={[\"<i>raw</i>\", <b>kept</b>, 2]} /></p>\
             <p>6<Given a={0} /></p></main>; }\n".to_string(),
        ),
        (
            "src/routes/isle/index.tsx".to_string(),
            "import Isle from \"../../components/Isle\";\nimport IsleGone from \"../../components/IsleGone\";\n\
             export default function Page() { return <main><p>1<Isle a=\"<i>raw</i>\" /></p><p>2<IsleGone /></p></main>; }\n".to_string(),
        ),
        (
            "src/routes/root/index.tsx".to_string(),
            "import { cookies } from \"albedo\";\nexport default function Page() { return cookies.get(\"t\"); }\n".to_string(),
        ),
        (
            "src/routes/rootbuilt/index.tsx".to_string(),
            "export default function Page() { return \"<i>raw</i>\"; }\n".to_string(),
        ),
    ];
    let mut uses = String::new();
    let mut imports = String::new();
    for (name, value) in NOTHING {
        files.push((
            format!("src/components/{name}.tsx"),
            format!("import {{ cookies }} from \"albedo\";\nexport default function {name}() {{ return cookies.get(\"t\") ? {value} : <b>x</b>; }}\n"),
        ));
        imports.push_str(&format!(
            "import {name} from \"../../components/{name}\";\n"
        ));
        uses.push_str(&format!("<p>{name}:<{name} /></p>"));
    }
    files.push((
        "src/routes/nothing/index.tsx".to_string(),
        format!("{imports}export default function Page() {{ return <main>{uses}</main>; }}\n"),
    ));
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect();
    let app = app(&files);
    let (_server, base) = serve(&app).await;

    assert_eq!(
        main_of(&page(&base, "/request").await),
        format!("<main><p>1{TEXT}</p><p>2{TEXT}</p>")
    );
    assert_eq!(
        main_of(&page(&base, "/built").await),
        format!(
            "<main><p>1{TEXT}</p><p>2{TEXT}</p><p>3</p><p>4</p><p>5{TEXT}<b>kept</b>2</p><p>60</p>"
        )
    );
    let isle = main_of(&page(&base, "/isle").await);
    assert!(isle.contains(TEXT), "{isle}");
    assert!(!isle.contains("<i>") && !isle.contains("null"), "{isle}");
    assert_eq!(
        main_of(&page(&base, "/nothing").await),
        "<main><p>Null:</p><p>False:</p><p>Missing:</p>"
    );
    for path in ["/root", "/rootbuilt"] {
        let html = page(&base, path).await;
        assert!(html.contains(TEXT), "{path}: {html}");
        assert!(!html.contains(RAW), "{path}: {html}");
    }
}

/// A page file with no `export` is refused or drawn as text, never as markup.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_with_no_export_does_not_draw_its_text_as_markup() {
    let app = app(&[("src/routes/bare/index.tsx", "(props) => \"<i>raw</i>\"\n")]);
    let built = cli(&app).args(["build", "."]).output().expect("build");
    if !built.status.success() {
        return;
    }
    let (_server, base) = serve(&app).await;
    let html = reqwest::get(format!("{base}/bare"))
        .await
        .expect("page")
        .text()
        .await
        .expect("html");
    assert!(!html.contains(RAW), "{html}");
}
