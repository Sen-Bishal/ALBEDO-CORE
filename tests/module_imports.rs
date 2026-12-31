//! Every way one app file can import another, drawn by all three things that
//! link modules: the build's renderer, the per-request renderer, and the bundle
//! an island is sent to the browser as.
//!
//! One table, because they are three implementations of one rule. A page drawn
//! at build and the same page drawn per request used to disagree on most of it:
//! `import { Row }` of a file that also had a default export rendered on one and
//! left the other blank, with status 200.

use dom_render_compiler::runtime::engine::{BootstrapPayload, RuntimeEngine};
use dom_render_compiler::runtime::eval::{render_from_components_dir, ComponentProject};
use dom_render_compiler::runtime::quickjs_engine::{
    compile_client_island_module_with_modules, entry_for_component, QuickJsEngine,
};
use regex::Regex;
use serde_json::json;
use std::collections::HashMap;
use std::path::Path;

struct Case {
    name: &'static str,
    page: &'static str,
    files: &'static [(&'static str, &'static str)],
    html: &'static str,
}

const PAIR: (&str, &str) = (
    "ui/Pair.tsx",
    "export function Row({ n }) { return <i>row {n}</i>; }\n\
     export default function Table() { return <b>table</b>; }",
);
const ONE: (&str, &str) = ("ui/One.tsx", "export function One() { return <i>one</i>; }");

const CASES: &[Case] = &[
    Case {
        name: "a named component beside a default",
        page: r#"import { Row } from "../ui/Pair"; export default () => <main><Row n={1} /></main>;"#,
        files: &[PAIR],
        html: "<main><i>row 1</i></main>",
    },
    Case {
        name: "the only component of a file, by name",
        page: r#"import { One } from "../ui/One"; export default () => <main><One /></main>;"#,
        files: &[ONE],
        html: "<main><i>one</i></main>",
    },
    Case {
        name: "the only component of a file, as its default",
        page: r#"import Any from "../ui/One"; export default () => <main><Any /></main>;"#,
        files: &[ONE],
        html: "<main><i>one</i></main>",
    },
    Case {
        name: "default and named together, one renamed",
        page: r#"import Table, { Row as Line } from "../ui/Pair";
            export default () => <main><Table /><Line n={2} /></main>;"#,
        files: &[PAIR],
        html: "<main><b>table</b><i>row 2</i></main>",
    },
    Case {
        name: "a namespace",
        page: r#"import * as ui from "../ui/Pair";
            export default () => <main><ui.Row n={3} /><ui.default /></main>;"#,
        files: &[PAIR],
        html: "<main><i>row 3</i><b>table</b></main>",
    },
    Case {
        name: "a barrel, in every form",
        page: r#"import { Table, Row, One, kit, version } from "../ui";
            export default () => <main><Table /><Row n={4} /><One /><kit.Row n={5} />{version}</main>;"#,
        files: &[
            PAIR,
            ONE,
            (
                "ui/version.ts",
                "export const version = \"v9\"; export default 1;",
            ),
            (
                "ui/index.ts",
                "export { default as Table, Row } from \"./Pair\";\n\
                 export * from \"./One\";\nexport * from \"./version\";\n\
                 export * as kit from \"./Pair\";",
            ),
        ],
        html: "<main><b>table</b><i>row 4</i><i>one</i><i>row 5</i>v9</main>",
    },
    Case {
        name: "a barrel of a barrel, imported then exported",
        page: r#"import { Line } from "../kit"; export default () => <main><Line n={6} /></main>;"#,
        files: &[
            PAIR,
            (
                "ui/index.ts",
                "import { Row } from \"./Pair\";\nexport { Row as Line };",
            ),
            ("kit/index.ts", "export * from \"../ui\";"),
        ],
        html: "<main><i>row 6</i></main>",
    },
    Case {
        name: "a file's own export wins over what it stars",
        page: r#"import { One } from "../ui"; export default () => <main><One /></main>;"#,
        files: &[
            ONE,
            (
                "ui/index.tsx",
                "export * from \"./One\";\nexport function One() { return <u>mine</u>; }",
            ),
        ],
        html: "<main><u>mine</u></main>",
    },
    Case {
        name: "a file that imports itself",
        page: r#"import Panel from "../ui/Panel"; export default () => <main><Panel /></main>;"#,
        files: &[(
            "ui/Panel.tsx",
            "import { Inner as Child, Late as Later } from \"./Panel\";\n\
             export function Inner() { return <i>inner</i>; }\n\
             export default function Panel() { return <div><Child /><Later /></div>; }\n\
             export const Late = () => <u>late</u>;",
        )],
        html: "<main><div><i>inner</i><u>late</u></div></main>",
    },
    Case {
        name: "a default component another of its file draws",
        page: r#"import { Outer } from "../ui/Both"; export default () => <main><Outer /></main>;"#,
        files: &[(
            "ui/Both.tsx",
            "export default function Leaf() { return <i>leaf</i>; }\n\
             export function Outer() { return <p><Leaf /></p>; }",
        )],
        html: "<main><p><i>leaf</i></p></main>",
    },
    Case {
        name: "a JSON file: its value, its keys, its namespace",
        page: r#"import rows from "../data/rows.json";
            import app, { version } from "../data/app.json";
            import * as whole from "../data/app.json";
            export default () => <main>{rows.map((r) => <i key={r.id}>{r.name}</i>)}{app.title} {version} {whole.title}</main>;"#,
        files: &[
            (
                "data/rows.json",
                "[{\"id\": 1, \"name\": \"a\"}, {\"id\": 2, \"name\": \"b\"}]",
            ),
            ("data/app.json", "{ \"title\": \"T\", \"version\": \"v1\" }"),
        ],
        html: "<main><i>a</i><i>b</i>T v1 T</main>",
    },
    Case {
        name: "a list a module exports as its default",
        page: r#"import rows from "../data/rows"; import { total } from "../data/rows";
            export default () => <main>{rows.map((r) => <i key={r}>{r}</i>)}{total}</main>;"#,
        files: &[(
            "data/rows.js",
            "export const total = 2;\nexport default [\"x\", \"y\"];",
        )],
        html: "<main><i>x</i><i>y</i>2</main>",
    },
];

