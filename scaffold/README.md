# __ALBEDO_APP_NAME__

An app on [ALB'DO](https://github.com/Sen-Bishal/albedo-core): pages, forms and
endpoints served by one binary, with your data and accounts in the services you
already use.

```bash
albedo dev      # http://127.0.0.1:3000, reloads as you edit
albedo test     # runs every *.test.tsx against the app's own server
albedo build    # compiles, and checks the size limits in tier-budget.toml
albedo serve    # the production server
albedo ship     # packages it: a binary, docker, fly, or static files
```

## Where things are

| File | What it is |
|---|---|
| `src/routes/index.tsx` | `/` |
| `src/routes/hello.tsx` | `/hello` — a page with a form and the action it posts to |
| `src/routes/data.tsx` | `/data` — a page that reads from another service |
| `src/routes/api/hello.ts` | `/api/hello` — an endpoint |
| `src/routes/layout.tsx` | wraps every page |
| `src/components/` | components your pages import |
| `albedo.config.ts` | secrets, outside login, the services you call |

A file named `[slug].tsx` matches one part of the address, `[...rest].tsx` the
rest of it; both arrive as `params`. What follows `?` in the
address arrives as `query`.

## Adding a service

Install its SDK with `npm install` and import it in a page, an action or an
endpoint. Name its secrets in `env`. Step by step for
[Supabase](https://github.com/Sen-Bishal/albedo-core/blob/main/docs/supabase.md),
[Firebase](https://github.com/Sen-Bishal/albedo-core/blob/main/docs/firebase.md) and
[Neon](https://github.com/Sen-Bishal/albedo-core/blob/main/docs/neon.md), and for
[moving from Next.js](https://github.com/Sen-Bishal/albedo-core/blob/main/docs/from-nextjs.md).
Pictures, fonts, languages and search engines are in
[the site guide](https://github.com/Sen-Bishal/albedo-core/blob/main/docs/site.md).
