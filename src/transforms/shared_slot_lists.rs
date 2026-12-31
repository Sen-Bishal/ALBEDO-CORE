//! B2 · shared-slot list anchor marker — a Tier-B (`QuickJS`) transpile pre-pass.
//!
//! For `{IDENT.map(...)}` where `IDENT` is a `useSharedSlot("topic")` binding,
//! this stamps the enclosing JSX element with `data-albedo-list-slot="topic"`.
//! That turns the list's container into a keyed-list **anchor** the client sink
//! can find at boot and register against the topic's wire slot — so a
//! `broadcast()` to the topic reconciles rows without a reload.
//!
//! Runs BEFORE the JSX→`h` transform, while the tree is still JSX, so the
//! stamped attribute rides through the ordinary attribute path in the `h` shim.
//!
//! Self-contained: it reads the module's own `albedo` import and its
//! `const x = useSharedSlot("t")` declarations, so the transpile caller doesn't
//! have to thread the component-level shared-slot analysis in. It intentionally
//! marks only the *direct* container of a shared-slot `.map()` — the common
//! `<ul>{items.map(...)}</ul>` shape, whose keyed `<li>` children are the rows.
//!
//! # B4 · the scalar half
//!
//! [`mark_shared_slot_scalars`] is the same idea for a **scalar** read: it
//! stamps `<span>{value}</span>` with [`SLOT_ATTR`] so the client can bind a
//! text site that holds the element. Both markers exist because SSR output for
//! a `useSharedSlot` read carries no `data-albedo-id` — there is no node id to
//! bind through, so the topic itself has to be the key. Lists got that seam in
//! B3; scalars did not, which is why a `broadcast()` write to a scalar topic
//! reached the client correctly and then had nowhere to paint.

use std::collections::HashMap;
use swc_common::DUMMY_SP;
use swc_ecma_ast::{
    BinaryOp, CallExpr, Callee, Expr, ExprOrSpread, Id, Ident, IdentName, ImportSpecifier, JSXAttr,
    JSXAttrName, JSXAttrOrSpread, JSXAttrValue, JSXElement, JSXElementChild, JSXElementName,
    JSXExpr, JSXExprContainer, Lit, MemberProp, Module, ModuleDecl, ModuleExportName, ModuleItem,
    Pat, Str, VarDecl, VarDeclKind, VarDeclarator,
};
use swc_ecma_visit::{Visit, VisitMut, VisitMutWith, VisitWith};

/// Attribute a shared-slot list container is stamped with. The value is the
/// **topic**; the client derives the wire slot id with the same FNV-1a hash the
/// broadcast registry uses (`broadcast::{topic}`), so the id never has to travel
/// on the wire.
pub const LIST_SLOT_ATTR: &str = "data-albedo-list-slot";

/// Attribute a **scalar** shared-slot read's holder is stamped with. Same
/// contract as [`LIST_SLOT_ATTR`] — the value is the topic and the client
/// derives the wire slot id with the same FNV-1a hash — but it marks a text
/// binding rather than a keyed-list anchor.
///
/// It exists for exactly the reason the list attribute does. SSR renders
/// `<span>{counter}</span>` with no `data-albedo-id`, so Phase K's
/// `SetTextRef` never fires for it, no binding site is ever registered, and a
/// broadcast `SlotSet` arrives correct and has nowhere to paint — it sits in
/// `pendingSlotValues` forever while a reload (which re-reads the topic during
/// SSR) shows the right value. That asymmetry is what made scalar
/// `useSharedSlot` look like "broadcast is broken".
pub const SLOT_ATTR: &str = "data-albedo-slot";

/// Attribute carrying the path from a scalar anchor's **topic value** to the
/// member the holder actually paints — `data-albedo-slot-path="state"` for
/// `<span>{status.state}</span>`.
///
/// It exists because a topic value is not always a scalar. An APERTURE source
/// answers with whatever JSON the upstream sends, so the useful read is a
/// member of it, and without this the two available shapes were both wrong:
/// `{status}` painted the whole object (live, but a JSON blob in the UI) and
/// `{status.state}` painted the right text and was **not live**, because the
/// marker only ever recognised a bare identifier and so stamped no anchor at
/// all. The author had to pick which half to lose.
///
/// Absent for the bare-identifier case, which is every app written before
/// sources existed — the attribute appears only where a path is actually
/// walked.
///
/// Segments are non-computed member names, i.e. JS identifiers, which cannot
/// contain `.` — so joining them with `.` is unambiguous and the client splits
/// on the same character to get the original segments back.
pub const SLOT_PATH_ATTR: &str = "data-albedo-slot-path";

/// Attribute carrying a row's reconciliation identity, stamped from the
/// author's `key={…}` by the two SSR renderers
/// (`runtime::eval::component::render_attrs` and the `QuickJS` `h` shim).
///
/// Named here, beside the anchor attribute, because the pair is one contract:
/// the anchor says "this element is a keyed list bound to topic T" and the key
/// says "this child is row K of it". The client's
/// `_seedRowsByKey` reads it.
pub const ROW_KEY_ATTR: &str = "data-albedo-key";

/// Stamp every shared-slot list container in `module` with [`LIST_SLOT_ATTR`].
/// A no-op when the module imports no `albedo` `useSharedSlot`, or binds none of
/// its results to a `.map()` inside JSX.
pub fn mark_shared_slot_lists(module: &mut Module) {
    let idents = collect_shared_slot_idents(module);
    if idents.is_empty() {
        return;
    }
    module.visit_mut_with(&mut ListAnchorMarker { idents });
}

/// `local_binding -> topic` for every `const X = useSharedSlot("T")` whose
/// `useSharedSlot` resolves to the `albedo` import.
fn collect_shared_slot_idents(module: &Module) -> HashMap<Id, SlotAnchor> {
    let Some(local_name) = use_shared_slot_local_name(module) else {
        return HashMap::new();
    };
    let mut collector = SlotDeclCollector {
        local_name,
        sources: crate::transforms::shared_slots::source_locals(module),
        out: HashMap::new(),
    };
    module.visit_with(&mut collector);
    collector.out
}

