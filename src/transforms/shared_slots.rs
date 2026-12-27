//! Phase O.2 · `useSharedSlot` extractor.
//!
//! Walks a parsed component body and surfaces every call to
//! `useSharedSlot<T>("topic")`. Returns one [`SharedSlotBinding`]
//! per call in source order, mirroring the structural contract the
//! Phase K [`crate::transforms::hooks`] extractor established.
//!
//! ## Surface
//!
//! ```tsx
//! const messages = useSharedSlot<Message[]>("chat:room-42");               // a literal topic
//! const repo     = useSharedSlot(github.repo({ name: params.name }));      // a declared source
//! ```
//!
//! Either may be followed by a default, `useSharedSlot("rows") || []`: a topic
//! nothing has written reads as `null`. See [`name_defaulted_slots`].
//!
//! The second reads a source imported from `albedo/sources`, the
//! compiler-generated binding module. The call is a **compile-time marker, not a
//! runtime call**: the extractor lowers it to [`TopicSpec::Source`] and the topic
//! identity is minted from its arguments at resolve time.
//!
//! Unlike `useState`, the hook returns a **single read binding** — no
//! setter pair. Writes to a shared slot are authored server-side via
//! [`crate::runtime::BroadcastRegistry::write_topic`] from an action
//! handler. This matches the framework's broader pattern: events
//! travel client→server, writes happen server-side, the bakabox
//! client just consumes `SlotSet` opcodes off the WT patches lane.
//!
//! ## Rejection rules
//!
//! - `useSharedSlot` inside a conditional / loop body → would change the binding count across
//!   renders; bakabox cannot align slots stably so we refuse at compile time.
//! - Missing argument → no topic to subscribe to.
//! - An argument that is neither of the forms above → the topic has to be derivable *without
//!   running the component*, because the subscribe path (`RouteAuthority::authorize_route`)
//!   resolves the same binding from the route path alone. A free expression also makes the wire
//!   slot id non-deterministic across builds.
//! - Non-identifier destructure pattern → no name to bind the read value to. (`const { foo } =
//!   useSharedSlot(...)` is unsupported; only `const x = useSharedSlot(...)` matches.)
//! - A call inside a larger expression, `useSharedSlot("rows").length` → nothing would subscribe
//!   the page to that topic, and the read would be `null` for ever.
//!
//! ## Import binding contract
//!
//! Only `useSharedSlot` symbols imported from `albedo` (or the
//! ambient global type surface emitted by Phase M.3) are recognised.
//! A user-defined function literally named `useSharedSlot` shadowing
//! the framework export is skipped — this matches the
//! `extract_use_state_hooks` rule that pins identifiers to their
//! `react` import.

use crate::runtime::eval::{ComponentFunction, ImportBinding};
use std::collections::HashMap;
use swc_common::DUMMY_SP;
use swc_ecma_ast::{
    ArrowExpr, BinaryOp, BlockStmtOrExpr, CallExpr, Callee, Decl, Expr, ExprOrSpread, ExprStmt,
    ForStmt, Function, Ident, IfStmt, ImportSpecifier, Invalid, Lit, MemberExpr, MemberProp,
    Module, ModuleDecl, ModuleExportName, ModuleItem, Pat, Prop, PropName, PropOrSpread, Stmt, Str,
    VarDecl, VarDeclarator,
};
use swc_ecma_visit::{Visit, VisitMut, VisitMutWith, VisitWith};

/// One argument to a declared APERTURE source route.
///
/// A literal is a first-class case: an external resource is very often fixed: `github.repo({ owner:
/// "anthropics", name: "claude-code" })` is the common spelling, not the exception.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceArg {
    /// A route parameter: `params.owner` on `/repo/[owner]`.
    Param(String),
    /// A string literal fixed at build time.
    Literal(String),
}

/// Which broadcast topic a `useSharedSlot` binding reads.
///
/// The author never writes the topic string for a source: the compiler mints one
/// canonical identity per `(source, route, arguments)`, so two different
/// resources cannot share a channel by accident.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopicSpec {
    /// A topic known in full at compile time: `useSharedSlot("guestbook")`.
    Static(String),
    /// APERTURE · one declared external resource:
    /// `useSharedSlot(github.repo({ owner: "anthropics", name: params.name }))`.
    ///
    /// It has no compile-time topic string when any argument is a param, so it is
    /// resolved per request. The derivation behind the topic is an HTTP GET.
    Source {
        /// The declared source name (the `sources` block key), taken from the
        /// import's **export name** so an alias still resolves.
        source: String,
        /// The route name — the method called on the source.
        route: String,
        /// Arguments by parameter name, sorted so the recorded spec is identical
        /// on every build. The *minted identity* uses the route template's order,
        /// not this one; see `aperture::declare::source_topic_name`.
        args: Vec<(String, SourceArg)>,
    },
}

impl TopicSpec {
    /// What a React island's bundle calls this read by, until a request says
    /// which topic it is. An island draws many components, whose binding names
    /// collide; the read itself does not.
    #[must_use]
    pub fn lookup_key(&self) -> String {
        match self {
            Self::Static(topic) => topic.clone(),
            Self::Source {
                source,
                route,
                args,
            } => {
                let args: Vec<String> = args
                    .iter()
                    .map(|(name, value)| match value {
                        SourceArg::Param(param) => format!("{name}=params.{param}"),
                        SourceArg::Literal(text) => format!("{name}={text:?}"),
                    })
                    .collect();
                format!("{source}.{route}({})", args.join(","))
            }
        }
    }
}

/// One `useSharedSlot` call extracted from a component body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedSlotBinding {
    /// Position among all `useSharedSlot` calls in the component body,
    /// in source order. Stable across recompilations of the same
    /// source. Use this to pair extractor output with later passes.
    pub hook_idx: usize,
    /// The local name the read binding is assigned to.
    pub binding_name: String,
    /// What this binding reads. The wire slot id is derived from the *resolved*
    /// topic string via [`crate::runtime::broadcast_slot_id`] —
    /// `"broadcast::{topic}"` hashed FNV-1a-32. The extractor does not compute
    /// the slot id; that's the broadcast registry's responsibility so the same
    /// hash function ships everywhere.
    pub spec: TopicSpec,
}

impl SharedSlotBinding {
    /// The topic string when it is known at compile time, `None` for a source.
    ///
    /// Every caller that pre-registers topics at startup or seeds a render from
    /// the registry wants this.
    #[must_use]
    pub const fn static_topic(&self) -> Option<&str> {
        match &self.spec {
            TopicSpec::Static(topic) => Some(topic.as_str()),
            // A source is excluded even when every argument is a literal. Its
            // value is not in the broadcast registry at boot — it has to be
            // fetched — so pre-registering the name would publish an empty topic
            // as though it were an answer, which is the mistake `NoTopicWarmer`
            // exists to avoid.
            TopicSpec::Source { .. } => None,
        }
    }
}

/// Failure modes refused at compile time. Surfaced verbatim through
/// [`crate::runtime::compiled::CompiledProject::wrap`] so misuse
/// stops the build instead of slipping into runtime.
#[derive(Debug, PartialEq, Eq)]
pub enum SharedSlotExtractError {
    HookInsideConditional {
        hook_idx_so_far: usize,
        location: String,
    },
    MissingTopicArgument {
        binding_name: Option<String>,
    },
    NonStringLiteralTopic {
        binding_name: Option<String>,
    },
    UnsupportedDestructurePattern,
    /// `useSharedSlot("rows").length`, `<b>{useSharedSlot("rows")}</b>`: a read
    /// with no name of its own.
    InsideAnExpression,
    /// A source argument is `user.…`/`session.…`, which a source cannot take.
    IdentityKeyNotYetSupported {
        binding_name: Option<String>,
    },
    /// APERTURE · a source route call whose argument is not a single object
    /// literal of named arguments.
    UnsupportedSourceShape {
        binding_name: Option<String>,
    },
    /// APERTURE · a source route argument the resolver cannot reproduce.
    SourceArgUnsupported {
        binding_name: Option<String>,
        arg: String,
        found: String,
    },
}

