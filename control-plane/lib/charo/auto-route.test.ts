import { describe, expect, it } from "vitest";
import { autoRouteFromHeaders, describeAutoWhy } from "./auto-route";

describe("autoRouteFromHeaders", () => {
  it("reads the chosen model and the reading, and nothing for a request auto did not route", () => {
    expect(autoRouteFromHeaders(new Headers({ "x-obleth-auto-model": "beta", "x-obleth-auto-why": "difficulty=1; from=default; candidates=2" })))
      .toEqual({ model: "beta", why: "difficulty=1; from=default; candidates=2" });
    expect(autoRouteFromHeaders(new Headers({ "x-obleth-auto-model": "beta" }))).toEqual({ model: "beta", why: "" });
    expect(autoRouteFromHeaders(new Headers())).toBeUndefined();
  });
});

describe("describeAutoWhy", () => {
  it("reads every part a person needs, in order", () => {
    expect(describeAutoWhy("topics=coding+math; difficulty=2; from=heuristic; needs=tools+vision; candidates=4"))
      .toBe("coding, math · difficulty 2 from keyword heuristics · needs tools, vision · among 4 models");
  });
  it("leaves out parts that are missing or unknown", () => {
    expect(describeAutoWhy("difficulty=1; from=header; candidates=1; later=x")).toBe("difficulty 1 from the caller's effort header · among 1 model");
    expect(describeAutoWhy("")).toBe("");
  });
});
