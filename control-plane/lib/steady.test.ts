import { describe, expect, it } from "vitest";
import { holdOrder, nextExpiry, steadyItems, type Sighting } from "./steady";

describe("holdOrder", () => {
  it("keeps the rows a reader sees in place and adds new ones after them", () => {
    const next = [{ id: "c" }, { id: "a" }, { id: "d" }, { id: "b" }];
    expect(holdOrder(["a", "b", "c"], next, (r) => r.id).map((r) => r.id)).toEqual(["a", "b", "c", "d"]);
    // A row that left is simply gone.
    expect(holdOrder(["a", "b", "c"], [{ id: "c" }, { id: "a" }], (r) => r.id).map((r) => r.id)).toEqual(["a", "c"]);
  });
});

describe("steadyItems", () => {
  type Item = { key: string; note: string };
  const options = { keyOf: (i: Item) => i.key, damped: (i: Item) => i.key.startsWith("share:"), showAfterMs: 4000, holdMs: 10_000 };
  const full = { key: "full:m", note: "full" };
  const share = (note = "1 waiting") => ({ key: "share:m:t", note });

  it("turns a condition that comes and goes with every poll into one steady row", () => {
    const memory = new Map<string, Sighting<Item>>();
    // Polls every 2 s; the tenant reads below its share on every other one.
    const seen = [0, 2, 4, 6, 8, 10, 12].map((s) => steadyItems(memory, s % 4 === 0 ? [full, share()] : [full], s * 1000, options).map((i) => i.key));
    expect(seen).toEqual([
      ["full:m"],
      ["full:m"],
      ["full:m", "share:m:t"],
      ["full:m", "share:m:t"],
      ["full:m", "share:m:t"],
      ["full:m", "share:m:t"],
      ["full:m", "share:m:t"],
    ]);
  });

  it("does not show a condition seen once, and drops a held one after it has been gone for the hold", () => {
    const memory = new Map<string, Sighting<Item>>();
    expect(steadyItems(memory, [share()], 0, options)).toEqual([]);
    expect(steadyItems(memory, [], 2000, options)).toEqual([]);
    expect(steadyItems(memory, [], 12_000, options)).toEqual([]);
    expect(memory.size).toBe(0);

    for (const s of [20, 22, 24]) steadyItems(memory, [share(`${s}`)], s * 1000, options);
    expect(steadyItems(memory, [], 30_000, options)).toEqual([share("24")]);
    expect(nextExpiry(memory, options.holdMs)).toBe(34_001);
    expect(steadyItems(memory, [], 34_001, options)).toEqual([]);
  });

  it("passes other items straight through", () => {
    const memory = new Map<string, Sighting<Item>>();
    expect(steadyItems(memory, [full], 0, options)).toEqual([full]);
    expect(steadyItems(memory, [], 1, options)).toEqual([]);
  });
});
