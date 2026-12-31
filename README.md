# ALB'DO Core

[![CI](https://github.com/Sen-Bishal/albedo-core/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/Sen-Bishal/albedo-core/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Sen-Bishal/albedo-core?include_prereleases&sort=semver)](https://github.com/Sen-Bishal/albedo-core/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](./LICENSE.md)

React-shaped components, compiled and served by one binary written in Rust, with
no Node.js in the request path.

The compiler decides *per component* how much client JavaScript it needs, often
none. Pages, forms, endpoints, live updates, HTTPS and deployment are in the
binary. Your data and your accounts stay with the services you already use:
Supabase, Firebase, Neon, Clerk, Auth0, or anything with an HTTP API.

Everything below is implemented and exercised by the test suite. What is not
supported is listed under [Limitations](#limitations), and the build refuses a
configuration that would depend on it rather than shipping something that
silently does nothing.

New here, or not a developer? The [developer's note](./DEVELOPERS_NOTE.md) says in plain
words what this is for, where it started and where it is going.

---

## Install

One command picks the build for your machine, checks it against the release's
`SHA256SUMS`, and puts `albedo` on your `PATH`. No admin rights, no telemetry.

Linux:

```sh
curl -fsSL https://github.com/Sen-Bishal/albedo-core/releases/download/v1.1.0-rc.6/install.sh | ALBEDO_VERSION=v1.1.0-rc.6 sh
```

Windows (PowerShell):

```powershell
$env:ALBEDO_VERSION = "v1.1.0-rc.6"; irm https://github.com/Sen-Bishal/albedo-core/releases/download/v1.1.0-rc.6/install.ps1 | iex
```

These commands name the version because every release so far is a pre-release,
and GitHub's "latest" link only points at full releases.

Or download a file from the
[releases page](https://github.com/Sen-Bishal/albedo-core/releases):

| Platform | File |
|---|---|
| Windows x64 | `albedo-core-<version>-WNDWS-X86_64-INSTALLER.msi` (per-user installer, adds `albedo` to `PATH`) or the `.zip` |
| Linux x64 | `albedo-core-<version>-LNUX-GNU-X86_64.tar.gz` (glibc 2.35+: Ubuntu 22.04, Debian 12 or newer) |
| Linux arm64 | `albedo-core-<version>-LNUX-GNU-AARCH64.tar.gz` (same glibc floor) |

There is no macOS build yet.

Docker: `ghcr.io/sen-bishal/albedo-core:<version>` (linux/amd64 and linux/arm64) is
the runtime image `albedo ship --target docker` builds on.

This is an early release: it works, it has rough edges, and
[Limitations](#limitations) lists the ones we know about. Every file has a
`.sha256` beside it. The archives contain the `albedo` binary and shell
completions. Check the install with:

```sh
albedo --version
```

Shell completions: `albedo completions <bash|zsh|fish|powershell>`.

## Quick start

```sh
albedo init my-app
```

```sh
cd my-app && albedo dev
```

The new app has a page, a form, an endpoint, a page that reads from another
service, and tests for them.

Guides: [Supabase](./docs/supabase.md) · [Firebase](./docs/firebase.md) ·
[Neon](./docs/neon.md) · [moving from Next.js](./docs/from-nextjs.md) ·
[pictures, fonts, languages, search engines](./docs/site.md)

| Command | What it does |
|---|---|
| `albedo init <dir>` | Create a new app |
| `albedo dev` | Development server with hot reload and the error overlay |
| `albedo build` | Production build; fails on anything `serve` would refuse |
| `albedo serve` | Build and serve in production mode |
| `albedo ship --target <binary\|docker\|fly\|static>` | Package the app for deployment |
| `albedo doctor` | Report what the compiler decided about each route, and why |
| `albedo budget` | Check the build against the tier byte budget |
| `albedo test` | Run every `*.test.tsx` against the app's own server |
| `albedo files <dir>` | Serve a directory as static files |
| `albedo --version` | Print the version |

---

## What's included

### Compiler and rendering

- `.tsx`/`.jsx` parsed with SWC and rendered to HTML.
- **Three-tier classification, decided at build time, with nothing to
  configure** (see [How rendering is decided](#how-rendering-is-decided)).
- File-based routing, nested `layout.tsx` composition, and dynamic routes
  (`/post/[id]`, `/docs/[...rest]`). A page receives `params`, `query` and
  `user`.
- `error.tsx` / `loading.tsx` boundaries, and `async` pages that `await fetch(...)`
  or a service's SDK.
- **Endpoints**: a `.ts` file under `src/routes/` exporting `GET`, `POST`, …
  answers with a `Response`, for other programs to call.
- Global CSS and CSS modules, `<title>` and meta tags, `generateMetadata`.
- `<Image>`, which sends a JPEG or PNG at the size it shows; pages written in
  Markdown and MDX.
- `useState` / `useEffect` / `useRef` / `useMemo` / `useCallback` /
  `useContext` / `useId`, `forwardRef`, `createPortal` and `cloneElement`.
  `useContext` resolves a Provider's value during the server render.
- Server `action()` handlers and SSR run under an embedded JS engine (QuickJS),
  so real JavaScript — loops, `try`, array methods — works, and a broken
  construct fails loudly instead of rendering null. Each engine's realm is
  rebuilt after any checkout on which third-party code ran.
- npm dependencies bundled at build time for SSR and actions; `node_modules` is
  not needed at runtime.

### Live data

- `useSharedSlot("topic")` reads a value every open page shares, and
  `broadcast("topic", next)` in an action changes it. An element's text,
  `<b>{count}</b>` or `<p>now {count || 0}</p>`, updates in every open tab with no
  polling and no subscription code. In a browser component, so does everything it
  draws, lists too.
- The value lives in the server's memory. It is there until the process
  restarts, and belongs in your data service if it has to outlast that.
- A client subscribes to the route it is on, not to every topic in the app.

### Accounts and forms

- **Accounts kept elsewhere**: Supabase, Firebase, Clerk, Auth0, or any service
  that signs its tokens with published keys. The server checks the token on every
  request, `user` is set on pages, actions and endpoints, and `accessToken()` is
  the token to send on to that service.
- Route gating with `export const auth = "required"`; strangers are redirected
  to the declared sign-in route. The gate covers every action and `on*` handler
  the page renders, wherever it is declared; a named action rendered on pages
  with different gates fails the build.
- **Forms work with JavaScript disabled**, with CSRF protection on every
  same-origin POST form and errors shown beside their fields.
- GCRA rate limiting per caller, on by default.

### Middleware

- `src/middleware.ts` (Next-shaped `matcher` + default export) can refuse,
  redirect or rewrite a request. It cannot grant one: the route's own gate runs
  after it.

### Calling the outside world

- **`await fetch(...)` works inside a page, action, endpoint or middleware** —
  written as plain JavaScript. The server suspends the body, resolves the request, and
  replays it against a journal, so a completed call is not repeated.
  Calls started together (`Promise.all`) go out together.
- **Service SDKs run in those bodies.** The server's JavaScript has the web APIs
  they are written against: `Request`, `Response`, `Headers`, `URL`, `FormData`,
  `Blob`, `File`, `AbortController`, `crypto`, timers and `structuredClone`. The published
  Supabase, Firebase (`firebase/firestore/lite`) and Neon
  (`@neondatabase/serverless`, over HTTP) clients are tested against a local
  mock of each service, not against live accounts.
- A declared `sources` block makes a remote endpoint a topic: it refreshes,
  paints like any other slot, and generates types into `.albedo/sources.d.ts`.
- An **egress policy enforced inside the DNS resolver**: a `fetch()` to a
  private, loopback or link-local address — the cloud metadata endpoint among
  them, in every spelling (IPv4-mapped, NAT64, 6to4) — is refused unless its
  host is declared as a source `base`. Being inside the resolver, it cannot be
  walked around by DNS rebinding, by an IP-literal URL, or by a redirect
  (redirects are refused outright). It is **not** an allowlist of public hosts:
  an undeclared public host is reachable. `albedo dev` allows loopback and
  private addresses so local services work, and still refuses the metadata
  range.
- Response caching, single-flight coalescing, conditional requests, derived
  idempotency keys, a per-host upstream budget, and a request deadline.
  Outbound response bodies are limited to 8 MiB, including streamed responses.

### Operations

- One binary. `albedo ship --target binary` produces a self-contained
  executable; `--target docker` and `--target fly` write the deployment files.
- HTTPS in-process from a certificate you provide, or from Let's Encrypt with
  `albedo serve --domain app.example.com` (TLS-ALPN-01, port 443).
- Graceful shutdown on `SIGTERM`/Ctrl-C: in-flight requests and live streams
  drain within a deadline.
- Prometheus metrics on a separate listener (`ALBEDO_METRICS_ADDR`).
- Correct client addresses behind a load balancer (`ALBEDO_TRUSTED_PROXIES`).
- Probes: `/_albedo/health` (the process answers) and `/_albedo/ready` (503
  while shutting down).
- Access log: `ALBEDO_ACCESS_LOG=json` writes one JSON line per request, named
  by the `x-request-id` every response carries.

---

## Configuration

An app is configured by `albedo.config.ts` at its root; `albedo init` writes a
commented one. The top-level blocks:

| Block | Declares |
|---|---|
| `server` | Bind host and port |
| `env` | Environment variables server code may read as `process.env.NAME`; browser code that reads one fails the build |
| `auth` | The outside login service, and the sign-in route (`login`) |
| `sources` | External HTTP endpoints read as topics |

Secrets are declared as `{ env: "VARIABLE" }` and read at boot, never written
into the config file.

### Environment variables

| Variable | Purpose |
|---|---|
| `ALBEDO_SERVER_HOST`, `ALBEDO_SERVER_PORT` | Bind address; `--host` / `--port` override |
| `ALBEDO_PUBLIC_ORIGIN` | The origin browsers use (`https://app.example.com`). Required behind a proxy or in a container |
| `ALBEDO_TLS_CERT`, `ALBEDO_TLS_KEY` | PEM certificate and key for in-process HTTPS |
| `ALBEDO_ACME_DOMAIN` | Comma-separated domains to obtain a Let's Encrypt certificate for (`--domain`) |
| `ALBEDO_ACME_CONTACT` | Let's Encrypt account contact (`--acme-contact`) |
| `ALBEDO_ACME_CACHE` | Where the ACME account and certificates are cached (`--acme-cache`) |
| `ALBEDO_ACME_STAGING` | Use the Let's Encrypt staging CA — rehearse with this first (`--acme-staging`) |
| `ALBEDO_ACCESS_LOG` | `json` for one line per request on stdout; `off` (default) |
| `ALBEDO_TRUSTED_PROXIES` | Comma-separated addresses or CIDR ranges whose `X-Forwarded-For` is believed |
| `ALBEDO_INSTANCES` | Number of processes sharing app-wide rate budgets (default 1) |
| `ALBEDO_METRICS_ADDR` | Serve Prometheus metrics on this address (off when unset) |
| `ALBEDO_REQUEST_TIMEOUT_MS` | Per-request deadline (default 15000) |
| `ALBEDO_SHUTDOWN_TIMEOUT_MS` | Drain deadline on shutdown (default 5000) |
| `ALBEDO_REQUEST_TIMINGS` | `1` to print a timing line per request when stdout is not a terminal |
| `ALBEDO_SANDGATE_BYTECODE` | `0` disables the cached-bytecode fast path for npm packages |
| `ALBEDO_NO_TUI` | Disable the interactive terminal dashboard |
| `NO_COLOR` | Disable coloured output |
| `RUST_LOG` | Log filter for structured logs, e.g. `albedo=info` |

---

## Limitations

- **Nothing is stored here.** `broadcast` values are in one process's memory: a
  restart clears them, and two processes do not share them.
- **What the server draws follows a shared value only in an element that holds
  nothing but text**: `<p>now {count || 0}</p>`, `<p>{job.done} of {job.all}</p>`. A
  list, a sum, a second shared value, a prop or another element in there, and it stays
  as it was until the page is loaded again. Put the value in a `<span>` of its own, or
  draw it in a browser component (one with an effect): everything that draws follows,
  lists too.
- **State held on the server** (a component with `useState` that also calls
  `useSharedSlot` or `broadcast`) shows a change only where it stands alone:
  `<b>{n}</b>`, not `at {n}`.
- **Accounts kept elsewhere** last as long as the service's token: signing
  someone out there takes effect here when their token expires.
- **Some configuration belongs to the full ALB'DO** and is refused at build by
  name: `forge` collections, accounts kept here (password, magic link, OAuth),
  `uploads`, jobs, webhooks and `email`.
- **Action names must be unique across modules.** Duplicate names or wire ID
  collisions fail the build and name both handlers.
- **Server JavaScript has no WebSocket connections and no streams.** An SDK
  feature built on one of them, such as Supabase Realtime, runs in the browser
  instead. A file goes through an endpoint, whole, up to 10 MiB.
- **A page cannot answer 404 or redirect** from its own code: its status is sent
  before it renders. Middleware, actions and endpoints can.
- **Pages that call out run again from the top** each time an answer arrives, with
  earlier answers replayed, so calls that do not need each other belong in one
  `Promise.all`.
- **A click that runs on the server** (one that calls `broadcast`) **cannot read the
  component's props**, or sit inside a `map` or after `&&`. It has the component's
  state, imports, module constants and `user`. The build refuses the rest by name;
  send the value with a form and check it in the action.
- **A browser component cannot call an action as a function.** The build says so.
  Post a form to the action, or `fetch` an endpoint.
- **Markup between an interactive component's tags** (`<Panel><b>…</b></Panel>`) does
  not reach it from a page. Pass text in a prop, or draw it inside the component.
- **`useContext` goes before the first `await`** in an async component. After it the
  render stops with an error that says so; read the value first, or pass it down as
  a prop.
- No published benchmark against other tools.

---

## How rendering is decided

The compiler reads each component at build time and decides who owns its
state — and therefore how much, if any, component JavaScript ships.

```
Tier A   no state at all                           →  markup only, zero JS
Tier B   state owned by the server (shared,        →  markup only, zero component JS;
         or computed per request)                     updates arrive as opcodes
Tier C   state owned by the client alone           →  a compiled island
```

The decision is a property of the code, not an annotation. Adding `useState`
to a Tier A component moves it at the next build; removing it moves it back.

## The pipeline

```
  COMPILE  ·  albedo build / dev
  ────────────────────────────────────────────────────────────────────
   src/**.tsx
       │
       ▼
   scan ──► parse ──► analyse ──► transform ──► IR + wire encode
  scanner.rs  parser.rs  analysis/   transforms/      ir/
                            │
                            └── the tier decision (A / B / C)
                                and the escape analysis under it
       │
       ▼
   RenderManifestV2  +  islands  +  .d.ts codegen
      manifest/          bundler/

  SERVE  ·  albedo serve / dev
  ────────────────────────────────────────────────────────────────────
   request
       │
       ▼
   route match ──► auth: token → Principal ──► policy gate
    routing/            auth/                    auth/declare.rs
       │
       ▼
   render ──┬── Tier A ──► pure-Rust evaluator      ──► HTML, no JS
            └── Tier B/C ─► QuickJS engine          ──► HTML + island
    runtime/                runtime/quickjs_engine.rs
       │
       │  an action: broadcast(topic, value)
       ▼
   topic value ──► delta ──► live clients
    runtime/broadcast.rs      PHOSPHOR lane
```

---

## Repository layout

```
src/
  scanner.rs        project scan
  parser.rs         SWC JSX/TSX parser
  effects.rs        effect analysis → tier decision
  analysis/         classification, escape analysis
  transforms/       JSX rewrites, shared slots, actions
  ir/               canonical IR, opcode + wire format
  manifest/         build manifest + shell composition
  bundler/          classify → plan → rewrite → emit
  runtime/          render kernel, QuickJS engine, broadcast
  auth/             outside login: token checks, principal, route policy
  endpoints.rs      endpoint files: exported methods and gates
  middleware/       middleware declaration and matching
  aperture/         outbound HTTP client, egress policy, cache, journal
  routing/          route matching, dynamic segments
  doctor/           the reach matrix behind `albedo doctor`
  shutter/          GCRA rate limiting
crates/
  albedo-server/    axum + tokio HTTP runtime, the `albedo` binary
  albedo-node/      Node-API bridge (napi)
scaffold/           what `albedo init` writes
docs/               guides for the services and for moving from Next.js
install/            the install scripts and the runtime image
installer/          the Windows MSI source
release-notes/      one file per release
tests/              integration, conformance, and wire fixtures
fuzz/               cargo-fuzz targets for the wire decoders
```

## Documentation

- [`legend.md`](./legend.md) — a reviewer's map: the core idea, the end-to-end
  dataflow, and a file-by-file guide to what controls what. **Start here if you
  are reading the source.**
- [`CONTRIBUTING.md`](./CONTRIBUTING.md) — branching, the checks CI runs, and
  the pre-commit hook.
- [`SECURITY.md`](./SECURITY.md) — what is in scope and how to report privately.

---

## Credits

Built by [Bishal Sen](https://github.com/Sen-Bishal) — compiler, runtime, and
everything else in `src/`.
**Paushali Banerjee** — COO and co-founder; operations, and the reason any of
this reaches anyone.

Copyright © 2026 Albedo Technologies Private Limited.
Released under the [MIT License](./LICENSE.md).
