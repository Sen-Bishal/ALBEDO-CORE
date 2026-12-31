use async_trait::async_trait;
use dom_render_compiler::auth::PrincipalId;
use dom_render_compiler::ir::opcode::{Instruction, StableId};
use dom_render_compiler::manifest::holes::{hand_markup, place_markup};
use dom_render_compiler::manifest::schema::{DataDep, DataSource, SourceTopicSpec, TierBNode};
use dom_render_compiler::runtime::quickjs_engine::{MetadataRun, RenderRun};
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error("dynamic prop '{key}' is missing from request context")]
    MissingDynamicProp { key: String },
    #[error("failed to merge dynamic prop '{key}': static props must be a JSON object")]
    StaticPropsNotObject { key: String },
    /// A registered render fn failed. `diagnostic` is the full developer
    /// chain (component path, engine wrapping) shown in logs / the dev
    /// overlay via `Display`; `thrown_message` is the raw text the component
    /// threw, which is all a reader-facing `error.tsx` boundary should see
    /// (never the path or the wrapping). Keep them distinct so the boundary
    /// reads structured data instead of parsing the diagnostic string.
    #[error("render registry failed for '{render_fn}': {diagnostic}")]
    RegistryFailure {
        render_fn: String,
        thrown_message: String,
        diagnostic: String,
    },
    #[error("data fetch failed for '{key}': {message}")]
    DataFetchFailure { key: String, message: String },
}

impl RenderError {
    /// The reader-facing message for an `error.tsx` boundary: the original
    /// thrown text only — never the wrapped diagnostic chain or a filesystem
    /// path. Logs and the dev overlay use `Display` (the full chain) instead.
    pub fn user_message(&self) -> String {
        match self {
            Self::RegistryFailure { thrown_message, .. } => thrown_message.clone(),
            Self::DataFetchFailure { message, .. } => message.clone(),
            Self::MissingDynamicProp { .. } | Self::StaticPropsNotObject { .. } => self.to_string(),
        }
    }
}

/// Plain `Send` carrier for a component render failure crossing the engine's
/// dedicated thread. The closure handed to `with_engine` must be
/// `Send + 'static`, so the engine's `RuntimeError` cannot cross — but a flat
/// `String` would lose the thrown/diagnostic distinction. This struct keeps
/// both as data: `thrown_message` (reader-facing) and `diagnostic` (logs).
#[derive(Debug, Clone)]
struct ComponentRenderFailure {
    thrown_message: String,
    diagnostic: String,
}

#[derive(Debug, Clone, Default)]
pub struct RequestContext {
    pub path: String,
    pub params: HashMap<String, String>,
    /// What follows `?` in the address, as it was sent.
    pub query: String,
    pub headers: HashMap<String, String>,
    pub cookies: HashMap<String, String>,
    /// AUTH item 5 · the request's authenticated principal, or `None` for
    /// anonymous.
    ///
    /// It sits beside `params` because it answers the same kind of question —
    /// *what does this request know?* — and because both feed the same resolver.
    /// `cookies` already carries the raw session cookie; this is what the
    /// dispatcher turned it into, and components and topic resolution must never
    /// re-derive identity from the cookie themselves.
    pub principal: Option<PrincipalId>,
    /// What a component reads as `user` —
    /// [`Principal::user_value`](dom_render_compiler::auth::Principal::user_value),
    /// computed once at dispatch from the same resolution as [`Self::principal`].
    /// `None` on a context built without one; see [`Self::resolve`].
    pub user: Option<Value>,
    /// What `cookies` and `accessToken()` answer while this request renders.
    pub scope: dom_render_compiler::runtime::request_scope::RequestScope,
    /// What this request's `fetch()` calls are charged to. `None` admits every
    /// call: only a render nobody dispatched has none.
    pub outbound: Option<crate::shutter::OutboundBudget>,
}

impl RequestContext {
    /// The address's query string as a page receives it.
    #[must_use]
    pub fn query_value(&self) -> Value {
        let mut map = serde_json::Map::new();
        for (name, value) in url::form_urlencoded::parse(self.query.as_bytes()) {
            map.entry(name)
                .or_insert_with(|| Value::String(value.into_owned()));
        }
        Value::Object(map)
    }

    pub fn resolve(&self, key: &str) -> Result<Value, RenderError> {
        // AUTH § 3 · `user` in component scope. An anonymous request resolves to
        // `null` rather than to an absent prop, so `user?.id` is the honest
        // spelling and a component cannot accidentally read a stale binding.
        if key == "user" {
            return Ok(match (&self.user, &self.principal) {
                (Some(user), _) => user.clone(),
                // A context that carries only the id — a test, an older caller —
                // still answers in the one shape, with the profile unknown.
                (None, Some(id)) => {
                    dom_render_compiler::auth::Principal::new(id.clone(), "").user_value()
                }
                (None, None) => Value::Null,
            });
        }

        // Dynamic `[slug]` routes request the whole parsed route-params map as a
        // single `params` object prop. Assemble it here so a component authored
        // as `async function Page({ params })` receives `{ slug: "..." }`.
        if key == "params" {
            let map = self
                .params
                .iter()
                .map(|(name, value)| (name.clone(), Value::String(value.clone())))
                .collect::<serde_json::Map<String, Value>>();
            return Ok(Value::Object(map));
        }

        // One value per name, the first one sent, as with cookies.
        if key == "query" {
            return Ok(self.query_value());
        }

        if let Some(value) = self.params.get(key) {
            return Ok(Value::String(value.clone()));
        }

        if key == "path" {
            return Ok(Value::String(self.path.clone()));
        }

        if let Some(header) = key.strip_prefix("header:") {
            if let Some(value) = self.headers.get(header) {
                return Ok(Value::String(value.clone()));
            }
        }

        if let Some(cookie) = key.strip_prefix("cookie:") {
            if let Some(value) = self.cookies.get(cookie) {
                return Ok(Value::String(value.clone()));
            }
        }

        Err(RenderError::MissingDynamicProp {
            key: key.to_string(),
        })
    }
}

#[async_trait]
pub trait TierBRenderRegistry: Send + Sync {
    async fn call(
        &self,
        render_fn: &str,
        props: &Value,
        data: &HashMap<String, Value>,
    ) -> Result<String, RenderError>;

    /// [`Self::call`] with the request it renders for. What a page
    /// may ask about the request comes from here, never from authored props. The
    /// default ignores it.
    async fn call_with_context(
        &self,
        render_fn: &str,
        props: &Value,
        data: &HashMap<String, Value>,
        _ctx: &RequestContext,
    ) -> Result<String, RenderError> {
        self.call(render_fn, props, data).await
    }

    /// Render an island with what it reads live on this request. Returns
    /// the markup and the live data it was drawn from, as JSON — the second
    /// whether or not the first succeeded, since the browser draws what a
    /// server could not.
    async fn call_live(
        &self,
        render_fn: &str,
        props: &Value,
        _reads: &IslandReads,
        _ctx: &RequestContext,
    ) -> (Result<String, RenderError>, String) {
        (
            self.call(render_fn, props, &HashMap::new()).await,
            dom_render_compiler::runtime::quickjs_engine::NO_LIVE_DATA.to_string(),
        )
    }