/// The local identifier `useSharedSlot` is imported as from `"albedo"`, if any.
/// Mirrors `transforms::shared_slots`' import-binding rule so a user function
/// merely named `useSharedSlot` from elsewhere is not mistaken for the hook.
fn use_shared_slot_local_name(module: &Module) -> Option<String> {
    for item in &module.body {
        let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item else {
            continue;
        };
        if import.src.value.as_ref() != "albedo" {
            continue;
        }
        for spec in &import.specifiers {
            let ImportSpecifier::Named(named) = spec else {
                continue;
            };
            let imported = match &named.imported {
                Some(ModuleExportName::Ident(i)) => i.sym.to_string(),
                Some(ModuleExportName::Str(s)) => s.value.to_string(),
                None => named.local.sym.to_string(),
            };
            if imported == "useSharedSlot" {
                return Some(named.local.sym.to_string());
            }
        }
    }
    None
}

struct SlotDeclCollector {
    local_name: String,
    /// `local -> export name` for `albedo/sources` imports.
    sources: HashMap<String, String>,
    out: HashMap<Id, SlotAnchor>,
}

impl Visit for SlotDeclCollector {
    fn visit_var_declarator(&mut self, decl: &VarDeclarator) {
        if let (Pat::Ident(name), Some(init)) = (&decl.name, &decl.init) {
            let binding = name.id.sym.to_string();
            if let Some(anchor) = shared_slot_topic(init, &binding, &self.local_name, &self.sources)
            {
                self.out.insert(name.id.to_id(), anchor);
            }
        }
        decl.visit_children_with(self);
    }
}

/// Where a marked element's anchor attribute value comes from.
///
/// A declared source has no topic string at compile time, so the marker cannot
/// write one into the attribute. It writes the *lookup* instead and lets the
/// render evaluate it — `data-albedo-list-slot={__albedo_topic("rows")}` — which
/// produces exactly the same HTML a static topic does, from markup that could
/// not have named it.
///
/// That this stays an attribute holding a plain string is the whole of § 3.3's
/// "zero client change": the browser hashes the stamped string to reach the wire
/// slot, and it neither knows nor cares that the server minted this one a
/// millisecond ago.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SlotAnchor {
    /// A compile-time topic: `useSharedSlot("guestbook")`.
    Literal(String),
    /// APERTURE · one declared external resource, `ops.status(…)`. Carries the
    /// component-local binding name, the key the render seeds `host.topics` under.
    External { binding: String },
}

/// How the marker classifies one `const <binding> = useSharedSlot(<arg>)`.
///
/// Mirrors [`crate::transforms::shared_slots`]' accepted argument forms
/// deliberately: if these two disagreed about what counts as a shared slot, a
/// binding would be extracted (and therefore subscribed) without being stamped,
/// which is a list that goes live on the wire and never paints.
fn shared_slot_topic(
    expr: &Expr,
    binding: &str,
    local_name: &str,
    sources: &HashMap<String, String>,
) -> Option<SlotAnchor> {
    let Expr::Call(CallExpr {
        callee: Callee::Expr(callee),
        args,
        ..
    }) = expr
    else {
        return None;
    };
    let Expr::Ident(id) = callee.as_ref() else {
        return None;
    };
    if id.sym.as_ref() != local_name {
        return None;
    }
    match args.first()?.expr.as_ref() {
        Expr::Lit(Lit::Str(s)) => Some(SlotAnchor::Literal(s.value.to_string())),
        // `ops.status({ … })`, dispatched on the receiver's **import**.
        Expr::Call(inner) => source_receiver(inner, sources).map(|_| SlotAnchor::External {
            binding: binding.to_string(),
        }),
        _ => None,
    }
}

/// The declared **source** behind a `<receiver>.<route>(…)` call, resolved
/// through the module's `albedo/sources` imports so an aliased
/// `import { github as gh }` still yields `github`.
///
/// The method name is not checked, because it is the author's route name and any
/// identifier is legal.
fn source_receiver(call: &CallExpr, sources: &HashMap<String, String>) -> Option<String> {
    let Callee::Expr(callee) = &call.callee else {
        return None;
    };
    let Expr::Member(member) = callee.as_ref() else {
        return None;
    };
    if !matches!(member.prop, MemberProp::Ident(_)) {
        return None;
    }
    let Expr::Ident(receiver) = member.obj.as_ref() else {
        return None;
    };
    sources.get(receiver.sym.as_ref()).cloned()
}

struct ListAnchorMarker {
    idents: HashMap<Id, SlotAnchor>,
}

impl VisitMut for ListAnchorMarker {
    fn visit_mut_jsx_element(&mut self, el: &mut JSXElement) {
        el.visit_mut_children_with(self);

        let anchor = el.children.iter().find_map(|child| {
            let JSXElementChild::JSXExprContainer(container) = child else {
                return None;
            };
            let JSXExpr::Expr(expr) = &container.expr else {
                return None;
            };
            map_over_shared_slot(expr, &self.idents)
        });

        if let Some(anchor) = anchor {
            if !has_attr(el, LIST_SLOT_ATTR) {
                el.opening.attrs.push(list_slot_attr(&anchor));
            }
        }
    }
}

/// Stamp every element holding a **scalar** shared-slot read with [`SLOT_ATTR`].
///
/// The companion to [`mark_shared_slot_lists`]; a no-op when the module imports
/// no `albedo` `useSharedSlot` or binds none of its results into JSX text.
pub fn mark_shared_slot_scalars(module: &mut Module) {
    let idents = collect_shared_slot_idents(module);
    if idents.is_empty() {
        return;
    }
    module.visit_mut_with(&mut ScalarSlotMarker { idents });
}

struct ScalarSlotMarker {
    idents: HashMap<Id, SlotAnchor>,
}

