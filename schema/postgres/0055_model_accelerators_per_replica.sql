-- Idempotent: safe to re-run.
-- Accelerators (GPUs, Gaudi cards, ...) one serving replica of the model
-- holds. Only read to weigh the model in the Overview's busy figure; null
-- leaves the model out of it.
alter table models add column if not exists accelerators_per_replica bigint;

do $$ begin
    if not exists (
        select 1 from pg_constraint
        where conrelid = 'models'::regclass
          and conname = 'models_accelerators_per_replica_check'
    ) then
        alter table models add constraint models_accelerators_per_replica_check
            check (accelerators_per_replica is null or accelerators_per_replica >= 1);
    end if;
end $$;
