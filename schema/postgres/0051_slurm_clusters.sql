-- Idempotent: safe to re-run.

-- Several Slurm clusters: the single `slurm` settings row becomes the first
-- entry of the `slurm_clusters` list, named `default`.
insert into app_settings (key, value, updated_at)
select 'slurm_clusters',
       jsonb_build_array(value || jsonb_build_object('name', 'default')),
       now()
  from app_settings
 where key = 'slurm'
on conflict (key) do nothing;
delete from app_settings where key = 'slurm';

-- Each deployment runs on one cluster; each replica and launch records the
-- cluster its job was submitted to.
alter table managed_models
    add column if not exists cluster text not null default 'default';
alter table model_replicas
    add column if not exists cluster text not null default 'default';
alter table deployment_launches
    add column if not exists cluster text not null default 'default';

-- Job ids are per cluster. `model_replicas_job_uniq` (model_id, slurm_job_id)
-- stays for now: gateway pods from before this file still name it in their
-- inserts during a rolling upgrade. A later file drops it.
create unique index if not exists model_replicas_cluster_job_uniq
    on model_replicas (model_id, cluster, slurm_job_id);
