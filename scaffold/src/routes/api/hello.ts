import type { EndpointContext } from "albedo";

// A `.ts` file under `routes/` that exports `GET`, `POST`, `PUT`, `PATCH` or
// `DELETE` is an endpoint: `/api/hello`. Write endpoints for other programs —
// your own pages can read data directly, and your own forms can use an action.
export function GET(request: Request, { user }: EndpointContext) {
  const name = new URL(request.url).searchParams.get("name");
  return Response.json({ hello: name ?? user?.name ?? "world" });
}
