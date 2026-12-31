//! 15.2 · `albedo test`, run the way an author runs it: `albedo init`, write a
//! test, `albedo test`. Every assertion goes through the real binary.
//!
//! Each test names the mutation of the runner it was watched failing against.

#[path = "support/outside_login.rs"]
mod outside_login;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn albedo(home: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_albedo"));
    cmd.current_dir(cwd);
    cmd.env("USERPROFILE", home);
    cmd.env("HOME", home);
    cmd.env("NO_COLOR", "1");
    cmd.env("ALBEDO_NO_TUI", "1");
    cmd
}

fn run(cmd: &mut Command, what: &str) -> (bool, String) {
    let out: Output = cmd.output().unwrap_or_else(|err| panic!("{what}: {err}"));
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

/// `albedo init <name>` in a fresh directory; the app's path.
fn init(home: &Path, work: &Path, name: &str) -> PathBuf {
    let (ok, text) = run(albedo(home, work).args(["init", name]), "albedo init");
    assert!(ok, "albedo init failed\n{text}");
    work.join(name)
}

fn write(app: &Path, relative: &str, contents: &str) {
    let path = app.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

/// The scaffold's own tests pass — and pass again on a second run.
///
/// The second run is the isolation check: `hello.test.tsx` asserts the server
/// does not know the visitor's name and then gives it one, so a run that kept
/// anything the next run reads would fail round two.
#[test]
fn a_new_app_passes_its_own_tests_and_a_run_leaves_nothing_behind() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let app = init(home.path(), work.path(), "app");

    for round in 1..=2 {
        let (ok, text) = run(albedo(home.path(), &app).arg("test"), "albedo test");
        assert!(ok, "round {round}: albedo test failed\n{text}");
        assert!(text.contains("6 passed"), "round {round}\n{text}");
        assert!(!text.contains("failed"), "round {round}\n{text}");
    }

    // Test files are tests, not app: no route, no component.
    let manifest =
        std::fs::read_to_string(app.join(".albedo/dist/render-manifest.v2.json")).unwrap();
    assert!(
        !manifest.contains("hello.test"),
        "a test file was compiled into the app"
    );
}

/// A failing test fails the run, and the output says which and why.
///
/// Watched failing with `toContain` mutated to always pass.
#[test]
fn a_failure_fails_the_run_and_says_why() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let app = init(home.path(), work.path(), "app");
    write(
        &app,
        "src/routes/verdicts.test.tsx",
        r#"import { test, expect, visit } from "albedo/test";

test("holds", () => {
  expect(1 + 1).toBe(2);
});

test("breaks", () => {
  expect(visit("/hello")).toContain("words that are not on the page");
});

test("misnames a field", () => {
  visit("/hello").submit("remember", { nam: "x" });
});
"#,
    );

    let (ok, text) = run(
        albedo(home.path(), &app).args(["test", "--timeout", "5"]),
        "albedo test",
    );
    assert!(!ok, "a run with failures exited 0\n{text}");
    assert!(text.contains("✓ holds"), "{text}");
    assert!(text.contains("✗ breaks"), "{text}");
    assert!(
        text.contains("to contain \"words that are not on the page\""),
        "the failure did not say why\n{text}"
    );
    assert!(text.contains("has no field \"nam\""), "{text}");
    assert!(text.contains("2 failed"), "{text}");
}

