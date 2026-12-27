// ALBEDO ambient JSX types.
//
// Replaces the previous `[k: string]: any` placeholder with concrete
// per-element attribute shapes so authors get autocompletion, error-checked
// event handlers, and red squiggles when a typo lands. The DOM surface is
// narrowed to what bakabox actually applies; properties the client can't
// render are intentionally absent so TypeScript fails fast.

declare namespace JSX {
  // Every JSX render path produces an opaque "element"; userland never
  // needs to access internals, so the alias stays empty.
  interface Element {}
  interface ElementClass {}
  interface ElementAttributesProperty {}
  interface ElementChildrenAttribute {
    children: AlbedoChildren;
  }

  // ── Shared types ────────────────────────────────────────────────

  type AlbedoChild =
    | string
    | number
    | boolean
    | null
    | undefined
    | Element
    | AlbedoChild[];
  type AlbedoChildren = AlbedoChild | AlbedoChild[];

  // Link/form data attributes are reserved by the renderer.
  // Authors may add custom `data-*` attributes via the index signature.
  type DataAttributes = { [key: `data-${string}`]: string | number | boolean };
  type AriaAttributes = { [key: `aria-${string}`]: string | number | boolean };

  // Event handler shape used across every host element.
  type EventHandler<E extends Event = Event> = (event: E) => void;

  // A form control's own events, whose `target` is the control.
  type ControlHandler<T, E extends Event = Event> = (
    event: E & { readonly target: T; readonly currentTarget: T },
  ) => void;

  // The base properties every JSX element accepts.
  interface AlbedoBaseAttributes extends DataAttributes, AriaAttributes {
    // Framework-reserved props: exactly `key`, `ref` and `children`. The
    // renderer consumes them and they never reach the DOM. `key` in
    // particular is not decoration: keyed-list reconciliation uses it to
    // keep untouched rows' DOM nodes across a write, so a `.map()` over a
    // slot needs it.
    key?: string | number;
    ref?: unknown;
    children?: AlbedoChildren;
    id?: string;
    class?: string;
    className?: string;
    style?: string | Record<string, string | number>;
    title?: string;
    role?: string;
    tabIndex?: number;
    hidden?: boolean;
    lang?: string;
    dir?: 'ltr' | 'rtl' | 'auto';
    // Mouse + pointer events — the subset bakabox dispatches today.
    onClick?: EventHandler<MouseEvent>;
    onDblClick?: EventHandler<MouseEvent>;
    onDoubleClick?: EventHandler<MouseEvent>;
    onMouseDown?: EventHandler<MouseEvent>;
    onMouseUp?: EventHandler<MouseEvent>;
    onMouseEnter?: EventHandler<MouseEvent>;
    onMouseLeave?: EventHandler<MouseEvent>;
    onMouseMove?: EventHandler<MouseEvent>;
    onPointerDown?: EventHandler<PointerEvent>;
    onPointerUp?: EventHandler<PointerEvent>;
    // Keyboard events.
    onKeyDown?: EventHandler<KeyboardEvent>;
    onKeyUp?: EventHandler<KeyboardEvent>;
    onKeyPress?: EventHandler<KeyboardEvent>;
    // Focus events.
    onFocus?: EventHandler<FocusEvent>;
    onBlur?: EventHandler<FocusEvent>;
    // Touch events.
    onTouchStart?: EventHandler<TouchEvent>;
    onTouchEnd?: EventHandler<TouchEvent>;
    onTouchMove?: EventHandler<TouchEvent>;
  }

  // ── Form-specific attribute groups ──────────────────────────────

  interface InputAttributes extends AlbedoBaseAttributes {
    type?:
      | 'text'
      | 'password'
      | 'email'
      | 'number'
      | 'tel'
      | 'url'
      | 'search'
      | 'hidden'
      | 'checkbox'
      | 'radio'
      | 'submit'
      | 'reset'
      | 'button'
      | 'file'
      | 'date'
      | 'time'
      | 'datetime-local'
      | 'month'
      | 'week'
      | 'color'
      | 'range';
    name?: string;
    value?: string | number;
    placeholder?: string;
    required?: boolean;
    disabled?: boolean;
    readonly?: boolean;
    checked?: boolean;
    autocomplete?: string;
    autofocus?: boolean;
    min?: string | number;
    max?: string | number;
    step?: string | number;
    minLength?: number;
    maxLength?: number;
    pattern?: string;
    multiple?: boolean;
    accept?: string;
    // `defaultValue` / `defaultChecked` start it off and leave it to the visitor;
    // `value` / `checked` hold it to your state. `onChange` is every edit.
    defaultValue?: string | number;
    defaultChecked?: boolean;
    onChange?: ControlHandler<HTMLInputElement>;
    onInput?: ControlHandler<HTMLInputElement, InputEvent>;
  }

