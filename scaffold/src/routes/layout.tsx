// Wraps every page. `<children />` is where the page goes.
// Every page inherits this; a page's own `metadata` wins.
export const metadata = { lang: "en" };

export default function RootLayout() {
  return (
    <div className="shell">
      <nav className="masthead">
        <a className="mark" href="/">
          ALB<span className="glyph">&rsquo;</span>DO
        </a>
      </nav>

      <children />

      <footer className="colophon">
        <span>src/routes/layout.tsx</span>
        <span>
          <a href="https://github.com/Sen-Bishal/albedo-core" rel="noreferrer">
            docs
          </a>
        </span>
      </footer>
    </div>
  );
}