/// A test imports what a page can: data from a `.json` file, and a component
/// through the file that gathers them, beside others in its own.
#[test]
fn a_test_imports_data_and_reads_a_file_with_several_exports() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let app = init(home.path(), work.path(), "app");
    write(
        &app,
        "src/data/rows.json",
        r#"[{ "name": "tea" }, { "name": "milk" }]"#,
    );
    write(
        &app,
        "src/components/Rows.tsx",
        r#"import rows from "../data/rows.json";
export const names = rows.map((row) => row.name);
export default function Rows() { return <ul>{names.map((name) => <li>{name}</li>)}</ul>; }
"#,
    );
    write(
        &app,
        "src/components/Rows.test.tsx",
        r#"import { test, expect, render } from "albedo/test";
import rows from "../data/rows.json";
import Rows, { names } from "./Rows";
import * as whole from "./Rows";

test("reads data", () => {
  expect(rows.length).toBe(2);
  expect(names.join()).toBe("tea,milk");
  expect(whole.names.length).toBe(2);
  expect(render(<Rows />)).toContain("milk");
});
"#,
    );
    let (ok, text) = run(albedo(home.path(), &app).arg("test"), "albedo test");
    assert!(ok, "albedo test failed\n{text}");
    assert!(text.contains("7 passed"), "{text}");
}

/// `src/middleware.ts` and `export const auth = "required"` answer a test's
/// `visit()` exactly as they answer a browser — because the request goes
/// through the router `serve` binds.
///
/// Watched failing with `visit()` not following redirects.
#[test]
fn middleware_and_route_gates_answer_a_test_as_they_answer_a_browser() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let app = init(home.path(), work.path(), "app");
    // The scaffold's tests visit /hello anonymously, which this middleware
    // refuses; this test replaces them.
    outside_login::add_to(&app);
    for scaffold_test in ["src/routes/hello.test.tsx", "src/components/Hero.test.tsx"] {
        std::fs::remove_file(app.join(scaffold_test)).unwrap();
    }
    write(
        &app,
        "src/middleware.ts",
        r#"import { next, respond } from "albedo/middleware";

export default function middleware(request, { user }) {
  if (request.path.startsWith("/hello") && !user) {
    return respond("members only", { status: 403 });
  }
  return next();
}
"#,
    );
    write(
        &app,
        "src/routes/members.tsx",
        r#"export const auth = "required";

export default function Members() {
  return <main><h1>the members room</h1></main>;
}
"#,
    );
    write(
        &app,
        "src/routes/name.tsx",
        r#"import { action } from "albedo";
export const keep = action(({ form }) => { cookies.set("kept", form.name); return { redirect: "/name" }; });
export default function Name() {
  return <main><p>{"name:" + (cookies.get("kept") ?? "none")}</p><form action="action:keep" method="POST"><input name="name" /></form></main>;
}
"#,
    );
    write(
        &app,
        "src/routes/access.test.tsx",
        &r#"import { test, expect, visit, visitor } from "albedo/test";

test("the middleware refuses a stranger", () => {
  expect(visit("/hello").status).toBe(403);
});

test("the middleware lets a member through", () => {
  const ada = visitor({ token: "ADA" });
  expect(visit("/hello", { as: ada }).status).toBe(200);
});

test("the route gate sends a stranger to sign in", () => {
  const page = visit("/members");
  expect(page.url.startsWith("/sign-in")).toBe(true);
  expect(page.redirects.length).toBeGreaterThan(0);
  expect(page).not.toContain("the members room");
});

test("a token nobody signed is a stranger's", () => {
  const forged = visitor({ token: "ADA" + "x" });
  expect(visit("/members", { as: forged })).not.toContain("the members room");
});

test("another visitor shares nothing with the first", () => {
  visit("/name").submit("keep", { name: "Ada" });
  expect(visit("/name")).toContain("name:Ada");
  expect(visit("/name", { as: visitor() })).toContain("name:none");
});

test("signed in, the gated page renders", () => {
  const grace = visitor({ token: "GRACE" });
  expect(visit("/members", { as: grace })).toContain("the members room");
});
"#
        .replace("ADA", &outside_login::token("ada", 600))
        .replace("GRACE", &outside_login::token("grace", 600)),
    );

    let (ok, text) = run(albedo(home.path(), &app).arg("test"), "albedo test");
    assert!(ok, "albedo test failed\n{text}");
    assert!(text.contains("6 passed"), "{text}");
}
