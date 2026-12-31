//! A module as a browser may have it: without the bodies of its actions, and
//! without whatever only they used.
//!
//! 🔴 An island's script carried every top-level statement of its file and of the
//! files it imports. A page that holds state and declares the action its own form
//! posts to is an ordinary page, and its script published the action's source, the
//! constants beside it and the server helpers it imports to anyone who asked for
//! the URL. The browser has no `action` either, so that script stopped on its
//! first line and the island never woke up.
//!
//! What stands for an action is a function that says where it runs. A form names
//! its action by string, so nothing on a working page calls it.

use std::collections::HashSet;

use swc_common::{Span, Spanned};
use swc_ecma_ast::{
    CallExpr, Callee, Expr, Ident, ImportSpecifier, Module, ModuleDecl, ModuleExportName,
    ModuleItem, Stmt,
};
use swc_ecma_visit::{Visit, VisitWith};

use super::island_refs::{declare, without_unread, Unit};
use crate::runtime::quickjs_engine::{parse_module_with_fallback, syntax_for_specifier};

/// What a page exports for the server to read. A page's component may use one of
/// its own; otherwise it has no business in a browser.
const PAGE_EXPORTS: [&str; 3] = ["auth", "generateMetadata", "metadata"];

/// `source` as a browser may have it. `page` is the island's own file, whose
/// [`PAGE_EXPORTS`] are the server's; anywhere else they are ordinary names.
///
/// Unchanged when it has nothing of the server's, or does not parse: the compile
/// that follows says what is wrong with it.
#[must_use]
pub fn without_server_code(specifier: &str, source: &str, page: bool) -> String {
    let source = source.trim_start_matches('\u{feff}');
    let told = source.contains("action")
        || (page && PAGE_EXPORTS.iter().any(|name| source.contains(name)));
    if !told {
        return source.to_string();
    }
    let Ok((module, map)) =
        parse_module_with_fallback(specifier, source, syntax_for_specifier(specifier))
    else {
        return source.to_string();
    };
    let start = map.files().first().map_or(0, |file| file.start_pos.0);
    let actions = action_names(&module);
    let mut units: Vec<Unit> = module
        .body
        .iter()
        .filter(|item| !matches!(item, ModuleItem::ModuleDecl(ModuleDecl::Import(_))))
        .map(|item| unit(item, &actions, page))
        .collect();
    if units.iter().all(|unit| unit.island_reads.is_empty()) {
        return source.to_string();
    }
    without_unread(source, &module, start, &mut units)
}

/// What the module calls `action`.
fn action_names(module: &Module) -> HashSet<String> {
    let mut names = HashSet::new();
    for item in &module.body {
        let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item else {
            continue;
        };
        if import.type_only || &*import.src.value != "albedo" {
            continue;
        }
        for specifier in &import.specifiers {
            let ImportSpecifier::Named(named) = specifier else {
                continue;
            };
            let imported = match &named.imported {
                Some(ModuleExportName::Ident(name)) => name.sym.to_string(),
                Some(ModuleExportName::Str(name)) => name.value.to_string(),
                None => named.local.sym.to_string(),
            };
            if imported == "action" {
                names.insert(named.local.sym.to_string());
            }
        }
    }
    names
}

fn unit(item: &ModuleItem, actions: &HashSet<String>, page: bool) -> Unit {
    let mut declared = Unit::default();
    let exported = match item {
        ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(export)) => {
            declare(&export.decl, &|_: &str| None, &mut declared);
            true
        }
        ModuleItem::Stmt(Stmt::Decl(decl)) => {
            declare(decl, &|_: &str| None, &mut declared);
            false
        }
        _ => true,
    };
    let mut split = Split {
        actions,
        browser: HashSet::new(),
        server: HashSet::new(),
        calls: Vec::new(),
    };
    item.visit_with(&mut split);
    // The visit counts what the item declares among what it reads.
    if let ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(_)) | ModuleItem::Stmt(Stmt::Decl(_)) =
        item
    {
        split
            .browser
            .retain(|name| !declared.declares.contains(name) || declared.reads.contains(name));
    }
    let for_the_server = page
        && exported
        && !declared.declares.is_empty()
        && declared
            .declares
            .iter()
            .all(|name| PAGE_EXPORTS.contains(&name.as_str()));
    let mut unit = Unit {
        span: item.span(),
        root: exported,
        ..Unit::default()
    };
    if for_the_server {
        unit.root = false;
        // Named as gone itself, so it goes unless the component reads it.
        unit.island_reads.extend(declared.declares.iter().cloned());
        unit.island_reads.extend(split.browser.iter().cloned());
    }
    unit.reads = split.browser;
    unit.island_reads.extend(split.server);
    unit.swaps = split
        .calls
        .into_iter()
        .map(|span| (span, stand_in(&declared.declares)))
        .collect();
    unit.declares = declared.declares;
    unit
}

