import { action } from "albedo";

// The form below posts here. This body runs on the server; `form` holds the
// submitted fields. A cookie is enough to remember one visitor's name — for
// anything more, call your data service from here with `fetch` or its SDK.
export const remember = action(({ form }) => {
  const name = form.name.trim();
  if (name.length === 0 || name.length > 40) {
    return { error: { name: "A name between 1 and 40 letters." } };
  }
  cookies.set("name", name, { maxAge: 60 * 60 * 24 * 30 });
  return { redirect: "/hello" };
});

export default function Hello() {
  const name = cookies.get("name");

  return (
    <section className="plate">
      <p className="plate-eyebrow">a page and its action</p>
      <h1 className="plate-title">
        {name ? `Hello, ${name}` : "Hello, whoever you are"}
      </h1>
      <p className="plate-body">
        This page is rendered for each visitor, so it can read their cookies.
      </p>

      <form action="action:remember" method="POST" className="entry">
        <input className="field" name="name" placeholder="your name" />
        <button className="submit" type="submit">
          remember me
        </button>
      </form>
    </section>
  );
}