    /// Gate 2 · B slice 3 — evaluate a route's `generateMetadata(props)` export
    /// to its raw metadata object (the Next.js `Metadata` shape). `key` is the
    /// boot-plan key the route's metadata module was registered under. Returns
    /// `Ok(None)` when the route declares no `generateMetadata` (the default for
    /// registries without a real engine pool, so non-pooled paths are unchanged).
    async fn call_metadata(
        &self,
        _key: &str,
        _props: &Value,
        _ctx: &RequestContext,
    ) -> Result<Option<Value>, RenderError> {
        Ok(None)
    }

    /// How long `render_fn` may take, where its node allows `node_ms`. A page
    /// that calls out waits on somebody else's server and is given longer.
    fn time_allowed(&self, _render_fn: &str, node_ms: u64) -> u64 {
        node_ms
    }
}

/// What a route's islands read live, and the columns its pages may be sent.
#[derive(Debug, Clone, Default)]
pub struct IslandReads {
    pub topics: Vec<String>,
    /// With each `binding` its [`SourceTopicSpec::lookup_key`].
    pub sources: Vec<dom_render_compiler::manifest::schema::SourceTopicSpec>,
    /// The name each source is bound to, with its key above. The server's render
    /// of an island without React asks by the name.
    pub names: Vec<(String, String)>,
    pub columns: std::collections::BTreeMap<String, Vec<String>>,
}

impl IslandReads {
    #[must_use]
    pub fn of(route: &dom_render_compiler::manifest::schema::RouteManifest) -> Self {
        let mut reads = Self {
            topics: route.react.topics.clone(),
            sources: route.react.sources.clone(),
            names: Vec::new(),
            columns: route.shared_slot_columns.clone(),
        };
        for spec in &mut reads.sources {
            let key = spec.lookup_key();
            reads
                .names
                .push((std::mem::replace(&mut spec.binding, key.clone()), key));
        }
        reads
    }

    const fn is_empty(&self) -> bool {
        self.topics.is_empty() && self.sources.is_empty()
    }
}

/// Phase-E opcode-shaped Tier-B render registry.
///
/// Replaces [`TierBRenderRegistry`]'s `String` output with an opcode
/// instruction vector destined for the bakabox VM via the patches stream.
/// Userland renderers implement this when they want to ship Tier-B
/// islands through the binary WT path instead of HTML chunks.
///
/// `placeholder_stable_id` is the bakabox-side anchor the
/// `Placeholder` opcode created. Resolved opcodes that want to render
/// inside the placeholder typically emit `Append { parent_id:
/// placeholder_stable_id, child_id: <fresh> }`; resolvers that want
/// to replace the placeholder altogether emit a `Remove` followed by
/// fresh creates against a different parent.
#[async_trait]
pub trait TierBOpcodeRegistry: Send + Sync {
    async fn call(
        &self,
        render_fn: &str,
        placeholder_stable_id: StableId,
        props: &Value,
        data: &HashMap<String, Value>,
    ) -> Result<Vec<Instruction>, RenderError>;
}

/// Deterministic FNV-1a 32-bit hash of a placeholder id string. Used
/// to derive a stable bakabox `StableId` from the manifest's string
/// `placeholder_id` so the server-side `Placeholder` opcode and any
/// client-side anchor (shell-rendered `data-albedo-id` attributes once
/// the renderer stamps them) align without a per-route id table.
///
/// FNV-1a-32 collides with negligible probability across realistic
/// placeholder-id corpuses and is reproducible across rebuilds; we do
/// not need the cryptographic guarantees of a wider hash here.
#[must_use]
pub fn stable_id_for_placeholder(placeholder_id: &str) -> StableId {
    const FNV_OFFSET: u32 = 0x811c_9dc5;
    const FNV_PRIME: u32 = 0x0100_0193;
    let mut hash = FNV_OFFSET;
    for byte in placeholder_id.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    StableId(hash)
}

#[async_trait]
pub trait TierBDataFetcher: Send + Sync {
    async fn fetch(
        &self,
        dep: &DataDep,
        ctx: &RequestContext,
    ) -> Result<(String, Value), RenderError>;
}

pub struct DefaultTierBDataFetcher;

#[async_trait]
impl TierBDataFetcher for DefaultTierBDataFetcher {
    async fn fetch(
        &self,
        dep: &DataDep,
        ctx: &RequestContext,
    ) -> Result<(String, Value), RenderError> {
        let value = match &dep.source {
            DataSource::RequestContext { key } => ctx.resolve(key)?,
            // This fetcher holds no cache, so every lookup is a miss — and a
            // miss is `null`, never an object describing one. A made-up value
            // would reach a render as if it were data.
            DataSource::Cache { .. } => Value::Null,
            // A declared HTTP fetch this fetcher cannot perform is a failed
            // fetch, said so, not an invented response.
            DataSource::HttpFetch { url_template, .. } => {
                return Err(RenderError::DataFetchFailure {
                    key: dep.key.clone(),
                    message: format!(
                        "the default data fetcher does not perform HTTP fetches ({url_template}); \
                         install a `TierBDataFetcher` that does"
                    ),
                });
            }
        };

        Ok((dep.key.clone(), value))
    }
}

pub async fn render_tier_b(
    node: &TierBNode,
    ctx: &RequestContext,
    render_registry: &(dyn TierBRenderRegistry + Send + Sync),
    data_fetcher: &(dyn TierBDataFetcher + Send + Sync),
) -> Result<String, RenderError> {
    let mut props = node.static_props.clone();
    let props_obj = props
        .as_object_mut()
        .ok_or_else(|| RenderError::StaticPropsNotObject {
            key: "static_props".to_string(),
        })?;

    for key in &node.dynamic_prop_keys {
        let value = ctx.resolve(key)?;
        props_obj.insert(key.clone(), value);
    }
    hand_markup(props_obj, &node.passed_markup);

    let mut fetches = node
        .data_deps
        .iter()
        .cloned()
        .map(|dep| {
            let ctx = ctx.clone();
            async move { data_fetcher.fetch(&dep, &ctx).await }
        })
        .collect::<FuturesUnordered<_>>();

    let mut data = HashMap::new();
    while let Some(result) = fetches.next().await {
        let (key, value) = result?;
        data.insert(key, value);
    }

    // The registry already returns a typed `RenderError::RegistryFailure`
    // carrying this `render_fn` and the thrown message — propagate it as-is
    // rather than wrapping it in a *second* `RegistryFailure`, which is what
    // produced the doubled "render registry failed for '…'" prefix readers
    // used to see through the error boundary.
    let component_html = render_registry
        .call_with_context(node.render_fn.as_str(), &props, &data, ctx)
        .await?;

    let mut full_html = place_markup(component_html, &node.passed_markup);
    for child in &node.tier_a_children {
        full_html = full_html.replace(
            &format!("<!--__SLOT_{}-->", child.placeholder_id),
            &child.html,
        );
    }

    Ok(full_html)
}