impl VisitMut for ScalarSlotMarker {
    fn visit_mut_jsx_element(&mut self, el: &mut JSXElement) {
        el.visit_mut_children_with(self);

        let Some(site) = sole_shared_slot_read(el, &self.idents) else {
            return;
        };
        // A list container is already the anchor for its topic; stamping it as a
        // scalar text site too would let one `SlotSet` clobber the whole list.
        if has_attr(el, SLOT_ATTR) || has_attr(el, LIST_SLOT_ATTR) {
            return;
        }
        el.opening.attrs.push(slot_attr(&site.anchor));
        let path = site.path.join(".");
        if !path.is_empty() {
            el.opening.attrs.push(slot_path_attr(&path));
        }
        fold_read_through_slot_text(el, &site.root, &path);
    }
}

/// One stamped scalar site: the topic it binds to, the binding the read starts
/// from, and the path from that topic's value to what this holder paints
/// (empty for `{value}` itself).
struct ScalarSite {
    anchor: SlotAnchor,
    root: String,
    path: Vec<String>,
}

/// `Some(site)` when `el`'s **only** meaningful child is a shared-slot read —
/// `{IDENT}` or a non-computed member chain over it, `{IDENT.a.b}`.
///
/// Deliberately narrow in one axis and not the other. Narrow in the same way
/// [`ListAnchorMarker`] is about the element: it marks only the common
/// `<span>{…}</span>` shape, because the client paints by replacing the
/// holder's text, so an element with anything else in it must not be stamped
/// here, or painting would eat the sibling content. `<p>Count: {n}</p>` and two
/// reads in one element are [`mark_shared_slot_texts`]'; one with a nested
/// element stays as the server drew it.
///
/// The member chain is admitted because refusing it did not leave the author
/// with a working alternative, which is what separates it from the shapes
/// above. A topic whose value is an object has no bare-identifier read worth
/// painting — `{status}` is a JSON blob — so the only sensible markup was
/// exactly the one shape that silently lost liveness. The path travels to the
/// client in [`SLOT_PATH_ATTR`]; the anchor is still the topic, because the
/// wire carries topic values and a projection is a client-side read of one.
///
/// Computed access (`{rows[0]}`, `{o[k]}`) stays out: the index would have to
/// be evaluated to be stamped, and a key that changes between renders would
/// leave the attribute describing a projection the page is no longer showing.
///
/// JSX whitespace-only text between children is skipped, so the formatting
/// `<span>\n  {value}\n</span>` counts as a lone read.
fn sole_shared_slot_read(el: &JSXElement, idents: &HashMap<Id, SlotAnchor>) -> Option<ScalarSite> {
    let mut found: Option<ScalarSite> = None;
    for child in &el.children {
        match child {
            JSXElementChild::JSXText(text) => {
                if !text.value.trim().is_empty() {
                    return None;
                }
            }
            JSXElementChild::JSXExprContainer(container) => {
                let JSXExpr::Expr(expr) = &container.expr else {
                    return None;
                };
                let (root, path) = split_member_chain(expr)?;
                let anchor = idents.get(&root.to_id())?.clone();
                if found.is_some() {
                    return None;
                }
                found = Some(ScalarSite {
                    anchor,
                    root: root.sym.to_string(),
                    path,
                });
            }
            _ => return None,
        }
    }
    found
}

/// `IDENT` → `(IDENT, [])`, `IDENT.a.b` → `(IDENT, ["a", "b"])`.
///
/// `None` for anything else, including a computed member anywhere in the chain
/// — one computed link makes the whole path unstampable, not just its own
/// segment.
fn split_member_chain(expr: &Expr) -> Option<(&Ident, Vec<String>)> {
    match expr {
        Expr::Ident(ident) => Some((ident, Vec::new())),
        Expr::Member(member) => {
            let MemberProp::Ident(prop) = &member.prop else {
                return None;
            };
            let (root, mut path) = split_member_chain(member.obj.as_ref())?;
            path.push(prop.sym.to_string());
            Some((root, path))
        }
        _ => None,
    }
}

/// Rewrite the stamped holder's read as `__albedo_slot_text(<binding>, "a.b")`
/// — the binding itself, with the projection handed over as data rather than
/// evaluated in the tree.
///
/// This is the SSR half of the agreement the anchor promises. The client paints
/// a topic value by one rule; the server rendered it by JavaScript's own
/// `String(…)`, and the two only agree for numbers. An object SSR'd as
/// `[object Object]` and then flipped to JSON on the first live update — the
/// page changed shape without the data changing — and an array SSR'd as `123`
/// for `[1,2,3]`.
///
/// **The path is walked by the formatter, not left in the tree, because a
/// member chain over an unresolved topic throws.** `useSharedSlot` answers
/// `null` for a topic the request had no value for — an APERTURE source that
/// has not warmed yet, a partition whose key did not resolve — and `null.state`
/// takes the whole route down with it. Every other unresolved read in this
/// system renders empty and goes live when the value arrives (the shim's own
/// note: *the slot reads null, the page renders, nothing throws*), and folding
/// the walk into the formatter is what buys the member form the same property.
/// It also makes the two sides of the wire run the *same* walk, with the same
/// guard, rather than one in JS syntax and one in a client loop.
///
/// Applied only where an anchor was stamped, because "agreement" is only
/// meaningful where something live paints later. An unstamped read keeps
/// JavaScript's coercion, which is also what every non-shared expression in the
/// tree does.
fn fold_read_through_slot_text(el: &mut JSXElement, root: &str, path: &str) {
    for child in &mut el.children {
        let JSXElementChild::JSXExprContainer(container) = child else {
            continue;
        };
        let JSXExpr::Expr(expr) = &mut container.expr else {
            continue;
        };
        **expr = slot_text_call(root, path);
    }
}

fn slot_attr(anchor: &SlotAnchor) -> JSXAttrOrSpread {
    anchor_attr(SLOT_ATTR, anchor)
}