impl std::fmt::Display for SharedSlotExtractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HookInsideConditional { hook_idx_so_far, location } => write!(
                f,
                "useSharedSlot invoked inside a conditional ({location}); hooks must run \
                 unconditionally (would have been call #{hook_idx_so_far} in source order)",
            ),
            Self::MissingTopicArgument { binding_name } => write!(
                f,
                "useSharedSlot{} requires a string-literal topic argument",
                binding_name
                    .as_deref()
                    .map(|name| format!(" assigned to '{name}'"))
                    .unwrap_or_default(),
            ),
            Self::NonStringLiteralTopic { binding_name } => write!(
                f,
                "useSharedSlot{} takes a string-literal topic, or a declared \
                 source route imported from 'albedo/sources' \
                 (`github.repo({{ owner: \"anthropics\", name: \"claude-code\" }})`) \
                 — the topic has to be derivable without running the component, because the \
                 subscribe path resolves it from the route alone",
                binding_name
                    .as_deref()
                    .map(|name| format!(" assigned to '{name}'"))
                    .unwrap_or_default(),
            ),
            Self::UnsupportedDestructurePattern => f.write_str(
                "useSharedSlot must bind to a single identifier (e.g. `const x = useSharedSlot(\"topic\")`)",
            ),
            Self::InsideAnExpression => f.write_str(
                "useSharedSlot is called inside another expression. Give the value a name \
                 first: `const rows = useSharedSlot(\"rows\") || [];`",
            ),
            Self::IdentityKeyNotYetSupported { binding_name } => write!(
                f,
                "useSharedSlot{}: a source argument cannot come from `user` or `session`. Use a \
                 string literal or a route parameter (`params.id`)",
                binding_name
                    .as_deref()
                    .map(|name| format!(" assigned to '{name}'"))
                    .unwrap_or_default(),
            ),
            Self::UnsupportedSourceShape { binding_name } => write!(
                f,
                "useSharedSlot{}: a source route takes one object literal of named arguments, \
                 e.g. `github.repo({{ owner: \"anthropics\", name: params.name }})`, or no \
                 argument at all when the route's path has no placeholders",
                binding_name
                    .as_deref()
                    .map(|name| format!(" assigned to '{name}'"))
                    .unwrap_or_default(),
            ),
            Self::SourceArgUnsupported {
                binding_name,
                arg,
                found,
            } => write!(
                f,
                "useSharedSlot{}: source argument `{arg}` must be a string literal or a route \
                 parameter (`params.id`); found `{found}`. The subscribe path resolves this \
                 binding from the route path alone, with no component render to evaluate an \
                 expression in",
                binding_name
                    .as_deref()
                    .map(|name| format!(" assigned to '{name}'"))
                    .unwrap_or_default(),
            ),
        }
    }
}

impl std::error::Error for SharedSlotExtractError {}

/// Extract every `useSharedSlot` call from a component body in
/// source-traversal order.
///
/// `imports` is the function's containing module's import map; only
/// identifiers that resolve back to an `albedo` import named
/// `useSharedSlot` are recognised. Anything else is treated as user
/// code and ignored.
pub fn extract_shared_slot_hooks(
    function: &ComponentFunction,
    imports: &HashMap<String, ImportBinding>,
) -> Result<Vec<SharedSlotBinding>, SharedSlotExtractError> {
    let mut out = Vec::new();
    for stmt in &function.body_stmts {
        visit_stmt_top_level(stmt, imports, &mut out)?;
    }
    Ok(out)
}

fn visit_stmt_top_level(
    stmt: &Stmt,
    imports: &HashMap<String, ImportBinding>,
    out: &mut Vec<SharedSlotBinding>,
) -> Result<(), SharedSlotExtractError> {
    match stmt {
        Stmt::Decl(Decl::Var(var)) => {
            for decl in &var.decls {
                try_extract_from_var_declarator(decl, imports, out)?;
            }
            Ok(())
        }
        Stmt::If(IfStmt { cons, alt, .. }) => {
            check_no_shared_slot_calls_in_stmt(cons, imports, out.len())?;
            if let Some(alt) = alt {
                check_no_shared_slot_calls_in_stmt(alt, imports, out.len())?;
            }
            Ok(())
        }
        Stmt::For(ForStmt { body, .. }) => {
            check_no_shared_slot_calls_in_stmt(body, imports, out.len())
        }
        Stmt::While(node) => check_no_shared_slot_calls_in_stmt(&node.body, imports, out.len()),
        Stmt::DoWhile(node) => check_no_shared_slot_calls_in_stmt(&node.body, imports, out.len()),
        Stmt::Try(node) => {
            for inner in &node.block.stmts {
                check_no_shared_slot_calls_in_stmt(inner, imports, out.len())?;
            }
            Ok(())
        }
        Stmt::Block(block) => {
            for inner in &block.stmts {
                visit_stmt_top_level(inner, imports, out)?;
            }
            Ok(())
        }
        // `return useSharedSlot(x)` — the commonest custom hook. Nothing names
        // the value, so the binding gets a name no source can spell.
        Stmt::Return(node) => {
            let Some(arg) = node.arg.as_deref() else {
                return Ok(());
            };
            let Expr::Call(call) = unwrap_parens(arg) else {
                return refuse_unnamed_reads(arg, imports);
            };
            if !is_use_shared_slot_call(call, imports) {
                return refuse_unnamed_reads(arg, imports);
            }
            let binding_name = returned_slot_name(call);
            let spec = extract_topic_spec(call, &Some(binding_name.clone()), imports)?;
            out.push(SharedSlotBinding {
                hook_idx: out.len(),
                binding_name,
                spec,
            });
            Ok(())
        }
        Stmt::Expr(node) => refuse_unnamed_reads(&node.expr, imports),
        _ => Ok(()),
    }
}

/// Refuse a shared-slot read that has no name of its own. The body of a function
/// written inside `expr` is that function's business.
fn refuse_unnamed_reads(
    expr: &Expr,
    imports: &HashMap<String, ImportBinding>,
) -> Result<(), SharedSlotExtractError> {
    struct Finder<'a> {
        imports: &'a HashMap<String, ImportBinding>,
        found: bool,
    }
    impl Visit for Finder<'_> {
        fn visit_call_expr(&mut self, call: &CallExpr) {
            self.found |= is_use_shared_slot_call(call, self.imports);
            call.visit_children_with(self);
        }
        fn visit_arrow_expr(&mut self, _: &ArrowExpr) {}
        fn visit_function(&mut self, _: &Function) {}
    }
    let mut finder = Finder {
        imports,
        found: false,
    };
    expr.visit_with(&mut finder);
    if finder.found {
        return Err(SharedSlotExtractError::InsideAnExpression);
    }
    Ok(())
}