/// Phase-E: opcode-shaped counterpart to [`render_tier_b`].
///
/// Resolves dynamic props from the request context, fans out `data_deps`
/// fetches in parallel via the existing [`TierBDataFetcher`] surface,
/// and hands the merged `(props, data)` to the opcode registry. The
/// returned `Vec<Instruction>` is the body of a Phase-D async-island
/// `Patch`: the pipeline ships it after the `Patch` opcode in the same
/// `OpcodeFrame`.
///
/// Errors surface as [`RenderError`]; callers that want to keep the
/// async-island slot intact on failure should map the error into an
/// empty Vec or a fallback opcode stream.
pub async fn render_tier_b_opcodes(
    node: &TierBNode,
    ctx: &RequestContext,
    opcode_registry: &(dyn TierBOpcodeRegistry + Send + Sync),
    data_fetcher: &(dyn TierBDataFetcher + Send + Sync),
) -> Result<Vec<Instruction>, RenderError> {
    let mut props = node.static_props.clone();
    let props_obj = props
        .as_object_mut()
        .ok_or_else(|| RenderError::StaticPropsNotObject {
            key: "static_props".to_string(),
        })?;

    for key in &node.dynamic_prop_keys {
        let value = ctx.resolve(key)?;
        props_obj.insert(key.clone(), value);
    }

    let mut fetches = node
        .data_deps
        .iter()
        .cloned()
        .map(|dep| {
            let ctx = ctx.clone();
            async move { data_fetcher.fetch(&dep, &ctx).await }
        })
        .collect::<FuturesUnordered<_>>();

    let mut data = HashMap::new();
    while let Some(result) = fetches.next().await {
        let (key, value) = result?;
        data.insert(key, value);
    }

    let placeholder_stable_id = stable_id_for_placeholder(&node.placeholder_id);

    opcode_registry
        .call(
            node.render_fn.as_str(),
            placeholder_stable_id,
            &props,
            &data,
        )
        .await
        .map_err(|err| {
            let diagnostic = err.to_string();
            RenderError::RegistryFailure {
                render_fn: node.render_fn.clone(),
                thrown_message: diagnostic.clone(),
                diagnostic,
            }
        })
}

#[derive(Clone)]
pub struct InjectionChunk {
    placeholder_id: String,
    kind: ChunkKind,
}

#[derive(Clone)]
enum ChunkKind {
    Success {
        html: String,
    },
    Fallback {
        html: String,
    },
    /// A route `error.tsx` boundary rendered to real HTML — the placeholder
    /// is replaced by the fallback UI and marked `'error'` so the client can
    /// style it, instead of being left a blank `data-albedo-error` stub.
    ErrorBoundary {
        html: String,
    },
    Error,
}

impl InjectionChunk {
    pub fn success(node: &TierBNode, html: String) -> Self {
        Self {
            placeholder_id: node.placeholder_id.clone(),
            kind: ChunkKind::Success { html },
        }
    }

    pub fn fallback(node: &TierBNode) -> Self {
        let fallback = node
            .fallback_html
            .clone()
            .unwrap_or_else(|| "<div data-albedo-fallback=\"timeout\"></div>".to_string());
        Self {
            placeholder_id: node.placeholder_id.clone(),
            kind: ChunkKind::Fallback { html: fallback },
        }
    }

    /// Timeout fallback backed by a route `loading.tsx` boundary's rendered
    /// HTML instead of the generic timeout placeholder div.
    pub fn fallback_with_html(node: &TierBNode, html: String) -> Self {
        Self {
            placeholder_id: node.placeholder_id.clone(),
            kind: ChunkKind::Fallback { html },
        }
    }

    /// A throwing Tier-B/async component whose route declares an `error.tsx`:
    /// inject the rendered boundary HTML rather than a blank error stub.
    pub fn error_boundary(node: &TierBNode, html: String) -> Self {
        Self {
            placeholder_id: node.placeholder_id.clone(),
            kind: ChunkKind::ErrorBoundary { html },
        }
    }

    pub fn error(node: &TierBNode, _error: RenderError) -> Self {
        Self {
            placeholder_id: node.placeholder_id.clone(),
            kind: ChunkKind::Error,
        }
    }

    /// The markup this chunk becomes when it is painted into the served
    /// document instead of injected by a script.
    ///
    /// 🔑 **This is the `outerHTML` semantics of `__albedo_inject`, in Rust.**
    /// The client's injector does `el.outerHTML = html`, which *replaces* the
    /// placeholder rather than filling it, so the painted form must replace it
    /// too — otherwise a page rendered without JavaScript and the same page
    /// after injection would differ by a wrapper element, and every selector,
    /// stylesheet and delta anchor that resolved against one would be reasoning
    /// about the other. The two paths converge on identical DOM by construction.
    ///
    /// The error arm mirrors the injector's other branch: it keeps the
    /// placeholder and marks it, because there is no markup to put there.
    #[must_use]
    pub fn into_painted_markup(self) -> String {
        // Written raw, exactly as `seed_tier_b_placeholders` writes the same
        // element — the id is a compiler-generated placeholder name, and two
        // spellings of one element is how the CSRF input came to disagree with
        // itself. Keeping them byte-identical is what lets the seeder's matcher
        // and this painter never drift.
        let id = &self.placeholder_id;
        match self.kind {
            ChunkKind::Success { html }
            | ChunkKind::Fallback { html }
            | ChunkKind::ErrorBoundary { html } => html,
            ChunkKind::Error => {
                format!(
                    "<div id=\"{id}\" data-albedo-tier=\"b\" data-albedo-error=\"error\"></div>"
                )
            }
        }
    }

    /// The placeholder this chunk targets.
    #[must_use]
    pub fn placeholder_id(&self) -> &str {
        &self.placeholder_id
    }

    pub fn into_script_tag(self) -> String {
        let id = serde_json::to_string(&self.placeholder_id).unwrap_or_else(|_| "\"\"".to_string());
        match self.kind {
            ChunkKind::Success { html } => {
                let html = serde_json::to_string(&html).unwrap_or_else(|_| "\"\"".to_string());
                format!("<script>__albedo_inject({id},{html})</script>")
            }
            ChunkKind::Fallback { html } => {
                let html = serde_json::to_string(&html).unwrap_or_else(|_| "\"\"".to_string());
                format!("<script>__albedo_inject({id},{html},'fallback')</script>")
            }
            ChunkKind::ErrorBoundary { html } => {
                let html = serde_json::to_string(&html).unwrap_or_else(|_| "\"\"".to_string());
                format!("<script>__albedo_inject({id},{html},'error')</script>")
            }
            ChunkKind::Error => format!("<script>__albedo_inject({id},null,'error')</script>"),
        }
    }
}

/// Self-contained load+render plan for one Tier-B component, precomputed at
/// boot while the (`!Send`) renderer is still single-threaded. Owns everything
/// a pool engine needs to render the component on the request path: the entry
/// module spec and the full topologically-ordered list of `(specifier, code)`
/// to register first (component module bodies link their imports *eagerly* at
/// load via `__albedo_require`, so dependencies must be loaded before the
/// module that imports them).
#[derive(Debug, Clone)]
pub struct TierBEntryPlan {
    /// Module spec passed to `__ALBEDO_RENDER_COMPONENT` (the component's
    /// `module_path`; its default export is the render function).
    pub entry: String,
    /// `(specifier, code)` pairs in dependency-first load order. `load_module`
    /// is idempotent by source hash, so re-loading on every checkout is a cheap
    /// hash-compare after an engine has seen the module once.
    pub modules: Vec<(String, String)>,
    /// Broadcast topics this component reads via `useSharedSlot`, resolved at
    /// boot from the compiled project (the manifest doesn't carry them).
    ///
    /// The request path seeds each topic's *current* value into the render's
    /// host object; the topic list is fixed at compile time, but the values are
    /// not, so only the list can be precomputed here. Empty for the vast
    /// majority of components, which read no shared slots at all.
    pub shared_topics: Vec<String>,
    /// APERTURE · the declared-source bindings this component reads, still
    /// unresolved: a topic's identity needs the request's params.
    pub shared_sources: Vec<SourceTopicSpec>,
    /// Absolute module specifier → the **project-relative** spec its rendered
    /// `data-albedo-id` anchors are keyed to.
    ///
    /// Two strings for one module because they answer different questions. The
    /// specifier is what imports resolve against, so it is the absolute path the
    /// manifest carries. An anchor id is `fnv1a_32("{spec}#{n}")` and has to hash
    /// the string the *pure-Rust* renderer hashed when it built this component's
    /// opcode frame — project-relative, and deliberately not machine-specific.
    /// Feed the engine the wrong one and every `BindEvent` in the frame names an
    /// element that does not exist.
    ///
    /// A module with no entry here is stamped with nothing, which is the correct
    /// degradation: no anchors is what shipped before, and a *wrong* anchor would
    /// be worse than none.
    pub stamp_specs: HashMap<String, String>,
    /// A React island: rendered from its own bundle, and none of the fields
    /// above apply. The inner `None` is a React with no server build.
    pub react: Option<Option<dom_render_compiler::runtime::quickjs_engine::ReactIslandSsr>>,
}