/// `data-albedo-slot-path="a.b"` — always a compile-time string, unlike the
/// anchor beside it. The path is read off the source text, so it is knowable at
/// build time even when the topic it projects out of is not.
fn slot_path_attr(path: &str) -> JSXAttrOrSpread {
    JSXAttrOrSpread::JSXAttr(JSXAttr {
        span: DUMMY_SP,
        name: JSXAttrName::Ident(IdentName {
            span: DUMMY_SP,
            sym: SLOT_PATH_ATTR.into(),
        }),
        value: Some(JSXAttrValue::Lit(Lit::Str(Str {
            span: DUMMY_SP,
            value: path.into(),
            raw: None,
        }))),
    })
}

/// `name={"value"}`: an expression, so that quotes in it are JavaScript's.
fn text_attr(name: &str, value: &str) -> JSXAttrOrSpread {
    JSXAttrOrSpread::JSXAttr(JSXAttr {
        span: DUMMY_SP,
        name: JSXAttrName::Ident(IdentName {
            span: DUMMY_SP,
            sym: name.into(),
        }),
        value: Some(JSXAttrValue::JSXExprContainer(JSXExprContainer {
            span: DUMMY_SP,
            expr: JSXExpr::Expr(Box::new(Expr::Lit(Lit::Str(Str {
                span: DUMMY_SP,
                value: value.into(),
                raw: None,
            })))),
        })),
    })
}

/// `function(root, "text")`.
fn read_call(function: &str, root: Ident, text: &str) -> Expr {
    let arg = |expr| ExprOrSpread {
        spread: None,
        expr: Box::new(expr),
    };
    Expr::Call(CallExpr {
        span: DUMMY_SP,
        callee: Callee::Expr(Box::new(Expr::Ident(Ident::new_no_ctxt(
            function.into(),
            DUMMY_SP,
        )))),
        args: vec![
            arg(Expr::Ident(root)),
            arg(Expr::Lit(Lit::Str(Str {
                span: DUMMY_SP,
                value: text.into(),
                raw: None,
            }))),
        ],
        type_args: None,
        ctxt: Default::default(),
    })
}

/// Build `<attr>="topic"` or `<attr>={__albedo_topic("binding")}`.
///
/// Both flavours reach the browser as the same attribute holding the same kind
/// of string; the difference is only *when* the string exists. A deferred lookup
/// that resolves to null is dropped by the `h` shim's attribute path rather than
/// stamped as `"null"`, so an unresolvable partition leaves the element with no
/// anchor at all — correctly inert, rather than bound to a topic named "null".
fn anchor_attr(attr: &str, anchor: &SlotAnchor) -> JSXAttrOrSpread {
    let value = match anchor {
        SlotAnchor::Literal(topic) => JSXAttrValue::Lit(Lit::Str(Str {
            span: DUMMY_SP,
            value: topic.as_str().into(),
            raw: None,
        })),
        SlotAnchor::External { binding } => JSXAttrValue::JSXExprContainer(JSXExprContainer {
            span: DUMMY_SP,
            expr: JSXExpr::Expr(Box::new(topic_lookup_call(binding))),
        }),
    };
    JSXAttrOrSpread::JSXAttr(JSXAttr {
        span: DUMMY_SP,
        name: JSXAttrName::Ident(IdentName {
            span: DUMMY_SP,
            sym: attr.into(),
        }),
        value: Some(value),
    })
}

/// `__albedo_topic("<binding>")` — the same global
/// [`crate::transforms::shared_slots`] folds the hook's own argument into, so the
/// anchor and the value it anchors are resolved by one lookup rather than two
/// that could disagree.
fn topic_lookup_call(binding: &str) -> Expr {
    Expr::Call(CallExpr {
        span: DUMMY_SP,
        callee: Callee::Expr(Box::new(Expr::Ident(Ident::new_no_ctxt(
            crate::transforms::shared_slots::TOPIC_LOOKUP_FN.into(),
            DUMMY_SP,
        )))),
        args: vec![ExprOrSpread {
            spread: None,
            expr: Box::new(Expr::Lit(Lit::Str(Str {
                span: DUMMY_SP,
                value: binding.into(),
                raw: None,
            }))),
        }],
        type_args: None,
        ctxt: Default::default(),
    })
}

/// `__albedo_slot_text(<binding>)`, or `__albedo_slot_text(<binding>, "a.b")`
/// for a projection — the engine-side half of the paint rule, named once here
/// and defined once in the `QuickJS` hook prelude.
///
/// The path is a **string literal in the same spelling the attribute carries**,
/// so the text SSR renders and the projection the client walks come from one
/// value; they cannot drift into describing different members.
fn slot_text_call(root: &str, path: &str) -> Expr {
    let mut args = vec![ExprOrSpread {
        spread: None,
        expr: Box::new(Expr::Ident(Ident::new_no_ctxt(root.into(), DUMMY_SP))),
    }];
    if !path.is_empty() {
        args.push(ExprOrSpread {
            spread: None,
            expr: Box::new(Expr::Lit(Lit::Str(Str {
                span: DUMMY_SP,
                value: path.into(),
                raw: None,
            }))),
        });
    }
    Expr::Call(CallExpr {
        span: DUMMY_SP,
        callee: Callee::Expr(Box::new(Expr::Ident(Ident::new_no_ctxt(
            SLOT_TEXT_FN.into(),
            DUMMY_SP,
        )))),
        args,
        type_args: None,
        ctxt: Default::default(),
    })
}

/// Name of the render-side formatter the marker folds a stamped read into.
///
/// Defined in `runtime::quickjs_engine`'s hook prelude; only Tier-B ever sees
/// it, because this pass runs only in that engine's transpile.
pub const SLOT_TEXT_FN: &str = "__albedo_slot_text";

