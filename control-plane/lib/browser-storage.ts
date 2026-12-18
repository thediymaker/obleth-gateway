import { useCallback, useEffect, useState } from "react";

/**
 * This browser's stored value for `key`, or null. Storage can be turned off
 * or refuse access; that reads as nothing stored.
 */
export function readStored(key: string): string | null {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

/** Store `value` under `key`; false when storage is off or full, and the value is kept for this page only. */
export function writeStored(key: string, value: string): boolean {
  try {
    localStorage.setItem(key, value);
    return true;
  } catch {
    return false;
  }
}

/**
 * Whether a sidebar is collapsed, remembered in this browser under `key`. It
 * is open until the browser has read the choice, so the server's HTML and the
 * first render agree; with no choice stored, a narrow screen starts collapsed.
 */
export function useSidebarCollapsed(key: string): [collapsed: boolean, toggle: () => void] {
  const [collapsed, setCollapsed] = useState<boolean | null>(null);
  useEffect(() => {
    const stored = readStored(key);
    setCollapsed(stored !== null ? stored === "true" : window.matchMedia("(max-width: 767px)").matches);
  }, [key]);
  const toggle = useCallback(() => {
    const next = !collapsed;
    setCollapsed(next);
    writeStored(key, String(next));
  }, [collapsed, key]);
  return [collapsed ?? false, toggle];
}