fn try_extract_from_var_declarator(
    decl: &VarDeclarator,
    imports: &HashMap<String, ImportBinding>,
    out: &mut Vec<SharedSlotBinding>,
) -> Result<(), SharedSlotExtractError> {
    let Some(init) = &decl.init else {
        return Ok(());
    };
    let Expr::Call(call) = init.as_ref() else {
        return refuse_unnamed_reads(init, imports);
    };
    if !is_use_shared_slot_call(call, imports) {
        return refuse_unnamed_reads(init, imports);
    }

    let binding_name = match &decl.name {
        Pat::Ident(ident) => Some(ident.id.sym.to_string()),
        _ => None,
    };

    let spec = extract_topic_spec(call, &binding_name, imports)?;
    let binding_name = binding_name.ok_or(SharedSlotExtractError::UnsupportedDestructurePattern)?;

    out.push(SharedSlotBinding {
        hook_idx: out.len(),
        binding_name,
        spec,
    });
    Ok(())
}

fn extract_topic_spec(
    call: &CallExpr,
    binding_name: &Option<String>,
    imports: &HashMap<String, ImportBinding>,
) -> Result<TopicSpec, SharedSlotExtractError> {
    let first = call
        .args
        .first()
        .ok_or_else(|| SharedSlotExtractError::MissingTopicArgument {
            binding_name: binding_name.clone(),
        })?;
    match unwrap_parens(&first.expr) {
        // `useSharedSlot("guestbook")` — the original surface, unchanged.
        Expr::Lit(Lit::Str(s)) => Ok(TopicSpec::Static(s.value.to_string())),
        // `github.repo({ … })` — one declared source route.
        Expr::Call(inner) => extract_call_spec(inner, binding_name, imports),
        _ => Err(SharedSlotExtractError::NonStringLiteralTopic {
            binding_name: binding_name.clone(),
        }),
    }
}

/// The module specifier the compiler-generated source bindings come from.
/// A local variable that happens to share a source's name is user code, not a
/// source reference.
pub(crate) const SOURCE_BINDINGS_MODULE: &str = "albedo/sources";

/// The declared source name behind a local identifier, when it is bound by an
/// import from [`SOURCE_BINDINGS_MODULE`]. Returns the **export name**, so
/// `import { github as gh }` still resolves to `github`.
fn source_for_ident(local: &str, imports: &HashMap<String, ImportBinding>) -> Option<String> {
    imports
        .get(local)
        .filter(|binding| binding.source == SOURCE_BINDINGS_MODULE)
        .map(|binding| binding.export_name.clone())
}

/// Lower a `<ident>.<method>(…)` topic argument when `<ident>` was imported from
/// `albedo/sources`.
fn extract_call_spec(
    call: &CallExpr,
    binding_name: &Option<String>,
    imports: &HashMap<String, ImportBinding>,
) -> Result<TopicSpec, SharedSlotExtractError> {
    let unsupported = || SharedSlotExtractError::NonStringLiteralTopic {
        binding_name: binding_name.clone(),
    };
    let Callee::Expr(callee) = &call.callee else {
        return Err(unsupported());
    };
    let Expr::Member(member) = unwrap_parens(callee) else {
        return Err(unsupported());
    };
    let Expr::Ident(receiver) = unwrap_parens(&member.obj) else {
        return Err(unsupported());
    };

    if source_for_ident(receiver.sym.as_ref(), imports).is_some() {
        extract_source(call, member, binding_name, imports)
    } else {
        Err(unsupported())
    }
}

/// Lower `<source>.<route>({ <name>: <value>, … })`.
fn extract_source(
    call: &CallExpr,
    member: &MemberExpr,
    binding_name: &Option<String>,
    imports: &HashMap<String, ImportBinding>,
) -> Result<TopicSpec, SharedSlotExtractError> {
    let bad_shape = || SharedSlotExtractError::UnsupportedSourceShape {
        binding_name: binding_name.clone(),
    };

    let MemberProp::Ident(route) = &member.prop else {
        return Err(bad_shape());
    };
    let Expr::Ident(receiver) = unwrap_parens(&member.obj) else {
        return Err(bad_shape());
    };
    let source = source_for_ident(receiver.sym.as_ref(), imports).ok_or_else(bad_shape)?;

    // No argument is legal: a route whose path carries no `{placeholder}` needs
    // nothing bound. `github.status()`.
    let args = match call.args.as_slice() {
        [] => Vec::new(),
        [arg] => {
            let Expr::Object(object) = unwrap_parens(&arg.expr) else {
                return Err(bad_shape());
            };
            let mut collected: Vec<(String, SourceArg)> = Vec::with_capacity(object.props.len());
            for prop in &object.props {
                let PropOrSpread::Prop(prop) = prop else {
                    return Err(bad_shape());
                };
                let Prop::KeyValue(entry) = prop.as_ref() else {
                    return Err(bad_shape());
                };
                let name = match &entry.key {
                    PropName::Ident(ident) => ident.sym.to_string(),
                    PropName::Str(text) => text.value.to_string(),
                    _ => return Err(bad_shape()),
                };
                let value = extract_source_arg(&entry.value, &name, binding_name)?;
                collected.push((name, value));
            }
            // Sorted so the recorded spec is byte-identical on every build
            // regardless of how the author ordered the object literal. The
            // minted identity uses the route template's order instead, which is
            // why sorting here is free.
            collected.sort_by(|left, right| left.0.cmp(&right.0));
            collected
        }
        _ => return Err(bad_shape()),
    };

    Ok(TopicSpec::Source {
        source,
        route: route.sym.to_string(),
        args,
    })
}

/// Lower the value side of one `{ name: <here> }` source argument.
fn extract_source_arg(
    expr: &Expr,
    arg: &str,
    binding_name: &Option<String>,
) -> Result<SourceArg, SharedSlotExtractError> {
    match unwrap_parens(expr) {
        Expr::Lit(Lit::Str(text)) => Ok(SourceArg::Literal(text.value.to_string())),
        Expr::Member(member) => {
            if let (Expr::Ident(base), MemberProp::Ident(field)) =
                (unwrap_parens(&member.obj), &member.prop)
            {
                if base.sym.as_ref() == "params" {
                    return Ok(SourceArg::Param(field.sym.to_string()));
                }
                if matches!(base.sym.as_ref(), "user" | "session") {
                    return Err(SharedSlotExtractError::IdentityKeyNotYetSupported {
                        binding_name: binding_name.clone(),
                    });
                }
            }
            Err(SharedSlotExtractError::SourceArgUnsupported {
                binding_name: binding_name.clone(),
                arg: arg.to_string(),
                found: describe_expr(expr),
            })
        }
        other => Err(SharedSlotExtractError::SourceArgUnsupported {
            binding_name: binding_name.clone(),
            arg: arg.to_string(),
            found: describe_expr(other),
        }),
    }
}

/// A short, non-exhaustive label for an expression, for error messages only.
fn describe_expr(expr: &Expr) -> String {
    match unwrap_parens(expr) {
        Expr::Ident(ident) => ident.sym.to_string(),
        Expr::Lit(Lit::Str(s)) => format!("\"{}\"", s.value),
        Expr::Lit(_) => "a literal".to_string(),
        Expr::Member(member) => match (unwrap_parens(&member.obj), &member.prop) {
            (Expr::Ident(base), MemberProp::Ident(field)) => format!("{}.{}", base.sym, field.sym),
            _ => "a property access".to_string(),
        },
        Expr::Call(_) => "a function call".to_string(),
        Expr::Tpl(_) => "a template literal".to_string(),
        Expr::Bin(_) => "an expression".to_string(),
        _ => "an unsupported expression".to_string(),
    }
}

