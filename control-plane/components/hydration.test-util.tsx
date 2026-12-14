import { act, type ReactElement } from "react";
import { hydrateRoot, type Root } from "react-dom/client";
import { renderToString } from "react-dom/server";
import { vi } from "vitest";

/** The moment the server pass runs at unless a test says otherwise; fixtures count back from it. */
export const SERVER_MOMENT = Date.parse("2026-12-10T04:30:00Z");

/**
 * What a browser complains about when it hydrates a page the server rendered. The server pass runs
 * in UTC at one moment; the browser pass runs in another time zone a few seconds later, early on a UTC day that is still the evening before in Phoenix, which is
 * what a person in Phoenix gets from a server in UTC. Anything the page prints from the clock or
 * the zone on its first render comes back as a problem. Call it with the same element the server
 * would render; the stand-in `fetch` should never answer, so the page keeps what the server gave it.
 */
export async function hydrationProblems(make: () => ReactElement, { serverZone = "UTC", browserZone = "America/Phoenix", later = 7_000, at = SERVER_MOMENT } = {}): Promise<string[]> {
  const start = at;
  vi.useFakeTimers({ toFake: ["Date"], now: start });
  process.env.TZ = serverZone;
  const html = renderToString(make());
  vi.setSystemTime(start + later);
  process.env.TZ = browserZone;
  const host = document.createElement("div");
  host.innerHTML = html;
  document.body.append(host);
  const problems: string[] = [];
  const spy = vi.spyOn(console, "error").mockImplementation((...a) => { problems.push(a.map(String).join(" ").slice(0, 2000)); });
  let root: Root | undefined;
  try {
    await act(async () => { root = hydrateRoot(host, make(), { onRecoverableError: (e) => problems.push(String((e as Error).message).slice(0, 2000)) }); });
  } finally {
    await act(async () => root?.unmount());
    host.remove();
    spy.mockRestore();
    process.env.TZ = "UTC";
    vi.useRealTimers();
  }
  if (process.env.HYDRATION_DEBUG) console.log(problems.join("\n---\n"));
  return problems.filter((p) => /hydrat|did not match|didn't match|server rendered/i.test(p));
}