fn modules_of(case: &Case) -> Vec<(String, String)> {
    let mut modules: Vec<(String, String)> = case
        .files
        .iter()
        .map(|(path, code)| {
            let code = if path.ends_with(".json") {
                dom_render_compiler::json_module::lower(Path::new(path), code).unwrap()
            } else {
                (*code).to_string()
            };
            ((*path).to_string(), code)
        })
        .collect();
    // What a barrel names comes before it, as the server's module order has it.
    modules.sort_by_key(|(path, _)| match path.as_str() {
        "kit/index.ts" => 2,
        path if path.contains("index") => 1,
        _ => 0,
    });
    modules
}

fn engine() -> QuickJsEngine {
    let mut engine = QuickJsEngine::new();
    engine.init(&BootstrapPayload::default()).unwrap();
    engine
}

/// Without the ids each renderer stamps on what it draws.
fn plain(html: &str) -> String {
    Regex::new(r#" data-albedo-[a-z]+="[^"]*"|<!--.*?-->"#)
        .unwrap()
        .replace_all(html, "")
        .into_owned()
}

/// Every case that does not draw what it should, so one run shows them all.
fn check(draw: impl Fn(&Case) -> Result<String, String>) {
    let wrong: Vec<String> = CASES
        .iter()
        .filter_map(|case| {
            let drawn = draw(case).map(|html| plain(&html));
            (drawn.as_deref() != Ok(case.html))
                .then(|| format!("{}\n  want {}\n  got  {drawn:?}", case.name, case.html))
        })
        .collect();
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

#[test]
fn the_build_draws_every_import() {
    check(|case| {
        let dir = tempfile::tempdir().unwrap();
        for (path, code) in case.files.iter().chain(&[("routes/index.tsx", case.page)]) {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, code).unwrap();
        }
        render_from_components_dir(dir.path(), "routes/index.tsx", &json!({}))
            .map_err(|err| format!("{err:#}"))
    });
}

#[test]
fn a_request_draws_every_import() {
    check(|case| {
        let mut engine = engine();
        for (path, code) in modules_of(case) {
            engine
                .load_module(&path, &code)
                .map_err(|err| format!("{path}: {err}"))?;
        }
        engine
            .load_module("routes/index.tsx", case.page)
            .map_err(|err| err.to_string())?;
        engine
            .render_component("routes/index.tsx", "{}")
            .map(|out| out.html)
            .map_err(|err| err.to_string())
    });
}

#[test]
fn an_islands_bundle_holds_every_import() {
    check(|case| {
        let modules: HashMap<String, String> = modules_of(case).into_iter().collect();
        let bundle =
            compile_client_island_module_with_modules("routes/index.tsx", case.page, 7, &modules)
                .map_err(|err| err.to_string())?;
        // The bundle run where it can be drawn: it hands its component over.
        let host = format!(
            "let Island = null;\n\
             globalThis.__albedoClient = {{ registerComponent: function(id, component) {{ Island = component; }} }};\n\
             {bundle}\nexport default function Host() {{ return h(Island, {{}}); }}"
        );
        let mut engine = engine();
        engine
            .load_module("host.js", &host)
            .map_err(|err| err.to_string())?;
        engine
            .render_component("host.js", "{}")
            .map(|out| out.html)
            .map_err(|err| err.to_string())
    });
}

#[test]
fn a_component_that_is_not_its_files_default_is_drawn_by_name() {
    let mut engine = engine();
    engine
        .load_module(
            "a#b/Panel.tsx",
            "function Private() { return <i>private</i>; }\n\
             export function Named() { return <b>named</b>; }\n\
             export default function Panel() { return <p>default</p>; }",
        )
        .unwrap();
    let mut draw = |entry: &str| engine.render_component(entry, "{}").map(|out| out.html);
    assert_eq!(draw("a#b/Panel.tsx").unwrap(), "<p>default</p>");
    let named = |name: &str| entry_for_component("a#b/Panel.tsx", name);
    assert_eq!(draw(&named("Named")).unwrap(), "<b>named</b>");
    assert_eq!(draw(&named("Private")).unwrap(), "<i>private</i>");
    assert_eq!(draw(&named("Panel")).unwrap(), "<p>default</p>");
    let missing = draw(&named("Nobody")).unwrap_err().to_string();
    assert!(missing.contains("Nobody"), "{missing}");
}

/// What ES says is not exported is not drawn, and the error says which name.
#[test]
fn a_name_a_file_does_not_export_is_an_error() {
    for (what, files) in [
        (
            "private",
            &[(
                "ui.tsx",
                "function Vote() { return <i/>; } export const x = 1;",
            )][..],
        ),
        (
            "bound differently by two sources",
            &[
                ("ui.ts", "export * from \"./a\"; export * from \"./b\";"),
                ("a.tsx", "export function Vote() { return <i>a</i>; }"),
                ("b.tsx", "export function Vote() { return <i>b</i>; }"),
            ],
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let page = "import { Vote } from \"./ui\"; export default () => <main><Vote /></main>;";
        for (path, code) in files.iter().chain(&[("page.tsx", page)]) {
            std::fs::write(dir.path().join(path), code).unwrap();
        }
        let error = render_from_components_dir(dir.path(), "page.tsx", &json!({})).unwrap_err();
        assert!(format!("{error:#}").contains("Vote"), "{what}: {error:#}");
    }
}

#[test]
fn a_json_file_that_is_missing_or_broken_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let page = "import rows from \"./rows.json\"; export default () => <main>{rows.length}</main>;";
    std::fs::write(dir.path().join("page.tsx"), page).unwrap();
    let error = || {
        let error = ComponentProject::load_from_dir(dir.path()).err().unwrap();
        format!("{error:#}")
    };
    let missing = error();
    assert!(
        missing.contains("page.tsx") && missing.contains("rows.json"),
        "{missing}"
    );
    std::fs::write(dir.path().join("rows.json"), "[1,").unwrap();
    let broken = error();
    assert!(
        broken.contains("rows.json") && broken.contains("not valid JSON"),
        "{broken}"
    );
}