// ── QuickJS call-site rewrite ────────────────────────────────────────────
//
// The pure-Rust interpreter never evaluates a `useSharedSlot(…)` call: it
// resolves the binding by NAME out of the scope map the render seeded
// (`eval/core.rs`, `phase_k_shared_slot_for_value`). QuickJS does the opposite —
// its shim evaluates the argument and stringifies it
// (`quickjs_engine.rs`, `globalThis.useSharedSlot = function(topic) { … }`).
//
// That asymmetry is fine while every topic is a string literal and becomes a
// `ReferenceError` the moment the argument is a source route, because
// `albedo/sources` has no module record to bind — by design; it is a types-only
// module (see `is_framework_runtime_import`).
//
// So the transpile folds the argument down to something the shim can evaluate
// without the source existing at runtime, and the two engines stop
// disagreeing:
//
//   useSharedSlot("guestbook")                   → untouched
//   useSharedSlot(gh.repo({ name: params.name }))   → useSharedSlot(__albedo_topic("repo"))
//
// The literal form is deliberately left byte-identical: every app that exists
// today takes that branch, so this pass cannot change their output.
//
// Resolution stays entirely in Rust. `__albedo_topic(binding)` reads
// `host.topics[binding]`, which the render path fills after resolving the spec
// against the route's params — the same single resolver the subscribe path
// uses. Nothing mints a topic string in JS.

/// Fold `useSharedSlot`'s topic argument into a form the `QuickJS` shim can
/// evaluate. See the module-level note above.
///
/// Self-contained: reads the module's own imports, so the transpile caller does
/// not thread component analysis in. Mirrors
/// [`try_extract_from_var_declarator`]'s shape exactly — same declarator
/// pattern, same import pins — so the extractor and this rewrite cannot
/// disagree about which calls are shared slots.
pub fn rewrite_shared_slot_topic_args(module: &mut Module) {
    rewrite_topic_args(module, None);
}

/// [`rewrite_shared_slot_topic_args`] for a React island's bundle: a topic only
/// a request can name is looked up by what is read ([`TopicSpec::lookup_key`]),
/// not by the component-local name it is bound to.
pub fn rewrite_shared_slot_topic_args_by_read(module: &mut Module) {
    let imports = import_locals(module, SOURCE_BINDINGS_MODULE)
        .into_iter()
        .map(|(local, export_name)| {
            let binding = ImportBinding {
                source: SOURCE_BINDINGS_MODULE.to_string(),
                export_name,
            };
            (local, binding)
        })
        .collect();
    rewrite_topic_args(module, Some(imports));
}

fn rewrite_topic_args(module: &mut Module, by_read: Option<HashMap<String, ImportBinding>>) {
    let Some(hook_local) = local_name_for(module, "albedo", "useSharedSlot") else {
        return;
    };
    let sources = import_locals(module, SOURCE_BINDINGS_MODULE);
    module.visit_mut_with(&mut TopicArgRewriter {
        hook_local,
        sources,
        by_read,
    });
}

/// `local -> export_name` for every identifier imported from
/// [`SOURCE_BINDINGS_MODULE`].
///
/// `pub(crate)` because the B2/B4 anchor markers must resolve a source receiver
/// exactly as this pass does, or a binding gets extracted and subscribed without
/// being stamped — live on the wire, never painting.
pub(crate) fn source_locals(module: &Module) -> HashMap<String, String> {
    import_locals(module, SOURCE_BINDINGS_MODULE)
}

/// `local -> export_name` for every named import from `specifier`.
fn import_locals(module: &Module, specifier: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for item in &module.body {
        let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item else {
            continue;
        };
        if import.src.value.as_ref() != specifier {
            continue;
        }
        for spec in &import.specifiers {
            let ImportSpecifier::Named(named) = spec else {
                continue;
            };
            let exported = match &named.imported {
                Some(ModuleExportName::Ident(i)) => i.sym.to_string(),
                Some(ModuleExportName::Str(s)) => s.value.to_string(),
                None => named.local.sym.to_string(),
            };
            out.insert(named.local.sym.to_string(), exported);
        }
    }
    out
}

/// The local identifier `export_name` is imported as from `source`, if any.
/// Mirrors the extractor's import-binding rule so a user symbol that merely
/// shares the name is never mistaken for the framework's.
fn local_name_for(module: &Module, source: &str, export_name: &str) -> Option<String> {
    for item in &module.body {
        let ModuleItem::ModuleDecl(ModuleDecl::Import(import)) = item else {
            continue;
        };
        if import.src.value.as_ref() != source {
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
            if imported == export_name {
                return Some(named.local.sym.to_string());
            }
        }
    }
    None
}

/// Turn `const rows = useSharedSlot("rows") || []` into
/// `const __albedo_slot_rows = useSharedSlot("rows"), rows = __albedo_slot_rows || []`,
/// and the same for `??`.
///
/// Runs on every module as it is parsed, so each pass that looks for
/// `const x = useSharedSlot(…)` finds one, and none has to know about defaults.
pub fn name_defaulted_slots(module: &mut Module) {
    if let Some(hook_local) = local_name_for(module, "albedo", "useSharedSlot") {
        module.visit_mut_with(&mut DefaultSplitter { hook_local });
    }
}

/// What the name [`name_defaulted_slots`] gives a read starts with.
pub const DEFAULTED_SLOT_PREFIX: &str = "__albedo_slot_";

struct DefaultSplitter {
    hook_local: String,
}

impl VisitMut for DefaultSplitter {
    fn visit_mut_var_decl(&mut self, node: &mut VarDecl) {
        node.visit_mut_children_with(self);
        let mut decls = Vec::with_capacity(node.decls.len());
        for mut decl in std::mem::take(&mut node.decls) {
            if let Some(read) = self.split(&mut decl) {
                decls.push(read);
            }
            decls.push(decl);
        }
        node.decls = decls;
    }
}

impl DefaultSplitter {
    /// Leave `decl` reading a new name, and hand back that name's declarator.
    fn split(&self, decl: &mut VarDeclarator) -> Option<VarDeclarator> {
        let Pat::Ident(name) = &decl.name else {
            return None;
        };
        let read_name = format!("{DEFAULTED_SLOT_PREFIX}{}", name.id.sym);
        let init = decl.init.as_deref_mut()?;
        // `(useSharedSlot("rows") as Row[])` is `useSharedSlot("rows")`.
        while let Expr::Paren(_) | Expr::TsAs(_) | Expr::TsSatisfies(_) = init {
            *init = match std::mem::replace(init, Expr::Invalid(Invalid { span: DUMMY_SP })) {
                Expr::Paren(node) => *node.expr,
                Expr::TsAs(node) => *node.expr,
                Expr::TsSatisfies(node) => *node.expr,
                other => other,
            };
        }
        let Expr::Bin(bin) = init else {
            return None;
        };
        if !matches!(bin.op, BinaryOp::LogicalOr | BinaryOp::NullishCoalescing) {
            return None;
        }
        let Expr::Call(call) = unwrap_parens(&bin.left) else {
            return None;
        };
        if !callee_is_ident(call, &self.hook_local) {
            return None;
        }
        let call = call.clone();
        let span = decl.span;
        let ident = Ident::new_no_ctxt(read_name.into(), span);
        bin.left = Box::new(Expr::Ident(ident.clone()));
        Some(VarDeclarator {
            span,
            name: Pat::Ident(ident.into()),
            init: Some(Box::new(Expr::Call(call))),
            definite: false,
        })
    }
}

struct TopicArgRewriter {
    hook_local: String,
    sources: HashMap<String, String>,
    /// The module's source imports, when lookups are by what is read.
    by_read: Option<HashMap<String, ImportBinding>>,
}

impl TopicArgRewriter {
    /// What to look `call`'s topic up by.
    fn lookup_name(&self, call: &CallExpr, binding: &str) -> Option<String> {
        let Some(imports) = &self.by_read else {
            return Some(binding.to_string());
        };
        let Callee::Expr(callee) = &call.callee else {
            return None;
        };
        let Expr::Member(member) = unwrap_parens(callee) else {
            return None;
        };
        extract_source(call, member, &None, imports)
            .ok()
            .map(|spec| spec.lookup_key())
    }

