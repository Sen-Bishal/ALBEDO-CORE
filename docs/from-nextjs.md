# Moving from Next.js

Your components mostly move as they are. What changes is around them: the server
is one binary with no Node in it, one file says what a route is, and there is no
`"use client"`. The compiler reads each component and decides what the browser
needs.

If your data is with [Supabase](./supabase.md), [Firebase](./firebase.md) or
[Neon](./neon.md), it stays there.

## The files

| Next.js (app router) | Here |
|---|---|
| `app/page.tsx` | `src/routes/index.tsx` |
| `app/about/page.tsx` | `src/routes/about.tsx` |
| `app/blog/[slug]/page.tsx` | `src/routes/blog/[slug].tsx` |
| `app/shop/[...rest]/page.tsx` | `src/routes/shop/[...rest].tsx`; `params.rest` is one string, `"a/b"` |
| `app/(site)/about/page.tsx` | `src/routes/about.tsx`. Folders in round brackets are not removed from the address: move the files out of them |
| `layout.tsx`, `loading.tsx`, `error.tsx` | the same names |
| `not-found.tsx` | `src/routes/404.tsx` |
| `app/api/hello/route.ts` | `src/routes/api/hello.ts` |
| `middleware.ts` | `src/middleware.ts` |
| `app/sitemap.ts` | `src/routes/sitemap.xml.ts`, see [the site guide](./site.md) |
| `public/` | `public/` |
| `next.config.js`, `NEXT_PUBLIC_…` | `albedo.config.ts` |

A layout renders its own part of the page, without `<html>` and `<body>`. It is
rendered once, when the app is built, so it cannot read who is signed in. A component
inside it can: one that takes `user`, or reads a cookie, is drawn for each visit.

## The calls

| Next.js | Here |
|---|---|
| `params`, `searchParams` (promises) | `params`, `query` (plain values) |
| `await fetch(…)`, an SDK call in a page | the same |
| `"use server"` functions | `export const save = action(…)` |
| `useActionState` | the action returns `{ error }` or `{ ok }`, and the page shows it |
| `redirect()` in an action | `return { redirect: "/path" }` |
| `cookies()` | `cookies.get(name)`, `cookies.set(…)`, `cookies.delete(name)` |
| `revalidatePath`, `revalidateTag` | nothing: a page that reads data reads it on every request |
| `<Link>`, `<Image>` | `<a>`, and `Image` from `"albedo"` |
| `next/font` | `@font-face` in your CSS, see [the site guide](./site.md) |
| `useSearchParams` | read `query` in the page and pass it down |
| `useRouter().push(…)` | `<a>`, or `location.assign(…)` in an event handler |
| `metadata`, `generateMetadata` | the same names |

## A page

`src/routes/notes/[topic].tsx`:

```tsx
import { action, type PageProps } from "albedo";
import Filter from "../../components/Filter";

export async function generateMetadata({ params }: PageProps) {
  return { title: `Notes on ${params.topic}` };
}

export const addNote = action(async ({ form }) => {
  if (!form.text.trim()) return { error: { text: "Write something first." } };
  await fetch(`${process.env.NOTES_URL}/notes`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ topic: form.topic, text: form.text }),
  });
  return { redirect: `/notes/${form.topic}` };
});

export default async function Notes({ params, query }: PageProps) {
  const found = await fetch(`${process.env.NOTES_URL}/notes?topic=${params.topic}`);
  const notes: { id: number; text: string }[] = await found.json();
  return (
    <>
      <h1>{params.topic}</h1>
      <Filter notes={notes} start={query.q ?? ""} />
      <form action="action:addNote" method="POST">
        <input type="hidden" name="topic" value={params.topic} />
        <input name="text" />
        <button type="submit">Add</button>
      </form>
    </>
  );
}
```

`src/components/Filter.tsx` keeps its state in the browser, and says so only by
using `useState`:

```tsx
import { useState } from "react";

type Props = { notes: { id: number; text: string }[]; start: string };

export default function Filter({ notes, start }: Props) {
  const [text, setText] = useState(start);
  const shown = notes.filter((note) => note.text.includes(text));
  return (
    <>
      <input value={text} onChange={(event) => setText(event.target.value)} />
      <ul>{shown.map((note) => <li key={note.id}>{note.text}</li>)}</ul>
    </>
  );
}
```

The name in `action="action:addNote"` is the exported name, so it has to be the
only action with that name in the app. The form works before any script has
loaded, and without one.

## An endpoint

`src/routes/api/notes/[id].ts`:

```ts
import type { EndpointContext } from "albedo";

export async function GET(request: Request, { params }: EndpointContext) {
  const found = await fetch(`${process.env.NOTES_URL}/notes/${params.id}`);
  if (!found.ok) return Response.json({ error: "no such note" }, { status: 404 });
  return Response.json(await found.json());
}
```

## Secrets

Name what server code may read, in `albedo.config.ts`:

```ts
env: ["NOTES_URL"],
```

`process.env.NOTES_URL` is then set in pages, actions, endpoints and middleware.
Browser code that reads it fails the build. There is no `NEXT_PUBLIC_` form: read
the value in the page and pass it to the component as a prop.

## What has no counterpart

- **`notFound()` and `redirect()` in a page.** The status goes out before the
  page renders. Send people elsewhere from `src/middleware.ts` or an action. A
  page can say "no such note", but the answer is still a 200, so search engines
  will keep the address.
- **Pages rebuilt every so often (`revalidate`, ISR).** A page is either fixed at
  build or rendered for each request. Put a cache in front of a page that is
  expensive and the same for everyone.
- **Moving between pages without loading them.** Links are ordinary links.
- **Parallel and intercepting routes, edge functions, `next/headers`' `headers()`.**
  An endpoint or `src/middleware.ts` can read the request's headers.
- **Node's own modules in server code** (`fs`, `net`, most of what expects them).
  Packages built on `fetch` work. A database driver that opens a socket does not;
  use the service's HTTP client.
- **WebSockets in server code.** Open them in the browser, inside `useEffect`.
- **Calling a server action from a browser component** (`onClick={() => save(id)}`,
  `startTransition`). Post a form to it, or `fetch` an endpoint. The build refuses
  the call by name.
- **Server-drawn children inside a browser component**
  (`<Panel><ServerPart /></Panel>`). They do not reach it from a page. Draw them
  beside it, or pass text in a prop.

## An order that works

1. `albedo init my-app`, then copy `public/`, your styles and `components/`.
2. Move the pages that only show things. `albedo dev` says what it cannot take,
   and where.
3. Move sign-in, then the pages that need it.
4. Move the forms, one action at a time, and the endpoints other programs call.
5. Run `albedo test`, then `albedo doctor`: it lists what each page reads and the
   limit it answers to.
