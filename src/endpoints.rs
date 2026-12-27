//! API endpoints: a `.ts` or `.js` file under `src/routes/` that exports functions
//! named after HTTP methods.
//!
//! ```ts
//! // src/routes/api/notes/[id].ts  →  /api/notes/:id
//! export async function GET(request: Request, { params, user }) {
//!   return Response.json({ id: params.id });
//! }
//! ```
//!
//! The URL comes from the file, by the rule pages follow. What makes a file an
//! endpoint is what it exports, so the question is asked of the source and answered
//! in one place, here: the route discovery, the component scan and the server all
//! read [`exported_methods`].
//!
//! The function runs as a middleware does — an ordinary module on a pooled engine,
//! with `fetch`, `cookies` and `accessToken()` — and answers with a `Response`.

use crate::manifest::schema::RouteAuth;
use crate::routing::ROUTES_DIRNAME;
use crate::runtime::compiled::CompiledProject;
use std::path::Path;
use swc_ecma_ast::{
    Decl, ExportSpecifier, Module, ModuleDecl, ModuleExportName, ModuleItem, ObjectPatProp, Pat,
};

/// The exports that make a file an endpoint, and the methods they answer.
pub const METHODS: [&str; 7] = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];

/// One endpoint, as the build found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointDecl {
    /// The file, relative to the project root: `routes/api/notes/[id].ts`.
    pub module: String,
    /// Its URL pattern: `/api/notes/[id]`.
    pub url_path: String,
    /// The methods it exports, in [`METHODS`] order.
    pub methods: Vec<&'static str>,
    /// `export const auth`, applied before the function runs.
    pub auth: RouteAuth,
}

/// The methods a file under `routes/` answers. Empty when it is not an endpoint: a
/// page, a helper, or a file that does not parse, which the module loader reports.
///
/// # Errors
/// The file is a page and an endpoint at once.
pub fn exported_methods(path: &Path, source: &str) -> Result<Vec<&'static str>, String> {
    let is_script = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext, "ts" | "js"));
    // Most files name no method, and are not parsed for it.
    if !is_script || !METHODS.iter().any(|method| source.contains(method)) {
        return Ok(Vec::new());
    }
    let Ok(module) = crate::runtime::eval::expr::parse_source(source, path) else {
        return Ok(Vec::new());
    };
    let (names, has_default) = exported_names(&module);
    let methods: Vec<&'static str> = METHODS
        .into_iter()
        .filter(|method| names.iter().any(|name| name == method))
        .collect();
    if has_default && !methods.is_empty() {
        return Err(format!(
            "it exports a page (`export default`) and an endpoint ({}); a file is one or the other",
            methods.join(", ")
        ));
    }
    Ok(methods)
}

/// Whether `file` is an endpoint of the project rooted at `root`. For a scan that
/// walks the disk; an unreadable file is not one.
#[must_use]
pub fn is_endpoint_file(root: &Path, file: &Path) -> bool {
    file.starts_with(root.join(ROUTES_DIRNAME))
        && std::fs::read_to_string(file).is_ok_and(|source| {
            exported_methods(file, &source).is_ok_and(|found| !found.is_empty())
        })
}

fn exported_names(module: &Module) -> (Vec<String>, bool) {
    let mut names = Vec::new();
    let mut has_default = false;
    for item in &module.body {
        let ModuleItem::ModuleDecl(decl) = item else {
            continue;
        };
        match decl {
            ModuleDecl::ExportDefaultDecl(_) | ModuleDecl::ExportDefaultExpr(_) => {
                has_default = true;
            }
            ModuleDecl::ExportDecl(export) => match &export.decl {
                Decl::Fn(function) => names.push(function.ident.sym.to_string()),
                Decl::Var(var) => {
                    for declared in &var.decls {
                        bound_names(&declared.name, &mut names);
                    }
                }
                _ => {}
            },
            ModuleDecl::ExportNamed(export) if !export.type_only => {
                for specifier in &export.specifiers {
                    let ExportSpecifier::Named(named) = specifier else {
                        continue;
                    };
                    let name = match named.exported.as_ref().unwrap_or(&named.orig) {
                        ModuleExportName::Ident(ident) => ident.sym.to_string(),
                        ModuleExportName::Str(text) => text.value.to_string(),
                    };
                    has_default |= name == "default";
                    names.push(name);
                }
            }
            _ => {}
        }
    }
    (names, has_default)
}

/// The names `export const { GET, POST } = handlers(…)` exports.
fn bound_names(pattern: &Pat, names: &mut Vec<String>) {
    match pattern {
        Pat::Ident(ident) => names.push(ident.id.sym.to_string()),
        Pat::Object(object) => {
            for prop in &object.props {
                match prop {
                    ObjectPatProp::Assign(assign) => names.push(assign.key.sym.to_string()),
                    ObjectPatProp::KeyValue(pair) => bound_names(&pair.value, names),
                    ObjectPatProp::Rest(_) => {}
                }
            }
        }
        _ => {}
    }
}

