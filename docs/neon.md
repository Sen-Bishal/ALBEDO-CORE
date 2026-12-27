# ALB'DO with Neon

Neon keeps the data in Postgres. Its serverless driver sends each query as an
HTTP request, which is what server code here can do.

```sh
npm install @neondatabase/serverless
```

`.env` (read by `albedo dev` and `albedo test`; a production server takes it from
its environment):

```sh
DATABASE_URL='postgresql://user:password@ep-....neon.tech/db?sslmode=require'
```

`albedo.config.ts`:

```ts
env: ["DATABASE_URL"],
```

`src/lib/db.ts`:

```ts
import { neon } from "@neondatabase/serverless";

export const sql = neon(process.env.DATABASE_URL!);
```

`src/routes/notes.tsx`:

```tsx
import { action } from "albedo";
import { sql } from "../lib/db";

export const addNote = action(async ({ form }) => {
  await sql`insert into notes (text) values (${form.text})`;
  return { ok: "Saved." };
});

export default async function Notes() {
  const [notes, [total]] = await Promise.all([
    sql`select id, text from notes order by id limit 20`,
    sql`select count(*) as count from notes`,
  ]);
  return (
    <>
      <p>{total.count} notes</p>
      <ul>{notes.map((note) => <li key={note.id}>{note.text}</li>)}</ul>
      <form action="action:addNote" method="POST">
        <input name="text" />
        <button type="submit">Add</button>
      </form>
    </>
  );
}
```

What you put in `${…}` is sent beside the query, never inside it, so a visitor
cannot change the query. The two reads go out together.

Several writes that must all happen or none:

```ts
await sql.transaction([
  sql`update accounts set balance = balance - ${n} where id = ${from}`,
  sql`update accounts set balance = balance + ${n} where id = ${to}`,
]);
```

## Accounts

Neon holds the rows; who is signed in comes from a login service: Supabase,
Firebase, Clerk or Auth0, declared under `auth` in `albedo.config.ts`. Your
connection string can read everything, so your queries decide who sees what. Ask
for the visitor's own rows by `user.subject`:

```tsx
export const auth = "required";

export default async function Mine({ user }: PageProps) {
  const notes = await sql`select text from notes where owner = ${user!.subject}`;
```

## What does not work

`Pool` and `Client` from the same package hold a connection open. Use `neon(…)`,
and `sql.transaction([…])` where you would have held one for a transaction. A
transaction whose second query depends on the first one's answer belongs in a
Postgres function.

The code on this page was run against a local stand-in for Neon, not against a live
database.
