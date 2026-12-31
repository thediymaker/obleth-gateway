-- Idempotent: safe to re-run.
-- Retrying the failed requests of a batch that has ended makes a new batch.
-- Each names the other; both are null on every other batch, and the previous
-- release ignores them.
--
-- - batches.retry_of: the batch whose failed requests this one runs again.
-- - batches.retried_as: the batch that runs this one's failed requests again,
--   until that one is deleted.
--
-- The lock is waited for a little at a time, as in 0058.
do $$
declare
    tries integer := 0;
begin
    loop
        begin
            perform set_config('lock_timeout', (extract(epoch from
                current_setting('deadlock_timeout')::interval) * 1000 + 1000)::int::text, true);
            alter table batches add column if not exists retry_of text;
            alter table batches add column if not exists retried_as text;
            exit;
        exception when lock_not_available or deadlock_detected then
            tries := tries + 1;
            if tries >= 40 then
                raise;
            end if;
            perform pg_sleep(0.5);
        end;
    end loop;
end $$;
