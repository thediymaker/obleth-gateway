/** What the gateway said about an `auto` request: the model it chose and how it read the request. */
export interface AutoRoute {
  model: string;
  /** The raw `x-obleth-auto-why` value, or empty. */
  why: string;
}

/** The gateway's `auto` headers on a data-plane response, or undefined when it was not routed. */
export function autoRouteFromHeaders(headers: Headers): AutoRoute | undefined {
  const model = headers.get("x-obleth-auto-model")?.trim();
  if (!model) return undefined;
  return { model, why: headers.get("x-obleth-auto-why")?.trim() ?? "" };
}

const SOURCES: Record<string, string> = {
  classifier: "the classifier",
  heuristic: "keyword heuristics",
  header: "the caller's effort header",
  default: "the default",
};

/**
 * `topics=coding+math; difficulty=2; from=heuristic; needs=tools+vision;
 * candidates=4` as a line a person reads. Unknown parts are skipped, so a
 * newer gateway's additions do not show up raw.
 */
export function describeAutoWhy(why: string): string {
  const parts = new Map<string, string>();
  for (const part of why.split(";")) {
    const at = part.indexOf("=");
    if (at > 0) parts.set(part.slice(0, at).trim(), part.slice(at + 1).trim());
  }
  const list = (v: string) => v.split("+").filter(Boolean).join(", ");
  const out: string[] = [];
  const topics = parts.get("topics");
  if (topics) out.push(list(topics));
  const difficulty = parts.get("difficulty");
  if (difficulty) {
    const from = parts.get("from");
    out.push(`difficulty ${difficulty}${from ? ` from ${SOURCES[from] ?? from}` : ""}`);
  }
  const needs = parts.get("needs");
  if (needs) out.push(`needs ${list(needs)}`);
  const candidates = Number(parts.get("candidates"));
  if (Number.isFinite(candidates) && candidates > 0) out.push(`among ${candidates} ${candidates === 1 ? "model" : "models"}`);
  return out.join(" · ");
}
