//! A module as the server's page renders see it: every island in it a place to
//! fill, everything else as it was written.
//!
//! A page drawn on each request must not run an island's code, which the island
//! pass draws beside it. What stood in for an island's module was one default
//! export, so a page that imported it by name, or imported anything else the file
//! exports, got `undefined`, and the page came out blank with a 200.
//!
//! The place is the empty placeholder a Tier-A parent's island child gets, and
//! the island pass fills both the same way.
//!
//! Code only the islands use goes with them, their packages included: those are
//! written for a browser, and a page that draws none of it has no reason to load
//! them.

use std::collections::{BTreeMap, HashSet};

use swc_common::{Span, Spanned};
use swc_ecma_ast::{
    Decl, DefaultDecl, ExportSpecifier, Expr, Ident, ImportDecl, ImportSpecifier, Module,
    ModuleDecl, ModuleExportName, ModuleItem, Pat, Stmt,
};
use swc_ecma_visit::{Visit, VisitWith};

use crate::runtime::engine::RuntimeResult;
use crate::runtime::quickjs_engine::{parse_module_with_fallback, syntax_for_specifier};

/// An island of a module: its component's name, and the id of the place it fills.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IslandRef {
    pub component: String,
    pub placeholder_id: String,
}

/// The function that stands for an island. What the page passes is handed on, so
/// the place it draws carries this request's props.
fn placeholder(island: &IslandRef, name: &str) -> String {
    format!(
        "function {name}(props) {{ return globalThis.__albedo_island_placeholder({:?}, props); }}",
        island.placeholder_id
    )
}

/// One top-level item: what it declares, what it reads, and what stands for the
/// islands in it.
#[derive(Default)]
pub(super) struct Unit {
    pub(super) span: Span,
    pub(super) declares: Vec<String>,
    /// Read by the parts that stay.
    pub(super) reads: HashSet<String>,
    /// Read by the islands taken out of it.
    pub(super) island_reads: HashSet<String>,
    /// Stays whether or not anything reads it.
    pub(super) root: bool,
    /// Text in place of a part of it.
    pub(super) swaps: Vec<(Span, String)>,
}

#[derive(Default)]
struct Reads(HashSet<String>);

impl Visit for Reads {
    fn visit_ident(&mut self, ident: &Ident) {
        self.0.insert(ident.sym.to_string());
    }
}

fn reads<T: VisitWith<Reads>>(node: &T) -> HashSet<String> {
    let mut reads = Reads::default();
    node.visit_with(&mut reads);
    reads.0
}

/// `source` with `islands` taken out. `whole` is a module only the islands of
/// which are wanted when it exports nothing else: its top-level code is theirs
/// and goes too. A page's own file is never that.
///
/// # Errors
/// When the source does not parse.
pub fn leave_places_for_islands(
    specifier: &str,
    source: &str,
    islands: &[IslandRef],
    whole: bool,
) -> RuntimeResult<String> {
    let source = source.trim_start_matches('\u{feff}');
    let (module, map) =
        parse_module_with_fallback(specifier, source, syntax_for_specifier(specifier))?;
    let start = map.files().first().map_or(0, |file| file.start_pos.0);

    let mut units = units(&module, islands);
    let exports = exports(&module);
    let default_island = default_island(&module, islands);
    let is_island = |local: &str| islands.iter().any(|island| island.component == local);

    if whole
        && exports.elsewhere == 0
        && exports.own.values().all(|local| match local {
            Some(local) => is_island(local),
            None => default_island.is_some(),
        })
    {
        let mut out = String::new();
        for (index, (exported, local)) in exports.own.iter().enumerate() {
            let Some(island) = (match local {
                Some(local) => islands.iter().find(|island| island.component == *local),
                None => default_island,
            }) else {
                continue;
            };
            let name = format!("__albedo_island_{index}");
            out.push_str(&format!(
                "{}\nexport {{ {name} as {exported} }};\n",
                placeholder(island, &name)
            ));
        }
        return Ok(out);
    }

    Ok(without_unread(source, &module, start, &mut units))
}