  interface FormAttributes extends AlbedoBaseAttributes {
    // The renderer recognises `action="action:NAME"` as a sentinel
    // and rewrites the element to `data-albedo-action="NAME"`.
    action?: string;
    method?: 'get' | 'post' | 'GET' | 'POST';
    enctype?: 'application/x-www-form-urlencoded' | 'multipart/form-data' | 'text/plain';
    autocomplete?: 'on' | 'off';
    onSubmit?: EventHandler<SubmitEvent>;
    onReset?: EventHandler<Event>;
  }

  interface ButtonAttributes extends AlbedoBaseAttributes {
    type?: 'button' | 'submit' | 'reset';
    name?: string;
    value?: string;
    disabled?: boolean;
    autofocus?: boolean;
    form?: string;
  }

  interface SelectAttributes extends AlbedoBaseAttributes {
    name?: string;
    value?: string | number | readonly string[];
    defaultValue?: string | number | readonly string[];
    multiple?: boolean;
    required?: boolean;
    disabled?: boolean;
    size?: number;
    onChange?: ControlHandler<HTMLSelectElement>;
  }

  interface OptionAttributes extends AlbedoBaseAttributes {
    value?: string | number;
    selected?: boolean;
    disabled?: boolean;
    label?: string;
  }

  interface TextareaAttributes extends AlbedoBaseAttributes {
    name?: string;
    value?: string;
    defaultValue?: string;
    placeholder?: string;
    rows?: number;
    cols?: number;
    required?: boolean;
    disabled?: boolean;
    readonly?: boolean;
    maxLength?: number;
    onChange?: ControlHandler<HTMLTextAreaElement>;
    onInput?: ControlHandler<HTMLTextAreaElement, InputEvent>;
  }

  interface LabelAttributes extends AlbedoBaseAttributes {
    for?: string;
    htmlFor?: string;
  }

  // ── Anchor + media + general element groups ─────────────────────

  interface AnchorAttributes extends AlbedoBaseAttributes {
    href?: string;
    target?: '_blank' | '_self' | '_parent' | '_top' | string;
    rel?: string;
    download?: string | boolean;
    type?: string;
  }

  interface ImgAttributes extends AlbedoBaseAttributes {
    src?: string;
    alt?: string;
    width?: number | string;
    height?: number | string;
    loading?: 'eager' | 'lazy';
    decoding?: 'sync' | 'async' | 'auto';
    srcset?: string;
    srcSet?: string;
    sizes?: string;
    fetchPriority?: 'high' | 'low' | 'auto';
  }

  interface MetaAttributes extends AlbedoBaseAttributes {
    name?: string;
    content?: string;
    charset?: string;
    httpEquiv?: string;
  }

  interface LinkElementAttributes extends AlbedoBaseAttributes {
    href?: string;
    rel?: string;
    type?: string;
    sizes?: string;
    crossorigin?: 'anonymous' | 'use-credentials';
    integrity?: string;
  }

  interface ScriptAttributes extends AlbedoBaseAttributes {
    src?: string;
    type?: string;
    async?: boolean;
    defer?: boolean;
    crossorigin?: 'anonymous' | 'use-credentials';
    integrity?: string;
  }

  // ── Albedo Link component ───────────────────────────────────────
  // The compiler rewrites `<Link href="...">` to `<a href="..."
  // data-albedo-link>`: a normal link and a normal page load.

  interface AlbedoLinkAttributes extends AlbedoBaseAttributes {
    href: string;
    target?: '_blank' | '_self' | '_parent' | '_top';
    rel?: string;
  }

  // ── IntrinsicElements ───────────────────────────────────────────
  // Tags not enumerated here fall through to `AlbedoBaseAttributes`
  // via the catch-all at the end, so authors get the shared
  // event-handler surface for any future element without explicit
  // declarations breaking the build.

