import { useEffect, useState, useSyncExternalStore } from "react";

const subscribe = () => () => {};

/**
 * False on the server and while the browser hydrates what the server sent, true from then on.
 * A page prints what depends on the viewer's clock or time zone (a clock time, "5 s ago", today's
 * date) only once this is true, so the server's HTML and the first browser render agree.
 */
export function useMounted(): boolean {
  return useSyncExternalStore(subscribe, () => true, () => false);
}

/**
 * The current time, ticking every `everyMs`; null on the server and while the browser hydrates, so
 * what a page prints from it (and from the viewer's time zone) waits until it is real.
 */
export function useNow(everyMs: number): number | null {
  const mounted = useMounted();
  const [now, setNow] = useState<number | null>(null);
  useEffect(() => {
    if (!mounted) return;
    setNow(Date.now());
    const t = setInterval(() => setNow(Date.now()), everyMs);
    return () => clearInterval(t);
  }, [mounted, everyMs]);
  return mounted ? now : null;
}
