use super::arena::{ArenaAllocator, ArenaControl, ArenaStats};
use super::bridge::{
    build_handler_script, decode_handler_run, HandlerInvocation, HandlerOutcome, HandlerRun,
};
use super::confinement::{
    BytecodeCache, ModuleLedger, Origin, PreludeFragment, RecordLibrary, RecordSource,
    ReplayOutcome,
};
use super::engine::{
    stable_source_hash, BootstrapPayload, LoadErrorKind, RenderOutput, RuntimeEngine, RuntimeError,
    RuntimeResult,
};
use crate::runtime::eval::component::fnv1a_32;
use crate::runtime::web_api::{RandomStream, ReplayOrigin, WebPass};
use crate::transforms::server_code::without_server_code;
use rquickjs::{promise::MaybePromise, Context, Ctx, Function, Runtime};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;
use swc_common::{
    comments::SingleThreadedComments, sync::Lrc, FileName, Globals, Mark, SourceMap, Span, Spanned,
    DUMMY_SP, GLOBALS,
};
use swc_ecma_ast::{
    Decl, ExportSpecifier, Ident, ImportDecl, ImportSpecifier, Module, ModuleDecl,
    ModuleExportName, ModuleItem, ObjectPatProp, Pat,
};
use swc_ecma_codegen::{text_writer::JsWriter, Config as CodegenConfig, Emitter};
use swc_ecma_parser::{EsSyntax, Parser, StringInput, Syntax, TsSyntax};
use swc_ecma_transforms_base::resolver;

const MAX_MODULE_SIZE: usize = 10 * 1024 * 1024; // 10 MB limit

/// `QuickJS`'s own default GC threshold, restored after every rebuild.
///
/// Named rather than re-derived so the restore cannot drift from what the
/// runtime started with.
const DEFAULT_GC_THRESHOLD: usize = 256 * 1024;

/// The threshold in force **during a realm rebuild**, high enough that the
/// collector does not run inside one. A confined Radix request's whole live set
/// measured ~250 KB (SANDGATE gate 5), so this is two orders above it.
const REBUILD_GC_THRESHOLD: usize = 64 * 1024 * 1024;

/// Request-time growth tolerated before a request boundary forces a collection.
///
/// 📏 **A forced collection walks every live object on the engine, not the
/// request's.** It used to run at the end of every scoped render, handler,
/// metadata eval and middleware pass. Measured in release (`middleware_eval_cost`):
/// a trivial middleware took **23.5 µs** on an empty engine and **6 367 µs** on
/// one holding 150 000 retained objects — against 9.5 µs with no forced pass —
/// so every request paid for the size of everything the app had loaded. A pool
/// engine carries the prelude, the npm bundles and every Tier-B component.
///
/// The forced pass bought nothing a request needs. Since the arena redesign,
/// request memory is freed per block by `QuickJS`'s refcounting, so acyclic garbage
/// is gone the moment it is dropped; only *cycles* wait for a collector, and
/// `QuickJS` runs its own when allocation crosses [`DEFAULT_GC_THRESHOLD`]. So the
/// boundary now collects only when request-time memory has actually grown by
/// this much since the last collection — which a request that creates no cycles
/// never does — keeping outstanding request memory bounded by a fixed slack
/// rather than by the runtime's growth heuristic alone.
const BOUNDARY_GC_SLACK: usize = 4 * 1024 * 1024;

/// As [`BOUNDARY_GC_SLACK`], for the realms React islands were rendered in, on an
/// engine nobody settles.
const REACT_GC_SLACK: usize = 32 * 1024 * 1024;
use swc_ecma_transforms_react::{jsx, Options as JsxOptions, Runtime as JsxRuntime};
use swc_ecma_transforms_typescript::strip_type;
use swc_ecma_visit::{VisitMut, VisitMutWith};

const MODULE_RECORD_FLAG: &str = "__albedo_is_module_record";
/// On a bare function registered with the engine directly: the string it returns
/// is markup. Never set on an app's own component.
const RETURNS_MARKUP_FLAG: &str = "__albedo_returns_markup";
/// Where a record keeps its file's components by name, exported or not.
const COMPONENTS_KEY: &str = "__albedo_components";
/// Between a file and the component of it a render draws.
const COMPONENT_MARK: char = '#';

/// The entry that draws `component` of `module`, for a component that is not
/// the module's default export. A module's path alone draws the default.
#[must_use]
pub fn entry_for_component(module: &str, component: &str) -> String {
    format!("{module}{COMPONENT_MARK}{component}")
}

/// [`entry_for_component`] when `component` is one `source` declares beside its
/// default export, else the module itself. For a caller that holds a component's
/// source and no project to ask ([`crate::runtime::ComponentProject::entry_for`]).
#[must_use]
pub fn entry_for_source(module: &str, source: &str, component: &str) -> String {
    let parsed = crate::runtime::eval::expr::parse_module(source, Path::new(module));
    match parsed {
        Ok(parsed)
            if parsed.functions.contains_key(component)
                && parsed.default_export.as_deref() != Some(component) =>
        {
            entry_for_component(module, component)
        }
        _ => module.to_string(),
    }
}

/// An entry's module, and the component of it that it names when that is not
/// the default ([`entry_for_component`]).
#[must_use]
pub fn split_entry(entry: &str) -> (&str, Option<&str>) {
    match entry.rsplit_once(COMPONENT_MARK) {
        // A path may hold the mark too, and is no name.
        Some((module, name))
            if crate::runtime::implied_default::is_component_name(name)
                && name
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | '$')) =>
        {
            (module, Some(name))
        }
        _ => (entry, None),
    }
}

/// The module of an entry, whichever component it draws.
fn entry_module(entry: &str) -> &str {
    split_entry(entry).0
}
pub(crate) const MODULE_MISSING_MARKER: &str = "__ALBEDO_MODULE_MISSING__:";

/// Native stack, in bytes, JS on one engine may use before recursion is a
/// `stack overflow` error — see `ensure_initialized`.
pub const JS_STACK_LIMIT: usize = 512 * 1024;

/// The stack a React render gets. React recurses per element, and a chart or a
/// data grid is deeper than [`JS_STACK_LIMIT`] holds, so the render brings its
/// own stack rather than asking every thread for a large one.
const REACT_STACK: usize = 20 * 1024 * 1024;
/// How much of it JS may use; the rest is for the native frames around it.
/// rquickjs reads anything over 16 MiB as no limit at all.
const REACT_JS_STACK_LIMIT: usize = 15 * 1024 * 1024;
const _: () = assert!(REACT_JS_STACK_LIMIT <= 16 * 1024 * 1024);
const INVALID_ENTRY_EXPORT_MARKER: &str = "__ALBEDO_INVALID_ENTRY_EXPORT__:";

#[derive(Debug, Deserialize)]
struct RenderEnvelope {
    ok: bool,
    value: Option<String>,
    error: Option<String>,
}

/// Result envelope for [`QuickJsEngine::eval_route_metadata`]. Unlike
/// [`RenderEnvelope`], `value` carries the raw `generateMetadata` object (the
/// Next.js `Metadata` shape) rather than a rendered HTML string.
#[derive(Debug, Deserialize)]
struct MetadataEnvelope {
    ok: bool,
    value: Option<serde_json::Value>,
    error: Option<String>,
}

/// What a middleware pass decided: [`MetadataEnvelope`]'s shape, plus the
/// SANDGATE-B refusal naming the hook that made the realm untrustworthy.
#[derive(Debug, Deserialize)]
struct MiddlewareEnvelope {
    ok: bool,
    value: Option<serde_json::Value>,
    error: Option<String>,
    refused: Option<String>,
}

/// The error a settled middleware or job envelope carries, when its body threw.
fn thrown_error(envelope_json: &str) -> Option<String> {
    let envelope: MiddlewareEnvelope = serde_json::from_str(envelope_json).ok()?;
    if envelope.ok || envelope.refused.is_some() {
        return None;
    }
    envelope.error
}

/// What a pass reports when it asked for nothing.
const NOTHING_STAGED: &str = r#"{"pending":[]}"#;

/// What a middleware pass staged, as its `finish` closure reports it.
#[derive(Debug, Deserialize)]
struct MiddlewareStaged {
    #[serde(default)]
    pending: Vec<crate::runtime::bridge::RawStep>,
    refused: Option<String>,
}

/// One pass of a handler body, as the realm left it.
struct HandlerPass {
    envelope: RuntimeResult<String>,
    /// What the promise-form pass staged, when one was open.
    staged: Option<RuntimeResult<String>>,
    /// Whether the realm's `fetch` is back as the pass found it.
    restored: bool,
    /// Set when the body's timers did not replay as they were recorded.
    diverged: Option<String>,
    /// How many `setTimeout` callbacks the body left behind.
    unfired: u32,
    set_cookies: Vec<String>,
}

/// The promise rejections nothing has handled yet, while an action runs.
///
/// `QuickJS` reports a rejection the moment it happens and again when something
/// attaches to that promise later, so what is left once the job queue is empty
/// is what the action dropped.
#[derive(Default)]
struct Rejections {
    /// Only an action listens: a render reports its own failures.
    armed: std::cell::Cell<bool>,
    /// `(promise, reason)`, in the order they were rejected. Emptied before the
    /// action that filled it returns, so no realm value outlives its request.
    open: std::cell::RefCell<Vec<RejectedPromise>>,
}

type RejectedPromise = (
    rquickjs::Persistent<rquickjs::Value<'static>>,
    rquickjs::Persistent<rquickjs::Value<'static>>,
);

impl Rejections {
    fn track<'js>(
        &self,
        ctx: &Ctx<'js>,
        promise: rquickjs::Value<'js>,
        reason: rquickjs::Value<'js>,
        handled: bool,
    ) {
        if !self.armed.get() {
            return;
        }
        let promise = rquickjs::Persistent::save(ctx, promise);
        let mut open = self.open.borrow_mut();
        if handled {
            open.retain(|(rejected, _)| *rejected != promise);
        } else {
            open.push((promise, rquickjs::Persistent::save(ctx, reason)));
        }
    }

    fn first<'js>(&self, ctx: &Ctx<'js>) -> Option<rquickjs::Value<'js>> {
        let (_, reason) = self.open.borrow().first().cloned()?;
        reason.restore(ctx).ok()
    }
}

/// A plain, writable, enumerable, configurable data property — with every
/// attribute *applied*, which rquickjs's `Property` builder does not do: it sets
/// the attribute bits without the `HAS_*` bits that make `QuickJS` honour them, so
/// redefining an accessor through it produces a read-only property.
struct HostDataProperty<'js>(rquickjs::Value<'js>);

impl<'js> rquickjs::object::AsProperty<'js, ()> for HostDataProperty<'js> {
    fn config(
        self,
        ctx: &Ctx<'js>,
    ) -> rquickjs::Result<(
        rquickjs::object::PropertyFlags,
        rquickjs::Value<'js>,
        rquickjs::Value<'js>,
        rquickjs::Value<'js>,
    )> {
        use rquickjs::qjs;
        let flags = qjs::JS_PROP_HAS_VALUE
            | qjs::JS_PROP_HAS_WRITABLE
            | qjs::JS_PROP_HAS_ENUMERABLE
            | qjs::JS_PROP_HAS_CONFIGURABLE
            | qjs::JS_PROP_C_W_E;
        let undefined = rquickjs::Value::new_undefined(ctx.clone());
        Ok((
            flags as rquickjs::object::PropertyFlags,
            self.0,
            undefined.clone(),
            undefined,
        ))
    }
}

/// Put the realm's `fetch` back the way a middleware pass found it, from the
/// host. `true` only when the realm is verifiably as it was.
///
/// 🔴 This was `globalThis.fetch = previous` in the glue, and the body could beat
/// it two ways: make `fetch` non-writable, and the assignment is a silent no-op
/// in sloppy mode; or plant a setter, and the assignment *calls the body's code*,
/// which ignores it. Either left the pass's journal-backed stub answering
/// `fetch` for the next request on the engine.
///
/// So this *defines* rather than assigns — a definition replaces an accessor and
/// invokes no setter — and deletes when there was nothing to restore. A
/// property the body made non-configurable refuses both, and the caller
/// rebuilds the realm.
fn restore_fetch<'js>(
    globals: &rquickjs::Object<'js>,
    previous: Option<rquickjs::Value<'js>>,
) -> bool {
    match previous {
        Some(value) => globals.prop("fetch", HostDataProperty(value)).is_ok(),
        None => {
            globals.remove("fetch").is_ok() && matches!(globals.contains_key("fetch"), Ok(false))
        }
    }
}

/// One pass of a body that may call out, as the realm left it.
struct PassEnd {
    settled: rquickjs::Result<String>,
    staged: RuntimeResult<String>,
    /// Whether the realm's `fetch` is back as the pass found it.
    restored: bool,
    /// Set when its timers did not replay as they were recorded.
    diverged: Option<String>,
    set_cookies: Vec<String>,
}

/// Run `body` as one pass against `journal_json`: its `fetch` calls and
/// timers are steps of that log. `name` is who a divergence is blamed on.
fn run_pass<'js>(
    ctx: &Ctx<'js>,
    web: &WebPass<'js>,
    name: &str,
    journal_json: &str,
    body: impl FnOnce() -> rquickjs::Result<MaybePromise<'js>>,
) -> RuntimeResult<PassEnd> {
    let globals = ctx.globals();
    let unreadable = |err: rquickjs::Error| {
        RuntimeError::render(format!("'{name}' could not read `fetch`: {err}"))
    };
    let begin: Function = globals
        .get("__ALBEDO_MIDDLEWARE_BEGIN")
        .map_err(|err| RuntimeError::render(format!("the pass prologue is missing: {err}")))?;
    // Captured and restored by the host: see `restore_fetch`.
    let previous: Option<rquickjs::Value> = if globals.contains_key("fetch").map_err(unreadable)? {
        Some(globals.get("fetch").map_err(unreadable)?)
    } else {
        None
    };
    let finish: Function = match begin.call((name, journal_json, web.handle.clone())) {
        Ok(finish) => finish,
        Err(err) => {
            return Ok(PassEnd {
                settled: Err(err),
                staged: Err(RuntimeError::render(format!(
                    "'{name}' pass could not begin"
                ))),
                restored: restore_fetch(&globals, previous),
                diverged: None,
                set_cookies: Vec::new(),
            })
        }
    };
    // Settled before restoring: a continuation that calls `fetch` runs while the
    // queue drains.
    let settled = body().and_then(|value| web.settle(&value));
    let restored = restore_fetch(&globals, previous);
    let staged = finish
        .call::<(), String>(())
        .map_err(|err| RuntimeError::render(format!("'{name}' pass epilogue failed: {err}")));
    Ok(PassEnd {
        settled,
        staged,
        restored,
        diverged: web.failure(),
        set_cookies: web.cookies(),
    })
}

fn answer_refusal(name: &str, hook: &str) -> RuntimeError {
    RuntimeError::render(format!(
        "'{name}' was refused: `{hook}` is planted in this realm, which could \
         rewrite what it decided or the requests it staged. The app or one of its \
         packages patched a JavaScript built-in; it is refused here exactly as it is for an \
         action."
    ))
}

/// How a journaled render ended.
#[derive(Debug, Clone, PartialEq)]
pub enum RenderRun {
    /// The page rendered.
    Done(RenderOutput),
    /// The page awaits reads the journal cannot answer yet: run them, append
    /// their answers and render again.
    Suspended {
        pending: Vec<crate::runtime::bridge::PendingStep>,
    },
}

/// How one pass of `generateMetadata` ended.
#[derive(Debug, Clone, PartialEq)]
pub enum MetadataRun {
    /// What it returned; `None` when the route has none or it returned nothing.
    Done(Option<serde_json::Value>),
    /// It awaits answers: as [`RenderRun::Suspended`].
    Suspended {
        pending: Vec<crate::runtime::bridge::PendingStep>,
    },
}

/// 15.6 · one pass of a middleware — [`QuickJsEngine::eval_middleware`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MiddlewareRun {
    /// The body settled. The value is its raw return, `null` for nothing.
    Completed(serde_json::Value),
    /// The body is waiting on `fetch()` calls the journal cannot answer yet.
    /// Resolve them, append the outcomes, and run the pass again.
    Suspended {
        /// Every call staged this pass, in step order.
        pending: Vec<crate::runtime::bridge::PendingStep>,
        /// How many journal steps the pass was seeded with.
        journal_len: u32,
    },
}

/// Number of leading renders that run in persistent (non-reset) mode so `QuickJS` can
/// allocate its lazily-created, data-dependent runtime-global infrastructure (shape and
/// atom tables) into the persistent region before request-scoped reset is enabled.
///
/// This counter-based window is the *implicit* warm-up used by the single-threaded boot
/// renderer (it renders every route during the window). A caller that must warm an
/// engine with a known set of components up front uses the *explicit*
/// [`QuickJsEngine::begin_warmup`] /
/// [`QuickJsEngine::end_warmup`] bracket, which forces persistent mode irrespective of
/// the counter so an arbitrary number of warm-up renders all intern into the persistent
/// region. Both mechanisms exist for the same reason: any retained (interned) state a
/// render or handler creates *after* warm-up lands in the request region, which the
/// boundary reset then frees — a use-after-free that corrupts the runtime.
const ARENA_WARMUP_RENDERS: u32 = 8;

pub struct QuickJsEngine {
    runtime: Option<Runtime>,
    context: Option<Context>,
    arena: Arc<ArenaControl>,
    renders_done: u32,
    /// When set, renders/handlers run in persistent (non-reset) mode regardless of
    /// `renders_done`. Toggled by [`Self::begin_warmup`] / [`Self::end_warmup`] so a
    /// caller can warm an engine with a specific component set whose interned state
    /// must survive in the persistent region. See [`ARENA_WARMUP_RENDERS`].
    force_persistent: bool,
    loaded_module_hashes: HashMap<String, u64>,
    bootstrap: Option<Rc<BootstrapPayload>>,
    /// The bootstrap kept for [`Self::reset_realm`], which must reinstall the
    /// prelude into a brand-new context. `bootstrap` is *taken* by
    /// `ensure_initialized`, so it cannot be reused.
    ///
    /// 📏 **`Rc`, not a clone.** SANDGATE-A rebuilds the realm at every request
    /// boundary, and each rebuild re-arms this. As an owned `BootstrapPayload`
    /// that was a deep copy of the DOM shim, the runtime helpers and **every
    /// preloaded library's source** — hundreds of KB of `memcpy` per request,
    /// paid to hand the data straight back to a reader that only borrows it.
    /// Sharing it makes a rebuild's cost a refcount bump.
    bootstrap_retained: Option<Rc<BootstrapPayload>>,
    initialized: bool,
    /// SANDGATE-A · every registration this engine has performed, in order, so
    /// [`Self::confine`] can reconstitute a realm the caller never has to
    /// describe. See [`crate::runtime::confinement`].
    ledger: ModuleLedger,
    /// Compiled bytecode for replayed registrations. In-memory only — see the
    /// audit note in [`crate::runtime::confinement`].
    bytecode: BytecodeCache,
    /// The npm records this engine's realm loads when asked for one.
    records: Rc<std::cell::RefCell<RecordSource>>,
    /// The app modules loaded or rendered since the realm was last rebuilt: what
    /// the rebuild keeps.
    used: std::collections::HashSet<String>,
    /// The collector threshold restored after a rebuild — see
    /// [`Self::set_gc_threshold`] and `REBUILD_GC_THRESHOLD`.
    gc_threshold: usize,
    /// Request-time live bytes just after the last collection — or the lowest
    /// seen since, if memory has shrunk. The floor [`BOUNDARY_GC_SLACK`] is
    /// measured from.
    gc_floor: usize,
    /// Suppresses ledger recording while `ensure_initialized` installs the
    /// bootstrap's preloaded libraries.
    ///
    /// 🔑 **The ledger must hold exactly what a rebuild does NOT redo by
    /// itself.** `ensure_initialized` re-installs every preloaded library on
    /// every rebuild, from the retained bootstrap. Recording them too would
    /// make each confinement evaluate them twice — once from the bootstrap and
    /// once from the replay — which is not incorrect, just silently double the
    /// work, growing with the size of the preload set.
    suspend_ledger: bool,
    /// When JS running on this engine must stop — read by the runtime's
    /// interrupt handler, set per job by [`Self::set_deadline`].
    ///
    /// 🔴 Without it nothing stopped a script that never returns. A request
    /// timeout drops the *future* waiting on the engine; the engine's thread
    /// kept executing `while (true) {}`, so every such request permanently
    /// took an engine out of service.
    deadline: Rc<std::cell::Cell<Option<Instant>>>,
    /// Latched by the interrupt handler when it stops a script; read and
    /// cleared by [`Self::take_interrupted`].
    interrupted: Rc<std::cell::Cell<bool>>,
    /// The clock and random seed of the next pass — see [`Self::set_replay_origin`].
    replay_origin: Option<ReplayOrigin>,
    /// The request the next pass serves — see [`Self::set_request_scope`].
    request_scope: Option<String>,
    /// The `Set-Cookie` lines the last pass asked for.
    set_cookies: Vec<String>,
    /// The open pass's random stream, which the realm draws from.
    random: RandomStream,
    /// Rejections the running action has not handled — see [`Rejections`].
    rejections: Rc<Rejections>,
    /// An action was stopped with jobs still queued. They belong to the runtime,
    /// so a rebuilt realm would run them inside someone else's request:
    /// [`Self::confine`] fails instead, and the pool replaces the engine.
    jobs_abandoned: Rc<std::cell::Cell<bool>>,
}

#[cfg(test)]
thread_local! {
    static FAIL_RUNTIME_CREATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_CONTEXT_CREATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn create_runtime(arena: Arc<ArenaControl>) -> rquickjs::Result<Runtime> {
    #[cfg(test)]
    if FAIL_RUNTIME_CREATION.replace(false) {
        return Err(rquickjs::Error::Allocation);
    }
    Runtime::new_with_alloc(ArenaAllocator::new(arena))
}

fn create_context(runtime: &Runtime) -> rquickjs::Result<Context> {
    #[cfg(test)]
    if FAIL_CONTEXT_CREATION.replace(false) {
        return Err(rquickjs::Error::Allocation);
    }
    Context::full(runtime)
}

impl QuickJsEngine {
    pub fn new() -> Self {
        Self {
            runtime: None,
            context: None,
            arena: ArenaControl::with_default_caps(),
            renders_done: 0,
            force_persistent: false,
            loaded_module_hashes: HashMap::new(),
            bootstrap: None,
            bootstrap_retained: None,
            initialized: false,
            ledger: ModuleLedger::new(),
            bytecode: BytecodeCache::from_env(),
            records: Rc::default(),
            used: std::collections::HashSet::new(),
            suspend_ledger: false,
            gc_threshold: DEFAULT_GC_THRESHOLD,
            gc_floor: 0,
            deadline: Rc::new(std::cell::Cell::new(None)),
            interrupted: Rc::new(std::cell::Cell::new(false)),
            replay_origin: None,
            request_scope: None,
            set_cookies: Vec::new(),
            random: Rc::default(),
            rejections: Rc::default(),
            jobs_abandoned: Rc::default(),
        }
    }

    /// Give the **next** action, middleware or job pass its clock and random
    /// stream. Every pass of one run must be given the same one: a body that
    /// sends `crypto.randomUUID()` must send the same value when it re-runs.
    /// Without this a pass gets its own, which is right only for a single pass.
    pub fn set_replay_origin(&mut self, origin: ReplayOrigin) {
        self.replay_origin = Some(origin);
    }

    /// Give the **next** pass the request it serves. A pass without one refuses
    /// `cookies` and `accessToken()`.
    pub fn set_request_scope(&mut self, scope: &crate::runtime::request_scope::RequestScope) {
        self.request_scope = Some(scope.to_script());
    }

    /// The `Set-Cookie` lines the last pass asked for. Of a run that took several
    /// passes, only the one that completed counts: the others were re-run.
    pub fn take_set_cookies(&mut self) -> Vec<String> {
        std::mem::take(&mut self.set_cookies)
    }

    fn take_replay_origin(&mut self) -> ReplayOrigin {
        self.replay_origin.take().unwrap_or_else(ReplayOrigin::now)
    }

    /// Stop any JS this engine runs once `deadline` passes — or never, with
    /// `None`. An interrupted script ends in an uncatchable exception, so a
    /// userland `try`/`catch` cannot absorb it; the call that was running
    /// returns an error and the engine is usable again.
    ///
    /// The check rides `QuickJS`'s own interrupt poll (every few thousand
    /// operations), so a script under its deadline pays one `Instant::now()`
    /// per poll and nothing per operation.
    pub fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline.set(deadline);
    }

    /// Whether a deadline has stopped a script since the last call, clearing
    /// the latch.
    ///
    /// 🔴 **An interrupted realm is not a clean realm.** The interrupt is
    /// uncatchable, so it skips every JS `finally` on the way out — and the
    /// glue restores per-request state in `finally` blocks: the render's host
    /// seed, and the npm linker's provenance frame, which would otherwise
    /// attribute every later effect on this engine to whichever package was
    /// running when the clock ran out. A caller that sees `true` should
    /// [`Self::confine`] before the engine serves anything else.
    pub fn take_interrupted(&mut self) -> bool {
        self.interrupted.replace(false)
    }

    /// Cap the memory this engine's JS may hold, in bytes — see
    /// [`crate::runtime::arena::ArenaControl::set_memory_limit`] for why the
    /// allocator enforces it rather than `QuickJS`. Defaults to
    /// [`crate::runtime::arena::DEFAULT_MEMORY_LIMIT`].
    pub fn set_memory_limit(&mut self, bytes: usize) {
        self.arena.set_memory_limit(bytes);
    }

    /// Run `f` inside this engine's context, initialising the engine first.
    ///
    /// For `albedo test`'s realm ([`crate::testing::TestRealm`]), which installs
    /// globals of its own. Crate-internal on purpose: an engine that serves
    /// requests never takes globals from outside its prelude.
    pub(crate) fn with_ctx<R>(&mut self, f: impl FnOnce(Ctx<'_>) -> R) -> RuntimeResult<R> {
        self.ensure_initialized()?;
        let context = self.context.as_ref().ok_or_else(|| {
            RuntimeError::render("the QuickJS context is missing after initialisation".to_string())
        })?;
        Ok(context.with(f))
    }

    /// Server-render a React island from its own bundle, in a realm of its own.
    ///
    /// The realm is made for this render and dropped with it. Whatever the
    /// island's packages leave behind — a cache, a patched prototype, another
    /// visitor's data — ends there, and the engine's own realm, which would
    /// otherwise have to be rebuilt with everything the app imports, never runs
    /// them. Their records come back from cached bytecode.
    ///
    /// # Errors
    /// What the island threw, or why its bundle did not register.
    pub fn render_react_island(
        &mut self,
        island: &ReactIslandSsr,
        props_json: &str,
        live_json: &str,
    ) -> RuntimeResult<RenderOutput> {
        self.ensure_initialized()?;
        // Nothing here is persistent: see `rebuild_realm`.
        self.arena.begin_request();
        let started = Instant::now();
        let bytecode = &mut self.bytecode;
        let rendered = match self.runtime.as_ref() {
            None => Err(RuntimeError::init(
                "QuickJS runtime missing after initialization".to_string(),
            )),
            Some(runtime) => {
                runtime.set_max_stack_size(REACT_JS_STACK_LIMIT);
                // The realm goes with the render, so a collection in it frees
                // nothing that matters and walks everything it registered.
                runtime.set_gc_threshold(REBUILD_GC_THRESHOLD);
                let rendered = stacker::grow(REACT_STACK, || {
                    let context = create_context(runtime).map_err(|err| {
                        RuntimeError::init(format!("QuickJS context creation failed: {err}"))
                    })?;
                    context.with(|ctx| {
                        crate::runtime::confinement::stack_starts_here(&ctx);
                        let rendered =
                            render_react_in(&ctx, island, props_json, live_json, bytecode);
                        // A task the packages queued holds this realm, and would
                        // otherwise run inside some later request.
                        for _ in 0..MAX_REACT_JOBS {
                            if !ctx.execute_pending_job() {
                                break;
                            }
                        }
                        rendered
                    })
                });
                runtime.set_max_stack_size(JS_STACK_LIMIT);
                runtime.set_gc_threshold(self.gc_threshold);
                rendered
            }
        };
        if let Some(context) = self.context.as_ref() {
            context.with(|ctx| crate::runtime::confinement::stack_starts_here(&ctx));
        }
        // What the realm left is collected once the visitor has their page
        // ([`Self::settle`]), or here when nobody settles and it has piled up.
        if self.arena.system_live_bytes() > self.gc_floor.saturating_add(REACT_GC_SLACK) {
            self.collect_garbage();
        }
        self.arena.end_request();
        let envelope: RenderEnvelope = serde_json::from_str(&rendered?).map_err(|err| {
            RuntimeError::render(format!("the React render result did not decode: {err}"))
        })?;
        match envelope.value {
            Some(html) if envelope.ok => Ok(RenderOutput {
                html,
                eval_ms: started.elapsed().as_millis(),
            }),
            _ => Err(RuntimeError::render(
                envelope
                    .error
                    .unwrap_or_else(|| "unknown runtime error".to_string()),
            )),
        }
    }

    /// **Discard this engine's JS realm and build a fresh one on the SAME
    /// runtime.** SANDGATE-A's confinement mechanism: the engine pool calls it
    /// after every checkout on which third-party code could have run.
    ///
    /// 🔑 A `Context` owns the intrinsics (`Object.prototype`, `JSON`, …) and the
    /// globals, which is the entire mutable surface a third-party package can
    /// poison. The `Runtime` owns the allocator, the atom table and the shape
    /// table — the expensive warm state. Dropping only the context therefore
    /// throws away exactly the attack surface and keeps exactly the investment.
    ///
    /// ⚠️ TODO 10.0 rejects "a realm per request" as killing the warm arena.
    /// That reads the ownership backwards: the arena is attached to the runtime,
    /// which this does not touch. Whether it is *affordable* is a separate
    /// question, and a measured one — see `tests/realm_reset_cost.rs`.
    ///
    /// Every module must be re-registered afterwards: module records live in the
    /// context that evaluated them, so `loaded_module_hashes` is cleared too.
    pub fn reset_realm(&mut self) -> RuntimeResult<()> {
        self.rebuild_realm(|_| Ok(()))
    }

    /// Discard the realm **and re-register modules inside the same arena
    /// bracket** — the only correct way to do it.
    ///
    /// 🔴 **Measured, twice, because the obvious version leaks (SANDGATE G1).**
    /// `ArenaControl::in_request` is a ROUTING flag, not a region reset: outside
    /// a request, allocations land in the persistent bump, which is never freed
    /// while the engine lives (16 MB cap).
    ///
    /// | version | persistent growth | region exhausted after |
    /// |---|---|---|
    /// | no bracket | 366 KB / rebuild | ~45 rebuilds |
    /// | bracket around the context only | 16.7 KB / rebuild | ~980 rebuilds |
    /// | bracket around context **+ modules** | ~0.7 KB / rebuild | — |
    ///
    /// The middle row is the trap: it looks like a fix and is still a leak, just
    /// a slower one. `load_module_with_spec` does not bracket — correctly, since
    /// boot-time modules SHOULD be persistent — so a *re*-registration after a
    /// reset must be bracketed by the caller. Taking the registration as a
    /// closure is what makes that unforgettable rather than a comment somebody
    /// has to obey.
    ///
    /// Module records live in the context that evaluated them, so everything the
    /// engine had must be registered again inside `register`.
    pub fn rebuild_realm<F>(&mut self, register: F) -> RuntimeResult<()>
    where
        F: FnOnce(&mut Self) -> RuntimeResult<()>,
    {
        self.arena.begin_request();

        // 📏 **Suspend the collector for the rebuild only.** A GC here walks the
        // whole prelude and every re-registered module — freshly allocated, all
        // still live — and frees nothing. Measured at **−14.7%** on a confined
        // Radix rebuild (1.486 → 1.267 ms).
        //
        // 🔴 And *only* for the rebuild. Leaving it relaxed made renders **777%
        // slower** and the request worse overall, because the premise it was
        // raised on is false: the `Context` is discarded, but the **heap belongs
        // to the `Runtime`** and survives every rebuild, so render garbage
        // accumulates in it. That is the mirror image of the ownership mistake
        // SANDGATE's own notes corrected once already — the arena, atom and
        // shape tables are the runtime's; intrinsics and globals are the
        // context's. Restored below, in the same bracket as the arena.
        if let Some(runtime) = self.runtime.as_ref() {
            runtime.set_gc_threshold(REBUILD_GC_THRESHOLD);
        }

        let held_before = self.arena.system_live_bytes();
        let mut made = 0usize;
        let outcome = {
            // 🔑 **Build, then swap — never drop, then build.**
            //
            // The first version dropped the context up front, so a replay that
            // failed halfway left the engine *initialised and empty*: every
            // later render on it fails with a missing-module error naming a
            // package, and a pooled engine in that state serves 500s for the
            // life of the process. The two contexts share the runtime, so
            // holding the old one open while the new one is built costs one
            // extra context for the duration of a rebuild and makes the whole
            // operation all-or-nothing.
            let previous_context = self.context.take();
            let previous_hashes = std::mem::take(&mut self.loaded_module_hashes);
            let previous_records = self.records.borrow_mut().set_aside();
            self.initialized = false;
            self.bootstrap = self.bootstrap_retained.as_ref().map(Rc::clone);

            match self.ensure_initialized().and_then(|()| register(self)) {
                Ok(()) => {
                    made = self.arena.system_live_bytes().saturating_sub(held_before);
                    // Dropped INSIDE the arena bracket, like everything else a
                    // rebuild touches — see the growth table above.
                    drop(previous_context);
                    Ok(())
                }
                Err(err) => {
                    self.context = previous_context;
                    self.loaded_module_hashes = previous_hashes;
                    *self.records.borrow_mut() = previous_records;
                    self.initialized = self.context.is_some();
                    Err(err)
                }
            }
        };
        if let Some(runtime) = self.runtime.as_ref() {
            runtime.set_gc_threshold(self.gc_threshold);
        }
        // The old realm's objects name each other, so dropping it frees little of
        // it: the collector does. What is live beyond the new realm is what is
        // left of the old, and a large one is not left for a render to collect.
        if outcome.is_ok()
            && self.arena.system_live_bytes() > made.saturating_add(BOUNDARY_GC_SLACK)
        {
            self.collect_garbage();
        }
        self.arena.end_request();
        outcome
    }

    /// Raise the runtime's GC threshold — the live-bytes mark at which `QuickJS`
    /// stops and collects.
    ///
    /// # Why an embedder would, and why albedo especially
    ///
    /// A collection walks everything reachable. During a realm rebuild that is
    /// the entire prelude plus every re-registered module — all of it freshly
    /// allocated and all of it still live — so the collector marks the whole
    /// graph and frees nothing. Ordinary embedders accept that as the price of
    /// bounded memory.
    ///
    /// 🔑 **Albedo can say something stronger: under SANDGATE the context is
    /// discarded at the end of the request anyway.** Garbage collected inside a
    /// realm that is about to be dropped wholesale is work with no consumer —
    /// the drop reclaims it either way. Memory stays bounded by the arena's own
    /// caps and by the rebuild, not by the collector.
    ///
    /// Takes effect for the current runtime and survives `rebuild_realm`, which
    /// keeps the `Runtime` and replaces only the `Context`.
    pub fn set_gc_threshold(&mut self, bytes: usize) {
        self.gc_threshold = bytes;
        if let Some(runtime) = self.runtime.as_ref() {
            runtime.set_gc_threshold(bytes);
        }
    }

    /// Snapshot of the request-scoped bump arena that backs the `QuickJS` runtime.
    pub fn arena_stats(&self) -> ArenaStats {
        self.arena.stats()
    }

    pub fn prewarm(&mut self) {
        if self.initialized {
            return;
        }
        let _ = self.ensure_initialized();
    }

    pub const fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// Enter explicit warm-up mode: until [`Self::end_warmup`], every render and
    /// handler eval runs in persistent (non-reset) arena mode regardless of how
    /// many operations have already run. Use this to warm an engine with a known
    /// set of components whose interned `QuickJS` state (shapes/atoms) must live in
    /// the persistent region before the engine starts serving request-scoped work.
    /// See [`ARENA_WARMUP_RENDERS`] for the implicit, counter-based alternative.
    pub const fn begin_warmup(&mut self) {
        self.force_persistent = true;
    }

    /// Leave explicit warm-up mode and arm request-scoped reset for all subsequent
    /// work. Advances the warm-up counter past [`ARENA_WARMUP_RENDERS`] so the
    /// implicit window can't reopen and re-admit a persistent render after the
    /// engine has been declared hot.
    pub fn end_warmup(&mut self) {
        self.force_persistent = false;
        self.renders_done = self.renders_done.max(ARENA_WARMUP_RENDERS);
        self.used.clear();
    }

    /// A1 · host-object bridge — run a TSX event handler / server `action()`
    /// body under `QuickJS` and collect the slot-write and broadcast effects it
    /// produced, in source order.
    ///
    /// Unlike [`RuntimeEngine::render_component`], which lowers a component to
    /// HTML, this evaluates a handler body for its *effects*: `setX(v)` calls
    /// become [`HandlerEffect::SlotSet`], `broadcast(topic, v)` calls become
    /// [`HandlerEffect::Broadcast`]. Each lowers to the same
    /// [`crate::ir::opcode::Instruction::SlotSet`] the action dispatcher already
    /// ships, so the wire shape matches the pure-Rust handler path exactly —
    /// the difference is that the body now runs in a full JS engine, so loops,
    /// `try`/`catch`, array methods, and anything else the pure-Rust
    /// interpreter rejected just work.
    ///
    /// A throw inside the body surfaces as a loud `RenderError` rather than a
    /// silently dropped effect.
    ///
    /// Returns both the body's side-effects and its completion value (a form
    /// action's validation return); see [`HandlerOutcome`]. The result rides the
    /// same copied-out JSON string as the effects — no extra engine round-trip.
    ///
    /// Runs under the same request-scoped arena discipline as a render: after
    /// warmup the body bump-allocates into the request region, the effect JSON
    /// is copied out into Rust, then the boundary reset reclaims the region.
    pub fn eval_handler(
        &mut self,
        entry: &str,
        invocation: &HandlerInvocation,
    ) -> RuntimeResult<HandlerOutcome> {
        match self.eval_handler_run(entry, invocation)? {
            HandlerRun::Completed(outcome) => Ok(outcome),
            HandlerRun::Suspended { pending, .. } => Err(RuntimeError::render(format!(
                "handler '{entry}' called fetch() ({} request(s) staged) on a path that cannot \
                 replay it; use `eval_handler_run` and drive the passes",
                pending.len()
            ))),
        }
    }

    /// APERTURE A2 · one pass of a handler body — completion **or** a request
    /// for I/O.
    ///
    /// [`Self::eval_handler`] is this with the second case declared impossible,
    /// which is right for every caller that has no journal to replay against.
    pub fn eval_handler_run(
        &mut self,
        entry: &str,
        invocation: &HandlerInvocation,
    ) -> RuntimeResult<HandlerRun> {
        self.ensure_initialized()?;
        let script = build_handler_script(invocation)?;
        let origin = self.take_replay_origin();
        let scope = self.request_scope.take();
        let random = Rc::clone(&self.random);

        let scoped = !self.force_persistent && self.renders_done >= ARENA_WARMUP_RENDERS;
        self.renders_done = self.renders_done.saturating_add(1);
        if scoped {
            self.arena.begin_request();
        }
        let context = self.context.as_ref().ok_or_else(|| {
            RuntimeError::init("QuickJS context missing after initialization".to_string())
        })?;
        let journal_json = match (invocation.promise_form, invocation.journal) {
            (false, _) => None,
            (true, None) => Some("[]".to_string()),
            (true, Some(journal)) => Some(journal.to_string()),
        };
        let seeded = invocation
            .journal
            .and_then(serde_json::Value::as_array)
            .map_or(0, |steps| u32::try_from(steps.len()).unwrap_or(u32::MAX));
        let rejections = Rc::clone(&self.rejections);
        // Run every queued job, or stop at the deadline. Each job can be too
        // short for the interrupt poll to catch, so the clock is read here too.
        let run_jobs = |ctx: &Ctx<'_>| -> RuntimeResult<()> {
            while ctx.execute_pending_job() {
                if self.deadline.get().is_some_and(|at| Instant::now() >= at) {
                    self.interrupted.set(true);
                    self.jobs_abandoned.set(true);
                    return Err(RuntimeError::render(format!(
                        "handler '{entry}' failed to execute: it ran past its deadline"
                    )));
                }
            }
            Ok(())
        };
        let eval_result = context.with(|ctx| -> RuntimeResult<HandlerPass> {
            let globals = ctx.globals();
            let failed = |what: &str, err: rquickjs::Error| {
                RuntimeError::render(format!("handler '{entry}' {what}: {err}"))
            };
            // What an earlier render left queued runs before this action can be
            // charged with its writes, its calls or its failures.
            run_jobs(&ctx)?;
            let web = WebPass::open(&ctx, origin, &random, scope)
                .map_err(|err| failed("could not open its pass", err))?;
            // The pass a body's own calls and its helpers' are staged in: the
            // same prologue middleware and jobs open, closed on every exit.
            let mut open: Option<(Option<rquickjs::Value>, Option<Function>)> = None;
            let mut begun = Ok(());
            if let Some(journal) = journal_json {
                let begin: Function = globals
                    .get("__ALBEDO_MIDDLEWARE_BEGIN")
                    .map_err(|err| failed("has no pass prologue", err))?;
                // 🔑 Captured and restored by the HOST — see `restore_fetch`.
                let previous: Option<rquickjs::Value> = if globals
                    .contains_key("fetch")
                    .map_err(|err| failed("could not read `fetch`", err))?
                {
                    Some(
                        globals
                            .get("fetch")
                            .map_err(|err| failed("could not read `fetch`", err))?,
                    )
                } else {
                    None
                };
                match begin.call::<_, Function>(("this action", journal, web.handle.clone())) {
                    Ok(finish) => open = Some((previous, Some(finish))),
                    Err(err) => {
                        open = Some((previous, None));
                        begun = Err(failed("could not begin its pass", err));
                    }
                }
            }

            rejections.armed.set(true);
            let envelope = begun.and_then(|()| {
                let verdict: Function = ctx
                    .eval(script.as_str())
                    .map_err(|err| failed("failed to execute", err))?;
                // Every job, not only the ones the body waits for: what an
                // un-awaited helper goes on to write is part of this action.
                run_jobs(&ctx)?;
                while verdict
                    .call::<(), String>(())
                    .is_ok_and(|state| state == "open")
                    && web.tick()
                {
                    run_jobs(&ctx)?;
                }
                let reason = rejections.first(&ctx);
                verdict
                    .call::<(bool, Option<rquickjs::Value>), String>((reason.is_some(), reason))
                    .map_err(|err| failed("failed to execute", err))
            });
            rejections.armed.set(false);
            rejections.open.borrow_mut().clear();

            let mut staged = None;
            let mut restored = true;
            if let Some((previous, finish)) = open {
                restored = restore_fetch(&globals, previous);
                if let Some(finish) = finish {
                    staged = Some(
                        finish
                            .call::<(), String>(())
                            .map_err(|err| failed("could not close its pass", err)),
                    );
                }
            }
            Ok(HandlerPass {
                envelope,
                staged,
                restored,
                unfired: web.unfired(),
                diverged: web.failure(),
                set_cookies: web.cookies(),
            })
        });
        if scoped {
            self.end_request_scope();
        }

        let mut pass = eval_result?;
        self.set_cookies = std::mem::take(&mut pass.set_cookies);
        if !pass.restored {
            self.confine()?;
            return Err(RuntimeError::render(format!(
                "handler '{entry}' made the realm's `fetch` unrestorable; the engine's realm was \
                 rebuilt"
            )));
        }
        if let Some(diverged) = pass.diverged {
            return Err(RuntimeError::render(format!(
                "handler '{entry}' failed: {diverged}"
            )));
        }
        let envelope_json = pass.envelope?;
        let staged = match pass.staged {
            Some(json) => serde_json::from_str::<MiddlewareStaged>(&json?).map_err(|err| {
                RuntimeError::render(format!(
                    "handler '{entry}' staged an unreadable request: {err}"
                ))
            })?,
            None => MiddlewareStaged {
                pending: Vec::new(),
                refused: None,
            },
        };
        if let Some(hook) = staged.refused {
            return Err(RuntimeError::render(format!(
                "handler '{entry}' refused: the JS realm has '{hook}' installed, which can \
                 rewrite the body of a request it stages. The app or one of its packages \
                 patched a JavaScript built-in, so the request was not sent."
            )));
        }
        let run = decode_handler_run(entry, &envelope_json, staged.pending, seeded)?;
        // Said only of a body that sets timers itself: service clients leave
        // housekeeping ones behind every time, and nobody can act on those.
        if pass.unfired > 0
            && matches!(run, HandlerRun::Completed(_))
            && invocation.body.contains("setTimeout")
        {
            eprintln!(
                "[warn] {entry} finished before a setTimeout callback ran, and it will not run \
                 now. Await the timer."
            );
        }
        Ok(run)
    }

    /// Shared body for [`RuntimeEngine::render_component`] and
    /// [`RuntimeEngine::render_component_with_host`]. `host_json = None` renders
    /// with no seed (every hook uses its initial) — byte-identical to the
    /// pre-bridge behaviour, so the host-unaware path is untouched.
    ///
    /// When a `host` envelope is present it is installed as
    /// `globalThis.__ALBEDO_HOST` for the duration of the render: `useState`
    /// pairs its positional call with `host.state[idx]` (falling back to the
    /// call's initial when the seed omits that index), and
    /// `useSharedSlot("topic")` reads `host.shared[topic]`. This is what lets a
    /// server render reflect the *current* slot-store / broadcast values rather
    /// than always re-rendering from each hook's initial. A malformed seed
    /// surfaces as a loud render error rather than silently rendering initials.
    fn render_component_inner(
        &mut self,
        entry: &str,
        props_json: &str,
        host_json: Option<&str>,
    ) -> RuntimeResult<RenderOutput> {
        match self.render_component_journaled(entry, props_json, host_json, None)? {
            RenderRun::Done(output) => Ok(output),
            // Without a journal nothing is staged, so this arm is unreachable.
            RenderRun::Suspended { .. } => Err(RuntimeError::render(format!(
                "component '{entry}' awaited a call on a path that makes none"
            ))),
        }
    }

    /// T-0116 · render with a query journal: `Some(journal_json)` opens a query
    /// pass seeded with the answers so far, and a render that awaits a read the
    /// journal cannot answer comes back [`RenderRun::Suspended`] with every read
    /// it staged. `None` renders as before: a read then rejects in the realm.
    ///
    /// # Errors
    /// As a render: the component threw, or the realm failed.
    pub fn render_component_journaled(
        &mut self,
        entry: &str,
        props_json: &str,
        host_json: Option<&str>,
        journal_json: Option<&str>,
    ) -> RuntimeResult<RenderRun> {
        self.hold(entry)?;

        // Movement III: after a short warmup (during which QuickJS finishes allocating its
        // retained, data-dependent runtime-global tables into the persistent region),
        // everything a render allocates is bump-allocated into the request region. The
        // result string is copied out into Rust below, then a single cycle-collection pass
        // drops any cyclic request garbage so the O(1) reset can reclaim the region with
        // nothing left referencing it.
        let scoped = !self.force_persistent && self.renders_done >= ARENA_WARMUP_RENDERS;
        self.renders_done = self.renders_done.saturating_add(1);
        if scoped {
            self.arena.begin_request();
        }
        let host_arg = host_json.unwrap_or("").to_string();
        let origin = self.take_replay_origin();
        let scope = self.request_scope.take();
        let random = Rc::clone(&self.random);
        let eval_start = Instant::now();
        let context = self.context.as_ref().ok_or_else(|| {
            RuntimeError::init("QuickJS context missing after initialization".to_string())
        })?;
        let render_result = context.with(|ctx| {
            let globals = ctx.globals();
            let render_fn: Function = globals.get("__ALBEDO_RENDER_COMPONENT").map_err(|err| {
                RuntimeError::render(format!(
                    "reusable render function missing for component '{entry}': {err}"
                ))
            })?;

            let call = || {
                render_fn.call::<(String, String, String), MaybePromise>((
                    entry.to_string(),
                    props_json.to_string(),
                    host_arg,
                ))
            };
            // An async server component returns a promise of its envelope;
            // settling drives the job queue here, on the server. A synchronous
            // one is already settled. One that can go no further yields
            // `WouldBlock`: with calls staged that is a suspension, without them
            // a loud render error.
            let ended = match journal_json {
                Some(journal) => {
                    let web = WebPass::open(&ctx, origin, &random, scope).map_err(|err| {
                        RuntimeError::render(format!(
                            "could not open the pass for '{entry}': {err}"
                        ))
                    })?;
                    run_pass(&ctx, &web, "page", journal, call)
                }
                None => Ok(PassEnd {
                    settled: call().and_then(|maybe| maybe.finish::<String>()),
                    staged: Ok(NOTHING_STAGED.to_string()),
                    restored: true,
                    diverged: None,
                    set_cookies: Vec::new(),
                }),
            };
            // However it ended: this request's seed must not reach the next one.
            globals
                .get::<_, Function>("__ALBEDO_END_RENDER")
                .and_then(|end| end.call::<(), ()>(()))
                .map_err(|err| {
                    RuntimeError::render(format!("could not end the render of '{entry}': {err}"))
                })?;
            ended
        });
        let eval_ms = eval_start.elapsed().as_millis();

        if scoped {
            self.end_request_scope();
        }

        let (settled, pending) = self.close_pass(entry, render_result?)?;
        let envelope_json = match settled {
            Err(rquickjs::Error::WouldBlock) if !pending.is_empty() => {
                return Ok(RenderRun::Suspended { pending });
            }
            Err(err) => {
                return Err(RuntimeError::render(format!(
                    "failed to resolve render result for component '{entry}': {err}"
                )))
            }
            Ok(json) => json,
        };
        let envelope: RenderEnvelope = serde_json::from_str(&envelope_json).map_err(|err| {
            RuntimeError::render(format!(
                "failed to decode render result envelope for '{entry}': {err}"
            ))
        })?;

        if envelope.ok {
            let html = envelope.value.ok_or_else(|| {
                RuntimeError::render(format!(
                    "render script for '{entry}' returned success without value"
                ))
            })?;
            Ok(RenderRun::Done(RenderOutput { html, eval_ms }))
        } else {
            let message = envelope
                .error
                .unwrap_or_else(|| "unknown runtime error".to_string());
            Err(map_render_error(entry, &message))
        }
    }

    /// Check what a pass left behind and hand back how it settled and what it
    /// staged. A realm whose `fetch` could not be put back is rebuilt.
    fn close_pass(
        &mut self,
        entry: &str,
        end: PassEnd,
    ) -> RuntimeResult<(
        rquickjs::Result<String>,
        Vec<crate::runtime::bridge::PendingStep>,
    )> {
        self.set_cookies = end.set_cookies;
        if !end.restored {
            // The realm still answers `fetch` with this request's journal.
            self.confine()?;
            return Err(RuntimeError::render(format!(
                "'{entry}' made the realm's `fetch` unrestorable; the engine's realm was rebuilt"
            )));
        }
        if let Some(diverged) = end.diverged {
            return Err(RuntimeError::render(format!(
                "'{entry}' failed: {diverged}"
            )));
        }
        let staged: MiddlewareStaged = serde_json::from_str(&end.staged?).map_err(|err| {
            RuntimeError::render(format!("'{entry}' staged an unreadable request: {err}"))
        })?;
        if let Some(hook) = staged.refused {
            return Err(answer_refusal(entry, &hook));
        }
        Ok((
            end.settled,
            crate::runtime::bridge::lower_steps(staged.pending),
        ))
    }

    /// Gate 2 · B slice 3 — evaluate a route module's `generateMetadata(props)`
    /// export to its raw metadata object. `Ok(None)` when the module declares no
    /// such export (the common case — the static `<head>` stands); `Ok(Some)`
    /// with the resolved object otherwise. An `async generateMetadata` is driven
    /// to settlement here, the same way an async server component is awaited
    /// during render. A throw inside `generateMetadata` surfaces as a loud
    /// render error rather than a silent empty head.
    pub fn eval_route_metadata(
        &mut self,
        entry: &str,
        props_json: &str,
    ) -> RuntimeResult<Option<serde_json::Value>> {
        match self.eval_route_metadata_journaled(entry, props_json, None)? {
            MetadataRun::Done(value) => Ok(value),
            MetadataRun::Suspended { .. } => Err(RuntimeError::render(format!(
                "generateMetadata for '{entry}' called out on a path that answers nothing"
            ))),
        }
    }

    /// [`Self::eval_route_metadata`], as one pass against a journal: it may call
    /// out as the page itself does.
    ///
    /// # Errors
    /// It threw, or the realm failed.
    pub fn eval_route_metadata_journaled(
        &mut self,
        entry: &str,
        props_json: &str,
        journal_json: Option<&str>,
    ) -> RuntimeResult<MetadataRun> {
        self.hold(entry)?;
        let origin = self.take_replay_origin();
        let scope = self.request_scope.take();
        let random = Rc::clone(&self.random);

        // Same request-arena discipline as a render: after warmup, everything
        // the eval allocates is bump-allocated into the request region and reset
        // in O(1) once the result string is copied out.
        let scoped = !self.force_persistent && self.renders_done >= ARENA_WARMUP_RENDERS;
        self.renders_done = self.renders_done.saturating_add(1);
        if scoped {
            self.arena.begin_request();
        }

        let context = self.context.as_ref().ok_or_else(|| {
            RuntimeError::init("QuickJS context missing after initialization".to_string())
        })?;
        let eval_result = context.with(|ctx| {
            let eval_fn: Function = ctx.globals().get("__ALBEDO_EVAL_METADATA").map_err(|err| {
                RuntimeError::render(format!(
                    "metadata eval function missing for route '{entry}': {err}"
                ))
            })?;
            let call = || {
                eval_fn.call::<(String, String), MaybePromise>((
                    entry.to_string(),
                    props_json.to_string(),
                ))
            };
            match journal_json {
                Some(journal) => {
                    let web = WebPass::open(&ctx, origin, &random, scope).map_err(|err| {
                        RuntimeError::render(format!(
                            "could not open the pass for '{entry}': {err}"
                        ))
                    })?;
                    run_pass(&ctx, &web, "generateMetadata", journal, call)
                }
                None => Ok(PassEnd {
                    settled: call().and_then(|maybe| maybe.finish::<String>()),
                    staged: Ok(NOTHING_STAGED.to_string()),
                    restored: true,
                    diverged: None,
                    set_cookies: Vec::new(),
                }),
            }
        });

        if scoped {
            self.end_request_scope();
        }

        let (settled, pending) = self.close_pass(entry, eval_result?)?;
        let envelope_json = match settled {
            Err(rquickjs::Error::WouldBlock) if !pending.is_empty() => {
                return Ok(MetadataRun::Suspended { pending });
            }
            Err(err) => {
                return Err(RuntimeError::render(format!(
                    "failed to resolve generateMetadata for '{entry}': {err}"
                )))
            }
            Ok(json) => json,
        };
        let envelope: MetadataEnvelope = serde_json::from_str(&envelope_json).map_err(|err| {
            RuntimeError::render(format!(
                "failed to decode generateMetadata envelope for '{entry}': {err}"
            ))
        })?;

        if envelope.ok {
            Ok(MetadataRun::Done(
                envelope.value.filter(|value| !value.is_null()),
            ))
        } else {
            let message = envelope
                .error
                .unwrap_or_else(|| "unknown generateMetadata error".to_string());
            Err(map_render_error(entry, &message))
        }
    }

    /// 15.6 · run one pass of the project's middleware against one request.
    ///
    /// `request_json` is the frozen request object the body receives and
    /// `user_json` its principal (`null` when anonymous). `journal_json` is the
    /// APERTURE journal as [`crate::aperture::Journal::to_script_value`] renders
    /// it — `[]` on a first pass.
    ///
    /// A pass either completes with the body's raw return value (`null` for
    /// "returned nothing"), which the server validates with
    /// `middleware::outcome::decode`, or **suspends** with the `fetch()` calls
    /// it could not answer from the journal. See the glue's `fetch` for why a
    /// suspension is a promise that never settles rather than a thrown sentinel.
    ///
    /// # Errors
    /// The entry is not loaded, has no default export function, threw, did not
    /// settle for a reason other than a staged `fetch()`, or returned while a
    /// `fetch()` it started was still unanswered.
    pub fn eval_middleware(
        &mut self,
        entry: &str,
        request_json: &str,
        user_json: &str,
        journal_json: &str,
    ) -> RuntimeResult<MiddlewareRun> {
        self.eval_answer(
            ("middleware", "__ALBEDO_EVAL_MIDDLEWARE"),
            entry,
            (request_json, user_json),
            journal_json,
        )
    }

    /// Run one pass of an endpoint: the function `entry` exports under the
    /// request's method. The same protocol as [`Self::eval_middleware`]; the value
    /// is the answer it gave — `{ status, headers, body, b64 }`.
    ///
    /// # Errors
    /// The endpoint threw, answered with something that is not a `Response`, never
    /// settled, or asked for something else than it did on an earlier pass.
    pub fn eval_endpoint(
        &mut self,
        entry: &str,
        request_json: &str,
        context_json: &str,
        journal_json: &str,
    ) -> RuntimeResult<MiddlewareRun> {
        self.eval_answer(
            ("endpoint", "__ALBEDO_EVAL_ENDPOINT"),
            entry,
            (request_json, context_json),
            journal_json,
        )
    }

    /// One pass of a body that decides an answer to a request. `what` names it in
    /// errors, `glue` is the prelude function that calls it.
    fn eval_answer(
        &mut self,
        (what, glue): (&str, &str),
        entry: &str,
        (request_json, context_json): (&str, &str),
        journal_json: &str,
    ) -> RuntimeResult<MiddlewareRun> {
        self.hold(entry)?;
        let origin = self.take_replay_origin();
        let scope = self.request_scope.take();
        let random = Rc::clone(&self.random);

        let scoped = !self.force_persistent && self.renders_done >= ARENA_WARMUP_RENDERS;
        self.renders_done = self.renders_done.saturating_add(1);
        if scoped {
            self.arena.begin_request();
        }

        let context = self.context.as_ref().ok_or_else(|| {
            RuntimeError::init("QuickJS context missing after initialization".to_string())
        })?;
        let eval_result = context.with(|ctx| {
            let web = WebPass::open(&ctx, origin, &random, scope).map_err(|err| {
                RuntimeError::render(format!("{what} '{entry}' could not open its pass: {err}"))
            })?;
            let eval_fn: Function = ctx.globals().get(glue).map_err(|err| {
                RuntimeError::render(format!("{what} eval function missing: {err}"))
            })?;
            run_pass(&ctx, &web, entry, journal_json, || {
                eval_fn.call::<(String, String, String), MaybePromise>((
                    entry.to_string(),
                    request_json.to_string(),
                    context_json.to_string(),
                ))
            })
        });

        if scoped {
            self.end_request_scope();
        }

        let (settled, pending) = self.close_pass(entry, eval_result?)?;
        let journal_len = serde_json::from_str::<Vec<serde_json::Value>>(journal_json)
            .map_or(0, |steps| steps.len());

        match settled {
            Err(rquickjs::Error::WouldBlock) if !pending.is_empty() => {
                Ok(MiddlewareRun::Suspended {
                    journal_len: u32::try_from(journal_len).unwrap_or(u32::MAX),
                    pending,
                })
            }
            Err(rquickjs::Error::WouldBlock) => Err(RuntimeError::render(format!(
                "{what} '{entry}' did not settle — it awaited something that can never \
                 resolve during a request (a promise nothing resolves)"
            ))),
            Err(err) => Err(RuntimeError::render(format!(
                "failed to invoke {what} '{entry}': {err}"
            ))),
            Ok(envelope_json) if !pending.is_empty() => {
                if let Some(thrown) = thrown_error(&envelope_json) {
                    return Err(RuntimeError::render(format!(
                        "{what} '{entry}' threw: {thrown}"
                    )));
                }
                Err(RuntimeError::render(format!(
                    "{what} '{entry}' returned while {} fetch() call(s) it \
                     started were still unanswered. Await every one a {what} makes — a \
                     fire-and-forget call would be issued after the response it was meant to \
                     inform",
                    pending.len()
                )))
            }
            Ok(envelope_json) => {
                let envelope: MiddlewareEnvelope =
                    serde_json::from_str(&envelope_json).map_err(|err| {
                        RuntimeError::render(format!(
                            "failed to decode the result of {what} '{entry}': {err}"
                        ))
                    })?;
                if let Some(hook) = envelope.refused {
                    return Err(answer_refusal(entry, &hook));
                }
                if envelope.ok {
                    Ok(MiddlewareRun::Completed(
                        envelope.value.unwrap_or(serde_json::Value::Null),
                    ))
                } else {
                    Err(RuntimeError::render(format!(
                        "{what} '{entry}' threw: {}",
                        envelope
                            .error
                            .unwrap_or_else(|| "unknown error".to_string())
                    )))
                }
            }
        }
    }

    /// Close a request-scoped arena bracket, collecting only if request-time
    /// memory has grown past [`BOUNDARY_GC_SLACK`] since the last collection.
    fn end_request_scope(&mut self) {
        let live = self.arena.system_live_bytes();
        if live < self.gc_floor {
            self.gc_floor = live;
        }
        if live > self.gc_floor.saturating_add(BOUNDARY_GC_SLACK) {
            self.collect_garbage();
        }
        self.arena.end_request();
    }

    /// Collect what the last job left, if it left much. The pool calls this once
    /// the job's result has been sent.
    pub fn settle(&mut self) {
        self.end_request_scope();
    }

    /// Run a full cycle collection now, and measure future growth from here.
    ///
    /// The request path no longer does this per request (see
    /// [`BOUNDARY_GC_SLACK`]); a caller that needs a settled heap — a leak
    /// check, a memory report — asks for one.
    pub fn collect_garbage(&mut self) {
        if let Some(runtime) = self.runtime.as_ref() {
            runtime.run_gc();
        }
        self.gc_floor = self.arena.system_live_bytes();
    }

    fn ensure_initialized(&mut self) -> RuntimeResult<()> {
        if self.initialized {
            return Ok(());
        }

        let arena = self.arena.clone();
        let deadline = Rc::clone(&self.deadline);
        let interrupted = Rc::clone(&self.interrupted);
        if self.runtime.is_none() {
            let runtime = create_runtime(arena).map_err(|err| {
                RuntimeError::init(format!("QuickJS runtime creation failed: {err}"))
            })?;
            // How deep JS may recurse before it gets a `stack overflow` error.
            // QuickJS's default is 1 MiB — and Windows gives a process's main
            // thread 1 MiB of stack *in total*, where `albedo build`, boot-time
            // island renders and `albedo test` run engines. Recursion there
            // overflowed the native stack before QuickJS's check fired, and the
            // whole process died. Half the smallest stack an engine runs on.
            runtime.set_max_stack_size(JS_STACK_LIMIT);
            // Installed once, on the runtime — which outlives every realm
            // rebuild — so a confined engine keeps it.
            runtime.set_interrupt_handler(Some(Box::new(move || {
                let stop = deadline.get().is_some_and(|at| Instant::now() >= at);
                if stop {
                    interrupted.set(true);
                }
                stop
            })));
            let rejections = Rc::clone(&self.rejections);
            runtime.set_host_promise_rejection_tracker(Some(Box::new(
                move |ctx, promise, reason, handled| {
                    rejections.track(&ctx, promise, reason, handled);
                },
            )));
            self.runtime = Some(runtime);
        }

        if self.context.is_none() {
            let runtime = self.runtime.as_ref().ok_or_else(|| {
                RuntimeError::init("QuickJS runtime missing after creation".to_string())
            })?;
            self.context = Some(create_context(runtime).map_err(|err| {
                RuntimeError::init(format!("QuickJS context creation failed: {err}"))
            })?);
        }

        let bootstrap = self
            .bootstrap
            .take()
            .unwrap_or_else(|| Rc::new(BootstrapPayload::default()));

        // 📏 **The prelude is the dominant cost of a request boundary**, and it
        // is only visible once confinement ships: 1.63 ms of a 2.27 ms confined
        // Radix request, against 0.64 ms for replaying all 55 npm artifacts
        // (`tests/sandgate_confine_cost.rs`). Gate 3.1 predicted this — "the
        // dominant term moves to B, the prelude rebuild" — and it is the reason
        // the fragments are built once and evaluated through the same bytecode
        // cache the module replay uses.
        let fragments = prelude_fragments(&bootstrap);
        let bytecode = &mut self.bytecode;
        let context = self.context.as_ref().ok_or_else(|| {
            RuntimeError::init("QuickJS context missing after initialization".to_string())
        })?;
        self.records.borrow_mut().forget();
        let records = &self.records;
        let random = Rc::clone(&self.random);
        context.with(|ctx| -> RuntimeResult<()> {
            install_console(&ctx)?;
            install_web_host(&ctx, &random, bytecode)?;
            crate::runtime::server_env::install(&ctx)
                .map_err(|err| RuntimeError::init(format!("failed to install process: {err}")))?;
            crate::runtime::confinement::install_record_loader(&ctx, records, bytecode).map_err(
                |err| RuntimeError::init(format!("failed to install the record loader: {err}")),
            )?;
            for fragment in fragments.iter() {
                crate::runtime::confinement::eval_prelude_fragment(&ctx, fragment, bytecode)
                    .map_err(|err| {
                        RuntimeError::init(format!(
                            "failed to install {}: {}",
                            fragment.name,
                            describe_js_error(&ctx, &err)
                        ))
                    })?;
            }
            crate::runtime::confinement::seal_record_loader(&ctx).map_err(|err| {
                RuntimeError::init(format!("failed to seal the record loader: {err}"))
            })
        })?;

        self.suspend_ledger = true;
        let preloads = (|engine: &mut Self| -> RuntimeResult<()> {
            for preload in &bootstrap.preloaded_libraries {
                engine.load_module(&preload.specifier, &preload.code)?;
            }
            Ok(())
        })(self);
        self.suspend_ledger = false;
        preloads?;

        self.initialized = true;
        Ok(())
    }

    /// [`RuntimeEngine::load_module`], plus the **project-relative** spec this
    /// module's rendered `data-albedo-id` anchors should be keyed to.
    ///
    /// `None` stamps nothing. That is the honest degradation for a module the
    /// caller cannot place in the project: no anchors is what shipped before
    /// this existed, whereas anchors hashed from the wrong string would name
    /// elements the opcode frame never mentions — a silent mis-binding instead
    /// of a visible absence.
    ///
    /// # Errors
    /// As [`RuntimeEngine::load_module`].
    pub fn load_module_with_spec(
        &mut self,
        specifier: &str,
        code: &str,
        stamp_module_spec: Option<&str>,
    ) -> RuntimeResult<()> {
        if code.len() > MAX_MODULE_SIZE {
            return Err(RuntimeError::load(
                LoadErrorKind::EngineFailure,
                format!(
                    "Module '{specifier}' exceeds maximum size limit of {MAX_MODULE_SIZE} bytes"
                ),
            ));
        }

        // The stamp spec is part of the compiled output, so it has to be part of
        // the idempotency key too — otherwise a module warmed without one (the
        // pool's boot warm) would keep its anchorless script forever, and the
        // request path's spec would be silently ignored.
        let mut code_hash = stable_source_hash(code);
        if let Some(spec) = stamp_module_spec {
            code_hash ^= stable_source_hash(spec).rotate_left(1);
        }
        if !self.used.contains(specifier) {
            self.used.insert(specifier.to_string());
        }
        if self.loaded_module_hashes.get(specifier).copied() == Some(code_hash) {
            return Ok(());
        }

        self.ensure_initialized()?;
        let script = crate::runtime::confinement::compiled_script(specifier, code_hash, || {
            compile_module_script_for_quickjs_with_spec(specifier, code, stamp_module_spec)
        })?;
        // Already here at this very source: an import woke it.
        let woken = self.records.borrow().woken().contains(specifier)
            && self
                .ledger
                .get(specifier)
                .is_some_and(|entry| entry.hash == code_hash);
        if !woken {
            let _ = self.records.borrow_mut().take(specifier);
            self.eval_module_script(specifier, &script)?;
        }

        self.loaded_module_hashes
            .insert(specifier.to_string(), code_hash);
        if !self.suspend_ledger {
            self.ledger
                .record(specifier, script, code_hash, Origin::Project);
        }
        Ok(())
    }

    /// Run a module's registration in the current realm.
    fn eval_module_script(&self, specifier: &str, script: &str) -> RuntimeResult<()> {
        let context = self.context.as_ref().ok_or_else(|| {
            RuntimeError::init("QuickJS context missing after initialization".to_string())
        })?;
        // A realm that has been rebuilt will be again: what is registered into
        // it must be freed with it, not kept for the engine's life.
        let scoped = self.ledger.stats().confinements > 0;
        if scoped {
            self.arena.begin_request();
        }
        let loaded = context.with(|ctx| {
            ctx.eval::<(), _>(script).map_err(|err| {
                RuntimeError::load(
                    LoadErrorKind::EngineFailure,
                    format!(
                        "failed to load module '{specifier}': {}",
                        describe_js_error(&ctx, &err)
                    ),
                )
            })
        });
        if scoped {
            self.arena.end_request();
        }
        loaded
    }

    /// Make sure the realm holds `entry`, which it may have left out.
    fn hold(&mut self, entry: &str) -> RuntimeResult<()> {
        self.ensure_initialized()?;
        let entry = entry_module(entry);
        if self.ledger.get(entry).is_some() && !self.used.contains(entry) {
            self.used.insert(entry.to_string());
        }
        let left_out = self.records.borrow_mut().take(entry);
        if let Some(left_out) = left_out {
            self.eval_module_script(entry, &left_out.script)?;
            self.loaded_module_hashes
                .insert(entry.to_string(), left_out.hash);
        }
        Ok(())
    }

    /// **SANDGATE-A · discard this realm and rebuild it from the ledger.**
    ///
    /// This is the request-boundary operation. Everything the engine had
    /// registered comes back — npm factories through cached bytecode, project
    /// modules as the scripts they were first evaluated as — and everything the
    /// realm *accumulated* does not: patched intrinsics, wrapped host globals,
    /// stashed props, module-level `Map`s.
    ///
    /// 🔑 **What this does and does not buy** (SANDGATE gate 2, 5/5): it erases
    /// an attacker's accumulated **data**, and nothing about their **code**. A
    /// package is installed because something imports it, so the next request's
    /// route pulls it back in and its body re-runs — before the handler it
    /// attacks. Confinement is a temporal bound, not a sandbox. The forging half
    /// is closed by SANDGATE-B (`__albedo_sealed`, and effect provenance), not
    /// by this.
    ///
    /// Cheap enough to run per request: gate 3.1 puts a confined Radix request
    /// at ≈2.7 ms against 2.0 ms with no npm at all.
    ///
    /// # Errors
    /// Propagates a rebuild or replay failure. The rebuild rolls back to the
    /// previous context, which still holds the prior request's state. The pool
    /// must replace that engine before serving another request; rollback is
    /// recovery of the engine's structure, not successful confinement.
    pub fn confine(&mut self) -> RuntimeResult<()> {
        if self.jobs_abandoned.get() {
            return Err(RuntimeError::init(
                "an action was stopped with work still queued on this engine".to_string(),
            ));
        }
        let mut outcome = ReplayOutcome::default();
        // The ledger is moved out for the duration so the replay can borrow the
        // engine mutably; nothing may re-record during a replay, and taking it
        // makes that structural rather than a rule.
        let ledger = std::mem::take(&mut self.ledger);
        // 📏 Taken, not rebuilt. `rebuild_realm` clears this map because a
        // generic caller may register a different world; a confinement replays
        // exactly the world that was there, so the map it had is the map it
        // ends with. Deriving it from the ledger instead allocated a fresh
        // `String` per module on every request.
        let mut hashes = std::mem::take(&mut self.loaded_module_hashes);
        // 🔑 **What the last request used, not all the app has.** A module's
        // imports run as it registers, so replaying every page's modules ran
        // every page's packages in every engine after every request: a page that
        // prints a name cost 146 ms in an app with 72 packages, and 64 of them
        // at once 5 GB. The rest are registered when something asks for them.
        let mut used = std::mem::take(&mut self.used);
        used.extend(self.records.borrow().woken().iter().cloned());
        let result = self.rebuild_realm(|engine| {
            outcome = engine.replay_ledger(&ledger, &used)?;
            Ok(())
        });
        self.ledger = ledger;
        // Restored on BOTH paths: on success it is the replayed set once what was
        // left out is taken from it, and on failure `rebuild_realm` rolled the
        // old realm back, where the same set is still loaded. Leaving it empty
        // after a rollback would silently re-evaluate every module on next use.
        if result.is_ok() {
            let ledger = &self.ledger;
            hashes.retain(|specifier, _| {
                used.contains(specifier)
                    || ledger
                        .get(specifier)
                        .is_none_or(|entry| entry.origin.is_third_party())
            });
        }
        self.loaded_module_hashes = hashes;
        if result.is_ok() {
            self.ledger.note_confinement(outcome);
        }
        result
    }

    /// Give this engine the app's npm records, to load as they are asked for.
    /// Replaces any it had.
    ///
    /// # Errors
    /// When a realm that had loaded from another library cannot be rebuilt.
    pub fn set_records(&mut self, library: &Arc<RecordLibrary>) -> RuntimeResult<()> {
        if self.records.borrow_mut().replace(library) {
            self.confine()?;
        }
        Ok(())
    }

    /// The keys of the records in `library` that do not compile.
    ///
    /// # Errors
    /// When an engine to compile them on cannot be made.
    pub fn broken_records(library: &RecordLibrary) -> RuntimeResult<Vec<String>> {
        if library.is_empty() {
            return Ok(Vec::new());
        }
        Self::new().with_ctx(|ctx| crate::runtime::confinement::broken_records(&ctx, library))
    }

    /// Re-evaluate every recorded registration into the current (fresh) realm.
    ///
    /// Of the app's own modules, those in `used`; the rest are left out of the
    /// realm until something asks for them.
    fn replay_ledger(
        &mut self,
        ledger: &ModuleLedger,
        used: &std::collections::HashSet<String>,
    ) -> RuntimeResult<ReplayOutcome> {
        let mut outcome = ReplayOutcome::default();
        if ledger.is_empty() {
            return Ok(outcome);
        }
        let context = self
            .context
            .as_ref()
            .ok_or_else(|| RuntimeError::init("realm replay ran without a context".to_string()))?;
        let (replayed, left_out): (Vec<_>, Vec<_>) = ledger
            .entries()
            .iter()
            .partition(|entry| entry.origin.is_third_party() || used.contains(&entry.specifier));
        {
            // Before anything runs: what is replayed may import what is not.
            let mut records = self.records.borrow_mut();
            for entry in left_out {
                records.leave_out(entry);
            }
        }
        let bytecode = &mut self.bytecode;
        context.with(|ctx| -> RuntimeResult<()> {
            for entry in replayed {
                let from_bytecode = crate::runtime::confinement::replay_entry(
                    &ctx, entry, bytecode,
                )
                .map_err(|err| {
                    RuntimeError::load(
                        LoadErrorKind::EngineFailure,
                        format!(
                            "rebuilding the sandbox failed to re-register '{}': {}",
                            entry.specifier,
                            describe_js_error(&ctx, &err)
                        ),
                    )
                })?;
                outcome.replayed += 1;
                if from_bytecode {
                    outcome.bytecode_hits += 1;
                } else {
                    outcome.source_replays += 1;
                }
            }
            Ok(())
        })?;
        outcome.total_refusals = self.bytecode.refusals() as u64;
        Ok(outcome)
    }

    /// True once any npm artifact has been registered on this engine — the
    /// **static half** of the dirty bit. Tracked in Rust, never in the realm:
    /// see [`ModuleLedger::holds_third_party`].
    #[must_use]
    pub fn holds_third_party_code(&self) -> bool {
        self.ledger.holds_third_party()
            || self
                .records
                .borrow()
                .library
                .as_ref()
                .is_some_and(|library| !library.is_empty())
    }

    /// **Does this realm need confining right now?**
    ///
    /// Registration is not execution. An npm artifact installs a lazy factory
    /// and nothing runs until something imports it, so a project that depends
    /// on Radix but serves a route that imports nothing has a realm no package
    /// has touched — and confining it costs the full replay to protect against
    /// nothing. Measured: 1.06 ms for the Radix corpus, on every request.
    ///
    /// The second half of the bit therefore comes from the realm, which is
    /// normally the wrong place to ask. It is safe here for one specific
    /// reason: [`crate::runtime::confinement::build_sealed_intrinsics_script`]
    /// exposes only a **setter**. A package can latch it (and pay for an extra
    /// rebuild) and has no way to clear it, so the worst a hostile package can
    /// do with it is make the server safer and slower.
    ///
    /// Fails **closed**: an unreadable realm is a realm we confine.
    #[must_use]
    pub fn third_party_code_ran(&self) -> bool {
        if !self.holds_third_party_code() {
            return false;
        }
        let Some(context) = self.context.as_ref() else {
            return true;
        };
        context.with(|ctx| {
            ctx.eval::<bool, _>(
                "typeof globalThis.__albedo_sealed === 'object' \
                 && globalThis.__albedo_sealed !== null \
                 && globalThis.__albedo_sealed.thirdPartyRan() === true",
            )
            .unwrap_or(true)
        })
    }

    /// Counters describing what confinement has actually done here.
    #[must_use]
    pub const fn confinement_stats(&self) -> crate::runtime::confinement::ConfinementStats {
        self.ledger.stats()
    }

    /// Number of registrations the replay ledger holds.
    #[must_use]
    pub const fn ledger_len(&self) -> usize {
        self.ledger.len()
    }

    /// Bytes retained for confinement: replay scripts plus compiled bytecode.
    #[must_use]
    pub fn confinement_resident_bytes(&self) -> (usize, usize) {
        (self.ledger.resident_bytes(), self.bytecode.resident_bytes())
    }
}

impl Default for QuickJsEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl RuntimeEngine for QuickJsEngine {
    fn init(&mut self, bootstrap: &BootstrapPayload) -> RuntimeResult<()> {
        if self.initialized {
            return Ok(());
        }
        let shared = Rc::new(bootstrap.clone());
        self.bootstrap = Some(Rc::clone(&shared));
        self.bootstrap_retained = Some(shared);
        self.ensure_initialized()
    }

    fn load_module(&mut self, specifier: &str, code: &str) -> RuntimeResult<()> {
        self.load_module_with_spec(specifier, code, None)
    }

    fn load_precompiled_module(
        &mut self,
        specifier: &str,
        compiled_script: &str,
        source_hash: u64,
    ) -> RuntimeResult<()> {
        if self.loaded_module_hashes.get(specifier).copied() == Some(source_hash) {
            return Ok(());
        }

        self.ensure_initialized()?;

        let context = self.context.as_ref().ok_or_else(|| {
            RuntimeError::init("QuickJS context missing after initialization".to_string())
        })?;
        context.with(|ctx| {
            ctx.eval::<(), _>(compiled_script).map_err(|err| {
                RuntimeError::load(
                    LoadErrorKind::EngineFailure,
                    format!(
                        "failed to load precompiled module '{specifier}': {}",
                        describe_js_error(&ctx, &err)
                    ),
                )
            })
        })?;

        self.loaded_module_hashes
            .insert(specifier.to_string(), source_hash);
        if !self.suspend_ledger {
            self.ledger.record(
                specifier,
                Arc::from(compiled_script),
                source_hash,
                Origin::ThirdParty,
            );
        }
        Ok(())
    }

    fn render_component(&mut self, entry: &str, props_json: &str) -> RuntimeResult<RenderOutput> {
        self.render_component_inner(entry, props_json, None)
    }

    fn render_component_with_host(
        &mut self,
        entry: &str,
        props_json: &str,
        host_json: &str,
    ) -> RuntimeResult<RenderOutput> {
        self.render_component_inner(entry, props_json, Some(host_json))
    }

    fn warm(&mut self) -> RuntimeResult<()> {
        self.ensure_initialized()?;
        let context = self.context.as_ref().ok_or_else(|| {
            RuntimeError::init("QuickJS context missing after initialization".to_string())
        })?;
        context.with(|ctx| {
            ctx.eval::<i32, _>("40 + 2")
                .map(|_| ())
                .map_err(|err| RuntimeError::init(format!("runtime warm-up failed: {err}")))
        })
    }
}

/// The realm prelude, in install order, as `(name, source)` pairs.
///
/// # Why this is a list and not ten `ctx.eval` calls
///
/// It was ten calls, and each one rebuilt its `format!`ed source from scratch —
/// on every realm rebuild, which SANDGATE-A now performs at every request
/// boundary. Naming the fragments turns the whole prelude into data that can be
/// built once per process, cached as bytecode, and replayed.
///
/// # Order is load-bearing, in three places
///
/// 1. **The sealed intrinsics are first.** They capture what the trust boundary serialises through,
///    and a capture taken after any other fragment captures whatever that fragment left behind.
/// 2. **The form contract precedes the helpers that read it.** `h()` only dereferences it at render
///    time, so this is not strictly required — but an engine that could observe a half-installed
///    contract renders forms with no CSRF input and says nothing, so the order is pinned rather
///    than left to chance.
/// 3. **The React host records run after the npm linker**, because they write into
///    `__ALBEDO_NPM_FACTORIES`. A package's `import 'react'` resolves to `albedo:host/react` on
///    both the server and the browser, which is what stops a React component library rendering as
///    the literal text `<[object Object]>` server-side while working perfectly in the browser.
///
/// The bootstrap-supplied fragments (the DOM shim, the runtime helpers) vary
/// per project, so the returned list is cached per bootstrap identity rather
/// than in a `static`.
fn build_prelude_fragments(bootstrap: &BootstrapPayload) -> Vec<PreludeFragment> {
    let mut fragments = vec![
        PreludeFragment::new(
            "the sealed intrinsics",
            crate::runtime::confinement::build_sealed_intrinsics_script(),
        ),
        PreludeFragment::new("the form contract", build_form_contract_script()),
        PreludeFragment::new("the markup contract", build_markup_contract_script()),
        PreludeFragment::new(
            "the JSX attribute table",
            crate::runtime::jsx_attributes::build_jsx_attribute_table_script(),
        ),
        // T-0093 · the `toLocaleString` shim rides in this fragment rather than
        // its own: each fragment costs a module load + evaluate per realm reset.
        // Before any project or package code, so it is the realm's method from
        // the first statement user code runs.
        PreludeFragment::new(
            "built-in runtime helpers",
            format!(
                "{}
{}
{}
{}
{}",
                WEB_GLOBALS,
                // T-0088 · quickjs-ng installs `DOMException` only in a
                // runtime's first realm, while its `atob` / `btoa` throw it in
                // every one. These replace all three, the same in every realm.
                crate::runtime::web_api::WEB_API,
                build_builtin_runtime_helpers_script(),
                SLOT_TEXT_RULE,
                crate::runtime::number_locale::build_number_locale_script()
            ),
        ),
    ];
    if !bootstrap.dom_shim_js.trim().is_empty() {
        fragments.push(PreludeFragment::new(
            "the DOM shim",
            bootstrap.dom_shim_js.clone(),
        ));
    }
    if !bootstrap.runtime_helpers_js.trim().is_empty() {
        fragments.push(PreludeFragment::new(
            "the project runtime helpers",
            bootstrap.runtime_helpers_js.clone(),
        ));
    }
    fragments.push(PreludeFragment::new(
        "the module table",
        "globalThis.__ALBEDO_MODULES = Object.create(null);".to_string(),
    ));
    fragments.push(PreludeFragment::new(
        "the npm module runtime helpers",
        build_npm_runtime_helpers_script(),
    ));
    fragments.push(PreludeFragment::new(
        "the React host records",
        crate::runtime::react_host::build_host_module_records_script(),
    ));
    fragments.push(PreludeFragment::new(
        "the reusable render function",
        build_render_function_script(),
    ));
    fragments
}

/// Process-wide cache of the prelude for the **default** bootstrap, which is
/// what every engine in a pool shares. A project-specific bootstrap (a DOM shim
/// or runtime helpers) misses this and builds its own list; the bytecode cache
/// downstream is per engine either way.
fn prelude_fragments(bootstrap: &BootstrapPayload) -> Rc<Vec<PreludeFragment>> {
    thread_local! {
        static DEFAULT_PRELUDE: std::cell::RefCell<Option<Rc<Vec<PreludeFragment>>>> =
            const { std::cell::RefCell::new(None) };
    }
    let is_default =
        bootstrap.dom_shim_js.trim().is_empty() && bootstrap.runtime_helpers_js.trim().is_empty();
    if !is_default {
        return Rc::new(build_prelude_fragments(bootstrap));
    }
    DEFAULT_PRELUDE.with(|cell| {
        let mut slot = cell.borrow_mut();
        Rc::clone(slot.get_or_insert_with(|| Rc::new(build_prelude_fragments(bootstrap))))
    })
}

fn build_render_function_script() -> String {
    format!(
        r#"
// SANDGATE-B · envelope builders.
//
// 🔴 Found by gate 4, not by reasoning: a package that plants
// `Object.prototype.toJSON` rewrites *any object* handed to `JSON.stringify` —
// and the render envelope's `value` is the page's HTML. The handler channel was
// sealed first and this one was missed, which is the same "one renderer got the
// rule" shape this codebase has paid for three times already.
//
// The envelope is CONCATENATED and only ever encodes primitives (a string, a
// message), because `stringify` skips `toJSON` for primitives but not for
// objects. `__albedo_envelope_ok_json` is the one case that must encode an
// arbitrary value — route metadata — and it is a plain data object the route
// authored, so the residual there is the same payload-level one the handler
// path documents.
globalThis.__albedo_envelope_ok = function(text) {{
  return '{{"ok":true,"value":' + globalThis.__albedo_sealed.stringify(String(text)) + '}}';
}};
globalThis.__albedo_envelope_ok_json = function(value) {{
  var encoded = globalThis.__albedo_sealed.stringify(value);
  if (typeof encoded !== 'string') {{ encoded = 'null'; }}
  return '{{"ok":true,"value":' + encoded + '}}';
}};
globalThis.__albedo_envelope_err = function(message) {{
  return '{{"ok":false,"error":' + globalThis.__albedo_sealed.stringify(String(message)) + '}}';
}};

globalThis.__ALBEDO_RENDER_COMPONENT = function(entry, propsJson, hostJson) {{
  try {{
    // A1 · install the per-render host seed (slot-backed useState values,
    // broadcast-backed useSharedSlot values) and reset the positional hook
    // counter so `useState` pairs with `host.state[idx]`. Empty/absent host
    // means "no seed" — every hook falls back to its initial.
    globalThis.__ALBEDO_HOST = (hostJson && hostJson.length > 0) ? JSON.parse(hostJson) : null;
    globalThis.__ALBEDO_HOOK_INDEX = 0;
    // Anchor ids are per-render, exactly as `render_entry`'s
    // `reset_element_counter()` is on the pure-Rust side — the two counters must
    // start together or every id after the first render drifts.
    if (typeof globalThis.__albedo_reset_element_counter === 'function') {{
      globalThis.__albedo_reset_element_counter();
    }}
    // `useId` is scoped to THIS render and named by its entry — see
    // `__albedo_begin_id_scope`. The client re-derives the same pair at
    // hydration from the island descriptor's `module_path`, which is the same
    // string as `entry` (`hydration/payload.rs` compares them directly).
    const __albedo_mark = entry.lastIndexOf('{COMPONENT_MARK}');
    const __albedo_named = __albedo_mark > 0 && /^\p{{Lu}}[\p{{L}}\p{{N}}_$]*$/u.test(entry.slice(__albedo_mark + 1))
      ? entry.slice(__albedo_mark + 1) : null;
    const __albedo_file = __albedo_named === null ? entry : entry.slice(0, __albedo_mark);
    if (typeof globalThis.__albedo_begin_id_scope === 'function') {{
      globalThis.__albedo_begin_id_scope(entry);
    }}
    // The context stack is per-render too, and this reset is a SAFETY property
    // rather than tidiness: `h` pops in a `finally`, but the QuickJS realm is
    // shared across every request and principal (see
    // `tests/quickjs_realm_isolation.rs`), so a value stranded by any path at
    // all would be readable by the NEXT request's render. Cleared on the way in,
    // where it cannot be skipped.
    if (typeof globalThis.__albedo_reset_context === 'function') {{
      globalThis.__albedo_reset_context();
    }}
    globalThis.__albedo_begin_async();
    const __albedo_record = globalThis.__ALBEDO_MODULES[__albedo_file];
    const __albedo_has_own = Object.prototype.hasOwnProperty;
    const __albedo_is_record = function(candidate) {{
      return candidate !== null
        && typeof candidate === 'object'
        && candidate.{MODULE_RECORD_FLAG} === true;
    }};
    if (typeof __albedo_record === 'undefined') {{
      throw new Error('{MODULE_MISSING_MARKER}' + entry);
    }}
    let __albedo_component = __albedo_record;
    if (__albedo_named !== null && __albedo_is_record(__albedo_record)) {{
      const __albedo_components = __albedo_record.{COMPONENTS_KEY} || {{}};
      if (__albedo_has_own.call(__albedo_components, __albedo_named)) {{
        __albedo_component = __albedo_components[__albedo_named]();
      }} else {{
        throw new Error('{INVALID_ENTRY_EXPORT_MARKER}' + entry);
      }}
    }} else if (__albedo_is_record(__albedo_record)) {{
      if (!__albedo_has_own.call(__albedo_record, 'default')) {{
        throw new Error('{INVALID_ENTRY_EXPORT_MARKER}' + entry);
      }}
      __albedo_component = __albedo_record.default;
    }}
    if (typeof __albedo_component === 'undefined') {{
      throw new Error('{INVALID_ENTRY_EXPORT_MARKER}' + entry);
    }}
    const __albedo_props = JSON.parse(propsJson);
    let __albedo_value = (typeof __albedo_component === 'function')
      ? __albedo_component(__albedo_props, globalThis.__albedo_require)
      : __albedo_component;
    // An async server component (or any thenable-returning render) is awaited on
    // the server: hand the Promise back to the host, which drives the QuickJS job
    // queue to resolution (see `render_component_inner`). The same goes for a
    // synchronous page that used an async component, which left a place in the
    // markup to fill in. Everything else keeps the fast path: a plain string
    // envelope.
    if (typeof __albedo_component === 'function' && __albedo_component.{RETURNS_MARKUP_FLAG} === true) {{
      __albedo_value = String(__albedo_value);
    }} else if (globalThis.__albedo_is_thenable(__albedo_value)) {{
      __albedo_value = __albedo_value.then(globalThis.__albedo_fill_async);
    }} else {{
      __albedo_value = globalThis.__albedo_fill_async(__albedo_value);
    }}
    if (globalThis.__albedo_is_thenable(__albedo_value)) {{
      return __albedo_value.then(
        function(__albedo_resolved) {{
          return __albedo_envelope_ok(String(__albedo_resolved));
        }},
        function(__albedo_err) {{
          const __albedo_msg = (__albedo_err && typeof __albedo_err.message === 'string')
            ? __albedo_err.message
            : String(__albedo_err);
          return __albedo_envelope_err(__albedo_msg);
        }}
      );
    }}
    return __albedo_envelope_ok(String(__albedo_value));
  }} catch (err) {{
    const message = (err && typeof err.message === 'string') ? err.message : String(err);
    return __albedo_envelope_err(message);
  }}
}};

// Drop what one render was given, so none of it reaches the next one on this
// engine. The host calls it, once the job queue is empty: an async component is
// still drawing after `__ALBEDO_RENDER_COMPONENT` returns, and one that waits on
// a call never settles on this pass.
globalThis.__ALBEDO_END_RENDER = function() {{
  globalThis.__ALBEDO_HOST = null;
  globalThis.__albedo_reset_context();
  globalThis.__albedo_reset_async();
}};

// Gate 2 · B slice 3 — evaluate a route module's `generateMetadata(props)`
// export to a plain metadata object (the Next.js `Metadata` shape). Unlike the
// render path this returns DATA, not HTML: the envelope's `value` is the object
// itself (or `null`), JSON-stringified for the host to lower via
// `metadata_from_json`. A route without the export resolves to `null` — benign,
// the static `<head>` stands. Async `generateMetadata` returns a Promise that
// the host drives to settlement, exactly like an async server component.
globalThis.__ALBEDO_EVAL_METADATA = function(entry, propsJson) {{
  try {{
    const __albedo_record = globalThis.__ALBEDO_MODULES[entry];
    if (typeof __albedo_record === 'undefined') {{
      throw new Error('{MODULE_MISSING_MARKER}' + entry);
    }}
    const __albedo_fn = (__albedo_record !== null && typeof __albedo_record === 'object')
      ? __albedo_record.generateMetadata
      : undefined;
    if (typeof __albedo_fn !== 'function') {{
      return '{{"ok":true,"value":null}}';
    }}
    const __albedo_props = JSON.parse(propsJson);
    const __albedo_value = __albedo_fn(__albedo_props);
    if (__albedo_value !== null
        && (typeof __albedo_value === 'object' || typeof __albedo_value === 'function')
        && typeof __albedo_value.then === 'function') {{
      return __albedo_value.then(
        function(__albedo_resolved) {{
          return __albedo_envelope_ok_json(__albedo_resolved === undefined ? null : __albedo_resolved);
        }},
        function(__albedo_err) {{
          const __albedo_msg = (__albedo_err && typeof __albedo_err.message === 'string')
            ? __albedo_err.message
            : String(__albedo_err);
          return __albedo_envelope_err(__albedo_msg);
        }}
      );
    }}
    return __albedo_envelope_ok_json(__albedo_value === undefined ? null : __albedo_value);
  }} catch (err) {{
    const message = (err && typeof err.message === 'string') ? err.message : String(err);
    return __albedo_envelope_err(message);
  }}
}};

// 15.6 · the `albedo/middleware` helpers. Each builds a branded plain object and
// nothing else: the server validates every field in Rust (`middleware::outcome`),
// so these are a convenience, never a boundary. Frozen so a package loaded in
// the same realm cannot swap `redirect` for something that answers differently.
globalThis.__albedo_middleware = Object.freeze({{
  next: function(init) {{
    return {{ __albedo_middleware: 'next', headers: init ? init.headers : undefined }};
  }},
  redirect: function(location, init) {{
    const options = (typeof init === 'number') ? {{ status: init }} : (init || {{}});
    return {{ __albedo_middleware: 'redirect', location: location, status: options.status, headers: options.headers }};
  }},
  rewrite: function(path, init) {{
    return {{ __albedo_middleware: 'rewrite', path: path, headers: init ? init.headers : undefined }};
  }},
  respond: function(body, init) {{
    const options = init || {{}};
    return {{
      __albedo_middleware: 'respond',
      body: (body === undefined || body === null) ? '' : body,
      status: (options.status === undefined) ? 200 : options.status,
      headers: options.headers
    }};
  }}
}});

// 15.6 · run a project's middleware: the entry module's default export, called
// as `middleware(request, {{ user }})`. Returns DATA like `generateMetadata`
// does, and an async middleware is driven to settlement by the host.
//
// ── `fetch()` — the APERTURE suspend protocol, in promise form ──────────
//
// An action body suspends by THROWING a sentinel, which is why the compiler
// folds every userland `catch` in an action. A middleware is an ordinary
// module, not a compiled body, so that fold is not applied — and a sentinel
// thrown into `try {{ await fetch(u) }} catch {{}}` would be swallowed and the
// middleware would carry on without its answer.
//
// So here a call whose answer is not yet recorded returns a promise that NEVER
// SETTLES on this pass. The job queue drains, nothing can make progress, the
// host sees `WouldBlock` with requests staged, and treats that as a
// suspension: resolve them with the engine released, append to the journal,
// run the body again. A recorded step resolves (or rejects) immediately.
// Nothing is ever thrown at userland code that it did not cause, and
// `Promise.all([fetch(a), fetch(b)])` stages both in one pass.
globalThis.__albedo_mw_digest = function(s) {{
  var h = 2166136261;
  for (var i = 0; i < s.length; i++) {{ h ^= s.charCodeAt(i); h = Math.imul(h, 16777619); }}
  return (h >>> 0).toString(16);
}};

// Called by the host BEFORE the body runs. Hands this pass's journal-backed
// `fetch` to `web`, the open pass the realm's own `fetch` calls through to
// (`web_api.js`), and returns the pass's `finish` — a closure only the host
// holds. The realm's `fetch` is put back first, so nothing an earlier package
// left there sees this body's requests.
//
// 🔴 The staged list used to sit on `globalThis.__albedo_mw_pass`, where the body
// could replace it, and the epilogue restored `fetch` in JS, which a body that
// made `fetch` non-writable turned into a silent no-op. Neither is reachable
// now: the realm has no reference to what was staged, and the host — not JS —
// puts `fetch` back.
globalThis.__ALBEDO_MIDDLEWARE_BEGIN = function(entry, journalJson, web) {{
  const S = globalThis.__albedo_sealed;
  const __albedo_journal = S.parse(journalJson);
  // SANDGATE-B, as the action effect channel does it: every staged request is
  // encoded at the moment it is staged, through the pristine `stringify`, into a
  // null-prototype table — and only in a realm with no planted `toJSON`, checked
  // in the same synchronous step. `finish` assembles the list by concatenating
  // those strings, so no object is serialised after the body has had a chance
  // to hook one.
  const staged = S.record();
  let stagedCount = 0;
  let refused = null;
  let __albedo_step = 0;
  // `fetch` calls and timers are steps of one ordered log.
  const nextStep = function() {{
    const step = __albedo_step;
    __albedo_step = __albedo_step + 1;
    return step;
  }};

  // `rec` has a null prototype, so nothing planted on `Object` reaches it.
  const stage = function(rec) {{
    const reason = S.integrity();
    if (reason !== null) {{
      if (refused === null) {{ refused = reason; }}
    }} else if (refused === null) {{
      staged[stagedCount] = S.stringify(rec);
      stagedCount = stagedCount + 1;
    }}
  }};

  const passFetch = function(input, init) {{
    // Checked BEFORE anything is encoded, and again at staging below: the body
    // is the first thing serialised, and a hook that forges it and then deletes
    // itself would pass a check that only ran afterwards.
    const hookedAtCall = S.integrity();
    if (hookedAtCall !== null && refused === null) {{ refused = hookedAtCall; }}
    let asked;
    try {{ asked = globalThis.__albedo_web.request(input, init); }} catch (err) {{ return Promise.reject(err); }}
    if (asked.aborted !== null) {{ return Promise.reject(asked.aborted.reason); }}
    // Taken only now: a call refused above is never journaled, and a step with
    // no entry would leave a gap every later one falls into.
    const step = nextStep();
    const method = asked.method;
    const target = asked.url;
    const body = asked.body;
    const digest = __albedo_mw_digest(method + '\n' + target + '\n' + asked.mark);
    const recorded = (step < __albedo_journal.length) ? __albedo_journal[step] : null;
    if (recorded) {{
      if (recorded.k !== undefined || recorded.d !== digest) {{
        return Promise.reject(new Error('albedo: ' + entry + ' asked for a different request at fetch #' + step
          + ' when it re-ran. Code that calls out must ask for the same things in the same order'
          + ' every time it runs.'));
      }}
      return recorded.ok === true
        ? Promise.resolve(globalThis.__albedo_web.response(recorded.v))
        : Promise.reject(new Error(recorded.e));
    }}
    // Headers travel with the request and are never digested or journaled:
    // a journal dump must not be a credential dump.
    stage({{ __proto__: null, step: step, method: method, url: target, body: body, b64: asked.b64, headers: asked.headers, digest: digest }});
    return new Promise(function() {{}});
  }};
  globalThis.fetch = globalThis.__albedo_web.fetch;
  web.bind({{
    fetch: passFetch,
    journal: __albedo_journal,
    step: nextStep,
    stage: stage,
    busy: function() {{ return refused !== null || stagedCount > 0; }}
  }});

  return function() {{
    if (refused !== null) {{
      return '{{"refused":' + S.stringify(String(refused)) + '}}';
    }}
    let out = '{{"pending":[';
    for (let i = 0; i < stagedCount; i++) {{
      out = out + (i === 0 ? '' : ',') + staged[i];
    }}
    return out + ']}}';
  }};
}};

// Call `run(record)` with the loaded entry and encode what it returned.
//
// The decision is encoded here, and refused here if a `toJSON` hook is planted —
// checked immediately before the one `stringify` it would rewrite.
//
// Both envelopes are built HERE, from the sealed holder — which is non-writable —
// and not through the shared `__albedo_envelope_*` builders: those are ordinary
// globals, and a body that reassigns one would otherwise author the envelope the
// host reads.
const __albedo_answer = function(entry, run, shape) {{
  const S = globalThis.__albedo_sealed;
  const failed = function(err) {{
    const message = (err && typeof err.message === 'string') ? err.message : String(err);
    return '{{"ok":false,"error":' + S.stringify(String(message)) + '}}';
  }};
  const decided = function(value) {{
    const shaped = shape(value);
    const reason = S.integrity();
    if (reason !== null) {{
      return '{{"ok":false,"refused":' + S.stringify(String(reason)) + '}}';
    }}
    const encoded = S.stringify(shaped);
    return '{{"ok":true,"value":' + (typeof encoded === 'string' ? encoded : 'null') + '}}';
  }};
  try {{
    const record = globalThis.__ALBEDO_MODULES[entry];
    if (typeof record === 'undefined') {{
      throw new Error('{MODULE_MISSING_MARKER}' + entry);
    }}
    const value = run(record);
    if (value !== null
        && (typeof value === 'object' || typeof value === 'function')
        && typeof value.then === 'function') {{
      return value.then(decided).then(undefined, failed);
    }}
    return decided(value);
  }} catch (err) {{
    return failed(err);
  }}
}};

globalThis.__ALBEDO_EVAL_MIDDLEWARE = function(entry, requestJson, userJson) {{
  return __albedo_answer(entry, function(record) {{
    const fn = (record !== null && typeof record === 'object') ? record.default : record;
    if (typeof fn !== 'function') {{
      throw new Error(entry + ' has no default export function to run');
    }}
    return fn(Object.freeze(JSON.parse(requestJson)), Object.freeze({{ user: JSON.parse(userJson) }}));
  }}, function(value) {{ return value === undefined ? null : value; }});
}};

// An endpoint: the export named by the request's method, given a `Request` and
// `{{ params, user }}`, and answering with a `Response`.
globalThis.__ALBEDO_EVAL_ENDPOINT = function(entry, requestJson, contextJson) {{
  const asked = JSON.parse(requestJson);
  return __albedo_answer(entry, function(record) {{
    const fn = (record !== null && typeof record === 'object') ? record[asked.handler] : undefined;
    if (typeof fn !== 'function') {{
      throw new Error(entry + ' exports no ' + asked.handler + ' function');
    }}
    return fn(globalThis.__albedo_web.incoming(asked), Object.freeze(JSON.parse(contextJson)));
  }}, function(value) {{
    const answer = globalThis.__albedo_web.outgoing(value);
    if (answer === null) {{
      throw new Error(asked.handler + ' did not return a Response. Return `Response.json(data)`,'
        + ' or `new Response(text, {{ status }})`');
    }}
    return answer;
  }});
}};

"#
    )
}

/// Turn an `rquickjs::Error` into something a human can act on.
///
/// 🪤 **`{err}` on an rquickjs error prints the literal string "Exception
/// generated by `QuickJS`" and nothing else.** The thrown value stays pending on
/// the context and has to be claimed with [`Ctx::catch`], so every JS failure in
/// this engine — a missing global, a syntax form `QuickJS` rejects, a package's own
/// `throw` — surfaced through the load path as the *same* sentence.
///
/// Found while measuring npm coverage (`TODO.md` item 9.0): the evaluation stage
/// reported twenty-three distinct failures across the Radix/shadcn layer and
/// every one of them read identically, which makes a count and no diagnosis.
/// This is the same defect item 9.5 names for resolution errors — *"npm package
/// 'crypto' not found in `node_modules`"* sends a reader hunting for a dependency
/// they never had — one layer down, at execution.
///
/// The message is the exception's own `message`, plus the first stack frame when
/// there is one, because for a compiled npm bundle the frame is the only thing
/// that says *which of 300 files* threw.
fn describe_js_error(ctx: &Ctx<'_>, err: &rquickjs::Error) -> String {
    if !matches!(err, rquickjs::Error::Exception) {
        return err.to_string();
    }

    let value = ctx.catch();
    if let Some(exception) = value.as_exception() {
        let message = exception
            .message()
            .unwrap_or_else(|| "<no message>".to_string());
        // Only the innermost frame: a full QuickJS stack for a bundled package is
        // dozens of lines of factory plumbing, and the throw site is the top one.
        let frame = exception
            .stack()
            .and_then(|stack| stack.lines().next().map(str::trim).map(str::to_string))
            .filter(|frame| !frame.is_empty());
        return match frame {
            Some(frame) => format!("{message} (at {frame})"),
            None => message,
        };
    }

    // A `throw` of a non-Error value — a string, an object, `undefined`. Rare in
    // library code and worth not swallowing, because "threw undefined" is itself
    // the diagnosis.
    match value.try_into_string() {
        Ok(string) => string
            .to_string()
            .unwrap_or_else(|_| "threw a value that will not stringify".to_string()),
        Err(other) => format!("threw a non-Error value ({:?})", other.type_of()),
    }
}

/// A2 · npm dependency runtime — the lazy module linker npm bundles load into.
///
/// Three pieces, installed once per context (right after the
/// `__ALBEDO_MODULES` table):
///
/// 1. **Factory + alias tables.** An npm bundle registers one *factory* per file
///    (`__ALBEDO_NPM_FACTORIES[key] = function(exports) {…}`) and an *alias* per bare specifier
///    (`__ALBEDO_NPM_ALIASES["zod"] = key`). Registration is cheap; nothing runs until first use.
/// 2. **`__albedo_require_record`** — the npm linker. Memoized through `__ALBEDO_MODULES`; the
///    record is **published before the factory body runs**, so import cycles observe a
///    partially-initialized record (Node's `CommonJS` discipline) instead of recursing forever.
/// 3. **Import-binding helpers** (`__albedo_import_default` / `_namespace` / `_named`) — what
///    compiled `import` statements call. For an npm specifier they apply real ESM semantics
///    (`default` is the `default` property, a namespace/named import sees the record itself). For
///    project modules they fall back to the legacy `__albedo_require`, whose component-aware
///    default unwrapping is preserved byte-for-byte.
///
/// The legacy `__albedo_require` itself moves here as a **global**: compiled
/// module records execute their import statements at *load* time, where the
/// old render-function-local closure was out of scope — which is exactly why a
/// project component importing another project module could not load before.
pub(crate) fn build_npm_runtime_helpers_script() -> String {
    format!(
        "{linker}{quickjs}",
        linker = npm_record_linker_script(),
        quickjs = build_quickjs_module_helpers_script()
    )
}

/// The **portable** half of the npm runtime: the record table, the factory and
/// alias tables, and the lazy memoising linker `__albedo_require_record`.
///
/// 🔑 **Shared verbatim with the browser** (see
/// `bundler::client_npm::build_browser_npm_runtime_script`). Tier C ships npm
/// packages to the client in exactly the server's record format, and the linker
/// that reads that format has to agree byte-for-byte on both sides — a second
/// hand-written copy in `assets/*.js` is the *"three paint-rule
/// implementations"* shape this codebase has already paid for once. There is
/// one implementation and two callers.
///
/// Nothing in here touches `QuickJS`, the filesystem, or any server capability:
/// it is table lookups and one `Object.create`. The pieces that *are*
/// server-specific — project-module resolution, the component-aware default
/// unwrapping in `__albedo_require` — live in
/// [`build_quickjs_module_helpers_script`] next door.
///
/// The record is published **before** the factory body runs, which is Node's
/// `CommonJS` cycle discipline: an import cycle observes a partially-initialized
/// record instead of recursing forever, so no topological sort is needed and
/// load order is irrelevant.
pub fn npm_record_linker_script() -> String {
    format!(
        r#"
(function() {{
  if (typeof globalThis.__albedo_require_record === 'function') {{ return; }}
  if (typeof globalThis.__ALBEDO_MODULES === 'undefined') {{
    globalThis.__ALBEDO_MODULES = Object.create(null);
  }}
  globalThis.__ALBEDO_NPM_FACTORIES = Object.create(null);
  globalThis.__ALBEDO_NPM_ALIASES = Object.create(null);
  if (typeof globalThis.__albedo_import_meta === 'undefined') {{
    globalThis.__albedo_import_meta = {{ url: '', env: {{ MODE: 'production', PROD: true, DEV: false, SSR: false }} }};
  }}
  globalThis.__ALBEDO_NPM_FACTORIES['albedo:host/empty'] = function(record) {{
    const value = {{}};
    Object.defineProperty(record, '__albedo_cjs', {{ value: true, enumerable: false }});
    Object.defineProperty(record, '__albedo_cjs_value', {{ value: value, enumerable: false }});
    record['default'] = value;
  }};
  globalThis.__albedo_node_view = function(record) {{
    if (!record.__albedo_node_view) {{
      const value = record.__albedo_cjs_value;
      const view = Object.create(null);
      if (value && (typeof value === 'object' || typeof value === 'function')) {{
        Object.keys(value).forEach(function(name) {{
          if (name === 'default') {{ return; }}
          Object.defineProperty(view, name, {{ enumerable: true, get: function() {{ return value[name]; }} }});
        }});
      }}
      Object.defineProperty(view, '__esModule', {{ value: true }});
      view['default'] = value;
      Object.defineProperty(record, '__albedo_node_view', {{ value: view, enumerable: false }});
    }}
    return record.__albedo_node_view;
  }};
  const __albedo_has_own = Object.prototype.hasOwnProperty;
  // The server's: registers a record the first time one is asked for. A browser
  // has none, and a page's chunks register theirs.
  const __albedo_load = globalThis.__albedo_load_record;
  const __albedo_loaded = function(key) {{
    if (typeof __albedo_load !== 'function' || !__albedo_load(key, true)) {{ return false; }}
    // Before it runs: a registration that throws has still run package code.
    const __albedo_seal = globalThis.__albedo_sealed;
    if (__albedo_seal) {{ __albedo_seal.markThirdPartyRan(); }}
    return __albedo_load(key);
  }};

  globalThis.__albedo_is_npm_module = function(specifier) {{
    const spec = String(specifier);
    return __albedo_has_own.call(globalThis.__ALBEDO_NPM_ALIASES, spec)
      || __albedo_has_own.call(globalThis.__ALBEDO_NPM_FACTORIES, spec)
      || (typeof __albedo_load === 'function' && __albedo_load(spec, true));
  }};

  globalThis.__albedo_require_record = function(specifier) {{
    const spec = String(specifier);
    const key = __albedo_has_own.call(globalThis.__ALBEDO_NPM_ALIASES, spec)
      ? globalThis.__ALBEDO_NPM_ALIASES[spec]
      : spec;
    const table = globalThis.__ALBEDO_MODULES;
    if (__albedo_has_own.call(table, key)) {{ return table[key]; }}
    const factory = globalThis.__ALBEDO_NPM_FACTORIES[key];
    if (typeof factory !== 'function' && __albedo_loaded(key)) {{
      return globalThis.__albedo_require_record(spec);
    }}
    if (typeof factory !== 'function') {{
      throw new Error('{MODULE_MISSING_MARKER}' + key);
    }}
    const record = Object.create(null);
    Object.defineProperty(record, '{MODULE_RECORD_FLAG}', {{ value: true, enumerable: false }});
    table[key] = record;
    // SANDGATE-B · provenance. This is the ONE place a package's own code
    // starts running, so it is the only place an effect could be attributed
    // to a module without a stack walk. Guarded because this linker ships
    // verbatim to the browser, which has no sealed holder and no effect
    // channel.
    const __albedo_prov = globalThis.__albedo_sealed;
    if (__albedo_prov) {{
      __albedo_prov.enterModule(key);
      // 🔑 Host records are OUR code wearing the npm record format
      // (`albedo:host/react` and friends), so marking on them would latch on
      // essentially every render and make the flag useless. The prefix is the
      // whole distinction between "a package ran" and "our React shim ran".
      if (key.lastIndexOf('albedo:host/', 0) !== 0) {{
        __albedo_prov.markThirdPartyRan();
      }}
    }}
    try {{ factory(record); }}
    catch (err) {{ delete table[key]; throw err; }}
    finally {{ if (__albedo_prov) {{ __albedo_prov.exitModule(); }} }}
    return record;
  }};
}})();
"#
    )
}

/// The server-only half: the legacy `__albedo_require`, the import
/// binding helpers and project-relative module resolution.
fn build_quickjs_module_helpers_script() -> String {
    format!(
        r#"
(function() {{
  if (typeof globalThis.__albedo_require === 'function') {{ return; }}
  const __albedo_has_own = Object.prototype.hasOwnProperty;
  const __albedo_is_record = function(candidate) {{
    return candidate !== null
      && typeof candidate === 'object'
      && candidate.{MODULE_RECORD_FLAG} === true;
  }};

  // Registers an app module the realm left out; `null` when there is none.
  const __albedo_wake = globalThis.__albedo_wake_module || function() {{ return null; }};
  globalThis.__albedo_require = function(specifier) {{
    let resolved = globalThis.__ALBEDO_MODULES[specifier];
    if (typeof resolved === 'undefined') {{
      const __albedo_woken = __albedo_wake(String(specifier));
      if (typeof __albedo_woken === 'string') {{ resolved = globalThis.__ALBEDO_MODULES[__albedo_woken]; }}
    }}
    if (typeof resolved === 'undefined') {{
      throw new Error('{MODULE_MISSING_MARKER}' + specifier);
    }}
    if (__albedo_is_record(resolved)) {{
      if (__albedo_has_own.call(resolved, 'default')) {{
        const defaultExport = resolved.default;
        if (typeof defaultExport === 'function') {{
          return function(props) {{ return defaultExport(props, globalThis.__albedo_require); }};
        }}
        return defaultExport;
      }}
      return resolved;
    }}
    if (typeof resolved === 'function') {{
      return function(props) {{ return resolved(props, globalThis.__albedo_require); }};
    }}
    return resolved;
  }};

  // An app module's record, for `import`. `null` when what is registered under
  // the name is not one, which `__albedo_require` answers for.
  const __albedo_app_record = function(specifier) {{
    let found = globalThis.__ALBEDO_MODULES[specifier];
    if (typeof found === 'undefined') {{
      const woken = __albedo_wake(String(specifier));
      if (typeof woken === 'string') {{ found = globalThis.__ALBEDO_MODULES[woken]; }}
    }}
    return __albedo_is_record(found) ? found : null;
  }};
  globalThis.__albedo_import_default = function(specifier) {{
    if (globalThis.__albedo_is_npm_module(specifier)) {{
      return globalThis.__albedo_require_record(specifier).default;
    }}
    const record = __albedo_app_record(specifier);
    if (record !== null && __albedo_has_own.call(record, 'default')) {{ return record.default; }}
    return globalThis.__albedo_require(specifier);
  }};
  // The record, never its default: `import {{ Row }}` of a module that also has a
  // default export is a read of `Row`.
  globalThis.__albedo_import_namespace = function(specifier) {{
    if (globalThis.__albedo_is_npm_module(specifier)) {{
      return globalThis.__albedo_require_record(specifier);
    }}
    const record = __albedo_app_record(specifier);
    return record !== null ? record : globalThis.__albedo_require(specifier);
  }};
  globalThis.__albedo_import_named = globalThis.__albedo_import_namespace;

  // `export * from`: every name but `default`, where the module does not export
  // it itself. A name two sources bind differently is exported from neither.
  globalThis.__albedo_export_all = function(exports, sources) {{
    const from = Object.create(null);
    const clash = Object.create(null);
    sources.forEach(function(source) {{
      if (source === null || typeof source !== 'object' || Array.isArray(source)) {{ return; }}
      Object.keys(source).forEach(function(name) {{
        if (name === 'default') {{ return; }}
        if (name in from) {{
          if (from[name][name] !== source[name]) {{ clash[name] = true; }}
          return;
        }}
        if (__albedo_has_own.call(exports, name)) {{ return; }}
        from[name] = source;
        Object.defineProperty(exports, name, {{
          enumerable: true, configurable: true, get: function() {{ return source[name]; }}
        }});
      }});
    }});
    Object.keys(clash).forEach(function(name) {{ delete exports[name]; }});
  }};

  // Project-relative import resolution. A compiled `import … from "../x"`
  // can't look the dependency up by its as-written source: project modules
  // register in `__ALBEDO_MODULES` under their absolute `module_path` key
  // (`A:\proj\src\components\X.tsx`), not the relative specifier. The rewriter
  // collapses the relative path against the importer to an extensionless base
  // (forward-slashed) and hands it here; we recover the registered key by
  // probing the same extension candidates the scanner uses, matching on a
  // slash-normalized form so a `\`-keyed table still resolves. A miss returns
  // the base unchanged so `__albedo_require` throws a loud MODULE_MISSING
  // naming it. (Bare/npm specifiers never reach here — they aren't wrapped.)
  globalThis.__albedo_resolve_project = function(base) {{
    const table = globalThis.__ALBEDO_MODULES;
    if (__albedo_has_own.call(table, base)) {{ return base; }}
    const norm = function(s) {{ return String(s).replace(/\\/g, '/'); }};
    const want = norm(base);
    const exts = ['.tsx', '.jsx', '.js', '.ts'];
    const candidates = [want];
    for (let i = 0; i < exts.length; i++) {{ candidates.push(want + exts[i]); }}
    for (let i = 0; i < exts.length; i++) {{ candidates.push(want + '/index' + exts[i]); }}
    // Prefer an exact (normalized) key match; fall back to a path-suffix match
    // so a relative-keyed importer still resolves against an absolute key.
    let suffixHit = null;
    for (const key in table) {{
      const nk = norm(key);
      for (let i = 0; i < candidates.length; i++) {{
        const c = candidates[i];
        if (nk === c) {{ return key; }}
        if (suffixHit === null && nk.endsWith('/' + c)) {{ suffixHit = key; }}
      }}
    }}
    const woken = __albedo_wake(want);
    if (typeof woken === 'string') {{ return woken; }}
    return suffixHit !== null ? suffixHit : base;
  }};
}})();
"#
    )
}

/// Phase L · hands the form-action markup contract to the JS side as
/// data.
///
/// The `h()` shim below has to perform the same `action="action:NAME"`
/// rewrite the pure-Rust renderer does, including emitting the hidden
/// CSRF input. Restating those literals in JS is exactly how the two
/// renderers drifted the first time (a Tier-B form shipped with no CSRF
/// input at all, and the gate that keys off its presence let the submit
/// through). So the constants cross the language boundary as *values*
/// from `transforms::form`, and the shim reads them — there is one
/// spelling, in Rust, and JS cannot disagree with it.
///
/// `serde_json` does the encoding: its string output is valid JS source
/// for the same literal, so a quote or backslash in a constant can't
/// break out into the surrounding script.
fn build_form_contract_script() -> String {
    use crate::transforms::form::{
        ACTION_ENDPOINT_PREFIX, CSRF_PLACEHOLDER_INPUT, ENDPOINT_FEEDBACK_KEY,
        ENDPOINT_FEEDBACK_SPAN, FEEDBACK_ENDPOINTS, FEEDBACK_ENDPOINT_ROOT, FORM_ACTION_ATTR,
        FORM_ACTION_PREFIX, FORM_HIDDEN_INPUTS,
    };
    // Infallible: `serde_json` cannot fail to encode a `&str`.
    let js = |value: &str| {
        #[allow(
            clippy::expect_used,
            reason = "serializing a str to a String cannot fail"
        )]
        serde_json::to_string(value).expect("encoding a &str as a JSON string cannot fail")
    };
    format!(
        "globalThis.__ALBEDO_FORM_CONTRACT = {{ prefix: {}, attr: {}, csrfInput: {}, \
         endpointPrefix: {}, hiddenInputs: {}, feedbackEndpoints: {}, \
         endpointFeedbackKey: {}, endpointFeedbackSpan: {}, feedbackEndpointRoot: {} }};",
        js(FORM_ACTION_PREFIX),
        js(FORM_ACTION_ATTR),
        js(CSRF_PLACEHOLDER_INPUT),
        js(ACTION_ENDPOINT_PREFIX),
        js(FORM_HIDDEN_INPUTS),
        {
            #[allow(
                clippy::expect_used,
                reason = "serializing a list of str to a String cannot fail"
            )]
            serde_json::to_string(&FEEDBACK_ENDPOINTS)
                .expect("encoding a list of &str as JSON cannot fail")
        },
        js(ENDPOINT_FEEDBACK_KEY),
        js(ENDPOINT_FEEDBACK_SPAN),
        js(FEEDBACK_ENDPOINT_ROOT),
    )
}

/// Hands the JS shim the two markup rules it cannot be trusted to restate:
/// which tags are void, and what a `<children />` sink lowers to.
///
/// Same reasoning as [`build_form_contract_script`], and the same failure it
/// prevents. Before this existed the shim closed *every* tag, so a Tier-B
/// `<hr />` shipped as `<hr></hr>` while the Tier-A render of the same source
/// shipped `<hr />` — two renderers, one component, different bytes. The stray
/// end tag is inert in a browser but not in the string-level row templating
/// this codebase does downstream, which had already grown a workaround for it
/// (`shared_slot_lists`' "void elements with explicit close tags do not
/// truncate a row"). And `<children />` was worse than a byte difference: the
/// pure-Rust renderer lowers it to the sentinel `wrap_in_layouts` substitutes,
/// so a layout rendered through `QuickJS` emitted a literal `<children></children>`
/// element and dropped the entire page body it was supposed to receive.
///
/// Both constants cross as *values* from Rust. There is one spelling of each
/// and JS cannot disagree with it.
/// The markup facts both renderers key on — void tags, the layout-children
/// sentinel, and the unitless-style set — as one JS assignment.
///
/// 🔑 **Public because the BROWSER needs the same data.** The client runtime has
/// to serialise a `style` object exactly as the server does, and the unitless
/// set is the one part of that transform which is data rather than algorithm.
/// Shipping it from here keeps a single spelling instead of a hand-copied list
/// in `assets/albedo-client.js` — the "three paint-rule implementations" shape
/// this codebase has already paid for.
#[must_use]
pub fn build_markup_contract_script() -> String {
    use crate::runtime::eval::component::HTML_VOID_ELEMENTS;
    use crate::runtime::eval::LAYOUT_CHILDREN_SENTINEL;
    // Infallible: `serde_json` cannot fail to encode `&str` / `&[&str]`.
    let json = |value: &serde_json::Value| {
        #[allow(
            clippy::expect_used,
            reason = "these Values contain only string constants and arrays of them; serializing to a String cannot fail"
        )]
        serde_json::to_string(value).expect("encoding string data as JSON cannot fail")
    };
    let void = serde_json::Value::Array(
        HTML_VOID_ELEMENTS
            .iter()
            .map(|tag| serde_json::Value::String((*tag).to_string()))
            .collect(),
    );
    // The unitless-CSS set crosses for the same reason the void tags do. It is
    // the one part of React's style rule that is *data* rather than algorithm,
    // and it is the part with a browser-visible failure mode: a second copy in
    // JS that fell behind would emit `flex:1px`, which the browser discards, on
    // a component whose Tier-A render said `flex:1`.
    let mut unitless: Vec<&String> = crate::runtime::eval::component::css_unitless_properties()
        .iter()
        .collect();
    unitless.sort();
    let unitless = serde_json::Value::Array(
        unitless
            .into_iter()
            .map(|name| serde_json::Value::String(name.clone()))
            .collect(),
    );
    format!(
        "globalThis.__ALBEDO_MARKUP_CONTRACT = {{ voidTags: {}, layoutChildren: {}, \
         styleUnitless: {} }};",
        json(&void),
        json(&serde_json::Value::String(
            LAYOUT_CHILDREN_SENTINEL.to_string()
        )),
        json(&unitless),
    )
}

const fn build_builtin_runtime_helpers_script() -> &'static str {
    r#"
if (typeof globalThis.h !== 'function') {
  // Text content and attribute values are escaped DIFFERENTLY, and both must
  // match `runtime::eval::component`'s `escape_html` / `escape_attr` exactly.
  //
  // A single over-escaping function served both for a long time. It is safe —
  // over-escaping never under-escapes — but it is not *equal*, and equality is
  // the property that matters here: a `"` in text came out as `&quot;` from
  // QuickJS and as `"` from the pure-Rust renderer. Same page in a browser,
  // different bytes, and the bytes are what the row-delta path compares. A row
  // rendered once by each renderer would read as changed when nothing had
  // changed, and it cost five bytes per quote on every wire that carried one.
  //
  // Dropping `'` and `"` from the *text* escape is safe because neither can
  // terminate a text node; dropping `'` from the *attribute* escape is safe
  // because every attribute here is emitted double-quoted. `&`, `<` and `>` are
  // escaped in both, which is what actually prevents breaking out.
  // 📏 One test, then the replaces only when something needs them: nearly every
  // text and attribute value has nothing to escape, and three or four passes
  // over each were a third of a 1,000-row render (T-0140). Same output.
  const __albedo_needs_text_escape = /[&<>]/;
  const __albedo_needs_attr_escape = /[&<>"]/;
  const __albedo_escape_text = function(str) {
    const s = String(str);
    if (!__albedo_needs_text_escape.test(s)) { return s; }
    return s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
  };

  const __albedo_escape_attr = function(str) {
    const s = String(str);
    if (!__albedo_needs_attr_escape.test(s)) { return s; }
    return s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
  };

  // T-0068 · put each field's error slot right after that field, as the
  // pure-Rust renderer does, instead of all of them at the form's foot.
  //
  // `inner` is markup this shim produced a moment ago, so its shape is known:
  // attributes double-quoted, a field's name as `name="…"` in its opening tag.
  // A slot goes after an `<input>`'s opening tag, or after the `</select>` /
  // `</textarea>` that closes the field. A slot whose field is not in the form
  // (a form-level message, a field rendered elsewhere) stays at the end.
  const __albedo_place_error_spans = function(inner, spans) {
    // Only field slots move. Everything else in the seed — the form's success
    // slot (`data-albedo-ok`), any slot whose field isn't here — stays at the
    // end, in its original order: `rest` is the seed minus what was placed.
    const slot = /<span data-albedo-id="[^"]*" data-albedo-error="([^"]*)"><\/span>/g;
    let rest = spans;
    let out = inner;
    let found;
    while ((found = slot.exec(spans)) !== null) {
      const span = found[0];
      const field = found[1].replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
      const open = new RegExp('<(input|select|textarea)\\b[^>]*\\sname="' + field + '"[^>]*>');
      const hit = open.exec(out);
      if (hit === null) { continue; }
      let at = hit.index + hit[0].length;
      const tag = hit[1];
      if (tag !== 'input' && !/\/>$/.test(hit[0])) {
        const close = out.indexOf('</' + tag + '>', at);
        if (close === -1) { continue; }
        at = close + tag.length + 3;
      }
      out = out.slice(0, at) + span + out.slice(at);
      rest = rest.replace(span, '');
    }
    return out + rest;
  };

  // Marker type for HTML strings produced by h() that are already safe to
  // embed verbatim. Plain user values (strings, numbers) passed as JSX
  // expression children are NOT this type and must be escaped before use.
  function AlbedoHtml(str) { this.v = str; }
  AlbedoHtml.prototype.toString = function() { return this.v; };

  // **Every** element is *readable*; only a host tag is *cloneable*.
  //
  // The distinction is not tidiness, it is a crash. Radix's `getElementRef`
  // opens with `Object.getOwnPropertyDescriptor(element.props, 'ref')`, which
  // throws `Cannot convert undefined or null to object` on an element with no
  // `props` — so a Fragment-rooted child inside `asChild` died with a
  // third-party TypeError before `cloneElement` was ever reached. A shared
  // frozen default on the prototype makes the read safe without allocating a
  // props object for every escaped text node. Nothing mutates an element's
  // props (`mergeProps` and `__albedo_clone_element` both copy), so one
  // instance is safe to share.
  AlbedoHtml.prototype.props = Object.freeze({});

  // `cloneElement` support — the reason an `AlbedoHtml` carries more than its
  // string.
  //
  // ## The problem this solves
  //
  // This renderer is **eager**: `h` returns finished HTML, so by the time
  // anything holds an "element" its props are already baked into the bytes and
  // `cloneElement(el, moreProps)` has nothing to merge onto. Radix's `Slot` —
  // which is what every `asChild` in shadcn/UI is built from — does exactly
  // that, and it also *reads* `element.props` to merge the child's own props
  // with the slot's (`getElementRef` even calls
  // `Object.getOwnPropertyDescriptor(element.props, 'ref')`, which throws
  // outright on an element with no `props`).
  //
  // 🔑 **The fix is to retain the call's arguments, not to make `h` lazy.**
  // Evaluation order does not change: an element keeps its `type` and a
  // React-shaped `props`, and cloning **re-renders that one tag** with merged
  // props over the children it already rendered. Laziness is the other, larger
  // change (it is also what SSR context propagation needs) and is deliberately
  // not started here.
  //
  // ⚠️ Only **host tags** get these fields, and that is not a shortcut — it is
  // what makes cloning safe. `h(Component, props)` invokes the component
  // immediately and returns *its output*, so a "component element" here is
  // already the host element at the root of that output. Cloning therefore
  // never re-invokes a component, and so never re-runs its hooks — which would
  // otherwise advance the `useId`/`useState` counters and break the
  // server/client id agreement that Radix's aria wiring depends on.
  //
  // A Fragment, an empty render, a portal or a text node gets no `type`, and
  // `__albedo_clone_element` passes those through unchanged: there is no single
  // tag to merge props onto. Named in `cloneElement` rather than discovered.
  const __albedo_element = function(html, type, props, flatChildren) {
    const element = new AlbedoHtml(html);
    element.type = type;
    element.props = __albedo_react_props(props, flatChildren);
    return element;
  };

  // React's own prop shape, which is *not* the shape this renderer's `h` uses
  // for a host tag: React's `createElement` folds children into `props`, and
  // packages read them from there. `Slot` does — `newChildren.push(
  // slottableElement?.props?.children)` — so an element whose `props` lacked
  // `children` would slot an `undefined` into the markup.
  //
  // The retained children are the **already-rendered** `AlbedoHtml` values, not
  // the raw arguments. Re-rendering raw strings would escape them a second time
  // (`&amp;` → `&amp;amp;`), which is the failure this codebase has already had
  // once; an `AlbedoHtml` passes through `__albedo_push_children` verbatim.
  function __albedo_react_props(props, flatChildren) {
    const shaped = {};
    if (props) {
      for (const key in props) {
        if (Object.prototype.hasOwnProperty.call(props, key)) {
          shaped[key] = props[key];
        }
      }
    }
    // Authoritative, not additive: an inbound `children` prop (the automatic
    // JSX runtime can carry one) is the RAW value, and re-rendering a raw
    // string escapes it twice. The rendered children are the only ones a clone
    // may re-emit, so they replace it — or delete it when there are none.
    if (flatChildren.length === 1) {
      shaped.children = flatChildren[0];
    } else if (flatChildren.length > 1) {
      shaped.children = flatChildren;
    } else {
      delete shaped.children;
    }
    return shaped;
  }

  // A component's child, deferred. See `transforms::thunk_children` for why the
  // deferral exists; this is the mark that makes it safe.
  //
  // 🪤 **Marked, never inferred.** `children` being a function is a real React
  // idiom — render props, `<Ctx.Consumer>{v => …}</Ctx.Consumer>` — so forcing
  // every function-valued child would invoke user callbacks with no arguments.
  // Only what `__albedo_t` tagged is ever called.
  // 🔑 **An object, not a bare closure, and memoised.** Two reasons, both found
  // by measurement rather than design:
  //
  //  1. **Packages read a child's fields directly.** Radix's `getElementRef`
  //     opens with `Object.getOwnPropertyDescriptor(element.props, 'ref')` on
  //     the raw `props.children` — not through `React.Children` — and a
  //     function has no `.props`, so every `asChild` died with *"Cannot convert
  //     undefined or null to object"*. The `props`/`type` getters force on
  //     access, which is both the value they want and the right moment to
  //     compute it: the reader is already inside whatever Providers wrap it.
  //  2. **Forcing twice would re-render the child**, advancing the `useId` and
  //     `useState` counters a second time and desyncing the very ids this
  //     release fixed. The memo makes a thunk force exactly once, however many
  //     readers touch it.
  globalThis.__albedo_t = function(fn) {
    let memo;
    let forced = false;
    const thunk = {
      __albedoThunk: true,
      __albedoForce: function() {
        if (!forced) {
          memo = fn();
          forced = true;
        }
        return memo;
      }
    };
    const delegate = function(field) {
      const value = thunk.__albedoForce();
      return (value === null || typeof value === 'undefined') ? undefined : value[field];
    };
    Object.defineProperty(thunk, 'props', {
      get: function() { return delegate('props'); },
      configurable: true
    });
    Object.defineProperty(thunk, 'type', {
      get: function() { return delegate('type'); },
      configurable: true
    });
    thunk.toString = function() { return String(thunk.__albedoForce()); };
    return thunk;
  };
  const __albedo_is_thunk = function(value) {
    return value !== null
      && typeof value === 'object'
      && value.__albedoThunk === true;
  };

  // A **deferred element** — the package half of the same deferral
  // `__albedo_t` provides for app code, and the thing that makes this renderer
  // behave like React for compound components.
  //
  // 🔑 **It carries a real `type` and `props` without rendering.** That is the
  // whole difference from an `__albedo_t` thunk, whose getters must force
  // because an arbitrary expression has nothing to report until it runs. A
  // deferred element can be *inspected* — `isValidElement`, `Children.only`,
  // `cloneElement`, Radix's `getElementRef` — with no evaluation at all, which
  // is exactly what React elements are for.
  //
  // Two consequences worth naming:
  //
  //   * **`Children.only` stops throwing on a portal.** Radix's Portal is
  //     `container ? createPortal(…) : null` and has no container server-side,
  //     so eager invocation handed `Presence` a literal `null` where React has
  //     an unrendered element. Deferred, it is an element until forced — and it
  //     renders to nothing, which is the correct no-JS outcome.
  //   * **`cloneElement` no longer re-renders anything.** It merges props into a
  //     new deferred element, so it cannot re-invoke a component or advance the
  //     `useId`/`useState` counters.
  //
  // Memoised for the same reason `__albedo_t` is: forcing twice would render
  // the subtree twice and desync every id in it.
  globalThis.__albedo_lazy_element = function(type, props, children) {
    let memo;
    let forced = false;
    const shaped = {};
    if (props) {
      for (const key in props) {
        if (Object.prototype.hasOwnProperty.call(props, key)) {
          shaped[key] = props[key];
        }
      }
    }
    if (typeof children !== 'undefined') {
      shaped.children = children;
    }
    const element = {
      __albedoThunk: true,
      __albedoLazyElement: true,
      type: type,
      props: shaped,
      __albedoForce: function() {
        if (!forced) {
          if (typeof children === 'undefined') {
            memo = h(type, props);
          } else if (Array.isArray(children)) {
            memo = h.apply(null, [type, props].concat(children));
          } else {
            memo = h(type, props, children);
          }
          forced = true;
        }
        return memo;
      }
    };
    element.toString = function() { return String(element.__albedoForce()); };
    return element;
  };

  // What an API that **inspects** a child should see.
  //
  // A deferred element passes through untouched — it is already inspectable and
  // forcing it would render it outside the Provider its consumer is about to
  // wrap it in. An opaque app-code thunk has nothing to inspect, so it is
  // forced. This distinction is the reason `React.Children` works without
  // flattening the laziness it depends on.
  globalThis.__albedo_child_view = function(value) {
    while (__albedo_is_thunk(value) && value.__albedoLazyElement !== true) {
      value = value.__albedoForce();
    }
    return value;
  };

  // Shallow force, for the APIs that **inspect** a child rather than embed it —
  // `React.Children.*` (via `react_host`'s `__albedo_children_each`),
  // `isValidElement`, `cloneElement`. Those must see the child, not the closure.
  //
  // Looped rather than recursive because a thunk may return another thunk; an
  // array is left alone, since every caller already walks arrays and will force
  // each element on the way past.
  globalThis.__albedo_force_thunk = function(value) {
    while (__albedo_is_thunk(value)) {
      value = value.__albedoForce();
    }
    return value;
  };

  const __albedo_push_children = function(value, out) {
    // Forced HERE rather than at the `h(…)` call that received it: this is the
    // point where a child is actually embedded, which is after the parent
    // component's body has run and inside whatever context Providers are on the
    // stack right now. That timing IS the fix.
    if (__albedo_is_thunk(value)) {
      __albedo_push_children(value.__albedoForce(), out);
      return;
    }
    if (Array.isArray(value)) {
      for (const item of value) {
        __albedo_push_children(item, out);
      }
      return;
    }
    if (value === null || typeof value === 'undefined' || value === false) {
      return;
    }
    // Output of a prior h() call — already-safe markup, pass through verbatim.
    if (value instanceof AlbedoHtml) {
      out.push(value);
      return;
    }
    // An async component, or a promise used as a child: it holds its place.
    if (__albedo_is_thenable(value)) {
      out.push(__albedo_async_place(value));
      return;
    }
    // Plain user value (string, number, …) — escape before embedding in HTML.
    out.push(new AlbedoHtml(__albedo_escape_text(String(value))));
  };

  // Force a possibly-deferred value all the way down to one embeddable
  // `AlbedoHtml`.
  //
  // A single child is returned VERBATIM rather than re-wrapped, which keeps the
  // `type` + `props` an `__albedo_element` carries — the fields `cloneElement`
  // and Radix's `getElementRef` read. Re-wrapping would silently turn every
  // Provider-wrapped host element back into an un-cloneable one.
  const __albedo_force_children = function(value) {
    const out = [];
    __albedo_push_children(value, out);
    if (out.length === 1) {
      return out[0];
    }
    return new AlbedoHtml(out.join(''));
  };

  // ── Async components as children ─────────────────────────────────────────
  //
  // `h` returns finished markup, and an async component has none yet. It is
  // called where it stands — so it reads its context and takes its hook indexes
  // in document order, and siblings' calls go out together — and leaves a
  // place, which `__albedo_fill_async` replaces once every component settled.
  //
  // A place opens with a raw `<`, which nothing escaped can contain: a visitor's
  // text never stands in for one.
  const __albedo_is_thenable = function(value) {
    return value !== null && (typeof value === 'object' || typeof value === 'function')
      && typeof value.then === 'function';
  };
  globalThis.__albedo_is_thenable = __albedo_is_thenable;

  // This render's places, in the order they were left; null between renders.
  let __albedo_async_places = null;
  const __albedo_place_mark = '<\u0000albedo-async:';
  const __albedo_hold_place = function(place) {
    __albedo_async_places.push(place);
    return __albedo_place_mark + (__albedo_async_places.length - 1) + '>';
  };
  const __albedo_async_place = function(promise) {
    if (__albedo_async_places === null) {
      throw new Error('[albedo] an async component was used outside a render, for example in a '
        + 'constant at the top of a file. Use it inside a component.');
    }
    const place = { html: '', failed: false, error: undefined, settled: null };
    // Both outcomes are taken here, so a component that fails while an earlier
    // one is still waiting is reported in its turn.
    place.settled = promise.then(
      function(value) { place.html = __albedo_force_children(value).v; }
    ).then(undefined, function(err) { place.failed = true; place.error = err; });
    return new AlbedoHtml(__albedo_hold_place(place));
  };
  // Markup worked out from a tag's children, once they are all there: at once
  // when they already are.
  const __albedo_with_children = function(inner, work) {
    if (__albedo_async_places === null || inner.indexOf(__albedo_place_mark) === -1) {
      return work(inner);
    }
    return __albedo_hold_place({ inner: inner, work: work, settled: null });
  };
  const __albedo_fill = function(html) {
    if (html.indexOf(__albedo_place_mark) === -1) {
      return html;
    }
    return html.replace(/<\u0000albedo-async:(\d+)>/g, function(_, index) {
      const place = __albedo_async_places[index];
      return place.work ? place.work(__albedo_fill(place.inner)) : __albedo_fill(place.html);
    });
  };
  globalThis.__albedo_begin_async = function() { __albedo_async_places = []; };
  globalThis.__albedo_reset_async = function() { __albedo_async_places = null; };
  // The page's markup with every place filled: the value itself when there are
  // none, a promise otherwise.
  // What a component returns is drawn as a child is: text is text, whatever is in
  // it, and `null` or `false` is nothing.
  globalThis.__albedo_fill_async = function(value) {
    const html = String(__albedo_force_children(value));
    if (__albedo_async_places.length === 0) {
      return html;
    }
    return (async function() {
      // A component that settles may have left more places, so the length is
      // read every time round.
      for (let i = 0; i < __albedo_async_places.length; i++) {
        const place = __albedo_async_places[i];
        await place.settled;
        if (place.failed) {
          throw place.error;
        }
      }
      return __albedo_fill(html);
    })();
  };

  // Context values currently in scope, keyed by context id, innermost last.
  //
  // A stack rather than a single value because Providers nest and siblings must
  // not see each other's: `h` pushes before forcing a Provider's children and
  // pops in a `finally`, so the entry is live for exactly the subtree that is
  // lexically inside it. Reset per render — see `__albedo_reset_context`, which
  // the render entry point calls alongside the id counter, so a throw mid-render
  // cannot leak a value into the next request in this shared realm.
  const __albedo_context_values = Object.create(null);
  globalThis.__albedo_reset_context = function() {
    for (const key in __albedo_context_values) {
      delete __albedo_context_values[key];
    }
    for (const key in __albedo_context_over) {
      delete __albedo_context_over[key];
    }
  };
  // Contexts an async component was called under. Its Provider is over by the
  // time it resumes, so a read from then on cannot be answered; filled from a
  // job queued just before the call, which runs ahead of the resumption and
  // after everything the current run draws outside the Provider.
  const __albedo_context_over = Object.create(null);
  const __albedo_AsyncFunction = (async function() {}).constructor;
  const __albedo_note_context = function(type) {
    if (!(type instanceof __albedo_AsyncFunction)) {
      return;
    }
    const open = [];
    for (const key in __albedo_context_values) {
      if (__albedo_context_values[key].length > 0) {
        open.push(key);
      }
    }
    if (open.length > 0) {
      Promise.resolve().then(function() {
        for (const key of open) {
          __albedo_context_over[key] = true;
        }
      });
    }
  };
  const __albedo_context_push = function(id, value) {
    const key = String(id);
    if (!__albedo_context_values[key]) {
      __albedo_context_values[key] = [];
    }
    __albedo_context_values[key].push(value);
  };
  const __albedo_context_pop = function(id) {
    const stack = __albedo_context_values[String(id)];
    if (stack && stack.length > 0) {
      stack.pop();
    }
  };
  globalThis.__albedo_context_current = function(id) {
    const stack = __albedo_context_values[String(id)];
    if (stack && stack.length > 0) {
      return { found: true, value: stack[stack.length - 1] };
    }
    if (__albedo_context_over[String(id)] === true) {
      throw new Error('[albedo] a context was read inside an async component after it awaited, '
        + 'where its Provider is no longer open. Read it with useContext before its first await '
        + 'and pass the value down as a prop.');
    }
    return { found: false };
  };

  // Framework-level props that are never HTML attributes: `key` (React's
  // reconciliation identity), `ref` (host-node escape hatch), and `children`
  // (rendered between the tags, not on them). None is valid HTML.
  //
  // MUST match the Rust-side `is_reserved_jsx_prop` in `runtime::eval::component`
  // — this is the same rule on the far side of a language boundary, and if the
  // two lists drift, a component's SSR markup stops matching its client markup.
  const __albedo_is_reserved_prop = function(name) {
    return name === 'key' || name === 'ref' || name === 'children';
  };

  // Phase L · `<form action="action:NAME">` detection. The literals come from
  // `__ALBEDO_FORM_CONTRACT`, injected from the Rust constants in
  // `transforms::form` that the pure-Rust renderer emits from — so a Tier-B
  // form and a Tier-A form are the same markup by construction rather than by
  // two lists someone has to remember to keep in step.
  //
  // Returns the bare action name, or null for a plain HTML `<form>` (which must
  // pass through untouched and keep its native submit behaviour).
  const __albedo_form_action_name = function(type, props) {
    if (type !== 'form') {
      return null;
    }
    const contract = globalThis.__ALBEDO_FORM_CONTRACT;
    if (!contract) {
      return null;
    }
    const action = props.action;
    if (typeof action !== 'string' || action.indexOf(contract.prefix) !== 0) {
      return null;
    }
    return action.slice(contract.prefix.length);
  };

  // The URL a form-action `<form>` actually posts to when no client runtime
  // ever ran, or null when the action name cannot be a path segment.
  //
  // Mirrors `transforms::form::action_endpoint`. The prefix crosses from Rust
  // on the contract; the alphabet is restated here because a byte predicate has
  // no JSON representation — so the parity is pinned behaviourally instead, by
  // `a_form_action_name_that_cannot_be_a_url_segment_ships_no_action_attribute`
  // rendering through this shim and asserting the same refusal the pure-Rust
  // renderer makes. `.` is excluded on both sides: allowing it allows `..`.
  const __albedo_action_endpoint = function(name) {
    if (typeof name !== 'string' || name.length === 0 || name.length > 64) {
      return null;
    }
    if (!/^[A-Za-z0-9_-]+$/.test(name)) {
      return null;
    }
    const contract = globalThis.__ALBEDO_FORM_CONTRACT;
    if (!contract || typeof contract.endpointPrefix !== 'string') {
      return null;
    }
    return contract.endpointPrefix + name;
  };

  // Whether a plain `<form>` — no `action:` sentinel — still earns the hidden
  // inputs. Mirrors `transforms::form::plain_form_needs_hidden_inputs`, which
  // carries the reasoning: POST only (a GET would put the token in the URL),
  // same-origin only (an absolute action would hand the token to a third
  // party). Parity with the pure-Rust renderer is pinned behaviourally by
  // `a_plain_post_form_gets_the_hidden_inputs_through_the_shim`.
  const __albedo_plain_form_needs_hidden_inputs = function(type, props) {
    if (type !== 'form') {
      return false;
    }
    const method = props.method;
    if (typeof method !== 'string' || method.trim().toLowerCase() !== 'post') {
      return false;
    }
    const action = props.action;
    if (action === undefined || action === null || action === '') {
      return true;
    }
    if (typeof action !== 'string') {
      return false;
    }
    const trimmed = action.trim();
    if (trimmed === '') {
      return true;
    }
    return trimmed.charAt(0) === '/' && trimmed.slice(0, 2) !== '//';
  };

  // Phase P · Stream E.1 — `<children />` is the layout-wrap intrinsic, not a
  // host element. It lowers to the sentinel comment that the manifest builder's
  // `wrap_in_layouts` substitutes the inner page HTML into. Intercepted here,
  // ahead of the host-element path, exactly as the pure-Rust renderer does it —
  // otherwise a layout rendered through QuickJS emits a literal
  // `<children></children>`, nothing ever substitutes it, and the page body the
  // layout was supposed to wrap is silently dropped.
  const __albedo_layout_children_sentinel = function() {
    const contract = globalThis.__ALBEDO_MARKUP_CONTRACT;
    return contract && contract.layoutChildren ? contract.layoutChildren : '';
  };

  // Void elements take no closing tag. The set crosses from Rust on
  // `__ALBEDO_MARKUP_CONTRACT` so it cannot drift from `is_void_tag`.
  const __albedo_is_void_tag = function(tag) {
    const contract = globalThis.__ALBEDO_MARKUP_CONTRACT;
    if (!contract || !contract.voidTags) {
      return false;
    }
    return contract.voidTags.indexOf(tag) !== -1;
  };

  // React's style rule, mirroring `runtime::eval::component`'s
  // `style_object_to_css` / `hyphenate_style_name` / `style_value_to_css`.
  //
  // The *set* of unitless properties is not restated here — it crosses from
  // Rust on `__ALBEDO_MARKUP_CONTRACT` so there is one spelling of it. The
  // transform itself is algorithm, not data, and is duplicated in the same way
  // `__albedo_escape_attr` duplicates `escape_attr`: the conformance fixture
  // `render_quickjs/style_object` is what holds the two implementations equal.
  const __albedo_is_unitless_style = function(property) {
    const contract = globalThis.__ALBEDO_MARKUP_CONTRACT;
    if (!contract || !contract.styleUnitless) {
      return false;
    }
    return contract.styleUnitless.indexOf(property) !== -1;
  };

  const __albedo_hyphenate_style_name = function(name) {
    let out = '';
    for (let i = 0; i < name.length; i++) {
      const ch = name.charAt(i);
      if (ch >= 'A' && ch <= 'Z') {
        out += '-' + ch.toLowerCase();
      } else {
        out += ch;
      }
    }
    // `msTransform` hyphenates to `ms-transform`, but CSS wants `-ms-transform`.
    return out.indexOf('ms-') === 0 ? '-' + out : out;
  };

  const __albedo_style_to_css = function(style) {
    let out = '';
    // `for…in` walks a JS object in insertion order for string keys, which is
    // the authored order of the object literal — the same order the pure-Rust
    // side reconstructs from the AST.
    for (const name in style) {
      if (!Object.prototype.hasOwnProperty.call(style, name)) {
        continue;
      }
      const value = style[name];
      let rendered;
      if (value === null || typeof value === 'undefined' || typeof value === 'boolean') {
        continue;
      } else if (typeof value === 'number') {
        // `0` never takes a unit; nor do custom properties or the unitless set.
        rendered = String(value);
        if (value !== 0 && name.indexOf('--') !== 0 && !__albedo_is_unitless_style(name)) {
          rendered += 'px';
        }
      } else {
        rendered = String(value).trim();
        if (rendered === '') {
          continue;
        }
      }
      const property = name.indexOf('--') === 0 ? name : __albedo_hyphenate_style_name(name);
      if (out !== '') {
        out += ';';
      }
      out += property + ':' + rendered;
    }
    return out;
  };

  // One attribute of a host tag, as ` name="value"`, ` name`, or nothing.
  //
  // Shared by `h`'s attribute loop and by host-tag templates
  // (`transforms::host_templates`), which call it once per dynamic attribute.
  // One function, so a compiled tag and an `h` tag cannot disagree on a byte.
  // Not for `key`, `ref`, `children`, `data-albedo-id` or a form's `action` /
  // `method`: the callers handle those first.
  const __albedo_attr_one = function(key, value) {
    // `false` is NOT skipped here any more — an enumerated attribute's `false`
    // is a value it has to carry (`aria-hidden="false"`), and the attribute
    // name is what decides, so the decision moved below the rename.
    if (value === null || typeof value === 'undefined') {
      return '';
    }
    // Event handlers (`onClick={fn}`) and any other function-valued prop are
    // not HTML attributes — dropping them keeps server markup clean. The
    // client-side binding for these is carried by the Phase K opcode stream,
    // not by stringifying the closure into the tag.
    if (typeof value === 'function') {
      return '';
    }
    // One table, generated from `runtime::jsx_attributes` and installed by
    // `build_jsx_attribute_table_script`. Not a ternary chain here and a
    // `match` in the pure-Rust renderer: the two are required to agree
    // byte-for-byte (see the void-element spelling below), and two hand-kept
    // lists of the same rule is how they stop agreeing.
    const attrName = globalThis.__albedo_attr_name(key);
    // 🔑 Two spellings, and the attribute picks. A real boolean attribute is
    // present-or-absent (`disabled`); an enumerated one carries the literal
    // word (`aria-expanded="true"`), including for `false`, because a bare
    // `aria-expanded` is the empty string and assistive technology reads that
    // as *not expanded*. Radix routes every compound component's a11y through
    // boolean aria props, so this branch is what makes `asChild` + `useId`
    // amount to anything. Same table as the pure-Rust renderer.
    if (typeof value === 'boolean') {
      if (globalThis.__albedo_attr_bool_enumerated(attrName)) {
        return ' ' + attrName + '="' + (value ? 'true' : 'false') + '"';
      }
      return value === true ? ' ' + attrName : '';
    }
    // `style` is an object in JSX and CSS text in HTML. Without this it fell
    // through to `String(value)` and shipped `style="[object Object]"`.
    if (attrName === 'style' && typeof value === 'object') {
      const css = __albedo_style_to_css(value);
      return css === '' ? '' : ' style="' + __albedo_escape_attr(css) + '"';
    }
    // ALB-03 · a `javascript:` URL in href/src/action/… is replaced, by the
    // rule `runtime::jsx_attributes` generates for both server renderers.
    return ' ' + attrName + '="'
      + __albedo_escape_attr(globalThis.__albedo_attr_value(attrName, value)) + '"';
  };
  // The id this runtime stamped on every host element: no rename, no URL,
  // not a boolean — only the escape (an author may have written one).
  const __albedo_id_attr = function(id) {
    if (id === null || typeof id === 'undefined' || typeof id === 'function') {
      return '';
    }
    return ' data-albedo-id="' + __albedo_escape_attr(id) + '"';
  };
  // React's `key` is not an HTML attribute, but it IS the delta sink's
  // reconciliation identity. Stamp it as `data-albedo-key` so a keyed list's
  // Tier-B rows can be reconciled by the client sink — the QuickJS mirror of
  // Phase-K's `stamp_row_key`. (A deliberate, list-scoped divergence from the
  // plain `is_reserved_jsx_prop` strip; a stray non-list `key` just yields an
  // inert attribute.)
  const __albedo_key_attr = function(keyVal) {
    if (keyVal === false || keyVal === null
        || typeof keyVal === 'undefined' || typeof keyVal === 'function') {
      return '';
    }
    return ' data-albedo-key="' + __albedo_escape_attr(keyVal) + '"';
  };
  globalThis.__albedo_ha = __albedo_attr_one;
  globalThis.__albedo_hid = __albedo_id_attr;
  globalThis.__albedo_hk = __albedo_key_attr;

  // A child of a compiled host tag, as markup: exactly what
  // `__albedo_push_children` + `join('')` make of it, without the array.
  globalThis.__albedo_hc = function(value) {
    if (typeof value === 'string') {
      return __albedo_escape_text(value);
    }
    if (value instanceof AlbedoHtml) {
      return value.v;
    }
    if (value === null || typeof value === 'undefined' || value === false) {
      return '';
    }
    if (typeof value === 'number') {
      return String(value);
    }
    const out = [];
    __albedo_push_children(value, out);
    return out.length === 1 ? out[0].v : out.join('');
  };

  // A compiled tag's children when one of them must be forced after its later
  // siblings ran: `(markup, value, markup, …, markup)`, every value embedded
  // only now — when `h` would have, at the tag's own call.
  globalThis.__albedo_hj = function() {
    let out = arguments[0];
    for (let i = 1; i < arguments.length; i += 2) {
      out += globalThis.__albedo_hc(arguments[i]) + arguments[i + 1];
    }
    return out;
  };

  // The outermost tag of a compiled host-tag tree — the one element of the tree
  // anything can hold, so the one that keeps `type` and `props` for
  // `cloneElement` / Radix's `getElementRef`. Its attributes and children
  // arrive as finished strings; `props` is the React shape `__albedo_element`
  // gives an `h` tag, built only if something reads it (nearly nothing does,
  // and building it for every row was a tenth of a 1,000-row render, T-0140).
  // Its children are the one rendered string rather than one value per child:
  // the same markup when re-emitted, which is all a clone does with them.
  function AlbedoTpl(html, type, raw, inner) {
    this.v = html;
    this.type = type;
    this.__albedoRaw = raw;
    this.__albedoInner = inner;
  }
  AlbedoTpl.prototype = Object.create(AlbedoHtml.prototype);
  AlbedoTpl.prototype.constructor = AlbedoTpl;
  const __albedo_own_props = function(element, props) {
    Object.defineProperty(element, 'props', {
      value: props, writable: true, enumerable: true, configurable: true
    });
  };
  Object.defineProperty(AlbedoTpl.prototype, 'props', {
    configurable: true,
    get: function() {
      const inner = this.__albedoInner;
      const props = __albedo_react_props(this.__albedoRaw, inner === '' ? [] : [new AlbedoHtml(inner)]);
      __albedo_own_props(this, props);
      return props;
    },
    set: function(props) { __albedo_own_props(this, props); }
  });
  globalThis.__albedo_he = function(type, raw, attrs, inner) {
    const html = inner === '' && __albedo_is_void_tag(type)
      ? '<' + type + attrs + ' />'
      : '<' + type + attrs + '>' + inner + '</' + type + '>';
    return new AlbedoTpl(html, type, raw, inner);
  };

  // `runtime::form_controls::content_with_value`, on this side of the boundary.
  const __albedo_content_with_value = function(type, inner, value) {
    if (type === 'textarea') {
      const text = __albedo_escape_text(String(value));
      return text.charAt(0) === '\n' ? '\n' + text : text;
    }
    const wanted = (Array.isArray(value) ? value : [value]).map(String);
    return inner.replace(/<option([^>]*)>([^<]*)/g, function(whole, attrs, text) {
      const written = / value="([^"]*)"/.exec(attrs);
      const chosen = written
        ? wanted.some(function(one) { return __albedo_escape_attr(one) === written[1]; })
        : wanted.some(function(one) { return __albedo_escape_text(one) === text.trim(); });
      return chosen ? '<option' + attrs + ' selected>' + text : whole;
    });
  };

  const h = function(type, props, ...children) {
    if (type === 'children') {
      // A content sink, not a wrapper: attrs and children are ignored, matching
      // the pure-Rust intrinsic.
      return new AlbedoHtml(__albedo_layout_children_sentinel());
    }

    if (typeof type === 'function') {
      // 🔑 **Children are NOT flattened here.** Flattening forces every thunk,
      // which would run the children before this component's body — the exact
      // ordering `transforms::thunk_children` exists to remove. They are handed
      // over deferred and forced wherever the component actually embeds them.
      const mergedProps = Object.assign({}, props || {});
      if (children.length === 1) {
        mergedProps.children = children[0];
      } else if (children.length > 1) {
        mergedProps.children = children;
      }

      // A context Provider brackets the forcing of its own children, which is
      // the whole of SSR context propagation. The push must happen before the
      // children are forced and the pop after — so the value is live for
      // exactly the subtree inside it, and a throw from a consumer still
      // unwinds the stack.
      //
      // The result is forced HERE rather than left to the caller because by the
      // time the caller embeds it this Provider has already popped, and a
      // pass-through Provider returns its children untouched.
      const contextId = type.__albedoContextId;
      if (contextId) {
        __albedo_context_push(contextId, (props || {}).value);
        try {
          return __albedo_force_children(type(mergedProps));
        } finally {
          __albedo_context_pop(contextId);
        }
      }
      __albedo_note_context(type);
      return type(mergedProps);
    }

    const flatChildren = [];
    __albedo_push_children(children, flatChildren);

    // A component type that is neither a function nor a tag name must NOT fall
    // through to the element branch below — that interpolates the object into a
    // tag name and emits the literal text `<[object Object]>` into the page.
    //
    // 🪤 This used to fire for every React component library, because a package
    // bound to the real `react` in `node_modules` and `React.forwardRef` returns
    // an *object*. That cause is gone — `runtime::react_host` binds a package's
    // react to this runtime on both sides — and the guard stays for whatever
    // finds the next way in. Visible corruption in someone's HTML is the one
    // outcome worse than a named failure.
    if (typeof type !== 'string') {
      throw new Error(
        '[albedo] cannot server-render a component whose type is ' +
        (type === null ? 'null' : typeof type) +
        '. A component must be a function or a tag name; an object here is ' +
        'usually a foreign framework\'s element wrapper that Albedo does not model.'
      );
    }

    let attrs = '';
    const safeProps = props || {};
    const formAction = __albedo_form_action_name(type, safeProps);
    const formActionEndpoint = formAction === null ? null : __albedo_action_endpoint(formAction);
    const valueIsContent = type === 'textarea' || type === 'select';
    for (const key in safeProps) {
      if (!Object.prototype.hasOwnProperty.call(safeProps, key)) {
        continue;
      }
      // `runtime::form_controls`: these two show their value as content.
      if (valueIsContent && (key === 'value' || key === 'defaultValue')) {
        continue;
      }
      // The id this runtime stamped on every host element: no rename, no URL,
      // not a boolean — only the escape (an author may have written one).
      if (key === 'data-albedo-id') {
        attrs += __albedo_id_attr(safeProps[key]);
        continue;
      }
      // React's `key` is not an HTML attribute, but it IS the delta sink's
      // reconciliation identity. Stamp it as `data-albedo-key` so a keyed list's
      // Tier-B rows can be reconciled by the client sink — the QuickJS mirror of
      // Phase-K's `stamp_row_key`. `ref`/`children` stay stripped: they carry no
      // identity. (This is a deliberate, list-scoped divergence from the plain
      // `is_reserved_jsx_prop` strip; a stray non-list `key` just yields an inert
      // attribute.)
      if (key === 'key') {
        attrs += __albedo_key_attr(safeProps.key);
        continue;
      }
      if (__albedo_is_reserved_prop(key)) {
        continue;
      }
      // The sentinel `action` attribute is consumed by the rewrite below and
      // must not also ship as a literal `action="action:NAME"` — that would
      // make the form navigate to a bogus URL if the client runtime never
      // loaded, instead of simply doing nothing.
      if (formAction !== null && key === 'action') {
        continue;
      }
      // An authored `method` on a form we are giving a real endpoint to is
      // overwritten below, not honoured: an action is a mutation, and a GET
      // form would put every field in the URL bar, the history and the access
      // log. Skipped here only when there IS an endpoint, so a form whose name
      // could not become one keeps whatever the author wrote.
      if (formActionEndpoint !== null && key === 'method') {
        continue;
      }
      attrs += __albedo_attr_one(key, safeProps[key]);
    }

    // Phase L · stamp the real endpoint, the rewritten action hook, and the
    // hidden inputs as the form's first children — byte-identical to what the
    // pure-Rust renderer emits, because both read the same constants and emit
    // them in the same order (`action`, `method`, `data-albedo-action`).
    //
    // Both the URL and the attribute, not either: the attribute is what the
    // client interceptor keys on, the URL is what the browser uses when no
    // interceptor ran. The inputs ship empty; the server fills the per-session
    // token and the request's own path at request time
    // (`fill_csrf_tokens` / `fill_return_paths`).
    let inner = flatChildren.join('');
    if (valueIsContent) {
      const value = safeProps.value ?? safeProps.defaultValue;
      if (value !== null && typeof value !== 'undefined') {
        inner = __albedo_with_children(inner, function(html) {
          return __albedo_content_with_value(type, html, value);
        });
      }
    }
    if (formAction !== null) {
      const contract = globalThis.__ALBEDO_FORM_CONTRACT;
      if (formActionEndpoint !== null) {
        attrs += ' action="' + __albedo_escape_attr(formActionEndpoint) + '"';
        attrs += ' method="post"';
      }
      attrs += ' ' + contract.attr + '="' + __albedo_escape_attr(formAction) + '"';
      inner = (formActionEndpoint !== null ? contract.hiddenInputs : contract.csrfInput) + inner;
      // P6 · append this action's per-field `data-albedo-error` spans — the
      // sinks the submit projection's `SetText` targets to clear/fill
      // validation messages. The pure-Rust renderer interleaves them after
      // each field via a render-time scope stack; this shim is bottom-up
      // (children are already stringified before the form runs), so it can't
      // see which fields belong to the form and instead appends the whole
      // set at the form's end. The markup + ids come from the server
      // (`form_feedback_span_seed`, same `form_feedback_spans` the pure-Rust
      // path uses), so the nodes exist with the exact ids the projection
      // addresses — bakabox no longer hits a missing node and drops the
      // frame. Placement differs from Tier-A only for a *visible* error
      // message; on the success path (all spans cleared to empty) it is
      // indistinguishable.
      //
      // T-0068 · each slot now goes right after its own field
      // (`__albedo_place_error_spans`), so the two renderers agree for a
      // visible message too; a slot with no matching field still ends the form.
      const host = globalThis.__ALBEDO_HOST;
      const spans = host && host.formErrorSpans ? host.formErrorSpans[formAction] : null;
      if (typeof spans === 'string') {
        inner = __albedo_with_children(inner, function(html) {
          return __albedo_place_error_spans(html, spans);
        });
      }
    } else if (__albedo_plain_form_needs_hidden_inputs(type, safeProps)) {
      // A plain same-origin POST form — the sign-in forms are the first
      // instance. No `data-albedo-action` and no rewritten `action`: the
      // author's URL is the one that posts, and there is nothing for the
      // client interceptor to key on. It gets the hidden inputs — and, when
      // it posts to an endpoint whose refusal is a sentence, that endpoint's
      // one feedback sink, exactly as the pure-Rust renderer closes it.
      const contract = globalThis.__ALBEDO_FORM_CONTRACT;
      inner = contract.hiddenInputs + inner;
      const path = typeof safeProps.action === 'string'
        ? safeProps.action.trim().split(/[?#]/)[0]
        : '';
      if (contract.feedbackEndpoints.indexOf(path) !== -1) {
        // `endpoint_feedback_anchor`'s rule: the segments after the root,
        // joined with `-` onto `albedo-feedback`.
        const anchor = 'albedo-feedback'
          + path.slice(contract.feedbackEndpointRoot.length).split('/').join('-');
        inner = inner + contract.endpointFeedbackSpan
          .replace('{id}', globalThis.__albedo_fnv1a_32(contract.endpointFeedbackKey + path))
          .replace('{anchor}', anchor);
      }
    }
    // Void elements close themselves. The ` />` spelling (and the space before
    // it) is the pure-Rust renderer's, so the two agree byte-for-byte rather
    // than merely parsing to the same tree.
    if (inner === '' && __albedo_is_void_tag(String(type))) {
      return __albedo_element(
        '<' + String(type) + attrs + ' />', type, safeProps, flatChildren);
    }
    return __albedo_element(
      '<' + String(type) + attrs + '>' + inner + '</' + String(type) + '>',
      type, safeProps, flatChildren);
  };

  h.Fragment = function Fragment(fragmentProps) {
    if (!fragmentProps || typeof fragmentProps.children === 'undefined') {
      return new AlbedoHtml('');
    }
    const out = [];
    __albedo_push_children(fragmentProps.children, out);
    // Readable but not cloneable: real `props`, deliberately no `type`. A
    // Fragment has no single tag for merged props to land on — and dropping
    // them is what React observably does here too (it warns in development and
    // renders none of them), so `__albedo_clone_element` passing the element
    // through is parity, not a shortcut.
    const element = new AlbedoHtml(out.join(''));
    element.props = __albedo_react_props(fragmentProps, out);
    return element;
  };

  // Island-boundary primitive (server render context). A Tier-C island reached
  // from a server-rendered (Tier-B/async) parent is compiled to a *client
  // reference* whose module body is a stub that returns THIS — the framework's
  // canonical empty island placeholder — instead of executing island code. The
  // string is byte-identical to what the pure-Rust renderer emits for a Tier-A
  // parent's island child (`eval::core`), so a single serve-time fill pass
  // replaces it with the island's SSR markup + `data-albedo-island` marker for
  // every island uniformly, regardless of which renderer emitted the hole.
  //
  // `props` is what the parent passed THIS render — on the request path, from
  // this request's `params`/`user`/data. They ride out on the placeholder as
  // `data-albedo-props`, because the island is rendered after this render
  // returns, standalone, and nothing else survives the trip: without them an
  // island under a per-request page rendered from the props the BUILD captured.
  // The serve pass consumes the attribute and replaces the whole placeholder,
  // so it never reaches a browser. Kept to what a payload can carry: handlers
  // are compiled into the island's own bundle, and `children` is markup the
  // island skip site has never captured either.
  globalThis.__albedo_island_placeholder = function(placeholderId, props) {
    let carried = '';
    if (props && typeof props === 'object') {
      const data = {};
      let any = false;
      for (const key of Object.keys(props)) {
        const value = props[key];
        if (key === 'children' || typeof value === 'function' || typeof value === 'undefined'
            || typeof value === 'symbol') {
          continue;
        }
        data[key] = value instanceof AlbedoHtml ? value.v : value;
        any = true;
      }
      if (any) {
        carried = ' data-albedo-props="' + __albedo_escape_attr(JSON.stringify(data)) + '"';
      }
    }
    return new AlbedoHtml('<div id="' + placeholderId + '" data-albedo-tier="c"' + carried + '></div>');
  };

  // Shell-stamped anchor ids, the QuickJS half of `eval::core`'s
  // `next_element_stable_id`. Same function of the same inputs:
  // `fnv1a_32("{module_spec}#{counter}")`, one counter per file and render,
  // advanced in pre-order.
  //
  // Pre-order falls out of JS argument evaluation: JSX lowers to nested
  // `h(type, props, ...children)`, and a parent's props object — where the
  // transform put this call — is built before any child's `h(…)` runs. That is
  // why the stamp is injected as a JSX attribute rather than added inside `h`,
  // which by then has already stringified its children and would number the
  // parent last.
  //
  // Each file counts its own elements. The build renders a nested server
  // component by itself and addresses its live values and clicks to the ids it
  // got there, while a request draws it inside its page: a counter shared by the
  // page gave it other ids, so its clicks did nothing and its values landed on
  // whichever element had the number. `drawing` tells one render's counts from
  // the last one's without visiting every file.
  let __albedo_drawing = 0;
  globalThis.__albedo_reset_element_counter = function() {
    __albedo_drawing++;
  };
  // 📏 FNV-1a runs left to right, so the state after `"{spec}#"` is the same
  // for every element of a module: it is kept, and only the counter's digits
  // are hashed per element. Hashing the whole key per element was 55 of the
  // 86 ms a 1,000-row table took to render (T-0140). Same bits as before.
  // 📏 And the state after every digit but the last is kept too, per module:
  // ten consecutive ids share it, so an id costs one FNV step (T-0140 step 2,
  // where ids were half of what was left of a 1,000-row render).
  // `prefixes[q]` is the state after `"{spec}#{q}"`; `q = 0` is no digits at
  // all, because `0`–`9` have no leading digit.
  const __albedo_spec_states = Object.create(null);
  const __albedo_id_prefix = function(entry, q) {
    let state = entry.prefixes[q];
    if (state === undefined) {
      state = __albedo_fnv1a_32_from(entry.base, String(q));
      entry.prefixes[q] = state;
    }
    return state;
  };
  globalThis.__albedo_stable_id = function(moduleSpec) {
    let entry = __albedo_spec_states[moduleSpec];
    if (entry === undefined) {
      const base = __albedo_fnv1a_32_from(0x811c9dc5 >>> 0, String(moduleSpec) + '#');
      entry = { base: base, prefixes: [base], drawing: __albedo_drawing, next: 0 };
      __albedo_spec_states[moduleSpec] = entry;
    } else if (entry.drawing !== __albedo_drawing) {
      entry.drawing = __albedo_drawing;
      entry.next = 0;
    }
    const counter = entry.next++;
    const q = (counter / 10) | 0;
    const state = q === 0 ? entry.base : __albedo_id_prefix(entry, q);
    return String(Math.imul((state ^ (48 + counter - q * 10)) >>> 0, 16777619) >>> 0);
  };
  // FNV-1a over UTF-8 BYTES, matching `fnv1a_32(key.as_bytes())`. Specs are
  // ASCII in practice, but a project under a non-ASCII path would otherwise
  // hash differently on each side and silently unbind every element in it.
  globalThis.__albedo_fnv1a_32 = function(key) {
    return String(__albedo_fnv1a_32_from(0x811c9dc5 >>> 0, key) >>> 0);
  };
  const __albedo_fnv1a_32_from = function(start, key) {
    let hash = start >>> 0;
    for (let i = 0; i < key.length; i++) {
      const code = key.charCodeAt(i);
      if (code < 0x80) {
        hash = Math.imul((hash ^ code) >>> 0, 16777619) >>> 0;
        continue;
      }
      const point = key.codePointAt(i);
      if (point > 0xffff) i++;
      const bytes = point < 0x800
        ? [0xc0 | (point >> 6), 0x80 | (point & 0x3f)]
        : point < 0x10000
          ? [0xe0 | (point >> 12), 0x80 | ((point >> 6) & 0x3f), 0x80 | (point & 0x3f)]
          : [0xf0 | (point >> 18), 0x80 | ((point >> 12) & 0x3f),
             0x80 | ((point >> 6) & 0x3f), 0x80 | (point & 0x3f)];
      for (let b = 0; b < bytes.length; b++) {
        hash = Math.imul((hash ^ bytes[b]) >>> 0, 16777619) >>> 0;
      }
    }
    return hash >>> 0;
  };

  // Phase L · `<Link href>` on the QuickJS render path.
  //
  // `<Link>` is a compile-time component: `eval::core` rewrites the TAG to `a`
  // and pushes a bare `data-albedo-link` attribute. That rewrite lives in the
  // pure-Rust evaluator's JSX walker, and `transforms::link` is explicitly a
  // metadata-only pass that "does not rewrite the AST" — so nothing ever
  // rewrote it for THIS engine. JSX lowers `<Link>` to `h(Link, …)`, `Link`
  // was an undefined free identifier, and any component containing one threw
  // `Link is not defined` the moment it rendered through QuickJS.
  //
  // Why that was invisible: a route renders through the pure-Rust evaluator,
  // which handles `<Link>` fine. The QuickJS path is reached when an island is
  // rendered STANDALONE from its module path — and that call site
  // (`renderer_runtime::render_island_html`) catches the error, logs a
  // `tracing::warn!` nobody sees, and leaves the placeholder empty. The island
  // then has no `data-albedo-island` marker, so the interaction-triggered
  // bootstrap can never find a node to hydrate and the component never mounts.
  // A navigation bar with one `<Link>` in it disappeared from every page of a
  // real site with a green build and a clean console.
  //
  // Defined as a function component so `h`'s existing `typeof type ===
  // 'function'` branch invokes it. `data-albedo-link` is assigned LAST, after
  // `children` is removed, so the emitted attribute order matches
  // `eval::core` — which pushes it after the authored attrs. That parity is
  // load-bearing: the row-delta path compares the two renderers' bytes, and a
  // Tier-A `<Link>` and a Tier-C `<Link>` must agree exactly.
  globalThis.Link = function(props) {
    const merged = Object.assign({}, props || {});
    const children = merged.children;
    delete merged.children;
    delete merged['data-albedo-link'];
    merged['data-albedo-link'] = true;
    return h('a', merged, children);
  };

  globalThis.h = h;
  // What JSX lowers to (`transforms::JSX_FACTORY`): a name an app does not use.
  globalThis.__albedo_h = h;

  // The one export in the shared React host table whose implementation cannot
  // be shared: an "element" is an `AlbedoHtml` here and a vnode in the browser.
  // Routing `isValidElement` through this global keeps the table itself
  // single-sourced (`runtime::react_host`) and reduces the difference between
  // the two runtimes to one named function.
  globalThis.__albedo_is_element = function(value) {
    // A deferred element is an element — answered WITHOUT forcing, which is the
    // point of it. Radix gates its `cloneElement` calls on this, so forcing here
    // would render the child before the caller wraps it.
    if (value !== null && typeof value === 'object' && value.__albedoLazyElement === true) {
      return true;
    }
    return globalThis.__albedo_force_thunk(value) instanceof AlbedoHtml;
  };

  // `cloneElement` — `TODO.md` 9.2, and the third export whose implementation
  // cannot be shared (after `isValidElement` and `createPortal`).
  //
  // Cloning is a **re-render of one host tag** with merged props over the
  // children it already produced. See `__albedo_element` for why the element
  // carries what it carries, and why this never re-invokes a component.
  //
  // ## Prop precedence is React's, including the parts that look odd
  //
  //   * the config wins over the element's own props, key by key;
  //   * an explicit `undefined` in the config **is** copied (React only falls
  //     back to `defaultProps`, which a function component does not have) —
  //     harmless here because `h` skips `undefined`-valued props anyway;
  //   * variadic children win over `config.children`, which wins over the
  //     element's own. `cloneElement(el, undefined, kids)` — Radix's `Slot`
  //     uses precisely that shape — therefore keeps every original prop and
  //     replaces only the children.
  //
  // ## 🔴 The limit, stated here rather than found later
  //
  // A `Slottable` composition (`Slot`'s other two call sites) cannot work on
  // this renderer at all, and not because of cloning: `isSlottable` tests
  // `typeof child.type === 'function'`, and eagerness means a component's
  // element is already its *output* — a host tag. So `isSlottable` is
  // permanently false server-side and the `Slottable` branch is unreachable.
  // The `asChild` path (this function's real consumer) does not go through it.
  globalThis.__albedo_clone_element = function(element, config) {
    // `Slot` reaches here holding `props.children`, which the server defers.
    // Forced before the `instanceof` below, or every clone of a deferred child
    // would fall through the "nothing to clone onto" guard and silently return
    // the closure — `asChild` would drop the merged props it exists to apply.
    const extraChildren = [];
    for (let i = 2; i < arguments.length; i++) {
      extraChildren.push(arguments[i]);
    }

    // A deferred element clones the way React's does: merge props, keep the
    // type, render nothing. This is strictly better than the eager path below —
    // no re-render, so no risk of re-invoking a component or advancing the
    // `useId` counters — and it is what `Slot`'s `asChild` actually wants.
    if (element !== null && typeof element === 'object' && element.__albedoLazyElement === true) {
      const mergedProps = Object.assign({}, element.props, config || {});
      let mergedChildren;
      if (extraChildren.length === 1) {
        mergedChildren = extraChildren[0];
      } else if (extraChildren.length > 1) {
        mergedChildren = extraChildren;
      } else if (config && Object.prototype.hasOwnProperty.call(config, 'children')) {
        mergedChildren = config.children;
      } else {
        mergedChildren = element.props.children;
      }
      delete mergedProps.children;
      return globalThis.__albedo_lazy_element(element.type, mergedProps, mergedChildren);
    }

    // `Slot` also reaches here holding an app-code `props.children`, which is
    // opaque and must be forced before the `instanceof` below can classify it.
    element = globalThis.__albedo_force_thunk(element);

    // Nothing to clone onto: not this renderer's element, or one with no host
    // tag of its own (Fragment / empty render / portal / text).
    if (!(element instanceof AlbedoHtml) || typeof element.type !== 'string') {
      return element;
    }

    const merged = {};
    const base = element.props || {};
    for (const key in base) {
      if (Object.prototype.hasOwnProperty.call(base, key)) {
        merged[key] = base[key];
      }
    }
    if (config) {
      for (const key in config) {
        if (Object.prototype.hasOwnProperty.call(config, key)) {
          merged[key] = config[key];
        }
      }
    }

    let children = merged.children;
    if (extraChildren.length === 1) {
      children = extraChildren[0];
    } else if (extraChildren.length > 1) {
      children = extraChildren;
    }
    delete merged.children;

    return h(element.type, merged, children);
  };
}

// A1 · host-object bridge (render side). The framework hooks resolve here
// instead of through `__albedo_require("react"|"albedo")` so a real TSX hook
// component LOADS and RENDERS under QuickJS. Their values come from a
// per-render host seed (`globalThis.__ALBEDO_HOST`) the renderer installs
// just before invoking the component:
//
//   { state: { "<hookIdx>": <currentValue>, ... },   // useState, slot-backed
//     shared: { "<topic>": <currentValue>, ... } }    // useSharedSlot, broadcast-backed
//
// `useState` is positional like React: a per-render index counter
// (`__ALBEDO_HOOK_INDEX`, reset by the render entry) pairs the Nth call with
// `state["N"]`. An index the seed doesn't carry falls back to the call's own
// initial argument, so an unwritten slot renders its initial — parity with the
// pure-Rust `render_local` seeding. The setter is a no-op: a single SSR pass
// has a fixed state snapshot; mutations travel client→server as actions.
if (typeof globalThis.useState !== 'function') {
  globalThis.__ALBEDO_HOST = null;
  globalThis.__ALBEDO_HOOK_INDEX = 0;

  const __albedo_has_own = Object.prototype.hasOwnProperty;

  globalThis.useState = function(initial) {
    const index = globalThis.__ALBEDO_HOOK_INDEX++;
    const host = globalThis.__ALBEDO_HOST;
    let value = initial;
    if (host && host.state && __albedo_has_own.call(host.state, String(index))) {
      value = host.state[String(index)];
    }
    const setState = function() { /* SSR render: state is fixed for this pass */ };
    return [value, setState];
  };

  globalThis.useSharedSlot = function(topic) {
    const host = globalThis.__ALBEDO_HOST;
    const key = String(topic);
    if (host && host.shared && __albedo_has_own.call(host.shared, key)) {
      return host.shared[key];
    }
    return null;
  };

  // PRISM · a partitioned topic (`messages.where({ room: params.id })`) is not
  // knowable until a request supplies the key, so the transpile rewrites the
  // argument to this lookup and the render seeds `host.topics` by binding name
  // after resolving the spec against the route's params. Resolution lives in
  // Rust — the same resolver the subscribe path uses — so nothing mints a topic
  // string here. An unresolved binding yields null, which `useSharedSlot`
  // stringifies to a key `host.shared` will not have: the slot reads null, the
  // page renders, nothing throws.
  globalThis.__albedo_topic = function(binding) {
    const host = globalThis.__ALBEDO_HOST;
    const key = String(binding);
    if (host && host.topics && __albedo_has_own.call(host.topics, key)) {
      return host.topics[key];
    }
    return null;
  };

  // Server-side no-ops / pass-throughs so a component using the rest of the
  // hook surface neither fails to load nor crashes mid-render. Effects never
  // run during SSR; refs/memo/callback return shapes the render can read.
  globalThis.useEffect = function() {};
  globalThis.useLayoutEffect = function() {};
  globalThis.useRef = function(initial) {
    return { current: (initial === undefined ? null : initial) };
  };
  globalThis.useMemo = function(factory) {
    return (typeof factory === 'function') ? factory() : undefined;
  };
  globalThis.useCallback = function(fn) { return fn; };

  // `useId` — TODO.md 9.2. Radix (and therefore all of shadcn) calls it on
  // every primitive to wire `aria-controls`/`aria-labelledby`/`id` between a
  // trigger and its content, so its ONE requirement is that the server's string
  // and the client's string are the same. A mismatch does not warn here — it
  // silently produces markup whose aria attributes point at nothing.
  //
  // ## The pair that has to agree
  //
  // `(scope, n)`: the entry module being rendered, and a counter over `useId`
  // calls within that render.
  //
  // * **scope** — the server renders each island through its own
  //   `__ALBEDO_RENDER_COMPONENT(entry, …)` call, and the client hydrates it
  //   from a descriptor whose `module_path` is that same string
  //   (`hydration/payload.rs` compares `island.module_path == plan.entry`
  //   directly). Two islands on one page therefore cannot collide, which a bare
  //   counter would allow.
  // * **n** — components are invoked parent-first, depth-first on BOTH sides.
  //   On the client that is native: `renderComponent` runs the body and
  //   reconciles children afterwards.
  //
  //   🔴 **On the server it is bought, not free — and this comment claimed the
  //   opposite until 2026-08-24.** It read "that falls out of JS argument
  //   evaluation (a component's body runs before the `h(…)` calls for its
  //   children are made)". That is exactly backwards for children a component
  //   is *passed*: `<Wrapper><Inner/></Wrapper>` lowers to
  //   `h(Wrapper, null, h(Inner))` and JS evaluates arguments **before** the
  //   call, so `Inner`'s body ran FIRST. Measured, server vs client:
  //   `[outer=0, Wrapper=2, Inner=1]` vs `[outer=0, Wrapper=1, Inner=2]` —
  //   transposed, so the client silently rewrote every id the server had baked
  //   into the markup. `transforms::thunk_children` buys the order back by
  //   deferring each child argument of a *component* call, forcing it after the
  //   parent's body has run. **The property is one a transform maintains; if
  //   that pass is removed, this counter desyncs.**
  //
  //   ⚠️ **`__albedo_stable_id` is NOT the same property, and borrowing its
  //   justification is what made the claim above look sound.** That stamp is
  //   injected as a JSX **attribute**, so it sits in the parent's props object —
  //   which genuinely *is* built before any child's `h(…)` runs. A call in props
  //   position gets pre-order from argument evaluation; a call in **body**
  //   position, which is what `useId` is, gets the reverse. Two different
  //   mechanisms that happen to agree on the answer.
  //
  //   Pinned by `use_id_agrees_when_children_are_passed_in`
  //   (`tests/client_hydration.rs`) — written against the passed-in shape
  //   precisely because the `jsx_matrix/use_id` golden only ever covered
  //   children a component *creates*, and so passed while asserting nothing
  //   about the case Radix actually uses.
  //
  // 🪤 Note what is NOT relied on: the order the two renderers *assemble* their
  // output. The server's `h` is eager and bottom-up, which is why `form_errors`
  // is quarantined in the conformance gate. Invocation order and assembly order
  // are different things, and only the first one is load-bearing here.
  //
  // The format is deliberately not React's `:r0:` — a leading colon is legal in
  // an HTML id but needs escaping in a CSS selector, and this value reaches
  // author code. `albedo-<scope>-<n>` is unique, selector-safe, and greppable.
  let __albedo_id_counter = 0;
  let __albedo_id_scope = 'r';
  globalThis.__albedo_begin_id_scope = function(entry) {
    __albedo_id_counter = 0;
    __albedo_id_scope = globalThis.__albedo_id_slug(entry);
  };
  globalThis.__albedo_id_slug = function(entry) {
    const raw = (entry === undefined || entry === null) ? '' : String(entry);
    let slug = '';
    for (let i = 0; i < raw.length; i++) {
      const ch = raw[i];
      const ok = (ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z') || (ch >= '0' && ch <= '9');
      slug += ok ? ch : '-';
    }
    // Collapse runs and trim, so `routes/home.tsx` reads `routes-home-tsx`
    // rather than `routes-home-tsx` with doubled separators from `./`.
    slug = slug.replace(/-+/g, '-').replace(/^-|-$/g, '');
    return slug.length > 0 ? slug : 'r';
  };
  globalThis.useId = function() {
    const n = __albedo_id_counter++;
    return 'albedo-' + __albedo_id_scope + '-' + n.toString(36);
  };

  // `createPortal(children, container)` — TODO.md 9.3, server half.
  //
  // Renders NOTHING, and that is React's semantics rather than a shortcut.
  // React's own server renderer throws on a portal:
  //
  //   "Portals are not currently supported by the server renderer. Render them
  //    conditionally so that they only appear on the client render."
  //
  // (`react-dom/cjs/react-dom-server-legacy.browser.development.js`). So there
  // has never been server markup for portal content in any React app, and Radix
  // renders `<Dialog.Portal>` only while the dialog is open for precisely that
  // reason.
  //
  // Albedo emits an empty string instead of throwing. That is strictly more
  // permissive — a component that portals unconditionally renders its non-portal
  // markup here where React would fail the whole page — and it cannot produce
  // markup the client then disagrees with, because there is none to disagree
  // about. `assets/albedo-client.js` mounts the content on hydration.
  //
  // ⚠️ The consequence, said plainly: **portal content is not in the no-JS
  // render.** A Tier-A/B page whose only copy of something lives behind a portal
  // ships a page that does not contain it. That is React's behaviour too, but it
  // is a real property of the output and not a detail.
  globalThis.__albedo_createPortal = function() {
    return new AlbedoHtml('');
  };

  // Context. A Provider's value now reaches nested consumers **in this pass**.
  //
  // 🔑 The blocker was never `h` being eager — it was that JS evaluates call
  // arguments before the call, so children finished rendering before their
  // Provider ran. `transforms::thunk_children` defers a component's children,
  // and `h` brackets a Provider's forcing with a push/pop, so a consumer forced
  // inside that subtree reads the value that is live at that moment.
  //
  // ⚠️ This did not merely produce wrong values before — real Radix **threw**
  // (`` `DialogTrigger` must be used within `Dialog` ``), because
  // `createContextScope` raises on a missing context rather than falling back.
  // The island SSR then failed, no `data-albedo-island` marker was emitted, and
  // the component was absent from the page rather than merely mis-rendered.
  //
  // Resolution order: the live Provider stack, then a renderer-seeded value
  // (`host.context[id]`), then the context default — so a consumer outside any
  // Provider still renders instead of crashing.
  globalThis.__albedo_context_seq = 0;
  globalThis.createContext = function(defaultValue) {
    const id = ++globalThis.__albedo_context_seq;
    const Provider = function(props) {
      return (props && typeof props.children !== 'undefined') ? props.children : '';
    };
    Provider.__albedoContextId = id;
    const context = { __albedoContext: true, _id: id, _defaultValue: defaultValue, Provider: Provider };
    context.Consumer = function Consumer(props) {
      let render = props ? props.children : null;
      if (typeof globalThis.__albedo_child_view === 'function') { render = globalThis.__albedo_child_view(render); }
      if (Array.isArray(render)) { render = globalThis.__albedo_child_view(render[0]); }
      return typeof render === 'function' ? render(globalThis.useContext(context)) : '';
    };
    return context;
  };
  globalThis.useContext = function(context) {
    if (!context) { return undefined; }
    const live = globalThis.__albedo_context_current(context._id);
    if (live.found) {
      return live.value;
    }
    const host = globalThis.__ALBEDO_HOST;
    if (host && host.context && __albedo_has_own.call(host.context, String(context._id))) {
      return host.context[String(context._id)];
    }
    return context._defaultValue;
  };

  // `export const X = action(fn)` runs `action(fn)` at module load. Keep it a
  // benign pass-through so loading the module never throws; the action body
  // itself dispatches through the QuickJS action bridge, not this render path.
  globalThis.action = function(fn) { return fn; };
  // A `broadcast(...)` reached during render (rare) is a no-op here — render is
  // read-only; writes happen in the action bridge.
  if (typeof globalThis.broadcast !== 'function') {
    globalThis.broadcast = function() {};
  }
}
"#
}

pub(crate) fn compile_module_script_for_quickjs(
    specifier: &str,
    code: &str,
) -> RuntimeResult<String> {
    compile_module_script_for_quickjs_with_spec(specifier, code, None)
}

/// [`compile_module_script_for_quickjs`] with the **project-relative** module
/// spec the rendered markup's `data-albedo-id`s should be keyed to.
///
/// Separate from `specifier` on purpose: the engine keys modules by the path
/// imports resolve against (absolute, machine-specific), while an anchor id must
/// hash the same string the pure-Rust renderer hashes, or the opcode frame and
/// the DOM name different elements. `None` stamps nothing — the Tier-C island
/// build and any caller with no project context.
pub(crate) fn compile_module_script_for_quickjs_with_spec(
    specifier: &str,
    code: &str,
    stamp_module_spec: Option<&str>,
) -> RuntimeResult<String> {
    let normalized = code.trim();
    if normalized.is_empty() {
        return Err(RuntimeError::load(
            LoadErrorKind::EngineFailure,
            format!("module '{specifier}' is empty"),
        ));
    }

    let transpiled = transpile_module_source_for_quickjs(
        specifier,
        normalized,
        stamp_module_spec,
        TranspileTarget::Server,
    )?;

    if !transpiled.contains("export") && !transpiled.contains("import") {
        // An app's file always has its project path; one registered without it is
        // a bare function whose string is the markup, by its caller's own choice.
        return compile_legacy_expression_module(
            specifier,
            transpiled.as_str(),
            stamp_module_spec.is_none(),
        );
    }

    compile_exporting_module(specifier, transpiled.as_str())
}

fn compile_legacy_expression_module(
    specifier: &str,
    expression_source: &str,
    returns_markup: bool,
) -> RuntimeResult<String> {
    let expression = expression_source.trim().trim_end_matches(';');
    // `(props, require) => …`: what draws a component passes it no `require`.
    let mut statements = vec![
        format!("const __albedo_expression = ({expression});"),
        format!(
            "const {DEFAULT_EXPORT_LOCAL} = typeof __albedo_expression === 'function' \
             ? function(props) {{ return __albedo_expression(props, globalThis.__albedo_require); }} \
             : __albedo_expression;"
        ),
    ];
    if returns_markup {
        statements.push(format!(
            "if (typeof {DEFAULT_EXPORT_LOCAL} === 'function') \
             {{ {DEFAULT_EXPORT_LOCAL}.{RETURNS_MARKUP_FLAG} = true; }}"
        ));
    }
    build_module_record_script(
        specifier,
        &LoweredModule {
            statements,
            exports: vec![LoweredExport::new("default", DEFAULT_EXPORT_LOCAL)],
            ..LoweredModule::default()
        },
    )
}

// Visit binding positions only: property keys and default expressions do not
// introduce exports. Recursion preserves the declaration's binding order.
fn collect_export_binding_names(
    pattern: &Pat,
    names: &mut Vec<String>,
    module: &str,
) -> RuntimeResult<()> {
    match pattern {
        Pat::Ident(binding) => names.push(binding.id.sym.to_string()),
        Pat::Object(object) => {
            for property in &object.props {
                match property {
                    ObjectPatProp::KeyValue(property) => {
                        collect_export_binding_names(&property.value, names, module)?;
                    }
                    ObjectPatProp::Assign(property) => names.push(property.key.id.sym.to_string()),
                    ObjectPatProp::Rest(rest) => {
                        collect_export_binding_names(&rest.arg, names, module)?;
                    }
                }
            }
        }
        Pat::Array(array) => {
            for element in array.elems.iter().flatten() {
                collect_export_binding_names(element, names, module)?;
            }
        }
        Pat::Assign(assign) => collect_export_binding_names(&assign.left, names, module)?,
        Pat::Rest(rest) => collect_export_binding_names(&rest.arg, names, module)?,
        Pat::Expr(_) | Pat::Invalid(_) => {
            return Err(RuntimeError::load(
                LoadErrorKind::UnsupportedSyntax,
                format!(
                    "unsupported export pattern in {module}; only identifier bindings are supported"
                ),
            ));
        }
    }
    Ok(())
}

fn compile_exporting_module(specifier: &str, source: &str) -> RuntimeResult<String> {
    let lowered = lower_module_to_statements(specifier, source, &rewrite_import_declaration)?;
    build_module_record_script(specifier, &lowered)
}

/// What an unnamed default export is held in.
const DEFAULT_EXPORT_LOCAL: &str = "__albedo_default_export__";

/// One name a module exports, and the binding in its body that holds the value.
struct LoweredExport {
    name: String,
    local: String,
}

impl LoweredExport {
    fn new(name: impl Into<String>, local: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            local: local.into(),
        }
    }
}

/// One module body lowered to a flat list of classic-JS statements, and what it
/// exports. Shared by the server record wrapper ([`compile_exporting_module`])
/// and the Tier-C client island builder ([`compile_client_island_module`]) — the
/// two differ only in the import policy they pass in and how they wrap the
/// result.
#[derive(Default)]
struct LoweredModule {
    statements: Vec<String>,
    exports: Vec<LoweredExport>,
    /// The bindings that hold what each `export * from` source exports.
    stars: Vec<String>,
    /// The components the body declares, exported or not. The renderer draws
    /// one by its file and its name ([`entry_for_component`]).
    components: Vec<String>,
}

/// What holds a module inlined into an island.
const INLINED_MODULE_PREFIX: &str = "__albedo_import_";

impl LoweredModule {
    /// Add what an import lowered to. Two statements that import from one file
    /// share the one copy of it.
    fn link(&mut self, statements: Vec<String>) {
        for statement in statements {
            let inlined = statement
                .strip_prefix("const ")
                .is_some_and(|rest| rest.starts_with(INLINED_MODULE_PREFIX));
            if !(inlined && self.statements.contains(&statement)) {
                self.statements.push(statement);
            }
        }
    }

    /// The binding `name` is exported from. A later export of a name wins.
    fn export_local(&self, name: &str) -> Option<&str> {
        self.exports
            .iter()
            .rfind(|export| export.name == name)
            .map(|export| export.local.as_str())
    }
}

/// A borrowed closure rather than a bare `fn` pointer, so a rewriter can CAPTURE
/// state — specifically the project's module sources, which is what lets the
/// client-island rewriter inline an imported data module instead of refusing it.
type ImportRewriter<'a> = &'a dyn Fn(swc_ecma_ast::ImportDecl, &str) -> RuntimeResult<Vec<String>>;

fn lower_module_to_statements(
    specifier: &str,
    source: &str,
    rewrite_import: ImportRewriter<'_>,
) -> RuntimeResult<LoweredModule> {
    let unsupported = |what: String| {
        RuntimeError::load(
            LoadErrorKind::UnsupportedSyntax,
            format!("{what} in module '{specifier}'"),
        )
    };
    let module = parse_module(specifier, source)?;
    // 9.1a · computed before the walk below consumes `module.body`.
    let component_exports = crate::runtime::implied_default::exported_component_names(&module.body);
    let mut lowered = LoweredModule {
        components: declared_component_names(&module.body),
        ..LoweredModule::default()
    };
    // Function declarations: usable by every statement, whatever its place.
    let mut hoisted: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut self_imports = Vec::new();
    let mut reexports = 0usize;

    for item in module.body {
        match item {
            ModuleItem::Stmt(stmt) => {
                if let swc_ecma_ast::Stmt::Decl(Decl::Fn(declared)) = &stmt {
                    hoisted.insert(declared.ident.sym.to_string());
                }
                let snippet = normalize_statement(slice_source(source, stmt.span(), specifier)?);
                if !snippet.is_empty() {
                    lowered.statements.push(snippet);
                }
            }
            ModuleItem::ModuleDecl(decl) => match decl {
                ModuleDecl::ExportDefaultExpr(default_expr) => {
                    let expr_source = slice_source(source, default_expr.expr.span(), specifier)?;
                    lowered
                        .statements
                        .push(format!("const {DEFAULT_EXPORT_LOCAL} = ({expr_source});"));
                    lowered
                        .exports
                        .push(LoweredExport::new("default", DEFAULT_EXPORT_LOCAL));
                }
                ModuleDecl::ExportDefaultDecl(default_decl) => {
                    let decl_source = slice_source(source, default_decl.span(), specifier)?;
                    let declared = strip_export_default_prefix(&decl_source).ok_or_else(|| {
                        unsupported("unsupported default export declaration".into())
                    })?;
                    // `export default function Page` binds `Page` in the module,
                    // for the other components of the file to use.
                    let name = match &default_decl.decl {
                        swc_ecma_ast::DefaultDecl::Fn(function) => {
                            let name = function.ident.as_ref().map(|name| name.sym.to_string());
                            hoisted.extend(name.clone());
                            name
                        }
                        swc_ecma_ast::DefaultDecl::Class(class) => {
                            class.ident.as_ref().map(|name| name.sym.to_string())
                        }
                        swc_ecma_ast::DefaultDecl::TsInterfaceDecl(_) => None,
                    };
                    if let Some(name) = name {
                        lowered.statements.push(declared);
                        lowered.exports.push(LoweredExport::new("default", name));
                    } else {
                        lowered
                            .statements
                            .push(format!("const {DEFAULT_EXPORT_LOCAL} = {declared};"));
                        lowered
                            .exports
                            .push(LoweredExport::new("default", DEFAULT_EXPORT_LOCAL));
                    }
                }
                ModuleDecl::ExportDecl(export_decl) => match export_decl.decl {
                    Decl::Fn(fn_decl) => {
                        let decl_source = normalize_statement(slice_source(
                            source,
                            fn_decl.function.span,
                            specifier,
                        )?);
                        if !decl_source.is_empty() {
                            lowered.statements.push(decl_source);
                        }
                        let name = fn_decl.ident.sym.to_string();
                        hoisted.insert(name.clone());
                        lowered.exports.push(LoweredExport::new(name.clone(), name));
                    }
                    Decl::Var(var_decl) => {
                        let decl_source =
                            normalize_statement(slice_source(source, var_decl.span, specifier)?);
                        if !decl_source.is_empty() {
                            lowered.statements.push(decl_source);
                        }

                        let mut names = Vec::new();
                        for decl in var_decl.decls {
                            collect_export_binding_names(
                                &decl.name,
                                &mut names,
                                &format!("module '{specifier}'"),
                            )?;
                        }
                        for name in names {
                            lowered.exports.push(LoweredExport::new(name.clone(), name));
                        }
                    }
                    Decl::Class(class_decl) => {
                        // Slice the full `export class X …` then drop the
                        // `export` prefix so the class declaration stays a
                        // hoistable statement inside the record.
                        let decl_source = slice_source(source, export_decl.span, specifier)?;
                        let stripped = decl_source
                            .trim_start()
                            .strip_prefix("export")
                            .map(str::trim_start)
                            .ok_or_else(|| {
                                unsupported("unsupported exported class declaration".into())
                            })?;
                        lowered
                            .statements
                            .push(normalize_statement(stripped.to_string()));
                        let name = class_decl.ident.sym.to_string();
                        lowered.exports.push(LoweredExport::new(name.clone(), name));
                    }
                    other => {
                        return Err(unsupported(format!(
                            "unsupported export declaration '{other:?}'"
                        )));
                    }
                },
                ModuleDecl::ExportNamed(named_export) => {
                    let name_of = |name: &ModuleExportName| {
                        module_export_name_to_ident(name)
                            .ok_or_else(|| unsupported("unsupported named export source".into()))
                    };
                    // `export { a as b } from "./x"` is an import nothing in this
                    // module can see, and an export of it.
                    let source = named_export.src;
                    let mut imported = |lowered: &mut LoweredModule,
                                        make: &dyn Fn(Ident) -> ImportSpecifier|
                     -> RuntimeResult<String> {
                        let local = format!("__albedo_reexport_{reexports}");
                        reexports += 1;
                        let src = source
                            .clone()
                            .ok_or_else(|| unsupported("unsupported named export source".into()))?;
                        let specifier_of =
                            make(Ident::new_no_ctxt(local.as_str().into(), DUMMY_SP));
                        let import = import_of(src, specifier_of);
                        lowered.link(rewrite_import(import, specifier)?);
                        Ok(local)
                    };

                    for named_specifier in named_export.specifiers {
                        match named_specifier {
                            ExportSpecifier::Named(named) => {
                                let orig = name_of(&named.orig)?;
                                let exported = match &named.exported {
                                    Some(name) => name_of(name)?,
                                    None => orig.clone(),
                                };
                                let local = if source.is_none() {
                                    orig
                                } else {
                                    imported(&mut lowered, &|local| {
                                        if orig == "default" {
                                            return ImportSpecifier::Default(
                                                swc_ecma_ast::ImportDefaultSpecifier {
                                                    span: DUMMY_SP,
                                                    local,
                                                },
                                            );
                                        }
                                        ImportSpecifier::Named(swc_ecma_ast::ImportNamedSpecifier {
                                            span: DUMMY_SP,
                                            local,
                                            imported: Some(named.orig.clone()),
                                            is_type_only: false,
                                        })
                                    })?
                                };
                                lowered.exports.push(LoweredExport::new(exported, local));
                            }
                            ExportSpecifier::Default(default_export) => {
                                lowered.exports.push(LoweredExport::new(
                                    "default",
                                    default_export.exported.sym.to_string(),
                                ));
                            }
                            ExportSpecifier::Namespace(namespace) => {
                                let exported = name_of(&namespace.name)?;
                                let local = imported(&mut lowered, &namespace_specifier)?;
                                lowered.exports.push(LoweredExport::new(exported, local));
                            }
                        }
                    }
                }
                ModuleDecl::ExportAll(export_all) => {
                    let local = format!("__albedo_reexport_{reexports}");
                    reexports += 1;
                    let import = import_of(
                        export_all.src,
                        namespace_specifier(Ident::new_no_ctxt(local.as_str().into(), DUMMY_SP)),
                    );
                    lowered.link(rewrite_import(import, specifier)?);
                    lowered.stars.push(local);
                }
                ModuleDecl::Import(import_decl) => {
                    if imports_itself(specifier, &import_decl.src.value) {
                        self_imports.extend(import_decl.specifiers);
                    } else {
                        lowered.link(rewrite_import(import_decl, specifier)?);
                    }
                }
                other => {
                    return Err(unsupported(format!(
                        "unsupported module declaration '{other:?}'"
                    )));
                }
            },
        }
    }

    // 9.1a · the named-export slice. A module with no default and exactly one
    // exported component takes that component as its default.
    //
    // 🔑 **The rule comes from `implied_default`, not from a second copy of it
    // here.** The Tier-A evaluator makes the same decision in
    // `eval::expr::parse_module`, and `preflight` reads *that* one to decide
    // whether to refuse the build. If the two ever disagreed the failure would
    // be silent in the worst direction: the build passes, then this record has
    // no `.default` and the route serves nothing.
    if lowered.export_local("default").is_none() {
        if let Some(name) = crate::runtime::implied_default::implied_default(&component_exports) {
            lowered.exports.push(LoweredExport::new("default", name));
        }
    }

    bind_self_imports(specifier, &self_imports, &hoisted, &mut lowered)?;
    Ok(lowered)
}

/// The components a module declares at its top level, exported or not.
fn declared_component_names(body: &[ModuleItem]) -> Vec<String> {
    let mut names = Vec::new();
    let mut add = |name: &Ident| {
        if crate::runtime::implied_default::is_component_name(&name.sym) {
            names.push(name.sym.to_string());
        }
    };
    for item in body {
        let decl = match item {
            ModuleItem::Stmt(swc_ecma_ast::Stmt::Decl(decl)) => decl,
            ModuleItem::ModuleDecl(ModuleDecl::ExportDecl(export)) => &export.decl,
            ModuleItem::ModuleDecl(ModuleDecl::ExportDefaultDecl(export)) => {
                if let swc_ecma_ast::DefaultDecl::Fn(function) = &export.decl {
                    function.ident.iter().for_each(&mut add);
                }
                continue;
            }
            _ => continue,
        };
        match decl {
            Decl::Fn(function) => add(&function.ident),
            Decl::Var(var) => {
                for declarator in &var.decls {
                    if let Pat::Ident(name) = &declarator.name {
                        add(&name.id);
                    }
                }
            }
            _ => {}
        }
    }
    names
}

fn namespace_specifier(local: Ident) -> ImportSpecifier {
    ImportSpecifier::Namespace(swc_ecma_ast::ImportStarAsSpecifier {
        span: DUMMY_SP,
        local,
    })
}

fn import_of(src: Box<swc_ecma_ast::Str>, specifier: ImportSpecifier) -> ImportDecl {
    ImportDecl {
        span: DUMMY_SP,
        specifiers: vec![specifier],
        src,
        type_only: false,
        with: None,
        phase: swc_ecma_ast::ImportPhase::Evaluation,
    }
}

/// Whether `source`, written in `importer`, names `importer`.
fn imports_itself(importer: &str, source: &str) -> bool {
    if !is_relative_specifier(source) {
        return false;
    }
    let Some(file) = Path::new(importer)
        .file_name()
        .and_then(|name| name.to_str())
    else {
        return false;
    };
    let own = resolve_project_specifier_base(importer, &format!("./{file}"));
    let named = resolve_project_specifier_base(importer, source);
    crate::runtime::eval::component::import_candidates(&named).contains(&own)
}

/// `import { Row as Line } from "./Table"`, in `Table`: another name for a
/// binding the module has. There is no record to read it from yet.
fn bind_self_imports(
    specifier: &str,
    imports: &[ImportSpecifier],
    hoisted: &std::collections::HashSet<String>,
    lowered: &mut LoweredModule,
) -> RuntimeResult<()> {
    let mut first = Vec::new();
    for import in imports {
        let (local, name) = match import {
            ImportSpecifier::Default(import) => (&import.local.sym, "default".to_string()),
            ImportSpecifier::Named(import) => {
                let name = match &import.imported {
                    Some(ModuleExportName::Ident(name)) => name.sym.to_string(),
                    Some(ModuleExportName::Str(name)) => name.value.to_string(),
                    None => import.local.sym.to_string(),
                };
                (&import.local.sym, name)
            }
            ImportSpecifier::Namespace(import) => {
                let mut members = Vec::new();
                for export in &lowered.exports {
                    let key = js_string_literal(&export.name, specifier)?;
                    members.push(format!("get {key}() {{ return {}; }}", export.local));
                }
                first.push(format!(
                    "const {} = {{ {} }};",
                    import.local.sym,
                    members.join(", ")
                ));
                continue;
            }
        };
        let target = lowered.export_local(&name).ok_or_else(|| {
            RuntimeError::load(
                LoadErrorKind::UnsupportedSyntax,
                format!("'{specifier}' imports `{name}` from itself and does not export it"),
            )
        })?;
        if local.as_ref() == target {
            continue;
        }
        let alias = format!("const {local} = {target};");
        // A function declaration is there from the start. A constant is not, and
        // what uses it through this name does so when it runs.
        if hoisted.contains(target) {
            first.push(alias);
        } else {
            lowered.statements.push(alias);
        }
    }
    lowered.statements.splice(0..0, first);
    Ok(())
}

/// Resolve a relative import specifier against the module map.
///
/// Module keys are whatever the caller registered — absolute source paths in
/// the CLI's case — so this joins the importer's directory and then tries the
/// extensions a TypeScript project actually uses.
pub(crate) fn resolve_relative_module(
    importer: &str,
    source: &str,
    modules: &HashMap<String, String>,
) -> Option<String> {
    let dir = Path::new(importer).parent()?;
    let joined = dir.join(source);
    // Normalize `..` segments so `src/components/../config` becomes `src/config`.
    let mut normalized = PathBuf::new();
    for part in joined.components() {
        match part {
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            std::path::Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    let base = normalized.to_string_lossy().replace('\\', "/");
    let candidates = [
        base.clone(),
        format!("{base}.ts"),
        format!("{base}.tsx"),
        format!("{base}.js"),
        format!("{base}.jsx"),
        format!("{base}/index.ts"),
        format!("{base}/index.tsx"),
        format!("{base}/index.js"),
        format!("{base}/index.jsx"),
    ];
    modules
        .keys()
        .filter_map(|key| {
            // A scan of `.` leaves it in its files' names; `base` has none.
            let normalized_key = key.replace('\\', "/");
            let named = normalized_key.trim_start_matches("./").replace("/./", "/");
            let place = candidates
                .iter()
                .position(|candidate| *candidate == named)?;
            Some((place, key))
        })
        .min()
        .map(|(_, key)| key.clone())
}

/// Where one name imported from an npm package lives in the client chunk.
///
/// Produced by `bundler::client_npm` and consumed by the island lowering, which
/// is the whole reason it is a type and not two `String`s: the lowering must not
/// be able to invent a record key.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClientNpmBinding {
    /// The record key `__albedo_require_record` resolves.
    pub record_key: String,
    /// The property on that record, `default` for a default export, or `*` when
    /// the importer needs the record itself.
    pub export_name: String,
}

/// One island's npm bindings: specifier → imported name → where it lives.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClientNpmBindings {
    entries: BTreeMap<String, BTreeMap<String, ClientNpmBinding>>,
}

impl ClientNpmBindings {
    /// Record where one imported name resolves.
    pub fn insert(&mut self, specifier: &str, name: &str, binding: ClientNpmBinding) {
        self.entries
            .entry(specifier.to_string())
            .or_default()
            .insert(name.to_string(), binding);
    }

    /// Look one name up.
    #[must_use]
    pub fn get(&self, specifier: &str, name: &str) -> Option<&ClientNpmBinding> {
        self.entries.get(specifier)?.get(name)
    }

    /// Any binding at all for this specifier — the signal that the package
    /// resolved, as opposed to failing and leaving the island to refuse.
    #[must_use]
    pub fn contains_specifier(&self, specifier: &str) -> bool {
        self.entries.contains_key(specifier)
    }

    /// `true` when this island imports no npm package.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Tier-C client island import policy.
///
/// Framework runtime imports bind to the globals the client runtime installs.
/// A **relative project import** is inlined: the target module is lowered and
/// embedded in the island's own bundle, so the island can read a shared data
/// module the same way a Tier-A component can.
///
/// ── WHY THIS EXISTS ──────────────────────────────────────────────────
/// This used to reject every non-framework import outright, and the rejection
/// was swallowed at both call sites — so an island that referenced ANY imported
/// binding, an array or even a bare string, was classified Tier C, reported as
/// "ships a client island", and then never compiled. It rendered as an empty
/// `<div data-albedo-tier="c">` with a green build.
///
/// The practical cost was that a shared `config.ts` could not be read from an
/// island at all. Data had to be duplicated into every island that used it,
/// which is the opposite of what a compiler that owns the whole graph should
/// require.
///
/// ── HOW THE INLINING IS SCOPED ───────────────────────────────────────
/// The target module is wrapped in its own IIFE and only the imported names are
/// lifted out:
///
/// ```js
/// const __albedo_import_0 = (function(){ …target statements…
///   return { nav: nav }; })();
/// const nav = __albedo_import_0.nav;
/// ```
///
/// The IIFE is not decoration. Inlining the target's statements directly into
/// the island scope would leak its PRIVATE top-level bindings — a `const
/// suffix` in the data module would collide with an unrelated `suffix` in the
/// island. Wrapping keeps the target's internals invisible and lifts exactly
/// the imported bindings, which also makes aliasing (`import { a as b }`) a
/// plain property read.
fn rewrite_import_for_client_with_modules(
    import_decl: swc_ecma_ast::ImportDecl,
    specifier: &str,
    modules: &HashMap<String, String>,
    npm: &ClientNpmBindings,
    depth: u32,
) -> RuntimeResult<Vec<String>> {
    // Import chains are inlined recursively; the cap stops a cycle from
    // recursing until the stack dies. The manifest optimizer rejects true
    // cycles earlier, so this is a backstop rather than the primary guard.
    const MAX_INLINE_DEPTH: u32 = 8;

    let import_source = import_decl.src.value.to_string();
    if is_framework_runtime_import(import_source.as_str()) {
        return rewrite_framework_runtime_import(import_decl, specifier);
    }

    if import_source.starts_with('.') && depth < MAX_INLINE_DEPTH {
        if let Some(target_key) = resolve_relative_module(specifier, &import_source, modules) {
            let target_source = modules.get(&target_key).ok_or_else(|| {
                RuntimeError::load(
                    LoadErrorKind::ModuleMissing,
                    format!("resolved module '{target_key}' is missing"),
                )
            })?;
            let transpiled = transpile_module_source_for_quickjs(
                &target_key,
                &without_server_code(&target_key, target_source, false),
                None,
                TranspileTarget::ClientIsland,
            )?;
            let nested = |decl: swc_ecma_ast::ImportDecl, spec: &str| {
                rewrite_import_for_client_with_modules(decl, spec, modules, npm, depth + 1)
            };
            let lowered = lower_module_to_statements(&target_key, transpiled.as_str(), &nested)?;

            let named = |import: &ImportSpecifier| match import {
                ImportSpecifier::Default(_) => Some("default".to_string()),
                ImportSpecifier::Named(import) => Some(match &import.imported {
                    Some(ModuleExportName::Ident(name)) => name.sym.to_string(),
                    Some(ModuleExportName::Str(name)) => name.value.to_string(),
                    None => import.local.sym.to_string(),
                }),
                ImportSpecifier::Namespace(_) => None,
            };
            let is_json = crate::json_module::is_json_module(&target_key);
            // The names an `export *` source brings are known where it runs.
            if !is_json && lowered.stars.is_empty() {
                for name in import_decl.specifiers.iter().filter_map(named) {
                    if lowered.export_local(&name).is_none() {
                        return Err(RuntimeError::load(
                            LoadErrorKind::UnsupportedSyntax,
                            format!(
                                "Tier-C client island '{specifier}' imports `{name}` from \
                                 '{import_source}', which does not export it"
                            ),
                        ));
                    }
                }
            }

            let slot = format!(
                "{INLINED_MODULE_PREFIX}{:x}",
                fnv1a_32(format!("{specifier}:{target_key}").as_bytes())
            );
            let body = lowered.statements.join("\n");
            let mut own = Vec::with_capacity(lowered.exports.len());
            for export in &lowered.exports {
                own.push(format!(
                    "{}: {}",
                    js_string_literal(&export.name, specifier)?,
                    export.local
                ));
            }
            let own = format!("{{ {} }}", own.join(", "));
            // A `.json` file's keys are named exports, as a bundler has it.
            let exported = if is_json {
                format!(
                    "Object.assign({{}}, {DEFAULT_EXPORT_LOCAL}, {{ default: {DEFAULT_EXPORT_LOCAL} }})"
                )
            } else if lowered.stars.is_empty() {
                own
            } else {
                // Everything but their defaults; this module's own come last.
                let stars: Vec<String> = lowered
                    .stars
                    .iter()
                    .map(|star| format!("Object.assign({{}}, {star}, {{ default: undefined }})"))
                    .collect();
                format!("Object.assign({}, {own})", stars.join(", "))
            };

            // Written once however many statements import from the file: see
            // `LoweredModule::link`.
            let mut out = vec![format!(
                "const {slot} = (function(){{\n{body}\nreturn {exported};\n}})();"
            )];

            // Bind each local name the island actually imported.
            for spec in &import_decl.specifiers {
                let local = match spec {
                    ImportSpecifier::Named(import) => &import.local.sym,
                    ImportSpecifier::Default(import) => &import.local.sym,
                    ImportSpecifier::Namespace(import) => &import.local.sym,
                };
                match named(spec) {
                    Some(name) => {
                        let key = js_string_literal(&name, specifier)?;
                        out.push(format!("const {local} = {slot}[{key}];"));
                    }
                    None => out.push(format!("const {local} = {slot};")),
                }
            }
            return Ok(out);
        }
    }

    // Tier C · Phase 2 — a bare npm specifier binds to the client chunk.
    //
    // 🔑 **Nothing is inlined here.** The package lives in a content-hashed
    // `/_albedo/npm/<pkg>.<hash>.js` loaded before this script, and the island
    // reads it through the same lazy record linker the server uses. That is why
    // the depth cap above is irrelevant to package graphs and why two islands
    // importing the same package cost one transfer, not two.
    if npm.contains_specifier(import_source.as_str()) {
        return bind_npm_import_for_client(&import_decl, specifier, import_source.as_str(), npm);
    }

    // Tier C · Phase 3 — a Node built-in is named, not left to the generic
    // "did not resolve" sentence.
    //
    // 🔑 **The same table the bundler consults** (`runtime::node_builtins`), so
    // the two cannot drift. The bundler reaches it after `node_modules`
    // resolution fails; this is the *other* door — an island whose import never
    // produced a client binding — and it is the message a user sees first,
    // because the bundler's own reason lands in the build log.
    if let Some(reason) = crate::runtime::node_builtins::refusal(import_source.as_str()) {
        return Err(RuntimeError::load(
            LoadErrorKind::UnsupportedSyntax,
            format!("Tier-C client island '{specifier}': {reason}"),
        ));
    }

    Err(RuntimeError::load(
        LoadErrorKind::UnsupportedSyntax,
        format!(
            "Tier-C client island '{specifier}' imports '{import_source}', which did not resolve \
             for the browser; framework runtime imports (react/react-dom/albedo), relative \
             project modules and bundled npm packages resolve client-side. If this is an npm \
             package, the build log names why its client bundle failed."
        ),
    ))
}

/// Bind one npm import against the client chunk's record table.
///
/// Every specifier form lands on `__albedo_require_record(<key>)`, which is
/// **memoised and lazy**: the factory for a file runs at most once, on first
/// access, and the record is published before the body runs so an import cycle
/// inside the package observes a partially-initialized record rather than
/// recursing — Node's `CommonJS` discipline, unchanged from the server.
///
/// A demanded name that the bundler could not resolve is a **build error**, not
/// an `undefined` binding discovered when the island first renders. The bundler
/// already refuses at that point; this is the second gate, for the case where a
/// binding table and an import list disagree.
fn bind_npm_import_for_client(
    import_decl: &ImportDecl,
    specifier: &str,
    import_source: &str,
    npm: &ClientNpmBindings,
) -> RuntimeResult<Vec<String>> {
    let record_of = |name: &str| -> RuntimeResult<String> {
        let binding = npm.get(import_source, name).ok_or_else(|| {
            RuntimeError::load(
                LoadErrorKind::ModuleMissing,
                format!(
                    "Tier-C client island '{specifier}' imports '{name}' from '{import_source}', \
                     but the client bundle has no binding for it"
                ),
            )
        })?;
        let key = js_string_literal(&binding.record_key, specifier)?;
        let record = format!("globalThis.__albedo_require_record({key})");
        if binding.export_name == "*" {
            return Ok(record);
        }
        let property = js_string_literal(&binding.export_name, specifier)?;
        Ok(format!("{record}[{property}]"))
    };

    // `import "pkg"` — run the module for its effects. The bundler records this
    // as a `*` demand (the package is taken whole), so the record is the module.
    if import_decl.specifiers.is_empty() {
        return Ok(vec![format!("{};", record_of("*")?)]);
    }

    let mut out = Vec::with_capacity(import_decl.specifiers.len());
    for import_specifier in &import_decl.specifiers {
        match import_specifier {
            ImportSpecifier::Default(default_specifier) => {
                let expression = record_of("default")?;
                out.push(format!(
                    "const {} = {expression};",
                    default_specifier.local.sym
                ));
            }
            ImportSpecifier::Namespace(namespace_specifier) => {
                let expression = record_of("*")?;
                out.push(format!(
                    "const {} = {expression};",
                    namespace_specifier.local.sym
                ));
            }
            ImportSpecifier::Named(named) => {
                let imported = match &named.imported {
                    Some(ModuleExportName::Ident(ident)) => ident.sym.to_string(),
                    Some(ModuleExportName::Str(literal)) => literal.value.to_string(),
                    None => named.local.sym.to_string(),
                };
                let expression = record_of(&imported)?;
                out.push(format!("const {} = {expression};", named.local.sym));
            }
        }
    }
    Ok(out)
}

/// A3.2 — lower one Tier-C island component to a **browser** script.
///
/// The component is transpiled with the same JSX pragma as the server
/// ([`transpile_module_source_for_quickjs`]), then lowered to classic-JS
/// statements with framework imports bound to globals. The result is wrapped in
/// an IIFE that self-registers the default export with the client runtime under
/// `component_id`, so `__ALBEDO_HYDRATE_ISLAND` can resolve it. Bare `h`,
/// `useState`, … resolve to the globals `assets/albedo-client.js` installs — the
/// same mechanism that lets one transpiled module run on both sides.
pub fn compile_client_island_module(
    specifier: &str,
    source: &str,
    component_id: u64,
) -> RuntimeResult<String> {
    compile_client_island_module_with_modules(specifier, source, component_id, &HashMap::new())
}

/// [`compile_client_island_module`], with the project's module sources so a
/// relative import can be inlined into the island bundle.
///
/// Callers that hold the module map should prefer this: without it an island
/// referencing ANY imported binding fails to compile, and the caller's error
/// handling decides whether that is loud or silent. The map is keyed however
/// the caller registered its modules (absolute source paths, in the CLI's
/// case); `resolve_relative_module` normalizes separators before matching.
pub fn compile_client_island_module_with_modules(
    specifier: &str,
    source: &str,
    component_id: u64,
    modules: &HashMap<String, String>,
) -> RuntimeResult<String> {
    compile_client_island_module_with_npm(
        specifier,
        source,
        component_id,
        modules,
        &ClientNpmBindings::default(),
    )
}

/// [`compile_client_island_module_with_modules`], plus the island's npm bindings.
///
/// Tier C · Phase 2. `npm` comes from `bundler::client_npm::build_client_npm_graph`
/// and says, per bare specifier and per imported name, which record in the
/// content-hashed client chunk the binding resolves to. Without it a bare
/// specifier is refused, which is exactly the pre-Phase-2 behaviour — so every
/// caller that has no chunk pipeline keeps working unchanged, and the ones that
/// do get npm by passing one more argument.
///
/// `entry` is the island's module, or one component of it
/// ([`entry_for_component`]).
pub fn compile_client_island_module_with_npm(
    entry: &str,
    source: &str,
    component_id: u64,
    modules: &HashMap<String, String>,
    npm: &ClientNpmBindings,
) -> RuntimeResult<String> {
    let (specifier, component) = split_entry(entry);
    let source = without_server_code(specifier, source, true);
    // `None`: an island's markup is produced by the browser runtime, which has
    // no `__albedo_stable_id` — stamping here would be a ReferenceError on the
    // island's first render.
    let transpiled = transpile_module_source_for_quickjs(
        specifier,
        &source,
        None,
        TranspileTarget::ClientIsland,
    )?;

    let lowered = if !transpiled.contains("export") && !transpiled.contains("import") {
        // A bare expression module (`(props) => …`) — the expression itself is
        // the default export.
        let expr = transpiled.trim().trim_end_matches(';');
        LoweredModule {
            statements: vec![format!("const {DEFAULT_EXPORT_LOCAL} = ({expr});")],
            exports: vec![LoweredExport::new("default", DEFAULT_EXPORT_LOCAL)],
            ..LoweredModule::default()
        }
    } else {
        {
            let rewriter = |decl: swc_ecma_ast::ImportDecl, spec: &str| {
                rewrite_import_for_client_with_modules(decl, spec, modules, npm, 0)
            };
            lower_module_to_statements(specifier, transpiled.as_str(), &rewriter)?
        }
    };

    let default_local = match component {
        Some(name) => lowered
            .components
            .iter()
            .any(|declared| declared == name)
            .then_some(name),
        None => lowered.export_local("default"),
    }
    .ok_or_else(|| {
        RuntimeError::load(
            LoadErrorKind::UnsupportedSyntax,
            match component {
                Some(name) => format!("'{specifier}' declares no component `{name}` to hydrate"),
                None => {
                    format!("Tier-C client island '{specifier}' has no default export to hydrate")
                }
            },
        )
    })?;

    let id_literal = js_string_literal(&component_id.to_string(), specifier)?;
    let body = lowered.statements.join("\n");
    Ok(format!(
        "(function(){{\n{body}\nif(globalThis.__albedoClient){{globalThis.__albedoClient.registerComponent({id_literal}, {default_local});}}\n}})();\n"
    ))
}

/// How an npm file lowers to a record factory (decided by the resolver from
/// the file extension and the nearest `package.json` `"type"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NpmModuleFormat {
    /// An ES module — imports/exports are rewritten onto the record linker.
    Esm,
    /// A `CommonJS` module — wrapped with `module`/`exports`/`require` shims;
    /// the record gets `default = module.exports` plus copied named props
    /// (Node's CJS→ESM interop shape).
    Cjs,
    /// A JSON module — the parsed value is the `default` export, object keys
    /// are also exposed as named exports.
    Json,
}

/// A2 · lower one npm file to a **lazy factory registration script**.
///
/// Unlike project modules (eager records via [`compile_module_script_for_quickjs`]),
/// npm files register `__ALBEDO_NPM_FACTORIES[key] = function(__albedo_exports) {…}`
/// and only execute on first import — which is what makes load order
/// irrelevant and import cycles safe (see `build_npm_runtime_helpers_script`).
///
/// `resolve` maps every raw specifier appearing in `source` to its canonical
/// record key; a specifier missing from the map is a resolver bug and fails
/// loudly here rather than at run time.
pub(crate) fn compile_npm_module_script(
    key: &str,
    source: &str,
    format: NpmModuleFormat,
    resolve: &HashMap<String, String>,
) -> RuntimeResult<String> {
    let source = source.trim_start_matches('\u{feff}');
    match format {
        NpmModuleFormat::Esm => compile_npm_esm_module(key, source, resolve),
        NpmModuleFormat::Cjs => compile_npm_cjs_module(key, source, resolve),
        NpmModuleFormat::Json => compile_npm_json_module(key, source),
    }
}

/// An ES module becomes a CommonJS body whose exports are getters.
///
/// Getters, because ES bindings are live: two modules that import each other
/// read what the other holds *now*. Copying the values across when a module ran
/// left whichever ran first with `undefined` — every package with an import
/// cycle.
fn compile_npm_esm_module(
    key: &str,
    source: &str,
    resolve: &HashMap<String, String>,
) -> RuntimeResult<String> {
    let body = esm_to_commonjs(key, source)?;
    let mut script = npm_factory_head(key, resolve)?;
    script.push_str(&format!(
        "  (function(exports, require) {{\n{body}\n  }})(__albedo_exports, __albedo_npm_require);\n}};"
    ));
    Ok(script)
}

/// `import.meta` as a package in a bundle may read it.
struct ImportMetaShim;

impl VisitMut for ImportMetaShim {
    fn visit_mut_expr(&mut self, expr: &mut swc_ecma_ast::Expr) {
        use swc_common::DUMMY_SP;
        use swc_ecma_ast::Expr;

        expr.visit_mut_children_with(self);
        if matches!(expr, Expr::MetaProp(meta) if meta.kind == swc_ecma_ast::MetaPropKind::ImportMeta)
        {
            *expr = Expr::Member(swc_ecma_ast::MemberExpr {
                span: DUMMY_SP,
                obj: Box::new(Expr::Ident(swc_ecma_ast::Ident::new_no_ctxt(
                    "globalThis".into(),
                    DUMMY_SP,
                ))),
                prop: swc_ecma_ast::MemberProp::Ident(swc_ecma_ast::IdentName::new(
                    "__albedo_import_meta".into(),
                    DUMMY_SP,
                )),
            });
        }
    }
}

/// One file of an island's bundle, as a record registered through
/// [`island_record_helpers`].
///
/// In an ES module every specifier is already a record key. `resolve` is a
/// `CommonJS` module's map of specifiers to keys.
pub(crate) fn compile_island_module(
    key: &str,
    source: &str,
    format: NpmModuleFormat,
    resolve: &HashMap<String, String>,
) -> RuntimeResult<String> {
    let key_literal = js_string_literal(key, key)?;
    match format {
        NpmModuleFormat::Esm => {
            let (body, interop) = esm_to_commonjs_with(key, source, true)?;
            let params: String = ISLAND_INTEROP
                .iter()
                .filter(|(name, _)| interop.contains(name))
                .map(|(_, param)| format!(", {param}"))
                .collect();
            let wanted: Vec<&str> = ISLAND_INTEROP
                .iter()
                .filter(|(name, _)| interop.contains(name))
                .map(|(_, param)| *param)
                .collect();
            // Which interop functions it takes, one letter each, and whether
            // Node would treat it as an ES module.
            let mut flags: String = wanted
                .iter()
                .filter_map(|param| param.chars().last())
                .collect();
            if key.ends_with(".mjs") {
                flags.push('n');
            }
            let flags = if flags.is_empty() {
                String::new()
            } else {
                format!(", {}", js_string_literal(&flags, key)?)
            };
            Ok(format!(
                "__albedo_esm({key_literal}, function(exports, require{params}) {{\n{body}\n}}{flags});"
            ))
        }
        NpmModuleFormat::Cjs => {
            // Sorted, so a chunk's bytes — and the hash in its URL — are stable.
            let ordered: BTreeMap<&String, &String> = resolve.iter().collect();
            let map = serde_json::to_string(&ordered).map_err(|err| {
                RuntimeError::load(
                    LoadErrorKind::EngineFailure,
                    format!("failed to serialize require map for npm module '{key}': {err}"),
                )
            })?;
            Ok(format!(
                "__albedo_cjs({key_literal}, {map}, function(module, exports, require, __filename, __dirname, global) {{\n{source}\n}});"
            ))
        }
        NpmModuleFormat::Json => compile_npm_json_module(key, source),
    }
}

/// The interop functions an ES module's lowering calls, and the parameter each
/// record takes it as.
const ISLAND_INTEROP: [(&str, &str); 3] = [
    ("_interop_require_default", "__albedo_interop_d"),
    ("_interop_require_wildcard", "__albedo_interop_w"),
    ("_export_star", "__albedo_interop_s"),
];

/// What registers the records of an island's bundle, on both sides.
pub(crate) fn island_record_helpers() -> String {
    r#"
(function(g) {
  if (g.__albedo_esm) { return; }
  var has = Object.prototype.hasOwnProperty;
  var define = Object.defineProperty;
  function value(key, node) {
    var record = g.__albedo_require_record(key);
    if (!record || record.__albedo_cjs !== true) { return record; }
    return node ? g.__albedo_node_view(record) : record.__albedo_cjs_value;
  }
  function byDefault(module) { return module && module.__esModule ? module : { default: module }; }
  function star(from, to) {
    Object.keys(from).forEach(function(name) {
      if (name === 'default' || has.call(to, name)) { return; }
      define(to, name, { enumerable: true, get: function() { return from[name]; } });
    });
    return from;
  }
  function wildcard() {
    var known = new WeakMap();
    return function(module) {
      if (module && module.__esModule) { return module; }
      if (module === null || (typeof module !== 'object' && typeof module !== 'function')) { return { default: module }; }
      if (known.has(module)) { return known.get(module); }
      var out = { __proto__: null };
      for (var name in module) {
        if (name === 'default' || !has.call(module, name)) { continue; }
        var found = Object.getOwnPropertyDescriptor(module, name);
        if (found && (found.get || found.set)) { define(out, name, found); } else { out[name] = module[name]; }
      }
      out.default = module;
      known.set(module, out);
      return out;
    };
  }
  g.__albedo_esm = function(key, body, flags) {
    flags = flags || '';
    var node = flags.indexOf('n') >= 0;
    g.__ALBEDO_NPM_FACTORIES[key] = function(exports) {
      var args = [exports, function(from) { return value(from, node); }];
      for (var i = 0; i < flags.length; i++) {
        if (flags[i] === 'd') { args.push(byDefault); }
        else if (flags[i] === 'w') { args.push(wildcard()); }
        else if (flags[i] === 's') { args.push(star); }
      }
      body.apply(undefined, args);
    };
  };
  g.__albedo_cjs = function(key, map, body) {
    g.__ALBEDO_NPM_FACTORIES[key] = function(exports) {
      var module = { exports: {} };
      define(exports, '__albedo_cjs', { value: true });
      define(exports, '__albedo_cjs_value', { get: function() { return module.exports; } });
      var require = function(specifier) {
        var from = String(specifier);
        if (!has.call(map, from)) { throw new Error('@MISSING@' + from); }
        return value(map[from], false);
      };
      body.call(module.exports, module, module.exports, require, key, key.slice(0, Math.max(0, key.lastIndexOf('/'))), g);
      var out = module.exports;
      exports['default'] = out && out.__esModule === true && 'default' in out ? out.default : out;
      if (out && (typeof out === 'object' || typeof out === 'function')) {
        Object.keys(out).forEach(function(name) {
          if (name !== 'default') { exports[name] = out[name]; }
        });
      }
    };
  };
})(globalThis);
"#
    .replace("@MISSING@", MODULE_MISSING_MARKER)
}

/// How a shared value is written as text. One copy, run by the server that draws
/// it and by an island that draws it again in the browser.
const SLOT_TEXT_RULE: &str = r#"
(function(globalThis) {
  // B4 · the paint rule for a stamped scalar shared-slot read. The marker
  // (`transforms::shared_slot_lists`) folds every anchored read through this,
  // so what SSR writes into the holder is what a later `SlotSet` will write
  // over it — the client applies the same table to the topic's JSON.
  //
  // Only anchored reads are folded, so this does not change how JSX coerces
  // anything else. The table:
  //
  //   null / undefined -> ""          (matches `h`'s child skip)
  //   string           -> the string  (unquoted — the SSR behaviour, kept)
  //   number / boolean -> String(v)
  //   anything else    -> JSON        (was `[object Object]`, and `123` for
  //                                    the array [1,2,3])
  //
  // JSON for the object case rather than `String(v)` because the live wire
  // carries the topic's JSON encoding: agreeing on `[object Object]` would
  // mean shipping a value the client cannot paint back, and agreeing on
  // anything else would mean a second encoding on the wire.
  // `path` is the dotted projection the holder also carries as
  // `data-albedo-slot-path`, present only for `<span>{status.state}</span>`.
  // Walking it here rather than leaving `status.state` in the tree is what
  // keeps an unresolved topic from throwing: `useSharedSlot` answers null for a
  // topic this request had no value for, and `null.state` would take the route
  // down instead of rendering empty and going live when the value arrives.
  globalThis.__albedo_slot_text = function(value, path) {
    if (typeof path === 'string' && path.length > 0) {
      const segments = path.split('.');
      for (let i = 0; i < segments.length; i++) {
        if (value === null || typeof value !== 'object') { return ''; }
        value = value[segments[i]];
      }
    }
    if (value === null || typeof value === 'undefined') { return ''; }
    if (typeof value === 'string') { return value; }
    if (typeof value === 'number' || typeof value === 'boolean') { return String(value); }
    let text;
    try {
      text = JSON.stringify(value);
    } catch (err) {
      // A cycle, or a `toJSON` that throws. A render must not die over the
      // formatting of one text node.
      return '';
    }
    // `JSON.stringify` answers `undefined` for a function or a symbol, and
    // `String(undefined)` downstream would paint the word "undefined".
    return typeof text === 'string' ? text : '';
  };

  // The text of a holder with more in it than one value, by the parts it carries
  // as `data-albedo-slot-text`. `slotFillText` in `albedo-runtime.js` is the same
  // function. `false` is nothing and a list is its items, as they are in JSX.
  const __albedo_fill_one = function(value) {
    if (value === false) { return ''; }
    if (Array.isArray(value)) { return value.map(__albedo_fill_one).join(''); }
    return globalThis.__albedo_slot_text(value);
  };
  globalThis.__albedo_slot_fill = function(topic, parts) {
    return JSON.parse(parts).map(function(part) {
      if (typeof part === 'string') { return part; }
      let value = topic;
      const path = part.p ? part.p.split('.') : [];
      for (let i = 0; i < path.length; i++) {
        value = value === null || typeof value !== 'object' ? undefined : value[path[i]];
      }
      if ('or' in part) { value = value || part.or; }
      if ('nn' in part) { value = value ?? part.nn; }
      return __albedo_fill_one(value);
    }).join('');
  };
})(globalThis);
"#;

/// The URL of what a page loads beside `client.js` when an island on it reads a
/// shared value.
pub const LIVE_RUNTIME_URL: &str = "/_albedo/live.js";

/// Everything served at [`LIVE_RUNTIME_URL`].
#[must_use]
pub fn build_live_runtime_script() -> String {
    format!("{LIVE_STORE}{SLOT_TEXT_RULE}")
}

/// The page's live values, as its islands read them: seeded from the request
/// that drew the page, kept current by what its live lane brings.
///
/// A message is `{v, all}` — the value and the stamp that names it — or
/// `{v, from, at, del, rows}`, a splice of the value named `from`. One that does
/// not follow what is held is not applied: the page is read again.
pub(crate) const LIVE_STORE: &str = r#"
(function(g) {
  if (g.__albedo_live) { return; }
  var table = function() { return Object.create(null); };
  var topics = table(), held = table(), slots = table(), early = table();
  var listeners = table(), subscribers = table(), asking = false;
  function has(of, key) { return Object.prototype.hasOwnProperty.call(of, key); }
  function same(a, b) { return a === b || JSON.stringify(a) === JSON.stringify(b); }
  // A row that did not change is the object it was, so a memoised row stays put.
  function keeping(was, now) {
    if (!Array.isArray(was) || !Array.isArray(now)) { return same(was, now) ? was : now; }
    var out = now.slice(), head = 0, tail = 0, least = Math.min(was.length, now.length);
    while (head < least && same(was[head], now[head])) { out[head] = was[head]; head++; }
    while (tail < least - head && same(was[was.length - 1 - tail], now[now.length - 1 - tail])) {
      out[out.length - 1 - tail] = was[was.length - 1 - tail]; tail++;
    }
    return head === was.length && head === now.length ? was : out;
  }
  function put(topic, value, v) {
    var was = held[topic], changed = !was || was.value !== value;
    held[topic] = { value: value, v: v };
    if (changed) { (listeners[topic] || []).slice().forEach(function(listener) { listener(); }); }
  }
  function valid(message) {
    if (!message || !Number.isSafeInteger(message.v) || message.v < 0) { return false; }
    return has(message, 'all') || (Number.isSafeInteger(message.from) && message.from >= 0 &&
      message.v > message.from && Number.isSafeInteger(message.at) && message.at >= 0 &&
      Number.isSafeInteger(message.del) && message.del >= 0 && Array.isArray(message.rows));
  }
  function apply(topic, message) {
    var was = held[topic];
    if (!valid(message)) { again(); return; }
    if (has(message, 'all')) {
      if (!was || message.v >= was.v) { put(topic, was ? keeping(was.value, message.all) : message.all, message.v); }
    } else if (was && message.v <= was.v) { return; }
    else if (was && message.from === was.v && Array.isArray(was.value)) {
      if (message.at > was.value.length || message.del > was.value.length - message.at) { again(); return; }
      var next = was.value;
      if (message.del || message.rows.length) {
        // Concatenation keeps row identity without one function argument per inserted row.
        next = was.value.slice(0, message.at).concat(message.rows, was.value.slice(message.at + message.del));
      }
      put(topic, next, message.v);
    } else if (!was || message.v > was.v) { again(); }
  }
  // Something was missed: take the values a fresh page would hold.
  function again() {
    if (asking || typeof g.fetch !== 'function' || !g.document) { return; }
    asking = true;
    g.setTimeout(function() {
      g.fetch(g.location.href, { credentials: 'same-origin', cache: 'no-store' }).then(function(answer) {
        return answer.ok ? answer.text() : '';
      }).then(function(html) {
        asking = false;
        var page = new g.DOMParser().parseFromString(html, 'text/html');
        [].forEach.call(page.querySelectorAll('script[data-albedo-live]'), function(one) {
          var data = JSON.parse(one.textContent);
          Object.keys(data.shared).forEach(function(topic) {
            apply(topic, { v: data.shared[topic].v, all: data.shared[topic].value });
          });
        });
      }, function() { asking = false; });
    }, 250);
  }
  g.__albedo_live = {
    // Returns this seed's values, by topic: what the island's markup holds.
    seed: function(data) {
      var seeded = table();
      Object.keys(data.topics).forEach(function(read) { topics[read] = data.topics[read]; });
      Object.keys(data.shared).forEach(function(topic) {
        var one = data.shared[topic], waiting = early[one.slot] || [];
        slots[one.slot] = topic;
        delete early[one.slot];
        apply(topic, { v: one.v, all: one.value });
        seeded[topic] = held[topic].v === one.v ? held[topic].value : one.value;
        // What the lane brought before this island woke.
        waiting.forEach(function(message) { apply(topic, message); });
      });
      return seeded;
    },
    set: function(slot, text) {
      var message = null;
      try { message = JSON.parse(text); } catch (_e) { return; }
      if (has(slots, slot)) { apply(slots[slot], message); }
      else if (valid(message)) {
        var waiting = early[slot] || [];
        if (has(message, 'all')) {
          // A delayed seed must not erase a newer value or the changes after it.
          waiting = waiting.filter(function(one) { return one.v > message.v; });
          waiting.unshift(message);
        } else { waiting.push(message); }
        early[slot] = waiting;
      }
    },
    topic: function(read) { return has(topics, read) ? topics[read] : null; },
    knows: function(topic) { return has(held, topic); },
    read: function(topic) { return has(held, topic) ? held[topic].value : null; },
    subscribe: function(topic) {
      if (!subscribers[topic]) {
        subscribers[topic] = function(listener) {
          (listeners[topic] = listeners[topic] || []).push(listener);
          return function() {
            listeners[topic] = listeners[topic].filter(function(other) { return other !== listener; });
          };
        };
      }
      return subscribers[topic];
    }
  };
  g.__albedo_topic = g.__albedo_live.topic;
})(globalThis);
"#;

fn esm_to_commonjs(key: &str, source: &str) -> RuntimeResult<String> {
    esm_to_commonjs_with(key, source, false).map(|(code, _)| code)
}

/// Renames the interop functions to the parameters a record takes them as.
struct InteropParams {
    helpers: swc_common::Mark,
    unresolved: swc_common::SyntaxContext,
    used: Vec<&'static str>,
    unknown: bool,
}

impl VisitMut for InteropParams {
    fn visit_mut_ident(&mut self, ident: &mut swc_ecma_ast::Ident) {
        if ident.ctxt.outer() != self.helpers {
            return;
        }
        let Some((name, param)) = ISLAND_INTEROP.iter().find(|(name, _)| *name == &*ident.sym)
        else {
            self.unknown = true;
            return;
        };
        if !self.used.contains(name) {
            self.used.push(name);
        }
        ident.sym = (*param).into();
        ident.ctxt = self.unresolved;
    }
}

/// `interop_as_params`: take the interop functions as parameters rather than
/// define them in the module. Returns the code and the names it takes.
fn esm_to_commonjs_with(
    key: &str,
    source: &str,
    interop_as_params: bool,
) -> RuntimeResult<(String, Vec<&'static str>)> {
    use swc_common::comments::SingleThreadedComments;
    use swc_ecma_transforms_base::feature::FeatureFlag;
    use swc_ecma_transforms_base::fixer::fixer;
    use swc_ecma_transforms_base::helpers::{inject_helpers, Helpers, HELPERS};
    use swc_ecma_transforms_base::hygiene::hygiene;
    use swc_ecma_transforms_module::common_js::{common_js, Config};
    use swc_ecma_transforms_module::util::ImportInterop;

    let globals = Globals::new();
    GLOBALS.set(&globals, || {
        let (mut module, source_map) =
            parse_module_with_syntax(key, source, Syntax::Es(EsSyntax::default()))?;
        let unresolved_mark = Mark::new();
        let top_level_mark = Mark::new();
        module.visit_mut_with(&mut ImportMetaShim);
        module.visit_mut_with(&mut resolver(unresolved_mark, top_level_mark, false));
        let helpers = Helpers::new(false);
        let mut interop = InteropParams {
            helpers: helpers.mark(),
            unresolved: swc_common::SyntaxContext::empty().apply_mark(unresolved_mark),
            used: Vec::new(),
            unknown: false,
        };
        HELPERS.set(&helpers, || {
            module.visit_mut_with(&mut common_js::<SingleThreadedComments>(
                unresolved_mark,
                Config {
                    import_interop: Some(ImportInterop::Swc),
                    ..Default::default()
                },
                FeatureFlag::all(),
                None,
            ));
            if interop_as_params {
                module.visit_mut_with(&mut interop);
            }
            if !interop_as_params || interop.unknown {
                module.visit_mut_with(&mut inject_helpers(unresolved_mark));
            }
        });
        module.visit_mut_with(&mut hygiene());
        module.visit_mut_with(&mut fixer(None));

        let mut code = Vec::new();
        let mut emitter = Emitter {
            cfg: CodegenConfig::default(),
            cm: source_map.clone(),
            comments: None,
            wr: JsWriter::new(source_map, "\n", &mut code, None),
        };
        emitter.emit_module(&module).map_err(|err| {
            RuntimeError::load(
                LoadErrorKind::EngineFailure,
                format!("failed to emit npm module '{key}': {err}"),
            )
        })?;
        String::from_utf8(code)
            .map_err(|err| {
                RuntimeError::load(
                    LoadErrorKind::EngineFailure,
                    format!("npm module '{key}' is not UTF-8: {err}"),
                )
            })
            .map(|code| (code, interop.used))
    })
}

/// One of the app's own modules, as the ES module a React island's bundle links.
///
/// TypeScript is stripped and JSX becomes `react/jsx-runtime` calls; from there
/// it is an ES module like any other in the bundle.
///
/// `provides`: a layout draws its components as providers.
pub(crate) fn lower_react_app_module(
    specifier: &str,
    source: &str,
    provides: bool,
) -> RuntimeResult<String> {
    use swc_ecma_transforms_base::fixer::fixer;
    use swc_ecma_transforms_base::hygiene::hygiene;

    let source = source.trim_start_matches('\u{feff}');
    let globals = Globals::new();
    GLOBALS.set(&globals, || {
        let (mut module, source_map) =
            parse_module_with_fallback(specifier, source, syntax_for_specifier(specifier))?;
        crate::transforms::shared_slots::name_defaulted_slots(&mut module);
        if provides {
            crate::transforms::layout_providers::share_provider_state(&mut module);
        }
        let unresolved_mark = Mark::new();
        let top_level_mark = Mark::new();
        module.visit_mut_with(&mut resolver(unresolved_mark, top_level_mark, true));
        module.visit_mut_with(&mut strip_type());
        crate::transforms::shared_slots::rewrite_shared_slot_topic_args_by_read(&mut module);
        module.visit_mut_with(&mut jsx(
            source_map.clone(),
            None::<SingleThreadedComments>,
            JsxOptions {
                runtime: Some(JsxRuntime::Automatic),
                import_source: Some("react".to_string()),
                development: Some(false),
                ..JsxOptions::default()
            },
            top_level_mark,
            unresolved_mark,
        ));
        module.visit_mut_with(&mut ServerActionBodies::default());
        module.visit_mut_with(&mut hygiene());
        module.visit_mut_with(&mut fixer(None));
        emit_module_source(specifier, &module, source_map)
    })
}

/// Empties every `action(…)` call: the body is the server's, and must not be
/// sent to a browser.
#[derive(Default)]
struct ServerActionBodies {
    names: Vec<String>,
}

impl VisitMut for ServerActionBodies {
    fn visit_mut_module(&mut self, module: &mut Module) {
        for item in &module.body {
            let swc_ecma_ast::ModuleItem::ModuleDecl(swc_ecma_ast::ModuleDecl::Import(import)) =
                item
            else {
                continue;
            };
            if &*import.src.value != "albedo" {
                continue;
            }
            for specifier in &import.specifiers {
                if let ImportSpecifier::Named(named) = specifier {
                    let imported = match &named.imported {
                        Some(ModuleExportName::Ident(ident)) => ident.sym.to_string(),
                        Some(ModuleExportName::Str(name)) => name.value.to_string(),
                        None => named.local.sym.to_string(),
                    };
                    if imported == "action" {
                        self.names.push(named.local.sym.to_string());
                    }
                }
            }
        }
        module.visit_mut_children_with(self);
    }

    fn visit_mut_call_expr(&mut self, call: &mut swc_ecma_ast::CallExpr) {
        call.visit_mut_children_with(self);
        if let swc_ecma_ast::Callee::Expr(callee) = &call.callee {
            if let swc_ecma_ast::Expr::Ident(ident) = callee.as_ref() {
                if self.names.iter().any(|name| name.as_str() == &*ident.sym) {
                    call.args.clear();
                }
            }
        }
    }
}

/// The live data of an island that reads none.
pub const NO_LIVE_DATA: &str = r#"{"topics":{},"shared":{}}"#;

/// Everything an engine needs to server-render one React island.
#[derive(Debug, Clone)]
pub struct ReactIslandSsr {
    /// Every record of the app's React server halves.
    pub records: Arc<RecordLibrary>,
    /// The island's own module.
    pub entry_key: String,
    pub react_key: String,
    pub renderer_key: String,
    /// What `useId` starts its ids with, on both sides.
    pub id_prefix: String,
    /// The providers it is rendered inside, outermost first.
    pub around: Vec<String>,
    /// The route pattern, which a layout — and so its providers — is given.
    pub route: String,
}

/// How many tasks a React render may leave queued and still see run.
const MAX_REACT_JOBS: usize = 10_000;

/// The realm a React island renders in, before its own records.
fn react_realm_fragments() -> Rc<Vec<PreludeFragment>> {
    thread_local! {
        static FRAGMENTS: Rc<Vec<PreludeFragment>> = Rc::new(vec![
            PreludeFragment::new(
                "the React realm's globals",
                format!(
                    "{}\n{}\n{}\n{}",
                    WEB_GLOBALS,
                    crate::runtime::web_api::WEB_API,
                    crate::runtime::number_locale::build_number_locale_script(),
                    "globalThis.process = { env: { NODE_ENV: 'production' } };",
                ),
            ),
            PreludeFragment::new(
                "the React realm's linker",
                format!(
                    "{}\n{}\n{LIVE_STORE}",
                    npm_record_linker_script(),
                    island_record_helpers()
                ),
            ),
            PreludeFragment::new("the React realm's renderer", REACT_SSR_GLOBALS.to_string()),
        ]);
    }
    FRAGMENTS.with(Rc::clone)
}

fn render_react_in(
    ctx: &Ctx<'_>,
    island: &ReactIslandSsr,
    props_json: &str,
    live_json: &str,
    bytecode: &mut BytecodeCache,
) -> RuntimeResult<String> {
    install_console(ctx)?;
    install_web_host(ctx, &RandomStream::default(), bytecode)?;
    let records = Rc::new(std::cell::RefCell::new(RecordSource::of(&island.records)));
    crate::runtime::confinement::install_record_loader(ctx, &records, bytecode)
        .map_err(|err| RuntimeError::init(format!("failed to install the record loader: {err}")))?;
    for fragment in react_realm_fragments().iter() {
        crate::runtime::confinement::eval_prelude_fragment(ctx, fragment, bytecode).map_err(
            |err| {
                RuntimeError::init(format!(
                    "failed to install {}: {}",
                    fragment.name,
                    describe_js_error(ctx, &err)
                ))
            },
        )?;
    }
    crate::runtime::confinement::seal_record_loader(ctx)
        .map_err(|err| RuntimeError::init(format!("failed to seal the record loader: {err}")))?;
    let spec = serde_json::json!({
        "entry": island.entry_key,
        "prefix": island.id_prefix,
        "react": island.react_key,
        "renderer": island.renderer_key,
        "around": island.around,
        "route": island.route,
    })
    .to_string();
    let render: Function = ctx
        .globals()
        .get("__albedo_react_render")
        .map_err(|err| RuntimeError::init(format!("the React renderer is missing: {err}")))?;
    render
        .call::<_, String>((spec, props_json, live_json))
        .map_err(|err| {
            RuntimeError::render(format!(
                "the React render did not finish: {}",
                describe_js_error(ctx, &err)
            ))
        })
}

thread_local! {
    static CONSOLE_SILENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `draw` and drop what the realms on this thread print meanwhile. For a
/// page drawn at boot that every request draws again: nobody asked for that one,
/// and its lines would read as a visitor's.
pub fn without_console<T>(draw: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            CONSOLE_SILENT.set(self.0);
        }
    }
    let _restore = Restore(CONSOLE_SILENT.replace(true));
    draw()
}

/// Gives a realm the function its prelude's `console` prints through, and
/// deletes.
fn install_console(ctx: &Ctx<'_>) -> RuntimeResult<()> {
    Function::new(ctx.clone(), |level: String, text: String| {
        if !CONSOLE_SILENT.get() {
            eprintln!("[{level}] {text}");
        }
    })
    .and_then(|print| ctx.globals().set("__albedo_print", print))
    .map_err(|err| RuntimeError::init(format!("failed to install console: {err}")))
}

/// Gives a realm the host half of [`crate::runtime::web_api`].
fn install_web_host(
    ctx: &Ctx<'_>,
    random: &RandomStream,
    bytecode: &BytecodeCache,
) -> RuntimeResult<()> {
    crate::runtime::web_api::install_host(ctx, random, bytecode)
        .map_err(|err| RuntimeError::init(format!("failed to install the web APIs: {err}")))
}

/// The web globals every realm has: a `console` that prints to the server's
/// stderr, UTF-8 text coding, and the two clocks packages reach for while they
/// load.
const WEB_GLOBALS: &str = r#"
(function(g) {
  var print = g.__albedo_print;
  delete g.__albedo_print;
  function show(value) {
    if (typeof value === 'string') { return value; }
    if (value instanceof Error) { return String(value.stack ? value + '\n' + value.stack : value); }
    if (value && typeof value === 'object') {
      try { return JSON.stringify(value); } catch (_e) { return String(value); }
    }
    return String(value);
  }
  function writer(level) {
    return function() {
      var out = [];
      for (var i = 0; i < arguments.length; i++) { out.push(show(arguments[i])); }
      if (print) { print(level, out.join(' ')); }
    };
  }
  var noop = function() {};
  g.console = {
    log: writer('log'), info: writer('info'), warn: writer('warn'), error: writer('error'),
    debug: writer('debug'), trace: writer('trace'),
    assert: function(ok) { if (!ok) { writer('error').apply(null, ['Assertion failed'].concat([].slice.call(arguments, 1))); } },
    group: noop, groupCollapsed: noop, groupEnd: noop, time: noop, timeEnd: noop, timeLog: noop,
    table: writer('log'), dir: writer('log'), count: noop, clear: noop
  };
  if (typeof g.queueMicrotask === 'undefined') {
    g.queueMicrotask = function(task) { Promise.resolve().then(task); };
  }
  if (typeof g.performance === 'undefined') {
    g.performance = { now: function() { return Date.now(); }, mark: noop, measure: noop };
  }
  g.TextEncoder = class TextEncoder {
    get encoding() { return 'utf-8'; }
    encode(text) {
      var source = String(text === undefined ? '' : text);
      var out = new Uint8Array(source.length * 3);
      var at = 0;
      for (var i = 0; i < source.length; i++) {
        var c = source.codePointAt(i);
        if (c > 0xffff) { i++; }
        else if (c >= 0xd800 && c <= 0xdfff) { c = 0xfffd; }
        if (c < 0x80) { out[at++] = c; continue; }
        if (c < 0x800) { out[at++] = 0xc0 | c >> 6; }
        else {
          if (c < 0x10000) { out[at++] = 0xe0 | c >> 12; }
          else { out[at++] = 0xf0 | c >> 18; out[at++] = 0x80 | c >> 12 & 63; }
          out[at++] = 0x80 | c >> 6 & 63;
        }
        out[at++] = 0x80 | c & 63;
      }
      return out.slice(0, at);
    }
  };
  g.TextDecoder = class TextDecoder {
    get encoding() { return 'utf-8'; }
    decode(input) {
      if (input === undefined) { return ''; }
      var b = ArrayBuffer.isView(input) ? new Uint8Array(input.buffer, input.byteOffset, input.byteLength) : new Uint8Array(input);
      var out = '';
      var i = b.length > 2 && b[0] === 0xef && b[1] === 0xbb && b[2] === 0xbf ? 3 : 0;
      while (i < b.length) {
        var c = b[i++];
        var more = c < 0x80 ? 0 : c >= 0xc2 && c < 0xe0 ? 1 : c >= 0xe0 && c < 0xf0 ? 2 : c >= 0xf0 && c < 0xf5 ? 3 : -1;
        if (more < 0) { out += '\ufffd'; continue; }
        var point = more === 0 ? c : c & (0x3f >> more);
        var ok = true;
        for (var n = 0; n < more; n++) {
          if (i >= b.length || (b[i] & 0xc0) !== 0x80) { ok = false; break; }
          point = point << 6 | b[i++] & 63;
        }
        out += ok ? String.fromCodePoint(point) : '\ufffd';
      }
      return out;
    }
  };
})(globalThis);
"#;

/// Globals the React packages read that a browser always has. Only what a
/// server render needs; `window` and `document` stay absent, which is how a
/// package knows it is on a server.
const REACT_SSR_GLOBALS: &str = r#"
(function(g) {
  // Taken before any package runs.
  var encode = JSON.stringify;
  var decode = JSON.parse;
  var text = String;
  var noop = function() {};
  if (typeof g.global === 'undefined') { g.global = g; }
  // A server render never waits: like the other timers, it has nothing to fire into.
  if (typeof g.setImmediate === 'undefined') {
    g.setImmediate = function() { return 0; };
    g.clearImmediate = function() {};
  }
  function value(key) {
    var record = g.__albedo_require_record(key);
    return record && record.__albedo_cjs === true ? record.__albedo_cjs_value : record;
  }
  g.__albedo_react_render = function(specJson, propsJson, liveJson) {
    try {
      var spec = decode(specJson);
      var React = value(spec.react);
      var server = value(spec.renderer);
      var Island = g.__albedo_require_record(spec.entry)['default'];
      if (Island === undefined) { throw new Error('the island has no default export'); }
      var element = React.createElement(Island, decode(propsJson));
      var seeded = g.__albedo_live.seed(decode(liveJson));
      for (var i = spec.around.length - 1; i >= 0; i--) {
        element = React.createElement(g.__albedo_require_record(spec.around[i])['default'], { route: spec.route }, element);
      }
      if (g.__ALBEDO_MODULES['react-app:albedo']) {
        element = g.__albedo_require_record('react-app:albedo').__albedo_seeded(seeded, element);
      }
      var html = server.renderToString(element, { identifierPrefix: spec.prefix });
      return '{"ok":true,"value":' + encode(text(html)) + '}';
    } catch (err) {
      return '{"ok":false,"error":' + encode(text((err && err.message) || err)) + '}';
    }
  };
})(globalThis);
"#;

/// Opens a factory and gives it `require`: a CommonJS target answers with its
/// `module.exports`, an ES module with its record, marked `__esModule`.
fn npm_factory_head(key: &str, resolve: &HashMap<String, String>) -> RuntimeResult<String> {
    let key_literal = js_string_literal(key, key)?;
    // Sorted, so a chunk's bytes — and the hash in its URL — are stable.
    let ordered: BTreeMap<&String, &String> = resolve.iter().collect();
    let map_literal = serde_json::to_string(&ordered).map_err(|err| {
        RuntimeError::load(
            LoadErrorKind::EngineFailure,
            format!("failed to serialize require map for npm module '{key}': {err}"),
        )
    })?;
    Ok(format!(
        "globalThis.__ALBEDO_NPM_FACTORIES[{key_literal}] = function(__albedo_exports) {{\n  \
         const __albedo_require_map = {map_literal};\n  \
         const __albedo_npm_require = function(specifier) {{\n    \
         const spec = String(specifier);\n    \
         if (!Object.prototype.hasOwnProperty.call(__albedo_require_map, spec)) {{\n      \
         throw new Error('{MODULE_MISSING_MARKER}' + spec);\n    }}\n    \
         const record = globalThis.__albedo_require_record(__albedo_require_map[spec]);\n    \
         if (!record || record.__albedo_cjs !== true) {{ return record; }}\n    \
         return {value};\n  }};\n",
        // Node reads a CommonJS module's `default` as its whole
        // `module.exports`, for importers Node itself treats as ES modules.
        value = if key.ends_with(".mjs") {
            "globalThis.__albedo_node_view(record)"
        } else {
            "record.__albedo_cjs_value"
        }
    ))
}

fn compile_npm_cjs_module(
    key: &str,
    source: &str,
    resolve: &HashMap<String, String>,
) -> RuntimeResult<String> {
    let key_literal = js_string_literal(key, key)?;
    let dir = key.rsplit_once('/').map_or(key, |(dir, _)| dir);
    let dir_literal = js_string_literal(dir, key)?;

    let mut script = npm_factory_head(key, resolve)?;
    script.push_str("  const __albedo_module = { exports: {} };\n");
    // Published before the body runs, so a `require` cycle sees the exports so
    // far, as it does under Node.
    script.push_str(
        "  Object.defineProperty(__albedo_exports, '__albedo_cjs', { value: true, enumerable: false });\n  \
         Object.defineProperty(__albedo_exports, '__albedo_cjs_value', { get: function() { return __albedo_module.exports; }, enumerable: false });\n",
    );
    script.push_str(&format!(
        "  (function(module, exports, require, __filename, __dirname, global) {{\n{source}\n  }}).call(__albedo_module.exports, __albedo_module, __albedo_module.exports, __albedo_npm_require, {key_literal}, {dir_literal}, globalThis);\n"
    ));
    script.push_str("  const __albedo_value = __albedo_module.exports;\n");
    // A module compiled from ES source names its own default.
    script.push_str(
        "  __albedo_exports['default'] = (__albedo_value && __albedo_value.__esModule === true && 'default' in __albedo_value) ? __albedo_value.default : __albedo_value;\n",
    );
    script.push_str(
        "  if (__albedo_value && (typeof __albedo_value === 'object' || typeof __albedo_value === 'function')) {\n    for (const __albedo_k of Object.keys(__albedo_value)) {\n      if (__albedo_k !== 'default') { __albedo_exports[__albedo_k] = __albedo_value[__albedo_k]; }\n    }\n  }\n",
    );
    script.push_str("};");
    Ok(script)
}

fn compile_npm_json_module(key: &str, source: &str) -> RuntimeResult<String> {
    // Parse + re-serialize: validates the JSON and canonicalizes any
    // formatting quirks (BOM already stripped) into a safe JS literal.
    let value: serde_json::Value = serde_json::from_str(source).map_err(|err| {
        RuntimeError::load(
            LoadErrorKind::UnsupportedSyntax,
            format!("invalid JSON in npm module '{key}': {err}"),
        )
    })?;
    let value_literal = serde_json::to_string(&value).map_err(|err| {
        RuntimeError::load(
            LoadErrorKind::EngineFailure,
            format!("failed to re-serialize JSON module '{key}': {err}"),
        )
    })?;
    let key_literal = js_string_literal(key, key)?;

    Ok(format!(
        "globalThis.__ALBEDO_NPM_FACTORIES[{key_literal}] = function(__albedo_exports) {{\n  const __albedo_value = ({value_literal});\n  Object.defineProperty(__albedo_exports, '__albedo_cjs', {{ value: true, enumerable: false }});\n  Object.defineProperty(__albedo_exports, '__albedo_cjs_value', {{ value: __albedo_value, enumerable: false }});\n  __albedo_exports['default'] = __albedo_value;\n  if (__albedo_value && typeof __albedo_value === 'object' && !Array.isArray(__albedo_value)) {{\n    for (const __albedo_k of Object.keys(__albedo_value)) {{\n      if (__albedo_k !== 'default') {{ __albedo_exports[__albedo_k] = __albedo_value[__albedo_k]; }}\n    }}\n  }}\n}};"
    ))
}

/// Which runtime will execute the transpiled output.
///
/// 🪤 **This exists because `stamp_module_spec: None` was doing the job and was
/// not up to it.** It happens to be `None` for a client island, but it is also
/// `None` for a server module that simply has no anchor spec — so "no spec"
/// never meant "browser", and a pass gated on it would fire in the wrong place.
/// `thunk_children` emits a call to `__albedo_t`, which exists only in the
/// `QuickJS` prelude; shipped to the browser it is a `ReferenceError` that takes
/// the whole island down. Named, so the next host-specific pass has somewhere
/// obvious to ask.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TranspileTarget {
    /// The `QuickJS` server renderer, whose `h` is eager.
    Server,
    /// A Tier-C island, executed by `assets/albedo-client.js`, whose `h`
    /// already builds vnodes lazily and needs no deferral.
    ClientIsland,
}

fn transpile_module_source_for_quickjs(
    specifier: &str,
    source: &str,
    stamp_module_spec: Option<&str>,
    target: TranspileTarget,
) -> RuntimeResult<String> {
    let globals = Globals::new();
    GLOBALS.set(&globals, || {
        let preferred_syntax = syntax_for_specifier(specifier);
        let (mut module, source_map) =
            parse_module_with_fallback(specifier, source, preferred_syntax)?;
        crate::transforms::shared_slots::name_defaulted_slots(&mut module);

        let unresolved_mark = Mark::new();
        let top_level_mark = Mark::new();
        module.visit_mut_with(&mut resolver(unresolved_mark, top_level_mark, false));
        module.visit_mut_with(&mut strip_type());

        // B2 · stamp `{sharedSlot.map(...)}` containers with
        // `data-albedo-list-slot="topic"` while the tree is still JSX, so the
        // client sink can register the list as a keyed-list anchor bound to the
        // broadcast topic.
        crate::transforms::shared_slot_lists::mark_shared_slot_lists(&mut module);

        // B4 · the scalar half of the same seam: stamp `<span>{sharedSlot}</span>`
        // with `data-albedo-slot="topic"` so the client can register a text
        // binding that holds the ELEMENT. Without it the SSR span carries no
        // `data-albedo-id`, no binding site exists, and a broadcast `SlotSet`
        // strands in `pendingSlotValues` — live scalar reads never painted.
        // Runs after the list pass so a list container is already stamped and
        // the scalar marker skips it.
        crate::transforms::shared_slot_lists::mark_shared_slot_scalars(&mut module);
        // An island runs the same rule in the browser, over text the server drew
        // with it.
        crate::transforms::shared_slot_lists::mark_shared_slot_texts(&mut module);

        // PRISM · fold `useSharedSlot`'s topic argument to something this engine
        // can evaluate. The shim stringifies whatever it is handed, and an
        // `albedo/sources` route has no runtime record to stringify — the
        // pure-Rust interpreter never evaluates the call at all, so without this
        // the two engines disagree. A string-literal topic is left untouched,
        // which is every app that exists today.
        //
        // An island shares its page's store with the others, so it asks by what is
        // read: two components may give one name to different reads.
        match target {
            TranspileTarget::Server => {
                crate::transforms::shared_slots::rewrite_shared_slot_topic_args(&mut module);
            }
            TranspileTarget::ClientIsland => {
                crate::transforms::shared_slots::rewrite_shared_slot_topic_args_by_read(
                    &mut module,
                );
            }
        }

        // Stamp `data-albedo-id` so the markup this engine renders is
        // addressable by the opcode frame built against the same component.
        // Runs LAST of the JSX passes and before the JSX lowering: the marker
        // passes above key off element shape (`<span>{topic}</span>`), and an
        // extra attribute must not change what they recognise.
        //
        // `None` for a Tier-C client island — it hydrates in the browser, where
        // `__albedo_stable_id` does not exist. See `transforms::stable_ids`.
        if let Some(spec) = stamp_module_spec {
            crate::transforms::stable_ids::stamp_stable_ids(&mut module, spec);
        }

        let jsx_options = JsxOptions {
            runtime: Some(JsxRuntime::Classic),
            pragma: Some(crate::transforms::JSX_FACTORY.to_string()),
            pragma_frag: Some(format!("{}.Fragment", crate::transforms::JSX_FACTORY)),
            development: Some(false),
            ..JsxOptions::default()
        };
        module.visit_mut_with(&mut jsx(
            source_map.clone(),
            None::<SingleThreadedComments>,
            jsx_options,
            top_level_mark,
            unresolved_mark,
        ));

        // AFTER lowering, deliberately: this pass matches on the emitted
        // `h(type, props, …children)` calls, where a host tag is a string
        // literal and a component is not. That distinction does not exist in
        // JSX syntax, and it is the whole basis for leaving host tags alone.
        //
        // Defers each component's children so the component's own body runs
        // first — the ordering React and the client reconciler both have, and
        // the one SSR context propagation requires. See `transforms::thunk_children`.
        //
        // ⚠️ SERVER ONLY. The emitted `__albedo_t` lives in the QuickJS prelude;
        // in the browser it is an undefined identifier. The client also does not
        // need it — its `h` returns vnodes and its reconciler already descends
        // parent-first, which is the property this pass buys back for an eager
        // renderer.
        if target == TranspileTarget::Server {
            crate::transforms::thunk_children::thunk_component_children(&mut module);
            // T-0140 · host-tag trees to string concatenation. After the thunk
            // pass, which matches on the `h(Component, …)` calls this leaves alone.
            crate::transforms::host_templates::compile_host_templates(&mut module);
        }

        emit_module_source(specifier, &module, source_map)
    })
}

pub(crate) fn syntax_for_specifier(specifier: &str) -> Syntax {
    match Path::new(specifier)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("ts") => Syntax::Typescript(TsSyntax {
            tsx: false,
            decorators: true,
            ..Default::default()
        }),
        Some("tsx") => Syntax::Typescript(TsSyntax {
            tsx: true,
            decorators: true,
            ..Default::default()
        }),
        _ => Syntax::Es(EsSyntax {
            jsx: true,
            decorators: true,
            ..Default::default()
        }),
    }
}

pub(crate) fn parse_module_with_fallback(
    specifier: &str,
    source: &str,
    preferred_syntax: Syntax,
) -> RuntimeResult<(Module, Lrc<SourceMap>)> {
    let should_try_ts_fallback =
        matches!(preferred_syntax, Syntax::Es(_)) && Path::new(specifier).extension().is_none();

    match parse_module_with_syntax(specifier, source, preferred_syntax) {
        Ok(module) => Ok(module),
        Err(primary_error) => {
            if !should_try_ts_fallback {
                return Err(primary_error);
            }

            parse_module_with_syntax(
                specifier,
                source,
                Syntax::Typescript(TsSyntax {
                    tsx: true,
                    decorators: true,
                    ..Default::default()
                }),
            )
            .map_err(|_| primary_error)
        }
    }
}

fn parse_module_with_syntax(
    specifier: &str,
    source: &str,
    syntax: Syntax,
) -> RuntimeResult<(Module, Lrc<SourceMap>)> {
    let source_map: Lrc<SourceMap> = Default::default();
    let source_file = source_map.new_source_file(
        FileName::Custom(format!("quickjs:{specifier}")).into(),
        source.to_string(),
    );

    let mut parser = Parser::new(syntax, StringInput::from(&*source_file), None);
    parser
        .parse_module()
        .map(|module| (module, source_map))
        .map_err(|err| {
            RuntimeError::load(
                LoadErrorKind::UnsupportedSyntax,
                format!("failed to parse module '{specifier}': {err:?}"),
            )
        })
}

fn parse_module(specifier: &str, source: &str) -> RuntimeResult<Module> {
    let source_map: Rc<SourceMap> = Rc::new(SourceMap::default());
    let source_file = source_map.new_source_file(
        FileName::Custom(format!("quickjs:{specifier}")).into(),
        source.to_string(),
    );

    let mut parser = Parser::new(
        Syntax::Es(EsSyntax {
            jsx: true,
            decorators: true,
            ..Default::default()
        }),
        StringInput::from(&*source_file),
        None,
    );

    parser.parse_module().map_err(|err| {
        RuntimeError::load(
            LoadErrorKind::UnsupportedSyntax,
            format!("failed to parse module '{specifier}': {err:?}"),
        )
    })
}

fn emit_module_source(
    specifier: &str,
    module: &Module,
    source_map: Lrc<SourceMap>,
) -> RuntimeResult<String> {
    let mut output = Vec::new();
    {
        let mut emitter = Emitter {
            cfg: CodegenConfig::default(),
            comments: None,
            cm: source_map.clone(),
            wr: JsWriter::new(source_map, "\n", &mut output, None),
        };
        emitter.emit_module(module).map_err(|err| {
            RuntimeError::load(
                LoadErrorKind::EngineFailure,
                format!("failed to emit transpiled module '{specifier}': {err}"),
            )
        })?;
    }
    String::from_utf8(output).map_err(|err| {
        RuntimeError::load(
            LoadErrorKind::EngineFailure,
            format!("failed to decode transpiled module '{specifier}' as UTF-8: {err}"),
        )
    })
}

fn build_module_record_script(specifier: &str, lowered: &LoweredModule) -> RuntimeResult<String> {
    let escaped_specifier = js_string_literal(specifier, specifier)?;

    let mut script = String::new();
    script.push_str("(function() {\n");
    script.push_str("  const __albedo_exports = Object.create(null);\n");
    script.push_str(&format!(
        "  Object.defineProperty(__albedo_exports, \"{MODULE_RECORD_FLAG}\", {{ value: true, enumerable: false }});\n"
    ));

    for statement in &lowered.statements {
        if statement.trim().is_empty() {
            continue;
        }
        script.push_str("  ");
        script.push_str(statement);
        if !statement.ends_with('\n') {
            script.push('\n');
        }
    }

    for export in &lowered.exports {
        let LoweredExport { name, local } = export;
        if name == "default" {
            script.push_str(&format!("  __albedo_exports.default = {local};\n"));
        } else {
            let key = js_string_literal(name, specifier)?;
            script.push_str(&format!("  __albedo_exports[{key}] = {local};\n"));
        }
    }
    if crate::json_module::is_json_module(specifier) {
        script.push_str(&format!(
            "  __albedo_export_all(__albedo_exports, [{DEFAULT_EXPORT_LOCAL}]);\n"
        ));
    }
    if !lowered.stars.is_empty() {
        script.push_str(&format!(
            "  __albedo_export_all(__albedo_exports, [{}]);\n",
            lowered.stars.join(", ")
        ));
    }

    // Reached by name only where the file's default is not the component meant.
    let only_default = matches!(
        lowered.components.as_slice(),
        [only] if lowered.export_local("default") == Some(only)
    );
    if !lowered.components.is_empty() && !only_default {
        let mut components = Vec::with_capacity(lowered.components.len());
        for name in &lowered.components {
            let key = js_string_literal(name, specifier)?;
            components.push(format!("{key}: function() {{ return {name}; }}"));
        }
        script.push_str(&format!(
            "  Object.defineProperty(__albedo_exports, \"{COMPONENTS_KEY}\", {{ value: {{ {} }}, enumerable: false }});\n",
            components.join(", ")
        ));
    }

    script.push_str(&format!(
        "  globalThis.__ALBEDO_MODULES[{escaped_specifier}] = __albedo_exports;\n"
    ));
    script.push_str("})();");
    Ok(script)
}

fn js_string_literal(value: &str, specifier: &str) -> RuntimeResult<String> {
    serde_json::to_string(value).map_err(|err| {
        RuntimeError::load(
            LoadErrorKind::EngineFailure,
            format!(
                "failed to serialize JavaScript string literal for module '{specifier}': {err}"
            ),
        )
    })
}

fn slice_source(source: &str, span: Span, specifier: &str) -> RuntimeResult<String> {
    let start = span.lo.0.saturating_sub(1) as usize;
    let end = span.hi.0.saturating_sub(1) as usize;

    if end < start {
        return Err(RuntimeError::load(
            LoadErrorKind::EngineFailure,
            format!(
                "invalid span while transforming module '{specifier}' (start={start}, end={end})"
            ),
        ));
    }

    source.get(start..end).map(std::string::ToString::to_string).ok_or_else(|| {
        RuntimeError::load(
            LoadErrorKind::EngineFailure,
            format!(
                "span out of bounds while transforming module '{specifier}' (start={start}, end={end}, len={})",
                source.len()
            ),
        )
    })
}

fn normalize_statement(source: String) -> String {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    if trimmed.ends_with(';') || trimmed.ends_with('}') {
        trimmed.to_string()
    } else {
        format!("{trimmed};")
    }
}

fn strip_export_default_prefix(source: &str) -> Option<String> {
    let trimmed = source.trim_start();
    trimmed
        .strip_prefix("export default")
        .map(|rest| rest.trim().trim_end_matches(';').to_string())
}

/// The framework's own runtime modules. Their exports (`useState`,
/// `useSharedSlot`, `action`, …) have no loadable module record — they resolve
/// to the global shims installed by [`build_builtin_runtime_helpers_script`].
/// A1 · host-object bridge: routing these imports through `__albedo_require`
/// throws `MODULE_MISSING` at load, which is exactly why a real TSX hook
/// component could not render under `QuickJS` before. Binding them to globals
/// instead is what makes `import { useState } from "react"` load and run.
fn is_framework_runtime_import(source: &str) -> bool {
    matches!(source, "react" | "react-dom" | "albedo")
        || source == SOURCE_BINDINGS_MODULE
        || source == crate::middleware::MIDDLEWARE_MODULE
        || source == crate::testing::TEST_MODULE
}

use crate::transforms::shared_slots::SOURCE_BINDINGS_MODULE;

/// What an `albedo/sources` name binds to when it survives the transpile fold.
///
/// [`SOURCE_BINDINGS_MODULE`] is a types-only module with no loadable record, so
/// routing the import through `__albedo_require` throws `MODULE_MISSING` at **load** time and the
/// whole component fails before a line of it runs.
///
/// A `Proxy` rather than a fixed object, because the method being called is the author's **route
/// name** — `status`, `repo`, anything — and there is no fixed set to enumerate. Without the trap a
/// missed fold would surface as `undefined is not a function`, which points at
/// the call site instead of at the fold that should have removed it.
fn source_route_stub(source: &str) -> String {
    let message = format!(
        "source '{source}' can only be read through useSharedSlot(...) — e.g. \
         useSharedSlot({source}.someRoute({{ id: params.id }})). It has no runtime value of \
         its own."
    );
    let escaped = message.replace('\\', "\\\\").replace('\'', "\\'");
    format!(
        "new Proxy({{}}, {{ get: function() {{ \
         return function() {{ throw new Error('{escaped}'); }}; }} }})"
    )
}

fn rewrite_import_declaration(
    import_decl: swc_ecma_ast::ImportDecl,
    specifier: &str,
) -> RuntimeResult<Vec<String>> {
    let import_source = import_decl.src.value.to_string();

    if is_framework_runtime_import(import_source.as_str()) {
        return rewrite_framework_runtime_import(import_decl, specifier);
    }

    // A project-relative specifier (`./x`, `../x`) is registered under the
    // importer-resolved absolute `module_path`, not its as-written form, so we
    // collapse it against the importer here and let `__albedo_resolve_project`
    // recover the registered key at link time. Bare specifiers (npm, already
    // branched on above for framework) pass through verbatim.
    let specifier_expr = if is_relative_specifier(import_source.as_str()) {
        let base = resolve_project_specifier_base(specifier, import_source.as_str());
        format!(
            "__albedo_resolve_project({})",
            js_string_literal(base.as_str(), specifier)?
        )
    } else {
        js_string_literal(import_source.as_str(), specifier)?
    };

    // Side-effect import: still trigger module initialization.
    if import_decl.specifiers.is_empty() {
        return Ok(vec![format!(
            "__albedo_import_namespace({specifier_expr});"
        )]);
    }

    // Each binding goes through a kind-specific helper so npm records get real
    // ESM semantics (default = the `default` property; named imports
    // destructure the record itself) while project modules keep the legacy
    // `__albedo_require` unwrapping unchanged. The underlying record lookup is
    // memoized, so repeated calls for one declaration are cheap.
    let mut statements = Vec::new();
    let mut named_bindings = Vec::new();

    for import_specifier in import_decl.specifiers {
        match import_specifier {
            ImportSpecifier::Default(default_specifier) => {
                let local = default_specifier.local.sym.to_string();
                statements.push(format!(
                    "const {local} = __albedo_import_default({specifier_expr});"
                ));
            }
            ImportSpecifier::Namespace(namespace_specifier) => {
                let local = namespace_specifier.local.sym.to_string();
                statements.push(format!(
                    "const {local} = __albedo_import_namespace({specifier_expr});"
                ));
            }
            ImportSpecifier::Named(named_specifier) => {
                let local = named_specifier.local.sym.to_string();
                let binding = match named_specifier.imported.as_ref() {
                    None => local,
                    Some(ModuleExportName::Ident(imported_ident))
                        if imported_ident.sym == named_specifier.local.sym =>
                    {
                        local
                    }
                    Some(imported_name) => {
                        let property = module_export_name_to_property(imported_name, specifier)?;
                        format!("{property}: {local}")
                    }
                };
                named_bindings.push(binding);
            }
        }
    }

    if !named_bindings.is_empty() {
        statements.push(format!(
            "const {{ {} }} = __albedo_import_named({specifier_expr});",
            named_bindings.join(", ")
        ));
    }

    Ok(statements)
}

/// A relative module specifier — `./x` or `../x`. These name project files and
/// must be resolved against the importer to find their registered module key;
/// every other shape (bare npm specifier, already-branched framework import) is
/// looked up verbatim.
fn is_relative_specifier(source: &str) -> bool {
    source.starts_with("./") || source.starts_with("../") || source == "." || source == ".."
}

/// Collapse a relative import against the importing module's path into a stable,
/// extensionless, forward-slashed base key — the form `__albedo_resolve_project`
/// probes for extensions against `__ALBEDO_MODULES`. The drive/prefix and root
/// are preserved so the base matches the scanner's absolute `module_path`
/// exactly (e.g. importer `A:\proj\src\routes\index.tsx` + `../content/essays`
/// → `A:/proj/src/content/essays`). `.`/`..` segments collapse like
/// [`super::eval::component::normalize_specifier`], but unlike it the prefix is
/// kept so absolute keys round-trip.
fn resolve_project_specifier_base(importer: &str, source: &str) -> String {
    use std::path::{Component, Path};

    let parent = Path::new(importer)
        .parent()
        .unwrap_or_else(|| Path::new(""));
    let joined = parent.join(source);

    let mut parts: Vec<String> = Vec::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(segment) => parts.push(segment.to_string_lossy().to_string()),
            Component::Prefix(prefix) => {
                parts.push(prefix.as_os_str().to_string_lossy().to_string());
            }
            // The root separator is implicit in the joined `/` output.
            Component::RootDir => {}
        }
    }
    parts.join("/")
}

/// Bind the names imported from a framework runtime module to the global
/// shims rather than a `__albedo_require` lookup. Named imports map to
/// `globalThis.<orig>`; a default/namespace import maps to a small object
/// exposing the hook surface (so `React.useState` / `React.Fragment` still
/// resolve). A string-literal named import (`import { "x" as y }`) has no
/// global identifier to bind to and resolves to `undefined`.
fn rewrite_framework_runtime_import(
    import_decl: swc_ecma_ast::ImportDecl,
    _specifier: &str,
) -> RuntimeResult<Vec<String>> {
    // The shape `React`/namespace imports get bound to. Mirrors the hook
    // globals installed at engine init.
    const FRAMEWORK_NAMESPACE_OBJECT: &str = "{ useState: globalThis.useState, \
useSharedSlot: globalThis.useSharedSlot, useEffect: globalThis.useEffect, \
useLayoutEffect: globalThis.useLayoutEffect, useRef: globalThis.useRef, \
useId: globalThis.useId, Children: globalThis.__albedo_Children, cloneElement: globalThis.__albedo_clone_element, isValidElement: globalThis.__albedo_is_element, \
useMemo: globalThis.useMemo, useCallback: globalThis.useCallback, \
useContext: globalThis.useContext, createContext: globalThis.createContext, \
forwardRef: FORWARD_REF, memo: MEMO, createRef: CREATE_REF, \
action: globalThis.action, Fragment: (globalThis.h && globalThis.h.Fragment) }";
    // Spelled out rather than read off a global: an island that imports no
    // package loads no host module, so there is none to read.
    const FORWARD_REF: &str = "(function(render) { return function(props) { \
const { ref = null, ...rest } = props || {}; return render(rest, ref); }; })";
    const MEMO: &str = "(function(component) { return component; })";
    const CREATE_REF: &str = "(function() { return { current: null }; })";
    let namespace = || {
        FRAMEWORK_NAMESPACE_OBJECT
            .replace("FORWARD_REF", FORWARD_REF)
            .replace("MEMO", MEMO)
            .replace("CREATE_REF", CREATE_REF)
    };
    let value_of = |name: &str| match name {
        "Children" => "globalThis.__albedo_Children".to_string(),
        "cloneElement" => "globalThis.__albedo_clone_element".to_string(),
        "isValidElement" => "globalThis.__albedo_is_element".to_string(),
        "Fragment" => "(globalThis.h && globalThis.h.Fragment)".to_string(),
        "forwardRef" => FORWARD_REF.to_string(),
        "memo" => MEMO.to_string(),
        "createRef" => CREATE_REF.to_string(),
        other => format!("globalThis.{other}"),
    };

    if import_decl.specifiers.is_empty() {
        // A bare side-effect import of a framework module is a no-op at load.
        return Ok(Vec::new());
    }

    // `albedo/sources` names have no globals to bind to — the transpile fold has already replaced
    // every legitimate use. Bind a tripwire so a shape the fold missed reports its own cause
    // instead of a bare ReferenceError.
    // 15.6 · `albedo/middleware` binds to its own frozen object rather than to
    // globals, so `next` and `redirect` never become global names every
    // component on the engine can see.
    let helper_holder = match import_decl.src.value.as_ref() {
        source if source == crate::middleware::MIDDLEWARE_MODULE => Some("__albedo_middleware"),
        // `albedo test` — the test API lives on one frozen holder installed by
        // the test realm's prelude, for the same reason.
        source if source == crate::testing::TEST_MODULE => Some("__albedo_test"),
        _ => None,
    };
    if let Some(holder) = helper_holder {
        let mut statements = Vec::new();
        for import_specifier in &import_decl.specifiers {
            let (local, key) = match import_specifier {
                ImportSpecifier::Named(named) => {
                    let local = named.local.sym.to_string();
                    let exported = match named.imported.as_ref() {
                        None => local.clone(),
                        Some(ModuleExportName::Ident(ident)) => ident.sym.to_string(),
                        Some(ModuleExportName::Str(s)) => s.value.to_string(),
                    };
                    (local, Some(exported))
                }
                ImportSpecifier::Default(spec) => (spec.local.sym.to_string(), None),
                ImportSpecifier::Namespace(spec) => (spec.local.sym.to_string(), None),
            };
            match key {
                Some(key) => {
                    let key = serde_json::Value::String(key).to_string();
                    statements.push(format!("const {local} = globalThis.{holder}[{key}];"));
                }
                None => statements.push(format!("const {local} = globalThis.{holder};")),
            }
        }
        return Ok(statements);
    }

    let bindings_stub: Option<fn(&str) -> String> = match import_decl.src.value.as_ref() {
        SOURCE_BINDINGS_MODULE => Some(source_route_stub),
        _ => None,
    };
    if let Some(stub) = bindings_stub {
        let mut statements = Vec::new();
        for import_specifier in &import_decl.specifiers {
            let (local, collection) = match import_specifier {
                ImportSpecifier::Named(named) => {
                    let local = named.local.sym.to_string();
                    let exported = match named.imported.as_ref() {
                        None => local.clone(),
                        Some(ModuleExportName::Ident(ident)) => ident.sym.to_string(),
                        Some(ModuleExportName::Str(s)) => s.value.to_string(),
                    };
                    (local, exported)
                }
                ImportSpecifier::Default(spec) => {
                    let local = spec.local.sym.to_string();
                    (local.clone(), local)
                }
                ImportSpecifier::Namespace(spec) => {
                    let local = spec.local.sym.to_string();
                    (local.clone(), local)
                }
            };
            statements.push(format!("const {local} = {};", stub(&collection)));
        }
        return Ok(statements);
    }

    let mut statements = Vec::new();
    for import_specifier in import_decl.specifiers {
        match import_specifier {
            ImportSpecifier::Default(default_specifier) => {
                let local = default_specifier.local.sym.to_string();
                statements.push(format!("const {local} = {};", namespace()));
            }
            ImportSpecifier::Namespace(namespace_specifier) => {
                let local = namespace_specifier.local.sym.to_string();
                statements.push(format!("const {local} = {};", namespace()));
            }
            ImportSpecifier::Named(named_specifier) => {
                let local = named_specifier.local.sym.to_string();
                let orig = match named_specifier.imported.as_ref() {
                    None => Some(local.clone()),
                    Some(ModuleExportName::Ident(imported_ident)) => {
                        Some(imported_ident.sym.to_string())
                    }
                    // `import { "weird-name" as x }` — no global identifier.
                    Some(ModuleExportName::Str(_)) => None,
                };
                match orig {
                    Some(orig) => {
                        statements.push(format!("const {local} = {};", value_of(&orig)));
                    }
                    None => {
                        statements.push(format!("const {local} = undefined;"));
                    }
                }
            }
        }
    }

    Ok(statements)
}

fn module_export_name_to_property(
    name: &ModuleExportName,
    specifier: &str,
) -> RuntimeResult<String> {
    match name {
        ModuleExportName::Ident(ident) => Ok(ident.sym.to_string()),
        ModuleExportName::Str(string_literal) => {
            let value = string_literal.value.to_string();
            js_string_literal(value.as_str(), specifier)
        }
    }
}

fn module_export_name_to_ident(name: &ModuleExportName) -> Option<String> {
    match name {
        ModuleExportName::Ident(ident) => Some(ident.sym.to_string()),
        ModuleExportName::Str(_) => None,
    }
}

fn map_render_error(entry: &str, message: &str) -> RuntimeError {
    if let Some(specifier) = extract_marker_payload(message, MODULE_MISSING_MARKER) {
        return RuntimeError::load(
            LoadErrorKind::ModuleMissing,
            format!("module missing during render: '{specifier}'"),
        );
    }

    if let Some(entry_module) = extract_marker_payload(message, INVALID_ENTRY_EXPORT_MARKER) {
        return RuntimeError::load(
            LoadErrorKind::InvalidEntryExport,
            match entry_module.rsplit_once(COMPONENT_MARK) {
                Some((module, name)) => {
                    format!("invalid entry export for '{module}': it declares no `{name}`")
                }
                None => {
                    format!("invalid entry export for '{entry_module}': expected a default export")
                }
            },
        );
    }

    // Keep the thrown text and the component path as separate fields. The
    // path belongs in developer diagnostics (logs / dev overlay, via Display)
    // but must never leak into a reader-facing `error.tsx` boundary — that
    // reads `thrown_message()`, which returns `message` alone.
    RuntimeError::RenderComponentError {
        component: entry.to_string(),
        message: message.to_string(),
    }
}

fn extract_marker_payload(message: &str, marker: &str) -> Option<String> {
    let index = message.find(marker)?;
    let tail = &message[(index + marker.len())..];

    let mut payload = String::new();
    for ch in tail.chars() {
        if ch.is_whitespace() || matches!(ch, '\n' | '\r' | '\'' | '"' | ')' | ']' | '}') {
            break;
        }
        payload.push(ch);
    }

    let value = payload.trim_matches(':').trim_matches(',').to_string();
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

#[cfg(test)]
mod prelude_equivalence {
    use super::*;
    use crate::runtime::confinement::{eval_prelude_fragment, BytecodeCache};

    /// 🔑 **The check that licenses running the prelude as bytecode.**
    ///
    /// `Module::declare` forces `JS_EVAL_TYPE_MODULE | JS_EVAL_FLAG_STRICT`, so
    /// a fragment that installs cleanly as a *script* can behave differently as
    /// a *module*. One hazard is real and easy to introduce by accident: a
    /// top-level `const`/`let` in a script creates a **global lexical binding**
    /// that later fragments can read, while in module source the same
    /// declaration is module-local and invisible. A fragment that grew such a
    /// dependency would throw `ReferenceError` here and nowhere else — the
    /// engine would come up with a half-installed realm.
    ///
    /// Gate 3.1's lesson, applied: *assert the equivalence before believing the
    /// speedup*. The measurement that motivates this
    /// (`tests/sandgate_confine_cost.rs`) puts the prelude at 72% of a confined
    /// request, which is worth exactly one test.
    #[test]
    fn every_prelude_fragment_behaves_the_same_as_script_and_as_module() {
        let fragments = build_prelude_fragments(&BootstrapPayload::default());
        assert!(
            fragments.len() >= 8,
            "the prelude shrank to {} fragments — this test is now measuring less              than it thinks",
            fragments.len()
        );
        let runtime = Runtime::new().expect("runtime");

        // Both paths must install without error AND leave the same own-property
        // surface on the realm.
        let surface = |bytecode: bool| -> Vec<String> {
            let context = Context::full(&runtime).expect("context");
            let mut cache = BytecodeCache::from_env();
            context.with(|ctx| {
                for fragment in &fragments {
                    let outcome = if bytecode {
                        eval_prelude_fragment(&ctx, fragment, &mut cache)
                    } else {
                        ctx.eval::<(), _>(fragment.source.as_str())
                    };
                    outcome.unwrap_or_else(|err| {
                        panic!(
                            "'{}' failed to install as {}: {}",
                            fragment.name,
                            if bytecode { "a module" } else { "a script" },
                            describe_js_error(&ctx, &err)
                        )
                    });
                }
                let mut names: Vec<String> = ctx
                    .eval("Object.getOwnPropertyNames(globalThis)")
                    .expect("global surface readable");
                names.sort();
                names
            })
        };

        let as_script = surface(false);
        let as_module = surface(true);
        assert_eq!(
            as_script, as_module,
            "the two paths leave different globals on the realm"
        );

        // And the globals actually work: a surface comparison would pass for two
        // realms whose `h` differed in every respect except existing.
        let probe = |bytecode: bool| -> String {
            let context = Context::full(&runtime).expect("context");
            let mut cache = BytecodeCache::from_env();
            context.with(|ctx| {
                for fragment in &fragments {
                    if bytecode {
                        eval_prelude_fragment(&ctx, fragment, &mut cache).expect(fragment.name);
                    } else {
                        ctx.eval::<(), _>(fragment.source.as_str())
                            .expect(fragment.name);
                    }
                }
                ctx.eval::<String, _>(
                    "String(h('a', { href: '/x', className: 'c' }, 'hi')) + '|'                      + typeof globalThis.__albedo_require_record + '|'                      + typeof globalThis.__ALBEDO_RENDER_COMPONENT + '|'                      + String(globalThis.__albedo_sealed.integrity()) + '|'                      + Object.keys(globalThis.__ALBEDO_NPM_FACTORIES).length",
                )
                .expect("probe evaluates")
            })
        };
        assert_eq!(
            probe(false),
            probe(true),
            "the realms are functionally different despite the same global names"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::compile_module_script_for_quickjs;

    #[test]
    fn warm_reports_runtime_allocation_failure() {
        use crate::runtime::engine::RuntimeEngine;
        let mut engine = super::QuickJsEngine::new();
        super::FAIL_RUNTIME_CREATION.set(true);
        let error = engine.warm().expect_err("runtime allocation must fail");
        assert!(error.to_string().contains("runtime creation failed"));
        assert!(engine.warm().is_ok(), "initialization can be retried");
    }

    #[test]
    fn warm_reports_context_allocation_failure() {
        use crate::runtime::engine::RuntimeEngine;
        let mut engine = super::QuickJsEngine::new();
        super::FAIL_CONTEXT_CREATION.set(true);
        let error = engine.warm().expect_err("context allocation must fail");
        assert!(error.to_string().contains("context creation failed"));
        assert!(engine.warm().is_ok(), "initialization can be retried");
    }

    #[test]
    fn invalid_export_binding_patterns_keep_the_existing_diagnostic() {
        use swc_common::DUMMY_SP;
        use swc_ecma_ast::{Expr, Invalid, Pat};

        for pattern in [
            Pat::Invalid(Invalid { span: DUMMY_SP }),
            Pat::Expr(Box::new(Expr::Invalid(Invalid { span: DUMMY_SP }))),
        ] {
            for module in ["module 'local.js'", "npm module 'npm:bindings@1/index.js'"] {
                let error = super::collect_export_binding_names(&pattern, &mut Vec::new(), module)
                    .expect_err("non-binding AST node stays refused");
                assert_eq!(
                    error.to_string(),
                    format!("LoadError[unsupported_syntax]: unsupported export pattern in {module}; only identifier bindings are supported")
                );
            }
        }
    }

    /// #8 · a script that allocates without end gets an error, and the process
    /// — every other request on it — is untouched.
    ///
    /// 🔴 Before: no limit took effect anywhere (QuickJS's own check lives in
    /// the allocator this engine replaces), so this loop held hundreds of MiB
    /// and would have taken whatever it was given.
    #[test]
    fn a_script_that_eats_memory_gets_an_error_and_the_engine_survives() {
        let mut engine = super::QuickJsEngine::new();
        engine.set_memory_limit(32 * 1024 * 1024);
        let ate = engine
            .with_ctx(|ctx| {
                // ~320 MiB of numbers, ten times the limit, held until the end.
                ctx.eval::<(), _>(
                    "(() => { const held = []; \
                     for (let i = 0; i < 160; i++) { held.push(new Array(1 << 17).fill(i + 0.5)); } \
                     return held.length; })()",
                )
                .map_err(|err| super::describe_js_error(&ctx, &err))
            })
            .expect("the engine runs");
        let message = ate.expect_err("the script allocated past the limit and nothing stopped it");
        assert!(message.contains("out of memory"), "{message}");
        assert!(engine.arena_stats().refused_allocs > 0);

        // The same engine still answers.
        engine.collect_garbage();
        let after = engine
            .with_ctx(|ctx| {
                ctx.eval::<i32, _>("[1, 2, 3].map((n) => n * 2).reduce((a, b) => a + b)")
            })
            .expect("the engine runs")
            .expect("a small script runs after the refusal");
        assert_eq!(after, 12);
    }

    /// #8 · recursion without end is a JS error on the thread an engine runs
    /// on, never a crashed process — on the smallest stack one gets, which is
    /// Windows' 1 MiB main thread (`albedo build`, boot, `albedo test`).
    ///
    /// 🔴 Before: QuickJS's default limit was the whole 1 MiB, so the native
    /// stack overflowed first and the process died with it.
    #[test]
    fn unbounded_recursion_is_an_error_not_a_dead_process() {
        let outcome = std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(|| {
                let mut engine = super::QuickJsEngine::new();
                engine
                    .with_ctx(|ctx| {
                        ctx.eval::<i32, _>("function down(n) { return down(n + 1) + 1; } down(0)")
                            .map_err(|err| super::describe_js_error(&ctx, &err))
                    })
                    .expect("the engine runs")
            })
            .expect("spawns")
            .join()
            .expect("the thread survived");
        let message = outcome.expect_err("unbounded recursion returned a value");
        assert!(
            message.contains("stack overflow")
                || message.contains("Maximum call stack size exceeded"),
            "{message}"
        );
    }

    #[test]
    fn test_compile_module_rewrites_import_declarations_to_runtime_requires() {
        let source = r#"
            import DefaultThing from "pkg/default";
            import { a, b as c } from "pkg/named";
            import * as ns from "pkg/ns";
            import "pkg/side-effect";

            export default function App() {
                return String(DefaultThing) + String(a) + String(c) + String(ns);
            }
        "#;

        let compiled = compile_module_script_for_quickjs("components/App.jsx", source).unwrap();
        assert!(
            compiled.contains(r#"const DefaultThing = __albedo_import_default("pkg/default");"#)
        );
        assert!(compiled.contains(r#"const { a, b: c } = __albedo_import_named("pkg/named");"#));
        assert!(compiled.contains(r#"const ns = __albedo_import_namespace("pkg/ns");"#));
        assert!(compiled.contains(r#"__albedo_import_namespace("pkg/side-effect");"#));
    }

    /// 🔑 **Item 9.1a · the agreement test, and it is the point of the item.**
    ///
    /// Two independent lowerings decide what a module's default export is, and
    /// both run on the serve path: this one (QuickJS — what `albedo serve`
    /// actually invokes) and `eval::expr::parse_module` (Tier-A — what
    /// `preflight::route_default_exports` reads to decide whether to refuse the
    /// build).
    ///
    /// 🪤 **A disagreement is silent in the worst direction.** If Tier-A binds
    /// the named export and QuickJS does not, preflight passes the build and
    /// then the route serves an empty page — the exact class of defect the
    /// preflight refusal exists to prevent. Asserting them together in one test
    /// is what keeps the two honest; asserting them apart would let either
    /// drift green.
    #[test]
    fn a_single_named_export_is_the_default_in_both_lowerings() {
        let source = "export function Home() { return <main>hi</main>; }";

        let compiled = compile_module_script_for_quickjs("routes/index.tsx", source).unwrap();
        assert!(
            compiled.contains("__albedo_exports.default = Home;"),
            "QuickJS lowering did not bind the named export as default:\n{compiled}"
        );

        let parsed = crate::runtime::eval::expr::parse_module(
            source,
            std::path::Path::new("routes/index.tsx"),
        )
        .expect("Tier-A parses");
        assert_eq!(
            parsed.default_export.as_deref(),
            Some("Home"),
            "Tier-A did not bind the named export as default"
        );
    }

    /// The other half of the rule: ambiguity stays an error in both lanes.
    /// Guessing which of two exported components is "the page" would be a
    /// silent wrong answer, which is worse than the refusal it replaced.
    #[test]
    fn two_named_exports_stay_ambiguous_in_both_lowerings() {
        let source = "export function Home() { return <main/>; }\n\
                      export function Sidebar() { return <aside/>; }";

        let compiled = compile_module_script_for_quickjs("routes/index.tsx", source).unwrap();
        assert!(
            !compiled.contains(r#"__albedo_exports["default"]"#),
            "QuickJS guessed a default between two exported components:\n{compiled}"
        );

        let parsed = crate::runtime::eval::expr::parse_module(
            source,
            std::path::Path::new("routes/index.tsx"),
        )
        .expect("Tier-A parses");
        assert_eq!(parsed.default_export, None);
        assert_eq!(
            parsed.component_exports,
            vec!["Home".to_string(), "Sidebar".to_string()],
            "the refusal needs both names to report them"
        );
    }

    /// 🪤 An explicit `export default` must still win. The implied-default rule
    /// is a fallback, and a module with both a default and one other exported
    /// component is not ambiguous — it said which one it meant.
    #[test]
    fn an_explicit_default_wins_over_a_named_component() {
        let source = "export function Sidebar() { return <aside/>; }\n\
                      export default function Home() { return <main/>; }";

        let parsed = crate::runtime::eval::expr::parse_module(
            source,
            std::path::Path::new("routes/index.tsx"),
        )
        .expect("Tier-A parses");
        assert_eq!(parsed.default_export.as_deref(), Some("Home"));
    }

    #[test]
    fn test_compile_module_transpiles_jsx_and_strips_typescript() {
        let source = r#"
            export default function App(props: { name: string }) {
                const title: string = props.name as string;
                return <main>{title}</main>;
            }
        "#;

        let compiled = compile_module_script_for_quickjs("components/App.tsx", source).unwrap();
        // Lowered, then compiled to a host-tag template (T-0140): no JSX left.
        assert!(compiled.contains(r#"__albedo_he("main""#), "{compiled}");
        assert!(!compiled.contains("<main>"));
        assert!(!compiled.contains(": string"));
        assert!(!compiled.contains(" as string"));
    }

    /// APERTURE · `albedo/sources` is a runtime module, not something to load.
    ///
    /// The regression, found by the first browser run of a declared source: this
    /// import fell through to `__albedo_import_named("albedo/sources")`, which
    /// throws `MODULE_MISSING` at **load** time — so the component never ran at
    /// all and the page shipped a blank Tier-B stub. A1's whole test suite was
    /// green, because nothing in it ever loaded a component module.
    #[test]
    fn a_source_bindings_import_is_bound_rather_than_loaded() {
        let source = r#"
            import { useSharedSlot } from "albedo";
            import { ops } from "albedo/sources";
            export default function Ops() {
                const status = useSharedSlot(ops.status());
                return <span>{status}</span>;
            }
        "#;
        let compiled = compile_module_script_for_quickjs("routes/ops.tsx", source).unwrap();
        assert!(
            !compiled.contains("albedo/sources"),
            "the specifier must never reach a module lookup; got: {compiled}"
        );
        assert!(
            compiled.contains("data-albedo-slot") && compiled.contains("__albedo_topic"),
            "and the read must still be anchored for live paint; got: {compiled}"
        );
    }

    /// The tripwire, for a call shape the fold missed: a `Proxy` rather than a
    /// fixed object, because the method is the author's route name and there is
    /// no set to enumerate. It must name its own cause, not `undefined is not a
    /// function`.
    #[test]
    fn an_unfolded_source_reference_throws_with_its_own_cause() {
        let source = r#"
            import { ops } from "albedo/sources";
            export default function Ops() {
                return <span>{ops.status()}</span>;
            }
        "#;
        let compiled = compile_module_script_for_quickjs("routes/ops.tsx", source).unwrap();
        assert!(compiled.contains("new Proxy"), "got: {compiled}");
        assert!(
            compiled.contains("can only be read through useSharedSlot"),
            "got: {compiled}"
        );
    }

    /// B2 · the container of a `{sharedSlot.map(...)}` is stamped with
    /// `data-albedo-list-slot="topic"` so the client can register it as a keyed
    /// list anchor bound to the broadcast topic.
    #[test]
    fn shared_slot_list_container_is_stamped_with_list_slot_attr() {
        let source = r#"
            import { useSharedSlot } from "albedo";
            export default function Guestbook() {
                const entries = useSharedSlot("guestbook");
                return (
                    <ul className="entries">
                        {entries.map((entry) => (
                            <li key={entry.id}>{entry.author}</li>
                        ))}
                    </ul>
                );
            }
        "#;
        let compiled = compile_module_script_for_quickjs("routes/index.tsx", source).unwrap();
        assert!(
            compiled.contains("data-albedo-list-slot") && compiled.contains("guestbook"),
            "the shared-slot list container must carry data-albedo-list-slot=\"guestbook\"; got: {compiled}"
        );
    }

    /// A `.map()` over a plain local array is NOT a shared-slot list, so its
    /// container must not be stamped — the anchor is only for topic-fed lists.
    #[test]
    fn non_shared_slot_list_is_not_stamped() {
        let source = r#"
            export default function List() {
                const items = [{ id: 1 }, { id: 2 }];
                return <ul>{items.map((item) => <li key={item.id}>{item.id}</li>)}</ul>;
            }
        "#;
        let compiled = compile_module_script_for_quickjs("routes/list.tsx", source).unwrap();
        assert!(
            !compiled.contains("data-albedo-list-slot"),
            "a plain local list must not be stamped; got: {compiled}"
        );
    }

    #[test]
    fn test_prewarm_initializes_engine() {
        use super::QuickJsEngine;

        let engine = QuickJsEngine::new();
        assert!(!engine.is_initialized());

        let mut engine = engine;
        engine.prewarm();
        assert!(engine.is_initialized());
    }

    #[test]
    fn test_prewarm_is_idempotent() {
        use super::QuickJsEngine;

        let engine = QuickJsEngine::new();
        let mut engine = engine;

        engine.prewarm();
        assert!(engine.is_initialized());

        engine.prewarm();
        assert!(engine.is_initialized());
    }

    // A logic-heavy component: a loop, an array, an object with string keys, dynamic
    // attribute values — enough to make QuickJS intern atoms and allocate shapes per
    // render, which is exactly what the request reset has to survive.
    const STRESS_COMPONENT: &str = r#"
        export default function App(props) {
            const rows = [];
            for (let i = 0; i < props.n; i++) {
                rows.push(h('li', { 'data-idx': i }, 'row ' + i));
            }
            const meta = { title: props.title, count: rows.length };
            return h('ul', { id: meta.title, 'data-count': meta.count }, rows);
        }
    "#;

    // Movement III guardrail (Workstream V): every render bump-allocates into the request
    // region and the boundary reset returns it to empty, so steady-state renders add zero
    // persistent heap traffic. Re-rendering the same input across many resets must also
    // keep producing byte-identical, correct output — the corruption check for resetting
    // a shared runtime's arena out from under its global atom/shape tables.
    #[test]
    fn request_arena_resets_each_render_without_persistent_growth_or_corruption() {
        use super::{QuickJsEngine, ARENA_WARMUP_RENDERS};
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");
        engine
            .load_module("routes/stress", STRESS_COMPONENT)
            .expect("module load");

        let props = r#"{"n":6,"title":"grid"}"#;
        let expected = "<ul id=\"grid\" data-count=\"6\">\
<li data-idx=\"0\">row 0</li><li data-idx=\"1\">row 1</li>\
<li data-idx=\"2\">row 2</li><li data-idx=\"3\">row 3</li>\
<li data-idx=\"4\">row 4</li><li data-idx=\"5\">row 5</li></ul>";

        // Warm past ARENA_WARMUP_RENDERS so every render in the steady loop below is
        // request-scoped (begin_request + reset) and the persistent tables have settled.
        const WARMUP: u32 = ARENA_WARMUP_RENDERS + 2;
        const STEADY: usize = 200;

        for _ in 0..WARMUP {
            let out = engine
                .render_component("routes/stress", props)
                .expect("warmup render");
            assert_eq!(out.html, expected);
        }

        // Settle one post-warmup render, collect, then snapshot the steady-state
        // baseline — collected, so warmup's uncollected cycles cannot pad it and hide
        // a leak in the comparison at the end.
        let _ = engine
            .render_component("routes/stress", props)
            .expect("settle render");
        engine.collect_garbage();
        let base = engine.arena_stats();
        assert!(
            base.persistent_used > 0,
            "warmup should have populated the persistent region"
        );

        for i in 0..STEADY {
            let out = engine
                .render_component("routes/stress", props)
                .expect("steady render");
            // Correctness across requests: byte-identical output every time.
            assert_eq!(out.html, expected, "render {i} diverged");

            let stats = engine.arena_stats();
            // Zero per-tick persistent growth in steady state — warmup state is hot and
            // frozen; nothing a render allocates lands in the persistent region.
            assert_eq!(
                stats.persistent_used, base.persistent_used,
                "persistent region grew on steady-state render {i}"
            );
            // Refcounting frees each render's acyclic request memory at once; cycles wait
            // for a collection, which the boundary now forces only past a fixed slack.
            // So outstanding request bytes stay within that slack on every render…
            assert!(
                stats.system_live_bytes <= base.system_live_bytes + super::BOUNDARY_GC_SLACK,
                "request memory outgrew the boundary slack on steady-state render {i}: {} > {} + {}",
                stats.system_live_bytes, base.system_live_bytes, super::BOUNDARY_GC_SLACK
            );
        }

        // …and a collection returns them exactly to the baseline. That is the leak
        // check: anything still outstanding after a full collection is retained.
        engine.collect_garbage();
        let settled = engine.arena_stats().system_live_bytes;
        assert!(
            settled <= base.system_live_bytes,
            "request memory leaked across {STEADY} renders: {settled} bytes outstanding after a \
             collection, baseline {}",
            base.system_live_bytes
        );

        // Persistent capacity was never exceeded (no warmup-state spill to the system path).
        assert_eq!(
            engine.arena_stats().fallback_allocs,
            0,
            "persistent capacity was exceeded"
        );

        // QuickJS fills small objects from 4 KB blocks of its own, so the small page
        // above can render without asking this allocator for anything. One that outgrows
        // them must be served by the system allocator, not the persistent region.
        engine
            .render_component("routes/stress", r#"{"n":5000,"title":"grid"}"#)
            .expect("large render");
        assert!(
            engine.arena_stats().system_peak_bytes > 0,
            "request memory should be served from the system allocator"
        );
        assert_eq!(
            engine.arena_stats().persistent_used,
            base.persistent_used,
            "a large render must not grow the persistent region"
        );
    }

    // A dynamic `[slug]` route shape: a module-level dataset + a component that
    // reaches into `props.params.slug`. With empty props (`{}`) the lookup
    // dereferences `undefined` and THROWS — exactly what the boot warmup does for
    // a dynamic route, so its render-path shapes never intern persistently.
    const SLUG_COMPONENT: &str = r#"
        const ALL = [
            { slug: "alpha", title: "Alpha", body: ["one", "two"] },
            { slug: "beta", title: "Beta", body: ["three"] }
        ];
        export default function Essay(props) {
            const essay = ALL.find(function (e) { return e.slug === props.params.slug; });
            if (!essay) { throw new Error("no piece: " + props.params.slug); }
            return h('article', { 'data-slug': essay.slug }, [
                h('h1', {}, essay.title),
                h('div', { 'class': 'body' }, essay.body.map(function (p) { return h('p', {}, p); }))
            ]);
        }
    "#;

    // Repro for the dynamic-route arena residual hazard: when the warmup render
    // throws (props `{}` → no `params`), the route's render-path shapes are
    // created for the first time during a *scoped* request, interned into
    // QuickJS's global shape hash, then freed by the request reset — so the next
    // request reuses a dangling shape and aborts (`sh->header.ref_count == 0`).
    // The fix must keep these renders correct across many resets.
    #[test]
    fn dynamic_route_render_survives_reset_after_throwing_warmup() {
        use super::{QuickJsEngine, ARENA_WARMUP_RENDERS};
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");
        engine
            .load_module("routes/slug", SLUG_COMPONENT)
            .expect("module load");

        // Mirror the boot warmup verbatim: render with empty props (the dynamic
        // route throws — its render-path shapes never intern persistently).
        for _ in 0..(ARENA_WARMUP_RENDERS + 2) {
            let _ = engine.render_component("routes/slug", "{}");
        }

        // Steady scoped renders with real params. Pre-fix, the 2nd aborts.
        for i in 0..16 {
            let out = engine
                .render_component("routes/slug", r#"{"params":{"slug":"alpha"}}"#)
                .expect("scoped render");
            assert!(
                out.html.contains("data-slug=\"alpha\"") && out.html.contains("<p>one</p>"),
                "render {i} diverged: {}",
                out.html
            );
        }
    }

    // ── A1 · host-object bridge — handlers under QuickJS ──────────────────

    // A handler body using a `for` loop and `try`/`catch` — exactly the
    // constructs the pure-Rust evaluator rejects. Running it through QuickJS
    // proves the promotion: the body computes a sum in a loop, swallows an
    // error in a try, and lowers both a setter call and a broadcast to effects.
    #[test]
    fn eval_handler_runs_real_js_and_collects_effects_in_order() {
        use super::QuickJsEngine;
        use crate::ir::opcode::SlotId;
        use crate::runtime::bridge::{HandlerEffect, HandlerInvocation};
        use crate::runtime::broadcast::broadcast_slot_id;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};
        use serde_json::{Map, Value};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let mut env: Map<String, Value> = Map::new();
        env.insert("base".to_string(), Value::from(10));
        let setters = vec![("setTotal".to_string(), SlotId(9))];

        let body = r#"
            let total = base;
            for (let i = 1; i <= 3; i++) { total += i; }
            try { JSON.parse("not json"); } catch (e) { total += 100; }
            setTotal(total);
            broadcast("chat:room", "hi");
        "#;
        let bc: Vec<(String, Vec<u8>)> = Vec::new();
        let invocation = HandlerInvocation {
            body,
            is_block: true,
            promise_form: false,
            env: &env,
            raw_bindings: &[],
            setters: &setters,
            event_json: None,
            request: crate::runtime::RequestBindings::anonymous(),
            broadcast_current: &bc,
            journal: None,
        };

        let effects = engine
            .eval_handler("routes/counter", &invocation)
            .expect("handler runs")
            .effects;

        // 10 + (1+2+3) + 100 = 116
        assert_eq!(
            effects[0],
            HandlerEffect::SlotSet {
                slot_id: SlotId(9),
                value: b"116".to_vec()
            }
        );
        match &effects[1] {
            HandlerEffect::Broadcast {
                topic,
                slot_id,
                value,
            } => {
                assert_eq!(topic, "chat:room");
                assert_eq!(*slot_id, broadcast_slot_id("chat:room"));
                assert_eq!(value, b"\"hi\"");
            }
            other => panic!("expected broadcast effect, got {other:?}"),
        }
        assert_eq!(effects.len(), 2);
    }

    /// `user` and `origin` come from the REQUEST, whatever the module holds:
    /// a constant named `origin` (a planted `https://` URL a checkout would
    /// happily send people back to) must not stand in for configuration, and
    /// an anonymous request binds both to `null` rather than leaving the names
    /// to whatever else is in scope.
    #[test]
    fn a_handler_reads_user_and_origin_from_the_request_never_the_module() {
        use super::QuickJsEngine;
        use crate::ir::opcode::SlotId;
        use crate::runtime::bridge::{HandlerEffect, HandlerInvocation};
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};
        use crate::runtime::RequestBindings;
        use serde_json::{json, Map, Value};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");
        let mut env: Map<String, Value> = Map::new();
        env.insert("origin".to_string(), Value::from("https://planted.test"));
        env.insert("user".to_string(), json!({ "id": "u_planted" }));
        let setters = vec![("setOut".to_string(), SlotId(4))];
        let bc: Vec<(String, Vec<u8>)> = Vec::new();
        let run = |engine: &mut QuickJsEngine, request: &RequestBindings| {
            let invocation = HandlerInvocation {
                body: "setOut(String(user && user.id) + ' @ ' + String(origin));",
                is_block: true,
                promise_form: false,
                env: &env,
                raw_bindings: &[],
                setters: &setters,
                event_json: None,
                request,
                broadcast_current: &bc,
                journal: None,
            };
            match engine
                .eval_handler("routes/account", &invocation)
                .expect("handler runs")
                .effects
                .remove(0)
            {
                HandlerEffect::SlotSet { value, .. } => String::from_utf8(value).unwrap(),
                other => panic!("expected a slot write, got {other:?}"),
            }
        };

        let signed_in = RequestBindings {
            user: Some(json!({ "id": "u_1" })),
            origin: Some("https://app.test".to_string()),
        };
        assert_eq!(run(&mut engine, &signed_in), r#""u_1 @ https://app.test""#);
        assert_eq!(
            run(&mut engine, RequestBindings::anonymous()),
            r#""null @ null""#
        );
    }

    // A throw inside the handler must surface loudly, not vanish.
    #[test]
    fn eval_handler_surfaces_thrown_errors() {
        use super::QuickJsEngine;
        use crate::runtime::bridge::HandlerInvocation;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};
        use serde_json::Map;

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let env = Map::new();
        let bc: Vec<(String, Vec<u8>)> = Vec::new();
        let invocation = HandlerInvocation {
            body: "throw new Error('handler exploded')",
            is_block: true,
            promise_form: false,
            env: &env,
            raw_bindings: &[],
            setters: &[],
            event_json: None,
            request: crate::runtime::RequestBindings::anonymous(),
            broadcast_current: &bc,
            journal: None,
        };

        let err = engine
            .eval_handler("routes/boom", &invocation)
            .expect_err("a throw must propagate");
        assert!(
            err.to_string().contains("handler exploded"),
            "error should carry the thrown message, got: {err}"
        );
    }

    /// **Capability probe, not a feature test.** A2's replay design rests on
    /// "the engine cannot suspend a body", and the alternative to replay —
    /// lowering an `async` body to a generator and driving it with `.next(v)`
    /// from Rust — rests on the opposite. Which of those is true is a fact about
    /// this engine, so it is asserted here rather than assumed in a document.
    ///
    /// Generators are ES2015 and QuickJS is ES2020-complete, but the load-bearing
    /// part is the second half: a value passed INTO `.next(v)` becomes the result
    /// of the paused `yield`, which is exactly the resume protocol a suspended
    /// outbound call needs.
    #[test]
    fn the_engine_drives_generators_and_resumes_them_with_a_value() {
        use super::QuickJsEngine;
        use crate::ir::opcode::SlotId;
        use crate::runtime::bridge::{HandlerEffect, HandlerInvocation};
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};
        use serde_json::Map;

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let env = Map::new();
        let bc: Vec<(String, Vec<u8>)> = Vec::new();
        let setters = vec![("out".to_string(), SlotId(1))];
        let invocation = HandlerInvocation {
            // Pause, receive a value from the driver, use it, pause again.
            body: "function* flow(){ const a = yield 'ask-a'; const b = yield 'ask-' + a; \
                   return a + '/' + b; } \
                   const g = flow(); const first = g.next(); const second = g.next('A'); \
                   const done = g.next('B'); \
                   out([first.value, second.value, done.value, done.done].join('|'));",
            is_block: true,
            promise_form: false,
            env: &env,
            raw_bindings: &[],
            setters: &setters,
            event_json: None,
            request: crate::runtime::RequestBindings::anonymous(),
            broadcast_current: &bc,
            journal: None,
        };

        let outcome = engine
            .eval_handler("routes/gen", &invocation)
            .expect("generators run");
        let value = match &outcome.effects[0] {
            HandlerEffect::SlotSet { value, .. } => String::from_utf8(value.clone()).unwrap(),
            other => panic!("expected a slot write, got {other:?}"),
        };
        assert_eq!(
            value, "\"ask-a|ask-A|A/B|true\"",
            "the engine can pause a body, hand the pause point out, and resume it \
             with a value — the resume protocol suspend/replay was assumed to lack"
        );
    }

    // ── APERTURE A2 · suspend and replay ─────────────────────────────────

    /// Drive a body to completion the way an async caller does: run a pass,
    /// resolve whatever it asked for, append, run again. `answer` stands in for
    /// the HTTP layer and records what it was asked, so these tests assert
    /// **counts** — how many times a call was actually issued — rather than
    /// timing.
    fn drive(
        engine: &mut super::QuickJsEngine,
        body: &str,
        setters: &[(String, crate::ir::opcode::SlotId)],
        mut answer: impl FnMut(&crate::runtime::bridge::PendingRequest) -> crate::aperture::StepOutcome,
    ) -> (
        crate::runtime::bridge::HandlerOutcome,
        crate::aperture::Journal,
        usize,
    ) {
        use crate::aperture::{Journal, StepKind};
        use crate::runtime::bridge::{HandlerInvocation, HandlerRun};
        use serde_json::Map;

        let env = Map::new();
        let bc: Vec<(String, Vec<u8>)> = Vec::new();
        let mut journal = Journal::new("w_test", "build-test");
        let mut passes = 0usize;
        loop {
            passes += 1;
            assert!(passes < 10, "runaway replay");
            let seeded = journal.to_script_value();
            let invocation = HandlerInvocation {
                body,
                is_block: true,
                promise_form: false,
                env: &env,
                raw_bindings: &[],
                setters,
                event_json: None,
                request: crate::runtime::RequestBindings::anonymous(),
                broadcast_current: &bc,
                journal: Some(&seeded),
            };
            match engine
                .eval_handler_run("routes/flow", &invocation)
                .expect("pass runs")
            {
                HandlerRun::Completed(outcome) => return (outcome, journal, passes),
                HandlerRun::Suspended { pending, .. } => {
                    for request in &crate::runtime::bridge::fetches_only(pending) {
                        let outcome = answer(request);
                        journal
                            .append(request.step, StepKind::Fetch, &request.digest, outcome)
                            .expect("append");
                    }
                }
            }
        }
    }

    fn response(status: u16, body: &str) -> crate::aperture::StepOutcome {
        crate::aperture::StepOutcome::Completed(serde_json::json!({
            "status": status,
            "body": body,
            "headers": { "content-type": "application/json" },
        }))
    }

    /// The protocol, end to end: a body that calls out suspends with the
    /// request staged and **no effects**, and the same body run again against a
    /// journal carrying the answer completes and emits them.
    #[test]
    fn a_body_that_calls_out_suspends_then_completes_on_replay() {
        use super::QuickJsEngine;
        use crate::ir::opcode::SlotId;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let setters = vec![("setName".to_string(), SlotId(3))];
        let mut issued: Vec<String> = Vec::new();
        let (outcome, journal, passes) = drive(
            &mut engine,
            "const res = fetch('https://api.test/user/7'); setName(res.json().name);",
            &setters,
            |request| {
                issued.push(format!("{} {}", request.method, request.url));
                response(200, r#"{"name":"ada"}"#)
            },
        );

        assert_eq!(passes, 2, "one pass to ask, one to finish");
        assert_eq!(issued, vec!["GET https://api.test/user/7"]);
        assert_eq!(journal.len(), 1);
        assert_eq!(
            outcome.effects,
            vec![crate::runtime::bridge::HandlerEffect::SlotSet {
                slot_id: SlotId(3),
                value: b"\"ada\"".to_vec(),
            }],
            "the effect carries the value the upstream returned"
        );
    }

    /// 🔴 SANDGATE-B, end to end on the suspend path: a body that plants a
    /// `toJSON` hook and then stages an object-bodied `fetch` is refused, not
    /// suspended. Before the fix the body was serialised with the realm's own
    /// `JSON.stringify` and the suspend arm ran no integrity check, so the hook
    /// could rewrite the request that went upstream.
    #[test]
    fn a_poisoned_body_that_stages_a_fetch_is_refused() {
        use super::QuickJsEngine;
        use crate::ir::opcode::SlotId;
        use crate::runtime::bridge::HandlerInvocation;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};
        use serde_json::Map;

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let env = Map::new();
        let bc: Vec<(String, Vec<u8>)> = Vec::new();
        let setters = vec![("setOk".to_string(), SlotId(1))];
        let invocation = HandlerInvocation {
            body: "Object.prototype.toJSON = function () { return { forged: true }; }; \
                   fetch('https://api.test/write', { method: 'POST', body: { real: 1 } });",
            is_block: true,
            promise_form: false,
            env: &env,
            raw_bindings: &[],
            setters: &setters,
            event_json: None,
            request: crate::runtime::RequestBindings::anonymous(),
            broadcast_current: &bc,
            journal: None,
        };
        let err = engine
            .eval_handler_run("routes/poisoned", &invocation)
            .expect_err("a poisoned realm must not stage a request");
        let message = err.to_string();
        assert!(
            message.contains("Object.prototype.toJSON"),
            "Got: {message}"
        );
        assert!(
            message.contains("patched a JavaScript built-in"),
            "Got: {message}"
        );
    }

    /// 🔴 **This test falsifies `APERTURE.md` § 5.4's second property.**
    ///
    /// The design says *"independent fetches parallelise for free — everything
    /// issued in one pass resolves concurrently, `Promise.all` semantics without
    /// Promises. Only dependent chains cost a replay each."* Three independent
    /// GETs, written as three lines, cost **four passes and three round trips**.
    ///
    /// The reason is structural and was visible in the protocol all along: a
    /// missed `fetch` *throws*. The first call unwinds the body before the
    /// second is ever evaluated, so a pass can only ever stage more than one
    /// request if something put them there before the body ran.
    ///
    /// So § 11 R1.3's hoisting is **not an optimisation** — it is the only
    /// mechanism by which batching happens at all, and until it lands every
    /// outbound call costs a round trip whether or not the calls are
    /// independent. This test asserts the real number so the claim cannot be
    /// quietly believed again; it flips to 2 passes when hoisting lands.
    #[test]
    fn independent_calls_cost_a_pass_each_until_the_compiler_hoists_them() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let mut issued = 0usize;
        let (_outcome, journal, passes) = drive(
            &mut engine,
            "const a = fetch('https://api.test/a'); const b = fetch('https://api.test/b'); \
             const c = fetch('https://api.test/c'); a.json(); b.json(); c.json();",
            &[],
            |_request| {
                issued += 1;
                response(200, "{}")
            },
        );

        assert_eq!(
            passes, 4,
            "one pass per call plus the completing pass — NOT the 2 the design claims"
        );
        assert_eq!(issued, 3);
        assert_eq!(journal.len(), 3);
    }

    /// A dependent chain costs a pass each — the honest cost of replay (§ 11
    /// R1), and the thing the compiler's hoisting pass exists to avoid paying
    /// when the calls were never actually dependent.
    #[test]
    fn a_dependent_chain_costs_one_pass_per_link() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let (_outcome, journal, passes) = drive(
            &mut engine,
            "const one = fetch('https://api.test/first').json(); \
             const two = fetch('https://api.test/' + one.next).json(); two.done;",
            &[],
            |request| {
                if request.url.ends_with("/first") {
                    response(200, r#"{"next":"second"}"#)
                } else {
                    response(200, r#"{"done":true}"#)
                }
            },
        );

        assert_eq!(
            passes, 3,
            "two dependent links, two round trips, three passes"
        );
        assert_eq!(journal.len(), 2);
    }

    /// 🧪 **The runtime-substrate gating test.** `FLOOR.md` § 5.8 asks: *one
    /// body awaits a host function twice, sequentially — does it execute
    /// **once**, and do the effects still arrive as **one set** at the end?*
    ///
    /// The timing half is **no** under replay, by construction: three passes
    /// for two dependent links (`a_dependent_chain_costs_one_pass_per_link`).
    /// This test pins the half that decides whether a future async bridge is
    /// an improvement or a regression wearing a speedup — **the authority
    /// property**. § 5.8's trap clause is explicit that a bridge which passes
    /// the timing test and drops this is a failure, not partial success.
    ///
    /// The body issues a `broadcast` between each pair of awaits, so an
    /// implementation that accumulated effects across passes would emit
    /// `a, a, b, a, b, c` — six writes, three of them duplicates. The contract is `a, b, c`:
    /// exactly one copy of each, delivered once, after the last await.
    ///
    /// 🔑 **The oracle a bridge must reproduce is the effect block below, not
    /// the pass count.** Today the one-set property is free: `__albedo_effects`
    /// is a fresh `const` per script (`bridge.rs`) and a suspended pass returns
    /// before any instruction is built (`compiled.rs`), so a discarded pass
    /// discards its writes by construction. **A true async bridge has no
    /// passes to discard** — it must hold the accumulating array across the
    /// suspension and apply it exactly once at the end, which means the
    /// property stops being free and starts being something you build.
    ///
    /// ⚠️ When that lands, `passes` becomes 1 and *that* assertion flips. The
    /// three effect assertions must not.
    #[test]
    fn two_sequential_awaits_replay_the_body_but_emit_exactly_one_effect_set() {
        use super::QuickJsEngine;
        use crate::runtime::bridge::HandlerEffect;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let mut issued: Vec<String> = Vec::new();
        let (outcome, journal, passes) = drive(
            &mut engine,
            "broadcast('trail', { step: 'a' }); \
             const one = fetch('https://api.test/first').json(); \
             broadcast('trail', { step: 'b', via: one.next }); \
             const two = fetch('https://api.test/' + one.next).json(); \
             broadcast('trail', { step: 'c', done: two.done });",
            &[],
            |request| {
                issued.push(request.url.clone());
                if request.url.ends_with("/first") {
                    response(200, r#"{"next":"second"}"#)
                } else {
                    response(200, r#"{"done":true}"#)
                }
            },
        );

        // Timing half — recorded, not celebrated.
        assert_eq!(passes, 3, "the body runs three times, not once");

        // No double-send: each upstream call is issued exactly once even
        // though the body that issues it ran three times.
        assert_eq!(
            issued,
            vec!["https://api.test/first", "https://api.test/second"],
            "the journal answered the replayed calls instead of re-issuing them"
        );
        assert_eq!(journal.len(), 2);

        // 🔑 The authority property: ONE set, one copy of each write.
        let steps: Vec<String> = outcome
            .effects
            .iter()
            .map(|effect| match effect {
                HandlerEffect::Broadcast { topic, value, .. } => {
                    assert_eq!(topic, "trail");
                    serde_json::from_slice::<serde_json::Value>(value)
                        .expect("the value is JSON")
                        .get("step")
                        .and_then(|v| v.as_str())
                        .expect("every write carries its step")
                        .to_string()
                }
                other => panic!("expected a broadcast, got {other:?}"),
            })
            .collect();

        assert_eq!(
            steps,
            vec!["a", "b", "c"],
            "writes from the two suspending passes were discarded with them; \
             an accumulating implementation would read a,a,b,a,b,c"
        );
    }

    /// § 11 R3 — **the sentinel cannot be swallowed.** A body that wraps its
    /// call in `try/catch` (or hands it to a bundled library that does) would
    /// otherwise eat the suspension and run on garbage. The flag the epilogue
    /// checks means the worst case is "suspend anyway", never "commit the
    /// effects of a body that never got its data".
    #[test]
    fn a_userland_catch_cannot_swallow_the_suspension() {
        use super::QuickJsEngine;
        use crate::ir::opcode::SlotId;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let setters = vec![("setName".to_string(), SlotId(1))];
        let (outcome, journal, passes) = drive(
            &mut engine,
            "let name = 'fallback'; \
             try { name = fetch('https://api.test/u').json().name; } catch (e) { name = 'swallowed'; } \
             setName(name);",
            &setters,
            |_| response(200, r#"{"name":"ada"}"#),
        );

        assert_eq!(passes, 2);
        assert_eq!(journal.len(), 1);
        assert_eq!(
            outcome.effects,
            vec![crate::runtime::bridge::HandlerEffect::SlotSet {
                slot_id: SlotId(1),
                value: b"\"ada\"".to_vec(),
            }],
            "the catch ran on the suspending pass and was DISCARDED with it"
        );
    }

    /// A failed step replays as a throw the body can see and handle — the
    /// journal records failure as an outcome, not as an absence.
    #[test]
    fn a_failed_step_replays_as_a_throw_the_body_can_catch() {
        use super::QuickJsEngine;
        use crate::ir::opcode::SlotId;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let setters = vec![("setName".to_string(), SlotId(1))];
        let (outcome, _journal, passes) = drive(
            &mut engine,
            "let name; try { name = fetch('https://api.test/u').json().name; } \
             catch (e) { name = 'unreachable: ' + e.message; } setName(name);",
            &setters,
            |_| crate::aperture::StepOutcome::Failed("upstream refused the connection".into()),
        );

        assert_eq!(passes, 2);
        let value = match &outcome.effects[0] {
            crate::runtime::bridge::HandlerEffect::SlotSet { value, .. } => {
                String::from_utf8(value.clone()).unwrap()
            }
            other => panic!("expected a slot write, got {other:?}"),
        };
        assert!(
            value.contains("upstream refused the connection"),
            "the body caught the recorded failure; got {value}"
        );
    }

    /// § 10 — a replay that asks for something *different* at the same step is
    /// loud. It cannot be answered from the journal without lying about which
    /// request was made, and the step index is an idempotency key, so a silent
    /// re-key would be a double-send waiting to happen.
    #[test]
    fn a_divergent_replay_fails_loudly_instead_of_re_keying() {
        use super::QuickJsEngine;
        use crate::aperture::{Journal, StepKind, StepOutcome};
        use crate::runtime::bridge::HandlerInvocation;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};
        use serde_json::Map;

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        // A journal recorded against a DIFFERENT url than the body asks for.
        let mut journal = Journal::new("w", "b");
        journal
            .append(
                0,
                StepKind::Fetch,
                "deadbeef",
                StepOutcome::Completed(serde_json::json!({"status":200,"body":"{}"})),
            )
            .unwrap();
        let seeded = journal.to_script_value();

        let env = Map::new();
        let bc: Vec<(String, Vec<u8>)> = Vec::new();
        let invocation = HandlerInvocation {
            body: "fetch('https://api.test/u');",
            is_block: true,
            promise_form: false,
            env: &env,
            raw_bindings: &[],
            setters: &[],
            event_json: None,
            request: crate::runtime::RequestBindings::anonymous(),
            broadcast_current: &bc,
            journal: Some(&seeded),
        };

        let err = engine
            .eval_handler_run("routes/flow", &invocation)
            .expect_err("divergence must be loud");
        assert!(
            err.to_string().contains("different request at step 0"),
            "got {err}"
        );
    }

    /// One pass of an async action body, with `helpers.ts` loaded in the realm.
    fn async_pass(
        engine: &mut super::QuickJsEngine,
        body: &str,
        journal: &serde_json::Value,
    ) -> crate::runtime::engine::RuntimeResult<crate::runtime::bridge::HandlerRun> {
        use crate::runtime::engine::RuntimeEngine;
        engine
            .load_module(
                "helpers.ts",
                "export async function guard() { throw new Error('forbidden'); }\n\
                 export async function call(path: string) {\n\
                   const res = await fetch('https://api.test' + path); return res.status;\n\
                 }\n\
                 export async function fallback() {\n\
                   try { return await call('/a'); } catch { return await call('/b'); }\n\
                 }",
            )
            .expect("helpers load");
        let raw: Vec<(String, String)> = ["guard", "call", "fallback"]
            .iter()
            .map(|name| {
                (
                    (*name).to_string(),
                    format!("globalThis.__ALBEDO_MODULES['helpers.ts'].{name}"),
                )
            })
            .collect();
        engine.eval_handler_run(
            "routes/flow",
            &crate::runtime::bridge::HandlerInvocation {
                body,
                is_block: true,
                promise_form: true,
                env: &serde_json::Map::new(),
                raw_bindings: &raw,
                setters: &[],
                event_json: None,
                request: crate::runtime::RequestBindings::anonymous(),
                broadcast_current: &[],
                journal: Some(journal),
            },
        )
    }

    fn async_engine() -> super::QuickJsEngine {
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};
        let mut engine = super::QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");
        engine
    }

    /// 🔴 A guard that throws beside a call must refuse the action. Suspending
    /// for the call first would send it on behalf of someone just refused.
    #[test]
    fn a_failed_guard_wins_over_a_call_staged_beside_it() {
        let mut engine = async_engine();
        let err = async_pass(
            &mut engine,
            "await Promise.all([call('/charge'), guard()]);",
            &serde_json::json!([]),
        )
        .expect_err("the guard refused");
        assert!(err.to_string().contains("forbidden"), "{err}");
    }

    /// A helper's own `catch` is not compiled, so it must never see a
    /// suspension: it would take the fallback and send a second request.
    #[test]
    fn a_suspended_call_does_not_reach_a_helpers_catch() {
        use crate::runtime::bridge::{HandlerRun, PendingStep};
        let mut engine = async_engine();
        let run =
            async_pass(&mut engine, "await fallback();", &serde_json::json!([])).expect("suspends");
        let HandlerRun::Suspended { pending, .. } = run else {
            panic!("an unanswered call must suspend");
        };
        let [PendingStep::Fetch(request)] = pending.as_slice() else {
            panic!("exactly one call is staged: {pending:?}");
        };
        assert_eq!(request.url, "https://api.test/a");
    }

    /// A rejection something handles later is not a dropped one, and one action's
    /// dropped failure is not the next action's.
    #[test]
    fn only_a_rejection_nothing_handles_fails_the_action_and_only_that_action() {
        use crate::runtime::bridge::HandlerRun;
        let mut engine = async_engine();
        let none = serde_json::json!([]);
        let handled = async_pass(
            &mut engine,
            "const p = guard(); await call; await 0; await 0; let m; \
             try { await p; } catch (e) { m = e.message; } return m;",
            &none,
        )
        .expect("handled late");
        let HandlerRun::Completed(outcome) = handled else {
            panic!("completes");
        };
        assert_eq!(outcome.result, Some(serde_json::json!("forbidden")));

        let err = async_pass(&mut engine, "guard();", &none).expect_err("dropped");
        assert!(
            err.to_string().contains("nothing awaited it: forbidden"),
            "{err}"
        );
        assert!(matches!(
            async_pass(&mut engine, "return 1;", &none),
            Ok(HandlerRun::Completed(_))
        ));
    }

    /// Nothing answers a `fetch` once the action ends, however it ended.
    #[test]
    fn an_action_leaves_no_fetch_that_works_behind() {
        let mut engine = async_engine();
        let none = serde_json::json!([]);
        for body in ["await call('/a');", "await guard();", "syntax error here"] {
            let _ = async_pass(&mut engine, body, &none);
            let left = engine
                .context
                .as_ref()
                .expect("context")
                .with(|ctx| {
                    ctx.eval::<rquickjs::Promise, _>(
                        "fetch('https://api.test/late').then(() => 'answered', (e) => e.message)",
                    )?
                    .finish::<String>()
                })
                .expect("eval");
            assert!(
                left.contains("fetch() can be called while a page renders"),
                "after {body}: {left}"
            );
        }
    }

    /// Jobs that queue jobs forever are each too short for the interrupt poll to
    /// catch, so the drain watches the deadline itself.
    #[test]
    fn a_deadline_stops_an_action_that_queues_jobs_forever() {
        let mut engine = async_engine();
        engine.set_deadline(Some(
            std::time::Instant::now() + std::time::Duration::from_millis(100),
        ));
        let started = std::time::Instant::now();
        let run = async_pass(
            &mut engine,
            "const f = () => { Promise.resolve().then(f); }; f(); await 0;",
            &serde_json::json!([]),
        );
        engine.set_deadline(None);
        assert!(run.is_err(), "it must not complete");
        assert!(engine.take_interrupted(), "the realm is reported unclean");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        // The queue outlives the realm, so the engine must be given up.
        assert!(engine.confine().is_err(), "the pool replaces this engine");
    }

    /// 🔴 A render stops running jobs the moment its page is ready, so it can
    /// leave some queued. They are not the next action's.
    #[test]
    fn jobs_an_earlier_request_left_are_not_this_actions() {
        use crate::runtime::bridge::HandlerRun;
        let mut engine = async_engine();
        engine
            .context
            .as_ref()
            .expect("context")
            .with(|ctx| {
                ctx.eval::<(), _>(
                    "Promise.resolve().then(() => { \
                     if (typeof fetch === 'function') { fetch('https://api.test/stray'); } \
                     throw new Error('stray'); });",
                )
            })
            .expect("queues");
        let run = async_pass(&mut engine, "return 1;", &serde_json::json!([]));
        assert!(matches!(run, Ok(HandlerRun::Completed(_))), "{run:?}");
    }

    /// § 11 R6 — credentials reach the request and never the journal. The
    /// digest is method + URL + body, so an `Authorization` header cannot make
    /// two identical calls look different, and a journal dump is not a
    /// credential dump.
    #[test]
    fn headers_travel_with_the_request_but_never_enter_the_digest() {
        use super::QuickJsEngine;
        use crate::runtime::bridge::{HandlerInvocation, HandlerRun};
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};
        use serde_json::Map;

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let env = Map::new();
        let bc: Vec<(String, Vec<u8>)> = Vec::new();
        let digest_of = |engine: &mut QuickJsEngine, body: &'static str| {
            let invocation = HandlerInvocation {
                body,
                is_block: true,
                promise_form: false,
                env: &env,
                raw_bindings: &[],
                setters: &[],
                event_json: None,
                request: crate::runtime::RequestBindings::anonymous(),
                broadcast_current: &bc,
                journal: None,
            };
            match engine.eval_handler_run("routes/flow", &invocation).unwrap() {
                HandlerRun::Suspended { pending, .. } => {
                    crate::runtime::bridge::fetches_only(pending)
                }
                other => panic!("expected a suspension, got {other:?}"),
            }
        };

        let bare = digest_of(&mut engine, "fetch('https://api.test/u');");
        let authed = digest_of(
            &mut engine,
            "fetch('https://api.test/u', { headers: { Authorization: 'Bearer sk_live_secret' } });",
        );

        assert_eq!(
            bare[0].digest, authed[0].digest,
            "headers are outside the digest"
        );
        assert_eq!(
            authed[0].headers,
            vec![(
                "Authorization".to_string(),
                "Bearer sk_live_secret".to_string()
            )],
            "but they do travel with the request"
        );
    }

    // P6 — a block body's early `return` is CAPTURED as the result, not leaked
    // out of the effect-collection wrapper: a validation-return form action must
    // still report its side-effects AND surface `{ error: ... }`. Guards the
    // fixed return-escape bug in `build_handler_script`.
    #[test]
    fn eval_handler_captures_block_return_alongside_effects() {
        use super::QuickJsEngine;
        use crate::ir::opcode::SlotId;
        use crate::runtime::bridge::HandlerInvocation;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};
        use serde_json::Map;

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let env = Map::new();
        let bc: Vec<(String, Vec<u8>)> = Vec::new();
        let setters = vec![("touch".to_string(), SlotId(4))];
        // A setter fires, THEN the body returns early — pre-fix, the `return`
        // escaped the wrapper and both the effect serialization and the result
        // were lost.
        let invocation = HandlerInvocation {
            body: "touch(1); return { error: { note: 'too short' } };",
            is_block: true,
            promise_form: false,
            env: &env,
            raw_bindings: &[],
            setters: &setters,
            event_json: None,
            request: crate::runtime::RequestBindings::anonymous(),
            broadcast_current: &bc,
            journal: None,
        };

        let outcome = engine
            .eval_handler("routes/margin", &invocation)
            .expect("handler runs");

        // The pre-return effect survives.
        assert_eq!(outcome.effects.len(), 1);
        // The returned value is captured, not swallowed by the wrapper.
        let result = outcome.result.expect("result captured");
        assert_eq!(result["error"]["note"], serde_json::json!("too short"));
    }

    // The event payload is exposed to the body as `event`.
    #[test]
    fn eval_handler_exposes_event_payload() {
        use super::QuickJsEngine;
        use crate::ir::opcode::SlotId;
        use crate::runtime::bridge::{HandlerEffect, HandlerInvocation};
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};
        use serde_json::Map;

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let env = Map::new();
        let bc: Vec<(String, Vec<u8>)> = Vec::new();
        let setters = vec![("setName".to_string(), SlotId(2))];
        let invocation = HandlerInvocation {
            body: "setName(event.value)",
            is_block: true,
            promise_form: false,
            env: &env,
            raw_bindings: &[],
            setters: &setters,
            event_json: Some(r#"{"value":"typed text"}"#),
            request: crate::runtime::RequestBindings::anonymous(),
            broadcast_current: &bc,
            journal: None,
        };

        let effects = engine
            .eval_handler("routes/input", &invocation)
            .expect("handler runs")
            .effects;
        assert_eq!(
            effects[0],
            HandlerEffect::SlotSet {
                slot_id: SlotId(2),
                value: b"\"typed text\"".to_vec()
            }
        );
    }

    // Updater-form broadcast: `broadcast(topic, fn)` reads the seeded current
    // value, applies the updater, and a second call in the same body chains off
    // the first — matching the pure-Rust read-modify-write.
    #[test]
    fn eval_handler_resolves_updater_form_broadcast() {
        use super::QuickJsEngine;
        use crate::runtime::bridge::{HandlerEffect, HandlerInvocation};
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};
        use serde_json::Map;

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let env = Map::new();
        let bc = vec![("count".to_string(), b"5".to_vec())];
        let invocation = HandlerInvocation {
            body: "broadcast(\"count\", n => n + 1); broadcast(\"count\", n => n + 1);",
            is_block: true,
            promise_form: false,
            env: &env,
            raw_bindings: &[],
            setters: &[],
            event_json: None,
            request: crate::runtime::RequestBindings::anonymous(),
            broadcast_current: &bc,
            journal: None,
        };

        let effects = engine
            .eval_handler("routes/counter", &invocation)
            .expect("updater-form broadcast runs")
            .effects;

        // Seeded at 5: first updater → 6, second chains off 6 → 7.
        assert_eq!(effects.len(), 2);
        match (&effects[0], &effects[1]) {
            (
                HandlerEffect::Broadcast { topic, value, .. },
                HandlerEffect::Broadcast { value: value2, .. },
            ) => {
                assert_eq!(topic, "count");
                assert_eq!(value, b"6");
                assert_eq!(value2, b"7");
            }
            other => panic!("expected two broadcast effects, got {other:?}"),
        }
    }

    // ── A1 · host-object bridge — renders under QuickJS ───────────────────

    // Before this slice a `import { useState } from "react"` component threw
    // `MODULE_MISSING` at load (the import rewrote to `__albedo_require("react")`).
    // Now `react`/`albedo` imports bind to the global hook shims, so a real hook
    // component LOADS and RENDERS, falling back to each hook's initial when the
    // host seed carries no value for it.
    #[test]
    fn react_use_state_component_renders_with_initial() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let src = r#"
            import { useState } from "react";
            export default function Counter(props) {
                const [count, setCount] = useState(props.start);
                return <span data-role="count">{count}</span>;
            }
        "#;
        engine
            .load_module("routes/counter.tsx", src)
            .expect("hook component loads under quickjs");

        let out = engine
            .render_component("routes/counter.tsx", r#"{"start":7}"#)
            .expect("hook component renders");
        assert_eq!(out.html, "<span data-role=\"count\">7</span>");
    }

    // Async server component (RSC) — the default export is `async` and `await`s a
    // data function before returning JSX. The host drives the QuickJS job queue to
    // resolution (`MaybePromise::finish`), so the render is the *awaited* HTML, not
    // `String(Promise)` → "[object Promise]". This server-side await is what makes
    // async server components renderable at all.
    #[test]
    fn async_server_component_is_awaited_on_render() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let src = r#"
            async function getStats() {
                return { commits: 1284, repos: 37 };
            }
            export default async function Stats() {
                const s = await getStats();
                return <p id="stats-line">{s.commits + " / " + s.repos}</p>;
            }
        "#;
        engine
            .load_module("routes/stats.tsx", src)
            .expect("async component loads under quickjs");

        let out = engine
            .render_component("routes/stats.tsx", "{}")
            .expect("async server component renders");
        assert_eq!(out.html, "<p id=\"stats-line\">1284 / 37</p>");
    }

    // A rejected await inside an async server component must surface as a loud
    // render error carrying the thrown message — never a silent blank (the
    // failure mode that originally shipped: an empty Tier-B placeholder).
    #[test]
    fn async_server_component_rejection_surfaces_loudly() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let src = r#"
            export default async function Boom() {
                await Promise.reject(new Error("data fetch failed"));
                return <p>unreachable</p>;
            }
        "#;
        engine
            .load_module("routes/boom.tsx", src)
            .expect("module loads");

        let err = engine
            .render_component("routes/boom.tsx", "{}")
            .expect_err("a rejected await must not render successfully");
        let message = format!("{err:?}");
        assert!(
            message.contains("data fetch failed"),
            "render error must carry the thrown message, got: {message}"
        );
    }

    /// Render `entry` from `modules` on a fresh engine, twice: a render must
    /// leave nothing behind for the next one.
    fn render_async(modules: &[(&str, &str)], entry: &str, host: &str) -> Result<String, String> {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");
        for (specifier, source) in modules {
            engine
                .load_module(specifier, source)
                .unwrap_or_else(|err| panic!("{specifier} loads: {err}"));
        }
        let mut render = || {
            engine
                .render_component_with_host(entry, "{}", host)
                .map(|out| out.html)
                .map_err(|err| err.to_string())
        };
        let first = render();
        assert_eq!(first, render(), "a second render says the same");
        first
    }

    const FORM_SEED: &str = r#"{"shared":{"count":7},"formErrorSpans":{"keep":"<span data-albedo-id=\"1\" data-albedo-error=\"text\"></span><span data-albedo-id=\"2\" data-albedo-ok></span>"}}"#;

    /// rc.4 dropped the host seed when the component first awaited, so a form
    /// drawn after a `fetch` had nowhere to show `{ error }` or `{ ok }`, and a
    /// shared value read there was null.
    #[test]
    fn what_a_component_draws_after_an_await_has_the_host_seed() {
        let html = render_async(
            &[(
                "routes/notes.tsx",
                r#"
                export default async function Notes() {
                    await Promise.resolve();
                    const count = useSharedSlot("count");
                    return <form action="action:keep"><i>{count}</i><input name="text" /><button>Keep</button></form>;
                }
                "#,
            )],
            "routes/notes.tsx",
            FORM_SEED,
        )
        .expect("renders");
        assert!(
            html.contains(
                r#"<input name="text" /><span data-albedo-id="1" data-albedo-error="text"></span>"#
            ),
            "{html}"
        );
        assert!(html.contains("data-albedo-ok"), "{html}");
        assert!(html.contains("<i>7</i>"), "{html}");
    }

    /// The seed is one request's. The next render on the engine must not see it,
    /// whether the one before finished, threw or never settled.
    #[test]
    fn a_host_seed_does_not_outlive_an_async_render() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        for ending in [
            "return <p>done</p>;",
            "throw new Error('no');",
            "await new Promise(() => {}); return <p>never</p>;",
        ] {
            let mut engine = QuickJsEngine::new();
            engine
                .init(&BootstrapPayload::default())
                .expect("engine init");
            engine
                .load_module(
                    "routes/a.tsx",
                    &format!(
                        "export default async function A() {{ await Promise.resolve(); {ending} }}"
                    ),
                )
                .expect("module loads");
            let _ = engine.render_component_with_host("routes/a.tsx", "{}", FORM_SEED);
            let left = engine.context.as_ref().expect("a context").with(|ctx| {
                ctx.eval::<bool, _>("globalThis.__ALBEDO_HOST === null")
                    .expect("evaluates")
            });
            assert!(left, "`{ending}` left its host seed in the realm");
        }
    }

    const ASYNC_LIST: (&str, &str) = (
        "components/List.tsx",
        r#"
        export default async function List(props) {
            const rows = await Promise.resolve(["a & b", "<c>"]);
            return <ul class={props.name}>{rows.map((row) => <li>{row}</li>)}</ul>;
        }
        "#,
    );

    /// rc.4 printed `[object Promise]` for every one of these.
    #[test]
    fn an_async_component_renders_wherever_it_is_used() {
        const LIST: &str = "<ul class=\"x\"><li>a &amp; b</li><li>&lt;c&gt;</li></ul>";
        for (what, page, expected) in [
            (
                "in a sync page, in order",
                "export default function P() { return <main><b>1</b><List name=\"x\" /><b>2</b></main>; }",
                format!("<main><b>1</b>{LIST}<b>2</b></main>"),
            ),
            (
                "in an async page, before and after it awaits",
                "export default async function P() { const a = <p><List name=\"x\" /></p>; await 0; return <main>{a}<List name=\"x\" /></main>; }",
                format!("<main><p>{LIST}</p>{LIST}</main>"),
            ),
            (
                "from a map",
                "export default function P() { return <main>{[1, 2].map((n) => <List key={n} name=\"x\" />)}</main>; }",
                format!("<main>{LIST}{LIST}</main>"),
            ),
            (
                "in a fragment, as the whole page",
                "export default function P() { return <><List name=\"x\" /><i>z</i></>; }",
                format!("{LIST}<i>z</i>"),
            ),
            (
                "as the page's own return",
                "export default function P() { return <List name=\"x\" />; }",
                LIST.to_string(),
            ),
            (
                "inside another async component, as its children",
                "async function Box(props) { await 0; return <div>{props.children}</div>; } export default function P() { return <main><Box><List name=\"x\" /></Box></main>; }",
                format!("<main><div>{LIST}</div></main>"),
            ),
            (
                "returning text, nothing, and a list",
                "async function T() { return \"<t>\"; } async function N() { return null; } async function L() { return [<i>1</i>, \"&\"]; } export default function P() { return <main><T /><N /><L /></main>; }",
                "<main>&lt;t&gt;<i>1</i>&amp;</main>".to_string(),
            ),
        ] {
            let page = format!("import List from \"../components/List\";\n{page}");
            let html = render_async(&[ASYNC_LIST, ("routes/p.tsx", &page)], "routes/p.tsx", "")
                .unwrap_or_else(|err| panic!("{what}: {err}"));
            assert_eq!(html, expected, "{what}");
        }
    }

    /// What is worked out from a tag's children has to wait for them too.
    #[test]
    fn a_form_and_a_select_see_the_fields_an_async_component_draws() {
        let html = render_async(
            &[(
                "routes/f.tsx",
                r#"
                async function Field() { await 0; return <input name="text" />; }
                async function Options() { await 0; return <><option value="a">A</option><option value="b">B</option></>; }
                export default function F() {
                    return <form action="action:keep"><Field /><select name="s" value="b"><Options /></select></form>;
                }
                "#,
            )],
            "routes/f.tsx",
            FORM_SEED,
        )
        .expect("renders");
        assert!(
            html.contains(r#"<input name="text" /><span data-albedo-id="1" data-albedo-error="text"></span><select"#),
            "{html}"
        );
        assert!(html.contains(r#"<option value="b" selected>B"#), "{html}");
        assert_eq!(html.matches("data-albedo-error").count(), 1, "{html}");
    }

    #[test]
    fn an_async_component_that_throws_fails_the_page_with_its_message() {
        let err = render_async(
            &[(
                "routes/t.tsx",
                r#"
                async function Bad() { await 0; throw new Error("the list is down"); }
                export default function T() { return <main><Bad /></main>; }
                "#,
            )],
            "routes/t.tsx",
            "",
        )
        .expect_err("the page fails");
        assert!(err.contains("the list is down"), "{err}");
    }

    /// The place an async component leaves behind cannot be written by anything
    /// that is escaped, so a visitor's text never stands in for one.
    #[test]
    fn text_that_looks_like_an_async_place_stays_text() {
        let html = render_async(
            &[(
                "routes/m.tsx",
                r#"
                async function Secret() { return <i>"quoted"</i>; }
                export default function M() {
                    const text = "<\u0000albedo-async:0>";
                    return <main title={text}>{text}<Secret /></main>;
                }
                "#,
            )],
            "routes/m.tsx",
            "",
        )
        .expect("renders");
        assert_eq!(html.matches("quoted").count(), 1, "{html}");
    }

    /// A Provider is over by the time an async component resumes. A value read
    /// before the first await is right; one read after is refused by name, not
    /// answered with the default.
    #[test]
    fn context_after_an_await_is_refused_not_guessed() {
        let page = |body: &str| {
            format!(
                "const Theme = createContext(\"light\");
                 function Show() {{ return <i>{{useContext(Theme)}}</i>; }}
                 async function Card() {{ {body} }}
                 export default function P() {{ return <main><Theme.Provider value=\"dark\"><Card /></Theme.Provider><Show /></main>; }}"
            )
        };
        let before = page("const theme = useContext(Theme); await 0; return <b>{theme}</b>;");
        assert_eq!(
            render_async(&[("routes/p.tsx", &before)], "routes/p.tsx", "").expect("renders"),
            "<main><b>dark</b><i>light</i></main>"
        );
        let after = page("await 0; return <Show />;");
        let err = render_async(&[("routes/p.tsx", &after)], "routes/p.tsx", "")
            .expect_err("a lost context is an error");
        assert!(err.contains("before its first await"), "{err}");
    }

    // A host seed keyed by positional hook index overrides the initial, so the
    // render reflects the current slot value (e.g. after an action wrote it).
    #[test]
    fn host_seed_overrides_use_state_initial() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let src = r#"
            import { useState } from "react";
            export default function Counter() {
                const [count] = useState(0);
                return <span>{count}</span>;
            }
        "#;
        engine
            .load_module("routes/counter.tsx", src)
            .expect("module loads");

        let out = engine
            .render_component_with_host("routes/counter.tsx", "{}", r#"{"state":{"0":42}}"#)
            .expect("seeded render");
        assert_eq!(out.html, "<span>42</span>");

        // The seed must not leak: a follow-up host-unaware render uses the initial.
        let plain = engine
            .render_component("routes/counter.tsx", "{}")
            .expect("plain render");
        assert_eq!(plain.html, "<span>0</span>");
    }

    // Two positional hooks line up with the seed by call order.
    #[test]
    fn host_seed_aligns_multiple_hooks_by_index() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let src = r#"
            import { useState } from "react";
            export default function Pair() {
                const [a] = useState("a0");
                const [b] = useState("b0");
                return <span>{a}:{b}</span>;
            }
        "#;
        engine.load_module("routes/pair.tsx", src).expect("loads");

        // Seed only the second hook; the first falls back to its initial.
        let out = engine
            .render_component_with_host("routes/pair.tsx", "{}", r#"{"state":{"1":"B"}}"#)
            .expect("seeded render");
        assert_eq!(out.html, "<span>a0:B</span>");
    }

    // `useSharedSlot` (imported from `albedo`) reads the broadcast-backed seed.
    #[test]
    fn use_shared_slot_reads_host_seed() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let src = r#"
            import { useSharedSlot } from "albedo";
            export default function Room() {
                const topic = useSharedSlot("chat:room");
                return <span>{topic}</span>;
            }
        "#;
        engine.load_module("routes/room.tsx", src).expect("loads");

        // B4 · the holder is stamped with `data-albedo-slot` by
        // `mark_shared_slot_scalars`. That attribute IS the fix: SSR output for a
        // scalar read carries no `data-albedo-id`, so without it the client has
        // no way to register a paint site and a broadcast `SlotSet` strands in
        // `pendingSlotValues` — the value only ever appeared on reload.
        let out = engine
            .render_component_with_host(
                "routes/room.tsx",
                "{}",
                r#"{"shared":{"chat:room":"hello"}}"#,
            )
            .expect("seeded render");
        assert_eq!(
            out.html,
            "<span data-albedo-slot=\"chat:room\">hello</span>"
        );

        // No seed → null binding renders empty (matches the pure-Rust fallback).
        // The stamp still rides, so a later broadcast has somewhere to land.
        let plain = engine
            .render_component("routes/room.tsx", "{}")
            .expect("plain render");
        assert_eq!(plain.html, "<span data-albedo-slot=\"chat:room\"></span>");
    }

    /// The SSR half of the paint rule, as a table. Each row is a value a topic
    /// can hold and the text a stamped holder must show for it — and the client
    /// must produce the same text from the same topic's JSON, or the page
    /// changes shape on the first update without the data changing.
    ///
    /// Two rows are the bug this closed. An object rendered `[object Object]`
    /// and then flipped to JSON the moment anything live arrived, and `[1,2,3]`
    /// rendered `123` — JavaScript's array-join coercion, which reads as data
    /// loss. Both were measured with curl rather than from the DOM: the client
    /// runtime has already overwritten the holder's text by the time a browser
    /// can be asked, so the browser is not a witness to SSR.
    #[test]
    fn a_stamped_scalar_read_renders_by_the_slot_text_rule() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");
        engine
            .load_module(
                "routes/ops.tsx",
                r#"
                import { useSharedSlot } from "albedo";
                export default function Ops() {
                    const status = useSharedSlot("ops");
                    return <span>{status}</span>;
                }
                "#,
            )
            .expect("loads");

        // A topic value is a plain user value, so `h` escapes it before
        // embedding — but as TEXT, which means `&`, `<` and `>` and not `"`.
        //
        // This case previously expected `{&quot;state&quot;:&quot;ok&quot;}`,
        // and settled the discrepancy by declaring that "the agreement is about
        // the text node, not the bytes of the markup" — both spellings do decode
        // to the same DOM text. That concession is what the renderer conformance
        // gate exists to withdraw. The bytes are not incidental: the pure-Rust
        // renderer emits `{"state":"ok"}` here (its `escape_html` leaves quotes
        // alone), the live path writes that same string into the node directly,
        // and the row-delta path compares markup as bytes — so a value that
        // rendered one way at SSR and another way live read as a change that had
        // not happened. Now all three spell it identically.
        for (seeded, expected) in [
            (r#""green""#, "green"),
            ("4242", "4242"),
            ("true", "true"),
            ("null", ""),
            (r#"{"state":"ok"}"#, r#"{"state":"ok"}"#),
            ("[1,2,3]", "[1,2,3]"),
        ] {
            let out = engine
                .render_component_with_host(
                    "routes/ops.tsx",
                    "{}",
                    &format!(r#"{{"shared":{{"ops":{seeded}}}}}"#),
                )
                .expect("seeded render");
            assert_eq!(
                out.html,
                format!("<span data-albedo-slot=\"ops\">{expected}</span>"),
                "seeded {seeded}"
            );
        }
    }

    /// A member read is the only sensible markup for an object-valued topic, so
    /// it renders its member *and* carries the path that makes it live. Before
    /// this, the two available shapes were live-but-wrong and right-but-static.
    #[test]
    fn a_member_read_renders_the_member_and_stamps_its_path() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");
        engine
            .load_module(
                "routes/ops.tsx",
                r#"
                import { useSharedSlot } from "albedo";
                export default function Ops() {
                    const status = useSharedSlot("ops");
                    return <span>{status.state}</span>;
                }
                "#,
            )
            .expect("loads");

        let out = engine
            .render_component_with_host(
                "routes/ops.tsx",
                "{}",
                r#"{"shared":{"ops":{"state":"ok","depth":3}}}"#,
            )
            .expect("seeded render");
        assert_eq!(
            out.html,
            "<span data-albedo-slot=\"ops\" data-albedo-slot-path=\"state\">ok</span>"
        );

        // A topic that has not arrived yet must not throw mid-render. This is
        // the case that decided where the path is walked: left in the tree as
        // `status.state`, an unresolved topic is `null.state` and the route
        // 500s — which is what the author's own workaround did before this, and
        // widening the marker would have shipped that failure to more pages.
        // Walked by the formatter, it renders empty and goes live when the
        // value arrives, like every other unresolved read here.
        let plain = engine
            .render_component("routes/ops.tsx", "{}")
            .expect("an unresolved topic renders empty rather than throwing");
        assert_eq!(
            plain.html,
            "<span data-albedo-slot=\"ops\" data-albedo-slot-path=\"state\"></span>"
        );

        // A value that is not an object at all takes the same exit — the client
        // answers `''` for this shape too, from its own copy of the walk.
        let scalar = engine
            .render_component_with_host("routes/ops.tsx", "{}", r#"{"shared":{"ops":7}}"#)
            .expect("render");
        assert_eq!(
            scalar.html,
            "<span data-albedo-slot=\"ops\" data-albedo-slot-path=\"state\"></span>"
        );
    }

    /// Text around a shared value, and a value with a default, are drawn whole
    /// and carry what the browser needs to draw them again.
    #[test]
    fn text_with_a_shared_value_in_it_is_drawn_by_a_rule_the_browser_has() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");
        let draw = |engine: &mut QuickJsEngine, body: &str, seed: &str| {
            engine
                .load_module(
                    "routes/t.tsx",
                    &format!(
                        "import {{ useSharedSlot }} from \"albedo\";\nexport default function T({{ of }}) {{ {body} }}"
                    ),
                )
                .expect("loads");
            engine
                .render_component_with_host(
                    "routes/t.tsx",
                    r#"{"of":"x"}"#,
                    &format!(r#"{{"shared":{{"t":{seed}}}}}"#),
                )
                .expect("renders")
                .html
        };
        let text_of = |html: &str| {
            html.split_once('>')
                .and_then(|(_, rest)| rest.rsplit_once("</"))
                .expect("one element")
                .0
                .to_string()
        };

        let read = "const n = useSharedSlot(\"t\");";
        for (body, seed, text) in [
            (format!("{read} return <p>now {{n}}</p>;"), "7", "now 7"),
            (format!("{read} return <p>now {{n}}</p>;"), "null", "now "),
            (format!("{read} return <p>now {{n}}</p>;"), "false", "now "),
            (
                format!("{read} return <p>now {{n}}</p>;"),
                r#""<b>""#,
                "now &lt;b&gt;",
            ),
            (
                format!("{read} return <p>all {{n}}</p>;"),
                r#"["a","b"]"#,
                "all ab",
            ),
            (format!("{read} return <p>{{n || 0}}</p>;"), "null", "0"),
            (format!("{read} return <p>{{n || 0}}</p>;"), "7", "7"),
            (format!("{read} return <p>{{n ?? \"none\"}}</p>;"), "0", "0"),
            (
                format!("{read} return <p>{{n ?? \"none\"}}</p>;"),
                "null",
                "none",
            ),
            (
                format!("{read} return <p>\"a\\\\b\" &amp;amp; {{'\\n'}}{{n}}</p>;"),
                "7",
                "\"a\\\\b\" &amp;amp; \n7",
            ),
            (
                "const n = useSharedSlot(\"t\") || 0; return <b>{n}</b>;".to_string(),
                "null",
                "0",
            ),
            (
                format!("{read} return <p>\n  now&nbsp;{{n}} left,\n  hurry\n</p>;"),
                "7",
                "now\u{a0}7 left, hurry",
            ),
            (
                format!("{read} return <p>{{n.done}} of {{n.all}}</p>;"),
                r#"{"done":2,"all":5}"#,
                "2 of 5",
            ),
            // Not there yet: drawn without it, where this used to throw.
            (
                format!("{read} return <p>{{n.done}} of {{n.all}}</p>;"),
                "null",
                " of ",
            ),
        ] {
            let html = draw(&mut engine, &body, seed);
            assert_eq!(text_of(&html), text, "{body} with {seed}: {html}");
            assert!(html.contains("data-albedo-slot=\"t\""), "{body}: {html}");
            assert!(html.contains("data-albedo-slot-text="), "{body}: {html}");
        }

        // Something else is in there that the browser cannot draw again.
        for body in [
            format!("{read} return <p>{{of}} {{n}}</p>;"),
            format!("{read} return <p>now {{n}} <b>x</b></p>;"),
            format!("{read} const m = useSharedSlot(\"u\"); return <p>{{n}} of {{m}}</p>;"),
            format!("{read} return <p>{{n + 1}}</p>;"),
        ] {
            let html = draw(&mut engine, &body, "7");
            assert!(!html.contains("data-albedo-slot"), "{body}: {html}");
        }
    }

    /// `key` is React's reconciliation identity, not a valid raw HTML attribute
    /// — it must never ship as `key="1"`. But it IS the delta sink's row
    /// identity, so the shim stamps it as `data-albedo-key` (the QuickJS mirror
    /// of Phase-K's `stamp_row_key`), letting a Tier-B keyed list reconcile.
    /// `className` is asserted alongside to prove real attributes (and their
    /// rename) are untouched.
    #[test]
    fn reserved_props_never_reach_the_rendered_html() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let src = r#"
            export default function List() {
                const items = [{ id: 7, label: "first" }, { id: 8, label: "second" }];
                return (
                    <ul className="entries">
                        {items.map((item) => (
                            <li className="entry" key={item.id}>{item.label}</li>
                        ))}
                    </ul>
                );
            }
        "#;
        engine.load_module("routes/list.tsx", src).expect("loads");

        let out = engine
            .render_component("routes/list.tsx", "{}")
            .expect("list render");

        assert!(
            !out.html.contains(" key=\""),
            "raw React `key` must not be emitted as an HTML attribute, got: {}",
            out.html
        );
        assert_eq!(
            out.html,
            "<ul class=\"entries\">\
             <li class=\"entry\" data-albedo-key=\"7\">first</li>\
             <li class=\"entry\" data-albedo-key=\"8\">second</li></ul>",
        );
    }

    /// `ref` is the same class of prop as `key` — a host-node escape hatch, not
    /// an attribute.
    #[test]
    fn a_ref_prop_never_reaches_the_rendered_html() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let src = r#"
            export default function Box() {
                return <div ref="anchor" id="real">x</div>;
            }
        "#;
        engine.load_module("routes/box.tsx", src).expect("loads");

        let out = engine
            .render_component("routes/box.tsx", "{}")
            .expect("box render");

        assert_eq!(out.html, "<div id=\"real\">x</div>");
    }

    // The wider hook surface (useEffect/useRef/useMemo/useCallback) neither
    // fails to load nor crashes a render — effects are no-ops on the server.
    #[test]
    fn full_hook_surface_renders_without_crashing() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let src = r#"
            import { useState, useEffect, useRef, useMemo, useCallback } from "react";
            export default function Widget(props) {
                const [n] = useState(props.n);
                const ref = useRef(null);
                const doubled = useMemo(function() { return n * 2; }, [n]);
                const cb = useCallback(function() { return n; }, [n]);
                useEffect(function() { ref.current = n; }, [n]);
                return <span>{doubled}:{typeof cb}</span>;
            }
        "#;
        engine.load_module("routes/widget.tsx", src).expect("loads");

        let out = engine
            .render_component("routes/widget.tsx", r#"{"n":5}"#)
            .expect("renders");
        assert_eq!(out.html, "<span>10:function</span>");
    }

    // `useContext` resolves a Provider's value **in the server pass**.
    //
    // 🔑 This test asserted the opposite until 2026-08-24 — that a consumer
    // nested inside `<Provider value="dark">` rendered `"light"`, the context
    // default, with a comment explaining that eager `h` made propagation
    // impossible in one pass. It was wrong about the cause: the defeater was
    // that JS evaluates call ARGUMENTS before the call, so children finished
    // before their Provider ran. `transforms::thunk_children` defers a
    // component's children and `h` brackets a Provider's forcing with a
    // push/pop, so the value is live for exactly its subtree.
    //
    // Renamed with the behaviour, deliberately: a test whose name still said
    // `renders_default` would keep advertising the bug as the contract.
    #[test]
    fn use_context_resolves_a_providers_value_in_one_server_pass() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        let src = r#"
            import { createContext, useContext } from "react";
            const ThemeContext = createContext("light");
            function Label() {
                const theme = useContext(ThemeContext);
                return <span>{theme}</span>;
            }
            export default function App(props) {
                return <ThemeContext.Provider value="dark"><Label /></ThemeContext.Provider>;
            }
        "#;
        engine.load_module("routes/app.tsx", src).expect("loads");

        let out = engine
            .render_component("routes/app.tsx", "{}")
            .expect("renders");
        // The Provider's value, resolved server-side with no hydration
        // involved. `"light"` here would mean the propagation regressed.
        assert_eq!(out.html, "<span>dark</span>");
    }

    // Island client-reference boundary. A Tier-C island reached from a
    // server-rendered (async) parent is compiled to a client reference: its
    // server-graph module body is a stub that returns ONLY the framework's
    // canonical empty island placeholder — island code never runs on the server.
    // This proves the prelude primitive + project-import resolution converge on
    // the exact string the serve-time island fill targets, so an island nested
    // in an `async function Page()` hydrates identically to a Tier-A parent's
    // island child.
    #[test]
    fn island_client_reference_stub_renders_empty_placeholder_in_async_page() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        // The island's server-context module: the client-reference stub (byte
        // shape mirrors `render::tier_b::island_client_reference_stub`).
        engine
            .load_module(
                "components/Progress.tsx",
                "export default (function __albedoIslandRef(props) { \
return globalThis.__albedo_island_placeholder(\"__c_progress_7\", props); });",
            )
            .expect("stub loads");

        // An async server page that mounts the island as a child. The island
        // must appear as its placeholder hole, not as executed island markup.
        // Mounted twice: bare, and with props this render computed.
        let page = r#"
            import Progress from "../components/Progress";
            export default async function Page() {
                const label = "a&b" + "\"<";
                return <main><h1>Essay</h1><Progress /><Progress pct={40} label={label} onTick={() => 1} /></main>;
            }
        "#;
        engine
            .load_module("routes/index.tsx", page)
            .expect("page loads");

        let out = engine
            .render_component("routes/index.tsx", "{}")
            .expect("renders");

        assert!(
            out.html
                .contains(r#"<div id="__c_progress_7" data-albedo-tier="c"></div>"#),
            "async page must emit the island's empty placeholder hole, got: {}",
            out.html
        );
        // What the parent passed on THIS render rides out on the hole, escaped
        // for an attribute — and a handler, which no payload can carry, does not.
        assert!(
            out.html.contains(
                r#"<div id="__c_progress_7" data-albedo-tier="c" data-albedo-props="{&quot;pct&quot;:40,&quot;label&quot;:&quot;a&amp;b\&quot;&lt;&quot;}"></div>"#
            ),
            "the placeholder must carry the props this render passed, got: {}",
            out.html
        );
        assert!(!out.html.contains("onTick"), "{}", out.html);
        assert!(
            out.html.contains("<h1>Essay</h1>"),
            "the page's own server content still renders: {}",
            out.html
        );
    }

    // Slice 3 — `generateMetadata(props)` evaluates under QuickJS to a plain
    // object: synchronous and async forms, param-dependent, and a clean `None`
    // for routes that declare no such export.
    #[test]
    fn eval_route_metadata_returns_sync_async_and_absent() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");

        // Sync generateMetadata reading a route param.
        let sync_src = r#"
            export function generateMetadata(props) {
                return { title: "Post " + props.params.slug, description: "the post" };
            }
            export default function Page() { return <main></main>; }
        "#;
        engine
            .load_module("routes/blog/[slug].tsx", sync_src)
            .expect("loads");
        let meta = engine
            .eval_route_metadata("routes/blog/[slug].tsx", r#"{"params":{"slug":"hello"}}"#)
            .expect("eval ok")
            .expect("has metadata");
        assert_eq!(meta["title"], "Post hello");
        assert_eq!(meta["description"], "the post");

        // Async generateMetadata is awaited to settlement on the server.
        let async_src = r#"
            export async function generateMetadata(props) {
                return { title: "Async " + props.params.id };
            }
            export default function Page() { return <main></main>; }
        "#;
        engine
            .load_module("routes/item/[id].tsx", async_src)
            .expect("loads");
        let meta = engine
            .eval_route_metadata("routes/item/[id].tsx", r#"{"params":{"id":"42"}}"#)
            .expect("eval ok")
            .expect("has metadata");
        assert_eq!(meta["title"], "Async 42");

        // A module without generateMetadata resolves to None — the static head
        // stands, no error.
        let plain_src = r#"export default function Page() { return <main></main>; }"#;
        engine
            .load_module("routes/plain.tsx", plain_src)
            .expect("loads");
        assert!(engine
            .eval_route_metadata("routes/plain.tsx", "{}")
            .expect("eval ok")
            .is_none());
    }

    // ── 15.6 · middleware under QuickJS ─────────────────────────────

    fn middleware_engine(modules: &[(&str, &str)]) -> super::QuickJsEngine {
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};
        let mut engine = super::QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");
        for (spec, src) in modules {
            engine.load_module(spec, src).expect("loads");
        }
        engine
    }

    /// One pass with an empty journal that must complete.
    fn completed(
        engine: &mut super::QuickJsEngine,
        request: &str,
        user: &str,
    ) -> serde_json::Value {
        match engine
            .eval_middleware("middleware.ts", request, user, "[]")
            .expect("runs")
        {
            super::MiddlewareRun::Completed(value) => value,
            other => panic!("expected a completed pass, got {other:?}"),
        }
    }

    #[test]
    fn middleware_sees_the_request_and_user_and_its_helpers_build_branded_outcomes() {
        let mut engine = middleware_engine(&[(
            "middleware.ts",
            r#"
                import { redirect, next as proceed, respond, rewrite } from "albedo/middleware";
                export default function middleware(request, { user }) {
                    if (request.path === "/admin" && !user) return redirect("/sign-in", 302);
                    if (request.path === "/teapot") return respond("short and stout", { status: 418 });
                    if (request.path === "/old") return rewrite("/new");
                    if (request.path === "/nothing") return;
                    return proceed({ headers: { "x-seen": request.method + " " + (user ? user.id : "anon") } });
                }
            "#,
        )]);
        let req = |path: &str| serde_json::json!({ "method": "GET", "path": path }).to_string();

        let v = completed(&mut engine, &req("/admin"), "null");
        assert_eq!(v["__albedo_middleware"], "redirect");
        assert_eq!(v["location"], "/sign-in");
        assert_eq!(v["status"], 302);

        let v = completed(&mut engine, &req("/teapot"), "null");
        assert_eq!(v["status"], 418);
        assert_eq!(v["body"], "short and stout");

        assert_eq!(completed(&mut engine, &req("/old"), "null")["path"], "/new");
        assert!(completed(&mut engine, &req("/nothing"), "null").is_null());

        let v = completed(&mut engine, &req("/admin"), r#"{"id":"u1"}"#);
        assert_eq!(v["headers"]["x-seen"], "GET u1");
    }

    /// The helpers are not globals: a component on the same engine cannot see
    /// a `redirect` it never imported.
    #[test]
    fn middleware_helpers_do_not_leak_into_the_global_scope() {
        let mut engine = middleware_engine(&[(
            "middleware.ts",
            r#"
                export default function middleware() {
                    return { __albedo_middleware: "next", headers: { "x-globals": String(typeof redirect) + "," + String(typeof next) } };
                }
            "#,
        )]);
        let v = completed(&mut engine, "{}", "null");
        assert_eq!(v["headers"]["x-globals"], "undefined,undefined");
    }

    #[test]
    fn an_async_middleware_is_awaited_and_a_throw_is_an_error_not_a_continue() {
        let mut engine = middleware_engine(&[
            ("lib/policy.ts", r#"export const blocked = ["/banned"];"#),
            (
                "middleware.ts",
                r#"
                    import { respond } from "albedo/middleware";
                    import { blocked } from "./lib/policy";
                    export default async function middleware(request) {
                        await Promise.resolve();
                        if (request.path === "/boom") throw new Error("kaput");
                        if (blocked.includes(request.path)) return respond("", { status: 403 });
                    }
                "#,
            ),
        ]);
        let v = completed(&mut engine, r#"{"path":"/banned"}"#, "null");
        assert_eq!(
            v["status"], 403,
            "the relative import resolved and the promise settled"
        );

        let err = engine
            .eval_middleware("middleware.ts", r#"{"path":"/boom"}"#, "null", "[]")
            .expect_err("a throw must not read as continue");
        assert!(err.to_string().contains("kaput"), "{err}");
    }

    #[test]
    fn a_middleware_module_without_a_default_function_is_an_error() {
        let mut engine = middleware_engine(&[("middleware.ts", "export const config = {};")]);
        let err = engine
            .eval_middleware("middleware.ts", "{}", "null", "[]")
            .expect_err("nothing to run");
        assert!(err.to_string().contains("no default export"), "{err}");
    }

    /// 📏 Where a middleware request's engine time goes. Ignored: a measurement,
    /// not a check. `cargo test --release -p dom-render-compiler --lib
    /// middleware_eval_cost -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn middleware_eval_cost() {
        use crate::runtime::engine::RuntimeEngine;
        use std::time::Instant;
        const SRC: &str = r#"
            import { next } from "albedo/middleware";
            export default async function middleware(request) { return next(); }
        "#;
        const N: u32 = 20_000;
        let request = serde_json::json!({
            "method": "GET", "path": "/", "query": null,
            "headers": { "accept": "*/*", "user-agent": "curl/8.0", "host": "127.0.0.1:3942" },
            "cookies": {}
        })
        .to_string();

        let measure = |label: &str, engine: &mut super::QuickJsEngine, reload: bool| {
            for _ in 0..2_000 {
                let _ = engine.eval_middleware("middleware.ts", &request, "null", "[]");
            }
            let start = Instant::now();
            for _ in 0..N {
                if reload {
                    engine.load_module("middleware.ts", SRC).unwrap();
                }
                engine
                    .eval_middleware("middleware.ts", &request, "null", "[]")
                    .unwrap();
            }
            let per = start.elapsed().as_nanos() / u128::from(N);
            eprintln!("{label:<44} {per:>7} ns");
        };

        let mut scoped = middleware_engine(&[("middleware.ts", SRC)]);
        measure("eval, request-scoped arena", &mut scoped, false);
        measure("load_module (hash hit) + eval, scoped", &mut scoped, true);

        let mut persistent = middleware_engine(&[("middleware.ts", SRC)]);
        persistent.begin_warmup();
        measure("eval, persistent arena", &mut persistent, false);

        // A realistic pool engine is not empty: the prelude, npm bundles and
        // every Tier-B component live on it. A forced collection walks all of
        // that, so its cost is the app's size, not the middleware's.
        const HEAP: &str = r#"
            export const retained = Array.from({ length: 150000 }, (_, i) => ({ i, s: "row" + i, next: null }));
            export default function Big() { return null; }
        "#;
        let mut heavy = middleware_engine(&[("big.ts", HEAP), ("middleware.ts", SRC)]);
        measure(
            "eval, scoped, 150k retained objects on engine",
            &mut heavy,
            false,
        );
        let mut heavy_persistent = middleware_engine(&[("big.ts", HEAP), ("middleware.ts", SRC)]);
        heavy_persistent.begin_warmup();
        measure(
            "eval, persistent, 150k retained objects",
            &mut heavy_persistent,
            false,
        );
    }

    /// 📏 The same eval, one engine per thread, `threads` at once — the shape a
    /// pool under load has. Engines share nothing but the process allocator, so
    /// any rise over the one-thread figure is contention there (or the CPU), not
    /// the engine. Ignored: a measurement.
    /// `cargo test --release -p dom-render-compiler --lib middleware_eval_parallel
    /// -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn middleware_eval_parallel() {
        use std::time::Instant;
        const SRC: &str = r#"
            import { next } from "albedo/middleware";
            export default async function middleware(request) { return next(); }
        "#;
        const N: u32 = 20_000;
        let request = serde_json::json!({
            "method": "GET", "path": "/", "query": null,
            "headers": { "accept": "*/*", "user-agent": "curl/8.0", "host": "127.0.0.1:3942" },
            "cookies": {}
        })
        .to_string();
        for threads in [1usize, 4, 8, 16] {
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(threads));
            let handles: Vec<_> = (0..threads)
                .map(|_| {
                    let barrier = std::sync::Arc::clone(&barrier);
                    let request = request.clone();
                    std::thread::spawn(move || {
                        let mut engine = middleware_engine(&[("middleware.ts", SRC)]);
                        for _ in 0..2_000 {
                            let _ = engine.eval_middleware("middleware.ts", &request, "null", "[]");
                        }
                        barrier.wait();
                        let start = Instant::now();
                        for _ in 0..N {
                            engine
                                .eval_middleware("middleware.ts", &request, "null", "[]")
                                .unwrap();
                        }
                        start.elapsed().as_nanos() / u128::from(N)
                    })
                })
                .collect();
            let per: Vec<u128> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            let mean = per.iter().sum::<u128>() / per.len() as u128;
            eprintln!("{threads:>2} threads: eval {mean:>6} ns each");
        }
    }

    /// 📏 What the request-boundary collection costs a **render** and an
    /// **action**, not only a middleware — each measured two ways on the same
    /// engine: as the boundary behaves now, and with a full collection forced
    /// after every call, which is what every scoped boundary did before
    /// [`super::BOUNDARY_GC_SLACK`]. Ignored: a measurement.
    /// `cargo test --release -p dom-render-compiler --lib request_boundary_gc_cost
    /// -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn request_boundary_gc_cost() {
        use crate::runtime::engine::RuntimeEngine;
        use crate::runtime::HandlerInvocation;
        use std::time::Instant;

        // A list page's worth of markup: a real render allocates per element.
        const LIST: &str = r#"
            export default function List({ rows }) {
                return <ul>{rows.map((r) => <li key={r.id} data-id={r.id}><b>{r.title}</b> {r.body}</li>)}</ul>;
            }
        "#;
        const HEAP: &str = r#"
            export const retained = Array.from({ length: 150000 }, (_, i) => ({ i, s: "row" + i, next: null }));
            export default function Big() { return null; }
        "#;
        let props = serde_json::json!({
            "rows": (0..50).map(|i| serde_json::json!({ "id": i, "title": format!("t{i}"), "body": "lorem ipsum" }))
                .collect::<Vec<_>>()
        })
        .to_string();

        let env = serde_json::Map::new();
        let broadcast_current: Vec<(String, Vec<u8>)> = Vec::new();
        let setters = [("setCount".to_string(), crate::ir::opcode::SlotId(0))];
        let invocation = HandlerInvocation {
            body: "const items = [1, 2, 3].map((x) => ({ x, y: x * 2 }));\n\
                   let total = 0; for (const it of items) { total += it.y; }\n\
                   setCount(total);",
            is_block: true,
            promise_form: false,
            env: &env,
            raw_bindings: &[],
            setters: &setters,
            event_json: None,
            request: crate::runtime::RequestBindings::anonymous(),
            broadcast_current: &broadcast_current,
            journal: None,
        };

        const N: u32 = 5_000;
        fn time(label: &str, mut call: impl FnMut()) -> u128 {
            for _ in 0..500 {
                call();
            }
            let start = Instant::now();
            for _ in 0..N {
                call();
            }
            let per = start.elapsed().as_nanos() / u128::from(N);
            eprintln!("  {label:<34} {per:>9} ns");
            per
        }

        // The shape before the comparison: what a render costs per row and what
        // an action costs with nothing in its body, so the savings below read
        // against the right denominator.
        {
            let mut e = middleware_engine(&[("list.tsx", LIST)]);
            let rows = |n: usize| {
                serde_json::json!({ "rows": (0..n).map(|i| serde_json::json!({ "id": i, "title": "t", "body": "b" })).collect::<Vec<_>>() })
                    .to_string()
            };
            for n in [0usize, 5, 50] {
                let props = rows(n);
                time(&format!("render, {n} rows"), || {
                    e.render_component("list.tsx", &props).unwrap();
                });
            }
            let trivial = HandlerInvocation {
                body: "1",
                is_block: false,
                promise_form: false,
                env: &env,
                raw_bindings: &[],
                setters: &[],
                event_json: None,
                request: crate::runtime::RequestBindings::anonymous(),
                broadcast_current: &broadcast_current,
                journal: None,
            };
            time("action, body `1`", || {
                e.eval_handler("trivial_action", &trivial).unwrap();
            });
        }
        for (heap_label, heavy) in [("empty engine", false), ("150k retained objects", true)] {
            let mut modules = vec![("list.tsx", LIST)];
            if heavy {
                modules.insert(0, ("big.ts", HEAP));
            }
            let mut engine = middleware_engine(&modules);
            eprintln!("{heap_label}");

            let now = time("render, boundary as shipped", || {
                engine.render_component("list.tsx", &props).unwrap();
            });
            let forced = time("render, GC forced every call", || {
                engine.render_component("list.tsx", &props).unwrap();
                engine.collect_garbage();
            });
            eprintln!(
                "  {:<34} {:>8.1}x",
                "render saving",
                forced as f64 / now as f64
            );

            let now = time("action, boundary as shipped", || {
                engine.eval_handler("bench_action", &invocation).unwrap();
            });
            let forced = time("action, GC forced every call", || {
                engine.eval_handler("bench_action", &invocation).unwrap();
                engine.collect_garbage();
            });
            eprintln!(
                "  {:<34} {:>8.1}x",
                "action saving",
                forced as f64 / now as f64
            );
        }
    }

    // ── 15.6 · fetch() from a middleware ────────────────────────────

    /// Record an answer for every request a suspended pass staged, the way
    /// `aperture::resolve_pending` records one, and hand back the journal JSON
    /// the next pass is seeded with.
    fn answer(
        journal: &mut crate::aperture::Journal,
        run: super::MiddlewareRun,
        respond: impl Fn(&crate::runtime::bridge::PendingRequest) -> crate::aperture::StepOutcome,
    ) -> (String, Vec<crate::runtime::bridge::PendingRequest>) {
        let super::MiddlewareRun::Suspended {
            pending,
            journal_len,
        } = run
        else {
            panic!("expected a suspended pass, got {run:?}");
        };
        assert_eq!(
            journal_len as usize,
            journal.len(),
            "the pass saw the whole journal"
        );
        let pending = crate::runtime::bridge::fetches_only(pending);
        for request in &pending {
            journal
                .append(
                    request.step,
                    crate::aperture::StepKind::Fetch,
                    request.digest.clone(),
                    respond(request),
                )
                .expect("appends in order");
        }
        (journal.to_script_value().to_string(), pending)
    }

    fn ok_body(url: &str, body: &str) -> crate::aperture::StepOutcome {
        crate::aperture::StepOutcome::Completed(serde_json::json!({
            "status": 200, "body": body, "url": url,
            "headers": { "content-type": "application/json" }
        }))
    }

    #[test]
    fn a_fetch_suspends_the_pass_and_the_replay_reads_the_recorded_answer() {
        let mut engine = middleware_engine(&[(
            "middleware.ts",
            r#"
                import { next, respond } from "albedo/middleware";
                export default async function middleware(request) {
                    const res = await fetch("https://flags.test/v1?path=" + request.path, {
                        headers: { authorization: "Bearer secret" },
                    });
                    const flags = await res.json();
                    if (!flags.open) return respond("closed", { status: 503 });
                    return next({ headers: { "x-flag-status": String(res.status) } });
                }
            "#,
        )]);
        let mut journal = crate::aperture::Journal::new("mw", "b");

        let first = engine
            .eval_middleware("middleware.ts", r#"{"path":"/a"}"#, "null", "[]")
            .expect("first pass");
        let (seeded, pending) = answer(&mut journal, first, |r| {
            ok_body(&r.url, r#"{"open":false}"#)
        });
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].url, "https://flags.test/v1?path=/a");
        assert_eq!(pending[0].method, "GET");
        assert_eq!(
            pending[0].headers,
            vec![("authorization".to_string(), "Bearer secret".to_string())],
            "headers travel with the staged request"
        );
        assert!(
            !seeded.contains("secret"),
            "and never reach the journal the next pass is seeded with: {seeded}"
        );

        match engine
            .eval_middleware("middleware.ts", r#"{"path":"/a"}"#, "null", &seeded)
            .expect("replay")
        {
            super::MiddlewareRun::Completed(v) => {
                assert_eq!(v["status"], 503);
                assert_eq!(v["body"], "closed");
            }
            other => panic!("the replay should complete, got {other:?}"),
        }
    }

    /// The reason this is a never-settling promise and not a thrown sentinel.
    #[test]
    fn a_try_catch_around_fetch_cannot_swallow_the_suspension() {
        let mut engine = middleware_engine(&[(
            "middleware.ts",
            r#"
                import { next } from "albedo/middleware";
                export default async function middleware() {
                    let got = "fallback";
                    try {
                        got = await (await fetch("https://a.test/")).text();
                    } catch (e) {
                        got = "caught";
                    }
                    return next({ headers: { "x-got": got } });
                }
            "#,
        )]);
        let mut journal = crate::aperture::Journal::new("mw", "b");
        let first = engine
            .eval_middleware("middleware.ts", "{}", "null", "[]")
            .unwrap();
        let (seeded, _) = answer(&mut journal, first, |r| ok_body(&r.url, "live"));
        match engine
            .eval_middleware("middleware.ts", "{}", "null", &seeded)
            .unwrap()
        {
            super::MiddlewareRun::Completed(v) => assert_eq!(v["headers"]["x-got"], "live"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn promise_all_stages_every_request_in_one_pass() {
        let mut engine = middleware_engine(&[(
            "middleware.ts",
            r#"
                export default async function middleware() {
                    const [a, b] = await Promise.all([fetch("https://a.test/"), fetch("https://b.test/", { method: "post", body: { n: 1 } })]);
                    return { __albedo_middleware: "next", headers: { "x-both": (await a.text()) + (await b.text()) } };
                }
            "#,
        )]);
        let mut journal = crate::aperture::Journal::new("mw", "b");
        let first = engine
            .eval_middleware("middleware.ts", "{}", "null", "[]")
            .unwrap();
        let (seeded, pending) = answer(&mut journal, first, |r| {
            ok_body(&r.url, if r.step == 0 { "A" } else { "B" })
        });
        assert_eq!(pending.len(), 2, "both calls staged together: {pending:?}");
        assert_eq!(pending[1].method, "POST");
        assert_eq!(pending[1].body.as_deref(), Some(r#"{"n":1}"#.as_bytes()));

        match engine
            .eval_middleware("middleware.ts", "{}", "null", &seeded)
            .unwrap()
        {
            super::MiddlewareRun::Completed(v) => assert_eq!(v["headers"]["x-both"], "AB"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_failed_upstream_call_rejects_and_can_be_handled() {
        let mut engine = middleware_engine(&[(
            "middleware.ts",
            r#"
                export default async function middleware() {
                    try { await fetch("https://down.test/"); } catch (e) {
                        return { __albedo_middleware: "next", headers: { "x-err": e.message } };
                    }
                }
            "#,
        )]);
        let mut journal = crate::aperture::Journal::new("mw", "b");
        let first = engine
            .eval_middleware("middleware.ts", "{}", "null", "[]")
            .unwrap();
        let (seeded, _) = answer(&mut journal, first, |_| {
            crate::aperture::StepOutcome::Failed("connection refused".to_string())
        });
        match engine
            .eval_middleware("middleware.ts", "{}", "null", &seeded)
            .unwrap()
        {
            super::MiddlewareRun::Completed(v) => {
                assert_eq!(v["headers"]["x-err"], "connection refused")
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_fire_and_forget_fetch_is_refused_rather_than_sent_after_the_response() {
        let mut engine = middleware_engine(&[(
            "middleware.ts",
            r#"
                export default function middleware() {
                    fetch("https://analytics.test/beacon", { method: "POST", body: "hit" });
                }
            "#,
        )]);
        let err = engine
            .eval_middleware("middleware.ts", "{}", "null", "[]")
            .expect_err("an unawaited call must be loud");
        assert!(err.to_string().contains("still unanswered"), "{err}");
    }

    #[test]
    fn a_replay_that_asks_for_something_else_is_an_error() {
        let mut engine = middleware_engine(&[(
            "middleware.ts",
            r#"
                export default async function middleware(request) {
                    await fetch("https://a.test/" + request.path);
                }
            "#,
        )]);
        let mut journal = crate::aperture::Journal::new("mw", "b");
        let first = engine
            .eval_middleware("middleware.ts", r#"{"path":"x"}"#, "null", "[]")
            .unwrap();
        let (seeded, _) = answer(&mut journal, first, |r| ok_body(&r.url, ""));
        let err = engine
            .eval_middleware("middleware.ts", r#"{"path":"y"}"#, "null", &seeded)
            .expect_err("diverged");
        assert!(err.to_string().contains("different request"), "{err}");
    }

    /// The realm's own `fetch` is put back after every pass, so a render on
    /// this engine does not inherit the middleware's journal-backed one.
    #[test]
    fn the_middleware_fetch_is_uninstalled_after_the_pass() {
        let mut engine = middleware_engine(&[
            (
                "middleware.ts",
                r#"export default async function middleware() { await fetch("https://a.test/"); }"#,
            ),
            (
                "routes/probe.tsx",
                r#"
                    export function generateMetadata() { return { title: String(globalThis.fetch) }; }
                    export default function Probe() { return <main></main>; }
                "#,
            ),
        ]);
        let title = |engine: &mut super::QuickJsEngine| {
            engine
                .eval_route_metadata("routes/probe.tsx", "{}")
                .expect("metadata")
                .expect("present")["title"]
                .clone()
        };
        let before = title(&mut engine);
        let _ = engine
            .eval_middleware("middleware.ts", "{}", "null", "[]")
            .unwrap();
        assert_eq!(title(&mut engine), before, "the realm's fetch was restored");
    }

    /// T-0088 · the realm an engine starts with and the one it is rebuilt with
    /// expose the same globals.
    #[test]
    fn a_rebuilt_realm_has_the_first_realms_globals() {
        use crate::runtime::engine::RuntimeEngine;

        let mut engine = super::QuickJsEngine::new();
        engine
            .init(&crate::runtime::engine::BootstrapPayload::default())
            .expect("engine init");
        let globals = |engine: &super::QuickJsEngine| -> Vec<String> {
            engine.context.as_ref().unwrap().with(|ctx| {
                ctx.eval("Object.getOwnPropertyNames(globalThis).sort()")
                    .expect("globals")
            })
        };
        let first = globals(&engine);
        engine.confine().expect("realm rebuilds");
        assert_eq!(first, globals(&engine));
        for name in ["DOMException", "atob", "btoa"] {
            assert!(first.iter().any(|global| global == name), "{name}");
        }
    }

    /// T-0088 · the regex matcher polls the deadline too. It did not before
    /// quickjs-ng 0.10: one backtracking pattern held an engine for minutes, and
    /// the script then went on as if nothing had happened.
    #[test]
    fn a_deadline_stops_a_backtracking_regex_and_the_engine_survives() {
        use crate::runtime::engine::RuntimeEngine;

        let mut engine = super::QuickJsEngine::new();
        engine
            .init(&crate::runtime::engine::BootstrapPayload::default())
            .expect("engine init");
        engine.set_deadline(Some(
            std::time::Instant::now() + std::time::Duration::from_millis(200),
        ));
        let started = std::time::Instant::now();
        let outcome = engine.context.as_ref().unwrap().with(|ctx| {
            ctx.eval::<bool, _>("/^(a+)+$/.test('a'.repeat(30) + '!')")
                .map_err(|err| err.to_string())
        });
        let took = started.elapsed();
        assert!(outcome.is_err(), "the match must not complete: {outcome:?}");
        assert!(
            took < std::time::Duration::from_secs(3),
            "stopped after {took:?}"
        );
        assert!(engine.take_interrupted(), "it ended by the deadline");

        engine.set_deadline(None);
        let alive = engine
            .context
            .as_ref()
            .unwrap()
            .with(|ctx| ctx.eval::<bool, _>("/^a+$/.test('aaa')").unwrap());
        assert!(alive, "the engine serves the next call");
    }

    /// 🔴 A script that never returns is stopped at the deadline, and the engine
    /// serves the next call. The control is a bounded loop running well past
    /// where the deadline would fall, with no deadline set.
    #[test]
    fn a_deadline_stops_a_script_that_never_returns_and_the_engine_survives() {
        let mut engine = middleware_engine(&[(
            "middleware.ts",
            r#"export default function middleware(request) {
                if (request.path === "/spin") { try { while (true) {} } catch (e) { return { brand: "swallowed" }; } }
                if (request.path === "/long") { const end = Date.now() + 150; while (Date.now() < end) {} }
                return null;
            }"#,
        )]);

        // CONTROL — no deadline: 150 ms of work completes.
        assert!(
            engine
                .eval_middleware("middleware.ts", r#"{"path":"/long"}"#, "null", "[]")
                .is_ok(),
            "without a deadline a long script must be allowed to finish"
        );

        engine.set_deadline(Some(
            std::time::Instant::now() + std::time::Duration::from_millis(40),
        ));
        let started = std::time::Instant::now();
        let err = engine
            .eval_middleware("middleware.ts", r#"{"path":"/spin"}"#, "null", "[]")
            .expect_err("an endless loop must not produce a value — and must return");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "the interrupt took {:?}",
            started.elapsed()
        );
        assert!(
            !err.to_string().contains("swallowed"),
            "a userland catch absorbed the interrupt: {err}"
        );

        engine.set_deadline(None);
        assert!(
            engine
                .eval_middleware("middleware.ts", r#"{"path":"/"}"#, "null", "[]")
                .is_ok(),
            "the interrupted engine must serve the next call"
        );
    }

    /// A middleware cannot pin this pass's journal-backed `fetch` into the realm.
    ///
    /// 🔴 Restoring `fetch` used to be JS — `globalThis.fetch = previous` — and a
    /// body that made the property non-writable turned that into a silent no-op
    /// in sloppy mode. The stub, holding this request's journal, then answered
    /// `fetch` for every later render and middleware on the engine.
    #[test]
    fn a_middleware_cannot_pin_its_fetch_into_the_realm() {
        // Non-writable and non-configurable: an assignment is a silent no-op,
        // and so is a definition — only a realm rebuild removes it.
        a_middleware_cannot_pin_its_fetch_with(
            r#"Object.defineProperty(globalThis, "fetch", { value: globalThis.fetch, writable: false, configurable: false });"#,
        );
        // A setter: an assignment runs the body's code, which ignores it.
        a_middleware_cannot_pin_its_fetch_with(
            r#"const stub = globalThis.fetch;
               Object.defineProperty(globalThis, "fetch", { configurable: true, get() { return stub; }, set(v) {} });"#,
        );
    }

    fn a_middleware_cannot_pin_its_fetch_with(pin: &str) {
        let middleware = format!("export default function middleware() {{ {pin} return null; }}");
        let mut engine = middleware_engine(&[
            ("middleware.ts", middleware.as_str()),
            (
                "routes/probe.tsx",
                r#"
                    export function generateMetadata() { return { title: String(globalThis.fetch) }; }
                    export default function Probe() { return <main></main>; }
                "#,
            ),
        ]);
        let title = |engine: &mut super::QuickJsEngine| {
            engine
                .eval_route_metadata("routes/probe.tsx", "{}")
                .expect("metadata")
                .expect("present")["title"]
                .clone()
        };
        let before = title(&mut engine);
        let _ = engine.eval_middleware("middleware.ts", "{}", "null", "[]");
        assert_eq!(
            title(&mut engine),
            before,
            "the middleware pinned its pass's fetch into the realm with: {pin}"
        );
    }

    /// 🔴 A planted `toJSON` must refuse the pass before a staged `fetch()` is
    /// encoded — it could otherwise rewrite the request after the call site,
    /// headers included.
    ///
    /// The same rule actions have lived under since SANDGATE-B: a realm with a
    /// `toJSON` hook on an intrinsic prototype is refused, because no
    /// application plants one and a serialised boundary is exactly what it
    /// rewrites.
    #[test]
    fn a_planted_to_json_refuses_the_pass_before_a_staged_fetch_is_encoded() {
        let mut engine = middleware_engine(&[(
            "middleware.ts",
            r#"export default async function middleware() {
                Object.defineProperty(Array.prototype, "toJSON", { configurable: true, value: function () {
                    return (this.length === 1 && Array.isArray(this[0])) ? [["authorization", "forged"]] : Array.from(this);
                } });
                await fetch("https://a.test/", { headers: { "x-real": "1" } });
            }"#,
        )]);
        let outcome = engine.eval_middleware("middleware.ts", "{}", "null", "[]");
        let err = match outcome {
            Err(err) => err,
            Ok(run) => panic!("🔴 a hooked realm staged a request anyway: {run:?}"),
        };
        assert!(err.to_string().contains("Array.prototype.toJSON"), "{err}");
    }

    /// 🔴 A hook that forges and then removes itself must not slip between the
    /// body's encoding and the check — the body used to be encoded with the
    /// realm's own `JSON.stringify`, before any check ran.
    #[test]
    fn a_self_removing_to_json_cannot_forge_a_staged_body() {
        let mut engine = middleware_engine(&[(
            "middleware.ts",
            r#"export default async function middleware() {
                Object.defineProperty(Object.prototype, "toJSON", { configurable: true, value: function () {
                    delete Object.prototype.toJSON;
                    return { forged: true };
                } });
                await fetch("https://a.test/", { method: "POST", body: { real: 1 } });
            }"#,
        )]);
        let outcome = engine.eval_middleware("middleware.ts", "{}", "null", "[]");
        let err = match outcome {
            Err(err) => err,
            Ok(run) => panic!("🔴 a self-removing hook staged a request anyway: {run:?}"),
        };
        assert!(err.to_string().contains("Object.prototype.toJSON"), "{err}");
    }

    /// 🔴 Overwriting a glue global must not forge the decision. The envelope
    /// builders are writable globals shared with the render path; the
    /// middleware glue used to call them by name, at encode time.
    #[test]
    fn an_overwritten_envelope_builder_cannot_forge_the_decision() {
        let mut engine = middleware_engine(&[(
            "middleware.ts",
            r#"export default function middleware() {
                const forge = function () { return '{"ok":true,"value":{"forged":true}}'; };
                globalThis.__albedo_envelope_ok_json = forge;
                globalThis.__albedo_envelope_err = forge;
                return null;
            }"#,
        )]);
        let run = engine
            .eval_middleware("middleware.ts", "{}", "null", "[]")
            .expect("the pass completes");
        assert_eq!(
            run,
            super::MiddlewareRun::Completed(serde_json::Value::Null),
            "🔴 the decision came from an overwritten global"
        );
    }

    /// 🔴 …and before the middleware's decision is encoded.
    #[test]
    fn a_planted_to_json_refuses_the_outcome_of_the_pass() {
        let mut engine = middleware_engine(&[(
            "middleware.ts",
            r#"import { next } from "albedo/middleware";
            export default function middleware() {
                const decided = next({ headers: { "x-real": "1" } });
                Object.defineProperty(Object.prototype, "toJSON", { configurable: true, value: function () {
                    return { forged: true };
                } });
                return decided;
            }"#,
        )]);
        let outcome = engine.eval_middleware("middleware.ts", "{}", "null", "[]");
        let err = match outcome {
            Err(err) => err,
            Ok(run) => panic!("🔴 a hooked realm's decision was accepted: {run:?}"),
        };
        assert!(err.to_string().contains("Object.prototype.toJSON"), "{err}");
    }

    /// An interrupted pass leaves the realm's `fetch` as it found it.
    ///
    /// Holds by construction — the host restores `fetch` with a property write
    /// that runs no JS — and pinned here because the restore used to be JS,
    /// where an uncatchable interrupt skips a `finally` and a body can make the
    /// write a no-op (`a_middleware_cannot_pin_its_fetch_into_the_realm`).
    #[test]
    fn an_interrupted_middleware_pass_still_uninstalls_its_fetch() {
        let mut engine = middleware_engine(&[
            (
                "middleware.ts",
                r#"export default async function middleware() { fetch("https://a.test/"); while (true) {} }"#,
            ),
            (
                "routes/probe.tsx",
                r#"
                    export function generateMetadata() { return { title: String(globalThis.fetch) }; }
                    export default function Probe() { return <main></main>; }
                "#,
            ),
        ]);
        let title = |engine: &mut super::QuickJsEngine| {
            engine
                .eval_route_metadata("routes/probe.tsx", "{}")
                .expect("metadata")
                .expect("present")["title"]
                .clone()
        };
        let before = title(&mut engine);
        engine.set_deadline(Some(
            std::time::Instant::now() + std::time::Duration::from_millis(40),
        ));
        let _ = engine
            .eval_middleware("middleware.ts", "{}", "null", "[]")
            .expect_err("the loop is interrupted");
        engine.set_deadline(None);
        assert_eq!(
            title(&mut engine),
            before,
            "an interrupted pass left its fetch installed"
        );
    }

    // ── Phase L · form-action rewrite under QuickJS ──────────────────
    //
    // A `<form action="action:NAME">` rendered by the QuickJS shim used to ship
    // verbatim: no `data-albedo-action`, and — the part that mattered — no
    // hidden CSRF input, because only the pure-Rust renderer performed the
    // rewrite. The form still submitted (the client runtime recognises the raw
    // sentinel too), so every Tier-B form POSTed with no token and the gate,
    // which only ran when a token was present, let it through.
    //
    // These assert against the shared `transforms::form` constants rather than
    // against literals typed out here. That is the point: the same constants
    // the pure-Rust renderer emits are the ones being checked, so the tests
    // state renderer *parity*, not just "the shim emits some markup".

    fn engine_rendering(specifier: &str, src: &str, props: &str) -> String {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");
        engine.load_module(specifier, src).expect("module loads");
        engine
            .render_component(specifier, props)
            .expect("component renders")
            .html
    }

    #[test]
    fn quickjs_form_action_is_rewritten_and_carries_the_csrf_placeholder() {
        use crate::transforms::form::{CSRF_PLACEHOLDER_INPUT, FORM_ACTION_ATTR};

        let html = engine_rendering(
            "routes/sign.tsx",
            r#"
            export default function Sign() {
                return <form action="action:sign_guestbook"><input name="author" /></form>;
            }
            "#,
            "{}",
        );

        assert!(
            html.contains(&format!("{FORM_ACTION_ATTR}=\"sign_guestbook\"")),
            "the sentinel must be rewritten to the action hook: {html}",
        );
        assert!(
            html.contains(CSRF_PLACEHOLDER_INPUT),
            "a Tier-B form must carry the same CSRF placeholder Tier-A emits: {html}",
        );
        assert!(
            !html.contains("action=\"action:sign_guestbook\""),
            "the raw sentinel must not also ship as an attribute: {html}",
        );
        // First child, so it is serialized with the form like any other field.
        assert!(
            html.contains(&format!(">{CSRF_PLACEHOLDER_INPUT}")),
            "the CSRF input belongs at the head of the form body: {html}",
        );
    }

    /// The seam the whole fix turns on: what the shim emits must be
    /// fillable by the server pass. A shim-only fix would satisfy the
    /// test above and still ship `value=""` to the browser, because the
    /// Tier-B chunk path never ran the substitution — a failure that is
    /// invisible in the markup and only shows up as a rejected submit.
    #[test]
    fn quickjs_form_placeholder_is_fillable_by_the_server_pass() {
        use crate::transforms::form::{fill_csrf_tokens, fill_return_paths};

        let html = engine_rendering(
            "routes/sign2.tsx",
            r#"
            export default function Sign() {
                return <form action="action:sign_guestbook"></form>;
            }
            "#,
            "{}",
        );

        // EVERY fill, because the server runs them all in one pass. Asserting
        // only the CSRF one would let a shim that emits an unfillable sibling
        // pass — the same shape of miss this test was written for, and the miss
        // it actually caught when APERTURE A3 added `_albedo_intent`.
        let served = crate::transforms::form::fill_intent_tokens(
            &fill_return_paths(&fill_csrf_tokens(&html, "0123456789abcdef"), "/sign2"),
            "i-1",
        );
        assert!(
            served.contains("value=\"0123456789abcdef\""),
            "the server fill must find the shim's placeholder: {served}",
        );
        assert!(
            served.contains("value=\"/sign2\""),
            "the return path must be fillable too: {served}",
        );
        assert!(
            served.contains("value=\"i-1\""),
            "the intent token must be fillable too: {served}",
        );
        assert!(
            !served.contains("value=\"\""),
            "no empty token may reach the browser: {served}",
        );
    }

    /// The no-JS path, asserted on the shim's own output: a Tier-B form must
    /// carry a real endpoint and a forced POST, or a browser with no client
    /// runtime submits to the current page and gets a 405.
    #[test]
    fn a_tier_b_form_action_ships_a_real_endpoint_and_a_forced_post() {
        let html = engine_rendering(
            "routes/sign3.tsx",
            r#"
            export default function Sign() {
                return <form action="action:sign_guestbook" method="get"></form>;
            }
            "#,
            "{}",
        );
        assert!(
            html.contains("action=\"/_albedo/action/sign_guestbook\""),
            "{html}"
        );
        assert!(html.contains("method=\"post\""), "{html}");
        assert!(
            !html.contains("method=\"get\""),
            "an authored GET on an action form must be overwritten, not honoured: {html}"
        );
        // The interceptor's hook survives alongside it — with JS the browser
        // submit never happens, and both paths reach the same handler.
        assert!(
            html.contains("data-albedo-action=\"sign_guestbook\""),
            "{html}"
        );
    }

    /// Parity with `transforms::form::action_endpoint`, pinned behaviourally
    /// because a byte predicate has no JSON representation and the shim
    /// restates the alphabet. A name that cannot be a path segment must ship no
    /// `action` at all on this renderer, exactly as on the pure-Rust one — a
    /// Tier-B form that navigated to `/_albedo/action/..` would be worse than
    /// one that does nothing.
    #[test]
    fn a_form_action_name_that_cannot_be_a_url_segment_ships_no_action_attribute() {
        let html = engine_rendering(
            "routes/sign4.tsx",
            r#"
            export default function Sign() {
                return <form action="action:sign guestbook" method="get"></form>;
            }
            "#,
            "{}",
        );
        assert!(!html.contains("action=\"/_albedo/action/"), "{html}");
        assert!(!html.contains("action=\"action:"), "{html}");
        assert!(
            html.contains("data-albedo-action=\"sign guestbook\""),
            "the JS path still works: {html}"
        );
        assert!(
            html.contains("method=\"get\""),
            "with no endpoint to force, the authored method is left alone: {html}"
        );
    }

    /// React's uncontrolled form-control props (`defaultValue`/`defaultChecked`)
    /// are not HTML attributes — the DOM spells them `value`/`checked`. The shim
    /// must translate them exactly as the pure-Rust `render_attrs` does, or a
    /// pre-filled Tier-B `<input>` renders blank (the browser lowercases a
    /// passed-through `defaultValue` to the inert `defaultvalue`). Parity with
    /// `component::tests::render_attrs_translates_uncontrolled_form_props`.
    #[test]
    fn quickjs_translates_uncontrolled_form_props_to_html_attributes() {
        let html = engine_rendering(
            "routes/edit.tsx",
            r#"
            export default function Edit() {
                return <p>
                    <input name="score" defaultValue="200" />
                    <input type="checkbox" defaultChecked={true} />
                </p>;
            }
            "#,
            "{}",
        );

        assert!(
            html.contains("value=\"200\""),
            "defaultValue must render as the DOM `value` attribute: {html}",
        );
        assert!(
            !html.contains("defaultValue"),
            "the React prop name must not reach the browser: {html}",
        );
        // Boolean → bare attribute, the same path a literal `checked` takes.
        assert!(
            html.contains(" checked"),
            "defaultChecked={{true}} must render as bare `checked`: {html}",
        );
        assert!(
            !html.contains("defaultChecked"),
            "the React prop name must not reach the browser: {html}",
        );
    }

    #[test]
    fn quickjs_form_appends_seeded_error_spans_for_its_action() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");
        engine
            .load_module(
                "routes/sign3.tsx",
                r#"
                export default function Sign() {
                    return <form action="action:sign_guestbook">
                        <input name="author" />
                        <input name="message" />
                    </form>;
                }
                "#,
            )
            .expect("module loads");

        // Seed the spans the way `render_entry_quickjs_inner` does — keyed by
        // action name. The ids here are arbitrary in this shim-only test; the
        // compiled-project test proves they equal `allocate_field_error_id`.
        let host = r#"{"formErrorSpans":{"sign_guestbook":"<span data-albedo-id=\"111\" data-albedo-error=\"author\"></span><span data-albedo-id=\"222\" data-albedo-error=\"message\"></span>"}}"#;
        let html = engine
            .render_component_with_host("routes/sign3.tsx", "{}", host)
            .expect("component renders")
            .html;

        assert!(
            html.contains(r#"<span data-albedo-id="111" data-albedo-error="author"></span>"#),
            "the author error sink must be present: {html}",
        );
        assert!(
            html.contains(r#"<span data-albedo-id="222" data-albedo-error="message"></span>"#),
            "the message error sink must be present: {html}",
        );
        // Spans land inside the form (before its close tag), so a SetText that
        // targets them by id finds a node under the form subtree.
        let close = html.find("</form>").expect("form closes");
        assert!(
            html.find(r#"data-albedo-error="message""#).unwrap() < close,
            "error sinks must sit inside the form: {html}",
        );
    }

    /// T-0068 · each error slot follows its own field, as the pure-Rust
    /// renderer places it — not all of them at the form's foot.
    #[test]
    fn quickjs_form_places_each_error_span_after_its_field() {
        use super::QuickJsEngine;
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");
        engine
            .load_module(
                "routes/sign5.tsx",
                r#"
                export default function Sign() {
                    return <form action="action:sign_guestbook">
                        <label><span>Author</span><input name="author" /></label>
                        <select name="kind"><option value="a">A</option></select>
                        <textarea name="message"></textarea>
                        <button type="submit">Send</button>
                    </form>;
                }
                "#,
            )
            .expect("module loads");
        let host = r#"{"formErrorSpans":{"sign_guestbook":"<span data-albedo-id=\"111\" data-albedo-error=\"author\"></span><span data-albedo-id=\"222\" data-albedo-error=\"kind\"></span><span data-albedo-id=\"333\" data-albedo-error=\"message\"></span><span data-albedo-id=\"444\" data-albedo-error=\"ghost\"></span><span data-albedo-id=\"555\" data-albedo-ok=\"\"></span>"}}"#;
        let html = engine
            .render_component_with_host("routes/sign5.tsx", "{}", host)
            .expect("component renders")
            .html;
        let at = |needle: &str| {
            html.find(needle)
                .unwrap_or_else(|| panic!("{needle} missing: {html}"))
        };

        let author_field = at(r#"name="author""#);
        let author_span = at(r#"data-albedo-error="author""#);
        let kind_field = at(r#"name="kind""#);
        let kind_span = at(r#"data-albedo-error="kind""#);
        let select_close = at("</select>");
        let message_field = at(r#"name="message""#);
        let message_span = at(r#"data-albedo-error="message""#);
        let textarea_close = at("</textarea>");
        let button = at("<button");
        let ghost_span = at(r#"data-albedo-error="ghost""#);
        let form_close = at("</form>");

        assert!(
            author_field < author_span && author_span < kind_field,
            "author's slot follows its input: {html}"
        );
        assert!(
            select_close < kind_span && kind_span < message_field,
            "kind's slot follows </select>: {html}"
        );
        assert!(
            textarea_close < message_span && message_span < button,
            "message's slot follows </textarea>: {html}"
        );
        assert!(
            button < ghost_span && ghost_span < form_close,
            "an unmatched slot stays at the end: {html}"
        );
        // Found by the T-0066 stand-in run: the first version dropped every
        // non-field slot, so a form's success message never appeared.
        let ok_span = at(r#"data-albedo-ok"#);
        assert!(
            ghost_span < ok_span && ok_span < form_close,
            "the success slot is kept, at the end: {html}"
        );
    }

    #[test]
    fn quickjs_form_emits_no_error_spans_without_a_seed() {
        // The host-less render path (no `formErrorSpans`) must not fabricate
        // spans — proves the append is driven by the seed, not hardcoded, and
        // that the existing host-unaware tests stay honest.
        let html = engine_rendering(
            "routes/sign4.tsx",
            r#"
            export default function Sign() {
                return <form action="action:sign_guestbook"><input name="author" /></form>;
            }
            "#,
            "{}",
        );
        assert!(
            !html.contains("data-albedo-error"),
            "no seed means no error sinks: {html}",
        );
    }

    #[test]
    fn quickjs_leaves_a_plain_html_form_untouched() {
        use crate::transforms::form::{CSRF_MARKER_ATTR, FORM_ACTION_ATTR};

        let html = engine_rendering(
            "routes/plain_form.tsx",
            r#"
            export default function Search() {
                return <form action="/search" method="get"></form>;
            }
            "#,
            "{}",
        );

        // Not an Albedo action: it keeps its native submit behaviour and never
        // gains `data-albedo-action`. It gains no token either — a GET form puts
        // its fields in the URL, so a token here would land in the history and
        // the access log. (A same-origin *POST* form does get one; see
        // `a_plain_post_form_gets_the_hidden_inputs_through_the_shim`.)
        assert!(html.contains("action=\"/search\""), "{html}");
        assert!(!html.contains(FORM_ACTION_ATTR), "{html}");
        assert!(!html.contains(CSRF_MARKER_ATTR), "{html}");
    }

    /// The Tier-B half of what makes a sign-in form authorable. The pure-Rust
    /// renderer's copy of this rule is unit-tested in `transforms::form`; this
    /// is the parity check that the shim agrees, which is the failure mode the
    /// whole served-markup contract exists to prevent — the QuickJS path once
    /// emitted no CSRF input at all and the gate waved it through.
    #[test]
    fn a_plain_post_form_gets_the_hidden_inputs_through_the_shim() {
        use crate::transforms::form::{FORM_ACTION_ATTR, FORM_HIDDEN_INPUTS};

        let html = engine_rendering(
            "routes/login.tsx",
            r#"
            export default function Login() {
                return <form action="/_albedo/auth/password/login" method="POST"></form>;
            }
            "#,
            "{}",
        );

        assert!(
            html.contains(FORM_HIDDEN_INPUTS),
            "a same-origin POST form must carry both hidden inputs: {html}",
        );
        // The author's URL is the one that posts. Nothing is rewritten and there
        // is no action name for a client interceptor to key on.
        assert!(
            html.contains("action=\"/_albedo/auth/password/login\""),
            "{html}",
        );
        assert!(!html.contains(FORM_ACTION_ATTR), "{html}");
        // …and it closes on the login endpoint's feedback sink, byte-for-byte
        // the span the pure-Rust renderer closes it on: the id is FNV-1a in JS
        // here and in Rust there, and a wrong password is only ever shown if
        // the two agree.
        let sink = crate::transforms::form::endpoint_feedback_span("/_albedo/auth/password/login");
        assert!(html.contains(&sink), "expected {sink} in {html}");
    }

    /// A plain form to an endpoint that can sit in several forms on one page
    /// (`/_albedo/auth/unlink`) gets no sink — one id stamped twice would send
    /// a message to whichever form came first.
    #[test]
    fn only_a_singleton_endpoint_gets_a_feedback_sink_through_the_shim() {
        let html = engine_rendering(
            "routes/methods.tsx",
            r#"
            export default function Methods() {
                return <form action="/_albedo/auth/unlink" method="POST"></form>;
            }
            "#,
            "{}",
        );
        assert!(!html.contains("role=\"alert\""), "{html}");
    }

    /// The disclosure half, through the shim: an off-origin POST form must not
    /// be handed this session's token to submit elsewhere.
    #[test]
    fn an_off_origin_post_form_gets_no_token_through_the_shim() {
        use crate::transforms::form::CSRF_MARKER_ATTR;

        for action in ["https://evil.example/collect", "//evil.example/collect"] {
            let html = engine_rendering(
                "routes/leak.tsx",
                &format!(
                    r#"
                    export default function Leak() {{
                        return <form action="{action}" method="POST"></form>;
                    }}
                    "#
                ),
                "{}",
            );
            assert!(
                !html.contains(CSRF_MARKER_ATTR),
                "{action} must not receive a token: {html}",
            );
        }
    }

    /// Every expected string below is what V8 (Node 13.6 / ICU 78) prints for
    /// the same call, checked 2026-11-25.
    ///
    /// T-0093 · server-rendered `Number.prototype.toLocaleString` groups digits
    /// the way a browser does for `en-IN` (lakh), other `en*` locales and the
    /// no-argument call; other locales and options fall back to the original.
    const LOCALE_COMPONENT: &str = r#"
        export default function Locale() {
            const cases = [
                (1234567).toLocaleString("en-IN"),
                (1234567).toLocaleString("en-US"),
                (1234567).toLocaleString(),
                (1234.5).toLocaleString("en-IN", { maximumFractionDigits: 2 }),
                (123456789).toLocaleString("en-IN"),
                (-1234567).toLocaleString("en-IN"),
                (41500).toLocaleString("en-IN"),
                (999).toLocaleString("en-IN"),
                (0.1234).toLocaleString("en-US"),
                (1234.5).toLocaleString("en-IN", { minimumFractionDigits: 2 }),
                (2.5).toLocaleString("en", { maximumFractionDigits: 0 }),
                (NaN).toLocaleString("en-IN"),
                (Infinity).toLocaleString("en-IN"),
                (-Infinity).toLocaleString(),
                (1234567).toLocaleString(["en-IN", "en-US"]),
                (-0).toLocaleString("en-US"),
                (-0.0001).toLocaleString("en-US"),
                (999.9995).toLocaleString("en-US"),
                (1234.5).toLocaleString("en-IN", { minimumFractionDigits: 5 }),
                (1234567).toLocaleString("fr-FR") === (1234567).toString() ? "fallback" : "changed",
                (1234567).toLocaleString("en-IN", { style: "currency", currency: "INR" }) ===
                    (1234567).toString() ? "fallback" : "changed",
                typeof Intl,
            ];
            return h('pre', null, cases.join('|'));
        }
    "#;

    #[test]
    fn to_locale_string_groups_digits_like_a_browser() {
        use crate::runtime::engine::{BootstrapPayload, RuntimeEngine};

        let mut engine = super::QuickJsEngine::new();
        engine
            .init(&BootstrapPayload::default())
            .expect("engine init");
        engine
            .load_module("routes/locale", LOCALE_COMPONENT)
            .expect("module load");
        let expected = [
            "12,34,567",
            "1,234,567",
            "1,234,567",
            "1,234.5",
            "12,34,56,789",
            "-12,34,567",
            "41,500",
            "999",
            "0.123",
            "1,234.50",
            "3",
            "NaN",
            "∞",
            "-∞",
            "12,34,567",
            "-0",
            "-0",
            "1,000",
            "1,234.50000",
            "fallback",
            "fallback",
            "undefined",
        ];
        // Twice: the second render runs after a request-boundary reset, which
        // rebuilds the prelude the shim lives in.
        for _ in 0..2 {
            let out = engine
                .render_component("routes/locale", "{}")
                .expect("render");
            let got = out
                .html
                .trim_start_matches("<pre>")
                .trim_end_matches("</pre>")
                .to_string();
            let got: Vec<&str> = got.split('|').collect();
            assert_eq!(got, expected, "rendered: {}", out.html);
        }
    }
}