  interface IntrinsicElements {
    // Document structure
    html: AlbedoBaseAttributes;
    head: AlbedoBaseAttributes;
    body: AlbedoBaseAttributes;
    title: AlbedoBaseAttributes;
    meta: MetaAttributes;
    link: LinkElementAttributes;
    style: AlbedoBaseAttributes;
    script: ScriptAttributes;

    // Sectioning
    div: AlbedoBaseAttributes;
    span: AlbedoBaseAttributes;
    header: AlbedoBaseAttributes;
    footer: AlbedoBaseAttributes;
    main: AlbedoBaseAttributes;
    section: AlbedoBaseAttributes;
    article: AlbedoBaseAttributes;
    aside: AlbedoBaseAttributes;
    nav: AlbedoBaseAttributes;

    // Headings + text
    h1: AlbedoBaseAttributes;
    h2: AlbedoBaseAttributes;
    h3: AlbedoBaseAttributes;
    h4: AlbedoBaseAttributes;
    h5: AlbedoBaseAttributes;
    h6: AlbedoBaseAttributes;
    p: AlbedoBaseAttributes;
    pre: AlbedoBaseAttributes;
    code: AlbedoBaseAttributes;
    blockquote: AlbedoBaseAttributes;
    em: AlbedoBaseAttributes;
    strong: AlbedoBaseAttributes;
    small: AlbedoBaseAttributes;
    br: AlbedoBaseAttributes;
    hr: AlbedoBaseAttributes;

    // Lists
    ul: AlbedoBaseAttributes;
    ol: AlbedoBaseAttributes;
    li: AlbedoBaseAttributes;
    dl: AlbedoBaseAttributes;
    dt: AlbedoBaseAttributes;
    dd: AlbedoBaseAttributes;

    // Tables
    table: AlbedoBaseAttributes;
    thead: AlbedoBaseAttributes;
    tbody: AlbedoBaseAttributes;
    tfoot: AlbedoBaseAttributes;
    tr: AlbedoBaseAttributes;
    th: AlbedoBaseAttributes;
    td: AlbedoBaseAttributes;
    caption: AlbedoBaseAttributes;

    // Forms
    form: FormAttributes;
    input: InputAttributes;
    textarea: TextareaAttributes;
    select: SelectAttributes;
    option: OptionAttributes;
    optgroup: AlbedoBaseAttributes;
    button: ButtonAttributes;
    label: LabelAttributes;
    fieldset: AlbedoBaseAttributes;
    legend: AlbedoBaseAttributes;
    output: AlbedoBaseAttributes;

    // Anchors + media
    a: AnchorAttributes;
    img: ImgAttributes;
    picture: AlbedoBaseAttributes;
    source: AlbedoBaseAttributes;
    video: AlbedoBaseAttributes;
    audio: AlbedoBaseAttributes;
    track: AlbedoBaseAttributes;
    iframe: AlbedoBaseAttributes;
    canvas: AlbedoBaseAttributes;
    svg: AlbedoBaseAttributes;
    path: AlbedoBaseAttributes;
    circle: AlbedoBaseAttributes;
    rect: AlbedoBaseAttributes;
    line: AlbedoBaseAttributes;
    polyline: AlbedoBaseAttributes;
    polygon: AlbedoBaseAttributes;
    g: AlbedoBaseAttributes;
    text: AlbedoBaseAttributes;

    // Albedo built-in components
    Link: AlbedoLinkAttributes;

    // `<children />` intrinsic marks the
    // substitution point inside a `routes/layout.tsx`. The
    // renderer emits a sentinel comment that the manifest builder
    // post-substitutes with the leaf route's HTML.
    children: AlbedoBaseAttributes;

    // Catch-all for tags not enumerated. Keeps the surface
    // permissive while signalling "you're outside the supported
    // tag set" via the more-specific entries above.
    [tagName: string]: AlbedoBaseAttributes;
  }
}

// ── `albedo` framework module surface ─────────────────
//
// The runtime recognises `useSharedSlot` + `action` only when they
// resolve to imports from `"albedo"`. The declarations below
// surface them to TypeScript so authors get autocomplete and the
// renderer's extractor sees the canonical binding source.

declare module "albedo" {
  // Read-only handle on a server-side broadcast topic.
  // The value flows in over the WT patches lane on first paint and
  // on every subsequent `broadcast()` write. `T` is whatever JSON
  // shape the action handlers write — strings, numbers, arrays,
  // structured objects all round-trip.
  export function useSharedSlot<T = unknown>(topic: string): T;

