import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import type { TraceSummary } from "@/lib/charo/trace";
import { TraceCard } from "./trace-card";

const trace = (over: Partial<TraceSummary> = {}): TraceSummary => ({
  model: "m", boonsFired: [], toolLoopIters: 0, toolsCalled: [], cacheStatus: "off",
  inputTokens: 1, outputTokens: 2, ttftMs: 10, totalMs: 20, costUsd: 0.001, statusCode: 200,
  errorStages: [], ...over,
});

describe("TraceCard", () => {
  it("says boons were not traced, instead of none fired, for a request without spans", () => {
    const html = renderToStaticMarkup(<TraceCard trace={trace({ traced: false })} configured={["vision"]} />);
    expect(html).toContain("boons not traced");
    expect(html).not.toContain("boons none");
    expect(html).not.toContain(">vision<");
  });
  it("lists the configured boons that did not fire on a traced request", () => {
    const html = renderToStaticMarkup(<TraceCard trace={trace({ traced: true })} configured={["vision"]} />);
    expect(html).toContain(">vision<");
  });
});