impl TierBEntryPlan {
    /// The plan for a React island.
    #[must_use]
    pub fn for_react(
        entry: &str,
        ssr: Option<dom_render_compiler::runtime::quickjs_engine::ReactIslandSsr>,
    ) -> Self {
        Self {
            entry: entry.to_string(),
            modules: Vec::new(),
            shared_topics: Vec::new(),
            shared_sources: Vec::new(),
            stamp_specs: HashMap::new(),
            react: Some(ssr),
        }
    }
}

/// Map from a `TierBNode.render_fn` (e.g. `"render::Stats"`) to its boot-built
/// [`TierBEntryPlan`]. Built once by the renderer and handed to
/// [`PooledTierBRenderRegistry`].
pub type TierBRenderPlan = HashMap<String, TierBEntryPlan>;

/// Production Tier-B render registry: resolves async/server Tier-B components to
/// real HTML by rendering them through the warmed `QuickJS` [`engine pool`], the
/// same warmed/concurrent/arena engines that execute `action()` calls.
///
/// Replaces the old stub registry (which returned an empty `<section>`,
/// so every Tier-B node — async server components AND legit interactive Tier-B —
/// rendered nothing on `albedo serve`). Each `call` checks out an engine, loads
/// the component's module graph (idempotent after the first checkout), and runs
/// `render_component_with_host`, whose `MaybePromise::finish` drives the `QuickJS`
/// job queue so an `async function Page()` is awaited on the server before its
/// HTML is lowered.
///
/// [`engine pool`]: crate::engine_pool::QuickJsEnginePool
pub struct PooledTierBRenderRegistry {
    pool: Arc<crate::engine_pool::QuickJsEnginePool>,
    plan: TierBRenderPlan,
    /// The server's live broadcast registry — the same `Arc` the action
    /// handlers and the WT/SSE runtime write through.
    ///
    /// Without it this path had no way to resolve `useSharedSlot`, and passed
    /// an empty host seed instead: the component saw `null`, threw, and the
    /// island never entered the DOM. It must be the live registry, not a
    /// snapshot — a topic's value changes under the server, and each request
    /// must render whatever is current *at that request*.
    broadcast: Arc<dom_render_compiler::runtime::BroadcastRegistry>,
    /// P6 · per-action `data-albedo-error` span markup, keyed by action name.
    /// Computed once at boot by
    /// [`dom_render_compiler::runtime::eval::CompiledProject::form_feedback_span_seed`]
    /// — the SAME generator the non-pooled render path uses — so a Tier-B
    /// form emits the exact error sinks the submit projection targets and
    /// bakabox stops dropping the frame. Empty when the project has no forms.
    form_error_spans: serde_json::Map<String, Value>,
    /// Fills a declared source's topic before a render reads it.
    warmer: Arc<dyn crate::topics::TopicWarmer>,
    /// APERTURE · the declared `sources` block, or `None` when the app declared
    /// none. Needed here because resolving a source spec means walking the
    /// route's path template, which only the registry knows.
    source_registry: Option<Arc<dom_render_compiler::aperture::SourceRegistry>>,
    /// What sends a page's `fetch()`, and how long a page that calls may take.
    calls: Option<PageCalls>,
    /// The plans that can need more than one pass, or that ask about the
    /// request. Every other render skips the pass and its cost.
    in_a_pass: std::collections::HashSet<String>,
}

/// What a page's `fetch()` goes out through.
#[derive(Clone)]
pub struct PageCalls {
    pub client: Arc<std::sync::OnceLock<Arc<dom_render_compiler::aperture::ApertureClient>>>,
    /// The server's request timeout.
    pub budget: std::time::Duration,
}

/// What a module says when it needs the request pass. Read from the text, so a
/// comment can match too: that costs a pass, never a wrong answer.
const PASS_WORDS: &[&str] = &["fetch", "cookies", "accessToken", "setTimeout"];

fn needs_a_pass(plan: &TierBEntryPlan) -> bool {
    plan.modules
        .iter()
        .any(|(_, code)| PASS_WORDS.iter().any(|word| code.contains(word)))
}

/// How one pass of a page's code ended.
enum PassOf<T> {
    Done(T),
    Suspended(Vec<dom_render_compiler::runtime::bridge::PendingStep>),
}

impl PooledTierBRenderRegistry {
    #[must_use]
    pub fn new(
        pool: Arc<crate::engine_pool::QuickJsEnginePool>,
        plan: TierBRenderPlan,
        broadcast: Arc<dom_render_compiler::runtime::BroadcastRegistry>,
        form_error_spans: serde_json::Map<String, Value>,
        warmer: Arc<dyn crate::topics::TopicWarmer>,
    ) -> Self {
        let in_a_pass = plan
            .iter()
            .filter(|(_, entry)| needs_a_pass(entry))
            .map(|(name, _)| name.clone())
            .collect();
        Self {
            pool,
            plan,
            broadcast,
            form_error_spans,
            warmer,
            source_registry: None,
            calls: None,
            in_a_pass,
        }
    }

    /// Let this registry's pages call out.
    #[must_use]
    pub fn with_calls(mut self, calls: PageCalls) -> Self {
        self.calls = Some(calls);
        self
    }

