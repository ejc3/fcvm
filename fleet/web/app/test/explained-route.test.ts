import { describe, expect, it } from "vitest";
import { POST } from "../explained/route.ts";
import { explainedFromCookieHeader } from "../../core/explainer.ts";

// Close posts the mode here, and the answer sets that mode's dismissal cookie with Set-Cookie.
// Safari keeps a cookie written by script for 7 days at most; one the server sets keeps its Max-Age.
const post = (body: string, headers: Record<string, string> = {}, url = "https://fleet.example/explained") =>
  POST(new Request(url, { method: "POST", body, headers }));

/** A browser's cookie jar, enough for name=value pairs: each Set-Cookie replaces its own name. */
function apply(jar: Map<string, string>, setCookie: string | null): void {
  const pair = (setCookie ?? "").split(";")[0]!;
  const eq = pair.indexOf("=");
  jar.set(pair.slice(0, eq), pair.slice(eq + 1));
}
const header = (jar: Map<string, string>) => [...jar].map(([k, v]) => `${k}=${v}`).join("; ");

describe("POST /explained", () => {
  it("sets the mode's cookie for a year", async () => {
    const r = await post("minecraft", { cookie: "other=1; fleet_explained_phones=1" });
    expect(r.status).toBe(204);
    expect(r.headers.get("set-cookie")).toBe("fleet_explained_minecraft=1; Path=/; Max-Age=31536000; SameSite=Lax; Secure");
    expect(r.headers.get("cache-control")).toBe("no-store");
  });

  it("is Secure unless the request came over plain HTTP, whatever the Worker's own URL says", async () => {
    expect((await post("wall", {}, "http://fleet.example/explained")).headers.get("set-cookie")).toBe("fleet_explained_wall=1; Path=/; Max-Age=31536000; SameSite=Lax; Secure");
    expect((await post("wall", { "x-forwarded-proto": "https" }, "http://fleet.example/explained")).headers.get("set-cookie")).toMatch(/; Secure$/);
    expect((await post("wall", { "x-forwarded-proto": "http" })).headers.get("set-cookie")).toBe("fleet_explained_wall=1; Path=/; Max-Age=31536000; SameSite=Lax");
  });

  it("a late answer for one mode keeps a newer dismissal of another", async () => {
    const jar = new Map<string, string>();
    // Wall's Close posts first; phones' answer arrives before wall's.
    const wall = post("wall", { cookie: "fleet_explained_wall=1" });
    const phones = await post("phones", { cookie: "fleet_explained_wall=1; fleet_explained_phones=1" });
    apply(jar, phones.headers.get("set-cookie"));
    apply(jar, (await wall).headers.get("set-cookie"));
    expect([...explainedFromCookieHeader(header(jar))]).toEqual(["wall", "phones"]);
  });

  it("refuses a mode it does not know", async () => {
    for (const body of ["", "nope", "wall.phones", "fleet_explained_wall", "constructor", "x".repeat(10_000)]) {
      const r = await post(body);
      expect(r.status, body.slice(0, 20)).toBe(400);
      expect(r.headers.get("set-cookie")).toBeNull();
    }
  });
});