/// Attribute saying how a holder's whole text is made from its topic's value,
/// as JSON: a string is itself, `{"p": "a.b"}` is that member of the value (`""`
/// for the value), and `or` / `nn` is what `||` / `??` gives in its place.
/// `<p>now {n || 0}</p>` carries `["now ",{"or":0,"p":""}]`.
pub const SLOT_FILL_ATTR: &str = "data-albedo-slot-text";

/// The render's half of [`SLOT_FILL_ATTR`], in the `QuickJS` hook prelude. The
/// browser's is `slotFillText` in `assets/albedo-runtime.js`.
pub const SLOT_FILL_FN: &str = "__albedo_slot_fill";

/// Stamp every element whose text is a shared value among other text, or one
/// with a default, with [`SLOT_ATTR`] and [`SLOT_FILL_ATTR`].
///
/// The rest of what [`mark_shared_slot_scalars`] leaves: the browser paints a
/// holder's text whole, so it can only take one it can make again. That is text,
/// members of **one** topic's value, and string or number defaults. Anything
/// else in there (an element, a prop, a second topic, a sum) and the element is
/// left as the server drew it.
///
/// For markup the server draws. A browser component redraws its own.
pub fn mark_shared_slot_texts(module: &mut Module) {
    let idents = collect_shared_slot_idents(module);
    if idents.is_empty() {
        return;
    }
    let mut defaulted = DefaultedReads {
        idents: &idents,
        out: HashMap::new(),
    };
    module.visit_with(&mut defaulted);
    let defaulted = defaulted.out;
    module.visit_mut_with(&mut SlotTextMarker { idents, defaulted });
}

/// `const n = read || 0`, which is also what
/// [`crate::transforms::shared_slots::name_defaulted_slots`] makes of
/// `const n = useSharedSlot("t") || 0`.
struct DefaultedReads<'a> {
    idents: &'a HashMap<Id, SlotAnchor>,
    out: HashMap<Id, SlotRead>,
}

impl Visit for DefaultedReads<'_> {
    fn visit_var_decl(&mut self, decl: &VarDecl) {
        decl.visit_children_with(self);
        if decl.kind != VarDeclKind::Const {
            return;
        }
        for one in &decl.decls {
            let (Pat::Ident(name), Some(init)) = (&one.name, &one.init) else {
                continue;
            };
            let read = slot_read(init, self.idents, &HashMap::new());
            if let Some(read) = read.filter(|read| read.default.is_some()) {
                self.out.insert(name.id.to_id(), read);
            }
        }
    }
}

/// One value in a holder's text.
#[derive(Clone)]
struct SlotRead {
    /// The binding that has the topic's value.
    root: Ident,
    path: String,
    /// `or` or `nn`, and what it gives.
    default: Option<(&'static str, serde_json::Value)>,
}

fn slot_read(
    expr: &Expr,
    idents: &HashMap<Id, SlotAnchor>,
    defaulted: &HashMap<Id, SlotRead>,
) -> Option<SlotRead> {
    match expr {
        Expr::Paren(inner) => slot_read(&inner.expr, idents, defaulted),
        Expr::Bin(bin) => {
            let how = match bin.op {
                BinaryOp::LogicalOr => "or",
                BinaryOp::NullishCoalescing => "nn",
                _ => return None,
            };
            let read = slot_read(&bin.left, idents, &HashMap::new())?;
            if read.default.is_some() {
                return None;
            }
            let value = match bin.right.as_ref() {
                Expr::Lit(Lit::Str(text)) => serde_json::Value::from(text.value.to_string()),
                Expr::Lit(Lit::Num(number)) => serde_json::Value::from(number.value),
                _ => return None,
            };
            Some(SlotRead {
                default: Some((how, value)),
                ..read
            })
        }
        _ => {
            let (root, path) = split_member_chain(expr)?;
            if let Some(read) = defaulted.get(&root.to_id()) {
                return path.is_empty().then(|| read.clone());
            }
            idents.contains_key(&root.to_id()).then(|| SlotRead {
                root: root.clone(),
                path: path.join("."),
                default: None,
            })
        }
    }
}

struct SlotTextMarker {
    idents: HashMap<Id, SlotAnchor>,
    defaulted: HashMap<Id, SlotRead>,
}

impl SlotTextMarker {
    /// The binding `el`'s text reads and the parts of that text, when that is
    /// all there is in it.
    fn parts(&self, el: &JSXElement) -> Option<(Ident, Vec<serde_json::Value>)> {
        let mut root: Option<Ident> = None;
        let mut parts = Vec::new();
        for child in &el.children {
            match child {
                JSXElementChild::JSXText(text) => {
                    let text = jsx_text(&text.value);
                    if !text.is_empty() {
                        parts.push(serde_json::Value::from(text));
                    }
                }
                JSXElementChild::JSXExprContainer(container) => {
                    let expr = match &container.expr {
                        JSXExpr::JSXEmptyExpr(_) => continue,
                        JSXExpr::Expr(expr) => expr,
                    };
                    if let Expr::Lit(Lit::Str(text)) = expr.as_ref() {
                        parts.push(serde_json::Value::from(text.value.to_string()));
                        continue;
                    }
                    let read = slot_read(expr, &self.idents, &self.defaulted)?;
                    if root
                        .as_ref()
                        .is_some_and(|root| root.to_id() != read.root.to_id())
                    {
                        return None;
                    }
                    let mut part = serde_json::Map::new();
                    part.insert("p".to_string(), read.path.into());
                    if let Some((how, value)) = read.default {
                        part.insert(how.to_string(), value);
                    }
                    parts.push(part.into());
                    root = Some(read.root);
                }
                _ => return None,
            }
        }
        root.map(|root| (root, parts))
    }
}

impl VisitMut for SlotTextMarker {
    fn visit_mut_jsx_element(&mut self, el: &mut JSXElement) {
        el.visit_mut_children_with(self);
        // A component decides what its children become, and what these hold is
        // not text on the page.
        let JSXElementName::Ident(tag) = &el.opening.name else {
            return;
        };
        if !tag
            .sym
            .starts_with(|first: char| first.is_ascii_lowercase())
            || matches!(tag.sym.as_ref(), "title" | "textarea" | "script" | "style")
            || has_attr(el, SLOT_ATTR)
            || has_attr(el, LIST_SLOT_ATTR)
        {
            return;
        }
        let Some((root, parts)) = self.parts(el) else {
            return;
        };
        let Some(anchor) = self.idents.get(&root.to_id()) else {
            return;
        };
        let parts = serde_json::Value::from(parts).to_string();
        el.opening.attrs.push(slot_attr(anchor));
        el.opening.attrs.push(text_attr(SLOT_FILL_ATTR, &parts));
        el.children = vec![JSXElementChild::JSXExprContainer(JSXExprContainer {
            span: DUMMY_SP,
            expr: JSXExpr::Expr(Box::new(read_call(SLOT_FILL_FN, root, &parts))),
        })];
    }
}

/// What React makes of the text between tags: lines are trimmed of the spaces
/// around them and joined by one, and blank ones are dropped. A no-break space
/// is not one of those spaces.
fn jsx_text(raw: &str) -> String {
    let lines: Vec<&str> = raw.split('\n').collect();
    let last = lines.len() - 1;
    let mut out = String::new();
    for (at, line) in lines.iter().enumerate() {
        let space = |c: char| matches!(c, ' ' | '\t' | '\r');
        let line = if at == 0 {
            line
        } else {
            line.trim_start_matches(space)
        };
        let line = if at == last {
            line
        } else {
            line.trim_end_matches(space)
        };
        if line.is_empty() {
            continue;
        }
        if at != 0 && !out.is_empty() {
            out.push(' ');
        }
        out.push_str(line);
    }
    out
}

/// The anchor when `expr` is `IDENT.map(...)` and `IDENT` is a shared-slot binding.
fn map_over_shared_slot(expr: &Expr, idents: &HashMap<Id, SlotAnchor>) -> Option<SlotAnchor> {
    let Expr::Call(CallExpr {
        callee: Callee::Expr(callee),
        ..
    }) = expr
    else {
        return None;
    };
    let Expr::Member(member) = callee.as_ref() else {
        return None;
    };
    let MemberProp::Ident(method) = &member.prop else {
        return None;
    };
    if method.sym.as_ref() != "map" {
        return None;
    }
    let Expr::Ident(obj) = member.obj.as_ref() else {
        return None;
    };
    idents.get(&obj.to_id()).cloned()
}

fn has_attr(el: &JSXElement, name: &str) -> bool {
    el.opening.attrs.iter().any(|attr| {
        matches!(
            attr,
            JSXAttrOrSpread::JSXAttr(JSXAttr { name: JSXAttrName::Ident(ident), .. })
                if ident.sym.as_ref() == name
        )
    })
}

fn list_slot_attr(anchor: &SlotAnchor) -> JSXAttrOrSpread {
    anchor_attr(LIST_SLOT_ATTR, anchor)
}

/// The anchor a list or a scalar is painted through.
///
/// If these regress, the page renders correct HTML with no anchor: it looks
/// right on load and never updates again, which is the hardest kind of bug to
/// see.
#[cfg(test)]
mod anchor_tests {
    use super::*;
    use swc_common::{sync::Lrc, FileName, SourceMap};
    use swc_ecma_parser::{Parser, StringInput, Syntax, TsSyntax};

