# Notes for coding agents

This is an ALBEDO app: React-shaped `.tsx` compiled and served by one binary.
It keeps no database. Data and accounts live with outside services, called from
server code with `fetch` or an npm SDK.

## The pieces you write

- **Pages** are `.tsx` files under `src/routes/`. `[id].tsx` receives
  `params.id`; `query` holds what follows `?` in the address. A page may be
  `async` and `await fetch(...)`; the visitor gets
  finished markup. Put calls that do not need each other in `Promise.all`.
- **Actions** are `export const save = action(async ({ form, user }) => { … })`,
  posted by `<form action="action:save" method="POST">`. Return
  `{ error: { field: "…" } }`, `{ ok: "…" }` or `{ redirect: "/path" }`.
- **Endpoints** are `.ts` files under `src/routes/` exporting `GET`, `POST`, …:
  `(request, { params, user }) => Response`. Use them for other programs, not
  for this app's own pages.
- **The visitor**: `user` is a prop on pages and an argument elsewhere, `null`
  when signed out. `cookies.get/set/delete` works in server code; a page can
  read cookies and not set them. `accessToken()` is the visitor's token from
  the login service, to send to your data service.
- **Secrets** are names in `env` in `albedo.config.ts`, read as
  `process.env.NAME` in server code. Never write a value into a file.
- **Gates** are `export const auth = "required"` in a route file. Check who owns
  a row in the action too, or send `accessToken()` and let the service's own
  rules decide.
- State in the browser is `useState` in a component. No `"use client"`: the
  compiler decides what is sent.

## Before you say you are done

```sh
albedo test
albedo doctor
```

`albedo doctor` lists every page and action and who can reach it, read from the
source. Tell the person you are working for about any line your change added or
opened up.

## Rules that are easy to get wrong

- Server code may run again from the top after a `fetch` returns, with earlier
  answers replayed. Do not count on module variables between requests.
- A layout is rendered once, at build. It cannot read `params`, `query`,
  `user` or cookies; do that in the page.
- A page cannot answer 404 or redirect: its status is sent before it renders.
  Redirect from `src/middleware.ts` or an action.
- `albedo test` visits signed out, unless it is given a token the login service
  issued: `visit(path, { as: visitor({ token }) })`.
- WebSocket and realtime clients belong in the browser, inside `useEffect`.
