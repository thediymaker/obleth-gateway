-- Idempotent: safe to re-run.
-- batch_items.limited_tries: how many of an item's tries count toward the
-- limit on tries (OBLETH_BATCH_MAX_ATTEMPTS), such as one that ran out of time
-- at its model server. `attempts` counts every try, also those the platform
-- failed, and sets how long the next one waits. The previous release ignores
-- the column. A constant default rewrites nothing.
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
            alter table batch_items
                add column if not exists limited_tries integer not null default 0;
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