    /// Run `pass` until the page's code finishes: each pass that stops on calls
    /// gives its engine back, they are answered together, and the code
    /// runs again from the top with the answers in the journal. The protocol an
    /// action and a middleware use.
    async fn drive<T, F>(
        &self,
        render_fn: &str,
        plan: &Arc<TierBEntryPlan>,
        ctx: &RequestContext,
        pass: F,
    ) -> Result<T, RenderError>
    where
        T: Send + 'static,
        F: Fn(
                &mut dom_render_compiler::runtime::quickjs_engine::QuickJsEngine,
                &str,
                Option<&str>,
            ) -> dom_render_compiler::runtime::engine::RuntimeResult<PassOf<T>>
            + Clone
            + Send
            + 'static,
    {
        use dom_render_compiler::aperture::{resolve_steps, Journal, DEFAULT_PASS_CAP};
        use dom_render_compiler::runtime::web_api::ReplayOrigin;

        let failure = |reason: String| RenderError::RegistryFailure {
            render_fn: render_fn.to_string(),
            thrown_message: reason.clone(),
            diagnostic: reason,
        };

        let journaled = self.in_a_pass.contains(render_fn);
        let origin = journaled.then(ReplayOrigin::now);
        let scope = journaled.then(|| Arc::new(ctx.scope.clone()));
        // Built when a pass first stages something: most pages never do.
        let mut journal: Option<Journal> = None;
        for _ in 0..DEFAULT_PASS_CAP {
            let journal_json = journaled.then(|| {
                journal.as_ref().map_or_else(
                    || "[]".to_string(),
                    |journal| journal.to_script_value().to_string(),
                )
            });
            let (plan, scope, pass) = (Arc::clone(plan), scope.clone(), pass.clone());
            let ended = self
                .pool
                .with_engine(move |engine| -> Result<PassOf<T>, ComponentRenderFailure> {
                    let failed = |err: dom_render_compiler::runtime::engine::RuntimeError| {
                        ComponentRenderFailure {
                            thrown_message: err.thrown_message(),
                            diagnostic: err.to_string(),
                        }
                    };
                    for (specifier, code) in &plan.modules {
                        // With the stamp spec, so this render's markup carries
                        // the same `data-albedo-id`s the component's opcode frame
                        // names. Without it the chunk is unaddressable and every
                        // `BindEvent` in the frame throws.
                        engine
                            .load_module_with_spec(
                                specifier,
                                code,
                                plan.stamp_specs.get(specifier).map(String::as_str),
                            )
                            .map_err(failed)?;
                    }
                    if let (Some(origin), Some(scope)) = (origin, scope.as_deref()) {
                        engine.set_replay_origin(origin);
                        engine.set_request_scope(scope);
                    }
                    pass(engine, &plan.entry, journal_json.as_deref()).map_err(failed)
                })
                .await
                // Engine-pool / join failure — infrastructure, not a component
                // throw; the diagnostic doubles as the (rare) reader text.
                .map_err(|err| failure(err.to_string()))?
                .map_err(|thrown| RenderError::RegistryFailure {
                    render_fn: render_fn.to_string(),
                    thrown_message: thrown.thrown_message,
                    diagnostic: thrown.diagnostic,
                })?;
            let pending = match ended {
                PassOf::Done(value) => return Ok(value),
                PassOf::Suspended(pending) => pending,
            };

            // Charged before anything leaves: see `MiddlewarePlan::run`.
            if let Some(outbound) = &ctx.outbound {
                for call in pending.iter().filter_map(|step| step.as_fetch()) {
                    outbound.admit(&call.url).map_err(failure)?;
                }
            }
            let journal = journal.get_or_insert_with(|| {
                Journal::new(format!("pg_{:016x}", rand::random::<u64>()), "page")
            });
            let client = self.calls.as_ref().and_then(|calls| calls.client.get());
            resolve_steps(client.map(Arc::as_ref), journal, &pending)
                .await
                .map_err(|err| failure(err.to_string()))?;
        }
        Err(failure(format!(
            "the page waited on calls, one after another, more than {DEFAULT_PASS_CAP} \
             times; make them together (Promise.all)"
        )))
    }

    /// Attach the declared sources. Separate from [`Self::new`] so a server with
    /// no `sources` block — every server that exists today — is unchanged.
    #[must_use]
    pub fn with_sources(
        mut self,
        registry: Option<Arc<dom_render_compiler::aperture::SourceRegistry>>,
    ) -> Self {
        self.source_registry = registry;
        self
    }

    async fn render_react(
        &self,
        render_fn: String,
        ssr: dom_render_compiler::runtime::quickjs_engine::ReactIslandSsr,
        props_json: String,
        live_json: String,
    ) -> Result<String, RenderError> {
        self.pool
            .with_engine(move |engine| {
                engine
                    .render_react_island(&ssr, &props_json, &live_json)
                    .map(|output| output.html)
                    .map_err(|err| err.to_string())
            })
            .await
            .map_err(|err| err.to_string())
            .and_then(|rendered| rendered)
            .map_err(|diagnostic| RenderError::RegistryFailure {
                render_fn,
                thrown_message: diagnostic.clone(),
                diagnostic,
            })
    }

    /// What a route's islands read, at its current values, for one request: resolved from its
    /// params and principal, warmed, and cut to the columns the route's live lane is cut to.
    async fn live_data(&self, reads: &IslandReads, ctx: &RequestContext) -> String {
        if reads.is_empty() {
            return dom_render_compiler::runtime::quickjs_engine::NO_LIVE_DATA.to_string();
        }
        let param = |name: &str| ctx.params.get(name).map(String::as_str);
        let sources = match self.source_registry.as_ref() {
            Some(registry) if !reads.sources.is_empty() => {
                dom_render_compiler::runtime::resolve_source_topics(&reads.sources, registry, param)
            }
            _ => Vec::new(),
        };
        if !sources.is_empty() {
            self.warmer.warm_sources(&sources).await;
        }

        let mut topics = serde_json::Map::new();
        let mut shared = serde_json::Map::new();
        let named = sources.iter().map(|one| (&one.binding, &one.topic));
        for (binding, topic) in named {
            topics.insert(binding.clone(), Value::String(topic.clone()));
        }
        let every = reads
            .topics
            .iter()
            .chain(sources.iter().map(|one| &one.topic));
        for topic in every {
            let (bytes, stamp) = match self.broadcast.get(topic) {
                Some(entry) => entry.stamped_value(),
                None => (Vec::new(), 0),
            };
            let columns = dom_render_compiler::transforms::column_reads::columns_for_topic(
                &reads.columns,
                topic,
            );
            let bytes = match columns {
                Some(columns) => dom_render_compiler::runtime::project_value(
                    &bytes,
                    &columns.iter().cloned().collect(),
                ),
                None => bytes,
            };
            shared.insert(
                topic.clone(),
                serde_json::json!({
                    "slot": dom_render_compiler::runtime::broadcast::values_slot_id(topic).0,
                    "v": stamp,
                    "value": serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
                }),
            );
        }
        serde_json::json!({ "topics": topics, "shared": shared }).to_string()
    }

    /// APERTURE · resolve this component's source bindings against the `params`
    /// the route matched.
    ///
    /// The params come out of `props` because a component that can
    /// write `github.repo({ owner: params.org })` necessarily receives `params`,
    /// so binding the topic to those values binds it to exactly what the
    /// component itself sees.
    fn resolve_sources_for_props(
        &self,
        plan: &TierBEntryPlan,
        props: &Value,
    ) -> Vec<dom_render_compiler::runtime::ResolvedSourceTopic> {
        if plan.shared_sources.is_empty() {
            return Vec::new();
        }
        let Some(registry) = self.source_registry.as_ref() else {
            return Vec::new();
        };
        let params = props.get("params").and_then(Value::as_object);
        dom_render_compiler::runtime::resolve_source_topics(
            &plan.shared_sources,
            registry,
            |name| params.and_then(|map| map.get(name)).and_then(Value::as_str),
        )
    }
}