    /// The replacement for this call's topic argument, or `None` to leave it be.
    fn folded_arg(&self, call: &CallExpr, binding: &str) -> Option<Expr> {
        match unwrap_parens(&call.args.first()?.expr) {
            // A declared source route: only the render knows the resolved topic,
            // so the call defers to the host.
            Expr::Call(inner) if self.is_source_route_call(inner) => self
                .lookup_name(inner, binding)
                .map(|name| topic_lookup_expr(&name)),
            _ => None,
        }
    }

    /// `<source>.<route>(…)` where `<source>` came from `albedo/sources`.
    ///
    /// The method name is deliberately unconstrained: a route may be called
    /// anything the author declared, including `where`. The receiver's import is
    /// the whole test, mirroring the extractor's dispatch.
    fn is_source_route_call(&self, call: &CallExpr) -> bool {
        let Callee::Expr(callee) = &call.callee else {
            return false;
        };
        let Expr::Member(member) = unwrap_parens(callee) else {
            return false;
        };
        if !matches!(&member.prop, MemberProp::Ident(_)) {
            return false;
        }
        matches!(unwrap_parens(&member.obj), Expr::Ident(receiver)
            if self.sources.contains_key(receiver.sym.as_ref()))
    }
}

/// The name a `return useSharedSlot(x)` read is bound to: none in the source, so
/// one no source can spell, the same in the extractor and the rewrite.
fn returned_slot_name(call: &CallExpr) -> String {
    format!("{RETURNED_SLOT_PREFIX}{}", call.span.lo.0)
}

/// What [`returned_slot_name`] starts with.
pub const RETURNED_SLOT_PREFIX: &str = "__albedo_returned_slot_";

impl VisitMut for TopicArgRewriter {
    fn visit_mut_return_stmt(&mut self, node: &mut swc_ecma_ast::ReturnStmt) {
        node.visit_mut_children_with(self);
        let Some(arg) = node.arg.as_deref_mut() else {
            return;
        };
        let Expr::Call(call) = arg else {
            return;
        };
        if !callee_is_ident(call, &self.hook_local) {
            return;
        }
        let binding = returned_slot_name(call);
        if let Some(folded) = self.folded_arg(call, &binding) {
            if let Some(first) = call.args.first_mut() {
                *first = ExprOrSpread {
                    spread: None,
                    expr: Box::new(folded),
                };
            }
        }
    }

    fn visit_mut_var_declarator(&mut self, decl: &mut VarDeclarator) {
        decl.visit_mut_children_with(self);

        let Pat::Ident(binding) = &decl.name else {
            return;
        };
        let binding = binding.id.sym.to_string();
        let Some(init) = &mut decl.init else { return };
        let Expr::Call(call) = init.as_mut() else {
            return;
        };
        if !callee_is_ident(call, &self.hook_local) {
            return;
        }
        if let Some(folded) = self.folded_arg(call, &binding) {
            if let Some(first) = call.args.first_mut() {
                *first = ExprOrSpread {
                    spread: None,
                    expr: Box::new(folded),
                };
            }
        }
    }
}

fn callee_is_ident(call: &CallExpr, name: &str) -> bool {
    let Callee::Expr(callee) = &call.callee else {
        return false;
    };
    matches!(callee.as_ref(), Expr::Ident(ident) if ident.sym.as_ref() == name)
}

fn string_expr(value: &str) -> Expr {
    Expr::Lit(Lit::Str(Str {
        span: DUMMY_SP,
        value: value.into(),
        raw: None,
    }))
}

/// `__albedo_topic("<binding>")` — the host lookup for a topic only the render
/// can resolve.
fn topic_lookup_expr(binding: &str) -> Expr {
    Expr::Call(CallExpr {
        span: DUMMY_SP,
        callee: Callee::Expr(Box::new(Expr::Ident(Ident::new_no_ctxt(
            TOPIC_LOOKUP_FN.into(),
            DUMMY_SP,
        )))),
        args: vec![ExprOrSpread {
            spread: None,
            expr: Box::new(string_expr(binding)),
        }],
        type_args: None,
        ctxt: Default::default(),
    })
}

/// The global the transpile emits for a deferred topic lookup. Installed
/// alongside the other hook shims.
pub const TOPIC_LOOKUP_FN: &str = "__albedo_topic";

/// Peel `(expr)` wrappers so `useSharedSlot(("topic"))` still
/// extracts cleanly. SWC also surfaces `TsAs` / `TsSatisfies` wrappers
/// when the user writes `useSharedSlot("t" as const)`; those pass
/// through too.
fn unwrap_parens(expr: &Expr) -> &Expr {
    match expr {
        Expr::Paren(p) => unwrap_parens(&p.expr),
        Expr::TsAs(ts_as) => unwrap_parens(&ts_as.expr),
        Expr::TsSatisfies(ts_sat) => unwrap_parens(&ts_sat.expr),
        Expr::TsConstAssertion(ts_const) => unwrap_parens(&ts_const.expr),
        other => other,
    }
}

fn is_use_shared_slot_call(call: &CallExpr, imports: &HashMap<String, ImportBinding>) -> bool {
    let Callee::Expr(callee) = &call.callee else {
        return false;
    };
    let Expr::Ident(ident) = callee.as_ref() else {
        return false;
    };
    let name = ident.sym.to_string();
    imports
        .get(&name)
        .is_some_and(|b| b.source == "albedo" && b.export_name == "useSharedSlot")
}

fn check_no_shared_slot_calls_in_stmt(
    stmt: &Stmt,
    imports: &HashMap<String, ImportBinding>,
    hook_idx_so_far: usize,
) -> Result<(), SharedSlotExtractError> {
    let location = match stmt {
        Stmt::If(_) => "inside if-statement body",
        Stmt::For(_) => "inside for-loop body",
        Stmt::While(_) => "inside while-loop body",
        Stmt::DoWhile(_) => "inside do-while-loop body",
        Stmt::Block(_) => "inside nested block",
        _ => "inside conditional path",
    };
    if stmt_contains_shared_slot_call(stmt, imports) {
        return Err(SharedSlotExtractError::HookInsideConditional {
            hook_idx_so_far,
            location: location.to_string(),
        });
    }
    Ok(())
}

fn stmt_contains_shared_slot_call(stmt: &Stmt, imports: &HashMap<String, ImportBinding>) -> bool {
    match stmt {
        Stmt::Decl(Decl::Var(var)) => var.decls.iter().any(|d| {
            d.init
                .as_ref()
                .is_some_and(|e| expr_contains_shared_slot_call(e, imports))
        }),
        Stmt::Expr(ExprStmt { expr, .. }) => expr_contains_shared_slot_call(expr, imports),
        Stmt::Block(block) => block
            .stmts
            .iter()
            .any(|s| stmt_contains_shared_slot_call(s, imports)),
        Stmt::If(IfStmt { cons, alt, .. }) => {
            stmt_contains_shared_slot_call(cons, imports)
                || alt
                    .as_ref()
                    .is_some_and(|a| stmt_contains_shared_slot_call(a, imports))
        }
        Stmt::For(ForStmt { body, .. }) => stmt_contains_shared_slot_call(body, imports),
        Stmt::While(node) => stmt_contains_shared_slot_call(&node.body, imports),
        Stmt::DoWhile(node) => stmt_contains_shared_slot_call(&node.body, imports),
        Stmt::Return(node) => node
            .arg
            .as_ref()
            .is_some_and(|e| expr_contains_shared_slot_call(e, imports)),
        _ => false,
    }
}

