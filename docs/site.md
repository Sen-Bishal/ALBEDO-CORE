# Pictures, fonts, languages and search engines

What a public site needs beside its pages.

## Pictures

```tsx
import { Image } from "albedo";

<Image src="/team.jpg" alt="The team" width={640} height={400} />
```

The browser gets a copy near the size it shows, made on the server from your file
in `public/`. This works for JPEG and PNG; anything else, and any picture on
another site, is sent as it is. `width` and `height` are required so that the page
does not jump when the picture arrives. Pictures load as they come near the
screen; add `priority` to the one at the top.

When the width depends on the screen, say how: `sizes="100vw"`, or
`sizes="(min-width: 800px) 50vw, 100vw"`.

## Fonts

Put the file in `public/fonts/` and name it in your CSS. It comes from your own
address, so visitors' browsers ask no one else for it.

```css
@font-face {
  font-family: "Inter";
  src: url("/fonts/inter.woff2") format("woff2");
  font-weight: 100 900;
  font-display: swap;
}
```

## Titles, sharing and languages in the head

A page, or a layout for every page under it, exports `metadata`. The page's own
values win.

```tsx
export const metadata = {
  lang: "en",
  title: "Prices",
  description: "What it costs.",
  icons: "/icon.png",
  alternates: {
    canonical: "https://example.com/prices",
    languages: { fr: "https://example.com/fr/prices" },
  },
  openGraph: { siteName: "Example", images: ["https://example.com/card.png"] },
};
```

When the values depend on the address, export a function in its place. It may
`await fetch(…)`:

```tsx
export async function generateMetadata({ params, query }: PageProps) {
  return { title: `Results for ${query.q}` };
}
```

## robots.txt and sitemap.xml

`robots.txt` is a file: `public/robots.txt`. A sitemap that never changes is one
too. One made from your data is an endpoint whose name carries the ending.

`src/routes/sitemap.xml.ts`:

```ts
const origin = "https://example.com";

export async function GET() {
  const found = await fetch(`${process.env.CMS_URL}/posts`);
  const posts: { slug: string }[] = await found.json();
  const urls = ["/", ...posts.map((post) => `/blog/${post.slug}`)]
    .map((path) => `<url><loc>${origin}${path}</loc></url>`)
    .join("");
  return new Response(
    `<?xml version="1.0" encoding="UTF-8"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">${urls}</urlset>`,
    { headers: { "content-type": "application/xml", "cache-control": "public, max-age=3600" } },
  );
}
```

## More than one language

Give the language a place in the address, and keep the words in a file each page
imports.

`src/lib/words.ts`:

```ts
export const words: Record<string, { hello: string }> = {
  en: { hello: "Hello" },
  fr: { hello: "Bonjour" },
};
```

`src/routes/[lang]/index.tsx`:

```tsx
import type { PageProps } from "albedo";
import { words } from "../../lib/words";

export async function generateMetadata({ params }: PageProps) {
  return { lang: params.lang };
}

export default function Home({ params }: PageProps) {
  const say = words[params.lang] ?? words.en;
  return <h1>{say.hello}</h1>;
}
```

To send a visitor at `/` to their own language, read the header in
`src/middleware.ts`:

```ts
import { redirect, type MiddlewareRequest } from "albedo/middleware";

export const config = { matcher: ["/"] };

export default function middleware(request: MiddlewareRequest) {
  const asked = request.headers["accept-language"] ?? "";
  return redirect(asked.startsWith("fr") ? "/fr" : "/en");
}
```

## Writing in Markdown

A `.md` or `.mdx` file under `src/routes/` is a page. Its first heading is the
title. MDX can use your components:

```mdx
import Note from "../components/Note";

# Opening hours

<Note kind="tip">

We are closed on **Mondays**.

</Note>
```

Nothing lists the files in a folder for you: a page of posts is written by hand,
or its posts come from a service.

## A slow page

A page is sent when its data has arrived. To show something at once, put a
`loading.tsx` beside it: that goes out first, and the page takes its place.