    /// Parse a TSX fragment to the raw swc [`Module`] the pre-pass runs on.
    pub(super) fn parse_tsx(source: &str) -> Module {
        let cm: Lrc<SourceMap> = Default::default();
        let fm = cm.new_source_file(
            FileName::Custom("test.tsx".into()).into(),
            source.to_string(),
        );
        let mut parser = Parser::new(
            Syntax::Typescript(TsSyntax {
                tsx: true,
                ..Default::default()
            }),
            StringInput::from(&*fm),
            None,
        );
        parser.parse_module().expect("tsx parses")
    }

    /// Run both markers and print the module back out. Asserting on emitted
    /// source rather than on the AST is deliberate: what actually has to be true
    /// is that the *attribute* holds the lookup, and an AST assertion can pass
    /// while the attribute ends up somewhere the codegen drops.
    fn marked(source: &str) -> String {
        use swc_ecma_codegen::{text_writer::JsWriter, Config, Emitter};

        let mut module = parse_tsx(source);
        mark_shared_slot_lists(&mut module);
        mark_shared_slot_scalars(&mut module);

        let cm: Lrc<SourceMap> = Default::default();
        let mut buf = Vec::new();
        {
            let writer = JsWriter::new(cm.clone(), "\n", &mut buf, None);
            let mut emitter = Emitter {
                cfg: Config::default(),
                cm: cm.clone(),
                comments: None,
                wr: writer,
            };
            emitter.emit_module(&module).expect("module emits");
        }
        String::from_utf8(buf).expect("emitted source is UTF-8")
    }