fn expr_contains_shared_slot_call(expr: &Expr, imports: &HashMap<String, ImportBinding>) -> bool {
    match expr {
        Expr::Call(call) => {
            if is_use_shared_slot_call(call, imports) {
                return true;
            }
            call.args
                .iter()
                .any(|a| expr_contains_shared_slot_call(&a.expr, imports))
        }
        Expr::Bin(b) => {
            expr_contains_shared_slot_call(&b.left, imports)
                || expr_contains_shared_slot_call(&b.right, imports)
        }
        Expr::Cond(c) => {
            expr_contains_shared_slot_call(&c.test, imports)
                || expr_contains_shared_slot_call(&c.cons, imports)
                || expr_contains_shared_slot_call(&c.alt, imports)
        }
        Expr::Paren(p) => expr_contains_shared_slot_call(&p.expr, imports),
        Expr::Arrow(arrow) => match &*arrow.body {
            BlockStmtOrExpr::BlockStmt(block) => block
                .stmts
                .iter()
                .any(|s| stmt_contains_shared_slot_call(s, imports)),
            BlockStmtOrExpr::Expr(e) => expr_contains_shared_slot_call(e, imports),
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::eval::expr::parse_module;
    use crate::runtime::eval::ParsedModule;
    use std::path::Path;

    /// Compile a TSX fragment to a `ParsedModule` and return the
    /// component function named `Component`.
    fn parse(source: &str) -> ParsedModule {
        parse_module(source, Path::new("test_module.tsx")).expect("parse")
    }

    fn function_named<'a>(module: &'a ParsedModule, name: &str) -> &'a ComponentFunction {
        module.functions.get(name).expect("function present")
    }

    fn extract_or_panic(source: &str) -> Vec<SharedSlotBinding> {
        let parsed = parse(source);
        let function = function_named(&parsed, "Component");
        extract_shared_slot_hooks(function, &parsed.imports).expect("extraction")
    }

    fn extract_err(source: &str) -> SharedSlotExtractError {
        let parsed = parse(source);
        let function = function_named(&parsed, "Component");
        extract_shared_slot_hooks(function, &parsed.imports).expect_err("expected extraction error")
    }

    #[test]
    fn extracts_single_call_with_topic_and_binding_name() {
        let bindings = extract_or_panic(
            r#"
            import { useSharedSlot } from "albedo";
            export default function Component() {
                const messages = useSharedSlot("chat:room-42");
                return <ul>{messages}</ul>;
            }
            "#,
        );
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].hook_idx, 0);
        assert_eq!(bindings[0].binding_name, "messages");
        assert_eq!(bindings[0].static_topic(), Some("chat:room-42"));
    }

    /// A topic nothing has written is `null`, so a default is how people write
    /// this. It used to subscribe to nothing and draw the default for ever.
    #[test]
    fn a_read_with_a_default_is_still_a_read() {
        let bindings = extract_or_panic(
            r#"
            import { useSharedSlot } from "albedo";
            export default function Component() {
                const rows = useSharedSlot("rows") || [];
                const count = (useSharedSlot("count")) ?? 0, other = 1;
                const names = (useSharedSlot("names") || []) as string[];
                const last = useSharedSlot("last") as string;
                return <ul>{rows.length}{count}{other}{names}{last}</ul>;
            }
            "#,
        );
        let topics: Vec<_> = bindings
            .iter()
            .map(SharedSlotBinding::static_topic)
            .collect();
        assert_eq!(
            topics,
            [Some("rows"), Some("count"), Some("names"), Some("last")]
        );
    }

    #[test]
    fn a_read_inside_another_expression_is_refused() {
        for body in [
            r#"const n = useSharedSlot("rows").length; return <b>{n}</b>;"#,
            r#"return <b>{useSharedSlot("rows")}</b>;"#,
            r#"const n = String(useSharedSlot("rows")); return <b>{n}</b>;"#,
        ] {
            let source = format!(
                "import {{ useSharedSlot }} from \"albedo\";\n\
                 export default function Component() {{ {body} }}"
            );
            assert_eq!(
                extract_err(&source),
                SharedSlotExtractError::InsideAnExpression,
                "{body}"
            );
        }
    }

    /// A source argument has its own refusal, apart from the topic one: it can
    /// come from a string literal or a route parameter, and the message says so.
    #[test]
    fn an_aperture_source_argument_keyed_by_identity_names_what_works_instead() {
        let err = extract_err(
            r#"
            import { useSharedSlot } from "albedo";
            import { gh } from "albedo/sources";
            export default function Component({ user }) {
                const repo = useSharedSlot(gh.repo({ owner: user.id }));
                return <div>{repo}</div>;
            }
            "#,
        );
        assert!(
            matches!(
                err,
                SharedSlotExtractError::IdentityKeyNotYetSupported { .. }
            ),
            "got {err:?}"
        );
        assert!(
            err.to_string().contains("string literal")
                && err.to_string().contains("route parameter"),
            "the message must say what does work instead: {err}"
        );
        assert!(
            !err.to_string().contains("P5") && !err.to_string().contains("item 5"),
            "a user-facing error must not cite the internal plan: {err}"
        );
    }

    /// The whole point of P0: the legacy string form is untouched, so nothing
    /// observable changes until P3 wires resolution.
    #[test]
    fn the_string_form_still_lowers_to_the_same_static_topic() {
        let bindings = extract_or_panic(
            r#"
            import { useSharedSlot } from "albedo";
            export default function Component() {
                const entries = useSharedSlot("guestbook");
                return <ul>{entries}</ul>;
            }
            "#,
        );
        assert_eq!(bindings[0].spec, TopicSpec::Static("guestbook".to_string()));
    }

    // ── the QuickJS topic-argument fold ──────────────────────────────────

    mod fold {
        use super::super::{rewrite_shared_slot_topic_args, TOPIC_LOOKUP_FN};
        use swc_common::{sync::Lrc, FileName, SourceMap};
        use swc_ecma_ast::{Callee, Decl, Expr, Lit, Module, ModuleItem, Pat, Stmt};
        use swc_ecma_parser::{Parser, StringInput, Syntax, TsSyntax};
        use swc_ecma_visit::{Visit, VisitWith};

        fn parse_tsx(source: &str) -> Module {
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

        /// The folded topic argument of the first `useSharedSlot` declaration,
        /// rendered as a comparable label.
        fn folded_arg(source: &str) -> String {
            let mut module = parse_tsx(source);
            // The pipeline resolves before it folds (R5-7): do the same here.
            let globals = swc_common::Globals::new();
            swc_common::GLOBALS.set(&globals, || {
                use swc_ecma_visit::VisitMutWith as _;
                module.visit_mut_with(&mut swc_ecma_transforms_base::resolver(
                    swc_common::Mark::new(),
                    swc_common::Mark::new(),
                    true,
                ));
            });
            rewrite_shared_slot_topic_args(&mut module);

            struct Find(Option<String>);
            impl Visit for Find {
                fn visit_var_declarator(&mut self, decl: &swc_ecma_ast::VarDeclarator) {
                    if self.0.is_some() {
                        return;
                    }
                    let (Pat::Ident(_), Some(init)) = (&decl.name, &decl.init) else {
                        return;
                    };
                    let Expr::Call(call) = init.as_ref() else {
                        return;
                    };
                    let Callee::Expr(callee) = &call.callee else {
                        return;
                    };
                    let Expr::Ident(name) = callee.as_ref() else {
                        return;
                    };
                    if name.sym.as_ref() != "useSharedSlot" {
                        return;
                    }
                    self.0 = Some(match call.args.first().map(|a| a.expr.as_ref()) {
                        Some(Expr::Lit(Lit::Str(s))) => format!("\"{}\"", s.value),
                        Some(Expr::Ident(i)) => i.sym.to_string(),
                        Some(Expr::Call(inner)) => {
                            let label = match &inner.callee {
                                Callee::Expr(c) => match c.as_ref() {
                                    Expr::Ident(i) => i.sym.to_string(),
                                    Expr::Member(_) => "<member call>".to_string(),
                                    _ => "<call>".to_string(),
                                },
                                _ => "<call>".to_string(),
                            };
                            match inner.args.first().map(|a| a.expr.as_ref()) {
                                Some(Expr::Lit(Lit::Str(s))) => format!("{label}(\"{}\")", s.value),
                                _ => format!("{label}(…)"),
                            }
                        }
                        _ => "<none>".to_string(),
                    });
                }
            }
            // `visit_var_declarator` is not reached by the default walk for
            // statements nested in a function body unless we walk children.
            let mut find = Find(None);
            for item in &module.body {
                if let ModuleItem::Stmt(Stmt::Decl(Decl::Fn(_))) = item {}
                item.visit_with(&mut find);
            }
            find.0.expect("a useSharedSlot declaration")
        }

        const HOOK: &str = "import { useSharedSlot } from \"albedo\";";

        /// The branch every app that exists today takes. It must come out
        /// byte-identical, which is what makes this pass safe to ship dark.
        #[test]
        fn a_string_literal_topic_is_left_untouched() {
            let out = folded_arg(&format!(
                "{HOOK} export default function C() {{ \
                 const rows = useSharedSlot(\"guestbook\"); return <ul>{{rows}}</ul>; }}"
            ));
            assert_eq!(out, "\"guestbook\"");
        }

        const SOURCES: &str = "import { github } from \"albedo/sources\";";

        /// APERTURE · a declared source route folds to a host lookup.
        ///
        /// The fold and the extractor must claim exactly the same calls. A
        /// source call the fold missed would survive into emitted JS as
        /// `github.repo({…})` — a call on an object QuickJS has never heard of,
        /// throwing at render time. One it folded that the extractor skipped
        /// would read a `host.topics` entry nobody filled, and be null forever.
        #[test]
        fn a_source_route_folds_to_a_host_lookup_keyed_by_binding_name() {
            let out = folded_arg(&format!(
                "{HOOK} {SOURCES} export default function C() {{ \
                 const repo = useSharedSlot(github.repo({{ owner: \"a\", name: \"b\" }})); \
                 return <div>{{repo}}</div>; }}"
            ));
            assert_eq!(out, format!("{TOPIC_LOOKUP_FN}(\"repo\")"));
        }

        /// A paramless route folds too — its identity still has to cross into JS
        /// as data rather than being rebuilt there.
        #[test]
        fn a_paramless_source_route_folds() {
            let out = folded_arg(&format!(
                "{HOOK} {SOURCES} export default function C() {{ \
                 const s = useSharedSlot(github.status()); return <div>{{s}}</div>; }}"
            ));
            assert_eq!(out, format!("{TOPIC_LOOKUP_FN}(\"s\")"));
        }

        /// The receiver's import decides, not the method name — so a source
        /// route named `where` folds as a source.
        #[test]
        fn a_source_route_named_where_is_still_folded() {
            let out = folded_arg(&format!(
                "{HOOK} {SOURCES} export default function C() {{ \
                 const hits = useSharedSlot(github.where({{ q: \"rust\" }})); \
                 return <div>{{hits}}</div>; }}"
            ));
            assert_eq!(out, format!("{TOPIC_LOOKUP_FN}(\"hits\")"));
        }

        /// A local object that merely shares a source's name is user code, and
        /// folding it would rewrite a call the extractor never claimed.
        #[test]
        fn a_call_on_a_non_source_value_is_left_alone() {
            let out = folded_arg(&format!(
                "{HOOK} import {{ github }} from \"./mine\"; \
                 export default function C() {{ \
                 const repo = useSharedSlot(github.repo({{ owner: \"a\" }})); \
                 return <div>{{repo}}</div>; }}"
            ));
            assert_eq!(out, "<member call>(…)");
        }
    }

    #[test]
    fn extracts_multiple_calls_in_source_order() {
        let bindings = extract_or_panic(
            r#"
            import { useSharedSlot } from "albedo";
            export default function Component() {
                const a = useSharedSlot("topic-a");
                const b = useSharedSlot("topic-b");
                return <div>{a}{b}</div>;
            }
            "#,
        );
        assert_eq!(bindings.len(), 2);
        assert_eq!(bindings[0].static_topic(), Some("topic-a"));
        assert_eq!(bindings[0].hook_idx, 0);
        assert_eq!(bindings[1].static_topic(), Some("topic-b"));
        assert_eq!(bindings[1].hook_idx, 1);
    }

    #[test]
    fn ignores_calls_to_unrelated_use_shared_slot_imports() {
        let bindings = extract_or_panic(
            r#"
            import { useSharedSlot } from "some-other-lib";
            export default function Component() {
                const x = useSharedSlot("nope");
                return <span>{x}</span>;
            }
            "#,
        );
        assert!(bindings.is_empty());
    }

    #[test]
    fn ignores_calls_without_an_import_binding() {
        let bindings = extract_or_panic(
            r#"
            export default function Component() {
                const x = useSharedSlot("local");
                return <span>{x}</span>;
            }
            "#,
        );
        assert!(bindings.is_empty());
    }

    #[test]
    fn rejects_call_inside_if_body() {
        let err = extract_err(
            r#"
            import { useSharedSlot } from "albedo";
            export default function Component() {
                if (true) {
                    const x = useSharedSlot("conditional");
                }
                return <span/>;
            }
            "#,
        );
        assert!(matches!(
            err,
            SharedSlotExtractError::HookInsideConditional { .. }
        ));
    }

    #[test]
    fn rejects_call_inside_for_body() {
        let err = extract_err(
            r#"
            import { useSharedSlot } from "albedo";
            export default function Component() {
                for (let i = 0; i < 3; i++) {
                    const x = useSharedSlot("loop");
                }
                return <span/>;
            }
            "#,
        );
        assert!(matches!(
            err,
            SharedSlotExtractError::HookInsideConditional { .. }
        ));
    }

    #[test]
    fn rejects_missing_topic_argument() {
        let err = extract_err(
            r#"
            import { useSharedSlot } from "albedo";
            export default function Component() {
                const x = useSharedSlot();
                return <span>{x}</span>;
            }
            "#,
        );
        assert!(matches!(
            err,
            SharedSlotExtractError::MissingTopicArgument { .. }
        ));
    }

    #[test]
    fn rejects_non_string_literal_topic() {
        let err = extract_err(
            r#"
            import { useSharedSlot } from "albedo";
            export default function Component() {
                const t = "dynamic";
                const x = useSharedSlot(t);
                return <span>{x}</span>;
            }
            "#,
        );
        assert!(matches!(
            err,
            SharedSlotExtractError::NonStringLiteralTopic { .. }
        ));
    }

    #[test]
    fn accepts_topic_wrapped_in_typescript_as_const_or_satisfies() {
        let bindings = extract_or_panic(
            r#"
            import { useSharedSlot } from "albedo";
            export default function Component() {
                const a = useSharedSlot("a" as const);
                const b = useSharedSlot(("b"));
                return <div>{a}{b}</div>;
            }
            "#,
        );
        assert_eq!(bindings.len(), 2);
        assert_eq!(bindings[0].static_topic(), Some("a"));
        assert_eq!(bindings[1].static_topic(), Some("b"));
    }

    #[test]
    fn rejects_destructure_pattern() {
        let err = extract_err(
            r#"
            import { useSharedSlot } from "albedo";
            export default function Component() {
                const [x] = useSharedSlot("topic");
                return <span>{x}</span>;
            }
            "#,
        );
        assert!(matches!(
            err,
            SharedSlotExtractError::UnsupportedDestructurePattern
        ));
    }

    #[test]
    fn extraction_is_deterministic_across_runs() {
        let source = r#"
            import { useSharedSlot } from "albedo";
            export default function Component() {
                const messages = useSharedSlot("chat:42");
                const cursors = useSharedSlot("cursors:doc-1");
                return <div>{messages}{cursors}</div>;
            }
        "#;
        let first = extract_or_panic(source);
        let second = extract_or_panic(source);
        assert_eq!(first, second);
    }

    // ── APERTURE · declared source routes ────────────────────────────────

    #[test]
    fn a_source_route_with_literal_arguments_is_extracted() {
        let bindings = extract_or_panic(
            r#"
            import { useSharedSlot } from "albedo";
            import { github } from "albedo/sources";
            export default function Component() {
                const repo = useSharedSlot(github.repo({ owner: "anthropics", name: "claude-code" }));
                return <div>{repo}</div>;
            }
            "#,
        );
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].binding_name, "repo");
        assert_eq!(
            bindings[0].spec,
            TopicSpec::Source {
                source: "github".to_string(),
                route: "repo".to_string(),
                // Sorted by argument name, not source order.
                args: vec![
                    (
                        "name".to_string(),
                        SourceArg::Literal("claude-code".to_string())
                    ),
                    (
                        "owner".to_string(),
                        SourceArg::Literal("anthropics".to_string())
                    ),
                ],
            }
        );
        // Not a static topic: its value has to be fetched, so pre-registering
        // the name at boot would publish an empty topic as an answer.
        assert_eq!(bindings[0].static_topic(), None);
    }

    #[test]
    fn a_source_route_mixing_params_and_literals_is_extracted() {
        let bindings = extract_or_panic(
            r#"
            import { useSharedSlot } from "albedo";
            import { github } from "albedo/sources";
            export default function Component({ params }) {
                const repo = useSharedSlot(github.repo({ owner: params.org, name: "claude-code" }));
                return <div>{repo}</div>;
            }
            "#,
        );
        assert_eq!(
            bindings[0].spec,
            TopicSpec::Source {
                source: "github".to_string(),
                route: "repo".to_string(),
                args: vec![
                    (
                        "name".to_string(),
                        SourceArg::Literal("claude-code".to_string())
                    ),
                    ("owner".to_string(), SourceArg::Param("org".to_string())),
                ],
            }
        );
    }

    #[test]
    fn a_paramless_source_route_needs_no_argument() {
        let bindings = extract_or_panic(
            r#"
            import { useSharedSlot } from "albedo";
            import { status } from "albedo/sources";
            export default function Component() {
                const s = useSharedSlot(status.current());
                return <div>{s}</div>;
            }
            "#,
        );
        assert_eq!(
            bindings[0].spec,
            TopicSpec::Source {
                source: "status".to_string(),
                route: "current".to_string(),
                args: vec![],
            }
        );
    }

    /// An aliased import resolves to the declared name, exactly as a collection
    /// alias does. Two implementations of the alias rule is how a source gets
    /// classified under one name and resolved under another.
    #[test]
    fn an_aliased_source_import_resolves_to_its_export_name() {
        let bindings = extract_or_panic(
            r#"
            import { useSharedSlot } from "albedo";
            import { github as gh } from "albedo/sources";
            export default function Component() {
                const repo = useSharedSlot(gh.repo({ owner: "a", name: "b" }));
                return <div>{repo}</div>;
            }
            "#,
        );
        let TopicSpec::Source { source, .. } = &bindings[0].spec else {
            panic!("expected a source spec");
        };
        assert_eq!(source, "github");
    }

    /// The receiver's *import* decides which derivation a call is, never the
    /// method name — so a source is free to declare a route called `where`.
    #[test]
    fn a_source_route_may_be_named_where() {
        let bindings = extract_or_panic(
            r#"
            import { useSharedSlot } from "albedo";
            import { search } from "albedo/sources";
            export default function Component() {
                const hits = useSharedSlot(search.where({ q: "rust" }));
                return <div>{hits}</div>;
            }
            "#,
        );
        assert!(matches!(bindings[0].spec, TopicSpec::Source { .. }));
    }

    /// A local object that merely looks like a source is user code. The import
    /// pin is the whole test.
    #[test]
    fn an_unimported_receiver_is_not_a_source() {
        let err = extract_err(
            r#"
            import { useSharedSlot } from "albedo";
            const github = { repo: () => "x" };
            export default function Component() {
                const repo = useSharedSlot(github.repo({ owner: "a" }));
                return <div>{repo}</div>;
            }
            "#,
        );
        assert!(matches!(
            err,
            SharedSlotExtractError::NonStringLiteralTopic { .. }
        ));
    }

    #[test]
    fn a_computed_source_argument_is_refused() {
        let err = extract_err(
            r#"
            import { useSharedSlot } from "albedo";
            import { github } from "albedo/sources";
            export default function Component({ props }) {
                const repo = useSharedSlot(github.repo({ owner: props.owner.toLowerCase() }));
                return <div>{repo}</div>;
            }
            "#,
        );
        assert!(matches!(
            err,
            SharedSlotExtractError::SourceArgUnsupported { .. }
        ));
    }

    #[test]
    fn a_user_scoped_source_argument_is_refused_with_an_alternative() {
        let err = extract_err(
            r#"
            import { useSharedSlot } from "albedo";
            import { billing } from "albedo/sources";
            export default function Component() {
                const plan = useSharedSlot(billing.plan({ customer: user.id }));
                return <div>{plan}</div>;
            }
            "#,
        );
        assert!(matches!(
            err,
            SharedSlotExtractError::IdentityKeyNotYetSupported { .. }
        ));
        assert!(err.to_string().contains("cannot come from `user`"), "{err}");
        assert!(err.to_string().contains("route parameter"), "{err}");
    }

    #[test]
    fn a_non_object_source_argument_is_refused() {
        let err = extract_err(
            r#"
            import { useSharedSlot } from "albedo";
            import { github } from "albedo/sources";
            export default function Component() {
                const repo = useSharedSlot(github.repo("anthropics"));
                return <div>{repo}</div>;
            }
            "#,
        );
        assert!(matches!(
            err,
            SharedSlotExtractError::UnsupportedSourceShape { .. }
        ));
    }

    #[test]
    fn source_extraction_is_deterministic_regardless_of_argument_order() {
        // The recorded spec must not depend on how the author spelled the
        // object literal, or two builds of equivalent code would differ.
        let one = extract_or_panic(
            r#"
            import { useSharedSlot } from "albedo";
            import { github } from "albedo/sources";
            export default function Component() {
                const repo = useSharedSlot(github.repo({ owner: "a", name: "b" }));
                return <div>{repo}</div>;
            }
            "#,
        );
        let two = extract_or_panic(
            r#"
            import { useSharedSlot } from "albedo";
            import { github } from "albedo/sources";
            export default function Component() {
                const repo = useSharedSlot(github.repo({ name: "b", owner: "a" }));
                return <div>{repo}</div>;
            }
            "#,
        );
        assert_eq!(one[0].spec, two[0].spec);
    }
}
