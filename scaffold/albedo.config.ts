// The whole configuration of this app. Every page, action and endpoint under
// `src/` runs in the one `albedo` binary; what lives elsewhere is named here.
export default {
  contract_version: 1,
  root: "src",
  entry: "routes/index.tsx",
  server: { host: "127.0.0.1", port: 3000 },
  watch: { debounce_ms: 75, ignore: ["**/.git/**", "**/node_modules/**"] },
  hmr: { enabled: true, transport: "sse" },

  // ── SECRETS ──────────────────────────────────────────────────────
  //
  // Names from the environment that server code may read as `process.env.NAME`.
  // The server refuses to start without one, unless its name ends in `?`.
  // Browser code that reads one fails the build. `albedo dev` and `albedo test`
  // read `.env` too; a production server takes them from its environment.
  env: ["DATA_URL?"],

  // ── OUTSIDE LOGIN ────────────────────────────────────────────────
  //
  // Accounts can live with a service you already use. The visitor signs in
  // there, the browser keeps the token in a cookie, and the server checks its
  // signature on every request. `user` is then set on pages, actions and
  // endpoints, and `accessToken()` is the token to send on.
  //
  // Supabase:
  //   auth: { login: "/", providers: { supabase: { domain: "<project>.supabase.co" } } },
  // Firebase:
  //   auth: { login: "/", providers: { firebase: { project: "<project-id>" } } },
  //
  // `export const auth = "required"` in a route file then asks for a sign-in.

  // ── SOURCES ──────────────────────────────────────────────────────
  //
  // `fetch` reaches any public address. Name a service here when it needs a
  // key: the server attaches it, so the key never appears in your code.
  //
  // sources: {
  //   stripe: { base: "https://api.stripe.com", auth: { bearerEnv: "STRIPE_SECRET_KEY" } },
  // },
};
