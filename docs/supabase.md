# ALB'DO with Supabase

Supabase keeps the data, the accounts and the files. Your app is server-rendered
pages that read and write as the signed-in visitor, so your row level security
policies decide who sees what. Nothing on this page sends JavaScript to the
browser.

## 1. Set up

```sh
npm install @supabase/supabase-js
```

`.env` (read by `albedo dev` and `albedo test`; a production server takes these
from its environment):

```sh
SUPABASE_URL=https://<project>.supabase.co
SUPABASE_KEY=sb_publishable_...
```

`albedo.config.ts`:

```ts
env: ["SUPABASE_URL", "SUPABASE_KEY"],
auth: {
  login: "/login",
  providers: {
    supabase: { domain: "<project>.supabase.co", cookie: "sb-token" },
  },
},
```

The server fetches your project's public signing keys and checks every token
itself. A project that still signs with the old shared secret also needs
`secret: { env: "SUPABASE_JWT_SECRET" }` in that block.

Supabase running on your own machine has no `https` address. While you develop
against it, use this provider block instead:

```ts
supabase: {
  kind: "delegated",
  jwks: "http://127.0.0.1:54321/auth/v1/.well-known/jwks.json",
  issuer: "http://127.0.0.1:54321/auth/v1",
  cookie: "sb-token",
},
```

## 2. The clients

`src/lib/supabase.ts`:

```ts
import { createClient, type Session } from "@supabase/supabase-js";

const url = process.env.SUPABASE_URL!;
const key = process.env.SUPABASE_KEY!;

// Reads and writes as whoever is asking. Signed out, it is an anonymous visitor.
export const db = () =>
  createClient(url, key, { accessToken: async () => accessToken() });

// Signs people in. The one thing it has to remember between two requests is the
// proof a Google sign-in started here, and a cookie holds that.
export const login = () =>
  createClient(url, key, {
    auth: {
      flowType: "pkce",
      autoRefreshToken: false,
      detectSessionInUrl: false,
      storage: {
        getItem: (name) => cookies.get(name),
        setItem: (name, value) => {
          if (name.endsWith("-code-verifier")) cookies.set(name, value, { maxAge: 600 });
        },
        removeItem: (name) => {
          if (name.endsWith("-code-verifier")) cookies.delete(name);
        },
      },
    },
  });

const MONTH = 60 * 60 * 24 * 30;

export function remember(session: Session) {
  cookies.set("sb-token", session.access_token, { maxAge: session.expires_in });
  cookies.set("sb-refresh", session.refresh_token, { maxAge: MONTH });
}

export function forget() {
  cookies.delete("sb-token");
  cookies.delete("sb-refresh");
}
```

Both cookies are `HttpOnly` and `Secure`: no script in the browser can read them.
`db` and `login` are functions because a visitor is known only while a request is
being answered.

## 3. Sign in and out

`src/routes/login.tsx`:

```tsx
import { action, type PageProps } from "albedo";
import { forget, login, remember } from "../lib/supabase";

export const signIn = action(async ({ form }) => {
  const { data, error } = await login().auth.signInWithPassword({
    email: form.email,
    password: form.password,
  });
  if (error) return { error: { password: error.message } };
  remember(data.session);
  return { redirect: "/notes" };
});

export const signOut = action(() => {
  forget();
  return { redirect: "/login" };
});

export default function Login({ user }: PageProps) {
  if (user) {
    return (
      <form action="action:signOut" method="POST">
        <p>Signed in as {user.email}</p>
        <button type="submit">Sign out</button>
      </form>
    );
  }
  return (
    <>
      <form action="action:signIn" method="POST">
        <input name="email" type="email" />
        <input name="password" type="password" />
        <button type="submit">Sign in</button>
      </form>
      <a href="/auth/google">Continue with Google</a>
    </>
  );
}
```

Google, or any provider you turned on in Supabase, takes two endpoints. Add
`https://<your site>/auth/callback` to the redirect URLs in Supabase.

`src/routes/auth/google.ts`:

