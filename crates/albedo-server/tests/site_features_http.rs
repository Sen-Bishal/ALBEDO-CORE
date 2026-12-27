//! What a public site needs beside its pages, over real HTTP: pictures at the size
//! they show, fonts, the head a search engine reads, `robots.txt` and
//! `sitemap.xml`, pages in more than one language, MDX, and a slow page that shows
//! its `loading.tsx` first.

use reqwest::StatusCode;
use std::fs;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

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

/// An address that answers after a moment.
async fn slow_service() -> String {
    let app = axum::Router::new().fallback(|| async {
        tokio::time::sleep(Duration::from_millis(700)).await;
        "arrived"
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binds");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

fn write_app(app: &Path, slow: &str) {
    let config = format!(
        r#"export default {{
  contract_version: 1, root: "src", entry: "routes/index.tsx",
  server: {{ host: "127.0.0.1", port: 3000 }},
  sources: {{ slow: {{ base: "{slow}" }} }},
}};
"#
    );
    let slow_page = format!(
        r#"export default async function Slow() {{
  const said = await (await fetch("{slow}/")).text();
  return <p id="slow">{{said}}</p>;
}}
"#
    );
    let picked = format!(
        r#"import Picker from "../components/Picker";
export default async function Picked() {{
  const rows = [await (await fetch("{slow}/")).text()];
  return <Picker rows={{rows}} />;
}}
"#
    );
    let files: [(&str, &str); 17] = [
        // Nothing to draw it from until a request brings its rows.
        ("src/routes/picked.tsx", &picked),
        (
            "src/components/Picker.tsx",
            r#"import { useState } from "react";
export default function Picker({ rows }) {
  const [text, setText] = useState("");
  return <><input value={text} onChange={(e) => setText(e.target.value)} />{rows.map((row) => <b key={row}>{"row:" + row}</b>)}</>;
}
"#,
        ),
        ("package.json", r#"{ "name": "site", "private": true, "type": "module" }"#),
        ("albedo.config.ts", &config),
        (
            "src/routes/layout.tsx",
            r#"export const metadata = { lang: "en", icons: "/icon.png", openGraph: { siteName: "Site" } };
export default function Layout() { return <main><children /></main>; }
"#,
        ),
        (
            "src/routes/index.tsx",
            r#"import { Image } from "albedo";
import Zoom from "../components/Zoom";
export const metadata = { title: "Home", alternates: { canonical: "https://site.example/", languages: { fr: "https://site.example/fr" } } };
export default function Home() {
  return <><Image src="/team.jpg" alt="Us" width={300} height={200} /><Zoom /></>;
}
"#,
        ),
        (
            "src/components/Zoom.tsx",
            r#"import { useState } from "react";
import { Image } from "albedo";
export default function Zoom() {
  const [big, setBig] = useState(false);
  return <button onClick={() => setBig(!big)}><Image src="/team.jpg" alt="Zoom" width={600} height={400} priority /></button>;
}
"#,
        ),
        (
            "src/routes/pictures/[name].tsx",
            r#"import { Image } from "albedo";
export default function Picture({ params, user }) {
  const src = params.name === "far" ? "https://far.example/a.jpg" : "/" + params.name + ".jpg";
  return <Image src={src} alt={user ? "in" : "out"} width={1200} height={800} sizes="100vw" />;
}
"#,
        ),
        (
            "src/routes/[lang]/index.tsx",
            r#"const words = { fr: "Bonjour", de: "Guten Tag" };
export async function generateMetadata({ params }) { return { lang: params.lang, title: words[params.lang] }; }
export default function Hello({ params, user }) { return <h1 id="hello">{words[params.lang] + (user ? "!" : "")}</h1>; }
"#,
        ),
        (
            "src/routes/search.tsx",
            r#"export async function generateMetadata({ query }) { return { title: "Results for " + query.q }; }
export default function Search(props) { console.log("search drawn"); return <p id="found">{props.query.q.trim() + "|" + (props.query.none ?? "-")}</p>; }
"#,
        ),
        (
            "src/routes/tabs.tsx",
            r#"import { useState } from "react";
export default function Tabs({ query }) {
  const [tab, setTab] = useState(query.tab ?? "one");
  return <button onClick={() => setTab("two")}>{"tab:" + tab}</button>;
}
"#,
        ),
        (
            "src/routes/post.mdx",
            "import Note from \"../components/Note\";\n\n# A post\n\n<Note kind=\"tip\">\n\nWith **bold** text.\n\n</Note>\n",
        ),
        (
            "src/components/Note.tsx",
            r#"export default function Note({ kind, children }) { return <aside className={kind}>{children}</aside>; }
"#,
        ),
        (
            "src/routes/sitemap.xml.ts",
            r#"export function GET(request) {
  const { origin } = new URL(request.url);
  const urls = ["/", "/post"].map((path) => `<url><loc>${origin}${path}</loc></url>`).join("");
  return new Response(`<?xml version="1.0" encoding="UTF-8"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">${urls}</urlset>`, {
    headers: { "content-type": "application/xml", "cache-control": "public, max-age=3600" },
  });
}
"#,
        ),
        ("src/routes/slow/index.tsx", &slow_page),
        (
            "src/routes/slow/loading.tsx",
            "export default function Loading() { return <p id=\"wait\">one moment</p>; }\n",
        ),
        ("public/robots.txt", "User-agent: *\nAllow: /\n"),
    ];
    for (path, source) in files {
        let target = app.join(path);
        fs::create_dir_all(target.parent().expect("parent")).expect("dirs");
        fs::write(target, source).expect("source");
    }
    fs::create_dir_all(app.join("public/fonts")).expect("fonts");
    fs::write(app.join("public/fonts/a.woff2"), b"wOF2").expect("font");
    image::RgbImage::from_fn(1800, 1200, |x, y| {
        image::Rgb([(x % 251) as u8, (y % 241) as u8, (x * y % 239) as u8])
    })
    .save(app.join("public/team.jpg"))
    .expect("picture");
}

