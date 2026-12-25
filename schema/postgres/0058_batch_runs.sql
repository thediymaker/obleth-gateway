-- Idempotent: safe to re-run.
-- Three columns for the batch runner, each nullable with no default, so
-- adding them rewrites nothing. The previous release ignores them.
--
-- - batch_items.run_id: the run that holds the item, new with every claim. A
--   runner finishes, renews and stores the answer of an item under its run's
--   id, so a run whose lease lapsed cannot touch what the next one recorded.
--   Null while no run holds or has finished the item, and on items claimed by
--   an earlier release.
-- - batches.counted_at: when the batch's items were last counted. Counting is
--   skipped for a batch with nothing finished since.
-- - batch_files.last_used_at: when a batch was last being created from the
--   file, so that the cleanup does not delete it meanwhile.
--
-- The lock each table needs is held for an instant, but waiting for it holds
-- up every statement that comes after, and a batch being created can keep it
-- waiting for seconds. So it waits a little, lets the others by, and tries
-- again. Each wait is longer than deadlock_timeout: only a statement that has
-- waited that long makes an autovacuum of the table give way, and one of a
-- large batch_items can run for many minutes.
do $$
declare
    tries integer := 0;
begin
    loop
        begin
            perform set_config('lock_timeout', (extract(epoch from
                current_setting('deadlock_timeout')::interval) * 1000 + 1000)::int::text, true);
            alter table batches add column if not exists counted_at timestamptz;
            alter table batch_items add column if not exists run_id uuid;
            alter table batch_files add column if not exists last_used_at timestamptz;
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
