//! Phase P · Stream A — production server boot.
//!
//! [`boot_production_server`] is the integration seam that converts
//! a built project (manifest + emitted assets under `.albedo/dist/`)
//! and its source tree into a fully wired [`AlbedoServer`]. The
//! existing [`AlbedoServerBuilder`] API stays untouched; this module
//! exists so the `albedo serve` CLI has one call to make instead of
//! reimplementing the wiring inline.
//!
//! Audit gaps closed:
//!
//! * **#1** — `albedo serve` becomes a real `AlbedoServer` boot instead of a static file server.
//! * **#5** — [`AlbedoServerBuilder::register_compiled_project`] gets its first production caller.
//! * **#6** — [`dom_render_compiler::runtime::CompiledProject::load_from_dir`] gets its first
//!   production caller.
//! * **#8** — every Phase K `onClick` handler that Stream B baked into the manifest's
//!   `initial_opcode_frame` now resolves to a live `ActionHandler` via the registered
//!   `CompiledProject`.

use crate::config::{AppConfig, RouteSpec, ServerConfig};
use crate::error::RuntimeError;
use crate::renderer_runtime::RendererRuntime;
use crate::routing::HttpMethod;
use crate::server::{AlbedoServer, AlbedoServerBuilder, LiveRuntime};
use dom_render_compiler::dev_contract::ResolvedDevContract;
use dom_render_compiler::runtime::CompiledProject;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

/// Inputs to [`boot_production_server`]. Held as a separate struct so
/// integration tests can construct fixtures without going through
/// [`ResolvedDevContract`].
#[derive(Debug, Clone)]
pub struct ProductionServerOptions {
    /// Project root — contains `public/`, `.albedo/`, `package.json`.
    pub project_dir: PathBuf,
    /// Source root — typically `<project_dir>/src`; the JSX/TSX
    /// tree [`CompiledProject::load_from_dir`] walks.
    pub source_root: PathBuf,
    /// Build output — typically `<project_dir>/.albedo/dist`. Must
    /// contain `render-manifest.v2.json` and the bakabox runtime
    /// assets under `_albedo/`.
    pub dist_dir: PathBuf,
    /// Bind host. Same default as `albedo dev` (`127.0.0.1`).
    pub host: String,
    /// Bind port. Same default as `albedo dev` (3000).
    pub port: u16,
    /// Dev mode — enables the error overlay + slot-preserving HMR (the dev
    /// `/_albedo/dev/*` endpoints and the shell script injection) on top of the
    /// production streaming pipeline. `false` for `albedo serve`; `albedo dev`
    /// boots this same pipeline with it `true`.
    pub dev_mode: bool,
    /// Push rebuilds to open pages (hot reload). Only meaningful with
    /// `dev_mode`; `albedo dev --no-hmr` turns it off, and the watcher still
    /// rebuilds — the page is refreshed by hand.
    pub hmr: bool,
    /// APERTURE · the app's declared external sources, from the config's
    /// `sources` block.
    ///
    /// Empty means the app declared none, and no outbound host is allowlisted.
    /// Kept as declarations rather than a built registry so the failure surfaces
    /// here, at boot, naming the offending source — and lowering needs the real
    /// environment, which only exists here.
    pub sources: BTreeMap<String, dom_render_compiler::aperture::SourceDecl>,
    /// The environment variables server code may read, from the config's `env`.
    pub env: Vec<String>,
    /// Who may sign people in, from the config's `auth` block. Kept as the
    /// declaration for the same reason `sources` is.
    pub auth: dom_render_compiler::auth::AuthDeclaration,
    /// Origins an action may redirect to — the config's `redirects`.
    pub redirects: Vec<String>,
    /// TLS + ACME, already resolved from flags and environment by the CLI.
    ///
    /// Carried rather than read from the environment here, so the flag surface
    /// is what decides and this module has one input instead of two that could
    /// disagree.
    pub tls: crate::tls::TlsSettings,
}