  // The submitted fields of a `<form action="action:NAME" method="POST">`,
  // keyed by each input's `name` attribute, passed as the handler's
  // argument. A field shadows a module constant or prop of the same name.
  // Values arrive as strings: an `<input name="id">` is `"3"`, not `3`.
  export type ActionForm = Record<string, string>;

  // Who is asking — the same value a component's `user` prop and a
  // middleware's `context.user` receive. Profile fields the
  // provider did not supply are `null`, never missing, so `user.name ?? …`
  // means the same thing however the person signed in.
  //
  // Key a row's owner by `id` or `subject`, never by an email or a name: those
  // change when the person does.
  export interface AlbedoUser {
    readonly id: string;
    // The id an outside login service gave this person: the value Supabase's
    // `auth.uid()` and Firebase's `uid` hold.
    readonly subject?: string;
    readonly email: string | null;
    readonly name: string | null;
    readonly image: string | null;
    // The provider that signed this visitor in, as `auth.providers` names it.
    readonly provider: string | null;
    // The same name, as a list.
    readonly providers: readonly string[];
    // The roles the login service's token names — only ones `auth.roles`
    // declares. Empty, never missing, so
    // `user.roles.includes("admin")` is always safe. Gate a whole route with
    // `export const auth = { role: "admin" }`.
    readonly roles: readonly string[];
  }

  // What a page receives, and `generateMetadata` with it. Name the ones you
  // read: `export default function Search({ query }: PageProps)`.
  export interface PageProps {
    // The parts of the address the file name leaves open: `[id].tsx` → `id`.
    params: Record<string, string>;
    // What follows `?`: `/search?q=tea` → `query.q`. A name sent twice keeps
    // its first value.
    query: Record<string, string | undefined>;
    user: AlbedoUser | null;
  }

  // What every action handler receives. `user` is `null` for an anonymous
  // request, exactly as a component's prop is.
  //
  // `origin` is where this app is reached — "https://your.domain", with no
  // trailing slash — for an absolute URL another service sends people back to:
  // `${origin}/account`. It comes from ALBEDO_PUBLIC_ORIGIN (or the ACME
  // domain, or localhost in development) and never from the request's Host
  // header, which the caller controls. `null` when nothing configures one.
  //
  // `fetch()` works in an action body. A call aimed at a source declared in
  // albedo.config.ts carries that source's `auth` and `headers`, attached by
  // the server — so a secret key never appears in your code:
  //
  //   sources: { stripe: { base: "https://api.stripe.com", auth: { bearerEnv: "STRIPE_SECRET_KEY" } } }
  //
  // A service that wants HTTP Basic (a key id and a secret) names both:
  //
  //   auth: { basicEnv: { user: "RAZORPAY_KEY_ID", password: "RAZORPAY_KEY_SECRET" } }
  //
  // One credential per source; an unknown key inside `auth` fails the build.
  //
  //   const res = await fetch("https://api.stripe.com/v1/checkout/sessions", { method: "POST", body });
  //
  // Don't set that header yourself: a call that brings its own is refused.
  export interface ActionArgs {
    form: ActionForm;
    user: AlbedoUser | null;
    origin: string | null;
  }

  // A picture downloaded at the size it shows: `<Image src="/team.jpg" alt="The
  // team" width={640} height={400} />`. The server makes smaller copies of a JPEG
  // or PNG in `public/`; any other picture is an `<img>` as written. `sizes` says
  // how wide it gets when that depends on the screen. It loads when scrolled
  // near; `priority` is for the one at the top of the page.
  export function Image(props: {
    src: string;
    alt: string;
    width: number;
    height: number;
    sizes?: string;
    priority?: boolean;
    className?: string;
    id?: string;
    style?: string | Record<string, string | number>;
  }): JSX.Element;

  // What an endpoint receives beside the request: a `.ts` file under `routes/`
  // that exports `GET`, `POST`, `PUT`, `PATCH`, `DELETE` or `OPTIONS`.
  //
  //   export async function POST(request: Request, { params, user }: EndpointContext) {
  //     const sent = await request.json();
  //     return Response.json({ id: params.id, by: user?.id ?? null }, { status: 201 });
  //   }
  //
  // `export const auth = "required"` gates it as it does a page. A request that
  // changes something and comes from another site arrives signed out.
  export interface EndpointContext {
    // The parts of the address the file name leaves open: `[id].ts` → `id`.
    params: Record<string, string>;
    user: AlbedoUser | null;
  }