#[tokio::test]
async fn a_public_site_has_its_pictures_heads_languages_and_waiting_states() {
    let slow = slow_service().await;
    let home = tempfile::tempdir().expect("home");
    let work = tempfile::tempdir().expect("work");
    let app = work.path();
    write_app(app, &slow);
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
    let log = home.path().join("serve.log");
    let mut server = Server(
        albedo(home.path(), app)
            .args(["serve", ".", "--port", &port.to_string()])
            .stdout(fs::File::create(home.path().join("serve.out")).expect("out"))
            .stderr(fs::File::create(&log).expect("log"))
            .spawn()
            .expect("serve"),
    );
    let origin = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    while client
        .get(format!("{origin}/robots.txt"))
        .send()
        .await
        .is_err()
    {
        assert!(
            server.0.try_wait().expect("status").is_none() && Instant::now() < deadline,
            "{}",
            fs::read_to_string(&log).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let get = |path: &str| {
        let request = client
            .get(format!("{origin}{path}"))
            .header("accept", "text/html,*/*");
        async move {
            let response = request.send().await.expect("answer");
            let status = response.status();
            let kind = response.headers()["content-type"]
                .to_str()
                .expect("type")
                .to_string();
            (status, kind, response.bytes().await.expect("body").to_vec())
        }
    };
    let html = |path: &'static str| {
        let answer = get(path);
        async move { String::from_utf8(answer.await.2).expect("text") }
    };

    // The head: the layout's language, icon and site name, the page's own links.
    let page = html("/").await;
    for part in [
        r#"<html lang="en">"#,
        "<title>Home</title>",
        r#"<link rel="icon" href="/icon.png">"#,
        r#"<link rel="canonical" href="https://site.example/">"#,
        r#"<link rel="alternate" hreflang="fr" href="https://site.example/fr">"#,
        r#"<meta property="og:site_name" content="Site">"#,
    ] {
        assert!(page.contains(part), "no {part} in {page}");
    }

    // Pictures: in a static page, in an island's first markup, and where the
    // address is known only when the page renders.
    let lower = page.to_lowercase();
    assert!(
        lower.contains(r#"srcset="/team.jpg?w=320 1x, /team.jpg?w=640 2x""#),
        "{page}"
    );
    assert!(
        lower.contains(r#"srcset="/team.jpg?w=640 1x, /team.jpg?w=1280 2x""#),
        "{page}"
    );
    assert!(lower.contains(r#"fetchpriority="high""#), "{page}");
    let near = html("/pictures/team").await.to_lowercase();
    assert!(near.contains("/team.jpg?w=2560 2560w"), "{near}");
    let far = html("/pictures/far").await.to_lowercase();
    assert!(
        far.contains("far.example/a.jpg") && !far.contains("srcset"),
        "{far}"
    );

    let (_, _, original) = get("/team.jpg").await;
    let (status, kind, small) = get("/team.jpg?w=320").await;
    assert_eq!((status, kind.as_str()), (StatusCode::OK, "image/jpeg"));
    let read = image::load_from_memory(&small).expect("a picture");
    assert_eq!((read.width(), read.height()), (320, 213));
    assert!(small.len() * 4 < original.len());
    assert_eq!(
        get("/team.jpg?w=321").await.2,
        original,
        "only the listed widths"
    );
    assert_eq!(get("/team.jpg?w=2560").await.2, original, "never larger");

    let (status, kind, _) = get("/fonts/a.woff2").await;
    assert_eq!((status, kind.as_str()), (StatusCode::OK, "font/woff2"));
    let (status, kind, map) = get("/sitemap.xml").await;
    assert_eq!((status, kind.as_str()), (StatusCode::OK, "application/xml"));
    assert!(String::from_utf8_lossy(&map).contains(&format!("<loc>{origin}/post</loc>")));

    // A page per language says which it is in.
    for (path, lang, word) in [("/fr", "fr", "Bonjour"), ("/de", "de", "Guten Tag")] {
        let page = String::from_utf8(get(path).await.2).expect("text");
        assert!(page.contains(&format!(r#"<html lang="{lang}">"#)), "{page}");
        assert!(
            page.contains(word) && page.contains(&format!("<title>{word}</title>")),
            "{page}"
        );
    }

    // The address's query reaches the page, its head and an island's first markup.
    let found = html("/search?q=a+%3Cb%3E&q=second").await;
    assert!(found.contains(">a &lt;b&gt;|-</p>"), "{found}");
    assert!(
        found.contains("<title>Results for a &lt;b&gt;</title>"),
        "{found}"
    );
    for (path, tab) in [("/tabs?tab=three", "tab:three"), ("/tabs", "tab:one")] {
        let page = String::from_utf8(get(path).await.2).expect("text");
        assert!(page.contains(tab), "{page}");
    }

    // An island whose props arrive with the request is drawn from them, and boot
    // does not call it missing.
    let picked = html("/picked").await;
    assert!(picked.contains("row:arrived"), "{picked}");
    let printed = fs::read_to_string(home.path().join("serve.out")).expect("out");
    assert!(!printed.contains("ISLAND"), "{printed}");

    // Boot draws each page once to compile it. What that draw prints is not the
    // operator's to read: the one line here is the one request's, made above.
    let said = fs::read_to_string(&log).expect("log");
    assert_eq!(said.matches("search drawn").count(), 1, "{said}");

    let post = html("/post").await;
    assert!(post.contains("<title>A post</title>"), "{post}");
    for part in [
        r#"<aside class="tip""#,
        ">With <strong",
        ">bold</strong> text.</p></aside>",
    ] {
        assert!(post.contains(part), "no {part} in {post}");
    }

    // The waiting state is on the wire before the page's data has arrived.
    let asked = Instant::now();
    let mut response = client
        .get(format!("{origin}/slow"))
        .header("accept", "text/html")
        .send()
        .await
        .expect("slow");
    let first = response.chunk().await.expect("chunk").expect("bytes");
    let first_at = asked.elapsed();
    let first = String::from_utf8_lossy(&first).to_string();
    assert!(
        first.contains("one moment") && !first.contains("arrived"),
        "{first}"
    );
    assert!(first_at < Duration::from_millis(600), "{first_at:?}");
    let mut rest = String::new();
    while let Some(chunk) = response.chunk().await.expect("chunk") {
        rest.push_str(&String::from_utf8_lossy(&chunk));
    }
    assert!(rest.contains("arrived"), "{rest}");
}
