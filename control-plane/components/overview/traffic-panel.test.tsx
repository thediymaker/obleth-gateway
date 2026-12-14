// @vitest-environment jsdom
import { act, cloneElement, type ReactElement, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { TrafficPanel } from "./traffic-panel";
import type { SeriesPoint } from "@/lib/overview-model";

// Charts need a measured box that jsdom does not have: draw each chart's children, and let a
// tooltip render as if the pointer were over the first bucket, as recharts does for both
// charts that share a hover.
vi.mock("recharts", () => {
  const Box = ({ children }: { children?: ReactNode }) => <div>{children}</div>;
  const Nothing = () => null;
  return {
    ResponsiveContainer: Box,
    ComposedChart: ({ children, data }: { children?: ReactNode; data: unknown[] }) => <div data-rows={data.length}>{children}</div>,
    BarChart: ({ children, data }: { children?: ReactNode; data: unknown[] }) => <div data-rows={data.length}>{children}</div>,
    Tooltip: ({ content }: { content: ReactElement<Record<string, unknown>> }) => cloneElement(content, { active: true, payload: [{ payload: { t: 0, label: "10:00", cur: 4, prev: 3, errors: 1, platform: 1, caller: 0, peak: false } }] }),
    Area: Nothing, Bar: Nothing, Line: Nothing, XAxis: Nothing, YAxis: Nothing, CartesianGrid: Nothing,
  };
});

let host: HTMLDivElement;
let root: Root;
beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  host = document.createElement("div");
  document.body.append(host);
  root = createRoot(host);
});
afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
});

const series: SeriesPoint[] = [{ t: 0, requests: 4, tokens: 10, ttft: 100, errors: 1, platformErrors: 1, prevRequests: 3, prevTokens: 9, prevTtft: 90, cost: 0, prevErrors: 0 }];
const tooltips = () => host.querySelectorAll("p.font-mono").length;
const hover = (el: Element) => act(async () => { el.dispatchEvent(new MouseEvent("mouseover", { bubbles: true })); });

it("shows one tooltip at a time, in the chart under the pointer", async () => {
  await act(async () => root.render(<TrafficPanel series={series} range="24h" hasErrors />));
  expect(tooltips()).toBe(0);
  const [top, failed] = [...host.querySelectorAll<HTMLElement>("[data-rows]")].map((c) => c.parentElement!);
  await hover(failed);
  expect(tooltips()).toBe(1);
  await hover(top);
  expect(tooltips()).toBe(1);
});
