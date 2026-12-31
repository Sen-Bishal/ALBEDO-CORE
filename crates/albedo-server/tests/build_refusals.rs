//! What `albedo build` refuses rather than ship: a page with a component missing
//! from it, and a click that can never do anything. Both used to build.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct App {
    _work: tempfile::TempDir,
    home: tempfile::TempDir,
    dir: PathBuf,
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

/// A component `body` inside a page, and what `albedo build` says about it.
fn build(component: &str) -> (bool, String) {
    let app = app(&[
        ("src/components/Buy.tsx", component),
        (
            "src/routes/buy.tsx",
            "import Buy from \"../components/Buy\";\n\
             export default function Page() { return <main><Buy name=\"tea\" /></main>; }\n",
        ),
    ]);
    let output = cli(&app).arg("build").output().expect("build");
    (output.status.success(), text(&output))
}

fn refused(component: &str, names: &[&str]) {
    let (built, said) = build(component);
    assert!(!built, "this click can never work:\n{component}\n{said}");
    assert!(said.contains("components/Buy.tsx (Buy)"), "{said}");
    for name in names {
        assert!(said.contains(name), "`{name}` is not named:\n{said}");
    }
}

fn accepted(component: &str) {
    let (built, said) = build(component);
    assert!(built, "this click works:\n{component}\n{said}");
}

/// The build printed that a component was missing from its pages, and exited 0.
#[test]
fn a_page_with_a_component_missing_fails_the_build() {
    let (built, said) = build(
        "const rest = { id: \"x\" };\nexport default function Buy({ name }) { return <b {...rest}>{name}</b>; }\n",
    );
    assert!(!built, "{said}");
    assert!(
        said.contains("MISSING") && said.contains("buy.tsx"),
        "{said}"
    );
}

/// A component a live page gives its props to is only drawn with them. The build
/// tries it without, which says nothing about the page.
#[test]
fn a_component_that_needs_its_props_builds_in_a_live_page() {
    let app = app(&[
        (
            "src/components/Row.tsx",
            "export default function Row({ item }) { return <li>{item.name.first}</li>; }\n",
        ),
        (
            "src/routes/rows.tsx",
            "import { cookies } from \"albedo\";\nimport Row from \"../components/Row\";\n\
             export default function Page() { const c = cookies.get(\"none\"); return <main>{c}{[{ name: { first: \"a\" } }].map((item) => <Row item={item} />)}</main>; }\n",
        ),
    ]);
    let output = cli(&app).arg("build").output().expect("build");
    let said = text(&output);
    assert!(output.status.success(), "{said}");
    assert!(!said.contains("MISSING"), "{said}");
}

const IMPORT: &str = "import { broadcast, useSharedSlot } from \"albedo\";\n";

/// A click that runs on the server has state, imports, module constants and
/// `user`, and nothing the component had while it was drawn. One that read a prop
/// answered 500 and nothing on the page moved.
#[test]
fn a_server_click_that_reads_what_was_drawn_is_refused_by_name() {
    refused(
        &format!("{IMPORT}export default function Buy({{ name }}) {{ const last = useSharedSlot(\"last\"); return <p><button onClick={{() => broadcast(\"last\", () => name)}}>buy</button>{{last}}</p>; }}\n"),
        &["`click`", "`name`"],
    );
    refused(
        &format!("{IMPORT}export default function Buy(props) {{ const last = useSharedSlot(\"last\"); return <p><button onClick={{() => broadcast(\"last\", () => ({{ of: props.name }}))}}>buy</button>{{last}}</p>; }}\n"),
        &["`props`"],
    );
    refused(
        &format!("{IMPORT}export default function Buy({{ name }}) {{ const last = useSharedSlot(\"last\"); const label = name + \"!\"; return <p><button onClick={{async () => {{ await broadcast(\"last\", () => ({{ label }})); }}}}>buy</button>{{last}}</p>; }}\n"),
        &["`label`"],
    );
    refused(
        &format!("{IMPORT}export default function Buy() {{ const last = useSharedSlot(\"last\"); return <p><button onClick={{() => broadcast(\"last\", () => (last || 0) + 1)}}>buy</button>{{last}}</p>; }}\n"),
        &["`last`"],
    );
}

