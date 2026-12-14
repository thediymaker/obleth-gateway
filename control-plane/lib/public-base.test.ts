import { describe, expect, it, vi } from "vitest";
vi.mock("next/headers", () => ({ headers: async () => new Headers() }));
import { publicGatewayBase } from "./public-base";

const h = (init: Record<string, string>) => new Headers(init);

describe("publicGatewayBase", () => {
  it("uses the configured public address, without a trailing slash", () => {
    expect(publicGatewayBase("https://ai.example.edu/", h({ host: "obleth-control-plane:3000" }))).toBe("https://ai.example.edu");
    expect(publicGatewayBase(" https://example.org/gateway/ ", h({}))).toBe("https://example.org/gateway");
  });

  it("falls back to the address the browser used, as the proxy in front reports it", () => {
    expect(publicGatewayBase(undefined, h({ host: "obleth-control-plane:3000", "x-forwarded-host": "ai.example.edu", "x-forwarded-proto": "https" }))).toBe("https://ai.example.edu");
    expect(publicGatewayBase("", h({ host: "192.0.2.10:3000" }))).toBe("http://192.0.2.10:3000");
    expect(publicGatewayBase(undefined, h({ host: "a.example.org, b.example.org", "x-forwarded-proto": "https, http" }))).toBe("https://a.example.org");
  });

  it("ignores a configured value that is not an http address, and a host that is not one", () => {
    expect(publicGatewayBase("javascript:alert(1)", h({ host: "ai.example.edu" }))).toBe("http://ai.example.edu");
    expect(publicGatewayBase("not a url", h({ host: "ai.example.edu/path" }))).toBe("http://localhost:8080");
    expect(publicGatewayBase(undefined, h({ "x-forwarded-host": "evil@example.org" }))).toBe("http://localhost:8080");
  });
});
