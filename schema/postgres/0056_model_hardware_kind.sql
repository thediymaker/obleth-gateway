-- Idempotent: safe to re-run.
-- accelerators_per_replica becomes hardware_per_replica, and hardware_kind
-- says what it counts: gpu, accelerator (Gaudi, TPU, ...) or cpu (cores).
-- The Overview totals each kind on its own. Every model counted so far ran
-- on accelerator cards, the default.
-- Re-run over a schema that already has hardware_per_replica (a database
-- with no migration record re-runs every file, so 0055 adds the old column
-- back), the old column's values are kept and the column dropped, its check
-- with it.
do $$ begin
    if exists (
        select 1 from information_schema.columns
        where table_schema = current_schema() and table_name = 'models'
          and column_name = 'accelerators_per_replica'
    ) then
        if exists (
            select 1 from information_schema.columns
            where table_schema = current_schema() and table_name = 'models'
              and column_name = 'hardware_per_replica'
        ) then
            update models set hardware_per_replica = accelerators_per_replica
                where hardware_per_replica is null and accelerators_per_replica is not null;
            alter table models drop column accelerators_per_replica;
        else
            alter table models rename column accelerators_per_replica to hardware_per_replica;
        end if;
    end if;
    if exists (
        select 1 from pg_constraint
        where conrelid = 'models'::regclass
          and conname = 'models_accelerators_per_replica_check'
    ) then
        alter table models rename constraint models_accelerators_per_replica_check
            to models_hardware_per_replica_check;
    end if;
end $$;

alter table models add column if not exists hardware_per_replica bigint;
alter table models add column if not exists hardware_kind text not null default 'accelerator';

do $$ begin
    if not exists (
        select 1 from pg_constraint
        where conrelid = 'models'::regclass
          and conname = 'models_hardware_per_replica_check'
    ) then
        alter table models add constraint models_hardware_per_replica_check
            check (hardware_per_replica is null or hardware_per_replica >= 1);
    end if;
    if not exists (
        select 1 from pg_constraint
        where conrelid = 'models'::regclass
          and conname = 'models_hardware_kind_check'
    ) then
        alter table models add constraint models_hardware_kind_check
            check (hardware_kind in ('gpu', 'accelerator', 'cpu'));
    end if;
end $$;
