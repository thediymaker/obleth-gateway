/** What a server action answers: done (with any warnings), or why not. */
export type ActionResult =
  | { ok: true; warnings?: string[] }
  | { ok: false; error: string };

/** A database error the gateway passed on as it was (`store: db: …`). */
const RAW_DATABASE_ERROR = /^store: db: /;

/**
 * A failed action's answer. A gateway refusal (`OblethApiError`) carries the
 * gateway's own message, so the caller sees why. A raw database error is
 * not shown: it goes to the server log, and the page gets a sentence.
 */
export function actionError(e: unknown): { ok: false; error: string } {
  if (!(e instanceof Error)) return { ok: false, error: "Unexpected error" };
  if (RAW_DATABASE_ERROR.test(e.message)) {
    console.error("gateway database error:", e.message);
    return { ok: false, error: "The gateway's database refused this change. The dashboard's server log has its message." };
  }
  return { ok: false, error: e.message };
}