  // What a FORM's action may return. It is written into slots the compiler
  // reserved inside that form — no client code, no state to manage:
  //
  //   return { error: { email: "Enter a real address." } }  // that field's slot
  //   return { ok: "You're on the list." }                  // the form's success slot
  //   return {}                                             // clears them all
  //
  // One or the other: a failing result clears a stale success message, and a
  // succeeding one clears stale errors. It works with JavaScript off too — the
  // message rides the redirect back and the page lands on the form.
  // Style the slots with `[data-albedo-error]` and `[data-albedo-ok]`; the
  // success slot is a `role="status"` live region, so it is also announced.
  //
  //   return { redirect: "/account" }                        // go somewhere else
  //
  // A path in this app always may. Another origin only when it is listed in
  // `redirects` in albedo.config.ts, and it must be `https://` — anything else
  // fails the action rather than sending anyone there, so no URL built from a
  // form field or an upstream reply can become an open redirect. The check
  // runs AFTER the body, so a write the body made has already committed.
  // A result that also carries a non-empty `error` stays on the form.
  export type FormResult =
    | { error: Record<string, string> }
    | { ok: string | true }
    | { redirect: string }
    | Record<string, never>
    | void;

  // Declare an HTTP action handler. Body
  // runs server-side when bakabox POSTs `/_albedo/action` for this
  // declaration's `action_id` (FNV-1a-32 of the export name).
  //
  // `Args` defaults to the concrete `ActionArgs` rather than `unknown` so
  // that `action(({ form }) => …)` infers without an annotation — a
  // destructuring pattern gives TypeScript nothing to infer from, so an
  // `unknown` default makes the framework's own idiom fail to compile.
  // Narrow it when the field set is known:
  //
  //   action<{ form: { author: string; message: string } }>(({ form }) => …)
  export function action<Args extends ActionArgs = ActionArgs, R = void>(
    handler: (args: Args) => R | Promise<R>,
  ): (args: Args) => Promise<R>;
}

// ── `src/middleware.ts` ─────────────────────────────────────────────
//
// One file, run on every app request its `config.matcher` admits —
// pages, `public/` files, actions and endpoints. The body can return
// nothing (continue), or one of the four decisions below. It can refuse,
// redirect or rewrite; it can never grant — a route's own
// `export const auth` still runs on whatever path the request lands on.
//
// The server validates every field in Rust, so these types describe what
// is accepted rather than being the check.
//
// `fetch()` works inside a middleware — the global one, with `.json()` and
// `.text()` — and goes out through the same egress policy an action's does:
// a private or loopback host must be declared as a `sources` base. Every call
// counts against the visitor's outbound rate limit, and every call must be
// awaited: one still in flight when the middleware returns is an error.
declare module "albedo/middleware" {
  // The request as the middleware sees it. `cookies` never includes
  // ALBEDO's own session cookies, and there is no raw `cookie` header:
  // the identity a session proves arrives already resolved, as `user`.
  export interface MiddlewareRequest {
    readonly method: string;
    readonly path: string;
    readonly query: string | null;
    readonly headers: Readonly<Record<string, string>>;
    readonly cookies: Readonly<Record<string, string>>;
  }

  export interface MiddlewareContext {
    // The same `user` every render sees; `null` when anonymous.
    readonly user: import("albedo").AlbedoUser | null;
  }

  // `set-cookie` may repeat; every other header is a single string.
  export type MiddlewareHeaders = Record<string, string | string[]>;

  export interface MiddlewareDecision {
    readonly __albedo_middleware: "next" | "redirect" | "rewrite" | "respond";
  }

  // Continue to the route, adding `headers` to its response.
  export function next(init?: { headers?: MiddlewareHeaders }): MiddlewareDecision;
  // A path starting with `/`, or an absolute http(s) URL. Defaults to 307.
  export function redirect(
    location: string,
    init?: 301 | 302 | 303 | 307 | 308 | { status?: 301 | 302 | 303 | 307 | 308; headers?: MiddlewareHeaders },
  ): MiddlewareDecision;
  // Serve another path in this app instead (never under `/_albedo/`).
  export function rewrite(path: string, init?: { headers?: MiddlewareHeaders }): MiddlewareDecision;
  // Answer now. `body` is a string — JSON.stringify an object first.
  export function respond(
    body?: string,
    init?: { status?: number; headers?: MiddlewareHeaders },
  ): MiddlewareDecision;