/// Every endpoint of a loaded project, sorted by file.
///
/// # Errors
/// Every problem found, each naming its file.
pub fn declarations(project: &CompiledProject) -> Result<Vec<EndpointDecl>, Vec<String>> {
    let prefix = format!("{ROUTES_DIRNAME}/");
    let mut modules: Vec<&String> = project
        .modules()
        .keys()
        .filter(|spec| spec.starts_with(&prefix))
        .collect();
    modules.sort();

    let mut found = Vec::new();
    let mut problems = Vec::new();
    for spec in modules {
        let relative = Path::new(&spec[prefix.len()..]);
        let Some(source) = project.project().module_source(spec) else {
            continue;
        };
        let methods = match exported_methods(relative, source) {
            Ok(methods) if methods.is_empty() => continue,
            Ok(methods) => methods,
            Err(why) => {
                problems.push(format!("{spec}: {why}"));
                continue;
            }
        };
        // `_helpers.ts` is private, as it is for pages.
        let Some(url_path) = crate::routing::file_path_to_url(relative) else {
            continue;
        };
        if let Err(why) = crate::middleware::module_graph(project, spec) {
            problems.push(why);
        }
        let auth = project
            .module(spec)
            .and_then(|module| {
                module
                    .module_constants
                    .iter()
                    .find(|(name, _)| name == "auth")
            })
            .map_or(Ok(RouteAuth::Public), |(_, expr)| {
                crate::manifest::metadata::auth_from_const_expr(expr)
            });
        match auth {
            Ok(auth) => found.push(EndpointDecl {
                module: spec.clone(),
                url_path,
                methods,
                auth,
            }),
            Err(why) => problems.push(format!("{spec}: {why}")),
        }
    }
    if problems.is_empty() {
        Ok(found)
    } else {
        Err(problems)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn methods(path: &str, source: &str) -> Vec<&'static str> {
        exported_methods(Path::new(path), source).expect("one or the other")
    }

    #[test]
    fn a_file_is_an_endpoint_by_what_it_exports() {
        for (source, expected) in [
            ("export async function GET() {}", vec!["GET"]),
            (
                "export const POST = async () => {}; export function GET() {}",
                vec!["GET", "POST"],
            ),
            (
                "export const { GET, POST: PUT } = make();",
                vec!["GET", "PUT"],
            ),
            (
                "const h = () => {}; export { h as GET, h as DELETE };",
                vec!["GET", "DELETE"],
            ),
            ("export { GET } from './shared';", vec!["GET"]),
            ("function GET() {} export const TARGET = 1;", vec![]),
            ("export type GET = string;", vec![]),
            ("export default function Page() { return 'GET'; }", vec![]),
            ("export function GET( {", vec![]),
        ] {
            assert_eq!(methods("api/a.ts", source), expected, "{source}");
        }
        // A `.tsx` file is a page, whatever it exports.
        assert_eq!(
            methods("a.tsx", "export function GET() {}"),
            Vec::<&str>::new()
        );
        let both = "export function GET() {} export default function Page() {}";
        assert!(exported_methods(Path::new("a.ts"), both)
            .unwrap_err()
            .contains("GET"));
    }

    #[test]
    fn endpoints_are_found_apart_from_pages_and_take_their_url_and_gate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("src");
        for (path, body) in [
            (
                "routes/index.tsx",
                "export default function Home() { return <p>home</p>; }",
            ),
            (
                "routes/api/notes/[id].ts",
                "import { one } from '../../../lib/notes'; export const auth = 'required'; \
                 export function GET() { return one(); }",
            ),
            ("routes/api/_shared.ts", "export function GET() {}"),
            ("routes/api/x.test.ts", "export function GET() {}"),
            (
                "lib/notes.ts",
                "export function one() { return Response.json(1); }",
            ),
        ] {
            let file = src.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, body).unwrap();
        }
        let project = CompiledProject::load_from_dir(&src).expect("loads");
        let expected = EndpointDecl {
            module: "routes/api/notes/[id].ts".to_string(),
            url_path: "/api/notes/[id]".to_string(),
            methods: vec!["GET"],
            auth: RouteAuth::Required,
        };
        assert_eq!(declarations(&project), Ok(vec![expected]));

        let discovery = crate::routing::discover_routes(&src.join("routes")).expect("discovers");
        let pages: Vec<_> = discovery
            .routes
            .iter()
            .map(|r| r.url_path.as_str())
            .collect();
        assert_eq!(pages, ["/"]);

        // The same URL twice is refused, whichever kind each file is.
        std::fs::write(
            src.join("routes/api/notes/[id].tsx"),
            "export default function Note() { return <p>note</p>; }",
        )
        .unwrap();
        let clash = crate::routing::discover_routes(&src.join("routes")).unwrap_err();
        assert!(
            clash
                .to_string()
                .contains("duplicate route '/api/notes/[id]'"),
            "{clash}"
        );
    }
}