#[test]
fn a_server_click_that_is_never_connected_is_refused() {
    let first = "<button onClick={() => broadcast(\"last\", () => 1)}>one</button>";
    refused(
        &format!("{IMPORT}export default function Buy() {{ const last = useSharedSlot(\"last\"); return <p>{first}{{[\"a\", \"b\"].map((r) => <button onClick={{() => broadcast(\"last\", () => 2)}}>{{r}}</button>)}}{{last}}</p>; }}\n"),
        &["never connected"],
    );
    refused(
        &format!("{IMPORT}export default function Buy({{ name }}) {{ const last = useSharedSlot(\"last\"); return <p>{first}{{name && <button onClick={{() => broadcast(\"last\", () => 2)}}>two</button>}}{{last}}</p>; }}\n"),
        &["never connected"],
    );
}

#[test]
fn a_server_click_that_has_all_it_reads_builds() {
    accepted(&format!("{IMPORT}const STEP = 2;\nfunction more(n) {{ return (n || 0) + STEP; }}\nexport default function Buy({{ name, user }}) {{ const last = useSharedSlot(\"last\"); return <p>{{name}}<button onClick={{() => broadcast(\"last\", (name) => more(name))}}>buy</button><button onClick={{() => {{ const last = user ? 1 : 2; broadcast(\"last\", () => last); }}}}>set</button>{{last}}</p>; }}\n"));
}

/// A browser component keeps its own props: the click runs where they are.
#[test]
fn a_browser_click_reads_its_props() {
    accepted("import { useState } from \"react\";\nexport default function Buy({ name }) { const [n, set] = useState(0); return <button onClick={() => set(n + name.length)}>{name} {n}{[1].map((r) => <i onClick={() => set(r)}>{r}</i>)}</button>; }\n");
}

/// A page of one island and the files beside it.
fn build_with(files: &[(&str, &str)]) -> (bool, String) {
    let output = cli(&app(files)).arg("build").output().expect("build");
    (output.status.success(), text(&output))
}

/// An action looks like a function the browser can call, and is not one.
#[test]
fn an_island_that_calls_an_action_is_refused_by_name() {
    let actions = (
        "src/lib/actions.ts",
        "import { action } from \"albedo\";\nexport const save = action(({ form }) => ({ ok: String(form.n) }));\n",
    );
    let page = |call: &str, from: &str| {
        format!("import {{ useState }} from \"albedo\";\n{from}\nexport default function Page() {{ const [n, setN] = useState(0); return <main><button onClick={{async () => {{ await {call}({{ n }}); setN(n + 1); }}}}>{{n}}</button></main>; }}\n")
    };
    let barrel = (
        "src/lib/index.ts",
        "export { save as store } from \"./actions\";\n",
    );
    for (call, from) in [
        ("save", "import { save } from \"../lib/actions\";"),
        ("put", "import { save as put } from \"../lib/actions\";"),
        ("store", "import { store } from \"../lib\";"),
    ] {
        let (built, said) = build_with(&[
            actions,
            barrel,
            ("src/routes/pay.tsx", page(call, from).as_str()),
        ]);
        assert!(!built, "{from}\n{said}");
        for expected in [
            format!("routes/pay.tsx (Page) uses `{call}`").as_str(),
            "the action `save` of lib/actions.ts",
            "action:NAME",
        ] {
            assert!(said.contains(expected), "no `{expected}` in:\n{said}");
        }
    }
}

/// A form names its action by string, and a local of the same name is no action.
#[test]
fn an_island_that_posts_a_form_to_its_action_builds() {
    let (built, said) = build_with(&[(
        "src/routes/pay.tsx",
        "import { action, useState } from \"albedo\";\nexport const save = action(({ form }) => ({ ok: String(form.n) }));\nexport default function Page() { const [n, setN] = useState(0); return <main><button onClick={() => setN(n + 1)}>{n}</button><form action=\"action:save\" method=\"POST\"><input name=\"n\" /></form></main>; }\n",
    ), (
        "src/routes/own.tsx",
        "import { action, useState } from \"albedo\";\nexport const keep = action(({ form }) => ({ ok: String(form.n) }));\nexport default function Page() { const [n, setN] = useState(0); const keep = () => setN(n + 1); return <main><button onClick={keep}>{n}</button></main>; }\n",
    )]);
    assert!(built, "{said}");
}