impl ProductionServerOptions {
    /// Derive the standard option shape from a resolved dev contract.
    /// Mirrors the layout the build pipeline emits — `.albedo/dist/`
    /// under the project root, source files under `contract.root`.
    pub fn from_contract(contract: &ResolvedDevContract) -> Self {
        let dist_dir = contract.project_dir.join(".albedo").join("dist");
        Self {
            project_dir: contract.project_dir.clone(),
            source_root: contract.root.clone(),
            dist_dir,
            host: contract.server.host.clone(),
            port: contract.server.port,
            // `albedo serve` is production by default; `albedo dev` flips this on
            // via `ProductionServerOptions { dev_mode: true, .. }`.
            dev_mode: false,
            hmr: contract.hmr.enabled,
            sources: contract.sources.clone(),
            env: contract.env.clone(),
            auth: contract.auth.clone(),
            redirects: contract.redirects.clone(),
            // The environment is the fallback; a caller with flags overwrites
            // this before booting.
            tls: crate::tls::TlsSettings::from_env(),
        }
    }
}

/// Construct an [`AlbedoServer`] from a built project on disk.
///
/// The caller is responsible for running `albedo build` first — this
/// function assumes `dist_dir/render-manifest.v2.json` exists.
/// Failures surface as [`RuntimeError`] so the CLI can print a clean
/// "did you run `albedo build`?" hint.
///
/// Steps:
///
/// 1. Load the build-time [`RendererRuntime`] from `dist_dir`. The manifest carries pre-rendered
///    Tier-B HTML + opcodes from Stream B, so the streaming handler ships them verbatim without
///    re-rendering.
/// 2. Synthesise one `RouteSpec` per manifest route so the manifest- streaming arm of
///    [`AlbedoServer::dispatch`] activates. The `handler` id is a non-resolving placeholder — the
///    streaming path bypasses [`AppConfig.routes`]'s `handler` lookup when
///    `should_use_manifest_streaming` returns true.
/// 3. Load every JSX/TSX module via [`CompiledProject::load_from_dir`] and register it through
///    [`AlbedoServerBuilder::register_compiled_project`]. Every Phase K `onClick` plus every Stream
///    C TS `action()` declaration becomes a live `ActionHandler` keyed by its FNV-1a-32 id.
/// 4. Mount `public/` directories: user-authored first, then the build-time mirror under
///    `dist/public`, then the dist root itself so the bakabox runtime files at `dist/_albedo/*.js`
///    resolve at `/_albedo/*`.
pub fn boot_production_server(
    opts: &ProductionServerOptions,
) -> Result<AlbedoServer, RuntimeError> {
    boot_inner(opts, None)
}

/// Boot a fresh server that **reuses** an existing [`LiveRuntime`] — the dev
/// reload path. The rebuilt world's adapters, streaming state, and topic
/// pre-registration resolve against the same broadcast registry (keeping
/// hydrated topic values + open subscribers) as the running server, so a hot reload swaps build
/// output without discarding live state. See `DevReloadHandle::reload`.
pub(crate) fn boot_production_server_reusing(
    opts: &ProductionServerOptions,
    live: LiveRuntime,
) -> Result<AlbedoServer, RuntimeError> {
    boot_inner(opts, Some(live))
}

/// Re-root any relative TLS path onto the project directory.
///
/// A path from the environment is as likely to be written relative to the app
/// (`certs/site.pem`) as absolute, and resolving it against the shell would
/// make `albedo serve <dir>` fail from anywhere but inside the project.
fn absolutise_tls(
    settings: crate::tls::TlsSettings,
    project_dir: &std::path::Path,
) -> crate::tls::TlsSettings {
    let rebase = |value: Option<String>| {
        value.map(|raw| {
            let path = PathBuf::from(raw.trim());
            if path.is_absolute() || path.as_os_str().is_empty() {
                path.display().to_string()
            } else {
                project_dir.join(path).display().to_string()
            }
        })
    };
    let acme_cache = crate::tls::acme_cache(settings.acme_cache.as_deref(), project_dir);
    crate::tls::TlsSettings {
        cert_path: rebase(settings.cert_path),
        key_path: rebase(settings.key_path),
        acme_cache: Some(acme_cache.display().to_string()),
        ..settings
    }
}