/// The `host` object seeding one Tier-B render: the component's shared-slot
/// topics at their **current** values, read on the request.
///
/// `state` is deliberately absent. An omitted hook index tells the JS shim to
/// use that hook's own initial argument, which on a fresh page GET is exactly
/// right — and that is precisely why the old hardcoded empty host hid for so
/// long: it was correct for `useState` and silently wrong for `useSharedSlot`,
/// whose topic value has no initial-argument fallback to degrade to.
fn host_seed_for(
    plan: &TierBEntryPlan,
    sources: &[dom_render_compiler::runtime::ResolvedSourceTopic],
    broadcast: &dom_render_compiler::runtime::BroadcastRegistry,
    form_error_spans: &serde_json::Map<String, Value>,
) -> String {
    // Static topics and resolved sources are seeded through the same function,
    // from the same registry, so a component reading both has one notion of
    // "current".
    let shared = dom_render_compiler::runtime::shared_slot_host_seed(
        plan.shared_topics
            .iter()
            .map(String::as_str)
            .chain(sources.iter().map(|s| s.topic.as_str())),
        broadcast,
    );
    let mut host = serde_json::Map::new();
    if !shared.is_empty() {
        host.insert("shared".to_string(), Value::Object(shared));
    }
    // `binding -> topic`, read by the `__albedo_topic("<binding>")` call the
    // transpile folded the source call into. This is the only place a minted
    // topic string crosses into JS, and it crosses as *data*. A binding that did
    // not resolve is simply absent: the slot reads null and the page renders.
    if !sources.is_empty() {
        let topics = sources
            .iter()
            .map(|s| (s.binding.clone(), Value::String(s.topic.clone())))
            .collect::<serde_json::Map<String, Value>>();
        host.insert("topics".to_string(), Value::Object(topics));
    }
    // P6 · the error sinks the shim appends to a form-action form. Project-
    // global, so independent of this component's shared topics — a form in a
    // component that reads no slots still needs them, which the old early
    // return on empty `shared` would have dropped.
    if !form_error_spans.is_empty() {
        host.insert(
            "formErrorSpans".to_string(),
            Value::Object(form_error_spans.clone()),
        );
    }
    if host.is_empty() {
        return "{}".to_string();
    }
    serde_json::to_string(&Value::Object(host)).unwrap_or_else(|_| "{}".to_string())
}

/// [`host_seed_for`] an island drawn from the live data its page carries.
fn host_from_live(
    plan: &TierBEntryPlan,
    reads: &IslandReads,
    live_json: &str,
    form_error_spans: &serde_json::Map<String, Value>,
) -> String {
    let live: Value = serde_json::from_str(live_json).unwrap_or(Value::Null);
    let shared: serde_json::Map<String, Value> = live["shared"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(topic, one)| (topic.clone(), one["value"].clone()))
        .collect();
    // The names of what the island itself draws last, over another island's.
    let own = plan
        .shared_sources
        .iter()
        .rev()
        .map(|spec| (spec.binding.clone(), spec.lookup_key()));
    let topics: serde_json::Map<String, Value> = reads
        .names
        .iter()
        .cloned()
        .chain(own)
        .filter_map(|(name, key)| Some((name, live["topics"].get(&key)?.clone())))
        .collect();
    serde_json::json!({
        "shared": shared,
        "topics": topics,
        "formErrorSpans": form_error_spans,
    })
    .to_string()
}

impl PooledTierBRenderRegistry {
    /// One component render through the pool, in as many passes as its calls and
    /// reads need.
    async fn render_pooled(
        &self,
        render_fn: &str,
        props: &Value,
        ctx: &RequestContext,
    ) -> Result<String, RenderError> {
        // A component with no boot-built plan can't be rendered on the request
        // path — surface it loudly instead of silently injecting nothing (the
        // exact silent-empty failure this registry exists to kill).
        let plan = self.plan.get(render_fn).cloned().ok_or_else(|| {
            let reason =
                "no Tier-B render plan registered at boot (component not in manifest routes?)"
                    .to_string();
            RenderError::RegistryFailure {
                render_fn: render_fn.to_string(),
                thrown_message: reason.clone(),
                diagnostic: reason,
            }
        })?;

        let props_json = serde_json::to_string(props).unwrap_or_else(|_| "{}".to_string());
        let render_fn_owned = render_fn.to_string();

        if let Some(react) = plan.react {
            // No server build of this React: the browser draws it.
            let Some(ssr) = react else {
                return Ok(String::new());
            };
            return self
                .render_react(
                    render_fn_owned,
                    ssr,
                    props_json,
                    dom_render_compiler::runtime::quickjs_engine::NO_LIVE_DATA.to_string(),
                )
                .await;
        }

        // Before the seed is read: `host_seed_for` reads values out of the
        // registry, so a warm that ran after it would fill the cache for the next
        // request and render this one empty. The refresh window is enforced
        // inside the client, so a fresh resource costs a cache lookup here.
        let sources = self.resolve_sources_for_props(&plan, props);
        if !sources.is_empty() {
            self.warmer.warm_sources(&sources).await;
        }

        // Read the topics' values here, on the request, not at boot — the whole
        // point is that they are live.
        let host_json = host_seed_for(
            &plan,
            &sources,
            self.broadcast.as_ref(),
            &self.form_error_spans,
        );

        self.render_seeded(render_fn, plan, props_json, host_json, ctx)
            .await
    }

    async fn render_seeded(
        &self,
        render_fn: &str,
        plan: TierBEntryPlan,
        props_json: String,
        host_json: String,
        ctx: &RequestContext,
    ) -> Result<String, RenderError> {
        let props_json: Arc<str> = Arc::from(props_json);
        let host_json: Arc<str> = Arc::from(host_json);
        self.drive(
            render_fn,
            &Arc::new(plan),
            ctx,
            move |engine, entry, journal| {
                engine
                    .render_component_journaled(entry, &props_json, Some(&host_json), journal)
                    .map(|run| match run {
                        RenderRun::Done(output) => PassOf::Done(output.html),
                        RenderRun::Suspended { pending } => PassOf::Suspended(pending),
                    })
            },
        )
        .await
    }
}

#[async_trait]
impl TierBRenderRegistry for PooledTierBRenderRegistry {
    async fn call(
        &self,
        render_fn: &str,
        props: &Value,
        _data: &HashMap<String, Value>,
    ) -> Result<String, RenderError> {
        self.render_pooled(render_fn, props, &RequestContext::default())
            .await
    }

    async fn call_with_context(
        &self,
        render_fn: &str,
        props: &Value,
        _data: &HashMap<String, Value>,
        ctx: &RequestContext,
    ) -> Result<String, RenderError> {
        // A journal never outlives this call, so two requests never share an
        // answer.
        self.render_pooled(render_fn, props, ctx).await
    }

    fn time_allowed(&self, render_fn: &str, node_ms: u64) -> u64 {
        match &self.calls {
            Some(calls) if self.in_a_pass.contains(render_fn) => {
                node_ms.max(u64::try_from(calls.budget.as_millis()).unwrap_or(u64::MAX))
            }
            _ => node_ms,
        }
    }

    async fn call_live(
        &self,
        render_fn: &str,
        props: &Value,
        reads: &IslandReads,
        ctx: &RequestContext,
    ) -> (Result<String, RenderError>, String) {
        let live = self.live_data(reads, ctx).await;
        let ssr = match self.plan.get(render_fn).cloned() {
            Some(plan) => match plan.react.clone() {
                Some(Some(ssr)) => ssr,
                // No server build of this React: the browser draws it.
                Some(None) => return (Ok(String::new()), live),
                None => {
                    // Drawn from the values the page carries, not read again: the
                    // browser starts from the one and adopts the other.
                    let host = host_from_live(&plan, reads, &live, &self.form_error_spans);
                    let props = serde_json::to_string(props).unwrap_or_else(|_| "{}".to_string());
                    let html = self.render_seeded(render_fn, plan, props, host, ctx).await;
                    return (html, live);
                }
            },
            None => return (self.render_pooled(render_fn, props, ctx).await, live),
        };
        let props_json = serde_json::to_string(props).unwrap_or_else(|_| "{}".to_string());
        let html = self
            .render_react(render_fn.to_string(), ssr, props_json, live.clone())
            .await;
        (html, live)
    }