```ts
import { login } from "../../lib/supabase";

export async function GET(request: Request) {
  const { data, error } = await login().auth.signInWithOAuth({
    provider: "google",
    options: {
      redirectTo: new URL("/auth/callback", request.url).href,
      skipBrowserRedirect: true,
    },
  });
  return Response.redirect(error ? "/login" : data.url!);
}
```

`src/routes/auth/callback.ts`:

```ts
import { login, remember } from "../../lib/supabase";

export async function GET(request: Request) {
  const code = new URL(request.url).searchParams.get("code") ?? "";
  const { data, error } = await login().auth.exchangeCodeForSession(code);
  if (error) return Response.redirect("/login");
  remember(data.session);
  return Response.redirect("/notes");
}
```

## 4. Stay signed in

A Supabase token lasts an hour. `src/middleware.ts` gets the next one:

```ts
import { next, redirect, type MiddlewareRequest } from "albedo/middleware";
import { forget, login, remember } from "./lib/supabase";

// The token cookie lasts as long as the token. When it is gone and the longer
// one is not, get a new token and load the same page again.
export default async function middleware(request: MiddlewareRequest) {
  const refresh = cookies.get("sb-refresh");
  if (request.method !== "GET" || cookies.get("sb-token") || !refresh) return next();
  const { data } = await login().auth.refreshSession({ refresh_token: refresh });
  if (data.session) remember(data.session);
  else forget();
  return redirect(request.path + (request.query ? "?" + request.query : ""));
}
```

## 5. Read and write

```sql
create table notes (
  id bigint generated always as identity primary key,
  text text not null,
  owner uuid not null default auth.uid()
);
alter table notes enable row level security;
create policy "own notes" on notes for all to authenticated
  using (owner = (select auth.uid())) with check (owner = (select auth.uid()));
```

`src/routes/notes.tsx`:

```tsx
import { action } from "albedo";
import { db } from "../lib/supabase";

export const auth = "required";

export const addNote = action(async ({ form }) => {
  const { error } = await db().from("notes").insert({ text: form.text });
  return error ? { error: { text: error.message } } : { ok: "Saved." };
});

export default async function Notes() {
  const { data, error } = await db().from("notes").select("id, text").order("id");
  if (error) throw new Error(error.message);
  return (
    <>
      <ul>{data.map((note) => <li key={note.id}>{note.text}</li>)}</ul>
      <form action="action:addNote" method="POST">
        <input name="text" />
        <button type="submit">Add</button>
      </form>
    </>
  );
}
```

The page is sent with its rows in it. Two reads that do not need each other go
out together in `Promise.all`.

## 6. Files

A form that sends a file posts to an endpoint, not to an action. Requests are
limited to 10 MiB.

`src/routes/api/photo.ts`:

```ts
import type { EndpointContext } from "albedo";
import { db } from "../../lib/supabase";

export const auth = "required";

export async function POST(request: Request, { user }: EndpointContext) {
  const file = (await request.formData()).get("photo") as File;
  const { error } = await db()
    .storage.from("photos")
    .upload(`${user!.subject}/${file.name}`, file, { upsert: true });
  if (error) return Response.json({ error: error.message }, { status: 502 });
  return Response.redirect("/notes", 303);
}
```

```html
<form action="/api/photo" method="POST" enctype="multipart/form-data">
  <input type="file" name="photo" />
</form>
```

`user.subject` is the visitor's id in Supabase, the value `auth.uid()` holds.
`user.id` is ALB'DO's own.

## What does not work

- **`albedo test` cannot make up a signed-in visitor.** It visits signed out unless you
  give it a token the service issued: `visit("/notes", { as: visitor({ token }) })`.
- **Realtime on the server.** It needs a connection that stays open, and server
  code lives for one request. Use it in the browser, inside `useEffect`.
- **Signing out everywhere at once.** A token is good until it expires, at most an
  hour later, even if you delete the account.
- **Bodies as streams.** Files are read whole.

The code on this page was run against a local stand-in for Supabase, not against a live
project.