/// `source` with every unit's swaps made, and without what only the parts taken
/// out of it read.
pub(super) fn without_unread(
    source: &str,
    module: &Module,
    start: u32,
    units: &mut [Unit],
) -> String {
    // What the module still needs: everything a kept item reads, transitively.
    let live = closure(
        units,
        units
            .iter()
            .filter(|unit| unit.root)
            .flat_map(|unit| unit.reads.iter().cloned())
            .collect(),
    );
    // And what the islands took with them.
    let gone = closure(
        units,
        units
            .iter()
            .flat_map(|unit| unit.island_reads.iter().cloned())
            .collect(),
    );

    let mut swaps: Vec<(Span, String)> = Vec::new();
    for unit in units {
        let unused = !unit.root
            && !unit.declares.is_empty()
            && unit
                .declares
                .iter()
                .all(|name| gone.contains(name) && !live.contains(name));
        if unused {
            swaps.push((unit.span, String::new()));
        } else {
            swaps.append(&mut unit.swaps);
        }
    }
    for item in &module.body {
        if let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item {
            if let Some(text) = without_unused(import, &gone, &live) {
                swaps.push((import.span, text));
            }
        }
    }

    swaps.sort_by_key(|(span, _)| std::cmp::Reverse(span.lo));
    let mut out = source.to_string();
    for (span, text) in swaps {
        let range = (span.lo.0 - start) as usize..(span.hi.0 - start) as usize;
        out.replace_range(range, &text);
    }
    out
}

/// Every name reachable from `names` through the module's own declarations.
fn closure(units: &[Unit], names: HashSet<String>) -> HashSet<String> {
    let mut queue: Vec<String> = names.into_iter().collect();
    let mut found = HashSet::new();
    while let Some(name) = queue.pop() {
        if !found.insert(name.clone()) {
            continue;
        }
        for unit in units.iter().filter(|unit| unit.declares.contains(&name)) {
            queue.extend(unit.reads.iter().cloned());
        }
    }
    found
}

fn units(module: &Module, islands: &[IslandRef]) -> Vec<Unit> {
    let exported: HashSet<String> = exports(module).own.into_values().flatten().collect();
    let default_island = default_island(module, islands);
    let named = |name: &str| islands.iter().find(|island| island.component == name);
    let mut units = Vec::new();
    for item in &module.body {
        let mut unit = Unit {
            span: item.span(),
            ..Unit::default()
        };
        match item {
            ModuleItem::ModuleDecl(ModuleDecl::Import(_)) => continue,
            ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(export)) => {
                unit.root = true;
                declare(&export.decl, &named, &mut unit);
            }
            ModuleItem::Stmt(Stmt::Decl(decl)) => {
                declare(decl, &named, &mut unit);
                unit.root = unit.declares.iter().any(|name| exported.contains(name));
            }
            ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultDecl(export)) => {
                unit.root = true;
                let name = match &export.decl {
                    DefaultDecl::Fn(function) => function.ident.as_ref(),
                    DefaultDecl::Class(class) => class.ident.as_ref(),
                    DefaultDecl::TsInterfaceDecl(_) => None,
                }
                .map(|ident| ident.sym.to_string());
                let island = match &name {
                    Some(name) => named(name),
                    None => default_island,
                };
                match island {
                    Some(island) => {
                        unit.island_reads = reads(&export.decl);
                        let name = name.as_deref().unwrap_or_default();
                        unit.swaps
                            .push((export.decl.span(), placeholder(island, name)));
                    }
                    None => unit.reads = reads(&export.decl),
                }
                unit.declares.extend(name);
            }
            ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultExpr(export)) => {
                unit.root = true;
                match default_island {
                    Some(island) if !matches!(&*export.expr, Expr::Ident(_)) => {
                        unit.island_reads = reads(&export.expr);
                        unit.swaps
                            .push((export.expr.span(), format!("({})", placeholder(island, ""))));
                    }
                    _ => unit.reads = reads(&export.expr),
                }
            }
            other => {
                unit.root = true;
                unit.reads = reads(other);
            }
        }
        units.push(unit);
    }
    units
}

pub(super) fn declare<'a>(
    decl: &Decl,
    named: &impl Fn(&str) -> Option<&'a IslandRef>,
    unit: &mut Unit,
) {
    let one = |unit: &mut Unit, name: &Ident, span, read: HashSet<String>, is_value: bool| {
        unit.declares.push(name.sym.to_string());
        match named(&name.sym) {
            Some(island) => {
                unit.island_reads.extend(read);
                let text = if is_value {
                    format!("({})", placeholder(island, ""))
                } else {
                    placeholder(island, &name.sym)
                };
                unit.swaps.push((span, text));
            }
            None => unit.reads.extend(read),
        }
    };
    match decl {
        Decl::Fn(function) => one(
            unit,
            &function.ident,
            function.function.span,
            reads(&function.function),
            false,
        ),
        Decl::Class(class) => one(
            unit,
            &class.ident,
            class.class.span,
            reads(&class.class),
            false,
        ),
        Decl::Var(var) => {
            for declarator in &var.decls {
                match (&declarator.name, &declarator.init) {
                    (Pat::Ident(name), Some(init)) => {
                        one(unit, &name.id, init.span(), reads(init), true);
                    }
                    _ => {
                        let mut bound = Reads::default();
                        declarator.name.visit_with(&mut bound);
                        unit.reads.extend(reads(declarator));
                        unit.declares.extend(bound.0);
                    }
                }
            }
        }
        other => unit.reads.extend(reads(other)),
    }
}