fn boot_inner(
    opts: &ProductionServerOptions,
    live: Option<LiveRuntime>,
) -> Result<AlbedoServer, RuntimeError> {
    // Before anything builds an engine: a realm reads these when it is made.
    let missing = dom_render_compiler::runtime::server_env::declare(&opts.env, |name| {
        std::env::var(name).ok()
    })
    .map_err(|err| {
        RuntimeError::ServerStartup(format!("invalid `env` list in albedo.config: {err}"))
    })?;
    if !missing.is_empty() {
        return Err(RuntimeError::ServerStartup(format!(
            "albedo.config.ts declares {} in `env`, and {} not set here. Set {}, or write it \
             with a `?` at the end if the app can run without it. `.env` is read by `albedo dev` \
             and `albedo test`; a production server takes its values from the environment",
            missing.join(", "),
            if missing.len() == 1 {
                "it is"
            } else {
                "they are"
            },
            if missing.len() == 1 { "it" } else { "them" },
        )));
    }

    if !opts.dist_dir.is_dir() {
        return Err(RuntimeError::ServerStartup(format!(
            "build output directory '{}' is missing — run `albedo build` first",
            opts.dist_dir.display()
        )));
    }

    let renderer = RendererRuntime::from_artifacts_dir(opts.dist_dir.clone())?;

    // Every URL in the manifest becomes a GET route whose dispatch
    // hits the manifest-streaming arm. `entry_module: Some(_)` is
    // load-bearing — `should_use_manifest_streaming` rejects routes
    // with `entry_module.is_none()`. The handler id never resolves,
    // and that's fine: the streaming arm runs before the handler
    // lookup.
    let routes: Vec<RouteSpec> = renderer
        .manifest()
        .routes
        .keys()
        .map(|path| RouteSpec {
            name: format!("albedo:manifest:{path}"),
            method: HttpMethod::Get,
            path: path.clone(),
            handler: "albedo-manifest-streaming".to_string(),
            entry_module: Some(path.clone()),
            props_loader: None,
            middleware: Vec::new(),
            auth: None,
        })
        .collect();

    // npm bundles come from the build output when it left usable ones there, so
    // serving does not need `node_modules` — see `bundler::npm_prebuilt`. It
    // falls back to bundling when the file is absent or does not match this
    // source tree, which is what dev and a from-source boot rely on.
    let compiled =
        CompiledProject::load_from_dir_with_prebuilt_npm(&opts.source_root, &opts.dist_dir)
            .map_err(|err| {
                RuntimeError::ServerStartup(format!(
                    "failed to load source tree at '{}': {err}",
                    opts.source_root.display()
                ))
            })?;

    let mut app_config = AppConfig {
        server: ServerConfig {
            host: opts.host.clone(),
            port: opts.port,
            // Where the certificate is — if there is one — is a property of the
            // deployment, so it comes from the environment rather than from the
            // committed config. `TlsSettings::default()` is plain HTTP, which
            // is what every deployment did before this existed.
            //
            // Absolutised here because this boot
            // path carries no renderer config, so the server could not derive
            // the project from an artifacts directory and a relative path
            // would fall back to the process CWD.
            tls: absolutise_tls(opts.tls.clone(), &opts.project_dir),
            ..ServerConfig::default()
        },
        renderer: None,
        layouts: Vec::new(),
        routes,
    };
    // The environment's timeouts and WebTransport settings. Host and port are
    // not taken here: they have CLI flags, and the environment is layered under
    // those when the contract is resolved (`dev::contract`), not over them.
    app_config.apply_tuning_env_overrides_from("ALBEDO_", |key| std::env::var(key).ok())?;

    // A1 · run compiled action bodies through the QuickJS executor in
    // production. T-0077 · the pool starts with ONE warm engine and grows up to
    // the host's parallelism only when checkouts queue; engines idle for
    // `SERVE_IDLE_RETIRE` are dropped again. Inside a container or VM,
    // `available_parallelism` follows the CPU quota, so the host sets the
    // ceiling. Must be enabled BEFORE `register_compiled_project`, which captures the pool into
    // every action adapter. The QuickJS path is at full correctness parity with
    // the pure-Rust interpreter (counter + broadcast tests) and additionally
    // runs loops/`try`/array methods that the pure-Rust path rejects.
    let action_engine_pool_size =
        std::thread::available_parallelism().map_or(1, std::num::NonZero::get);

    // Lowered with the real environment: a `{ env: … }` naming an unset variable
    // is knowable here and nowhere earlier.
    let auth_registry = opts.auth.lower().map_err(|err| {
        RuntimeError::ServerStartup(format!("invalid `auth` block in albedo.config: {err}"))
    })?;

    // ── every build-time-checkable defect, in one call ────────────────────
    //
    // 🔑 These were four inline blocks here, which meant `albedo build` — the
    // thing CI runs — passed apps that `albedo serve` refused, and a broken
    // build failed at container start instead of in the pipeline that made it.
    // They live in `dom_render_compiler::preflight` now and are called from
    // both, because two spellings of a rule disagree on exactly the inputs that
    // matter.
    //
    // Each one closes a failure that was silent: HTTP 200 with something
    // missing and nothing said anywhere. See that module for the table.
    let served: Vec<String> = renderer.manifest().routes.keys().cloned().collect();
    if let Err(report) =
        dom_render_compiler::preflight::check(&compiled, &served, Some(renderer.manifest()))
    {
        return Err(RuntimeError::ServerStartup(report));
    }

    // AUTH § 4 · the third meeting of a declaration and the code that has to
    // satisfy it. A route's `export const auth` and the `auth` block are each
    // well-formed alone; only together do they say whether the gate can ever be
    // opened. Checked after the registry is lowered (it is what "are there
    // providers" asks) and before the listener binds, so a route nobody could
    // ever reach fails the boot instead of serving a permanent refusal.
    if let Err(problems) = dom_render_compiler::manifest::validate_route_auth(
        &compiled,
        !auth_registry.is_empty(),
        &auth_registry.roles,
    ) {
        return Err(RuntimeError::ServerStartup(format!(
            "route `auth` declarations cannot be satisfied:\n  - {}",
            problems.join("\n  - ")
        )));
    }

    // A component calling `github.repo({ owner })` without `name` is well-formed
    // TSX and a valid `sources` block; only here can the two be compared. Left
    // unchecked its slot stays empty forever, with no error anywhere.
    //
    // Lowered with the **real** environment, unlike `DevConfig::validate`'s
    // structural pass: a `bearerEnv` naming an unset variable is fatal here and
    // merely unknowable on a build machine.
    //
    // An `auth` block names hosts too: a provider's published keys are fetched
    // over this same client, so its host belongs in the same allowlist. That
    // matters for a provider on a private address, which is refused unless it is
    // declared.
    let auth_egress_hosts = auth_registry.egress_hosts();
    let source_reader = if opts.sources.is_empty() && auth_egress_hosts.is_empty() {
        None
    } else {
        let reader = dom_render_compiler::aperture::SourceReader::from_declarations(
            &opts.sources,
            if opts.dev_mode {
                dom_render_compiler::aperture::EgressMode::Dev
            } else {
                dom_render_compiler::aperture::EgressMode::Serve
            },
            |name| std::env::var(name).ok(),
            &auth_egress_hosts,
        )
        .map_err(|err| {
            RuntimeError::ServerStartup(format!("invalid `sources` block in albedo.config: {err}"))
        })?;
        Some(std::sync::Arc::new(reader))
    };

    {
        let registry = source_reader.as_ref().map(|reader| reader.registry());
        let empty = dom_render_compiler::aperture::SourceRegistry::default();
        if let Err(problems) = dom_render_compiler::aperture::validate_source_bindings(
            &compiled.source_bindings(),
            registry.map_or(&empty, |registry| registry.as_ref()),
        ) {
            return Err(RuntimeError::ServerStartup(format!(
                "`sources` block and component reads disagree:\n  - {}",
                problems
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n  - ")
            )));
        }
    }

    // The wire carries a `u32` hash of a topic name. Two colliding names would
    // each get their own entry and the same wire slot, each one's subscribers
    // receiving the other's frames, with nothing anywhere reporting it.
    if let Err(problems) =
        dom_render_compiler::runtime::check_topic_slot_ids(&compiled.shared_slot_topics())
    {
        return Err(RuntimeError::ServerStartup(format!(
            "broadcast topics collide on the wire:\n  - {}",
            problems.join("\n  - ")
        )));
    }

    // Regenerate the editor's view of the declared sources. Types only: nothing
    // imports this at runtime, so a failed write costs autocomplete, never a
    // boot. `.albedo/` is the dist dir's parent, and the scaffold's tsconfig
    // already loads `.albedo/**/*.d.ts`.
    if let Some(albedo_dir) = opts.dist_dir.parent() {
        // No declarations means the file is removed: one left over from a previous
        // config would declare routes that no longer exist, and it carries the
        // `useSharedSlot` overload that consumes them.
        //
        // Generated from the **lowered registry** rather than `opts.sources`, so
        // the argument lists are printed from the same `lower_path` output the
        // resolver mints identities from. See `aperture::typegen`.
        let sources_dts_path = albedo_dir.join("sources.d.ts");
        match source_reader.as_ref() {
            Some(reader) => {
                let dts = dom_render_compiler::aperture::emit_sources_dts(reader.registry());
                let _ = std::fs::create_dir_all(albedo_dir);
                let _ = std::fs::write(&sources_dts_path, dts);
            }
            None => {
                let _ = std::fs::remove_file(&sources_dts_path);
            }
        }
    }

    // APERTURE · § 11 R8. The manifest's `build_id` is derived from the build's
    // inputs, so it survives a restart of the same build and changes on a
    // rebuild — which is exactly what a journal resumed from disk (A3) has to
    // compare against. Read before `renderer` is moved into the builder.
    let build_id = renderer.manifest().build_id.clone();

    let mut builder = AlbedoServerBuilder::new(app_config)
        .with_build_id(build_id)
        .with_renderer_runtime(renderer)
        .with_dev_mode(opts.dev_mode)
        .with_hmr(opts.hmr)
        // The inspector is a development surface: `albedo dev` only.
        .with_inspector(opts.dev_mode)
        // ALBEDO's own per-request server-compute time (ns/µs): on for `dev`
        // and the interactive dashboard, opt-in for a server writing to a log.
        // See `crate::timing::request_timings_default`.
        .with_request_timings(crate::timing::request_timings_default(opts.dev_mode))
        .with_elastic_quickjs_engine_pool(crate::engine_pool::PoolBounds::serve(
            action_engine_pool_size,
        ));

    // Dev reload only: reuse the running server's live singletons so the
    // rebuilt world shares its broadcast registry rather than minting an
    // empty one. Must precede `register_compiled_project`, which clones
    // the bundle into every adapter. A first boot passes `None` and mints fresh.
    if let Some(live) = live {
        builder = builder.with_live_runtime(live);
    }

    // APERTURE · after `with_live_runtime`, so a dev reload installs onto the
    // runtime it is actually reusing rather than onto a fresh one that is about
    // to be replaced.
    builder = builder.with_source_reader(source_reader);

    // AUTH · same placement, same reason: after `with_live_runtime`, so a dev
    // reload carries the identity path onto the runtime it is actually reusing.
    builder = builder.with_auth_registry(auth_registry);
    // Where actions may redirect, lowered here so a bad entry stops the boot by
    // name instead of refusing requests later for a reason nobody can see.
    let redirects = crate::redirects::RedirectPolicy::new(&opts.redirects).map_err(|err| {
        RuntimeError::ServerStartup(format!("invalid `redirects` in albedo.config: {err}"))
    })?;
    builder = builder.with_redirects(redirects);
    let mut builder = builder.register_compiled_project(Arc::new(compiled));

    builder = builder.with_image_copies_in(opts.project_dir.join(".albedo/cache/images"));
    let user_public = opts.project_dir.join("public");
    if user_public.is_dir() {
        builder = builder.with_public_dir(user_public);
    }
    let dist_public = opts.dist_dir.join("public");
    if dist_public.is_dir() {
        builder = builder.with_public_dir(dist_public);
    }
    // Phase P · post-P wire-through — `<dist>` is intentionally NOT
    // mounted as a public_dir. The previous design served bakabox
    // runtime assets from `<dist>/_albedo/*` via the public mount,
    // but that also exposed `<dist>/index.html` at `/`, which
    // shadowed the manifest-streaming arm for the root route. The
    // runtime assets now route through `dispatch_albedo_asset` in
    // `AlbedoServer::dispatch`, served from the binary's embedded
    // templates — same source as the dev path's `dev_static_asset`.

    builder.build()
}

#[cfg(test)]
mod tests {
    use super::absolutise_tls;
    use crate::tls::{TlsSettings, DEFAULT_ACME_CACHE_DIR};
    use std::path::{Path, PathBuf};

    fn cache(configured: Option<&str>) -> Option<PathBuf> {
        let settings = TlsSettings {
            acme_cache: configured.map(str::to_string),
            ..TlsSettings::default()
        };
        absolutise_tls(settings, Path::new("/srv/app"))
            .acme_cache
            .map(PathBuf::from)
    }

    /// Losing the ACME account means re-issuing, and Let's Encrypt allows 5
    /// duplicate certificates per week, so a restart from the wrong directory
    /// would be a lockout measured in days.
    #[test]
    fn the_acme_cache_belongs_to_the_project_not_the_shell() {
        let project = PathBuf::from("/srv/app");
        assert_eq!(cache(None), Some(project.join(DEFAULT_ACME_CACHE_DIR)));
        assert_eq!(cache(Some("certs/acme")), Some(project.join("certs/acme")));
        let absolute = std::env::temp_dir().join("acme");
        assert_eq!(cache(absolute.to_str()), Some(absolute));
    }
}
