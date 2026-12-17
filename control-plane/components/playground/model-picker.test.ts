import { describe, expect, it } from "vitest";
import type { FairshareLiveView } from "@/lib/obleth";
import { pickLoad } from "./model-picker";

describe("the picker's load", () => {
  it("counts a model's background work with the rest", () => {
    const view = { model_in_flight: { "glm-5-3": 4, "glm-5-3 (background)": 30, "small (background)": 2 }, default_model_max_in_flight: 16 } as unknown as FairshareLiveView;
    expect(pickLoad(view)).toEqual({ inFlight: { "glm-5-3": 34, small: 2 }, defaultCap: 16 });
  });
});
