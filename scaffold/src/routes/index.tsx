import Hero from "../components/Hero";
import Counter from "../components/Counter";

export default function Home() {
  return (
    <>
      <Hero />

      <ul className="points">
        <li className="point">
          <span className="point-n" aria-hidden="true">
            01
          </span>
          <p className="point-t">
            A page is a function. Make it <code>async</code>, <code>fetch</code>{" "}
            what it needs, <em>and it arrives as finished markup.</em>
          </p>
        </li>
        <li className="point">
          <span className="point-n" aria-hidden="true">
            02
          </span>
          <p className="point-t">
            A form posts to a function in the same file.{" "}
            <em>It works before any script has loaded.</em>
          </p>
        </li>
        <li className="point">
          <span className="point-n" aria-hidden="true">
            03
          </span>
          <p className="point-t">
            Only a component that holds state in the browser is sent to the
            browser — <em>not the page around it.</em>
          </p>
        </li>
        <li className="point">
          <span className="point-n" aria-hidden="true">
            04
          </span>
          <p className="point-t">
            Your data and accounts stay with the services you chose.{" "}
            <em>This app keeps no database.</em>
          </p>
        </li>
      </ul>

      <div className="actions">
        <a className="act act-metal" href="/data">
          Read some data <span className="arrow">&rarr;</span>
        </a>
        <a className="act act-quiet" href="/hello">
          Post a form <span className="arrow">&rarr;</span>
        </a>
        <a className="act act-quiet" href="/api/hello">
          Call the endpoint <span className="arrow">&rarr;</span>
        </a>
      </div>

      <section className="plate">
        <Counter />
      </section>
    </>
  );
}