    async fn call_metadata(
        &self,
        key: &str,
        props: &Value,
        ctx: &RequestContext,
    ) -> Result<Option<Value>, RenderError> {
        // A route without a registered plan can't be dynamic — treat it as
        // "no dynamic metadata" (the static `<head>` stands) rather than failing
        // the whole request over a head detail.
        let Some(plan) = self.plan.get(key).cloned() else {
            return Ok(None);
        };
        let props_json: Arc<str> =
            Arc::from(serde_json::to_string(props).unwrap_or_else(|_| "{}".to_string()));
        self.drive(key, &Arc::new(plan), ctx, move |engine, entry, journal| {
            engine
                .eval_route_metadata_journaled(entry, &props_json, journal)
                .map(|run| match run {
                    MetadataRun::Done(value) => PassOf::Done(value),
                    MetadataRun::Suspended { pending } => PassOf::Suspended(pending),
                })
        })
        .await
    }
}

/// What a server with no Tier-B renderer installed does with a Tier-B node:
/// refuses it, loudly.
///
/// `albedo serve` always installs the pooled registry, so this is reached only
/// by an embedder that streams a manifest without a compiled project. The
/// alternative it replaced rendered a placeholder carrying the component's
/// props in an HTML attribute — server data written into a public page.
pub struct UnconfiguredTierBRenderRegistry;

#[async_trait]
impl TierBRenderRegistry for UnconfiguredTierBRenderRegistry {
    async fn call(
        &self,
        render_fn: &str,
        _props: &Value,
        _data: &HashMap<String, Value>,
    ) -> Result<String, RenderError> {
        let message = "no Tier-B renderer is configured on this server".to_string();
        Err(RenderError::RegistryFailure {
            render_fn: render_fn.to_string(),
            thrown_message: message.clone(),
            diagnostic: message,
        })
    }
}

/// A registry that echoes its inputs as markup. Tests only.
#[cfg(test)]
pub struct StubTierBRenderRegistry;

#[cfg(test)]
#[async_trait]
impl TierBRenderRegistry for StubTierBRenderRegistry {
    async fn call(
        &self,
        render_fn: &str,
        props: &Value,
        data: &HashMap<String, Value>,
    ) -> Result<String, RenderError> {
        let props_json = serde_json::to_string(props).unwrap_or_else(|_| "{}".to_string());
        let data_json = serde_json::to_string(data).unwrap_or_else(|_| "{}".to_string());
        Ok(format!(
            "<section data-render-fn=\"{}\" data-props='{}' data-data='{}'></section>",
            render_fn, props_json, data_json
        ))
    }
}

/// An opcode registry that emits nothing. Tests only; real renderers
/// implement [`TierBOpcodeRegistry`] to emit opcodes that target the
/// placeholder element via its server-assigned `StableId`.
#[cfg(test)]
pub struct StubTierBOpcodeRegistry;

#[cfg(test)]
#[async_trait]
impl TierBOpcodeRegistry for StubTierBOpcodeRegistry {
    async fn call(
        &self,
        _render_fn: &str,
        _placeholder_stable_id: StableId,
        _props: &Value,
        _data: &HashMap<String, Value>,
    ) -> Result<Vec<Instruction>, RenderError> {
        Ok(Vec::new())
    }
}

#[derive(Clone)]
pub struct SharedRenderServices {
    pub registry: Arc<dyn TierBRenderRegistry>,
    pub data_fetcher: Arc<dyn TierBDataFetcher>,
    /// Phase-E opcode registry. When `Some`, the WT streaming path
    /// resolves Tier-B nodes through this and the pipeline's
    /// async-island machinery. When `None`, the WT path falls back to
    /// the legacy JSON+HTML envelope shipped through `__albedo_inject`.
    pub opcode_registry: Option<Arc<dyn TierBOpcodeRegistry>>,
}

