// Live lists that poll every couple of seconds, kept still where a person is
// reading or pointing.

/**
 * `next` in the order `previous` had them: the ones still there keep their
 * places, and new ones follow in their own order. Rows a reader is pointing
 * at stay put while the numbers in them update.
 */
export function holdOrder<T>(previous: readonly string[], next: readonly T[], keyOf: (item: T) => string): T[] {
  const at = new Map(previous.map((k, i) => [k, i]));
  const kept = next.filter((item) => at.has(keyOf(item))).sort((a, b) => at.get(keyOf(a))! - at.get(keyOf(b))!);
  const added = next.filter((item) => !at.has(keyOf(item)));
  return [...kept, ...added];
}

/** When an item of a polled list was first seen in its current run, and last seen. */
export interface Sighting<T> {
  item: T;
  since: number;
  last: number;
}

/**
 * A polled list whose `damped` items appear only once they have been there
 * for `showAfterMs`, and stay until they have been gone for `holdMs`, so a
 * condition that comes and goes with every poll reads as one steady row
 * rather than one that blinks. Other items pass straight through, in place.
 * A held item shows its last reading. `memory` carries the sightings from
 * one call to the next.
 */
export function steadyItems<T>(
  memory: Map<string, Sighting<T>>,
  items: readonly T[],
  now: number,
  { keyOf, damped, showAfterMs, holdMs }: { keyOf: (item: T) => string; damped: (item: T) => boolean; showAfterMs: number; holdMs: number },
): T[] {
  const present = new Set<string>();
  for (const item of items) {
    if (!damped(item)) continue;
    const key = keyOf(item);
    present.add(key);
    const seen = memory.get(key);
    memory.set(key, { item, since: seen?.since ?? now, last: now });
  }
  for (const [key, seen] of memory) if (!present.has(key) && now - seen.last > holdMs) memory.delete(key);
  const steady = [...memory.values()].filter((s) => s.last - s.since >= showAfterMs).map((s) => s.item);
  return [...items.filter((item) => !damped(item)), ...steady];
}

/** When the next held item of {@link steadyItems} runs out, or null when none is held. */
export function nextExpiry<T>(memory: Map<string, Sighting<T>>, holdMs: number): number | null {
  let next: number | null = null;
  for (const seen of memory.values()) next = Math.min(next ?? Infinity, seen.last + holdMs + 1);
  return next;
}
