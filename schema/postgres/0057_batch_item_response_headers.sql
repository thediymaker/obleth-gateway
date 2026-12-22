-- Idempotent: safe to re-run.
-- A batch item keeps the obleth headers its answer was given (the reasoning
-- effort served and asked for, and the retired model a redirect came from),
-- so its line in the output file can say what a single request's headers
-- say. A JSON object of header name to value; null when none was set.
alter table batch_items add column if not exists response_headers jsonb;
