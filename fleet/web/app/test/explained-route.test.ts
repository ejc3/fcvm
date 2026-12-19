import { describe, expect, it } from "vitest";
import { POST } from "../explained/route.ts";

// Close posts the mode here, and the answer sets the dismissal cookie with Set-Cookie. Safari
// keeps a cookie written by script for 7 days at most; one the server sets keeps its Max-Age.
const post = (body: string, init: { cookie?: string; url?: string } = {}) =>
  POST(new Request(init.url ?? "http://fleet.example/explained", { method: "POST", body, headers: init.cookie ? { cookie: init.cookie } : {} }));

describe("POST /explained", () => {
  it("sets the cookie for a year, adding the mode to the ones the request already carries", async () => {
    const r = await post("minecraft", { cookie: "other=1; fleet_explained=phones" });
    expect(r.status).toBe(204);
    expect(r.headers.get("set-cookie")).toBe("fleet_explained=phones.minecraft; Path=/; Max-Age=31536000; SameSite=Lax");
    expect(r.headers.get("cache-control")).toBe("no-store");
  });

  it("marks the cookie Secure over HTTPS", async () => {
    const r = await post("wall", { url: "https://fleet.example/explained" });
    expect(r.headers.get("set-cookie")).toBe("fleet_explained=wall; Path=/; Max-Age=31536000; SameSite=Lax; Secure");
  });

  it("refuses a mode it does not know, and keeps none of a cookie value it did not write", async () => {
    for (const body of ["", "nope", "wall.phones", "x".repeat(10_000)]) {
      const r = await post(body);
      expect(r.status, body.slice(0, 20)).toBe(400);
      expect(r.headers.get("set-cookie")).toBeNull();
    }
    const r = await post("starts", { cookie: "fleet_explained=wall..evil" });
    expect(r.headers.get("set-cookie")).toBe("fleet_explained=starts; Path=/; Max-Age=31536000; SameSite=Lax");
  });
});
