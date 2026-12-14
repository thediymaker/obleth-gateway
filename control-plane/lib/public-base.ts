import { headers } from "next/headers";

/** What a snippet shows when neither the setting nor the request names an address. */
const LAST_RESORT = "http://localhost:8080";

function httpUrl(raw: string): URL | null {
  try {
    const url = new URL(raw);
    return url.protocol === "http:" || url.protocol === "https:" ? url : null;
  } catch {
    return null;
  }
}

/** The first value of a header a proxy may have appended to. */
function first(value: string | null): string {
  return (value ?? "").split(",")[0].trim();
}

/**
 * The gateway address code snippets tell callers to use. `OBLETH_PROXY_BASE_URL`
 * is the dashboard's own way in (often a name inside the cluster), so it is
 * never shown: the configured public address is, and without one the origin
 * the person's browser used to reach this page.
 */
export function publicGatewayBase(configured: string | undefined, requestHeaders: Headers): string {
  const set = configured?.trim() ? httpUrl(configured.trim()) : null;
  if (set) return `${set.origin}${set.pathname}`.replace(/\/+$/, "");
  const host = first(requestHeaders.get("x-forwarded-host")) || first(requestHeaders.get("host"));
  const proto = first(requestHeaders.get("x-forwarded-proto")) || "http";
  // A host header with a path, credentials or spaces in it is not an address to show.
  const seen = /^[A-Za-z0-9.\-:[\]]+$/.test(host) ? httpUrl(`${proto}://${host}`) : null;
  return seen ? seen.origin : LAST_RESORT;
}

/** {@link publicGatewayBase} for the page being rendered. */
export async function snippetGatewayBase(): Promise<string> {
  return publicGatewayBase(process.env.OBLETH_PUBLIC_BASE_URL, await headers());
}