  export type Middleware = (
    request: MiddlewareRequest,
    context: MiddlewareContext,
  ) => MiddlewareDecision | void | Promise<MiddlewareDecision | void>;
}

// `albedo test` — what a `*.test.tsx` file imports. Every file gets its own
// server; each test starts as a fresh, signed-out visitor.
declare module "albedo/test" {
  // Read markup the way a test asks for it. Selectors: tag, #id, .class and
  // [attr] / [attr="v"], joined by spaces or `>`.
  export interface Found {
    readonly tag: string;
    readonly attrs: Record<string, string>;
    attr(name: string): string | null;
    // Visible text, whitespace collapsed.
    readonly text: string;
    readonly html: string;
    find(selector: string): Found | null;
    findAll(selector: string): Found[];
  }

  export interface View {
    readonly html: string;
    // The words a reader sees: `<body>`'s text, scripts and styles left out.
    readonly text: string;
    find(selector: string): Found | null;
    findAll(selector: string): Found[];
    contains(text: string): boolean;
  }

  // What `render()` returned: the component's markup from the renderer the
  // app uses for its tier.
  export interface Rendered extends View {
    readonly tier: "A" | "B" | "C";
    readonly component: string;
  }

  // What `visit()` and `submit()` returned: the page as the server sent it,
  // after any redirects.
  export interface Page extends View {
    readonly status: number;
    // The path finally answered, after redirects.
    readonly url: string;
    readonly headers: Record<string, string>;
    readonly redirects: { status: number; url: string }[];
    header(name: string): string | null;
    // Submit a form on this page as a browser would: its hidden fields, the
    // values given, this visitor's cookies, redirects followed. `target` is
    // the action name (`action:save` → "save") or the
    // form's own action URL. A field the form does not have is an error.
    submit(target: string, fields?: Record<string, string | number | boolean>): Page;
  }

  export function test(name: string, fn: () => void | Promise<void>): void;
  export namespace test {
    function skip(name: string, fn: () => void | Promise<void>): void;
    function only(name: string, fn: () => void | Promise<void>): void;
    function todo(name: string): void;
  }
  export const it: typeof test;
  export function describe(name: string, fn: () => void): void;
  export namespace describe {
    function skip(name: string, fn: () => void): void;
    function only(name: string, fn: () => void): void;
  }
  export function beforeEach(fn: () => void | Promise<void>): void;
  export function afterEach(fn: () => void | Promise<void>): void;

  // Render one component from the app with data props, through the renderer
  // the app uses for its tier. `shared` seeds `useSharedSlot` topics and
  // `state` seeds `useState` hooks in order, for a Tier-B component.
  export function render(
    element: JSX.Element,
    options?: { shared?: Record<string, unknown>; state?: unknown[] },
  ): Rendered;

  // Ask the app's own server for a page, as a browser navigation.
  export function visit(
    path: string,
    options?: { follow?: boolean },
  ): Page;

  interface Matchers {
    toBe(expected: unknown): void;
    toEqual(expected: unknown): void;
    toBeTruthy(): void;
    toBeFalsy(): void;
    toBeNull(): void;
    toBeUndefined(): void;
    toBeDefined(): void;
    // A string, an array, or a View/Page — a View is searched by its text.
    toContain(item: unknown): void;
    toMatch(pattern: string | RegExp): void;
    toHaveLength(length: number): void;
    toHaveProperty(path: string | string[], value?: unknown): void;
    toBeGreaterThan(n: number): void;
    toBeGreaterThanOrEqual(n: number): void;
    toBeLessThan(n: number): void;
    toBeLessThanOrEqual(n: number): void;
    toThrow(expected?: string | RegExp): void;
  }
  export function expect(actual: unknown): Matchers & { not: Matchers };
}

// ── The supported React surface ─────────────────────────────────
//
// ALBEDO is React-shaped, and `useState` is only recognised when it
// resolves to an import from `"react"` — the compiler checks the binding's
// source, exactly as `useSharedSlot` is checked against `"albedo"`. So this
// import is load-bearing, not a compatibility shim, and it has to be
// declared for the scaffold's own Counter to type-check.
//
// What is declared here is what the runtime actually implements, on the
// server (where effects are no-ops) and in the browser (where `useEffect`
// runs after paint). Anything absent from this list is absent
// on purpose — a missing export is a build error, which is the honest
// signal. Do not widen it to match React's API without a runtime path to
// match; a declaration the interpreter cannot honour turns a compile-time
// error into a silent no-op at runtime.
declare module "react" {
  // Slot-backed state. The setter takes a VALUE, not an updater function:
  // it evaluates its argument and stores it as JSON, so
  // `setCount(c => c + 1)` would store a function and is deliberately not
  // typed. Read the current value and pass the next one —
  // `setCount(count + 1)`.
  export function useState<S>(initial: S): [S, (next: S) => void];