impl Default for SharedRenderServices {
    fn default() -> Self {
        Self {
            registry: Arc::new(UnconfiguredTierBRenderRegistry),
            data_fetcher: Arc::new(DefaultTierBDataFetcher),
            opcode_registry: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dom_render_compiler::manifest::schema::{DomPosition, RenderedNode, TierBNode};
    use serde_json::json;

    /// Regression cover for the Tier-B serve gap.
    ///
    /// The bug: this registry passed a hardcoded `"{}"` host to
    /// `render_component_with_host`, so `useSharedSlot(topic)` — which the JS
    /// shim resolves from `host.shared[topic]` — saw nothing, returned null,
    /// and the component threw. The island shipped as
    /// `__albedo_inject(id, null, 'error')` and never entered the DOM, while
    /// the *same* component rendered correctly through the in-process
    /// `render_entry_with_broadcast` path. These pin the host seed this
    /// registry now builds.
    mod host_seed {
        use super::*;
        use dom_render_compiler::runtime::BroadcastRegistry;

        fn plan_reading(topics: &[&str]) -> TierBEntryPlan {
            TierBEntryPlan {
                entry: "mod::Comp".to_string(),
                modules: Vec::new(),
                shared_topics: topics.iter().map(|t| (*t).to_string()).collect(),
                shared_sources: Vec::new(),
                stamp_specs: HashMap::new(),
                react: None,
            }
        }

        fn host_seed_for(
            plan: &TierBEntryPlan,
            broadcast: &BroadcastRegistry,
            spans: &serde_json::Map<String, Value>,
        ) -> String {
            super::host_seed_for(plan, &[], broadcast, spans)
        }

        #[test]
        fn a_component_reading_no_shared_slots_gets_an_empty_host() {
            let broadcast = BroadcastRegistry::new();
            assert_eq!(
                host_seed_for(&plan_reading(&[]), &broadcast, &serde_json::Map::new()),
                "{}"
            );
        }

        /// The actual fix: the topic's live value has to reach the render.
        #[test]
        fn a_shared_slot_topic_is_seeded_at_its_current_value() {
            let broadcast = BroadcastRegistry::new();
            broadcast.topic("guestbook", br#"[{"author":"ada"}]"#.to_vec());

            let host = host_seed_for(
                &plan_reading(&["guestbook"]),
                &broadcast,
                &serde_json::Map::new(),
            );
            let parsed: Value = serde_json::from_str(&host).expect("host seed is JSON");

            assert_eq!(parsed["shared"]["guestbook"], json!([{"author": "ada"}]));
        }

        /// A write must be visible to the NEXT request — the registry holds the
        /// live broadcast `Arc`, not a boot-time snapshot. Seeding from a
        /// snapshot would pass the test above and still serve stale rows
        /// forever, which is the subtler version of the same bug.
        #[test]
        fn the_seed_reflects_writes_made_after_the_plan_was_built() {
            let broadcast = BroadcastRegistry::new();
            broadcast.topic("guestbook", b"[]".to_vec());
            let plan = plan_reading(&["guestbook"]);

            broadcast
                .write_topic("guestbook", br#"[{"author":"alan"}]"#.to_vec())
                .expect("topic is registered");

            let host = host_seed_for(&plan, &broadcast, &serde_json::Map::new());
            let parsed: Value = serde_json::from_str(&host).expect("host seed is JSON");
            assert_eq!(parsed["shared"]["guestbook"], json!([{"author": "alan"}]));
        }

        /// An unregistered topic is omitted, not seeded null: the shim then
        /// falls back on its own default instead of being handed a value the
        /// server never had.
        #[test]
        fn a_topic_absent_from_the_registry_is_omitted_from_the_seed() {
            let broadcast = BroadcastRegistry::new();
            broadcast.topic("known", b"1".to_vec());

            let host = host_seed_for(
                &plan_reading(&["known", "never-registered"]),
                &broadcast,
                &serde_json::Map::new(),
            );
            let parsed: Value = serde_json::from_str(&host).expect("host seed is JSON");

            assert!(parsed["shared"].get("known").is_some());
            assert!(
                parsed["shared"].get("never-registered").is_none(),
                "an unknown topic must not be invented as null"
            );
        }

        /// P6 · the error sinks must reach the render even when the component
        /// reads no shared slots. The old early return on an empty `shared`
        /// dropped the whole host, so a form in a slotless component got no
        /// sinks and its submit dropped the opcode frame.
        #[test]
        fn form_error_spans_are_seeded_even_without_shared_slots() {
            let broadcast = BroadcastRegistry::new();
            let mut spans = serde_json::Map::new();
            spans.insert(
                "sign_guestbook".to_string(),
                Value::String(
                    r#"<span data-albedo-id="1" data-albedo-error="author"></span>"#.to_string(),
                ),
            );
            let host = host_seed_for(&plan_reading(&[]), &broadcast, &spans);
            let parsed: Value = serde_json::from_str(&host).expect("host seed is JSON");
            assert_eq!(
                parsed["formErrorSpans"]["sign_guestbook"],
                json!(r#"<span data-albedo-id="1" data-albedo-error="author"></span>"#),
            );
        }
    }

    struct TestRegistry;

    #[async_trait]
    impl TierBRenderRegistry for TestRegistry {
        async fn call(
            &self,
            _render_fn: &str,
            _props: &Value,
            _data: &HashMap<String, Value>,
        ) -> Result<String, RenderError> {
            Ok("<article><!--__SLOT___a_leaf--></article>".to_string())
        }
    }

    struct TestFetcher;

    #[async_trait]
    impl TierBDataFetcher for TestFetcher {
        async fn fetch(
            &self,
            dep: &DataDep,
            _ctx: &RequestContext,
        ) -> Result<(String, Value), RenderError> {
            Ok((dep.key.clone(), json!("ok")))
        }
    }

    fn node() -> TierBNode {
        TierBNode {
            component_id: "Feature".to_string(),
            component_key: None,
            placeholder_id: "__b_feature".to_string(),
            render_fn: "render::Feature".to_string(),
            static_props: json!({"title":"x"}),
            dynamic_prop_keys: vec!["path".to_string()],
            data_deps: vec![DataDep {
                key: "payload".to_string(),
                source: DataSource::RequestContext {
                    key: "path".to_string(),
                },
            }],
            tier_a_children: vec![RenderedNode {
                component_id: "Leaf".to_string(),
                placeholder_id: "__a_leaf".to_string(),
                html: "<p>leaf</p>".to_string(),
                position: DomPosition {
                    parent_placeholder: Some("__b_feature".to_string()),
                    slot: "default".to_string(),
                    order: 0,
                },
            }],
            position: DomPosition {
                parent_placeholder: None,
                slot: "default".to_string(),
                order: 0,
            },
            timeout_ms: 100,
            fallback_html: Some("<p>fallback</p>".to_string()),
            initial_html: None,
            initial_opcode_frame: Vec::new(),
            passed_markup: std::collections::BTreeMap::new(),
        }
    }

    #[tokio::test]
    async fn test_render_tier_b_inlines_tier_a_children() {
        let node = node();
        let ctx = RequestContext {
            path: "/home".to_string(),
            ..RequestContext::default()
        };
        let html = render_tier_b(&node, &ctx, &TestRegistry, &TestFetcher)
            .await
            .expect("tier b should render");
        assert_eq!(html, "<article><p>leaf</p></article>");
    }

    #[test]
    fn test_injection_chunk_formats_script() {
        let script = InjectionChunk::fallback(&node()).into_script_tag();
        assert!(script.contains("__albedo_inject"));
        assert!(script.contains("fallback"));
    }

    #[test]
    fn error_boundary_chunk_injects_real_html_not_null() {
        // The bug this closes: a throwing Tier-B node used to ship
        // `__albedo_inject(id, null, 'error')` → a blank placeholder. With a
        // route `error.tsx`, it must ship the rendered boundary HTML so the
        // client replaces the placeholder with fallback UI.
        let script =
            InjectionChunk::error_boundary(&node(), "<p>boom</p>".to_string()).into_script_tag();
        assert!(script.contains("__albedo_inject"));
        assert!(
            script.contains("<p>boom</p>"),
            "must carry the boundary HTML"
        );
        assert!(
            script.contains("'error'"),
            "must keep the error status marker"
        );
        assert!(
            !script.contains("null"),
            "the regression: error boundary must not inject null"
        );
    }

    #[test]
    fn fallback_with_html_uses_loading_boundary_markup() {
        let script = InjectionChunk::fallback_with_html(&node(), "<p>loading…</p>".to_string())
            .into_script_tag();
        assert!(script.contains("<p>loading…</p>"));
        assert!(script.contains("'fallback'"));
    }

    // ── Phase E — opcode renderer tests ───────────────────────────────

    use dom_render_compiler::ir::opcode::{Instruction, StableId, TagId};

    /// Opcode-shaped registry stub. Captures the placeholder StableId
    /// passed by `render_tier_b_opcodes` so the test can assert the
    /// renderer wiring forwards it correctly. Returns a fixed two-op
    /// instruction sequence anchored to the placeholder.
    struct TestOpcodeRegistry {
        seen_placeholder: std::sync::Mutex<Option<StableId>>,
    }

    impl TestOpcodeRegistry {
        fn new() -> Self {
            Self {
                seen_placeholder: std::sync::Mutex::new(None),
            }
        }
    }

    #[async_trait]
    impl TierBOpcodeRegistry for TestOpcodeRegistry {
        async fn call(
            &self,
            _render_fn: &str,
            placeholder_stable_id: StableId,
            _props: &Value,
            _data: &HashMap<String, Value>,
        ) -> Result<Vec<Instruction>, RenderError> {
            *self.seen_placeholder.lock().unwrap() = Some(placeholder_stable_id);
            Ok(vec![
                Instruction::Create {
                    tag_id: TagId(0),
                    stable_id: StableId(9_999),
                },
                Instruction::Append {
                    parent_id: placeholder_stable_id,
                    child_id: StableId(9_999),
                },
            ])
        }
    }

    #[tokio::test]
    async fn render_tier_b_opcodes_forwards_placeholder_stable_id() {
        let node = node();
        let ctx = RequestContext {
            path: "/home".to_string(),
            ..RequestContext::default()
        };
        let registry = TestOpcodeRegistry::new();

        let opcodes = render_tier_b_opcodes(&node, &ctx, &registry, &TestFetcher)
            .await
            .expect("opcode render must succeed");

        let expected_id = stable_id_for_placeholder(&node.placeholder_id);
        assert_eq!(
            *registry.seen_placeholder.lock().unwrap(),
            Some(expected_id),
            "registry must receive the FNV-hashed placeholder id"
        );
        assert_eq!(opcodes.len(), 2);
        assert!(matches!(
            opcodes[1],
            Instruction::Append { parent_id, .. } if parent_id == expected_id
        ));
    }

    #[test]
    fn stable_id_for_placeholder_is_deterministic_and_collision_resistant() {
        let a = stable_id_for_placeholder("__b_feature");
        let b = stable_id_for_placeholder("__b_feature");
        let c = stable_id_for_placeholder("__b_other");
        assert_eq!(a, b, "same input must produce same id across calls");
        assert_ne!(a, c, "different inputs should not collide on this corpus");
    }
}
