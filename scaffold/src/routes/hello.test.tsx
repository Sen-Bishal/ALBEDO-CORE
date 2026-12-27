import { test, expect, visit } from "albedo/test";

// `albedo test` runs this against the server `albedo serve` runs.

test("the form remembers a name", () => {
  const page = visit("/hello");
  expect(page).toContain("whoever you are");

  const after = page.submit("remember", { name: "Ada" });
  expect(after.url).toBe("/hello");
  expect(after).toContain("Hello, Ada");
});

test("an empty name is refused beside the field", () => {
  const after = visit("/hello").submit("remember", { name: " " });
  expect(after).toContain("A name between 1 and 40 letters.");
});

test("the endpoint answers with JSON", () => {
  const answer = visit("/api/hello?name=Ada");
  expect(answer.header("content-type")).toBe("application/json");
  expect(answer.html).toBe('{"hello":"Ada"}');
});
