// A page that reads from somewhere else. `fetch` runs on the server, before
// the page is sent, so the visitor gets the rows and not a spinner. Several at
// once: `await Promise.all([fetch(a), fetch(b)])`.
//
// Set DATA_URL in `.env` to any address that answers with a JSON list of
// objects, for example https://jsonplaceholder.typicode.com/users
interface Row {
  id: number | string;
  name?: string;
  title?: string;
}

async function load(url: string): Promise<Row[]> {
  const answer = await fetch(url);
  if (!answer.ok) {
    throw new Error(`the data service answered ${answer.status}`);
  }
  return (await answer.json()) as Row[];
}

export default async function Data() {
  const url = process.env.DATA_URL;
  const rows = url ? await load(url) : [];

  return (
    <section className="plate">
      <p className="plate-eyebrow">a page that fetches</p>
      <h1 className="plate-title">Data</h1>
      {url ? (
        <ul className="ledger">
          {rows.slice(0, 20).map((row) => (
            <li className="row" key={row.id}>
              <span className="row-n">{row.id}</span>
              <span className="row-what">{row.name ?? row.title ?? ""}</span>
            </li>
          ))}
        </ul>
      ) : (
        <p className="plate-body" id="unset">
          Put <code>DATA_URL=https://…</code> in <code>.env</code> and restart.
          Any address that answers with a JSON list will do.
        </p>
      )}
    </section>
  );
}
