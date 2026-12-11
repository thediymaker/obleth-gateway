import { describe, expect, it, vi } from "vitest";
import { actionError } from "./action-result";

describe("actionError", () => {
  it("passes on the gateway's own message", () => {
    expect(actionError(new Error("a tenant named `research` already exists"))).toEqual({
      ok: false,
      error: "a tenant named `research` already exists",
    });
  });

  it("puts a sentence on the page in place of a raw database error", () => {
    const log = vi.spyOn(console, "error").mockImplementation(() => {});
    const raw =
      'store: db: error returned from database: insert or update on table "tenants" violates foreign key constraint "tenants_fairshare_group_fkey"';
    const res = actionError(new Error(raw));
    expect(res.error).not.toContain("store: db");
    expect(res.error).not.toContain("fkey");
    expect(res.error).toMatch(/^The gateway's database refused this change\./);
    expect(log).toHaveBeenCalledWith(expect.any(String), raw);
    log.mockRestore();
  });

  it("answers something for a throw that is not an Error", () => {
    expect(actionError("nope")).toEqual({ ok: false, error: "Unexpected error" });
  });
});