/// What a module exports of its own (exported name → its name here, `None` for a
/// default without one), and how much it passes on from other files.
#[derive(Default)]
struct Exports {
    own: BTreeMap<String, Option<String>>,
    elsewhere: usize,
}

fn exports(module: &Module) -> Exports {
    let mut out = Exports::default();
    for item in &module.body {
        let ModuleItem::ModuleDecl(decl) = item else {
            continue;
        };
        match decl {
            ModuleDecl::ExportDecl(export) => {
                let mut unit = Unit::default();
                declare(&export.decl, &|_: &str| None, &mut unit);
                for name in unit.declares {
                    out.own.insert(name.clone(), Some(name));
                }
            }
            ModuleDecl::ExportDefaultDecl(export) => {
                let name = match &export.decl {
                    DefaultDecl::Fn(function) => function.ident.as_ref(),
                    DefaultDecl::Class(class) => class.ident.as_ref(),
                    DefaultDecl::TsInterfaceDecl(_) => continue,
                };
                out.own.insert(
                    "default".to_string(),
                    name.map(|ident| ident.sym.to_string()),
                );
            }
            ModuleDecl::ExportDefaultExpr(export) => {
                let name = match &*export.expr {
                    Expr::Ident(ident) => Some(ident.sym.to_string()),
                    _ => None,
                };
                out.own.insert("default".to_string(), name);
            }
            ModuleDecl::ExportNamed(named) if named.type_only => {}
            ModuleDecl::ExportNamed(named) if named.src.is_some() => out.elsewhere += 1,
            ModuleDecl::ExportNamed(named) => {
                for specifier in &named.specifiers {
                    if let ExportSpecifier::Named(one) = specifier {
                        let local = export_name(&one.orig);
                        let exported = one.exported.as_ref().map_or(local.clone(), export_name);
                        if !one.is_type_only {
                            out.own.insert(exported, Some(local));
                        }
                    }
                }
            }
            ModuleDecl::ExportAll(all) if !all.type_only => out.elsewhere += 1,
            _ => {}
        }
    }
    // A single exported component is its file's default too.
    if !out.own.contains_key("default") && out.elsewhere == 0 {
        let names = crate::runtime::implied_default::exported_component_names(&module.body);
        if let Some(name) = crate::runtime::implied_default::implied_default(&names) {
            out.own.insert("default".to_string(), Some(name));
        }
    }
    out
}

fn export_name(name: &ModuleExportName) -> String {
    match name {
        ModuleExportName::Ident(ident) => ident.sym.to_string(),
        ModuleExportName::Str(text) => text.value.to_string(),
    }
}

/// The island that is a default with no name of its own: it goes by its file's.
fn default_island<'a>(module: &Module, islands: &'a [IslandRef]) -> Option<&'a IslandRef> {
    let mut declared = HashSet::new();
    for item in &module.body {
        let decl = match item {
            ModuleItem::Stmt(Stmt::Decl(decl)) => decl,
            ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(export)) => &export.decl,
            ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultDecl(export)) => {
                if let DefaultDecl::Fn(function) = &export.decl {
                    declared.extend(function.ident.iter().map(|ident| ident.sym.to_string()));
                }
                continue;
            }
            _ => continue,
        };
        let mut unit = Unit::default();
        declare(decl, &|_: &str| None, &mut unit);
        declared.extend(unit.declares);
    }
    islands
        .iter()
        .find(|island| !declared.contains(&island.component))
}