/// What a browser finds where an action was.
fn stand_in(declares: &[String]) -> String {
    let name = match declares {
        [name] => format!("`{name}`"),
        _ => "this action".to_string(),
    };
    let says =
        format!("{name} runs on the server: post a form to it, or call an endpoint with `fetch`");
    format!("(() => {{ throw new Error({says:?}); }})")
}

/// Every name an item reads, told apart by whether an action's arguments do.
struct Split<'a> {
    actions: &'a HashSet<String>,
    browser: HashSet<String>,
    server: HashSet<String>,
    calls: Vec<Span>,
}

impl Visit for Split<'_> {
    fn visit_ident(&mut self, ident: &Ident) {
        self.browser.insert(ident.sym.to_string());
    }

    fn visit_call_expr(&mut self, call: &CallExpr) {
        let of_an_action = matches!(&call.callee, Callee::Expr(callee)
            if matches!(&**callee, Expr::Ident(name) if self.actions.contains(&*name.sym)));
        if !of_an_action {
            call.visit_children_with(self);
            return;
        }
        let mut inside = Split {
            actions: self.actions,
            browser: HashSet::new(),
            server: HashSet::new(),
            calls: Vec::new(),
        };
        call.visit_children_with(&mut inside);
        self.server.extend(inside.browser);
        self.server.extend(inside.server);
        self.calls.push(call.span);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r#"import { action, useState } from "albedo";
import { helper, label } from "../lib/server";
import db from "../lib/db";
const KEY = "sk-hard-coded";
const LIMIT = 3;
function sign(text: string) { return KEY + text; }
export const auth = { roles: ["finance"] };
export const metadata = { title: "Pay" };
export async function generateMetadata() { return { title: await db.title() }; }
export const save = action(async ({ form }: { form: any }) => { await db.put(sign(helper(form)), LIMIT); });
export default function Page() { const [n, setN] = useState(LIMIT); return <form action="action:save">{label}{n}</form>; }"#;

    #[test]
    fn an_action_and_what_only_it_used_stay_on_the_server() {
        let out = without_server_code("routes/pay.tsx", PAGE, true);
        for gone in [
            "sk-hard",
            "sign",
            "helper",
            "db",
            "finance",
            "generateMetadata",
            "Pay",
        ] {
            assert!(!out.contains(gone), "`{gone}` is in the browser: {out}");
        }
        for kept in [
            "import { useState } from \"albedo\";",
            "import { label } from \"../lib/server\";",
            "const LIMIT = 3;",
            "<form action=\"action:save\">",
            "`save` runs on the server",
        ] {
            assert!(out.contains(kept), "`{kept}` is missing: {out}");
        }
    }

    #[test]
    fn a_page_export_its_component_reads_stays_and_a_libraries_own_does() {
        let read = "import { useState } from \"albedo\";\nexport const metadata = { title: \"T\" };\nexport default function Page() { useState(0); return <b>{metadata.title}</b>; }";
        assert!(without_server_code("routes/a.tsx", read, true).contains("title: \"T\""));
        let library = "export const metadata = { size: 1 };";
        assert_eq!(without_server_code("lib/a.ts", library, false), library);
    }

    #[test]
    fn an_action_under_another_name_or_inside_a_value_goes_too() {
        let out = without_server_code(
            "lib/actions.ts",
            "import { action as act } from \"albedo\";\nimport { secret } from \"./secret\";\nexport const all = { save: act(async () => secret()) };\nconst drop = act(() => { return \"hidden\"; });\nexport { drop };",
            false,
        );
        assert!(!out.contains("secret") && !out.contains("hidden"), "{out}");
        assert!(
            out.contains("export { drop }") && out.contains("all"),
            "{out}"
        );
    }

    #[test]
    fn a_module_with_nothing_of_the_servers_is_left_as_it_is() {
        let own = "const action = (f) => f;\nexport const go = action(() => 1);";
        assert_eq!(without_server_code("lib/a.ts", own, false), own);
    }
}