    /// The static form is the one every app in existence takes. It must still
    /// emit a plain string literal — no lookup, no behaviour change, byte-stable
    /// output. PRISM § 9.
    #[test]
    fn a_static_topic_still_stamps_a_literal() {
        let out = marked(
            r#"
            import { useSharedSlot } from "albedo";
            export default function Guestbook() {
                const entries = useSharedSlot("guestbook");
                return <ul>{entries.map(e => <li key={e.id}>{e.message}</li>)}</ul>;
            }
            "#,
        );
        assert!(out.contains(r#"data-albedo-list-slot="guestbook""#));
        assert!(!out.contains("__albedo_topic"));
    }

    /// APERTURE · **the browser-proof regression.** A declared source read is a
    /// third accepted argument form, and this marker knew only two — so the
    /// binding was extracted, subscribed, warmed and pushed, and the value
    /// landed on a page with nowhere to paint it. SSR showed the first value
    /// forever while the wire carried every update.
    ///
    /// Every unit and integration test for A1 passed throughout, because each
    /// tested one stage and this is a disagreement *between* stages — exactly
    /// the hazard `shared_slot_topic`'s own doc comment names: *"if these two
    /// disagreed about what counts as a shared slot, a binding would be
    /// extracted (and therefore subscribed) without being stamped."* It was
    /// written about lists and came true about scalars.
    #[test]
    fn a_declared_source_read_is_anchored_by_a_render_time_lookup() {
        let out = marked(
            r#"
            import { useSharedSlot } from "albedo";
            import { ops } from "albedo/sources";
            export default function Ops() {
                const status = useSharedSlot(ops.status());
                return <span>{status}</span>;
            }
            "#,
        );
        assert!(
            out.contains("data-albedo-slot") && out.contains("__albedo_topic(\"status\")"),
            "a source topic is minted per request, so the anchor carries the \
             lookup exactly as a partition's does; got {out}"
        );
    }

    /// The dispatch is on the receiver's **import**, not the method name — so a
    /// route may be called anything, including `where`.
    #[test]
    fn a_source_route_named_where_is_still_a_source() {
        let out = marked(
            r#"
            import { useSharedSlot } from "albedo";
            import { legacy as api } from "albedo/sources";
            export default function W() {
                const rows = useSharedSlot(api.where({ q: "x" }));
                return <span>{rows}</span>;
            }
            "#,
        );
        assert!(out.contains("__albedo_topic(\"rows\")"), "got {out}");
    }

    /// A member read over a shared slot is the **only** sensible markup for an
    /// object-valued topic — and until this landed it was the one shape that
    /// silently lost liveness. `{status}` painted the whole body as JSON;
    /// `{status.state}` painted the right text and was never stamped, so no
    /// paint site existed and every update went to a page that ignored it. The
    /// author had to choose between live-but-wrong and right-but-static.
    #[test]
    fn a_member_read_over_a_shared_slot_is_anchored_and_carries_its_path() {
        let out = marked(
            r#"
            import { useSharedSlot } from "albedo";
            import { ops } from "albedo/sources";
            export default function Ops() {
                const status = useSharedSlot(ops.status());
                return <span>{status.state}</span>;
            }
            "#,
        );
        assert!(
            out.contains("__albedo_topic(\"status\")"),
            "anchored; got {out}"
        );
        assert!(
            out.contains(r#"data-albedo-slot-path="state""#),
            "the anchor is the topic; the path says which member of it this \
             holder shows; got {out}"
        );
    }

    /// A nested chain joins with `.`, which is unambiguous because every
    /// segment is a JS identifier.
    #[test]
    fn a_nested_member_chain_joins_its_segments() {
        let out = marked(
            r#"
            import { useSharedSlot } from "albedo";
            import { ops } from "albedo/sources";
            export default function Ops() {
                const s = useSharedSlot(ops.status());
                return <span>{s.build.commit}</span>;
            }
            "#,
        );
        assert!(
            out.contains(r#"data-albedo-slot-path="build.commit""#),
            "got {out}"
        );
    }

    /// A bare read carries no path attribute at all — every app written before
    /// sources existed emits byte-identical markup but for the text fold.
    #[test]
    fn a_bare_read_stamps_no_path() {
        let out = marked(
            r#"
            import { useSharedSlot } from "albedo";
            export default function C() {
                const count = useSharedSlot("lobby:counter");
                return <span>{count}</span>;
            }
            "#,
        );
        assert!(
            out.contains(r#"data-albedo-slot="lobby:counter""#),
            "got {out}"
        );
        assert!(!out.contains("data-albedo-slot-path"), "got {out}");
    }

    /// Computed access is refused: the index would have to be evaluated to be
    /// stamped, and one that changes between renders would leave the attribute
    /// describing a projection the page is no longer showing.
    #[test]
    fn a_computed_member_is_not_anchored() {
        let out = marked(
            r#"
            import { useSharedSlot } from "albedo";
            import { ops } from "albedo/sources";
            export default function Ops() {
                const rows = useSharedSlot(ops.list());
                return <span>{rows[0]}</span>;
            }
            "#,
        );
        assert!(!out.contains("data-albedo-slot"), "got {out}");
    }

    /// A member chain over something that is **not** a shared slot is ordinary
    /// JSX — `props.title` must not become a live binding on a topic named
    /// "props".
    #[test]
    fn a_member_read_over_a_non_slot_binding_is_untouched() {
        let out = marked(
            r#"
            import { useSharedSlot } from "albedo";
            export default function C({ props }) {
                const count = useSharedSlot("t");
                return <div><span>{props.title}</span><b>{count}</b></div>;
            }
            "#,
        );
        assert!(!out.contains("data-albedo-slot-path"), "got {out}");
        assert!(
            out.contains(r#"data-albedo-slot="t""#),
            "the real read still anchors; got {out}"
        );
    }

    /// The stamped read is folded through the render-side formatter, so SSR
    /// writes the same text a later `SlotSet` writes over it. Unstamped
    /// expressions keep JavaScript's own coercion.
    #[test]
    fn a_stamped_read_is_folded_through_the_slot_text_formatter() {
        let out = marked(
            r#"
            import { useSharedSlot } from "albedo";
            export default function C({ other }) {
                const v = useSharedSlot("t");
                return <div><span>{v}</span><p>x {other}</p></div>;
            }
            "#,
        );
        assert!(out.contains("__albedo_slot_text(v)"), "got {out}");
        assert!(!out.contains("__albedo_slot_text(other)"), "got {out}");
    }

    /// The projection travels as an ARGUMENT, not as `status.state` left in the
    /// tree — a member chain over an unresolved topic (`null.state`) throws and
    /// takes the route down, and an unresolved topic is the ordinary state of a
    /// source that has not warmed yet.
    #[test]
    fn a_member_read_hands_its_path_to_the_formatter_rather_than_walking_it_inline() {
        let out = marked(
            r#"
            import { useSharedSlot } from "albedo";
            import { ops } from "albedo/sources";
            export default function Ops() {
                const status = useSharedSlot(ops.status());
                return <span>{status.build.commit}</span>;
            }
            "#,
        );
        assert!(
            out.contains(r#"__albedo_slot_text(status, "build.commit")"#),
            "got {out}"
        );
        assert!(!out.contains("status.build.commit"), "got {out}");
    }
}

/// B4 · the scalar marker — `<span>{sharedSlot}</span>` → `data-albedo-slot`.
#[cfg(test)]
mod scalar_marker_tests {
    use super::anchor_tests::parse_tsx;
    use super::*;

    /// Collect every topic stamped under `attr`, so a test can assert on the
    /// marker's output without rendering.
    fn stamped(source: &str, attr: &'static str) -> Vec<String> {
        let mut module = parse_tsx(source);
        mark_shared_slot_lists(&mut module);
        mark_shared_slot_scalars(&mut module);

        struct Collect {
            attr: &'static str,
            out: Vec<String>,
        }
        impl Visit for Collect {
            fn visit_jsx_element(&mut self, el: &JSXElement) {
                for a in &el.opening.attrs {
                    let JSXAttrOrSpread::JSXAttr(a) = a else {
                        continue;
                    };
                    let JSXAttrName::Ident(name) = &a.name else {
                        continue;
                    };
                    if name.sym.as_ref() != self.attr {
                        continue;
                    }
                    if let Some(JSXAttrValue::Lit(Lit::Str(s))) = &a.value {
                        self.out.push(s.value.to_string());
                    }
                }
                el.visit_children_with(self);
            }
        }
        let mut c = Collect {
            attr,
            out: Vec::new(),
        };
        module.visit_with(&mut c);
        c.out
    }

    const IMPORT: &str = "import { useSharedSlot } from \"albedo\";";

    /// The shape the retired `/chat` route rendered, and the one that never
    /// painted live: a lone scalar read in its own holder.
    #[test]
    fn a_lone_scalar_read_is_stamped_with_its_topic() {
        let src = format!(
            "{IMPORT} export default function L() {{ \
             const counter = useSharedSlot(\"lobby:counter\"); \
             return <span className=\"v\">{{counter}}</span>; }}"
        );
        assert_eq!(stamped(&src, SLOT_ATTR), vec!["lobby:counter"]);
    }

    /// JSX indentation must not defeat the marker — whitespace-only text
    /// between children is not "other content".
    #[test]
    fn formatting_whitespace_still_counts_as_a_lone_read() {
        let src = format!(
            "{IMPORT} export default function L() {{ \
             const n = useSharedSlot(\"t\"); \
             return <span>\n  {{n}}\n</span>; }}"
        );
        assert_eq!(stamped(&src, SLOT_ATTR), vec!["t"]);
    }

    /// The client paints by replacing the holder's text, so a holder with
    /// sibling content must NOT be stamped — painting it would eat the label.
    /// This shape stays server-rendered rather than getting a binding that
    /// corrupts the DOM.
    #[test]
    fn a_read_with_sibling_text_is_left_alone() {
        let src = format!(
            "{IMPORT} export default function L() {{ \
             const n = useSharedSlot(\"t\"); \
             return <p>Count: {{n}}</p>; }}"
        );
        assert!(stamped(&src, SLOT_ATTR).is_empty());
    }

    /// Two reads in one holder have no single text node to own — refused for
    /// the same reason.
    #[test]
    fn two_reads_in_one_holder_are_left_alone() {
        let src = format!(
            "{IMPORT} export default function L() {{ \
             const a = useSharedSlot(\"a\"); const b = useSharedSlot(\"b\"); \
             return <span>{{a}}{{b}}</span>; }}"
        );
        assert!(stamped(&src, SLOT_ATTR).is_empty());
    }

    /// A list container is already the keyed anchor for its topic. Stamping it
    /// as a scalar text site too would let one `SlotSet` clobber every row.
    #[test]
    fn a_list_container_is_not_also_stamped_as_a_scalar() {
        let src = format!(
            "{IMPORT} export default function L() {{ \
             const items = useSharedSlot(\"guestbook\"); \
             return <ul>{{items.map((i) => <li key={{i.id}}>{{i.body}}</li>)}}</ul>; }}"
        );
        assert_eq!(stamped(&src, LIST_SLOT_ATTR), vec!["guestbook"]);
        assert!(
            stamped(&src, SLOT_ATTR).is_empty(),
            "the <ul> must carry the list attr only"
        );
    }

    /// A row's `{i.body}` is a member expression on the map param, not a slot
    /// binding — the marker must not mistake rows for scalar reads.
    #[test]
    fn a_row_member_read_is_not_a_scalar_slot() {
        let src = format!(
            "{IMPORT} export default function L() {{ \
             const items = useSharedSlot(\"t\"); \
             return <ul>{{items.map((i) => <li key={{i.id}}><span>{{i.body}}</span></li>)}}</ul>; }}"
        );
        assert!(stamped(&src, SLOT_ATTR).is_empty());
    }

    /// Same import discipline as the list marker: a user function that merely
    /// shares the name is not the hook.
    #[test]
    #[allow(non_snake_case, reason = "names the JS hook it tests")]
    fn a_useSharedSlot_not_imported_from_albedo_is_ignored() {
        let src = "import { useSharedSlot } from \"./mine\"; \
             export default function L() { \
             const n = useSharedSlot(\"t\"); return <span>{n}</span>; }";
        assert!(stamped(src, SLOT_ATTR).is_empty());
    }

    /// An ordinary local is not a slot read.
    #[test]
    fn a_plain_local_is_not_stamped() {
        let src = format!(
            "{IMPORT} export default function L() {{ \
             const n = 1; return <span>{{n}}</span>; }}"
        );
        assert!(stamped(&src, SLOT_ATTR).is_empty());
    }
}