/// An import without the names only the islands read, or `None` when it keeps
/// them all.
fn without_unused(
    import: &ImportDecl,
    gone: &HashSet<String>,
    live: &HashSet<String>,
) -> Option<String> {
    let local = |specifier: &ImportSpecifier| {
        match specifier {
            ImportSpecifier::Named(one) => &one.local,
            ImportSpecifier::Default(one) => &one.local,
            ImportSpecifier::Namespace(one) => &one.local,
        }
        .sym
        .to_string()
    };
    let kept: Vec<&ImportSpecifier> = import
        .specifiers
        .iter()
        .filter(|specifier| {
            let name = local(specifier);
            live.contains(&name) || !gone.contains(&name)
        })
        .collect();
    if import.type_only || kept.len() == import.specifiers.len() {
        return None;
    }
    if kept.is_empty() {
        return Some(String::new());
    }
    let mut head = Vec::new();
    let mut names = Vec::new();
    for specifier in kept {
        match specifier {
            ImportSpecifier::Default(one) => head.push(one.local.sym.to_string()),
            ImportSpecifier::Namespace(one) => head.push(format!("* as {}", one.local.sym)),
            ImportSpecifier::Named(one) if one.is_type_only => {}
            ImportSpecifier::Named(one) => names.push(match &one.imported {
                Some(ModuleExportName::Ident(from)) => {
                    format!("{} as {}", from.sym, one.local.sym)
                }
                Some(ModuleExportName::Str(from)) => {
                    format!("{:?} as {}", from.value.to_string(), one.local.sym)
                }
                None => one.local.sym.to_string(),
            }),
        }
    }
    if !names.is_empty() {
        head.push(format!("{{ {} }}", names.join(", ")));
    }
    if head.is_empty() {
        return Some(String::new());
    }
    Some(format!(
        "import {} from {:?};",
        head.join(", "),
        import.src.value.to_string()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn left(source: &str, islands: &[(&str, &str)], whole: bool) -> String {
        let islands: Vec<IslandRef> = islands
            .iter()
            .map(|(component, placeholder_id)| IslandRef {
                component: (*component).to_string(),
                placeholder_id: (*placeholder_id).to_string(),
            })
            .collect();
        leave_places_for_islands("components/Kit.tsx", source, &islands, whole).expect("parses")
    }

    #[test]
    fn a_file_of_islands_exports_a_place_under_each_of_its_names() {
        let out = left(
            r#"import { useState } from "albedo";
import "browser-only";
window.hello = 1;
export function Vote() { const [n, setN] = useState(0); return <b>{n}</b>; }
const Inner = () => <i />;
export { Inner as Mark };
export default Vote;"#,
            &[("Vote", "__c_vote_1"), ("Inner", "__c_inner_2")],
            true,
        );
        assert!(
            !out.contains("useState") && !out.contains("window"),
            "{out}"
        );
        assert!(!out.contains("browser-only"), "{out}");
        for name in ["as Vote }", "as Mark }", "as default }"] {
            assert!(out.contains(name), "no `{name}` in {out}");
        }
        assert_eq!(out.matches("\"__c_vote_1\"").count(), 2, "{out}");
        assert_eq!(out.matches("\"__c_inner_2\"").count(), 1, "{out}");
    }

    #[test]
    fn what_else_the_file_exports_stays_and_what_only_the_island_used_goes() {
        let out = left(
            r#"import { useState } from "albedo";
import Dialog, { Title } from "a-dialog";
import { money } from "./money";
const LABELS = ["a", "b"];
function pick(n) { return LABELS[n]; }
export const LIMIT = 3;
export function Price({ n }) { return <b>{money(n)}<Title /></b>; }
export default function Picker() { const [n] = useState(0); return <Dialog>{pick(n)}<Title /></Dialog>; }"#,
            &[("Picker", "__c_picker_1")],
            true,
        );
        assert!(out.contains("export const LIMIT = 3;"), "{out}");
        assert!(out.contains("<b>{money(n)}<Title /></b>"), "{out}");
        assert!(out.contains("import { Title } from \"a-dialog\";"), "{out}");
        assert!(
            out.contains("export default function Picker(props) { return globalThis"),
            "{out}"
        );
        for gone in ["useState", "Dialog,", "LABELS", "pick("] {
            assert!(!out.contains(gone), "`{gone}` stayed: {out}");
        }
    }

    #[test]
    fn a_page_keeps_its_own_code_around_the_island_it_declares() {
        let out = left(
            r"const Counter = () => <button>0</button>;
export default async function Page() { return <main><Counter /></main>; }",
            &[("Counter", "__c_counter_1")],
            false,
        );
        assert!(
            out.contains("const Counter = (function (props) { return globalThis"),
            "{out}"
        );
        assert!(out.contains("<main><Counter /></main>"), "{out}");
    }

    #[test]
    fn a_default_with_no_name_goes_by_its_file() {
        for source in [
            "export const N = 1;\nexport default () => <b />;",
            "export const N = 1;\nexport default function () { return <b />; }",
        ] {
            let out = left(source, &[("Kit", "__c_kit_1")], true);
            assert!(out.contains("export const N = 1;"), "{out}");
            assert!(out.contains("__c_kit_1") && !out.contains("<b />"), "{out}");
        }
    }
}
