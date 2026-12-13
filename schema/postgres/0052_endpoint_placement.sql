-- Runs once (see README.md); also safe to re-run.

-- A model can be served from its own upstream and from replicas obleth
-- launched at the same time, and the two need not be alike.
--
--   launched        the provisioner registered this endpoint for a replica
--                   it launched. Launched endpoints add to the model's own
--                   upstream; an endpoint an operator added replaces it.
--   context_window  tokens this endpoint holds, when that is less than the
--                   model's. Null means the model's context_window.
alter table model_endpoints add column if not exists launched boolean not null default false;
alter table model_endpoints add column if not exists context_window bigint
    check (context_window is null or context_window > 0);

update model_endpoints set launched = true
 where launched = false
   and id in (select endpoint_id from model_replicas where endpoint_id is not null);