  // Runs after the component is painted on the client; a no-op on the
  // server. Returning a function registers teardown. A component that
  // calls this hydrates eagerly rather than on interaction — a passive
  // effect would otherwise never run.
  export function useEffect(
    effect: () => void | (() => void),
    deps?: readonly unknown[],
  ): void;

  export function useRef<T>(initial: T): { current: T };

  export function useMemo<T>(factory: () => T, deps?: readonly unknown[]): T;

  export function useCallback<T extends (...args: never[]) => unknown>(
    callback: T,
    deps?: readonly unknown[],
  ): T;
}

// `process.env.NAME` in server code, for the names `env` lists in
// albedo.config.ts: `env: ["STRIPE_KEY", "FROM_EMAIL?"]`. The server does not
// start without them, except the ones marked `?`. A browser never gets a value.
declare namespace NodeJS {
  interface ProcessEnv {
    [name: string]: string | undefined;
  }
  interface Process {
    env: ProcessEnv;
  }
}
declare var process: NodeJS.Process;

declare const cookies: {
  // Cookies of this request, in a page, an action, a middleware or an endpoint.
  // ALBEDO's own session cookies are not listed.
  // `null` when the visitor sent no such cookie.
  get(name: string): string | null;
  getAll(): readonly { readonly name: string; readonly value: string }[];
  // In an action, a middleware or an endpoint. A page has already started its
  // answer, so it can read cookies and not write them. `httpOnly`, `secure`,
  // `sameSite: "lax"` and `path: "/"` unless you say otherwise.
  set(name: string, value: string, options?: CookieOptions): void;
  delete(name: string, options?: Pick<CookieOptions, "path" | "domain">): void;
};
interface CookieOptions {
  readonly path?: string;
  readonly domain?: string;
  readonly maxAge?: number;
  readonly expires?: Date | number;
  readonly httpOnly?: boolean;
  readonly secure?: boolean;
  readonly sameSite?: "lax" | "strict" | "none";
}

// The signed-in visitor's token from your outside login service, to send on:
//   fetch(url, { headers: { authorization: `Bearer ${accessToken()}` } })
// `null` when nobody is signed in.
declare function accessToken(): string | null;

// `broadcast(topic, updater)` is a free
// ident the interpreter intercepts inside action handler bodies.
// The TypeScript declaration mirrors what the interpreter expects.
declare function broadcast<T>(
  topic: string,
  updater: (current: T) => T,
): Promise<void>;

// The `<children />` JSX intrinsic in
// `routes/layout.tsx` marks where the wrapped route renders.
// Declared here so the type-checker stops flagging the unknown
// tag; the renderer treats it as a sentinel-emitting host element.

// Side-channel globals the client runtime publishes for advanced
// userland integrations (e.g. instrumenting the WT debug slot).
//
// Declared at top level, NOT inside `declare global { … }` — and this
// file must never gain a top-level `import`/`export`. A `.d.ts` with one
// becomes a *module*, at which point `declare namespace JSX` is only
// file-local (every JSX tag then errors TS7026), the free idents below
// stop being globals (TS2304), and `declare module "albedo"` is reparsed
// as an augmentation of a module that must already resolve (TS2307).
// That single trailing `export {}` cost 139 errors in a freshly
// generated app. In a script file `declare global` is itself an error,
// so `interface Window` augments the global scope directly.
interface Window {
  __ALBEDO_RUNTIME?: {
    applyFrameBytes?: (bytes: Uint8Array) => void;
    encodeActionEnvelope?: (envelope: {
      action_id: number;
      event_kind: number;
      payload: Uint8Array;
    }) => Uint8Array;
    requestRouteRefresh?: (path: string) => Promise<void>;
    registerInstructionHandler?: (
      name: string,
      handler: (instruction: unknown) => void,
    ) => void;
    hashActionName?: (name: string) => number;
  };
}
